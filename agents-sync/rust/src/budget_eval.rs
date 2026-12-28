//! Deterministic 3-tier threshold evaluation and breach fingerprint computation.

use super::{
    AGY_RESIDENT_HARD_MAX_INCLUSIVE_BYTES, AgyResidentBudgetRow, BudgetBreachItem, BudgetInputs,
    BudgetLevel, BudgetReport, CODEX_MERGED_HARD_MAX_EXCLUSIVE_BYTES, CodexMergedBudgetRow,
    SINGLE_FILE_HARD_MAX_EXCLUSIVE_BYTES, SINGLE_FILE_WARN_BYTES, SampledRepoRule, SampledRuleFile,
    SingleFileBudgetRow,
};
use crate::hash::sha256_hex;

fn headroom(max_inclusive: usize, actual: usize) -> isize {
    isize::try_from(max_inclusive)
        .unwrap_or(isize::MAX)
        .saturating_sub(isize::try_from(actual).unwrap_or(isize::MAX))
}

/// Deterministically evaluates all 3 resident rule byte-budget tiers and computes breach fingerprint.
pub fn evaluate_budget(inputs: &BudgetInputs) -> BudgetReport {
    let mut sorted_single = inputs.single_files.clone();
    sorted_single.sort_by(|a, b| a.path.cmp(&b.path));
    let mut sorted_plugins = inputs.agy_plugin_rules.clone();
    sorted_plugins.sort_by(|a, b| a.path.cmp(&b.path));
    let mut sorted_repos = inputs.active_repos.clone();
    sorted_repos.sort_by(|a, b| a.repo_id.cmp(&b.repo_id));
    let mut diagnostics = inputs.diagnostics.clone();
    diagnostics.sort_by(|a, b| (&a.path, &a.code).cmp(&(&b.path, &b.code)));
    diagnostics.dedup();

    let (mut breaches, mut warn_count) = (Vec::new(), 0usize);
    let single_files: Vec<SingleFileBudgetRow> = sorted_single
        .into_iter()
        .map(|f| {
            let max_ok = SINGLE_FILE_HARD_MAX_EXCLUSIVE_BYTES - 1;
            let level = if f.bytes >= SINGLE_FILE_HARD_MAX_EXCLUSIVE_BYTES {
                breaches.push(BudgetBreachItem {
                    breach_id: format!("single_file:{}", f.path),
                    rule: "single_file_lt_24000".into(),
                    label: f.label.clone(),
                    path: f.path.clone(),
                    actual_bytes: f.bytes,
                    max_allowed_bytes: max_ok,
                    excess_bytes: f.bytes - max_ok,
                    evidence_sha256: f.sha256.clone(),
                });
                BudgetLevel::OverLimit
            } else if f.bytes >= SINGLE_FILE_WARN_BYTES {
                warn_count += 1;
                BudgetLevel::Warn
            } else {
                BudgetLevel::Ok
            };
            SingleFileBudgetRow {
                category: f.category,
                label: f.label,
                path: f.path,
                bytes: f.bytes,
                sha256: f.sha256,
                warn_at_bytes: SINGLE_FILE_WARN_BYTES,
                max_exclusive_bytes: SINGLE_FILE_HARD_MAX_EXCLUSIVE_BYTES,
                headroom_bytes: headroom(max_ok, f.bytes),
                level,
            }
        })
        .collect();

    let codex_sha = inputs.codex_global_sha256.as_deref().unwrap_or("absent");
    let codex_merged: Vec<CodexMergedBudgetRow> = sorted_repos
        .iter()
        .map(|r| {
            let total = inputs.codex_global_bytes.saturating_add(r.bytes);
            let max_ok = CODEX_MERGED_HARD_MAX_EXCLUSIVE_BYTES - 1;
            let level = if total >= CODEX_MERGED_HARD_MAX_EXCLUSIVE_BYTES {
                let ev = sha256_hex(format!("codex={codex_sha}|repo={}", r.sha256).as_bytes());
                breaches.push(BudgetBreachItem {
                    breach_id: format!("codex_merged:{}", r.repo_id),
                    rule: "codex_merged_lt_32768".into(),
                    label: format!("codex-merged:{}", r.repo_label),
                    path: format!("{} + {}", inputs.codex_global_path, r.path),
                    actual_bytes: total,
                    max_allowed_bytes: max_ok,
                    excess_bytes: total - max_ok,
                    evidence_sha256: ev,
                });
                BudgetLevel::OverLimit
            } else {
                BudgetLevel::Ok
            };
            CodexMergedBudgetRow {
                repo_id: r.repo_id.clone(),
                repo_label: r.repo_label.clone(),
                codex_global_path: inputs.codex_global_path.clone(),
                codex_global_bytes: inputs.codex_global_bytes,
                repo_agents_path: r.path.clone(),
                repo_agents_bytes: r.bytes,
                total_bytes: total,
                max_exclusive_bytes: CODEX_MERGED_HARD_MAX_EXCLUSIVE_BYTES,
                headroom_bytes: headroom(max_ok, total),
                level,
            }
        })
        .collect();

    let agy_resident = evaluate_agy_resident(inputs, &sorted_plugins, &sorted_repos, &mut breaches);
    breaches.sort_by(|a, b| a.breach_id.cmp(&b.breach_id));
    let breach_fingerprint = (!breaches.is_empty()).then(|| {
        let canon: String = breaches
            .iter()
            .map(|b| format!("{}|{}|{}\n", b.breach_id, b.actual_bytes, b.evidence_sha256))
            .collect();
        sha256_hex(canon.as_bytes())
    });
    let complete = diagnostics.is_empty();
    let over_limit_count = breaches.len();
    BudgetReport {
        ok: complete && breaches.is_empty(),
        complete,
        over_limit_count,
        warn_count,
        breach_fingerprint,
        single_files,
        codex_merged,
        agy_resident,
        breaches,
        diagnostics,
    }
}

