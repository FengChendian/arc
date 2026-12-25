use super::*;
#[test]
fn select_prefix_pull_reopen_and_push_edits() {
    let contents = object("alpha/sub/file.txt", "v1", 5);
    let (storage, rx) = server(vec![
        (
            OK,
            listing_for(
                "",
                "<CommonPrefixes><Prefix>beta/</Prefix></CommonPrefixes><CommonPrefixes><Prefix>alpha/</Prefix></CommonPrefixes>",
            ),
        ),
        (OK, contents.clone()),
        (OK, contents.clone()),
        (OK, "hello".into()),
        (OK, contents),
        (OK, String::new()),
        (OK, object("alpha/sub/file.txt", "new", 6)),
    ]);
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(directories(&storage).unwrap(), ["alpha", "beta"]);
    let mut binding = Binding::prepare(&storage, Origin::Cloud, "alpha", dir.path(), &[]).unwrap();
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    let file = dir.path().join("sub/file.txt");
    assert_eq!(fs::read_to_string(&file).unwrap(), "hello");
    let config = tempfile::tempdir().unwrap();
    let path = config.path().join("workspace.json");
    let mut workspace = Workspace::load(Some(path.clone()));
    workspace.storage.push(storage.clone());
    workspace
        .add_entry(Kind::Project, "A", "", Some(binding))
        .unwrap();
    assert!(workspace.validate_directory(&storage, "alpha").is_err());
    assert!(workspace.validate_directory(&storage, "beta").is_ok());
    workspace.storage.last_mut().unwrap().endpoint = "https://s3.example.com".into();
    let mut alias = storage.clone();
    alias.endpoint = "https://S3.EXAMPLE.COM:443/".into();
    assert!(workspace.validate_directory(&alias, "alpha").is_err());
    assert!(
        workspace
            .update_storage(Some(workspace.storage.len() - 1), None)
            .is_err()
    );
    let json = fs::read_to_string(&path).unwrap();
    assert!(!json.contains("versions") && !json.contains("sub/file.txt"));
    assert!(!json.contains("example-secret") && !json.contains("example-id"));
    drop(workspace);
    let mut reopened = Workspace::load(Some(path));
    let entry = reopened.entries.last_mut().unwrap();
    assert_eq!(entry.files.len(), 1);
    assert_eq!(entry.files[0].path, "sub/file.txt");
    assert_eq!(entry.files[0].size, 5);
    assert_eq!(entry.files[0].status, Status::Done);
    let binding = entry.binding.as_mut().unwrap();
    assert_eq!(binding.storage_id, storage.id().unwrap());
    fs::write(file, "edited").unwrap();
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    let calls: Vec<_> = rx.try_iter().collect();
    assert_eq!(calls.len(), 7);
    assert!(calls[0].contains("delimiter="));
    for i in [1, 2, 4, 6] {
        assert!(calls[i].contains("prefix=alpha"), "{}", calls[i]);
    }
    assert!(calls[3].starts_with("GET /shared/alpha/sub/file.txt "));
    assert!(calls[3].contains("if-match: \"v1\""));
    assert!(calls[5].starts_with("PUT /shared/alpha/sub/file.txt "));
    assert!(
        calls[5].contains("if-match: \"v1\"") && calls[5].ends_with("edited"),
        "{}",
        calls[5]
    );
}

#[test]
fn local_source_creates_only_a_prefix_and_uploads_new_objects() {
    let (storage, rx) = server(vec![
        (OK, listing_for("papers/", "")),
        (OK, String::new()),
        (OK, object("papers/", "marker", 0)),
        (OK, String::new()),
    ]);
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("draft.txt"), "sample").unwrap();
    let mut binding = Binding::prepare(&storage, Origin::Local, "papers", dir.path(), &[]).unwrap();
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    assert!(binding.initial.is_none());
    assert_eq!(binding.files().len(), 1);
    let calls: Vec<_> = rx.try_iter().collect();
    assert!(calls[0].contains("prefix=papers"));
    assert!(calls[1].starts_with("PUT /shared/papers/ "), "{}", calls[1]);
    assert!(calls[1].contains("if-none-match: *"));
    assert!(calls[3].starts_with("PUT /shared/papers/draft.txt "));
    assert!(
        calls[3].contains("if-none-match: *") && calls[3].ends_with("sample"),
        "{}",
        calls[3]
    );
}

