//! Hunk-aware unified diff sanitizer and Gate 2 secret scanner for review bundles.

use crate::bundle::{BundleError, is_sensitive_bundle_path};
use crate::diff::is_test_path;
use crate::scanner::detect_hardcoded_secret;

pub fn check_sanitized_diff_for_secrets(diff_text: &str) -> Result<(), BundleError> {
    let mut cur_file = String::from("diff");
    let mut in_hunk = false;
    let mut old_rem = 0usize;
    let mut new_rem = 0usize;
    let mut hits = Vec::new();
    for (idx, line) in diff_text.lines().enumerate() {
        if !in_hunk {
            if let Some((a, b)) = parse_diff_git_header_paths(line) {
                cur_file = if b != "/dev/null" && !b.is_empty() {
                    b
                } else {
                    a
                };
                continue;
            }
            if let Some(p) = parse_unified_file_header(line, "+++ ")
                .or_else(|| parse_unified_file_header(line, "--- "))
            {
                if p != "/dev/null" && !p.is_empty() {
                    cur_file = p;
                }
                continue;
            }
        }
        if let Some((o_cnt, n_cnt)) = parse_hunk_line_counts(line) {
            in_hunk = o_cnt > 0 || n_cnt > 0;
            old_rem = o_cnt;
            new_rem = n_cnt;
            continue;
        }
        if !in_hunk {
            continue;
        }
        step_hunk_counters(line, &mut in_hunk, &mut old_rem, &mut new_rem);
        if is_test_path(&cur_file) || line == "\\ No newline at end of file" {
            continue;
        }
        let body = line
            .strip_prefix('+')
            .or_else(|| line.strip_prefix('-'))
            .or_else(|| line.strip_prefix(' '))
            .unwrap_or(line);
        if detect_hardcoded_secret(body).is_some() {
            hits.push(format!("{cur_file}:diff-line-{}", idx + 1));
            if hits.len() >= 5 {
                break;
            }
        }
    }
    if !hits.is_empty() {
        return Err(BundleError::SecretDetected { details: hits });
    }
    Ok(())
}

pub fn filter_sensitive_diff_sections(raw_diff: &str) -> String {
    let mut out = String::with_capacity(raw_diff.len());
    let mut skip_current = false;
    let mut in_git_block = false;
    let mut in_hunk = false;
    let mut old_rem = 0usize;
    let mut new_rem = 0usize;

    for line in raw_diff.lines() {
        if !in_hunk {
            if let Some((a_path, b_path)) = parse_diff_git_header_paths(line) {
                in_git_block = true;
                skip_current =
                    is_sensitive_bundle_path(&a_path) || is_sensitive_bundle_path(&b_path);
            } else if let Some(p) = parse_unified_file_header(line, "--- ") {
                if !in_git_block {
                    skip_current = is_sensitive_bundle_path(&p);
                } else if is_sensitive_bundle_path(&p) {
                    skip_current = true;
                }
            } else if let Some(p) = parse_unified_file_header(line, "+++ ")
                && is_sensitive_bundle_path(&p)
            {
                skip_current = true;
            }
        }
        if let Some((o_cnt, n_cnt)) = parse_hunk_line_counts(line) {
            in_hunk = o_cnt > 0 || n_cnt > 0;
            old_rem = o_cnt;
            new_rem = n_cnt;
        } else if in_hunk {
            step_hunk_counters(line, &mut in_hunk, &mut old_rem, &mut new_rem);
        }

        if !skip_current {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn parse_hunk_line_counts(line: &str) -> Option<(usize, usize)> {
    let rest = line.strip_prefix("@@ -")?;
    let (hdr, _) = rest.split_once(" @@")?;
    let (old_spec, new_spec) = hdr.split_once(" +")?;
    let old_cnt = old_spec
        .split_once(',')
        .map_or(1, |(_, c)| c.parse().unwrap_or(1));
    let new_cnt = new_spec
        .split_once(',')
        .map_or(1, |(_, c)| c.parse().unwrap_or(1));
    Some((old_cnt, new_cnt))
}

fn step_hunk_counters(line: &str, in_hunk: &mut bool, old_rem: &mut usize, new_rem: &mut usize) {
    if line == "\\ No newline at end of file" {
        return;
    }
    if line.starts_with('+') {
        *new_rem = new_rem.saturating_sub(1);
    } else if line.starts_with('-') {
        *old_rem = old_rem.saturating_sub(1);
    } else if line.starts_with(' ') || line.is_empty() {
        *old_rem = old_rem.saturating_sub(1);
        *new_rem = new_rem.saturating_sub(1);
    } else {
        *in_hunk = false;
        *old_rem = 0;
        *new_rem = 0;
        return;
    }
    if *old_rem == 0 && *new_rem == 0 {
        *in_hunk = false;
    }
}

fn parse_diff_git_header_paths(line: &str) -> Option<(String, String)> {
    let rest = line.strip_prefix("diff --git ")?.trim();
    if let Some(after_q) = rest.strip_prefix('"') {
        let (a_raw, rem) = split_quoted_token(after_q)?;
        let rem = rem.trim_start();
        let b_raw = if let Some(bq) = rem.strip_prefix('"') {
            split_quoted_token(bq)?.0
        } else {
            rem.to_string()
        };
        Some((strip_ab_prefix(&a_raw), strip_ab_prefix(&b_raw)))
    } else if let Some((a_part, b_part)) = rest.split_once(" b/") {
        Some((
            strip_ab_prefix(a_part.trim_matches('"')),
            b_part.trim_matches('"').to_string(),
        ))
    } else {
        let mut parts = rest.splitn(2, ' ');
        let a = strip_ab_prefix(parts.next()?.trim_matches('"'));
        let b = strip_ab_prefix(parts.next().unwrap_or("").trim_matches('"'));
        Some((a, b))
    }
}

fn split_quoted_token(s: &str) -> Option<(String, &str)> {
    let mut out = String::new();
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if escaped {
            out.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return Some((out, &s[idx + 1..]));
        } else {
            out.push(ch);
        }
    }
    None
}

fn parse_unified_file_header(line: &str, prefix: &str) -> Option<String> {
    let rest = line.strip_prefix(prefix)?;
    let path_part = rest.split('\t').next().unwrap_or(rest).trim();
    let unquoted = path_part.trim_matches('"');
    if unquoted == "/dev/null" {
        return Some("/dev/null".to_string());
    }
    Some(strip_ab_prefix(unquoted))
}

fn strip_ab_prefix(p: &str) -> String {
    p.strip_prefix("a/")
        .or_else(|| p.strip_prefix("b/"))
        .unwrap_or(p)
        .to_string()
}
