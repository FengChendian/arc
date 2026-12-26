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
    assert_eq!(calls.len(), 7);
    assert!(calls[4].starts_with("GET /?versioning "));
    for pair in [&calls[..2], &calls[2..4], &calls[5..]] {
        assert!(pair[0].starts_with("GET /?versioning "));
        assert!(pair[0].contains("AdditionalHeaders=host,"));
        assert!(pair[1].contains("x-oss-forbid-overwrite: true"));
        assert!(!pair[1].contains("if-none-match") && !pair[1].contains("if-match"));
    }
    assert!(calls[1].starts_with("PUT /docs/ "));
    assert!(calls[3].starts_with("PUT /docs/a ") && calls[3].ends_with("abc"));
    assert!(calls[3].contains("content-md5: kAFQmDzST7DWlj99KOF/cg=="));
}

#[test]
fn oss_unsafe_or_unknown_versioning_stops_before_put() {
    for (status, body, expected) in [
        (
            OK,
            "<VersioningConfiguration><Status>Enabled</Status>",
            "无法确认",
        ),
        (
            OK,
            "<VersioningConfiguration><Status>Suspended</Status></VersioningConfiguration>",
            "已暂停版本控制",
        ),
        (OK, "<VersioningConfiguration>", "无法确认"),
        (OK, "<Error/>", "无法确认"),
        (
            OK,
            "<VersioningConfiguration><Status/></VersioningConfiguration>",
            "无法确认",
        ),
        ("403 Forbidden", "private", "拒绝"),
        (
            "403 Forbidden",
            "<Error><Code>AccessDenied</Code></Error>",
            "oss:GetBucketVersioning",
        ),
        (
            "403 Forbidden",
            "<Error><Code>SignatureDoesNotMatch</Code></Error>",
            "签名不匹配",
        ),
        (
            "400 Bad Request",
            "<Error><Code>InvalidArgument</Code><Message>private</Message><EC>0002-00000209</EC></Error>",
            "AdditionalHeaders",
        ),
        (
            "400 Bad Request",
            "<Error><Code>InvalidArgument</Code></Error>",
            "HTTP 400",
        ),
        (
            "404 Not Found",
            "<Error><Code>NoSuchBucket</Code></Error>",
            "找不到存储桶",
        ),
    ] {
        let (result, calls) = with_oss(vec![(status, body.into())], async |op| {
            op.create_marker("docs/").await
        });
        let err = result.unwrap_err();
        assert!(
            !err.retryable() && err.message().contains(expected),
            "{err}"
        );
        assert!(!err.message().contains("private"));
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

const ENABLED: &str = "<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>";
const WROTE: &str = "200 OK\r\nx-oss-version-id: ours";

fn versions(rows: &[(&str, &str)]) -> String {
    let mut page = String::from(
        "<ListVersionsResult><Name>shared</Name><Prefix>docs/a</Prefix><KeyMarker/><VersionIdMarker/><MaxKeys>2</MaxKeys><Delimiter/><IsTruncated>false</IsTruncated>",
    );
    for (i, (id, tag)) in rows.iter().enumerate() {
        let (kind, etag) = if tag.is_empty() {
            ("DeleteMarker", String::new())
        } else {
            ("Version", format!("<ETag>\"{tag}\"</ETag>"))
        };
        page.push_str(&format!("<{kind}><Key>docs/a</Key><VersionId>{id}</VersionId><IsLatest>{}</IsLatest>{etag}</{kind}>", i==0));
    }
    page + "</ListVersionsResult>"
}

#[test]
fn enabled_bucket_creates_updates_and_recreates_deleted_objects() {
    for (base, previous) in [
        (None, vec![]),
        (Some("\"old\""), vec![("prior", "old")]),
        (None, vec![("deleted", "")]),
    ] {
        let mut after = vec![("ours", "new")];
        after.extend(&previous);
        let (result, calls) = with_oss(
            vec![
                (OK, ENABLED.into()),
                (OK, versions(&previous)),
                (WROTE, String::new()),
                (OK, versions(&after)),
            ],
            async |op| {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("a");
                fs::write(&path, "abc").unwrap();
                let io = Transfer {
                    op: &op,
                    control: &Default::default(),
                    cache: dir.path(),
                };
                let v = io.upload("docs/a", &path, base, None).await?;
                assert_eq!(v.digest, hash(&path)?);
                assert_eq!(v.modified, modified(&fs::metadata(&path).unwrap()));
                Ok(v.etag)
            },
        );
        assert_eq!(result.as_deref(), Ok("\"new\""));
        assert_eq!(calls.len(), 4);
        assert!(calls[1].starts_with("GET /?versions&prefix=docs/a&max-keys=2 "));
        assert!(calls[2].starts_with("PUT /docs/a ") && calls[2].ends_with("abc"));
        assert!(!calls[2].contains("forbid-overwrite") && !calls[2].contains("if-match"));
    }
}

#[test]
fn changed_or_unverifiable_base_never_reaches_put() {
    for (base, status, body, message) in [
        (None, OK, versions(&[("id", "new")]), CONFLICT.message()),
        (
            Some("\"old\""),
            OK,
            versions(&[("id", "new")]),
            CONFLICT.message(),
        ),
        (
            Some("\"old\""),
            OK,
            versions(&[("id", "")]),
            CONFLICT.message(),
        ),
        (
            None,
            "403 Forbidden",
            "private".into(),
            "ListObjectVersions",
        ),
        (
            None,
            OK,
            versions(&[]).replace("shared", "another"),
            "版本列表异常",
        ),
        (
            None,
            OK,
            versions(&[("id", "new")]).replace("true", "false"),
            "版本列表异常",
        ),
    ] {
        let (result, calls) = with_oss(vec![(OK, ENABLED.into()), (status, body)], async |op| {
            op.oss
                .as_ref()
                .unwrap()
                .put(&op, "docs/a", base, vec![])
                .await
        });
        assert!(result.unwrap_err().message().contains(message));
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|r| r.starts_with("GET ")));
    }
}

