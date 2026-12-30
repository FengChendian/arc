use super::*;
use history::{Content, Head, Track};

impl Binding {
    // A rename keeps the CFAPI identity, even across a pruned .ignore
    // boundary. Its original key can still be the only source of bytes.
    // Inspect metadata only, including on retries after the watch was lost.
    pub(in crate::sync) fn check_excluded_moves(
        &self,
        tree: &local::Tree,
        current: &mut Option<String>,
    ) -> Result<()> {
        if tree.excluded_roots.is_empty() {
            return Ok(());
        }
        // The original name may already have been reused by an editor.
        // An overwrite would invalidate the moved placeholder just like a delete.
        let at_risk: BTreeSet<_> = self
            .tracks
            .values()
            .filter(|t| {
                !t.pending.is_empty()
                    && !t.key.ends_with('/')
                    && self.versions.contains_key(&t.key)
                    && !tree.rules.excludes(&t.key)
            })
            .map(|t| &t.key)
            .collect();
        if at_risk.is_empty() {
            return Ok(());
        }
        let mut pending: Vec<_> = tree
            .excluded_roots
            .iter()
            .map(|k| self.local.join(k))
            .collect();
        while let Some(path) = pending.pop() {
            self.control.check()?;
            let meta = fs::symlink_metadata(&path).map_err(|_| DRIVE_BUSY)?;
            if local::is_link(&meta) {
                let handle = attributes(&path)?;
                match state(&handle) {
                    // Ignore unrelated reparse points without following them.
                    Err(UNSAFE) | Ok(0) => continue,
                    Err(e) => return Err(e),
                    Ok(_) => {}
                }
                if meta.is_file()
                    && let Some(p) = inspect(&handle)?
                    && Some(p.identity.repo) == self.repo
                    && at_risk.contains(&p.identity.key)
                {
                    *current = Some(p.identity.key);
                    return Err(SyncError::ExcludedMove);
                }
            }
            if meta.is_dir() {
                for child in fs::read_dir(&path).map_err(|_| DRIVE_BUSY)? {
                    pending.push(child.map_err(|_| DRIVE_BUSY)?.path());
                }
            }
        }
        Ok(())
    }
}

// Deny writes and replacement only while taking/verifying the snapshot.
// Applications may continue editing the file while S3 receives that snapshot.
fn stable(path: &Path) -> Result<File> {
    let file = File::options()
        .read(true)
        .write(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)
        .map_err(|_| DRIVE_BUSY)?;
    state(&file)?;
    Ok(file)
}

pub(in crate::sync) fn remove_clean(
    cache: &Path,
    path: &Path,
    key: &str,
    base: &Identity,
    recycle: &impl Fn(&Path) -> Result<()>,
) -> Result<()> {
    // Removing an online-only placeholder through the recycle bin would
    // first try to download the already deleted object. Delete by verified
    // handle, never by reopening a path that another application can replace.
    let file = File::options()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|_| DRIVE_BUSY)?;
    let current = inspect(&file)?.ok_or(CONFLICT)?;
    if !current.clean || current.identity.key != key || &current.identity != base {
        return Err(CONFLICT);
    }
    if state(&file)? & CF_PLACEHOLDER_STATE_PARTIALLY_ON_DISK == 0 {
        return local::commit::stage(cache, path, file)?.recycle(recycle);
    }
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            (&raw const disposition).cast(),
            size_of_val(&disposition) as u32,
        )
    } == 0
    {
        return Err(DRIVE_BUSY);
    }
    Ok(())
}

