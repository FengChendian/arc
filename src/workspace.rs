use crate::{
    cloud::{Binding, Storage, credentials},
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<Binding>,
    #[serde(skip)]
    pub files: Vec<SyncFile>,
}

pub struct Workspace {
    path: Option<PathBuf>,
    pub storage: Vec<Storage>,
    storage_load_failed: bool,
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
        for entry in &mut workspace.entries {
            if let Some(binding) = &entry.binding {
                entry.files = binding.files();
            }
        }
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

    pub fn reserved_paths(&self) -> Vec<PathBuf> {
        self.entries
            .iter()
            .filter_map(|entry| entry.binding.as_ref().map(|b| b.local.clone()))
            .chain(
                self.path
                    .as_ref()
                    .and_then(|p| p.parent()?.canonicalize().ok()),
            )
            .collect()
    }

    pub fn profile(&self, id: uuid::Uuid) -> Option<&Storage> {
        self.storage.iter().find(|s| s.id() == Some(id) && !s.demo)
    }

    pub fn validate_directory(
        &self,
        storage: &Storage,
        directory: &str,
    ) -> Result<(), &'static str> {
        for binding in self.entries.iter().filter_map(|e| e.binding.as_ref()) {
            if binding.prefix.strip_suffix('/') == Some(directory)
                && self.profile(binding.storage_id).is_some_and(|s| {
                    s.endpoint.trim_end_matches('/') == storage.endpoint.trim_end_matches('/')
                        && s.bucket == storage.bucket
                })
            {
                return Err("该云端目录已关联其他项目或库");
            }
        }
        Ok(())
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
            binding: None,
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

    #[cfg(windows)]
    #[test]
    #[ignore = "uses a temporary Windows Credential Manager entry"]
    fn local_profiles_round_trip_without_demo_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.json");
        let load = || Workspace::load(Some(path.clone()));
        let mut workspace = load();
        let initial = usize::from(cfg!(feature = "demo"));
        assert_eq!(workspace.storage.len(), initial);
        #[cfg(feature = "demo")]
        assert_eq!(workspace.storage[0].name, "阿里云 OSS");
        let mut storage = Storage::test_profile("https://oss-cn-hangzhou.aliyuncs.com").unwrap();
        storage.access_key_id = "temporary-test-id".into();
        storage.access_key_secret = "temporary-test-secret".into();
        workspace
            .update_storage(None, Some(storage.clone()))
            .unwrap();
        let mut original = workspace.storage[initial].clone();
        original.access_key_id.clear();
        original.access_key_secret.clear();
        credentials::restore(&mut original).unwrap();
        assert_eq!(original.access_key_id, storage.access_key_id);
        assert_eq!(original.access_key_secret, storage.access_key_secret);
        original.endpoint = "https://other.example.com".into();
        assert!(credentials::restore(&mut original).is_err());
        original.endpoint = storage.endpoint.clone();
        storage.name = "BACKUP".into();
        assert!(
            workspace
                .update_storage(None, Some(storage.clone()))
                .is_err()
        );
        storage.name = "Archive".into();
        storage.access_key_secret = "rotated-secret".into();
        workspace
            .update_storage(Some(initial), Some(storage))
            .unwrap();
        let mut restored = load();
        assert!(credentials::restore(&mut original).is_err());
        let mut saved = restored.storage[initial].clone();
        assert_eq!(saved.id(), original.id());
        assert_ne!(saved.credential_id, original.credential_id);
        assert!(saved.access_key_id.is_empty() && saved.access_key_secret.is_empty());
        credentials::restore(&mut saved).unwrap();
        assert_eq!(saved.access_key_secret, "rotated-secret");
        assert_eq!(restored.storage.len(), initial + 1);
        assert_eq!(restored.storage[initial].name, "Archive");
        restored.update_storage(Some(initial), None).unwrap();
        assert!(credentials::restore(&mut saved).is_err());
        assert_eq!(load().storage.len(), initial);
        assert_eq!(
            std::fs::read_to_string(path.with_extension("s3.json")).unwrap(),
            "[]"
        );
    }

    #[test]
    fn corrupt_storage_is_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.json");
        let config = path.with_extension("s3.json");
        std::fs::write(&config, "invalid").unwrap();
        let mut workspace = Workspace::load(Some(path));
        assert!(
            workspace
                .update_storage(
                    None,
                    Some(Storage::test_profile("https://example.com").unwrap())
                )
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(config).unwrap(), "invalid");
    }
}
