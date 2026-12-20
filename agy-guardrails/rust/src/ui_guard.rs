//! Frontend native HTML `<select>` write/edit ratchet guard.
//!
//! Enforces custom accessible combobox/listbox Portals instead of native `<select>` across
//! HTML, component (`.jsx/.tsx/.svelte/.astro/.vue`), and JS/TS files, using full-file
//! simulation when the target file exists on disk (`<= 2 MiB`) and falling back to snippet
//! counting otherwise.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Map, Value};

use crate::shell::resolve_rel;

const MAX_UI_FILE_BYTES: u64 = 2 * 1024 * 1024;
const SKIPPED_DIRS: &[&str] = &[
    "tests",
    "test",
    "__tests__",
    "fixtures",
    "__fixtures__",
    "archived",
    "docs",
    "node_modules",
    "target",
    ".cargo-target",
    "dist",
    ".build",
];
const REGEX_PRECEDING_KW: &[&str] = &[
    "return", "case", "throw", "in", "of", "typeof", "void", "delete", "yield", "await", "new",
    "else", "do",
];
const JSX_PRECEDING_KW: &[&str] = &[
    "return",
    "case",
    "throw",
    "in",
    "of",
    "instanceof",
    "typeof",
    "void",
    "delete",
    "yield",
    "await",
    "new",
    "else",
    "do",
    "export",
    "default",
];

fn is_generic_type_open(bytes: &[u8], lt_idx: usize) -> bool {
    let mut k = lt_idx;
    while k > 0 && bytes[k - 1].is_ascii_whitespace() {
        k -= 1;
    }
    if k == 0 {
        return false;
    }
    let prev = bytes[k - 1];
    if prev.is_ascii_alphanumeric() || prev == b'_' || prev == b'$' {
        let mut w_start = k - 1;
        while w_start > 0
            && (bytes[w_start - 1].is_ascii_alphanumeric()
                || bytes[w_start - 1] == b'_'
                || bytes[w_start - 1] == b'$')
        {
            w_start -= 1;
        }
        let word = std::str::from_utf8(&bytes[w_start..k]).unwrap_or("");
        return !JSX_PRECEDING_KW.contains(&word);
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiFileKind {
    Html,
    Component,
    Script,
}

fn is_skipped_ui_path(path: &Path) -> bool {
    for comp in path.components() {
        if let Some(seg) = comp.as_os_str().to_str()
            && SKIPPED_DIRS.contains(&seg.to_ascii_lowercase().as_str())
        {
            return true;
        }
    }
    let Some(base) = path.file_name().and_then(|s| s.to_str()) else {
        return true;
    };
    let lower = base.to_ascii_lowercase();
    lower.contains(".test.")
        || lower.contains(".spec.")
        || lower.contains("_test.")
        || lower.starts_with("test_")
}

/// Classify whether `path` is a guarded production frontend UI file.
pub fn classify_ui_target(path: &Path) -> Option<UiFileKind> {
    if is_skipped_ui_path(path) {
        return None;
    }
    let ext = path
        .extension()
        .and_then(|s| s.to_str())?
        .to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" => Some(UiFileKind::Html),
        "jsx" | "tsx" | "svelte" | "astro" | "vue" => Some(UiFileKind::Component),
        "js" | "mjs" | "cjs" | "ts" | "mts" | "cts" => Some(UiFileKind::Script),
        _ => None,
    }
}

/// Count injected HTML `<select>` patterns inside string literals, ignoring plain prose
/// mentions such as `'零 <select>'` while deduplicating matched open/close tags.
pub fn count_injected_select_in_string(s: &str) -> usize {
    static OPEN_RE: OnceLock<Regex> = OnceLock::new();
    static CLOSE_RE: OnceLock<Regex> = OnceLock::new();
    let open = OPEN_RE.get_or_init(|| {
        Regex::new(r"(?i)<select(?:\s+[A-Za-z_:][\w:.-]*\s*=|>\s*<option)")
            .unwrap_or_else(|_| unreachable!("static regex must compile"))
    });
    let close = CLOSE_RE.get_or_init(|| {
        Regex::new(r"(?i)</select\s*>")
            .unwrap_or_else(|_| unreachable!("static regex must compile"))
    });
    open.find_iter(s).count().max(close.find_iter(s).count())
}

fn is_tag_boundary(b: Option<u8>) -> bool {
    match b {
        None => true,
        Some(ch) => matches!(ch, b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'>' | b'/'),
    }
}

fn matches_tag_name(bytes: &[u8], i: usize, tag: &[u8], ci: bool) -> bool {
    let start = i + 1;
    let end = start + tag.len();
    if bytes.get(i) != Some(&b'<') || end > bytes.len() {
        return false;
    }
    let matched = if ci {
        bytes[start..end].eq_ignore_ascii_case(tag)
    } else {
        &bytes[start..end] == tag
    };
    matched && is_tag_boundary(bytes.get(end).copied())
}

fn find_closing_tag_ci(bytes: &[u8], start: usize, tag: &[u8]) -> Option<(usize, usize)> {
    let n = bytes.len();
    let mut i = start;
    while i + 2 + tag.len() <= n {
        if bytes[i] == b'<'
            && bytes[i + 1] == b'/'
            && bytes[i + 2..i + 2 + tag.len()].eq_ignore_ascii_case(tag)
            && is_tag_boundary(bytes.get(i + 2 + tag.len()).copied())
        {
            let mut end = i + 2 + tag.len();
            while end < n && bytes[end] != b'>' {
                end += 1;
            }
            return Some((i, (end + 1).min(n)));
        }
        i += 1;
    }
    None
}

fn skip_open_tag_end(bytes: &[u8], mut i: usize) -> (usize, bool) {
    let mut quote: Option<u8> = None;
    let mut last_non_ws: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
            last_non_ws = Some(b);
        } else if b == b'>' {
            return (i + 1, last_non_ws == Some(b'/'));
        } else if !b.is_ascii_whitespace() {
            last_non_ws = Some(b);
        }
        i += 1;
    }
    (bytes.len(), false)
}