impl Binding {
    pub(in crate::sync) fn moved_directories(
        &self,
        tree: &local::Tree,
    ) -> Result<BTreeMap<String, (String, Head)>> {
        let mut missing = BTreeMap::new();
        let mut legacy = BTreeMap::new();
        for t in self.tracks.values().filter(|t| {
            t.key.ends_with('/')
                && !tree.dirs.contains(&t.key)
                && !tree.rules.excludes(&t.key)
                && !t.excluded
        }) {
            let Some(head) = t.base.as_ref().filter(|h| h.etag.is_some()) else {
                continue;
            };
            if let Some(id) = t.directory_id {
                missing.insert(id, (&t.key, head));
            } else {
                // Before directory IDs were persisted, only a case alias
                // can still resolve both spellings to the same NTFS entry.
                legacy.insert(t.key.to_lowercase(), (&t.key, head));
            }
        }
        let mut moved = BTreeMap::new();
        if missing.is_empty() && legacy.is_empty() {
            return Ok(moved);
        }
        for key in &tree.dirs {
            self.control.check()?;
            if self.versions.contains_key(key)
                || self.tracks.get(key).is_some_and(|t| t.applying.is_some())
            {
                continue;
            }
            let id = directory_id(&self.local.join(key))?;
            let previous = missing.get(&id).or_else(|| {
                legacy
                    .get(&key.to_lowercase())
                    .filter(|(src, _)| directory_id(&self.local.join(src)).ok() == Some(id))
            });
            if let Some((src, head)) = previous {
                moved.insert(key.clone(), ((*src).clone(), (*head).clone()));
            }
        }
        Ok(moved)
    }

    // The identity travels with the file, even when the watcher missed both
    // events. Equal content alone cannot distinguish a move from a new copy.
    pub(in crate::sync) fn moved_source(
        &self,
        tree: &local::Tree,
        key: &str,
    ) -> Result<Option<(String, Head)>> {
        let Some(p) = inspect(&attributes(&self.local.join(key))?)? else {
            return Ok(None);
        };
        let src = &p.identity.key;
        if src == key
            || tree.files.contains(src)
            || tree.rules.excludes(src)
            || Some(p.identity.repo) != self.repo
        {
            return Ok(None);
        }
        let Some(head) = self.tracks.get(src).and_then(|t| t.base.as_ref()) else {
            return Ok(None);
        };
        if head.etag.is_none() || Identity::new(src, p.identity.repo, head)? != p.identity {
            return Ok(None);
        }
        Ok(Some((src.clone(), head.clone())))
    }
}

fn matches_move(p: &CloudFile, step: &history::Step) -> bool {
    p.unchanged
        && step.renamed_from.as_ref().is_some_and(|src| {
            src.key == p.identity.key
                && src.rev == p.identity.rev
                && src.etag == p.identity.etag
                && step.content.digest() == p.identity.digest
                && step.content.size() == p.identity.size
        })
}

pub(in crate::sync) fn capture(
    path: &Path,
    t: &mut Track,
    repo: Option<Uuid>,
    control: &job::Control,
) -> Result<Content> {
    let handle = attributes(path)?;
    if let Some(p) = inspect(&handle)? {
        if Some(p.identity.repo) != repo {
            return Err(UNSAFE);
        }
        if p.clean && p.identity.key == t.key {
            for h in [t.applying.as_ref(), t.base.as_ref()].into_iter().flatten() {
                if h.etag.is_some() && Identity::new(&t.key, p.identity.repo, h)? == p.identity {
                    return Ok(h.step.content.clone());
                }
            }
            return Err(history::BAD);
        }
        if let Some(step) = t
            .applying
            .as_ref()
            .map(|h| &h.step)
            .into_iter()
            .chain(t.tip())
            .find(|step| matches_move(&p, step))
        {
            return Ok(step.content.clone());
        }
        if p.identity.key != t.key {
            check(
                unsafe {
                    CfHydratePlaceholder(
                        handle.as_raw_handle(),
                        0,
                        -1,
                        CF_HYDRATE_FLAG_NONE,
                        null_mut(),
                    )
                },
                DRIVE_BUSY,
            )?;
        }
    }
    drop(handle);
    let mut options = File::options();
    let f = options
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)
        .map_err(|_| DRIVE_BUSY)?;
    state(&f)?;
    Ok(Content::File {
        size: f.metadata().map_err(|_| LOCAL)?.len(),
        sha256: control.hash_reader(f)?,
    })
}

