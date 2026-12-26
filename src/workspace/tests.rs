use super::*;
#[cfg(all(windows, not(feature = "sandbox")))]
use crate::cloud::credentials;
use std::fs;

#[test]
fn legacy_detached_projects_are_hidden_without_losing_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workspace.json");
    let mut w = Workspace::load(Some(path.clone()));
    let initial = w.count(Kind::Project);
    w.create(Kind::Project, "Old", "Original description")
        .unwrap();
    w.hide_legacy_unbound();
    assert_eq!(w.count(Kind::Project), initial);
    assert!(w.validate_name(Kind::Project, "Old").is_ok());
    w.save().unwrap();
    let saved: Vec<Entry> = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].description, "Original description");
}

#[test]
#[cfg(feature = "demo")]
fn only_projects_show_sync_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let mut workspace = Workspace::load(Some(dir.path().join("demo.json")));
    let index = workspace.task.as_ref().unwrap().project;
    assert!(workspace.task_for(index).is_some());
    workspace.entries[index].kind = Kind::Library;
    assert!(workspace.task_for(index).is_none());
}

#[test]
fn file_lists_are_not_persisted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workspace.json");
    let mut workspace = Workspace::load(Some(path.clone()));
    workspace.create(Kind::Project, "A", "").unwrap();
    workspace.entries.last_mut().unwrap().files.push(SyncFile {
        path: "notes/Plan.md".into(),
        size: 1024,
        status: crate::sync::Status::Done,
    });
    workspace.save().unwrap();
    assert!(!fs::read_to_string(path).unwrap().contains("\"files\""));
}

#[test]
fn validates_names_per_section_and_reopens_saved_entries() {
    let dir = tempfile::tempdir().unwrap();
    let path = Some(dir.path().join("workspace.json"));
    let mut workspace = Workspace::load(path.clone());
    let initial = workspace.count(Kind::Project);
    assert!(workspace.create(Kind::Library, " ", "").is_err());
    workspace
        .create(Kind::Project, " Paper ", " 初稿 ")
        .unwrap();
    assert!(workspace.create(Kind::Project, "PAPER", "").is_err());
    workspace.create(Kind::Library, "Paper", "").unwrap();
    drop(workspace);
    let restored = Workspace::load(path);
    assert_eq!(restored.count(Kind::Project), initial + 1);
    assert_eq!(restored.count(Kind::Library), initial + 1);
    assert_eq!(restored.entries[restored.local_start].name, "Paper");
    assert_eq!(restored.entries[restored.local_start].description, "初稿");
}

#[cfg(not(feature = "demo"))]
#[test]
fn fresh_workspace_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::load(Some(dir.path().join("test.json")));
    assert!(workspace.entries.is_empty());
    assert!(workspace.task.is_none());
}

#[test]
fn unreadable_workspace_is_preserved() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workspace.json");
    fs::write(&path, "invalid").unwrap();
    let mut workspace = Workspace::load(Some(path.clone()));
    assert!(workspace.create(Kind::Library, "New", "").is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), "invalid");
}

#[cfg(all(windows, not(feature = "sandbox")))]
#[test]
#[ignore = "uses a temporary Windows Credential Manager entry"]
fn local_profiles_round_trip_without_demo_data() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.json");
    let load = || Workspace::load(Some(path.clone()));
    let mut workspace = load();
    let initial = usize::from(cfg!(feature = "demo"));
    assert_eq!(workspace.storage.len(), initial);
    #[cfg(feature = "demo")]
    assert_eq!(workspace.storage[0].name, "阿里云 OSS");
    let mut storage = Storage::test_profile("https://oss-cn-hangzhou.aliyuncs.com").unwrap();
    storage.access_key_id = "temporary-test-id".into();
    storage.access_key_secret = "temporary-test-secret".into();
    workspace
        .update_storage(None, Some(storage.clone()))
        .unwrap();
    let mut original = workspace.storage[initial].clone();
    original.access_key_id.clear();
    original.access_key_secret.clear();
    credentials::restore(&mut original).unwrap();
    assert_eq!(original.access_key_id, storage.access_key_id);
    assert_eq!(original.access_key_secret, storage.access_key_secret);
    original.endpoint = "https://other.example.com".into();
    assert!(credentials::restore(&mut original).is_err());
    original.endpoint = storage.endpoint.clone();
    storage.name = "BACKUP".into();
    assert!(
        workspace
            .update_storage(None, Some(storage.clone()))
            .is_err()
    );
    storage.name = "Archive".into();
    storage.access_key_secret = "rotated-secret".into();
    workspace
        .update_storage(Some(initial), Some(storage))
        .unwrap();
    drop(workspace);
    let mut restored = load();
    assert!(credentials::restore(&mut original).is_err());
    let mut saved = restored.storage[initial].clone();
    assert_eq!(saved.id(), original.id());
    assert_ne!(saved.credential_id, original.credential_id);
    assert!(saved.access_key_id.is_empty() && saved.access_key_secret.is_empty());
    credentials::restore(&mut saved).unwrap();
    assert_eq!(saved.access_key_secret, "rotated-secret");
    assert_eq!(restored.storage.len(), initial + 1);
    assert_eq!(restored.storage[initial].name, "Archive");
    restored.update_storage(Some(initial), None).unwrap();
    drop(restored);
    assert!(credentials::restore(&mut saved).is_err());
    assert_eq!(load().storage.len(), initial);
    assert_eq!(
        std::fs::read_to_string(path.with_extension("s3.json")).unwrap(),
        "[]"
    );
}

#[test]
fn corrupt_storage_is_preserved() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.json");
    let config = path.with_extension("s3.json");
    std::fs::write(&config, "invalid").unwrap();
    let mut workspace = Workspace::load(Some(path));
    assert!(
        workspace
            .update_storage(
                None,
                Some(Storage::test_profile("https://example.com").unwrap())
            )
            .is_err()
    );
    assert_eq!(std::fs::read_to_string(config).unwrap(), "invalid");
}

#[test]
fn workspace_lock_survives_atomic_save_and_releases_on_close() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workspace.json");
    let mut first = Workspace::open(path.clone()).unwrap();
    first.create(Kind::Project, "A", "").unwrap();
    let err = Workspace::open(path.clone()).err().unwrap();
    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
    drop(first);
    let mut second = Workspace::open(path.clone()).unwrap();
    second.create(Kind::Project, "B", "").unwrap();
    drop(second);
    let reopened = Workspace::open(path).unwrap();
    let names: Vec<_> = reopened.entries[reopened.local_start..]
        .iter()
        .map(|e| e.name.as_str())
        .collect();
    assert_eq!(names, ["A", "B"]);
}

#[test]
fn corrupt_workspace_protects_profiles_and_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workspace.json");
    let config = path.with_extension("s3.json");
    let mut profile = Storage::test_profile("https://example.org").unwrap();
    profile.profile_id = Some(uuid::Uuid::new_v4());
    let saved = serde_json::to_vec(&[&profile]).unwrap();
    fs::write(&path, "broken").unwrap();
    fs::write(&config, &saved).unwrap();
    let mut w = Workspace::open(path.clone()).unwrap();
    let i = w.storage.len() - 1;
    assert!(w.load_failed);
    assert!(w.save().is_err());
    profile.bucket = "other".into();
    for change in [None, Some(profile)] {
        assert!(
            w.update_storage(Some(i), change)
                .unwrap_err()
                .contains("工作区")
        );
    }
    assert_eq!(fs::read(config).unwrap(), saved);
    assert_eq!(fs::read_to_string(path).unwrap(), "broken");
}
