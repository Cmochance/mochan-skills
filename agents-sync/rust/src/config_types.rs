//! Data contracts for `agents-sync-probe` requests, responses, and configuration files.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const DEFAULT_QUIET_PERIOD_SECS: u64 = 60;
pub const MAX_QUIET_PERIOD_SECS: u64 = 600;

pub const DEFAULT_GLOBAL_TARGETS: [&str; 5] = [
    "~/.agents/AGENTS.md",
    "~/.gemini/config/AGENTS.md",
    "~/.codex/AGENTS.md",
    "~/.claude/CLAUDE.md",
    "~/.config/opencode/AGENTS.md",
];

fn default_true() -> bool {
    true
}

fn default_max_dispatches() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeRequest {
    pub state_dir: String,
    #[serde(default)]
    pub config_path: String,
    #[serde(default)]
    pub explicit_config_path: bool,
    pub home_dir: String,
    #[serde(default)]
    pub orca_bin: String,
    #[serde(default)]
    pub curator_recipient: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_max_dispatches")]
    pub max_dispatches_per_run: u32,
    #[serde(default)]
    pub exclude_unit_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub manual_covered_fingerprints: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnitOutcome {
    pub unit_id: String,
    pub kind: String,
    pub action: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default)]
    pub migrated_from_legacy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeResponse {
    pub ok: bool,
    #[serde(default)]
    pub retryable: bool,
    #[serde(default)]
    pub has_more_pending: bool,
    #[serde(default)]
    pub dispatched_count: usize,
    #[serde(default)]
    pub failed_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(default)]
    pub attempted_unit_ids: Vec<String>,
    #[serde(default)]
    pub units: Vec<UnitOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_breach_fingerprint: Option<String>,
}

impl ProbeResponse {
    pub fn error(code: &str, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            ok: false,
            retryable,
            has_more_pending: false,
            dispatched_count: 0,
            failed_count: 1,
            error_code: Some(code.to_string()),
            last_error: Some(message.into()),
            retry_after_ms: None,
            attempted_unit_ids: Vec::new(),
            units: Vec::new(),
            delivered_breach_fingerprint: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobalGroupConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub project: String,
    #[serde(default)]
    pub targets: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoConfig {
    pub id: String,
    #[serde(default)]
    pub repo_label: String,
    #[serde(default)]
    pub project: String,
    pub repo_path: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub subject: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalSyncConfig {
    #[serde(default)]
    pub curator_recipient: Option<String>,
    #[serde(default)]
    pub quiet_period_secs: Option<u64>,
    #[serde(default)]
    pub global_group: Option<GlobalGroupConfig>,
    #[serde(default)]
    pub repos: Vec<RepoConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveGlobalTarget {
    pub id: String,
    pub unit_id: String,
    pub host_label: String,
    pub path: PathBuf,
    pub subject: String,
    pub project: String,
}

#[derive(Debug, Clone)]
pub struct EffectiveRepo {
    pub id: String,
    pub unit_id: String,
    pub repo_label: String,
    pub project: String,
    pub repo_path: PathBuf,
    pub enabled: bool,
    pub subject: String,
}

#[derive(Debug, Clone)]
pub struct EffectiveConfig {
    pub curator_recipient: String,
    pub quiet_period_secs: u64,
    pub global_enabled: bool,
    pub global_targets: Vec<EffectiveGlobalTarget>,
    pub repos: Vec<EffectiveRepo>,
}

impl EffectiveConfig {
    pub fn active_unit_ids(&self) -> Vec<String> {
        self.active_unit_ids_with_legacy_global(false)
    }

    pub fn active_unit_ids_with_legacy_global(&self, legacy_global_active: bool) -> Vec<String> {
        let mut ids = Vec::new();
        if legacy_global_active {
            ids.push("global".to_string());
        } else if self.global_enabled {
            for t in &self.global_targets {
                ids.push(t.unit_id.clone());
            }
        }
        for r in &self.repos {
            if r.enabled {
                ids.push(r.unit_id.clone());
            }
        }
        ids
    }
}
