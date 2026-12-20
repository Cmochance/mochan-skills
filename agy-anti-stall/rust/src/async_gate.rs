//! Quote-aware external async handoff detection and clause-level trailing self-action analysis.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::detector;
use crate::transcript::{ToolCallRecord, TranscriptEntry};

/// A single trimmed clause alongside the separator character that immediately preceded it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClauseSlice<'a> {
    pub text: &'a str,
    pub prev_sep: Option<char>,
}

pub(crate) static DECLARATIVE_HUMAN_WAIT_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:请(?:你|您|主人)?(?:先)?(?:拍板|裁决|定夺|批示)|请(?:你|您|主人)(?:先)?(?:确认|决定)|请(?:先)?(?:回复|告诉|通知|知会)我(?:一声|一下)?|(?:后|完|好|毕)(?:请|再)?(?:回复|告诉|通知|知会)我(?:一声|一下)?|(?:确认|同意|批准|拍板)前(?:我|暂|先)?不(?:动|改|执行|合并|推进)|(?:确认|同意|批准|拍板)后(?:我)?再(?:动|改|继续|推进|执行|合并)|(?:待|等)(?:你|您|主人)(?:先)?(?:确认|拍板|决定|裁决|定夺|评估|回复|指示|同意|批准)|供(?:你|您|主人)(?:评估|拍板|选择|确认|裁决|定夺)|敲定(?:细节|方向|方案)?后(?:我)?再|\bawaiting your (?:confirmation|approval|input|decision)\b|\bbefore i proceed\b)",
    )
    .ok()
});

pub(crate) static EXTERNAL_ASYNC_WAIT_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:(?:正在|继续|静候|先|暂)?等待[^，,。！？!?；;\n]{0,48}(?:(?:bot:[A-Za-z0-9_-]+|architect|plan-verifier|developer|reviewer|shipper|curator|ops|子代理|专职\s*bot|协作\s*bot|后台(?:会话|任务|实验|构建)|远端\s*ci|(?:helium|hydrogen|neon|carbon)[^，,。！？!?；;\n]{0,20}(?:会话|盲测|归档))[^，,。！？!?；;\n]{0,24}(?:回传|返回|回报|回执|回复|唤醒|完成|收尾|归档|结果|报告)?|(?:回传|回执|唤醒|审校意见|审查结果|审查报告|复审结果|调研报告))|(?:待|等)(?:其|它|对方|后台|远端|子代理|[A-Za-z0-9_:-]*bot[A-Za-z0-9_:-]*|architect|plan-verifier|developer|reviewer|shipper|curator|ops)[^，,。！？!?；;\n]{0,36}(?:回传|返回|回报|回执|回复|唤醒|审校回传|审查回传)|(?:收到|拿到|等拿到)[^，,。！？!?；;\n]{0,28}(?:回传|回报|回执|审校意见|审查结果|审查报告|调研报告|编码报告)后(?:我|再|立即|即)|(?:审校|审查|复审|调研)(?:意见|结果|报告)(?:回来|返回|回传)后(?:我|再|立即)|\b(?:waiting for|awaiting)\b[^,.!?;\n]{0,56}\b(?:bot(?::[A-Za-z0-9_-]+)?|subagent|worker|architect|plan-verifier|developer|reviewer|shipper|curator|ops|callback|wakeup|handoff)\b|\b(?:once|after|when)\b[^,.!?;\n]{1,56}\b(?:bot(?::[A-Za-z0-9_-]+)?|subagent|worker|architect|plan-verifier|developer|reviewer|shipper|curator|ops)\b[^,.!?;\n]{0,24}\b(?:returns?|replies|responds?|completes?|finishes?)\b)",
    )
    .ok()
});

pub(crate) static CONDITIONAL_CALLBACK_CLAUSE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:现已[^，,。！？!?；;\n]{1,36}，)?(?:(?:待|等|收到|拿到|等拿到)[^，,。！？!?；;\n]{1,44}后|(?:审校|审查|复审|调研|编码)(?:意见|结果|报告)(?:回来|返回|回传)后|\b(?:once|after|when)\b[^,.!?;\n]{1,56}\b(?:returns?|replies|responds?|completes?|finishes?)\b)",
    )
    .ok()
});

pub(crate) static TRAILING_CALLBACK_CONDITION_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:(?:待|等|收到|拿到|等拿到)[^，,。！？!?；;\n]{1,44}后|(?:审校|审查|复审|调研|编码|测试|CI)(?:意见|结果|报告|结论)?(?:回来|返回|回传|完成|出来|出炉|通过)后|\b(?:once|after|when)\b[^,.!?;\n]{1,56}\b(?:returns?|replies|responds?|completes?|finishes?))$",
    )
    .ok()
});

