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
#[cfg(all(test, windows))]
mod tests;
#[cfg(all(test, target_os = "macos"))]
#[path = "tests/finder.rs"]
mod tests;
mod transfer;

pub use binding::{Binding, Origin};
pub use error::SyncError;
pub use history::Choice;
pub use job::{SyncJob, SyncProgress, progress_channel};
pub use progress::{Status, SyncFile};
pub use remote::directories;
pub use scheduler::{AUTO_SYNC_POLL_INTERVAL, SyncSchedule};

use crate::{
    cloud::{self, Storage},
    workspace::Workspace,
};
use error::*;
use futures_lite::StreamExt;
#[cfg(all(test, windows))]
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
