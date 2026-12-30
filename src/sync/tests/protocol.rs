use super::*;
use history::{Content, Graph, Intent, Log, Plan, Step, Track};
use sha2::{Digest, Sha256};
use std::{
    io::{BufRead, BufReader, Read},
    net::TcpListener,
    sync::{Arc, Mutex},
    thread,
};

fn file(bytes: &str) -> Content {
    Content::File {
        sha256: hex::encode(Sha256::digest(bytes)),
        size: bytes.len() as u64,
    }
}
fn intent(t: &Track, g: &Graph, device: Uuid) -> Intent {
    Intent {
        op: Uuid::new_v4(),
        device,
        base: g.rev(),
        before: g.tag(),
        steps: t.pending.clone(),
        copy: None,
    }
}

#[test]
fn offline_steps_are_anchored_to_the_real_revision() {
    let id = Uuid::new_v4();
    let mut t = Track::new("part");
    assert!(t.observe(file("a"), id));
    assert!(!t.observe(file("a"), id));
    let first = t.tip().unwrap().clone();
    assert!(t.observe(file("b"), id));
    assert!(t.observe(file("a"), id));
    assert_ne!(t.tip().unwrap().rev, first.rev);
    assert_eq!(t.pending[2].parents, [t.pending[1].rev]);
    assert_eq!(Graph::default().decide(&t), Ok(Plan::Push));
    let mut g = Graph::default();
    t.base = Some(history::Head {
        step: first.clone(),
        etag: Some("tag".into()),
    });
    assert_eq!(g.decide(&t), Err(history::BAD));
    g.nodes.insert(first.rev, first);
    g.head = t.base.clone();
    t.pending.clear();
    assert_eq!(g.decide(&t), Ok(Plan::Idle));
    let mut other = t.clone();
    t.observe(file("d"), id);
    other.observe(file("b"), id);
    other.observe(file("a"), id);
    g.head = Some(history::Head {
        step: other.tip().unwrap().clone(),
        etag: Some("tag".into()),
    });
    assert_eq!(g.decide(&t), Ok(Plan::Conflict));
    t.pending.clear();
    assert_eq!(g.decide(&t), Ok(Plan::Pull));
    t.observe(Content::Deleted, id);
    assert_eq!(g.decide(&t), Ok(Plan::Conflict));
    g.head.as_mut().unwrap().step.content = Content::Deleted;
    assert_eq!(g.decide(&t), Ok(Plan::Merge));
}