pub(crate) static HANDOFF_DELIVERED_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:(?:已|现已|已经|现将|已将|已把)[^。！？!?\n]{0,64}(?:交由|交给|交接|派发|派给|发给|发回|送审|提交给|转交)[^。！？!?\n]{0,48}(?:bot:[A-Za-z0-9_-]+|architect|plan-verifier|developer|reviewer|shipper|curator|ops|审校|审查|复审|调研|编码|合并)|现在交(?:给|由)\s*(?:bot:[A-Za-z0-9_-]+|architect|plan-verifier|developer|reviewer|shipper|curator|ops)|\b(?:handed off|dispatched|sent|forwarded)\b[^.!?\n]{0,56}\b(?:bot:[A-Za-z0-9_-]+|architect|plan-verifier|developer|reviewer|shipper|curator|ops)\b)",
    )
    .ok()
});

pub(crate) static HANDOFF_FAILURE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:(?:派发|派单|交接|投递|发送|调用|启动)[^。！？!?\n]{0,20}(?:失败|报错|退回|未成功|被拒|超时)|无法接单|\b(?:handoff|dispatch|send|turn)\s+failed\b|\bhit its weekly limit\b)",
    )
    .ok()
});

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

/// Quote- and escape-aware shell segmenter that preserves Windows backslash paths in double quotes.
///
/// Unclosed quotes return an empty vector so malformed commands never match as verified dispatches.
pub(crate) fn split_shell_segments(cmd: &str) -> Vec<Vec<String>> {
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut cur_seg: Vec<String> = Vec::new();
    let mut cur_tok = String::new();
    let mut has_tok = false;
    let mut in_single = false;
    let mut in_double = false;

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
                    if let Some(escaped) = chars.next() {
                        cur_tok.push(escaped);
                    }
                } else {
                    cur_tok.push('\\');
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
            ';' | '\n' | '\r' | '|' | '&' => {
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

    if in_single || in_double {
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

/// Split `text` into trimmed non-empty clauses while recording each clause's preceding separator,
/// preserving intra-token periods (e.g. `config.rs`, `v0.2.0`) and trailing ellipses (`...`).
pub(crate) fn split_clauses_with_sep(text: &str) -> Vec<ClauseSlice<'_>> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut prev_sep: Option<char> = None;
    let mut prev_ch: Option<char> = None;

    let mut chars = text.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        let is_sep = match ch {
            '\n' | '。' | '！' | '？' | '!' | '?' | '；' | ';' | '，' => true,
            ',' => chars
                .peek()
                .is_none_or(|&(_, next)| next.is_ascii_whitespace()),
            '.' => {
                prev_ch != Some('.')
                    && chars.peek().is_none_or(|&(_, next)| {
                        next != '.' && (next.is_ascii_whitespace() || next == '\r' || next == '\n')
                    })
            }
            _ => false,
        };

        if is_sep {
            let piece = text[start..idx].trim();
            if !piece.is_empty() {
                out.push(ClauseSlice {
                    text: piece,
                    prev_sep,
                });
            }
            prev_sep = Some(ch);
            start = idx + ch.len_utf8();
        }
        prev_ch = Some(ch);
    }

    let tail = text[start..].trim();
    if !tail.is_empty() {
        out.push(ClauseSlice {
            text: tail,
            prev_sep,
        });
    }
    out
}

/// Return `true` when the tail of `text` ends with an unconditioned immediate self-action clause.
pub(crate) fn has_trailing_immediate_self_action(text: &str, extra_forward: &[Regex]) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }

    let tail_line = trimmed
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or(trimmed);

    if tail_line.ends_with([':', '：']) {
        return true;
    }

    let clauses = split_clauses_with_sep(tail_line);
    let Some(last) = clauses.last() else {
        return false;
    };

    if (last.text.ends_with('…') || last.text.ends_with("..."))
        && detector::matches_in_progress_ellipsis(last.text)
        && !detector::re_is_match(&EXTERNAL_ASYNC_WAIT_RE, last.text)
    {
        return true;
    }

    // Same-clause conditional callback governs the action.
    if detector::re_is_match(&CONDITIONAL_CALLBACK_CLAUSE_RE, last.text) {
        return false;
    }

    // Cross-comma conditional callback governs the following clause.
    if matches!(last.prev_sep, Some('，' | ','))
        && clauses.len() >= 2
        && detector::re_is_match(
            &TRAILING_CALLBACK_CONDITION_RE,
            clauses[clauses.len() - 2].text,
        )
    {
        return false;
    }

    // Pure external async wait clause without a first-person pivot.
    if detector::re_is_match(&EXTERNAL_ASYNC_WAIT_RE, last.text)
        && !detector::matches_first_person_switch(last.text)
    {
        return false;
    }

    detector::clause_has_forward_intent(last.text, extra_forward)
}
