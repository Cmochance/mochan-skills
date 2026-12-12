//! `orca computer` UI driver for ChatGPT.app Dot window delivery and turn-scoped reply reading.

use std::time::Duration;

use serde_json::Value;

use crate::config::BridgeConfig;
use crate::prompt::{task_end_anchor, task_start_anchor};
use crate::{BridgeError, ExternalRunner, normalize_text, run_json_cmd};

const UI_TIMEOUT: Duration = Duration::from_secs(30);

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
    raw: String,
    lower: String,
}

struct AppStateSnap {
    tree_text: String,
    truncated: bool,
}

fn orca_ui(
    runner: &dyn ExternalRunner,
    cfg: &BridgeConfig,
    sub: &str,
    wid: Option<&str>,
    extra: &[&str],
    stdin_bytes: Option<&[u8]>,
) -> Result<Value, BridgeError> {
    let mut args = vec![
        "computer".into(),
        sub.into(),
        "--app".into(),
        cfg.chat_app.clone(),
    ];
    if let Some(w) = wid {
        args.extend(["--window-id".into(), w.into()]);
    }
    args.extend(extra.iter().map(|s| (*s).to_string()));
    args.push("--json".into());
    run_json_cmd(
        runner,
        &cfg.orca_bin,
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
    let val = orca_ui(runner, cfg, "list-windows", None, &[], None)?;
    let windows = val
        .pointer("/result/windows")
        .and_then(Value::as_array)
        .ok_or_else(|| BridgeError::new("DOT_WINDOW_NOT_FOUND", 4, "no windows array"))?;

    let needle = cfg.dot_window_title.to_ascii_lowercase();
    let mut matches = Vec::new();
    for w in windows {
        let title = w.get("title").and_then(Value::as_str).unwrap_or_default();
        let minimized = w
            .get("isMinimized")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let id = w
            .get("id")
            .and_then(|v| {
                v.as_str()
                    .map(ToString::to_string)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .unwrap_or_default();
        if !minimized
            && !id.is_empty()
            && !id.eq_ignore_ascii_case("none")
            && title.to_ascii_lowercase().contains(&needle)
        {
            matches.push(id);
        }
    }
    match matches.len() {
        0 => Err(BridgeError::new(
            "DOT_WINDOW_NOT_FOUND",
            4,
            "no visible Dot window found",
        )),
        1 => Ok(matches.remove(0)),
        n => Err(BridgeError::new(
            "DOT_WINDOW_AMBIGUOUS",
            4,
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
    let idx_str = element_index.map(|i| i.to_string());
    let mut extra = vec!["--no-screenshot"];
    if let Some(ref s) = idx_str {
        extra.extend(["--element-index", s.as_str()]);
    }
    let val = orca_ui(runner, cfg, "get-app-state", Some(wid), &extra, None)?;
    let snap = val
        .pointer("/result/snapshot")
        .ok_or_else(|| BridgeError::new("ORCA_COMPUTER_ERROR", 4, "missing result.snapshot"))?;
    Ok(AppStateSnap {
        tree_text: snap
            .get("treeText")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        truncated: snap
            .pointer("/truncation/truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn parse_tree_lines(tree_text: &str) -> Vec<TreeLine> {
    tree_text
        .lines()
        .map(|line| {
            let indent = line.bytes().take_while(|&b| b == b' ').count();
            let trimmed = line.trim_start();
            let index = trimmed
                .strip_prefix('[')
                .and_then(|r| r.split_once(']'))
                .and_then(|(num, _)| num.parse::<u64>().ok());
            TreeLine {
                indent,
                index,
                raw: line.to_string(),
                lower: line.to_ascii_lowercase(),
            }
        })
        .collect()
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
            continue;
        }
        if bytes[i] == b'"' {
            let decoded = serde_json::from_str::<String>(&s[start..=i])
                .unwrap_or_else(|_| s[start + 1..i].replace("\\n", "\n"));
            return Some((decoded, i + 1));
        }
        i += 1;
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
            continue;
        }
        i += 1;
    }
    out
}

fn is_dot_window(lines: &[TreeLine], cfg: &BridgeConfig) -> bool {
    let needle = cfg.dot_window_title.to_ascii_lowercase();
    lines
        .iter()
        .any(|l| l.lower.contains("window ") && l.lower.contains(&needle))
}

fn find_composer(lines: &[TreeLine]) -> Option<(u64, String)> {
    lines.iter().find_map(|l| {
        let is_edit = l.lower.contains("textarea")
            || l.lower.contains("textfield")
            || l.lower.contains("editable");
        if is_edit && let Some(idx) = l.index {
            let val = l
                .raw
                .find("value=\"")
                .and_then(|p| decode_quoted_at(&l.raw, p + 6))
                .map(|(s, _)| s)
                .unwrap_or_default();
            return Some((idx, val));
        }
        None
    })
}

fn find_send_button(lines: &[TreeLine]) -> Option<(u64, bool)> {
    lines.iter().find_map(|l| {
        if l.lower.contains("button ")
            && (l.lower.contains("\"send\"") || l.raw.contains("\"发送\""))
            && let Some(idx) = l.index
        {
            return Some((idx, l.lower.contains(" disabled")));
        }
        None
    })
}

fn has_active_stop_button(lines: &[TreeLine]) -> bool {
    lines.iter().any(|l| {
        l.lower.contains("button ")
            && !l.lower.contains(" disabled")
            && (l.lower.contains("\"stop\"") || l.raw.contains("\"停止\""))
    })
}

fn collect_composer_text(snap: &AppStateSnap) -> String {
    let lines = parse_tree_lines(&snap.tree_text);
    find_composer(&lines)
        .map(|(_, v)| v)
        .unwrap_or_else(|| extract_all_quoted(&snap.tree_text).join("\n"))
}

pub fn deliver_prompt_to_dot(
    runner: &dyn ExternalRunner,
    cfg: &BridgeConfig,
    wid: &str,
    task_id: &str,
    rendered_prompt: &str,
) -> Result<(), BridgeError> {
    let init_lines = parse_tree_lines(&get_app_state(runner, cfg, wid, None)?.tree_text);
    if !is_dot_window(&init_lines, cfg) {
        return Err(BridgeError::new(
            "DOT_WINDOW_MISMATCH",
            4,
            "window is not an active Dot chat",
        ));
    }
    let (composer_idx, existing) = find_composer(&init_lines)
        .ok_or_else(|| BridgeError::new("DOT_COMPOSER_NOT_FOUND", 4, "Dot composer not found"))?;
    if !existing.trim().is_empty() {
        return Err(BridgeError::new(
            "DOT_DRAFT_NOT_EMPTY",
            4,
            "refusing to overwrite existing draft",
        ));
    }

    let idx_s = composer_idx.to_string();
    let extra = [
        "--element-index",
        idx_s.as_str(),
        "--value-stdin",
        "--no-screenshot",
    ];
    orca_ui(
        runner,
        cfg,
        "set-value",
        Some(wid),
        &extra,
        Some(rendered_prompt.as_bytes()),
    )?;

    let mut verify_snap = get_app_state(runner, cfg, wid, Some(composer_idx))?;
    if verify_snap.truncated {
        return Err(BridgeError::new(
            "DOT_COMPOSER_VERIFY_FAILED",
            4,
            "composer subtree truncated",
        ));
    }
    let expected = normalize_text(rendered_prompt);
    let mut actual = normalize_text(&collect_composer_text(&verify_snap));

    if actual.is_empty() {
        let ref_lines = parse_tree_lines(&get_app_state(runner, cfg, wid, None)?.tree_text);
        let (new_idx, ref_val) = find_composer(&ref_lines)
            .ok_or_else(|| BridgeError::new("DOT_COMPOSER_VERIFY_FAILED", 4, "composer lost"))?;
        if !ref_val.trim().is_empty() {
            return Err(BridgeError::new(
                "DOT_PARTIAL_WRITE",
                4,
                "composer unexpectedly non-empty",
            ));
        }
        let n_s = new_idx.to_string();
        let t_extra = [
            "--element-index",
            n_s.as_str(),
            "--text-stdin",
            "--no-screenshot",
        ];
        orca_ui(
            runner,
            cfg,
            "type-text",
            Some(wid),
            &t_extra,
            Some(rendered_prompt.as_bytes()),
        )?;
        verify_snap = get_app_state(runner, cfg, wid, Some(new_idx))?;
        if verify_snap.truncated {
            return Err(BridgeError::new(
                "DOT_COMPOSER_VERIFY_FAILED",
                4,
                "fallback subtree truncated",
            ));
        }
        actual = normalize_text(&collect_composer_text(&verify_snap));
    }
    if actual != expected {
        return Err(BridgeError::new(
            "DOT_COMPOSER_VERIFY_FAILED",
            4,
            format!(
                "composer text mismatch ({} vs {} bytes); zero clicks",
                actual.len(),
                expected.len()
            ),
        ));
    }

    let pre_lines = parse_tree_lines(&get_app_state(runner, cfg, wid, None)?.tree_text);
    if !is_dot_window(&pre_lines, cfg) {
        return Err(BridgeError::new(
            "DOT_COMPOSER_VERIFY_FAILED",
            4,
            "window switched before send",
        ));
    }
    let (send_idx, disabled) = find_send_button(&pre_lines).ok_or_else(|| {
        BridgeError::new("DOT_COMPOSER_VERIFY_FAILED", 4, "Send button not found")
    })?;
    if disabled {
        return Err(BridgeError::new(
            "DOT_COMPOSER_VERIFY_FAILED",
            4,
            "Send button disabled",
        ));
    }

    let s_str = send_idx.to_string();
    orca_ui(
        runner,
        cfg,
        "click",
        Some(wid),
        &["--element-index", s_str.as_str(), "--no-screenshot"],
        None,
    )?;

    let post = get_app_state(runner, cfg, wid, None)?;
    let combined = extract_all_quoted(&post.tree_text).join("\n");
    if combined.contains(&task_start_anchor(task_id))
        && combined.contains(&task_end_anchor(task_id))
    {
        return Ok(());
    }
    Err(BridgeError::new(
        "DOT_DELIVERY_UNCERTAIN",
        4,
        "anchors missing after Send; zero auto-resend",
    ))
}

fn is_user_container(l: &TreeLine) -> bool {
    l.lower.contains("container ") && (l.raw.contains("\"你\"") || l.lower.contains("\"you\""))
}

fn is_dot_container(l: &TreeLine) -> bool {
    l.lower.contains("container ") && l.lower.contains("\"dot\"")
}

fn subtree_text(lines: &[TreeLine], start: usize) -> String {
    let base = lines[start].indent;
    let mut parts = Vec::new();
    for (off, l) in lines[start..].iter().enumerate() {
        if off == 0 || l.indent > base {
            parts.extend(extract_all_quoted(&l.raw));
        } else {
            break;
        }
    }
    parts.join("\n")
}

pub fn read_turn_dot_reply_once(
    runner: &dyn ExternalRunner,
    cfg: &BridgeConfig,
    wid: &str,
    task_id: &str,
) -> Result<TurnReplyPoll, BridgeError> {
    let lines = parse_tree_lines(&get_app_state(runner, cfg, wid, None)?.tree_text);
    if has_active_stop_button(&lines) {
        return Ok(TurnReplyPoll::Generating);
    }
    let (start_a, end_a) = (task_start_anchor(task_id), task_end_anchor(task_id));
    let u_pos = lines
        .iter()
        .enumerate()
        .filter(|(i, l)| {
            is_user_container(l) && {
                let txt = subtree_text(&lines, *i);
                txt.contains(&start_a) && txt.contains(&end_a)
            }
        })
        .map(|(i, _)| i)
        .next_back();
    let Some(u_idx) = u_pos else {
        return Ok(TurnReplyPoll::NotFound);
    };
    let u_indent = lines[u_idx].indent;

    let mut i = u_idx + 1;
    while i < lines.len() && lines[i].indent > u_indent {
        i += 1;
    }
    let mut dot_node = None;
    while i < lines.len() {
        if is_user_container(&lines[i]) && lines[i].indent <= u_indent {
            break;
        }
        if is_dot_container(&lines[i]) && lines[i].indent <= u_indent {
            dot_node = lines[i].index;
        }
        i += 1;
    }
    let Some(dot_idx) = dot_node else {
        return Ok(TurnReplyPoll::NotFound);
    };

    let detail = get_app_state(runner, cfg, wid, Some(dot_idx))?;
    if detail.truncated {
        return Ok(TurnReplyPoll::Truncated);
    }
    let chunks: Vec<String> = parse_tree_lines(&detail.tree_text)
        .into_iter()
        .filter(|l| !is_dot_container(l))
        .flat_map(|l| extract_all_quoted(&l.raw))
        .collect();
    let norm = normalize_text(&chunks.join("\n"));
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
