//! Runs inside supervised_drive_round_trip so the owner cleans up all roots,
//! including when an assertion fails. Each client has its own workspace.
use super::*;
use crate::workspace::Kind;
use std::time::{Duration, Instant};

struct Client {
    workspace: Workspace,
    index: usize,
    root: PathBuf,
}

impl Client {
    fn join(base: &Path, project: &str) -> Self {
        let mut workspace = Workspace::sandbox(&base.join(Uuid::new_v4().to_string())).unwrap();
        let storage = workspace.storage.iter().find(|s| !s.demo).unwrap();
        let root = new_folder(false).unwrap();
        let binding = Binding::prepare_from(storage, project, &root, &[], Origin::Cloud).unwrap();
        let index = workspace.entries.len();
        workspace
            .add_entry(Kind::Project, project, "", Some(binding))
            .unwrap();
        let mut client = Self {
            workspace,
            index,
            root,
        };
        client.sync();
        client
    }

    fn check(&mut self, automatic: bool) -> Option<String> {
        let job = if automatic {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(job) = self.workspace.begin_drive_check(self.index) {
                    break job;
                }
                assert!(Instant::now() < deadline, "missing change notification");
                std::thread::sleep(Duration::from_millis(10));
            }
        } else {
            self.workspace.begin_sync(self.index).unwrap()
        };
        let result = job.run(|_, _, _| {});
        let error = result.error.clone();
        self.workspace.finish_sync(self.index, result);
        error
    }

    fn sync(&mut self) {
        assert_eq!(self.check(false), None);
    }
}

pub(super) fn run(base: &Path, storage: &Storage) {
    let op = cloud::operator(storage).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let put = |key: &str, data: &'static str| {
        rt.block_on(op.write(key, data)).unwrap();
    };
    let exists = |key: &str| rt.block_on(op.exists(key)).unwrap();
    let read = |key: &str| rt.block_on(op.read(key)).unwrap().to_vec();

    for (project, dest) in [
        ("suffix", "draft.tmp"),
        ("pruned", "hidden/sub/draft"),
        ("reused", "backup.tmp"),
    ] {
        let original = format!("{project}/draft");
        put(&original, "only copy");
        put(&format!("{project}/.ignore"), "*.tmp\nhidden/\n");
        let mut client = Client::join(base, project);
        let src = client.root.join("draft");
        let dst = client.root.join(dest);
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        assert!(sync::sandbox_placeholder(&src).unwrap());
        fs::rename(&src, &dst).unwrap();
        if project == "reused" {
            fs::write(&src, "new draft").unwrap();
        }
        // Repeat after the notification was consumed. Do not read before
        // both checks: a read could mask loss of an online-only file.
        for _ in 0..2 {
            assert!(client.check(false).unwrap().contains("移入排除范围"));
            assert_eq!(read(&original), b"only copy");
            assert!(!exists(&format!("{project}/{dest}")));
        }
        assert_eq!(fs::read(&dst).unwrap(), b"only copy");
        if project == "reused" {
            fs::remove_file(&src).unwrap();
        }
        fs::rename(&dst, &src).unwrap();
        client.sync();
        fs::rename(&src, client.root.join("allowed")).unwrap();
        client.sync();
        assert_eq!(read(&format!("{project}/allowed")), b"only copy");
        assert!(!exists(&original));
    }

    for (project, peer_name) in [("case", "REPORT.txt"), ("parent", "report.txt/child")] {
        put(&format!("{project}/anchor"), "keep");
        let mut a = Client::join(base, project);
        let mut b = Client::join(base, project);
        let dst = a.root.join(peer_name);
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::write(&dst, "peer").unwrap();
        a.sync();
        let local = b.root.join("report.txt");
        fs::write(&local, "mine").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        // Initial placeholder notifications may precede the new file event.
        loop {
            if let Some(error) = b.check(true) {
                assert!(
                    error.contains("路径大小写") || error.contains("同时用作文件和目录"),
                    "{error}"
                );
                break;
            }
            assert!(!exists(&format!("{project}/report.txt")));
            assert!(Instant::now() < deadline);
        }
        assert_eq!(read(&format!("{project}/{peer_name}")), b"peer");
        assert!(!exists(&format!("{project}/report.txt")));
        assert_eq!(fs::read(&local).unwrap(), b"mine");
        fs::rename(local, b.root.join("unique")).unwrap();
        b.sync();
        a.sync();
        assert_eq!(fs::read(a.root.join("unique")).unwrap(), b"mine");
    }

    put("kind/anchor", "keep");
    put("kind/item", "original");
    let mut a = Client::join(base, "kind");
    let mut peer = Client::join(base, "kind");
    let item = a.root.join("item");
    fs::remove_file(&item).unwrap();
    a.sync();
    fs::create_dir(&item).unwrap();
    a.sync();
    assert!(exists("kind/item/"));
    peer.sync();
    assert!(peer.root.join("item").is_dir());
    fs::remove_dir(&item).unwrap();
    a.sync();
    fs::write(&item, "replacement").unwrap();
    fs::write(a.root.join("other"), "independent").unwrap();
    a.sync();
    peer.sync();
    assert_eq!(read("kind/other"), b"independent");
    assert_eq!(fs::read(peer.root.join("item")).unwrap(), b"replacement");
    let mut fresh = Client::join(base, "kind");
    assert_eq!(fs::read(fresh.root.join("item")).unwrap(), b"replacement");
    fs::remove_file(fresh.root.join("item")).unwrap();
    fresh.sync();
    fs::create_dir(fresh.root.join("item")).unwrap();
    fresh.sync();
    assert!(exists("kind/item/"));
}
