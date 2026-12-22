use crate::{files::SyncFile, navigator::Page, sync::SyncTask};
use serde::{Deserialize, Serialize};
use std::{fs, io, path::PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Project,
    Library,
}

impl Kind {
    pub fn home(self) -> Page {
        match self {
            Self::Project => Page::Projects,
            Self::Library => Page::Libraries,
        }
    }

    pub fn create_label(self) -> &'static str {
        match self {
            Self::Project => "新建项目",
            Self::Library => "新建库",
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct Entry {
    pub kind: Kind,
    pub name: String,
    pub description: String,
}

pub struct Workspace {
    path: Option<PathBuf>,
    pub entries: Vec<Entry>,
    // Built-in entries precede the persisted entries and never go to disk.
    local_start: usize,
    pub files: Vec<SyncFile>,
    pub task: Option<SyncTask>,
    pub load_failed: bool,
}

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
        let mut workspace = Self {
            path,
            entries: Vec::new(),
            local_start: 0,
            files: Vec::new(),
            task: None,
            load_failed: result.is_err(),
        };
        #[cfg(feature = "demo")]
        crate::demo::populate(&mut workspace);
        workspace.local_start = workspace.entries.len();
        workspace.entries.extend(result.unwrap_or_default());
        workspace
    }

    pub fn count(&self, kind: Kind) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.kind == kind)
            .count()
    }

    pub fn task_for(&self, project: usize) -> Option<&SyncTask> {
        self.task.as_ref().filter(|task| task.project == project)
    }

    pub fn linked_project(&self, library: usize) -> Option<usize> {
        self.files
            .iter()
            .find(|f| f.library == Some(library))
            .map(|f| f.project)
    }

    pub fn create(
        &mut self,
        kind: Kind,
        name: &str,
        description: &str,
    ) -> Result<(), &'static str> {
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

        self.entries.push(Entry {
            kind,
            name: name.into(),
            description: description.trim().into(),
        });
        if self.save().is_err() {
            self.entries.pop();
            return Err("保存失败，请检查本地存储空间和写入权限");
        }
        Ok(())
    }

    fn save(&self) -> io::Result<()> {
        let path = self.path.as_ref().ok_or(io::ErrorKind::NotFound)?;
        let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        fs::create_dir_all(dir)?;
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer_pretty(&mut temp, &self.entries[self.local_start..])?;
        temp.persist(path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_names_per_section_and_reopens_saved_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = Some(dir.path().join("workspace.json"));
        let mut workspace = Workspace::load(path.clone());
        let initial = workspace.count(Kind::Project);
        assert!(workspace.create(Kind::Library, " ", "").is_err());
        workspace
            .create(Kind::Project, " Paper ", " 初稿 ")
            .unwrap();
        assert!(workspace.create(Kind::Project, "PAPER", "").is_err());
        workspace.create(Kind::Library, "Paper", "").unwrap();
        let restored = Workspace::load(path);
        assert_eq!(restored.count(Kind::Project), initial + 1);
        assert_eq!(restored.count(Kind::Library), initial + 1);
        assert_eq!(restored.entries[restored.local_start].name, "Paper");
        assert_eq!(restored.entries[restored.local_start].description, "初稿");
    }

    #[cfg(not(feature = "demo"))]
    #[test]
    fn fresh_workspace_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::load(Some(dir.path().join("test.json")));
        assert!(workspace.entries.is_empty());
        assert!(workspace.files.is_empty());
        assert!(workspace.task.is_none());
    }

    #[test]
    fn unreadable_workspace_is_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.json");
        fs::write(&path, "invalid").unwrap();
        let mut workspace = Workspace::load(Some(path.clone()));
        assert!(workspace.create(Kind::Library, "New", "").is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "invalid");
    }
}
