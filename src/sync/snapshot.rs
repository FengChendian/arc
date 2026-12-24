use super::{Binding, LOCAL, Origin, Result, UNSAFE, Version, local::is_link};
use crate::workspace::Workspace;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub(super) const DIR: &str = ".arcsync";
pub(super) const FILE: &str = "versions.json";
const READ: &str = "无法读取项目同步记录，请检查 .arcsync/versions.json";
const WRITE: &str = "无法保存项目同步记录，请检查 .arcsync 的写入权限和磁盘空间";

pub(super) fn reserved(key: &str) -> bool {
    key.split('/').next().unwrap().eq_ignore_ascii_case(DIR)
}

#[derive(Serialize, Deserialize)]
struct Snapshot<T> {
    storage_id: Uuid,
    prefix: String,
    initial: Option<Origin>,
    versions: T,
}

impl Workspace {
    pub fn restore_bindings(&mut self) {
        let mut migrated = false;
        for entry in &mut self.entries {
            if let Some(binding) = &mut entry.binding {
                let legacy = binding.legacy.is_some();
                binding.error = binding.load_snapshot().err().map(|e| e.to_string());
                migrated |= legacy && binding.error.is_none();
                entry.files = binding.files();
            }
        }
        if migrated && self.save().is_err() {
            self.load_failed = true;
        }
    }
}

impl Binding {
    pub(super) fn snapshot_path(&self, create: bool) -> Result<PathBuf> {
        if self.local.canonicalize().map_err(|_| LOCAL)? != self.local {
            return Err(UNSAFE);
        }
        let dir = self.local.join(DIR);
        if create
            && let Err(e) = fs::create_dir(&dir)
            && e.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(WRITE.into());
        }
        let meta = fs::symlink_metadata(&dir).map_err(|_| READ)?;
        if !meta.is_dir() || is_link(&meta) {
            return Err(UNSAFE);
        }
        let path = dir.join(FILE);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() && !is_link(&meta) => Ok(path),
            Ok(_) => Err(UNSAFE),
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => Ok(path),
            Err(_) => Err(READ.into()),
        }
    }

    pub(super) fn load_snapshot(&mut self) -> Result<()> {
        let create = self.initial.is_some() || self.legacy.is_some();
        let path = self.snapshot_path(create)?;
        match fs::File::open(&path) {
            Ok(file) => {
                let saved: Snapshot<BTreeMap<String, Version>> =
                    serde_json::from_reader(BufReader::new(file)).map_err(|_| READ)?;
                if saved.storage_id != self.storage_id || saved.prefix != self.prefix {
                    return Err("项目同步记录与当前云端绑定不匹配".into());
                }
                self.initial = saved.initial;
                self.versions = saved.versions;
            }
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                if let Some(legacy) = &self.legacy {
                    self.versions = legacy.clone();
                }
                self.versions.retain(|key, _| !reserved(key));
                self.write_snapshot(&path, true)?;
            }
            Err(_) => return Err(READ.into()),
        }
        self.versions.retain(|key, _| !reserved(key));
        self.legacy = None;
        Ok(())
    }

    pub(super) fn save_snapshot(&self) -> Result<()> {
        self.write_snapshot(&self.snapshot_path(false)?, false)
    }

    fn write_snapshot(&self, path: &Path, new: bool) -> Result<()> {
        let saved = Snapshot {
            storage_id: self.storage_id,
            prefix: self.prefix.clone(),
            initial: self.initial,
            versions: &self.versions,
        };
        let mut temp =
            tempfile::NamedTempFile::new_in(path.parent().unwrap()).map_err(|_| WRITE)?;
        {
            let mut writer = BufWriter::new(&mut temp);
            serde_json::to_writer(&mut writer, &saved).map_err(|_| WRITE)?;
            writer.flush().map_err(|_| WRITE)?;
        }
        temp.as_file().sync_all().map_err(|_| WRITE)?;
        if new {
            temp.persist_noclobber(path).map_err(|_| WRITE)?;
        } else {
            temp.persist(path).map_err(|_| WRITE)?;
        }
        Ok(())
    }
}