// Stateful signed loopback object store. Unlike fixed response scripts this
// checks offsets, ETags, range boundaries and actual payloads across clients.
type Hook = Box<dyn FnMut(&str) + Send>;
#[derive(Default)]
pub(super) struct Bucket {
    pub objects: BTreeMap<String, Vec<u8>>,
    pub writes: Vec<String>,
    pub requests: Vec<String>,
    pub next_list: Option<String>,
    pub fail: Option<String>,
    pub hook: Option<Hook>,
    parts: BTreeMap<usize, Vec<u8>>,
    lose_commit: bool,
    pub(super) fail_commit: bool,
}
fn tag(data: &[u8]) -> String {
    format!("\"{}\"", hex::encode(Sha256::digest(data)))
}
pub(super) type Store = Arc<Mutex<Bucket>>;
pub(super) fn seeded(items: &[(&str, &str)]) -> (Storage, Store) {
    let (s, b) = serve();
    let mut state = b.lock().unwrap();
    state.objects.insert("docs/".into(), vec![]);
    for (k, v) in items {
        state
            .objects
            .insert(format!("docs/{k}"), v.as_bytes().to_vec());
    }
    drop(state);
    (s, b)
}
#[cfg(windows)]
pub(super) fn join(s: &Storage) -> (Root, Binding) {
    let dir = Root::new();
    let mut b = Binding::prepare(s, "docs", dir.path(), &[]).unwrap();
    b.sync(s);
    assert_eq!(b.error, None);
    (dir, b)
}
pub(super) fn serve() -> (Storage, Arc<Mutex<Bucket>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let storage = Storage {
        name: "test".into(),
        bucket: "shared".into(),
        endpoint: format!("http://{}", listener.local_addr().unwrap()),
        access_key_id: "example-id".into(),
        access_key_secret: "example-secret".into(),
        region: "us-east-1".into(),
        credential_id: Some(Uuid::new_v4()),
        ..Default::default()
    };
    let bucket = Arc::new(Mutex::new(Bucket::default()));
    let weak = Arc::downgrade(&bucket);
    listener.set_nonblocking(true).unwrap();
    thread::spawn(move || {
        while weak.strong_count() > 0 {
            let Ok((mut socket, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(1));
                continue;
            };
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut r = BufReader::new(&socket);
            let mut line = String::new();
            if r.read_line(&mut line).unwrap_or(0) == 0 {
                continue;
            }
            let mut fields = line.split_whitespace();
            let method = fields.next().unwrap();
            let url =
                url::Url::parse(&format!("http://localhost{}", fields.next().unwrap())).unwrap();
            let query: BTreeMap<_, _> = url.query_pairs().into_owned().collect();
            let raw = url.path().strip_prefix("/shared/").unwrap_or("");
            let key = url::form_urlencoded::parse(format!("path={raw}").as_bytes())
                .next()
                .unwrap()
                .1
                .to_string();
            let mut headers = BTreeMap::new();
            loop {
                let mut h = String::new();
                r.read_line(&mut h).unwrap();
                let Some((n, v)) = h.split_once(':') else {
                    break;
                };
                headers.insert(n.to_ascii_lowercase(), v.trim().to_string());
            }
            assert!(headers.contains_key("authorization"));
            let mut bytes = vec![
                0;
                headers
                    .get("content-length")
                    .map_or(0, |s| s.parse().unwrap())
            ];
            r.read_exact(&mut bytes).unwrap();
            let Some(bucket) = weak.upgrade() else { break };
            let mut b = bucket.lock().unwrap();
            let old = b.objects.get(&key).cloned();
            let mut extra = String::new();
            let mut status = "200 OK";
            let mut body = Vec::new();
            let request = format!("{} {:?}", line.trim(), headers);
            b.requests.push(request.clone());
            if let Some(hook) = b.hook.as_mut() {
                hook(&request)
            }
            if b.fail_commit
                && key.ends_with(".jsonl")
                && String::from_utf8_lossy(&bytes).contains("\"type\":\"commit\"")
            {
                b.fail_commit = false;
                status = "503 Service Unavailable";
            } else if b.fail.as_ref().is_some_and(|f| request.contains(f)) {
                if method != "GET" {
                    b.fail = None;
                }
                if method == "GET" {
                    status = "412 Precondition Failed";
                    body = b"<Error><Code>PreconditionFailed</Code></Error>".to_vec()
                } else {
                    status = "503 Service Unavailable";
                }
            } else if query.contains_key("uploads") {
                b.parts.clear();
                body=b"<InitiateMultipartUploadResult><UploadId>id+1=</UploadId></InitiateMultipartUploadResult>".to_vec()
            } else if let Some(src) = headers
                .get("x-amz-copy-source")
                .or_else(|| headers.get("x-oss-copy-source"))
            {
                assert!(bytes.is_empty());
                let src = opendal::raw::percent_decode_path(src.strip_prefix("/shared/").unwrap());
                let data = b.objects.get(&src).cloned().unwrap();
                let condition = headers
                    .get("x-amz-copy-source-if-match")
                    .or_else(|| headers.get("x-oss-copy-source-if-match"));
                if condition != Some(&tag(&data)) || old.is_some() {
                    status = "412 Precondition Failed";
                } else {
                    assert!(
                        headers.contains_key("if-none-match")
                            || headers.contains_key("x-oss-forbid-overwrite")
                    );
                    body = format!(
                        "<CopyObjectResult><ETag>{}</ETag></CopyObjectResult>",
                        tag(&data)
                    )
                    .into_bytes();
                    b.objects.insert(key.clone(), data);
                    b.writes.push(key.clone());
                }
            } else if let Some(n) = query.get("partNumber") {
                b.parts.insert(n.parse().unwrap(), bytes);
            } else if query.contains_key("uploadId") && method == "DELETE" {
                b.parts.clear();
                status = "204 No Content"
            } else if query.contains_key("uploadId") && method == "POST" {
                let data: Vec<_> = b.parts.values().flatten().copied().collect();
                body=format!("<CompleteMultipartUploadResult><ETag>{}</ETag></CompleteMultipartUploadResult>",tag(&data)).into_bytes();
                b.objects.insert(key.clone(), data);
                b.writes.push(key.clone());
            } else if query.contains_key("versioning") {
                body = b"<VersioningConfiguration/>".to_vec();
            } else if query.contains_key("list-type") {
                let prefix = &query["prefix"];
                let xml=b.objects.iter().filter(|(k,_)|k.starts_with(prefix)).map(|(k,v)|format!("<Contents><Key>{k}</Key><LastModified>2026-01-01T00:00:00Z</LastModified><ETag>{}</ETag><Size>{}</Size></Contents>",tag(v),v.len())).collect::<String>();
                body = b
                    .next_list
                    .take()
                    .unwrap_or_else(|| {
                        listing_page(
                            prefix,
                            &xml,
                            query.get("delimiter").is_some_and(|d| d == "/"),
                        )
                    })
                    .into_bytes();
            } else if headers
                .get("if-match")
                .is_some_and(|s| Some(s) != old.as_deref().map(tag).as_ref())
                || (old.is_some()
                    && (headers.contains_key("if-none-match")
                        || headers.contains_key("x-oss-forbid-overwrite")))
            {
                status = "412 Precondition Failed";
                body = b"<Error><Code>PreconditionFailed</Code></Error>".to_vec();
            } else if method == "POST" && query.contains_key("append") {
                assert!(headers["authorization"].starts_with("OSS4-HMAC-SHA256"));
                let pos = query["position"].parse::<usize>().unwrap();
                if old.as_ref().map_or(0, Vec::len) != pos {
                    status = "409 Conflict";
                    body = b"<Error><Code>PositionNotEqualToLength</Code></Error>".to_vec()
                } else {
                    b.objects.entry(key.clone()).or_default().extend(&bytes);
                    b.writes.push(key.clone());
                    extra = format!("x-oss-next-append-position: {}\r\n", pos + bytes.len());
                    if b.lose_commit
                        && String::from_utf8_lossy(&bytes).contains("\"type\":\"commit\"")
                    {
                        b.lose_commit = false;
                        status = "503 Service Unavailable";
                    }
                }
            } else if method == "PUT" {
                b.objects.insert(key.clone(), bytes);
                b.writes.push(key.clone());
            } else if method == "DELETE" {
                b.objects.remove(&key);
                b.writes.push(key.clone());
                status = "204 No Content";
            } else if let Some(data) = old {
                body = data;
                if let Some(range) = headers.get("range") {
                    let (start, end) = range
                        .strip_prefix("bytes=")
                        .unwrap()
                        .split_once('-')
                        .unwrap();
                    let start: usize = start.parse().unwrap();
                    let end = end.parse().unwrap_or(body.len() - 1);
                    extra = format!("Content-Range: bytes {start}-{end}/{}\r\n", body.len());
                    body = body[start..=end].to_vec();
                    status = "206 Partial Content";
                }
            } else {
                status = "404 Not Found";
                body = b"<Error><Code>NoSuchKey</Code></Error>".to_vec()
            }
            let etag = b.objects.get(&key).map_or_else(|| tag(&body), |v| tag(v));
            write!(socket,"HTTP/1.1 {status}\r\nETag: {etag}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",body.len()).unwrap();
            if method != "HEAD" {
                let _ = socket.write_all(&body);
            }
        }
    });
    (storage, bucket)
}

