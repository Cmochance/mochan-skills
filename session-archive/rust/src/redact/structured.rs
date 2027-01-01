use std::collections::HashSet;
use std::io::{BufRead, BufReader, Cursor};
use std::sync::OnceLock;

use serde_json::{Value, json};

use crate::model::MAX_JSONL_LINE_BYTES;
use crate::redact::{REDACTED, redact_text};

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
            "passphrase",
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
