//! Compact text and strict JSON formatters for `ar-route`.

use std::fmt::Write as _;

use serde_json::{Value, json};

use crate::diff::DiffSummary;
use crate::router::{LensMatch, R2Decision, RouteDecision};
use crate::scanner::{MAX_EMITTED_FLAGS, StaticScanResult};

pub fn format_route_json(
    summary: &DiffSummary,
    scan: &StaticScanResult,
    decision: &RouteDecision,
) -> String {
    let payload = json!({
        "mode": "route",
        "tier": decision.tier.as_str(),
        "auto_tier": decision.auto_tier.as_str(),
        "tier_reasons": decision.tier_reasons,
        "subagent_plan": {
            "max_subagents": decision.subagent_plan.max_subagents,
            "max_concurrency": decision.subagent_plan.max_concurrency,
            "verifier_mode": decision.subagent_plan.verifier_mode,
            "blueprint": decision.subagent_plan.blueprint,
        },
        "diff_stats": build_diff_stats_json(summary),
        "selected_lenses": lenses_to_json(&decision.selected_lenses),
        "dropped_lenses": lenses_to_json(&decision.dropped_lenses),
        "thorough_split": {
            "security_lenses": decision.security_lenses,
            "correctness_lenses": decision.correctness_lenses,
        },
        "static_gate": build_scan_json(scan),
        "changed_files": build_files_json(summary),
        "untracked_files": summary.untracked_files,
    });
    serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
}

pub fn format_r2_json(
    summary: &DiffSummary,
    scan: &StaticScanResult,
    decision: &R2Decision,
) -> String {
    let payload = json!({
        "mode": "r2-check",
        "round": decision.round,
        "decision": decision.action.as_str(),
        "max_subagents": decision.max_subagents,
        "reasons": decision.reasons,
        "matched_lenses": decision.matched_lenses,
        "diff_stats": build_diff_stats_json(summary),
        "static_gate": build_scan_json(scan),
        "changed_files": build_files_json(summary),
        "untracked_files": summary.untracked_files,
    });
    serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
}

pub fn format_route_text(
    summary: &DiffSummary,
    scan: &StaticScanResult,
    decision: &RouteDecision,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "adaptive-review route | tier={} (auto={}) | subagents<={} (concurrency<={})",
        decision.tier.as_str(),
        decision.auto_tier.as_str(),
        decision.subagent_plan.max_subagents,
        decision.subagent_plan.max_concurrency,
    );
    let _ = writeln!(
        out,
        "diff: files={} (code={} test={} doc={} noise={} bin={}) | effective_code=+{}/-{} | ignored_noise_lines={}{}",
        summary.total_files(),
        summary.code_files(),
        summary.test_files(),
        summary.doc_files(),
        summary.lock_or_generated_files(),
        summary.binary_files(),
        summary.effective_code_added(),
        summary.effective_code_removed(),
        summary.ignored_noise_lines(),
        if summary.truncated {
            " [TRUNCATED]"
        } else {
            ""
        },
    );
    if !decision.tier_reasons.is_empty() {
        let _ = writeln!(out, "tier_reasons: {}", decision.tier_reasons.join("; "));
    }
    let _ = writeln!(out, "plan: {}", decision.subagent_plan.blueprint);

    if decision.selected_lenses.is_empty() {
        let _ = writeln!(out, "selected_lenses: (none)");
    } else {
        let names: Vec<&str> = decision.selected_lenses.iter().map(|m| m.name).collect();
        let _ = writeln!(
            out,
            "selected_lenses ({}): {}",
            names.len(),
            names.join(", ")
        );
        for m in &decision.selected_lenses {
            let _ = writeln!(out, "  - [{}] {}: {}", m.bucket.as_str(), m.name, m.reason);
        }
    }

    if !decision.dropped_lenses.is_empty() {
        let names: Vec<&str> = decision.dropped_lenses.iter().map(|m| m.name).collect();
        let _ = writeln!(
            out,
            "dropped_lenses ({}): {}",
            names.len(),
            names.join(", ")
        );
    }

    let _ = writeln!(
        out,
        "static_gate: total={} prod_high={} prod_medium={} prod_unsafe={} prod_destructive_fs={} prod_secrets={} linter_tamper={}",
        scan.total_count,
        scan.prod_high_count,
        scan.prod_medium_count,
        scan.prod_unsafe_count,
        scan.prod_destructive_fs_count,
        scan.prod_secret_count,
        scan.linter_config_tamper_count,
    );
    for f in scan.flags.iter().take(15) {
        let _ = writeln!(
            out,
            "  - [{}|{}{}] {}:{} {}",
            f.severity.as_str(),
            f.category,
            if f.in_test { "|test" } else { "" },
            f.file,
            f.line,
            f.snippet
        );
    }
    if scan.total_count > 15 {
        if scan.flags_truncated {
            let _ = writeln!(
                out,
                "  ... {} more static flag(s) (prioritized; --json emits top {MAX_EMITTED_FLAGS})",
                scan.total_count - 15
            );
        } else {
            let _ = writeln!(
                out,
                "  ... {} more static flag(s) (use --json for full list)",
                scan.total_count - 15
            );
        }
    }

    if !summary.untracked_files.is_empty() {
        let _ = writeln!(
            out,
            "untracked_files ({}): {}",
            summary.untracked_files.len(),
            summary.untracked_files.join(", ")
        );
    }
    out
}