fn match_create_element_select(bytes: &[u8], dot_idx: usize) -> Option<usize> {
    let n = bytes.len();
    let skip_ws = |mut k: usize| {
        while k < n && bytes[k].is_ascii_whitespace() {
            k += 1;
        }
        k
    };
    if bytes.get(dot_idx) != Some(&b'.') {
        return None;
    }
    let mut i = skip_ws(dot_idx + 1);
    const NAME: &[u8] = b"createElement";
    if i + NAME.len() > n || &bytes[i..i + NAME.len()] != NAME {
        return None;
    }
    i += NAME.len();
    if i < n && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$') {
        return None;
    }
    i = skip_ws(i);
    if bytes.get(i) != Some(&b'(') {
        return None;
    }
    i = skip_ws(i + 1);
    let quote = *bytes.get(i)?;
    if !matches!(quote, b'\'' | b'"' | b'`') {
        return None;
    }
    i += 1;
    if i + 6 >= n || !bytes[i..i + 6].eq_ignore_ascii_case(b"select") {
        return None;
    }
    i += 6;
    if bytes.get(i) != Some(&quote) {
        return None;
    }
    i = skip_ws(i + 1);
    matches!(bytes.get(i), Some(b')' | b',')).then_some(i)
}

fn scan_regex_literal(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'/') {
        return None;
    }
    let mut i = start + 1;
    let mut in_class = false;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' | b'\r' => return None,
            b'\\' => i += 2,
            b'[' => {
                in_class = true;
                i += 1;
            }
            b']' if in_class => {
                in_class = false;
                i += 1;
            }
            b'/' if !in_class => {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                    i += 1;
                }
                return Some(i);
            }
            _ => i += 1,
        }
    }
    None
}

fn scan_quoted_string(
    bytes: &[u8],
    start: usize,
    quote: u8,
    stop_at_newline: bool,
) -> (String, usize) {
    let mut i = start + 1;
    let mut buf = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() {
            buf.push(bytes[i + 1]);
            i += 2;
        } else if stop_at_newline && matches!(b, b'\n' | b'\r') {
            break;
        } else if b == quote {
            return (String::from_utf8_lossy(&buf).into_owned(), i + 1);
        } else {
            buf.push(b);
            i += 1;
        }
    }
    (String::from_utf8_lossy(&buf).into_owned(), i)
}

