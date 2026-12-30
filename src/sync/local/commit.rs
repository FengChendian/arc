//! Commit only the local file we verified. The sync root lock serializes
//! transactions, but does not prevent an editor from saving at the same path.
use super::super::{CONFLICT, DRIVE_BUSY, LOCAL, Result, SyncError, UNSAFE, job::Control};
use std::{
    fs,
    fs::File,
    io,
    path::{Path, PathBuf},
};

// Keep file bytes out of the metadata tree. Atomic handle renames require
// a directory on the same volume. Claim a new sibling, never reuse one.
pub(in crate::sync) fn pending_path(cache: &Path) -> Result<PathBuf> {
    use sha2::{Digest, Sha256};
    let root = cache.parent().ok_or(UNSAFE)?;
    let name = hex::encode(Sha256::digest(root.as_os_str().as_encoded_bytes()));
    Ok(root
        .parent()
        .ok_or(UNSAFE)?
        .join(format!(".arc-pending-local-{name}")))
}
const RECOVER: SyncError = SyncError::Message(
    "本地文件提交中断，请核对同步盘同级 .arc-pending-local-* 中的文件，移出并删除空暂存目录后重试",
);

// A crash between moving the old file and publishing the new one must never
// turn the missing path into a remote deletion on the next scan.
pub(in crate::sync) fn ensure_idle(cache: &Path) -> Result<()> {
    match fs::symlink_metadata(pending_path(cache)?) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        _ => Err(RECOVER),
    }
}

pub(in crate::sync) fn verified<'a>(
    cache: &Path,
    path: &'a Path,
    control: &Control,
    expected: &str,
) -> Result<Staged<'a>> {
    control.check()?;
    let file = platform::open(path)?;
    if control.hash_reader(&file)? != expected {
        return Err(CONFLICT);
    }
    control.check()?;
    let staged = stage(cache, path, file)?;
    // Unix file locks are advisory. Recheck the claimed inode after removing
    // its public name to catch in-place edits during the first hash.
    #[cfg(unix)]
    {
        use std::io::Seek;
        let mut file = &staged.file;
        let checked = file
            .rewind()
            .map_err(|_| LOCAL)
            .and_then(|_| control.hash_reader(file))
            .and_then(|digest| (digest == expected).then_some(()).ok_or(CONFLICT));
        if let Err(error) = checked {
            platform::restore(&staged.saved, path, file)?;
            return Err(error);
        }
    }
    Ok(staged)
}

pub(in crate::sync) struct Staged<'a> {
    original: &'a Path,
    saved: PathBuf,
    file: File,
    _dir: PendingDir,
}

// Only remove empty directories. A failed rollback or a panic must leave the
// old bytes and their original relative path accessible for recovery.
struct PendingDir {
    path: PathBuf,
    depth: usize,
}
impl Drop for PendingDir {
    fn drop(&mut self) {
        for dir in self.path.ancestors().take(self.depth) {
            if fs::remove_dir(dir).is_err() {
                break;
            }
        }
    }
}

pub(in crate::sync) fn stage<'a>(cache: &Path, path: &'a Path, file: File) -> Result<Staged<'a>> {
    let relative = path
        .strip_prefix(cache.parent().ok_or(UNSAFE)?)
        .map_err(|_| UNSAFE)?;
    if relative
        .components()
        .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err(UNSAFE);
    }
    let root = pending_path(cache)?;
    fs::create_dir(&root).map_err(|e| match e.kind() {
        io::ErrorKind::AlreadyExists => RECOVER,
        _ => LOCAL,
    })?;
    let mut dir = PendingDir {
        path: root,
        depth: 1,
    };
    for part in relative.parent().ok_or(UNSAFE)? {
        let next = dir.path.join(part);
        fs::create_dir(&next).map_err(|_| LOCAL)?;
        dir.path = next;
        dir.depth += 1;
    }
    let saved = dir.path.join(path.file_name().ok_or(UNSAFE)?);
    platform::claim(&file, path, &saved)?;
    Ok(Staged {
        original: path,
        saved,
        file,
        _dir: dir,
    })
}

