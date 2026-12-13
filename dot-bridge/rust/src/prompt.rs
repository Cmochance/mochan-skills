//! Short prompt rendering with locked comment/doc/worktree references and 1536-byte hard cap.

use serde_json::{Value, json};

use crate::BridgeError;
use crate::config::{BridgeConfig, LOCKED_SUBAGENT_MODEL};
use crate::scanner::scan_secrets;

#[derive(Debug, Clone)]
pub struct PromptInput {
    pub task_id: String,
    pub issue_identifier: String,
    pub project: String,
    pub target_comment_id: String,
    pub target_comment_url: String,
    pub plan_doc_path: String,
    pub plan_docs_root: String,
    pub worktree_path: String,
    pub expected_branch: String,
}

#[derive(Debug, Clone)]
pub struct RenderedPrompt {
    pub text: String,
    pub bytes: usize,
    pub max_prompt_bytes: usize,
    pub requested_subagent_model: String,
    pub self_reported_only: bool,
}

impl RenderedPrompt {
    pub fn to_json(&self) -> Value {
        json!({
            "rendered_prompt": self.text,
            "bytes": self.bytes,
            "max_prompt_bytes": self.max_prompt_bytes,
            "requested_subagent_model": self.requested_subagent_model,
            "self_reported_only": self.self_reported_only,
        })
    }
}

pub fn task_start_anchor(task_id: &str) -> String {
    format!("[ORCA-DOT-TASK:{task_id}]")
}

pub fn task_end_anchor(task_id: &str) -> String {
    format!("[END-ORCA-DOT-TASK:{task_id}]")
}

fn check_no_secrets(fields: &[(&str, &str)]) -> Result<(), BridgeError> {
    for &(name, val) in fields {
        let findings = scan_secrets(val);
        if let Some(first) = findings.first() {
            return Err(BridgeError::new(
                "PROMPT_SECRET_DETECTED",
                3,
                format!(
                    "potential secret detected in field '{name}' ({}: {}, preview={})",
                    first.rule_id, first.label, first.redacted_preview
                ),
            ));
        }
    }
    Ok(())
}

pub fn render_short_prompt(
    cfg: &BridgeConfig,
    input: &PromptInput,
) -> Result<RenderedPrompt, BridgeError> {
    cfg.validate()?;

    if input.task_id.trim().is_empty()
        || !input
            .task_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(BridgeError::new(
            "INVALID_TASK_ID",
            2,
            "task_id must contain only ASCII alphanumerics, '-' or '_'",
        ));
    }

    let fields = [
        ("task_id", input.task_id.as_str()),
        ("issue", input.issue_identifier.as_str()),
        ("project", input.project.as_str()),
        ("comment_id", input.target_comment_id.as_str()),
        ("comment_url", input.target_comment_url.as_str()),
        ("plan_doc_path", input.plan_doc_path.as_str()),
        ("plan_docs_root", input.plan_docs_root.as_str()),
        ("worktree_path", input.worktree_path.as_str()),
        ("branch", input.expected_branch.as_str()),
    ];
    for &(name, val) in &fields {
        if val.chars().any(char::is_control) {
            return Err(BridgeError::new(
                "INVALID_ARGUMENT",
                2,
                format!("field '{name}' contains control characters"),
            ));
        }
    }
    check_no_secrets(&fields)?;

    let root_trimmed = input.plan_docs_root.trim_end_matches('/');
    let archive_dir = format!(
        "{root_trimmed}/{}/{}/",
        input.project, input.issue_identifier
    );
    let start_anchor = task_start_anchor(&input.task_id);
    let end_anchor = task_end_anchor(&input.task_id);

    let text = format!(
        "{start_anchor}\n\
请读取 {issue} 锁定评论 {curl} (UUID {cid}) 与本地文档 {doc}，在隔离 worktree {wt} (分支 {br}) 按规范执行。\n\
硬性要求：实现过程必须调用你自己的子代理完成编程，严禁你自己直接完成，且子代理模型必须选择 {model}。\n\
完成后：1) 报告归档至 {arch}；2) 用 linear-idx doc create --issue {issue} --link-attachment 建独立 Document；3) 在 {issue} 发 ≤1,500 字总结评论（附 Document 完整链接与 slugId，及 [task_id: {tid}] 与 [status: completed]；阻塞带 [task_id: {tid}] 与 [status: blocked]）；4) 本对话最终回复首行必须以纯文本（勿加反引号）开头写出 [task_id: {tid}] [status: completed] [slugId: <12位hex>]（阻塞写 [task_id: {tid}] [status: blocked]）。\n\
{end_anchor}",
        issue = input.issue_identifier,
        curl = input.target_comment_url,
        cid = input.target_comment_id,
        doc = input.plan_doc_path,
        wt = input.worktree_path,
        br = input.expected_branch,
        model = LOCKED_SUBAGENT_MODEL,
        arch = archive_dir,
        tid = input.task_id,
    );

    let bytes = text.len();
    if bytes > cfg.max_prompt_bytes {
        return Err(BridgeError::new(
            "PROMPT_TOO_LONG",
            3,
            format!(
                "rendered prompt is {bytes} bytes, exceeding max_prompt_bytes {}",
                cfg.max_prompt_bytes
            ),
        )
        .with_details(json!({
            "bytes": bytes,
            "max_prompt_bytes": cfg.max_prompt_bytes,
            "requested_subagent_model": LOCKED_SUBAGENT_MODEL,
            "self_reported_only": true,
        })));
    }

    Ok(RenderedPrompt {
        text,
        bytes,
        max_prompt_bytes: cfg.max_prompt_bytes,
        requested_subagent_model: LOCKED_SUBAGENT_MODEL.to_string(),
        self_reported_only: true,
    })
}

