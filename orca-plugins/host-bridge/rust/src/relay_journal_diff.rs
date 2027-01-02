//! Bounded zstd unified-diff decoding, hunk-count state-machine parsing, and
//! `Code / Docs / Tmp` line-delta aggregation for `workflow-relay-probe`.

use std::io::Read;

use crate::relay_topology::NodeDiffStatsV1;

pub const MAX_DIFF_ITEMS_PER_NODE: usize = 4096;
pub const MAX_RAW_DIFF_BLOB_BYTES: usize = 1024 * 1024;
pub const MAX_DECOMPRESSED_DIFF_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffCategory {
    Code,
    Docs,
    Tmp,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiffBucketTotals {
    pub code_add: u64,
    pub code_del: u64,
    pub docs_add: u64,
    pub docs_del: u64,
    pub tmp_add: u64,
    pub tmp_del: u64,
    pub partial: bool,
}

impl DiffBucketTotals {
    fn credit(&mut self, cat: DiffCategory, add: u64, del: u64) {
        match cat {
            DiffCategory::Code => {
                self.code_add = self.code_add.saturating_add(add);
                self.code_del = self.code_del.saturating_add(del);
            }
            DiffCategory::Docs => {
                self.docs_add = self.docs_add.saturating_add(add);
                self.docs_del = self.docs_del.saturating_add(del);
            }
            DiffCategory::Tmp => {
                self.tmp_add = self.tmp_add.saturating_add(add);
                self.tmp_del = self.tmp_del.saturating_add(del);
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct RawDiffRecord {
    pub fallback_path: Option<String>,
    pub blob_len: usize,
    pub blob: Option<Vec<u8>>,
    pub inline_patch: Option<String>,
    pub inline_truncated: bool,
}

pub fn classify_diff_path(path: &str) -> DiffCategory {
    let norm = path.trim().replace('\\', "/");
    let lower = norm.to_ascii_lowercase();
    let basename = lower.rsplit('/').next().unwrap_or("");

    let is_tmp_dir = lower.starts_with("/tmp/")
        || lower.starts_with("tmp/")
        || lower.contains("/tmp/")
        || lower.starts_with("/private/tmp/")
        || lower.contains("/private/tmp/")
        || lower.contains("/var/folders/")
        || lower.contains("/scratch/")
        || lower.contains("/brain/")
        || lower.contains("/chat-scratch/")
        || (lower.contains("/.orca/bots/") && lower.contains("/runs/"));
    let is_tmp_file = basename.ends_with(".tmp")
        || basename.ends_with(".bak")
        || basename.ends_with(".log")
        || (basename.starts_with("handoff-") && basename.ends_with(".md"))
        || basename.ends_with("-pr-body.md")
        || (basename.contains("-comment-") && basename.ends_with(".md"));
    if is_tmp_dir || is_tmp_file {
        return DiffCategory::Tmp;
    }

    let is_docs_dir = lower.contains("/.cache/orca-workflow/")
        || lower.contains("/plan-documents/")
        || (lower.contains("/.orca/bots/") && lower.contains("/reports/"));
    let is_docs_file = basename.ends_with(".md")
        || basename.ends_with(".mdx")
        || basename.ends_with(".txt")
        || basename.ends_with(".rst")
        || basename.ends_with(".adoc")
        || basename == "notice"
        || basename == "license"
        || basename.starts_with("license-")
        || basename.starts_with("license.")
        || basename == "changelog"
        || basename.starts_with("changelog.");
    if is_docs_dir || is_docs_file {
        return DiffCategory::Docs;
    }

    DiffCategory::Code
}

/// Decodes a bounded `journal_items.output_blob` (`0x01 + zstd`, `0x00 + utf8`, or raw utf8)
/// and unwraps JSON-encoded strings strictly (skipping oversized, corrupt, or truncated blobs).
pub fn decode_diff_blob(blob: &[u8]) -> Option<String> {
    if blob.is_empty() || blob.len() > MAX_RAW_DIFF_BLOB_BYTES {
        return None;
    }
    let raw_text = if blob.len() >= 5 && blob[0] == 0x01 && blob[1..5] == [0x28, 0xB5, 0x2F, 0xFD] {
        let decoder = zstd::stream::read::Decoder::new(&blob[1..]).ok()?;
        let mut out = Vec::new();
        decoder
            .take((MAX_DECOMPRESSED_DIFF_BYTES as u64).saturating_add(1))
            .read_to_end(&mut out)
            .ok()?;
        if out.len() > MAX_DECOMPRESSED_DIFF_BYTES {
            return None;
        }
        String::from_utf8(out).ok()?
    } else if blob[0] == 0x00 {
        String::from_utf8(blob[1..].to_vec()).ok()?
    } else {
        String::from_utf8(blob.to_vec()).ok()?
    };

    if raw_text.starts_with('"') {
        serde_json::from_str::<String>(&raw_text).ok()
    } else {
        Some(raw_text)
    }
}

fn clean_fallback_path(raw: Option<&str>) -> Option<&str> {
    let t = raw?.trim();
    if t.is_empty() {
        return None;
    }
    if let Some((num, rest)) = t.split_once(' ')
        && !num.is_empty()
        && num.bytes().all(|b| b.is_ascii_digit())
        && matches!(rest.trim(), "file" | "files")
    {
        return None;
    }
    Some(t)
}

fn parse_hunk_range_count(token: &str) -> Option<usize> {
    let body = token
        .strip_prefix('-')
        .or_else(|| token.strip_prefix('+'))?;
    if let Some((_, count_str)) = body.split_once(',') {
        count_str.parse::<usize>().ok()
    } else if !body.is_empty() && body.bytes().all(|b| b.is_ascii_digit()) {
        Some(1)
    } else {
        None
    }
}

fn parse_hunk_header(line: &str) -> Option<(usize, usize)> {
    let rest = line.strip_prefix("@@ ")?;
    let end_idx = rest.find(" @@")?;
    let mut parts = rest[..end_idx].split_whitespace();
    let old_tok = parts.next()?;
    let new_tok = parts.next()?;
    if !old_tok.starts_with('-') || !new_tok.starts_with('+') {
        return None;
    }
    Some((
        parse_hunk_range_count(old_tok)?,
        parse_hunk_range_count(new_tok)?,
    ))
}

fn parse_header_path(rest: &str, strip_prefix: &str) -> Option<String> {
    let before_tab = rest.split('\t').next().unwrap_or(rest).trim();
    let unquoted = before_tab.trim_matches('"');
    if unquoted.is_empty() {
        return None;
    }
    if unquoted == "/dev/null" {
        return Some("/dev/null".to_string());
    }
    let stripped = unquoted.strip_prefix(strip_prefix).unwrap_or(unquoted);
    (!stripped.is_empty()).then(|| stripped.to_string())
}

fn parse_git_diff_header(rest: &str) -> (Option<String>, Option<String>) {
    let t = rest.trim();
    if let Some(after_a) = t.strip_prefix("a/")
        && let Some(idx) = after_a.rfind(" b/")
    {
        let old = after_a[..idx].trim();
        let new = after_a[idx + 3..].trim();
        return (
            (!old.is_empty() && old != "/dev/null").then(|| old.to_string()),
            (!new.is_empty() && new != "/dev/null").then(|| new.to_string()),
        );
    }
    let mut parts = t.split_whitespace();
    let old = parts
        .next()
        .map(|s| s.trim_matches('"').trim_start_matches("a/").to_string())
        .filter(|s| !s.is_empty() && s != "/dev/null");
    let new = parts
        .next()
        .map(|s| s.trim_matches('"').trim_start_matches("b/").to_string())
        .filter(|s| !s.is_empty() && s != "/dev/null");
    (old, new)
}

pub fn parse_unified_diff_into(
    diff_text: &str,
    fallback_path: Option<&str>,
    totals: &mut DiffBucketTotals,
) {
    let fallback = clean_fallback_path(fallback_path);
    let mut hunk_rem: Option<(usize, usize)> = None;
    let mut section_path: Option<String> = None;
    let mut pending_old_path: Option<String> = None;

    for raw_line in diff_text.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some((mut rem_old, mut rem_new)) = hunk_rem {
            let cat = section_path
                .as_deref()
                .or(pending_old_path.as_deref())
                .or(fallback)
                .map(classify_diff_path)
                .unwrap_or(DiffCategory::Code);
            if line.starts_with('+') && rem_new > 0 {
                totals.credit(cat, 1, 0);
                rem_new -= 1;
                hunk_rem = (rem_old > 0 || rem_new > 0).then_some((rem_old, rem_new));
                continue;
            }
            if line.starts_with('-') && rem_old > 0 {
                totals.credit(cat, 0, 1);
                rem_old -= 1;
                hunk_rem = (rem_old > 0 || rem_new > 0).then_some((rem_old, rem_new));
                continue;
            }
            if (line.starts_with(' ') || line.is_empty()) && rem_old > 0 && rem_new > 0 {
                rem_old -= 1;
                rem_new -= 1;
                hunk_rem = (rem_old > 0 || rem_new > 0).then_some((rem_old, rem_new));
                continue;
            }
            if line.starts_with("\\ ") {
                continue;
            }
            hunk_rem = None;
        }

        if let Some((old_c, new_c)) = parse_hunk_header(line) {
            if section_path.is_none() {
                section_path = pending_old_path
                    .clone()
                    .or_else(|| fallback.map(str::to_string));
            }
            if old_c > 0 || new_c > 0 {
                hunk_rem = Some((old_c, new_c));
            }
        } else if let Some(rest) = line.strip_prefix("diff --git ") {
            let (old, new) = parse_git_diff_header(rest);
            pending_old_path = old;
            section_path = new;
        } else if let Some(rest) = line.strip_prefix("Index: ") {
            let p = rest.trim().to_string();
            pending_old_path = (!p.is_empty() && p != "/dev/null").then(|| p.clone());
            section_path = (!p.is_empty() && p != "/dev/null").then_some(p);
        } else if let Some(rest) = line.strip_prefix("--- ") {
            if let Some(old) = parse_header_path(rest, "a/")
                && old != "/dev/null"
            {
                pending_old_path = Some(old);
            }
        } else if let Some(rest) = line.strip_prefix("+++ ")
            && let Some(new) = parse_header_path(rest, "b/")
        {
            if new != "/dev/null" {
                section_path = Some(new);
            } else {
                section_path = pending_old_path.clone();
            }
        }
    }
}

pub fn aggregate_diff_records(
    records: &[RawDiffRecord],
    total_rows: usize,
) -> Option<NodeDiffStatsV1> {
    let mut totals = DiffBucketTotals {
        partial: total_rows > MAX_DIFF_ITEMS_PER_NODE,
        ..Default::default()
    };
    for rec in records.iter().take(MAX_DIFF_ITEMS_PER_NODE) {
        if rec.blob_len > MAX_RAW_DIFF_BLOB_BYTES {
            totals.partial = true;
            continue;
        }
        if let Some(ref blob) = rec.blob {
            let Some(text) = decode_diff_blob(blob) else {
                totals.partial = true;
                continue;
            };
            parse_unified_diff_into(&text, rec.fallback_path.as_deref(), &mut totals);
        } else if let Some(ref text) = rec.inline_patch {
            if text.len() > MAX_DECOMPRESSED_DIFF_BYTES {
                totals.partial = true;
                continue;
            }
            parse_unified_diff_into(text, rec.fallback_path.as_deref(), &mut totals);
            if rec.inline_truncated {
                totals.partial = true;
            }
        } else {
            totals.partial = true;
        }
    }

    let buckets = [
        ("Code", totals.code_add, totals.code_del),
        ("Docs", totals.docs_add, totals.docs_del),
        ("Tmp", totals.tmp_add, totals.tmp_del),
    ];
    let non_zero: Vec<(&str, u64, u64)> = buckets
        .into_iter()
        .filter(|&(_, a, d)| a > 0 || d > 0)
        .collect();
    let &(primary_cat, primary_add, primary_del) = non_zero.first()?;

    let breakdown_tooltip = if non_zero.len() >= 2 || totals.partial {
        let mut tip = non_zero
            .iter()
            .map(|(cat, a, d)| format!("{cat} +{a} / -{d}"))
            .collect::<Vec<_>>()
            .join(" · ");
        if totals.partial {
            tip.push_str("（部分统计：超限或损坏记录已略过）");
        }
        Some(tip)
    } else {
        None
    };

    Some(NodeDiffStatsV1 {
        category: primary_cat.to_string(),
        added_lines: primary_add,
        deleted_lines: primary_del,
        partial: totals.partial,
        breakdown_tooltip,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_PATCH: &str = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,1 +1,2 @@\n a\n+b\n";

    #[test]
    fn inline_patch_fallback_handles_truncated_oversized_and_missing_records() {
        let trunc = RawDiffRecord {
            fallback_path: Some("src/a.rs".to_string()),
            blob_len: 0,
            blob: None,
            inline_patch: Some(SAMPLE_PATCH.to_string()),
            inline_truncated: true,
        };
        let stats = aggregate_diff_records(&[trunc], 1).unwrap();
        assert_eq!(stats.category, "Code");
        assert_eq!(stats.added_lines, 1);
        assert_eq!(stats.deleted_lines, 0);
        assert!(stats.partial);
        assert!(
            stats
                .breakdown_tooltip
                .as_deref()
                .unwrap_or("")
                .contains("部分统计：超限或损坏记录已略过")
        );

        let oversized_inline = RawDiffRecord {
            fallback_path: Some("src/a.rs".to_string()),
            blob_len: 0,
            blob: None,
            inline_patch: Some("x".repeat(MAX_DECOMPRESSED_DIFF_BYTES + 1)),
            inline_truncated: false,
        };
        let valid = RawDiffRecord {
            fallback_path: Some("src/a.rs".to_string()),
            blob_len: 0,
            blob: None,
            inline_patch: Some(SAMPLE_PATCH.to_string()),
            inline_truncated: false,
        };
        let stats2 = aggregate_diff_records(&[valid.clone(), oversized_inline], 2).unwrap();
        assert_eq!(stats2.added_lines, 1);
        assert!(stats2.partial);

        let missing = RawDiffRecord {
            fallback_path: Some("src/a.rs".to_string()),
            blob_len: 0,
            blob: None,
            inline_patch: None,
            inline_truncated: false,
        };
        let stats3 = aggregate_diff_records(&[valid, missing], 2).unwrap();
        assert_eq!(stats3.added_lines, 1);
        assert!(stats3.partial);
    }
}
