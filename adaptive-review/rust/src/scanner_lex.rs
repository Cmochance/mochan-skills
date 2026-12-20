//! Language-aware lexical stripping, string masking, word boundary matching, and
//! context-aware frontend `<select>` hunk scanning for `scanner` (zero regex dependency).

use crate::diff::Lang;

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

pub(crate) fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

pub(crate) fn truncate_string_in_place(s: &mut String, max_chars: usize) {
    if let Some((idx, _)) = s.char_indices().nth(max_chars) {
        s.truncate(idx);
        s.push_str("...");
    }
}
