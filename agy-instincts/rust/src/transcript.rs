//! Zero-hook incremental `transcript.jsonl` scanner with 0-token signal extraction
//! and secret redaction.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Value, json};

pub const DEFAULT_MAX_PAYLOAD_BYTES: usize = 12 * 1024;
const MAX_SNIPPET_CHARS: usize = 320;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignalEvent {
    pub kind: &'static str,
    pub conversation_id: String,
    pub summary: String,
}

impl SignalEvent {
    pub fn to_json(&self) -> Value {
        json!({
            "kind": self.kind,
            "conversation_id": self.conversation_id,
            "summary": self.summary,
        })
    }
}

#[derive(Debug, Clone)]
pub struct ScanReport {
    pub files_scanned: usize,
    pub bytes_read: u64,
    pub signals: Vec<SignalEvent>,
    pub updated_watermarks: BTreeMap<String, u64>,
}

pub fn default_agy_data_dir() -> PathBuf {
    if let Ok(raw) = std::env::var("AGY_DATA_DIR") {
        let t = raw.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    let home = std::env::var("HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    home.join(".gemini").join("antigravity-cli")
}

pub fn redact_secrets(input: &str) -> String {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    let pats = PATTERNS.get_or_init(|| {
        vec![
            Regex::new(r"(?i)\bsk-[A-Za-z0-9_-]{12,}\b").unwrap(),
            Regex::new(r"\b(?:sk|rk)_live_[A-Za-z0-9]{12,}\b").unwrap(),
            Regex::new(r"\b(?:gh[oprsu]_[A-Za-z0-9]{12,}|github_pat_[A-Za-z0-9_]{12,})\b").unwrap(),
            Regex::new(r"\bAIza[A-Za-z0-9_-]{12,}\b").unwrap(),
            Regex::new(r"\b(?:AKIA|ASIA)[A-Z0-9]{16}\b").unwrap(),
            Regex::new(r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b").unwrap(),
            Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._~+/-]{12,}=*\b").unwrap(),
            Regex::new(
                r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
            )
            .unwrap(),
        ]
    });
    let mut out = input.to_string();
    for re in pats {
        out = re.replace_all(&out, "[REDACTED]").into_owned();
    }
    out
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let single_line = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for (idx, ch) in single_line.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn extract_user_request(content: &str) -> &str {
    if let Some(start) = content.find("<USER_REQUEST>") {
        let after = &content[start + "<USER_REQUEST>".len()..];
        if let Some(end) = after.find("</USER_REQUEST>") {
            return after[..end].trim();
        }
    }
    content.trim()
}

fn looks_like_correction(text: &str) -> bool {
    let lower = text.to_lowercase();
    const CUES: &[&str] = &[
        "不要",
        "别用",
        "不对",
        "错了",
        "应该用",
        "改用",
        "其实是",
        "不要这样",
        "换成",
        "instead of",
        "don't use",
        "do not use",
        "actually,",
        "no, ",
        "stop using",
        "/learn",
    ];
    CUES.iter().any(|c| lower.contains(c))
}

fn looks_like_error_output(text: &str) -> bool {
    text.contains("Command exited with code ") && !text.contains("Command exited with code 0")
        || text.contains("error[E")
        || text.contains("FAILED")
        || text.contains("Traceback (most recent call last)")
        || text.contains("SyntaxError:")
}

/// Incrementally scan all `transcript.jsonl` files under `<agy_data_dir>/brain/`.
pub fn scan_transcripts(
    agy_data_dir: &Path,
    prev_watermarks: &BTreeMap<String, u64>,
    max_payload_bytes: usize,
) -> ScanReport {
    let brain_dir = agy_data_dir.join("brain");
    let mut watermarks = prev_watermarks.clone();
    let mut signals: Vec<SignalEvent> = Vec::new();
    let mut files_scanned = 0usize;
    let mut total_bytes_read = 0u64;
    let mut payload_bytes = 0usize;

    let Ok(rd) = fs::read_dir(&brain_dir) else {
        return ScanReport {
            files_scanned: 0,
            bytes_read: 0,
            signals,
            updated_watermarks: watermarks,
        };
    };

    let mut convs: Vec<(String, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if !p.is_dir() {
                return None;
            }
            let cid = e.file_name().to_string_lossy().into_owned();
            let t = p
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            if t.is_file() { Some((cid, t)) } else { None }
        })
        .collect();
    convs.sort_by(|a, b| a.0.cmp(&b.0));

    for (cid, t_path) in convs {
        let Ok(meta) = fs::symlink_metadata(&t_path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            continue;
        }
        let file_len = meta.len();
        let prev_off = watermarks.get(&cid).copied().unwrap_or(0);
        let start_off = if file_len < prev_off { 0 } else { prev_off };
        if file_len == start_off {
            continue;
        }

        let Ok(mut file) = File::open(&t_path) else {
            continue;
        };
        if file.seek(SeekFrom::Start(start_off)).is_err() {
            continue;
        }
        files_scanned += 1;
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        let mut buf = Vec::new();
        let mut current_off = start_off;

        let mut pending_error: Option<(usize, String)> = None;
        let mut step_idx = 0usize;
        let mut recent_tools: Vec<String> = Vec::new();
        let mut pair_counts: HashMap<String, usize> = HashMap::new();

        loop {
            buf.clear();
            let Ok(n) = reader.read_until(b'\n', &mut buf) else {
                break;
            };
            if n == 0 {
                break;
            }
            // Only advance watermark over complete newline-terminated JSONL lines.
            if !buf.ends_with(b"\n") {
                break;
            }
            current_off += n as u64;
            total_bytes_read += n as u64;

            let line = String::from_utf8_lossy(&buf);
            let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            step_idx += 1;
            let etype = entry.get("type").and_then(Value::as_str).unwrap_or("");

            match etype {
                "USER_INPUT" => {
                    if let Some(content) = entry.get("content").and_then(Value::as_str) {
                        let req = extract_user_request(content);
                        if looks_like_correction(req) && payload_bytes < max_payload_bytes {
                            let summary = truncate_chars(&redact_secrets(req), MAX_SNIPPET_CHARS);
                            payload_bytes += summary.len() + 48;
                            signals.push(SignalEvent {
                                kind: "user_correction",
                                conversation_id: cid.clone(),
                                summary,
                            });
                        }
                    }
                }
                "PLANNER_RESPONSE" => {
                    if let Some(tcs) = entry.get("tool_calls").and_then(Value::as_array) {
                        for tc in tcs {
                            if let Some(name) = tc.get("name").and_then(Value::as_str) {
                                if let Some(prev) = recent_tools.last() {
                                    let pair = format!("{prev} -> {name}");
                                    *pair_counts.entry(pair).or_insert(0) += 1;
                                }
                                recent_tools.push(name.to_string());
                            }
                        }
                    }
                }
                "GENERIC" => {
                    if let Some(content) = entry.get("content").and_then(Value::as_str) {
                        if looks_like_error_output(content) {
                            let snippet =
                                truncate_chars(&redact_secrets(content), MAX_SNIPPET_CHARS);
                            pending_error = Some((step_idx, snippet));
                        } else if let Some((err_step, err_snippet)) = pending_error.take()
                            && step_idx.saturating_sub(err_step) <= 6
                            && content.contains("Command exited with code 0")
                            && payload_bytes < max_payload_bytes
                        {
                            let summary = format!(
                                "Recovered after error: {err_snippet} -> resolved via {}",
                                recent_tools
                                    .iter()
                                    .rev()
                                    .take(3)
                                    .cloned()
                                    .collect::<Vec<_>>()
                                    .into_iter()
                                    .rev()
                                    .collect::<Vec<_>>()
                                    .join(" -> ")
                            );
                            let summary = truncate_chars(&summary, MAX_SNIPPET_CHARS);
                            payload_bytes += summary.len() + 48;
                            signals.push(SignalEvent {
                                kind: "error_resolution",
                                conversation_id: cid.clone(),
                                summary,
                            });
                        }
                    }
                }
                _ => {}
            }
        }

        // Emit repeated tool sequences observed >= 3 times in this delta.
        let mut repeated: Vec<(String, usize)> =
            pair_counts.into_iter().filter(|(_, c)| *c >= 3).collect();
        repeated.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        for (pair, count) in repeated.into_iter().take(3) {
            if payload_bytes >= max_payload_bytes {
                break;
            }
            let summary = format!("Repeated tool pattern ({count}x): {pair}");
            payload_bytes += summary.len() + 48;
            signals.push(SignalEvent {
                kind: "repeated_workflow",
                conversation_id: cid.clone(),
                summary,
            });
        }

        watermarks.insert(cid, current_off);
    }

    ScanReport {
        files_scanned,
        bytes_read: total_bytes_read,
        signals,
        updated_watermarks: watermarks,
    }
}
