use super::*;

const EMPTY: &str = "<?xml version=\"1.0\"?>\n<VersioningConfiguration/>\n";

fn with_oss<T>(
    responses: Vec<(&'static str, String)>,
    check: impl AsyncFnOnce(Session) -> Result<T>,
) -> (Result<T>, Vec<String>) {
    let (storage, rx) = signed_server(responses, "OSS4-HMAC-SHA256", |_| {});
    let result = run(&storage, async |mut op| {
        op.oss = Some(oss::Client::new(&storage, format!("{}/", storage.endpoint)));
        check(op).await
    });
    (result, rx.try_iter().collect())
}

#[test]
fn oss_endpoint_uses_one_bucket_and_escapes_keys() {
    for endpoint in [
        "https://oss-cn-hangzhou.aliyuncs.com",
        "https://shared.oss-cn-hangzhou.aliyuncs.com/",
    ] {
        let mut storage = Storage::test_profile(endpoint).unwrap();
        storage.bucket = "shared".into();
        let client = oss::Client::for_storage(&storage).unwrap().unwrap();
        assert_eq!(
            client.url("docs/中 +%"),
            "https://shared.oss-cn-hangzhou.aliyuncs.com/docs/%E4%B8%AD%20%2B%25"
        );
    }
    let storage = Storage::test_profile("https://s3.amazonaws.com").unwrap();
    assert!(oss::Client::for_storage(&storage).unwrap().is_none());
}

#[test]
fn oss_directory_and_file_creation_never_replace_an_existing_object() {
    let (result, calls) = with_oss(
        vec![
            (OK, EMPTY.into()),
            (OK, String::new()),
            (OK, EMPTY.into()),
            (OK, String::new()),
            (OK, EMPTY.into()),
            (
                "409 Conflict",
                "<Error><Code>FileAlreadyExists</Code></Error>".into(),
            ),
        ],
        async |op| {
            assert_eq!(op.create_marker("docs/").await?, "\"new\"");
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a");
            fs::write(&path, "abc").unwrap();
            let io = Transfer {
                op: &op,
                control: &Default::default(),
                cache: dir.path(),
            };
            let v = io.upload("docs/a", &path, None, None).await?;
            assert_eq!(v.etag, "\"new\"");
            let err = io
                .upload("docs/a", &path, Some(&v.etag), None)
                .await
                .err()
                .unwrap();
            assert!(!err.retryable() && err.message().contains("安全覆盖"));
            op.create_marker("other/").await
        },
    );
    assert_eq!(result, Err(CONFLICT));
    assert_eq!(calls.len(), 6);
    for pair in calls.as_chunks::<2>().0 {
        assert!(pair[0].starts_with("GET /?versioning "));
        assert!(pair[1].contains("x-oss-forbid-overwrite: true"));
        assert!(!pair[1].contains("if-none-match") && !pair[1].contains("if-match"));
    }
    assert!(calls[1].starts_with("PUT /docs/ "));
    assert!(calls[3].starts_with("PUT /docs/a ") && calls[3].ends_with("abc"));
    assert!(calls[3].contains("content-md5: kAFQmDzST7DWlj99KOF/cg=="));
}

#[test]
fn oss_unsafe_or_unknown_versioning_stops_before_put() {
    for response in [
        (
            OK,
            "<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>",
        ),
        (
            OK,
            "<VersioningConfiguration><Status>Suspended</Status></VersioningConfiguration>",
        ),
        (OK, "<VersioningConfiguration>"),
        (OK, "<Error/>"),
        ("403 Forbidden", "private"),
    ] {
        let (result, calls) = with_oss(vec![(response.0, response.1.into())], async |op| {
            op.create_marker("docs/").await
        });
        let err = result.unwrap_err();
        assert!(!err.retryable() && err.message().contains("版本控制"));
        assert_eq!(calls.len(), 1);
        assert!(calls[0].starts_with("GET /?versioning "));
    }
}

#[test]
fn oss_multipart_protects_the_final_commit() {
    let init =
        "<InitiateMultipartUploadResult><UploadId>id+1=</UploadId></InitiateMultipartUploadResult>";
    let complete =
        "<CompleteMultipartUploadResult><ETag>final</ETag></CompleteMultipartUploadResult>";
    let (result, calls) = with_oss(
        vec![
            (OK, EMPTY.into()),
            (OK, init.into()),
            (OK, String::new()),
            (OK, String::new()),
            (OK, EMPTY.into()),
            (OK, complete.into()),
        ],
        async |op| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("big");
            fs::write(&path, vec![b'A'; 8 * 1024 * 1024 + 1]).unwrap();
            let io = Transfer {
                op: &op,
                control: &Default::default(),
                cache: dir.path(),
            };
            Ok(io.upload("docs/big", &path, None, None).await?.etag)
        },
    );
    assert_eq!(result.as_deref(), Ok("final"));
    assert_eq!(calls.len(), 6);
    assert!(calls[0].starts_with("GET /?versioning "));
    assert!(calls[1].starts_with("POST /docs/big?uploads "));
    assert!(calls[4].starts_with("GET /?versioning "));
    assert!(calls[5].starts_with("POST /docs/big?uploadId=id%2B1%3D "));
    assert!(calls[5].contains("x-oss-forbid-overwrite: true"));
    assert!(!calls[5].contains("if-none-match"));
}
