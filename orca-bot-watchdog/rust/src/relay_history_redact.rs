//! Zero-dependency secret redaction, UTF-8 safe truncation, safe staging report lookup,
//! and Markdown bullet extraction for `relay_history`.

use super::{MAX_HISTORY_SEGMENT_BYTES, MAX_SUMMARY_BULLETS, MAX_TEXT_FIELD_CHARS, PauseReasonV1};
use crate::fs_guard::current_euid;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

const REDACTED: &str = "[REDACTED]";

pub(super) fn is_safe_single_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub(super) fn normalize_pause_reason_impl(raw: &str) -> PauseReasonV1 {
    match raw.trim().to_ascii_lowercase().as_str() {
        "plan_finalized" => PauseReasonV1::PlanFinalized,
        "pr_ready_for_merge" => PauseReasonV1::PrReadyForMerge,
        "installed_pending_acceptance" => PauseReasonV1::InstalledPendingAcceptance,
        "needs_human" => PauseReasonV1::NeedsHuman,
        "blocked" => PauseReasonV1::Blocked,
        "r2_cap_reached" => PauseReasonV1::R2CapReached,
        _ => PauseReasonV1::Other,
    }
}

fn is_tok_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

fn is_word_boundary_before(bytes: &[u8], i: usize) -> bool {
    i == 0 || !is_tok_char(bytes[i - 1])
}

fn is_horiz_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t')
}

fn match_prefixed_secret(bytes: &[u8], i: usize) -> Option<usize> {
    if !is_word_boundary_before(bytes, i) {
        return None;
    }
    let rem = &bytes[i..];
    let check_ci = |pfx: &[u8], min_tail: usize, allow_dash: bool| -> Option<usize> {
        if rem.len() < pfx.len() + min_tail || !rem[..pfx.len()].eq_ignore_ascii_case(pfx) {
            return None;
        }
        let mut j = pfx.len();
        while j < rem.len()
            && (rem[j].is_ascii_alphanumeric() || rem[j] == b'_' || (allow_dash && rem[j] == b'-'))
        {
            j += 1;
        }
        (j >= pfx.len() + min_tail).then_some(i + j)
    };
    let check_cs =
        |pfx: &[u8], min_tail: usize, allow_us: bool, allow_dash: bool| -> Option<usize> {
            if rem.len() < pfx.len() + min_tail || !rem.starts_with(pfx) {
                return None;
            }
            let mut j = pfx.len();
            while j < rem.len()
                && (rem[j].is_ascii_alphanumeric()
                    || (allow_us && rem[j] == b'_')
                    || (allow_dash && rem[j] == b'-'))
            {
                j += 1;
            }
            (j >= pfx.len() + min_tail).then_some(i + j)
        };

    if let Some(end) = check_ci(b"sk-", 12, true) {
        return Some(end);
    }
    for pfx in [&b"sk_live_"[..], &b"rk_live_"[..]] {
        if let Some(end) = check_cs(pfx, 12, false, false) {
            return Some(end);
        }
    }
    for pfx in [&b"npm_"[..], &b"hf_"[..]] {
        if let Some(end) = check_cs(pfx, 16, false, false) {
            return Some(end);
        }
    }
    for pfx in [
        &b"ghp_"[..],
        &b"gho_"[..],
        &b"ghu_"[..],
        &b"ghs_"[..],
        &b"ghr_"[..],
    ] {
        if let Some(end) = check_cs(pfx, 12, false, false) {
            return Some(end);
        }
    }
    for (pfx, allow_us, allow_dash) in [
        (&b"github_pat_"[..], true, false),
        (&b"AIza"[..], true, true),
        (&b"lin_api_"[..], true, true),
        (&b"e2b_"[..], true, true),
    ] {
        if let Some(end) = check_cs(pfx, 12, allow_us, allow_dash) {
            return Some(end);
        }
    }
    for pfx in [&b"AKIA"[..], &b"ASIA"[..]] {
        if rem.len() >= 20
            && rem.starts_with(pfx)
            && rem[4..20]
                .iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            && (rem.len() == 20 || !is_tok_char(rem[20]))
        {
            return Some(i + 20);
        }
    }
    for pfx in [
        &b"xoxb-"[..],
        &b"xoxa-"[..],
        &b"xoxp-"[..],
        &b"xoxr-"[..],
        &b"xoxs-"[..],
    ] {
        if let Some(end) = check_cs(pfx, 10, false, true) {
            return Some(end);
        }
    }
    if rem.starts_with(b"eyJ") {
        let mut p1 = 3;
        while p1 < rem.len() && is_tok_char(rem[p1]) {
            p1 += 1;
        }
        if p1 >= 13 && rem.get(p1..p1 + 4) == Some(b".eyJ") {
            let mut p2 = p1 + 4;
            while p2 < rem.len() && is_tok_char(rem[p2]) {
                p2 += 1;
            }
            if p2 >= p1 + 14 && rem.get(p2) == Some(&b'.') {
                let mut p3 = p2 + 1;
                while p3 < rem.len() && is_tok_char(rem[p3]) {
                    p3 += 1;
                }
                if p3 >= p2 + 11 {
                    return Some(i + p3);
                }
            }
        }
    }
    None
}

