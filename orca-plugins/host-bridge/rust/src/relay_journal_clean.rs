//! Pure conclusion cleaning and chronological full-round progress projection
//! shared by `relay_journal_facts` and `relay_tail_project`.

use serde::{Deserialize, Serialize};

use crate::relay_redact::{redact_text, truncate_tail_utf8_bytes};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProgressRoundV1 {
    pub id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_summary: Option<String>,
    pub is_latest: bool,
}

#[derive(Debug, Clone)]
pub struct RoundInputItem {
    pub item_id: String,
    pub kind: String,
    pub role: Option<String>,
    pub text: String,
    pub tool_name: Option<String>,
}

fn is_horizontal_rule(t: &str) -> bool {
    let non_ws: Vec<char> = t.chars().filter(|c| !c.is_whitespace()).collect();
    non_ws.len() >= 3
        && (non_ws.iter().all(|&c| c == '-')
            || non_ws.iter().all(|&c| c == '*')
            || non_ws.iter().all(|&c| c == '_'))
}

fn strip_list_and_wrappers(line: &str) -> &str {
    let mut s = line.trim();
    for pfx in ["- ", "* ", "• ", "+ "] {
        if let Some(rest) = s.strip_prefix(pfx) {
            s = rest.trim();
            break;
        }
    }
    s.trim_start_matches(['*', '_', '`', '#']).trim()
}

fn is_explicit_trace_header(t: &str) -> bool {
    let clean = strip_list_and_wrappers(t);
    let lower = clean.to_ascii_lowercase();
    clean.starts_with("工程留痕")
        || clean.starts_with("留痕：")
        || clean.starts_with("留痕:")
        || clean.starts_with("交回摘要")
        || clean.starts_with("验收证据分层")
        || lower.starts_with("local checks:")
        || lower.starts_with("local checks：")
        || lower.starts_with("target acceptance:")
        || lower.starts_with("target acceptance：")
}

fn is_standalone_status(t: &str) -> bool {
    let tok = t
        .trim()
        .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .to_ascii_uppercase();
    matches!(
        tok.as_str(),
        "READY"
            | "CLOSED"
            | "MERGED_AND_CLOSED"
            | "INSTALLED_PENDING_ACCEPTANCE"
            | "CHANGES_REQUESTED"
            | "REQUEST_CHANGES"
            | "PASS_WITH_LOCAL_FIXES"
            | "PASS"
            | "PASSED"
            | "BLOCKED"
            | "ESCALATE_R2_CAP_REACHED"
            | "NO_REPLY"
            | "HEARTBEAT_OK"
    )
}

fn is_noise_line(t: &str) -> bool {
    if t.starts_with("# ")
        || t.starts_with("## ")
        || t.starts_with("### ")
        || t.starts_with("#### ")
        || t.starts_with('|')
        || t.starts_with("[orca-bot-relay ")
        || t.contains("ORCA_AGENT_SESSION_ID")
        || t.contains("GraphQL issueArchive")
        || is_standalone_status(t)
    {
        return true;
    }
    let clean = strip_list_and_wrappers(t);
    if clean.starts_with("参考基线：") || clean.starts_with("参考基线:") {
        return true;
    }
    const KV_PREFIXES: &[&str] = &[
        "PR:",
        "PR：",
        "PR 链接",
        "PR / 合并提交",
        "Merge State:",
        "Merge Commit:",
        "Merged At:",
        "Owner Confirmation:",
        "HEAD:",
        "当前 HEAD",
        "分支:",
        "分支：",
        "分支 / Worktree",
        "分支与 Worktree",
        "Worktree:",
        "提交范围",
        "合并方式",
        "合并状态",
        "合并结果",
        "Linear:",
        "Linear：",
        "状态:",
        "状态：",
        "远端归档",
        "协作会话",
        "本会话 ID",
        "本 shipper 会话",
        "开发会话 ID",
        "执行会话",
        "基线提交",
        "代码基线",
        "核验基线",
        "PR 总账单",
        "总账",
        "锁定方案",
        "锁定修复方案",
        "锁定执行单",
        "待审单文件",
        "核心单文件",
        "上轮审校记录",
        "过程核验记录",
        "审查报告",
        "终审报告",
        "云盘报告",
        "报告:",
        "报告：",
        "报告 /Users/",
        "方案 /Users/",
    ];
    KV_PREFIXES.iter().any(|pfx| clean.starts_with(pfx))
}

