use super::*;
#[test]
fn interrupted_library_upload_resumes_from_the_last_saved_file() {
    let dir = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let path = config.path().join("workspace.json");
    fs::write(dir.path().join("a"), "one").unwrap();
    fs::write(dir.path().join("b"), "two").unwrap();
    let (storage, rx) = server(vec![
        (OK, listing("")),
        (OK, String::new()),
        (OK, object("docs/", "marker", 0)),
        (OK, String::new()),
        (
            "503 Service Unavailable",
            "<Error><Code>SlowDown</Code></Error>".into(),
        ),
        (OK, object("docs/a", "new", 3)),
        (OK, String::new()),
    ]);
    let binding = Binding::prepare(&storage, Origin::Local, "docs", dir.path(), &[]).unwrap();
    let mut workspace = Workspace::load(Some(path.clone()));
    workspace.storage.push(storage.clone());
    workspace
        .add_entry(Kind::Library, "docs", "", Some(binding))
        .unwrap();
    let index = workspace.entries.len() - 1;
    assert!(workspace.set_schedule(index, AUTOMATIC));
    let job = workspace.begin_sync(index).unwrap();
    let mut progress = Vec::new();
    let result = job.run(|n, total, key| {
        progress.push((n, total, key.to_owned()));
    });
    assert_eq!(progress, [(0, 2, "a".into()), (1, 2, "b".into())]);
    assert!(result.will_retry());
    assert!(result.error.as_deref().unwrap().ends_with(" · b"));
    workspace.finish_sync(index, result);

    drop(workspace);
    let mut reopened = Workspace::load(Some(path));
    reopened.storage.push(storage);
    assert_eq!(reopened.entries[index].files.len(), 1);
    assert_eq!(reopened.entries[index].files[0].path, "a");
    assert_eq!(reopened.next_auto_sync(Instant::now()), Some(index));
    let job = reopened.begin_sync(index).unwrap();
    let result = job.run(|_, _, _| {});
    assert_eq!(result.status(), Status::Done);
    reopened.finish_sync(index, result);
    assert_eq!(reopened.entries[index].files.len(), 2);
    let calls: Vec<_> = rx.try_iter().collect();
    assert_eq!(calls.len(), 7);
    assert!(calls[6].starts_with("PUT /shared/docs/b ") && calls[6].ends_with("two"));
}

