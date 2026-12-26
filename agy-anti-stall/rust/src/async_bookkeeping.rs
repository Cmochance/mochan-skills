//! Verified Orca async send/reply and post-handoff bookkeeping shell command classifier.

use serde_json::Value;

use crate::transcript::{ToolCallRecord, TranscriptEntry};

use super::async_shell::{MAX_CMD_SUBST_DEPTH, ParsedSegment, split_shell_segments_detailed};

const A13_PY_PREFIX: &str = "import json,sys; r=json.load(sys.stdin)[\"result\"]; cs=r.get(\"comments\") or r.get(\"issue\",{}).get(\"comments\") or []; matches=[c[\"id\"] for c in cs if c.get(\"id\",\"\").startswith(\"";
const A13_PY_SUFFIX: &str =
    "\")]; print(matches[-1] if matches else (cs[-1][\"id\"] if cs else \"\"))";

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

fn normalize_exe_token(raw_bin: &str) -> Option<&str> {
    let resolved = if raw_bin == "$ORCA_CLI_COMMAND" || raw_bin == "${ORCA_CLI_COMMAND}" {
        "orca"
    } else if let Some(inner) = raw_bin
        .strip_prefix("${ORCA_CLI_COMMAND:-")
        .or_else(|| raw_bin.strip_prefix("${ORCA_CLI_COMMAND-"))
        .and_then(|s| s.strip_suffix('}'))
    {
        if inner.is_empty() { "orca" } else { inner }
    } else {
        raw_bin
    };
    resolved.split(['/', '\\']).rfind(|s| !s.is_empty())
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
    let base = normalize_exe_token(raw_bin)?;
    Some((base, &tokens[idx + 1..]))
}

fn is_orca_bin(base: &str) -> bool {
    base.eq_ignore_ascii_case("orca") || base.eq_ignore_ascii_case("orca.exe")
}

/// Return `true` when `tokens` represents a real `orca[.exe] orchestration send` or
/// `orca[.exe] orchestration reply` async dispatch (rejecting help flags and `--type status`).
pub(crate) fn is_verified_orca_async_send_segment(tokens: &[String]) -> bool {
    let Some((base, rest)) = strip_env_and_exe_name(tokens) else {
        return false;
    };
    if !is_orca_bin(base) || rest.first().map(String::as_str) != Some("orchestration") {
        return false;
    }

    match rest.get(1).map(String::as_str) {
        Some("send") => is_verified_orchestration_send_args(&rest[2..]),
        Some("reply") => is_verified_orchestration_reply_args(&rest[2..]),
        _ => false,
    }
}

fn is_verified_orchestration_send_args(args: &[String]) -> bool {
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

fn looks_like_cli_flag(val: &str) -> bool {
    if matches!(val, "-" | "--") {
        return true;
    }
    if val.bytes().any(|b| b.is_ascii_whitespace()) {
        return false;
    }
    if let Some(rest) = val.strip_prefix("--") {
        let mut bytes = rest.bytes();
        return bytes.next().is_some_and(|b| b.is_ascii_alphanumeric())
            && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'='));
    }
    if let Some(rest) = val.strip_prefix('-') {
        return rest.len() == 1
            && rest
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'?');
    }
    false
}

fn is_verified_orchestration_reply_args(args: &[String]) -> bool {
    let mut has_id = false;
    let mut has_body = false;
    let mut i = 0usize;

    while i < args.len() {
        let arg = args[i].as_str();
        if matches!(arg, "-h" | "--help" | "help") {
            return false;
        }
        if let Some(val) = arg.strip_prefix("--id=") {
            has_id |= !val.is_empty() && !val.starts_with('-');
        } else if let Some(val) = arg.strip_prefix("--body=") {
            has_body |= !val.is_empty();
        } else if let Some(val) = arg.strip_prefix("--body-file=") {
            has_body |= val == "-" || (!val.is_empty() && !val.starts_with('-'));
        } else if arg == "--id"
            && let Some(val) = args.get(i + 1)
            && !val.is_empty()
            && !val.starts_with('-')
        {
            has_id = true;
            i += 2;
            continue;
        } else if arg == "--body"
            && let Some(val) = args.get(i + 1)
            && !val.is_empty()
            && !looks_like_cli_flag(val)
        {
            has_body = true;
            i += 2;
            continue;
        } else if arg == "--body-file"
            && let Some(val) = args.get(i + 1)
            && (val == "-" || (!val.is_empty() && !val.starts_with('-')))
        {
            has_body = true;
            i += 2;
            continue;
        }
        i += 1;
    }

    has_id && has_body
}

fn is_readonly_pipe_helper(base: &str) -> bool {
    let stem = base
        .strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".EXE"))
        .unwrap_or(base);
    matches!(
        stem.to_ascii_lowercase().as_str(),
        "echo" | "printf" | "true" | "head" | "tail" | "wc" | "jq"
    )
}

fn is_strict_stdin_json_python_filter(base: &str, rest: &[String]) -> bool {
    if !(base.eq_ignore_ascii_case("python3")
        || base.eq_ignore_ascii_case("python")
        || base.eq_ignore_ascii_case("python3.exe")
        || base.eq_ignore_ascii_case("python.exe"))
    {
        return false;
    }
    if rest.len() != 2 || rest[0] != "-c" {
        return false;
    }
    rest[1]
        .trim()
        .strip_prefix(A13_PY_PREFIX)
        .and_then(|s| s.strip_suffix(A13_PY_SUFFIX))
        .is_some_and(|hex| hex.len() == 8 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn is_bookkeeping_parsed_segment(seg: &ParsedSegment, depth: usize) -> bool {
    if depth > MAX_CMD_SUBST_DEPTH
        || seg.tokens.is_empty()
        || seg.has_unquoted_backtick
        || seg.has_file_write_redir
    {
        return false;
    }

    for inner_src in &seg.cmd_substs {
        let inner_segs = split_shell_segments_detailed(inner_src);
        if inner_segs.is_empty()
            || !inner_segs
                .iter()
                .all(|s| is_bookkeeping_parsed_segment(s, depth + 1))
        {
            return false;
        }
    }

    if seg.tokens.iter().all(|t| is_env_assignment(t)) {
        return true;
    }

    let Some((base, rest)) = strip_env_and_exe_name(&seg.tokens) else {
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
    if is_readonly_pipe_helper(base) {
        return true;
    }
    is_strict_stdin_json_python_filter(base, rest)
}

fn is_post_handoff_bookkeeping_tool(tc: &ToolCallRecord) -> bool {
    if tc.name.as_deref() == Some("update_steps") {
        return true;
    }
    if let Some(cmd) = extract_run_command_str(tc) {
        let segs = split_shell_segments_detailed(cmd);
        return !segs.is_empty() && segs.iter().all(|s| is_bookkeeping_parsed_segment(s, 0));
    }
    false
}

/// Return `true` if the current turn contains a verified `orca orchestration send`/`reply` dispatch
/// whose trailing commands/tool calls up to the final response are strictly bookkeeping-only.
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
            for (seg_idx, seg) in split_shell_segments_detailed(cmd).iter().enumerate() {
                if is_verified_orca_async_send_segment(&seg.tokens) {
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
        let segs = split_shell_segments_detailed(cmd);
        for seg in segs.iter().skip(last_seg_idx + 1) {
            if !is_bookkeeping_parsed_segment(seg, 0)
                && !is_verified_orca_async_send_segment(&seg.tokens)
            {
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
