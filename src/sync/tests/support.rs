use super::*;

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    sync::mpsc,
    thread,
    time::Duration,
};

pub(super) fn listing(body: &str) -> String {
    listing_for("docs/", body)
}

pub(super) fn listing_for(prefix: &str, body: &str) -> String {
    listing_page(prefix, body, prefix.is_empty())
}

pub(super) fn listing_page(prefix: &str, body: &str, delimited: bool) -> String {
    let count = body.matches("<Contents>").count() + body.matches("<CommonPrefixes>").count();
    let delimiter = if delimited {
        "<Delimiter>/</Delimiter>"
    } else {
        ""
    };
    let prefix = quick_xml::escape::escape(prefix);
    format!(
        "<ListBucketResult><Name>shared</Name><Prefix>{prefix}</Prefix>{delimiter}<KeyCount>{count}</KeyCount><IsTruncated>false</IsTruncated>{body}</ListBucketResult>"
    )
}

pub(super) fn object(key: &str, etag: &str, size: u64) -> String {
    let prefix = &key[..=key.find('/').unwrap()];
    let key = quick_xml::escape::escape(key);
    listing_for(
        prefix,
        &format!(
            r#"<Contents><Key>{key}</Key><LastModified>2026-01-01T00:00:00Z</LastModified><ETag>"{etag}"</ETag><Size>{size}</Size></Contents>"#
        ),
    )
}

// Exercise the production OpenDAL client over loopback, including request signing,
// prefix encoding, conditional writes, streaming and response parsing.
pub(super) fn server(responses: Vec<(&'static str, String)>) -> (Storage, mpsc::Receiver<String>) {
    server_with_hook(responses, |_| {})
}
pub(super) fn server_with_hook(
    responses: Vec<(&'static str, String)>,
    hook: impl FnMut(&str) + Send + 'static,
) -> (Storage, mpsc::Receiver<String>) {
    signed_server(responses, "AWS4-HMAC-SHA256", hook)
}

pub(super) fn signed_server(
    responses: Vec<(&'static str, String)>,
    algorithm: &'static str,
    mut hook: impl FnMut(&str) + Send + 'static,
) -> (Storage, mpsc::Receiver<String>) {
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
            assert!(headers.contains(&format!("{algorithm} Credential=example-id/")));
            assert!(!headers.contains("example-secret"));
            hook(&headers);
            let is_head = headers.starts_with("HEAD ");
            tx.send(format!("{headers}\r\n{}", String::from_utf8_lossy(&bytes)))
                .unwrap();
            write!(socket,"HTTP/1.1 {status}\r\nETag: \"new\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len()).unwrap();
            if !is_head {
                socket.write_all(body.as_bytes()).unwrap();
            }
        }
    });
    (storage, rx)
}

pub(super) const OK: &str = "200 OK";

pub(super) const AUTOMATIC: SyncSchedule = SyncSchedule {
    enabled: true,
    ..SyncSchedule::NEW
};

impl Binding {
    pub(super) fn sync(&mut self, storage: &Storage) {
        self.sync_with_recycle(storage, |_| Err(RECYCLE), |_, _, _| {});
    }
    pub(super) fn sync_with_recycle(
        &mut self,
        storage: &Storage,
        recycle: impl Fn(&Path) -> Result<()>,
        report: impl FnMut(usize, usize, &str),
    ) {
        self.sync_scope(storage, false, recycle, report);
    }
}

pub(super) fn many(keys: &[&str]) -> String {
    listing(&keys.iter().map(|key|format!(r#"<Contents><Key>docs/{key}</Key><LastModified>2026-01-01T00:00:00Z</LastModified><ETag>"new"</ETag><Size>1</Size></Contents>"#)).collect::<String>())
}
