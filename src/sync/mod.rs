//! Windows on-demand drives.
mod binding;
mod conflict;
mod deletion;
#[cfg(windows)]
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
#[cfg(test)]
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
#[cfg(test)]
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
