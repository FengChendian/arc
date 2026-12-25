use super::*;
#[test]
fn local_delete_requires_unchanged_cloud_and_conditional_request() {
    let list = object("docs/a", "one", 3);
    let (storage, rx) = server(vec![
        (OK, list.clone()),
        (OK, list.clone()),
        (OK, "one".into()),
        (OK, object("docs/a", "two", 3)),
        (OK, object("docs/a", "two", 3)),
        (OK, list.clone()),
        (OK, list.clone()),
        (
            "412 Precondition Failed",
            "<Error><Code>PreconditionFailed</Code></Error>".into(),
        ),
        (OK, list.clone()),
        (OK, list),
        ("204 No Content", String::new()),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let mut binding = Binding::prepare(&storage, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
    binding.sync(&storage);
    fs::remove_file(dir.path().join("a")).unwrap();
    for _ in 0..2 {
        binding.sync(&storage);
        assert!(binding.approve(None));
        binding.sync(&storage);
        assert!(
            binding
                .error
                .as_deref()
                .unwrap()
                .contains(CONFLICT.message())
        );
        assert_eq!(binding.versions.len(), 1);
    }
    binding.sync(&storage);
    assert!(binding.approve(None));
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    assert!(binding.versions.is_empty());
    let calls: Vec<_> = rx.try_iter().collect();
    assert_eq!(calls.len(), 11);
    for i in [7, 10] {
        assert!(calls[i].starts_with("DELETE /shared/docs/a "));
        assert!(calls[i].contains("if-match: \"one\""));
    }
}

#[test]
fn cloud_delete_checks_content_and_forgets_deleted_files() {
    let list = object("docs/a", "one", 3);
    let (storage, rx) = server(vec![
        (OK, list.clone()),
        (OK, list),
        (OK, "one".into()),
        (OK, listing("")),
        (OK, listing("")),
        (OK, listing("")),
        (OK, listing("")),
        (OK, listing("")),
        (OK, listing("")),
        (OK, listing("")),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    let mut binding = Binding::prepare(&storage, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
    binding.sync(&storage);
    let mut both_deleted = binding.clone();
    fs::write(&path, "two").unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(binding.versions["a"].modified.unwrap())
        .unwrap();
    binding.sync(&storage);
    assert!(binding.approve(None));
    binding.sync(&storage);
    assert!(
        binding
            .error
            .as_deref()
            .unwrap()
            .contains(CONFLICT.message())
    );
    assert_eq!(fs::read(&path).unwrap(), b"two");
    fs::write(&path, "one").unwrap();
    binding.sync(&storage);
    assert!(binding.approve(None));
    binding.sync_with_recycle(&storage, |_| Err(RECYCLE), |_, _, _| {});
    assert!(
        binding
            .error
            .as_deref()
            .unwrap()
            .contains(RECYCLE.message())
    );
    assert_eq!(fs::read(&path).unwrap(), b"one");
    assert!(binding.versions.contains_key("a"));
    let bin = tempfile::tempdir().unwrap();
    let recycled = bin.path().join("a");
    binding.sync(&storage);
    assert!(binding.approve(None));
    binding.sync_with_recycle(
        &storage,
        |file| fs::rename(file, &recycled).map_err(|_| RECYCLE),
        |_, _, _| {},
    );
    assert_eq!(fs::read(recycled).unwrap(), b"one");
    assert_eq!(binding.error, None);
    assert!(!path.exists());
    assert!(binding.versions.is_empty());
    both_deleted.sync(&storage);
    assert_eq!(both_deleted.error, None);
    assert!(both_deleted.versions.is_empty());
    assert!(rx.try_iter().all(|r| r.starts_with("GET ")));
}

#[test]
fn invalid_pages_never_authorize_deletions() {
    for page in [
        "<Error><Code>AccessDenied</Code></Error>",
        "<html><body>offline</body></html>",
        "<ListBucketResult/>",
        "<ListBucketResult><IsTruncated>true</IsTruncated></ListBucketResult>",
        "<ListBucketResult><IsTruncated>false</IsTruncated><KeyCount>5</KeyCount></ListBucketResult>",
    ] {
        let list = many(&["a"]);
        let (s, _rx) = server(vec![
            (OK, list.clone()),
            (OK, list),
            (OK, "1".into()),
            (OK, page.into()),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let mut b = Binding::prepare(&s, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
        b.sync(&s);
        assert_eq!(b.error, None);
        b.sync_with_recycle(&s, |_| panic!("unsafe delete"), |_, _, _| {});
        assert!(b.error.is_some());
        assert!(b.versions.contains_key("a"));
        assert!(dir.path().join("a").is_file());
    }
}

#[test]
fn initial_pull_retry_only_restores_missing_files() {
    let list = many(&["a", "b"]);
    let (s, rx) = server(vec![
        (OK, list.clone()),
        (OK, list.clone()),
        (OK, "1".into()),
        (
            "503 Service Unavailable",
            "<Error><Code>SlowDown</Code></Error>".into(),
        ),
        (OK, list),
        (OK, "1".into()),
        (OK, "2".into()),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let mut b = Binding::prepare(&s, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
    b.sync(&s);
    assert!(b.initial.is_some() && b.error.is_some());
    fs::remove_file(dir.path().join("a")).unwrap();
    b.sync(&s);
    assert_eq!(b.error, None);
    assert_eq!(fs::read(dir.path().join("a")).unwrap(), b"1");
    assert!(rx.try_iter().all(|r| r.starts_with("GET ")));
}

#[test]
fn paths_are_checked_before_first_write() {
    for list in [many(&["A/a", "a/b"]), many(&["a", "a/b"])] {
        let dir = tempfile::tempdir().unwrap();
        let (s, rx) = server(vec![(OK, list.clone()), (OK, list)]);
        let mut b = Binding::prepare(&s, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
        b.sync(&s);
        let message = b.error.as_deref().unwrap();
        assert!(
            message.ends_with(" · a")
                && (message.contains("大小写") || message.contains("文件和目录"))
        );
        assert_eq!(rx.try_iter().count(), 2);
        assert!(local_files(dir.path()).unwrap().is_empty());
    }
    let dir = tempfile::tempdir().unwrap();
    let list = many(&["a"]);
    let (s, rx) = server(vec![
        (OK, list.clone()),
        (OK, list.clone()),
        (OK, "1".into()),
        (OK, list),
    ]);
    let mut b = Binding::prepare(&s, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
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
fn conflict_marks_row_and_resolution_is_bound_to_reviewed_versions() {
    for side in [Origin::Cloud, Origin::Local] {
        let dir = tempfile::tempdir().unwrap();
        let list = many(&["a"]);
        let edited = object("docs/a", "other", 3);
        let (s, rx) = server(vec![
            (OK, list.clone()),
            (OK, list),
            (OK, "1".into()),
            (OK, edited.clone()),
            (OK, edited.clone()),
            (OK, edited.clone()),
            (OK, edited),
            (OK, "xyz".into()),
        ]);
        let mut b = Binding::prepare(&s, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
        b.sync(&s);
        let path = dir.path().join("a");
        fs::write(&path, "edited").unwrap();
        b.sync(&s);
        assert_eq!(b.files()[0].status, Status::Failed);
        let conflict = b.conflict().unwrap();
        assert_eq!(conflict.key, "a");
        assert!(conflict.allow_local && conflict.allow_cloud);
        assert!(b.approve(Some(side)));
        fs::write(&path, "changed").unwrap();
        b.sync(&s);
        assert!(b.error.is_some());
        assert_eq!(fs::read(&path).unwrap(), b"changed");
        b.sync(&s);
        assert!(b.approve(Some(side)));
        b.sync(&s);
        assert_eq!(b.error, None);
        let last = rx.try_iter().last().unwrap();
        assert!(last.contains("if-match: \"other\""));
        if side == Origin::Local {
            assert!(last.starts_with("PUT ") && last.ends_with("changed"))
        } else {
            assert_eq!(fs::read(&path).unwrap(), b"xyz")
        }
    }
}

#[test]
fn mass_deletion_must_match_the_confirmed_plan() {
    let dir = tempfile::tempdir().unwrap();
    let list = many(&["a", "b", "c", "d"]);
    let (s, _rx) = server(vec![
        (OK, list.clone()),
        (OK, list),
        (OK, "1".into()),
        (OK, "2".into()),
        (OK, "3".into()),
        (OK, "4".into()),
        (OK, listing("")),
        (OK, many(&["d"])),
        (OK, many(&["d"])),
    ]);
    let mut b = Binding::prepare(&s, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
    b.sync(&s);
    for n in [4, 3] {
        b.sync_with_recycle(&s, |_| panic!("unapproved deletion"), |_, _, _| {});
        assert_eq!(b.deletion_list().unwrap().len(), n);
        assert!(b.approve(None));
    }
    let bin = tempfile::tempdir().unwrap();
    b.sync_with_recycle(
        &s,
        |path| fs::rename(path, bin.path().join(path.file_name().unwrap())).map_err(|_| RECYCLE),
        |_, _, _| {},
    );
    assert_eq!(b.error, None);
    assert_eq!(b.versions.len(), 1);
    assert_eq!(fs::read_dir(bin.path()).unwrap().count(), 3);
}

#[test]
fn resolving_one_edit_never_authorizes_other_deletions() {
    let dir = tempfile::tempdir().unwrap();
    let list = many(&["a", "b", "c", "d"]);
    let edited = object("docs/a", "two", 2);
    let (s, _rx) = server(vec![
        (OK, list.clone()),
        (OK, list),
        (OK, "1".into()),
        (OK, "2".into()),
        (OK, "3".into()),
        (OK, "4".into()),
        (OK, edited.clone()),
        (OK, edited.clone()),
        (OK, edited),
        (OK, "aa".into()),
    ]);
    let mut b = Binding::prepare(&s, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
    b.sync(&s);
    fs::write(dir.path().join("a"), "edited").unwrap();
    let run =
        |b: &mut Binding| b.sync_with_recycle(&s, |_| panic!("unapproved delete"), |_, _, _| {});
    run(&mut b);
    assert!(b.approve(None));
    run(&mut b);
    assert!(b.approve(Some(Origin::Cloud)));
    run(&mut b);
    assert_eq!(b.deletion_list().unwrap().len(), 3);
    assert_eq!(fs::read(dir.path().join("a")).unwrap(), b"aa");
    assert!(dir.path().join("b").exists());
}

#[test]
fn pending_deletion_survives_restart_retry_and_shrinking_below_threshold() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = tempfile::tempdir().unwrap();
    let path = cfg.path().join("workspace.json");
    let list = many(&["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"]);
    let mut responses = vec![(OK, list.clone()), (OK, list.clone())];
    responses.extend((0..10).map(|_| (OK, "1".into())));
    responses.extend((0..4).map(|_| (OK, list.clone())));
    responses.extend([
        (OK, String::new()),
        ("204 No Content", String::new()),
        ("204 No Content", String::new()),
    ]);
    let (s, rx) = server(responses);
    let mut b = Binding::prepare(&s, Origin::Cloud, "docs", dir.path(), &[])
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
    assert_eq!(w.next_auto_sync(Instant::now()), None);
    let b = w.entries[i].binding.as_mut().unwrap();
    assert_eq!(b.deletion_list().unwrap().len(), 3);
    fs::write(dir.path().join("c"), "1").unwrap();
    for _ in 0..2 {
        b.sync(&s);
        assert_eq!(b.deletion_list().unwrap().len(), 2);
    }
    assert!(rx.try_iter().all(|r| r.starts_with("GET ")));
    assert!(b.approve(None));
    b.sync(&s);
    assert_eq!(b.error, None);
    let requests: Vec<_> = rx.try_iter().collect();
    assert_eq!(requests.len(), 4);
    assert!(requests[1].starts_with("PUT /shared/docs/k "));
    assert!(requests[2].starts_with("DELETE /shared/docs/b "));
    assert!(requests[3].starts_with("DELETE /shared/docs/a "));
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

#[test]
fn initial_conflict_keeps_both_versions_visible_but_only_allows_source() {
    for source in [Origin::Local, Origin::Cloud] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        let list = many(&["a"]);
        let mut responses = if source == Origin::Local {
            vec![(OK, listing("")), (OK, String::new())]
        } else {
            vec![(OK, list.clone())]
        };
        responses.extend([(OK, list.clone()), (OK, list), (OK, "1".into())]);
        let (s, rx) = server(responses);
        let mut b = Binding::prepare(&s, source, "docs", dir.path(), &[]).unwrap();
        fs::write(&path, "edited").unwrap();
        b.sync(&s);
        let conflict = b.conflict().unwrap();
        assert!(conflict.local_exists && conflict.cloud_exists);
        assert_eq!(conflict.allow_cloud, source == Origin::Cloud);
        assert_eq!(conflict.allow_local, source == Origin::Local);
        let other = if source == Origin::Local {
            Origin::Cloud
        } else {
            Origin::Local
        };
        assert!(!b.approve(Some(other)));
        assert!(b.approve(Some(source)));
        b.sync(&s);
        assert_eq!(b.error, None);
        let last = rx.try_iter().last().unwrap();
        assert!(last.contains("if-match: \"new\""));
        if source == Origin::Local {
            assert!(last.starts_with("PUT /shared/docs/a ") && last.ends_with("edited"));
        } else {
            assert_eq!(fs::read(path).unwrap(), b"1");
        }
    }
}