fn scan_template_literal(
    bytes: &[u8],
    start: usize,
    is_component: bool,
    count: &mut usize,
) -> usize {
    let mut i = start + 1;
    let mut static_buf = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() {
            static_buf.push(bytes[i + 1]);
            i += 2;
        } else if b == b'`' {
            i += 1;
            break;
        } else if b == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            static_buf.push(b'X');
            let (expr_count, next_i) = scan_js_or_component_inner(bytes, i + 2, is_component, true);
            *count += expr_count;
            i = next_i;
        } else {
            static_buf.push(b);
            i += 1;
        }
    }
    *count += count_injected_select_in_string(&String::from_utf8_lossy(&static_buf));
    i
}

/// Skip HTML comment / `<style>` / `<script>` block starting at `i` (returning `Some((added, next_i))`).
fn try_scan_markup_block(bytes: &[u8], i: usize, is_component: bool) -> Option<(usize, usize)> {
    let n = bytes.len();
    if bytes[i..].starts_with(b"<!--") {
        let next = bytes[i + 4..]
            .windows(3)
            .position(|w| w == b"-->")
            .map_or(n, |rel| i + 7 + rel);
        return Some((0, next));
    }
    if is_component && is_generic_type_open(bytes, i) {
        return None;
    }
    let ci = !is_component;
    if matches_tag_name(bytes, i, b"style", ci) {
        let (body_start, self_closing) = skip_open_tag_end(bytes, i + 6);
        if self_closing {
            return Some((0, body_start));
        }
        let next = find_closing_tag_ci(bytes, body_start, b"style").map_or(n, |(_, end)| end);
        return Some((0, next));
    }
    if matches_tag_name(bytes, i, b"script", ci) {
        let (body_start, self_closing) = skip_open_tag_end(bytes, i + 7);
        if self_closing {
            return Some((0, body_start));
        }
        return if let Some((cs, ce)) = find_closing_tag_ci(bytes, body_start, b"script") {
            let (sub, _) = scan_js_or_component_inner(&bytes[body_start..cs], 0, false, false);
            Some((sub, ce))
        } else {
            let (sub, _) = scan_js_or_component_inner(&bytes[body_start..], 0, false, false);
            Some((sub, n))
        };
    }
    None
}

fn scan_js_or_component_inner(
    bytes: &[u8],
    start: usize,
    is_component: bool,
    stop_on_rbrace: bool,
) -> (usize, usize) {
    let n = bytes.len();
    let mut i = start;
    let mut count = 0usize;
    let mut brace_depth = 0usize;
    let mut regex_allowed = true;

    while i < n {
        let b = bytes[i];
        if stop_on_rbrace {
            if b == b'{' {
                brace_depth += 1;
                regex_allowed = true;
                i += 1;
                continue;
            }
            if b == b'}' {
                if brace_depth == 0 {
                    return (count, i + 1);
                }
                brace_depth -= 1;
                regex_allowed = false;
                i += 1;
                continue;
            }
        }
        if is_component && let Some((added, next_i)) = try_scan_markup_block(bytes, i, true) {
            count += added;
            i = next_i;
            continue;
        }
        if b == b'/'
            && i + 1 < n
            && bytes[i + 1] == b'/'
            && !(is_component && i > 0 && bytes[i - 1] == b':')
        {
            i += 2;
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < n && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = if i + 1 < n { i + 2 } else { n };
            continue;
        }
        if b == b'/'
            && regex_allowed
            && let Some(end_re) = scan_regex_literal(bytes, i)
        {
            regex_allowed = false;
            i = end_re;
            continue;
        }
        if b == b'`' {
            i = scan_template_literal(bytes, i, is_component, &mut count);
            regex_allowed = false;
            continue;
        }
        if b == b'"' {
            let (s, next_i) = scan_quoted_string(bytes, i, b'"', true);
            count += count_injected_select_in_string(&s);
            regex_allowed = false;
            i = next_i;
            continue;
        }
        if b == b'\'' && !(is_component && i > 0 && bytes[i - 1].is_ascii_alphanumeric()) {
            let (s, next_i) = scan_quoted_string(bytes, i, b'\'', true);
            count += count_injected_select_in_string(&s);
            regex_allowed = false;
            i = next_i;
            continue;
        }
        if is_component && matches_tag_name(bytes, i, b"select", false) {
            count += 1;
            regex_allowed = false;
            i += 7;
            continue;
        }
        if b == b'.'
            && let Some(next_i) = match_create_element_select(bytes, i)
        {
            count += 1;
            regex_allowed = false;
            i = next_i;
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' || b == b'$' {
            let start_w = i;
            i += 1;
            while i < n
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
            {
                i += 1;
            }
            let word = std::str::from_utf8(&bytes[start_w..i]).unwrap_or("");
            regex_allowed = REGEX_PRECEDING_KW.contains(&word);
            continue;
        }
        regex_allowed = matches!(
            b,
            b'(' | b'['
                | b'{'
                | b','
                | b';'
                | b':'
                | b'='
                | b'!'
                | b'?'
                | b'&'
                | b'|'
                | b'^'
                | b'~'
                | b'+'
                | b'-'
                | b'*'
                | b'%'
                | b'<'
        );
        i += 1;
    }
    (count, i)
}

