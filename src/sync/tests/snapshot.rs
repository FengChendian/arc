use super::*;
#[test]
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn periodic_checks_stay_disabled_and_idle_checks_do_not_rewrite_snapshots() {
    let dir = Root::new();
    let (storage, rx) = server(vec![
        (OK, object("empty/", "marker", 0)),
        (OK, listing_for("empty/", "")),
        (OK, listing_for("empty/", "")),
    ]);
    let mut binding = Binding::prepare(&storage, "empty", dir.path(), &[]).unwrap();
    binding.sync(&storage);
    assert_eq!(binding.status(), Status::Done);
    let mut json = serde_json::to_value(&binding).unwrap();
    json.as_object_mut().unwrap().remove("auto_sync");
    json.as_object_mut().unwrap().remove("interval_minutes");
    drop(binding);
    let mut manual: Binding = serde_json::from_value(json).unwrap();
    assert_eq!(manual.schedule.interval(), Duration::from_secs(60));
    manual.load_snapshot().unwrap();
    assert!(!manual.initializing);
    let record = dir.path().join(".arcsync/versions.json");
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    fs::File::options()
        .write(true)
        .open(&record)
        .unwrap()
        .set_modified(old)
        .unwrap();
    manual.sync(&storage);
    assert_eq!(manual.status(), Status::Done);
    assert_eq!(fs::metadata(record).unwrap().modified().unwrap(), old);
    assert_eq!(rx.try_iter().count(), 3);
}

#[test]
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn project_metadata_is_ignored_in_both_directions() {
    let list = object("docs/.ArcSync/versions.json", "remote", 5);
    let (storage, rx) = server(vec![(OK, list.clone()), (OK, list)]);
    let dir = Root::new();
    let meta = dir.path().join(".arcsync");
    fs::create_dir(&meta).unwrap();
    fs::write(meta.join("private.txt"), "local").unwrap();
    let mut binding = Binding::prepare(&storage, "docs", dir.path(), &[]).unwrap();
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    assert!(binding.files().is_empty());
    assert_eq!(rx.try_iter().count(), 2);
    assert_eq!(fs::read(meta.join("private.txt")).unwrap(), b"local");
    let record = meta.join("versions.json");
    assert!(record.is_file());
    fs::write(&record, "broken").unwrap();
    binding.sync(&storage);
    assert!(binding.error.unwrap().contains("versions.json"));
    assert_eq!(fs::read(&record).unwrap(), b"broken");
}

#[test]
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn directory_lock_blocks_other_sync_and_detach_until_released() {
    let dir = Root::new();
    let cfg = tempfile::tempdir().unwrap();
    let list = many(&["a"]);
    let (s, rx) = server(vec![(OK, list.clone()), (OK, list)]);
    let mut b = Binding::prepare(&s, "docs", dir.path(), &[]).unwrap();
    let guard = b.load_snapshot().unwrap();
    b.sync(&s);
    assert!(b.error.as_deref().unwrap().contains("另一个同步任务"));
    assert_eq!(rx.try_iter().count(), 1);
    let mut w = Workspace::load(Some(cfg.path().join("test.json")));
    let i = w.entries.len();
    w.add_entry(Kind::Project, "locked", "", Some(b)).unwrap();
    let result = w.begin_detach(i).unwrap().run(|_, _, _| {});
    assert!(!result.detaching());
    w.finish_sync(i, result);
    let b = w.entries[i].binding.as_mut().unwrap();
    assert!(b.error.as_deref().unwrap().contains("另一个同步任务"));
    drop(guard);
    b.sync(&s);
    assert_eq!(b.error, None);
    assert!(crate::sync::drive::placeholder(&dir.path().join("a")).unwrap());
}
