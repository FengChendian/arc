use super::*;
use crate::workspace::{Kind, Workspace};
use std::{
    io::{BufRead, BufReader},
    net::TcpListener,
    sync::mpsc,
    thread,
    time::Duration,
};

fn listing(body: &str) -> String {
    format!("<ListBucketResult><IsTruncated>false</IsTruncated>{body}</ListBucketResult>")
}

fn object(key: &str, etag: &str, size: u64) -> String {
    listing(&format!(
        r#"<Contents><Key>{key}</Key><LastModified>2026-01-01T00:00:00Z</LastModified><ETag>"{etag}"</ETag><Size>{size}</Size></Contents>"#
    ))
}

// Exercise the production OpenDAL client over loopback, including request signing,
// prefix encoding, conditional writes, streaming and response parsing.
fn server(responses: Vec<(&'static str, String)>) -> (Storage, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let storage = Storage {
        name: "Test".into(),
        bucket: "shared".into(),
        endpoint: format!("http://{}", listener.local_addr().unwrap()),
        access_key_id: "example-id".into(),
        access_key_secret: "example-secret".into(),
        region: "us-east-1".into(),
        credential_id: Some(Uuid::new_v4()),
        ..Default::default()
    };
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for (status, body) in responses {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&socket);
            let mut headers = String::new();
            let mut length = 0;
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).unwrap();
                if n == 0 || line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                headers.push_str(&line);
            }
            let mut bytes = vec![0; length];
            reader.read_exact(&mut bytes).unwrap();
            assert!(headers.contains("AWS4-HMAC-SHA256 Credential=example-id/"));
            assert!(!headers.contains("example-secret"));
            tx.send(format!("{headers}\r\n{}", String::from_utf8_lossy(&bytes)))
                .unwrap();
            write!(socket,"HTTP/1.1 {status}\r\nETag: \"new\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
        }
    });
    (storage, rx)
}

const OK: &str = "200 OK";

#[test]
fn select_prefix_pull_reopen_and_push_edits() {
    let contents = object("alpha/sub/file.txt", "v1", 5);
    let (storage, rx) = server(vec![
        (
            OK,
            listing(
                "<CommonPrefixes><Prefix>beta/</Prefix></CommonPrefixes><CommonPrefixes><Prefix>alpha/</Prefix></CommonPrefixes>",
            ),
        ),
        (OK, contents.clone()),
        (OK, contents.clone()),
        (OK, "hello".into()),
        (OK, contents),
        (OK, String::new()),
        (OK, object("alpha/sub/file.txt", "new", 6)),
    ]);
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(directories(&storage).unwrap(), ["alpha", "beta"]);
    let mut binding = Binding::prepare(&storage, Origin::Cloud, "alpha", dir.path(), &[]).unwrap();
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    let file = dir.path().join("sub/file.txt");
    assert_eq!(fs::read_to_string(&file).unwrap(), "hello");
    let config = tempfile::tempdir().unwrap();
    let path = config.path().join("workspace.json");
    let mut workspace = Workspace::load(Some(path.clone()));
    workspace.storage.push(storage.clone());
    workspace
        .add_entry(Kind::Project, "A", "", Some(binding))
        .unwrap();
    assert!(workspace.validate_directory(&storage, "alpha").is_err());
    assert!(workspace.validate_directory(&storage, "beta").is_ok());
    assert!(
        workspace
            .update_storage(Some(workspace.storage.len() - 1), None)
            .is_err()
    );
    let json = fs::read_to_string(&path).unwrap();
    assert!(!json.contains("example-secret") && !json.contains("example-id"));
    let mut reopened = Workspace::load(Some(path));
    let entry = reopened.entries.last_mut().unwrap();
    assert_eq!(entry.files.len(), 1);
    let binding = entry.binding.as_mut().unwrap();
    assert_eq!(binding.storage_id, storage.id().unwrap());
    fs::write(file, "edited").unwrap();
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    let calls: Vec<_> = rx.try_iter().collect();
    assert_eq!(calls.len(), 7);
    assert!(calls[0].contains("delimiter="));
    for i in [1, 2, 4, 6] {
        assert!(calls[i].contains("prefix=alpha"), "{}", calls[i]);
    }
    assert!(calls[3].starts_with("GET /shared/alpha/sub/file.txt "));
    assert!(calls[3].contains("if-match: \"v1\""));
    assert!(calls[5].starts_with("PUT /shared/alpha/sub/file.txt "));
    assert!(
        calls[5].contains("if-match: \"v1\"") && calls[5].ends_with("edited"),
        "{}",
        calls[5]
    );
}

