use std::io::Read;

use serde_json::Value;

use crate::config::PackagingConfig;
use crate::crypto_pack::{ArchiveManifest, IncludedFileManifest};
use crate::model::{
    Completeness, ExcludedTreeDigest, ExclusionSummary, ExtractedSession, MAX_CHUNK_CHARS,
    MAX_JSONL_LINE_BYTES, MAX_SESSION_CHUNKS, POLICY_VERSION, PreparedContent, PreparedFile,
    SCHEMA_VERSION, SessionChunk, compute_content_fingerprint, path_digest,
};
use crate::redact::{chunk_text, redact_json_value, redact_text, split_lines_with_eol};

fn redact_hybrid_structured_text(text: &str) -> (String, usize) {
    let mut out = String::with_capacity(text.len());
    let mut total = 0usize;
    for (core, eol) in split_lines_with_eol(text) {
        let trimmed = core.trim();
        if (trimmed.starts_with('{') || trimmed.starts_with('['))
            && let Ok(mut val) = serde_json::from_str::<Value>(trimmed)
            && (val.is_object() || val.is_array())
        {
            let r = redact_json_value(&mut val);
            if r > 0
                && let Ok(rebuilt) = serde_json::to_string(&val)
            {
                out.push_str(&rebuilt);
                out.push_str(eol);
                total += r;
                continue;
            }
        }
        out.push_str(core);
        out.push_str(eol);
    }
    let (clean, r2) = redact_text(&out);
    (clean, total + r2)
}

const MAX_ORCA_BLOB_WIRE_BYTES: usize = MAX_JSONL_LINE_BYTES * 6 + 64;

fn parse_hex4(bytes: &[u8]) -> Option<u16> {
    if bytes.len() != 4 {
        return None;
    }
    let mut val = 0u16;
    for &b in bytes {
        let digit = match b {
            b'0'..=b'9' => (b - b'0') as u16,
            b'a'..=b'f' => (b - b'a' + 10) as u16,
            b'A'..=b'F' => (b - b'A' + 10) as u16,
            _ => return None,
        };
        val = (val << 4) | digit;
    }
    Some(val)
}

fn unescape_truncated_json_string(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let mut i = 1usize;
    let mut safe_end = 1usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x20 {
            return None;
        }
        if b == b'"' {
            if bytes[i + 1..]
                .iter()
                .all(|&c| matches!(c, b' ' | b'\t' | b'\r' | b'\n'))
            {
                return serde_json::from_str::<String>(&raw[..=i]).ok();
            }
            return None;
        }
        if b == b'\\' {
            let Some(&esc) = bytes.get(i + 1) else {
                break;
            };
            match esc {
                b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {
                    i += 2;
                    safe_end = i;
                }
                b'u' => {
                    let tail = &bytes[i + 2..];
                    if tail.len() < 4 {
                        if tail.iter().all(u8::is_ascii_hexdigit) {
                            break;
                        }
                        return None;
                    }
                    let code_unit = parse_hex4(&tail[..4])?;
                    if (0xDC00..=0xDFFF).contains(&code_unit) {
                        return None;
                    }
                    if (0xD800..=0xDBFF).contains(&code_unit) {
                        let rem = &bytes[i + 6..];
                        if rem.is_empty() {
                            break;
                        }
                        if rem[0] != b'\\' {
                            return None;
                        }
                        if rem.len() == 1 {
                            break;
                        }
                        if rem[1] != b'u' {
                            return None;
                        }
                        if rem.len() < 6 {
                            if rem[2..].iter().all(u8::is_ascii_hexdigit) {
                                break;
                            }
                            return None;
                        }
                        let low = parse_hex4(&rem[2..6])?;
                        if !(0xDC00..=0xDFFF).contains(&low) {
                            return None;
                        }
                        i += 12;
                        safe_end = i;
                    } else {
                        i += 6;
                        safe_end = i;
                    }
                }
                _ => return None,
            }
        } else {
            let ch_len = if b < 0x80 {
                1
            } else {
                raw[i..].chars().next()?.len_utf8()
            };
            i += ch_len;
            safe_end = i;
        }
    }
    let mut candidate = String::with_capacity(safe_end + 1);
    candidate.push_str(&raw[..safe_end]);
    candidate.push('"');
    serde_json::from_str::<String>(&candidate).ok()
}

