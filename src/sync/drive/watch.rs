//! ReadDirectoryChangesW runs asynchronously on notify's Windows worker.
//! Never open a file, block on the network, or call CFAPI from the callback.
use super::*;
use notify::{
    Config, Event, EventKind, ReadDirectoryChangesWatcher, RecursiveMode, Watcher,
    event::ModifyKind,
};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Pending {
    // true if a name was added, removed or renamed, rather than just modified.
    paths: BTreeMap<String, bool>,
    rescan: bool,
    failed: bool,
}

impl Pending {
    fn record(&mut self, root: &Path, result: notify::Result<Event>) {
        let Ok(event) = result else {
            self.failed = true;
            return;
        };
        if event.need_rescan() || event.paths.is_empty() {
            self.rescan = true;
        }
        if self.rescan || self.failed {
            return;
        }
        let structural =
            !matches!(event.kind, EventKind::Modify(kind) if !matches!(kind, ModifyKind::Name(_)));
        for path in &event.paths {
            let Some(relative) = path.strip_prefix(root).ok().and_then(Path::to_str) else {
                self.rescan = true;
                return;
            };
            let key = relative.replace('\\', "/");
            if snapshot::reserved(&key) {
                continue;
            }
            if key.split('/').any(local::is_ignore)
                || !key.split('/').all(valid_component)
                || self.paths.len() >= 4096
            {
                self.rescan = true;
                return;
            }
            *self.paths.entry(key).or_default() |= structural;
        }
    }
}

pub(super) struct Watch {
    _watch: ReadDirectoryChangesWatcher,
    pending: Arc<Mutex<Pending>>,
}

impl Watch {
    pub(super) fn start(root: &Path) -> notify::Result<Self> {
        let pending = Arc::new(Mutex::new(Pending::default()));
        let queue = pending.clone();
        let base = root.to_owned();
        let mut watcher = ReadDirectoryChangesWatcher::new(
            move |event| queue.lock().unwrap().record(&base, event),
            Config::default().with_windows_extended_information(false),
        )?;
        watcher.watch(root, RecursiveMode::Recursive)?;
        Ok(Self {
            _watch: watcher,
            pending,
        })
    }

    pub(super) fn modified(&self) -> bool {
        let changes = self.pending.lock().unwrap();
        changes.rescan || changes.failed || !changes.paths.is_empty()
    }

    pub(super) fn take(&self) -> Result<Option<BTreeMap<String, bool>>> {
        let mut queue = self.pending.lock().unwrap();
        if queue.failed {
            return Err(DRIVE_BUSY);
        }
        let batch = std::mem::take(&mut *queue);
        Ok((!batch.rescan).then_some(batch.paths))
    }
}

