use std::collections::HashSet;
use std::io::{BufRead, BufReader, Cursor};
use std::sync::OnceLock;

use regex::{Captures, Regex};
use serde_json::{Value, json};

use crate::model::MAX_JSONL_LINE_BYTES;

const REDACTED: &str = "[REDACTED]";
const MAX_TRUNCATED_PEM_LINES: usize = 128;

struct RedactPatterns {
    pem_begin_line: Regex,
    pem_end_line: Regex,
    pem_header_line: Regex,
    pem_b64_line: Regex,
    direct_tokens: Vec<Regex>,
    url_creds: Regex,
    kv_assign: Regex,
}

const MAX_PEM_BLOCK_BYTES: usize = 65_536;

fn patterns() -> &'static RedactPatterns {
    static PATS: OnceLock<RedactPatterns> = OnceLock::new();
    PATS.get_or_init(|| RedactPatterns {
        pem_begin_line: Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----")
            .expect("pem_begin_line regex"),
        pem_end_line: Regex::new(r"-----END [A-Z0-9 ]*PRIVATE KEY-----")
            .expect("pem_end_line regex"),
        pem_header_line: Regex::new(r"^[A-Za-z0-9-]+:\s*[^\r\n]+$").expect("pem_header_line"),
        pem_b64_line: Regex::new(r"^[A-Za-z0-9+/=]{16,}$").expect("pem_b64_line"),
        direct_tokens: vec![
            Regex::new(r"(?i)\bsk-[A-Za-z0-9_-]{12,}\b").unwrap(),
            Regex::new(r"\b(?:sk|rk)_live_[A-Za-z0-9]{12,}\b").unwrap(),
            Regex::new(r"\b(?:npm|hf)_[A-Za-z0-9]{16,}\b").unwrap(),
            Regex::new(r"\bgh[oprsu]_[A-Za-z0-9]{12,}\b").unwrap(),
            Regex::new(r"\bgithub_pat_[A-Za-z0-9_]{12,}\b").unwrap(),
            Regex::new(r"\blin_api_[A-Za-z0-9]{16,}\b").unwrap(),
            Regex::new(r"\bAIza[A-Za-z0-9_-]{12,}\b").unwrap(),
            Regex::new(r"\b(?:AKIA|ASIA)[A-Z0-9]{16}\b").unwrap(),
            Regex::new(r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b").unwrap(),
            Regex::new(r"\bAGE-SECRET-KEY-1[A-Z0-9]{30,}\b").unwrap(),
            Regex::new(r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b")
                .unwrap(),
            Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._~+/-]{12,}=*\b").unwrap(),
        ],
        url_creds: Regex::new(r"://[^/\s:@]+:[^/\s@]+@").unwrap(),
        kv_assign: Regex::new(
            r#"(?i)(["']?(?:api[_-]?key|secret[_-]?key|client[_-]?secret|access[_-]?token|refresh[_-]?token|auth[_-]?token|session[_-]?token|private[_-]?key|password|passwd|pwd|ct0)["']?\s*[:=]\s*)(?:"([^"\\\r\n]{4,})"|'([^'\\\r\n]{4,})'|([^\s,;'"}\]]{6,}))"#,
        )
        .unwrap(),
    })
}

fn sensitive_json_keys() -> &'static HashSet<&'static str> {
    static KEYS: OnceLock<HashSet<&'static str>> = OnceLock::new();
    KEYS.get_or_init(|| {
        HashSet::from([
            "apikey",
            "secret",
            "secretkey",
            "clientsecret",
            "accesstoken",
            "refreshtoken",
            "authtoken",
            "idtoken",
            "sessiontoken",
            "bearertoken",
            "privatekey",
            "password",
            "passwd",
            "credential",
            "credentials",
            "cookie",
            "setcookie",
            "authorization",
            "ct0",
            "xapikey",
        ])
    })
}

fn normalize_key(key: &str) -> String {
    key.chars()
        .filter(|&c| c != '_' && c != '-')
        .flat_map(char::to_lowercase)
        .collect()
}

fn redact_truncated_pem_blocks(input: &str, pats: &RedactPatterns) -> (String, usize) {
    if !pats.pem_begin_line.is_match(input) {
        return (input.to_string(), 0);
    }
    let lines: Vec<&str> = input.split_inclusive('\n').collect();
    let mut out = String::with_capacity(input.len());
    let mut count = 0usize;
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        if let Some(m) = pats.pem_begin_line.find(line) {
            let prefix = &line[..m.start()];
            out.push_str(prefix);
            out.push_str(REDACTED);
            if line.ends_with('\n') {
                out.push('\n');
            }
            count += 1;
            i += 1;
            let mut consumed = 0usize;
            while i < lines.len() && consumed < MAX_TRUNCATED_PEM_LINES {
                let trimmed = lines[i].trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    break;
                }
                let t = trimmed.trim();
                if pats.pem_b64_line.is_match(t) || pats.pem_header_line.is_match(t) {
                    i += 1;
                    consumed += 1;
                } else {
                    break;
                }
            }
        } else {
            out.push_str(line);
            i += 1;
        }
    }
    (out, count)
}