#[test]
fn concurrent_writers_and_missing_receipts_do_not_advance_the_base() {
    for (status, after, expected) in [
        (
            WROTE,
            Some(versions(&[("ours", "new"), ("other", "edit")])),
            "历史版本",
        ),
        (
            WROTE,
            Some(versions(&[("other", "edit"), ("ours", "new")])),
            CONFLICT.message(),
        ),
        (OK, None, "无法核实"),
    ] {
        let mut replies = vec![
            (OK, ENABLED.into()),
            (OK, versions(&[])),
            (status, String::new()),
        ];
        if let Some(page) = after {
            replies.push((OK, page));
        }
        let (result, calls) = with_oss(replies, async |op| op.create_marker("docs/a").await);
        let err = result.unwrap_err();
        assert!(!err.retryable() && err.message().contains(expected));
        assert_eq!(calls.iter().filter(|r| r.starts_with("PUT ")).count(), 1);
        assert!(!calls.iter().any(|r| r.starts_with("DELETE ")));
    }
}

#[test]
fn versioned_multipart_rechecks_before_completing_and_verifies_after() {
    for race in [false, true] {
        let before = versions(&[("prior", "old")]);
        let mut responses = vec![
            (OK, ENABLED.into()), (OK, before.clone()),
            (OK,"<InitiateMultipartUploadResult><UploadId>upload</UploadId></InitiateMultipartUploadResult>".into()),
            (OK,String::new()), (OK,String::new()), (OK,ENABLED.into()),
        ];
        if race {
            responses.extend([
                (OK, versions(&[("changed", "old")])),
                ("204 No Content", String::new()),
            ]);
        } else {
            responses.extend([(OK,before),(WROTE,"<CompleteMultipartUploadResult><ETag>\"new\"</ETag></CompleteMultipartUploadResult>".into()),(OK,versions(&[("ours","new"),("prior","old")]))]);
        }
        let (result, calls) = with_oss(responses, async |op| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a");
            fs::write(&path, vec![b'A'; 8 * 1024 * 1024 + 1]).unwrap();
            let io = Transfer {
                op: &op,
                control: &Default::default(),
                cache: dir.path(),
            };
            Ok(io
                .upload("docs/a", &path, Some("\"old\""), None)
                .await?
                .etag)
        });
        if race {
            assert_eq!(result, Err(CONFLICT));
            assert!(calls[7].starts_with("DELETE /docs/a?uploadId=upload "));
        } else {
            assert_eq!(result.as_deref(), Ok("\"new\""));
            assert!(calls[7].starts_with("POST /docs/a?uploadId=upload "));
            assert!(!calls[7].contains("forbid-overwrite"));
        }
    }
}
