use super::Binding;
use crate::workspace::Workspace;
use serde::{Deserialize, Serialize};
use std::{
    num::NonZeroU16,
    time::{Duration, Instant},
};

pub const AUTO_SYNC_POLL_INTERVAL: Duration = Duration::from_secs(1);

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

impl Binding {
    fn backoff_elapsed(&self, now: Instant) -> bool {
        let delay = Duration::from_secs((15u64 << self.failures.saturating_sub(1).min(6)).min(900));
        self.last_attempt
            .is_none_or(|last| now.saturating_duration_since(last) >= delay)
    }
    fn timer_due(&self, now: Instant) -> bool {
        self.schedule.enabled
            && self
                .last_attempt
                .is_none_or(|last| now.duration_since(last) >= self.schedule.interval())
    }

    pub(super) fn drive_due(&self, now: Instant) -> bool {
        if self.paused || self.detach || self.progress.is_some() {
            return false;
        }
        if self.last_attempt.is_none() {
            return true;
        }
        #[cfg(target_os = "macos")]
        if self.delete_review.is_empty() && self.local.join(".arcsync/provider-event").is_file() {
            return true;
        }
        if self.error.is_some() && !self.has_conflicts_only() {
            return self.retryable && self.backoff_elapsed(now);
        }
        #[cfg(windows)]
        if self.connection.as_ref().is_none_or(|c| c.modified()) {
            return true;
        }
        self.timer_due(now)
    }

    pub(super) fn local_check_only(&self, now: Instant) -> bool {
        self.last_attempt.is_some() && self.error.is_none() && !self.timer_due(now)
    }

    pub fn will_retry(&self) -> bool {
        self.error.is_some() && self.retryable
    }
}

impl Workspace {
    pub fn drives_due(&self) -> Vec<usize> {
        if self.load_failed {
            return Vec::new();
        }
        let now = Instant::now();
        self.bindings()
            .filter_map(|(index, b)| b.drive_due(now).then_some(index))
            .collect()
    }

    pub fn syncing(&self) -> bool {
        self.bindings().any(|(_, b)| b.progress.is_some())
    }

    pub fn set_schedule(&mut self, index: usize, schedule: SyncSchedule) -> bool {
        let Some(binding) = &mut self.entries[index].binding else {
            return false;
        };
        binding.settings_error = None;
        if binding.schedule == schedule {
            return true;
        }
        let old = std::mem::replace(&mut binding.schedule, schedule);
        if self.save().is_err() {
            let binding = self.entries[index].binding.as_mut().unwrap();
            binding.schedule = old;
            binding.settings_error = Some("无法保存检查设置，请检查磁盘空间和写入权限");
            return false;
        }
        true
    }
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
