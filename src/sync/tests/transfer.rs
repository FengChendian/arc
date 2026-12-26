use super::*;
const INIT: &str =
    "<InitiateMultipartUploadResult><UploadId>id+1=</UploadId></InitiateMultipartUploadResult>";
const COMPLETE: &str =
    "<CompleteMultipartUploadResult><ETag>new</ETag></CompleteMultipartUploadResult>";
const PART: usize = 8 * 1024 * 1024;
#[test]
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn upload_racing_an_edit_never_mixes_versions() {
    let dir = Root::new();
    let path = dir.path().join("big");

    let (s, rx) = server_with_hook(
        vec![
            (OK, object("docs/", "marker", 0)),
            (OK, listing("")),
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
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn multipart_restarts_at_first_uncommitted_part() {
    let dir = Root::new();

    let (s, rx) = server(vec![
        (OK, object("docs/", "marker", 0)),
        (OK, listing("")),
        (OK, listing("")),
        (OK, INIT.into()),
        (OK, String::new()),
        ("503 Service Unavailable", String::new()),
        (OK, listing("")),
        (OK, String::new()),
        (OK, COMPLETE.into()),
    ]);
    let mut b = Binding::prepare(&s, "docs", dir.path(), &[]).unwrap();
    b.sync(&s);
    assert!(b.error.is_none());
    fs::write(dir.path().join("big"), vec![b'A'; PART + 1]).unwrap();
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
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn pause_keeps_part_receipts_cancel_aborts_session() {
    for cancel in [false, true] {
        let dir = Root::new();

        let (tx, stop) = mpsc::channel::<Binding>();
        let mut responses = vec![
            (OK, object("docs/", "marker", 0)),
            (OK, listing("")),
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
