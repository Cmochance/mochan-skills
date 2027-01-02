//! Zero-resident native Rust watchdog and lock-free bot relay for Orca specialized Bot sessions.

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
pub mod relay_cli;
pub mod relay_history;
pub mod relay_model;
pub mod relay_ops;
pub mod relay_store;
pub mod relay_transport;
pub mod state_store;
