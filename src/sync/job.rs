use super::{Binding, RECYCLE, Result, Status, SyncError, run};
use crate::{cloud::Storage, workspace::Workspace};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicU8, Ordering},
};
use std::{path::Path, time::Instant};
use tokio::sync::watch;
#[derive(Default)]
pub(super) struct Control {
    stop: AtomicU8,
    partial: AtomicBool,
    pub rows: Mutex<Option<Vec<super::SyncFile>>>,
    meter: Mutex<Option<Meter>>,
}
struct Meter {
    start: Instant,
    total: u64,
    offset: u64,
    moved: u64,
}
impl Control {
    pub fn is_partial(&self) -> bool {
        self.partial.load(Ordering::Acquire)
    }
    pub fn check(&self) -> Result<()> {
        match self.stop.load(Ordering::Acquire) {
            1 => Err(SyncError::Paused),
            2 => Err(SyncError::Cancelled),
            _ => Ok(()),
        }
    }
    pub fn start(&self, total: u64, offset: u64) {
        *self.meter.lock().unwrap() = Some(Meter {
            start: Instant::now(),
            total,
            offset,
            moved: 0,
        });
    }
    pub fn advance(&self, bytes: u64) {
        if let Some(m) = self.meter.lock().unwrap().as_mut() {
            m.moved += bytes
        }
    }
    pub fn reset(&self) {
        *self.meter.lock().unwrap() = None;
    }
}

impl Binding {
    pub fn stop(&self, cancel: bool) {
        if self.progress.is_some() && !self.detach {
            self.control
                .stop
                .store(if cancel { 2 } else { 1 }, Ordering::Release)
        }
    }
    pub fn stopping(&self) -> bool {
        self.progress.is_some() && self.control.check().is_err()
    }
    pub fn detaching(&self) -> bool {
        self.detach
    }
    pub fn transfer_stats(&self) -> Option<(u64, u64, u64, u64)> {
        let guard = self.control.meter.lock().unwrap();
        let m = guard.as_ref()?;
        let speed = (m.moved as f64 / m.start.elapsed().as_secs_f64().max(0.001)) as u64;
        if speed == 0 {
            return None;
        }
        let done = m.offset + m.moved;
        Some((
            done,
            m.total,
            speed,
            m.total.saturating_sub(done).div_ceil(speed),
        ))
    }
}

#[derive(Clone, Default)]
pub struct SyncProgress {
    pub processed: usize,
    pub total: usize,
    pub path: String,
}

pub fn progress_channel() -> (
    impl FnMut(usize, usize, &str),
    watch::Receiver<SyncProgress>,
) {
    let (tx, rx) = watch::channel(SyncProgress::default());
    let report = move |processed, total, path: &str| {
        tx.send_modify(|progress| {
            progress.processed = processed;
            progress.total = total;
            path.clone_into(&mut progress.path);
        });
    };
    (report, rx)
}

enum Check {
    Full,
    Local,
    ConnectOnly(String),
    Detach { retry: bool },
}

pub struct SyncJob {
    binding: Binding,
    storage: Storage,
    check: Check,
}

impl SyncJob {
    pub fn drive_id(&self) -> uuid::Uuid {
        self.binding.drive_id
    }

    pub fn run(mut self, report: impl FnMut(usize, usize, &str)) -> Binding {
        if let Check::Detach { retry } = self.check {
            let result = (|| {
                if self.binding.tracks.values().any(|t| {
                    t.blocked.is_some()
                        || t.flight.is_some()
                        || t.applying.is_some()
                        || t.conflict.is_some()
                }) {
                    return Err(SyncError::Message("请先处理未完成的写入和冲突，再解除绑定"));
                }
                self.binding.detach_lock = Some(self.binding.lock_directory(true)?.into());
                self.binding.disconnect()
            })();
            self.binding.progress = None;
            if let Err(e) = result {
                self.binding.detach_lock = None;
                // A previous attempt may already have removed the placeholders.
                self.binding.detach = retry;
                self.binding.paused = true;
                self.binding.fail(e.message());
            }
            return self.binding;
        }
        // A restored deletion review must not start writing on launch.
        // Keep the provider available for the user's inspection.
        #[cfg(target_os = "macos")]
        if let Check::ConnectOnly(message) = self.check {
            self.binding.progress = None;
            self.binding.error = Some(message);
            self.binding.last_attempt = Some(Instant::now());
            return self.binding;
        }
        #[cfg(windows)]
        if let Check::ConnectOnly(message) = self.check {
            let b = &mut self.binding;
            b.error = Some(match b.connect_drive(&self.storage, b.drive_id) {
                Ok(()) => message,
                Err(e) => format!("{message}（{e}）"),
            });
            b.progress = None;
            b.last_attempt = Some(Instant::now());
            return self.binding;
        }
        self.binding.sync_scope(
            &self.storage,
            matches!(self.check, Check::Local),
            #[cfg(not(feature = "sandbox"))]
            |path| trash::delete(path).map_err(|_| RECYCLE),
            #[cfg(feature = "sandbox")]
            |path| crate::sandbox::recycle(path).map_err(|_| RECYCLE),
            report,
        );
        self.binding
    }
}

