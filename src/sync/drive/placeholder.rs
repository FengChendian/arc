use super::*;
#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Identity {
    pub(super) key: String,
    pub(super) etag: String,
    pub(super) repo: Uuid,
    pub(super) rev: Uuid,
    pub(super) digest: String,
    pub(super) size: u64,
}

impl Identity {
    pub(super) fn new(key: &str, repo: Uuid, h: &history::Head) -> Result<Self> {
        let v = h.live().ok_or(history::BAD)?;
        Ok(Self {
            key: key.into(),
            repo,
            rev: h.step.rev,
            etag: v.etag,
            size: v.size,
            digest: v.digest,
        })
    }
    pub(super) fn encode(&self) -> Result<Vec<u8>> {
        let bytes = serde_json::to_vec(self).map_err(|_| UNSAFE)?;
        if bytes.len() > CF_PLACEHOLDER_MAX_FILE_IDENTITY_LENGTH as usize {
            return Err(UNSAFE);
        }
        Ok(bytes)
    }

    pub(super) fn decode(bytes: &[u8]) -> Result<Self> {
        let value: Self = serde_json::from_slice(bytes).map_err(|_| UNSAFE)?;
        if snapshot::reserved(&value.key)
            || !value.key.split('/').all(valid_component)
            || value.digest.len() != 64
            || value.etag.is_empty()
        {
            return Err(UNSAFE);
        }
        Ok(value)
    }
}

pub(super) fn metadata(size: u64) -> Result<CF_FS_METADATA> {
    Ok(CF_FS_METADATA {
        BasicInfo: FILE_BASIC_INFO {
            FileAttributes: FILE_ATTRIBUTE_NORMAL,
            ..Default::default()
        },
        FileSize: size.try_into().map_err(|_| UNSAFE)?,
    })
}

pub(super) fn create(path: &Path, id: &Identity) -> Result<()> {
    let dir = path.parent().ok_or(UNSAFE)?;
    fs::create_dir_all(dir).map_err(|_| LOCAL)?;
    let name = wide(Path::new(path.file_name().ok_or(UNSAFE)?));
    let identity = id.encode()?;
    let mut entry = CF_PLACEHOLDER_CREATE_INFO {
        RelativeFileName: name.as_ptr(),
        FsMetadata: metadata(id.size)?,
        FileIdentity: identity.as_ptr().cast(),
        FileIdentityLength: identity.len() as u32,
        Flags: CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC,
        ..Default::default()
    };
    check(
        unsafe {
            CfCreatePlaceholders(
                wide(dir).as_ptr(),
                &mut entry,
                1,
                CF_CREATE_FLAG_NONE,
                null_mut(),
            )
        },
        LOCAL,
    )?;
    check(entry.Result, LOCAL)
}

pub(super) fn attributes(path: &Path) -> Result<File> {
    File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .map_err(|_| DRIVE_BUSY)
}

pub(in crate::sync) fn state(file: &File) -> Result<u32> {
    let mut tag = FILE_ATTRIBUTE_TAG_INFO::default();
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            (&raw mut tag).cast(),
            size_of_val(&tag) as u32,
        )
    };
    if ok == 0 {
        return Err(DRIVE_BUSY);
    }
    if tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        return Ok(0);
    }
    let state =
        unsafe { CfGetPlaceholderStateFromAttributeTag(tag.FileAttributes, tag.ReparseTag) };
    if state == CF_PLACEHOLDER_STATE_INVALID || state & CF_PLACEHOLDER_STATE_PLACEHOLDER == 0 {
        return Err(UNSAFE);
    }
    Ok(state)
}

pub(in crate::sync) fn placeholder(path: &Path) -> Result<bool> {
    Ok(state(&attributes(path)?)? != 0)
}

// Check the reparse point itself before opening a rule file for data.
pub(in crate::sync) fn rule_placeholder(
    path: &Path,
    key: &str,
    repo: Option<Uuid>,
) -> Result<bool> {
    let p = inspect(&attributes(path)?)?.ok_or(UNSAFE)?;
    if Some(p.identity.repo) != repo
        || !(p.identity.key.eq_ignore_ascii_case(key)
            || (local::rule_file(key) && local::rule_file(&p.identity.key)))
    {
        return Err(UNSAFE);
    }
    Ok(p.clean)
}

pub(super) struct CloudFile {
    pub(super) identity: Identity,
    pub(super) clean: bool,
    pub(super) unchanged: bool,
}

