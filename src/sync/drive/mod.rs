//! A drive uses the ordinary version journal, but never hashes or opens
//! clean placeholders for data during a scan.
mod provider;
mod reconcile;

use super::*;
pub(super) use provider::Connection;
use std::{
    fs::File,
    mem::{offset_of, size_of_val},
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::HANDLE,
    Storage::{CloudFilters::*, FileSystem::*},
};

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

pub(super) fn validate_root(path: &Path) -> Result<()> {
    use std::path::{Component, Prefix};
    const REQUIRED: &str = "请选择本机 NTFS 卷上的空文件夹";
    if !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
    {
        return Err(REQUIRED);
    }
    let dir = File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .map_err(|_| LOCAL)?;
    let mut name = [0u16; 32];
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            dir.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            null_mut(),
            name.as_mut_ptr(),
            name.len() as u32,
        )
    };
    if ok == 0 || !String::from_utf16_lossy(&name).starts_with("NTFS\0") {
        return Err(REQUIRED);
    }
    let mut info = CF_SYNC_ROOT_BASIC_INFO::default();
    if unsafe {
        CfGetSyncRootInfoByPath(
            wide(path).as_ptr(),
            CF_SYNC_ROOT_INFO_BASIC,
            (&raw mut info).cast(),
            size_of_val(&info) as u32,
            null_mut(),
        )
    } >= 0
    {
        return Err("此文件夹已属于其他同步盘，请选择独立的空文件夹");
    }
    Ok(())
}

fn check(hr: i32, error: &'static str) -> Result<()> {
    if hr < 0 {
        #[cfg(test)]
        eprintln!("CFAPI {hr:#x} {error}");
        Err(error)
    } else {
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Identity {
    key: String,
    etag: String,
}

impl Identity {
    fn encode(key: &str, etag: &str) -> Result<Vec<u8>> {
        let bytes = serde_json::to_vec(&Self {
            key: key.into(),
            etag: etag.into(),
        })
        .map_err(|_| UNSAFE)?;
        if bytes.len() > CF_PLACEHOLDER_MAX_FILE_IDENTITY_LENGTH as usize {
            return Err(UNSAFE);
        }
        Ok(bytes)
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let value: Self = serde_json::from_slice(bytes).map_err(|_| UNSAFE)?;
        if snapshot::reserved(&value.key)
            || !value.key.split('/').all(valid_component)
            || value.etag.is_empty()
        {
            return Err(UNSAFE);
        }
        Ok(value)
    }
}

fn metadata(size: u64) -> Result<CF_FS_METADATA> {
    Ok(CF_FS_METADATA {
        BasicInfo: FILE_BASIC_INFO {
            FileAttributes: FILE_ATTRIBUTE_NORMAL,
            ..Default::default()
        },
        FileSize: size.try_into().map_err(|_| UNSAFE)?,
    })
}

fn create(path: &Path, key: &str, tag: &str, size: u64) -> Result<()> {
    let dir = path.parent().ok_or(UNSAFE)?;
    fs::create_dir_all(dir).map_err(|_| LOCAL)?;
    let name = wide(Path::new(path.file_name().ok_or(UNSAFE)?));
    let identity = Identity::encode(key, tag)?;
    let mut entry = CF_PLACEHOLDER_CREATE_INFO {
        RelativeFileName: name.as_ptr(),
        FsMetadata: metadata(size)?,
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

fn attributes(path: &Path) -> Result<File> {
    File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|_| DRIVE_BUSY)
}

fn state(file: &File) -> Result<u32> {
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

pub(super) fn placeholder(path: &Path) -> Result<bool> {
    Ok(state(&attributes(path)?)? != 0)
}

struct CloudFile {
    identity: Identity,
    clean: bool,
}

fn inspect(file: &File) -> Result<Option<CloudFile>> {
    if state(file)? == 0 {
        return Ok(None);
    }
    // A variable length FileIdentity follows the fixed header. Use an
    // aligned, zeroed buffer and check the actual byte count before decoding.
    let mut buf = [0u64; 520];
    let mut used = 0;
    check(
        unsafe {
            CfGetPlaceholderInfo(
                file.as_raw_handle(),
                CF_PLACEHOLDER_INFO_BASIC,
                buf.as_mut_ptr().cast(),
                size_of_val(&buf) as u32,
                &mut used,
            )
        },
        DRIVE_BUSY,
    )?;
    let header = unsafe { &*buf.as_ptr().cast::<CF_PLACEHOLDER_BASIC_INFO>() };
    let start = offset_of!(CF_PLACEHOLDER_BASIC_INFO, FileIdentity);
    let end = start + header.FileIdentityLength as usize;
    if end > used as usize || end > size_of_val(&buf) {
        return Err(UNSAFE);
    }
    let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), end) };
    Ok(Some(CloudFile {
        identity: Identity::decode(&bytes[start..])?,
        clean: header.InSyncState == CF_IN_SYNC_STATE_IN_SYNC,
    }))
}

struct Exclusive(HANDLE);
impl Drop for Exclusive {
    fn drop(&mut self) {
        unsafe { CfCloseHandle(self.0) }
    }
}

fn refresh(path: &Path, key: &str, tag: &str, size: u64) -> Result<()> {
    let identity = Identity::encode(key, tag)?;
    let meta = metadata(size)?;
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
                    | CF_UPDATE_FLAG_DEHYDRATE
                    | CF_UPDATE_FLAG_MARK_IN_SYNC,
                null_mut(),
                null_mut(),
            )
        },
        DRIVE_BUSY,
    )
}

fn mark_uploaded(file: &File, key: &str, tag: &str) -> Result<()> {
    let id = Identity::encode(key, tag)?;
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