impl Workspace {
    // Removing an entry shifts the indices held by other in-flight jobs and dialogs.
    pub fn binding_index(&self, id: uuid::Uuid) -> Option<usize> {
        self.bindings()
            .find_map(|(i, b)| (b.drive_id == id).then_some(i))
    }

    pub fn begin_drive_check(&mut self, index: usize) -> Option<SyncJob> {
        let binding = self.entries.get(index)?.binding.as_ref()?;
        let now = Instant::now();
        if !binding.drive_due(now) {
            return None;
        }
        let check = if let Some(message) = binding.review_message() {
            Check::ConnectOnly(message)
        } else if binding.local_check_only(now) {
            Check::Local
        } else {
            Check::Full
        };
        let mut job = self.begin_sync(index)?;
        job.check = check;
        Some(job)
    }

    pub fn begin_detach(&mut self, index: usize) -> Option<SyncJob> {
        let b = self.entries.get_mut(index)?.binding.as_mut()?;
        if b.progress.is_some() {
            return None;
        }
        // Persist intent before Windows removes placeholders. A crash or failed
        // final save must never turn those removals into remote deletions.
        let retry = b.detach;
        if !retry {
            b.detach = true;
            if self.save().is_err() {
                let b = self.entries[index].binding.as_mut()?;
                b.detach = false;
                b.fail("无法保存解绑设置，请重试");
                return None;
            }
        }
        let binding = self.entries[index].binding.as_mut()?;
        let worker = binding.start_job();
        #[cfg(windows)]
        binding.connection.take();
        Some(SyncJob {
            binding: worker,
            storage: Storage::default(),
            check: Check::Detach { retry },
        })
    }

    pub fn begin_sync(&mut self, index: usize) -> Option<SyncJob> {
        let binding = self.entries.get(index)?.binding.as_ref()?;
        if binding.progress.is_some() || binding.detach {
            return None;
        }
        let profile = self.profile(binding.storage_id).cloned();
        let binding = self.entries[index].binding.as_mut()?;
        let Some(profile) = profile else {
            binding.fail("关联的云端存储不可用");
            return None;
        };
        Some(SyncJob {
            binding: binding.start_job(),
            storage: profile,
            check: Check::Full,
        })
    }

    pub fn update_sync_progress(&mut self, index: usize, progress: SyncProgress) {
        if let Some(entry) = self.entries.get_mut(index)
            && let Some(binding) = &mut entry.binding
            && binding.progress.is_some()
        {
            if let Some(rows) = binding.control.rows.lock().unwrap().take() {
                entry.files = rows
            }
            if !progress.path.is_empty() && !binding.detach {
                if binding.control.partial.load(Ordering::Acquire) {
                    // Incremental progress is relative to the batch, not the
                    // complete, path-sorted file list displayed by the UI.
                    if let Some(previous) = &binding.progress
                        && let Ok(i) = entry
                            .files
                            .binary_search_by(|row| row.path.cmp(&previous.path))
                    {
                        entry.files[i].status = Status::Done;
                    }
                    match entry
                        .files
                        .binary_search_by(|row| row.path.cmp(&progress.path))
                    {
                        Ok(i) => entry.files[i].status = Status::Syncing,
                        Err(i) => entry.files.insert(
                            i,
                            super::SyncFile {
                                path: progress.path.clone(),
                                size: 0,
                                status: Status::Syncing,
                            },
                        ),
                    }
                } else {
                    for (i, row) in entry.files.iter_mut().enumerate() {
                        row.status = if i < progress.processed {
                            Status::Done
                        } else if row.path == progress.path {
                            Status::Syncing
                        } else {
                            Status::Pending
                        };
                    }
                }
            }
            binding.progress = Some(progress);
        }
    }

    pub fn finish_sync(&mut self, index: usize, mut result: Binding) -> bool {
        if result.detach && result.error.is_none() {
            let mut entry = self.entries.remove(index);
            if self.save().is_ok() {
                if let Ok(path) = result.snapshot_path(false) {
                    let _ = std::fs::rename(
                        &path,
                        path.with_file_name(format!("versions-{}.json", uuid::Uuid::new_v4())),
                    );
                }
                return true;
            }
            result.detach_lock = None;
            result.paused = true;
            result.fail("无法保存解绑设置，请重试");
            entry.binding = Some(result);
            self.entries.insert(index, entry);
            return false;
        }
        let entry = &mut self.entries[index];
        let binding = entry.binding.as_mut().unwrap();
        let initial_changed = binding.initializing != result.initializing
            || binding.paused != result.paused
            || binding.detach != result.detach;
        // The user can edit the next run while the current transfer is in flight.
        result.schedule = binding.schedule;
        result.settings_error = binding.settings_error;
        entry.files = result.files();
        *binding = result;
        if initial_changed && self.save().is_err() {
            self.entries[index]
                .binding
                .as_mut()
                .unwrap()
                .fail("同步记录保存失败，请检查磁盘空间和写入权限");
        }
        false
    }
}