#[test]
fn local_source_creates_only_a_prefix_and_uploads_new_objects() {
    let (storage, rx) = server(vec![
        (OK, listing("")),
        (OK, String::new()),
        (OK, object("papers/", "marker", 0)),
        (OK, String::new()),
    ]);
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("draft.txt"), "sample").unwrap();
    let mut binding = Binding::prepare(&storage, Origin::Local, "papers", dir.path(), &[]).unwrap();
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    assert!(binding.initial.is_none());
    assert_eq!(binding.files().len(), 1);
    let calls: Vec<_> = rx.try_iter().collect();
    assert!(calls[0].contains("prefix=papers"));
    assert!(calls[1].starts_with("PUT /shared/papers/ "), "{}", calls[1]);
    assert!(calls[3].starts_with("PUT /shared/papers/draft.txt "));
    assert!(
        calls[3].contains("if-none-match: *") && calls[3].ends_with("sample"),
        "{}",
        calls[3]
    );
}

#[test]
fn rejects_occupied_destinations_missing_prefixes_and_denied_access() {
    let (storage, rx) = server(vec![
        (OK, object("docs/", "marker", 0)),
        (OK, listing("")),
        (
            "403 Forbidden",
            "<Error><Code>AccessDenied</Code><Message>private</Message></Error>".into(),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let prepare = |origin| {
        Binding::prepare(&storage, origin, "docs", dir.path(), &[])
            .err()
            .unwrap()
    };
    assert!(prepare(Origin::Local).contains("已存在"));
    assert!(prepare(Origin::Cloud).contains("不存在"));
    let error = prepare(Origin::Local);
    assert!(error.contains("拒绝") && !error.contains("private"));
    fs::write(dir.path().join("existing"), "keep").unwrap();
    assert!(prepare(Origin::Cloud).contains("空"));
    assert!(
        Binding::prepare(
            &storage,
            Origin::Local,
            "docs",
            dir.path(),
            &[dir.path().canonicalize().unwrap()]
        )
        .is_err()
    );
    assert_eq!(rx.try_iter().filter(|r| r.starts_with("GET ")).count(), 3);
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
    assert!(binding.error.as_ref().unwrap().contains("拒绝"));
    assert!(binding.initial.is_some());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    binding.sync(&storage);
    assert!(binding.error.is_none());
    assert_eq!(fs::read_to_string(&path).unwrap(), "one");
    before_save.sync(&storage);
    assert!(before_save.error.is_none());
    assert!(before_save.initial.is_none());
    before_save.sync(&storage);
    assert_eq!(fs::read_to_string(&path).unwrap(), "two");
    fs::write(&path, "old").unwrap();
    before_save.sync(&storage);
    assert!(before_save.error.unwrap().contains(CONFLICT));
    assert_eq!(fs::read_to_string(&path).unwrap(), "old");
    assert!(rx.try_iter().all(|r| r.starts_with("GET ")));
}

#[test]
fn unsafe_or_unrelated_keys_never_reach_disk() {
    let dir = tempfile::tempdir().unwrap();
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
        let list = object(key, "v1", 1);
        let (storage, rx) = server(vec![(OK, list.clone()), (OK, list)]);
        let mut binding =
            Binding::prepare(&storage, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
        binding.sync(&storage);
        assert_eq!(binding.error.as_deref(), Some(UNSAFE));
        assert_eq!(rx.try_iter().count(), 2);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
