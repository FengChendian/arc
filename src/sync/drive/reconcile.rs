use super::*;
use std::io::Write;

fn version(etag: &str, size: u64) -> Version {
    Version {
        etag: etag.into(),
        size,
        digest: String::new(),
        modified: None,
    }
}

// Deny writes and replacement only while taking/verifying the snapshot.
// Applications may continue editing the file while S3 receives that snapshot.
fn stable(path: &Path, write: bool) -> Result<File> {
    let file = File::options()
        .read(true)
        .write(write)
        .share_mode(FILE_SHARE_READ)
        .open(path)
        .map_err(|_| DRIVE_BUSY)?;
    state(&file)?;
    Ok(file)
}

async fn push(
    op: &Operator,
    object: &str,
    key: &str,
    path: &Path,
    cloud: Option<&(String, u64)>,
    base: Option<&str>,
) -> Result<(Version, Result<()>)> {
    let mut snapshot = tempfile::NamedTempFile::new().map_err(|_| LOCAL)?;
    {
        let mut source = stable(path, false)?;
        std::io::copy(&mut source, &mut snapshot).map_err(|_| LOCAL)?;
        snapshot.flush().map_err(|_| LOCAL)?;
    }
    let tag = cloud.map(|c| c.0.as_str());
    let uploaded = if tag == base {
        upload(op, object, snapshot.path(), base).await?
    } else {
        // Recover a completed PUT whose response or journal write was lost.
        // Never advance the base on the strength of a timestamp or size alone.
        let (tag, size) = cloud.ok_or(CONFLICT)?;
        if snapshot.as_file().metadata().map_err(|_| LOCAL)?.len() != *size {
            return Err(CONFLICT);
        }
        let digest = hash(snapshot.path())?;
        if read_object(op, object, tag, *size, std::io::sink()).await? != digest {
            return Err(CONFLICT);
        }
        Version {
            digest,
            ..version(tag, *size)
        }
    };
    // Even if another save won the race, journal this PUT as the new base so
    // the next pass can send the newer bytes with the correct If-Match.
    let marked = (|| {
        let file = stable(path, true)?;
        if local::hash_reader(&file)? != uploaded.digest {
            return Err(DRIVE_BUSY);
        }
        mark_uploaded(&file, key, &uploaded.etag)
    })();
    Ok((uploaded, marked))
}

fn remove_clean(
    path: &Path,
    key: &str,
    base: &str,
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
    if !current.clean || current.identity.key != key || current.identity.etag != base {
        return Err(CONFLICT);
    }
    if state(&file)? & CF_PLACEHOLDER_STATE_PARTIALLY_ON_DISK == 0 {
        drop(file);
        return recycle(path);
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

type Listings<'a> = (&'a BTreeSet<String>, &'a BTreeMap<String, (String, u64)>);

impl Binding {
    pub(in crate::sync) fn drive_unchanged(&mut self, storage: &Storage) -> bool {
        let Some(id) = self.drive_id else {
            return false;
        };
        // Re-arm first so a new save during this scan triggers the next one.
        // Let the normal sync path handle any error and report it to the UI.
        if self.local.canonicalize().as_ref().ok() != Some(&self.local)
            || self.connect_drive(storage, id).is_err()
        {
            return false;
        }
        let Ok(files) = local::scan(&self.local, placeholder) else {
            return false;
        };
        files.len() == self.versions.len()
            && files.iter().all(|key| {
                let Some(version) = self.versions.get(key) else {
                    return false;
                };
                matches!(attributes(&self.local.join(key)).and_then(|file| inspect(&file)),
                Ok(Some(p)) if p.clean && p.identity.key == *key && p.identity.etag == version.etag)
            })
    }

    pub(in crate::sync) async fn sync_drive(
        &mut self,
        op: &Operator,
        (local, objects): Listings<'_>,
        current: &mut Option<String>,
        recycle: &impl Fn(&Path) -> Result<()>,
        report: &mut impl FnMut(usize, usize, &str),
        changed: &mut bool,
    ) -> Result<()> {
        let keys: BTreeSet<_> = local.iter().chain(objects.keys()).collect();
        let mut seen = BTreeSet::new();
        for &key in &keys {
            if !seen.insert(key.to_lowercase()) {
                return Err(UNSAFE);
            }
        }
        let mut deleted = Vec::new();
        let mut failure = None;
        for (index, &key) in keys.iter().enumerate() {
            report(index, keys.len(), key);
            *current = Some(key.clone());
            let path = self.local.join(key);
            let object = format!("{}{key}", self.prefix);
            let previous = self.versions.get(key);
            let cloud = objects.get(key);
            let result = async {
                if !local.contains(key) {
                    let (tag, size) = cloud.ok_or(CONFLICT)?;
                    if let Some(old) = previous {
                        if tag != &old.etag {
                            return Err(CONFLICT);
                        }
                        deleted.push(key);
                        return Ok(None);
                    }
                    create(&path, key, tag, *size)?;
                    return Ok(Some((version(tag, *size), Ok(()))));
                }
                let item = inspect(&attributes(&path)?)?;
                let original = item.as_ref().filter(|p| p.identity.key == *key);
                if let Some(p) = original.filter(|p| p.clean) {
                    let Some((tag, size)) = cloud else {
                        if previous.is_none_or(|v| v.etag != p.identity.etag) {
                            return Err(CONFLICT);
                        }
                        deleted.push(key);
                        return Ok(None);
                    };
                    if p.identity.etag != *tag {
                        refresh(&path, key, tag, *size)?;
                    }
                    if previous.is_some_and(|v| v.etag == *tag && v.size == *size) {
                        return Ok(None);
                    }
                    return Ok(Some((version(tag, *size), Ok(()))));
                }
                // A renamed placeholder keeps its source identity until the
                // destination is committed. Hydrate it before removing the source.
                if item.is_some() && original.is_none() {
                    let handle = attributes(&path)?;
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
                let base = previous
                    .filter(|v| !v.digest.is_empty())
                    .map(|v| v.etag.as_str())
                    .or_else(|| original.map(|p| p.identity.etag.as_str()))
                    .or_else(|| previous.map(|v| v.etag.as_str()));
                push(op, &object, key, &path, cloud, base).await.map(Some)
            }
            .await;
            let error = match result {
                Ok(Some((v, marked))) => {
                    self.versions.insert(key.clone(), v);
                    *changed = true;
                    marked.err()
                }
                Ok(None) => None,
                Err(e) => Some(e),
            };
            if let Some(e) = error {
                failure.get_or_insert((key.clone(), e));
            }
        }
        if let Some((key, err)) = failure {
            *current = Some(key);
            return Err(err);
        }
        for key in deleted {
            *current = Some(key.clone());
            let path = self.local.join(key);
            let old = &self.versions[key];
            if local.contains(key) {
                remove_clean(&path, key, &old.etag, recycle)?;
            } else {
                if path.try_exists().map_err(|_| LOCAL)? {
                    return Err(DRIVE_BUSY);
                }
                op.delete_with(&format!("{}{key}", self.prefix))
                    .if_match(&old.etag)
                    .await
                    .map_err(remote)?;
            }
            self.versions.remove(key);
            *changed = true;
        }
        let count = self.versions.len();
        self.versions.retain(|key, _| keys.contains(key));
        *changed |= self.initial.take().is_some() || self.versions.len() != count;
        Ok(())
    }
}
