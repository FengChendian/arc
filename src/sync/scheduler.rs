use super::{Binding, SyncSchedule};
use crate::{cloud::ConnectionStatus, workspace::Workspace};
use std::time::{Duration, Instant};

pub const AUTO_SYNC_POLL_INTERVAL: Duration = Duration::from_secs(5);

impl Binding {
    pub(super) fn auto_due(&self, now: Instant) -> bool {
        self.schedule.enabled
            && self.progress.is_none()
            && (self.error.is_none() || self.retryable)
            && self
                .last_attempt
                .is_none_or(|last| now.duration_since(last) >= self.schedule.interval())
    }

    pub fn will_retry(&self) -> bool {
        self.schedule.enabled && self.error.is_some() && self.retryable
    }
}

impl Workspace {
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

    pub fn set_auto_sync(&mut self, index: usize, schedule: SyncSchedule) -> bool {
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
            binding.settings_error = Some("无法保存自动同步设置，请检查磁盘空间和写入权限");
            return false;
        }
        true
    }
}