pub fn decode_orca_output_blob(blob: &[u8]) -> (String, usize, bool) {
    if blob.is_empty() {
        return (String::new(), 0, false);
    }
    let max_wire = MAX_ORCA_BLOB_WIRE_BYTES as u64;
    let (mut raw_bytes, wire_truncated) =
        if blob.len() >= 5 && blob[0] == 0x01 && blob[1..5] == [0x28, 0xB5, 0x2F, 0xFD] {
            let Ok(dec) = zstd::stream::read::Decoder::new(&blob[1..]) else {
                return ("[UNDECODABLE_ZSTD_OUTPUT_BLOB]".to_string(), 0, true);
            };
            let mut out = Vec::new();
            if dec.take(max_wire + 1).read_to_end(&mut out).is_err() {
                return ("[UNDECODABLE_ZSTD_OUTPUT_BLOB]".to_string(), 0, true);
            }
            let trunc = out.len() as u64 > max_wire;
            if trunc {
                out.truncate(MAX_ORCA_BLOB_WIRE_BYTES);
            }
            (out, trunc)
        } else {
            let slice = if blob[0] == 0x00 { &blob[1..] } else { blob };
            let trunc = slice.len() as u64 > max_wire;
            let capped = &slice[..slice.len().min(MAX_ORCA_BLOB_WIRE_BYTES)];
            (capped.to_vec(), trunc)
        };

    if wire_truncated && let Err(e) = std::str::from_utf8(&raw_bytes) {
        if e.error_len().is_none() {
            raw_bytes.truncate(e.valid_up_to());
        } else {
            return ("[CORRUPT_OUTPUT_BLOB]".to_string(), 0, true);
        }
    }
    let Ok(utf8_str) = String::from_utf8(raw_bytes) else {
        return ("[CORRUPT_OUTPUT_BLOB]".to_string(), 0, true);
    };
    let mut text = if !wire_truncated {
        serde_json::from_str::<String>(&utf8_str).unwrap_or(utf8_str)
    } else if utf8_str.starts_with('"') {
        unescape_truncated_json_string(&utf8_str).unwrap_or(utf8_str)
    } else {
        utf8_str
    };
    let truncated = wire_truncated || text.len() > MAX_JSONL_LINE_BYTES;
    if text.len() > MAX_JSONL_LINE_BYTES {
        let mut cut = MAX_JSONL_LINE_BYTES;
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
    }
    let mut redactions = 0usize;
    let degraded = truncated;

    let trimmed = text.trim_start();
    let is_json_like_start = trimmed.starts_with('{') || trimmed.starts_with('[');
    if is_json_like_start
        && let Ok(mut val) = serde_json::from_str::<Value>(&text)
        && (val.is_object() || val.is_array())
    {
        redactions += redact_json_value(&mut val);
        if let Ok(rebuilt) = serde_json::to_string(&val) {
            text = rebuilt;
        }
        let (mut clean, r2) = redact_text(&text);
        redactions += r2;
        if truncated {
            clean.push_str("\n[TRUNCATED_STRUCTURED_OUTPUT_BLOB]");
        }
        text = clean;
    } else {
        let (mut clean, r2) = redact_hybrid_structured_text(&text);
        redactions += r2;
        if truncated {
            if is_json_like_start {
                clean.push_str("\n[TRUNCATED_STRUCTURED_OUTPUT_BLOB]");
            } else {
                clean.push_str("\n[TRUNCATED_OUTPUT_BLOB]");
            }
        }
        text = clean;
    }

    (text, redactions, degraded)
}

