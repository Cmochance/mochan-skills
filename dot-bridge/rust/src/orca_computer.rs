//! `orca computer` UI driver for ChatGPT.app Dot window delivery and turn-scoped reply reading.

use std::time::Duration;

use serde_json::Value;

use crate::ax_tree::{deliver_prompt_to_dot_ax, read_turn_dot_reply_once_ax, select_dot_window_ax};
use crate::config::BridgeConfig;
use crate::prompt::{task_end_anchor, task_start_anchor};
use crate::{BridgeError, ExternalRunner, normalize_text, run_json_cmd};

const UI_TIMEOUT: Duration = Duration::from_secs(30);
const AX_ROLES_CSV: &str = "standard window|window|dialog|sheet|popover|container|group|\
scroll area|html|web area|toolbar|tab group|tab|splitter|split group|content list|list|outline|\
table|row|column|cell|text entry area|text area|textarea|text field|textfield|search field|\
combo box|editable|statictext|static text|text|heading|link|button|pop up button|menu button|\
radio button|checkbox|check box|switch|toggle|menu|image|slider|progress indicator|generic|\
region|article|main|navigation|form|unknown";
const COMPOSER_ROLES_CSV: &str = "text entry area|text area|textarea|text field|textfield|editable";
const PLACEHOLDERS_CSV: &str = "|发送消息|消息|消息 发送消息|send a message|message|\
message send a message|ask anything|ask dot|message dot";

fn ui_err(code: &'static str, msg: impl Into<String>) -> BridgeError {
    BridgeError::new(code, 4, msg)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnReplyPoll {
    NotFound,
    Generating,
    Truncated,
    Ready(String),
}

struct TreeLine {
    indent: usize,
    index: Option<u64>,
    role_rest: String,
    raw: String,
}

struct AppStateSnap {
    tree_text: String,
    truncated: bool,
    disabled_indexes: Vec<u64>,
}

fn orca_ui(
    runner: &dyn ExternalRunner,
    cfg: &BridgeConfig,
    sub: &str,
    wid: Option<&str>,
    extra: &[&str],
    stdin_bytes: Option<&[u8]>,
) -> Result<Value, BridgeError> {
    let mut args: Vec<String> = ["computer", sub, "--app", &cfg.chat_app]
        .into_iter()
        .map(String::from)
        .collect();
    if let Some(w) = wid {
        args.extend(["--window-id".into(), w.into()]);
    }
    args.extend(extra.iter().map(|s| (*s).to_string()));
    args.push("--json".into());
    let bin = &cfg.orca_bin;
    run_json_cmd(
        runner,
        bin,
        &args,
        stdin_bytes,
        UI_TIMEOUT,
        "ORCA_COMPUTER_ERROR",
        4,
    )
}

pub fn select_dot_window(
    runner: &dyn ExternalRunner,
    cfg: &BridgeConfig,
) -> Result<String, BridgeError> {
    if let Some(ax) = runner.ax_backend() {
        return select_dot_window_ax(ax, runner, cfg);
    }
    let val = orca_ui(runner, cfg, "list-windows", None, &[], None)?;
    let windows = val
        .pointer("/result/windows")
        .and_then(Value::as_array)
        .ok_or_else(|| ui_err("DOT_WINDOW_NOT_FOUND", "no windows array"))?;
    let needle = cfg.dot_window_title.to_ascii_lowercase();
    let mut matches = Vec::new();
    for w in windows {
        let title = w.get("title").and_then(Value::as_str).unwrap_or_default();
        let min = w
            .get("isMinimized")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let id = match w.get("id") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        };
        if !min
            && !id.is_empty()
            && !id.eq_ignore_ascii_case("none")
            && title.to_ascii_lowercase().contains(&needle)
        {
            matches.push(id);
        }
    }
    match matches.len() {
        0 => Err(ui_err(
            "DOT_WINDOW_NOT_FOUND",
            "no visible Dot window found",
        )),
        1 => Ok(matches.remove(0)),
        n => Err(ui_err(
            "DOT_WINDOW_AMBIGUOUS",
            format!("found {n} matching windows"),
        )),
    }
}

