use super::{Binding, NETWORK, RECYCLE, Result, run};
use crate::{cloud::Storage, workspace::Workspace};
use std::{path::Path, time::Instant};
use tokio::sync::watch;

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

pub struct SyncJob {
    binding: Binding,
    storage: Storage,
    local_check_only: bool,
}

impl SyncJob {
    pub fn run(mut self, report: impl FnMut(usize, usize, &str)) -> Binding {
        // A directory notification may come from our own journal or a
        // hydration. Don't list S3 or reset the timer on a clean local scan.
        #[cfg(windows)]
        if self.local_check_only && self.binding.drive_unchanged(&self.storage) {
            self.binding.progress = None;
            return self.binding;
        }
        self.binding.sync_with_progress(&self.storage, report);
        self.binding
    }
}

impl Workspace {
    pub fn begin_drive_check(&mut self, index: usize) -> Option<SyncJob> {
        let binding = self.entries.get(index)?.binding.as_ref()?;
        let now = Instant::now();
        if !binding.drive_due(now) {
            return None;
        }
        let local_check_only = binding.local_check_only(now);
        let mut job = self.begin_sync(index)?;
        job.local_check_only = local_check_only;
        Some(job)
    }

    pub fn begin_sync(&mut self, index: usize) -> Option<SyncJob> {
        let binding = self.entries.get(index)?.binding.as_ref()?;
        if binding.progress.is_some() {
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
            local_check_only: false,
        })
    }

    pub fn update_sync_progress(&mut self, index: usize, progress: SyncProgress) {
        if let Some(binding) = self.entries.get_mut(index).and_then(|e| e.binding.as_mut())
            && binding.progress.is_some()
        {
            binding.progress = Some(progress);
        }
    }

    pub fn finish_sync(&mut self, index: usize, mut result: Binding) {
        let entry = &mut self.entries[index];
        let binding = entry.binding.as_mut().unwrap();
        let initial_changed = binding.initial != result.initial;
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
    }
}

impl Binding {
    fn start_job(&mut self) -> Self {
        self.progress = Some(SyncProgress::default());
        self.error = None;
        // The file list stays visible while the worker owns the potentially large snapshot.
        let versions = std::mem::take(&mut self.versions);
        Self {
            versions,
            ..self.clone()
        }
    }

    fn fail(&mut self, message: &str) {
        self.retryable = false;
        self.error = Some(message.to_owned());
    }

    pub(super) fn sync_with_progress(
        &mut self,
        storage: &Storage,
        report: impl FnMut(usize, usize, &str),
    ) {
        self.sync_with_recycle(
            storage,
            |path| trash::delete(path).map_err(|_| RECYCLE),
            report,
        );
    }

    pub(super) fn sync_with_recycle(
        &mut self,
        storage: &Storage,
        recycle: impl Fn(&Path) -> Result<()>,
        mut report: impl FnMut(usize, usize, &str),
    ) {
        let mut current = None;
        let mut changed = false;
        let result = self.load_snapshot().and_then(|_| {
            #[cfg(windows)]
            if let Some(id) = self.drive_id {
                self.connect_drive(storage, id)?;
            }
            let result = run(storage, async |op| {
                self.transfer(&op, &mut current, &recycle, &mut report, &mut changed)
                    .await
            });
            // Preserve partial results on failure, but avoid rewriting idle snapshots.
            if changed {
                self.save_snapshot()?;
            }
            result
        });
        self.progress = None;
        self.last_attempt = Some(Instant::now());
        self.retryable =
            result == Err(NETWORK) || (self.is_drive() && result == Err(super::DRIVE_BUSY));
        self.error = result.err().map(|error| match current {
            Some(key) => format!("{error} · {key}"),
            None => error.to_owned(),
        });
    }
}
