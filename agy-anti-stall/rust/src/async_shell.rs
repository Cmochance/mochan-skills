//! Quote-, redirection-, heredoc-, and bounded command-substitution-aware shell segmenter
//! for verifying active `orca orchestration send` dispatches.

use std::{iter::Peekable, str::Chars};

use serde_json::Value;

use crate::transcript::{ToolCallRecord, TranscriptEntry};

pub(crate) const MAX_CMD_SUBST_DEPTH: usize = 8;

fn extract_run_command_str(tc: &ToolCallRecord) -> Option<&str> {
    if tc.name.as_deref() != Some("run_command") {
        return None;
    }
    let obj = tc.args.as_ref()?.as_object()?;
    ["CommandLine", "command"].iter().find_map(|key| {
        obj.get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    })
}

fn flush_redir_prefix_tok(has_tok: &mut bool, cur_tok: &mut String, cur_seg: &mut Vec<String>) {
    if *has_tok {
        if !cur_tok.is_empty() && cur_tok.bytes().all(|b| b.is_ascii_digit()) {
            cur_tok.clear();
        } else {
            cur_seg.push(std::mem::take(cur_tok));
        }
        *has_tok = false;
    }
}

fn read_heredoc_delim(chars: &mut Peekable<Chars<'_>>) -> Option<(String, bool)> {
    let strip_tabs = if chars.peek() == Some(&'-') {
        chars.next();
        true
    } else {
        false
    };
    while matches!(chars.peek(), Some(' ' | '\t')) {
        chars.next();
    }
    let mut delim = String::new();
    let mut in_s = false;
    let mut in_d = false;
    while let Some(&ch) = chars.peek() {
        if in_s {
            chars.next();
            if ch == '\'' {
                in_s = false;
            } else {
                delim.push(ch);
            }
        } else if in_d {
            chars.next();
            if ch == '"' {
                in_d = false;
            } else if ch == '\\' && matches!(chars.peek(), Some('"' | '\\' | '$' | '`')) {
                if let Some(esc) = chars.next() {
                    delim.push(esc);
                }
            } else {
                delim.push(ch);
            }
        } else {
            if ch.is_ascii_whitespace() || matches!(ch, ';' | '|' | '&' | '<' | '>' | '(' | ')') {
                break;
            }
            chars.next();
            match ch {
                '\'' => in_s = true,
                '"' => in_d = true,
                '\\' => delim.push(chars.next()?),
                _ => delim.push(ch),
            }
        }
    }
    if in_s || in_d || delim.is_empty() {
        None
    } else {
        Some((delim, strip_tabs))
    }
}

fn drain_pending_heredocs(
    chars: &mut Peekable<Chars<'_>>,
    pending: &mut Vec<(String, bool)>,
) -> bool {
    for (delim, strip_tabs) in std::mem::take(pending) {
        let mut matched = false;
        loop {
            let mut line = String::new();
            let mut saw_any = false;
            for ch in chars.by_ref() {
                saw_any = true;
                if ch == '\n' {
                    break;
                }
                line.push(ch);
            }
            if line.ends_with('\r') {
                line.pop();
            }
            let candidate = if strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line.as_str()
            };
            if saw_any && candidate == delim {
                matched = true;
                break;
            }
            if !saw_any {
                break;
            }
        }
        if !matched {
            return false;
        }
    }
    true
}