fn get_app_state(
    runner: &dyn ExternalRunner,
    cfg: &BridgeConfig,
    wid: &str,
    element_index: Option<u64>,
) -> Result<AppStateSnap, BridgeError> {
    let idx_s = element_index.map(|i| i.to_string());
    let mut extra = vec!["--no-screenshot"];
    if let Some(ref s) = idx_s {
        extra.extend(["--element-index", s.as_str()]);
    }
    let val = orca_ui(runner, cfg, "get-app-state", Some(wid), &extra, None)?;
    let snap = val
        .pointer("/result/snapshot")
        .ok_or_else(|| ui_err("ORCA_COMPUTER_ERROR", "missing result.snapshot"))?;
    let disabled_indexes = snap
        .get("disabledElementIndexes")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default();
    let tree_text = snap
        .get("treeText")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .into();
    let truncated = snap
        .pointer("/truncation/truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(AppStateSnap {
        tree_text,
        truncated,
        disabled_indexes,
    })
}

fn has_role_prefix(rl: &str, roles_csv: &str) -> Option<usize> {
    roles_csv
        .split('|')
        .find(|&p| {
            rl == p
                || rl
                    .strip_prefix(p)
                    .is_some_and(|s| s.starts_with(' ') || s.starts_with('(') || s.starts_with(','))
        })
        .map(str::len)
}

fn is_meta_banner_line(t: &str) -> bool {
    [
        "App=",
        "Window:",
        "Showing element ",
        "No UI element ",
        "No elements match ",
    ]
    .iter()
    .any(|p| t.starts_with(p))
        || t.split_once(" of ").is_some_and(|(a, b)| {
            !a.is_empty() && a.bytes().all(|c| c.is_ascii_digit()) && b.contains(" elements match")
        })
}

fn parse_indexed_node(t: &str) -> Option<(u64, &str)> {
    if let Some((num, rest)) = t.strip_prefix('[').and_then(|r| r.split_once(']'))
        && let Ok(idx) = num.parse::<u64>()
    {
        return Some((idx, rest.trim_start()));
    }
    let (num, rest) = t.split_once(' ')?;
    let idx = num.parse::<u64>().ok()?;
    let role_rest = rest.trim_start();
    let is_role = has_role_prefix(&role_rest.to_ascii_lowercase(), AX_ROLES_CSV).is_some();
    (!rest.starts_with("of ") && is_role).then_some((idx, role_rest))
}

fn parse_tree_lines(tree_text: &str) -> Vec<TreeLine> {
    let (mut out, mut blanks) = (Vec::<TreeLine>::new(), 0usize);
    for line in tree_text.lines() {
        let indent = line
            .bytes()
            .take_while(|&b| b == b' ' || b == b'\t')
            .count();
        let trimmed = &line[indent..];
        if trimmed.is_empty() {
            blanks += 1;
        } else if is_meta_banner_line(trimmed) {
            blanks = 0;
        } else if let Some((idx, role_rest)) = parse_indexed_node(trimmed) {
            blanks = 0;
            out.push(TreeLine {
                indent,
                index: Some(idx),
                role_rest: role_rest.into(),
                raw: line.into(),
            });
        } else if indent == 0 && trimmed.to_ascii_lowercase().starts_with("window ") {
            blanks = 0;
            out.push(TreeLine {
                indent,
                index: None,
                role_rest: trimmed.into(),
                raw: line.into(),
            });
        } else if let Some(prev) = out.last_mut() {
            let sep = "\n".repeat(blanks + 1);
            blanks = 0;
            prev.role_rest.push_str(&sep);
            prev.role_rest.push_str(line);
            prev.raw.push_str(&sep);
            prev.raw.push_str(line);
        } else {
            blanks = 0;
        }
    }
    out
}

fn decode_quoted_at(s: &str, start: usize) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
        } else if bytes[i] == b'"' {
            let dec = serde_json::from_str::<String>(&s[start..=i])
                .unwrap_or_else(|_| s[start + 1..i].replace("\\n", "\n"));
            return Some((dec, i + 1));
        } else {
            i += 1;
        }
    }
    None
}

fn extract_all_quoted(text: &str) -> Vec<String> {
    let (mut out, mut i, bytes) = (Vec::new(), 0, text.as_bytes());
    while i < bytes.len() {
        if bytes[i] == b'"'
            && let Some((s, next)) = decode_quoted_at(text, i)
        {
            out.push(s);
            i = next;
        } else {
            i += 1;
        }
    }
    out
}

