//! Bounded-memory, bounded-comparison unified diff generator and test replay helper.

use std::fmt::Write as _;

pub const MAX_MYERS_D: usize = 1_024;
pub const MAX_MYERS_COMPARISONS: usize = 2_000_000;
pub const MAX_DIFF_ARTIFACT_BYTES: usize = 2_359_296;
const CONTEXT_LINES: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Line<'a> {
    text: &'a str,
    has_nl: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditOp<'a> {
    Equal(Line<'a>),
    Delete(Line<'a>),
    Insert(Line<'a>),
}

fn split_lines(input: &str) -> Vec<Line<'_>> {
    if input.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let bytes = input.as_bytes();
    let mut start = 0usize;
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            out.push(Line {
                text: &input[start..idx],
                has_nl: true,
            });
            start = idx + 1;
        }
    }
    if start < input.len() {
        out.push(Line {
            text: &input[start..],
            has_nl: false,
        });
    }
    out
}

fn myers_bounded<'a>(a: &[Line<'a>], b: &[Line<'a>]) -> Option<Vec<EditOp<'a>>> {
    let n = a.len();
    let m = b.len();
    if n == 0 && m == 0 {
        return Some(Vec::new());
    }
    let max_d = MAX_MYERS_D.min(n.saturating_add(m));
    let offset = max_d as isize;
    let width = max_d.saturating_mul(2).saturating_add(1);
    let mut v = vec![0isize; width];
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let mut comparisons: usize = 0;

    for d in 0..=max_d {
        let d_i = d as isize;
        let mut snapshot = vec![0isize; d.saturating_mul(2).saturating_add(1)];
        let mut k = -d_i;
        while k <= d_i {
            let k_idx = (k + offset) as usize;
            let mut x = if k == -d_i || (k != d_i && v[k_idx - 1] < v[k_idx + 1]) {
                v[k_idx + 1]
            } else {
                v[k_idx - 1] + 1
            };
            let mut y = x - k;
            while (x as usize) < n && (y as usize) < m {
                comparisons = comparisons.saturating_add(1);
                if comparisons > MAX_MYERS_COMPARISONS {
                    return None;
                }
                if a[x as usize] == b[y as usize] {
                    x += 1;
                    y += 1;
                } else {
                    break;
                }
            }
            v[k_idx] = x;
            let snap_idx = (k + d_i) as usize;
            snapshot[snap_idx] = x;
            if (x as usize) >= n && (y as usize) >= m {
                trace.push(snapshot);
                return Some(backtrack_myers(a, b, &trace));
            }
            k += 2;
        }
        trace.push(snapshot);
    }
    None
}

fn backtrack_myers<'a>(a: &[Line<'a>], b: &[Line<'a>], trace: &[Vec<isize>]) -> Vec<EditOp<'a>> {
    let mut x = a.len() as isize;
    let mut y = b.len() as isize;
    let mut rev_ops: Vec<EditOp<'a>> = Vec::with_capacity(a.len() + b.len());

    for d in (1..trace.len()).rev() {
        let prev = &trace[d - 1];
        let prev_d = (d - 1) as isize;
        let k = x - y;
        let prev_k = if k == -(d as isize) {
            k + 1
        } else if k == d as isize {
            k - 1
        } else {
            let left = prev[(k - 1 + prev_d) as usize];
            let right = prev[(k + 1 + prev_d) as usize];
            if left < right { k + 1 } else { k - 1 }
        };
        let prev_x = prev[(prev_k + prev_d) as usize];
        let prev_y = prev_x - prev_k;

        while x > prev_x && y > prev_y {
            x -= 1;
            y -= 1;
            rev_ops.push(EditOp::Equal(a[x as usize]));
        }
        if x == prev_x {
            y -= 1;
            rev_ops.push(EditOp::Insert(b[y as usize]));
        } else {
            x -= 1;
            rev_ops.push(EditOp::Delete(a[x as usize]));
        }
    }
    while x > 0 && y > 0 {
        x -= 1;
        y -= 1;
        rev_ops.push(EditOp::Equal(a[x as usize]));
    }
    rev_ops.reverse();
    rev_ops
}

fn push_checked(out: &mut String, s: &str) -> Result<(), &'static str> {
    if out.len().saturating_add(s.len()) > MAX_DIFF_ARTIFACT_BYTES {
        return Err("oversize_diff_rejected");
    }
    out.push_str(s);
    Ok(())
}

