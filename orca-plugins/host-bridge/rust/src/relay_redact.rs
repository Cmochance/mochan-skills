//! Secret redaction, UTF-8 safe truncation, and JSON scrubbing for `workflow-relay-probe`.

use serde_json::{Map, Value};

const REDACTED: &str = "[REDACTED]";
const MAX_SCRUB_DEPTH: usize = 24;

const SENSITIVE_SUBSTRINGS: &[&str] = &[
    "token",
    "secret",
    "password",
    "passwd",
    "cookie",
    "apikey",
    "api_key",
    "privatekey",
    "private_key",
    "authorization",
    "credential",
];

fn is_tok_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

fn is_word_boundary_before(bytes: &[u8], i: usize) -> bool {
    i == 0 || !is_tok_char(bytes[i - 1])
}

fn is_horiz_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t')
}

fn is_bare_value_delim(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b',' | b';' | b')' | b']' | b'}' | b'"' | b'\'')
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

pub fn redact_text(input: &str) -> String {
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

fn snap_out_of_redacted_start(s: &str, mut start_byte: usize) -> usize {
    let mut search_from = 0;
    while let Some(rel) = s[search_from..].find(REDACTED) {
        let start = search_from + rel;
        let end = start + REDACTED.len();
        if start < start_byte && start_byte < end {
            start_byte = end;
            break;
        }
        search_from = end;
    }
    start_byte
}

pub fn sanitize_single_line(input: &str, max_chars: usize) -> String {
    let redacted = redact_text(input);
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
    let raw_cut = trimmed
        .char_indices()
        .nth(take_chars)
        .map(|(idx, _)| idx)
        .unwrap_or(trimmed.len());
    let safe_cut = snap_out_of_redacted_end(trimmed, raw_cut);
    let mut out = trimmed[..safe_cut].trim_end().to_string();
    if max_chars > 0 {
        out.push('…');
    }
    out
}

/// Keeps the trailing `<= max_bytes` bytes of `input`, aligned strictly on a UTF-8 char boundary
/// and never cutting into the middle of a `[REDACTED]` placeholder.
pub fn truncate_tail_utf8_bytes(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    let min_start = input.len().saturating_sub(max_bytes);
    let raw_start = input
        .char_indices()
        .map(|(idx, _)| idx)
        .find(|&idx| idx >= min_start)
        .unwrap_or(input.len());
    let safe_start = snap_out_of_redacted_start(input, raw_start);
    input[safe_start..].to_string()
}

pub fn scrub_json_value(val: Value, depth: usize) -> Value {
    if depth > MAX_SCRUB_DEPTH {
        return Value::Null;
    }
    match val {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                let lower = k.to_ascii_lowercase();
                if SENSITIVE_SUBSTRINGS.iter().any(|sub| lower.contains(sub)) {
                    out.insert(k, Value::String(REDACTED.to_string()));
                } else {
                    out.insert(k, scrub_json_value(v, depth + 1));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|v| scrub_json_value(v, depth + 1))
                .collect(),
        ),
        Value::String(s) => Value::String(redact_text(&s)),
        other => other,
    }
}
