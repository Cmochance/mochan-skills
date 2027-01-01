use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::config::PackagingConfig;
use crate::fs_guard::{hash_file_sha256, is_non_symlink_dir, open_regular_nofollow};
use crate::model::{
    ArchiveError, ExcludedTreeDigest, ExclusionSummary, PreparedContent, PreparedFile,
    SourceFileStat, path_digest, sha256_hex,
};
use crate::redact::{is_sensitive_rel_path, redact_structured_bytes};

use super::chunk_dedup::classify_redundant_log_chunks;

pub(super) const MAX_EXCLUDED_HASH_BYTES: u64 = 512 * 1024 * 1024;

pub(crate) fn is_text_ext(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "jsonl"
            | "ndjson"
            | "md"
            | "markdown"
            | "txt"
            | "json"
            | "jsonc"
            | "log"
            | "yaml"
            | "yml"
            | "toml"
            | "ini"
            | "cfg"
            | "conf"
            | "csv"
            | "tsv"
            | "xml"
            | "svg"
            | "html"
            | "htm"
            | "css"
            | "scss"
            | "sql"
            | "diff"
            | "patch"
            | "bak"
            | "capnp"
            | "flag"
            | "py"
            | "js"
            | "mjs"
            | "cjs"
            | "ts"
            | "mts"
            | "cts"
            | "jsx"
            | "tsx"
            | "jxa"
            | "jsxinc"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "rs"
            | "swift"
            | "go"
            | "c"
            | "h"
            | "cpp"
            | "hpp"
            | "rb"
            | "java"
            | "kt"
            | "lua"
    )
}

pub(crate) fn is_known_text_filename(name: &str) -> bool {
    name.eq_ignore_ascii_case("LICENSE")
        || name.eq_ignore_ascii_case("README")
        || name.eq_ignore_ascii_case("NOTICE")
        || name.eq_ignore_ascii_case("CHANGELOG")
        || name.eq_ignore_ascii_case("Makefile")
        || name.eq_ignore_ascii_case("Dockerfile")
}

pub(crate) fn is_media_ext(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "webp"
            | "gif"
            | "pdf"
            | "mp4"
            | "webm"
            | "mov"
            | "mp3"
            | "m4a"
            | "wav"
    )
}

pub(crate) fn file_mtime_ns(meta: &fs::Metadata) -> i128 {
    (meta.mtime() as i128) * 1_000_000_000 + (meta.mtime_nsec() as i128)
}

pub(crate) fn file_mtime_ms(meta: &fs::Metadata) -> i64 {
    meta.mtime()
        .saturating_mul(1_000)
        .saturating_add(meta.mtime_nsec() / 1_000_000)
}

pub(crate) fn is_volatile_db_shm(name: &str) -> bool {
    name.ends_with(".db-shm")
}

pub struct LiveTreeScan {
    pub files: Vec<SourceFileStat>,
    pub excluded_entries: Vec<ExcludedTreeDigest>,
    pub max_mtime_ms: i64,
    pub tree_unprunable: bool,
    pub has_brain_symlinks: bool,
    pub has_unknown_brain_files: bool,
    pub redundant_chunk_count: usize,
    pub redundant_chunk_bytes: u64,
}

fn record_excluded_file(
    rel_path: &str,
    path: &Path,
    meta: &fs::Metadata,
    out: &mut Vec<ExcludedTreeDigest>,
    tree_unprunable: &mut bool,
) {
    if meta.len() > MAX_EXCLUDED_HASH_BYTES {
        *tree_unprunable = true;
        return;
    }
    match hash_file_sha256(path) {
        Ok((sha, size)) => out.push(ExcludedTreeDigest {
            path_sha256: path_digest(rel_path),
            kind: "file".to_string(),
            size,
            mtime_ns: file_mtime_ns(meta),
            raw_sha256: sha,
        }),
        Err(_) => *tree_unprunable = true,
    }
}

