use super::*;
use crate::sync::snapshot;
use local::commit;

#[cfg(windows)]
#[test]
fn download_and_delete_wait_for_a_writer_even_before_it_changes_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    let list = many(&["a", "keep"]);
    let changed = list.replacen("\"new\"", "\"changed\"", 1);
    let (s, _rx) = server(vec![
        (OK, list.clone()),
        (OK, list),
        (OK, "1".into()),
        (OK, "2".into()),
        (OK, changed),
        (OK, "3".into()),
        (OK, many(&["keep"])),
    ]);
    let mut binding = Binding::prepare(&s, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
    binding.sync(&s);
    assert_eq!(binding.error, None);
    let original = binding.versions["a"].clone();
    let mut writer = fs::File::options().write(true).open(&path).unwrap();
    for _ in 0..2 {
        binding.sync_with_recycle(&s, |_| panic!("recycled an open file"), |_, _, _| {});
        assert!(
            binding
                .error
                .as_deref()
                .unwrap()
                .contains(DRIVE_BUSY.message())
        );
        assert!(binding.versions["a"] == original);
        assert_eq!(fs::read(&path).unwrap(), b"1");
    }
    writer.write_all(b"editor").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"editor");
}

#[test]
fn publication_and_rollback_never_overwrite_a_recreated_file() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join(snapshot::DIR);
    fs::create_dir(&cache).unwrap();
    let path = dir.path().join("sub/a");
    fs::create_dir(path.parent().unwrap()).unwrap();
    fs::write(&path, "old").unwrap();
    let mut temp = tempfile::NamedTempFile::new_in(&cache).unwrap();
    temp.write_all(b"cloud").unwrap();
    let old = commit::verified(&cache, &path, &Default::default(), &hash(&path).unwrap()).unwrap();
    fs::write(&path, "editor").unwrap();
    assert!(old.publish(temp.into_temp_path()).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"editor");
    assert_eq!(fs::read(cache.join("pending-local/sub/a")).unwrap(), b"old");
    assert!(commit::ensure_idle(&cache).is_err());
}

#[test]
fn failed_publish_restores_original_and_cleans_only_its_staging_tree() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join(snapshot::DIR);
    fs::create_dir(&cache).unwrap();
    let path = dir.path().join("sub/pending-local/a");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "old").unwrap();
    let temp = tempfile::NamedTempFile::new_in(&cache)
        .unwrap()
        .into_temp_path();
    fs::remove_file(&temp).unwrap();
    let old = commit::verified(&cache, &path, &Default::default(), &hash(&path).unwrap()).unwrap();
    assert_eq!(old.publish(temp), Err(LOCAL));
    assert_eq!(fs::read(&path).unwrap(), b"old");
    assert!(cache.is_dir());
    commit::ensure_idle(&cache).unwrap();
}

#[test]
fn recycle_never_touches_a_recreated_file_even_if_recycling_fails() {
    for fail in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join(snapshot::DIR);
        fs::create_dir(&cache).unwrap();
        let path = dir.path().join("a");
        fs::write(&path, "old").unwrap();
        let old =
            commit::verified(&cache, &path, &Default::default(), &hash(&path).unwrap()).unwrap();
        let result = old.recycle(&|saved| {
            fs::write(&path, "editor").unwrap();
            assert_eq!(fs::read(saved).unwrap(), b"old");
            if fail {
                return Err(RECYCLE);
            }
            fs::rename(saved, dir.path().join("bin")).unwrap();
            Ok(())
        });
        assert_eq!(result.is_err(), fail);
        assert_eq!(fs::read(&path).unwrap(), b"editor");
        assert_eq!(commit::ensure_idle(&cache).is_err(), fail);
        if fail {
            assert_eq!(fs::read(cache.join("pending-local/a")).unwrap(), b"old");
        }
    }
}

#[test]
fn interrupted_commit_blocks_remote_deletion_on_restart() {
    let dir = tempfile::tempdir().unwrap();
    let list = many(&["a", "keep"]);
    let (s, rx) = server(vec![
        (OK, list.clone()),
        (OK, list),
        (OK, "1".into()),
        (OK, "2".into()),
    ]);
    let mut b = Binding::prepare(&s, Origin::Cloud, "docs", dir.path(), &[]).unwrap();
    b.sync(&s);
    assert_eq!(b.error, None);
    let cache = b.local.join(snapshot::DIR);
    let path = b.local.join("a");
    drop(commit::verified(&cache, &path, &b.control, &b.versions["a"].digest).unwrap());
    assert!(!path.exists());
    let mut reopened: Binding = serde_json::from_value(serde_json::to_value(b).unwrap()).unwrap();
    reopened.sync(&s);
    assert!(reopened.error.unwrap().contains("pending-local"));
    assert_eq!(fs::read(cache.join("pending-local/a")).unwrap(), b"1");
    assert_eq!(rx.try_iter().count(), 4);
}
