use super::*;
use crate::workspace::{Kind, Workspace};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    sync::mpsc,
    thread,
    time::{Duration, SystemTime},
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

const OK: &str = "200 OK";

#[cfg(windows)]
mod drive_tests;
const AUTOMATIC: SyncSchedule = SyncSchedule {
    enabled: true,
    ..SyncSchedule::NEW
};

impl Binding {
    fn sync(&mut self, storage: &Storage) {
        self.sync_with_progress(storage, |_, _, _| {});
    }
}

#[test]
fn auto_sync_schedules_projects_and_libraries_and_reopens_settings() {
    use crate::cloud::ConnectionStatus;
    let project = tempfile::tempdir().unwrap();
    let library = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let path = config.path().join("workspace.json");
    let draft = project.path().join("draft.txt");
    fs::write(&draft, "one").unwrap();
    let contents = object("papers/ref.txt", "one", 3);
    let (storage, rx) = server(vec![
        (OK, listing("")),
        (OK, String::new()),
        (OK, contents.clone()),
        (OK, object("drafts/", "marker", 0)),
        (OK, String::new()),
        (OK, contents),
        (OK, "one".into()),
        (OK, object("drafts/draft.txt", "new", 3)),
        (OK, String::new()),
        (OK, object("papers/ref.txt", "two", 3)),
        (OK, "two".into()),
    ]);
    let mut workspace = Workspace::load(Some(path.clone()));
    workspace.storage.push(storage.clone());
    let first = workspace.entries.len();
    for (kind, origin, name, dir) in [
        (Kind::Project, Origin::Local, "drafts", project.path()),
        (Kind::Library, Origin::Cloud, "papers", library.path()),
    ] {
        let binding = Binding::prepare(&storage, origin, name, dir, &[]).unwrap();
        assert!(!binding.schedule.enabled);
        workspace.add_entry(kind, name, "", Some(binding)).unwrap();
    }
    assert!(workspace.next_auto_sync(Instant::now()).is_none());
    assert!(workspace.set_schedule(first, AUTOMATIC));
    assert!(workspace.set_schedule(first + 1, AUTOMATIC));
    let run_next = |workspace: &mut Workspace, now, expected_index, file| {
        let index = workspace.next_auto_sync(now).unwrap();
        assert_eq!(index, expected_index);
        let job = workspace.begin_sync(index).unwrap();
        assert!(workspace.syncing());
        assert!(workspace.begin_sync(index).is_none());
        assert!(workspace.next_auto_sync(now).is_none());
        let (report, mut rx) = progress_channel();
        let result = job.run(report);
        assert_eq!(result.error, None);
        assert_eq!(result.status(), Status::Done);
        assert!(rx.has_changed().is_err());
        workspace.update_sync_progress(index, rx.borrow_and_update().clone());
        let binding = workspace.entries[index].binding.as_ref().unwrap();
        let progress = binding.progress.as_ref().unwrap();
        assert_eq!(
            (progress.processed, progress.total, progress.path.as_str()),
            (0, 1, file)
        );
        workspace.finish_sync(index, result);
        // A delayed update must not put a completed job back in the running state.
        workspace.update_sync_progress(index, rx.borrow().clone());
        assert!(!workspace.syncing());
        assert_eq!(workspace.entries[index].files[0].path, file);
    };
    run_next(&mut workspace, Instant::now(), first, "draft.txt");
    run_next(&mut workspace, Instant::now(), first + 1, "ref.txt");
    assert!(workspace.next_auto_sync(Instant::now()).is_none());
    assert_eq!(fs::read(library.path().join("ref.txt")).unwrap(), b"one");
    fs::write(&draft, "edited").unwrap();
    run_next(
        &mut workspace,
        Instant::now() + SyncSchedule::NEW.interval(),
        first,
        "draft.txt",
    );
    let mut schedule = SyncSchedule::NEW.with_minutes("17").unwrap();
    assert!(workspace.set_schedule(first, schedule));
    let mut reopened = Workspace::load(Some(path));
    assert_eq!(
        reopened.entries[first].binding.as_ref().unwrap().schedule,
        schedule
    );
    assert_eq!(
        reopened.entries[first + 1]
            .binding
            .as_ref()
            .unwrap()
            .schedule,
        AUTOMATIC
    );
    reopened.storage.push(storage);
    reopened.storage.last_mut().unwrap().status = ConnectionStatus::Connecting;
    assert!(reopened.next_auto_sync(Instant::now()).is_none());
    reopened.storage.last_mut().unwrap().status = ConnectionStatus::Connected;
    run_next(&mut reopened, Instant::now(), first + 1, "ref.txt");
    assert_eq!(fs::read(library.path().join("ref.txt")).unwrap(), b"two");
    assert!(reopened.next_auto_sync(Instant::now()).is_none());
    schedule.enabled = true;
    assert!(reopened.set_schedule(first, schedule));
    assert_eq!(reopened.next_auto_sync(Instant::now()), Some(first));
    let calls: Vec<_> = rx.try_iter().collect();
    assert_eq!(calls.len(), 11);
    assert!(calls[8].starts_with("PUT /shared/drafts/draft.txt ") && calls[8].ends_with("edited"));
}

