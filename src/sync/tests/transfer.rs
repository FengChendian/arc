use super::*;
const PART: usize = 8 * 1024 * 1024;
#[test]
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn upload_racing_an_edit_never_mixes_versions() {
    let dir = Root::new();
    let path = dir.path().join("big");

    let (s, bucket) = seeded(&[]);
    bucket.lock().unwrap().hook = Some(Box::new(move |req| {
        if req.starts_with("POST ") && req.contains("uploads") {
            fs::write(&path, vec![b'B'; PART + 1]).unwrap()
        }
    }));
    let mut b = Binding::prepare(&s, "docs", dir.path(), &[]).unwrap();
    b.sync(&s);
    assert!(b.error.is_none());
    fs::write(dir.path().join("big"), vec![b'A'; PART + 1]).unwrap();
    b.sync(&s);
    assert!(
        b.error
            .as_deref()
            .is_some_and(|s| s.contains(DRIVE_BUSY.message())),
        "{:?}",
        b.error
    );
    let state = bucket.lock().unwrap();
    assert_eq!(state.objects["docs/big"], vec![b'A'; PART + 1]);
    assert!(
        state
            .requests
            .iter()
            .any(|r| r.contains("uploadId=") && r.contains("if-none-match"))
    );
}
#[test]
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn multipart_restarts_at_first_uncommitted_part() {
    let dir = Root::new();

    let (s, bucket) = seeded(&[]);
    bucket.lock().unwrap().fail = Some("partNumber=2".into());
    let mut b = Binding::prepare(&s, "docs", dir.path(), &[]).unwrap();
    b.sync(&s);
    assert!(b.error.is_none());
    fs::write(dir.path().join("big"), vec![b'A'; PART + 1]).unwrap();
    b.sync(&s);
    assert!(b.error.is_some());
    let mut reopened: Binding = serde_json::from_value(serde_json::to_value(b).unwrap()).unwrap();
    reopened.sync(&s);
    assert_eq!(reopened.error, None);
    let calls = bucket.lock().unwrap().requests.clone();
    assert_eq!(
        calls.iter().filter(|r| r.contains("partNumber=1")).count(),
        1
    );
    assert_eq!(
        calls.iter().filter(|r| r.contains("partNumber=2")).count(),
        2
    );
    assert_eq!(
        bucket.lock().unwrap().objects["docs/big"],
        vec![b'A'; PART + 1]
    );
}
#[test]
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn pause_keeps_part_receipts_cancel_aborts_session() {
    for cancel in [false, true] {
        let dir = Root::new();

        let (tx, stop) = mpsc::channel::<Binding>();
        let (s, bucket) = seeded(&[]);
        bucket.lock().unwrap().hook = Some(Box::new(move |headers| {
            if headers.contains("partNumber=1") {
                stop.recv_timeout(Duration::from_secs(10))
                    .unwrap()
                    .stop(cancel);
            }
        }));
        let config = tempfile::tempdir().unwrap();
        let mut w = Workspace::load(Some(config.path().join("workspace.json")));
        let mut b = Binding::prepare(&s, "docs", dir.path(), &[]).unwrap();
        b.sync(&s);
        fs::write(dir.path().join("big"), vec![b'A'; PART + 1]).unwrap();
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
            assert!(
                bucket
                    .lock()
                    .unwrap()
                    .requests
                    .iter()
                    .any(|r| r.starts_with("DELETE ") && r.contains("uploadId="))
            );
        } else {
            let result = w.begin_sync(index).unwrap().run(|_, _, _| {});
            assert_eq!(result.error, None);
            assert!(!has_receipt());
            let requests = bucket.lock().unwrap().requests.clone();
            assert_eq!(
                requests
                    .iter()
                    .filter(|r| r.contains("partNumber=1"))
                    .count(),
                1
            );
            assert!(requests.iter().any(|r| r.contains("partNumber=2")));
        }
    }
}
