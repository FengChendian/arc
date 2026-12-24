use crate::sync::Status;
pub enum SyncCommand {
    Pause,
    Start,
}

pub struct SyncTask {
    pub project: usize,
    pub synced: usize,
    pub total: usize,
    pub state: Status,
    pub total_bytes: u64,
    pub bytes_per_second: u64,
    pub peak_bytes_per_second: u64,
    pub conflicts: usize,
    pub remaining_seconds: Option<usize>,
}

impl SyncTask {
    pub fn status(&self) -> Status {
        if self.synced >= self.total {
            Status::Done
        } else {
            self.state
        }
    }

    pub fn running(&self) -> bool {
        self.status() == Status::Syncing
    }

    pub fn accepts(&self, command: &SyncCommand) -> bool {
        match command {
            SyncCommand::Pause => self.running(),
            SyncCommand::Start => self.total > 0 && !self.running(),
        }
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
    use super::*;
    #[test]
    fn progress_handles_empty_paused_and_completed_tasks() {
        let mut task = SyncTask {
            project: 0,
            total: 0,
            synced: 0,
            state: Status::Pending,
            total_bytes: 0,
            bytes_per_second: 0,
            peak_bytes_per_second: 0,
            conflicts: 0,
            remaining_seconds: None,
        };
        assert_eq!(task.percent(), 0);
        assert!(!task.accepts(&SyncCommand::Pause));
        assert!(!task.accepts(&SyncCommand::Start));
        task.total = 3;
        task.synced = 2;
        assert_eq!(task.percent(), 66);
        assert_eq!(task.status(), Status::Pending);
        assert!(!task.accepts(&SyncCommand::Pause));
        assert!(task.accepts(&SyncCommand::Start));
        task.state = Status::Syncing;
        assert!(task.running());
        assert!(task.accepts(&SyncCommand::Pause));
        assert!(!task.accepts(&SyncCommand::Start));
        task.state = Status::Paused;
        assert_eq!(task.status(), Status::Paused);
        assert!(!task.accepts(&SyncCommand::Pause));
        task.synced = 3;
        assert_eq!(task.status(), Status::Done);
        assert!(!task.accepts(&SyncCommand::Pause));
        assert_eq!(task.percent(), 100);
    }
}
