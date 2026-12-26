use super::*;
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

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn disabled_drive_checks_skip_journal_notifications_but_upload_local_saves() {
    let list = object("docs/a.txt", "new", 5);
    let (dir, storage, rx, binding) = setup(vec![
        (OK, list.clone()),
        (OK, list),
        ("404 Not Found", String::new()),
        (OK, String::new()),
        (OK, "saved".into()),
        (OK, String::new()),
    ]);
    let config = tempfile::tempdir().unwrap();
    let mut workspace = Workspace::load(Some(config.path().join("settings.json")));
    workspace.storage.push(storage);
    let index = workspace.entries.len();
    let last = binding.last_attempt;
    workspace
        .add_entry(Kind::Library, "drive", "", Some(binding))
        .unwrap();
    assert_eq!(rx.try_iter().count(), 2);

    fs::write(dir.0.path().join(".arcsync/changed"), b"journal").unwrap();
    std::thread::sleep(Duration::from_millis(100));
    // Windows may deliver creation and last-write notifications separately.
    for _ in 0..8 {
        let Some(job) = workspace.begin_drive_check(index) else {
            break;
        };
        workspace.finish_sync(index, job.run(|_, _, _| {}));
    }
    let binding = workspace.entries[index].binding.as_ref().unwrap();
    assert_eq!(binding.last_attempt, last);
    assert_eq!(rx.try_iter().count(), 0);
    assert!(workspace.drives_due().is_empty());

    fs::write(dir.0.path().join("saved.txt"), b"saved").unwrap();
    wait_until(|| workspace.drives_due() == [index]);
    let job = workspace.begin_drive_check(index).unwrap();
    assert!(workspace.drives_due().is_empty());
    let result = job.run(|_, _, _| {});
    assert_eq!(result.error, None);
    let calls: Vec<_> = rx.try_iter().collect();
    assert_eq!(calls.len(), 2);
    assert!(calls[0].starts_with("HEAD /shared/docs/saved.txt "));
    assert!(calls[1].starts_with("PUT /shared/docs/saved.txt ") && calls[1].ends_with("saved"));
    workspace.finish_sync(index, result);
    fs::write(dir.path().join("saved.txt"), b"edited").unwrap();
    wait_until(|| workspace.drives_due() == [index]);
    let job = workspace.begin_drive_check(index).unwrap();
    let result = job.run(|processed, total, path| {
        workspace.update_sync_progress(
            index,
            SyncProgress {
                processed,
                total,
                path: path.into(),
            },
        );
        let rows = &workspace.entries[index].files;
        assert_eq!(rows[0].path, "a.txt");
        assert_eq!(rows[0].status, Status::Done);
        assert_eq!(rows[1].status, Status::Syncing);
    });
    assert_eq!(result.error, None);
    assert_eq!(result.last_attempt, last);
    assert!(result.versions.contains_key("a.txt"));
    let calls: Vec<_> = rx.try_iter().collect();
    assert_eq!(calls.len(), 2);
    assert!(calls[0].starts_with("HEAD /shared/docs/saved.txt "));
    assert!(calls[1].contains("if-match: \"new\"") && calls[1].ends_with("edited"));
    let schedule = AUTOMATIC.with_minutes("12").unwrap();
    assert!(workspace.set_schedule(index, schedule));
    workspace.finish_sync(index, result);
    assert_eq!(
        workspace.entries[index].binding.as_ref().unwrap().schedule,
        schedule
    );
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn hydrate_on_read_then_upload_and_invalidate() {
    let dir = Root(tempfile::tempdir().unwrap());
    let list = object("docs/sub/a.txt", "new", 5);
    let (storage, rx) = server(vec![
        (OK, list.clone()),
        (OK, list.clone()),
        (OK, list.clone()),
        (OK, "hello".into()),
        (OK, "hello".into()),
        (OK, list),
        (OK, String::new()),
        (OK, object("docs/sub/a.txt", "remote", 7)),
    ]);
    let mut binding = Binding::prepare(&storage, "docs", dir.0.path(), &[]).unwrap();
    let path = dir.0.path().join("sub/a.txt");
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    assert!(crate::sync::drive::placeholder(&path).unwrap());
    assert_eq!(fs::metadata(&path).unwrap().len(), 5);
    binding.connection.take();
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    let calls = rx.try_iter().collect::<Vec<_>>();
    assert_eq!(calls.len(), 3);
    assert!(calls.iter().all(|s| s.contains("list-type=")));
    let last = binding.last_attempt.unwrap();
    assert!(!binding.drive_due(last + Duration::from_secs(86400)));
    binding.schedule = AUTOMATIC.with_minutes("10").unwrap();
    assert!(!binding.drive_due(last + Duration::from_secs(599)));
    assert!(binding.drive_due(last + Duration::from_secs(600)));
    binding.schedule.enabled = false;
    assert_eq!(fs::read(&path).unwrap(), b"hello");
    let requests = rx.try_iter().collect::<Vec<_>>();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].starts_with("HEAD /shared/docs/sub/a.txt "));
    assert!(requests[1].contains("if-match: \"new\""));
    fs::write(&path, b"edited").unwrap();
    wait_until(|| binding.drive_due(Instant::now()));
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    let requests = rx.try_iter().collect::<Vec<_>>();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1].starts_with("PUT ")
            && requests[1].contains("if-match: \"new\"")
            && requests[1].ends_with("edited")
    );
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    assert_eq!(fs::metadata(&path).unwrap().len(), 7);
    assert_eq!(rx.try_iter().count(), 1);
}
fn setup(
    responses: Vec<(&'static str, String)>,
) -> (Root, Storage, mpsc::Receiver<String>, Binding) {
    let dir = Root(tempfile::tempdir().unwrap());
    let (storage, rx) = server(responses);
    let mut binding = Binding::prepare(&storage, "docs", dir.0.path(), &[]).unwrap();
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    (dir, storage, rx, binding)
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn restart_hydration_if_etag_and_size_changed_before_open() {
    let list = object("docs/a.txt", "old", 4);
    let (dir, storage, rx, mut binding) = setup(vec![
        (OK, list.clone()),
        (OK, list),
        (OK, "new bytes".into()),
        (OK, "new bytes".into()),
        (OK, "new bytes".into()),
        (OK, object("docs/a.txt", "new", 9)),
        (OK, String::new()),
    ]);
    let path = dir.0.path().join("a.txt");
    assert_eq!(fs::read(&path).unwrap(), b"new bytes");
    fs::write(&path, b"edited").unwrap();
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    let requests = rx.try_iter().collect::<Vec<_>>();
    assert_eq!(requests.len(), 7);
    assert!(requests[4].contains("if-match: \"new\""));
    assert!(requests[6].contains("if-match: \"new\""));
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn replace_via_temporary_file_then_delete_and_recreate() {
    let list = object("docs/a.txt", "old", 4);
    let (dir, storage, rx, mut binding) = setup(vec![
        (OK, list.clone()),
        (OK, list.clone()),
        (OK, list),
        (OK, String::new()),
        (OK, object("docs/a.txt", "new", 6)),
        (OK, object("docs/a.txt", "new", 6)),
        ("204 No Content", String::new()),
        (OK, object("docs/a.txt", "remote", 9)),
    ]);
    let path = dir.0.path().join("a.txt");
    // Editors often replace a file with a freshly written temporary file.
    let mut temp = tempfile::NamedTempFile::new_in(dir.0.path()).unwrap();
    temp.write_all(b"edited").unwrap();
    drop(temp.persist(&path).unwrap());
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    assert!(crate::sync::drive::placeholder(&path).unwrap());
    let requests = rx.try_iter().collect::<Vec<_>>();
    assert!(requests.last().unwrap().contains("if-match: \"old\""));
    fs::remove_file(&path).unwrap();
    binding.sync(&storage);
    assert!(binding.approve_deletes());
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    assert!(rx.try_iter().last().unwrap().starts_with("DELETE "));
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    assert!(crate::sync::drive::placeholder(&path).unwrap());
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn new_local_file_then_concurrent_remote_edit_is_not_overwritten() {
    let list = listing("");
    let (dir, storage, rx, mut binding) = setup(vec![
        (OK, object("docs/", "dir", 0)),
        (OK, list.clone()),
        (OK, list),
        (OK, String::new()),
        (OK, object("docs/new.txt", "concurrent", 9)),
        (OK, object("docs/new.txt", "concurrent", 9)),
        (OK, String::new()),
    ]);
    let path = dir.0.path().join("new.txt");
    fs::write(&path, b"first").unwrap();
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    assert!(crate::sync::drive::placeholder(&path).unwrap());
    assert!(rx.try_iter().last().unwrap().contains("if-none-match: *"));
    fs::write(&path, b"second").unwrap();
    binding.sync(&storage);
    let error = binding.error.as_deref().unwrap();
    assert!(
        error.contains("冲突") && error.contains("已另存"),
        "{error}"
    );
    let copy = error.rsplit_once(" · ").unwrap().1.to_owned();
    assert!(copy.starts_with("new_") && copy.ends_with(".txt"));
    assert_eq!(fs::read(dir.0.path().join(&copy)).unwrap(), b"second");
    assert!(crate::sync::drive::placeholder(&path).unwrap());
    assert_eq!(fs::metadata(&path).unwrap().len(), 9);
    assert_eq!(binding.versions["new.txt"].etag, "\"concurrent\"");
    assert_eq!(rx.try_iter().count(), 1);
    let config = tempfile::tempdir().unwrap();
    let cfg = config.path().join("workspace.json");
    let mut w = Workspace::load(Some(cfg.clone()));
    let index = w.entries.len();
    w.add_entry(Kind::Project, "review", "", Some(binding))
        .unwrap();
    drop(w);
    let mut w = Workspace::load(Some(cfg));
    w.storage.push(storage);
    let restored = w.begin_drive_check(index).unwrap().run(|_, _, _| {});
    assert!(restored.error.as_ref().unwrap().contains(&copy));
    w.finish_sync(index, restored);
    assert!(w.drives_due().is_empty());
    assert_eq!(rx.try_iter().count(), 0);
    let result = w.begin_sync(index).unwrap().run(|_, _, _| {});
    assert_eq!(result.error, None);
    assert_eq!(result.conflict_copy, None);
    let calls: Vec<_> = rx.try_iter().collect();
    assert_eq!(calls.len(), 2);
    assert!(
        calls[1].starts_with(&format!("PUT /shared/docs/{copy} ")) && calls[1].ends_with("second")
    );
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn remove_online_only_file_when_remote_deleted_without_downloading() {
    let list = object("docs/a.txt", "old", 4);
    let (dir, storage, rx, mut binding) = setup(vec![
        (OK, list.clone()),
        (OK, list),
        (OK, listing("")),
        (OK, listing("")),
    ]);
    binding.sync(&storage);
    assert!(binding.approve_deletes());
    binding.sync_with_recycle(
        &storage,
        |_| panic!("should not recycle a placeholder"),
        |_, _, _| {},
    );
    assert_eq!(binding.error, None);
    assert!(!dir.0.path().join("a.txt").exists());
    assert_eq!(rx.try_iter().count(), 4);
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn remote_delete_recycles_a_downloaded_file() {
    let list = object("docs/a.txt", "new", 5);
    let (dir, storage, _rx, mut binding) = setup(vec![
        (OK, list.clone()),
        (OK, list),
        (OK, "hello".into()),
        (OK, "hello".into()),
        (OK, listing("")),
        (OK, listing("")),
    ]);
    assert_eq!(fs::read(dir.0.path().join("a.txt")).unwrap(), b"hello");
    let recycled = tempfile::tempdir().unwrap();
    let backup = recycled.path().join("backup");
    binding.sync(&storage);
    assert!(binding.approve_deletes());
    binding.sync_with_recycle(
        &storage,
        |path| {
            fs::copy(path, &backup)
                .and_then(|_| fs::remove_file(path))
                .map_err(|_| RECYCLE)
        },
        |_, _, _| {},
    );
    assert_eq!(binding.error, None);
    assert_eq!(fs::read(backup).unwrap(), b"hello");
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn rename_cold_placeholder_uploads_before_deleting_the_source() {
    let list = object("docs/a.txt", "new", 5);
    let (dir, storage, rx, mut binding) = setup(vec![
        (OK, list.clone()),
        (OK, list.clone()),
        (OK, list),
        (OK, "hello".into()),
        (OK, "hello".into()),
        (OK, String::new()),
        ("204 No Content", String::new()),
    ]);
    let path = dir.0.path().join("b.txt");
    fs::rename(dir.0.path().join("a.txt"), &path).unwrap();
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    let calls = rx.try_iter().collect::<Vec<_>>();
    assert!(calls[5].starts_with("PUT /shared/docs/b.txt ") && calls[5].ends_with("hello"));
    assert!(calls[6].starts_with("DELETE /shared/docs/a.txt "));
    assert_eq!(fs::read(path).unwrap(), b"hello");
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn hydration_transfers_multiple_aligned_blocks_and_a_short_tail() {
    let data = "0123456789abcdef".repeat(132_000) + "end";
    let list = object("docs/big", "new", data.len() as u64);
    let (dir, _storage, _rx, _binding) = setup(vec![
        (OK, list.clone()),
        (OK, list),
        (OK, data.clone()),
        (OK, data.clone()),
    ]);
    assert_eq!(fs::read_to_string(dir.0.path().join("big")).unwrap(), data);
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn failed_conditional_read_does_not_publish_bytes_and_can_retry() {
    let list = object("docs/file", "new", 5);
    // Keep the endpoint unavailable through any transparent OS retries.
    let (dir, _storage, rx, mut binding) = setup(vec![
        (OK, list.clone()),
        (OK, list.clone()),
        (OK, "hello".into()),
        ("412 Precondition Failed", String::new()),
    ]);
    let path = dir.0.path().join("file");
    let result = fs::read(&path);
    assert!(result.is_err(), "{result:?}");
    assert!(rx.try_iter().last().unwrap().contains("if-match:"));
    let (recovered, _requests) =
        server(vec![(OK, list), (OK, "hello".into()), (OK, "hello".into())]);
    binding.sync(&recovered);
    assert_eq!(binding.error, None);
    assert_eq!(fs::read(&path).unwrap(), b"hello");
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn detach_hydrates_files_before_unregistering() {
    let list = object("docs/sub/a", "new", 5);
    let (dir, storage, _rx, mut b) = setup(vec![
        (OK, list.clone()),
        (OK, list),
        (OK, "hello".into()),
        (OK, "hello".into()),
    ]);
    assert!(crate::sync::drive::directory_synced(
        &dir.path().join("sub")
    ));
    b.disconnect(&storage, |_, _, _| {}).unwrap();
    let path = dir.0.path().join("sub/a");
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
    let list = object("docs/a.txt", "new", 5);
    let (dir, storage, rx, mut binding) = setup(vec![
        (OK, list.clone()),
        (OK, list.clone()),
        (OK, "hello".into()),
        (OK, "hello".into()),
        (OK, list.clone()),
        (OK, list.clone()),
        (OK, list),
        (OK, String::new()),
    ]);
    let path = dir.path().join("a.txt");
    assert!(binding.versions["a.txt"].modified.is_some());
    assert!(binding.versions["a.txt"].digest.is_empty());
    assert_eq!(fs::read(&path).unwrap(), b"hello");
    binding.sync(&storage);
    let digest = hash(&path).unwrap();
    assert_eq!(binding.versions["a.txt"].digest, digest);
    fs::write(&path, b"hello").unwrap();
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    assert!(rx.try_iter().all(|r| !r.starts_with("PUT ")));
    let saved = binding.versions["a.txt"].modified.unwrap();
    fs::write(&path, b"other").unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(saved)
        .unwrap();
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    assert_ne!(binding.versions["a.txt"].digest, digest);
    assert!(rx.try_iter().last().unwrap().ends_with("other"));
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn concurrent_cloud_edit_survives_local_deletion() {
    let list = object("docs/a", "old", 3);
    let (dir, storage, rx, mut b) = setup(vec![
        (OK, list.clone()),
        (OK, list),
        (OK, object("docs/a", "modified", 4)),
    ]);
    let path = dir.path().join("a");
    fs::remove_file(&path).unwrap();
    b.sync(&storage);
    assert!(b.error.unwrap().contains("已保留云端版本"));
    assert_eq!(fs::metadata(&path).unwrap().len(), 4);
    assert_eq!(b.versions["a"].etag, "\"modified\"");
    assert!(rx.try_iter().all(|call| call.starts_with("GET ")));
}

#[test]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn nested_atomic_save_checks_only_its_remote_version_and_preserves_conflict() {
    let list = object("docs/sub/a.txt", "old", 4);
    let (dir, storage, rx, mut binding) = setup(vec![
        (OK, list.clone()),
        (OK, list.clone()),
        (OK, list),
        (OK, "remote".into()),
    ]);
    // Reconnect with the existing directory, as on startup.
    binding.connection.take();
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    assert_eq!(rx.try_iter().count(), 3);
    let sub = dir.path().join("sub");
    let path = sub.join("a.txt");
    let mut tmp = tempfile::NamedTempFile::new_in(&sub).unwrap();
    tmp.write_all(b"local edit").unwrap();
    drop(tmp.persist(&path).unwrap());
    wait_until(|| binding.drive_due(Instant::now()));
    std::thread::sleep(Duration::from_millis(80));
    binding.sync_scope(&storage, true, |_| Err(RECYCLE), |_, _, _| {});
    let calls = rx.try_iter().collect::<Vec<_>>();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].starts_with("HEAD /shared/docs/sub/a.txt "));
    let copy = binding
        .conflict_copy
        .as_ref()
        .expect("preserve the changed local file");
    assert!(copy.starts_with("sub/a_"));
    assert_eq!(fs::read(dir.path().join(copy)).unwrap(), b"local edit");
    assert_eq!(fs::metadata(path).unwrap().len(), 6);
}