fn unwrap_markdown_links(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(open) = rest.find('[') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find("](") {
            let label = &after_open[..close];
            let after_mid = &after_open[close + 2..];
            if !label.contains('\n')
                && !label.contains('[')
                && let Some(end_paren) = after_mid.find(')')
            {
                let target = &after_mid[..end_paren];
                if !target.contains('\n') {
                    out.push_str(label);
                    rest = &after_mid[end_paren + 1..];
                    continue;
                }
            }
        }
        out.push('[');
        rest = after_open;
    }
    out.push_str(rest);
    out
}

fn normalize_paragraph(lines: &[String]) -> Option<String> {
    let joined = lines.join(" ");
    let no_links = unwrap_markdown_links(&joined);
    let no_bold = no_links.replace("**", "").replace("__", "");
    let compact = no_bold.split_whitespace().collect::<Vec<_>>().join(" ");
    (!compact.is_empty()).then_some(compact)
}

/// Strips engineering trace sections, status codes, headers, tables, and machine KV receipts
/// while preserving all human-readable paragraphs without artificial char truncation.
pub fn clean_conclusion_text(raw: &str) -> Option<String> {
    let redacted = redact_text(raw);
    let whole = redacted.trim().trim_matches('`').trim();
    if whole.is_empty()
        || whole.eq_ignore_ascii_case("NO_REPLY")
        || whole.eq_ignore_ascii_case("HEARTBEAT_OK")
    {
        return None;
    }

    let mut paragraphs: Vec<String> = Vec::new();
    let mut cur: Vec<String> = Vec::new();
    let mut saw_valid_content = false;
    let mut in_fence = false;
    for line in redacted.lines() {
        let t = line.trim();
        if t.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if is_explicit_trace_header(t) {
            break;
        }
        if is_horizontal_rule(t) {
            if saw_valid_content {
                break;
            }
            continue;
        }
        if t.is_empty() {
            if let Some(p) = normalize_paragraph(&cur) {
                paragraphs.push(p);
            }
            cur.clear();
            continue;
        }
        if is_noise_line(t) {
            continue;
        }
        if normalize_paragraph(&[t.to_string()]).is_none() {
            continue;
        }
        saw_valid_content = true;
        cur.push(t.to_string());
    }
    if let Some(p) = normalize_paragraph(&cur) {
        paragraphs.push(p);
    }
    (!paragraphs.is_empty()).then(|| paragraphs.join("\n\n"))
}

#[derive(Default)]
struct ToolCounters {
    read: usize,
    edit: usize,
    run: usize,
    search: usize,
    other: usize,
}

impl ToolCounters {
    fn record(&mut self, name: &str) {
        let lower = name.to_ascii_lowercase();
        if lower.contains("read") || lower.contains("view") || lower.contains("open_file") {
            self.read += 1;
        } else if lower.contains("edit")
            || lower.contains("write")
            || lower.contains("patch")
            || lower.contains("replace")
        {
            self.edit += 1;
        } else if lower.contains("command")
            || lower.contains("exec")
            || lower.contains("shell")
            || lower.contains("bash")
        {
            self.run += 1;
        } else if lower.contains("search")
            || lower.contains("grep")
            || lower.contains("find")
            || lower.contains("list")
            || lower.contains("glob")
        {
            self.search += 1;
        } else {
            self.other += 1;
        }
    }

