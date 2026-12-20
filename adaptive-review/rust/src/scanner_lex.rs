//! Language-aware lexical stripping, string masking, word boundary matching, and
//! context-aware frontend `<select>` hunk scanning for `scanner` (zero regex dependency).

use crate::diff::{HunkLine, Lang};

/// Returns true only when the line contains no executable code after stripping comments.
pub fn is_comment_only(trimmed: &str, lang: Lang) -> bool {
    if trimmed.is_empty() {
        return true;
    }
    match lang {
        Lang::Rust | Lang::TypeScript | Lang::JavaScript | Lang::Go | Lang::Swift | Lang::CCpp => {
            if trimmed == "*" {
                return true;
            }
            if let Some(after) = trimmed.strip_prefix("*/") {
                return strip_comments(after.trim(), lang).trim().is_empty();
            }
            if trimmed.starts_with("* ")
                && !trimmed.contains('=')
                && !trimmed.contains(';')
                && !trimmed.contains('{')
                && !trimmed.contains('}')
                && !trimmed.contains("->")
                && !trimmed.contains("::")
                && !trimmed.contains('(')
            {
                return true;
            }
            strip_comments(trimmed, lang).trim().is_empty()
        }
        Lang::Python | Lang::Shell | Lang::Config => trimmed.starts_with('#'),
        Lang::Sql => strip_comments(trimmed, lang).trim().is_empty(),
        Lang::Markdown | Lang::Other => false,
    }
}

/// Strip single-line and inline block comments while accurately respecting language string/literal rules.
pub fn strip_comments(line: &str, lang: Lang) -> String {
    match lang {
        Lang::Rust | Lang::TypeScript | Lang::JavaScript | Lang::Go | Lang::Swift | Lang::CCpp => {
            lex_c_family(line, lang, false)
        }
        Lang::Python => lex_python_or_shell(line, false, false),
        Lang::Shell => lex_python_or_shell(line, true, false),
        Lang::Config => {
            if line.trim_start().starts_with('#') {
                String::new()
            } else {
                line.to_string()
            }
        }
        Lang::Sql => lex_sql(line, false),
        Lang::Markdown | Lang::Other => line.to_string(),
    }
}

/// Replace string literal contents with spaces (preserving delimiters) so keyword/symbol checks
/// do not false-positive on log/help text or self-referential pattern strings.
pub fn mask_string_literals(code: &str, lang: Lang) -> String {
    match lang {
        Lang::Rust | Lang::TypeScript | Lang::JavaScript | Lang::Go | Lang::Swift | Lang::CCpp => {
            lex_c_family(code, lang, true)
        }
        Lang::Python => lex_python_or_shell(code, false, true),
        Lang::Shell => lex_python_or_shell(code, true, true),
        Lang::Sql => lex_sql(code, true),
        Lang::Config | Lang::Markdown | Lang::Other => code.to_string(),
    }
}