fn is_bare_value_delim(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b',' | b';' | b')' | b']' | b'}' | b'"' | b'\'')
}

fn match_auth_header(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
    if !is_word_boundary_before(bytes, i) {
        return None;
    }
    let rem = &bytes[i..];
    for scheme in [&b"bearer"[..], &b"basic"[..]] {
        if rem.len() > scheme.len() + 1
            && rem[..scheme.len()].eq_ignore_ascii_case(scheme)
            && is_horiz_space(rem[scheme.len()])
        {
            let mut j = scheme.len();
            while j < rem.len() && is_horiz_space(rem[j]) {
                j += 1;
            }
            let val_start = j;
            if rem[val_start..].starts_with(REDACTED.as_bytes()) {
                return None;
            }
            while j < rem.len() && !is_bare_value_delim(rem[j]) {
                j += 1;
            }
            if j > val_start {
                return Some((i + val_start, i + j));
            }
        }
    }
    None
}

fn is_unquoted_exempt_literal(val: &[u8]) -> bool {
    val == REDACTED.as_bytes()
        || val.eq_ignore_ascii_case(b"null")
        || val.eq_ignore_ascii_case(b"true")
        || val.eq_ignore_ascii_case(b"false")
        || val.eq_ignore_ascii_case(b"none")
}

fn match_sensitive_kv(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
    if i > 0 && bytes[i - 1].is_ascii_alphanumeric() {
        return None;
    }
    const KEYS: &[&[u8]] = &[
        b"secret_access_key",
        b"secret-access-key",
        b"client_secret",
        b"client-secret",
        b"access_token",
        b"access-token",
        b"private_key",
        b"private-key",
        b"secret_key",
        b"secret-key",
        b"auth_token",
        b"auth-token",
        b"password",
        b"api_key",
        b"api-key",
        b"apikey",
        b"passwd",
        b"secret",
        b"token",
    ];
    let rem = &bytes[i..];
    for key in KEYS {
        if rem.len() <= key.len() + 1 || !rem[..key.len()].eq_ignore_ascii_case(key) {
            continue;
        }
        let mut j = key.len();
        if j < rem.len() && matches!(rem[j], b'"' | b'\'') {
            j += 1;
        }
        while j < rem.len() && is_horiz_space(rem[j]) {
            j += 1;
        }
        if j >= rem.len() || !matches!(rem[j], b':' | b'=') {
            continue;
        }
        j += 1;
        while j < rem.len() && is_horiz_space(rem[j]) {
            j += 1;
        }
        if j >= rem.len() {
            continue;
        }
        if matches!(rem[j], b'"' | b'\'') {
            let quote = rem[j];
            let inner_start = j + 1;
            let mut k = inner_start;
            while k < rem.len() {
                if rem[k] == b'\\' && k + 1 < rem.len() {
                    k += 2;
                    continue;
                }
                if rem[k] == quote {
                    break;
                }
                k += 1;
            }
            if k > inner_start && &rem[inner_start..k] != REDACTED.as_bytes() {
                return Some((i + inner_start, i + k));
            }
            return None;
        }
        let val_start = j;
        if rem[val_start..].starts_with(REDACTED.as_bytes()) {
            return None;
        }
        while j < rem.len() && !is_bare_value_delim(rem[j]) {
            j += 1;
        }
        if j > val_start && !is_unquoted_exempt_literal(&rem[val_start..j]) {
            return Some((i + val_start, i + j));
        }
        return None;
    }
    None
}

