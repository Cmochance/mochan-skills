//! Zero-resident native Rust watchdog for Orca specialized Bot sessions.

pub mod config;
pub mod detector;
pub mod engine;
pub mod fs_guard;
pub mod hash;
pub mod heartbeat_fs;
pub mod launchd;
pub mod model;
pub mod orca_cli;
pub mod proc_inspect;
pub mod state_store;