fn count_html_violations(content: &str) -> usize {
    let bytes = content.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    let mut count = 0usize;
    let mut in_tag = false;

    while i < n {
        if !in_tag {
            if let Some((added, next_i)) = try_scan_markup_block(bytes, i, false) {
                count += added;
                i = next_i;
            } else if matches_tag_name(bytes, i, b"select", true) {
                count += 1;
                in_tag = true;
                i += 7;
            } else if bytes[i] == b'<'
                && i + 1 < n
                && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'/')
            {
                in_tag = true;
                i += 2;
            } else {
                i += 1;
            }
        } else {
            let b = bytes[i];
            if b == b'"' || b == b'\'' {
                let (attr_val, next_i) = scan_quoted_string(bytes, i, b, false);
                count += count_injected_select_in_string(&attr_val);
                i = next_i;
            } else {
                if b == b'>' {
                    in_tag = false;
                }
                i += 1;
            }
        }
    }
    count
}

/// Count native HTML `<select>` violations for the given UI file category.
pub fn count_native_select_violations(content: &str, kind: UiFileKind) -> usize {
    match kind {
        UiFileKind::Html => count_html_violations(content),
        UiFileKind::Component => scan_js_or_component_inner(content.as_bytes(), 0, true, false).0,
        UiFileKind::Script => scan_js_or_component_inner(content.as_bytes(), 0, false, false).0,
    }
}

fn read_regular_text_bounded(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink()
        || !meta.file_type().is_file()
        || meta.len() > MAX_UI_FILE_BYTES
    {
        return None;
    }
    fs::read_to_string(path).ok()
}

fn simulate_edits(before: &str, pairs: &[(String, String)]) -> Option<String> {
    if pairs.is_empty() {
        return None;
    }
    let mut spans: Vec<(usize, usize, &str)> = Vec::new();
    for (target, replacement) in pairs {
        if target.is_empty() {
            return None;
        }
        let mut matched = false;
        for (start, _) in before.match_indices(target.as_str()) {
            matched = true;
            spans.push((start, start + target.len(), replacement.as_str()));
        }
        if !matched {
            return None;
        }
    }
    spans.sort_by_key(|&(start, end, _)| (start, end));
    if spans.windows(2).any(|w| w[0].1 > w[1].0) {
        return None;
    }
    let mut after = String::with_capacity(before.len());
    let mut cursor = 0usize;
    for (start, end, rep) in spans {
        after.push_str(&before[cursor..start]);
        after.push_str(rep);
        cursor = end;
    }
    after.push_str(&before[cursor..]);
    Some(after)
}

fn extract_str<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_str))
}