pub fn cli_help_text(version: &str) -> String {
    format!(
        "dot-bridge {version} — Orca to OpenAI Dot bridge CLI\n\n\
Usage:\n  \
dot-bridge prompt --task-id <id> --issue <ID> --project <name> --comment-id <uuid> --comment-url <url> --plan-doc <path> --worktree <dir> --branch <br>\n  \
dot-bridge dispatch --issue <ID> --project <name> --plan-doc <path> (-C <wt> | --repo <dir> --branch <br>) [--comment-id <ref>] [--task-id <id>] [--wait]\n  \
dot-bridge wait --task-id <id> [--timeout <secs>]\n  \
dot-bridge status --task-id <id>\n  \
dot-bridge verify (--task-id <id> | -C <wt> [--base <ref>])\n  \
dot-bridge doctor [--json]\n  \
dot-bridge render-bot-soul\n"
    )
}

pub fn render_bot_soul_template() -> String {
    format!(
        "# Dot Relay Bot (`bot:Dot`)\n\n\
## Role\n\
Orchestrate coding tasks delegated from Orca to OpenAI Dot via `dot-bridge`, without editing target repositories directly.\n\n\
## Workflow\n\
1. Prepare or confirm an isolated linked git worktree (`-C <worktree_path>`, non-default branch) and locate the approved plan document under `<plan_docs_root>/<project>/<ISSUE>/`.\n\
2. Dispatch a locked short prompt (`<= 1536` bytes) via `dot-bridge dispatch` specifying `--issue`, `--project`, `--plan-doc`, and `-C <worktree_path>` (optional `--comment-id`).\n\
   - Every prompt mandates that Dot must delegate implementation to its own subagents using the exact model `{LOCKED_SUBAGENT_MODEL}` (never coding directly in the main thread).\n\
3. Wait and verify convergence via `dot-bridge wait --task-id <task_id>` (exit `5` means still in progress; rerun `dot-bridge wait --task-id <task_id>` to resume until the persisted deadline, after which pass `--timeout <secs>` to open a new wait window).\n\
4. On exit `0`, reply to the initiating Orca session via `orca orchestration reply` with the verified Linear comment, mounted Document `slugId`, archive path, and local round commits.\n\
5. On exit `1` (`DOT_TASK_BLOCKED` or verification failure), report the exact error code and preserved context without mutating the worktree.\n\n\
## Never\n\
- Never edit target repository files directly or bypass `dot-bridge`.\n\
- Never push branches, open/merge PRs, or expose secrets/local paths in public artifacts.\n"
    )
}

