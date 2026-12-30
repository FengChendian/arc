//! A drive uses the ordinary version journal, but never hashes or opens
//! clean placeholders for data during a scan.
mod files;
pub(super) use super::conflict_name::conflict_name;
mod placeholder;
use placeholder::*;
pub(super) use placeholder::{exclude_checkpoint, placeholder, rule_placeholder, state};
mod provider;
mod shell;
mod watch;
pub(super) use files::{apply, capture, directory_id, identity_applied, move_folder, move_peer};

use super::*;
pub(super) use provider::Connection;
#[cfg(feature = "sandbox")]
pub(crate) use provider::unregister;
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

fn validate_volume(path: &Path) -> Result<()> {
    use std::path::{Component, Prefix};
    const REQUIRED: &str = "请选择本机 NTFS 卷上的文件夹";
    if path.parent().is_none() {
        return Err(REQUIRED.into());
    }
    if !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
    {
        return Err(REQUIRED.into());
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
        return Err(REQUIRED.into());
    }
    Ok(())
}

#[cfg(feature = "sandbox")]
pub(crate) fn validate_sandbox_parent(path: &Path) -> Result<PathBuf> {
    validate_volume(path)?;
    let resolved = path.canonicalize().map_err(|_| LOCAL)?;
    validate_volume(&resolved)?;
    // Only the two explicit "not a sync root" results are safe. An access
    // error or unavailable Cloud Files service must not authorize a write.
    if provider::registered_filter(&resolved, Uuid::nil())? {
        return Err(UNSAFE);
    }
    Ok(resolved)
}

#[cfg(feature = "sandbox")]
pub(crate) fn check_sandbox_file(path: &Path) -> Result<()> {
    // Inspect the entry itself, without following a reparse point or reading data.
    let file = attributes(path)?;
    state(&file)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0
        || info.nNumberOfLinks != 1
    {
        return Err(UNSAFE);
    }
    Ok(())
}

pub(super) fn validate_root(path: &Path) -> Result<()> {
    validate_volume(path)?;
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
        return Err("此文件夹已属于其他同步盘，请选择独立的文件夹".into());
    }
    Ok(())
}

fn check(hr: i32, error: SyncError) -> Result<()> {
    if hr < 0 {
        #[cfg(test)]
        eprintln!("CFAPI {hr:#x} {error}");
        Err(error)
    } else {
        Ok(())
    }
}

#[cfg(all(test, not(feature = "sandbox")))]
pub(super) fn directory_synced(path: &Path) -> bool {
    matches!(directory_status(&attributes(path).unwrap()), Ok(Some(true)))
}