fn extract_primary_path(args: &Map<String, Value>, cwd: &Path) -> Option<PathBuf> {
    let raw = extract_str(
        args,
        &[
            "Path",
            "TargetFile",
            "path",
            "file_path",
            "target_file",
            "file",
        ],
    )?
    .trim();
    (!raw.is_empty()).then(|| resolve_rel(cwd, raw))
}

fn ui_block_message(path: &Path) -> (bool, String) {
    let base = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("UI file");
    (
        false,
        format!(
            "BLOCKED: Adding native HTML `<select>` in '{base}' is prohibited. Use a custom accessible combobox/listbox Portal instead (set AGY_ALLOW_NATIVE_SELECT=1 for explicit user-approved exceptions)."
        ),
    )
}

/// Evaluate write/edit tool arguments against the native `<select>` ratchet.
pub fn check_ui_write_tool(
    tool_name: &str,
    args: &Map<String, Value>,
    cwd: &Path,
) -> (bool, String) {
    if matches!(tool_name, "write_file" | "write_to_file") {
        let Some(target) = extract_primary_path(args, cwd) else {
            return (true, String::new());
        };
        let Some(kind) = classify_ui_target(&target) else {
            return (true, String::new());
        };
        let Some(content) = extract_str(args, &["Content", "CodeContent", "content"]) else {
            return (true, String::new());
        };
        let is_append = args
            .get("Append")
            .or_else(|| args.get("append"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let old_total = if is_append {
            0
        } else {
            match fs::symlink_metadata(&target) {
                Err(e) if e.kind() == ErrorKind::NotFound => 0,
                Ok(_) => read_regular_text_bounded(&target)
                    .map_or(0, |before| count_native_select_violations(&before, kind)),
                Err(_) => 0,
            }
        };
        return if count_native_select_violations(content, kind) > old_total {
            ui_block_message(&target)
        } else {
            (true, String::new())
        };
    }

    if matches!(
        tool_name,
        "edit_file" | "replace_file_content" | "multi_replace_file_content"
    ) {
        let default_path = extract_primary_path(args, cwd);
        let mut by_file: BTreeMap<PathBuf, Vec<(String, String)>> = BTreeMap::new();
        let old_keys = ["Target", "TargetContent", "old_string", "old_str"];
        let new_keys = ["Replacement", "ReplacementContent", "new_string", "new_str"];

        if let (Some(o), Some(n), Some(p)) = (
            extract_str(args, &old_keys),
            extract_str(args, &new_keys),
            default_path.as_ref(),
        ) {
            by_file
                .entry(p.clone())
                .or_default()
                .push((o.to_string(), n.to_string()));
        }

        for batch_key in ["Edits", "edits", "ReplacementChunks"] {
            let Some(arr) = args.get(batch_key).and_then(Value::as_array) else {
                continue;
            };
            for obj in arr.iter().filter_map(Value::as_object) {
                let item_path = extract_str(obj, &["file_path", "path", "Path", "TargetFile"])
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|raw| resolve_rel(cwd, raw))
                    .or_else(|| default_path.clone());
                if let (Some(p), Some(o), Some(n)) = (
                    item_path,
                    extract_str(obj, &old_keys),
                    extract_str(obj, &new_keys),
                ) {
                    by_file
                        .entry(p)
                        .or_default()
                        .push((o.to_string(), n.to_string()));
                }
            }
        }

        for (file_path, pairs) in by_file {
            let Some(kind) = classify_ui_target(&file_path) else {
                continue;
            };
            let increased = if let Some(before) = read_regular_text_bounded(&file_path)
                && let Some(after) = simulate_edits(&before, &pairs)
            {
                count_native_select_violations(&after, kind)
                    > count_native_select_violations(&before, kind)
            } else {
                let old_sum: usize = pairs
                    .iter()
                    .map(|(o, _)| count_native_select_violations(o, kind))
                    .sum();
                let new_sum: usize = pairs
                    .iter()
                    .map(|(_, n)| count_native_select_violations(n, kind))
                    .sum();
                new_sum > old_sum
            };
            if increased {
                return ui_block_message(&file_path);
            }
        }
    }

    (true, String::new())
}