pub(super) fn inspect(file: &File) -> Result<Option<CloudFile>> {
    if state(file)? == 0 {
        return Ok(None);
    }
    // A variable length FileIdentity follows the fixed header. Use an
    // aligned, zeroed buffer and check the actual byte count before decoding.
    let mut buf = [0u64; 528];
    let mut used = 0;
    check(
        unsafe {
            CfGetPlaceholderInfo(
                file.as_raw_handle(),
                CF_PLACEHOLDER_INFO_STANDARD,
                buf.as_mut_ptr().cast(),
                size_of_val(&buf) as u32,
                &mut used,
            )
        },
        DRIVE_BUSY,
    )?;
    let header = unsafe { &*buf.as_ptr().cast::<CF_PLACEHOLDER_STANDARD_INFO>() };
    let start = offset_of!(CF_PLACEHOLDER_STANDARD_INFO, FileIdentity);
    let end = start + header.FileIdentityLength as usize;
    if end > used as usize || end > size_of_val(&buf) {
        return Err(UNSAFE);
    }
    let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), end) };
    let identity = Identity::decode(&bytes[start..])?;
    let clean = header.InSyncState == CF_IN_SYNC_STATE_IN_SYNC;
    // A name change clears InSync even for a fully online file. Trust the
    // original content only when no bytes were modified and EOF is unchanged.
    let unchanged = clean
        || (header.ModifiedDataSize == 0
            && file.metadata().map_err(|_| DRIVE_BUSY)?.len() == identity.size);
    Ok(Some(CloudFile {
        identity,
        clean,
        unchanged,
    }))
}

pub(super) struct Exclusive(pub(super) HANDLE);
impl Drop for Exclusive {
    fn drop(&mut self) {
        unsafe { CfCloseHandle(self.0) }
    }
}

pub(super) fn refresh(path: &Path, id: &Identity, evict: bool) -> Result<()> {
    let identity = id.encode()?;
    let meta = metadata(id.size)?;
    let mut handle = null_mut();
    check(
        unsafe {
            CfOpenFileWithOplock(
                wide(path).as_ptr(),
                CF_OPEN_FILE_FLAG_EXCLUSIVE | CF_OPEN_FILE_FLAG_WRITE_ACCESS,
                &mut handle,
            )
        },
        DRIVE_BUSY,
    )?;
    let handle = Exclusive(handle);
    // VERIFY_IN_SYNC protects a save racing with this scan. Never evict dirty bytes.
    check(
        unsafe {
            CfUpdatePlaceholder(
                handle.0,
                &meta,
                identity.as_ptr().cast(),
                identity.len() as u32,
                null(),
                0,
                CF_UPDATE_FLAG_VERIFY_IN_SYNC
                    | if evict { CF_UPDATE_FLAG_DEHYDRATE } else { 0 }
                    | CF_UPDATE_FLAG_MARK_IN_SYNC,
                null_mut(),
                null_mut(),
            )
        },
        DRIVE_BUSY,
    )
}

pub(super) fn mark_uploaded(file: &File, id: &Identity) -> Result<()> {
    let id = id.encode()?;
    let handle = file.as_raw_handle();
    let hr = if state(file)? == 0 {
        unsafe {
            CfConvertToPlaceholder(
                handle,
                id.as_ptr().cast(),
                id.len() as u32,
                CF_CONVERT_FLAG_MARK_IN_SYNC,
                null_mut(),
                null_mut(),
            )
        }
    } else {
        unsafe {
            CfUpdatePlaceholder(
                handle,
                null(),
                id.as_ptr().cast(),
                id.len() as u32,
                null(),
                0,
                CF_UPDATE_FLAG_MARK_IN_SYNC,
                null_mut(),
                null_mut(),
            )
        }
    };
    check(hr, DRIVE_BUSY)
}

// The local journal is never uploaded. Exclude the tree once per connection.
pub(super) fn exclude_metadata(root: &Path) -> Result<()> {
    let dir = attributes(&root.join(snapshot::DIR))?;
    let meta = dir.metadata().map_err(|_| LOCAL)?;
    if !meta.is_dir() || local::is_link(&meta) {
        return Err(UNSAFE);
    }
    set_pin(
        &dir,
        CF_PIN_STATE_EXCLUDED,
        CF_SET_PIN_FLAG_RECURSE | CF_SET_PIN_FLAG_RECURSE_STOP_ON_ERROR,
    )
}

fn set_pin(file: &File, pin: CF_PIN_STATE, flags: CF_SET_PIN_FLAGS) -> Result<()> {
    check(
        unsafe { CfSetPinState(file.as_raw_handle(), pin, flags, null_mut()) },
        DRIVE_BUSY,
    )
}

// tempfile resets Windows attributes during persist. Restore the exclusion
// on the exact handle we wrote. A badge failure must not fail a durable save.
pub(in crate::sync) fn exclude_checkpoint(file: &File) {
    let _ = set_pin(file, CF_PIN_STATE_EXCLUDED, CF_SET_PIN_FLAG_NONE);
}

