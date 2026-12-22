use crate::{
    files::SyncFile,
    tasks::{Status, SyncTask},
};
use serde::{Deserialize, Serialize};
use std::{fs, io, path::PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Project,
    Library,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Home(Kind),
    EntryDetail(usize),
    Tasks,
    History,
    Settings,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Project => "项目",
            Self::Library => "库",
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
    #[serde(skip)]
    pub files: Vec<SyncFile>,
}

pub struct Workspace {
    path: Option<PathBuf>,
    pub entries: Vec<Entry>,
    // Built-in entries precede the persisted entries and never go to disk.
    local_start: usize,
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
            task: None,
            load_failed: result.is_err(),
        };
        #[cfg(feature = "demo")]
        crate::demo::populate(&mut workspace);
        workspace.local_start = workspace.entries.len();
        workspace.entries.extend(result.unwrap_or_default());
        workspace
    }

    pub fn top_level_route(&self, route: Route) -> Route {
        match route {
            Route::EntryDetail(index) => Route::Home(self.entries[index].kind),
            _ => route,
        }
    }

    pub fn label(&self, route: Route) -> &'static str {
        match route {
            Route::Home(kind) => kind.label(),
            Route::EntryDetail(index) => self.entries[index].kind.label(),
            Route::Tasks => "同步任务",
            Route::History => "历史记录",
            Route::Settings => "设置",
        }
    }

    pub fn search_hint(&self, route: Route) -> Option<&'static str> {
        let has_files = self.files_for(route).next().is_some();
        match route {
            Route::Home(Kind::Project) if has_files => Some("搜索项目或文件…"),
            Route::Home(Kind::Library) if has_files => Some("搜索库或文件…"),
            Route::Home(Kind::Project) => Some("搜索项目…"),
            Route::Home(Kind::Library) => Some("搜索库…"),
            Route::Settings => None,
            _ => has_files.then_some("搜索文件…"),
        }
    }

    // Keep the entry index for row IDs when different entries share a path.
    pub fn files_for(&self, route: Route) -> impl Iterator<Item = (usize, &SyncFile)> {
        let (start, entries) = match route {
            Route::EntryDetail(index) => {
                (index, self.entries.get(index..=index).unwrap_or_default())
            }
            Route::Settings => (0, &[][..]),
            _ => (0, self.entries.as_slice()),
        };
        entries
            .iter()
            .enumerate()
            .filter(move |(_, entry)| match route {
                Route::Home(kind) => entry.kind == kind,
                _ => true,
            })
            .flat_map(move |(offset, entry)| {
                entry.files.iter().map(move |file| (start + offset, file))
            })
            .filter(move |(_, file)| match route {
                Route::Tasks => file.status != Status::Done,
                Route::History => file.status == Status::Done,
                _ => true,
            })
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
            files: Vec::new(),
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
    fn details_keep_their_parent_navigation() {
        let dir = tempfile::tempdir().unwrap();
        let mut workspace = Workspace::load(Some(dir.path().join("workspace.json")));
        for (kind, label) in [(Kind::Library, "库"), (Kind::Project, "项目")] {
            let home = Route::Home(kind);
            let detail = Route::EntryDetail(workspace.entries.len());
            workspace.create(kind, label, "").unwrap();
            assert_eq!(workspace.top_level_route(detail), home);
            assert_eq!(workspace.label(home), label);
            assert_eq!(workspace.label(detail), label);
        }
        assert_eq!(workspace.top_level_route(Route::Tasks), Route::Tasks);
    }

    #[test]
    #[cfg(feature = "demo")]
    fn only_projects_show_sync_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let mut workspace = Workspace::load(Some(dir.path().join("demo.json")));
        let index = workspace.task.as_ref().unwrap().project;
        assert!(workspace.task_for(index).is_some());
        workspace.entries[index].kind = Kind::Library;
        assert!(workspace.task_for(index).is_none());
    }

    #[test]
    fn search_hints_follow_available_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut workspace = Workspace::load(Some(dir.path().join("workspace.json")));
        workspace.entries.clear();
        assert_eq!(
            workspace.search_hint(Route::Home(Kind::Project)),
            Some("搜索项目…")
        );
        assert_eq!(
            workspace.search_hint(Route::Home(Kind::Library)),
            Some("搜索库…")
        );
        assert_eq!(workspace.search_hint(Route::Settings), None);
        workspace.entries.push(Entry {
            kind: Kind::Project,
            name: "A".into(),
            description: String::new(),
            files: vec![],
        });
        assert_eq!(workspace.search_hint(Route::EntryDetail(0)), None);
        workspace.entries[0].files.push(SyncFile {
            path: "a.txt".into(),
            icon: gpui_kit::assets::IconName::FileText,
            size: "1 KB".into(),
            status: Status::Done,
            updated: "".into(),
        });
        assert_eq!(
            workspace.search_hint(Route::Home(Kind::Project)),
            Some("搜索项目或文件…")
        );
        assert_eq!(
            workspace.search_hint(Route::EntryDetail(0)),
            Some("搜索文件…")
        );
        assert_eq!(workspace.search_hint(Route::History), Some("搜索文件…"));
        assert_eq!(workspace.search_hint(Route::Tasks), None);
        workspace.entries[0].kind = Kind::Library;
        assert_eq!(
            workspace.search_hint(Route::Home(Kind::Library)),
            Some("搜索库或文件…")
        );
    }

    #[test]
    fn files_follow_entry_and_sync_status() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.json");
        let mut workspace = Workspace::load(Some(path.clone()));
        workspace.entries.clear();
        workspace.local_start = 0;
        for (kind, name, status) in [
            (Kind::Project, "A", Status::Paused),
            (Kind::Project, "B", Status::Syncing),
            (Kind::Library, "C", Status::Done),
        ] {
            workspace.create(kind, name, "").unwrap();
            workspace.entries.last_mut().unwrap().files.push(SyncFile {
                path: "notes/Plan.md".into(),
                icon: gpui_kit::assets::IconName::FileText,
                size: "1 KB".into(),
                status,
                updated: "".into(),
            });
        }
        let indices = |route| {
            workspace
                .files_for(route)
                .map(|(index, _)| index)
                .collect::<Vec<_>>()
        };
        assert_eq!(indices(Route::Home(Kind::Project)), [0, 1]);
        assert_eq!(indices(Route::Home(Kind::Library)), [2]);
        assert_eq!(indices(Route::EntryDetail(1)), [1]);
        assert_eq!(indices(Route::EntryDetail(2)), [2]);

        assert!(indices(Route::EntryDetail(3)).is_empty());
        assert_eq!(indices(Route::Tasks), [0, 1]);
        assert_eq!(indices(Route::History), [2]);
        assert!(indices(Route::Settings).is_empty());
        assert!(!fs::read_to_string(path).unwrap().contains("\"files\""));
    }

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
