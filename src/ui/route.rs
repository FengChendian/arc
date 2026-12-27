use crate::{
    sync::{Status, SyncFile},
    workspace::{Kind, Workspace},
};
use gpui_kit::assets::IconName;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Home(Kind),
    EntryDetail(usize),
    Exclusions(usize),
    Tasks,
    History,
    Settings,
}

impl Route {
    pub(super) fn after_removal(self, index: usize, kind: Kind) -> Self {
        match self {
            Self::EntryDetail(i) | Self::Exclusions(i) if i == index => Self::Home(kind),
            Self::Exclusions(i) if i > index => Self::Exclusions(i - 1),
            Self::EntryDetail(i) if i > index => Self::EntryDetail(i - 1),
            _ => self,
        }
    }
}

impl Kind {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Project => "项目",
            Self::Library => "库",
        }
    }

    pub(super) fn create_label(self) -> &'static str {
        match self {
            Self::Project => "新建项目",
            Self::Library => "新建库",
        }
    }

    pub(super) fn icon(self) -> IconName {
        match self {
            Self::Project => IconName::Folder,
            Self::Library => IconName::Database,
        }
    }
}

impl Workspace {
    pub(super) fn top_level_route(&self, route: Route) -> Route {
        match route {
            Route::EntryDetail(index) | Route::Exclusions(index) => {
                Route::Home(self.entries[index].kind)
            }
            _ => route,
        }
    }

    pub(super) fn label(&self, route: Route) -> &'static str {
        match route {
            Route::Home(kind) => kind.label(),
            Route::EntryDetail(index) => self.entries[index].kind.label(),
            Route::Exclusions(_) => "已排除的文件类型",
            Route::Tasks => "同步任务",
            Route::History => "历史记录",
            Route::Settings => "设置",
        }
    }

    pub(super) fn search_hint(&self, route: Route) -> Option<&'static str> {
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
    pub(super) fn files_for(&self, route: Route) -> impl Iterator<Item = (usize, &SyncFile)> {
        let (start, entries) = match route {
            Route::EntryDetail(index) => {
                (index, self.entries.get(index..=index).unwrap_or_default())
            }
            Route::Exclusions(_) | Route::Settings => (0, &[][..]),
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::Entry;

    #[test]
    fn detach_returns_to_the_list_or_preserves_the_current_entry() {
        let remove = |route: Route| route.after_removal(1, Kind::Project);
        assert_eq!(remove(Route::EntryDetail(1)), Route::Home(Kind::Project));
        assert_eq!(remove(Route::EntryDetail(2)), Route::EntryDetail(1));
        assert_eq!(remove(Route::EntryDetail(0)), Route::EntryDetail(0));
        assert_eq!(remove(Route::Exclusions(1)), Route::Home(Kind::Project));
        assert_eq!(remove(Route::Exclusions(2)), Route::Exclusions(1));
        assert_eq!(remove(Route::Tasks), Route::Tasks);
    }

    #[test]
    fn details_keep_their_parent_navigation() {
        let dir = tempfile::tempdir().unwrap();
        let mut workspace = Workspace::load(Some(dir.path().join("workspace.json")));
        for (kind, label) in [(Kind::Library, "库"), (Kind::Project, "项目")] {
            let home = Route::Home(kind);
            let detail = Route::EntryDetail(workspace.entries.len());
            workspace.create(kind, label, "").unwrap();
            assert_eq!(workspace.top_level_route(detail), home);
            let page = Route::Exclusions(workspace.entries.len() - 1);
            assert_eq!(workspace.top_level_route(page), home);
            assert_eq!(workspace.search_hint(page), None);
            assert_eq!(workspace.label(home), label);
            assert_eq!(workspace.label(detail), label);
        }
        assert_eq!(workspace.top_level_route(Route::Tasks), Route::Tasks);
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
            size: 1024,
            status: Status::Done,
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
        let mut workspace = Workspace::load(Some(dir.path().join("workspace.json")));
        workspace.entries.clear();
        for (kind, name, status) in [
            (Kind::Project, "A", Status::Paused),
            (Kind::Project, "B", Status::Syncing),
            (Kind::Library, "C", Status::Done),
        ] {
            workspace.entries.push(Entry {
                kind,
                name: name.into(),
                binding: None,
                description: String::new(),
                files: vec![SyncFile {
                    path: "notes/Plan.md".into(),
                    size: 1024,
                    status,
                }],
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
    }
}
