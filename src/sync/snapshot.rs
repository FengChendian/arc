use super::{
    Binding, LOCAL, Origin, Result, SyncError, UNSAFE, Version,
    local::is_link,
    reconcile::{Decision, DeletePlan},
};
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    delete_review: DeletePlan,
}

impl Workspace {
    pub fn restore_bindings(&mut self) {
        let mut migrated = false;
        for entry in &mut self.entries {
            if let Some(binding) = &mut entry.binding {
                let legacy = binding.legacy.is_some();
                binding.error = binding.load_snapshot().err().map(|e| e.to_string());
                migrated |= legacy && binding.error.is_none();
                if binding.error.is_none() && !binding.delete_review.is_empty() {
                    binding.decision = Some(Decision::Deletes(binding.delete_review.clone()));
                    binding.error = Some(SyncError::ConfirmDeletes.to_string());
                }
                entry.files = binding.files();
            }
        }
        if migrated && self.save().is_err() {
            self.load_failed = true;
        }
    }
}

impl Binding {
    fn metadata_dir(&self, create: bool) -> Result<PathBuf> {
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
        Ok(dir)
    }

    pub(super) fn lock_directory(&self, create: bool) -> Result<fs::File> {
        let cache = self.metadata_dir(create)?;
        let path = cache.join("sync.lock");
        match fs::symlink_metadata(&path) {
            Ok(m) if !m.is_file() || is_link(&m) => return Err(UNSAFE),
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(WRITE.into()),
            _ => {}
        }
        let guard = crate::workspace::lock_file(&path).map_err(|e| -> SyncError {
            if e.kind() == io::ErrorKind::WouldBlock {
                "此目录正在由另一个同步任务使用".into()
            } else {
                WRITE.into()
            }
        })?;
        super::local::commit::ensure_idle(&cache)?;
        Ok(guard)
    }

    pub(super) fn snapshot_path(&self, create: bool) -> Result<PathBuf> {
        let path = self.metadata_dir(create)?.join(FILE);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() && !is_link(&meta) => Ok(path),
            Ok(_) => Err(UNSAFE),
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => Ok(path),
            Err(_) => Err(READ.into()),
        }
    }

    // The caller keeps the guard through transfer and publication of the new snapshot.
    pub(super) fn load_snapshot(&mut self) -> Result<fs::File> {
        let create = self.initial.is_some() || self.legacy.is_some();
        let guard = self.lock_directory(create)?;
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
                self.delete_review = saved.delete_review;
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
        Ok(guard)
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
            delete_review: self.delete_review.clone(),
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
