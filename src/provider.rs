//! Native library loaded by ArcFileProvider.appex. No desktop/UI initialization.
#![cfg(all(target_os = "macos", not(feature = "sandbox")))]
#![allow(dead_code, unused_imports)]
mod apple;
mod cloud;
#[cfg(feature = "demo")]
mod demo;
#[path = "demo/task.rs"]
mod demo_task;
mod sync;
mod workspace;
