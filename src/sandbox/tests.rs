use super::*;
use crate::{
    cloud::{self, ConnectionStatus, credentials},
    sync::{self, Binding, Origin},
};
use tempfile::tempdir;

#[cfg(windows)]
#[test]
#[ignore = "read-only preflight requires access to Windows Cloud Files"]
fn windows_preflight_on_fresh_directory() {
    let parent = tempdir().unwrap();
    let checked = sync::validate_sandbox_parent(parent.path()).unwrap();
    assert_eq!(checked, parent.path().canonicalize().unwrap());
    with_temp_workspace(Ok(checked), |base| {
        assert_eq!(sync::validate_sandbox_parent(base).unwrap(), base);
        Ok(())
    })
    .unwrap();
}

#[test]
fn supervisor_removes_each_workspace_even_after_worker_failure() {
    let parent = tempdir().unwrap();
    let denied = Err(io::Error::other("indeterminate sync root"));
    assert!(with_temp_workspace(denied, |_| panic!("worker started")).is_err());
    let mut previous = None;
    for fail in [true, false] {
        let result = with_temp_workspace(parent.path().canonicalize(), |base| {
            assert_ne!(previous.as_deref(), Some(base));
            previous = Some(base.to_owned());
            fs::create_dir(base.join("run"))?;
            fs::write(base.join("run/example"), b"temporary")?;
            if fail {
                return Err(io::Error::other("simulated worker failure"));
            }
            Ok(())
        });
        assert_eq!(result.is_err(), fail);
        assert!(!previous.as_ref().unwrap().try_exists().unwrap());
    }
}

#[cfg(windows)]
#[test]
#[ignore = "requires Windows Cloud Files and temporary NTFS sync roots"]
fn supervised_drive_round_trip() {
    if env::var_os("ARC_TEST_WORKER").is_none() {
        let mut command = Command::new(env::current_exe().unwrap());
        command
            .args([
                "--ignored",
                "--exact",
                "sandbox::tests::supervised_drive_round_trip",
                "--nocapture",
            ])
            .env("ARC_TEST_WORKER", "1");
        supervise(&mut command).unwrap();
        return;
    }
    let base = env::current_dir().unwrap();
    assert!(
        base.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("arc-sandbox-")
    );
    let mut workspace = initialize(&base).unwrap();
    let storage = workspace.storage.iter().find(|s| !s.demo).unwrap().clone();
    for (name, origin) in [("示例项目", Origin::Cloud), ("上传测试", Origin::Local)] {
        let folder = new_folder(origin == Origin::Local).unwrap();
        let binding =
            Binding::prepare_filtered(&storage, name, &folder, &[], String::new(), origin).unwrap();
        let index = workspace.entries.len();
        workspace
            .add_entry(crate::workspace::Kind::Project, name, "", Some(binding))
            .unwrap();
        let result = workspace.begin_sync(index).unwrap().run(|_, _, _| {});
        assert_eq!(result.error, None);
        workspace.finish_sync(index, result);
        if origin == Origin::Cloud {
            assert_eq!(
                fs::read(folder.join("README.txt")).unwrap(),
                b"Arc sandbox\n"
            );
        } else {
            let op = cloud::operator(&storage).unwrap();
            let bytes = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async { op.read("上传测试/本地示例.txt").await })
                .unwrap();
            assert_eq!(bytes.to_vec(), b"Arc sandbox\n");
        }
    }
    // Deliberately leave both drives attached for the supervisor to unregister.
}

