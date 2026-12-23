//! Sample workspace data and the local sync simulator.
use crate::{
    MainApp,
    files::SyncFile,
    tasks::{Status, SyncCommand, SyncTask},
    workspace::{Entry, Kind, Workspace},
};
use gpui_kit::{Context, Task, assets::IconName};
use std::time::Duration;

const INITIAL: usize = 128;
const TOTAL: usize = 196;
const STEP_MS: usize = 260;
const ACTIVE_FILE: &str = "chapters/introduction.tex";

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
    let file = |path: &'static str, icon, size: &'static str, updated: &'static str| SyncFile {
        path: path.into(),
        icon,
        size: size.into(),
        status: if path == ACTIVE_FILE {
            Status::Syncing
        } else {
            Status::Done
        },
        updated: updated.into(),
    };
    workspace.entries.push(Entry {
        kind: Kind::Project,
        name: "Thesis".into(),
        binding: None,
        description: String::new(),
        files: vec![
            file("main.tex", IconName::FileCode, "42 KB", "刚刚"),
            file(ACTIVE_FILE, IconName::FileText, "128 KB", "刚刚"),
        ],
    });
    workspace.entries.push(Entry {
        kind: Kind::Library,
        name: "论文资料库".into(),
        binding: None,
        description: String::new(),
        files: vec![
            file(
                "figures/architecture.svg",
                IconName::FileImage,
                "8.4 KB",
                "2 分钟前",
            ),
            file("references.bib", IconName::BookOpen, "36 KB", "5 分钟前"),
        ],
    });

    workspace.task = Some(SyncTask {
        project,
        synced: INITIAL,
        total: TOTAL,
        paused: false,
        can_start: true,
        total_size: "3.4 GB".into(),
        speed: "4.2 MB/s".into(),
        peak_speed: "6.8 MB/s".into(),
        conflicts: 0,
        remaining_seconds: Some(seconds_left(INITIAL)),
        action_hint: "演示同步进度，不会修改文件".into(),
    });
}

fn seconds_left(synced: usize) -> usize {
    ((TOTAL - synced) * STEP_MS).div_ceil(1000)
}

fn update(workspace: &mut Workspace, command: Option<&SyncCommand>) -> bool {
    let Some(task) = workspace.task.as_mut() else {
        return false;
    };
    match command {
        Some(SyncCommand::Pause) => task.paused = true,
        Some(SyncCommand::Start) => {
            if task.status() == Status::Done {
                task.synced = INITIAL;
            }
            task.paused = false;
        }
        None if task.running() => task.synced += 1,
        None => return false,
    }
    task.can_start = !task.running();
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

// Only the simulator consumes these commands until a sync backend is connected.
pub fn subscribe(cx: &mut Context<MainApp>) {
    let mut timer: Option<Task<()>> = None;
    cx.subscribe_self(move |app, command: &SyncCommand, cx| {
        // Dropping the old task stops its timer on pause or restart.
        drop(timer.take());
        if update(&mut app.workspace, Some(command)) {
            timer = Some(cx.spawn(async move |app, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(STEP_MS as u64))
                        .await;
                    let running = app.update(cx, |app, cx| {
                        let running = update(&mut app.workspace, None);
                        cx.notify();
                        running
                    });
                    if !matches!(running, Ok(true)) {
                        break;
                    }
                }
            }));
        }
        cx.notify();
    })
    .detach();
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
        assert!(!update(&mut workspace, Some(&SyncCommand::Pause)));
        assert!(!update(&mut workspace, None));
        assert_eq!(status(&workspace), Status::Paused);
        assert_eq!(workspace.task.as_ref().unwrap().synced, INITIAL);
        assert!(update(&mut workspace, Some(&SyncCommand::Start)));
        for _ in INITIAL..TOTAL {
            update(&mut workspace, None);
        }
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
        assert_eq!(Workspace::load(Some(path)).count(Kind::Project), 2);
    }
}