impl Binding {
    fn start_job(&mut self) -> Self {
        self.control = Default::default();
        self.progress = Some(SyncProgress::default());
        self.error = None;
        // The file list stays visible while the worker owns the potentially large snapshot.
        let versions = std::mem::take(&mut self.versions);
        let tracks = std::mem::take(&mut self.tracks);
        Self {
            tracks,
            versions,
            ..self.clone()
        }
    }

    fn fail(&mut self, message: &str) {
        self.retryable = false;
        self.error = Some(message.to_owned());
    }

    // Both the desktop and Finder must finish every rule rescan under sync.lock.
    pub(super) fn sync_locked(
        &mut self,
        storage: &Storage,
        scope: Option<super::local::Tree>,
        current: &mut Option<String>,
        recycle: &impl Fn(&Path) -> Result<()>,
        report: &mut impl FnMut(usize, usize, &str),
    ) -> Result<()> {
        let mut changed = false;
        // An exact HEAD cannot rule out a peer's case/Unicode alias or a
        // directory with the same name. Choose a full scan before hashing
        // new files so a large first upload isn't captured twice.
        let scope = scope.filter(|tree| tree.files.iter().all(|k| self.versions.contains_key(k)));
        let partial = scope.is_some();
        self.control.partial.store(partial, Ordering::Release);
        let mut tree = self.capture_tree(scope, current)?;
        if partial && tree.files.is_empty() {
            return Ok(());
        }
        let result = run(storage, async |op| {
            loop {
                match self
                    .transfer(&op, tree, current, recycle, report, &mut changed)
                    .await?
                {
                    super::reconcile::Pass::Complete => return Ok(()),
                    super::reconcile::Pass::Rescan => {
                        self.control.partial.store(false, Ordering::Release);
                        tree = self.capture_tree(None, current)?;
                    }
                }
            }
        });
        // Preserve partial results on failure, but avoid rewriting idle snapshots.
        if changed {
            self.save_snapshot()?;
        }
        result
    }

    pub(super) fn sync_scope(
        &mut self,
        storage: &Storage,
        local_only: bool,
        recycle: impl Fn(&Path) -> Result<()>,
        mut report: impl FnMut(usize, usize, &str),
    ) {
        #[cfg(target_os = "macos")]
        let _ = local_only;
        self.paused = false;
        self.pending.clear();
        let mut current = None;
        let mut partial = false;
        let result = self.load_snapshot().and_then(|_guard| {
            #[cfg(target_os = "macos")]
            {
                self.check_root()?;
                let _ = std::fs::remove_file(self.local.join(".arcsync/provider-event"));
            }
            #[cfg(windows)]
            self.connect_drive(storage, self.drive_id)?;
            self.control.check()?;
            // Drain before examining any paths. Saves during this run stay queued.
            #[cfg(windows)]
            let scope = {
                let events = self
                    .connection
                    .as_ref()
                    .ok_or(super::DRIVE_BUSY)?
                    .changes(&self.local)?;
                if local_only && !self.initializing && self.review_message().is_none() {
                    if let Some(events) = events {
                        self.changed_files(events)?
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            #[cfg(not(windows))]
            let scope: Option<super::local::Tree> = None;
            let result = self.sync_locked(storage, scope, &mut current, &recycle, &mut report);
            partial = self.control.is_partial();
            #[cfg(target_os = "macos")]
            if result.is_ok() || result == Err(SyncError::Conflict) {
                self.update_catalog()?;
            }
            result
        });
        // Adding a domain can start an extension process. Release sync.lock first.
        #[cfg(target_os = "macos")]
        let result = result.and_then(|()| self.signal_domain());
        self.progress = None;
        if !partial || result.is_err() {
            self.last_attempt = Some(Instant::now());
        }
        self.control.rows.lock().unwrap().take();
        self.approved = None;
        self.decision = None;
        self.retryable = result.is_err_and(SyncError::retryable);
        self.failures = if self.retryable {
            self.failures.saturating_add(1)
        } else {
            0
        };
        self.paused = matches!(result, Err(SyncError::Paused | SyncError::Cancelled));
        if let Some(key) = &current
            && result.is_err()
        {
            let size = self.versions.get(key).map_or(0, |v| v.size);
            self.pending
                .entry(key.clone())
                .or_insert((size, Status::Pending))
                .1 = if self.paused {
                Status::Paused
            } else {
                Status::Failed
            };
        }
        if self.paused {
            for (_, state) in self.pending.values_mut() {
                *state = Status::Paused
            }
        }
        self.error = result
            .err()
            .filter(|e| *e != SyncError::Paused)
            .map(|error| match current {
                Some(key) => format!("{error} · {key}"),
                None => error.to_string(),
            });
    }
}