fn push_op_line(out: &mut String, prefix: char, line: Line<'_>) -> Result<(), &'static str> {
    let extra = 1 + line.text.len() + 1 + if line.has_nl { 0 } else { 28 };
    if out.len().saturating_add(extra) > MAX_DIFF_ARTIFACT_BYTES {
        return Err("oversize_diff_rejected");
    }
    out.push(prefix);
    out.push_str(line.text);
    out.push('\n');
    if !line.has_nl {
        out.push_str("\\ No newline at end of file\n");
    }
    Ok(())
}

fn format_hunks(
    old_label: &str,
    new_label: &str,
    ops: &[EditOp<'_>],
) -> Result<String, &'static str> {
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < ops.len() {
        if matches!(ops[i], EditOp::Equal(_)) {
            i += 1;
            continue;
        }
        let start = i.saturating_sub(CONTEXT_LINES);
        let mut end = i;
        while end < ops.len() && !matches!(ops[end], EditOp::Equal(_)) {
            end += 1;
        }
        let ctx_end = (end + CONTEXT_LINES).min(ops.len());
        if let Some(last) = ranges.last_mut() {
            if start <= last.1 {
                last.1 = ctx_end;
            } else {
                ranges.push((start, ctx_end));
            }
        } else {
            ranges.push((start, ctx_end));
        }
        i = end;
    }

    if ranges.is_empty() {
        return Ok(String::new());
    }

    let mut out = String::new();
    push_checked(&mut out, &format!("--- {old_label}\n+++ {new_label}\n"))?;

    let mut old_pos: Vec<usize> = Vec::with_capacity(ops.len() + 1);
    let mut new_pos: Vec<usize> = Vec::with_capacity(ops.len() + 1);
    let (mut oi, mut ni) = (0usize, 0usize);
    old_pos.push(0);
    new_pos.push(0);
    for op in ops {
        match op {
            EditOp::Equal(_) => {
                oi += 1;
                ni += 1;
            }
            EditOp::Delete(_) => oi += 1,
            EditOp::Insert(_) => ni += 1,
        }
        old_pos.push(oi);
        new_pos.push(ni);
    }

    for (start, end) in ranges {
        let old_count = old_pos[end] - old_pos[start];
        let new_count = new_pos[end] - new_pos[start];
        let old_start = if old_count == 0 {
            old_pos[start]
        } else {
            old_pos[start] + 1
        };
        let new_start = if new_count == 0 {
            new_pos[start]
        } else {
            new_pos[start] + 1
        };
        let mut header = String::new();
        let _ = writeln!(
            header,
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@"
        );
        push_checked(&mut out, &header)?;

        for op in &ops[start..end] {
            match *op {
                EditOp::Equal(line) => push_op_line(&mut out, ' ', line)?,
                EditOp::Delete(line) => push_op_line(&mut out, '-', line)?,
                EditOp::Insert(line) => push_op_line(&mut out, '+', line)?,
            }
        }
    }
    Ok(out)
}

/// Generates a bounded unified diff between `old_text` and `new_text`.
pub fn unified_diff_bounded(
    old_label: &str,
    new_label: &str,
    old_text: &str,
    new_text: &str,
) -> Result<String, &'static str> {
    if old_text == new_text {
        return Ok(String::new());
    }
    let old_lines = split_lines(old_text);
    let new_lines = split_lines(new_text);

    let mut prefix = 0usize;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix + prefix < old_lines.len()
        && suffix + prefix < new_lines.len()
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let mid_old = &old_lines[prefix..old_lines.len() - suffix];
    let mid_new = &new_lines[prefix..new_lines.len() - suffix];

    let mid_ops = match myers_bounded(mid_old, mid_new) {
        Some(ops) => ops,
        None => {
            let mut linear = Vec::with_capacity(mid_old.len() + mid_new.len());
            for &l in mid_old {
                linear.push(EditOp::Delete(l));
            }
            for &l in mid_new {
                linear.push(EditOp::Insert(l));
            }
            linear
        }
    };

    let mut all_ops = Vec::with_capacity(prefix + mid_ops.len() + suffix);
    for &l in &old_lines[..prefix] {
        all_ops.push(EditOp::Equal(l));
    }
    all_ops.extend(mid_ops);
    for &l in &old_lines[old_lines.len() - suffix..] {
        all_ops.push(EditOp::Equal(l));
    }
    format_hunks(old_label, new_label, &all_ops)
}

