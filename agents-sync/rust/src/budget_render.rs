//! Bounded UTF-8 Markdown & human-readable renderers for `budget_model`.

use super::{
    BudgetLevel, BudgetReport, MAX_BUDGET_ALERT_BODY_BYTES, MAX_HANDOFF_BUDGET_SECTION_BYTES,
    MAX_HEADER_PATH_BYTES, MAX_HEADER_PROJECT_BYTES,
};

pub fn sanitize_markdown_inline(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_control() {
            out.push(' ');
        } else if matches!(ch, '\\' | '`' | '|' | '<' | '>' | '[' | ']') {
            out.push('\\');
            out.push(ch);
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn sanitize_and_cap_inline(raw: &str, max_bytes: usize) -> String {
    let escaped = sanitize_markdown_inline(raw);
    if escaped.len() <= max_bytes {
        return escaped;
    }
    const SUFFIX: &str = "...(truncated)";
    if max_bytes <= SUFFIX.len() {
        let mut end = max_bytes.min(escaped.len());
        while end > 0 && !escaped.is_char_boundary(end) {
            end -= 1;
        }
        return escaped[..end].to_string();
    }
    let mut end = (max_bytes - SUFFIX.len()).min(escaped.len());
    while end > 0 && !escaped.is_char_boundary(end) {
        end -= 1;
    }
    let trailing_bs = escaped[..end]
        .bytes()
        .rev()
        .take_while(|&b| b == b'\\')
        .count();
    if trailing_bs % 2 == 1 {
        end = end.saturating_sub(1);
    }
    let mut out = String::with_capacity(end + SUFFIX.len());
    out.push_str(&escaped[..end]);
    out.push_str(SUFFIX);
    out
}

fn collect_detail_lines(report: &BudgetReport) -> Vec<String> {
    let mut lines = Vec::new();
    for b in &report.breaches {
        lines.push(format!(
            "- [OVER_LIMIT] `{}` `{}` ({} B > {} B, +{} B) — `{}`\n",
            sanitize_markdown_inline(&b.rule),
            sanitize_and_cap_inline(&b.label, 128),
            b.actual_bytes,
            b.max_allowed_bytes,
            b.excess_bytes,
            sanitize_and_cap_inline(&b.path, 256),
        ));
    }
    for w in report
        .single_files
        .iter()
        .filter(|r| r.level == BudgetLevel::Warn)
    {
        lines.push(format!(
            "- [WARN] `{}` ({} B / <24000 B, headroom {} B) — `{}`\n",
            sanitize_and_cap_inline(&w.label, 128),
            w.bytes,
            w.headroom_bytes,
            sanitize_and_cap_inline(&w.path, 256),
        ));
    }
    for d in &report.diagnostics {
        lines.push(format!(
            "- [DIAGNOSTIC] `{}` — `{}`\n",
            sanitize_and_cap_inline(&d.code, 64),
            sanitize_and_cap_inline(&d.path, 256),
        ));
    }
    lines
}

fn append_bounded_lines(out: &mut String, lines: Vec<String>, max_bytes: usize) {
    const FOOTER_RESERVE: usize = 128;
    for (idx, line) in lines.iter().enumerate() {
        let is_last = idx + 1 == lines.len();
        let reserve = if is_last { 0 } else { FOOTER_RESERVE };
        if out.len().saturating_add(line.len()).saturating_add(reserve) <= max_bytes {
            out.push_str(line);
        } else {
            let omitted = lines.len() - idx;
            let footer = format!(
                "\n> ... ({omitted} item(s) omitted; read `budget_artifact` JSON for full details)\n"
            );
            if out.len().saturating_add(footer.len()) <= max_bytes {
                out.push_str(&footer);
            }
            break;
        }
    }
    if out.len() > max_bytes {
        let mut end = max_bytes;
        while end > 0 && !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
    }
}

pub fn render_handoff_budget_section(
    report: &BudgetReport,
    budget_artifact_path: &str,
    handoff_seq: u64,
    focus_path: Option<&str>,
    focus_repo_id: Option<&str>,
) -> String {
    let status = if !report.complete {
        "INCOMPLETE"
    } else if !report.breaches.is_empty() {
        "OVER_LIMIT"
    } else if report.warn_count > 0 {
        "WARN"
    } else {
        "OK"
    };
    let safe_art = sanitize_and_cap_inline(budget_artifact_path, MAX_HEADER_PATH_BYTES);
    let mut out = format!(
        "## Rule Byte-Budget Snapshot\n\n\
         - **status**: `{status}` (`complete={}`, `over_limit={}`, `warn={}`, `diagnostics={}`)\n\
         - **budget_artifact**: `{safe_art}`\n\
         - **sampled_at**: `queued at seq={handoff_seq}; if delayed by retry backoff, run agents-sync-probe budget --json after edits`\n",
        report.complete,
        report.over_limit_count,
        report.warn_count,
        report.diagnostics.len()
    );
    if let Some(fp) = focus_path
        && let Some(row) = report.single_files.iter().find(|r| r.path == fp)
    {
        out.push_str(&format!(
            "- **focus_single**: `{}` ({} B / <24000 B, headroom {} B, `{:?}`)\n",
            sanitize_and_cap_inline(&row.label, 128),
            row.bytes,
            row.headroom_bytes,
            row.level
        ));
    }
    if let Some(rid) = focus_repo_id {
        if let Some(cm) = report.codex_merged.iter().find(|r| r.repo_id == rid) {
            out.push_str(&format!(
                "- **focus_codex_merged**: `{}` ({} B / <32768 B, headroom {} B, `{:?}`)\n",
                sanitize_and_cap_inline(&cm.repo_label, 128),
                cm.total_bytes,
                cm.headroom_bytes,
                cm.level
            ));
        }
        let scope = format!("repo:{rid}");
        if let Some(ag) = report.agy_resident.iter().find(|r| r.scope_id == scope) {
            out.push_str(&format!(
                "- **focus_agy_resident**: `{}` ({} B / <=48000 B, headroom {} B, `{:?}`)\n",
                sanitize_and_cap_inline(&ag.scope_label, 128),
                ag.total_bytes,
                ag.headroom_bytes,
                ag.level
            ));
        }
    }
    let detail_lines = collect_detail_lines(report);
    if !detail_lines.is_empty() {
        out.push('\n');
        append_bounded_lines(&mut out, detail_lines, MAX_HANDOFF_BUDGET_SECTION_BYTES);
    }
    out
}

pub fn render_budget_alert_handoff_markdown(
    handoff_id: &str,
    project: &str,
    report: &BudgetReport,
    budget_artifact_path: &str,
    supersedes_unknown: Option<(&str, bool)>,
) -> String {
    let mut out = String::new();
    if let Some((prev_id, is_calibration)) = supersedes_unknown {
        let safe_prev = sanitize_and_cap_inline(prev_id, 128);
        if is_calibration {
            out.push_str(&format!(
                "> Calibration handoff superseding unknown budget-alert delivery `{safe_prev}` (all resident rule budgets back within limits).\n\n"
            ));
        } else {
            out.push_str(&format!(
                "> Merged replacement handoff superseding previous unknown budget-alert delivery `{safe_prev}` for idempotent Curator reconciliation.\n\n"
            ));
        }
    }
    let safe_hid = sanitize_and_cap_inline(handoff_id, 160);
    let safe_proj = sanitize_and_cap_inline(project, MAX_HEADER_PROJECT_BYTES);
    let safe_art = sanitize_and_cap_inline(budget_artifact_path, MAX_HEADER_PATH_BYTES);
    let fp_str = report.breach_fingerprint.as_deref().unwrap_or("none");
    out.push_str(&format!(
        "# Rule Byte-Budget Alert ({safe_hid})\n\n\
         - **handoff_id**: `{safe_hid}`\n\
         - **unit_id**: `budget-alert` (`budget_alert`)\n\
         - **project**: `{safe_proj}`\n\
         - **complete**: `{}`\n\
         - **over_limit_count**: `{}`\n\
         - **warn_count**: `{}`\n\
         - **breach_fingerprint**: `{fp_str}`\n\
         - **budget_artifact**: `{safe_art}`\n",
        report.complete, report.over_limit_count, report.warn_count
    ));
    if report.breaches.is_empty() && supersedes_unknown.is_some_and(|(_, cal)| cal) {
        out.push_str("\n## Calibration Status\n\nAll sampled resident rule files are within byte-budget limits (0 breaches).\n");
    } else {
        let detail_lines = collect_detail_lines(report);
        if !detail_lines.is_empty() {
            out.push_str("\n## Budget Findings\n\n");
            append_bounded_lines(&mut out, detail_lines, MAX_BUDGET_ALERT_BODY_BYTES);
        }
    }
    out
}

pub fn render_budget_human_summary(report: &BudgetReport) -> String {
    let mut out = format!(
        "agents-sync budget: ok={} complete={} overLimit={} warn={} singleFiles={} codexMerged={} agyResident={} diagnostics={}\n",
        report.ok,
        report.complete,
        report.over_limit_count,
        report.warn_count,
        report.single_files.len(),
        report.codex_merged.len(),
        report.agy_resident.len(),
        report.diagnostics.len()
    );
    for b in &report.breaches {
        out.push_str(&format!(
            "  OVER_LIMIT [{}] {} ({} B > {} B, +{} B) :: {}\n",
            b.rule, b.label, b.actual_bytes, b.max_allowed_bytes, b.excess_bytes, b.path
        ));
    }
    for w in report
        .single_files
        .iter()
        .filter(|r| r.level == BudgetLevel::Warn)
    {
        out.push_str(&format!(
            "  WARN {} ({} B / <24000 B, headroom {} B) :: {}\n",
            w.label, w.bytes, w.headroom_bytes, w.path
        ));
    }
    for d in &report.diagnostics {
        out.push_str(&format!("  DIAGNOSTIC [{}] :: {}\n", d.code, d.path));
    }
    out
}
