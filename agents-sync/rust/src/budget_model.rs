//! Cross-platform pure in-memory rule byte-budget model and frontmatter trigger classifier.

#[path = "budget_eval.rs"]
mod eval;
#[path = "budget_render.rs"]
mod render;

pub use eval::evaluate_budget;
pub use render::{
    render_budget_alert_handoff_markdown, render_budget_human_summary,
    render_handoff_budget_section, sanitize_and_cap_inline, sanitize_markdown_inline,
};

use serde::{Deserialize, Serialize};

pub const SINGLE_FILE_WARN_BYTES: usize = 20_000;
pub const SINGLE_FILE_HARD_MAX_EXCLUSIVE_BYTES: usize = 24_000;
pub const CODEX_MERGED_HARD_MAX_EXCLUSIVE_BYTES: usize = 32_768;
pub const AGY_RESIDENT_HARD_MAX_INCLUSIVE_BYTES: usize = 48_000;
pub const MAX_OVERSIZE_HEAD_PEEK_BYTES: usize = 8_192;
pub const MAX_HEADER_PROJECT_BYTES: usize = 512;
pub const MAX_HEADER_SOURCE_BYTES: usize = 1_024;
pub const MAX_HEADER_PATH_BYTES: usize = 2_048;
pub const MAX_HANDOFF_BUDGET_SECTION_BYTES: usize = 8_192;
pub const MAX_BUDGET_ALERT_BODY_BYTES: usize = 24_000;
pub const ZERO_FP_SHA: &str = "0000000000000000000000000000000000000000000000000000000000000000";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetLevel {
    Ok,
    Warn,
    OverLimit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleFileCategory {
    GlobalTarget,
    RepoAgents,
    AgyPluginRule,
    OrcaBotRule,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrontmatterTriggerCheck {
    AlwaysOn,
    NotAlwaysOn,
    Indeterminate(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SampledRuleFile {
    pub category: RuleFileCategory,
    pub id: String,
    pub label: String,
    pub path: String,
    pub bytes: usize,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SampledRepoRule {
    pub repo_id: String,
    pub repo_label: String,
    pub path: String,
    pub bytes: usize,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BudgetDiagnostic {
    pub path: String,
    pub code: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetInputs {
    pub single_files: Vec<SampledRuleFile>,
    pub codex_global_path: String,
    pub codex_global_bytes: usize,
    pub codex_global_sha256: Option<String>,
    pub gemini_global_path: String,
    pub gemini_global_bytes: usize,
    pub gemini_global_sha256: Option<String>,
    pub agy_plugin_rules: Vec<SampledRuleFile>,
    pub active_repos: Vec<SampledRepoRule>,
    pub diagnostics: Vec<BudgetDiagnostic>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SingleFileBudgetRow {
    pub category: RuleFileCategory,
    pub label: String,
    pub path: String,
    pub bytes: usize,
    pub sha256: String,
    pub warn_at_bytes: usize,
    pub max_exclusive_bytes: usize,
    pub headroom_bytes: isize,
    pub level: BudgetLevel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexMergedBudgetRow {
    pub repo_id: String,
    pub repo_label: String,
    pub codex_global_path: String,
    pub codex_global_bytes: usize,
    pub repo_agents_path: String,
    pub repo_agents_bytes: usize,
    pub total_bytes: usize,
    pub max_exclusive_bytes: usize,
    pub headroom_bytes: isize,
    pub level: BudgetLevel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgyResidentBudgetRow {
    pub scope_id: String,
    pub scope_label: String,
    pub gemini_global_bytes: usize,
    pub enabled_plugin_rules_bytes: usize,
    pub enabled_plugin_rule_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_agents_path: Option<String>,
    pub repo_agents_bytes: usize,
    pub total_bytes: usize,
    pub max_inclusive_bytes: usize,
    pub headroom_bytes: isize,
    pub level: BudgetLevel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BudgetBreachItem {
    pub breach_id: String,
    pub rule: String,
    pub label: String,
    pub path: String,
    pub actual_bytes: usize,
    pub max_allowed_bytes: usize,
    pub excess_bytes: usize,
    pub evidence_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BudgetReport {
    pub ok: bool,
    pub complete: bool,
    pub over_limit_count: usize,
    pub warn_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub breach_fingerprint: Option<String>,
    pub single_files: Vec<SingleFileBudgetRow>,
    pub codex_merged: Vec<CodexMergedBudgetRow>,
    pub agy_resident: Vec<AgyResidentBudgetRow>,
    pub breaches: Vec<BudgetBreachItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<BudgetDiagnostic>,
}

fn strip_matching_quotes(raw: &str) -> &str {
    let s = raw.trim();
    let paired =
        (s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\''));
    if s.len() >= 2 && paired {
        s[1..s.len() - 1].trim()
    } else {
        s
    }
}

/// Classifies whether a rule file is resident (`always_on`), on-demand (`NotAlwaysOn`),
/// or indeterminate (invalid UTF-8 or unclosed frontmatter within a truncated 8 KiB head).
pub fn classify_rule_frontmatter(
    file_name: &str,
    head_bytes: &[u8],
    is_truncated_head: bool,
) -> FrontmatterTriggerCheck {
    if file_name == "AGENTS.md" || file_name == "GEMINI.md" {
        return FrontmatterTriggerCheck::AlwaysOn;
    }
    let text = match std::str::from_utf8(head_bytes) {
        Ok(s) => s,
        Err(e) if is_truncated_head && e.error_len().is_none() => {
            match std::str::from_utf8(&head_bytes[..e.valid_up_to()]) {
                Ok(s) => s,
                Err(_) => return FrontmatterTriggerCheck::Indeterminate("invalid_utf8"),
            }
        }
        Err(_) => return FrontmatterTriggerCheck::Indeterminate("invalid_utf8"),
    };
    let Some(rest) = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
    else {
        return FrontmatterTriggerCheck::AlwaysOn;
    };
    let (mut closed, mut trigger_val, mut pos) = (false, None, 0usize);
    while pos < rest.len() {
        let (line, has_nl, next_pos) = match rest[pos..].find('\n') {
            Some(idx) => (&rest[pos..pos + idx], true, pos + idx + 1),
            None => (&rest[pos..], false, rest.len()),
        };
        pos = next_pos;
        if is_truncated_head && !has_nl {
            break;
        }
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line == "---" {
            closed = true;
            break;
        }
        if let Some(after) = line.strip_prefix("trigger:") {
            trigger_val = Some(after.trim());
        }
    }
    if !closed {
        return if is_truncated_head {
            FrontmatterTriggerCheck::Indeterminate("oversize_frontmatter_unclosed")
        } else {
            FrontmatterTriggerCheck::AlwaysOn
        };
    }
    match trigger_val.map(strip_matching_quotes) {
        None | Some("") | Some("always_on") => FrontmatterTriggerCheck::AlwaysOn,
        Some(_) => FrontmatterTriggerCheck::NotAlwaysOn,
    }
}

pub fn is_rule_frontmatter_always_on(file_name: &str, text: &str) -> bool {
    classify_rule_frontmatter(file_name, text.as_bytes(), false)
        == FrontmatterTriggerCheck::AlwaysOn
}

#[cfg(test)]
#[path = "budget_model_tests.rs"]
mod tests;