pub fn format_r2_text(
    summary: &DiffSummary,
    scan: &StaticScanResult,
    decision: &R2Decision,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "adaptive-review r2-check | round={} | decision={} | subagents<={}",
        decision.round,
        decision.action.as_str(),
        decision.max_subagents,
    );
    let _ = writeln!(
        out,
        "fix_diff: files={} (code={}) | effective_code=+{}/-{} | prod_high_flags={}{}",
        summary.total_files(),
        summary.code_files(),
        summary.effective_code_added(),
        summary.effective_code_removed(),
        scan.prod_high_count,
        if summary.truncated {
            " [TRUNCATED]"
        } else {
            ""
        },
    );
    for r in &decision.reasons {
        let _ = writeln!(out, "  - {r}");
    }
    if !summary.untracked_files.is_empty() {
        let _ = writeln!(
            out,
            "untracked_files ({}): {}",
            summary.untracked_files.len(),
            summary.untracked_files.join(", ")
        );
    }
    out
}

fn build_diff_stats_json(summary: &DiffSummary) -> Value {
    json!({
        "total_files": summary.total_files(),
        "effective_files": summary.effective_files(),
        "code_files": summary.code_files(),
        "prod_code_files": summary.prod_code_files(),
        "test_files": summary.test_files(),
        "doc_files": summary.doc_files(),
        "lock_or_generated_files": summary.lock_or_generated_files(),
        "binary_files": summary.binary_files(),
        "effective_code_added": summary.effective_code_added(),
        "effective_code_removed": summary.effective_code_removed(),
        "effective_prod_added": summary.effective_prod_added(),
        "effective_prod_removed": summary.effective_prod_removed(),
        "effective_total_added": summary.effective_total_added(),
        "effective_total_removed": summary.effective_total_removed(),
        "ignored_noise_lines": summary.ignored_noise_lines(),
        "truncated": summary.truncated,
    })
}

fn lenses_to_json(lenses: &[LensMatch]) -> Vec<Value> {
    lenses
        .iter()
        .map(|m| {
            json!({
                "name": m.name,
                "priority": m.priority,
                "bucket": m.bucket.as_str(),
                "reason": m.reason,
                "files": m.files,
            })
        })
        .collect()
}

fn build_scan_json(scan: &StaticScanResult) -> Value {
    let flags: Vec<Value> = scan
        .flags
        .iter()
        .map(|f| {
            json!({
                "category": f.category,
                "severity": f.severity.as_str(),
                "file": f.file,
                "line": f.line,
                "in_test": f.in_test,
                "snippet": f.snippet,
            })
        })
        .collect();
    json!({
        "total_count": scan.total_count,
        "flags_truncated": scan.flags_truncated,
        "prod_high_count": scan.prod_high_count,
        "prod_medium_count": scan.prod_medium_count,
        "prod_unsafe_count": scan.prod_unsafe_count,
        "prod_destructive_fs_count": scan.prod_destructive_fs_count,
        "prod_secret_count": scan.prod_secret_count,
        "linter_config_tamper_count": scan.linter_config_tamper_count,
        "flags": flags,
    })
}

fn build_files_json(summary: &DiffSummary) -> Vec<Value> {
    summary
        .files
        .iter()
        .map(|f| {
            json!({
                "path": f.path,
                "old_path": f.old_path,
                "lang": f.lang.as_str(),
                "is_binary": f.is_binary,
                "is_lock_or_generated": f.is_lock_or_generated,
                "is_manifest": f.is_manifest,
                "is_test": f.is_test_file,
                "is_doc": f.is_doc_file,
                "added": f.added_lines.len(),
                "removed": f.removed_lines.len(),
            })
        })
        .collect()
}