fn parse_hunk_old_start(header: &str) -> Result<(usize, usize), String> {
    let rest = header
        .strip_prefix("@@ -")
        .ok_or_else(|| format!("bad hunk header: {header}"))?;
    let old_part = rest
        .split_whitespace()
        .next()
        .ok_or_else(|| format!("missing old range: {header}"))?;
    let mut parts = old_part.split(',');
    let start = parts
        .next()
        .and_then(|s| s.parse::<usize>().ok())
        .ok_or_else(|| format!("bad old start: {header}"))?;
    let count = match parts.next() {
        Some(c) => c
            .parse::<usize>()
            .map_err(|_| format!("bad old count: {header}"))?,
        None => 1,
    };
    Ok((start, count))
}

/// Applies a unified diff produced by `unified_diff_bounded` to `old_text`.
pub fn apply_unified_diff(old_text: &str, patch: &str) -> Result<String, String> {
    if patch.is_empty() {
        return Ok(old_text.to_string());
    }
    let old_lines = split_lines(old_text);
    let patch_lines: Vec<&str> = patch.split('\n').collect();
    let mut out_lines: Vec<(String, bool)> = Vec::new();
    let mut old_idx = 0usize;
    let mut i = 0usize;

    while i < patch_lines.len() && !patch_lines[i].starts_with("@@ ") {
        i += 1;
    }

    while i < patch_lines.len() {
        let header = patch_lines[i];
        if header.is_empty() {
            i += 1;
            continue;
        }
        let (old_start, old_count) = parse_hunk_old_start(header)?;
        let target_idx = if old_count == 0 {
            old_start
        } else {
            old_start.saturating_sub(1)
        };
        if target_idx < old_idx || target_idx > old_lines.len() {
            return Err(format!(
                "hunk out of range: target={target_idx} idx={old_idx}"
            ));
        }
        while old_idx < target_idx {
            out_lines.push((
                old_lines[old_idx].text.to_string(),
                old_lines[old_idx].has_nl,
            ));
            old_idx += 1;
        }
        i += 1;
        while i < patch_lines.len() && !patch_lines[i].starts_with("@@ ") {
            let line = patch_lines[i];
            if line.is_empty() && i + 1 == patch_lines.len() {
                break;
            }
            if line == "\\ No newline at end of file" {
                i += 1;
                continue;
            }
            let next_no_nl =
                patch_lines.get(i + 1).copied() == Some("\\ No newline at end of file");
            let has_nl = !next_no_nl;
            if let Some(body) = line.strip_prefix(' ') {
                let expected = old_lines
                    .get(old_idx)
                    .ok_or_else(|| "context beyond EOF".to_string())?;
                if expected.text != body || expected.has_nl != has_nl {
                    return Err(format!("context mismatch at line {}", old_idx + 1));
                }
                out_lines.push((body.to_string(), has_nl));
                old_idx += 1;
            } else if let Some(body) = line.strip_prefix('-') {
                let expected = old_lines
                    .get(old_idx)
                    .ok_or_else(|| "delete beyond EOF".to_string())?;
                if expected.text != body || expected.has_nl != has_nl {
                    return Err(format!("delete mismatch at line {}", old_idx + 1));
                }
                old_idx += 1;
            } else if let Some(body) = line.strip_prefix('+') {
                out_lines.push((body.to_string(), has_nl));
            } else {
                return Err(format!("unexpected patch line: {line}"));
            }
            i += 1;
        }
    }

    while old_idx < old_lines.len() {
        out_lines.push((
            old_lines[old_idx].text.to_string(),
            old_lines[old_idx].has_nl,
        ));
        old_idx += 1;
    }

    let mut result = String::new();
    for (text, has_nl) in out_lines {
        result.push_str(&text);
        if has_nl {
            result.push('\n');
        }
    }
    Ok(result)
}