pub fn is_valid_slug_id(s: &str) -> bool {
    (8..=32).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

const ASCII_NEG_CUES: [&str; 6] = ["not", "never", "isn't", "isnt", "pending", "without"];
const CJK_NEG_CUES: [&str; 8] = ["尚未", "未", "不要", "禁止", "并非", "不是", "还没", "没有"];

fn is_negated_context(text: &str, marker_start: usize) -> bool {
    let head = &text[..marker_start];
    let cut = head
        .char_indices()
        .rev()
        .find(|&(_, c)| {
            matches!(
                c,
                '\n' | '.' | '!' | '?' | ';' | ']' | '。' | '！' | '？' | '；'
            )
        })
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    let low = head[cut..].to_lowercase();
    let mut clause: &str = low.trim_end_matches(|c: char| {
        c.is_whitespace() || matches!(c, ':' | '：' | '-' | ',' | '，' | '`' | '*')
    });
    if let Some(s) = clause.strip_suffix("yet")
        && s.chars().next_back().is_none_or(char::is_whitespace)
    {
        clause = s.trim_end();
    }
    let ascii_hit = ASCII_NEG_CUES.iter().any(|cue| {
        clause.strip_suffix(cue).is_some_and(|p| {
            p.chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric())
        })
    });
    ascii_hit || CJK_NEG_CUES.iter().any(|cue| clause.ends_with(cue))
}

pub fn extract_bracket_markers(text: &str, key_lower: &str) -> Vec<(String, bool)> {
    let mut results = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'['
            && let Some(rel_end) = text[i + 1..].find(']')
        {
            let inner = &text[i + 1..i + 1 + rel_end];
            if let Some(nested) = inner.rfind('[') {
                i = i + 1 + nested;
                continue;
            }
            if let Some((k, v)) = inner.split_once(':')
                && k.trim().eq_ignore_ascii_case(key_lower)
            {
                results.push((v.trim().to_string(), is_negated_context(text, i)));
            }
            i += rel_end + 2;
            continue;
        }
        i += 1;
    }
    results
}

pub fn has_exact_task_id(text: &str, task_id: &str) -> bool {
    extract_bracket_markers(text, "task_id")
        .iter()
        .any(|(v, _)| v == task_id)
}

pub fn has_status_marker(text: &str, expected: &str) -> bool {
    extract_bracket_markers(text, "status")
        .iter()
        .any(|(v, neg)| !*neg && v.eq_ignore_ascii_case(expected))
}

pub fn extract_doc_slug_ids(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut push = |cand: &str| {
        if is_valid_slug_id(cand) && !found.iter().any(|x| x == cand) {
            found.push(cand.to_string());
        }
    };
    let mut cur = 0;
    while let Some(pos) = text[cur..].find("https://linear.app/") {
        let abs = cur + pos;
        let end = text[abs..]
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | '>' | '"' | '\'' | '`'))
            .map(|r| abs + r)
            .unwrap_or(text.len());
        if let Some((_, after)) = text[abs..end].split_once("/document/") {
            let cleaned = after
                .split(['#', '?'])
                .next()
                .unwrap_or("")
                .trim_matches('/');
            let seg = cleaned.rsplit('/').next().unwrap_or("");
            push(seg.rsplit('-').next().unwrap_or(seg));
        }
        cur = end;
    }
    for (v, neg) in extract_bracket_markers(text, "slugid") {
        if !neg {
            push(&v);
        }
    }
    let lower = text.to_ascii_lowercase();
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find("slugid:") {
        let key_at = pos + rel;
        let abs = key_at + 7;
        pos = abs;
        if text[..key_at].trim_end_matches([' ', '\t']).ends_with('[') {
            continue;
        }
        if is_negated_context(text, key_at) {
            continue;
        }
        let tok: String = text[abs..]
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect();
        push(&tok);
    }
    found
}

pub fn contains_positive_slug(text: &str, slug: &str) -> bool {
    if slug.is_empty() {
        return false;
    }
    let (bytes, lower) = (text.as_bytes(), text.to_ascii_lowercase());
    let mut start = 0;
    while let Some(rel) = text[start..].find(slug) {
        let abs = start + rel;
        let end = abs + slug.len();
        start = abs + 1;
        let left_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if !(left_ok && right_ok) {
            continue;
        }
        let pre = lower[..abs].trim_end();
        let anchor = pre
            .strip_suffix("slugid:")
            .map(|p| {
                let p = p.trim_end();
                p.strip_suffix('[')
                    .or_else(|| p.strip_suffix('`'))
                    .unwrap_or(p)
                    .len()
            })
            .unwrap_or(abs);
        if !is_negated_context(text, anchor) {
            return true;
        }
    }
    false
}

pub fn contains_token_boundary(haystack: &str, token: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(token) {
        let abs = start + rel;
        let end = abs + token.len();
        let left_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}