fn excluded_pin(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    // Only Excluded has both bits. Preserve ordinary pin preferences.
    let mask = FILE_ATTRIBUTE_PINNED | FILE_ATTRIBUTE_UNPINNED;
    meta.file_attributes() & mask == mask
}

impl local::Tree {
    pub(in crate::sync) fn check_exclusion(
        &mut self,
        key: &str,
        meta: &fs::Metadata,
        excluded: bool,
    ) {
        // Avoid feeding redundant attribute writes back to the watcher.
        if excluded_pin(meta) != excluded {
            self.pin_changes.insert(key.to_owned(), excluded);
        }
    }
}

impl Binding {
    pub(in crate::sync) fn publish_exclusions(&self, tree: &mut local::Tree) -> Result<()> {
        if self.connection.is_none() || !tree.rules.deferred.is_empty() {
            return Ok(());
        }
        // Parent first, so re-included children inherit the restored state.
        for (key, excluded) in std::mem::take(&mut tree.pin_changes) {
            self.control.check()?;
            // An unavailable badge must not prevent syncing other files.
            let _ = update_exclusion(&self.local.join(key), excluded);
        }
        Ok(())
    }
}

fn update_exclusion(path: &Path, excluded: bool) -> Result<()> {
    let file = attributes(path)?;
    state(&file)?; // Never follow links or change unrelated reparse points.
    let meta = file.metadata().map_err(|_| LOCAL)?;
    if excluded_pin(&meta) == excluded {
        return Ok(());
    }
    if !excluded {
        // Descendants may still match more specific rules.
        return set_pin(&file, CF_PIN_STATE_INHERIT, CF_SET_PIN_FLAG_NONE);
    }
    // The scan prunes excluded directories. Let Windows mark their children.
    let flags = if meta.is_dir() {
        CF_SET_PIN_FLAG_RECURSE
    } else {
        CF_SET_PIN_FLAG_NONE
    };
    set_pin(&file, CF_PIN_STATE_EXCLUDED, flags)
}

// Windows can hide the cloud reparse tag on fully populated directories.
// Query CFAPI itself before converting, marking or reverting one.
fn directory_handle(path: &Path) -> Result<File> {
    let dir = File::options()
        .access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES | FILE_WRITE_DATA)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|_| DRIVE_BUSY)?;
    if !dir.metadata().map_err(|_| LOCAL)?.is_dir() {
        return Err(UNSAFE);
    }
    state(&dir)?; // reject junctions and unrelated reparse points
    Ok(dir)
}

pub(super) fn directory_status(dir: &File) -> Result<Option<bool>> {
    use windows_sys::Win32::Foundation::ERROR_NOT_A_CLOUD_FILE;
    let mut buf = [0u64; 520];
    let hr = unsafe {
        CfGetPlaceholderInfo(
            dir.as_raw_handle(),
            CF_PLACEHOLDER_INFO_BASIC,
            buf.as_mut_ptr().cast(),
            size_of_val(&buf) as u32,
            null_mut(),
        )
    };
    if hr == windows::core::HRESULT::from_win32(ERROR_NOT_A_CLOUD_FILE).0 {
        return Ok(None);
    }
    check(hr, DRIVE_BUSY)?;
    let info = unsafe { &*buf.as_ptr().cast::<CF_PLACEHOLDER_BASIC_INFO>() };
    Ok(Some(info.InSyncState == CF_IN_SYNC_STATE_IN_SYNC))
}

pub(super) fn mark_directory(path: &Path) -> Result<()> {
    let dir = directory_handle(path)?;
    let handle = dir.as_raw_handle();
    let hr = match directory_status(&dir)? {
        Some(true) => return Ok(()),
        Some(false) => unsafe {
            CfSetInSyncState(
                handle,
                CF_IN_SYNC_STATE_IN_SYNC,
                CF_SET_IN_SYNC_FLAG_NONE,
                null_mut(),
            )
        },
        None => unsafe {
            CfConvertToPlaceholder(
                handle,
                null(),
                0,
                CF_CONVERT_FLAG_MARK_IN_SYNC,
                null_mut(),
                null_mut(),
            )
        },
    };
    check(hr, DRIVE_BUSY)
}

#[cfg(all(test, not(feature = "sandbox")))]
pub(super) fn revert_directory(path: &Path) -> Result<()> {
    if directory_status(&attributes(path)?)?.is_some() {
        let dir = directory_handle(path)?;
        check(
            unsafe { CfRevertPlaceholder(dir.as_raw_handle(), CF_REVERT_FLAG_NONE, null_mut()) },
            DRIVE_BUSY,
        )?;
    }
    Ok(())
}
