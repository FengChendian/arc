use super::*;
#[test]
fn manual_bindings_stay_manual_and_idle_checks_do_not_rewrite_snapshots() {
    let dir = tempfile::tempdir().unwrap();
    let (storage, rx) = server(vec![
        (OK, object("empty/", "marker", 0)),
        (OK, listing_for("empty/", "")),
        (OK, listing_for("empty/", "")),
    ]);
    let mut binding = Binding::prepare(&storage, Origin::Cloud, "empty", dir.path(), &[]).unwrap();
    binding.sync(&storage);
    assert_eq!(binding.status(), Status::Done);
    assert!(!binding.auto_due(Instant::now() + binding.schedule.interval()));
    let mut json = serde_json::to_value(&binding).unwrap();
    json.as_object_mut().unwrap().remove("auto_sync");
    json.as_object_mut().unwrap().remove("interval_minutes");
    let mut manual: Binding = serde_json::from_value(json).unwrap();
    assert_eq!(manual.schedule.interval(), Duration::from_secs(60));
    manual.load_snapshot().unwrap();
    assert!(manual.initial.is_none());
    assert!(!manual.auto_due(Instant::now()));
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
fn cached_metadata_and_legacy_records() {
    let list = object("docs/a", "one", 3);
    let (storage, rx) = server(vec![
        (OK, list.clone()),
        (OK, list.clone()),
        (OK, "one".into()),
        (OK, list.clone()),
        (OK, list.clone()),
        (OK, list.clone()),
        (OK, String::new()),
        (OK, object("docs/a", "new", 3)),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    let mut binding = Binding::prepare(&storage, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
    binding.sync(&storage);
    let stamp = binding.versions["a"].modified.unwrap();
    let record = dir.path().join(".arcsync/versions.json");
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    json["versions"]["a"]
        .as_object_mut()
        .unwrap()
        .remove("modified");
    fs::write(record, serde_json::to_vec(&json).unwrap()).unwrap();
    binding.sync(&storage);
    assert_eq!(binding.versions["a"].modified, Some(stamp));

    let set_time = |t| {
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(t)
            .unwrap()
    };
    let later = stamp + Duration::from_secs(10);
    set_time(later);
    binding.sync(&storage);
    assert_eq!(binding.versions["a"].modified, Some(later));
    // Content must win even when size and timestamp are restored.
    fs::write(&path, "two").unwrap();
    set_time(later);
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    assert!(rx.try_iter().last().unwrap().ends_with("two"));
    set_time(stamp);
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    assert_eq!(rx.try_iter().count(), 1);
}

#[test]
fn project_metadata_is_ignored_in_both_directions() {
    let list = object("docs/.ArcSync/versions.json", "remote", 5);
    let (storage, rx) = server(vec![(OK, list.clone()), (OK, list)]);
    let dir = tempfile::tempdir().unwrap();
    let meta = dir.path().join(".arcsync");
    fs::create_dir(&meta).unwrap();
    fs::write(meta.join("private.txt"), "local").unwrap();
    let mut binding = Binding::prepare(&storage, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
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
fn legacy_versions_migrate_independently_and_failed_migrations_are_preserved() {
    let base = tempfile::tempdir().unwrap();
    let path = base.path().join("workspace.json");
    let root = base.path().canonicalize().unwrap();
    let entry = |name: &str| {
        serde_json::json!({
            "kind": "Project", "name": name, "description": "",
            "binding": {
                "storage_id": Uuid::new_v4(), "prefix": format!("{name}/"),
                "local": root.join(name), "initial": null,
                "versions": { name: {"digest": name, "etag": name, "size": 1, "modified": null} }
            }
        })
    };
    let entries = [entry("first"), entry("second")];
    fs::write(&path, serde_json::to_vec(&entries).unwrap()).unwrap();
    fs::create_dir(root.join("first")).unwrap();
    let load = || Workspace::load(Some(path.clone()));
    let workspace = load();
    assert!(
        workspace
            .entries
            .last()
            .unwrap()
            .binding
            .as_ref()
            .unwrap()
            .error
            .is_some()
    );
    let json: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert!(json[0]["binding"].get("versions").is_none());
    assert_eq!(
        json[1]["binding"]["versions"],
        entries[1]["binding"]["versions"]
    );
    fs::create_dir(root.join("second")).unwrap();
    drop(workspace);
    load();
    assert!(!fs::read_to_string(&path).unwrap().contains("versions"));
    let reopened = load();
    for item in reopened.entries.iter().filter(|e| e.binding.is_some()) {
        let binding = item.binding.as_ref().unwrap();
        assert!(!binding.schedule.enabled);
        assert!(binding.local.join(".arcsync/versions.json").is_file());
        assert_eq!(binding.versions.len(), 1);
        assert_eq!(binding.versions[&item.name].digest, item.name);
    }
}

#[test]
fn directory_lock_blocks_other_sync_and_detach_until_released() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = tempfile::tempdir().unwrap();
    let list = many(&["a"]);
    let (s, rx) = server(vec![(OK, list.clone()), (OK, list), (OK, "1".into())]);
    let mut b = Binding::prepare(&s, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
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
    assert_eq!(fs::read(dir.path().join("a")).unwrap(), b"1");
}