fn record_excluded_symlink(
    rel_path: &str,
    path: &Path,
    meta: &fs::Metadata,
    out: &mut Vec<ExcludedTreeDigest>,
    tree_unprunable: &mut bool,
) {
    match fs::read_link(path) {
        Ok(target) => {
            let bytes = target.as_os_str().as_bytes();
            out.push(ExcludedTreeDigest {
                path_sha256: path_digest(rel_path),
                kind: "symlink".to_string(),
                size: bytes.len() as u64,
                mtime_ns: file_mtime_ns(meta),
                raw_sha256: sha256_hex(bytes),
            });
        }
        Err(_) => *tree_unprunable = true,
    }
}

fn walk_excluded_subtree(
    cur_dir: &Path,
    rel_prefix: &str,
    scan: &mut LiveTreeScan,
    exclusion_counts: &mut BTreeMap<String, (usize, u64)>,
) {
    if !is_non_symlink_dir(cur_dir) {
        scan.tree_unprunable = true;
        return;
    }
    let Ok(rd) = fs::read_dir(cur_dir) else {
        scan.tree_unprunable = true;
        return;
    };
    let mut entries = Vec::new();
    for entry_res in rd {
        match entry_res {
            Ok(e) => entries.push(e),
            Err(_) => scan.tree_unprunable = true,
        }
    }
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_volatile_db_shm(&name) {
            continue;
        }
        let child = entry.path();
        let rel = if rel_prefix.is_empty() {
            name.clone()
        } else {
            format!("{rel_prefix}/{name}")
        };
        let Ok(meta) = fs::symlink_metadata(&child) else {
            scan.tree_unprunable = true;
            continue;
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            let e = exclusion_counts
                .entry("runtime_symlink".to_string())
                .or_default();
            e.0 += 1;
            record_excluded_symlink(
                &rel,
                &child,
                &meta,
                &mut scan.excluded_entries,
                &mut scan.tree_unprunable,
            );
        } else if ft.is_dir() {
            walk_excluded_subtree(&child, &rel, scan, exclusion_counts);
        } else if ft.is_file() {
            scan.max_mtime_ms = scan.max_mtime_ms.max(file_mtime_ms(&meta));
            let top = rel.split('/').next().unwrap_or("runtime").to_string();
            let e = exclusion_counts
                .entry(format!("outside_brain:{top}"))
                .or_default();
            e.0 += 1;
            e.1 = e.1.saturating_add(meta.len());
            record_excluded_file(
                &rel,
                &child,
                &meta,
                &mut scan.excluded_entries,
                &mut scan.tree_unprunable,
            );
        } else {
            scan.tree_unprunable = true;
        }
    }
}

pub(crate) fn walk_brain_tree_for_scan(cur_dir: &Path, rel_prefix: &str, scan: &mut LiveTreeScan) {
    if !is_non_symlink_dir(cur_dir) {
        scan.has_brain_symlinks = true;
        scan.tree_unprunable = true;
        return;
    }
    let Ok(rd) = fs::read_dir(cur_dir) else {
        scan.tree_unprunable = true;
        return;
    };
    let mut entries = Vec::new();
    for entry_res in rd {
        match entry_res {
            Ok(e) => entries.push(e),
            Err(_) => scan.tree_unprunable = true,
        }
    }
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_volatile_db_shm(&name) {
            continue;
        }
        let child = entry.path();
        let rel = if rel_prefix.is_empty() {
            name.clone()
        } else {
            format!("{rel_prefix}/{name}")
        };
        let Ok(meta) = fs::symlink_metadata(&child) else {
            scan.tree_unprunable = true;
            continue;
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            scan.has_brain_symlinks = true;
            scan.tree_unprunable = true;
            record_excluded_symlink(
                &rel,
                &child,
                &meta,
                &mut scan.excluded_entries,
                &mut scan.tree_unprunable,
            );
            continue;
        }
        if ft.is_dir() {
            walk_brain_tree_for_scan(&child, &rel, scan);
            continue;
        }
        if !ft.is_file() {
            scan.tree_unprunable = true;
            continue;
        }
        scan.max_mtime_ms = scan.max_mtime_ms.max(file_mtime_ms(&meta));
        if name.starts_with('.') {
            record_excluded_file(
                &rel,
                &child,
                &meta,
                &mut scan.excluded_entries,
                &mut scan.tree_unprunable,
            );
            continue;
        }
        let ext = Path::new(&name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");
        let is_known_text = is_text_ext(ext) || (ext.is_empty() && is_known_text_filename(&name));
        if is_known_text || is_media_ext(ext) {
            match hash_file_sha256(&child) {
                Ok((sha, size)) => scan.files.push(SourceFileStat {
                    rel_path: rel,
                    size,
                    mtime_ns: file_mtime_ns(&meta),
                    raw_sha256: sha,
                }),
                Err(_) => scan.tree_unprunable = true,
            }
        } else {
            scan.has_unknown_brain_files = true;
            record_excluded_file(
                &rel,
                &child,
                &meta,
                &mut scan.excluded_entries,
                &mut scan.tree_unprunable,
            );
        }
    }
}

