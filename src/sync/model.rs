use serde::{Deserialize, Serialize};
use std::time::SystemTime;

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum Origin {
    Cloud,
    Local,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Version {
    pub digest: String,
    pub etag: String,
    pub size: u64,
    #[serde(default)]
    pub modified: Option<SystemTime>,
}

pub struct SyncFile {
    pub path: String,
    pub size: u64,
    pub status: Status,
}

pub enum SyncCommand {
    Pause,
    Start,
}

pub struct SyncTask {
    pub project: usize,
    pub synced: usize,
    pub total: usize,
    pub paused: bool,
    pub can_start: bool,
    pub total_bytes: u64,
    pub bytes_per_second: u64,
    pub peak_bytes_per_second: u64,
    pub conflicts: usize,
    pub remaining_seconds: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Syncing,
    Paused,
    Done,
}

impl SyncTask {
    pub fn status(&self) -> Status {
        if self.synced >= self.total {
            Status::Done
        } else if self.paused {
            Status::Paused
        } else {
            Status::Syncing
        }
    }

    pub fn running(&self) -> bool {
        self.status() == Status::Syncing
    }

    pub fn percent(&self) -> usize {
        if self.total == 0 {
            return 0;
        }
        ((self.synced.min(self.total) as u128 * 100) / self.total as u128) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::{Status, SyncTask};

    #[test]
    fn progress_handles_empty_paused_and_completed_tasks() {
        let mut task = SyncTask {
            project: 0,
            total: 0,
            synced: 0,
            paused: false,
            can_start: true,
            total_bytes: 0,
            bytes_per_second: 0,
            peak_bytes_per_second: 0,
            conflicts: 0,
            remaining_seconds: None,
        };
        assert_eq!(task.percent(), 0);
        task.total = 3;
        task.synced = 2;
        assert_eq!(task.percent(), 66);
        assert!(task.running());
        task.paused = true;
        assert_eq!(task.status(), Status::Paused);
        task.synced = 3;
        assert_eq!(task.status(), Status::Done);
        assert_eq!(task.percent(), 100);
    }
}
