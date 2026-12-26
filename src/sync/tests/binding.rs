use super::*;
#[test]
fn rejects_occupied_destinations_missing_prefixes_and_denied_access() {
    let (storage, rx) = server(vec![
        (OK, listing("")),
        (
            "403 Forbidden",
            "<Error><Code>AccessDenied</Code><Message>private</Message></Error>".into(),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let prepare = || {
        Binding::prepare(&storage, "docs", dir.path(), &[])
            .err()
            .unwrap()
            .message()
    };
    assert!(prepare().contains("不存在"));
    let error = prepare();
    assert!(error.contains("拒绝") && !error.contains("private"));
    fs::write(dir.path().join("existing"), "keep").unwrap();
    assert!(prepare().contains("空"));
    assert!(
        Binding::prepare(
            &storage,
            "docs",
            dir.path(),
            &[dir.path().canonicalize().unwrap()]
        )
        .is_err()
    );
    assert_eq!(rx.try_iter().filter(|r| r.starts_with("GET ")).count(), 2);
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
        let binding = Binding::prepare(&storage, "docs", dir.path(), &[]).unwrap();
        let result = run(&storage, async |op| {
            op.objects(
                &binding.prefix,
                &local::Rules::parse("")?,
                &Default::default(),
            )
            .await
        });
        assert_eq!(result.err(), Some(UNSAFE));
        assert_eq!(rx.try_iter().count(), 2);
        assert!(local_files(dir.path()).unwrap().is_empty());
    }
}

#[test]
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn empty_directory_markers_and_exclusions_round_trip() {
    let dir = Root::new();
    let cloud = object("docs/sub/empty/", "dir", 0);
    let (s, rx) = server(vec![
        (OK, cloud.clone()),
        (OK, cloud.clone()),
        (OK, cloud.clone()),
        (OK, String::new()),
        (OK, cloud),
    ]);
    let mut b = Binding::prepare(&s, "docs", dir.path(), &[])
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
