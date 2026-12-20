//! Context-aware frontend `<select>` hunk scanning for `scanner` (zero regex dependency).

use crate::diff::HunkLine;
use crate::scanner_lex::is_ident_byte;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingTagKind {
    Style,
    Script,
}

#[derive(Debug, Clone, Copy)]
struct PendingOpenTag {
    kind: PendingTagKind,
    quote: Option<u8>,
    last_non_ws: Option<u8>,
}

#[derive(Default)]
struct MarkupState {
    in_html_comment: bool,
    in_style: bool,
    in_script: bool,
    in_block_comment: bool,
    pending_open_tag: Option<PendingOpenTag>,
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
        if allow_markup && let Some(mut pend) = st.pending_open_tag.take() {
            let mut closed = false;
            while i < n {
                let b = bytes[i];
                if let Some(q) = pend.quote {
                    if b == q {
                        pend.quote = None;
                    }
                    i += 1;
                    continue;
                }
                if matches!(b, b'"' | b'\'') {
                    pend.quote = Some(b);
                    pend.last_non_ws = Some(b);
                    i += 1;
                    continue;
                }
                if b == b'>' {
                    if pend.last_non_ws != Some(b'/') {
                        match pend.kind {
                            PendingTagKind::Style => st.in_style = true,
                            PendingTagKind::Script => st.in_script = true,
                        }
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                if !b.is_ascii_whitespace() {
                    pend.last_non_ws = Some(b);
                }
                i += 1;
            }
            if closed {
                continue;
            }
            st.pending_open_tag = Some(pend);
            break;
        }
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
        let open_ci = !is_component;
        if in_markup_mode
            && matches_tag(bytes, i, b"style", open_ci)
            && !(is_component && is_generic_type_open(bytes, i))
        {
            st.pending_open_tag = Some(PendingOpenTag {
                kind: PendingTagKind::Style,
                quote: None,
                last_non_ws: None,
            });
            i += 6;
            continue;
        }
        if in_markup_mode
            && matches_tag(bytes, i, b"script", open_ci)
            && !(is_component && is_generic_type_open(bytes, i))
        {
            st.pending_open_tag = Some(PendingOpenTag {
                kind: PendingTagKind::Script,
                quote: None,
                last_non_ws: None,
            });
            i += 7;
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
