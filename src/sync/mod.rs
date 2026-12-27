//! On-demand drives. CFAPI owns the Windows tree, File Provider owns the macOS tree.
mod binding;
mod conflict;
mod conflict_name;
mod deletion;
#[cfg(windows)]
mod drive;
#[cfg(target_os = "macos")]
#[path = "finder/mod.rs"]
mod drive;
mod error;
mod history;
mod job;
mod local;
mod oss;
mod progress;
mod reconcile;
mod remote;
mod scheduler;
mod snapshot;
// These protocol fixtures use their own TCP endpoints and temporary roots.
#[cfg(all(test, not(feature = "sandbox"), windows))]
mod tests;
#[cfg(all(test, not(feature = "sandbox"), target_os = "macos"))]
#[path = "tests/finder.rs"]
mod tests;
mod transfer;

pub use binding::{Binding, Origin};
#[cfg(all(windows, feature = "sandbox"))]
pub(crate) use drive::{check_sandbox_file, unregister, validate_sandbox_parent};
pub use error::SyncError;
pub use history::Choice;
pub use job::{SyncJob, SyncProgress, progress_channel};
pub use local::ExclusionReport;
pub use progress::{Status, SyncFile};
pub use remote::directories;
pub use scheduler::{AUTO_SYNC_POLL_INTERVAL, SyncSchedule};

#[cfg(all(windows, feature = "sandbox"))]
pub(crate) fn sandbox_placeholder(path: &Path) -> Result<bool> {
    drive::placeholder(path)
}

use crate::{
    cloud::{self, Storage},
    workspace::Workspace,
};
use error::*;
use futures_lite::StreamExt;
#[cfg(all(test, windows, not(feature = "sandbox")))]
use local::{hash, local_files};
use local::{modified, valid_component};
use opendal::{ErrorKind, Operator};
use remote::{Session, run};
use serde::{Deserialize, Serialize};
use snapshot::Version;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    time::Instant,
};
use transfer::Transfer;
use uuid::Uuid;
