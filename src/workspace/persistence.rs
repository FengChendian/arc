use super::{Storage, Workspace};
use crate::cloud::credentials;
use serde::Serialize;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub(crate) fn lock_file(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::File::options();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::*;
        options
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    file.try_lock()?;
    Ok(file)
}

impl Workspace {
    #[cfg(not(feature = "sandbox"))]
    pub fn local() -> io::Result<Self> {
        let file = if cfg!(feature = "demo") {
            "demo.json"
        } else {
            "workspace.json"
        };
        #[cfg(target_os = "macos")]
        let dir = crate::apple::container()?;
        #[cfg(not(target_os = "macos"))]
        let dir = dirs::data_local_dir().ok_or(io::ErrorKind::NotFound)?;
        let mut workspace = Self::open(dir.join("ArcSync").join(file))?;
        workspace.hide_legacy_unbound();
        Ok(workspace)
    }

    #[cfg(feature = "sandbox")]
    pub(crate) fn sandbox(directory: &Path) -> io::Result<Self> {
        // Never reopen a workspace, even if a previous sandbox crashed.
        fs::create_dir(directory)?;
        let path = directory.join("workspace.json");
        let lock = fs::File::create_new(path.with_extension("lock"))?;
        lock.try_lock()?;
        let mut workspace = Self::empty(path, lock);
        workspace
            .update_storage(None, Some(crate::sandbox::profile()))
            .map_err(io::Error::other)?;
        Ok(workspace)
    }

    #[cfg(any(test, not(feature = "sandbox")))]
    pub(super) fn hide_legacy_unbound(&mut self) {
        self.legacy_unbound.extend(
            self.entries
                .extract_if(self.local_start.., |entry| entry.binding.is_none()),
        );
    }

    #[cfg(test)]
    pub fn load(path: Option<PathBuf>) -> Self {
        Self::open(path.unwrap()).unwrap()
    }

    #[cfg(all(test, feature = "sandbox"))]
    pub(crate) fn try_load(path: PathBuf) -> io::Result<Self> {
        Self::open(path)
    }

    #[cfg(any(test, not(feature = "sandbox")))]
    pub(super) fn open(path: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
        let lock = lock_file(&path.with_extension("lock")).map_err(|e| {
            if e.kind() == io::ErrorKind::WouldBlock {
                io::Error::new(e.kind(), "此工作区已在另一个 Arc 实例中打开")
            } else {
                e
            }
        })?;
        fn read<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Vec<T>> {
            match fs::File::open(path) {
                Ok(file) => Ok(serde_json::from_reader(file)?),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
                Err(err) => Err(err),
            }
        }
        let result = read::<super::Entry>(&path);
        let storage = read::<Storage>(&path.with_extension("s3.json"));
        let mut workspace = Self::empty(path, lock);
        workspace.storage_load_failed = storage.is_err();
        workspace.storage.extend(storage.unwrap_or_default());
        workspace.load_failed = result.is_err();
        workspace.entries.extend(result.unwrap_or_default());
        #[cfg(feature = "sandbox")]
        for (_, binding) in workspace.bindings() {
            crate::sandbox::check_root(&binding.local).map_err(io::Error::other)?;
        }
        workspace.restore_bindings();
        Ok(workspace)
    }

    fn empty(path: PathBuf, lock: fs::File) -> Self {
        let mut workspace = Self {
            path,
            _lock: lock,
            storage_load_failed: false,
            storage: Vec::new(),
            entries: Vec::new(),
            legacy_unbound: Vec::new(),
            local_start: 0,
            task: None,
            load_failed: false,
        };
        #[cfg(feature = "demo")]
        crate::demo::populate(&mut workspace);
        workspace.local_start = workspace.entries.len();
        workspace
    }

    pub fn update_storage(
        &mut self,
        index: Option<usize>,
        value: Option<Storage>,
    ) -> Result<(), &'static str> {
        if self.load_failed {
            return Err("无法读取本地工作区，无法确认存储关联，请修复后重试");
        }
        if self.storage_load_failed {
            return Err("无法读取云端存储配置，请检查本地文件");
        }
        let path = self.path.with_extension("s3.json");
        let old = index.map(|i| &self.storage[i]);
        if old.is_some_and(|s| s.demo) {
            return Err("无法修改内置演示配置");
        }
        let old_id = old.and_then(|s| s.credential_id);
        if let Some(old) = old {
            self.validate_storage_change(old, value.as_ref())?;
        }
        let mut next = self.storage.clone();
        let mut new_id = None;
        if let Some(mut value) = value {
            if next.iter().enumerate().any(|(i, s)| {
                Some(i) != index && s.name.to_lowercase() == value.name.to_lowercase()
            }) {
                return Err("云端存储名称已存在");
            }
            if value.access_key_id.is_empty() || value.access_key_secret.is_empty() {
                return Err("请填写 Access Key ID 和 Access Key Secret");
            }
            #[cfg(feature = "sandbox")]
            if !crate::sandbox::is_mock(&value) {
                return Err("隔离测试仅支持内置模拟服务和测试凭据");
            }
            // Stage a separate credential so a failed file write leaves the old pair intact.
            new_id = Some(credentials::save(&value)?);
            value.profile_id = old.and_then(Storage::id).or(new_id);
            value.credential_id = new_id;
            match index {
                Some(i) => next[i] = value,
                None => next.push(value),
            }
        } else if let Some(i) = index {
            next.remove(i);
        }
        let persist = |profiles: &[Storage]| {
            let local: Vec<_> = profiles.iter().filter(|s| !s.demo).collect();
            Self::write_json(&path, &local)
        };
        let cleanup = || {
            if let Some(id) = new_id {
                credentials::delete(id)?;
            }
            Ok::<_, &'static str>(())
        };
        if persist(&next).is_err() {
            cleanup()?;
            return Err("无法保存云端存储配置，请检查写入权限");
        }
        if let Some(id) = old_id
            && !next.iter().any(|s| s.credential_id == Some(id))
            && let Err(error) = credentials::delete(id)
        {
            if persist(&self.storage).is_err() {
                self.storage = next;
                self.storage_load_failed = true;
                return Err("旧凭据清理失败且无法回滚配置，请重启后检查");
            }
            cleanup()?;
            return Err(error);
        }
        self.storage = next;
        Ok(())
    }

    pub fn save(&self) -> io::Result<()> {
        if self.load_failed {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let entries: Vec<_> = self.entries[self.local_start..]
            .iter()
            .chain(&self.legacy_unbound)
            .collect();
        Self::write_json(&self.path, &entries)
    }

    fn write_json(path: &std::path::Path, data: &(impl Serialize + ?Sized)) -> io::Result<()> {
        let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        fs::create_dir_all(dir)?;
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer_pretty(&mut temp, data)?;
        temp.persist(path)?;
        Ok(())
    }
}