#[test]
fn fresh_session_rejects_foreign_paths_and_preexisting_config() {
    let owner = tempdir().unwrap();
    let outside = tempdir().unwrap();
    fs::write(outside.path().join("workspace.json"), "invalid").unwrap();
    assert!(Workspace::sandbox(outside.path()).is_err());
    let mut workspace = initialize(owner.path()).unwrap();
    assert!(initialize(owner.path()).is_err());
    let mut foreign_storage = profile();
    foreign_storage.name = "other".into();
    foreign_storage.endpoint = "https://example.invalid".into();
    assert!(
        workspace
            .update_storage(None, Some(foreign_storage))
            .is_err()
    );
    let storage = workspace.storage.iter().find(|s| !s.demo).unwrap();
    assert_eq!(storage.endpoint, ENDPOINT);
    let folder = new_folder(false).unwrap();
    let id = check_root(&folder).unwrap();
    let foreign = folder.parent().unwrap().join(Uuid::new_v4().to_string());
    fs::create_dir(&foreign).unwrap();
    assert!(check_root(&foreign).is_err());
    assert_eq!(folder.file_name().unwrap(), id.to_string().as_str());
    assert!(check_root(&folder.join("nested")).is_err());
    let mut traversal = folder.clone().into_os_string();
    traversal.push(format!("/../{id}"));
    assert!(check_root(Path::new(&traversal)).is_err());
    assert!(check_root(outside.path()).is_err());
    assert!(check_export(&export_path()).is_ok());
    assert!(check_export(&outside.path().join("dest")).is_err());
    let upload = new_folder(true).unwrap();
    assert!(upload.join("本地示例.txt").is_file());
    assert!(check_tree(&upload).is_ok());
    let linked = upload.join("nested").join("excluded.tmp");
    fs::create_dir(upload.join("nested")).unwrap();
    fs::hard_link(outside.path().join("workspace.json"), &linked).unwrap();
    assert_eq!(check_tree(&upload), Err(DENIED));
    let rejected =
        Binding::prepare_filtered(storage, "test", &upload, &[], "*.tmp".into(), Origin::Local);
    assert_eq!(rejected.err().unwrap().message(), DENIED);
    fs::remove_file(linked).unwrap();
    assert!(check_tree(&upload).is_ok());
    assert!(recycle(&outside.path().join("workspace.json")).is_err());
    assert_eq!(
        fs::read_to_string(outside.path().join("workspace.json")).unwrap(),
        "invalid"
    );

    let prepare = |p: &Path| {
        Binding::prepare_filtered(storage, "示例项目", p, &[], String::new(), Origin::Cloud)
    };
    assert_eq!(prepare(outside.path()).err().unwrap().message(), DENIED);
    #[cfg(windows)]
    {
        let binding = prepare(&folder).unwrap();
        assert_eq!(binding.drive_id, id);
        let cache = folder.join(".arcsync");
        fs::create_dir(&cache).unwrap();
        fs::hard_link(
            outside.path().join("workspace.json"),
            cache.join("versions.json"),
        )
        .unwrap();
        assert_eq!(check_tree(&folder), Err(DENIED));
        fs::remove_file(cache.join("versions.json")).unwrap();
        let mut forged = serde_json::to_value(binding).unwrap();
        forged["local"] = serde_json::to_value(outside.path()).unwrap();
        let bad = owner.path().join("forged.json");
        fs::write(
            &bad,
            serde_json::to_vec(&serde_json::json!([{
                "kind":"Project", "name":"forged", "description":"", "binding":forged
            }]))
            .unwrap(),
        )
        .unwrap();
        assert!(Workspace::try_load(bad).is_err());
    }
    drop(workspace);
    let base = owner.path().canonicalize().unwrap();
    #[cfg(windows)]
    {
        cleanup_with(&base, |_, _| panic!("no registrations expected")).unwrap();
        assert!(record_registration(&foreign, id).is_err());
        record_registration(&folder, id).unwrap();
        let second = check_root(&upload).unwrap();
        record_registration(&upload, second).unwrap();
        let mut attempts = 0;
        let mut removed = Vec::new();
        cleanup_with(&base, |path, drive| {
            assert_eq!(path, session().join("roots").join(drive.to_string()));
            attempts += 1;
            if attempts == 1 {
                return Err(io::Error::other("busy"));
            }
            removed.push(drive);
            Ok(())
        })
        .unwrap();
        assert_eq!(attempts, 3);
        assert!(removed.contains(&id) && removed.contains(&second));
    }
    owner.close().unwrap();
}

#[test]
fn only_mock_storage_and_ephemeral_credentials_are_available() {
    let mut storage = profile();
    let id = credentials::save(&storage).unwrap();
    storage.credential_id = Some(id);
    storage.access_key_secret.clear();
    storage.restore_and_probe();
    assert_eq!(storage.status, ConnectionStatus::Connected);
    assert_eq!(storage.access_key_secret, "sandbox-secret");
    credentials::delete(id).unwrap();
    assert!(credentials::restore(&mut storage).is_err());
    for value in ["", "unexpected-key"] {
        let mut other = profile();
        other.access_key_id = value.into();
        assert!(cloud::operator(&other).is_err());
    }
    let mut missing_region = profile();
    missing_region.region.clear();
    assert!(cloud::operator(&missing_region).is_err());
    for endpoint in [
        "https://example.invalid",
        "http://127.0.0.1:1",
        "https://oss-cn-hangzhou.aliyuncs.com",
    ] {
        storage.endpoint = endpoint.into();
        assert!(cloud::operator(&storage).is_err());
    }
}

#[test]
fn mock_supports_sync_listing_conditional_writes_and_ranges() {
    let mut storage = profile();
    storage.bucket = Uuid::new_v4().to_string();
    let names = sync::directories(&storage).unwrap();
    assert!(names.contains(&"示例项目".into()));
    let op = cloud::operator(&storage).unwrap();
    let other = cloud::operator(&storage).unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let key = "项目/a & b.txt";
            let meta = op
                .write_with(key, "abc".to_owned())
                .if_not_exists(true)
                .await
                .unwrap();
            let tag = meta.etag().unwrap();
            assert_eq!(other.stat(key).await.unwrap().content_length(), 3);
            assert!(
                other
                    .write_with(key, "d".to_owned())
                    .if_not_exists(true)
                    .await
                    .is_err()
            );
            assert_eq!(
                other
                    .read_with(key)
                    .range(1..3)
                    .if_match(tag)
                    .await
                    .unwrap()
                    .to_vec(),
                b"bc"
            );
            other
                .write_with(key, "updated".to_owned())
                .if_match(tag)
                .await
                .unwrap();
            assert!(op.read_with(key).if_match(tag).await.is_err());
            op.delete(key).await.unwrap();
            assert!(!other.exists(key).await.unwrap());
        });
}
