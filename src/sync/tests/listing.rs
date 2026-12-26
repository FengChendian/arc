use super::*;

#[test]
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn missing_or_mismatched_list_scope_cannot_authorize_deletion() {
    let page = listing("");
    for bad in [
        page.replace("shared", "another"),
        page.replace("docs/", "unrelated/"),
        page.replace("<Name>shared</Name>", ""),
        page.replace("<Prefix>docs/</Prefix>", ""),
        page.replace("<KeyCount>0</KeyCount>", ""),
        page.replace("<KeyCount>0", "<KeyCount>1"),
        listing("<Prefix>docs/</Prefix>"),
        listing("<ContinuationToken>stale</ContinuationToken>"),
    ] {
        let dir = Root::new();
        let (s, bucket) = seeded(&[("a", "x")]);
        let mut b = Binding::prepare(&s, "docs", dir.path(), &[]).unwrap();
        b.sync(&s);
        assert_eq!(b.error, None);
        bucket.lock().unwrap().next_list = Some(bad);
        bucket.lock().unwrap().requests.clear();
        b.sync_with_recycle(&s, |_| panic!("wrong scope"), |_, _, _| {});
        assert_eq!(
            b.error.as_deref(),
            Some(SyncError::InvalidListing.message())
        );
        assert!(b.deletion_list().is_none());
        assert!(dir.path().join("a").is_file());
        assert!(
            bucket
                .lock()
                .unwrap()
                .requests
                .iter()
                .all(|r| r.starts_with("GET "))
        );
    }
}

#[test]
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn nonempty_directory_objects_are_rejected_before_sync_or_deletion() {
    let dir = Root::new();
    let (s, bucket) = seeded(&[("sub/", "")]);
    let bad = object("docs/sub/", "payload", 512);
    bucket.lock().unwrap().next_list = Some(bad.clone());
    let err = Binding::prepare(&s, "docs", dir.path(), &[]).err().unwrap();
    assert!(err.message().contains("非空对象"));
    let mut b = Binding::prepare(&s, "docs", dir.path(), &[]).unwrap();
    b.sync(&s);
    assert_eq!(b.error, None);
    let original = b.versions["sub/"].etag.clone();
    bucket.lock().unwrap().next_list = Some(bad);
    bucket.lock().unwrap().requests.clear();
    fs::remove_dir(dir.path().join("sub")).unwrap();
    b.sync(&s);
    assert!(b.error.as_deref().unwrap().contains("非空对象"));
    assert!(b.deletion_list().is_none());
    assert_eq!(b.versions["sub/"].etag, original);
    assert!(
        bucket
            .lock()
            .unwrap()
            .requests
            .iter()
            .all(|r| r.starts_with("GET "))
    );
}

fn truncated(page: &str, next: &str) -> String {
    page.replace(
        "<IsTruncated>false</IsTruncated>",
        &format!(
            "<IsTruncated>true</IsTruncated><NextContinuationToken>{next}</NextContinuationToken>"
        ),
    )
}

#[test]
fn unsupported_conditional_put_is_not_a_network_outage() {
    let (storage, rx) = server(vec![
        (OK, listing_for("", "<CommonPrefixes><Prefix>other/</Prefix></CommonPrefixes>")),
        (OK, listing("")),
        ("400 Bad Request", "<Error><Code>NotImplemented</Code><Message>private</Message><Header>If-None-Match</Header></Error>".into()),
    ]);
    assert_eq!(directories(&storage).unwrap(), ["other"]);
    let err = run(&storage, async |op| {
        op.objects("docs/", &local::Rules::parse("")?, &Default::default())
            .await?;
        op.create_marker("docs/").await
    })
    .err()
    .unwrap();
    assert!(rx.try_iter().nth(2).unwrap().contains("if-none-match: *"));
    assert!(!err.retryable(), "{err}");
    assert!(err.message().contains("条件写入") && !err.message().contains("private"));
}

#[test]
fn marker_creation_does_not_overwrite_an_object_created_after_listing() {
    let (s, rx) = server(vec![
        (OK, listing("")),
        (
            "412 Precondition Failed",
            "<Error><Code>PreconditionFailed</Code></Error>".into(),
        ),
    ]);
    let result = run(&s, async |op| {
        op.objects("docs/", &local::Rules::parse("")?, &Default::default())
            .await?;
        op.create_marker("docs/").await
    });
    assert_eq!(result.err(), Some(CONFLICT));
    let calls: Vec<_> = rx.try_iter().collect();
    assert_eq!(calls.len(), 2);
    assert!(calls[1].starts_with("PUT /shared/docs/ "));
    assert!(calls[1].contains("if-none-match: *"));
}

#[test]
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn invalid_continuations_stop_before_publishing_first_page() {
    let first = many(&["a"]);
    let next = listing("<ContinuationToken>next</ContinuationToken>");
    for bad in [
        listing(""),
        listing("<ContinuationToken>other</ContinuationToken>"),
        truncated(&next, "next"),
        next.replace("docs/", "other/"),
    ] {
        let dir = Root::new();
        let (s, rx) = server(vec![
            (OK, first.clone()),
            (OK, truncated(&first, "next")),
            (OK, bad),
        ]);
        let mut b = Binding::prepare(&s, "docs", dir.path(), &[]).unwrap();
        b.sync(&s);
        assert_eq!(
            b.error.as_deref(),
            Some(SyncError::InvalidListing.message())
        );
        assert!(local_files(dir.path()).unwrap().is_empty());
        assert_eq!(rx.try_iter().count(), 3);
    }
}

#[test]
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn escaped_prefix_and_continuation_round_trip() {
    let dir = Root::new();
    let first = object("笔记 & 资料/a", "a", 1);
    let second = object("笔记 & 资料/b", "b", 1).replace(
        "</ListBucketResult>",
        "<ContinuationToken>p+2=</ContinuationToken></ListBucketResult>",
    );
    let (s, rx) = server(vec![
        (OK, first.clone()),
        (OK, truncated(&first, "p+2=")),
        (OK, second),
    ]);
    let b = Binding::prepare(&s, "笔记 & 资料", dir.path(), &[]).unwrap();
    let objects = run(&s, async |op| {
        op.objects(&b.prefix, &local::Rules::parse("")?, &Default::default())
            .await
    })
    .unwrap();
    assert!(objects.contains_key("a") && objects.contains_key("b"));
    assert!(
        rx.try_iter()
            .nth(2)
            .unwrap()
            .contains("continuation-token=")
    );
}
