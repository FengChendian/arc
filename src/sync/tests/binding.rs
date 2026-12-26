use super::*;

fn upload(storage: &Storage, path: &Path) -> Result<Binding> {
    Binding::prepare_filtered(storage, "docs", path, &[], "*.tmp".into(), Origin::Local)
}

#[test]
fn upload_creates_missing_folder_and_reuses_an_empty_marker() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a"), "local").unwrap();
    let marker = object("docs/", "marker", 0);
    let (storage, rx) = server(vec![
        (OK, listing("")),
        (OK, String::new()),
        (OK, marker.clone()),
        (OK, marker),
    ]);
    let binding = upload(&storage, dir.path()).unwrap();
    let json = serde_json::to_value(&binding).unwrap();
    let restored: Binding = serde_json::from_value(json).unwrap();
    assert!(restored.initializing && !restored.initializing_from_cloud());
    assert_eq!(restored.prefix, "docs/");
    upload(&storage, dir.path()).unwrap();
    let empty = tempfile::tempdir().unwrap();
    let cloud = Binding::prepare(&storage, "docs", empty.path(), &[]).unwrap();
    let mut legacy = serde_json::to_value(cloud).unwrap();
    legacy.as_object_mut().unwrap().remove("initial_source");
    assert!(
        serde_json::from_value::<Binding>(legacy)
            .unwrap()
            .initializing_from_cloud()
    );
    let calls: Vec<_> = rx.try_iter().collect();
    assert_eq!(calls.len(), 4);
    assert!(calls[1].starts_with("PUT /shared/docs/ "));
    assert!(calls[1].contains("if-none-match: *"));
    assert_eq!(calls.iter().filter(|r| r.starts_with("PUT ")).count(), 1);
}

#[test]
fn upload_rejects_all_children_even_after_a_marker_or_on_another_page() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a"), "x").unwrap();
    let marker = object("docs/", "marker", 0);
    let first = marker.replace(
        "<IsTruncated>false</IsTruncated>",
        "<IsTruncated>true</IsTruncated><NextContinuationToken>next</NextContinuationToken>",
    );
    let last = object("docs/a", "v", 1).replace(
        "</ListBucketResult>",
        "<ContinuationToken>next</ContinuationToken></ListBucketResult>",
    );
    let (storage, rx) = server(vec![
        (OK, many(&["a"])),
        (OK, object("docs/sub/", "dir", 0)),
        (OK, many(&["skip.tmp"])),
        (OK, many(&[".arcsync/private"])),
        (OK, first),
        (OK, last),
    ]);
    for _ in 0..5 {
        let error = upload(&storage, dir.path()).err().unwrap();
        assert!(error.message().contains("不为空"), "{error}");
    }
    let calls: Vec<_> = rx.try_iter().collect();
    assert_eq!(calls.len(), 6);
    assert!(calls.iter().all(|req| req.starts_with("GET ")));
    assert_eq!(fs::read(dir.path().join("a")).unwrap(), b"x");
}

#[test]
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn local_start_uploads_files_and_empty_folders_then_accepts_cloud_updates() {
    let dir = Root::new();
    fs::write(dir.path().join("a"), "x").unwrap();
    fs::write(dir.path().join("skip.tmp"), "private").unwrap();
    fs::create_dir(dir.path().join("empty")).unwrap();
    let marker = object("docs/", "marker", 0);
    let (storage, rx) = server(vec![
        (OK, marker.clone()),
        (OK, marker),
        (OK, String::new()),
        (OK, String::new()),
        (OK, many(&["a", "cloud"])),
    ]);
    let mut b = upload(&storage, dir.path()).unwrap();
    b.sync(&storage);
    assert_eq!(b.error, None);
    assert!(!b.initializing);
    assert_eq!(b.versions.len(), 2);
    assert!(b.versions.contains_key("empty/"));
    assert_eq!(fs::read(dir.path().join("a")).unwrap(), b"x");
    b.sync(&storage);
    assert_eq!(b.error, None);
    assert!(dir.path().join("cloud").is_file());
    let calls: Vec<_> = rx.try_iter().collect();
    assert_eq!(calls.len(), 5);
    assert!(calls[2].starts_with("PUT /shared/docs/a ") && calls[2].ends_with('x'));
    assert!(calls[3].starts_with("PUT /shared/docs/empty/ "));
    assert!(calls[2..4].iter().all(|r| r.contains("if-none-match: *")));
}

#[test]
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn interrupted_first_upload_resumes_without_recreating_the_drive() {
    let dir = Root::new();
    fs::write(dir.path().join("a"), "x").unwrap();
    fs::write(dir.path().join("b"), "y").unwrap();
    let (storage, rx) = server(vec![
        (OK, listing("")),
        (OK, String::new()),
        (OK, object("docs/", "marker", 0)),
        (OK, String::new()),
        ("503 Service Unavailable", String::new()),
        (OK, many(&["a"])),
        (OK, String::new()),
    ]);
    let mut binding = upload(&storage, dir.path()).unwrap();
    binding.sync(&storage);
    assert!(binding.error.is_some() && binding.initializing);
    assert_eq!(binding.versions.len(), 1);
    let mut resumed: Binding =
        serde_json::from_value(serde_json::to_value(binding).unwrap()).unwrap();
    resumed.sync(&storage);
    assert_eq!(resumed.error, None);
    assert!(!resumed.initializing);
    assert_eq!(resumed.versions.len(), 2);
    let calls: Vec<_> = rx.try_iter().collect();
    assert_eq!(calls.len(), 7);
    assert!(calls[6].starts_with("PUT /shared/docs/b ") && calls[6].ends_with('y'));
}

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