async fn log(op: &Session, t: &mut Track, repo: Uuid) -> Result<Log> {
    let stat = op.object(&history::journal_key("docs/", &t.key)).await?;
    history::read_log(op, "docs/", repo, t, stat.as_ref()).await
}
#[test]
fn concurrent_clients_commit_only_one_body_then_merge_or_tombstone() {
    for oss in [true, false] {
        let (storage, bucket) = serve();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let path = dir.join("a");
        let repo = Uuid::new_v4();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        run(&storage, async |mut op| {
            if oss {
                op.oss = Some(oss::Client::new(
                    &storage,
                    format!("{}/shared/", storage.endpoint),
                ))
            }
            let control = job::Control::default();
            let io = Transfer {
                op: &op,
                cache: dir,
                control: &control,
            };
            let mut t = Track::new("a");
            let mut g = log(&op, &mut t, repo).await?;
            t.observe(file("base"), a);
            fs::write(&path, "base").unwrap();
            let i = intent(&t, &g.graph, a);
            bucket.lock().unwrap().lose_commit = oss;
            let h = history::publish(&io, "docs/a", &path, dir, &mut t, &mut g, i).await?;
            t.accept(h);
            let mut peer = t.clone();
            let mut stale = log(&op, &mut peer, repo).await?;
            peer.observe(file("offline"), b);
            t.observe(file("intermediate"), a);
            t.observe(file("new"), a);
            fs::write(&path, "new").unwrap();
            let i = intent(&t, &g.graph, a);
            let h = history::publish(&io, "docs/a", &path, dir, &mut t, &mut g, i).await?;
            t.accept(h);
            let old = intent(&peer, &stale.graph, b);
            assert_eq!(
                history::publish(&io, "docs/a", &path, dir, &mut peer, &mut stale, old)
                    .await
                    .err(),
                Some(history::RETRY)
            );
            let mut latest = log(&op, &mut peer, repo).await?;
            assert_eq!(latest.graph.decide(&peer), Ok(Plan::Conflict));
            assert_eq!(latest.graph.nodes.len(), 3);
            peer.observe(file("new"), b);
            assert_eq!(latest.graph.decide(&peer), Ok(Plan::Merge));
            let mut i = intent(&peer, &latest.graph, b);
            i.steps.push(Step::new(
                file("new"),
                vec![latest.graph.rev().unwrap(), peer.tip().unwrap().rev],
                b,
            ));
            let h = history::publish(&io, "docs/a", &path, dir, &mut peer, &mut latest, i).await?;
            peer.accept(h);
            let mut current = log(&op, &mut t, repo).await?;
            assert_eq!(current.graph.decide(&t), Ok(Plan::Pull));
            assert_eq!(current.graph.head.as_ref().unwrap().step.parents.len(), 2);
            {
                let bucket = bucket.lock().unwrap();
                assert_eq!(bucket.objects["docs/a"], b"new");
                assert_eq!(
                    bucket
                        .writes
                        .iter()
                        .filter(|p| p.as_str() == "docs/a")
                        .count(),
                    2
                );
                let bytes = &bucket.objects["docs/.arcsync/history/a.jsonl"];
                assert_eq!(std::str::from_utf8(bytes).unwrap().lines().count(), 5);
            }
            t.accept(current.graph.head.clone().unwrap());
            fs::remove_file(&path).unwrap();
            t.observe(Content::Deleted, a);
            let i = intent(&t, &current.graph, a);
            history::publish(&io, "docs/a", &path, dir, &mut t, &mut current, i).await?;
            let last = log(&op, &mut peer, repo).await?;
            assert_eq!(last.graph.decide(&peer), Ok(Plan::Pull));
            assert!(last.graph.head.unwrap().step.content.deleted());
            assert!(!bucket.lock().unwrap().objects.contains_key("docs/a"));

            // File and directory share the same physical log on both backends.
            // An old file reader must only see its tombstone while the
            // directory is live, even when it reads just the appended suffix.
            let mut folder = Track::new("a/");
            let mut folder_log = log(&op, &mut folder, repo).await?;
            assert!(folder_log.graph.head.is_none());
            folder.observe(Content::Dir, b);
            let i = intent(&folder, &folder_log.graph, b);
            let h = history::publish(&io, "docs/a/", &path, dir, &mut folder, &mut folder_log, i)
                .await?;
            folder.accept(h);
            let archived = log(&op, &mut peer, repo).await?;
            assert!(archived.other_kind_active);
            assert!(archived.graph.head.unwrap().step.content.deleted());
            assert!(bucket.lock().unwrap().objects.contains_key("docs/a/"));
            folder.observe(Content::Deleted, b);
            let i = intent(&folder, &folder_log.graph, b);
            history::publish(&io, "docs/a/", &path, dir, &mut folder, &mut folder_log, i).await?;
            let mut restored = log(&op, &mut peer, repo).await?;
            assert!(!restored.other_kind_active);
            peer.accept(restored.graph.head.clone().unwrap());
            peer.observe(file("reborn"), b);
            fs::write(&path, "reborn").unwrap();
            let i = intent(&peer, &restored.graph, b);
            history::publish(&io, "docs/a", &path, dir, &mut peer, &mut restored, i).await?;
            let fresh = log(&op, &mut Track::new("a"), repo).await?;
            assert_eq!(fresh.graph.head.unwrap().step.content, file("reborn"));
            assert_eq!(bucket.lock().unwrap().objects["docs/a"], b"reborn");
            Ok(())
        })
        .unwrap();
    }
}
#[test]
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files on NTFS"]
fn two_ntfs_drives_detect_and_resolve_conflict() {
    let (s, bucket) = serve();
    let a = Root::new();
    let b = Root::new();
    let pa = a.path().join("part.txt");
    let pb = b.path().join("part.txt");
    fs::write(&pa, "start").unwrap();
    let mut left = Binding::prepare_from(&s, "docs", a.path(), &[], Origin::Local).unwrap();
    left.sync(&s);
    assert_eq!(left.error, None);
    let mut right = Binding::prepare(&s, "docs", b.path(), &[]).unwrap();
    right.sync(&s);
    assert_eq!(right.error, None);
    assert_eq!(fs::read(&pb).unwrap(), b"start");
    fs::write(&pb, "right").unwrap();
    fs::write(&pa, "left").unwrap();
    left.sync(&s);
    assert_eq!(left.error, None);
    right.sync(&s);
    assert_eq!(right.issues().len(), 1, "{:?}", right.error);
    assert_eq!(fs::read(&pb).unwrap(), b"right");
    let temp = tempfile::tempdir().unwrap();
    let mut workspace = Workspace::load(Some(temp.path().join("conflict.json")));
    workspace.storage.push(s.clone());
    let index = workspace.entries.len();
    workspace
        .add_entry(Kind::Project, "preview", "", Some(right.clone()))
        .unwrap();
    let preview = temp.path().join("cloud-part.txt");
    workspace
        .conflict_export(index, "part.txt")
        .unwrap()
        .save(&preview)
        .unwrap();
    assert_eq!(fs::read(&preview).unwrap(), b"left");
    assert!(
        workspace
            .conflict_export(index, "part.txt")
            .unwrap()
            .save(&preview)
            .is_err()
    );
    assert!(
        workspace
            .conflict_export(index, "part.txt")
            .unwrap()
            .save(&b.path().join("bad"))
            .is_err()
    );
    drop(workspace);
    let choice = right.resolution("part.txt", Choice::Both).unwrap();
    assert!(right.choose(choice));
    let bin = tempfile::tempdir().unwrap();
    right.sync_with_recycle(
        &s,
        |p| fs::rename(p, bin.path().join("copy")).map_err(|_| RECYCLE),
        |_, _, _| {},
    );
    assert_eq!(right.error, None);
    assert_eq!(fs::read(&pb).unwrap(), b"left");
    assert!(right.issues().is_empty());
    let writes = bucket.lock().unwrap().writes.len();
    right.sync(&s);
    assert_eq!(right.error, None);
    let (third, client) = join(&s);
    assert_eq!(client.issues().len(), 0);
    assert_eq!(client.versions.len(), 2);
    let copy = client.versions.keys().find(|k| *k != "part.txt").unwrap();
    assert_eq!(fs::read(third.path().join(copy)).unwrap(), b"right");
    assert_eq!(fs::read(third.path().join("part.txt")).unwrap(), b"left");
    let b = bucket.lock().unwrap();
    assert_eq!(b.writes.len(), writes);
    assert!(
        b.objects
            .iter()
            .any(|(k, v)| k.starts_with("docs/part_") && v == b"right")
    );
}
#[test]
fn interrupted_commit_is_repaired_without_another_body_upload() {
    for oss in [false, true] {
        let (s, bucket) = serve();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        fs::write(&path, "content").unwrap();
        let id = Uuid::new_v4();
        let repo = Uuid::new_v4();
        run(&s, async |mut op| {
            if oss {
                op.oss = Some(oss::Client::new(&s, format!("{}/shared/", s.endpoint)))
            }
            let control = job::Control::default();
            let io = Transfer {
                op: &op,
                cache: dir.path(),
                control: &control,
            };
            let mut t = Track::new("a");
            t.observe(file("content"), id);
            let mut l = log(&op, &mut t, repo).await?;
            let i = intent(&t, &l.graph, id);
            let mut peer = Track::new("a");
            peer.observe(file("other"), Uuid::new_v4());
            let mut stale = log(&op, &mut peer, repo).await?;
            bucket.lock().unwrap().fail_commit = true;
            assert!(
                history::publish(&io, "docs/a", &path, dir.path(), &mut t, &mut l, i)
                    .await
                    .is_err()
            );
            let mut other = log(&op, &mut peer, repo).await?;
            let peer_dir = tempfile::tempdir().unwrap();
            assert_eq!(
                history::recover(
                    &io,
                    "docs/a",
                    peer_dir.path(),
                    &mut peer,
                    &mut other,
                    Uuid::new_v4(),
                    false
                )
                .await,
                Err(history::WAIT)
            );
            let i = intent(&peer, &stale.graph, Uuid::new_v4());
            assert!(
                history::publish(
                    &io,
                    "docs/a",
                    &path,
                    peer_dir.path(),
                    &mut peer,
                    &mut stale,
                    i
                )
                .await
                .is_err()
            );
            let saved = fs::read_dir(dir.path())
                .unwrap()
                .filter_map(|e| e.ok())
                .find(|e| e.path().extension().is_some_and(|x| x == "json"))
                .unwrap()
                .path();
            let mut restored: Track = crate::sync::transfer::load(&saved)?.unwrap();
            restored.observe(file("later"), id);
            let mut current = log(&op, &mut restored, repo).await?;
            history::recover(
                &io,
                "docs/a",
                dir.path(),
                &mut restored,
                &mut current,
                id,
                false,
            )
            .await?;
            assert_eq!(current.graph.decide(&restored), Ok(Plan::Push));
            assert_eq!(restored.pending.len(), 1);
            assert_eq!(restored.pending[0].parents, [current.graph.rev().unwrap()]);
            assert_eq!(
                bucket
                    .lock()
                    .unwrap()
                    .writes
                    .iter()
                    .filter(|k| *k == "docs/a")
                    .count(),
                1
            );
            Ok(())
        })
        .unwrap()
    }
}