pub(in crate::sync) fn identity_applied(
    path: &Path,
    key: &str,
    repo: Option<Uuid>,
    head: &Head,
) -> Result<bool> {
    let Some(p) = inspect(&attributes(path)?)? else {
        return Ok(true);
    };
    Ok((!p.clean && !matches_move(&p, &head.step))
        || p.identity == Identity::new(key, repo.ok_or(history::BAD)?, head)?)
}

// A move can introduce several implicit parents before their markers
// are processed. Reject reparse points other than managed directories.
fn ensure_move_parent(b: &Binding, key: &str) -> Result<()> {
    let key = key.trim_end_matches('/');
    for (i, _) in key.match_indices('/') {
        let path = b.local.join(&key[..i]);
        if !path.try_exists().map_err(|_| LOCAL)? {
            fs::create_dir(&path).map_err(|_| DRIVE_BUSY)?;
        }
        directory_id(&path)?;
    }
    Ok(())
}

// Rename the verified placeholder itself. Do not open an alias for deletion
// or replace a different file that appeared since the directory scan.
pub(in crate::sync) fn move_peer(
    b: &Binding,
    src: &str,
    dest: &str,
    head: &Head,
    moved_parent: bool,
) -> Result<()> {
    let new = b.local.join(dest);
    let old = if moved_parent {
        new.clone()
    } else {
        b.local.join(src)
    };
    let repo = b.repo.ok_or(history::BAD)?;
    let base = b
        .tracks
        .get(src)
        .and_then(|t| t.base.as_ref())
        .ok_or(DRIVE_BUSY)?;
    let file = File::options()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES | FILE_WRITE_DATA)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&old)
        .map_err(|_| DRIVE_BUSY)?;
    let p = inspect(&file)?.ok_or(DRIVE_BUSY)?;
    if !p.unchanged || p.identity != Identity::new(src, repo, base)? {
        return Err(DRIVE_BUSY);
    }
    if !moved_parent {
        if Path::new(src).parent() != Path::new(dest).parent() {
            ensure_move_parent(b, dest)?;
        }
        local::commit::rename_file(&file, &new)?;
    }
    let id = Identity::new(dest, repo, head)?;
    if base.step.content == head.step.content {
        return mark_uploaded(&file, &id);
    }
    // The peer edited the destination before this device saw the move.
    // Restore the verified state while still denying writes, then invalidate
    // cached ranges only if no one has edited the file since.
    mark_uploaded(&file, &p.identity)?;
    drop(file);
    refresh(&new, &id, true)
}