fn strip_paren_flags(mut s: &str) -> &str {
    while let Some((_, after)) = s
        .trim_start()
        .strip_prefix('(')
        .and_then(|r| r.split_once(')'))
    {
        s = after;
    }
    s.trim_start()
}

fn unquote_or_trim(s: &str) -> String {
    let t = s.trim();
    decode_quoted_at(t, 0).map_or_else(|| t.to_string(), |(q, _)| q)
}

fn is_node_disabled(l: &TreeLine, disabled: &[u64]) -> bool {
    let low = l.raw.to_ascii_lowercase();
    l.index.is_some_and(|i| disabled.contains(&i))
        || low.contains("(disabled)")
        || low.ends_with(" disabled")
        || low.contains(" disabled ")
}

fn is_dot_window(lines: &[TreeLine], cfg: &BridgeConfig) -> bool {
    let is_codex = |l: &TreeLine| {
        l.raw.contains("当前模式：Codex")
            || l.raw.to_ascii_lowercase().contains("current mode: codex")
    };
    if lines.iter().any(is_codex) {
        return false;
    }
    let needle = cfg.dot_window_title.to_ascii_lowercase();
    lines.iter().any(|l| {
        let rl = l.role_rest.to_ascii_lowercase();
        (rl.starts_with("window ") || rl.starts_with("standard window ")) && rl.contains(&needle)
    })
}

fn button_label(l: &TreeLine) -> Option<String> {
    let (rr, rl) = (l.role_rest.trim(), l.role_rest.trim().to_ascii_lowercase());
    let after = if rl == "button" {
        ""
    } else if rl.starts_with("button ") || rl.starts_with("button(") {
        &rr[6..]
    } else {
        return None;
    };
    let clean = strip_paren_flags(after);
    let clean = clean
        .strip_suffix(" disabled")
        .or_else(|| clean.strip_suffix(" DISABLED"))
        .unwrap_or(clean);
    Some(unquote_or_trim(clean))
}

fn find_send_button(lines: &[TreeLine], disabled: &[u64]) -> Option<(u64, bool)> {
    lines.iter().find_map(|l| {
        let idx = l.index?;
        let low = button_label(l)?.to_ascii_lowercase();
        let is_send = "send|send message|发送|发送消息|发送提示"
            .split('|')
            .any(|p| p == low);
        is_send.then(|| (idx, is_node_disabled(l, disabled)))
    })
}

pub(crate) fn is_typing_indicator_label(raw_label: &str) -> bool {
    let trimmed = raw_label.trim().trim_end_matches(['.', '…', '。']).trim();
    trimmed == "dot 正在输入" || trimmed.eq_ignore_ascii_case("dot is typing")
}

fn has_active_stop_button(lines: &[TreeLine], disabled: &[u64]) -> bool {
    lines.iter().any(|l| {
        if is_node_disabled(l, disabled) {
            return false;
        }
        if extract_text_node_value(l).is_some_and(|v| is_typing_indicator_label(&v))
            || container_label(l).is_some_and(|v| is_typing_indicator_label(&v))
            || button_label(l).is_some_and(|v| is_typing_indicator_label(&v))
        {
            return true;
        }
        button_label(l).is_some_and(|lbl| {
            let low = lbl.to_ascii_lowercase();
            "stop|stop generating|stop streaming|停止|停止生成"
                .split('|')
                .any(|p| p == low)
        })
    })
}

pub(crate) fn rejoin_split_brackets(parts: &[String]) -> String {
    let mut out = String::new();
    let mut unclosed_bracket = false;
    for p in parts {
        if !out.is_empty() && !unclosed_bracket {
            out.push('\n');
        }
        out.push_str(p);
        for ch in p.chars() {
            match ch {
                '[' => unclosed_bracket = true,
                ']' | '\n' => unclosed_bracket = false,
                _ => {}
            }
        }
    }
    out
}

fn extract_text_node_value(l: &TreeLine) -> Option<String> {
    let (rr, rl) = (l.role_rest.as_str(), l.role_rest.to_ascii_lowercase());
    if has_role_prefix(&rl, COMPOSER_ROLES_CSV).is_some() {
        return None;
    }
    let payload = if let Some(plen) = has_role_prefix(&rl, "static text|statictext|text") {
        rr[plen..].strip_prefix(' ').unwrap_or(&rr[plen..])
    } else {
        let idx = rl.find(", text:")?;
        rr[idx + 7..].trim_start()
    };
    Some(if payload.trim_start().starts_with('"') {
        extract_all_quoted(payload).join("\n")
    } else {
        payload.to_string()
    })
}

