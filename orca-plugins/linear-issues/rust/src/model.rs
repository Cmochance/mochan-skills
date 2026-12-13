use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub const DEFAULT_STATE_COLOR: &str = "#8a8f98";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeErrorCode {
    InvalidInput,
    DeadlineExceeded,
    CliUnavailable,
    SubprocessFailed,
    UnsafeHeaderOrPayload,
    RedirectRefused,
    HttpUnauthorized,
    HttpForbidden,
    HttpRateLimited,
    HttpStatusFailure,
    MalformedResponse,
    GraphqlError,
    CacheIoError,
    InvalidApiKey,
    NotFound,
    IdentityMismatch,
    WriteUnconfirmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataSourceMode {
    GraphqlSecret,
    GraphqlLinearIdx,
    OrcaCli,
    CacheOffline,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackReason {
    NoApiKey,
    InvalidApiKeyFormat,
    GraphqlUnauthorized,
    GraphqlForbidden,
    GraphqlRateLimited,
    GraphqlIncompleteOrError,
    BothSourcesFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MappingStatus {
    NoOrcaWorkspace,
    Unmapped,
    BindingInvalid,
    CatalogTruncated,
    Mapped,
    SourceUnavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingSource {
    Settings,
    Auto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamStatesLoadStatusV1 {
    Loaded,
    Missing,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowStateOptionV1 {
    pub id: String,
    pub name: String,
    pub state_type: String,
    pub color: String,
    #[serde(default)]
    pub position: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectWorkspaceOptionV1 {
    pub workspace_id: String,
    pub name: String,
    pub branch: Option<String>,
    pub path: String,
    pub is_main: bool,
    pub is_current: bool,
    pub status_state: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MutationContextV1 {
    pub data_source: DataSourceMode,
    pub auth_state_token: String,
    pub organization_id: Option<String>,
    pub workspace_id: Option<String>,
    pub project_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyActiveSource {
    PluginSecret,
    LinearIdx,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyStatusV1 {
    pub active_source: KeyActiveSource,
    pub has_plugin_secret: bool,
    pub has_linear_idx_key: bool,
    pub linear_idx_source_hint: Option<String>,
}

impl Default for KeyStatusV1 {
    fn default() -> Self {
        Self {
            active_source: KeyActiveSource::None,
            has_plugin_secret: false,
            has_linear_idx_key: false,
            linear_idx_source_hint: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrcaFocusedContextV1 {
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub branch: String,
    #[serde(default)]
    pub display_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrcaProjectEntryV1 {
    pub id: String,
    pub name: String,
    pub kind: String,
    #[serde(default)]
    pub host_id: Option<String>,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub hidden: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrcaWorkspaceEntryV1 {
    pub id: String,
    pub kind: String,
    pub name: String,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub host_id: Option<String>,
    #[serde(default)]
    pub status_state: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InMemoryCliCacheV1 {
    pub orca_project_key: String,
    pub fetched_at_ms: i64,
    pub matched_project: LinearProjectSummaryV1,
    #[serde(default)]
    pub projects_truncated: bool,
    #[serde(default)]
    pub issues_truncated: bool,
    #[serde(default)]
    pub issues: Vec<RawLinearIssueV1>,
    #[serde(default)]
    pub milestones: Vec<MilestoneOptionV1>,
    #[serde(default)]
    pub team_states: BTreeMap<String, Vec<WorkflowStateOptionV1>>,
    #[serde(default)]
    pub team_states_status: BTreeMap<String, TeamStatesLoadStatusV1>,
    pub binding_source: BindingSource,
}

fn default_true() -> bool {
    true
}

fn default_ttl_secs() -> u64 {
    90
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryInputV1 {
    #[serde(default)]
    pub context: Option<OrcaFocusedContextV1>,
    #[serde(default)]
    pub projects: Vec<OrcaProjectEntryV1>,
    #[serde(default)]
    pub projects_truncated: bool,
    #[serde(default)]
    pub workspaces: Vec<OrcaWorkspaceEntryV1>,
    #[serde(default)]
    pub workspaces_truncated: bool,
    #[serde(default)]
    pub settings_mappings_json: Option<String>,
    #[serde(default)]
    pub secret_api_key: Option<String>,
    #[serde(default = "default_true")]
    pub use_linear_idx_key: bool,
    #[serde(default)]
    pub orca_bin: Option<String>,
    #[serde(default = "default_ttl_secs")]
    pub ttl_secs: u64,
    #[serde(default)]
    pub in_memory_raw_issues: Option<InMemoryCliCacheV1>,
}

impl Default for QueryInputV1 {
    fn default() -> Self {
        Self {
            context: None,
            projects: Vec::new(),
            projects_truncated: false,
            workspaces: Vec::new(),
            workspaces_truncated: false,
            settings_mappings_json: None,
            secret_api_key: None,
            use_linear_idx_key: true,
            orca_bin: None,
            ttl_secs: default_ttl_secs(),
            in_memory_raw_issues: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedOrcaProjectV1 {
    pub orca_project_key: String,
    pub project_id: Option<String>,
    pub name: String,
    pub kind: String,
    pub host_id: Option<String>,
    pub path: String,
    pub active_workspace_id: Option<String>,
    pub active_branch: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinearProjectSummaryV1 {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub workspace_name: Option<String>,
    #[serde(default)]
    pub progress_pct: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MilestoneOptionV1 {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub sort_order: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueStateV1 {
    pub id: String,
    pub name: String,
    pub state_type: String,
    pub color: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueAssigneeV1 {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueLabelV1 {
    pub id: String,
    pub name: String,
    pub color: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueRefV1 {
    pub id: String,
    pub identifier: String,
    pub title: String,
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChildIssueItemV1 {
    pub id: String,
    pub identifier: String,
    pub title: String,
    pub state_type: String,
    pub state_name: String,
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChildrenSummaryV1 {
    pub total_fetched: usize,
    pub completed_fetched: usize,
    pub children_truncated: bool,
    #[serde(default)]
    pub items: Vec<ChildIssueItemV1>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MatchedWorkspaceV1 {
    pub workspace_id: String,
    pub name: String,
    pub branch: Option<String>,
    pub path: String,
    pub status_state: Option<String>,
    pub is_current: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawLinearIssueV1 {
    pub id: String,
    pub identifier: String,
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub branch_name: Option<String>,
    #[serde(default)]
    pub priority: u8,
    #[serde(default)]
    pub priority_label: String,
    #[serde(default)]
    pub estimate: Option<f64>,
    #[serde(default)]
    pub due_date: Option<String>,
    #[serde(default)]
    pub updated_at: String,
    pub state: IssueStateV1,
    #[serde(default)]
    pub team_id: Option<String>,
    #[serde(default)]
    pub team_key: String,
    #[serde(default)]
    pub assignee: Option<IssueAssigneeV1>,
    #[serde(default)]
    pub labels: Vec<IssueLabelV1>,
    #[serde(default)]
    pub milestone: Option<MilestoneOptionV1>,
    #[serde(default)]
    pub parent: Option<IssueRefV1>,
    #[serde(default)]
    pub children_summary: Option<ChildrenSummaryV1>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NormalizedIssueV1 {
    pub id: String,
    pub identifier: String,
    pub title: String,
    pub description: Option<String>,
    pub url: Option<String>,
    pub branch_name: Option<String>,
    pub suggested_branch_name: String,
    pub priority: u8,
    pub priority_label: String,
    pub estimate: Option<f64>,
    pub due_date: Option<String>,
    pub updated_at: String,
    pub state: IssueStateV1,
    #[serde(default)]
    pub team_id: Option<String>,
    pub team_key: String,
    pub assignee: Option<IssueAssigneeV1>,
    pub labels: Vec<IssueLabelV1>,
    pub milestone: Option<MilestoneOptionV1>,
    pub parent: Option<IssueRefV1>,
    pub children_summary: Option<ChildrenSummaryV1>,
    pub is_current_workspace: bool,
    pub matched_workspaces: Vec<MatchedWorkspaceV1>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenCountsV1 {
    pub total_open: usize,
    pub started: usize,
    pub unstarted: usize,
    pub backlog: usize,
    pub triage: usize,
    pub is_lower_bound: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueGroupV1 {
    pub state_type: String,
    pub label: String,
    pub count: usize,
    pub is_lower_bound: bool,
    pub issues: Vec<NormalizedIssueV1>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusBarPayloadV1 {
    pub text: String,
    pub tone: String,
    pub tooltip: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectIssuesSnapshotV1 {
    pub schema_version: u32,
    pub generated_at_ms: i64,
    pub stale: bool,
    pub data_source: DataSourceMode,
    pub fallback_reason: Option<FallbackReason>,
    pub key_status: KeyStatusV1,
    pub active_orca_project: Option<ResolvedOrcaProjectV1>,
    pub workspace_inference_complete: bool,
    pub mapping_status: MappingStatus,
    pub binding_source: Option<BindingSource>,
    pub matched_linear_project: Option<LinearProjectSummaryV1>,
    pub projects_truncated: bool,
    pub issues_truncated: bool,
    pub viewer_id: Option<String>,
    pub viewer_display_name: Option<String>,
    pub milestones: Vec<MilestoneOptionV1>,
    #[serde(default)]
    pub project_workspaces: Vec<ProjectWorkspaceOptionV1>,
    #[serde(default)]
    pub team_states: BTreeMap<String, Vec<WorkflowStateOptionV1>>,
    #[serde(default)]
    pub team_states_status: BTreeMap<String, TeamStatesLoadStatusV1>,
    #[serde(default)]
    pub can_mutate_states: bool,
    #[serde(default)]
    pub mutation_context: Option<MutationContextV1>,
    pub counts: OpenCountsV1,
    pub current_workspace_issue_id: Option<String>,
    pub groups: Vec<IssueGroupV1>,
    pub status_bar: StatusBarPayloadV1,
    pub cli_memory_payload: Option<InMemoryCliCacheV1>,
    pub diagnostic_code: Option<ProbeErrorCode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueDetailInputV1 {
    pub issue_id: String,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub secret_api_key: Option<String>,
    #[serde(default = "default_true")]
    pub use_linear_idx_key: bool,
    #[serde(default)]
    pub orca_bin: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueDetailOutputV1 {
    pub ok: bool,
    pub data_source: DataSourceMode,
    pub issue: Option<RawLinearIssueV1>,
    pub diagnostic_code: Option<ProbeErrorCode>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyStatusInputV1 {
    #[serde(default)]
    pub has_plugin_secret: bool,
    #[serde(default = "default_true")]
    pub use_linear_idx_key: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestKeyInputV1 {
    pub api_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestKeyOutputV1 {
    pub ok: bool,
    pub valid_format: bool,
    pub viewer_display_name: Option<String>,
    pub organization_name: Option<String>,
    pub diagnostic_code: Option<ProbeErrorCode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorOutputV1 {
    pub ok: bool,
    pub version: String,
    pub curl_available: bool,
    pub orca_cli_path: String,
    pub orca_cli_available: bool,
    pub key_status: KeyStatusV1,
    pub cache_path: String,
    pub cache_parent_safe: bool,
}

pub fn home_dir() -> PathBuf {
    env_nonempty_path("HOME")
        .or_else(|| env_nonempty_path("USERPROFILE"))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn env_nonempty_path(name: &str) -> Option<PathBuf> {
    let val = std::env::var_os(name)?;
    if val.is_empty() {
        None
    } else {
        Some(PathBuf::from(val))
    }
}

pub fn sanitize_hex_color(raw: Option<&str>) -> String {
    let Some(s) = raw.map(str::trim) else {
        return DEFAULT_STATE_COLOR.to_string();
    };
    let bytes = s.as_bytes();
    if bytes.len() == 7 && bytes[0] == b'#' && bytes[1..].iter().all(u8::is_ascii_hexdigit) {
        s.to_ascii_lowercase()
    } else {
        DEFAULT_STATE_COLOR.to_string()
    }
}

pub fn sanitize_linear_url(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() || s.len() > 2048 {
        return None;
    }
    if s.bytes().any(|b| {
        b <= 0x1F
            || b == 0x7F
            || b.is_ascii_whitespace()
            || matches!(b, b'"' | b'\'' | b'<' | b'>' | b'\\')
    }) {
        return None;
    }
    let rest = s.strip_prefix("https://linear.app")?;
    if !rest.is_empty() && !rest.starts_with('/') {
        return None;
    }
    if rest.contains('@') {
        return None;
    }
    Some(s.to_string())
}

pub fn truncate_utf8(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if s.is_ascii() {
        if s.len() <= max_chars {
            return s.to_string();
        }
        return format!("{}...", &s[..max_chars.saturating_sub(3)]);
    }
    let mut indices = s.char_indices();
    if let Some((byte_idx, _)) = indices.nth(max_chars) {
        let cut_chars = max_chars.saturating_sub(1);
        let cut_byte = s
            .char_indices()
            .nth(cut_chars)
            .map_or(byte_idx, |(idx, _)| idx);
        format!("{}…", &s[..cut_byte])
    } else {
        s.to_string()
    }
}

pub fn suggest_branch_name(identifier: &str, title: &str, branch_name: Option<&str>) -> String {
    if let Some(existing) = branch_name.map(str::trim)
        && !existing.is_empty()
        && existing.len() <= 128
        && !existing
            .bytes()
            .any(|b| b <= 0x1F || b == 0x7F || b.is_ascii_whitespace())
    {
        return existing.to_string();
    }
    let id_slug: String = identifier
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect::<String>()
        .to_ascii_lowercase();
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
        if slug.len() >= 36 {
            break;
        }
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        format!(
            "feat/{}",
            if id_slug.is_empty() {
                "issue"
            } else {
                &id_slug
            }
        )
    } else {
        format!(
            "feat/{}-{}",
            if id_slug.is_empty() {
                "issue"
            } else {
                &id_slug
            },
            trimmed
        )
    }
}
