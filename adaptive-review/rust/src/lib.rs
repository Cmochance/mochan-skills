pub mod bounded_io;
pub mod bundle;
pub mod bundle_diff;
pub mod chrome_driver;
pub mod chrome_jxa;
mod chrome_jxa_helpers;
pub mod chrome_jxa_script;
pub mod cli;
pub mod config;
pub mod diff;
mod diff_classify;
mod diff_rust_tests;
pub mod file_hook;
pub mod file_hook_kqueue;
mod file_hook_wait;
pub mod gemini_app_ax;
pub mod gemini_app_driver;
pub mod gemini_app_pool;
mod gemini_app_wait;
pub mod gemini_app_wakeup;
pub mod gemini_models;
mod gemini_profile;
pub mod mount_prompt;
pub mod orca_browser;
mod orca_driver;
pub mod orca_exec;
pub mod orca_poll;
pub mod orca_snapshot;
pub mod poll_tracker;
pub mod project_lease;
pub mod project_thread;
pub mod report;
pub mod router;
mod router_lenses;
pub mod safari_driver;
pub mod safari_jxa;
mod safari_jxa_ops;
pub mod safari_jxa_script;
mod safari_project_jxa_js;
mod safari_project_thread;
mod safari_submit;
mod safari_wait;
pub mod scanner;
mod scanner_lex;
mod scanner_select;
pub mod sync_skill;
pub mod web_driver_routing;
pub mod web_gemini;
mod web_notebook;
pub mod web_state;
pub mod web_state_handoff;

pub use crate::config::{
    ResolvedGeminiProfile, ReviewDelivery, TierModeConfig, WebConfigExtras,
    load_web_config_with_cli_overrides, load_web_config_with_extras, normalize_gemini_mode,
};
pub use crate::file_hook::WaitTimingPolicy;
pub use crate::gemini_app_ax::{
    PoolRowLookup, SidebarPoolScan, SidebarRowBadges, SidebarTaskState,
    scan_sidebar_pool_in_snapshot,
};
pub use crate::gemini_app_pool::GeminiAppPoolOptions;
pub use crate::gemini_app_wakeup::{
    DiagLifecycleSignal, DiagLogTailer, TriSourceWakeupWatcher, TriWakeOutcome,
};
pub use crate::gemini_models::is_canned_safety_refusal_text;
pub use crate::orca_snapshot::{find_exact_label_ref_with_roles, is_reusable_app_thread_url};
pub use crate::web_gemini::{
    WebReviewOverrides, run_web_review_with_overrides,
    run_web_review_with_overrides_and_pool_options,
};
