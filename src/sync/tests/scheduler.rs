use super::*;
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
        (OK, listing_for("drafts/", "")),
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
    drop(workspace);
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
    let saved: Vec<crate::workspace::Entry> =
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(
        saved.last().unwrap().binding.as_ref().unwrap().schedule,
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
    assert!(
        binding
            .error
            .as_deref()
            .unwrap()
            .contains(CONFLICT.message())
    );
    assert!(!binding.will_retry());
    assert!(!binding.auto_due(Instant::now() + SyncSchedule::NEW.interval()));
    assert_eq!(fs::read(dir.path().join("a")).unwrap(), b"edited");
    assert_eq!(rx.try_iter().count(), 5);
}

#[test]
fn pause_and_cancel_stop_work_and_persist_until_manual_resume() {
    for cancel in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let config = config.path().join("workspace.json");
        let list = many(&["a"]);
        let (s, rx) = server(vec![
            (OK, list.clone()),
            (OK, list.clone()),
            (OK, list),
            (OK, "1".into()),
        ]);
        let b = Binding::prepare(&s, Origin::Cloud, "docs", dir.path(), &[])
            .unwrap()
            .with_schedule(AUTOMATIC);
        let mut w = Workspace::load(Some(config.clone()));
        w.storage.push(s.clone());
        let index = w.entries.len();
        w.add_entry(Kind::Project, "test", "", Some(b)).unwrap();
        let job = w.begin_sync(index).unwrap();
        let result = job.run(|_, _, _| w.entries[index].binding.as_ref().unwrap().stop(cancel));
        assert_eq!(result.status(), Status::Paused);
        assert_eq!(result.files()[0].status, Status::Paused);
        assert_eq!(result.error.is_some(), cancel);
        w.finish_sync(index, result);
        assert_eq!(rx.try_iter().count(), 2);
        drop(w);
        let mut w = Workspace::load(Some(config));
        w.storage.push(s);
        assert_eq!(w.next_auto_sync(Instant::now()), None);
        let result = w.begin_sync(index).unwrap().run(|_, _, _| {});
        assert_eq!(result.error, None);
        assert_eq!(result.status(), Status::Done);
        w.finish_sync(index, result);
        assert!(dir.path().join("a").exists());
    }
}
#[test]
fn backoff_increases_and_caps_at_fifteen_minutes() {
    let dir = tempfile::tempdir().unwrap();
    let (s, _rx) = server(vec![(OK, many(&["a"]))]);
    let mut b = Binding::prepare(&s, Origin::Cloud, "docs", dir.path(), &[])
        .unwrap()
        .with_schedule(AUTOMATIC);
    let at = Instant::now();
    b.last_attempt = Some(at);
    b.retryable = true;
    b.error = Some("offline".into());
    for (n, delay) in [(1, 60), (4, 120), (5, 240), (13, 900)] {
        b.failures = n;
        assert!(!b.auto_due(at + Duration::from_secs(delay - 1)));
        assert!(b.auto_due(at + Duration::from_secs(delay)));
    }
}