#[test]
fn competing_prepare_and_ambiguous_put_do_not_steal_the_path() {
    for oss in [false, true] {
        let (s, bucket) = serve();
        let dir = tempfile::tempdir().unwrap();
        let peer = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        fs::write(&path, "one").unwrap();
        run(&s, async |mut op| {
            if oss {
                op.oss = Some(oss::Client::new(&s, format!("{}/shared/", s.endpoint)))
            }
            let c = job::Control::default();
            let io = Transfer {
                op: &op,
                cache: dir.path(),
                control: &c,
            };
            let a = Uuid::new_v4();
            let b = Uuid::new_v4();
            let repo = Uuid::new_v4();
            let mut first = Track::new("a");
            let mut second = Track::new("a");
            first.observe(file("one"), a);
            second.observe(file("one"), b);
            let mut g = log(&op, &mut first, repo).await?;
            let mut stale = log(&op, &mut second, repo).await?;
            let i = intent(&first, &g.graph, a);
            bucket.lock().unwrap().fail = Some("PUT /shared/docs/a ".into());
            assert!(
                history::publish(&io, "docs/a", &path, dir.path(), &mut first, &mut g, i)
                    .await
                    .is_err()
            );
            let i = intent(&second, &stale.graph, b);
            assert_eq!(
                history::publish(
                    &io,
                    "docs/a",
                    &path,
                    peer.path(),
                    &mut second,
                    &mut stale,
                    i
                )
                .await
                .err(),
                Some(history::RETRY)
            );
            assert!(!bucket.lock().unwrap().objects.contains_key("docs/a"));
            let mut current = log(&op, &mut first, repo).await?;
            assert_eq!(
                history::recover(
                    &io,
                    "docs/a",
                    dir.path(),
                    &mut first,
                    &mut current,
                    a,
                    false
                )
                .await,
                Err(history::UNCERTAIN)
            );
            history::recover(&io, "docs/a", dir.path(), &mut first, &mut current, a, true).await?;
            assert!(current.graph.pending.is_none());
            assert!(current.graph.head.is_none());
            Ok(())
        })
        .unwrap()
    }
}

