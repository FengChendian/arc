use super::{Storage, Workspace};
use crate::cloud::credentials;
use serde::Serialize;
use std::{fs, io, path::PathBuf};

impl Workspace {
    pub fn local() -> Self {
        let file = if cfg!(feature = "demo") {
            "demo.json"
        } else {
            "workspace.json"
        };
        Self::load(dirs::data_local_dir().map(|dir| dir.join("ArcSync").join(file)))
    }

    pub fn load(path: Option<PathBuf>) -> Self {
        let result = path.as_ref().map_or_else(
            || Err(io::ErrorKind::NotFound.into()),
            |path| match fs::File::open(path) {
                Ok(file) => Ok(serde_json::from_reader(file)?),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
                Err(err) => Err(err),
            },
        );
        let storage = path.as_ref().map_or(Ok(Vec::new()), |path| {
            match fs::File::open(path.with_extension("s3.json")) {
                Ok(file) => Ok(serde_json::from_reader(file)?),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
                Err(err) => Err(err),
            }
        });
        let mut workspace = Self {
            path,
            storage_load_failed: storage.is_err(),
            storage: storage.unwrap_or_default(),
            entries: Vec::new(),
            local_start: 0,
            task: None,
            load_failed: result.is_err(),
        };
        #[cfg(feature = "demo")]
        crate::demo::populate(&mut workspace);
        workspace.local_start = workspace.entries.len();
        workspace.entries.extend(result.unwrap_or_default());
        let mut migrated = false;
        for entry in &mut workspace.entries {
            if let Some(binding) = &mut entry.binding {
                let legacy = binding.needs_migration();
                binding.error = binding.load_snapshot().err().map(str::to_owned);
                migrated |= legacy && binding.error.is_none();
                entry.files = binding.files();
            }
        }
        if migrated && workspace.save().is_err() {
            workspace.load_failed = true;
        }
        workspace
    }

    pub fn update_storage(
        &mut self,
        index: Option<usize>,
        value: Option<Storage>,
    ) -> Result<(), &'static str> {
        if self.storage_load_failed {
            return Err("无法读取云端存储配置，请检查本地文件");
        }
        let path = self
            .path
            .as_ref()
            .ok_or("找不到本地配置目录")?
            .with_extension("s3.json");
        let old = index.map(|i| &self.storage[i]);
        if old.is_some_and(|s| s.demo) {
            return Err("无法修改内置演示配置");
        }
        let old_id = old.and_then(|s| s.credential_id);
        if let Some(old) = old
            && self
                .entries
                .iter()
                .filter_map(|e| e.binding.as_ref())
                .any(|b| Some(b.storage_id) == old.id())
            && value.as_ref().is_none_or(|v| {
                v.bucket != old.bucket || v.endpoint != old.endpoint || v.region != old.region
            })
        {
            return Err("该存储已关联项目或库，不能移除或更改服务地址、区域和 Bucket");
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
        let path = self.path.as_ref().ok_or(io::ErrorKind::NotFound)?;
        Self::write_json(path, &self.entries[self.local_start..])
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
