use std::fs;
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::config::PackagingConfig;
use crate::fs_guard::{hash_file_sha256, open_regular_nofollow};
use crate::model::{
    ArchiveError, Completeness, ExtractedSession, MAX_CHUNK_CHARS, MAX_JSONL_LINE_BYTES,
    MAX_SESSION_CHUNKS, PreparedContent, PreparedFile, SessionCandidate, SessionChunk, SessionMeta,
    SessionSource, SourceFileStat, SourceFilter, SourceKind, SourceSnapshot, canonical_session_id,
    sha256_hex,
};
use crate::redact::{
    chunk_text, is_sensitive_rel_path, read_bounded_jsonl_line, redact_json_value,
    redact_structured_bytes, redact_text,
};
use crate::source_local::parse_timestamp_ms;
use crate::source_orca::{file_mtime_ms, file_mtime_ns, finalize_extracted_within_limits};

pub struct CodexSource {
    pub codex_sessions_dir: PathBuf,
}

impl CodexSource {
    pub fn new(codex_sessions_dir: PathBuf) -> Self {
        Self { codex_sessions_dir }
    }
}

fn collect_codex_jsonl_files(cur: &Path, out: &mut Vec<PathBuf>) -> Result<(), ArchiveError> {
    let mut entries = Vec::new();
    for entry_res in fs::read_dir(cur)? {
        entries.push(entry_res?);
    }
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let p = entry.path();
        let m = fs::symlink_metadata(&p)?;
        if m.file_type().is_symlink() {
            continue;
        }
        if m.file_type().is_dir() {
            collect_codex_jsonl_files(&p, out)?;
        } else if m.file_type().is_file() && p.extension().and_then(|e| e.to_str()) == Some("jsonl")
        {
            out.push(p);
        }
    }
    Ok(())
}

fn peek_codex_raw_id(root: &Path, file_path: &Path) -> String {
    if let Ok((file, _)) = open_regular_nofollow(file_path) {
        let mut reader = BufReader::new(file);
        if let Ok((n, _, Some(raw))) = read_bounded_jsonl_line(&mut reader, MAX_JSONL_LINE_BYTES)
            && n > 0
            && let Ok(s) = std::str::from_utf8(&raw)
            && let Ok(v) = serde_json::from_str::<Value>(s.trim())
            && v.get("type").and_then(Value::as_str) == Some("session_meta")
            && let Some(id) = v
                .get("payload")
                .and_then(|p| p.get("id"))
                .and_then(Value::as_str)
            && !id.is_empty()
            && !id.contains('\0')
            && !id.contains("..")
        {
            return id.to_string();
        }
    }
    let rel = file_path.strip_prefix(root).unwrap_or(file_path);
    let mut s = rel.to_string_lossy().into_owned();
    if let Some(stem) = s.strip_suffix(".jsonl") {
        s = stem.to_string();
    }
    s
}

impl SessionSource for CodexSource {
    fn source_kind(&self) -> SourceKind {
        SourceKind::Codex
    }

    fn scan_candidates(
        &self,
        filter: &SourceFilter,
    ) -> Result<Vec<SessionCandidate>, ArchiveError> {
        match fs::symlink_metadata(&self.codex_sessions_dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(ArchiveError::RuntimeIo(e.to_string())),
            Ok(m) if m.file_type().is_symlink() || !m.file_type().is_dir() => {
                return Err(ArchiveError::SafetyRefused(format!(
                    "codex sessions root is symlink or non-dir: {}",
                    self.codex_sessions_dir.display()
                )));
            }
            Ok(_) => {}
        }
        let mut files = Vec::new();
        collect_codex_jsonl_files(&self.codex_sessions_dir, &mut files)?;

        let mut out = Vec::new();
        for f in files {
            let meta = fs::symlink_metadata(&f)?;
            let updated_ms = file_mtime_ms(&meta);
            if let Some(days) = filter.older_than_days {
                let cutoff = filter.now_ms - (days as i64) * 86_400_000;
                if updated_ms > cutoff {
                    continue;
                }
            }
            let raw_id = peek_codex_raw_id(&self.codex_sessions_dir, &f);
            out.push(SessionCandidate {
                session_id: canonical_session_id(SourceKind::Codex, &raw_id),
                source: SourceKind::Codex,
                raw_id,
                updated_at_ms: updated_ms,
                is_open_or_active: false,
                local_path: Some(f),
            });
        }
        out.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        Ok(out)
    }