fn lex_c_family(line: &str, lang: Lang, mask_strings: bool) -> String {
    let line_trimmed = line.trim_start();
    let effective = line_trimmed.strip_prefix("*/").unwrap_or(line);
    let bytes = effective.as_bytes();
    let len = bytes.len();
    let mut out = Vec::with_capacity(len);
    let mut i = 0;
    let mut template_braces: Vec<u32> = Vec::new();
    let mut in_template_text = false;

    while i < len {
        if in_template_text {
            let allow_escape = lang != Lang::Go;
            let allow_interp = matches!(lang, Lang::TypeScript | Lang::JavaScript);
            if allow_escape && bytes[i] == b'\\' && i + 1 < len {
                if mask_strings {
                    out.extend_from_slice(b"  ");
                } else {
                    out.extend_from_slice(&bytes[i..i + 2]);
                }
                i += 2;
                continue;
            }
            if allow_interp && bytes[i] == b'$' && i + 1 < len && bytes[i + 1] == b'{' {
                out.extend_from_slice(b"${");
                i += 2;
                template_braces.push(0);
                in_template_text = false;
                continue;
            }
            if bytes[i] == b'`' {
                out.push(b'`');
                i += 1;
                in_template_text = false;
                continue;
            }
            out.push(if mask_strings { b' ' } else { bytes[i] });
            i += 1;
            continue;
        }

        let b = bytes[i];
        if !template_braces.is_empty() {
            if b == b'{' {
                if let Some(top) = template_braces.last_mut() {
                    *top = top.saturating_add(1);
                }
                out.push(b'{');
                i += 1;
                continue;
            }
            if b == b'}' {
                if let Some(top) = template_braces.last_mut()
                    && *top > 0
                {
                    *top -= 1;
                    out.push(b'}');
                    i += 1;
                    continue;
                }
                template_braces.pop();
                out.push(b'}');
                i += 1;
                in_template_text = true;
                continue;
            }
        }

        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            break;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut closed = false;
            while i + 1 < len {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                break;
            }
            out.push(b' ');
            continue;
        }
        if lang == Lang::Rust && (b == b'r' || (b == b'b' && i + 1 < len && bytes[i + 1] == b'r')) {
            let prev_ok = i == 0 || !is_ident_byte(bytes[i - 1]);
            if prev_ok && let Some((prefix_end, hashes)) = parse_rust_raw_str_start(bytes, i) {
                out.extend_from_slice(&bytes[i..prefix_end]);
                i = prefix_end;
                while i < len {
                    if bytes[i] == b'"' && has_n_hashes(bytes, i + 1, hashes) {
                        out.push(b'"');
                        out.extend(std::iter::repeat_n(b'#', hashes));
                        i += 1 + hashes;
                        break;
                    }
                    out.push(if mask_strings { b' ' } else { bytes[i] });
                    i += 1;
                }
                continue;
            }
        }
        if b == b'"' {
            out.push(b'"');
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    if mask_strings {
                        out.extend_from_slice(b"  ");
                    } else {
                        out.extend_from_slice(&bytes[i..i + 2]);
                    }
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    out.push(b'"');
                    i += 1;
                    break;
                }
                out.push(if mask_strings { b' ' } else { bytes[i] });
                i += 1;
            }
            continue;
        }
        if b == b'`' && matches!(lang, Lang::TypeScript | Lang::JavaScript | Lang::Go) {
            out.push(b'`');
            i += 1;
            in_template_text = true;
            continue;
        }
        if b == b'\'' {
            if lang == Lang::Rust {
                if let Some(end_idx) = match_rust_char_literal(bytes, i) {
                    if mask_strings {
                        out.push(b'\'');
                        out.extend(std::iter::repeat_n(b' ', end_idx.saturating_sub(i + 1)));
                        out.push(b'\'');
                    } else {
                        out.extend_from_slice(&bytes[i..=end_idx]);
                    }
                    i = end_idx + 1;
                    continue;
                }
                out.push(b'\'');
                i += 1;
                continue;
            } else {
                out.push(b'\'');
                i += 1;
                while i < len {
                    if bytes[i] == b'\\' && i + 1 < len {
                        if mask_strings {
                            out.extend_from_slice(b"  ");
                        } else {
                            out.extend_from_slice(&bytes[i..i + 2]);
                        }
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b'\'' {
                        out.push(b'\'');
                        i += 1;
                        break;
                    }
                    out.push(if mask_strings { b' ' } else { bytes[i] });
                    i += 1;
                }
                continue;
            }
        }
        out.push(b);
        i += 1;
    }

    String::from_utf8_lossy(&out).trim_end().to_string()
}

fn parse_rust_raw_str_start(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    let mut i = start;
    if bytes.get(i) == Some(&b'b') {
        i += 1;
    }
    if bytes.get(i) != Some(&b'r') {
        return None;
    }
    i += 1;
    let mut hashes = 0usize;
    while bytes.get(i) == Some(&b'#') {
        hashes += 1;
        i += 1;
    }
    (bytes.get(i) == Some(&b'"')).then_some((i + 1, hashes))
}

fn has_n_hashes(bytes: &[u8], start: usize, hashes: usize) -> bool {
    start + hashes <= bytes.len() && bytes[start..start + hashes].iter().all(|&b| b == b'#')
}

fn match_rust_char_literal(bytes: &[u8], start: usize) -> Option<usize> {
    let len = bytes.len();
    if start + 2 >= len || bytes[start] != b'\'' {
        return None;
    }
    if bytes[start + 1] == b'\\' {
        let mut j = (start + 3).min(len);
        let max_scan = (start + 12).min(len);
        while j < max_scan {
            if bytes[j] == b'\'' {
                return Some(j);
            }
            j += 1;
        }
        return None;
    }
    let rest = std::str::from_utf8(&bytes[start + 1..]).ok()?;
    let ch = rest.chars().next()?;
    if ch == '\'' {
        return None;
    }
    let close_idx = start + 1 + ch.len_utf8();
    (close_idx < len && bytes[close_idx] == b'\'').then_some(close_idx)
}

