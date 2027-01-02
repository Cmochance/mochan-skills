use crate::redact::redact_text;

pub(crate) fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x4E00..=0x9FFF | 0x3400..=0x4DBF)
}

fn split_camel_parts(part: &str) -> Vec<&str> {
    let chars: Vec<(usize, char)> = part.char_indices().collect();
    if chars.len() <= 1 {
        return if part.is_empty() {
            Vec::new()
        } else {
            vec![part]
        };
    }

    let mut out = Vec::new();
    let mut start = 0usize;
    for i in 1..chars.len() {
        let prev = chars[i - 1].1;
        let cur = chars[i].1;
        let next = chars.get(i + 1).map(|&(_, c)| c);
        let split_lower_or_digit_to_upper =
            (prev.is_lowercase() || prev.is_numeric()) && cur.is_uppercase();
        let split_acronym_end =
            prev.is_uppercase() && cur.is_uppercase() && next.is_some_and(char::is_lowercase);
        if split_lower_or_digit_to_upper || split_acronym_end {
            let byte_idx = chars[i].0;
            if byte_idx > start {
                out.push(&part[start..byte_idx]);
                start = byte_idx;
            }
        }
    }
    if start < part.len() {
        out.push(&part[start..]);
    }
    out
}

fn collect_ident_subtokens(token: &str) -> Vec<&str> {
    let mut subs = Vec::new();
    for seg in token.split('_') {
        if seg.is_empty() {
            continue;
        }
        subs.extend(split_camel_parts(seg));
    }
    subs
}

fn push_space_sep(out: &mut String, prev_space: &mut bool) {
    if !*prev_space {
        out.push(' ');
        *prev_space = true;
    }
}

fn flush_ident_for_fts(ident: &mut String, out: &mut String, prev_space: &mut bool) {
    if ident.is_empty() {
        return;
    }
    if !*prev_space {
        out.push(' ');
    }
    out.push_str(ident);
    let subs = collect_ident_subtokens(ident);
    if subs.len() > 1 {
        let mut seen: Vec<&str> = Vec::with_capacity(subs.len());
        for sub in subs {
            if sub != ident.as_str() && !seen.contains(&sub) {
                out.push(' ');
                out.push_str(sub);
                seen.push(sub);
            }
        }
    }
    ident.clear();
    *prev_space = false;
}

/// Tokenizes text for FTS5 indexing: isolates CJK ideographs, preserves original identifier
/// tokens, and appends deduplicated camelCase / snake_case subwords without splitting uppercase
/// error-code prefixes from trailing digits (e.g. `E0382`, `CHX169`, `FTS5`).
pub fn segment_for_fts(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    let mut ident = String::new();
    let mut prev_space = true;

    for ch in input.chars() {
        if is_cjk(ch) {
            flush_ident_for_fts(&mut ident, &mut out, &mut prev_space);
            push_space_sep(&mut out, &mut prev_space);
            out.push(ch);
            out.push(' ');
            prev_space = true;
        } else if ch.is_alphanumeric() || ch == '_' {
            ident.push(ch);
        } else {
            flush_ident_for_fts(&mut ident, &mut out, &mut prev_space);
            push_space_sep(&mut out, &mut prev_space);
        }
    }
    flush_ident_for_fts(&mut ident, &mut out, &mut prev_space);
    out.trim().to_string()
}

pub fn segment_cjk_for_fts(input: &str) -> String {
    segment_for_fts(input)
}

fn flush_query_ident(ident: &mut String, tokens: &mut Vec<String>) {
    if ident.is_empty() {
        return;
    }
    for sub in collect_ident_subtokens(ident) {
        if !sub.is_empty() {
            tokens.push(sub.to_string());
        }
    }
    ident.clear();
}

pub(crate) fn build_fts_match_expr(raw_query: &str) -> Option<String> {
    let mut tokens = Vec::new();
    let mut ident = String::new();

    for ch in raw_query.chars() {
        if is_cjk(ch) {
            flush_query_ident(&mut ident, &mut tokens);
            tokens.push(ch.to_string());
        } else if ch.is_alphanumeric() || ch == '_' {
            ident.push(ch);
        } else {
            flush_query_ident(&mut ident, &mut tokens);
        }
    }
    flush_query_ident(&mut ident, &mut tokens);

    if tokens.is_empty() {
        return None;
    }
    let quoted: Vec<String> = tokens
        .into_iter()
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect();
    Some(quoted.join(" AND "))
}

pub(crate) fn make_snippet(text: &str, needle: &str) -> String {
    let (clean, _) = redact_text(text);
    let compact: String = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    let nlow = needle.trim().to_lowercase();
    if !nlow.is_empty() {
        let mut lower = String::with_capacity(compact.len());
        let mut byte_to_char_idx = Vec::with_capacity(compact.len());
        for (char_idx, ch) in compact.chars().enumerate() {
            for lc in ch.to_lowercase() {
                let len = lc.len_utf8();
                lower.push(lc);
                byte_to_char_idx.extend(std::iter::repeat_n(char_idx, len));
            }
        }
        if let Some(byte_pos) = lower.find(&nlow) {
            let match_char = byte_to_char_idx[byte_pos];
            let start_char = match_char.saturating_sub(40);
            return compact.chars().skip(start_char).take(220).collect();
        }
    }
    compact.chars().take(220).collect()
}
