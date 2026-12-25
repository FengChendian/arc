use super::*;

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

async fn push(
    io: &Transfer<'_>,
    object: &str,
    key: &str,
    path: &Path,
    cloud: Option<&(String, u64)>,
    base: Option<&str>,
) -> Result<(Version, Result<()>)> {
    let tag = cloud.map(|c| c.0.as_str());
    let uploaded = if tag == base {
        io.upload(object, path, base, None).await?
    } else {
        // Recover a completed PUT whose response or journal write was lost.
        // Never advance the base on the strength of a timestamp or size alone.
        let (tag, size) = cloud.ok_or(CONFLICT)?;
        if fs::metadata(path).map_err(|_| LOCAL)?.len() != *size {
            return Err(CONFLICT);
        }
        let digest = io.control.digest(path)?;
        if io.read_object(object, tag, *size, std::io::sink()).await? != digest {
            return Err(CONFLICT);
        }
        Version {
            digest,
            ..version(tag, *size)
        }
    };
    // Even if another save won the race, journal this PUT as the new base so
    // the next pass can send the newer bytes with the correct If-Match.
    let marked = mark_resolved(path, key, &uploaded);
    Ok((uploaded, marked))
}

pub(in crate::sync) fn remove_clean(
    cache: &Path,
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
        let Ok(rules) = local::Rules::parse(&self.excludes) else {
            return false;
        };
        let Ok(tree) = local::walk(&self.local, placeholder, &rules, &self.control) else {
            return false;
        };
        let files = tree.files;
        if tree.empty.iter().any(|d| !self.versions.contains_key(d))
            || self
                .versions
                .keys()
                .any(|k| k.ends_with('/') && !tree.dirs.contains(k))
        {
            return false;
        }
        files.len() == self.versions.keys().filter(|k| !k.ends_with('/')).count()
            && files.iter().all(|key| {
                let Some(version) = self.versions.get(key) else {
                    return false;
                };
                matches!(attributes(&self.local.join(key)).and_then(|file| inspect(&file)),
                Ok(Some(p)) if p.clean && p.identity.key == *key && p.identity.etag == version.etag)
            })
    }

    pub(in crate::sync) async fn drive_file(
        &self,
        io: &Transfer<'_>,
        key: &str,
        exists: bool,
        cloud: Option<&(String, u64)>,
        previous: Option<&Version>,
    ) -> Result<Option<(Version, Result<()>)>> {
        let path = self.local.join(key);
        let object = format!("{}{key}", self.prefix);
        if !exists {
            let (tag, size) = cloud.ok_or(CONFLICT)?;
            create(&path, key, tag, *size)?;
            return Ok(Some((version(tag, *size), Ok(()))));
        }
        let item = inspect(&attributes(&path)?)?;
        let original = item.as_ref().filter(|p| p.identity.key == *key);
        if let Some(p) = original.filter(|p| p.clean) {
            let (tag, size) = cloud.ok_or(CONFLICT)?;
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

        if self.initial == Some(Origin::Cloud) && cloud.is_none() {
            return Err(CONFLICT);
        }
        push(
            io,
            &object,
            key,
            &path,
            cloud,
            if self.initial.is_some() { None } else { base },
        )
        .await
        .map(Some)
    }
}
pub(in crate::sync) fn mark_resolved(path: &Path, key: &str, v: &Version) -> Result<()> {
    let f = stable(path)?;
    if job::Control::default().hash_reader(&f)? != v.digest {
        return Err(DRIVE_BUSY);
    }
    mark_uploaded(&f, key, &v.etag)
}