pub(in crate::sync) fn apply(
    b: &Binding,
    t: &Track,
    head: &Head,
    recycle: &impl Fn(&Path) -> Result<()>,
) -> Result<()> {
    let key = &t.key;
    let path = b.local.join(key);
    let cache = b.local.join(snapshot::DIR);
    let repo = b.repo.ok_or(history::BAD)?;
    let exists = if head.step.content.deleted() {
        local::exists_key(&path, key)?
    } else {
        path.try_exists().map_err(|_| LOCAL)?
    };
    let current = t.tip().map(|s| &s.content);
    let target = &head.step.content;
    // A tombstone for the previous kind does not own its replacement.
    if target.deleted()
        && exists
        && fs::symlink_metadata(&path)
            .map_err(|_| DRIVE_BUSY)?
            .is_dir()
            != key.ends_with('/')
    {
        return Ok(());
    }
    if key.ends_with('/') {
        if target.deleted() {
            if exists {
                fs::remove_dir(&path).map_err(|_| DRIVE_BUSY)?
            }
        } else {
            fs::create_dir_all(&path).map_err(|_| LOCAL)?
        }
        return Ok(());
    }
    if !exists {
        if target.deleted() {
            return Ok(());
        }
        if current.is_some_and(|c| !c.deleted()) && t.applying.as_ref() != Some(head) {
            return Err(DRIVE_BUSY);
        }
        return create(&path, &Identity::new(key, repo, head)?);
    }
    let observed = inspect(&attributes(&path)?)?;
    if observed
        .as_ref()
        .is_some_and(|p| p.identity.repo == repo && matches_move(p, &head.step))
    {
        let file = File::options()
            .access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES | FILE_WRITE_DATA)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)
            .map_err(|_| DRIVE_BUSY)?;
        let p = inspect(&file)?.ok_or(DRIVE_BUSY)?;
        if p.identity.repo != repo || !matches_move(&p, &head.step) {
            return Err(DRIVE_BUSY);
        }
        return mark_uploaded(&file, &Identity::new(key, repo, head)?);
    }
    if let Some(p) = observed.filter(|p| p.clean && p.identity.key == *key) {
        if !target.deleted() && Identity::new(key, repo, head)? == p.identity {
            return Ok(());
        }
        if Identity::new(key, repo, t.base.as_ref().ok_or(DRIVE_BUSY)?)? != p.identity {
            return Err(DRIVE_BUSY);
        }
        if target.deleted() {
            return remove_clean(&cache, &path, key, &p.identity, recycle);
        }
        return refresh(
            &path,
            &Identity::new(key, repo, head)?,
            p.identity.digest != target.digest(),
        );
    }
    let expected = current.filter(|c| !c.deleted()).ok_or(DRIVE_BUSY)?;
    if expected == target {
        let f = stable(&path)?;
        if b.control.hash_reader(&f)? != target.digest() {
            return Err(DRIVE_BUSY);
        }
        return mark_uploaded(&f, &Identity::new(key, repo, head)?);
    }
    // Verified, handle-based staging protects editor replacements, including
    // ordinary files created by a save-as/rename instead of a placeholder.
    let staged = local::commit::verified(&cache, &path, &b.control, expected.digest())?;
    staged.recycle(recycle)?;
    if !target.deleted() {
        create(&path, &Identity::new(key, repo, head)?)?
    }
    Ok(())
}
#[test]
fn conflict_names_keep_extensions_time_and_collision_suffixes() {
    let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    let stamp = jiff::Timestamp::try_from(when)
        .unwrap()
        .to_zoned(jiff::tz::TimeZone::system())
        .strftime("%Y%m%d_%H%M%S");
    let first = conflict_name("目录/a.b.txt", when, |_| Ok(false)).unwrap();
    assert_eq!(first, format!("目录/a.b_冲突_{stamp}.txt"));
    let second = conflict_name("目录/a.b.txt", when, |p| Ok(p == first)).unwrap();
    assert_eq!(second, format!("目录/a.b_冲突_{stamp}_1.txt"));
    assert_eq!(
        conflict_name(".env", when, |_| Ok(false)).unwrap(),
        format!(".env_冲突_{stamp}")
    );
}

fn directory_handle_id(dir: &File) -> Result<u64> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(dir.as_raw_handle(), &mut info) } == 0
        || info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0
    {
        return Err(DRIVE_BUSY);
    }
    state(dir)?;
    Ok((u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow))
}

pub(in crate::sync) fn directory_id(path: &Path) -> Result<u64> {
    directory_handle_id(&attributes(path)?)
}

pub(in crate::sync) fn move_folder(b: &Binding, src: &str, dest: &str, id: u64) -> Result<()> {
    let old = b.local.join(src.trim_end_matches('/'));
    let new = b.local.join(dest.trim_end_matches('/'));
    let handle = File::options()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(&old)
        .map_err(|_| DRIVE_BUSY)?;
    ensure_move_parent(b, dest)?;
    if directory_handle_id(&handle)? != id || local::exists_key(&new, dest)? {
        return Err(DRIVE_BUSY);
    }
    local::commit::rename_file(&handle, &new)
}
