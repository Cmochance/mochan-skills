use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::fs_guard::open_regular_nofollow;
use crate::model::{ExcludedTreeDigest, hex_encode, path_digest};

use super::tree_scan::{LiveTreeScan, MAX_EXCLUDED_HASH_BYTES, file_mtime_ms, file_mtime_ns};

/// Parse a valid redundant log chunk relative path into `(logs_rel_dir, kind, digits_stem)`:
/// - `agy-cli` (5 segments): `.system_generated/logs/chunks/<transcript|transcript_full>/<digits>.jsonl`
/// - `orca` (7 segments): `brain/<conv_dir>/.system_generated/logs/chunks/<transcript|transcript_full>/<digits>.jsonl`
pub(crate) fn parse_redundant_log_chunk_rel_path(rel_path: &str) -> Option<(&str, &str, &str)> {
    let mut it = rel_path.split('/');
    let seg0 = it.next()?;
    let (logs_rel_dir, kind, filename) = if seg0 == ".system_generated" {
        if it.next()? != "logs" || it.next()? != "chunks" {
            return None;
        }
        let kind = it.next()?;
        let filename = it.next()?;
        if it.next().is_some() {
            return None;
        }
        (&rel_path[..".system_generated/logs".len()], kind, filename)
    } else if seg0 == "brain" {
        let conv_dir = it.next()?;
        if conv_dir.is_empty() || conv_dir == "." || conv_dir == ".." {
            return None;
        }
        if it.next()? != ".system_generated" || it.next()? != "logs" || it.next()? != "chunks" {
            return None;
        }
        let kind = it.next()?;
        let filename = it.next()?;
        if it.next().is_some() {
            return None;
        }
        let prefix_len = "brain/".len() + conv_dir.len() + "/.system_generated/logs".len();
        (&rel_path[..prefix_len], kind, filename)
    } else {
        return None;
    };

    if !matches!(kind, "transcript" | "transcript_full") {
        return None;
    }
    let digits_stem = filename.strip_suffix(".jsonl")?;
    if digits_stem.is_empty() || !digits_stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((logs_rel_dir, kind, digits_stem))
}

pub(crate) fn is_redundant_log_chunk_path(rel_path: &str) -> bool {
    parse_redundant_log_chunk_rel_path(rel_path).is_some()
}

/// Post-scan group equivalence classification shared by Orca and agy-cli:
/// moves a chunk group from `scan.files` into `scan.excluded_entries` ONLY when the
/// byte-for-byte streaming concatenation (ordered by unambiguous `u128` index) matches
/// both size and SHA-256 of the sibling original `<logs_rel_dir>/<kind>.jsonl` from the same scan.
pub(crate) fn classify_redundant_log_chunks(base_dir: &Path, scan: &mut LiveTreeScan) {
    let mut orig_by_rel: HashMap<String, (u64, String)> = HashMap::new();
    let mut groups: BTreeMap<(String, String), Vec<(usize, String)>> = BTreeMap::new();

    for (idx, stat) in scan.files.iter().enumerate() {
        if let Some((logs_rel_dir, kind, digits_stem)) =
            parse_redundant_log_chunk_rel_path(&stat.rel_path)
        {
            groups
                .entry((logs_rel_dir.to_string(), kind.to_string()))
                .or_default()
                .push((idx, digits_stem.to_string()));
        } else {
            orig_by_rel.insert(stat.rel_path.clone(), (stat.size, stat.raw_sha256.clone()));
        }
    }

    if groups.is_empty() {
        return;
    }

    let mut removed_indices: HashSet<usize> = HashSet::new();
    let mut buf = [0u8; 64 * 1024];

    for ((logs_rel_dir, kind), members) in groups {
        let orig_rel = format!("{logs_rel_dir}/{kind}.jsonl");
        let Some((orig_size, orig_sha)) = orig_by_rel.get(&orig_rel) else {
            continue;
        };
        if *orig_size == 0 || *orig_size > MAX_EXCLUDED_HASH_BYTES {
            continue;
        }

        let mut parsed: Vec<(u128, usize)> = Vec::with_capacity(members.len());
        let mut parse_ok = true;
        for (file_idx, digits_stem) in members {
            match digits_stem.parse::<u128>() {
                Ok(seq) => parsed.push((seq, file_idx)),
                Err(_) => {
                    parse_ok = false;
                    break;
                }
            }
        }
        if !parse_ok {
            continue;
        }
        parsed.sort_by_key(|&(seq, _)| seq);
        if parsed.windows(2).any(|w| w[0].0 == w[1].0) {
            continue;
        }

        let mut concat_hasher = Sha256::new();
        let mut concat_bytes: u64 = 0;
        let mut candidate_excluded: Vec<ExcludedTreeDigest> = Vec::with_capacity(parsed.len());
        let mut io_or_limit_err = false;

        for &(_seq, file_idx) in &parsed {
            let rel_path = &scan.files[file_idx].rel_path;
            let full_path = base_dir.join(rel_path);
            let Ok((mut f, opened_meta)) = open_regular_nofollow(&full_path) else {
                io_or_limit_err = true;
                break;
            };
            scan.max_mtime_ms = scan.max_mtime_ms.max(file_mtime_ms(&opened_meta));
            let mut chunk_hasher = Sha256::new();
            let mut chunk_bytes: u64 = 0;
            loop {
                match f.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let n64 = n as u64;
                        chunk_bytes = chunk_bytes.saturating_add(n64);
                        concat_bytes = concat_bytes.saturating_add(n64);
                        if chunk_bytes > MAX_EXCLUDED_HASH_BYTES
                            || concat_bytes > MAX_EXCLUDED_HASH_BYTES
                        {
                            io_or_limit_err = true;
                            break;
                        }
                        chunk_hasher.update(&buf[..n]);
                        concat_hasher.update(&buf[..n]);
                    }
                    Err(_) => {
                        io_or_limit_err = true;
                        break;
                    }
                }
            }
            if io_or_limit_err {
                break;
            }
            candidate_excluded.push(ExcludedTreeDigest {
                path_sha256: path_digest(rel_path),
                kind: "file".to_string(),
                size: chunk_bytes,
                mtime_ns: file_mtime_ns(&opened_meta),
                raw_sha256: hex_encode(&chunk_hasher.finalize()),
            });
        }

        if io_or_limit_err {
            scan.tree_unprunable = true;
            continue;
        }

        let concat_sha = hex_encode(&concat_hasher.finalize());
        if concat_bytes == *orig_size && concat_sha == *orig_sha {
            for &(_, file_idx) in &parsed {
                removed_indices.insert(file_idx);
            }
            scan.redundant_chunk_count = scan.redundant_chunk_count.saturating_add(parsed.len());
            scan.redundant_chunk_bytes = scan.redundant_chunk_bytes.saturating_add(concat_bytes);
            scan.excluded_entries.extend(candidate_excluded);
        }
    }

    if !removed_indices.is_empty() {
        let mut idx = 0usize;
        scan.files.retain(|_| {
            let keep = !removed_indices.contains(&idx);
            idx += 1;
            keep
        });
    }
}
