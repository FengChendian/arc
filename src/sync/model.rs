use serde::{Deserialize, Serialize};
use std::{
    num::NonZeroU16,
    time::{Duration, SystemTime},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncSchedule {
    // A missing flag means this binding predates automatic deletion propagation.
    #[serde(default, rename = "auto_sync")]
    pub enabled: bool,
    #[serde(default = "default_minutes")]
    pub interval_minutes: NonZeroU16,
}

const fn default_minutes() -> NonZeroU16 {
    NonZeroU16::MIN
}

impl SyncSchedule {
    pub const NEW: Self = Self {
        enabled: false,
        interval_minutes: default_minutes(),
    };

    pub fn from_input(enabled: bool, minutes: &str) -> Result<Self, &'static str> {
        let schedule = Self {
            enabled,
            ..Self::NEW
        };
        match schedule.with_minutes(minutes) {
            Err(_) if !enabled => Ok(schedule),
            result => result,
        }
    }

    pub fn with_minutes(self, text: &str) -> Result<Self, &'static str> {
        let interval_minutes = text
            .trim()
            .parse::<NonZeroU16>()
            .ok()
            .filter(|n| n.get() <= 1440)
            .ok_or("请输入 1 至 1440 分钟的整数间隔")?;
        Ok(Self {
            interval_minutes,
            ..self
        })
    }

    pub fn interval(self) -> Duration {
        Duration::from_secs(u64::from(self.interval_minutes.get()) * 60)
    }
}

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
    pub state: Status,
    pub total_bytes: u64,
    pub bytes_per_second: u64,
    pub peak_bytes_per_second: u64,
    pub conflicts: usize,
    pub remaining_seconds: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pending,
    Syncing,
    Paused,
    Failed,
    Done,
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
    use super::{Status, SyncCommand, SyncSchedule, SyncTask};

    #[test]
    fn schedule_validates_whole_minutes_and_preserves_legacy_preferences() {
        assert_eq!(SyncSchedule::from_input(false, ""), Ok(SyncSchedule::NEW));
        assert!(SyncSchedule::from_input(true, "").is_err());
        assert_eq!(
            SyncSchedule::from_input(false, "17"),
            SyncSchedule::NEW.with_minutes("17")
        );
        for text in ["", "0", "-5", "1.5", "1441", "999999", "abc"] {
            assert!(SyncSchedule::NEW.with_minutes(text).is_err());
        }
        assert_eq!(
            SyncSchedule::NEW
                .with_minutes(" 1 ")
                .unwrap()
                .interval()
                .as_secs(),
            60
        );
        assert_eq!(
            SyncSchedule::NEW
                .with_minutes("1440")
                .unwrap()
                .interval()
                .as_secs(),
            86400
        );
        let legacy: SyncSchedule = serde_json::from_str(r#"{"auto_sync":true}"#).unwrap();
        assert!(legacy.enabled);
        assert_eq!(legacy.interval(), SyncSchedule::NEW.interval());
    }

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