fn consume_redirection_target(chars: &mut Peekable<Chars<'_>>, subst_depth: usize) -> bool {
    if subst_depth > MAX_CMD_SUBST_DEPTH {
        return false;
    }
    while matches!(chars.peek(), Some(' ' | '\t')) {
        chars.next();
    }
    let mut buf = String::new();
    let mut in_s = false;
    let mut in_d = false;
    while let Some(&ch) = chars.peek() {
        if in_s {
            chars.next();
            if ch == '\'' {
                in_s = false;
            } else {
                buf.push(ch);
            }
        } else if in_d {
            chars.next();
            if ch == '"' {
                in_d = false;
            } else if ch == '\\' {
                if matches!(chars.peek(), Some('"' | '\\' | '$' | '`')) {
                    let Some(esc) = chars.next() else {
                        return false;
                    };
                    buf.push(esc);
                } else {
                    buf.push('\\');
                }
            } else if ch == '$' && chars.peek() == Some(&'(') {
                chars.next();
                buf.push_str("$(");
                if !consume_cmd_subst(chars, &mut buf, subst_depth + 1) {
                    return false;
                }
            } else {
                buf.push(ch);
            }
        } else {
            if ch.is_ascii_whitespace() || matches!(ch, ';' | '|' | '&' | '<' | '>' | '(' | ')') {
                break;
            }
            chars.next();
            match ch {
                '\'' => in_s = true,
                '"' => in_d = true,
                '\\' => {
                    let Some(esc) = chars.next() else {
                        return false;
                    };
                    buf.push(esc);
                }
                '$' if chars.peek() == Some(&'(') => {
                    chars.next();
                    buf.push_str("$(");
                    if !consume_cmd_subst(chars, &mut buf, subst_depth + 1) {
                        return false;
                    }
                }
                _ => buf.push(ch),
            }
        }
    }
    !in_s && !in_d && !buf.is_empty()
}

fn consume_cmd_subst(
    chars: &mut Peekable<Chars<'_>>,
    out: &mut String,
    subst_depth: usize,
) -> bool {
    if subst_depth > MAX_CMD_SUBST_DEPTH {
        return false;
    }
    let mut paren_depth = 1usize;
    let mut sub_s = false;
    let mut sub_d = false;
    let mut sub_heredocs: Vec<(String, bool)> = Vec::new();

    while let Some(ch) = chars.next() {
        if sub_s {
            out.push(ch);
            if ch == '\'' {
                sub_s = false;
            }
            continue;
        }
        if sub_d {
            if ch == '"' {
                sub_d = false;
                out.push(ch);
            } else if ch == '\\' {
                if matches!(chars.peek(), Some('"' | '\\' | '$' | '`')) {
                    let Some(esc) = chars.next() else {
                        return false;
                    };
                    out.push(esc);
                } else {
                    out.push('\\');
                }
            } else if ch == '$' && chars.peek() == Some(&'(') {
                chars.next();
                out.push_str("$(");
                if !consume_cmd_subst(chars, out, subst_depth + 1) {
                    return false;
                }
            } else {
                out.push(ch);
            }
            continue;
        }

        match ch {
            '\'' => {
                sub_s = true;
                out.push(ch);
            }
            '"' => {
                sub_d = true;
                out.push(ch);
            }
            '\\' => {
                let Some(esc) = chars.next() else {
                    return false;
                };
                out.push(esc);
            }
            '$' if chars.peek() == Some(&'(') => {
                chars.next();
                out.push_str("$(");
                if !consume_cmd_subst(chars, out, subst_depth + 1) {
                    return false;
                }
            }
            '<' => {
                out.push('<');
                if chars.peek() == Some(&'<') {
                    chars.next();
                    out.push('<');
                    if chars.peek() == Some(&'<') {
                        chars.next();
                        out.push('<');
                        if !consume_redirection_target(chars, subst_depth) {
                            return false;
                        }
                    } else {
                        let Some(hd) = read_heredoc_delim(chars) else {
                            return false;
                        };
                        sub_heredocs.push(hd);
                    }
                } else {
                    if matches!(chars.peek(), Some('&' | '>'))
                        && let Some(op) = chars.next()
                    {
                        out.push(op);
                    }
                    if !consume_redirection_target(chars, subst_depth) {
                        return false;
                    }
                }
            }
            '>' => {
                out.push('>');
                if matches!(chars.peek(), Some('>' | '|' | '&'))
                    && let Some(op) = chars.next()
                {
                    out.push(op);
                }
                if !consume_redirection_target(chars, subst_depth) {
                    return false;
                }
            }
            '&' if chars.peek() == Some(&'>') => {
                chars.next();
                out.push_str("&>");
                if chars.peek() == Some(&'>') {
                    chars.next();
                    out.push('>');
                }
                if !consume_redirection_target(chars, subst_depth) {
                    return false;
                }
            }
            '\n' => {
                out.push('\n');
                if !sub_heredocs.is_empty() && !drain_pending_heredocs(chars, &mut sub_heredocs) {
                    return false;
                }
            }
            '(' => {
                paren_depth += 1;
                out.push('(');
            }
            ')' => {
                paren_depth -= 1;
                out.push(')');
                if paren_depth == 0 {
                    return sub_heredocs.is_empty();
                }
            }
            _ => out.push(ch),
        }
    }
    false
}