#[test]
fn rejects_occupied_destinations_missing_prefixes_and_denied_access() {
    let (storage, rx) = server(vec![
        (OK, object("docs/", "marker", 0)),
        (OK, listing("")),
        (
            "403 Forbidden",
            "<Error><Code>AccessDenied</Code><Message>private</Message></Error>".into(),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let prepare = |origin| {
        Binding::prepare(&storage, origin, "docs", dir.path(), &[])
            .err()
            .unwrap()
            .message()
    };
    assert!(prepare(Origin::Local).contains("已存在"));
    assert!(prepare(Origin::Cloud).contains("不存在"));
    let error = prepare(Origin::Local);
    assert!(error.contains("拒绝") && !error.contains("private"));
    fs::write(dir.path().join("existing"), "keep").unwrap();
    assert!(prepare(Origin::Cloud).contains("空"));
    assert!(
        Binding::prepare(
            &storage,
            Origin::Local,
            "docs",
            dir.path(),
            &[dir.path().canonicalize().unwrap()]
        )
        .is_err()
    );
    assert_eq!(rx.try_iter().filter(|r| r.starts_with("GET ")).count(), 3);
}

#[test]
fn unsafe_or_unrelated_keys_never_reach_disk() {
    for invalid in [
        "",
        "..",
        ".",
        r"..\evil",
        "a/b",
        "NUL.txt",
        "file:stream",
        "x.",
    ] {
        assert!(!valid_component(invalid));
    }
    for key in ["docs/../evil", "docs/C:/evil", "other/evil"] {
        let dir = tempfile::tempdir().unwrap();
        let list = object(key, "v1", 1);
        let (storage, rx) = server(vec![
            (OK, many(&["a"])),
            (OK, list.replace("<Prefix>other/", "<Prefix>docs/")),
        ]);
        let mut binding =
            Binding::prepare(&storage, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
        binding.sync(&storage);
        assert_eq!(binding.error.as_deref(), Some(UNSAFE.message()));
        assert_eq!(rx.try_iter().count(), 2);
        assert!(local_files(dir.path()).unwrap().is_empty());
    }
}

#[test]
fn empty_directory_markers_and_exclusions_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let cloud = object("docs/sub/empty/", "dir", 0);
    let (s, rx) = server(vec![
        (OK, cloud.clone()),
        (OK, cloud.clone()),
        (OK, cloud.clone()),
        (OK, String::new()),
        (OK, cloud),
    ]);
    let mut b = Binding::prepare(&s, Origin::Cloud, "docs", dir.path(), &[])
        .unwrap()
        .with_excludes("*.tmp;build".into());
    b.sync(&s);
    assert_eq!(b.error, None);
    assert!(dir.path().join("sub/empty").is_dir());
    fs::create_dir(dir.path().join("new")).unwrap();
    fs::create_dir(dir.path().join("build")).unwrap();
    fs::write(dir.path().join("build/input"), "private").unwrap();
    fs::write(dir.path().join("a.tmp"), "private").unwrap();
    b.sync(&s);
    assert_eq!(b.error, None);
    let calls: Vec<_> = rx.try_iter().collect();
    assert_eq!(calls.len(), 4);
    assert!(calls[3].starts_with("PUT /shared/docs/new/ "));
    assert!(calls[3].contains("if-none-match: *"));
    b.sync(&s);
    assert_eq!(b.error, None);
    assert!(!dir.path().join("new").exists());
    assert!(dir.path().join("build/input").is_file());
    assert!(Binding::validate_excludes("[").is_err());
}
#[test]
fn detach_keeps_local_data_and_frees_binding() {
    let dir = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let config = config.path().join("workspace.json");
    let list = many(&["a"]);
    let (s, rx) = server(vec![(OK, list.clone()), (OK, list), (OK, "1".into())]);
    let mut b = Binding::prepare(&s, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
    b.sync(&s);
    let mut w = Workspace::load(Some(config.clone()));
    let index = w.entries.len();
    w.add_entry(Kind::Project, "test", "", Some(b)).unwrap();
    let result = w.begin_detach(index).unwrap().run(|_, _, _| {});
    w.finish_sync(index, result);
    drop(w);
    assert!(
        Workspace::load(Some(config)).entries[index]
            .binding
            .is_none()
    );
    assert!(dir.path().join("a").is_file());
    assert!(!dir.path().join(".arcsync/versions.json").exists());
    assert_eq!(rx.try_iter().count(), 3);
}
