//! Deterministic 13-lens signal router, 1x subagent tier selector, and R2 convergence decider.

use std::collections::BTreeSet;

use crate::diff::{DiffSummary, FileDiff, Lang, is_doc_path, is_manifest_path, is_test_path};
use crate::scanner::{
    StaticScanResult, contains_standalone_call, contains_word, is_comment_only,
    mask_string_literals, strip_comments,
};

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

    let code_changed = summary.effective_code_added() + summary.effective_code_removed();
    if code_changed > 80 {
        triggers.push(format!(
            "fix diff touches {code_changed} effective code lines (>80)"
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
                "Localized low-risk fix ({code_changed} effective code lines <=80, no security/concurrency/public-API/high-flag triggers); main agent verifies diff directly."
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
    let code_changed = summary.effective_code_added() + summary.effective_code_removed();
    let prod_changed = summary.effective_prod_added() + summary.effective_prod_removed();
    let code_files = summary.code_files();
    let eff_files = summary.effective_files();

    // Fail-closed when diff was truncated at 32 MiB cap.
    let mut thorough_reasons = Vec::new();
    if summary.truncated {
        thorough_reasons
            .push("diff exceeded 32 MiB cap and was truncated (fail-closed)".to_string());
    }

    let sec_in_prod = matches
        .iter()
        .find(|m| m.name == "security-boundary")
        .is_some_and(|m| m.files.iter().any(|p| !is_test_path(p)));
    if sec_in_prod {
        thorough_reasons.push("security-boundary signal in non-test file".to_string());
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
    if code_changed >= 400 {
        thorough_reasons.push(format!(
            "large effective code diff ({code_changed} lines >= 400)"
        ));
    }
    let untracked_code_files = summary
        .untracked_files
        .iter()
        .filter(|p| !is_doc_path(p))
        .count();
    if code_files + untracked_code_files >= 8 {
        thorough_reasons.push(format!(
            "wide code blast radius ({} code file(s) >= 8)",
            code_files + untracked_code_files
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

fn detect_security_boundary(summary: &DiffSummary, scan: &StaticScanResult) -> Option<LensMatch> {
    let mut files = BTreeSet::new();
    let mut reasons = BTreeSet::new();

    for f in &summary.files {
        if f.is_binary || f.is_lock_or_generated || f.is_doc_file {
            continue;
        }
        let lower = f.path.to_ascii_lowercase();
        if is_security_sensitive_path(&lower) {
            files.insert(f.path.clone());
            reasons.insert("security-sensitive path");
        }
        if f.is_test_file {
            continue;
        }
        for dl in &f.added_lines {
            if dl.in_test_context {
                continue;
            }
            let trimmed = dl.text.trim();
            if is_comment_only(trimmed, f.lang) {
                continue;
            }
            let code = strip_comments(trimmed, f.lang);
            let masked = mask_string_literals(&code, f.lang);
            if has_security_code_signal(&code, &masked, f.lang) {
                files.insert(f.path.clone());
                reasons.insert("security/syscall/exec/fs/sql/auth primitive");
                break;
            }
        }
    }

    // Also inspect untracked file paths for security sensitivity.
    for p in &summary.untracked_files {
        if !is_doc_path(p) && is_security_sensitive_path(&p.to_ascii_lowercase()) {
            files.insert(p.clone());
            reasons.insert("security-sensitive untracked path");
        }
    }

    // Union complete static-gate security files (decoupled from MAX_EMITTED_FLAGS).
    for p in &scan.prod_security_files {
        files.insert(p.clone());
        reasons.insert("static-gate security/exec/unsafe/fs flag");
    }

    if files.is_empty() {
        return None;
    }
    let reason_str: Vec<&str> = reasons.into_iter().collect();
    Some(LensMatch {
        name: "security-boundary",
        priority: 1,
        bucket: LensBucket::Security,
        reason: format!(
            "matched {} in {} file(s)",
            reason_str.join(", "),
            files.len()
        ),
        files: files.into_iter().collect(),
    })
}

pub fn is_security_sensitive_path(lower: &str) -> bool {
    if lower.contains(".github/workflows/") {
        return true;
    }
    let base = lower.rsplit('/').next().unwrap_or(lower);
    if matches!(base, "hooks.json" | "permissions.json" | "schema.sql") {
        return true;
    }

    let is_frontend_ui_hook = base.starts_with("use")
        && (base.ends_with(".ts")
            || base.ends_with(".tsx")
            || base.ends_with(".js")
            || base.ends_with(".jsx"));

    for tok in lower.split(|c: char| !c.is_ascii_alphanumeric()) {
        if matches!(
            tok,
            "guard"
                | "guards"
                | "auth"
                | "authn"
                | "authz"
                | "oauth"
                | "keychain"
                | "crypto"
                | "secret"
                | "secrets"
                | "credential"
                | "credentials"
                | "sandbox"
                | "permission"
                | "permissions"
                | "migration"
                | "migrations"
        ) {
            return true;
        }
        if matches!(tok, "hook" | "hooks") && !is_frontend_ui_hook {
            return true;
        }
    }
    false
}

fn has_security_code_signal(code: &str, masked: &str, lang: Lang) -> bool {
    // Code-level tokens checked on string-masked code (prevents log/echo false positives).
    const MASKED_PATTERNS: &[&str] = &[
        "O_NOFOLLOW",
        "O_CREAT",
        "F_GETPATH",
        "canonicalize",
        "symlink",
        "read_link",
        "Command::new",
        "subprocess.",
        "os.system(",
        "execSync(",
        "spawnSync(",
        "execFile(",
        "remove_dir_all",
        "remove_file",
        "shutil.rmtree",
        "rmSync(",
        "SQLITE_OPEN_",
        "chmod",
        "chown",
        "codesign",
        "BypassSandbox",
        "sigaction",
        "tcsetattr",
        "libc::",
    ];
    if MASKED_PATTERNS.iter().any(|p| masked.contains(p)) {
        return true;
    }
    if contains_word(masked, "unsafe")
        || contains_standalone_call(masked, "eval")
        || contains_standalone_call(masked, "exec")
    {
        return true;
    }
    if lang == Lang::Shell && contains_word(masked, "eval") {
        return true;
    }
    // Intentionally string-embedded security primitives checked on unmasked code.
    code.contains("PRAGMA ") || code.contains("child_process")
}

fn detect_silent_failure(summary: &DiffSummary) -> Option<LensMatch> {
    let mut files = BTreeSet::new();
    for f in &summary.files {
        if !f.is_effective_code() || f.is_test_file {
            continue;
        }
        for dl in &f.added_lines {
            if dl.in_test_context {
                continue;
            }
            let trimmed = dl.text.trim();
            if is_comment_only(trimmed, f.lang) {
                continue;
            }
            let code = strip_comments(trimmed, f.lang);
            let masked = mask_string_literals(&code, f.lang);
            if masked.contains("unwrap_or")
                || masked.contains(".ok()")
                || masked.contains("let _ =")
                || contains_word(&masked, "catch")
                || contains_word(&masked, "except")
                || contains_word(&masked, "fallback")
                || masked.contains("|| default")
                || masked.contains("|| null")
                || masked.contains("|| None")
                || masked.contains("2>/dev/null")
            {
                files.insert(f.path.clone());
                break;
            }
        }
    }
    if files.is_empty() {
        return None;
    }
    Some(LensMatch {
        name: "silent-failure",
        priority: 2,
        bucket: LensBucket::Correctness,
        reason: format!(
            "fallback/error-handling constructs in {} file(s)",
            files.len()
        ),
        files: files.into_iter().collect(),
    })
}

fn detect_cross_file_impact(summary: &DiffSummary) -> Option<LensMatch> {
    let mut files = BTreeSet::new();
    for f in &summary.files {
        if f.is_binary || f.is_lock_or_generated || f.is_test_file {
            continue;
        }
        let lower = f.path.to_ascii_lowercase();
        let base = lower.rsplit('/').next().unwrap_or(&lower);
        if matches!(
            base,
            "hooks.json" | "plugin.json" | "mcp_config.json" | "makefile" | "cmakelists.txt"
        ) {
            files.insert(f.path.clone());
            continue;
        }
        if f.is_doc_file {
            continue;
        }
        let removed_pub = f
            .removed_lines
            .iter()
            .any(|l| !l.in_test_context && is_public_signature_line(&l.text, f.lang));
        let added_pub = f
            .added_lines
            .iter()
            .any(|l| !l.in_test_context && is_public_signature_line(&l.text, f.lang));
        if removed_pub || (added_pub && !f.is_new_file && summary.prod_code_files() >= 2) {
            files.insert(f.path.clone());
        }
    }
    if files.is_empty() {
        return None;
    }
    Some(LensMatch {
        name: "cross-file-impact",
        priority: 4,
        bucket: LensBucket::Correctness,
        reason: format!(
            "public signature / contract / manifest changes in {} file(s)",
            files.len()
        ),
        files: files.into_iter().collect(),
    })
}

fn is_public_signature_line(line: &str, lang: Lang) -> bool {
    let t = line.trim();
    match lang {
        Lang::Rust => {
            t.starts_with("pub fn ")
                || t.starts_with("pub async fn ")
                || t.starts_with("pub struct ")
                || t.starts_with("pub enum ")
                || t.starts_with("pub trait ")
                || t.starts_with("pub type ")
                || t.starts_with("pub const ")
        }
        Lang::TypeScript | Lang::JavaScript => {
            t.starts_with("export function ")
                || t.starts_with("export async function ")
                || t.starts_with("export class ")
                || t.starts_with("export interface ")
                || t.starts_with("export type ")
                || t.starts_with("export const ")
        }
        Lang::Python => t.starts_with("def ") && !t.starts_with("def _"),
        Lang::Go => {
            t.starts_with("func ")
                && t.strip_prefix("func ")
                    .and_then(|s| s.chars().next())
                    .is_some_and(|c| c.is_ascii_uppercase())
        }
        Lang::Swift => {
            t.starts_with("public func ")
                || t.starts_with("public struct ")
                || t.starts_with("public class ")
                || t.starts_with("public enum ")
                || t.starts_with("public protocol ")
        }
        _ => false,
    }
}

fn detect_removed_behavior(summary: &DiffSummary) -> Option<LensMatch> {
    let mut files = BTreeSet::new();
    let mut removed_substantive = 0usize;

    for f in &summary.files {
        if !f.is_effective_prod_code() {
            continue;
        }
        let count = f
            .removed_lines
            .iter()
            .filter(|l| !l.in_test_context && !is_comment_only(l.text.trim(), f.lang))
            .count();
        if count > 0 {
            removed_substantive += count;
            files.insert(f.path.clone());
        }
    }

    if removed_substantive < 3 {
        return None;
    }
    Some(LensMatch {
        name: "removed-behavior",
        priority: 5,
        bucket: LensBucket::Correctness,
        reason: format!(
            "{removed_substantive} substantive prod code lines removed across {} file(s)",
            files.len()
        ),
        files: files.into_iter().collect(),
    })
}

fn detect_concurrency(summary: &DiffSummary) -> Option<LensMatch> {
    let mut files = BTreeSet::new();
    const PATTERNS: &[&str] = &[
        "Mutex",
        "RwLock",
        "Arc<",
        "tokio::",
        "rayon::",
        "par_iter",
        "thread::",
        "Ordering::",
        "Atomic",
        "lockf",
        "flock",
        "sigaction",
        "libc::pipe",
        "libc::poll",
        "mpsc::",
        "Condvar",
    ];
    for f in &summary.files {
        if !f.is_effective_code() || f.is_test_file {
            continue;
        }
        for dl in &f.added_lines {
            if dl.in_test_context {
                continue;
            }
            let trimmed = dl.text.trim();
            if is_comment_only(trimmed, f.lang) {
                continue;
            }
            let code = strip_comments(trimmed, f.lang);
            let masked = mask_string_literals(&code, f.lang);
            if PATTERNS.iter().any(|p| masked.contains(p))
                || contains_word(&masked, "async")
                || contains_word(&masked, "await")
                || contains_word(&masked, "spawn")
            {
                files.insert(f.path.clone());
                break;
            }
        }
    }
    if files.is_empty() {
        return None;
    }
    Some(LensMatch {
        name: "concurrency",
        priority: 6,
        bucket: LensBucket::Security,
        reason: format!(
            "async/threading/locking/signal primitives in {} file(s)",
            files.len()
        ),
        files: files.into_iter().collect(),
    })
}

fn detect_language_pitfall(summary: &DiffSummary, scan: &StaticScanResult) -> Option<LensMatch> {
    let mut files: BTreeSet<String> = scan.prod_pitfall_files.clone();
    for f in &summary.files {
        if !f.is_effective_prod_code() {
            continue;
        }
        for dl in &f.added_lines {
            if dl.in_test_context {
                continue;
            }
            let trimmed = dl.text.trim();
            if is_comment_only(trimmed, f.lang) {
                continue;
            }
            let code = strip_comments(trimmed, f.lang);
            let masked = mask_string_literals(&code, f.lang);
            let hit = match f.lang {
                Lang::Rust => {
                    masked.contains("mem::")
                        || masked.contains(" as u32")
                        || masked.contains(" as i32")
                        || masked.contains(" as usize")
                        || masked.contains(" as i64")
                        || masked.contains("panic!(")
                }
                Lang::TypeScript | Lang::JavaScript => {
                    masked.contains(": any")
                        || masked.contains("as any")
                        || masked.contains(" == ")
                        || masked.contains(" != ")
                }
                Lang::Python => masked.contains("shell=True") || masked.contains("pickle."),
                Lang::Go => masked.contains("_ = ") || masked.contains("panic("),
                _ => false,
            };
            if hit {
                files.insert(f.path.clone());
                break;
            }
        }
    }
    if files.is_empty() {
        return None;
    }
    Some(LensMatch {
        name: "language-pitfall",
        priority: 7,
        bucket: LensBucket::Correctness,
        reason: format!(
            "language-specific hazard patterns in {} file(s)",
            files.len()
        ),
        files: files.into_iter().collect(),
    })
}

fn detect_type_design(summary: &DiffSummary) -> Option<LensMatch> {
    let mut files = BTreeSet::new();
    for f in &summary.files {
        if !f.is_effective_prod_code() {
            continue;
        }
        for dl in &f.added_lines {
            if dl.in_test_context {
                continue;
            }
            let trimmed = dl.text.trim();
            if is_comment_only(trimmed, f.lang) {
                continue;
            }
            let code = strip_comments(trimmed, f.lang);
            let masked = mask_string_literals(&code, f.lang);
            if contains_word(&masked, "struct")
                || contains_word(&masked, "enum")
                || contains_word(&masked, "trait")
                || contains_word(&masked, "interface")
                || contains_word(&masked, "protocol")
                || (matches!(f.lang, Lang::TypeScript | Lang::Python | Lang::Swift)
                    && contains_word(&masked, "class"))
            {
                files.insert(f.path.clone());
                break;
            }
        }
    }
    if files.is_empty() {
        return None;
    }
    Some(LensMatch {
        name: "type-design",
        priority: 8,
        bucket: LensBucket::Correctness,
        reason: format!(
            "new/changed type/trait/interface definitions in {} file(s)",
            files.len()
        ),
        files: files.into_iter().collect(),
    })
}

fn detect_test_coverage(summary: &DiffSummary) -> Option<LensMatch> {
    let prod_added = summary.effective_prod_added();
    if prod_added < 15 {
        return None;
    }
    let has_test_changes = summary.test_files() > 0
        || summary
            .files
            .iter()
            .any(|f| f.is_effective_code() && f.added_lines.iter().any(|l| l.in_test_context));
    if has_test_changes {
        return None;
    }
    let files: Vec<String> = summary
        .files
        .iter()
        .filter(|f| f.is_effective_prod_code() && !f.added_lines.is_empty())
        .map(|f| f.path.clone())
        .collect();
    Some(LensMatch {
        name: "test-coverage",
        priority: 9,
        bucket: LensBucket::Correctness,
        reason: format!(
            "+{prod_added} prod lines added across {} file(s) with zero test changes",
            files.len()
        ),
        files,
    })
}

fn detect_wrapper_proxy(summary: &DiffSummary) -> Option<LensMatch> {
    let mut files = BTreeSet::new();
    const KEYWORDS: &[&str] = &[
        "wrapper",
        "proxy",
        "adapter",
        "middleware",
        "passthrough",
        "router",
    ];
    for f in &summary.files {
        if !f.is_effective_prod_code() {
            continue;
        }
        let lower = f.path.to_ascii_lowercase();
        if KEYWORDS.iter().any(|k| lower.contains(k)) {
            files.insert(f.path.clone());
            continue;
        }
        for dl in &f.added_lines {
            let trimmed = dl.text.trim();
            if is_comment_only(trimmed, f.lang) {
                continue;
            }
            let code = strip_comments(trimmed, f.lang);
            let masked = mask_string_literals(&code, f.lang).to_ascii_lowercase();
            if KEYWORDS.iter().any(|k| contains_word(&masked, k)) {
                files.insert(f.path.clone());
                break;
            }
        }
    }
    if files.is_empty() {
        return None;
    }
    Some(LensMatch {
        name: "wrapper-proxy",
        priority: 10,
        bucket: LensBucket::Correctness,
        reason: format!(
            "wrapper/proxy/router/adapter logic in {} file(s)",
            files.len()
        ),
        files: files.into_iter().collect(),
    })
}

fn detect_dependency(summary: &DiffSummary) -> Option<LensMatch> {
    let mut files: BTreeSet<String> = summary
        .files
        .iter()
        .filter(|f| f.is_manifest)
        .map(|f| f.path.clone())
        .collect();
    for p in &summary.untracked_files {
        if is_manifest_path(p) {
            files.insert(p.clone());
        }
    }
    if files.is_empty() {
        return None;
    }
    let list: Vec<String> = files.into_iter().collect();
    Some(LensMatch {
        name: "dependency",
        priority: 11,
        bucket: LensBucket::Security,
        reason: format!("dependency manifest/lockfile changed: {}", list.join(", ")),
        files: list,
    })
}

fn detect_comment_accuracy(summary: &DiffSummary) -> Option<LensMatch> {
    let mut files = BTreeSet::new();
    const CONTRACT_WORDS: &[&str] = &[
        "protocol",
        "wire",
        "schema",
        "endpoint",
        "invariant",
        "safety:",
        "rfc",
        "sqlite",
        "http",
        "api ",
        "contract",
    ];
    for f in &summary.files {
        if f.is_binary || f.is_lock_or_generated {
            continue;
        }
        for dl in &f.added_lines {
            let trimmed = dl.text.trim();
            if !f.is_doc_file && !is_comment_only(trimmed, f.lang) {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();
            if CONTRACT_WORDS.iter().any(|w| lower.contains(w)) {
                files.insert(f.path.clone());
                break;
            }
        }
    }
    if files.is_empty() {
        return None;
    }
    Some(LensMatch {
        name: "comment-accuracy",
        priority: 12,
        bucket: LensBucket::Correctness,
        reason: format!(
            "protocol/SAFETY/schema contract comments or docs in {} file(s)",
            files.len()
        ),
        files: files.into_iter().collect(),
    })
}

fn detect_simplification(summary: &DiffSummary) -> Option<LensMatch> {
    let net_added = summary
        .effective_code_added()
        .saturating_sub(summary.effective_code_removed());
    let code_files = summary.code_files();
    let oversized_files: Vec<String> = summary
        .files
        .iter()
        .filter(|f| f.is_effective_prod_code() && !f.added_lines.is_empty() && f.max_new_line > 800)
        .map(|f| f.path.clone())
        .collect();
    if net_added < 80 && code_files < 5 && oversized_files.is_empty() {
        return None;
    }
    let mut files: Vec<String> = oversized_files.clone();
    for f in summary
        .files
        .iter()
        .filter(|f: &&FileDiff| f.is_effective_code() && !f.added_lines.is_empty())
    {
        if !files.contains(&f.path) {
            files.push(f.path.clone());
        }
        if files.len() >= 8 {
            break;
        }
    }
    let reason = if !oversized_files.is_empty() {
        format!(
            "{} prod file(s) exceed 800-line maintainability ceiling (net +{net_added} lines across {code_files} code file(s))",
            oversized_files.len()
        )
    } else {
        format!(
            "large effective code addition (net +{net_added} lines across {code_files} code file(s))"
        )
    };
    Some(LensMatch {
        name: "simplification",
        priority: 13,
        bucket: LensBucket::Correctness,
        reason,
        files,
    })
}