#[test]
fn failed_schedule_save_rolls_back_during_a_job() {
    let dir = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let path = config.path().join("workspace.json");
    let (storage, rx) = server(vec![(OK, object("docs/", "marker", 0)), (OK, listing(""))]);
    let binding = Binding::prepare(&storage, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
    let mut workspace = Workspace::load(Some(path.clone()));
    workspace.storage.push(storage);
    let index = workspace.entries.len();
    workspace
        .add_entry(Kind::Project, "docs", "", Some(binding))
        .unwrap();
    let job = workspace.begin_sync(index).unwrap();

    // A directory at the target path prevents atomic replacement on all platforms.
    fs::rename(&path, config.path().join("saved.json")).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(!workspace.set_schedule(index, AUTOMATIC));
    let binding = workspace.entries[index].binding.as_ref().unwrap();
    assert_eq!(binding.schedule, SyncSchedule::NEW);
    assert!(binding.settings_error.is_some());

    fs::rename(&path, config.path().join("blocked")).unwrap();
    workspace.finish_sync(index, job.run(|_, _, _| {}));
    let binding = workspace.entries[index].binding.as_ref().unwrap();
    assert!(binding.settings_error.is_some());
    assert_eq!(binding.status(), Status::Done);
    assert_eq!(
        workspace.next_auto_sync(Instant::now() + AUTOMATIC.interval()),
        None
    );
    assert!(workspace.set_schedule(index, AUTOMATIC));
    assert!(
        workspace.entries[index]
            .binding
            .as_ref()
            .unwrap()
            .settings_error
            .is_none()
    );
    assert_eq!(rx.try_iter().count(), 2);
}

#[test]
fn interval_changes_during_transfer_apply_to_the_next_run() {
    let dir = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let path = config.path().join("workspace.json");
    let (storage, rx) = server(vec![(OK, object("docs/", "marker", 0)), (OK, listing(""))]);
    let binding = Binding::prepare(&storage, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
    let mut workspace = Workspace::load(Some(path.clone()));
    workspace.storage.push(storage);
    let index = workspace.entries.len();
    workspace
        .add_entry(Kind::Project, "docs", "", Some(binding))
        .unwrap();
    assert!(workspace.set_schedule(index, AUTOMATIC));
    let job = workspace.begin_sync(index).unwrap();
    let mut schedule = SyncSchedule::NEW.with_minutes("13").unwrap();
    assert!(workspace.set_schedule(index, schedule));
    assert!(workspace.syncing());
    let result = job.run(|_, _, _| {});
    assert_eq!(result.error, None);
    let last = result.last_attempt.unwrap();
    workspace.finish_sync(index, result);
    let due = last + Duration::from_secs(13 * 60);
    assert_eq!(workspace.next_auto_sync(due), None);
    let reopened = Workspace::load(Some(path));
    assert_eq!(
        reopened.entries[index].binding.as_ref().unwrap().schedule,
        schedule
    );
    schedule.enabled = true;
    assert!(workspace.set_schedule(index, schedule));
    assert_eq!(workspace.next_auto_sync(due - Duration::from_secs(1)), None);
    assert_eq!(workspace.next_auto_sync(due), Some(index));
    assert!(workspace.set_schedule(index, schedule.with_minutes("2").unwrap()));
    assert_eq!(
        workspace.next_auto_sync(last + Duration::from_secs(120)),
        Some(index)
    );
    assert_eq!(rx.try_iter().count(), 2);
}

#[test]
fn auto_sync_retries_network_errors_but_stops_on_conflicts() {
    let contents = object("docs/a", "one", 3);
    let (storage, rx) = server(vec![
        (OK, contents.clone()),
        (
            "503 Service Unavailable",
            "<Error><Code>SlowDown</Code></Error>".into(),
        ),
        (OK, contents),
        (OK, "one".into()),
        (OK, object("docs/a", "two", 3)),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let mut binding = Binding::prepare(&storage, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
    binding.schedule = AUTOMATIC;
    binding.sync(&storage);
    assert_eq!(binding.status(), Status::Failed);
    assert!(binding.will_retry());
    assert!(!binding.auto_due(Instant::now()));
    assert!(binding.auto_due(Instant::now() + SyncSchedule::NEW.interval()));
    binding.sync(&storage);
    assert_eq!(binding.status(), Status::Done);
    fs::write(dir.path().join("a"), "edited").unwrap();
    binding.sync(&storage);
    assert!(binding.error.as_deref().unwrap().contains(CONFLICT));
    assert!(!binding.will_retry());
    assert!(!binding.auto_due(Instant::now() + SyncSchedule::NEW.interval()));
    assert_eq!(fs::read(dir.path().join("a")).unwrap(), b"edited");
    assert_eq!(rx.try_iter().count(), 5);
}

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
fn manual_bindings_stay_manual_and_idle_checks_do_not_rewrite_snapshots() {
    let dir = tempfile::tempdir().unwrap();
    let (storage, rx) = server(vec![
        (OK, object("empty/", "marker", 0)),
        (OK, listing("")),
        (OK, listing("")),
    ]);
    let mut binding = Binding::prepare(&storage, Origin::Cloud, "empty", dir.path(), &[]).unwrap();
    binding.sync(&storage);
    assert_eq!(binding.status(), Status::Done);
    assert!(!binding.auto_due(Instant::now() + binding.schedule.interval()));
    let mut json = serde_json::to_value(&binding).unwrap();
    json.as_object_mut().unwrap().remove("auto_sync");
    json.as_object_mut().unwrap().remove("interval_minutes");
    let mut manual: Binding = serde_json::from_value(json).unwrap();
    assert_eq!(manual.schedule.interval(), Duration::from_secs(60));
    manual.load_snapshot().unwrap();
    assert!(manual.initial.is_none());
    assert!(!manual.auto_due(Instant::now()));
    let record = dir.path().join(".arcsync/versions.json");
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    fs::File::options()
        .write(true)
        .open(&record)
        .unwrap()
        .set_modified(old)
        .unwrap();
    manual.sync(&storage);
    assert_eq!(manual.status(), Status::Done);
    assert_eq!(fs::metadata(record).unwrap().modified().unwrap(), old);
    assert_eq!(rx.try_iter().count(), 3);
}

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
    assert!(!json.contains("versions") && !json.contains("sub/file.txt"));
    assert!(!json.contains("example-secret") && !json.contains("example-id"));
    let mut reopened = Workspace::load(Some(path));
    let entry = reopened.entries.last_mut().unwrap();
    assert_eq!(entry.files.len(), 1);
    assert_eq!(entry.files[0].path, "sub/file.txt");
    assert_eq!(entry.files[0].size, 5);
    assert_eq!(entry.files[0].status, Status::Done);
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
    assert!(before_save.error.unwrap().contains(CONFLICT));
    assert_eq!(fs::read_to_string(&path).unwrap(), "old");
    assert!(rx.try_iter().all(|r| r.starts_with("GET ")));
}

#[test]
fn unsafe_or_unrelated_keys_never_reach_disk() {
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
        let dir = tempfile::tempdir().unwrap();
        let list = object(key, "v1", 1);
        let (storage, rx) = server(vec![(OK, list.clone()), (OK, list)]);
        let mut binding =
            Binding::prepare(&storage, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
        binding.sync(&storage);
        assert_eq!(binding.error.as_deref(), Some(UNSAFE));
        assert_eq!(rx.try_iter().count(), 2);
        assert!(local_files(dir.path()).unwrap().is_empty());
    }
}

#[test]
fn cached_metadata_and_legacy_records() {
    let list = object("docs/a", "one", 3);
    let (storage, rx) = server(vec![
        (OK, list.clone()),
        (OK, list.clone()),
        (OK, "one".into()),
        (OK, list.clone()),
        (OK, list.clone()),
        (OK, list.clone()),
        (OK, list),
        (OK, String::new()),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    let mut binding = Binding::prepare(&storage, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
    binding.sync(&storage);
    let stamp = binding.versions["a"].modified.unwrap();
    let record = dir.path().join(".arcsync/versions.json");
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    json["versions"]["a"]
        .as_object_mut()
        .unwrap()
        .remove("modified");
    fs::write(record, serde_json::to_vec(&json).unwrap()).unwrap();
    binding.sync(&storage);
    assert_eq!(binding.versions["a"].modified, Some(stamp));

    let set_time = |t| {
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(t)
            .unwrap()
    };
    let later = stamp + Duration::from_secs(10);
    set_time(later);
    binding.sync(&storage);
    assert_eq!(binding.versions["a"].modified, Some(later));
    // Equal size and timestamp reuse the cached digest until the timestamp changes.
    fs::write(&path, "two").unwrap();
    set_time(later);
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    assert_eq!(rx.try_iter().count(), 6);
    set_time(stamp);
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    assert!(rx.try_iter().last().unwrap().ends_with("two"));
}

#[test]
fn local_delete_requires_unchanged_cloud_and_conditional_request() {
    let list = object("docs/a", "one", 3);
    let (storage, rx) = server(vec![
        (OK, list.clone()),
        (OK, list.clone()),
        (OK, "one".into()),
        (OK, object("docs/a", "two", 3)),
        (OK, list.clone()),
        (
            "412 Precondition Failed",
            "<Error><Code>PreconditionFailed</Code></Error>".into(),
        ),
        (OK, list),
        ("204 No Content", String::new()),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let mut binding = Binding::prepare(&storage, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
    binding.sync(&storage);
    fs::remove_file(dir.path().join("a")).unwrap();
    for _ in 0..2 {
        binding.sync(&storage);
        assert!(binding.error.as_deref().unwrap().contains(CONFLICT));
        assert_eq!(binding.versions.len(), 1);
    }
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    assert!(binding.versions.is_empty());
    let calls: Vec<_> = rx.try_iter().collect();
    assert_eq!(calls.len(), 8);
    for i in [5, 7] {
        assert!(calls[i].starts_with("DELETE /shared/docs/a "));
        assert!(calls[i].contains("if-match: \"one\""));
    }
}

#[test]
fn cloud_delete_checks_content_and_forgets_deleted_files() {
    let list = object("docs/a", "one", 3);
    let (storage, rx) = server(vec![
        (OK, list.clone()),
        (OK, list),
        (OK, "one".into()),
        (OK, listing("")),
        (OK, listing("")),
        (OK, listing("")),
        (OK, listing("")),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    let mut binding = Binding::prepare(&storage, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
    binding.sync(&storage);
    let mut both_deleted = binding.clone();
    fs::write(&path, "two").unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(binding.versions["a"].modified.unwrap())
        .unwrap();
    binding.sync(&storage);
    assert!(binding.error.as_deref().unwrap().contains(CONFLICT));
    assert_eq!(fs::read(&path).unwrap(), b"two");
    fs::write(&path, "one").unwrap();
    binding.sync_with_recycle(&storage, |_| Err(RECYCLE), |_, _, _| {});
    assert!(binding.error.as_deref().unwrap().contains(RECYCLE));
    assert_eq!(fs::read(&path).unwrap(), b"one");
    assert!(binding.versions.contains_key("a"));
    let bin = tempfile::tempdir().unwrap();
    let recycled = bin.path().join("a");
    binding.sync_with_recycle(
        &storage,
        |file| fs::rename(file, &recycled).map_err(|_| RECYCLE),
        |_, _, _| {},
    );
    assert_eq!(fs::read(recycled).unwrap(), b"one");
    assert_eq!(binding.error, None);
    assert!(!path.exists());
    assert!(binding.versions.is_empty());
    both_deleted.sync(&storage);
    assert_eq!(both_deleted.error, None);
    assert!(both_deleted.versions.is_empty());
    assert!(rx.try_iter().all(|r| r.starts_with("GET ")));
}

#[test]
fn project_metadata_is_ignored_in_both_directions() {
    let list = object("docs/.ArcSync/versions.json", "remote", 5);
    let (storage, rx) = server(vec![(OK, list.clone()), (OK, list)]);
    let dir = tempfile::tempdir().unwrap();
    let meta = dir.path().join(".arcsync");
    fs::create_dir(&meta).unwrap();
    fs::write(meta.join("private.txt"), "local").unwrap();
    let mut binding = Binding::prepare(&storage, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
    binding.sync(&storage);
    assert_eq!(binding.error, None);
    assert!(binding.files().is_empty());
    assert_eq!(rx.try_iter().count(), 2);
    assert_eq!(fs::read(meta.join("private.txt")).unwrap(), b"local");
    let record = meta.join("versions.json");
    assert!(record.is_file());
    fs::write(&record, "broken").unwrap();
    binding.sync(&storage);
    assert!(binding.error.unwrap().contains("versions.json"));
    assert_eq!(fs::read(&record).unwrap(), b"broken");
}

#[test]
fn legacy_versions_migrate_independently_and_failed_migrations_are_preserved() {
    let base = tempfile::tempdir().unwrap();
    let path = base.path().join("workspace.json");
    let root = base.path().canonicalize().unwrap();
    let entry = |name: &str| {
        serde_json::json!({
            "kind": "Project", "name": name, "description": "",
            "binding": {
                "storage_id": Uuid::new_v4(), "prefix": format!("{name}/"),
                "local": root.join(name), "initial": null,
                "versions": { name: {"digest": name, "etag": name, "size": 1, "modified": null} }
            }
        })
    };
    let entries = [entry("first"), entry("second")];
    fs::write(&path, serde_json::to_vec(&entries).unwrap()).unwrap();
    fs::create_dir(root.join("first")).unwrap();
    let load = || Workspace::load(Some(path.clone()));
    let workspace = load();
    assert!(
        workspace
            .entries
            .last()
            .unwrap()
            .binding
            .as_ref()
            .unwrap()
            .error
            .is_some()
    );
    let json: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert!(json[0]["binding"].get("versions").is_none());
    assert_eq!(
        json[1]["binding"]["versions"],
        entries[1]["binding"]["versions"]
    );
    fs::create_dir(root.join("second")).unwrap();
    load();
    assert!(!fs::read_to_string(&path).unwrap().contains("versions"));
    let reopened = load();
    for item in reopened.entries.iter().filter(|e| e.binding.is_some()) {
        let binding = item.binding.as_ref().unwrap();
        assert!(!binding.schedule.enabled);
        assert!(binding.local.join(".arcsync/versions.json").is_file());
        assert_eq!(binding.versions.len(), 1);
        assert_eq!(binding.versions[&item.name].digest, item.name);
    }
}
