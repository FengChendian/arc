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

#[derive(Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum Origin {
    #[default]
    Cloud,
    Local,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Version {
    pub digest: String,
    pub etag: String,
    pub size: u64,
    #[serde(default)]
    pub modified: Option<SystemTime>,
}

#[derive(Clone)]
pub struct SyncFile {
    pub path: String,
    pub size: u64,
    pub status: Status,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pending,
    Syncing,
    Paused,
    Failed,
    Done,
}

#[cfg(test)]
mod tests {
    use super::SyncSchedule;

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
}