impl Staged<'_> {
    // Leave the recovery directory in place until both names are accounted for.
    // A crash must not turn an interrupted rename into a cloud deletion.
    #[cfg(all(windows, test, not(feature = "sandbox")))]
    pub(in crate::sync) fn keep_as(
        self,
        target: &Path,
        replace: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        if let Err(error) = platform::claim(&self.file, &self.saved, target) {
            platform::restore(&self.saved, self.original, &self.file)?;
            return Err(error);
        }
        if let Err(error) = replace() {
            platform::restore(target, self.original, &self.file)?;
            return Err(error);
        }
        Ok(())
    }

    pub(in crate::sync) fn recycle(self, recycle: &impl Fn(&Path) -> Result<()>) -> Result<()> {
        // Shell recycle APIs take a path. Only give them the staged file,
        // never the live name that another application can recreate.
        drop(self.file);
        if let Err(error) = recycle(&self.saved) {
            let file = platform::open(&self.saved).map_err(|_| RECOVER)?;
            platform::restore(&self.saved, self.original, &file)?;
            return Err(error);
        }
        Ok(())
    }
}

#[cfg(windows)]
pub(in crate::sync) fn rename_file(file: &File, to: &Path) -> Result<()> {
    platform::rename(file, to).then_some(()).ok_or(DRIVE_BUSY)
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::{
        mem::offset_of,
        os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    };
    use windows_sys::Win32::Storage::FileSystem::*;

    pub(super) fn open(path: &Path) -> Result<File> {
        let file = File::options()
            .access_mode(FILE_GENERIC_READ | DELETE)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map_err(|_| DRIVE_BUSY)?;
        // A link substituted after the initial walk must not redirect a
        // handle-based rename. Only ordinary files and CFAPI files are valid.
        crate::sync::drive::state(&file)?;
        if file.metadata().map_err(|_| LOCAL)?.permissions().readonly() {
            return Err(LOCAL);
        }
        Ok(file)
    }

    pub(super) fn rename(file: &File, to: &Path) -> bool {
        let name: Vec<u16> = to.as_os_str().encode_wide().collect();
        let bytes = name.len() * size_of::<u16>();
        let size = size_of::<FILE_RENAME_INFO>() + bytes;
        let mut buffer = vec![0usize; size.div_ceil(size_of::<usize>())];
        let ptr = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        // The aligned, zeroed buffer includes the variable-length UTF-16 name
        // and terminator. ReplaceIfExists stays false, including on rollback.
        unsafe {
            (*ptr).FileNameLength = bytes as u32;
            let dst = ptr
                .byte_add(offset_of!(FILE_RENAME_INFO, FileName))
                .cast::<u16>();
            std::ptr::copy_nonoverlapping(name.as_ptr(), dst, name.len());
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FileRenameInfo,
                ptr.cast(),
                size as u32,
            ) != 0
        }
    }

    pub(super) fn claim(file: &File, _: &Path, saved: &Path) -> Result<()> {
        rename(file, saved).then_some(()).ok_or(DRIVE_BUSY)
    }
    pub(super) fn restore(_: &Path, original: &Path, file: &File) -> Result<()> {
        rename(file, original).then_some(()).ok_or(RECOVER)
    }
}

#[cfg(all(test, windows))]
#[test]
fn writer_and_editor_rename_are_blocked_while_reading_the_old_file() {
    use std::io::Read;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    fs::write(&path, b"prefix and tail").unwrap();
    let mut file = platform::open(&path).unwrap();
    file.read_exact(&mut [0; 6]).unwrap();
    assert!(File::options().write(true).open(&path).is_err());
    assert!(fs::rename(&path, dir.path().join("moved")).is_err());
    drop(file);
    fs::write(&path, b"editor").unwrap();
}

#[cfg(not(windows))]
mod platform {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    pub(super) fn open(path: &Path) -> Result<File> {
        let file = File::open(path).map_err(|_| DRIVE_BUSY)?;
        file.try_lock().map_err(|_| DRIVE_BUSY)?;
        Ok(file)
    }
    pub(super) fn claim(file: &File, path: &Path, saved: &Path) -> Result<()> {
        let expected = file.metadata().map_err(|_| LOCAL)?;
        fs::rename(path, saved).map_err(|_| DRIVE_BUSY)?;
        let actual = fs::symlink_metadata(saved).map_err(|_| RECOVER)?;
        if (expected.dev(), expected.ino()) != (actual.dev(), actual.ino()) {
            restore(saved, path, file)?;
            return Err(DRIVE_BUSY);
        }
        Ok(())
    }
    pub(super) fn restore(saved: &Path, original: &Path, _: &File) -> Result<()> {
        fs::hard_link(saved, original).map_err(|_| RECOVER)?;
        fs::remove_file(saved).map_err(|_| RECOVER)
    }
}