    fn extract_session(
        &self,
        candidate: &SessionCandidate,
        limits: &PackagingConfig,
    ) -> Result<ExtractedSession, ArchiveError> {
        let file_path = candidate.local_path.as_ref().ok_or_else(|| {
            ArchiveError::SessionNotFound(format!(
                "codex file missing for {}",
                candidate.session_id
            ))
        })?;
        let (file, meta) = open_regular_nofollow(file_path)?;
        let (raw_sha, raw_size) = hash_file_sha256(file_path)?;
        let file_mtime = file_mtime_ms(&meta);
        let rel_path = file_path
            .strip_prefix(&self.codex_sessions_dir)
            .unwrap_or(file_path)
            .to_string_lossy()
            .into_owned();

        let mut reader = BufReader::new(file);
        let mut chunks = Vec::new();
        let mut total_redactions = 0usize;
        let mut first_ts: Option<i64> = None;
        let mut last_ts: Option<i64> = None;
        let mut workspace = "unknown".to_string();
        let mut workspace_path_known = false;
        let mut title = format!("Codex {}", candidate.raw_id);
        let mut had_bad = false;
        let mut seq_counter = 0i64;

        loop {
            match read_bounded_jsonl_line(&mut reader, MAX_JSONL_LINE_BYTES) {
                Ok((0, _, _)) => break,
                Ok((_, _, None)) => had_bad = true,
                Ok((_, _, Some(raw))) => {
                    let Ok(s) = std::str::from_utf8(&raw) else {
                        had_bad = true;
                        continue;
                    };
                    let trimmed = s.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(mut val) = serde_json::from_str::<Value>(trimmed) else {
                        had_bad = true;
                        continue;
                    };
                    total_redactions += redact_json_value(&mut val);
                    let ts = val.get("timestamp").and_then(parse_timestamp_ms);
                    if let Some(t) = ts {
                        if first_ts.is_none() {
                            first_ts = Some(t);
                        }
                        last_ts = Some(last_ts.map_or(t, |c| c.max(t)));
                    }
                    let ev_type = val.get("type").and_then(Value::as_str).unwrap_or("event");
                    if ev_type == "session_meta"
                        && let Some(cwd) = val
                            .get("payload")
                            .and_then(|p| p.get("cwd"))
                            .and_then(Value::as_str)
                        && !cwd.is_empty()
                    {
                        let (cw, rc) = redact_text(cwd);
                        total_redactions += rc;
                        workspace_path_known = cw.starts_with('/');
                        workspace = cw;
                    }
                    if let Some(text) = extract_codex_event_text(&val)
                        && !text.trim().is_empty()
                    {
                        let (clean, rc) = redact_text(&text);
                        total_redactions += rc;
                        if title.starts_with("Codex ") {
                            title = clean
                                .lines()
                                .next()
                                .unwrap_or(&title)
                                .chars()
                                .take(80)
                                .collect();
                        }
                        for piece in chunk_text(&clean, MAX_CHUNK_CHARS) {
                            if chunks.len() >= MAX_SESSION_CHUNKS {
                                had_bad = true;
                                break;
                            }
                            chunks.push(SessionChunk {
                                seq: seq_counter,
                                kind: ev_type.to_string(),
                                role: val
                                    .get("payload")
                                    .and_then(|p| p.get("role"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("assistant")
                                    .to_string(),
                                created_at_ms: ts.unwrap_or(file_mtime),
                                text: piece,
                            });
                            seq_counter += 1;
                        }
                    }
                }
                Err(_) => {
                    had_bad = true;
                    break;
                }
            }
        }

        let max_single = limits.max_single_file_mib.saturating_mul(1024 * 1024);
        let mut prepared_files = Vec::new();
        let mut snapshot_files = Vec::new();
        let mut incomplete = had_bad;

        if is_sensitive_rel_path(&rel_path) || raw_size > max_single {
            incomplete = true;
        } else if let Ok(raw_bytes) = fs::read(file_path) {
            let (clean_bytes, rcnt, bad_pack) = redact_structured_bytes("jsonl", &raw_bytes);
            total_redactions += rcnt;
            if bad_pack {
                incomplete = true;
            }
            let clean_sha = sha256_hex(&clean_bytes);
            let clean_len = clean_bytes.len() as u64;
            prepared_files.push(PreparedFile {
                rel_path: rel_path.clone(),
                bytes: clean_len,
                sha256: clean_sha,
                redacted: true,
                is_media: false,
                is_resume_state: false,
                content: PreparedContent::Bytes(clean_bytes),
            });
            snapshot_files.push(SourceFileStat {
                rel_path,
                size: raw_size,
                mtime_ns: file_mtime_ns(&meta),
                raw_sha256: raw_sha,
            });
        } else {
            incomplete = true;
        }

        let created_at_ms = first_ts.unwrap_or(file_mtime);
        let updated_at_ms = last_ts.unwrap_or(0).max(file_mtime);
        let completeness = if incomplete {
            Completeness::IncompleteCapped
        } else {
            Completeness::Full
        };
        let snapshot = SourceSnapshot {
            source_dir_exists: true,
            tree_unprunable: false,
            max_tree_mtime_ms: file_mtime,
            updated_at_ms,
            journal_row_count: 0,
            journal_max_seq: 0,
            agy_tail_settled: false,
            files: snapshot_files,
            excluded_entries: Vec::new(),
        };
        let meta_out = SessionMeta {
            session_id: candidate.session_id.clone(),
            source: SourceKind::Codex,
            raw_id: candidate.raw_id.clone(),
            provider: "codex-cli".to_string(),
            title,
            workspace,
            workspace_path_known,
            created_at_ms,
            updated_at_ms,
            is_open_or_active: false,
            content_fingerprint: String::new(),
            completeness,
            redaction_count: total_redactions,
            local_source_bytes: raw_size,
            source_snapshot: snapshot,
        };
        let mut extracted = ExtractedSession {
            meta: meta_out,
            chunks,
            index_extras: Vec::new(),
            index_artifact_offset: 0,
            prepared_files,
            excluded_reasons: Vec::new(),
            header_exceeds_limit: false,
        };
        finalize_extracted_within_limits(&mut extracted, limits);
        Ok(extracted)
    }
}

fn extract_codex_event_text(val: &Value) -> Option<String> {
    let payload = val.get("payload")?;
    if let Some(m) = payload.get("message").and_then(Value::as_str) {
        return Some(m.to_string());
    }
    if let Some(t) = payload.get("text").and_then(Value::as_str) {
        return Some(t.to_string());
    }
    if let Some(arr) = payload.get("content").and_then(Value::as_array) {
        let mut out = Vec::new();
        for item in arr {
            if let Some(t) = item.get("text").and_then(Value::as_str) {
                out.push(t.to_string());
            }
        }
        if !out.is_empty() {
            return Some(out.join("\n"));
        }
    }
    None
}