    fn format_summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        if self.read > 0 {
            parts.push(format!("已读取 {} 个文件", self.read));
        }
        if self.edit > 0 {
            parts.push(format!("已修改 {} 个文件", self.edit));
        }
        if self.run > 0 {
            parts.push(format!("已运行 {} 条命令", self.run));
        }
        if self.search > 0 {
            parts.push(format!("已检索 {} 次", self.search));
        }
        if self.other > 0 {
            parts.push(format!("已调用 {} 次工具", self.other));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

pub(super) fn round_bytes(r: &ProgressRoundV1) -> usize {
    r.text.len() + r.tool_summary.as_ref().map_or(0, String::len)
}

pub fn build_progress_rounds(items: &[RoundInputItem], max_bytes: usize) -> Vec<ProgressRoundV1> {
    let mut rounds: Vec<ProgressRoundV1> = Vec::new();
    let mut pending_tools = ToolCounters::default();

    for it in items {
        match it.kind.as_str() {
            "message" => {
                if it.role.as_deref() != Some("assistant") {
                    continue;
                }
                if let Some(clean) = clean_conclusion_text(&it.text) {
                    if let Some(prev) = rounds.last_mut() {
                        prev.tool_summary = pending_tools.format_summary();
                    }
                    pending_tools = ToolCounters::default();
                    rounds.push(ProgressRoundV1 {
                        id: it.item_id.clone(),
                        text: clean,
                        tool_summary: None,
                        is_latest: false,
                    });
                }
            }
            "tool-call" if !rounds.is_empty() => {
                pending_tools.record(it.tool_name.as_deref().unwrap_or("tool"));
            }
            _ => {}
        }
    }

    if let Some(last) = rounds.last_mut() {
        last.tool_summary = pending_tools.format_summary();
    }

    let mut total: usize = rounds.iter().map(round_bytes).sum();
    while total > max_bytes && rounds.len() > 1 {
        total = total.saturating_sub(round_bytes(&rounds[0]));
        rounds.remove(0);
    }
    if rounds.len() == 1 && total > max_bytes {
        let meta_len = rounds[0].tool_summary.as_ref().map_or(0, String::len);
        let budget = max_bytes.saturating_sub(meta_len);
        rounds[0].text = truncate_tail_utf8_bytes(&rounds[0].text, budget);
    }
    if let Some(last) = rounds.last_mut() {
        last.is_latest = true;
    }
    rounds
}

pub fn node_text_bytes(n: &crate::relay_topology::WorkflowNodeV1) -> usize {
    n.progress_rounds.iter().map(round_bytes).sum::<usize>()
        + n.conclusion.as_ref().map_or(0, String::len)
        + n.summary_bullets.iter().map(String::len).sum::<usize>()
}

pub fn enforce_snapshot_rounds_budget(
    nodes: &mut [crate::relay_topology::WorkflowNodeV1],
    max_total_bytes: usize,
) {
    let mut total: usize = nodes.iter().map(node_text_bytes).sum();
    if total <= max_total_bytes {
        return;
    }

    // Pass 1: drop oldest multi-round entries from oldest node first
    for node in nodes.iter_mut() {
        while total > max_total_bytes && node.progress_rounds.len() > 1 {
            let before = node_text_bytes(node);
            node.progress_rounds.remove(0);
            total = total.saturating_sub(before.saturating_sub(node_text_bytes(node)));
        }
        if total <= max_total_bytes {
            return;
        }
    }

    // Pass 2: release redundant compat summary_bullets from oldest node first
    for node in nodes.iter_mut() {
        if total <= max_total_bytes {
            return;
        }
        if node.summary_bullets.len() > 1 {
            let before = node_text_bytes(node);
            node.summary_bullets.truncate(1);
            total = total.saturating_sub(before.saturating_sub(node_text_bytes(node)));
        }
        if total > max_total_bytes
            && !node.summary_bullets.is_empty()
            && (node.conclusion.is_some() || !node.progress_rounds.is_empty())
        {
            let before = node_text_bytes(node);
            node.summary_bullets.clear();
            total = total.saturating_sub(before.saturating_sub(node_text_bytes(node)));
        }
    }
    if total <= max_total_bytes {
        return;
    }

    // Pass 3: trim remaining text with 128-byte soft floor (strictly .min(old_len), never expand).
    // Trim older nodes (0..n-1) first; only trim the newest frontier node here if older nodes
    // do not already exhaust the budget at the 128-byte floor, otherwise let Pass 4 reclaim older nodes first.
    let trim_node_soft = |node: &mut crate::relay_topology::WorkflowNodeV1, total: &mut usize| {
        let over = *total - max_total_bytes;
        let before = node_text_bytes(node);
        if node.progress_rounds.len() == 1 {
            let old_len = node.progress_rounds[0].text.len();
            let mirrored = node.conclusion.is_some();
            let cut = if mirrored { over.div_ceil(2) } else { over };
            let keep = old_len.saturating_sub(cut).max(128).min(old_len);
            if keep < old_len {
                let trimmed = truncate_tail_utf8_bytes(&node.progress_rounds[0].text, keep);
                node.progress_rounds[0].text = trimmed.clone();
                if mirrored {
                    node.conclusion = Some(trimmed);
                }
            }
        } else if node.progress_rounds.is_empty()
            && let Some(ref c) = node.conclusion
        {
            let old_len = c.len();
            let keep = old_len.saturating_sub(over).max(128).min(old_len);
            if keep < old_len {
                node.conclusion = Some(truncate_tail_utf8_bytes(c, keep));
            }
        }
        let after = node_text_bytes(node);
        *total = total.saturating_sub(before) + after;
    };

    let older_len = nodes.len().saturating_sub(1);
    for node in nodes.iter_mut().take(older_len) {
        if total <= max_total_bytes {
            return;
        }
        trim_node_soft(node, &mut total);
    }
    if total <= max_total_bytes {
        return;
    }
    if let Some(last) = nodes.last_mut() {
        let older_total = total.saturating_sub(node_text_bytes(last));
        if older_total.saturating_add(128) <= max_total_bytes {
            trim_node_soft(last, &mut total);
        }
    }
    if total <= max_total_bytes {
        return;
    }

    // Pass 4: hard postcondition guarantee (drop 128B soft floor on oldest nodes first, keeping skeleton & newest conclusion)
    for node in nodes.iter_mut() {
        if total <= max_total_bytes {
            return;
        }
        if !node.summary_bullets.is_empty() {
            let before = node_text_bytes(node);
            node.summary_bullets.clear();
            total = total.saturating_sub(before.saturating_sub(node_text_bytes(node)));
            if total <= max_total_bytes {
                return;
            }
        }
        if !node.progress_rounds.is_empty() {
            let before = node_text_bytes(node);
            node.progress_rounds.clear();
            total = total.saturating_sub(before.saturating_sub(node_text_bytes(node)));
            if total <= max_total_bytes {
                return;
            }
        }
        if let Some(ref c) = node.conclusion {
            let over = total - max_total_bytes;
            let keep = c.len().saturating_sub(over);
            let before = node_text_bytes(node);
            if keep == 0 {
                node.conclusion = None;
            } else {
                let trimmed = truncate_tail_utf8_bytes(c, keep);
                node.conclusion = (!trimmed.is_empty()).then_some(trimmed);
            }
            total = total.saturating_sub(before.saturating_sub(node_text_bytes(node)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay_topology::WorkflowNodeV1;

    fn sample_node(
        id: &str,
        rounds: Vec<&str>,
        concl: Option<&str>,
        bullets: Vec<&str>,
    ) -> WorkflowNodeV1 {
        WorkflowNodeV1 {
            node_id: id.to_string(),
            step_number: 1,
            kind: "relay_bot".to_string(),
            role: "developer".to_string(),
            title: "dev".to_string(),
            subtitle: String::new(),
            state: "completed".to_string(),
            status_color: "green".to_string(),
            is_current: false,
            badge_text: "已完成".to_string(),
            badge_tone: "success".to_string(),
            default_expanded: false,
            started_at_ms: 1,
            ended_at_ms: Some(2),
            duration_ms: Some(1),
            progress_rounds: rounds
                .into_iter()
                .enumerate()
                .map(|(i, t)| ProgressRoundV1 {
                    id: format!("r{i}"),
                    text: t.to_string(),
                    tool_summary: None,
                    is_latest: true,
                })
                .collect(),
            conclusion: concl.map(str::to_string),
            diff_stats: None,
            summary_bullets: bullets.into_iter().map(str::to_string).collect(),
            jump_target: None,
        }
    }

    #[test]
    fn budget_handles_odd_over_short_text_no_expand_and_hard_postcondition() {
        // 1) Odd `over` on mirrored single-round node + <128B short node must NEVER expand
        let s300 = "a".repeat(300);
        let short_txt = "short-40-bytes-text-should-never-expand!";
        let mut nodes = vec![
            sample_node("n-short", vec![short_txt], Some(short_txt), vec![]),
            sample_node("n-mirrored", vec![&s300], Some(&s300), vec![]),
        ];
        // Total = 80 + 600 = 680; max = 579 -> odd over = 101 -> div_ceil(2) = 51 -> both drop 51 -> total = 578 <= 579
        enforce_snapshot_rounds_budget(&mut nodes, 579);
        assert_eq!(nodes[0].progress_rounds[0].text, short_txt);
        assert_eq!(nodes[0].conclusion.as_deref(), Some(short_txt));
        let total: usize = nodes.iter().map(node_text_bytes).sum();
        assert!(total <= 579, "odd over must converge <= 579, got {total}");

        // 2) Extreme multi-node fallback > soft floor triggers Pass 4 hard cap while keeping newest frontier conclusion
        let mut many: Vec<WorkflowNodeV1> = (0..40)
            .map(|i| {
                let txt = format!("节点{i:02}：{}", "长文本验证硬上限兜底。".repeat(6));
                sample_node(&format!("n-{i}"), vec![], Some(&txt), vec![&txt])
            })
            .collect();
        enforce_snapshot_rounds_budget(&mut many, 1_000);
        let hard_total: usize = many.iter().map(node_text_bytes).sum();
        assert!(hard_total <= 1_000, "Pass 4 hard cap failed: {hard_total}");
        assert_eq!(many.len(), 40);
        assert!(
            many.last()
                .unwrap()
                .conclusion
                .as_deref()
                .is_some_and(|c| c.contains("节点39"))
        );
    }
}
