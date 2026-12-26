use super::*;
#[test]
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn failed_schedule_save_rolls_back_during_a_job() {
    let dir = Root::new();
    let config = tempfile::tempdir().unwrap();
    let path = config.path().join("workspace.json");
    let (storage, bucket) = seeded(&[]);
    let binding = Binding::prepare(&storage, "docs", dir.path(), &[]).unwrap();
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
    assert!(!binding.schedule.enabled);
    assert!(workspace.set_schedule(index, AUTOMATIC));
    assert!(
        workspace.entries[index]
            .binding
            .as_ref()
            .unwrap()
            .settings_error
            .is_none()
    );
    assert!(
        bucket
            .lock()
            .unwrap()
            .objects
            .contains_key("docs/.arcsync/project.jsonl")
    );
}

#[test]
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn interval_changes_during_transfer_apply_to_the_next_run() {
    let dir = Root::new();
    let config = tempfile::tempdir().unwrap();
    let path = config.path().join("workspace.json");
    let (storage, bucket) = seeded(&[]);
    let binding = Binding::prepare(&storage, "docs", dir.path(), &[]).unwrap();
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
    assert!(
        workspace.entries[index]
            .binding
            .as_ref()
            .unwrap()
            .local_check_only(due)
    );
    let saved: Vec<crate::workspace::Entry> =
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(
        saved.last().unwrap().binding.as_ref().unwrap().schedule,
        schedule
    );
    schedule.enabled = true;
    assert!(workspace.set_schedule(index, schedule));
    let b = workspace.entries[index].binding.as_ref().unwrap();
    assert!(b.local_check_only(due - Duration::from_secs(1)));
    assert!(!b.local_check_only(due));
    assert!(b.drive_due(due));
    assert!(
        bucket
            .lock()
            .unwrap()
            .objects
            .contains_key("docs/.arcsync/project.jsonl")
    );
}

#[test]
#[cfg(windows)]
#[ignore = "requires Windows Cloud Files service and an NTFS temporary directory"]
fn pause_and_cancel_stop_work_and_persist_until_manual_resume() {
    for cancel in [false, true] {
        let dir = Root::new();
        let config = tempfile::tempdir().unwrap();
        let config = config.path().join("workspace.json");
        let (s, bucket) = seeded(&[("a", "x")]);
        let b = Binding::prepare(&s, "docs", dir.path(), &[])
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
        assert!(
            bucket
                .lock()
                .unwrap()
                .objects
                .contains_key("docs/.arcsync/project.jsonl")
        );
        drop(w);
        let mut w = Workspace::load(Some(config));
        w.storage.push(s);
        assert!(w.drives_due().is_empty());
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
    let mut b = Binding::prepare(&s, "docs", dir.path(), &[])
        .unwrap()
        .with_schedule(AUTOMATIC);
    let at = Instant::now();
    b.last_attempt = Some(at);
    b.retryable = true;
    b.error = Some("offline".into());
    for (n, delay) in [(1, 15), (4, 120), (5, 240), (13, 900)] {
        b.failures = n;
        assert!(!b.drive_due(at + Duration::from_secs(delay - 1)));
        assert!(b.drive_due(at + Duration::from_secs(delay)));
    }
}