fn redact_complete_pem_blocks(input: &str, pats: &RedactPatterns) -> (String, usize) {
    if !pats.pem_begin_line.is_match(input) {
        return (input.to_string(), 0);
    }
    let mut out = String::with_capacity(input.len());
    let mut count = 0usize;
    let mut pos = 0usize;
    while pos < input.len() {
        let Some(begin) = pats.pem_begin_line.find_at(input, pos) else {
            out.push_str(&input[pos..]);
            break;
        };
        let mut search_end = (begin.end() + MAX_PEM_BLOCK_BYTES).min(input.len());
        while search_end < input.len() && !input.is_char_boundary(search_end) {
            search_end += 1;
        }
        let window = &input[begin.end()..search_end];
        if let Some(end_m) = pats.pem_end_line.find(window) {
            out.push_str(&input[pos..begin.start()]);
            out.push_str(REDACTED);
            count += 1;
            pos = begin.end() + end_m.end();
        } else {
            // No matching END within 64 KiB; leave for truncated PEM handler
            out.push_str(&input[pos..begin.end()]);
            pos = begin.end();
        }
    }
    (out, count)
}

pub fn redact_text(input: &str) -> (String, usize) {
    let pats = patterns();
    let mut total = 0usize;

    // 1. Non-greedy complete PEM private key blocks (bounded 64 KiB) first
    let (mut cur, complete_cnt) = redact_complete_pem_blocks(input, pats);
    total += complete_cnt;

    // 2. Truncated PEM blocks (no END line) — strictly bounded armor lines, preserves trailing prose
    let (after_trunc, trunc_cnt) = redact_truncated_pem_blocks(&cur, pats);
    cur = after_trunc;
    total += trunc_cnt;

    // 3. Direct token prefixes & protocol credentials
    for re in &pats.direct_tokens {
        let replaced = re
            .replace_all(&cur, |_: &Captures| {
                total += 1;
                REDACTED
            })
            .into_owned();
        cur = replaced;
    }

    // 4. URL credentials `://user:pass@`
    cur = pats
        .url_creds
        .replace_all(&cur, |m: &Captures| {
            if &m[0] == "://[REDACTED]@" {
                m[0].to_string()
            } else {
                total += 1;
                "://[REDACTED]@".to_string()
            }
        })
        .into_owned();

    // 5. Quoted & unquoted key-value assignments (keep quotes closed, skip already redacted)
    cur = pats
        .kv_assign
        .replace_all(&cur, |caps: &Captures| {
            let prefix = &caps[1];
            if let Some(dq) = caps.get(2) {
                if dq.as_str() == REDACTED {
                    return caps[0].to_string();
                }
                total += 1;
                return format!("{prefix}\"{REDACTED}\"");
            }
            if let Some(sq) = caps.get(3) {
                if sq.as_str() == REDACTED {
                    return caps[0].to_string();
                }
                total += 1;
                return format!("{prefix}'{REDACTED}'");
            }
            if let Some(uq) = caps.get(4) {
                if uq.as_str() == REDACTED {
                    return caps[0].to_string();
                }
                total += 1;
                return format!("{prefix}{REDACTED}");
            }
            caps[0].to_string()
        })
        .into_owned();

    (cur, total)
}

pub fn redact_json_value(val: &mut Value) -> usize {
    let keys = sensitive_json_keys();
    let mut count = 0usize;
    match val {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                let norm = normalize_key(k);
                if keys.contains(norm.as_str()) {
                    let should_redact = match v {
                        Value::Null | Value::Bool(_) => false,
                        Value::String(s) => !s.is_empty() && s != REDACTED,
                        _ => true,
                    };
                    if should_redact {
                        *v = Value::String(REDACTED.to_string());
                        count += 1;
                        continue;
                    }
                }
                count += redact_json_value(v);
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                count += redact_json_value(item);
            }
        }
        Value::String(s) => {
            let trimmed = s.trim_start();
            if (trimmed.starts_with('{') || trimmed.starts_with('['))
                && let Ok(mut nested) = serde_json::from_str::<Value>(s)
            {
                let nested_cnt = redact_json_value(&mut nested);
                if nested_cnt > 0
                    && let Ok(rebuilt) = serde_json::to_string(&nested)
                {
                    *s = rebuilt;
                    count += nested_cnt;
                }
            }
            let (cleaned, txt_cnt) = redact_text(s);
            if txt_cnt > 0 {
                *s = cleaned;
                count += txt_cnt;
            }
        }
        _ => {}
    }
    count
}