pub(crate) fn extract_journal_text(
    payload: &Value,
    col_kind: Option<&str>,
    col_role: Option<&str>,
    blob_text: &str,
) -> (String, String, String) {
    let body = payload.get("body").unwrap_or(payload);
    let kind = body
        .get("kind")
        .and_then(Value::as_str)
        .or(col_kind)
        .unwrap_or("message")
        .to_string();
    let role = body
        .get("role")
        .and_then(Value::as_str)
        .or(col_role)
        .unwrap_or("assistant")
        .to_string();

    let mut parts = Vec::new();
    match kind.as_str() {
        "message" => {
            if let Some(blocks) = body.get("blocks").and_then(Value::as_array) {
                for blk in blocks {
                    if let Some(t) = blk.get("text").and_then(Value::as_str)
                        && !t.trim().is_empty()
                    {
                        parts.push(t.to_string());
                    }
                }
            } else if let Some(t) = body.get("text").and_then(Value::as_str) {
                parts.push(t.to_string());
            }
        }
        "tool-call" => {
            if let Some(name) = body.get("name").and_then(Value::as_str) {
                parts.push(format!("tool:{name}"));
            }
            if let Some(inp) = body.get("input")
                && !inp.is_null()
            {
                parts.push(inp.to_string());
            }
            if let Some(out) = body.get("output").and_then(Value::as_str)
                && !out.is_empty()
            {
                parts.push(out.to_string());
            }
            if !blob_text.is_empty() {
                parts.push(blob_text.to_string());
            }
        }
        "diff" => {
            if let Some(path) = body.get("path").and_then(Value::as_str) {
                parts.push(format!("diff:{path}"));
            }
            if !blob_text.is_empty() {
                parts.push(blob_text.to_string());
            }
        }
        "question" => {
            if let Some(q) = body.get("question").and_then(Value::as_str)
                && !q.trim().is_empty()
            {
                parts.push(q.to_string());
            }
            if let Some(qs) = body.get("questions").and_then(Value::as_array) {
                for item in qs {
                    if let Some(h) = item.get("header").and_then(Value::as_str)
                        && !h.trim().is_empty()
                    {
                        parts.push(h.to_string());
                    }
                    if let Some(q) = item.get("question").and_then(Value::as_str)
                        && !q.trim().is_empty()
                    {
                        parts.push(q.to_string());
                    }
                    if let Some(opts) = item.get("options").and_then(Value::as_array) {
                        for opt in opts {
                            if let Some(lbl) = opt.get("label").and_then(Value::as_str)
                                && !lbl.trim().is_empty()
                            {
                                parts.push(lbl.to_string());
                            }
                        }
                    }
                }
            }
            if let Some(res) = body.get("resolution") {
                if let Some(s) = res.as_str() {
                    if !s.trim().is_empty() {
                        parts.push(s.to_string());
                    }
                } else if !res.is_null() {
                    parts.push(res.to_string());
                }
            }
            if parts.is_empty() {
                if let Some(t) = body
                    .get("text")
                    .or_else(|| body.get("message"))
                    .or_else(|| body.get("prompt"))
                    .and_then(Value::as_str)
                {
                    parts.push(t.to_string());
                } else if !blob_text.is_empty() {
                    parts.push(blob_text.to_string());
                }
            }
        }
        "status" => {
            if let Some(t) = body
                .get("text")
                .or_else(|| body.get("message"))
                .or_else(|| body.get("prompt"))
                .and_then(Value::as_str)
            {
                parts.push(t.to_string());
            } else if !blob_text.is_empty() {
                parts.push(blob_text.to_string());
            }
        }
        _ => {
            if let Some(t) = body.get("text").and_then(Value::as_str) {
                parts.push(t.to_string());
            }
            if !blob_text.is_empty() {
                parts.push(blob_text.to_string());
            }
        }
    }
    (kind, role, parts.join("\n"))
}

fn exact_serialized_manifest_bytes(extracted: &ExtractedSession) -> u64 {
    let included_files: Vec<IncludedFileManifest> = extracted
        .prepared_files
        .iter()
        .map(|pf| IncludedFileManifest {
            rel_path: pf.rel_path.clone(),
            bytes: pf.bytes,
            sha256: pf.sha256.clone(),
            redacted: pf.redacted,
            is_media: pf.is_media,
        })
        .collect();
    let manifest = ArchiveManifest {
        schema_version: SCHEMA_VERSION,
        policy_version: POLICY_VERSION,
        session_id: extracted.meta.session_id.clone(),
        source: extracted.meta.source,
        raw_id: extracted.meta.raw_id.clone(),
        provider: extracted.meta.provider.clone(),
        title: extracted.meta.title.clone(),
        workspace: extracted.meta.workspace.clone(),
        workspace_path_known: extracted.meta.workspace_path_known,
        created_at_ms: extracted.meta.created_at_ms,
        updated_at_ms: extracted.meta.updated_at_ms,
        content_fingerprint: extracted.meta.content_fingerprint.clone(),
        completeness: extracted.meta.completeness,
        redaction_count: extracted.meta.redaction_count,
        included_files,
        excluded_reasons: extracted.excluded_reasons.clone(),
    };
    serde_json::to_vec_pretty(&manifest)
        .map(|b| b.len() as u64)
        .unwrap_or(0)
}