#[test]
fn interrupted_pull_can_resume_and_conflicting_edits_are_preserved() {
    let first = object("docs/a.txt", "one", 3);
    let second = object("docs/a.txt", "two", 3);
    let third = object("docs/a.txt", "three", 3);
    let (storage, rx) = server(vec![
        (OK, first.clone()),
        (OK, first.clone()),
        (
            "403 Forbidden",
            "<Error><Code>AccessDenied</Code></Error>".into(),
        ),
        (OK, first.clone()),
        (OK, "one".into()),
        (OK, first),
        (OK, "one".into()),
        (OK, second),
        (OK, "two".into()),
        (OK, third),
        (OK, "new".into()),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.txt");
    let mut binding = Binding::prepare(&storage, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
    let mut before_save = binding.clone();
    binding.sync(&storage);
    let record = dir.path().join(".arcsync/versions.json");
    let interrupted = fs::read(&record).unwrap();
    assert!(binding.error.as_ref().unwrap().contains("拒绝"));
    assert!(binding.initial.is_some());
    assert!(local_files(dir.path()).unwrap().is_empty());
    binding.sync(&storage);
    assert!(binding.error.is_none());
    assert_eq!(fs::read_to_string(&path).unwrap(), "one");
    fs::write(record, interrupted).unwrap();
    before_save.sync(&storage);
    assert!(before_save.error.is_none());
    assert!(before_save.initial.is_none());
    before_save.sync(&storage);
    assert_eq!(fs::read_to_string(&path).unwrap(), "two");
    fs::write(&path, "old").unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000))
        .unwrap();
    before_save.sync(&storage);
    assert!(before_save.error.unwrap().contains(CONFLICT.message()));
    assert_eq!(fs::read_to_string(&path).unwrap(), "old");
    assert!(rx.try_iter().all(|r| r.starts_with("GET ")));
}

const INIT: &str =
    "<InitiateMultipartUploadResult><UploadId>id+1=</UploadId></InitiateMultipartUploadResult>";
const COMPLETE: &str =
    "<CompleteMultipartUploadResult><ETag>new</ETag></CompleteMultipartUploadResult>";
const PART: usize = 8 * 1024 * 1024;
#[test]
fn upload_racing_an_edit_never_mixes_versions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big");
    fs::write(&path, vec![b'A'; PART + 1]).unwrap();
    let (s, rx) = server_with_hook(
        vec![
            (OK, listing("")),
            (OK, String::new()),
            (OK, listing("")),
            (OK, INIT.into()),
            (OK, String::new()),
            (OK, String::new()),
            (OK, COMPLETE.into()),
        ],
        move |request| {
            if request.starts_with("POST ") && request.contains("uploads") {
                fs::write(&path, vec![b'B'; PART + 1]).unwrap()
            }
        },
    );
    let mut b = Binding::prepare(&s, Origin::Local, "docs", dir.path(), &[]).unwrap();
    b.sync(&s);
    assert!(
        b.error
            .as_deref()
            .is_some_and(|s| s.contains(DRIVE_BUSY.message())),
        "{:?}",
        b.error
    );
    let calls: Vec<_> = rx.try_iter().collect();
    assert_eq!(calls.len(), 7);
    for part in &calls[4..6] {
        assert!(
            part.split_once("\r\n\r\n")
                .unwrap()
                .1
                .bytes()
                .all(|b| b == b'A')
        );
    }
    assert!(calls[6].contains("if-none-match: *"));
}
#[test]
fn multipart_restarts_at_first_uncommitted_part() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("big"), vec![b'A'; PART + 1]).unwrap();
    let (s, rx) = server(vec![
        (OK, listing("")),
        (OK, String::new()),
        (OK, listing("")),
        (OK, INIT.into()),
        (OK, String::new()),
        ("503 Service Unavailable", String::new()),
        (OK, listing("")),
        (OK, String::new()),
        (OK, COMPLETE.into()),
    ]);
    let mut b = Binding::prepare(&s, Origin::Local, "docs", dir.path(), &[]).unwrap();
    b.sync(&s);
    assert!(b.error.is_some());
    let mut reopened: Binding = serde_json::from_value(serde_json::to_value(b).unwrap()).unwrap();
    reopened.sync(&s);
    assert_eq!(reopened.error, None);
    let calls: Vec<_> = rx.try_iter().collect();
    assert_eq!(
        calls.iter().filter(|r| r.contains("partNumber=1")).count(),
        1
    );
    assert!(calls[7].contains("partNumber=2") && calls[7].ends_with('A'));
}
#[test]
fn ranged_download_resumes_with_same_etag_without_publishing_partial_file() {
    let dir = tempfile::tempdir().unwrap();
    let list = object("docs/big", "one", (PART + 1) as u64);
    let (s, rx) = server(vec![
        (OK, list.clone()),
        (OK, list.clone()),
        (
            "206 Partial Content\r\nContent-Range: bytes 0-8388607/8388609",
            "A".repeat(PART),
        ),
        (
            "503 Service Unavailable",
            "<Error><Code>SlowDown</Code></Error>".into(),
        ),
        (OK, list),
        (
            "206 Partial Content\r\nContent-Range: bytes 8388608-8388608/8388609",
            "B".into(),
        ),
    ]);
    let mut b = Binding::prepare(&s, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
    b.sync(&s);
    let path = dir.path().join("big");
    assert!(!path.exists());
    let mut reopened: Binding = serde_json::from_value(serde_json::to_value(b).unwrap()).unwrap();
    reopened.sync(&s);
    let calls: Vec<_> = rx.try_iter().collect();
    assert_eq!(
        reopened.error,
        None,
        "{:?}",
        calls
            .iter()
            .map(|x| x.lines().take(2).collect::<Vec<_>>())
            .collect::<Vec<_>>()
    );
    let bytes = fs::read(path).unwrap();
    assert_eq!(bytes.len(), PART + 1);
    assert_eq!(bytes[PART], b'B');
    assert!(
        calls[5].contains("range: bytes=8388608-8388608") && calls[5].contains("if-match: \"one\"")
    );
}

#[test]
fn pause_keeps_part_receipts_cancel_aborts_session() {
    for cancel in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("big"), vec![b'A'; PART + 1]).unwrap();
        let (tx, stop) = mpsc::channel::<Binding>();
        let mut responses = vec![
            (OK, listing("")),
            (OK, String::new()),
            (OK, listing("")),
            (OK, INIT.into()),
            (OK, String::new()),
        ];
        if cancel {
            responses.push(("204 No Content", String::new()));
        } else {
            responses.extend([
                (OK, listing("")),
                (OK, String::new()),
                (OK, COMPLETE.into()),
            ]);
        }
        let (s, rx) = server_with_hook(responses, move |headers| {
            if headers.contains("partNumber=1") {
                stop.recv_timeout(Duration::from_secs(10))
                    .unwrap()
                    .stop(cancel);
            }
        });
        let config = tempfile::tempdir().unwrap();
        let mut w = Workspace::load(Some(config.path().join("workspace.json")));
        let b = Binding::prepare(&s, Origin::Local, "docs", dir.path(), &[]).unwrap();
        w.storage.push(s);
        let index = w.entries.len();
        w.add_entry(Kind::Library, "docs", "", Some(b)).unwrap();
        let job = w.begin_sync(index).unwrap();
        tx.send(w.entries[index].binding.as_ref().unwrap().clone())
            .unwrap();
        let result = job.run(|_, _, _| {});
        assert_eq!(result.status(), Status::Paused);
        let (done, total, speed, eta) = result.transfer_stats().unwrap();
        assert_eq!((done, total), (PART as u64, PART as u64 + 1));
        assert!(speed > 0 && eta > 0);
        w.finish_sync(index, result);
        let has_receipt = || {
            fs::read_dir(dir.path().join(".arcsync")).unwrap().any(|f| {
                f.unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("upload-")
            })
        };
        assert_eq!(has_receipt(), !cancel);
        if cancel {
            let last = rx.try_iter().last().unwrap();
            assert!(last.starts_with("DELETE ") && last.contains("uploadId="));
        } else {
            let result = w.begin_sync(index).unwrap().run(|_, _, _| {});
            assert_eq!(result.error, None);
            assert!(!has_receipt());
            let requests: Vec<_> = rx.try_iter().collect();
            assert_eq!(
                requests
                    .iter()
                    .filter(|r| r.contains("partNumber=1"))
                    .count(),
                1
            );
            assert!(requests[6].contains("partNumber=2"));
        }
    }
}
