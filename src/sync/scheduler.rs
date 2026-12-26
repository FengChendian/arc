use super::{Binding, SyncSchedule};
use crate::workspace::Workspace;
use std::time::{Duration, Instant};

pub const AUTO_SYNC_POLL_INTERVAL: Duration = Duration::from_secs(1);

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