pub fn scan_orca_deletion_tree(target_dir: &Path) -> Result<LiveTreeScan, ArchiveError> {
    scan_orca_deletion_tree_with_options(target_dir, true)
}

pub(crate) fn scan_orca_deletion_tree_with_options(
    target_dir: &Path,
    classify_chunks: bool,
) -> Result<LiveTreeScan, ArchiveError> {
    if !is_non_symlink_dir(target_dir) {
        return Err(ArchiveError::SafetyRefused(format!(
            "orca session directory is missing or symlink: {}",
            target_dir.display()
        )));
    }
    let mut scan = LiveTreeScan {
        files: Vec::new(),
        excluded_entries: Vec::new(),
        max_mtime_ms: 0,
        tree_unprunable: false,
        has_brain_symlinks: false,
        has_unknown_brain_files: false,
        redundant_chunk_count: 0,
        redundant_chunk_bytes: 0,
    };
    let mut dummy_counts = BTreeMap::new();
    let rd = fs::read_dir(target_dir)?;
    let mut entries = Vec::new();
    for entry_res in rd {
        match entry_res {
            Ok(e) => entries.push(e),
            Err(_) => scan.tree_unprunable = true,
        }
    }
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_volatile_db_shm(&name) {
            continue;
        }
        let child = entry.path();
        let Ok(meta) = fs::symlink_metadata(&child) else {
            scan.tree_unprunable = true;
            continue;
        };
        if name == "brain" {
            if !meta.file_type().is_symlink() && meta.file_type().is_dir() {
                walk_brain_tree_for_scan(&child, "brain", &mut scan);
            } else {
                scan.has_brain_symlinks = true;
                scan.tree_unprunable = true;
                if meta.file_type().is_symlink() {
                    record_excluded_symlink(
                        &name,
                        &child,
                        &meta,
                        &mut scan.excluded_entries,
                        &mut scan.tree_unprunable,
                    );
                } else if meta.file_type().is_file() {
                    scan.max_mtime_ms = scan.max_mtime_ms.max(file_mtime_ms(&meta));
                    record_excluded_file(
                        &name,
                        &child,
                        &meta,
                        &mut scan.excluded_entries,
                        &mut scan.tree_unprunable,
                    );
                }
            }
        } else if meta.file_type().is_symlink() {
            record_excluded_symlink(
                &name,
                &child,
                &meta,
                &mut scan.excluded_entries,
                &mut scan.tree_unprunable,
            );
        } else if meta.file_type().is_dir() {
            walk_excluded_subtree(&child, &name, &mut scan, &mut dummy_counts);
        } else if meta.file_type().is_file() {
            scan.max_mtime_ms = scan.max_mtime_ms.max(file_mtime_ms(&meta));
            record_excluded_file(
                &name,
                &child,
                &meta,
                &mut scan.excluded_entries,
                &mut scan.tree_unprunable,
            );
        } else {
            scan.tree_unprunable = true;
        }
    }
    if classify_chunks {
        classify_redundant_log_chunks(target_dir, &mut scan);
    }
    scan.files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    scan.excluded_entries
        .sort_by(|a, b| (&a.path_sha256, &a.kind).cmp(&(&b.path_sha256, &b.kind)));
    Ok(scan)
}