/// Quote- and escape-aware shell segmenter that handles IO redirections, heredocs, and bounded
/// command substitutions while preserving Windows backslash paths in double quotes.
///
/// Malformed quotes, empty redirection targets, unclosed heredocs, or excessive nesting fail
/// closed by returning an empty vector.
pub(crate) fn split_shell_segments(cmd: &str) -> Vec<Vec<String>> {
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut cur_seg: Vec<String> = Vec::new();
    let mut cur_tok = String::new();
    let mut has_tok = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut pending_heredocs: Vec<(String, bool)> = Vec::new();

    let mut chars = cmd.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur_tok.push(ch);
                has_tok = true;
            }
            continue;
        }

        if in_double {
            if ch == '"' {
                in_double = false;
            } else if ch == '\\' {
                if matches!(chars.peek(), Some('"' | '\\' | '$' | '`')) {
                    let Some(escaped) = chars.next() else {
                        return Vec::new();
                    };
                    cur_tok.push(escaped);
                } else {
                    cur_tok.push('\\');
                }
                has_tok = true;
            } else if ch == '$' && chars.peek() == Some(&'(') {
                chars.next();
                cur_tok.push_str("$(");
                if !consume_cmd_subst(&mut chars, &mut cur_tok, 1) {
                    return Vec::new();
                }
                has_tok = true;
            } else {
                cur_tok.push(ch);
                has_tok = true;
            }
            continue;
        }

        match ch {
            '\'' => {
                in_single = true;
                has_tok = true;
            }
            '"' => {
                in_double = true;
                has_tok = true;
            }
            '\\' => {
                if let Some(next) = chars.next() {
                    cur_tok.push(next);
                } else {
                    cur_tok.push('\\');
                }
                has_tok = true;
            }
            '$' if chars.peek() == Some(&'(') => {
                chars.next();
                cur_tok.push_str("$(");
                if !consume_cmd_subst(&mut chars, &mut cur_tok, 1) {
                    return Vec::new();
                }
                has_tok = true;
            }
            '<' => {
                flush_redir_prefix_tok(&mut has_tok, &mut cur_tok, &mut cur_seg);
                if chars.peek() == Some(&'<') {
                    chars.next();
                    if chars.peek() == Some(&'<') {
                        chars.next();
                        if !consume_redirection_target(&mut chars, 0) {
                            return Vec::new();
                        }
                    } else {
                        let Some(hd) = read_heredoc_delim(&mut chars) else {
                            return Vec::new();
                        };
                        pending_heredocs.push(hd);
                    }
                } else {
                    if matches!(chars.peek(), Some('&' | '>')) {
                        chars.next();
                    }
                    if !consume_redirection_target(&mut chars, 0) {
                        return Vec::new();
                    }
                }
            }
            '>' => {
                flush_redir_prefix_tok(&mut has_tok, &mut cur_tok, &mut cur_seg);
                if matches!(chars.peek(), Some('>' | '|' | '&')) {
                    chars.next();
                }
                if !consume_redirection_target(&mut chars, 0) {
                    return Vec::new();
                }
            }
            '&' if chars.peek() == Some(&'>') => {
                if has_tok {
                    cur_seg.push(std::mem::take(&mut cur_tok));
                    has_tok = false;
                }
                chars.next();
                if chars.peek() == Some(&'>') {
                    chars.next();
                }
                if !consume_redirection_target(&mut chars, 0) {
                    return Vec::new();
                }
            }
            '\n' => {
                if has_tok {
                    cur_seg.push(std::mem::take(&mut cur_tok));
                    has_tok = false;
                }
                if !cur_seg.is_empty() {
                    segments.push(std::mem::take(&mut cur_seg));
                }
                if !pending_heredocs.is_empty()
                    && !drain_pending_heredocs(&mut chars, &mut pending_heredocs)
                {
                    return Vec::new();
                }
            }
            ';' | '\r' | '|' | '&' => {
                if has_tok {
                    cur_seg.push(std::mem::take(&mut cur_tok));
                    has_tok = false;
                }
                if !cur_seg.is_empty() {
                    segments.push(std::mem::take(&mut cur_seg));
                }
            }
            '(' | ')' => {
                if has_tok {
                    cur_seg.push(std::mem::take(&mut cur_tok));
                    has_tok = false;
                }
            }
            c if c.is_ascii_whitespace() => {
                if has_tok {
                    cur_seg.push(std::mem::take(&mut cur_tok));
                    has_tok = false;
                }
            }
            _ => {
                cur_tok.push(ch);
                has_tok = true;
            }
        }
    }

    if in_single || in_double || !pending_heredocs.is_empty() {
        return Vec::new();
    }
    if has_tok {
        cur_seg.push(cur_tok);
    }
    if !cur_seg.is_empty() {
        segments.push(cur_seg);
    }
    segments
}

