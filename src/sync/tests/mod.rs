use super::*;
use crate::workspace::{Kind, Workspace};
use std::{
    io::Write,
    sync::mpsc,
    time::{Duration, SystemTime},
};
use support::*;
mod binding;
mod commit;
mod conflict;
#[cfg(windows)]
mod drive;
#[cfg(windows)]
use drive::Root;
mod exclusions;
mod listing;
mod oss_upload;
mod protocol;
mod scheduler;
mod snapshot;
mod support;
mod transfer;
use protocol::{join, seeded, serve};
