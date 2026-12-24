use super::{Binding, SyncSchedule};
use crate::{cloud::ConnectionStatus, workspace::Workspace};
use std::time::{Duration, Instant};

pub const AUTO_SYNC_POLL_INTERVAL: Duration = Duration::from_secs(5);

impl Binding {
    // Both modes persist the timer in SyncSchedule. On a drive it only
    // controls idle cloud checks, never startup, retries or local saves.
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
        if self.paused || !self.is_drive() || self.progress.is_some() {
            return false;
        }
        if self.last_attempt.is_none() {
            return true;
        }
        if self.error.is_some() {
            return self.retryable && self.backoff_elapsed(now);
        }
        #[cfg(windows)]
        if self.connection.as_ref().is_none_or(|c| c.modified()) {
            return true;
        }
        self.timer_due(now)
    }

    pub(super) fn local_check_only(&self, now: Instant) -> bool {
        self.is_drive()
            && self.last_attempt.is_some()
            && self.error.is_none()
            && !self.timer_due(now)
    }

    pub(super) fn auto_due(&self, now: Instant) -> bool {
        !self.paused
            && !self.is_drive()
            && self.timer_due(now)
            && self.progress.is_none()
            && (self.error.is_none() || (self.retryable && self.backoff_elapsed(now)))
    }

    pub fn will_retry(&self) -> bool {
        (self.is_drive() || self.schedule.enabled) && self.error.is_some() && self.retryable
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

    // Serialize background scans. An explicit sync can still start for another entry.
    pub fn next_auto_sync(&self, now: Instant) -> Option<usize> {
        if self.syncing() || self.load_failed {
            return None;
        }
        self.bindings()
            .filter(|(_, b)| b.auto_due(now))
            .filter(|(_, b)| {
                !self
                    .profile(b.storage_id)
                    .is_some_and(|s| s.status == ConnectionStatus::Connecting)
            })
            .min_by_key(|(_, b)| b.last_attempt)
            .map(|(index, _)| index)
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