fn bump_cap_exclusion(excluded_reasons: &mut Vec<ExclusionSummary>, skipped_bytes: u64) {
    if let Some(existing) = excluded_reasons
        .iter_mut()
        .find(|e| e.pattern == "archive_cap_exceeded")
    {
        existing.count += 1;
        existing.skipped_bytes = existing.skipped_bytes.saturating_add(skipped_bytes);
    } else {
        excluded_reasons.push(ExclusionSummary {
            pattern: "archive_cap_exceeded".to_string(),
            count: 1,
            skipped_bytes,
        });
    }
}

/// Enforces exact serialized `manifest.json` + `transcript.ndjson` + `files/*` entry & byte limits,
/// trimming tail files (and then chunks if needed), updating `Completeness::IncompleteCapped`,
/// and recomputing `meta.content_fingerprint` from the final `snapshot.files`.
pub(crate) fn finalize_extracted_within_limits(
    extracted: &mut ExtractedSession,
    limits: &PackagingConfig,
) {
    let max_bytes = limits.max_archive_unpacked_mib.saturating_mul(1024 * 1024);
    let max_entries = limits.max_archive_entries;

    let mut chunk_sizes: Vec<u64> = extracted
        .chunks
        .iter()
        .map(|ch| {
            serde_json::to_vec(ch)
                .map(|b| b.len() as u64 + 1)
                .unwrap_or(2)
        })
        .collect();
    let mut ndjson_bytes: u64 = chunk_sizes.iter().copied().sum();
    let mut files_bytes: u64 = extracted.prepared_files.iter().map(|f| f.bytes).sum();

    let mut manifest_bytes = exact_serialized_manifest_bytes(extracted);
    let mut trimmed_any = false;

    while !extracted.prepared_files.is_empty()
        && (2usize.saturating_add(extracted.prepared_files.len()) > max_entries
            || manifest_bytes
                .saturating_add(ndjson_bytes)
                .saturating_add(files_bytes)
                > max_bytes)
    {
        if let Some(popped) = extracted.prepared_files.pop() {
            files_bytes = files_bytes.saturating_sub(popped.bytes);
            if let Some(idx) = extracted
                .meta
                .source_snapshot
                .files
                .iter()
                .position(|s| s.rel_path == popped.rel_path)
            {
                let stat = extracted.meta.source_snapshot.files.remove(idx);
                extracted
                    .meta
                    .source_snapshot
                    .excluded_entries
                    .push(ExcludedTreeDigest {
                        path_sha256: path_digest(&stat.rel_path),
                        kind: "file".to_string(),
                        size: stat.size,
                        mtime_ns: stat.mtime_ns,
                        raw_sha256: stat.raw_sha256,
                    });
            }
            bump_cap_exclusion(&mut extracted.excluded_reasons, popped.bytes);
            extracted.meta.completeness = Completeness::IncompleteCapped;
            trimmed_any = true;
            manifest_bytes = exact_serialized_manifest_bytes(extracted);
        }
    }

    while extracted.prepared_files.is_empty()
        && !extracted.chunks.is_empty()
        && manifest_bytes.saturating_add(ndjson_bytes) > max_bytes
    {
        extracted.chunks.pop();
        if let Some(sz) = chunk_sizes.pop() {
            ndjson_bytes = ndjson_bytes.saturating_sub(sz);
        }
        extracted.meta.completeness = Completeness::IncompleteCapped;
        trimmed_any = true;
        manifest_bytes = exact_serialized_manifest_bytes(extracted);
    }

    if trimmed_any {
        extracted
            .meta
            .source_snapshot
            .files
            .sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        extracted
            .meta
            .source_snapshot
            .excluded_entries
            .sort_by(|a, b| (&a.path_sha256, &a.kind).cmp(&(&b.path_sha256, &b.kind)));
    }

    let snap = &extracted.meta.source_snapshot;
    extracted.meta.content_fingerprint = compute_content_fingerprint(
        POLICY_VERSION,
        extracted.meta.updated_at_ms,
        snap.journal_row_count,
        snap.journal_max_seq,
        snap.source_dir_exists,
        &snap.files,
    );

    let final_manifest_bytes = exact_serialized_manifest_bytes(extracted);
    extracted.header_exceeds_limit = extracted.prepared_files.is_empty()
        && extracted.chunks.is_empty()
        && final_manifest_bytes.saturating_add(ndjson_bytes) > max_bytes;
}

