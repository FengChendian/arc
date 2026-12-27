//! Native library loaded by ArcFileProvider.appex. No desktop/UI initialization.
#![cfg(target_os = "macos")]
#![allow(dead_code, unused_imports)]
mod apple;
mod cloud;
#[cfg(feature = "demo")]
mod demo;
#[path = "demo/task.rs"]
mod demo_task;
mod sync;
mod workspace;
