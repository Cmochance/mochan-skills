mod structured;

use std::sync::OnceLock;

use regex::{Captures, Regex};

pub use structured::{
    chunk_text, is_sensitive_rel_path, read_bounded_jsonl_line, redact_json_value,
    redact_structured_bytes,
};

pub(super) const REDACTED: &str = "[REDACTED]";
const MAX_TRUNCATED_PEM_LINES: usize = 128;
const MAX_PEM_BLOCK_BYTES: usize = 65_536;
const SENSITIVE_KV_KEYS: &str = "api[_-]?key|secret[_-]?key|client[_-]?secret|access[_-]?token|refresh[_-]?token|auth[_-]?token|id[_-]?token|session[_-]?token|bearer[_-]?token|private[_-]?key|x[_-]?api[_-]?key|set[_-]?cookie|authorization|cookie|credential(?:s)?|password|passwd|pwd|ct0|secret";

struct RedactPatterns {
    pem_begin_line: Regex,
    pem_end_line: Regex,
    pem_header_line: Regex,
    pem_b64_line: Regex,
    http_header_dq: Regex,
    http_header_sq: Regex,
    http_header_line: Regex,
    auth_basic: Regex,
    direct_tokens: Vec<Regex>,
    url_creds: Regex,
    kv_quoted_key_short: Regex,
    kv_assign: Regex,
    kv_unclosed_dq: Regex,
    kv_unclosed_sq: Regex,
    passphrase_dq: Regex,
    passphrase_sq: Regex,
    passphrase_line: Regex,
    passphrase_inline: Regex,
}