const MAX_ARTIFACT_BODY_BYTES: usize = 128 * 1024;
const MAX_SESSION_ARTIFACT_INDEX_BYTES: usize = 512 * 1024;
const ARTIFACT_TRUNC_MARKER: &str = "\n[ARTIFACT_INDEX_TRUNCATED]";

/// Appends local-index-only chunks for non-`.system_generated` text files from `prepared_files`
/// AFTER `finalize_extracted_within_limits`, strictly capping total emitted bytes (including
/// `"file:<rel_path>\n"` headers and truncation markers) at 512 KiB without affecting archive
/// completeness, budget, redaction_count, or content_fingerprint.
pub(crate) fn append_brain_artifact_chunks(
    prepared_files: &[PreparedFile],
    created_at_ms: i64,
    index_extras: &mut Vec<SessionChunk>,
    existing_chunk_len: usize,
) {
    let mut used_total_bytes = 0usize;
    for pf in prepared_files {
        if existing_chunk_len.saturating_add(index_extras.len()) >= MAX_SESSION_CHUNKS {
            break;
        }
        if pf.is_media {
            continue;
        }
        if pf.rel_path.split('/').any(|seg| seg == ".system_generated") {
            continue;
        }
        let PreparedContent::Bytes(ref clean_bytes) = pf.content else {
            continue;
        };
        let Ok(body) = std::str::from_utf8(clean_bytes) else {
            continue;
        };
        if body.trim().is_empty() {
            continue;
        }
        let header = format!("file:{}\n", pf.rel_path);
        let remaining = MAX_SESSION_ARTIFACT_INDEX_BYTES.saturating_sub(used_total_bytes);
        if remaining <= header.len() {
            break;
        }
        let (emitted, hit_total_cap) =
            if body.len() <= MAX_ARTIFACT_BODY_BYTES && header.len() + body.len() <= remaining {
                (format!("{header}{body}"), false)
            } else {
                let overhead = header.len() + ARTIFACT_TRUNC_MARKER.len();
                if remaining <= overhead {
                    break;
                }
                let remaining_body = remaining - overhead;
                let hit_total = remaining_body < MAX_ARTIFACT_BODY_BYTES;
                let mut cut = MAX_ARTIFACT_BODY_BYTES.min(remaining_body).min(body.len());
                while cut > 0 && !body.is_char_boundary(cut) {
                    cut -= 1;
                }
                if cut == 0 {
                    break;
                }
                (
                    format!("{header}{}{ARTIFACT_TRUNC_MARKER}", &body[..cut]),
                    hit_total,
                )
            };

        used_total_bytes = used_total_bytes.saturating_add(emitted.len());
        for piece in chunk_text(&emitted, MAX_CHUNK_CHARS) {
            if existing_chunk_len.saturating_add(index_extras.len()) >= MAX_SESSION_CHUNKS {
                break;
            }
            index_extras.push(SessionChunk {
                seq: 0,
                kind: "artifact".to_string(),
                role: "file".to_string(),
                created_at_ms,
                text: piece,
            });
        }
        if hit_total_cap || used_total_bytes >= MAX_SESSION_ARTIFACT_INDEX_BYTES {
            break;
        }
    }
}