pub(crate) fn normalize_ws_tokens(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn is_known_placeholder(s: &str) -> bool {
    let low = s.trim().to_ascii_lowercase();
    PLACEHOLDERS_CSV.split('|').any(|p| p == low)
}

fn find_composer(lines: &[TreeLine], disabled: &[u64]) -> Option<(u64, String)> {
    let (pos, idx, plen) = lines.iter().enumerate().find_map(|(i, l)| {
        Some((
            i,
            l.index?,
            has_role_prefix(&l.role_rest.to_ascii_lowercase(), COMPOSER_ROLES_CSV)?,
        ))
    })?;
    let c_line = &lines[pos];
    let mut val = if let Some(p) = c_line.raw.find("value=\"") {
        decode_quoted_at(&c_line.raw, p + 6)
            .map(|(s, _)| s)
            .unwrap_or_default()
    } else {
        let children: Vec<String> = lines[pos + 1..]
            .iter()
            .take_while(|l| l.indent > c_line.indent)
            .filter_map(extract_text_node_value)
            .collect();
        if !children.is_empty() {
            children.join("\n")
        } else {
            let tail = strip_paren_flags(&c_line.role_rest[plen..]);
            let tail = tail
                .strip_prefix("消息 ")
                .or_else(|| tail.strip_prefix("Message "))
                .unwrap_or(tail);
            unquote_or_trim(tail)
        }
    };
    if find_send_button(lines, disabled).is_none_or(|(_, dis)| dis) && is_known_placeholder(&val) {
        val.clear();
    }
    Some((idx, val))
}

fn collect_composer_text(snap: &AppStateSnap) -> String {
    let lines = parse_tree_lines(&snap.tree_text);
    if let Some((_, v)) = find_composer(&lines, &snap.disabled_indexes) {
        return v;
    }
    let texts: Vec<String> = lines
        .iter()
        .filter_map(extract_text_node_value)
        .filter(|s| !is_known_placeholder(s))
        .collect();
    if texts.is_empty() {
        extract_all_quoted(&snap.tree_text).join("\n")
    } else {
        texts.join("\n")
    }
}

fn container_label(l: &TreeLine) -> Option<String> {
    let (rr, rl) = (l.role_rest.trim(), l.role_rest.trim().to_ascii_lowercase());
    if rl == "container" {
        Some(String::new())
    } else if rl.starts_with("container ") {
        Some(unquote_or_trim(&rr[9..]))
    } else {
        None
    }
}

fn is_user_container(l: &TreeLine) -> bool {
    container_label(l).is_some_and(|s| s == "你" || s.eq_ignore_ascii_case("you"))
}

fn is_dot_container(l: &TreeLine) -> bool {
    container_label(l).is_some_and(|s| s.eq_ignore_ascii_case("dot"))
}

fn find_conversation_container(lines: &[TreeLine]) -> Option<u64> {
    lines.iter().find_map(|l| {
        let lbl = container_label(l)?;
        let hit = lbl == "对话"
            || lbl.eq_ignore_ascii_case("conversation")
            || lbl.eq_ignore_ascii_case("messages");
        hit.then_some(l.index?)
    })
}

fn subtree_text(lines: &[TreeLine], start: usize) -> String {
    let (base, mut parts) = (lines[start].indent, Vec::new());
    for (off, l) in lines[start..].iter().enumerate() {
        if off > 0 && l.indent <= base {
            break;
        }
        if let Some(t) = extract_text_node_value(l) {
            parts.push(t);
        } else if off > 0 {
            parts.extend(extract_all_quoted(&l.raw));
        }
    }
    rejoin_split_brackets(&parts)
}

fn find_user_turn_pos(lines: &[TreeLine], task_id: &str) -> Option<usize> {
    let (start_a, end_a) = (task_start_anchor(task_id), task_end_anchor(task_id));
    lines
        .iter()
        .enumerate()
        .filter(|(i, l)| {
            is_user_container(l) && {
                let txt = subtree_text(lines, *i);
                txt.contains(&start_a) && (txt.contains(&end_a) || txt.trim_end().ends_with("..."))
            }
        })
        .map(|(i, _)| i)
        .next_back()
}

pub fn deliver_prompt_to_dot(
    runner: &dyn ExternalRunner,
    cfg: &BridgeConfig,
    wid: &str,
    task_id: &str,
    rendered_prompt: &str,
) -> Result<(), BridgeError> {
    if let Some(ax) = runner.ax_backend() {
        return deliver_prompt_to_dot_ax(ax, runner, cfg, wid, task_id, rendered_prompt);
    }
    let init_snap = get_app_state(runner, cfg, wid, None)?;
    let init_lines = parse_tree_lines(&init_snap.tree_text);
    if !is_dot_window(&init_lines, cfg) {
        return Err(ui_err(
            "DOT_WINDOW_MISMATCH",
            "window is not an active Dot chat",
        ));
    }
    let (composer_idx, existing) = find_composer(&init_lines, &init_snap.disabled_indexes)
        .ok_or_else(|| ui_err("DOT_COMPOSER_NOT_FOUND", "Dot composer not found"))?;
    if !existing.trim().is_empty() {
        return Err(ui_err(
            "DOT_DRAFT_NOT_EMPTY",
            "refusing to overwrite existing draft",
        ));
    }

    let idx_s = composer_idx.to_string();
    let set_args = [
        "--element-index",
        &idx_s,
        "--value-stdin",
        "--no-screenshot",
    ];
    orca_ui(
        runner,
        cfg,
        "set-value",
        Some(wid),
        &set_args,
        Some(rendered_prompt.as_bytes()),
    )?;

    let mut verify_snap = get_app_state(runner, cfg, wid, Some(composer_idx))?;
    if verify_snap.truncated {
        return Err(ui_err(
            "DOT_COMPOSER_VERIFY_FAILED",
            "composer subtree truncated",
        ));
    }
    let expected = normalize_ws_tokens(rendered_prompt);
    let mut actual = normalize_ws_tokens(&collect_composer_text(&verify_snap));

    if actual.is_empty() {
        let ref_snap = get_app_state(runner, cfg, wid, None)?;
        let ref_lines = parse_tree_lines(&ref_snap.tree_text);
        let (new_idx, ref_val) = find_composer(&ref_lines, &ref_snap.disabled_indexes)
            .ok_or_else(|| ui_err("DOT_COMPOSER_VERIFY_FAILED", "composer lost"))?;
        if !ref_val.trim().is_empty() {
            return Err(ui_err(
                "DOT_PARTIAL_WRITE",
                "composer unexpectedly non-empty",
            ));
        }
        let n_s = new_idx.to_string();
        let type_args = ["--element-index", &n_s, "--text-stdin", "--no-screenshot"];
        orca_ui(
            runner,
            cfg,
            "type-text",
            Some(wid),
            &type_args,
            Some(rendered_prompt.as_bytes()),
        )?;
        verify_snap = get_app_state(runner, cfg, wid, Some(new_idx))?;
        if verify_snap.truncated {
            return Err(ui_err(
                "DOT_COMPOSER_VERIFY_FAILED",
                "fallback subtree truncated",
            ));
        }
        actual = normalize_ws_tokens(&collect_composer_text(&verify_snap));
    }
    if actual != expected {
        let msg = format!(
            "composer text mismatch ({} vs {} bytes); zero clicks",
            actual.len(),
            expected.len()
        );
        return Err(ui_err("DOT_COMPOSER_VERIFY_FAILED", msg));
    }

    let pre_snap = get_app_state(runner, cfg, wid, None)?;
    let pre_lines = parse_tree_lines(&pre_snap.tree_text);
    if !is_dot_window(&pre_lines, cfg) {
        return Err(ui_err(
            "DOT_COMPOSER_VERIFY_FAILED",
            "window switched before send",
        ));
    }
    let (send_idx, disabled) = find_send_button(&pre_lines, &pre_snap.disabled_indexes)
        .ok_or_else(|| ui_err("DOT_COMPOSER_VERIFY_FAILED", "Send button not found"))?;
    if disabled {
        return Err(ui_err("DOT_COMPOSER_VERIFY_FAILED", "Send button disabled"));
    }

    let s_str = send_idx.to_string();
    orca_ui(
        runner,
        cfg,
        "click",
        Some(wid),
        &["--element-index", &s_str, "--no-screenshot"],
        None,
    )?;

    let post = get_app_state(runner, cfg, wid, None)?;
    let post_lines = parse_tree_lines(&post.tree_text);
    if find_user_turn_pos(&post_lines, task_id).is_some() {
        return Ok(());
    }
    if post.truncated
        && let Some(conv_idx) = find_conversation_container(&post_lines)
    {
        let conv = get_app_state(runner, cfg, wid, Some(conv_idx))?;
        if find_user_turn_pos(&parse_tree_lines(&conv.tree_text), task_id).is_some() {
            return Ok(());
        }
    }
    Err(ui_err(
        "DOT_DELIVERY_UNCERTAIN",
        "anchors missing after Send; zero auto-resend",
    ))
}

pub fn read_turn_dot_reply_once(
    runner: &dyn ExternalRunner,
    cfg: &BridgeConfig,
    wid: &str,
    task_id: &str,
) -> Result<TurnReplyPoll, BridgeError> {
    if let Some(ax) = runner.ax_backend() {
        return read_turn_dot_reply_once_ax(ax, runner, cfg, wid, task_id);
    }
    let root = get_app_state(runner, cfg, wid, None)?;
    let mut lines = parse_tree_lines(&root.tree_text);
    if has_active_stop_button(&lines, &root.disabled_indexes) {
        return Ok(TurnReplyPoll::Generating);
    }
    let mut u_pos = find_user_turn_pos(&lines, task_id);
    if u_pos.is_none()
        && root.truncated
        && let Some(conv_idx) = find_conversation_container(&lines)
    {
        let conv = get_app_state(runner, cfg, wid, Some(conv_idx))?;
        lines = parse_tree_lines(&conv.tree_text);
        u_pos = find_user_turn_pos(&lines, task_id);
    }
    let Some(u_idx) = u_pos else {
        return Ok(TurnReplyPoll::NotFound);
    };
    let u_indent = lines[u_idx].indent;

    let mut i = u_idx + 1;
    while i < lines.len() && lines[i].indent > u_indent {
        i += 1;
    }
    let mut dot_nodes = Vec::new();
    while i < lines.len() && lines[i].indent >= u_indent {
        if is_user_container(&lines[i]) && lines[i].indent == u_indent {
            break;
        }
        if is_dot_container(&lines[i])
            && lines[i].indent == u_indent
            && let Some(idx) = lines[i].index
        {
            dot_nodes.push(idx);
        }
        i += 1;
    }
    if dot_nodes.is_empty() {
        return Ok(TurnReplyPoll::NotFound);
    }

    let mut bubble_texts = Vec::new();
    let last_pos = dot_nodes.len() - 1;
    for (pos, dot_idx) in dot_nodes.into_iter().enumerate() {
        let detail = get_app_state(runner, cfg, wid, Some(dot_idx))?;
        if detail.truncated {
            if pos == last_pos {
                return Ok(TurnReplyPoll::Truncated);
            }
            continue;
        }
        let detail_lines = parse_tree_lines(&detail.tree_text);
        let mut chunks: Vec<String> = detail_lines
            .iter()
            .filter(|l| !is_dot_container(l))
            .filter_map(extract_text_node_value)
            .collect();
        if chunks.is_empty() {
            chunks = detail_lines
                .into_iter()
                .filter(|l| !is_dot_container(l))
                .flat_map(|l| extract_all_quoted(&l.raw))
                .collect();
        }
        let joined = rejoin_split_brackets(&chunks);
        if !joined.is_empty() {
            bubble_texts.push(joined);
        }
    }
    let norm = normalize_text(&bubble_texts.join("\n"));
    Ok(if norm.is_empty() {
        TurnReplyPoll::NotFound
    } else {
        TurnReplyPoll::Ready(norm)
    })
}

pub fn read_settled_turn_reply(
    runner: &dyn ExternalRunner,
    cfg: &BridgeConfig,
    wid: &str,
    task_id: &str,
) -> Result<Option<String>, BridgeError> {
    let TurnReplyPoll::Ready(first) = read_turn_dot_reply_once(runner, cfg, wid, task_id)? else {
        return Ok(None);
    };
    runner.sleep(Duration::from_millis(cfg.settled_gap_ms));
    let TurnReplyPoll::Ready(second) = read_turn_dot_reply_once(runner, cfg, wid, task_id)? else {
        return Ok(None);
    };
    Ok((first == second).then_some(second))
}