fn evaluate_agy_resident(
    inputs: &BudgetInputs,
    plugins: &[SampledRuleFile],
    repos: &[SampledRepoRule],
    breaches: &mut Vec<BudgetBreachItem>,
) -> Vec<AgyResidentBudgetRow> {
    let p_bytes = plugins
        .iter()
        .fold(0usize, |a, p| a.saturating_add(p.bytes));
    let p_count = plugins.len();
    let joined = plugins
        .iter()
        .map(|p| format!("{}:{}={}", p.path.len(), p.path, p.sha256))
        .collect::<Vec<_>>()
        .join(",");
    let gem_sha = inputs.gemini_global_sha256.as_deref().unwrap_or("absent");

    let scopes: Vec<(String, String, Option<String>, usize, &str)> = if repos.is_empty() {
        if inputs.gemini_global_bytes.saturating_add(p_bytes) > 0 {
            vec![(
                "global-baseline".into(),
                "global-baseline".into(),
                None,
                0,
                "no_active_repo",
            )]
        } else {
            Vec::new()
        }
    } else {
        repos
            .iter()
            .map(|r| {
                (
                    format!("repo:{}", r.repo_id),
                    r.repo_label.clone(),
                    Some(r.path.clone()),
                    r.bytes,
                    r.sha256.as_str(),
                )
            })
            .collect()
    };

    scopes
        .into_iter()
        .map(|(scope_id, scope_label, repo_path, repo_bytes, repo_sha)| {
            let total = inputs
                .gemini_global_bytes
                .saturating_add(p_bytes)
                .saturating_add(repo_bytes);
            let level = if total > AGY_RESIDENT_HARD_MAX_INCLUSIVE_BYTES {
                let path = match &repo_path {
                    Some(rp) => {
                        format!("{} + plugins({p_count}) + {rp}", inputs.gemini_global_path)
                    }
                    None => format!("{} + plugins({p_count})", inputs.gemini_global_path),
                };
                let ev = sha256_hex(
                    format!("gemini={gem_sha}|plugins=[{joined}]|repo={repo_sha}").as_bytes(),
                );
                breaches.push(BudgetBreachItem {
                    breach_id: format!("agy_resident:{scope_id}"),
                    rule: "agy_resident_lte_48000".into(),
                    label: format!("agy-resident:{scope_label}"),
                    path,
                    actual_bytes: total,
                    max_allowed_bytes: AGY_RESIDENT_HARD_MAX_INCLUSIVE_BYTES,
                    excess_bytes: total - AGY_RESIDENT_HARD_MAX_INCLUSIVE_BYTES,
                    evidence_sha256: ev,
                });
                BudgetLevel::OverLimit
            } else {
                BudgetLevel::Ok
            };
            AgyResidentBudgetRow {
                scope_id,
                scope_label,
                gemini_global_bytes: inputs.gemini_global_bytes,
                enabled_plugin_rules_bytes: p_bytes,
                enabled_plugin_rule_count: p_count,
                repo_agents_path: repo_path,
                repo_agents_bytes: repo_bytes,
                total_bytes: total,
                max_inclusive_bytes: AGY_RESIDENT_HARD_MAX_INCLUSIVE_BYTES,
                headroom_bytes: headroom(AGY_RESIDENT_HARD_MAX_INCLUSIVE_BYTES, total),
                level,
            }
        })
        .collect()
}
