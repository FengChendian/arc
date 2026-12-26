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
        let list = many(&["a"]);
        let (s, _rx) = server(vec![(OK, list.clone()), (OK, list), (OK, page.into())]);
        let dir = Root::new();
        let mut b = Binding::prepare(&s, "docs", dir.path(), &[]).unwrap();
        b.sync(&s);
        assert_eq!(b.error, None);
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
    let list = many(&["a"]);
    let (s, rx) = server(vec![(OK, list.clone()), (OK, list.clone()), (OK, list)]);
    let mut b = Binding::prepare(&s, "docs", dir.path(), &[]).unwrap();
    b.sync(&s);
    let path = dir.path().join("a");
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    fs::write(path.join("child"), "2").unwrap();
    b.sync(&s);
    assert!(b.error.as_deref().unwrap().contains("文件和目录"));
    assert_eq!(b.files()[0].status, Status::Failed);
    assert_eq!(b.versions.len(), 1);
    assert!(rx.try_iter().all(|r| r.starts_with("GET ")));
}

#[test]
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn mass_deletion_must_match_the_confirmed_plan() {
    let dir = Root::new();
    let list = many(&["a", "b", "c", "d"]);
    let (s, _rx) = server(vec![
        (OK, list.clone()),
        (OK, list),
        (OK, listing("")),
        (OK, many(&["d"])),
        (OK, many(&["d"])),
    ]);
    let mut b = Binding::prepare(&s, "docs", dir.path(), &[]).unwrap();
    b.sync(&s);
    for n in [4, 3] {
        b.sync_with_recycle(&s, |_| panic!("unapproved deletion"), |_, _, _| {});
        assert_eq!(b.deletion_list().unwrap().len(), n);
        assert!(b.approve_deletes());
    }
    let bin = tempfile::tempdir().unwrap();
    b.sync_with_recycle(
        &s,
        |path| fs::rename(path, bin.path().join(path.file_name().unwrap())).map_err(|_| RECYCLE),
        |_, _, _| {},
    );
    assert_eq!(b.error, None);
    assert_eq!(b.versions.len(), 1);
    assert_eq!(fs::read_dir(bin.path()).unwrap().count(), 0);
    assert!(!dir.path().join("a").exists());
}

#[test]
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn pending_deletion_survives_restart_retry_and_shrinking_below_threshold() {
    let dir = Root::new();
    let cfg = tempfile::tempdir().unwrap();
    let path = cfg.path().join("workspace.json");
    let list = many(&["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"]);
    let mut responses = vec![(OK, list.clone()), (OK, list.clone())];
    responses.extend((0..4).map(|_| (OK, list.clone())));
    responses.extend([
        (OK, String::new()),
        (OK, String::new()),
        ("204 No Content", String::new()),
        ("204 No Content", String::new()),
    ]);
    let (s, rx) = server(responses);
    let mut b = Binding::prepare(&s, "docs", dir.path(), &[])
        .unwrap()
        .with_schedule(AUTOMATIC);
    b.sync(&s);
    assert_eq!(b.error, None);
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
    assert!(rx.try_iter().all(|r| r.starts_with("GET ")));
    assert!(b.approve_deletes());
    b.sync(&s);
    assert_eq!(b.error, None);
    let requests: Vec<_> = rx.try_iter().collect();
    assert_eq!(requests.len(), 5);
    assert!(requests[2].starts_with("PUT /shared/docs/k "));
    assert!(requests[3].starts_with("DELETE /shared/docs/b "));
    assert!(requests[4].starts_with("DELETE /shared/docs/a "));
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