fn match_pem_block(s: &str, i: usize) -> Option<usize> {
    let rem = &s[i..];
    if !rem.starts_with("-----BEGIN ") {
        return None;
    }
    let header_end = rem[11..].find("-----").map(|p| 11 + p + 5)?;
    if !rem[..header_end].contains("PRIVATE KEY") {
        return None;
    }
    if let Some(end_pos) = rem[header_end..].find("-----END ") {
        let after_end = header_end + end_pos + 9;
        if let Some(close) = rem[after_end..].find("-----") {
            return Some(i + after_end + close + 5);
        }
    }
    Some(s.len())
}

fn match_url_creds(s: &str, i: usize) -> Option<(usize, usize)> {
    let rem = &s[i..];
    if !rem.starts_with("://") {
        return None;
    }
    let body = &rem[3..];
    let mut colon = None;
    for (idx, b) in body.bytes().enumerate() {
        if b.is_ascii_whitespace() || b == b'/' {
            return None;
        }
        if b == b':' && colon.is_none() && idx > 0 {
            colon = Some(idx);
        } else if b == b'@' {
            if let Some(c) = colon
                && idx > c + 1
            {
                return Some((i + 3, i + 3 + idx));
            }
            return None;
        }
    }
    None
}

pub(super) fn redact_secrets_impl(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if let Some(end) = match_pem_block(input, i) {
            out.push_str(REDACTED);
            i = end;
            continue;
        }
        if let Some((start, end)) = match_url_creds(input, i) {
            out.push_str(&input[i..start]);
            out.push_str(REDACTED);
            i = end;
            continue;
        }
        if let Some((start, end)) = match_auth_header(bytes, i) {
            out.push_str(&input[i..start]);
            out.push_str(REDACTED);
            i = end;
            continue;
        }
        if let Some((start, end)) = match_sensitive_kv(bytes, i) {
            out.push_str(&input[i..start]);
            out.push_str(REDACTED);
            i = end;
            continue;
        }
        if let Some(end) = match_prefixed_secret(bytes, i) {
            out.push_str(REDACTED);
            i = end;
            continue;
        }
        if let Some(ch) = input[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn snap_out_of_redacted_end(s: &str, mut cut_byte: usize) -> usize {
    let mut search_from = 0;
    while let Some(rel) = s[search_from..].find(REDACTED) {
        let start = search_from + rel;
        let end = start + REDACTED.len();
        if start < cut_byte && cut_byte < end {
            cut_byte = start;
            break;
        }
        search_from = end;
    }
    cut_byte
}

pub(super) fn sanitize_truncated_impl(input: &str, max_chars: usize) -> String {
    let redacted = redact_secrets_impl(input);
    let mut cleaned = String::with_capacity(redacted.len().min(max_chars.saturating_mul(4)));
    let mut prev_space = true;
    for ch in redacted.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space {
                cleaned.push(' ');
                prev_space = true;
            }
        } else {
            cleaned.push(ch);
            prev_space = false;
        }
    }
    let trimmed = cleaned.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let take_chars = max_chars.saturating_sub(1);
    let raw_cut_byte = trimmed
        .char_indices()
        .nth(take_chars)
        .map(|(idx, _)| idx)
        .unwrap_or(trimmed.len());
    let safe_cut = snap_out_of_redacted_end(trimmed, raw_cut_byte);
    let mut out = trimmed[..safe_cut].trim_end().to_string();
    if max_chars > 0 {
        out.push('…');
    }
    out
}

