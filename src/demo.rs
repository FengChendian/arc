//! Sample workspace data and the local sync simulator.
use crate::demo_task::{SyncCommand, SyncTask};
use crate::{
    sync::{Status, SyncFile},
    workspace::{Entry, Kind, Workspace},
};

const INITIAL: usize = 128;
const TOTAL: usize = 196;
pub const STEP_MS: usize = 260;
const ACTIVE_FILE: &str = "chapters/introduction.tex";
pub const MAIN_FILE: &str = "main.tex";
pub const FIGURE: &str = "figures/architecture.svg";
pub const REFERENCES: &str = "references.bib";

pub fn populate(workspace: &mut Workspace) {
    workspace.storage.insert(
        0,
        crate::cloud::Storage {
            name: "阿里云 OSS".into(),
            endpoint: "https://oss-cn-hangzhou.aliyuncs.com".into(),
            bucket: "arc-demo".into(),
            region: "cn-hangzhou".into(),
            demo: true,
            status: crate::cloud::ConnectionStatus::Connected,
            ..Default::default()
        },
    );
    let project = workspace.entries.len();
    let file = |path: &str, size| SyncFile {
        path: path.into(),
        size,
        status: if path == ACTIVE_FILE {
            Status::Pending
        } else {
            Status::Done
        },
    };
    workspace.entries.push(Entry {
        kind: Kind::Project,
        name: "Thesis".into(),
        binding: None,
        description: String::new(),
        files: vec![file(MAIN_FILE, 42 * 1024), file(ACTIVE_FILE, 128 * 1024)],
    });
    workspace.entries.push(Entry {
        kind: Kind::Library,
        name: "论文资料库".into(),
        binding: None,
        description: String::new(),
        files: vec![file(FIGURE, 8602), file(REFERENCES, 36 * 1024)],
    });

    workspace.task = Some(SyncTask {
        project,
        synced: INITIAL,
        total: TOTAL,
        state: Status::Pending,
        total_bytes: 3_400_000_000,
        bytes_per_second: 4_200_000,
        peak_bytes_per_second: 6_800_000,
        conflicts: 0,
        remaining_seconds: Some(seconds_left(INITIAL)),
    });
}

fn seconds_left(synced: usize) -> usize {
    ((TOTAL - synced) * STEP_MS).div_ceil(1000)
}

pub fn update(workspace: &mut Workspace, command: Option<&SyncCommand>) -> bool {
    let Some(task) = workspace.task.as_mut() else {
        return false;
    };
    match command {
        Some(command) if !task.accepts(command) => return task.running(),
        Some(SyncCommand::Pause) => task.state = Status::Paused,
        Some(SyncCommand::Start) => {
            if task.status() == Status::Done {
                task.synced = INITIAL;
            }
            task.state = Status::Syncing;
        }
        None if task.running() => task.synced += 1,
        None => return false,
    }
    task.remaining_seconds = Some(seconds_left(task.synced));
    if let Some(file) = workspace.entries[task.project]
        .files
        .iter_mut()
        .find(|file| file.path == ACTIVE_FILE)
    {
        file.status = task.status();
    }
    task.running()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_pauses_finishes_and_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let mut workspace = Workspace::load(Some(dir.path().join("demo.json")));
        let status = |workspace: &Workspace| {
            workspace.entries[workspace.task.as_ref().unwrap().project]
                .files
                .iter()
                .find(|file| file.path == ACTIVE_FILE)
                .unwrap()
                .status
        };
        assert_eq!(status(&workspace), Status::Pending);
        assert!(!update(&mut workspace, Some(&SyncCommand::Pause)));
        assert!(!update(&mut workspace, None));
        assert_eq!(status(&workspace), Status::Pending);
        assert!(update(&mut workspace, Some(&SyncCommand::Start)));
        assert!(!update(&mut workspace, Some(&SyncCommand::Pause)));
        assert!(!update(&mut workspace, None));
        assert_eq!(status(&workspace), Status::Paused);
        assert_eq!(workspace.task.as_ref().unwrap().synced, INITIAL);
        assert!(update(&mut workspace, Some(&SyncCommand::Start)));
        for _ in INITIAL..TOTAL {
            update(&mut workspace, None);
        }
        assert_eq!(status(&workspace), Status::Done);
        assert!(!update(&mut workspace, Some(&SyncCommand::Pause)));
        assert_eq!(status(&workspace), Status::Done);
        assert!(update(&mut workspace, Some(&SyncCommand::Start)));
        assert_eq!(status(&workspace), Status::Syncing);
        assert_eq!(workspace.task.unwrap().synced, INITIAL);
    }

    #[test]
    fn examples_are_not_saved_as_user_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("demo.json");
        let mut workspace = Workspace::load(Some(path.clone()));
        assert!(workspace.create(Kind::Project, " thesis ", "").is_err());
        assert!(workspace.create(Kind::Library, "论文资料库", "").is_err());
        workspace.create(Kind::Project, "Draft", "").unwrap();
        let saved: Vec<Entry> = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].name, "Draft");
        drop(workspace);
        assert_eq!(Workspace::load(Some(path)).count(Kind::Project), 2);
    }
}
