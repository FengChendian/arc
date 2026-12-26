use super::*;
#[test]
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn invalid_pages_never_authorize_deletions() {
    for page in [
        "<Error><Code>AccessDenied</Code></Error>",
        "<html><body>offline</body></html>",
        "<ListBucketResult/>",
        "<ListBucketResult><IsTruncated>true</IsTruncated></ListBucketResult>",
        "<ListBucketResult><IsTruncated>false</IsTruncated><KeyCount>5</KeyCount></ListBucketResult>",
    ] {
        let (s, bucket) = seeded(&[("a", "1")]);
        let dir = Root::new();
        let mut b = Binding::prepare(&s, "docs", dir.path(), &[]).unwrap();
        b.sync(&s);
        assert_eq!(b.error, None);
        bucket.lock().unwrap().next_list = Some(page.into());
        b.sync_with_recycle(&s, |_| panic!("unsafe delete"), |_, _, _| {});
        assert!(b.error.is_some());
        assert!(b.versions.contains_key("a"));
        assert!(dir.path().join("a").is_file());
    }
}

#[test]
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn paths_are_checked_before_first_write() {
    for list in [many(&["A/a", "a/b"]), many(&["a", "a/b"])] {
        let dir = Root::new();
        let (s, rx) = server(vec![(OK, list.clone()), (OK, list)]);
        let mut b = Binding::prepare(&s, "docs", dir.path(), &[]).unwrap();
        b.sync(&s);
        let message = b.error.as_deref().unwrap();
        assert!(
            message.ends_with(" · a")
                && (message.contains("大小写") || message.contains("文件和目录"))
        );
        assert_eq!(rx.try_iter().count(), 2);
        assert!(local_files(dir.path()).unwrap().is_empty());
    }
    let dir = Root::new();
    let (s, bucket) = seeded(&[("a", "1")]);
    let mut b = Binding::prepare(&s, "docs", dir.path(), &[]).unwrap();
    b.sync(&s);
    bucket.lock().unwrap().requests.clear();
    let path = dir.path().join("a");
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    fs::write(path.join("child"), "2").unwrap();
    b.sync(&s);
    assert!(b.error.as_deref().unwrap().contains("文件和目录"));
    assert_eq!(b.files()[0].status, Status::Failed);
    assert_eq!(b.versions.len(), 1);
    assert!(
        bucket
            .lock()
            .unwrap()
            .requests
            .iter()
            .all(|r| r.starts_with("GET "))
    );
}

#[test]
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn mass_deletion_must_match_the_confirmed_plan() {
    let (s, _bucket) = seeded(&[("a", "1"), ("b", "1"), ("c", "1"), ("d", "1")]);
    let (dir, mut b) = join(&s);
    let (peer, mut p) = join(&s);
    for key in ["a", "b", "c", "d"] {
        fs::remove_file(peer.path().join(key)).unwrap()
    }
    p.sync(&s);
    assert!(p.approve_deletes());
    p.sync(&s);
    assert_eq!(p.error, None);
    b.sync(&s);
    assert_eq!(b.deletion_list().unwrap().len(), 4);
    assert!(b.approve_deletes());
    fs::write(peer.path().join("d"), "2").unwrap();
    p.sync(&s);
    assert_eq!(p.error, None);
    b.sync(&s);
    assert_eq!(b.deletion_list().unwrap().len(), 3);
    assert!(b.approve_deletes());
    b.sync(&s);
    assert_eq!(b.error, None);
    assert_eq!(b.versions.len(), 1);
    assert!(!dir.path().join("a").exists());
    assert_eq!(fs::read(dir.path().join("d")).unwrap(), b"2");
}

#[test]
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn pending_deletion_survives_restart_retry_and_shrinking_below_threshold() {
    let dir = Root::new();
    let cfg = tempfile::tempdir().unwrap();
    let path = cfg.path().join("workspace.json");
    let (s, bucket) = seeded(&["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"].map(|k| (k, "1")));
    let mut b = Binding::prepare(&s, "docs", dir.path(), &[])
        .unwrap()
        .with_schedule(AUTOMATIC);
    b.sync(&s);
    assert_eq!(b.error, None);
    bucket.lock().unwrap().writes.clear();
    for key in ["a", "b", "c"] {
        fs::remove_file(dir.path().join(key)).unwrap();
    }
    fs::write(dir.path().join("k"), "1").unwrap();
    b.sync(&s);
    assert_eq!(b.deletion_list().unwrap().len(), 3);
    assert_eq!(b.versions.len(), 10);
    let mut w = Workspace::load(Some(path.clone()));
    w.storage.push(s.clone());
    let i = w.entries.len();
    w.add_entry(Kind::Project, "review", "", Some(b)).unwrap();
    drop(w);

    let mut w = Workspace::load(Some(path.clone()));
    w.storage.push(s.clone());
    let restored = w.begin_drive_check(i).unwrap().run(|_, _, _| {});
    w.finish_sync(i, restored);
    assert!(w.drives_due().is_empty());
    let b = w.entries[i].binding.as_mut().unwrap();
    assert_eq!(b.deletion_list().unwrap().len(), 3);
    fs::write(dir.path().join("c"), "1").unwrap();

    for _ in 0..2 {
        b.sync(&s);
        assert_eq!(b.deletion_list().unwrap().len(), 2);
    }
    assert!(bucket.lock().unwrap().writes.is_empty());
    assert!(b.approve_deletes());
    b.sync(&s);
    assert_eq!(b.error, None);
    let writes = bucket.lock().unwrap().writes.clone();
    assert_eq!(
        writes
            .iter()
            .filter(|k| !k.contains(".arcsync"))
            .cloned()
            .collect::<Vec<_>>(),
        ["docs/k", "docs/b", "docs/a"]
    );
    drop(w);
    let w = Workspace::load(Some(path));
    assert!(
        w.entries[i]
            .binding
            .as_ref()
            .unwrap()
            .deletion_list()
            .is_none()
    );
}
