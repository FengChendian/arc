use super::*;
use crate::sync::drive::directory_id;
use std::os::windows::ffi::OsStrExt;
use windows_sys::Win32::Storage::CloudFilters::CfUnregisterSyncRoot;

fn wait_until(mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(
            start.elapsed() < Duration::from_secs(4),
            "missing change notification"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub(super) struct Root(pub(super) tempfile::TempDir);
impl Root {
    pub(super) fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }
    pub(super) fn path(&self) -> &Path {
        self.0.path()
    }
}
impl Drop for Root {
    fn drop(&mut self) {
        let path: Vec<_> = self.0.path().as_os_str().encode_wide().chain([0]).collect();
        unsafe {
            CfUnregisterSyncRoot(path.as_ptr());
        }
    }
}

#[test]
fn drive_is_persistent_and_never_runs_as_an_ordinary_binding() {
    let dir = tempfile::tempdir().unwrap();
    let (storage, _rx) = server(vec![(OK, object("docs/a", "new", 1))]);
    let binding = Binding::prepare(&storage, "docs", dir.path(), &[]).unwrap();
    let mut ordinary = serde_json::to_value(&binding).unwrap();
    ordinary.as_object_mut().unwrap().remove("drive_id");
    assert!(serde_json::from_value::<Binding>(ordinary).is_err());
    let id = binding.drive_id;
    let config = tempfile::tempdir().unwrap();
    let path = config.path().join("settings.json");
    let mut workspace = Workspace::load(Some(path.clone()));
    let i = workspace.entries.len();
    workspace
        .add_entry(Kind::Project, "drive", "", Some(binding))
        .unwrap();
    drop(workspace);
    let mut workspace = Workspace::load(Some(path.clone()));
    assert_eq!(workspace.entries[i].binding.as_ref().unwrap().drive_id, id);
    assert_eq!(workspace.drives_due(), [i]);
    assert_eq!(
        workspace.entries[i].binding.as_ref().unwrap().schedule,
        SyncSchedule::NEW
    );
    let schedule = AUTOMATIC.with_minutes("17").unwrap();
    assert!(workspace.set_schedule(i, schedule));
    drop(workspace);
    let mut workspace = Workspace::load(Some(path.clone()));
    assert_eq!(
        workspace.entries[i].binding.as_ref().unwrap().schedule,
        schedule
    );
    let disabled = SyncSchedule {
        enabled: false,
        ..schedule
    };
    assert!(workspace.set_schedule(i, disabled));
    drop(workspace);
    let workspace = Workspace::load(Some(path));
    assert_eq!(
        workspace.entries[i].binding.as_ref().unwrap().schedule,
        disabled
    );
    assert_eq!(workspace.drives_due(), [i]);
}

// Incremental saves may probe the rule journals of their ancestors, but
// must never enumerate the entire project or unrelated journal directories.
fn assert_rule_probes_only(requests: &[String], dirs: &[&str]) {
    for request in requests.iter().filter(|r| r.contains("list-type")) {
        let target = request.split_whitespace().nth(1).unwrap();
        let url = url::Url::parse(&format!("http://localhost{target}")).unwrap();
        assert!(url.query_pairs().any(|(k, v)| k == "delimiter" && v == "/"));
        let (_, prefix) = url.query_pairs().find(|(k, _)| k == "prefix").unwrap();
        assert!(
            dirs.iter().any(|dir| [".i", ".I"]
                .iter()
                .any(|suffix| prefix == format!("docs/.arcsync/history/{dir}{suffix}"))),
            "{prefix}"
        );
    }
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn disabled_drive_checks_skip_journal_notifications_but_upload_local_saves() {
    let (s, bucket) = seeded(&[("a.txt", "hello")]);
    let (dir, b) = join(&s);
    let config = tempfile::tempdir().unwrap();
    let mut w = Workspace::load(Some(config.path().join("ws.json")));
    w.storage.push(s);
    let i = w.entries.len();
    let last = b.last_attempt;
    let rows = b.files();
    w.add_entry(Kind::Library, "drive", "", Some(b)).unwrap();
    w.entries[i].files = rows;
    bucket.lock().unwrap().requests.clear();
    fs::write(dir.path().join(".arcsync/changed"), "journal").unwrap();
    std::thread::sleep(Duration::from_millis(100));
    for _ in 0..8 {
        let Some(job) = w.begin_drive_check(i) else {
            break;
        };
        w.finish_sync(i, job.run(|_, _, _| {}));
    }
    assert!(bucket.lock().unwrap().requests.is_empty());
    // Establish the new name with a full namespace check. Subsequent edits
    // still use the incremental path.
    fs::write(dir.path().join("saved.txt"), "initial").unwrap();
    wait_until(|| w.drives_due() == [i]);
    let result = w.begin_drive_check(i).unwrap().run(|_, _, _| {});
    assert_eq!(result.error, None);
    assert_ne!(result.last_attempt, last);
    let last = result.last_attempt;
    w.finish_sync(i, result);
    bucket.lock().unwrap().requests.clear();
    for content in ["saved", "edited"] {
        fs::write(dir.path().join("saved.txt"), content).unwrap();
        wait_until(|| w.drives_due() == [i]);
        let job = w.begin_drive_check(i).unwrap();
        let result = job.run(|processed, total, path| {
            w.update_sync_progress(
                i,
                SyncProgress {
                    processed,
                    total,
                    path: path.into(),
                },
            );
            assert_eq!(w.entries[i].files[0].path, "a.txt");
            assert_eq!(w.entries[i].files[1].status, Status::Syncing);
        });
        assert_eq!(result.error, None);
        assert_eq!(result.last_attempt, last);
        assert!(result.versions.contains_key("a.txt"));
        assert_eq!(
            bucket.lock().unwrap().objects["docs/saved.txt"],
            content.as_bytes()
        );
        w.finish_sync(i, result);
    }
    assert_rule_probes_only(&bucket.lock().unwrap().requests, &[""]);
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn hydrate_on_read_then_upload_and_invalidate() {
    let (s, bucket) = seeded(&[("sub/a.txt", "hello")]);
    let (dir, mut b) = join(&s);
    let (peer, mut other) = join(&s);
    bucket.lock().unwrap().requests.clear();
    let path = dir.path().join("sub/a.txt");
    assert!(crate::sync::drive::placeholder(&path).unwrap());
    assert_eq!(fs::read(&path).unwrap(), b"hello");
    assert!(
        bucket
            .lock()
            .unwrap()
            .requests
            .iter()
            .any(|r| r.starts_with("GET /shared/docs/sub/a.txt ") && r.contains("if-match"))
    );
    fs::write(&path, "edited").unwrap();
    b.sync(&s);
    assert_eq!(b.error, None);
    other.sync(&s);
    assert_eq!(other.error, None);
    fs::write(peer.path().join("sub/a.txt"), "changed").unwrap();
    other.sync(&s);
    assert_eq!(other.error, None);
    b.sync(&s);
    assert_eq!(b.error, None);
    assert_eq!(fs::read(path).unwrap(), b"changed");
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn require_sync_if_etag_and_size_changed_before_open() {
    let (s, _bucket) = seeded(&[("a.txt", "old")]);
    let (dir, mut b) = join(&s);
    let (peer, mut other) = join(&s);
    fs::write(peer.path().join("a.txt"), "new bytes").unwrap();
    other.sync(&s);
    assert_eq!(other.error, None);
    let path = dir.path().join("a.txt");
    assert!(fs::read(&path).is_err());
    b.sync(&s);
    assert_eq!(b.error, None);
    assert_eq!(fs::read(path).unwrap(), b"new bytes");
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn replace_via_temporary_file_then_delete_and_recreate() {
    let (s, bucket) = seeded(&[("a.txt", "old")]);
    let (dir, mut b) = join(&s);
    let path = dir.path().join("a.txt");
    let mut tmp = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
    tmp.write_all(b"edited").unwrap();
    drop(tmp.persist(&path).unwrap());
    b.sync(&s);
    assert_eq!(b.error, None);
    assert!(crate::sync::drive::placeholder(&path).unwrap());
    assert_eq!(bucket.lock().unwrap().objects["docs/a.txt"], b"edited");
    fs::remove_file(&path).unwrap();
    b.sync(&s);
    assert!(b.approve_deletes());
    b.sync(&s);
    assert_eq!(b.error, None);
    let deleted = b.tracks["a.txt"].tip().unwrap().rev;
    assert!(!bucket.lock().unwrap().objects.contains_key("docs/a.txt"));
    fs::write(&path, "again").unwrap();
    b.sync(&s);
    assert_eq!(b.error, None);
    assert_eq!(b.tracks["a.txt"].tip().unwrap().parents, [deleted]);
    assert!(crate::sync::drive::placeholder(&path).unwrap());
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn new_local_file_then_concurrent_remote_edit_is_not_overwritten() {
    let (s, bucket) = seeded(&[]);
    let (dir, mut b) = join(&s);
    let (peer, mut other) = join(&s);
    let path = dir.path().join("new.txt");
    fs::write(&path, "first").unwrap();
    fs::write(peer.path().join("new.txt"), "remote").unwrap();
    other.sync(&s);
    b.sync(&s);
    assert_eq!(b.issues().len(), 1);
    assert_eq!(fs::read(&path).unwrap(), b"first");
    let old = b.resolution("new.txt", Choice::Local).unwrap();
    fs::write(peer.path().join("new.txt"), "concurrent").unwrap();
    other.sync(&s);
    assert!(b.choose(old));
    b.sync(&s);
    assert_eq!(
        bucket.lock().unwrap().objects["docs/new.txt"],
        b"concurrent"
    );
    let mut b: Binding = serde_json::from_value(serde_json::to_value(b).unwrap()).unwrap();
    drop(b.load_snapshot().unwrap());
    assert!(b.choose(b.resolution("new.txt", Choice::Local).unwrap()));
    b.sync(&s);
    assert_eq!(b.error, None);
    assert_eq!(bucket.lock().unwrap().objects["docs/new.txt"], b"first");
    assert_eq!(b.tracks["new.txt"].tip().unwrap().parents.len(), 2);
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn remove_online_only_file_when_remote_deleted_without_downloading() {
    let (s, bucket) = seeded(&[("a.txt", "cold")]);
    let (dir, mut b) = join(&s);
    let (peer, mut other) = join(&s);
    fs::remove_file(peer.path().join("a.txt")).unwrap();
    other.sync(&s);
    assert!(other.approve_deletes());
    other.sync(&s);
    assert_eq!(other.error, None);
    bucket.lock().unwrap().requests.clear();
    b.sync(&s);
    assert!(b.approve_deletes());
    b.sync_with_recycle(&s, |_| panic!("must not hydrate"), |_, _, _| {});
    assert_eq!(b.error, None);
    assert!(!dir.path().join("a.txt").exists());
    assert!(
        !bucket
            .lock()
            .unwrap()
            .requests
            .iter()
            .any(|r| r.starts_with("GET /shared/docs/a.txt "))
    );
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn remote_delete_recycles_a_downloaded_file() {
    let (s, _bucket) = seeded(&[("a.txt", "hello")]);
    let (dir, mut b) = join(&s);
    let (peer, mut other) = join(&s);
    assert_eq!(fs::read(dir.path().join("a.txt")).unwrap(), b"hello");
    fs::remove_file(peer.path().join("a.txt")).unwrap();
    other.sync(&s);
    assert!(other.approve_deletes());
    other.sync(&s);
    b.sync(&s);
    assert!(b.approve_deletes());
    let bin = tempfile::tempdir().unwrap();
    let backup = bin.path().join("backup");
    b.sync_with_recycle(
        &s,
        |p| fs::rename(p, &backup).map_err(|_| RECYCLE),
        |_, _, _| {},
    );
    assert_eq!(b.error, None);
    assert_eq!(fs::read(backup).unwrap(), b"hello");
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn rename_cold_placeholder_copies_before_deleting_the_source() {
    let (s, bucket) = seeded(&[("a.txt", "hello")]);
    let (dir, mut b) = join(&s);
    let path = dir.path().join("b.txt");
    let original = b.tracks["a.txt"].base.clone().unwrap();
    bucket.lock().unwrap().requests.clear();
    fs::rename(dir.path().join("a.txt"), &path).unwrap();
    b.sync(&s);
    assert_eq!(b.error, None);
    let state = bucket.lock().unwrap();
    assert!(
        state
            .requests
            .iter()
            .all(|r| !r.starts_with("GET /shared/docs/a.txt ")
                && !r.starts_with("GET /shared/docs/b.txt "))
    );
    assert!(
        state
            .requests
            .iter()
            .any(|r| r.starts_with("PUT /shared/docs/b.txt ")
                && r.contains("x-amz-copy-source-if-match"))
    );
    assert_eq!(
        b.tracks["b.txt"].base.as_ref().unwrap().step.parents,
        [original.step.rev]
    );
    assert_eq!(state.objects["docs/b.txt"], b"hello");
    assert!(!state.objects.contains_key("docs/a.txt"));
    assert_eq!(
        state
            .writes
            .iter()
            .filter(|p| !p.contains(".arcsync"))
            .cloned()
            .collect::<Vec<_>>(),
        ["docs/b.txt", "docs/a.txt"]
    );
    drop(state);
    assert_eq!(fs::read(path).unwrap(), b"hello");
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn hydration_transfers_multiple_aligned_blocks_and_a_short_tail() {
    let data = "0123456789abcdef".repeat(132_000) + "end";
    let (s, _bucket) = seeded(&[("big", &data)]);
    let (dir, _b) = join(&s);
    assert_eq!(fs::read(dir.path().join("big")).unwrap(), data.as_bytes());
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn failed_conditional_read_does_not_publish_bytes_and_can_retry() {
    let (s, bucket) = seeded(&[("file", "hello")]);
    let (dir, mut b) = join(&s);
    bucket.lock().unwrap().fail = Some("GET /shared/docs/file".into());
    let path = dir.path().join("file");
    assert!(
        fs::read(&path).is_err(),
        "{:?}",
        bucket
            .lock()
            .unwrap()
            .requests
            .iter()
            .map(|s| s.split(" HTTP").next())
            .collect::<Vec<_>>()
    );
    bucket.lock().unwrap().fail = None;
    assert!(
        bucket
            .lock()
            .unwrap()
            .requests
            .last()
            .unwrap()
            .contains("if-match")
    );
    b.sync(&s);
    assert_eq!(b.error, None);
    assert_eq!(fs::read(path).unwrap(), b"hello");
}

#[test]
fn detach_removes_only_the_target_while_other_jobs_are_running() {
    let config = tempfile::tempdir().unwrap();
    let file = config.path().join("workspace.json");
    let mut w = Workspace::load(Some(file.clone()));
    let first = w.entries.len();
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let (storage, bucket) = seeded(&[]);
    for (name, dir) in ["first", "second"].into_iter().zip(&dirs) {
        let b = Binding::prepare(&storage, "docs", dir.path(), &[]).unwrap();
        w.add_entry(Kind::Project, name, "", Some(b)).unwrap();
    }
    let id = w.entries[first + 1].binding.as_ref().unwrap().drive_id;
    bucket.lock().unwrap().requests.clear();
    let a = w.begin_detach(first).unwrap();
    let b = w.begin_detach(first + 1).unwrap();
    assert!(w.finish_sync(first, a.run(|_, _, _| {})));
    assert_eq!(w.binding_index(id), Some(first));
    assert_eq!(w.entries[first].name, "second");
    assert!(w.finish_sync(w.binding_index(id).unwrap(), b.run(|_, _, _| {})));
    assert_eq!(w.entries.len(), first);
    drop(w);
    assert_eq!(Workspace::load(Some(file)).entries.len(), first);
    assert!(bucket.lock().unwrap().requests.is_empty());
}

#[test]
fn interrupted_detach_can_only_retry_after_reopening() {
    let config = tempfile::tempdir().unwrap();
    let file = config.path().join("workspace.json");
    let saved = config.path().join("saved.json");
    let mut w = Workspace::load(Some(file.clone()));
    let i = w.entries.len();
    let dir = tempfile::tempdir().unwrap();
    let (storage, bucket) = seeded(&[]);
    let b = Binding::prepare(&storage, "docs", dir.path(), &[]).unwrap();
    w.add_entry(Kind::Project, "drive", "", Some(b)).unwrap();
    bucket.lock().unwrap().requests.clear();
    let result = w.begin_detach(i).unwrap().run(|_, _, _| {});
    assert_eq!(result.error, None);
    fs::rename(&file, &saved).unwrap();
    fs::create_dir(&file).unwrap();
    assert!(!w.finish_sync(i, result));
    assert_eq!(w.entries[i].name, "drive");
    assert!(w.entries[i].binding.as_ref().unwrap().paused);
    drop(w);
    let mut w = Workspace::load(Some(saved));
    w.storage.push(storage);
    assert!(w.drives_due().is_empty());
    assert!(w.begin_sync(i).is_none());
    let guard = w.entries[i]
        .binding
        .as_ref()
        .unwrap()
        .lock_directory(true)
        .unwrap();
    let blocked = w.begin_detach(i).unwrap().run(|_, _, _| {});
    assert!(!w.finish_sync(i, blocked));
    assert!(w.begin_sync(i).is_none());
    drop(guard);
    let retry = w.begin_detach(i).unwrap().run(|_, _, _| {});
    assert!(w.finish_sync(i, retry));
    assert!(bucket.lock().unwrap().requests.is_empty());
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn detach_keeps_local_data_without_downloading_online_files() {
    let (storage, bucket) = seeded(&[("sub/a", "hello"), ("sub/b", "online")]);
    let (dir, b) = join(&storage);
    let path = dir.path().join("sub/a");
    assert_eq!(fs::read(&path).unwrap(), b"hello");
    fs::write(dir.path().join("local"), b"unsynced").unwrap();
    assert!(crate::sync::drive::directory_synced(
        &dir.path().join("sub")
    ));
    let config = tempfile::tempdir().unwrap();
    let file = config.path().join("workspace.json");
    let mut w = Workspace::load(Some(file.clone()));
    let i = w.entries.len();
    w.add_entry(Kind::Project, "drive", "", Some(b)).unwrap();
    bucket.lock().unwrap().requests.clear();
    let result = w
        .begin_detach(i)
        .unwrap()
        .run(|_, _, _| panic!("unexpected transfer"));
    assert_eq!(result.error, None);
    assert!(w.finish_sync(i, result));
    assert_eq!(w.entries.len(), i);
    assert!(w.validate_name(Kind::Project, "drive").is_ok());
    drop(w);
    assert_eq!(Workspace::load(Some(file)).entries.len(), i);
    assert!(bucket.lock().unwrap().requests.is_empty());
    assert!(!dir.path().join("sub/b").try_exists().unwrap());
    assert_eq!(fs::read(dir.path().join("local")).unwrap(), b"unsynced");
    assert!(!dir.path().join(".arcsync/versions.json").exists());
    assert!(!crate::sync::drive::placeholder(&path).unwrap());
    assert!(!crate::sync::drive::directory_synced(
        &dir.path().join("sub")
    ));
    assert_eq!(fs::read(path).unwrap(), b"hello");
    assert!(crate::sync::drive::validate_root(dir.0.path()).is_ok());
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn drive_caches_hydrated_bytes_and_skips_identical_saves() {
    let (s, bucket) = seeded(&[("a.txt", "hello")]);
    let (dir, mut b) = join(&s);
    let path = dir.path().join("a.txt");
    let digest = b.versions["a.txt"].digest.clone();
    assert_eq!(hash(&path).unwrap(), digest);
    let saved = fs::metadata(&path).unwrap().modified().unwrap();
    bucket.lock().unwrap().writes.clear();
    fs::write(&path, "hello").unwrap();
    b.sync(&s);
    assert_eq!(b.error, None);
    assert!(bucket.lock().unwrap().writes.is_empty());
    fs::write(&path, "other").unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(saved)
        .unwrap();
    b.sync(&s);
    assert_eq!(b.error, None);
    assert_ne!(b.versions["a.txt"].digest, digest);
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn concurrent_cloud_edit_survives_local_deletion() {
    let (s, bucket) = seeded(&[("a", "old")]);
    let (dir, mut b) = join(&s);
    let (peer, mut other) = join(&s);
    fs::remove_file(dir.path().join("a")).unwrap();
    fs::write(peer.path().join("a"), "modified").unwrap();
    other.sync(&s);
    b.sync(&s);
    assert_eq!(b.issues().len(), 1);
    assert_eq!(bucket.lock().unwrap().objects["docs/a"], b"modified");
    assert!(b.choose(b.resolution("a", Choice::Cloud).unwrap()));
    b.sync(&s);
    assert_eq!(b.error, None);
    assert_eq!(fs::read(dir.path().join("a")).unwrap(), b"modified");
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn nested_atomic_save_checks_only_its_remote_version_and_preserves_conflict() {
    let (s, bucket) = seeded(&[("sub/a.txt", "old")]);
    let (dir, mut b) = join(&s);
    b.connection.take();
    b.sync(&s);
    assert_eq!(b.error, None);
    let (peer, mut other) = join(&s);
    fs::write(peer.path().join("sub/a.txt"), "remote").unwrap();
    other.sync(&s);
    let path = dir.path().join("sub/a.txt");
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap()).unwrap();
    tmp.write_all(b"local edit").unwrap();
    drop(tmp.persist(&path).unwrap());
    wait_until(|| b.drive_due(Instant::now()));
    std::thread::sleep(Duration::from_millis(80));
    bucket.lock().unwrap().requests.clear();
    b.sync_scope(&s, true, |_| Err(RECYCLE), |_, _, _| {});
    assert_eq!(b.issues().len(), 1);
    assert_eq!(fs::read(path).unwrap(), b"local edit");
    assert_rule_probes_only(&bucket.lock().unwrap().requests, &["", "sub/"]);
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn rename_case_round_trip_preserves_history_and_peer_placeholder() {
    let (s, bucket) = seeded(&[("a.txt", "hello")]);
    let (dir, mut b) = join(&s);
    let (other, mut peer) = join(&s);
    let initial = b.tracks["a.txt"].base.clone().unwrap();
    for (src, dest) in [
        ("a.txt", "A.TXT"),
        ("A.TXT", "a.txt"),
        ("a.txt", "final.txt"),
    ] {
        bucket.lock().unwrap().requests.clear();
        let prev = b.tracks[src].base.as_ref().unwrap().step.rev;
        fs::rename(dir.path().join(src), dir.path().join(dest)).unwrap();
        b.sync(&s);
        assert_eq!(b.error, None, "local {src} -> {dest}");
        peer.sync(&s);
        assert_eq!(peer.error, None, "peer {src} -> {dest}");
        assert!(local::exists_exact(&other.path().join(dest)).unwrap());
        assert!(!local::exists_exact(&other.path().join(src)).unwrap());
        let current = &peer.tracks[dest];
        assert!(current.seen.contains(&initial.step.rev.to_string()));
        assert_eq!(
            current.base.as_ref().unwrap().step.parents.last(),
            Some(&prev)
        );
        let state = bucket.lock().unwrap();
        assert!(!state.objects.contains_key(&format!("docs/{src}")));
        assert_eq!(state.objects[&format!("docs/{dest}")], b"hello");
        assert_eq!(
            state
                .requests
                .iter()
                .filter(|r| r.contains("x-amz-copy-source-if-match"))
                .count(),
            1
        );
        assert!(
            state
                .requests
                .iter()
                .all(|r| !r.starts_with(&format!("GET /shared/docs/{src} "))
                    && !r.starts_with(&format!("GET /shared/docs/{dest} ")))
        );
    }
    assert_eq!(fs::read(other.path().join("final.txt")).unwrap(), b"hello");
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn rename_with_edits_keeps_local_changes_and_peer_history() {
    let (s, bucket) = seeded(&[("draft.txt", "first")]);
    let (dir, mut b) = join(&s);
    let (other, mut peer) = join(&s);
    let original = b.tracks["draft.txt"].base.as_ref().unwrap().step.rev;
    let old = dir.path().join("draft.txt");
    assert_eq!(fs::read(&old).unwrap(), b"first");
    let new = dir.path().join("Draft.txt");
    fs::rename(&old, &new).unwrap();
    fs::write(&new, "other").unwrap();
    b.sync(&s);
    assert_eq!(b.error, None);
    assert_eq!(bucket.lock().unwrap().objects["docs/Draft.txt"], b"other");
    fs::write(&new, "third").unwrap();
    b.sync(&s);
    assert_eq!(b.error, None);
    peer.sync(&s);
    assert_eq!(peer.error, None);
    assert!(
        peer.tracks["Draft.txt"]
            .seen
            .contains(&original.to_string())
    );
    assert_eq!(fs::read(other.path().join("Draft.txt")).unwrap(), b"third");
    bucket.lock().unwrap().requests.clear();
    fs::rename(new, dir.path().join("final")).unwrap();
    b.sync(&s);
    assert_eq!(b.error, None);
    let state = bucket.lock().unwrap();
    assert_eq!(state.objects["docs/final"], b"third");
    assert!(
        state
            .requests
            .iter()
            .any(|r| r.contains("x-amz-copy-source-if-match"))
    );
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn rename_copy_failure_keeps_source() {
    let (s, bucket) = seeded(&[("old", "hello")]);
    let (dir, mut b) = join(&s);
    fs::rename(dir.path().join("old"), dir.path().join("OLD")).unwrap();
    {
        let mut state = bucket.lock().unwrap();
        state.requests.clear();
        state.fail = Some("PUT /shared/docs/OLD ".into());
    }
    b.sync(&s);
    assert!(b.error.is_some());
    let state = bucket.lock().unwrap();
    assert_eq!(state.objects["docs/old"], b"hello");
    assert!(!state.objects.contains_key("docs/OLD"));
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn rename_lost_commit_recovers_without_downloading() {
    let (s, bucket) = seeded(&[("old", "hello")]);
    let (dir, mut b) = join(&s);
    fs::rename(dir.path().join("old"), dir.path().join("OLD")).unwrap();
    {
        let mut state = bucket.lock().unwrap();
        state.requests.clear();
        state.fail_commit = true;
    }
    b.sync(&s);
    assert!(b.error.is_some());
    assert_eq!(bucket.lock().unwrap().objects["docs/old"], b"hello");
    b.sync(&s);
    assert_eq!(b.error, None);
    let state = bucket.lock().unwrap();
    assert!(!state.objects.contains_key("docs/old"));
    assert_eq!(state.objects["docs/OLD"], b"hello");
    assert!(state.requests.iter().all(
        |r| !r.starts_with("GET /shared/docs/old ") && !r.starts_with("GET /shared/docs/OLD ")
    ));
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn rename_offline_peer_follows_intermediate_names() {
    let (s, bucket) = seeded(&[("report", "one")]);
    let (dir, mut b) = join(&s);
    let (other, mut peer) = join(&s);
    bucket.lock().unwrap().requests.clear();
    for (old, new) in [("report", "draft"), ("draft", "REPORT")] {
        fs::rename(dir.path().join(old), dir.path().join(new)).unwrap();
        b.sync(&s);
        assert_eq!(b.error, None);
    }
    peer.sync(&s);
    assert_eq!(peer.error, None);
    assert!(local::exists_exact(&other.path().join("REPORT")).unwrap());
    assert!(!local::exists_exact(&other.path().join("report")).unwrap());
    let state = bucket.lock().unwrap();
    assert!(
        !state
            .requests
            .iter()
            .any(|r| r.starts_with("GET /shared/docs/report ")
                || r.starts_with("GET /shared/docs/draft "))
    );
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn folder_rename_copies_subtree_and_changes_only_parent_case() {
    let (s, bucket) = seeded(&[
        ("base/Docs/cold", "cold"),
        ("base/Docs/nested/warm", "warm"),
        ("base/Docs/empty/", ""),
        ("base/Docs/three", "third"),
        ("base/Docs/four", "last"),
    ]);
    let (dir, mut b) = join(&s);
    let (other, mut peer) = join(&s);
    for root in [&dir, &other] {
        assert_eq!(
            fs::read(root.path().join("base/Docs/nested/warm")).unwrap(),
            b"warm"
        );
    }
    for (src, dest) in [("Docs", "DOCS"), ("DOCS", "Renamed"), ("Renamed", "Docs")] {
        bucket.lock().unwrap().requests.clear();
        let old = format!("base/{src}");
        let new = format!("base/{dest}");
        let prev = b.tracks[&format!("{old}/cold")]
            .base
            .as_ref()
            .unwrap()
            .step
            .rev;
        fs::rename(dir.path().join(&old), dir.path().join(&new)).unwrap();
        b.sync(&s);
        assert_eq!(b.error, None, "local {old} -> {new}");
        peer.sync(&s);
        assert_eq!(peer.error, None, "peer {old} -> {new}");
        for root in [&dir, &other] {
            assert!(local::exists_exact(&root.path().join(&new)).unwrap());
            assert!(!local::exists_exact(&root.path().join(&old)).unwrap());
            assert!(root.path().join(&new).join("empty").is_dir());
            assert_eq!(
                fs::read(root.path().join(&new).join("nested/warm")).unwrap(),
                b"warm"
            );
        }
        assert_eq!(
            peer.tracks[&format!("{new}/cold")]
                .base
                .as_ref()
                .unwrap()
                .step
                .parents
                .last(),
            Some(&prev)
        );
        let state = bucket.lock().unwrap();
        assert!(
            !state
                .objects
                .keys()
                .any(|k| k.starts_with(&format!("docs/{old}/")))
        );
        assert_eq!(state.objects[&format!("docs/{new}/cold")], b"cold");
        assert_eq!(state.objects[&format!("docs/{new}/nested/warm")], b"warm");
        assert!(state.objects.contains_key(&format!("docs/{new}/empty/")));
        assert_eq!(
            state
                .requests
                .iter()
                .filter(|r| r.contains("x-amz-copy-source-if-match"))
                .count(),
            4
        );
        assert!(
            !state
                .requests
                .iter()
                .any(|r| r.starts_with("GET /shared/docs/base/")),
            "unexpected download"
        );
    }
    assert_eq!(
        fs::read(other.path().join("base/Docs/cold")).unwrap(),
        b"cold"
    );
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn folder_rename_empty_marker_retains_history() {
    let (s, bucket) = seeded(&[("empty/", "")]);
    let (dir, mut b) = join(&s);
    let (other, mut peer) = join(&s);
    let prev = b.tracks["empty/"].base.as_ref().unwrap().step.rev;
    // An upgraded binding may be renamed before its first full check.
    let history = b.history_dir().unwrap();
    let track = b.tracks.get_mut("empty/").unwrap();
    assert!(track.directory_id.take().is_some());
    track.save(&history).unwrap();
    fs::rename(dir.path().join("empty"), dir.path().join("EMPTY")).unwrap();
    b.sync(&s);
    assert_eq!(b.error, None);
    peer.sync(&s);
    assert_eq!(peer.error, None);
    assert!(local::exists_exact(&other.path().join("EMPTY")).unwrap());
    assert!(!local::exists_exact(&other.path().join("empty")).unwrap());
    assert_eq!(
        peer.tracks["EMPTY/"].base.as_ref().unwrap().step.parents,
        [prev]
    );
    let state = bucket.lock().unwrap();
    assert!(!state.objects.contains_key("docs/empty/"));
    assert!(state.objects.contains_key("docs/EMPTY/"));
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn folder_rename_keeps_rules_and_cold_children() {
    let (s, bucket) = seeded(&[
        ("tree/.ignore", "*.log\n"),
        ("tree/sub/.ignore", "*.tmp\n"),
        ("tree/sub/file", "body"),
    ]);
    let (dir, mut b) = join(&s);
    let (other, mut peer) = join(&s);
    for (src, dest) in [("tree", "Tree"), ("Tree", "Other")] {
        bucket.lock().unwrap().requests.clear();
        fs::rename(dir.path().join(src), dir.path().join(dest)).unwrap();
        b.sync(&s);
        assert_eq!(b.error, None, "local {src} -> {dest}");
        peer.sync(&s);
        assert_eq!(peer.error, None, "peer {src} -> {dest}");
        assert!(local::exists_exact(&other.path().join(dest)).unwrap());
        assert!(!local::exists_exact(&other.path().join(src)).unwrap());
        let state = bucket.lock().unwrap();
        assert_eq!(state.objects[&format!("docs/{dest}/.ignore")], b"*.log\n");
        assert_eq!(
            state
                .requests
                .iter()
                .filter(|r| r.contains("x-amz-copy-source-if-match"))
                .count(),
            3
        );
        assert!(
            !state
                .requests
                .iter()
                .any(|r| r.starts_with(&format!("GET /shared/docs/{src}/"))
                    || r.starts_with(&format!("GET /shared/docs/{dest}/")))
        );
    }
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn folder_rename_resumes_after_peer_directory_moved() {
    let (s, bucket) = seeded(&[("docs/one", "one"), ("docs/two", "two")]);
    let (dir, mut b) = join(&s);
    let (other, mut peer) = join(&s);
    fs::rename(dir.path().join("docs"), dir.path().join("DOCS")).unwrap();
    b.sync(&s);
    assert_eq!(b.error, None);
    bucket.lock().unwrap().requests.clear();
    let mut interrupted = false;
    peer.sync_with_recycle(
        &s,
        |_| Err(RECYCLE),
        |_, _, key| {
            if key == "DOCS/one" && !interrupted {
                interrupted = true;
                bucket.lock().unwrap().fail = Some("HEAD /shared/docs/DOCS/one ".into());
            }
        },
    );
    assert!(interrupted && peer.error.is_some());
    assert!(local::exists_exact(&other.path().join("DOCS")).unwrap());
    peer.sync(&s);
    assert_eq!(peer.error, None);
    {
        let state = bucket.lock().unwrap();
        assert!(!state.requests.iter().any(|r| r.starts_with("PUT ")
            || r.starts_with("GET /shared/docs/docs/")
            || r.starts_with("GET /shared/docs/DOCS/")));
    }
    assert_eq!(fs::read(other.path().join("DOCS/one")).unwrap(), b"one");
    assert_eq!(fs::read(other.path().join("DOCS/two")).unwrap(), b"two");
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn folder_rename_unrelated_case_alias_is_rejected() {
    let (s, bucket) = seeded(&[("Docs/old", "one")]);
    let (dir, mut b) = join(&s);
    let (other, mut peer) = join(&s);
    fs::rename(dir.path().join("Docs"), dir.path().join("DOCS")).unwrap();
    fs::write(other.path().join("Docs/new"), "peer").unwrap();
    peer.sync(&s);
    assert_eq!(peer.error, None);
    bucket.lock().unwrap().writes.clear();
    b.sync(&s);
    assert!(b.error.as_ref().is_some_and(|e| e.contains("路径大小写")));
    let state = bucket.lock().unwrap();
    assert!(state.writes.is_empty());
    assert_eq!(state.objects["docs/Docs/new"], b"peer");
    assert_eq!(state.objects["docs/Docs/old"], b"one");
}

// Assert on transport requests *after* reading the recipient's already
// cached file. Replacing it with an online-only placeholder would cause GET.
fn assert_server_moves(bucket: &protocol::Store, count: usize) {
    let state = bucket.lock().unwrap();
    let mut copies = 0;
    for r in &state.requests {
        if r.contains("x-amz-copy-source-if-match") {
            copies += 1;
            assert!(r.contains("if-none-match"));
        } else if !r.contains("/.arcsync/") {
            assert!(!r.starts_with("GET /shared/docs/"), "download: {r}");
            if r.starts_with("PUT /shared/docs/") {
                assert!(
                    r.split_whitespace().nth(1).unwrap().ends_with('/'),
                    "upload: {r}"
                );
            }
        }
    }
    assert_eq!(copies, count);
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn move_files_across_directories_preserves_cache_and_history() {
    let (s, bucket) = seeded(&[
        ("from/file", "v1"),
        ("from/stay", "stay"),
        ("to/keep", "keep"),
        ("cold", "ice"),
    ]);
    let (dir, mut b) = join(&s);
    let first = b.tracks["from/file"].base.as_ref().unwrap().step.rev;
    fs::write(dir.path().join("from/file"), "v2").unwrap();
    b.sync(&s);
    assert_eq!(b.error, None);
    let (remote, mut peer) = join(&s);
    assert_eq!(fs::read(remote.path().join("from/file")).unwrap(), b"v2");
    for (src, dest) in [
        ("from/file", "to/file"),
        ("to/file", "new/deeper/changed.txt"),
        ("new/deeper/changed.txt", "from/file"),
    ] {
        let prev = b.tracks[src].base.as_ref().unwrap().step.rev;
        bucket.lock().unwrap().requests.clear();
        fs::create_dir_all(dir.path().join(dest).parent().unwrap()).unwrap();
        fs::rename(dir.path().join(src), dir.path().join(dest)).unwrap();
        b.sync(&s);
        assert_eq!(b.error, None, "sending {src} -> {dest}");
        peer.sync(&s);
        assert_eq!(peer.error, None, "receiving {src} -> {dest}");
        assert!(!remote.path().join(src).exists());
        assert_eq!(fs::read(remote.path().join(dest)).unwrap(), b"v2");
        let t = &peer.tracks[dest];
        assert!(t.seen.contains(&first.to_string()));
        assert_eq!(t.base.as_ref().unwrap().step.parents.last(), Some(&prev));
        assert_server_moves(&bucket, 1);
    }
    bucket.lock().unwrap().requests.clear();
    fs::rename(dir.path().join("cold"), dir.path().join("to/cold")).unwrap();
    b.sync(&s);
    assert_eq!(b.error, None);
    peer.sync(&s);
    assert_eq!(peer.error, None);
    assert_server_moves(&bucket, 1);
    assert_eq!(fs::read(remote.path().join("to/cold")).unwrap(), b"ice");
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn move_tree_between_different_depths_preserves_hot_and_cold_files() {
    let (s, bucket) = seeded(&[
        ("in/keep", "keep"),
        ("out/keep", "keep"),
        ("in/tree/.ignore", "*.log\n"),
        ("in/tree/warm", "warm"),
        ("in/tree/sub/cold", "cold"),
        ("in/tree/sub/.ignore", "*.tmp\n"),
        ("in/tree/sub/empty/", ""),
    ]);
    let (dir, mut b) = join(&s);
    let (remote, mut peer) = join(&s);
    assert_eq!(
        fs::read(remote.path().join("in/tree/warm")).unwrap(),
        b"warm"
    );
    fs::write(remote.path().join("in/tree/sub/private.tmp"), "private").unwrap();
    for (src, dest) in [
        ("in/tree", "out/new/deeper/tree"),
        ("out/new/deeper/tree", "project"),
        ("project", "in/tree"),
    ] {
        let source = format!("{src}/sub/cold");
        let target = format!("{dest}/sub/cold");
        let prev = b.tracks[&source].base.as_ref().unwrap().step.rev;
        let id = directory_id(&remote.path().join(src)).unwrap();
        bucket.lock().unwrap().requests.clear();
        fs::create_dir_all(dir.path().join(dest).parent().unwrap()).unwrap();
        fs::rename(dir.path().join(src), dir.path().join(dest)).unwrap();
        b.sync(&s);
        assert_eq!(b.error, None, "sending {src} -> {dest}");
        peer.sync(&s);
        assert_eq!(peer.error, None, "receiving {src} -> {dest}");
        assert!(!remote.path().join(src).exists());
        assert_eq!(directory_id(&remote.path().join(dest)).unwrap(), id);
        assert_eq!(
            fs::read(remote.path().join(dest).join("warm")).unwrap(),
            b"warm"
        );
        assert!(remote.path().join(dest).join("sub/empty").is_dir());
        assert_eq!(
            fs::read(remote.path().join(dest).join("sub/private.tmp")).unwrap(),
            b"private"
        );
        assert!(
            !bucket
                .lock()
                .unwrap()
                .objects
                .keys()
                .any(|k| k.ends_with("private.tmp"))
        );
        assert_eq!(
            peer.tracks[&target]
                .base
                .as_ref()
                .unwrap()
                .step
                .parents
                .last(),
            Some(&prev)
        );
        assert_server_moves(&bucket, 4);
        let state = bucket.lock().unwrap();
        assert_eq!(state.objects[&format!("docs/{target}")], b"cold");
        assert!(!state.objects.contains_key(&format!("docs/{source}")));
    }
    assert_eq!(
        fs::read(remote.path().join("in/tree/sub/cold")).unwrap(),
        b"cold"
    );
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn move_empty_directory_across_parents_retains_marker_history() {
    let (s, bucket) = seeded(&[("left/empty/", ""), ("left/stay", "a"), ("right/stay", "b")]);
    let (dir, mut b) = join(&s);
    let (remote, mut peer) = join(&s);
    let before = b.tracks["left/empty/"].base.as_ref().unwrap().step.rev;
    let id = directory_id(&remote.path().join("left/empty")).unwrap();
    bucket.lock().unwrap().requests.clear();
    fs::rename(
        dir.path().join("left/empty"),
        dir.path().join("right/empty"),
    )
    .unwrap();
    b.sync(&s);
    assert_eq!(b.error, None);
    peer.sync(&s);
    assert_eq!(peer.error, None);
    assert_eq!(
        directory_id(&remote.path().join("right/empty")).unwrap(),
        id
    );
    assert!(!remote.path().join("left/empty").exists());
    assert_eq!(
        peer.tracks["right/empty/"]
            .base
            .as_ref()
            .unwrap()
            .step
            .parents,
        [before]
    );
    assert_server_moves(&bucket, 0);
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn move_tree_leaves_excluded_peer_files_at_source() {
    let (s, bucket) = seeded(&[
        (".ignore", "private/*.tmp\n"),
        ("private/item", "data"),
        ("public/keep", "keep"),
    ]);
    let (dir, mut b) = join(&s);
    let (remote, mut peer) = join(&s);
    let private = remote.path().join("private/peer.tmp");
    fs::write(&private, "local").unwrap();
    assert_eq!(
        fs::read(remote.path().join("private/item")).unwrap(),
        b"data"
    );
    bucket.lock().unwrap().requests.clear();
    fs::rename(dir.path().join("private"), dir.path().join("public/moved")).unwrap();
    b.sync(&s);
    assert_eq!(b.error, None);
    for _ in 0..2 {
        peer.sync(&s);
        assert_eq!(peer.error, None);
    }
    assert_eq!(fs::read(private).unwrap(), b"local");
    assert_eq!(
        fs::read(remote.path().join("public/moved/item")).unwrap(),
        b"data"
    );
    assert!(!remote.path().join("public/moved/peer.tmp").exists());
    assert!(
        !bucket
            .lock()
            .unwrap()
            .objects
            .keys()
            .any(|k| k.ends_with("peer.tmp"))
    );
    assert_server_moves(&bucket, 1);
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn move_tree_does_not_detach_a_rule_from_private_peer_files() {
    let (s, bucket) = seeded(&[
        (".ignore", "private/*.tmp\n"),
        ("private/.ignore", "*.log\n"),
        ("private/item", "data"),
        ("public/keep", "keep"),
    ]);
    let (dir, mut b) = join(&s);
    let (remote, mut peer) = join(&s);
    for name in ["private/peer.tmp", "private/peer.log"] {
        fs::write(remote.path().join(name), "private").unwrap();
    }
    bucket.lock().unwrap().requests.clear();
    fs::rename(dir.path().join("private"), dir.path().join("public/moved")).unwrap();
    b.sync(&s);
    assert_eq!(b.error, None);
    peer.sync(&s);
    assert!(
        peer.error.as_ref().is_some_and(|e| e.contains("排除保护")),
        "{:?}",
        peer.error
    );
    assert!(remote.path().join("private/.ignore").exists());
    assert!(!remote.path().join("public/moved/.ignore").exists());
    assert_server_moves(&bucket, 2);
}
