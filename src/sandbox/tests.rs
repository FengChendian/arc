use super::*;
use crate::{
    cloud::{self, ConnectionStatus, credentials},
    sync::{self, Binding, Origin},
};
use tempfile::tempdir;

#[cfg(windows)]
mod drive_safety;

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
fn explorer_excluded(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_PINNED, FILE_ATTRIBUTE_UNPINNED};

    let mask = FILE_ATTRIBUTE_PINNED | FILE_ATTRIBUTE_UNPINNED;
    fs::symlink_metadata(path).unwrap().file_attributes() & mask == mask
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
        let ignore = folder.join(".ignore");
        if origin == Origin::Cloud {
            let op = cloud::operator(&storage).unwrap();
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    op.write("示例项目/.ignore", "*.txt\n.ignore\n")
                        .await
                        .unwrap();
                });
        } else {
            fs::write(&ignore, "*.txt\n.ignore\n").unwrap();
        }
        let binding = Binding::prepare_from(&storage, name, &folder, &[], origin).unwrap();
        let index = workspace.entries.len();
        workspace
            .add_entry(crate::workspace::Kind::Project, name, "", Some(binding))
            .unwrap();
        let result = workspace.begin_sync(index).unwrap().run(|_, _, _| {});
        assert_eq!(result.error, None);
        workspace.finish_sync(index, result);
        assert_eq!(workspace.entries[index].files.len(), 1);
        assert_eq!(workspace.entries[index].files[0].path, ".ignore");
        if origin == Origin::Cloud {
            assert!(!folder.join("README.txt").exists());
        } else {
            assert!(explorer_excluded(&folder.join("本地示例.txt")));
            let op = cloud::operator(&storage).unwrap();
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    assert!(!op.exists("上传测试/本地示例.txt").await.unwrap());
                    assert!(op.exists("上传测试/.ignore").await.unwrap());
                });
        }
        // Existing Arc placeholders must be readable by both the page and
        // subsequent scans, even with a rule that matches .ignore itself.
        assert!(sync::sandbox_placeholder(&ignore).unwrap());
        let b = workspace.entries[index].binding.as_ref().unwrap();
        let page = sync::ExclusionReport::scan(&folder, b.drive_id, b.repo_id()).unwrap();
        assert_eq!(page.sources[".ignore"], ["*.txt", ".ignore"]);
        let result = workspace.begin_sync(index).unwrap().run(|_, _, _| {});
        assert_eq!(result.error, None);
        workspace.finish_sync(index, result);
        fs::remove_file(ignore).unwrap();
        let mut result = workspace.begin_sync(index).unwrap().run(|_, _, _| {});
        if let Some(deletes) = result.deletion_list() {
            // Removing the last managed file still requires approval.
            assert_eq!(deletes.len(), 1);
            assert_eq!(deletes[0].0, ".ignore");
            assert!(deletes[0].1 == Origin::Cloud);
            assert!(result.approve_deletes());
            workspace.finish_sync(index, result);
            result = workspace.begin_sync(index).unwrap().run(|_, _, _| {});
        }
        assert_eq!(result.error, None);
        workspace.finish_sync(index, result);
        assert_eq!(workspace.entries[index].files.len(), 1);
        if origin == Origin::Cloud {
            assert_eq!(
                fs::read(folder.join("README.txt")).unwrap(),
                b"Arc sandbox\n"
            );
        } else {
            assert!(!explorer_excluded(&folder.join("本地示例.txt")));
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
    shared_rules_across_devices(&base, &mut workspace);
    drive_safety::run(&base, &storage);
    // The supervisor unregisters the temporary drives after the worker exits.
}

