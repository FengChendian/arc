use super::*;
use crate::sync::snapshot;
use local::commit;

#[cfg(windows)]
#[test]
fn conflict_never_overwrites_a_copy_or_loses_a_failed_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join(snapshot::DIR);
    fs::create_dir(&cache).unwrap();
    let path = dir.path().join("a");
    let target = dir.path().join("a_copy");
    fs::write(&path, "edit").unwrap();
    fs::write(&target, "other").unwrap();
    let claim =
        || commit::verified(&cache, &path, &Default::default(), &hash(&path).unwrap()).unwrap();
    assert!(claim().keep_as(&target, || unreachable!()).is_err());
    assert_eq!(fs::read(&target).unwrap(), b"other");
    let free = dir.path().join("a_free");
    assert_eq!(claim().keep_as(&free, || Err(LOCAL)), Err(LOCAL));
    assert_eq!(fs::read(&path).unwrap(), b"edit");
    assert!(!free.exists());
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
            let staged = commit::pending_path(&cache).unwrap();
            assert_eq!(fs::read(staged.join("a")).unwrap(), b"old");
            fs::rename(staged, dir.path().join("saved")).unwrap();
        }
    }
}

#[test]
fn interrupted_commit_blocks_remote_deletion_on_restart() {
    let dir = tempfile::tempdir().unwrap();
    let list = many(&["a", "keep"]);
    let (s, rx) = server(vec![(OK, list)]);
    let mut b = Binding::prepare(&s, "docs", dir.path(), &[]).unwrap();
    drop(b.load_snapshot().unwrap());
    let cache = b.local.join(snapshot::DIR);
    let path = b.local.join("a");
    fs::write(&path, "1").unwrap();
    drop(commit::verified(&cache, &path, &b.control, &hash(&path).unwrap()).unwrap());
    assert!(!path.exists());
    let mut reopened: Binding = serde_json::from_value(serde_json::to_value(b).unwrap()).unwrap();
    reopened.sync(&s);
    assert!(reopened.error.unwrap().contains("pending-local"));
    let staged = commit::pending_path(&cache).unwrap();
    assert_eq!(fs::read(staged.join("a")).unwrap(), b"1");
    fs::rename(staged, dir.path().join("saved")).unwrap();
    assert_eq!(rx.try_iter().count(), 1);
}