fn lex_python_or_shell(line: &str, is_shell: bool, mask_strings: bool) -> String {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut out = Vec::with_capacity(len);
    let mut i = 0;

    while i < len {
        let b = bytes[i];
        if is_shell && b == b'\\' && i + 1 < len {
            out.extend_from_slice(&bytes[i..i + 2]);
            i += 2;
            continue;
        }
        if b == b'#' {
            let is_comment = !is_shell
                || i == 0
                || matches!(
                    bytes[i - 1],
                    b' ' | b'\t' | b';' | b'&' | b'|' | b'(' | b'\n'
                );
            if is_comment {
                break;
            }
            out.push(b);
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            let quote = b;
            let allow_esc = quote == b'"' || !is_shell;
            out.push(quote);
            i += 1;
            while i < len {
                if allow_esc && bytes[i] == b'\\' && i + 1 < len {
                    if mask_strings {
                        out.extend_from_slice(b"  ");
                    } else {
                        out.extend_from_slice(&bytes[i..i + 2]);
                    }
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    out.push(quote);
                    i += 1;
                    break;
                }
                out.push(if mask_strings { b' ' } else { bytes[i] });
                i += 1;
            }
            continue;
        }
        out.push(b);
        i += 1;
    }

    String::from_utf8_lossy(&out).trim_end().to_string()
}

fn lex_sql(line: &str, mask_strings: bool) -> String {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut out = Vec::with_capacity(len);
    let mut i = 0;

    while i < len {
        let b = bytes[i];
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
            break;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut closed = false;
            while i + 1 < len {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                break;
            }
            out.push(b' ');
            continue;
        }
        if b == b'\'' {
            out.push(b'\'');
            i += 1;
            while i < len {
                if bytes[i] == b'\'' {
                    if i + 1 < len && bytes[i + 1] == b'\'' {
                        if mask_strings {
                            out.extend_from_slice(b"  ");
                        } else {
                            out.extend_from_slice(b"''");
                        }
                        i += 2;
                        continue;
                    }
                    out.push(b'\'');
                    i += 1;
                    break;
                }
                out.push(if mask_strings { b' ' } else { bytes[i] });
                i += 1;
            }
            continue;
        }
        out.push(b);
        i += 1;
    }
    String::from_utf8_lossy(&out).trim_end().to_string()
}