pub(crate) struct PreparedBrainTree {
    pub prepared_files: Vec<PreparedFile>,
    pub snapshot_files: Vec<SourceFileStat>,
    pub excluded_entries: Vec<ExcludedTreeDigest>,
    pub excluded_reasons: Vec<ExclusionSummary>,
    pub max_mtime_ms: i64,
    pub total_local_bytes: u64,
    pub redaction_count: usize,
    pub incomplete: bool,
    pub tree_unprunable: bool,
}

fn push_skipped(
    stat: SourceFileStat,
    reason: &str,
    exclusion_map: &mut BTreeMap<String, (usize, u64)>,
    excluded_entries: &mut Vec<ExcludedTreeDigest>,
) {
    let e = exclusion_map.entry(reason.to_string()).or_default();
    e.0 += 1;
    e.1 = e.1.saturating_add(stat.size);
    excluded_entries.push(ExcludedTreeDigest {
        path_sha256: path_digest(&stat.rel_path),
        kind: "file".to_string(),
        size: stat.size,
        mtime_ns: stat.mtime_ns,
        raw_sha256: stat.raw_sha256,
    });
}

pub(crate) fn prepare_brain_files(
    base_dir: &Path,
    _brain_rel_root: &str,
    limits: &PackagingConfig,
    mut scan: LiveTreeScan,
) -> PreparedBrainTree {
    let max_single = limits.max_single_file_mib.saturating_mul(1024 * 1024);
    let max_total = limits.max_archive_unpacked_mib.saturating_mul(1024 * 1024);
    let max_entries = limits.max_archive_entries.saturating_sub(2);

    let mut prepared_files = Vec::new();
    let mut snapshot_files = Vec::new();
    let mut exclusion_map: BTreeMap<String, (usize, u64)> = BTreeMap::new();
    let mut incomplete =
        scan.has_brain_symlinks || scan.tree_unprunable || scan.has_unknown_brain_files;
    let mut total_unpacked = 0u64;
    let mut total_local_bytes = 0u64;
    let mut redaction_count = 0usize;

    if scan.has_unknown_brain_files {
        exclusion_map
            .entry("unknown_brain_file".to_string())
            .or_default()
            .0 += 1;
    }
    if scan.redundant_chunk_count > 0 {
        let e = exclusion_map
            .entry("redundant_log_chunks".to_string())
            .or_default();
        e.0 = e.0.saturating_add(scan.redundant_chunk_count);
        e.1 = e.1.saturating_add(scan.redundant_chunk_bytes);
    }

    for stat in scan.files.drain(..) {
        total_local_bytes = total_local_bytes.saturating_add(stat.size);
        let full_path = base_dir.join(&stat.rel_path);
        if is_sensitive_rel_path(&stat.rel_path) {
            incomplete = true;
            push_skipped(
                stat,
                "sensitive_rel_path",
                &mut exclusion_map,
                &mut scan.excluded_entries,
            );
            continue;
        }
        let ext = Path::new(&stat.rel_path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");
        let is_media = is_media_ext(ext);
        if is_media && !limits.include_media {
            incomplete = true;
            push_skipped(
                stat,
                "media_disabled",
                &mut exclusion_map,
                &mut scan.excluded_entries,
            );
            continue;
        }
        if stat.size > max_single {
            incomplete = true;
            push_skipped(
                stat,
                "oversized_single_file",
                &mut exclusion_map,
                &mut scan.excluded_entries,
            );
            continue;
        }
        if prepared_files.len() >= max_entries
            || total_unpacked.saturating_add(stat.size) > max_total
        {
            incomplete = true;
            push_skipped(
                stat,
                "archive_cap_exceeded",
                &mut exclusion_map,
                &mut scan.excluded_entries,
            );
            continue;
        }

        if is_media {
            match open_regular_nofollow(&full_path) {
                Ok((_, meta)) => {
                    if meta.len() != stat.size {
                        incomplete = true;
                        continue;
                    }
                    total_unpacked = total_unpacked.saturating_add(meta.len());
                    prepared_files.push(PreparedFile {
                        rel_path: stat.rel_path.clone(),
                        bytes: meta.len(),
                        sha256: stat.raw_sha256.clone(),
                        redacted: false,
                        is_media: true,
                        content: PreparedContent::MediaFile {
                            path: full_path,
                            size: meta.len(),
                            dev: meta.dev(),
                            ino: meta.ino(),
                        },
                    });
                    snapshot_files.push(stat);
                }
                Err(_) => incomplete = true,
            }
        } else {
            match open_regular_nofollow(&full_path) {
                Ok((mut f, _)) => {
                    let mut raw_bytes = Vec::new();
                    if f.read_to_end(&mut raw_bytes).is_err() {
                        incomplete = true;
                        continue;
                    }
                    if raw_bytes.len() as u64 != stat.size
                        || sha256_hex(&raw_bytes) != stat.raw_sha256
                    {
                        incomplete = true;
                        continue;
                    }
                    let (clean_bytes, rcnt, had_bad) = redact_structured_bytes(ext, &raw_bytes);
                    redaction_count += rcnt;
                    if had_bad {
                        incomplete = true;
                    }
                    let clean_len = clean_bytes.len() as u64;
                    if total_unpacked.saturating_add(clean_len) > max_total {
                        incomplete = true;
                        push_skipped(
                            stat,
                            "archive_cap_exceeded",
                            &mut exclusion_map,
                            &mut scan.excluded_entries,
                        );
                        continue;
                    }
                    total_unpacked = total_unpacked.saturating_add(clean_len);
                    let clean_sha = sha256_hex(&clean_bytes);
                    prepared_files.push(PreparedFile {
                        rel_path: stat.rel_path.clone(),
                        bytes: clean_len,
                        sha256: clean_sha,
                        redacted: true,
                        is_media: false,
                        content: PreparedContent::Bytes(clean_bytes),
                    });
                    snapshot_files.push(stat);
                }
                Err(_) => incomplete = true,
            }
        }
    }

    for ex in &scan.excluded_entries {
        total_local_bytes = total_local_bytes.saturating_add(ex.size);
    }
    snapshot_files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    scan.excluded_entries
        .sort_by(|a, b| (&a.path_sha256, &a.kind).cmp(&(&b.path_sha256, &b.kind)));
    let excluded_reasons = exclusion_map
        .into_iter()
        .map(|(pattern, (count, skipped_bytes))| ExclusionSummary {
            pattern,
            count,
            skipped_bytes,
        })
        .collect();

    PreparedBrainTree {
        prepared_files,
        snapshot_files,
        excluded_entries: scan.excluded_entries,
        excluded_reasons,
        max_mtime_ms: scan.max_mtime_ms,
        total_local_bytes,
        redaction_count,
        incomplete,
        tree_unprunable: scan.tree_unprunable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    #[test]
    fn prepare_brain_files_rejects_full_when_original_mutates_after_scan() {
        let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("sa-tree-scan-race-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let logs = dir.join("brain/c1/.system_generated/logs");
        let chunks = logs.join("chunks/transcript_full");
        fs::create_dir_all(&chunks).unwrap();
        let orig = b"{\"source\":\"MODEL\",\"status\":\"DONE\",\"content\":\"v1\"}\n";
        fs::write(logs.join("transcript_full.jsonl"), orig).unwrap();
        fs::write(chunks.join("00000000.jsonl"), orig).unwrap();

        let scan = scan_orca_deletion_tree(&dir).unwrap();
        assert_eq!(scan.redundant_chunk_count, 1);

        // Mutate original between scan and prepare_brain_files (both same-len & diff-len)
        fs::write(
            logs.join("transcript_full.jsonl"),
            b"{\"source\":\"MODEL\",\"status\":\"DONE\",\"content\":\"v2\"}\n",
        )
        .unwrap();
        let prep = prepare_brain_files(&dir, "brain", &PackagingConfig::default(), scan);
        assert!(
            prep.incomplete,
            "mutation between scan and prepare must force incomplete=true"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
