//! Two-way folder sync and Windows on-demand drives.
mod binding;
#[cfg(windows)]
mod drive;
mod error;
mod job;
mod local;
mod model;
mod oss;
mod reconcile;
mod remote;
mod scheduler;
mod snapshot;
#[cfg(test)]
mod tests;
mod transfer;

pub use job::{SyncJob, SyncProgress, progress_channel};
pub use model::{Origin, Status, SyncFile, SyncSchedule};
pub use scheduler::AUTO_SYNC_POLL_INTERVAL;

use crate::{
    cloud::{self, Storage},
    workspace::Workspace,
};
use futures_lite::StreamExt;
#[cfg(test)]
use local::local_files;
use local::{hash, modified, valid_component};
use model::Version;
use opendal::{ErrorKind, Operator};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    time::Instant,
};
use transfer::Transfer;
use uuid::Uuid;

pub use binding::Binding;
pub use error::SyncError;
use error::*;
pub use reconcile::ConflictInfo;
pub use remote::directories;
use remote::{Session, run};
