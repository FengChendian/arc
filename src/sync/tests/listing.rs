use super::*;

#[test]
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
        let dir = tempfile::tempdir().unwrap();
        let list = many(&["a"]);
        let (s, rx) = server(vec![
            (OK, list.clone()),
            (OK, list),
            (OK, "1".into()),
            (OK, bad),
        ]);
        let mut b = Binding::prepare(&s, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
        b.sync(&s);
        assert_eq!(b.error, None);
        b.sync_with_recycle(&s, |_| panic!("wrong scope"), |_, _, _| {});
        assert_eq!(
            b.error.as_deref(),
            Some(SyncError::InvalidListing.message())
        );
        assert!(b.deletion_list().is_none());
        assert_eq!(fs::read(dir.path().join("a")).unwrap(), b"1");
        assert!(rx.try_iter().all(|r| r.starts_with("GET ")));
    }
}

#[test]
fn nonempty_directory_objects_are_rejected_before_sync_or_deletion() {
    let dir = tempfile::tempdir().unwrap();
    let marker = object("docs/sub/", "dir", 0);
    let bad = object("docs/sub/", "payload", 512);
    let (s, rx) = server(vec![
        (OK, bad.clone()),
        (OK, marker.clone()),
        (OK, marker),
        (OK, bad),
    ]);
    let err = Binding::prepare(&s, Origin::Cloud, "docs", dir.path(), &[])
        .err()
        .unwrap();
    assert!(err.message().contains("非空对象"));
    let mut b = Binding::prepare(&s, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
    b.sync(&s);
    assert_eq!(b.error, None);
    fs::remove_dir(dir.path().join("sub")).unwrap();
    b.sync(&s);
    assert!(b.error.as_deref().unwrap().contains("非空对象"));
    assert!(b.deletion_list().is_none());
    assert_eq!(b.versions["sub/"].etag, "\"dir\"");
    assert!(rx.try_iter().all(|r| r.starts_with("GET ")));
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
    let dir = tempfile::tempdir().unwrap();
    let (storage, rx) = server(vec![
        (OK, listing_for("", "<CommonPrefixes><Prefix>other/</Prefix></CommonPrefixes>")),
        (OK, listing("")),
        ("400 Bad Request", "<Error><Code>NotImplemented</Code><Message>private</Message><Header>If-None-Match</Header></Error>".into()),
    ]);
    assert_eq!(directories(&storage).unwrap(), ["other"]);
    let err = Binding::prepare(&storage, Origin::Local, "docs", dir.path(), &[])
        .err()
        .unwrap();
    assert!(rx.try_iter().nth(2).unwrap().contains("if-none-match: *"));
    assert!(!err.retryable(), "{err}");
    assert!(err.message().contains("条件写入") && !err.message().contains("private"));
}

#[test]
fn marker_creation_does_not_overwrite_an_object_created_after_listing() {
    let dir = tempfile::tempdir().unwrap();
    let (s, rx) = server(vec![
        (OK, listing("")),
        (
            "412 Precondition Failed",
            "<Error><Code>PreconditionFailed</Code></Error>".into(),
        ),
    ]);
    let result = Binding::prepare(&s, Origin::Local, "docs", dir.path(), &[]);
    assert_eq!(result.err(), Some(CONFLICT));
    let calls: Vec<_> = rx.try_iter().collect();
    assert_eq!(calls.len(), 2);
    assert!(calls[1].starts_with("PUT /shared/docs/ "));
    assert!(calls[1].contains("if-none-match: *"));
}

#[test]
fn invalid_continuations_stop_before_publishing_first_page() {
    let first = many(&["a"]);
    let next = listing("<ContinuationToken>next</ContinuationToken>");
    for bad in [
        listing(""),
        listing("<ContinuationToken>other</ContinuationToken>"),
        truncated(&next, "next"),
        next.replace("docs/", "other/"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (s, rx) = server(vec![
            (OK, first.clone()),
            (OK, truncated(&first, "next")),
            (OK, bad),
        ]);
        let mut b = Binding::prepare(&s, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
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
fn escaped_prefix_and_continuation_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let first = object("笔记 & 资料/a", "a", 1);
    let second = object("笔记 & 资料/b", "b", 1).replace(
        "</ListBucketResult>",
        "<ContinuationToken>p+2=</ContinuationToken></ListBucketResult>",
    );
    let (s, rx) = server(vec![
        (OK, first.clone()),
        (OK, truncated(&first, "p+2=")),
        (OK, second),
        (OK, "1".into()),
        (OK, "2".into()),
    ]);
    let mut b = Binding::prepare(&s, Origin::Cloud, "笔记 & 资料", dir.path(), &[]).unwrap();
    b.sync(&s);
    assert_eq!(b.error, None);
    assert_eq!(fs::read(dir.path().join("a")).unwrap(), b"1");
    assert_eq!(fs::read(dir.path().join("b")).unwrap(), b"2");
    assert!(
        rx.try_iter()
            .nth(2)
            .unwrap()
            .contains("continuation-token=")
    );
}
