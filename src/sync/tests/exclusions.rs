use super::*;

#[test]
fn rule_hydration_can_use_the_sync_connection_during_a_blocking_rescan() {
    use std::{
        io::{BufRead, BufReader},
        net::TcpListener,
        thread,
    };

    // Unlike the other loopback fixtures, keep the first HTTP connection
    // alive so the provider can reuse it while the scan waits for file data.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let storage = Storage {
        endpoint: format!("http://{}", listener.local_addr().unwrap()),
        bucket: "shared".into(),
        region: "us-east-1".into(),
        access_key_id: "example-id".into(),
        access_key_secret: "example-secret".into(),
        ..Default::default()
    };
    let server = thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        let mut reader = BufReader::new(socket);
        for _ in 0..2 {
            let mut lines = (&mut reader).lines();
            let Some(line) = lines.next() else { return };
            assert!(line.unwrap().starts_with("HEAD /shared/docs/.ignore "));
            while !lines.next().unwrap().unwrap().is_empty() {}
            write!(
                reader.get_mut(),
                "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nETag: \"rule\"\r\n\r\n"
            )
            .unwrap();
        }
    });

    let result = run(&storage, async |op| {
        assert!(op.object("docs/.ignore").await?.is_some());
        // Model fs::read_to_string waiting synchronously for CFAPI FETCH_DATA.
        let other = storage.clone();
        thread::spawn(move || {
            run(&other, async |client| {
                tokio::time::timeout(Duration::from_secs(3), client.object("docs/.ignore"))
                    .await
                    .map_err(|_| SyncError::Network)?
            })
        })
        .join()
        .unwrap()
    });
    assert!(result.unwrap().is_some());
    server.join().unwrap();
}

#[test]
fn incremental_saves_detect_new_rule_spellings_and_updates() {
    let tmp = tempfile::tempdir().unwrap();
    let (storage, bucket) = seeded(&[("keep", "base")]);
    let mut b = Binding::prepare(&storage, "docs", tmp.path(), &[]).unwrap();
    let files = BTreeSet::from(["sub/secret.log".to_owned()]);
    run(&storage, async |op| {
        assert!(!b.rules_changed(&op, &files).await?);
        for key in [".ignore", ".IGNORE", "sub/.IgNoRe"] {
            let path = history::journal_key("docs/", key);
            let put = |bytes: &[u8]| {
                bucket
                    .lock()
                    .unwrap()
                    .objects
                    .insert(path.clone(), bytes.to_vec());
            };
            put(b"old");
            assert!(b.rules_changed(&op, &files).await?);
            let mut t = history::Track::new(key);
            t.seen = "old".into();
            t.seen_tag = Some(op.object(&path).await?.unwrap().version.0);
            b.tracks.insert(key.to_owned(), t);
            assert!(!b.rules_changed(&op, &files).await?);
            put(b"new");
            assert!(b.rules_changed(&op, &files).await?);
            bucket.lock().unwrap().objects.remove(&path);
            assert!(b.rules_changed(&op, &files).await?);
            b.tracks.remove(key);
        }
        Ok(())
    })
    .unwrap();
}

#[test]
fn local_remote_and_incremental_scans_agree_on_directory_rules() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::create_dir_all(dir.join("src/cache")).unwrap();
    fs::create_dir(dir.join("build")).unwrap();
    fs::write(
        dir.join(".ignore"),
        "\u{feff}# comment\r\n\r\n*.tmp\r\n.ignore\r\n/root.txt\r\n**/cache/\r\nbuild/\r\n!build/keep.txt\r\n",
    )
    .unwrap();
    fs::write(dir.join("src/.ignore"), "!keep.tmp\n/private.*\n").unwrap();
    let included = [
        ".ignore",
        "src/.ignore",
        "src/keep.tmp",
        "src/root.txt",
        "cache",
        "readme",
    ];
    let excluded = [
        "root.txt",
        "src/drop.tmp",
        "src/private.txt",
        "build/keep.txt",
        "src/cache/a",
    ];
    for path in included
        .iter()
        .chain(&excluded)
        .filter(|p| !local::rule_file(p))
    {
        fs::write(dir.join(path), "file").unwrap();
    }
    let tree = local::walk(dir, |_| Ok(false), None, &Default::default()).unwrap();
    let expected: BTreeSet<String> = included.iter().copied().map(String::from).collect();
    assert_eq!(tree.files, expected);
    assert_eq!(
        tree.pin_changes,
        [
            "root.txt",
            "src/drop.tmp",
            "src/private.txt",
            "build",
            "src/cache"
        ]
        .into_iter()
        .map(|key| (key.to_owned(), true))
        .collect()
    );
    assert!(!tree.dirs.contains("src/cache/"));
    assert!(tree.rules.excludes("src/cache/"));
    assert!(tree.rules.excludes("src/cache/remote.txt"));
    assert!(!tree.rules.excludes("src/.ignore"));
    assert!(tree.rules.excludes("build/.ignore"));
    assert!(!tree.rules.excludes("src/other/private.txt"));

    let mut all = included.to_vec();
    all.extend(excluded);
    let (storage, _requests) = server(vec![
        (OK, listing("")),
        (OK, String::new()),
        (OK, many(&all)),
    ]);
    let binding = Binding::prepare_from(&storage, "docs", dir, &[], Origin::Local).unwrap();
    let events = all
        .iter()
        .filter(|k| !k.ends_with(".ignore"))
        .map(|k| (k.to_string(), false))
        .collect();
    let partial = binding.changed_files(events).unwrap().unwrap();
    assert_eq!(partial.pin_changes, tree.pin_changes);
    assert_eq!(
        partial.files,
        expected
            .iter()
            .filter(|k| !local::rule_file(k))
            .cloned()
            .collect()
    );
    let objects = run(&storage, async |op| {
        op.objects("docs/", &tree.rules, &Default::default()).await
    })
    .unwrap();
    assert_eq!(objects.into_keys().collect::<BTreeSet<_>>(), expected);
}

