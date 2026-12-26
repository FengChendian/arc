use super::*;

impl remote::Object {
    pub(in crate::sync) fn placeholder(&self) -> Version {
        Version {
            etag: self.version.0.clone(),
            size: self.version.1,
            digest: String::new(),
            modified: self.modified,
        }
    }
}

fn conflict_name(
    key: &str,
    time: std::time::SystemTime,
    occupied: impl Fn(&str) -> Result<bool>,
) -> Result<String> {
    let stamp = jiff::Timestamp::try_from(time)
        .map_err(|_| LOCAL)?
        .to_zoned(jiff::tz::TimeZone::system())
        .strftime("%Y%m%d_%H%M%S")
        .to_string();
    let (parent, name) = key.split_at(key.rfind('/').map_or(0, |n| n + 1));
    let (stem, extension) =
        name.split_at(name.rfind('.').filter(|i| *i != 0).unwrap_or(name.len()));
    for i in 0..1000 {
        let suffix = if i == 0 {
            format!("_{stamp}")
        } else {
            format!("_{stamp}_{i}")
        };
        let mut stem = stem;
        while stem.encode_utf16().count() + suffix.len() + extension.encode_utf16().count() > 255 {
            stem = stem
                .split_at(stem.char_indices().next_back().ok_or(UNSAFE)?.0)
                .0;
        }
        let copy = format!("{parent}{stem}{suffix}{extension}");
        if !occupied(&copy)? {
            return Ok(copy);
        }
    }
    Err("冲突副本名称已被占用，请手动另存本地文件".into())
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
    previous: Option<&Version>,
) -> Result<(Version, Result<()>)> {
    let tag = cloud.map(|c| c.0.as_str());
    let uploaded = if tag == base {
        io.upload(object, path, base, previous).await?
    } else {
        // Recover a completed PUT whose response or journal write was lost.
        // Never advance the base on the strength of a timestamp or size alone.
        let (tag, size) = cloud.ok_or(CONFLICT)?;
        if fs::metadata(path).map_err(|_| LOCAL)?.len() != *size {
            return Err(CONFLICT);
        }
        let digest = io.control.digest(path)?;
        if io.remote_digest(object, tag, *size).await? != digest {
            return Err(CONFLICT);
        }
        Version {
            digest,
            etag: tag.clone(),
            size: *size,
            modified: modified(&fs::metadata(path).map_err(|_| LOCAL)?),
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
    pub(in crate::sync) fn keep_drive_conflict(
        &self,
        io: &Transfer<'_>,
        key: &str,
        objects: &remote::Objects,
    ) -> Result<String> {
        let path = self.local.join(key);
        let meta = fs::metadata(&path).map_err(|_| DRIVE_BUSY)?;
        let time = modified(&meta).ok_or(LOCAL)?;
        let copy = conflict_name(key, time, |name| {
            if self.versions.contains_key(name)
                || objects.contains_key(name)
                || objects
                    .range(format!("{name}/")..)
                    .next()
                    .is_some_and(|(k, _)| k.starts_with(&format!("{name}/")))
            {
                return Ok(true);
            }
            self.local.join(name).try_exists().map_err(|_| LOCAL)
        })?;
        let digest = self.control.digest(&path)?;
        let staged = local::commit::verified(io.cache, &path, &self.control, &digest)?;
        staged.keep_as(&self.local.join(&copy), || {
            if let Some(o) = objects.get(key) {
                create(&path, key, &o.version.0, o.version.1)?;
            }
            Ok(())
        })?;
        Ok(copy)
    }

    pub(in crate::sync) async fn drive_file(
        &self,
        io: &Transfer<'_>,
        key: &str,
        exists: bool,
        remote: Option<&remote::Object>,
        previous: Option<&Version>,
    ) -> Result<Option<(Version, Result<()>)>> {
        let path = self.local.join(key);
        let object = format!("{}{key}", self.prefix);
        let cloud = remote.map(|o| &o.version);
        if !exists {
            let item = remote.ok_or(CONFLICT)?;
            create(&path, key, &item.version.0, item.version.1)?;
            return Ok(Some((item.placeholder(), Ok(()))));
        }
        let item = inspect(&attributes(&path)?)?;
        let original = item.as_ref().filter(|p| p.identity.key == *key);
        if let Some(p) = original.filter(|p| p.clean) {
            let item = remote.ok_or(CONFLICT)?;
            let (tag, size) = &item.version;
            let mut cached = item.placeholder();
            if p.identity.etag != *tag {
                refresh(&path, key, tag, *size)?;
            } else if let Some(old) = previous.filter(|v| v.etag == *tag && v.size == *size) {
                // Online-only placeholders must not be hydrated just to compute a digest.
                if !old.digest.is_empty()
                    || state(&attributes(&path)?)? & CF_PLACEHOLDER_STATE_PARTIALLY_ON_DISK != 0
                {
                    return Ok(None);
                }
                let file = stable(&path)?;
                if !inspect(&file)?
                    .is_some_and(|v| v.clean && v.identity.key == key && v.identity.etag == *tag)
                {
                    return Err(DRIVE_BUSY);
                }
                cached.digest = self.control.hash_reader(&file)?;
                cached.modified = modified(&file.metadata().map_err(|_| LOCAL)?);
            }
            return Ok(Some((cached, Ok(()))));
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

        if self.initializing_from_cloud() && cloud.is_none() {
            return Err(CONFLICT);
        }
        // A timestamp change or a replacement with identical bytes is not a local edit.
        // If the cloud advanced in the meantime, discard only the verified clean bytes.
        if let (Some(old), Some(item)) = (previous, remote)
            && !old.digest.is_empty()
            && old.etag != item.version.0
            && fs::metadata(&path).map_err(|_| DRIVE_BUSY)?.len() == old.size
            && io.control.digest(&path)? == old.digest
        {
            mark_resolved(&path, key, old)?;
            refresh(&path, key, &item.version.0, item.version.1)?;
            return Ok(Some((item.placeholder(), Ok(()))));
        }
        push(
            io,
            &object,
            key,
            &path,
            cloud,
            if self.initializing_from_cloud() {
                None
            } else {
                base
            },
            previous,
        )
        .await
        .map(Some)
    }
}
fn mark_resolved(path: &Path, key: &str, v: &Version) -> Result<()> {
    let f = stable(path)?;
    if job::Control::default().hash_reader(&f)? != v.digest {
        return Err(DRIVE_BUSY);
    }
    mark_uploaded(&f, key, &v.etag)
}

#[test]
fn conflict_names_keep_extensions_time_and_collision_suffixes() {
    let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    let stamp = jiff::Timestamp::try_from(when)
        .unwrap()
        .to_zoned(jiff::tz::TimeZone::system())
        .strftime("%Y%m%d_%H%M%S");
    let first = conflict_name("目录/a.b.txt", when, |_| Ok(false)).unwrap();
    assert_eq!(first, format!("目录/a.b_{stamp}.txt"));
    let second = conflict_name("目录/a.b.txt", when, |p| Ok(p == first)).unwrap();
    assert_eq!(second, format!("目录/a.b_{stamp}_1.txt"));
    assert_eq!(
        conflict_name(".env", when, |_| Ok(false)).unwrap(),
        format!(".env_{stamp}")
    );
}
