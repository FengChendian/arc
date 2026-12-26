use crate::demo_task::SyncTask;
mod persistence;
pub(crate) use persistence::lock_file;
#[cfg(test)]
mod tests;

use crate::{
    cloud::Storage,
    sync::{Binding, SyncFile},
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Project,
    Library,
}

#[derive(Serialize, Deserialize)]
pub struct Entry {
    pub kind: Kind,
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<Binding>,
    #[serde(skip)]
    pub files: Vec<SyncFile>,
}

pub struct Workspace {
    path: PathBuf,
    // A stable sibling stays locked while the JSON files are atomically replaced.
    _lock: std::fs::File,
    pub storage: Vec<Storage>,
    storage_load_failed: bool,
    pub entries: Vec<Entry>,
    // Older versions saved detached entries without a binding. Preserve their
    // metadata on disk without listing them or reserving their names.
    legacy_unbound: Vec<Entry>,
    // Built-in entries precede the persisted entries and never go to disk.
    local_start: usize,
    pub task: Option<SyncTask>,
    pub load_failed: bool,
}

impl Workspace {
    pub fn is_demo_entry(&self, index: usize) -> bool {
        index < self.local_start
    }

    pub fn count(&self, kind: Kind) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.kind == kind)
            .count()
    }

    pub fn task_for(&self, index: usize) -> Option<&SyncTask> {
        if self.entries.get(index)?.kind != Kind::Project {
            return None;
        }
        self.task.as_ref().filter(|task| task.project == index)
    }

    pub fn validate_name(&self, kind: Kind, name: &str) -> Result<(), &'static str> {
        let name = name.trim();
        if name.is_empty() {
            return Err("请输入名称");
        }
        let key = name.to_lowercase();
        let taken = self
            .entries
            .iter()
            .any(|e| e.kind == kind && e.name.to_lowercase() == key);
        if taken {
            return Err("名称已存在，请换一个名称");
        }
        if self.load_failed {
            return Err("无法读取本地工作区，请检查文件后重试");
        }

        Ok(())
    }

    pub fn bindings(&self) -> impl Iterator<Item = (usize, &Binding)> {
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(i, entry)| entry.binding.as_ref().map(|binding| (i, binding)))
    }

    pub fn reserved_paths(&self) -> Vec<PathBuf> {
        self.bindings()
            .map(|(_, binding)| binding.local.clone())
            .chain(self.path.parent().and_then(|p| p.canonicalize().ok()))
            .collect()
    }

    pub fn profile(&self, id: uuid::Uuid) -> Option<&Storage> {
        self.storage.iter().find(|s| s.id() == Some(id) && !s.demo)
    }

    #[cfg(test)]
    pub fn create(
        &mut self,
        kind: Kind,
        name: &str,
        description: &str,
    ) -> Result<(), &'static str> {
        self.add_entry(kind, name, description, None)
    }

    pub fn add_entry(
        &mut self,
        kind: Kind,
        name: &str,
        description: &str,
        binding: Option<Binding>,
    ) -> Result<(), &'static str> {
        self.validate_name(kind, name)?;
        // Revalidate after asynchronous preparation: another entry may now own this prefix.
        if let Some(binding) = &binding
            && let Some(profile) = self.profile(binding.storage_id)
        {
            self.validate_directory(profile, binding.prefix.trim_end_matches('/'))?;
        }
        self.entries.push(Entry {
            kind,
            name: name.trim().into(),
            description: description.trim().into(),
            binding,
            files: Vec::new(),
        });
        if self.save().is_err() {
            self.entries.pop();
            return Err("保存失败，请检查本地存储空间和写入权限");
        }
        Ok(())
    }
}