/// Match standalone function call `name(` that is NOT a method call (`.name(`) or identifier suffix.
pub fn contains_standalone_call(haystack: &str, name: &str) -> bool {
    let needle = format!("{name}(");
    if needle.len() > haystack.len() {
        return false;
    }
    let hb = haystack.as_bytes();
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(&needle) {
        let abs = start + pos;
        let prev_ok = abs == 0 || (!is_ident_byte(hb[abs - 1]) && hb[abs - 1] != b'.');
        if prev_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

/// ASCII identifier word-boundary match (zero regex, zero ReDoS).
pub fn contains_word(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    let hb = haystack.as_bytes();
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs = start + pos;
        let end = abs + needle.len();
        let before_ok = abs == 0 || !is_ident_byte(hb[abs - 1]);
        let after_ok = end == hb.len() || !is_ident_byte(hb[end]);
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

pub(crate) fn truncate_string_in_place(s: &mut String, max_chars: usize) {
    if let Some((idx, _)) = s.char_indices().nth(max_chars) {
        s.truncate(idx);
        s.push_str("...");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrontendKind {
    Html,
    Component,
    Script,
}

#[derive(Debug, Default)]
pub(crate) struct SelectHunkCounts {
    pub prod_total: usize,
    pub test_total: usize,
    pub first_prod: Option<(u32, String)>,
    pub first_test: Option<(u32, String)>,
}

pub(crate) fn classify_frontend_select_file(path: &str) -> Option<FrontendKind> {
    let lower = path.to_ascii_lowercase();
    for seg in lower.split('/').filter(|s| !s.is_empty()) {
        if matches!(
            seg,
            "archived"
                | "docs"
                | "fixtures"
                | "__fixtures__"
                | "node_modules"
                | "target"
                | ".cargo-target"
                | "dist"
                | ".build"
        ) {
            return None;
        }
    }
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    let ext = base.rsplit('.').next().filter(|e| *e != base)?;
    match ext {
        "html" | "htm" => Some(FrontendKind::Html),
        "jsx" | "tsx" | "svelte" | "astro" | "vue" => Some(FrontendKind::Component),
        "js" | "mjs" | "cjs" | "ts" | "mts" | "cts" => Some(FrontendKind::Script),
        _ => None,
    }
}

fn is_tag_boundary(b: Option<u8>) -> bool {
    b.is_none_or(|c| matches!(c, b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'>' | b'/'))
}

fn matches_tag(bytes: &[u8], i: usize, tag: &[u8], ci: bool) -> bool {
    let end = i + 1 + tag.len();
    bytes.get(i) == Some(&b'<')
        && end <= bytes.len()
        && (if ci {
            bytes[i + 1..end].eq_ignore_ascii_case(tag)
        } else {
            &bytes[i + 1..end] == tag
        })
        && is_tag_boundary(bytes.get(end).copied())
}

fn find_close_tag(bytes: &[u8], mut i: usize, tag: &[u8]) -> Option<(usize, usize)> {
    while i + 2 + tag.len() <= bytes.len() {
        let after = i + 2 + tag.len();
        if bytes[i] == b'<'
            && bytes[i + 1] == b'/'
            && bytes[i + 2..after].eq_ignore_ascii_case(tag)
            && is_tag_boundary(bytes.get(after).copied())
        {
            let end = bytes[after..]
                .iter()
                .position(|&b| b == b'>')
                .map_or(bytes.len(), |p| after + p + 1);
            return Some((i, end));
        }
        i += 1;
    }
    None
}

fn match_create_element_select(bytes: &[u8], dot: usize) -> Option<usize> {
    let n = bytes.len();
    let ws = |mut k: usize| {
        while k < n && bytes[k].is_ascii_whitespace() {
            k += 1;
        }
        k
    };
    let mut i = ws(dot + 1);
    const NAME: &[u8] = b"createElement";
    if i + NAME.len() > n || &bytes[i..i + NAME.len()] != NAME {
        return None;
    }
    i += NAME.len();
    if i < n && (is_ident_byte(bytes[i]) || bytes[i] == b'$') {
        return None;
    }
    i = ws(i);
    if bytes.get(i) != Some(&b'(') {
        return None;
    }
    i = ws(i + 1);
    let q = *bytes.get(i)?;
    if !matches!(q, b'\'' | b'"' | b'`') {
        return None;
    }
    i += 1;
    if i + 6 >= n
        || !bytes[i..i + 6].eq_ignore_ascii_case(b"select")
        || bytes.get(i + 6) != Some(&q)
    {
        return None;
    }
    i = ws(i + 7);
    matches!(bytes.get(i), Some(b')' | b',')).then_some(i)
}

fn count_injected_select_in_string(s: &str) -> usize {
    let b = s.as_bytes();
    let (n, mut opens, mut closes, mut i) = (b.len(), 0usize, 0usize, 0usize);
    while i < n {
        if i + 7 <= n && b[i] == b'<' && b[i + 1..i + 7].eq_ignore_ascii_case(b"select") {
            let mut j = i + 7;
            if j < n && b[j].is_ascii_whitespace() {
                while j < n && b[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < n && (b[j].is_ascii_alphabetic() || matches!(b[j], b'_' | b':')) {
                    while j < n && (is_ident_byte(b[j]) || matches!(b[j], b':' | b'.' | b'-')) {
                        j += 1;
                    }
                    while j < n && b[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if b.get(j) == Some(&b'=') {
                        opens += 1;
                        i = j + 1;
                        continue;
                    }
                }
            } else if b.get(j) == Some(&b'>') {
                j += 1;
                while j < n && b[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j + 7 <= n
                    && b[j..j + 7].eq_ignore_ascii_case(b"<option")
                    && is_tag_boundary(b.get(j + 7).copied())
                {
                    opens += 1;
                    i = j + 7;
                    continue;
                }
            }
        } else if i + 8 <= n && b[i..i + 8].eq_ignore_ascii_case(b"</select") {
            let mut j = i + 8;
            while j < n && b[j].is_ascii_whitespace() {
                j += 1;
            }
            if b.get(j) == Some(&b'>') {
                closes += 1;
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    opens.max(closes)
}

#[derive(Default)]
struct MarkupState {
    in_html_comment: bool,
    in_style: bool,
    in_script: bool,
    in_block_comment: bool,
}

fn scan_quoted_on_line(b: &[u8], start: usize, q: u8) -> (String, usize) {
    let (mut i, mut buf) = (start + 1, Vec::new());
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() {
            buf.push(b[i + 1]);
            i += 2;
        } else if b[i] == q {
            return (String::from_utf8_lossy(&buf).into_owned(), i + 1);
        } else {
            buf.push(b[i]);
            i += 1;
        }
    }
    (String::from_utf8_lossy(&buf).into_owned(), i)
}

fn scan_code_or_markup_line(
    bytes: &[u8],
    is_html: bool,
    is_component: bool,
    st: &mut MarkupState,
) -> usize {
    let (n, mut i, mut count) = (bytes.len(), 0usize, 0usize);
    let allow_markup = is_html || is_component;
    while i < n {
        if allow_markup && st.in_html_comment {
            if let Some(pos) = bytes[i..].windows(3).position(|w| w == b"-->") {
                st.in_html_comment = false;
                i += pos + 3;
                continue;
            }
            break;
        }
        if allow_markup && st.in_style {
            if let Some((_, ce)) = find_close_tag(bytes, i, b"style") {
                st.in_style = false;
                i = ce;
                continue;
            }
            break;
        }
        if allow_markup
            && st.in_script
            && let Some((cs, ce)) = find_close_tag(bytes, i, b"script")
        {
            let mut sub_st = MarkupState {
                in_block_comment: st.in_block_comment,
                ..MarkupState::default()
            };
            count += scan_code_or_markup_line(&bytes[i..cs], false, false, &mut sub_st);
            st.in_block_comment = sub_st.in_block_comment;
            st.in_script = false;
            i = ce;
            continue;
        }
        if st.in_block_comment {
            if let Some(pos) = bytes[i..].windows(2).position(|w| w == b"*/") {
                st.in_block_comment = false;
                i += pos + 2;
                continue;
            }
            break;
        }
        let in_markup_mode = allow_markup && !st.in_script;
        if in_markup_mode && bytes[i..].starts_with(b"<!--") {
            st.in_html_comment = true;
            i += 4;
            continue;
        }
        if in_markup_mode && matches_tag(bytes, i, b"style", true) {
            i = bytes[i + 6..]
                .iter()
                .position(|&b| b == b'>')
                .map_or(n, |p| i + 7 + p);
            st.in_style = true;
            continue;
        }
        if in_markup_mode && matches_tag(bytes, i, b"script", true) {
            i = bytes[i + 7..]
                .iter()
                .position(|&b| b == b'>')
                .map_or(n, |p| i + 8 + p);
            st.in_script = true;
            continue;
        }
        let b = bytes[i];
        if b == b'/'
            && i + 1 < n
            && bytes[i + 1] == b'/'
            && !(in_markup_mode && i > 0 && bytes[i - 1] == b':')
        {
            break;
        }
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
            st.in_block_comment = true;
            i += 2;
            continue;
        }
        if matches!(b, b'"' | b'`')
            || (b == b'\'' && !(in_markup_mode && i > 0 && bytes[i - 1].is_ascii_alphanumeric()))
        {
            let (s, next) = scan_quoted_on_line(bytes, i, b);
            count += count_injected_select_in_string(&s);
            i = next;
            continue;
        }
        if in_markup_mode && matches_tag(bytes, i, b"select", is_html) {
            count += 1;
            i += 7;
            continue;
        }
        if b == b'.'
            && let Some(next) = match_create_element_select(bytes, i)
        {
            count += 1;
            i = next;
            continue;
        }
        i += 1;
    }
    count
}

/// Scan `hunk_new_lines` or `hunk_old_lines` with line-gap state reset and unchanged context tracking.
pub(crate) fn scan_frontend_hunk_selects(
    lines: &[HunkLine],
    kind: FrontendKind,
    is_test_file: bool,
) -> SelectHunkCounts {
    let mut out = SelectHunkCounts::default();
    let mut st = MarkupState::default();
    let mut prev_line: Option<u32> = None;
    let is_html = kind == FrontendKind::Html;
    let is_component = kind == FrontendKind::Component;

    for hl in lines {
        if prev_line.is_some_and(|p| hl.line != p.saturating_add(1)) {
            st = MarkupState::default();
        }
        prev_line = Some(hl.line);
        let hits = scan_code_or_markup_line(hl.text.as_bytes(), is_html, is_component, &mut st);
        if hl.is_changed && hits > 0 {
            if is_test_file || hl.in_test_context {
                out.test_total += hits;
                out.first_test
                    .get_or_insert_with(|| (hl.line, hl.text.trim().to_string()));
            } else {
                out.prod_total += hits;
                out.first_prod
                    .get_or_insert_with(|| (hl.line, hl.text.trim().to_string()));
            }
        }
    }
    out
}