impl Binding {
    // Only touch notified files and their ancestors. A removed source might
    // be half a rename, so reconcile the complete namespace before deleting.
    pub(in crate::sync) fn changed_files(
        &self,
        paths: BTreeMap<String, bool>,
    ) -> Result<Option<local::Tree>> {
        let mut tree = local::Tree::default();
        tree.rules.load(&self.local, "", self.repo, None)?;
        if !tree.rules.deferred.is_empty() {
            return Ok(None);
        }
        let mut loaded = BTreeSet::new();
        'events: for (key, structural) in paths {
            self.control.check()?;
            let path = self.local.join(&key);
            for (i, _) in key.match_indices('/') {
                let parent = self.local.join(&key[..i]);
                let excluded = tree.rules.matches(&key[..i], true);
                let meta = match fs::symlink_metadata(&parent) {
                    Ok(meta) if meta.is_dir() => meta,
                    _ if excluded => continue 'events,
                    _ => return Ok(None),
                };
                tree.check_exclusion(&key[..i], &meta, excluded);
                if excluded {
                    // Never stat a descendant through an unchecked excluded parent.
                    if structural {
                        return Ok(None);
                    }
                    continue 'events;
                }
                if local::is_link(&meta) && !placeholder(&parent)? {
                    return Ok(None);
                }
                let dir = &key[..=i];
                if loaded.insert(dir.to_owned()) {
                    tree.rules.load(&self.local, dir, self.repo, None)?;
                    if !tree.rules.deferred.is_empty() {
                        return Ok(None);
                    }
                }
            }
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let prefix = format!("{key}/");
                    if self.versions.contains_key(&key)
                        || self
                            .versions
                            .range(prefix.clone()..)
                            .next()
                            .is_some_and(|(k, _)| k.starts_with(&prefix))
                    {
                        return Ok(None);
                    }
                    continue;
                }
                Err(_) => return Err(DRIVE_BUSY),
            };
            let excluded = tree.rules.matches(&key, meta.is_dir());
            tree.check_exclusion(&key, &meta, excluded);
            if excluded {
                if structural && (meta.is_dir() || local::is_link(&meta)) {
                    return Ok(None);
                }
                continue;
            }
            if meta.is_dir() {
                if structural || (local::is_link(&meta) && !placeholder(&path)?) {
                    return Ok(None);
                }
                continue;
            }
            if !meta.is_file() {
                return Err(UNSAFE);
            }
            let file = attributes(&path)?;
            if let Some(p) = inspect(&file)?
                && p.clean
                && p.identity.key == key
                && self.versions.get(&key).is_some_and(|v| {
                    v.etag == p.identity.etag
                        && v.size == meta.len()
                        && v.digest == p.identity.digest
                        && self.tracks.get(&key).is_some_and(|t| {
                            t.pending.is_empty()
                                && t.base
                                    .as_ref()
                                    .is_some_and(|h| h.step.rev == p.identity.rev)
                        })
                })
            {
                continue;
            }
            // A short name or case alias must never become a second object key.
            if path.canonicalize().as_ref().ok() != Some(&path) {
                return Ok(None);
            }
            tree.files.insert(key);
        }
        Ok(Some(tree))
    }
}

#[test]
fn event_batch_coalesces_saves_and_preserves_renames() {
    use notify::event::{Flag, RenameMode};
    let root = Path::new(r"C:\sync");
    let mut changes = Pending::default();
    for name in ["a.txt", "a.txt", r".arcsync\versions.json"] {
        changes.record(
            root,
            Ok(Event::new(EventKind::Modify(ModifyKind::Any)).add_path(root.join(name))),
        );
    }
    changes.record(
        root,
        Ok(
            Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
                .add_path(root.join("a.txt"))
                .add_path(root.join("b.txt")),
        ),
    );
    assert_eq!(
        changes.paths,
        BTreeMap::from([("a.txt".into(), true), ("b.txt".into(), true)])
    );
    changes.record(
        root,
        Ok(Event::new(EventKind::Other).set_flag(Flag::Rescan)),
    );
    assert!(changes.rescan);
}

#[test]
fn changing_an_ignore_file_rescans_existing_siblings() {
    let root = Path::new(r"C:\sync");
    for name in [".ignore", r"nested\.IGNORE"] {
        let mut changes = Pending::default();
        changes.record(
            root,
            Ok(Event::new(EventKind::Modify(ModifyKind::Any)).add_path(root.join(name))),
        );
        assert!(changes.rescan);
    }
}

#[test]
fn native_watch_reports_nested_file_and_filters_journal() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    fs::create_dir(root.join("子目录")).unwrap();
    fs::create_dir(root.join(snapshot::DIR)).unwrap();
    let watch = Watch::start(&root).unwrap();
    fs::write(root.join(snapshot::DIR).join("versions.json"), b"journal").unwrap();
    fs::write(root.join("子目录").join("测试.txt"), b"new").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
    loop {
        let events = watch.take().unwrap().expect("unexpected rescan");
        assert!(events.keys().all(|key| !snapshot::reserved(key)));
        if events.contains_key("子目录/测试.txt") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "missing change notification"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}