fn is_env_assignment(token: &str) -> bool {
    let Some((key, _)) = token.split_once('=') else {
        return false;
    };
    let mut bytes = key.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn strip_env_and_exe_name(tokens: &[String]) -> Option<(&str, &[String])> {
    let mut idx = 0usize;
    loop {
        while idx < tokens.len() && is_env_assignment(&tokens[idx]) {
            idx += 1;
        }
        if idx < tokens.len() && tokens[idx] == "env" {
            idx += 1;
            continue;
        }
        break;
    }

    let raw_bin = tokens.get(idx)?.as_str();
    let base = raw_bin.split(['/', '\\']).rfind(|s| !s.is_empty())?;
    Some((base, &tokens[idx + 1..]))
}

fn is_orca_bin(base: &str) -> bool {
    base.eq_ignore_ascii_case("orca") || base.eq_ignore_ascii_case("orca.exe")
}

/// Return `true` when `tokens` represents a real `orca[.exe] orchestration send` async dispatch
/// (requiring `--to` and `--subject`, while rejecting help flags and `--type status`).
pub(crate) fn is_verified_orca_async_send_segment(tokens: &[String]) -> bool {
    let Some((base, rest)) = strip_env_and_exe_name(tokens) else {
        return false;
    };
    if !is_orca_bin(base)
        || rest.first().map(String::as_str) != Some("orchestration")
        || rest.get(1).map(String::as_str) != Some("send")
    {
        return false;
    }

    let args = &rest[2..];
    let mut has_to = false;
    let mut has_subject = false;
    let mut i = 0usize;

    while i < args.len() {
        let arg = args[i].as_str();
        if matches!(arg, "-h" | "--help" | "help") {
            return false;
        }
        if let Some(val) = arg.strip_prefix("--type=") {
            if val.eq_ignore_ascii_case("status") {
                return false;
            }
        } else if let Some(val) = arg.strip_prefix("--to=") {
            has_to |= !val.is_empty();
        } else if let Some(val) = arg.strip_prefix("--subject=") {
            has_subject |= !val.is_empty();
        } else if matches!(arg, "--type" | "--to" | "--subject")
            && let Some(val) = args.get(i + 1)
            && !val.starts_with('-')
        {
            match arg {
                "--type" if val.eq_ignore_ascii_case("status") => return false,
                "--to" => has_to |= !val.is_empty(),
                "--subject" => has_subject |= !val.is_empty(),
                _ => {}
            }
            i += 2;
            continue;
        }
        i += 1;
    }

    has_to && has_subject
}

fn is_bookkeeping_command_segment(tokens: &[String]) -> bool {
    let Some((base, rest)) = strip_env_and_exe_name(tokens) else {
        return false;
    };
    if is_orca_bin(base) {
        return rest.first().map(String::as_str) == Some("linear")
            || (
                rest.first().map(String::as_str),
                rest.get(1).map(String::as_str),
            ) == (Some("bot"), Some("item"));
    }
    if base.eq_ignore_ascii_case("linear-idx") || base.eq_ignore_ascii_case("linear-idx.exe") {
        return matches!(
            rest.first().map(String::as_str),
            Some("doc" | "upsert" | "search" | "status" | "mark-archived")
        );
    }
    false
}

fn is_post_handoff_bookkeeping_tool(tc: &ToolCallRecord) -> bool {
    if tc.name.as_deref() == Some("update_steps") {
        return true;
    }
    if let Some(cmd) = extract_run_command_str(tc) {
        let segs = split_shell_segments(cmd);
        return !segs.is_empty() && segs.iter().all(|s| is_bookkeeping_command_segment(s));
    }
    false
}

/// Return `true` if the current turn contains a verified `orca orchestration send` dispatch whose
/// trailing commands/tool calls up to the final response are strictly bookkeeping-only.
pub(crate) fn turn_has_active_external_handoff(responses: &[TranscriptEntry]) -> bool {
    if responses.len() < 2 {
        return false;
    }
    let prior = &responses[..responses.len() - 1];

    let mut last_pos: Option<(usize, usize, usize)> = None;
    for (resp_idx, resp) in prior.iter().enumerate() {
        let Some(calls) = resp.tool_calls.as_deref() else {
            continue;
        };
        for (tc_idx, tc) in calls.iter().enumerate() {
            let Some(cmd) = extract_run_command_str(tc) else {
                continue;
            };
            for (seg_idx, seg) in split_shell_segments(cmd).iter().enumerate() {
                if is_verified_orca_async_send_segment(seg) {
                    last_pos = Some((resp_idx, tc_idx, seg_idx));
                }
            }
        }
    }

    let Some((last_resp_idx, last_tc_idx, last_seg_idx)) = last_pos else {
        return false;
    };

    // 1. Check remaining shell segments inside the same `run_command`.
    if let Some(last_tc) = prior[last_resp_idx]
        .tool_calls
        .as_deref()
        .and_then(|calls| calls.get(last_tc_idx))
        && let Some(cmd) = extract_run_command_str(last_tc)
    {
        let segs = split_shell_segments(cmd);
        for seg in segs.iter().skip(last_seg_idx + 1) {
            if !is_bookkeeping_command_segment(seg) && !is_verified_orca_async_send_segment(seg) {
                return false;
            }
        }
    }

    // 2. Check subsequent tool calls in the same and later `PLANNER_RESPONSE` entries.
    for (resp_idx, resp) in prior.iter().enumerate().skip(last_resp_idx) {
        let Some(calls) = resp.tool_calls.as_deref() else {
            continue;
        };
        let start_tc = if resp_idx == last_resp_idx {
            last_tc_idx + 1
        } else {
            0
        };
        for tc in calls.iter().skip(start_tc) {
            if !is_post_handoff_bookkeeping_tool(tc) {
                return false;
            }
        }
    }

    true
}