fn patterns() -> &'static RedactPatterns {
    static PATS: OnceLock<RedactPatterns> = OnceLock::new();
    PATS.get_or_init(|| RedactPatterns {
        pem_begin_line: Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----")
            .expect("pem_begin_line regex"),
        pem_end_line: Regex::new(r"-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----")
            .expect("pem_end_line regex"),
        pem_header_line: Regex::new(r"^[A-Za-z0-9-]+:\s*[^\r\n]+$").expect("pem_header_line"),
        pem_b64_line: Regex::new(r"^(?:[A-Za-z0-9+/=]{16,}|=[A-Za-z0-9+/]{4})$")
            .expect("pem_b64_line"),
        http_header_dq: Regex::new(
            r#"(?i)("(?:(?:Proxy-)?Authorization|Cookie|Set-Cookie|X-API-Key)\s*:\s*)([^"\r\n]+)(")"#,
        )
        .expect("http_header_dq"),
        http_header_sq: Regex::new(
            r#"(?i)('(?:(?:Proxy-)?Authorization|Cookie|Set-Cookie|X-API-Key)\s*:\s*)([^'\r\n]+)(')"#,
        )
        .expect("http_header_sq"),
        http_header_line: Regex::new(
            r"(?im)^([ \t]*(?:[-*>][ \t]*)?(?:(?:Proxy-)?Authorization|Cookie|Set-Cookie|X-API-Key)[ \t]*:[ \t]*)([^\r\n]+)$",
        )
        .expect("http_header_line"),
        auth_basic: Regex::new(
            r#"(?i)(\b(?:Proxy-)?Authorization["']?\s*[:=]\s*["']?)Basic\s+[A-Za-z0-9+/]{8,}={0,2}"#,
        )
        .expect("auth_basic"),
        direct_tokens: vec![
            Regex::new(r"(?i)\bsk-[A-Za-z0-9_-]{12,}\b").unwrap(),
            Regex::new(r"\b(?:sk|rk)_live_[A-Za-z0-9]{12,}\b").unwrap(),
            Regex::new(r"\b(?:npm|hf)_[A-Za-z0-9]{16,}\b").unwrap(),
            Regex::new(r"\bgh[oprsu]_[A-Za-z0-9]{12,}\b").unwrap(),
            Regex::new(r"\bgithub_pat_[A-Za-z0-9_]{12,}\b").unwrap(),
            Regex::new(r"\blin_api_[A-Za-z0-9]{16,}\b").unwrap(),
            Regex::new(r"\be2b_[A-Za-z0-9_-]{16,}\b").unwrap(),
            Regex::new(r"\bxai-[A-Za-z0-9_-]{16,}\b").unwrap(),
            Regex::new(r"\bAIza[A-Za-z0-9_-]{12,}\b").unwrap(),
            Regex::new(r"\b(?:AKIA|ASIA)[A-Z0-9]{16}\b").unwrap(),
            Regex::new(r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b").unwrap(),
            Regex::new(r"\bAGE-SECRET-KEY-1[A-Z0-9]{30,}\b").unwrap(),
            Regex::new(r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b")
                .unwrap(),
            Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._~+/-]{12,}=*\b").unwrap(),
        ],
        url_creds: Regex::new(r"://[^/\s:@]+:[^/\s@]+@").unwrap(),
        kv_quoted_key_short: Regex::new(&format!(
            r#"(?i)((?:(?:^|[^A-Za-z0-9_-])(?:--)?)(?:"(?:{SENSITIVE_KV_KEYS})"|'(?:{SENSITIVE_KV_KEYS})')\s*[:=]\s*)(?:"((?:\\[^\r\n]|[^"\\\r\n])+)"|'((?:\\[^\r\n]|[^'\\\r\n])+)')"#
        ))
        .expect("kv_quoted_key_short"),
        kv_assign: Regex::new(&format!(
            r#"(?i)((?:(?:^|[^A-Za-z0-9_-])(?:--)?)(?:(?:"(?:{SENSITIVE_KV_KEYS})"|'(?:{SENSITIVE_KV_KEYS})'|(?:{SENSITIVE_KV_KEYS}))\s*[:=]\s*))(?:"((?:\\[^\r\n]|[^"\\\r\n]){{4,}})"|'((?:\\[^\r\n]|[^'\\\r\n]){{4,}})'|((?:[^\s,;'"\[\]\}}]*\[REDACTED\])+[^\s,;'"\[\]\}}]*|[^\s,;'"\[\]\}}]{{6,}}))"#
        ))
        .expect("kv_assign"),
        kv_unclosed_dq: Regex::new(&format!(
            r#"(?i)((?:(?:^|[^A-Za-z0-9_-])(?:--)?)(?:"(?:{SENSITIVE_KV_KEYS}|passphrase)"|'(?:{SENSITIVE_KV_KEYS}|passphrase)'|(?:{SENSITIVE_KV_KEYS}|passphrase))\s*[:=]\s*)"((?:\\[^\r\n]|[^"\\\r\n])+|(?:\\[^\r\n]|[^"\\\r\n])*\\)$"#
        ))
        .expect("kv_unclosed_dq"),
        kv_unclosed_sq: Regex::new(&format!(
            r#"(?i)((?:(?:^|[^A-Za-z0-9_-])(?:--)?)(?:"(?:{SENSITIVE_KV_KEYS}|passphrase)"|'(?:{SENSITIVE_KV_KEYS}|passphrase)'|(?:{SENSITIVE_KV_KEYS}|passphrase))\s*[:=]\s*)'((?:\\[^\r\n]|[^'\\\r\n])+|(?:\\[^\r\n]|[^'\\\r\n])*\\)$"#
        ))
        .expect("kv_unclosed_sq"),
        passphrase_dq: Regex::new(
            r#"(?i)((?:^|[^A-Za-z0-9_-]|(?:^|[ \t])--)(?:"passphrase"|'passphrase'|passphrase)[ \t]*[:=][ \t]*)"((?:\\.|[^"\\\r\n])+)""#,
        )
        .expect("passphrase_dq"),
        passphrase_sq: Regex::new(
            r#"(?i)((?:^|[^A-Za-z0-9_-]|(?:^|[ \t])--)(?:"passphrase"|'passphrase'|passphrase)[ \t]*[:=][ \t]*)'((?:\\.|[^'\\\r\n])+)'"#,
        )
        .expect("passphrase_sq"),
        passphrase_line: Regex::new(
            r#"(?im)^([ \t]*(?:export[ \t]+)?(?:"passphrase"|'passphrase'|passphrase)[ \t]*[:=][ \t]*)([^"'\r\n,;]+)$"#,
        )
        .expect("passphrase_line"),
        passphrase_inline: Regex::new(
            r#"(?i)((?:^|[^A-Za-z0-9_-]|(?:^|[ \t])--)(?:"passphrase"|'passphrase'|passphrase)[ \t]*[:=][ \t]*)(\[REDACTED\]|[^\s,;'"}\]]+)"#,
        )
        .expect("passphrase_inline"),
    })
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
            out.push_str(&input[pos..begin.end()]);
            pos = begin.end();
        }
    }
    (out, count)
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
            out.push_str(&line[..m.start()]);
            out.push_str(REDACTED);
            if line.ends_with('\n') {
                out.push('\n');
            }
            count += 1;
            i += 1;
            let mut consumed = 0usize;
            let mut seen_b64 = false;
            while i < lines.len() && consumed < MAX_TRUNCATED_PEM_LINES {
                let t = lines[i].trim_end_matches(['\r', '\n']).trim();
                if t.is_empty() {
                    if !seen_b64
                        && let Some(next_line) = lines.get(i + 1)
                        && pats
                            .pem_b64_line
                            .is_match(next_line.trim_end_matches(['\r', '\n']).trim())
                    {
                        i += 1;
                        consumed += 1;
                        continue;
                    }
                    break;
                }
                if pats.pem_b64_line.is_match(t) {
                    seen_b64 = true;
                    i += 1;
                    consumed += 1;
                } else if !seen_b64 && pats.pem_header_line.is_match(t) {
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

pub fn redact_text(input: &str) -> (String, usize) {
    let pats = patterns();
    let mut total = 0usize;

    // 1. Non-greedy complete PEM / PGP private key blocks (bounded 64 KiB)
    let (mut cur, complete_cnt) = redact_complete_pem_blocks(input, pats);
    total += complete_cnt;

    // 2. Truncated PEM / PGP blocks (tolerates single blank line after armor headers before b64)
    let (after_trunc, trunc_cnt) = redact_truncated_pem_blocks(&cur, pats);
    cur = after_trunc;
    total += trunc_cnt;

    // 3. HTTP Auth/Cookie/X-API-Key headers (quoted and bare line-start) BEFORE kv_assign
    for re in [&pats.http_header_dq, &pats.http_header_sq] {
        cur = re
            .replace_all(&cur, |caps: &Captures| {
                if caps[2].trim() == REDACTED {
                    return caps[0].to_string();
                }
                total += 1;
                format!("{}{REDACTED}{}", &caps[1], &caps[3])
            })
            .into_owned();
    }
    cur = pats
        .http_header_line
        .replace_all(&cur, |caps: &Captures| {
            let v = caps[2].trim();
            if v == REDACTED || v == "\"[REDACTED]\"" || v == "'[REDACTED]'" {
                return caps[0].to_string();
            }
            total += 1;
            format!("{}{REDACTED}", &caps[1])
        })
        .into_owned();

    // 4. Context-scoped Authorization Basic credentials
    cur = pats
        .auth_basic
        .replace_all(&cur, |caps: &Captures| {
            total += 1;
            format!("{}{REDACTED}", &caps[1])
        })
        .into_owned();

    // 5. Direct token prefixes & protocol credentials
    for re in &pats.direct_tokens {
        cur = re
            .replace_all(&cur, |_: &Captures| {
                total += 1;
                REDACTED
            })
            .into_owned();
    }

    // 6. URL credentials `://user:pass@`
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

    // 7. Quoted sensitive key short/escaped closed quoted values (>=1 char) + general kv_assign
    cur = pats
        .kv_quoted_key_short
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
            caps[0].to_string()
        })
        .into_owned();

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

    // 8. Dedicated `passphrase` rules (>=1 char, spaces, escaped quotes, idempotent)
    cur = pats
        .passphrase_dq
        .replace_all(&cur, |caps: &Captures| {
            if caps[2].trim() == REDACTED {
                return caps[0].to_string();
            }
            total += 1;
            format!("{}\"{REDACTED}\"", &caps[1])
        })
        .into_owned();
    cur = pats
        .passphrase_sq
        .replace_all(&cur, |caps: &Captures| {
            if caps[2].trim() == REDACTED {
                return caps[0].to_string();
            }
            total += 1;
            format!("{}'{REDACTED}'", &caps[1])
        })
        .into_owned();
    cur = pats
        .passphrase_line
        .replace_all(&cur, |caps: &Captures| {
            let v = caps[2].trim();
            if v.is_empty() || v == REDACTED {
                return caps[0].to_string();
            }
            total += 1;
            format!("{}{REDACTED}", &caps[1])
        })
        .into_owned();
    cur = pats
        .passphrase_inline
        .replace_all(&cur, |caps: &Captures| {
            if caps[2].trim() == REDACTED {
                return caps[0].to_string();
            }
            total += 1;
            format!("{}{REDACTED}", &caps[1])
        })
        .into_owned();

    // 9. Sensitive key unclosed quoted values redacted through EOL (preserving exact line endings)
    if cur.contains('"') || cur.contains('\'') {
        let mut rebuilt = String::with_capacity(cur.len());
        let mut changed = false;
        for (core, eol) in split_lines_with_eol(&cur) {
            let after_dq = pats.kv_unclosed_dq.replace_all(core, |caps: &Captures| {
                total += 1;
                changed = true;
                format!("{}\"{REDACTED}\"", &caps[1])
            });
            let after_sq = pats
                .kv_unclosed_sq
                .replace_all(&after_dq, |caps: &Captures| {
                    total += 1;
                    changed = true;
                    format!("{}'{REDACTED}'", &caps[1])
                });
            rebuilt.push_str(&after_sq);
            rebuilt.push_str(eol);
        }
        if changed {
            cur = rebuilt;
        }
    }

    (cur, total)
}

pub(crate) fn split_lines_with_eol(input: &str) -> Vec<(&str, &str)> {
    let bytes = input.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            let eol_end = if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i + 2
            } else {
                i + 1
            };
            out.push((&input[start..i], &input[i..eol_end]));
            i = eol_end;
            start = eol_end;
        } else if bytes[i] == b'\n' {
            out.push((&input[start..i], &input[i..i + 1]));
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    if start < bytes.len() {
        out.push((&input[start..], ""));
    }
    out
}