#[test]
fn report_counts_excluded_directory_contents_and_keeps_unmatched_rules() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().canonicalize().unwrap();
    fs::create_dir_all(dir.join("build/out")).unwrap();
    fs::create_dir(dir.join(".arcsync")).unwrap();
    fs::create_dir(dir.join("src")).unwrap();
    fs::write(
        dir.join(".ignore"),
        "# local\n*.log\n!keep.log\nbuild/\n*.zip\n",
    )
    .unwrap();
    fs::write(dir.join("src/.ignore"), "*.dat\n").unwrap();
    fs::write(dir.join("build/.ignore"), "[").unwrap();
    for name in [
        "a.log",
        "keep.log",
        "build/out/FILE.LOG",
        "build/LICENSE",
        ".arcsync/a.log",
        "src/数据.dat",
        "a.dat",
    ] {
        fs::write(dir.join(name), "").unwrap();
    }
    let report = ExclusionReport::scan(&dir, Uuid::nil(), None).unwrap();
    assert_eq!(
        report.types,
        BTreeMap::from([
            (".log".into(), 2),
            (".dat".into(), 1),
            ("无扩展名".into(), 1)
        ])
    );
    assert_eq!(report.sources.len(), 2);
    assert_eq!(
        report.sources[".ignore"],
        ["*.log", "!keep.log", "build/", "*.zip"]
    );
    assert_eq!(report.sources["src/.ignore"], ["*.dat"]);
    fs::write(dir.join(".ignore"), "build/\n").unwrap();
    let refreshed = ExclusionReport::scan(&dir, Uuid::nil(), None).unwrap();
    assert_eq!(refreshed.types[".log"], 1);
}

#[test]
fn cloud_setup_accepts_shared_rules_and_freezes_excluded_history() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let (storage, _requests) = server(vec![(OK, many(&["a.tmp"]))]);
    fs::write(dir.join(".ignore"), "*.tmp\n").unwrap();
    let mut b = Binding::prepare(&storage, "docs", dir, &[]).unwrap();
    assert!(serde_json::to_value(&b).unwrap().get("excludes").is_none());
    let _guard = b.load_snapshot().unwrap();
    b.tracks
        .insert("a.tmp".into(), history::Track::new("a.tmp"));
    let tree = b.capture_tree(None, &mut None).unwrap();
    assert_eq!(tree.files, BTreeSet::from([".ignore".into()]));
    assert!(b.tracks["a.tmp"].excluded);
    assert!(b.tracks["a.tmp"].pending.is_empty());
    fs::remove_file(dir.join(".ignore")).unwrap();
    fs::write(dir.join("a.tmp"), "new").unwrap();
    assert!(tree.rules.excludes("a.tmp"));
    let next = b.capture_tree(None, &mut None).unwrap();
    assert!(next.files.contains("a.tmp"));
    assert!(!next.rules.excludes("a.tmp"));
}

#[test]
fn invalid_rules_stop_scans_instead_of_uploading_private_files() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let path = dir.join(".ignore");
    for content in [b"*.tmp\n[".as_slice(), &[0xff, 0xfe]] {
        fs::write(&path, content).unwrap();
        assert!(local_files(dir).unwrap_err().message().contains(".ignore"));
    }
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(local_files(dir).is_err());
}

#[test]
fn escaped_prefixes_and_semicolons_are_literal() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::write(
        dir.join(".ignore"),
        "\\!keep\n\\#hash\none;two\nfile[12].txt\n",
    )
    .unwrap();
    let mut rules = local::Rules::default();
    rules.load(dir, "", None, None).unwrap();
    for key in ["!keep", "#hash", "one;two", "file2.txt"] {
        assert!(rules.excludes(key), "{key}");
    }
    assert!(!rules.excludes("one"));
    assert!(!rules.excludes("file3.txt"));
}