#[cfg(windows)]
fn shared_rules_across_devices(base: &Path, first: &mut Workspace) {
    let mut second = Workspace::sandbox(&base.join("peer")).unwrap();
    let add = |w: &mut Workspace, origin| {
        let storage = w.storage.iter().find(|s| !s.demo).unwrap();
        let folder = new_folder(false).unwrap();
        if origin == Origin::Local {
            fs::create_dir(folder.join("sub")).unwrap();
            fs::write(folder.join("sub/private.tmp"), "old").unwrap();
            fs::write(folder.join("readme.txt"), "old").unwrap();
        }
        let b = Binding::prepare_from(storage, "跨设备", &folder, &[], origin).unwrap();
        let i = w.entries.len();
        w.add_entry(crate::workspace::Kind::Project, "跨设备", "", Some(b))
            .unwrap();
        (folder, i)
    };
    let sync = |w: &mut Workspace, index| {
        let result = w.begin_sync(index).unwrap().run(|_, _, _| {});
        assert_eq!(result.error, None);
        w.finish_sync(index, result);
    };
    let (a, i) = add(first, Origin::Local);
    sync(first, i);
    // Keep the cloud spelling distinct from the lowercase local lookup.
    fs::write(a.join(".IGNORE"), "*.txt\n").unwrap();
    fs::write(a.join("sub/.IgNoRe"), "*.tmp\n").unwrap();
    sync(first, i);
    assert!(explorer_excluded(&a.join("readme.txt")));
    assert!(explorer_excluded(&a.join("sub/private.tmp")));
    assert!(!explorer_excluded(&a.join("sub/.IgNoRe")));
    assert!(sync::sandbox_placeholder(&a.join("readme.txt")).unwrap());

    // Previously uploaded objects are retained remotely but never created
    // on a fresh peer, even when a rule is in a nested directory.
    let (b, j) = add(&mut second, Origin::Cloud);
    sync(&mut second, j);
    assert_eq!(fs::read(b.join(".ignore")).unwrap(), b"*.txt\n");
    assert_eq!(fs::read(b.join("sub/.ignore")).unwrap(), b"*.tmp\n");
    assert!(!b.join("readme.txt").exists());
    assert!(!b.join("sub/private.tmp").exists());

    // Drain first-sync notifications. A normal save must check peer rules
    // even when the periodic cloud scan is switched off.
    for _ in 0..8 {
        let Some(job) = second.begin_drive_check(j) else {
            break;
        };
        let result = job.run(|_, _, _| {});
        assert_eq!(result.error, None);
        second.finish_sync(j, result);
    }
    // No upload work in this batch. Explorer still needs the exclusion.
    let ignored = b.join("local.txt");
    fs::write(&ignored, "local only").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !explorer_excluded(&ignored) {
        if let Some(job) = second.begin_drive_check(j) {
            let result = job.run(|_, _, _| {});
            assert_eq!(result.error, None);
            second.finish_sync(j, result);
        }
        assert!(std::time::Instant::now() < deadline, "missing exclusion");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    fs::remove_file(ignored).unwrap();

    fs::write(a.join(".IGNORE"), "*.log\n").unwrap();
    fs::write(a.join("sub/.IgNoRe"), "*.bak\n").unwrap();
    sync(first, i);
    assert!(!explorer_excluded(&a.join("readme.txt")));
    assert!(!explorer_excluded(&a.join("sub/private.tmp")));
    fs::write(b.join("secret.log"), "must stay private").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if let Some(job) = second.begin_drive_check(j) {
            let result = job.run(|_, _, _| {});
            assert_eq!(result.error, None);
            second.finish_sync(j, result);
            if fs::read(b.join(".ignore")).unwrap() == b"*.log\n" {
                break;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "rule update was missed"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(fs::read(b.join("readme.txt")).unwrap(), b"old");
    assert_eq!(fs::read(b.join("sub/private.tmp")).unwrap(), b"old");
    assert!(explorer_excluded(&b.join("secret.log")));
    // Pruning a directory also covers its existing children. When the
    // parent returns, a narrower rule can keep a child excluded.
    let cache = a.join("cache");
    fs::create_dir_all(cache.join("out")).unwrap();
    fs::write(cache.join("out/keep.txt"), "cache").unwrap();
    fs::write(cache.join("out/drop.log"), "private").unwrap();
    fs::write(a.join(".IGNORE"), "cache/\n").unwrap();
    sync(first, i);
    assert!(explorer_excluded(&cache));
    assert!(explorer_excluded(&cache.join("out/keep.txt")));
    fs::write(a.join(".IGNORE"), "*.log\n").unwrap();
    sync(first, i);
    assert!(!explorer_excluded(&cache));
    assert!(!explorer_excluded(&cache.join("out/keep.txt")));
    assert!(explorer_excluded(&cache.join("out/drop.log")));

    // Concurrent rule edits must not allow ordinary files through before
    // the user resolves the conflict.
    fs::write(a.join(".IGNORE"), "*.dat\n").unwrap();
    fs::write(b.join(".ignore"), "*.bak\n").unwrap();
    fs::write(b.join("blocked.dat"), "private").unwrap();
    sync(first, i);
    let result = second.begin_sync(j).unwrap().run(|_, _, _| {});
    assert_eq!(result.issues()[0].0, ".IGNORE");
    second.finish_sync(j, result);
    let op = cloud::operator(first.storage.iter().find(|s| !s.demo).unwrap()).unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            assert!(!op.exists("跨设备/secret.log").await.unwrap());
            assert!(!op.exists("跨设备/blocked.dat").await.unwrap());
        });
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
    fs::write(upload.join(".ignore"), "*.tmp\n").unwrap();
    let linked = upload.join("nested").join("excluded.tmp");
    fs::create_dir(upload.join("nested")).unwrap();
    fs::hard_link(outside.path().join("workspace.json"), &linked).unwrap();
    assert_eq!(check_tree(&upload), Err(DENIED));
    let upload_id = check_root(&upload).unwrap();
    assert!(sync::ExclusionReport::scan(&upload, upload_id, None).is_err());
    let rejected = Binding::prepare_from(storage, "test", &upload, &[], Origin::Local);
    assert_eq!(rejected.err().unwrap().message(), DENIED);
    fs::remove_file(&linked).unwrap();
    fs::write(linked, "private").unwrap();
    let report = sync::ExclusionReport::scan(&upload, upload_id, None).unwrap();
    assert_eq!(report.types[".tmp"], 1);
    assert!(sync::ExclusionReport::scan(&upload, id, None).is_err());
    assert!(check_tree(&upload).is_ok());
    assert!(recycle(&outside.path().join("workspace.json")).is_err());
    assert_eq!(
        fs::read_to_string(outside.path().join("workspace.json")).unwrap(),
        "invalid"
    );

    let prepare = |p: &Path| Binding::prepare_from(storage, "示例项目", p, &[], Origin::Cloud);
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