pub fn read_bounded_jsonl_line<R: BufRead>(
    reader: &mut R,
    max_line_bytes: usize,
) -> std::io::Result<(usize, bool, Option<Vec<u8>>)> {
    let mut out = Vec::new();
    let mut consumed = 0usize;
    let mut oversized = false;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok((consumed, false, if oversized { None } else { Some(out) }));
        }
        if let Some(nl) = buf.iter().position(|&b| b == b'\n') {
            let take_len = nl + 1;
            consumed += take_len;
            if !oversized {
                if out.len() + take_len > max_line_bytes {
                    oversized = true;
                    out.clear();
                } else {
                    out.extend_from_slice(&buf[..take_len]);
                }
            }
            reader.consume(take_len);
            return Ok((consumed, true, if oversized { None } else { Some(out) }));
        } else {
            let avail = buf.len();
            consumed += avail;
            if !oversized {
                if out.len() + avail > max_line_bytes {
                    oversized = true;
                    out.clear();
                } else {
                    out.extend_from_slice(buf);
                }
            }
            reader.consume(avail);
        }
    }
}

pub fn redact_structured_bytes(ext: &str, bytes: &[u8]) -> (Vec<u8>, usize, bool) {
    let ext_lower = ext.to_ascii_lowercase();
    match ext_lower.as_str() {
        "json" => match std::str::from_utf8(bytes)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
        {
            Some(mut val) => {
                let cnt = redact_json_value(&mut val);
                match serde_json::to_vec(&val) {
                    Ok(out) => (out, cnt, false),
                    Err(_) => (
                        json!({"_redacted_skipped": "malformed_or_oversized_record", "line": 1})
                            .to_string()
                            .into_bytes(),
                        cnt,
                        true,
                    ),
                }
            }
            None => (
                json!({"_redacted_skipped": "malformed_or_oversized_record", "line": 1})
                    .to_string()
                    .into_bytes(),
                0,
                true,
            ),
        },
        "jsonl" | "ndjson" => {
            let mut reader = BufReader::new(Cursor::new(bytes));
            let mut out = Vec::with_capacity(bytes.len().min(64 * 1024));
            let mut total_redactions = 0usize;
            let mut had_bad = false;
            let mut line_no = 0usize;
            loop {
                match read_bounded_jsonl_line(&mut reader, MAX_JSONL_LINE_BYTES) {
                    Ok((0, _, _)) => break,
                    Ok((_, _, None)) => {
                        line_no += 1;
                        had_bad = true;
                        let rec = json!({
                            "_redacted_skipped": "malformed_or_oversized_record",
                            "line": line_no
                        });
                        out.extend_from_slice(rec.to_string().as_bytes());
                        out.push(b'\n');
                    }
                    Ok((_, _, Some(raw_line))) => {
                        line_no += 1;
                        let Ok(s) = std::str::from_utf8(&raw_line) else {
                            had_bad = true;
                            let rec = json!({
                                "_redacted_skipped": "malformed_or_oversized_record",
                                "line": line_no
                            });
                            out.extend_from_slice(rec.to_string().as_bytes());
                            out.push(b'\n');
                            continue;
                        };
                        let trimmed = s.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        match serde_json::from_str::<Value>(trimmed) {
                            Ok(mut val) => {
                                total_redactions += redact_json_value(&mut val);
                                if let Ok(line_json) = serde_json::to_string(&val) {
                                    out.extend_from_slice(line_json.as_bytes());
                                    out.push(b'\n');
                                } else {
                                    had_bad = true;
                                    let rec = json!({
                                        "_redacted_skipped": "malformed_or_oversized_record",
                                        "line": line_no
                                    });
                                    out.extend_from_slice(rec.to_string().as_bytes());
                                    out.push(b'\n');
                                }
                            }
                            Err(_) => {
                                had_bad = true;
                                let rec = json!({
                                    "_redacted_skipped": "malformed_or_oversized_record",
                                    "line": line_no
                                });
                                out.extend_from_slice(rec.to_string().as_bytes());
                                out.push(b'\n');
                            }
                        }
                    }
                    Err(_) => {
                        line_no += 1;
                        had_bad = true;
                        let rec = json!({
                            "_redacted_skipped": "malformed_or_oversized_record",
                            "line": line_no
                        });
                        out.extend_from_slice(rec.to_string().as_bytes());
                        out.push(b'\n');
                        break;
                    }
                }
            }
            (out, total_redactions, had_bad)
        }
        _ => match std::str::from_utf8(bytes) {
            Ok(s) => {
                let (cleaned, cnt) = redact_text(s);
                (cleaned.into_bytes(), cnt, false)
            }
            Err(_) => (b"[REDACTED_INVALID_UTF8]\n".to_vec(), 0, true),
        },
    }
}

pub fn is_sensitive_rel_path(rel_path: &str) -> bool {
    redact_text(rel_path).1 > 0
}

pub fn chunk_text(redacted: &str, max_chars: usize) -> Vec<String> {
    if redacted.is_empty() || max_chars == 0 {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_chars = 0usize;

    for line in redacted.split_inclusive('\n') {
        let line_chars = line.chars().count();
        if current_chars > 0 && current_chars + line_chars > max_chars {
            chunks.push(std::mem::take(&mut current));
            current_chars = 0;
        }
        if line_chars <= max_chars {
            current.push_str(line);
            current_chars += line_chars;
        } else {
            for ch in line.chars() {
                if current_chars >= max_chars {
                    chunks.push(std::mem::take(&mut current));
                    current_chars = 0;
                }
                current.push(ch);
                current_chars += 1;
            }
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}