#[test]
fn rename_uses_conditional_server_copy_and_imports_ancestors() {
    for oss in [true, false] {
        let (storage, bucket) = serve();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let path = dir.join("src");
        let repo = Uuid::new_v4();
        let device = Uuid::new_v4();
        run(&storage, async |mut op| {
            if oss {
                op.oss = Some(oss::Client::new(
                    &storage,
                    format!("{}/shared/", storage.endpoint),
                ));
            }
            let control = job::Control::default();
            let io = Transfer {
                op: &op,
                cache: dir,
                control: &control,
            };
            let mut src = Track::new("src");
            let mut journal = log(&op, &mut src, repo).await?;
            for text in ["first", "second"] {
                src.observe(file(text), device);
                fs::write(&path, text).unwrap();
                let i = intent(&src, &journal.graph, device);
                let h = history::publish(&io, "docs/src", &path, dir, &mut src, &mut journal, i)
                    .await?;
                src.accept(h);
            }
            fs::remove_file(&path).unwrap();
            bucket.lock().unwrap().requests.clear();
            let mut dest = Track::new("dest");
            let mut dest_log = log(&op, &mut dest, repo).await?;
            let base = src.base.as_ref().unwrap();
            dest.observe_rename("src", base, device)?;
            let mut i = intent(&dest, &dest_log.graph, device);
            i.steps.splice(0..0, dest_log.inherit(&src, base.step.rev)?);
            let h = history::publish(
                &io,
                "docs/dest",
                &dir.join("dest"),
                dir,
                &mut dest,
                &mut dest_log,
                i,
            )
            .await?;
            let fresh = log(&op, &mut Track::new("dest"), repo).await?;
            assert_eq!(fresh.graph.head, Some(h));
            for (rev, step) in &journal.graph.nodes {
                assert_eq!(&fresh.graph.nodes[rev], step);
            }
            let state = bucket.lock().unwrap();
            assert_eq!(state.objects["docs/dest"], b"second");
            assert!(
                !state
                    .requests
                    .iter()
                    .any(|r| r.starts_with("GET /shared/docs/src "))
            );
            assert!(state.requests.iter().any(|r| r.contains(if oss {
                "x-oss-copy-source-if-match"
            } else {
                "x-amz-copy-source-if-match"
            })));
            Ok(())
        })
        .unwrap();
    }
}
