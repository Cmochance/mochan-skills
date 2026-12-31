//! Deterministic 13-lens signal router, 1x subagent tier selector, and R2 convergence decider.

use crate::diff::{DiffSummary, is_doc_path, is_test_path};
pub use crate::router_lenses::is_security_sensitive_path;
use crate::router_lenses::{
    detect_comment_accuracy, detect_concurrency, detect_cross_file_impact, detect_dependency,
    detect_language_pitfall, detect_removed_behavior, detect_security_boundary,
    detect_silent_failure, detect_simplification, detect_test_coverage, detect_type_design,
    detect_wrapper_proxy, has_high_risk_security_primitive,
};
use crate::scanner::{StaticScanResult, is_comment_only, mask_string_literals, strip_comments};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewTier {
    Empty,
    Exempt,
    Quick,
    Standard,
    Thorough,
}

impl ReviewTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Exempt => "exempt",
            Self::Quick => "quick",
            Self::Standard => "standard",
            Self::Thorough => "thorough",
        }
    }

    pub fn parse_override(s: &str) -> Option<Self> {
        match s {
            "quick" => Some(Self::Quick),
            "standard" => Some(Self::Standard),
            "thorough" => Some(Self::Thorough),
            _ => None,
        }
    }

    pub fn lens_cap(self) -> usize {
        match self {
            Self::Empty | Self::Exempt => 0,
            Self::Quick => 3,
            Self::Standard => 6,
            Self::Thorough => 8,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LensBucket {
    Security,
    Correctness,
}

impl LensBucket {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Security => "security",
            Self::Correctness => "correctness",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LensMatch {
    pub name: &'static str,
    pub priority: u8,
    pub bucket: LensBucket,
    pub reason: String,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentPlan {
    pub max_subagents: u8,
    pub max_concurrency: u8,
    pub verifier_mode: &'static str,
    pub blueprint: &'static str,
}

#[derive(Debug, Clone)]
pub struct RouteDecision {
    pub tier: ReviewTier,
    pub auto_tier: ReviewTier,
    pub tier_reasons: Vec<String>,
    pub selected_lenses: Vec<LensMatch>,
    pub dropped_lenses: Vec<LensMatch>,
    pub security_lenses: Vec<&'static str>,
    pub correctness_lenses: Vec<&'static str>,
    pub subagent_plan: SubagentPlan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum R2Action {
    MainAgentClose,
    RunR2Incremental,
    EscalateOrStop,
}

impl R2Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MainAgentClose => "MAIN_AGENT_CLOSE",
            Self::RunR2Incremental => "RUN_R2_INCREMENTAL",
            Self::EscalateOrStop => "ESCALATE_OR_STOP",
        }
    }
}

#[derive(Debug, Clone)]
pub struct R2Decision {
    pub round: u32,
    pub action: R2Action,
    pub max_subagents: u8,
    pub reasons: Vec<String>,
    pub matched_lenses: Vec<&'static str>,
}

/// Evaluate all 13 lenses against the diff, pick tier + lens caps + 1x subagent budget.
pub fn route_diff(
    summary: &DiffSummary,
    scan: &StaticScanResult,
    tier_override: Option<ReviewTier>,
) -> RouteDecision {
    let matches = detect_all_lenses(summary, scan);

    let (auto_tier, tier_reasons) = recommend_tier(summary, scan, &matches);
    let tier = match tier_override {
        Some(ov) if summary.total_files() > 0 || !summary.untracked_files.is_empty() => ov,
        Some(_) => ReviewTier::Empty,
        None => auto_tier,
    };

    let cap = tier.lens_cap();
    let mut selected_lenses = Vec::new();
    let mut dropped_lenses = Vec::new();

    if cap > 0 {
        for m in matches {
            if selected_lenses.len() < cap {
                selected_lenses.push(m);
            } else {
                dropped_lenses.push(m);
            }
        }
    }

    let security_lenses = selected_lenses
        .iter()
        .filter(|m| m.bucket == LensBucket::Security)
        .map(|m| m.name)
        .collect();
    let correctness_lenses = selected_lenses
        .iter()
        .filter(|m| m.bucket == LensBucket::Correctness)
        .map(|m| m.name)
        .collect();

    let subagent_plan = build_subagent_plan(tier);

    RouteDecision {
        tier,
        auto_tier,
        tier_reasons,
        selected_lenses,
        dropped_lenses,
        security_lenses,
        correctness_lenses,
        subagent_plan,
    }
}

/// Decide whether fix-round changes require R2 incremental re-review or can close directly.
pub fn evaluate_r2_gate(
    summary: &DiffSummary,
    scan: &StaticScanResult,
    round: u32,
    prev_had_high: bool,
) -> R2Decision {
    let matches = detect_all_lenses(summary, scan);
    let matched_lenses: Vec<&'static str> = matches.iter().map(|m| m.name).collect();

    if round >= 2 {
        let high_risk_remains = prev_had_high
            || scan.prod_high_count > 0
            || summary.truncated
            || has_lens(&matches, "security-boundary");
        if high_risk_remains {
            return R2Decision {
                round,
                action: R2Action::EscalateOrStop,
                max_subagents: 0,
                reasons: vec![
                    "Reached hard 2-round convergence limit (R1+R2) with unresolved BLOCKER/HIGH or high-risk signals; stop auto-loop and escalate as ESCALATE_NEEDS_HUMAN.".to_string(),
                ],
                matched_lenses,
            };
        }
        return R2Decision {
            round,
            action: R2Action::MainAgentClose,
            max_subagents: 0,
            reasons: vec![
                "Reached max 2-round limit with no remaining BLOCKER/HIGH or security triggers; main agent verifies final fix diff and closes.".to_string(),
            ],
            matched_lenses,
        };
    }

    let mut triggers = Vec::new();
    if summary.truncated {
        triggers.push("fix diff exceeded 32 MiB cap and was truncated (fail-closed)".to_string());
    }
    if prev_had_high {
        triggers.push("previous round had BLOCKER/HIGH finding".to_string());
    }
    if !summary.untracked_files.is_empty() {
        triggers.push(format!(
            "working tree has {} untracked file(s) not covered by git diff",
            summary.untracked_files.len()
        ));
    }

    let eff_total = summary.effective_total_added() + summary.effective_total_removed();
    if eff_total == 0 && summary.binary_files() == 0 && triggers.is_empty() {
        return R2Decision {
            round,
            action: R2Action::MainAgentClose,
            max_subagents: 0,
            reasons: vec!["No effective fix diff detected.".to_string()],
            matched_lenses,
        };
    }

    let prod_changed = summary.effective_prod_added() + summary.effective_prod_removed();
    if prod_changed > 80 {
        triggers.push(format!(
            "fix diff touches {prod_changed} effective prod code lines (>80)"
        ));
    }
    if has_lens(&matches, "security-boundary") {
        triggers.push("fix touches security-boundary signals".to_string());
    }
    if has_lens(&matches, "concurrency") {
        triggers.push("fix touches concurrency/signal/locking code".to_string());
    }
    if has_lens(&matches, "cross-file-impact") {
        triggers.push("fix alters public signature or contract file".to_string());
    }
    if scan.prod_high_count > 0 {
        triggers.push(format!(
            "fix introduced {} high-severity static flag(s) in prod code",
            scan.prod_high_count
        ));
    }

    if !triggers.is_empty() {
        R2Decision {
            round,
            action: R2Action::RunR2Incremental,
            max_subagents: 1,
            reasons: triggers,
            matched_lenses,
        }
    } else {
        R2Decision {
            round,
            action: R2Action::MainAgentClose,
            max_subagents: 0,
            reasons: vec![format!(
                "Localized low-risk fix ({prod_changed} effective prod code lines <=80, no security/concurrency/public-API/high-flag triggers); main agent verifies diff directly."
            )],
            matched_lenses,
        }
    }
}

fn build_subagent_plan(tier: ReviewTier) -> SubagentPlan {
    match tier {
        ReviewTier::Empty | ReviewTier::Exempt => SubagentPlan {
            max_subagents: 0,
            max_concurrency: 0,
            verifier_mode: "none",
            blueprint: "0 subagents (0-token deterministic gate only)",
        },
        ReviewTier::Quick => SubagentPlan {
            max_subagents: 1,
            max_concurrency: 1,
            verifier_mode: "none",
            blueprint: "main agent self-review or 1x built-in `research` finder (1x quota, no separate verifier)",
        },
        ReviewTier::Standard => SubagentPlan {
            max_subagents: 2,
            max_concurrency: 1,
            verifier_mode: "batch-adversarial",
            blueprint: "1x built-in `research` (multi-lens Finder) -> 1x independent built-in `research`/`self` (single batch Verifier); total 2 subagents at 1x quota",
        },
        ReviewTier::Thorough => SubagentPlan {
            max_subagents: 3,
            max_concurrency: 2,
            verifier_mode: "batch-adversarial-with-poc",
            blueprint: "parallel `security-reviewer`/`research` #1 (Security Red-Team) + `research` #2 (Correctness & Hygiene) -> 1x independent `self` (batch Verifier + PoC tests for CONFIRMED); cap 3 subagents, concurrency <= 2",
        },
    }
}

fn recommend_tier(
    summary: &DiffSummary,
    scan: &StaticScanResult,
    matches: &[LensMatch],
) -> (ReviewTier, Vec<String>) {
    if summary.total_files() == 0 && summary.untracked_files.is_empty() {
        return (ReviewTier::Empty, vec!["empty diff".to_string()]);
    }

    let eff_total = summary.effective_total_added() + summary.effective_total_removed();
    let prod_changed = summary.effective_prod_added() + summary.effective_prod_removed();
    let code_files = summary.code_files();
    let eff_files = summary.effective_files();
    let untracked_code_files = summary
        .untracked_files
        .iter()
        .filter(|p| !is_doc_path(p))
        .count();
    let untracked_prod_code_files = summary
        .untracked_files
        .iter()
        .filter(|p| !is_doc_path(p) && !is_test_path(p))
        .count();
    let touched_prod_files = summary.touched_prod_code_files();

    // Fail-closed when diff was truncated at 32 MiB cap.
    let mut thorough_reasons = Vec::new();
    if summary.truncated {
        thorough_reasons
            .push("diff exceeded 32 MiB cap and was truncated (fail-closed)".to_string());
    }

    let has_prod_sec_path = summary.files.iter().any(|f| {
        !f.is_test_file
            && !f.is_doc_file
            && !f.is_binary
            && !f.is_lock_or_generated
            && is_security_sensitive_path(&f.path.to_ascii_lowercase())
    }) || summary.untracked_files.iter().any(|p| {
        !is_doc_path(p) && !is_test_path(p) && is_security_sensitive_path(&p.to_ascii_lowercase())
    });
    if has_prod_sec_path {
        thorough_reasons.push("security-sensitive production path modified".to_string());
    }

    let has_prod_high_risk_prim = summary.files.iter().any(|f| {
        if f.is_test_file || f.is_doc_file || f.is_binary || f.is_lock_or_generated {
            return false;
        }
        f.added_lines.iter().any(|dl| {
            if dl.in_test_context {
                return false;
            }
            let trimmed = dl.text.trim();
            if is_comment_only(trimmed, f.lang) {
                return false;
            }
            let code = strip_comments(trimmed, f.lang);
            let masked = mask_string_literals(&code, f.lang);
            has_high_risk_security_primitive(&code, &masked, f.lang)
        })
    });
    if has_prod_high_risk_prim {
        thorough_reasons.push("high-risk execution/privilege primitive in prod code".to_string());
    }
    if scan.prod_unsafe_count > 0 {
        thorough_reasons.push(format!(
            "{} production `unsafe` addition(s)",
            scan.prod_unsafe_count
        ));
    }
    if scan.prod_destructive_fs_count > 0 {
        thorough_reasons.push(format!(
            "{} destructive-fs / `--force` addition(s) in prod code",
            scan.prod_destructive_fs_count
        ));
    }
    if scan.prod_secret_count > 0 {
        thorough_reasons.push(format!(
            "{} potential hardcoded secret(s) in prod code",
            scan.prod_secret_count
        ));
    }
    if scan.linter_config_tamper_count > 0 {
        thorough_reasons.push(format!(
            "{} existing linter/formatter config file(s) modified",
            scan.linter_config_tamper_count
        ));
    }
    if prod_changed >= 800 {
        thorough_reasons.push(format!(
            "large effective prod code diff ({prod_changed} lines >= 800)"
        ));
    }
    if touched_prod_files + untracked_prod_code_files >= 10 {
        thorough_reasons.push(format!(
            "wide prod code blast radius ({} prod file(s) >= 10)",
            touched_prod_files + untracked_prod_code_files
        ));
    }
    if !thorough_reasons.is_empty() {
        return (ReviewTier::Thorough, thorough_reasons);
    }

    // Lockfile/generated-only (and no untracked files).
    if eff_total == 0
        && summary.binary_files() == 0
        && summary.lock_or_generated_files() > 0
        && summary.untracked_files.is_empty()
    {
        return (
            ReviewTier::Quick,
            vec!["lockfile/generated-only change (dependency check)".to_string()],
        );
    }

    // Binary-only change (and no untracked files).
    if eff_total == 0 && summary.binary_files() > 0 && summary.untracked_files.is_empty() {
        return (
            ReviewTier::Quick,
            vec![format!(
                "binary-only change ({} binary file(s))",
                summary.binary_files()
            )],
        );
    }

    // Untracked files present with no tracked diff -> never Exempt!
    if summary.total_files() == 0 && !summary.untracked_files.is_empty() {
        if untracked_code_files == 0 && summary.untracked_files.len() <= 2 {
            return (
                ReviewTier::Quick,
                vec![format!(
                    "{} untracked doc file(s) pending staging",
                    summary.untracked_files.len()
                )],
            );
        }
        return (
            ReviewTier::Standard,
            vec![format!(
                "{} untracked file(s) ({} code) not yet staged for full diff inspection",
                summary.untracked_files.len(),
                untracked_code_files
            )],
        );
    }

    // Exempt fast-path: single file, <= 10 effective lines, ONLY doc/comment edits, zero risk signals, zero untracked files.
    let has_contract_or_risk = has_lens(matches, "security-boundary")
        || has_lens(matches, "cross-file-impact")
        || has_lens(matches, "concurrency")
        || has_lens(matches, "dependency")
        || has_lens(matches, "silent-failure")
        || has_lens(matches, "removed-behavior")
        || scan.prod_high_count > 0
        || scan.prod_medium_count > 0;
    if summary.untracked_files.is_empty()
        && eff_files <= 1
        && eff_total <= 10
        && summary.binary_files() == 0
        && !has_contract_or_risk
        && is_doc_or_comment_only_diff(summary)
    {
        return (
            ReviewTier::Exempt,
            vec![format!(
                "single-file non-core doc/comment tweak ({eff_total} effective lines <= 10, no risk signals)"
            )],
        );
    }

    // Quick tier: doc-only OR small localized code diff without high/medium risk signals.
    if code_files == 0 && untracked_code_files == 0 && !has_contract_or_risk {
        return (
            ReviewTier::Quick,
            vec![format!(
                "docs/markdown-only change ({eff_files} file(s), {eff_total} lines)"
            )],
        );
    }
    if summary.untracked_files.is_empty()
        && prod_changed <= 40
        && code_files <= 2
        && !has_lens(matches, "security-boundary")
        && !has_lens(matches, "concurrency")
        && !has_lens(matches, "cross-file-impact")
        && scan.prod_high_count == 0
        && scan.prod_medium_count == 0
    {
        return (
            ReviewTier::Quick,
            vec![format!(
                "small localized code change ({prod_changed} prod lines <= 40 across {code_files} file(s))"
            )],
        );
    }

    let mut std_reasons = vec![format!(
        "standard code change ({code_files} code file(s), +{}/-{} effective code lines)",
        summary.effective_code_added(),
        summary.effective_code_removed()
    )];
    if scan.prod_high_count > 0 {
        std_reasons.push(format!(
            "{} high-severity static flag(s) in prod code",
            scan.prod_high_count
        ));
    }
    if scan.prod_medium_count > 0 {
        std_reasons.push(format!(
            "{} medium-severity static flag(s) in prod code",
            scan.prod_medium_count
        ));
    }
    if !summary.untracked_files.is_empty() {
        std_reasons.push(format!(
            "{} untracked file(s) in working tree",
            summary.untracked_files.len()
        ));
    }
    (ReviewTier::Standard, std_reasons)
}

fn is_doc_or_comment_only_diff(summary: &DiffSummary) -> bool {
    for f in &summary.files {
        if f.is_binary || f.is_lock_or_generated || f.is_doc_file {
            continue;
        }
        for l in f.added_lines.iter().chain(f.removed_lines.iter()) {
            let trimmed = l.text.trim();
            if !trimmed.is_empty() && !is_comment_only(trimmed, f.lang) {
                return false;
            }
        }
    }
    true
}

fn has_lens(matches: &[LensMatch], name: &str) -> bool {
    matches.iter().any(|m| m.name == name)
}

fn detect_all_lenses(summary: &DiffSummary, scan: &StaticScanResult) -> Vec<LensMatch> {
    let mut out = Vec::new();
    if summary.total_files() == 0 && summary.untracked_files.is_empty() {
        return out;
    }

    // Priority 1: security-boundary
    if let Some(m) = detect_security_boundary(summary, scan) {
        out.push(m);
    }

    // Priority 2: silent-failure
    if let Some(m) = detect_silent_failure(summary) {
        out.push(m);
    }

    // Priority 3: correctness-linescan (always included for any non-empty diff or untracked set)
    let mut core_files: Vec<String> = summary
        .files
        .iter()
        .filter(|f| !f.is_binary && !f.is_lock_or_generated)
        .take(8)
        .map(|f| f.path.clone())
        .collect();
    if core_files.is_empty() {
        core_files = summary.untracked_files.iter().take(8).cloned().collect();
    }
    out.push(LensMatch {
        name: "correctness-linescan",
        priority: 3,
        bucket: LensBucket::Correctness,
        reason: "always-on core line-by-line correctness & invariant audit".to_string(),
        files: core_files,
    });

    // Priority 4: cross-file-impact
    if let Some(m) = detect_cross_file_impact(summary) {
        out.push(m);
    }

    // Priority 5: removed-behavior
    if let Some(m) = detect_removed_behavior(summary) {
        out.push(m);
    }

    // Priority 6: concurrency
    if let Some(m) = detect_concurrency(summary) {
        out.push(m);
    }

    // Priority 7: language-pitfall
    if let Some(m) = detect_language_pitfall(summary, scan) {
        out.push(m);
    }

    // Priority 8: type-design
    if let Some(m) = detect_type_design(summary) {
        out.push(m);
    }

    // Priority 9: test-coverage
    if let Some(m) = detect_test_coverage(summary) {
        out.push(m);
    }

    // Priority 10: wrapper-proxy
    if let Some(m) = detect_wrapper_proxy(summary) {
        out.push(m);
    }

    // Priority 11: dependency
    if let Some(m) = detect_dependency(summary) {
        out.push(m);
    }

    // Priority 12: comment-accuracy
    if let Some(m) = detect_comment_accuracy(summary) {
        out.push(m);
    }

    // Priority 13: simplification
    if let Some(m) = detect_simplification(summary) {
        out.push(m);
    }

    out.sort_by_key(|m| m.priority);
    out
}