fn strip_md_list_prefix(line: &str) -> &str {
    let t = line.trim();
    for pfx in ["- ", "* ", "• ", "+ ", "### ", "## ", "# "] {
        if let Some(rest) = t.strip_prefix(pfx) {
            return rest.trim();
        }
    }
    let b = t.as_bytes();
    let mut d = 0;
    while d < b.len() && d < 3 && b[d].is_ascii_digit() {
        d += 1;
    }
    if d > 0 && b.get(d) == Some(&b'.') && b.get(d + 1) == Some(&b' ') {
        return t[d + 2..].trim();
    }
    t
}

fn is_horizontal_rule(t: &str) -> bool {
    let non_ws: Vec<char> = t.chars().filter(|c| !c.is_whitespace()).collect();
    non_ws.len() >= 3
        && (non_ws.iter().all(|&c| c == '-')
            || non_ws.iter().all(|&c| c == '*')
            || non_ws.iter().all(|&c| c == '_'))
}

fn strip_md_wrappers(s: &str) -> &str {
    s.trim().trim_start_matches(['*', '_', '`', '#']).trim()
}

fn is_explicit_trace_header(t: &str) -> bool {
    let clean = strip_md_wrappers(strip_md_list_prefix(t));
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

fn is_standalone_status_code(raw: &str) -> bool {
    let tok = raw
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

fn is_machine_receipt_kv_line(raw: &str) -> bool {
    if raw.starts_with('|')
        || raw.contains("ORCA_AGENT_SESSION_ID")
        || raw.contains("GraphQL issueArchive")
    {
        return true;
    }
    let clean = strip_md_wrappers(strip_md_list_prefix(raw));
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

pub(super) fn extract_summary_bullets_impl(
    body: Option<&str>,
    fallback_subject: &str,
) -> Vec<String> {
    let mut bullets = Vec::new();
    if let Some(raw) = body {
        let redacted = redact_secrets_impl(raw);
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
            if t.is_empty()
                || t.starts_with("# ")
                || t.starts_with("## ")
                || t.starts_with("### ")
                || t.starts_with("#### ")
                || t.starts_with("[orca-bot-relay ")
                || is_standalone_status_code(t)
                || is_machine_receipt_kv_line(t)
            {
                continue;
            }
            let item = sanitize_truncated_impl(strip_md_list_prefix(t), MAX_TEXT_FIELD_CHARS);
            if item.is_empty() {
                continue;
            }
            saw_valid_content = true;
            if bullets.last().is_some_and(|p| p == &item) {
                continue;
            }
            bullets.push(item);
            if bullets.len() >= MAX_SUMMARY_BULLETS {
                break;
            }
        }
    }
    if bullets.is_empty() {
        let subj = sanitize_truncated_impl(fallback_subject, MAX_TEXT_FIELD_CHARS);
        if !subj.is_empty() {
            bullets.push(subj);
        }
    }
    bullets
}

fn is_phase_boundary(bytes: &[u8], idx: usize) -> bool {
    idx == 0 || idx >= bytes.len() || !is_tok_char(bytes[idx])
}

/// Extracts an unambiguous `(phase, round)` pair from an inbound hop subject.
/// Checks explicit prefixed tokens (`plan-r<N>`, `fix-r<N>`, `review-r<N>`) before
/// short standalone tokens (`R<N>` -> review, `r<N>` -> dev).
pub(super) fn extract_phase_round(subject: &str) -> Option<(&'static str, u32)> {
    let bytes = subject.as_bytes();
    let mut explicit: Vec<(&'static str, u32)> = Vec::new();
    let mut short: Vec<(&'static str, u32)> = Vec::new();

    for i in 0..bytes.len() {
        if i > 0 && is_tok_char(bytes[i - 1]) {
            continue;
        }
        let rem = &bytes[i..];
        let mut matched_explicit = false;
        for (pfx, phase) in [
            (&b"plan-r"[..], "plan"),
            (&b"fix-r"[..], "fix"),
            (&b"review-r"[..], "review"),
        ] {
            if rem.len() > pfx.len() && rem[..pfx.len()].eq_ignore_ascii_case(pfx) {
                let mut j = pfx.len();
                while j < rem.len() && rem[j].is_ascii_digit() {
                    j += 1;
                }
                if j > pfx.len()
                    && is_phase_boundary(bytes, i + j)
                    && let Ok(n) = std::str::from_utf8(&rem[pfx.len()..j])
                        .unwrap_or("")
                        .parse::<u32>()
                    && n > 0
                {
                    if !explicit.contains(&(phase, n)) {
                        explicit.push((phase, n));
                    }
                    matched_explicit = true;
                }
            }
        }
        if !matched_explicit && rem.len() >= 2 && matches!(rem[0], b'r' | b'R') {
            let phase = if rem[0] == b'R' { "review" } else { "dev" };
            let mut j = 1;
            while j < rem.len() && rem[j].is_ascii_digit() {
                j += 1;
            }
            if j > 1
                && is_phase_boundary(bytes, i + j)
                && let Ok(n) = std::str::from_utf8(&rem[1..j]).unwrap_or("").parse::<u32>()
                && n > 0
                && !short.contains(&(phase, n))
            {
                short.push((phase, n));
            }
        }
    }

    if explicit.len() == 1 {
        return Some(explicit[0]);
    }
    if explicit.is_empty() && short.len() == 1 {
        return Some(short[0]);
    }
    None
}

fn staging_report_candidates(role: &str, subject: &str, issue: &str) -> Vec<String> {
    let Some((phase, n)) = extract_phase_round(subject) else {
        return Vec::new();
    };
    match (role, phase) {
        ("plan-verifier", "plan") => vec![format!("plan-verify-r{n}.md")],
        ("plan-verifier", "fix") => vec![format!("fix-verify-r{n}.md")],
        ("alyse", "plan") => vec![format!("alyse-note-r{n}.md")],
        ("alyse", "fix") => vec![format!("alyse-note-fix-r{n}.md")],
        ("alyse", "review") => vec![format!("alyse-note-review-r{n}.md")],
        ("developer", "dev" | "fix" | "review") => vec![format!("dev-r{n}.md")],
        ("reviewer", "review") => vec![format!("review-r{n}.md")],
        ("architect", _) => vec![
            format!("{issue}-research.md"),
            format!("handoff-architect-r{n}.md"),
        ],
        _ => Vec::new(),
    }
}

fn is_real_non_symlink_dir(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
}

fn read_safe_staging_file(path: &Path) -> Option<String> {
    let mut opts = OpenOptions::new();
    opts.read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let f = opts.open(path).ok()?;
    let meta = f.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_HISTORY_SEGMENT_BYTES as u64 {
        return None;
    }
    if meta.uid() != current_euid() {
        return None;
    }
    let mut buf = Vec::new();
    f.take((MAX_HISTORY_SEGMENT_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > MAX_HISTORY_SEGMENT_BYTES {
        return None;
    }
    String::from_utf8(buf).ok()
}

pub(super) fn read_staging_report_bullets(
    staging_root: &Path,
    project: &str,
    issue: &str,
    role: &str,
    subject: &str,
) -> Option<Vec<String>> {
    if !is_safe_single_segment(project) || !is_safe_single_segment(issue) {
        return None;
    }
    let proj_dir = staging_root.join(project);
    let iss_dir = proj_dir.join(issue);
    if !is_real_non_symlink_dir(staging_root)
        || !is_real_non_symlink_dir(&proj_dir)
        || !is_real_non_symlink_dir(&iss_dir)
    {
        return None;
    }
    for fname in staging_report_candidates(role, subject, issue) {
        if !is_safe_single_segment(&fname) {
            continue;
        }
        if let Some(md) = read_safe_staging_file(&iss_dir.join(&fname)) {
            let bullets = extract_summary_bullets_impl(Some(&md), subject);
            if !bullets.is_empty() {
                return Some(bullets);
            }
        }
    }
    None
}
