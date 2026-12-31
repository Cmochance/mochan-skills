//! Quote-aware static shell variable expansion (`RawWord` / `ResolvedWord`), tri-state `VarEntry`,
//! pure assignment extraction (`=` / `+=`), heredoc/here-string expansion, and shared conditional
//! branch state merger (`BranchTracker<S: NavMerge>`).

use std::collections::BTreeMap;

use super::{
    COMPOUND_PREFIX_KEYWORDS, QuoteState, is_line_continuation, is_valid_env_name,
    is_word_delimiter, push_ansi_c_escape, scan_arith_sub, scan_backtick, scan_command_sub,
    skip_spaces, slice_eq,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VarEntry {
    Static(String),
    Dynamic,
}

pub(crate) type VarMap = BTreeMap<String, VarEntry>;

pub(crate) type PureAssignment = (String, AssignOp, RawWord);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AssignOp {
    Set,
    Append,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WordPart {
    Literal(String),
    SimpleVar(String),
    Dynamic(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawWord {
    pub parts: Vec<WordPart>,
    pub is_bare_brace: bool,
    pub bare_prefix: bool,
    pub bare_assignment: Option<(String, AssignOp)>,
    pub static_lhs: Option<(String, AssignOp)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawRedirTarget {
    pub word: RawWord,
    pub append: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedWord {
    pub text: String,
    pub has_unresolved: bool,
    pub first_unresolved_offset: Option<usize>,
    pub bare_prefix: bool,
    pub bare_assignment: Option<(String, AssignOp)>,
    pub static_lhs: Option<(String, AssignOp)>,
}

impl RawWord {
    /// Single-pass expansion against `vars` (never re-scanning substituted values).
    pub(crate) fn resolve(&self, vars: &VarMap) -> ResolvedWord {
        let mut text = String::new();
        let mut has_unresolved = false;
        let mut first_unresolved_offset: Option<usize> = None;
        for part in &self.parts {
            match part {
                WordPart::Literal(s) => text.push_str(s),
                WordPart::SimpleVar(name) => match vars.get(name) {
                    Some(VarEntry::Static(val)) => text.push_str(val),
                    Some(VarEntry::Dynamic) | None => {
                        if first_unresolved_offset.is_none() {
                            first_unresolved_offset = Some(text.len());
                        }
                        has_unresolved = true;
                        text.push('$');
                        text.push_str(name);
                    }
                },
                WordPart::Dynamic(raw) => {
                    if first_unresolved_offset.is_none() {
                        first_unresolved_offset = Some(text.len());
                    }
                    has_unresolved = true;
                    text.push_str(raw);
                }
            }
        }
        ResolvedWord {
            text,
            has_unresolved,
            first_unresolved_offset,
            bare_prefix: self.bare_prefix,
            bare_assignment: self.bare_assignment.clone(),
            static_lhs: self.static_lhs.clone(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.parts.is_empty()
    }

    pub(crate) fn as_single_literal(&self) -> Option<&str> {
        match self.parts.as_slice() {
            [WordPart::Literal(s)] => Some(s.as_str()),
            _ => None,
        }
    }
}

fn push_literal_char(parts: &mut Vec<WordPart>, ch: char) {
    if let Some(WordPart::Literal(buf)) = parts.last_mut() {
        buf.push(ch);
    } else {
        parts.push(WordPart::Literal(ch.to_string()));
    }
}

fn push_literal_str(parts: &mut Vec<WordPart>, s: &str) {
    if s.is_empty() {
        return;
    }
    if let Some(WordPart::Literal(buf)) = parts.last_mut() {
        buf.push_str(s);
    } else {
        parts.push(WordPart::Literal(s.to_string()));
    }
}

fn compute_static_lhs(parts: &[WordPart]) -> Option<(String, AssignOp)> {
    let WordPart::Literal(first) = parts.first()? else {
        return None;
    };
    let eq_idx = first.find('=')?;
    let lhs = &first[..eq_idx];
    if let Some(base) = lhs.strip_suffix('+') {
        is_valid_env_name(base).then(|| (base.to_string(), AssignOp::Append))
    } else {
        is_valid_env_name(lhs).then(|| (lhs.to_string(), AssignOp::Set))
    }
}

/// Scan `${ ... }` starting immediately after `${`.
fn scan_braced_param(chars: &[char], start: usize) -> (usize, bool) {
    let n = chars.len();
    let mut i = start;
    let mut depth = 0usize;
    let mut q = QuoteState::default();

    while i < n {
        if !q.is_quoted()
            && let Some(next_i) = is_line_continuation(chars, i)
        {
            i = next_i;
            continue;
        }
        if let Some(next_i) = q.step(chars, i, None) {
            i = next_i;
            continue;
        }
        if slice_eq(chars, i, &['$', '(', '('])
            && let Some(end_j) = scan_arith_sub(chars, i + 3, None)
        {
            i = end_j;
            continue;
        }
        if slice_eq(chars, i, &['$', '(']) {
            let (_, end_j) = scan_command_sub(chars, i + 2);
            i = end_j;
            continue;
        }
        if chars[i] == '`' {
            let (_, end_j) = scan_backtick(chars, i + 1, q.in_double);
            i = end_j;
            continue;
        }
        if !q.is_quoted() {
            if chars[i] == '{' {
                depth += 1;
            } else if chars[i] == '}' {
                if depth == 0 {
                    return (i + 1, true);
                }
                depth -= 1;
            }
        }
        i += 1;
    }
    (n, false)
}

/// Scan a `$...` expansion in unquoted or double-quoted context starting at `$`.
fn scan_dollar_part(chars: &[char], i: usize) -> (WordPart, usize) {
    let n = chars.len();
    if slice_eq(chars, i, &['$', '(', '('])
        && let Some(end_j) = scan_arith_sub(chars, i + 3, None)
    {
        return (WordPart::Dynamic(chars[i..end_j].iter().collect()), end_j);
    }
    if slice_eq(chars, i, &['$', '(']) {
        let (_, end_j) = scan_command_sub(chars, i + 2);
        return (WordPart::Dynamic(chars[i..end_j].iter().collect()), end_j);
    }
    if chars.get(i + 1) == Some(&'{') {
        let (end_j, closed) = scan_braced_param(chars, i + 2);
        if closed && end_j >= i + 3 {
            let inner: String = chars[i + 2..end_j - 1].iter().collect();
            if is_valid_env_name(&inner) {
                return (WordPart::SimpleVar(inner), end_j);
            }
        }
        return (WordPart::Dynamic(chars[i..end_j].iter().collect()), end_j);
    }
    if let Some(&next) = chars.get(i + 1) {
        if next.is_ascii_alphabetic() || next == '_' {
            let mut j = i + 2;
            while j < n && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                j += 1;
            }
            let name: String = chars[i + 1..j].iter().collect();
            return (WordPart::SimpleVar(name), j);
        }
        if matches!(next, '0'..='9' | '@' | '*' | '#' | '?' | '-' | '$' | '!') {
            return (WordPart::Dynamic(chars[i..i + 2].iter().collect()), i + 2);
        }
    }
    (WordPart::Literal("$".to_string()), i + 1)
}

/// Read one shell word while preserving quote-aware expandable `WordPart` segments and bare
/// syntax markers (`bare_prefix`, `bare_assignment`, `static_lhs`, `is_bare_brace`).
pub(super) fn read_raw_word(chars: &[char], start: usize) -> (Option<RawWord>, usize) {
    let n = chars.len();
    let mut i = start;
    let mut parts: Vec<WordPart> = Vec::new();
    let mut consumed_any = false;
    let mut had_any_quote_or_escape = false;
    let mut at_word_start = true;
    let mut saw_eq = false;
    let mut prefix_tainted = false;
    let mut prefix_before_eq = String::new();
    let mut bare_assignment: Option<(String, AssignOp)> = None;
    let mut just_after_bare_eq = false;

    let (mut in_single, mut in_double, mut in_ansi_c) = (false, false, false);

    while i < n {
        let ch = chars[i];
        if in_ansi_c {
            if ch == '\\' {
                let mut decoded = String::new();
                i = push_ansi_c_escape(chars, i, &mut decoded);
                push_literal_str(&mut parts, &decoded);
                continue;
            }
            if ch == '\'' {
                in_ansi_c = false;
            } else {
                push_literal_char(&mut parts, ch);
            }
            i += 1;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                push_literal_char(&mut parts, ch);
            }
            i += 1;
            continue;
        }
        if in_double {
            if ch == '\\' && i + 1 < n {
                let next = chars[i + 1];
                if matches!(next, '$' | '`' | '"' | '\\' | '\n') {
                    if next != '\n' {
                        push_literal_char(&mut parts, next);
                    }
                } else {
                    push_literal_char(&mut parts, '\\');
                    push_literal_char(&mut parts, next);
                }
                i += 2;
                continue;
            }
            if ch == '"' {
                in_double = false;
                i += 1;
                continue;
            }
            if ch == '$' {
                let (part, next_i) = scan_dollar_part(chars, i);
                match part {
                    WordPart::Literal(s) => push_literal_str(&mut parts, &s),
                    other => parts.push(other),
                }
                i = next_i;
                continue;
            }
            if ch == '`' {
                let (_, end_j) = scan_backtick(chars, i + 1, true);
                parts.push(WordPart::Dynamic(chars[i..end_j].iter().collect()));
                i = end_j;
                continue;
            }
            push_literal_char(&mut parts, ch);
            i += 1;
            continue;
        }

        // Unquoted state below.
        if let Some(next_i) = is_line_continuation(chars, i) {
            i = next_i;
            continue;
        }
        if is_word_delimiter(ch) {
            break;
        }
        if ch == '\\' {
            had_any_quote_or_escape = true;
            if !saw_eq {
                prefix_tainted = true;
            }
            at_word_start = false;
            just_after_bare_eq = false;
            if i + 1 < n {
                consumed_any = true;
                push_literal_char(&mut parts, chars[i + 1]);
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        consumed_any = true;
        if ch == '$' && i + 1 < n && chars[i + 1] == '\'' {
            had_any_quote_or_escape = true;
            if !saw_eq {
                prefix_tainted = true;
            }
            at_word_start = false;
            just_after_bare_eq = false;
            in_ansi_c = true;
            i += 2;
            continue;
        }
        if ch == '$' && i + 1 < n && chars[i + 1] == '"' {
            had_any_quote_or_escape = true;
            if !saw_eq {
                prefix_tainted = true;
            }
            at_word_start = false;
            just_after_bare_eq = false;
            in_double = true;
            i += 2;
            continue;
        }
        if ch == '\'' || ch == '"' {
            had_any_quote_or_escape = true;
            if !saw_eq {
                prefix_tainted = true;
            }
            at_word_start = false;
            just_after_bare_eq = false;
            in_single = ch == '\'';
            in_double = ch == '"';
            i += 1;
            continue;
        }
        if ch == '$' {
            if !saw_eq {
                prefix_tainted = true;
            }
            at_word_start = false;
            just_after_bare_eq = false;
            let (part, next_i) = scan_dollar_part(chars, i);
            match part {
                WordPart::Literal(s) => push_literal_str(&mut parts, &s),
                other => parts.push(other),
            }
            i = next_i;
            continue;
        }
        if ch == '`' {
            if !saw_eq {
                prefix_tainted = true;
            }
            at_word_start = false;
            just_after_bare_eq = false;
            let (_, end_j) = scan_backtick(chars, i + 1, false);
            parts.push(WordPart::Dynamic(chars[i..end_j].iter().collect()));
            i = end_j;
            continue;
        }
        if ch == '~' && (at_word_start || just_after_bare_eq) {
            if !saw_eq {
                prefix_tainted = true;
            }
            at_word_start = false;
            just_after_bare_eq = false;
            parts.push(WordPart::Dynamic("~".to_string()));
            i += 1;
            continue;
        }

        if ch == '=' && !saw_eq {
            saw_eq = true;
            if !prefix_tainted {
                if let Some(base) = prefix_before_eq.strip_suffix('+')
                    && is_valid_env_name(base)
                {
                    bare_assignment = Some((base.to_string(), AssignOp::Append));
                    just_after_bare_eq = true;
                } else if is_valid_env_name(&prefix_before_eq) {
                    bare_assignment = Some((prefix_before_eq.clone(), AssignOp::Set));
                    just_after_bare_eq = true;
                } else {
                    just_after_bare_eq = false;
                }
            } else {
                just_after_bare_eq = false;
            }
            at_word_start = false;
            push_literal_char(&mut parts, ch);
            i += 1;
            continue;
        }

        if !saw_eq && !prefix_tainted {
            prefix_before_eq.push(ch);
        }
        at_word_start = false;
        just_after_bare_eq = false;
        push_literal_char(&mut parts, ch);
        i += 1;
    }

    if !consumed_any {
        return (None, i);
    }

    let single_lit = match parts.as_slice() {
        [WordPart::Literal(s)] => Some(s.as_str()),
        _ => None,
    };
    let is_bare_brace = !had_any_quote_or_escape && matches!(single_lit, Some("{" | "}"));
    let bare_prefix = !had_any_quote_or_escape
        && single_lit.is_some_and(|s| COMPOUND_PREFIX_KEYWORDS.contains(&s));
    let static_lhs = compute_static_lhs(&parts);

    (
        Some(RawWord {
            parts,
            is_bare_brace,
            bare_prefix,
            bare_assignment,
            static_lhs,
        }),
        i,
    )
}

/// Tokenize a redirection-stripped segment into quote-aware `RawWord`s, skipping bare `{` / `}`.
pub(crate) fn tokenize_raw_words(seg: &str) -> Vec<RawWord> {
    let chars: Vec<char> = seg.chars().collect();
    let n = chars.len();
    let mut out = Vec::new();
    let mut i = 0usize;

    while i < n {
        while i < n {
            if let Some(next_i) = is_line_continuation(&chars, i) {
                i = next_i;
            } else if chars[i].is_whitespace() || matches!(chars[i], '(' | ')') {
                i += 1;
            } else {
                break;
            }
        }
        if i >= n {
            break;
        }
        let (word, next_i) = read_raw_word(&chars, i);
        if let Some(w) = word
            && !w.is_bare_brace
        {
            out.push(w);
        }
        i = if next_i == i { i + 1 } else { next_i };
    }
    out
}

/// Extract pure shell variable assignments (`[bare compound prefixes...] NAME[+]=VAL ...`) prior to
/// wrapper unwrapping.
pub(crate) fn extract_pure_assignments(words: &[RawWord]) -> Option<(bool, Vec<PureAssignment>)> {
    let mut i = 0usize;
    let mut negated = false;
    while i < words.len() && words[i].bare_prefix {
        if words[i].as_single_literal() == Some("!") {
            negated = !negated;
        }
        i += 1;
    }
    if i >= words.len() {
        return None;
    }
    let mut pairs = Vec::with_capacity(words.len() - i);
    for w in &words[i..] {
        let (name, op) = w.bare_assignment.as_ref()?;
        pairs.push((name.clone(), *op, w.clone()));
    }
    Some((negated, pairs))
}

/// Resolve a slice of `RawWord`s once against `vars`.
pub(crate) fn resolve_words(words: &[RawWord], vars: &VarMap) -> Vec<ResolvedWord> {
    words.iter().map(|w| w.resolve(vars)).collect()
}

/// Expand an unquoted heredoc body once against `vars`, returning `(expanded, has_unresolved)`.
pub(crate) fn resolve_unquoted_heredoc(body: &str, vars: &VarMap) -> (String, bool) {
    let chars: Vec<char> = body.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(body.len());
    let mut has_unresolved = false;
    let mut i = 0usize;

    while i < n {
        let ch = chars[i];
        if ch == '\\' && i + 1 < n {
            let next = chars[i + 1];
            if matches!(next, '$' | '`' | '\\') {
                out.push(next);
                i += 2;
                continue;
            }
            if next == '\n' {
                i += 2;
                continue;
            }
            if next == '\r' && chars.get(i + 2) == Some(&'\n') {
                i += 3;
                continue;
            }
        }
        if ch == '$' {
            let (part, next_i) = scan_dollar_part(&chars, i);
            match part {
                WordPart::Literal(s) => out.push_str(&s),
                WordPart::SimpleVar(name) => match vars.get(&name) {
                    Some(VarEntry::Static(val)) => out.push_str(val),
                    Some(VarEntry::Dynamic) | None => {
                        has_unresolved = true;
                        out.push('$');
                        out.push_str(&name);
                    }
                },
                WordPart::Dynamic(raw) => {
                    has_unresolved = true;
                    out.push_str(&raw);
                }
            }
            i = next_i;
            continue;
        }
        if ch == '`' {
            let (_, end_j) = scan_backtick(&chars, i + 1, false);
            has_unresolved = true;
            out.extend(&chars[i..end_j]);
            i = end_j;
            continue;
        }
        out.push(ch);
        i += 1;
    }
    (out, has_unresolved)
}

/// Extract and resolve all unquoted here-strings (`<<< word`) in a segment against `vars`.
pub(crate) fn extract_here_strings_resolved(raw: &str, vars: &VarMap) -> (Vec<String>, bool) {
    let chars: Vec<char> = raw.chars().collect();
    let n = chars.len();
    let mut out = Vec::new();
    let mut has_unresolved = false;
    let mut q = QuoteState::default();
    let mut at_word_start = true;
    let mut i = 0usize;

    while i < n {
        if !q.is_quoted()
            && let Some(next_i) = is_line_continuation(&chars, i)
        {
            i = next_i;
            continue;
        }
        if let Some(next_i) = q.step(&chars, i, None) {
            at_word_start = false;
            i = next_i;
            continue;
        }
        let ch = chars[i];
        if slice_eq(&chars, i, &['$', '(', '('])
            && let Some(end_j) = scan_arith_sub(&chars, i + 3, None)
        {
            at_word_start = false;
            i = end_j;
            continue;
        }
        if slice_eq(&chars, i, &['$', '(']) {
            let (_, end_j) = scan_command_sub(&chars, i + 2);
            at_word_start = false;
            i = end_j;
            continue;
        }
        if ch == '`' {
            let (_, end_j) = scan_backtick(&chars, i + 1, q.in_double);
            at_word_start = false;
            i = end_j;
            continue;
        }
        if ch == '#' && at_word_start {
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            at_word_start = true;
            continue;
        }
        if slice_eq(&chars, i, &['<', '<', '<']) {
            let j = skip_spaces(&chars, i + 3);
            let (word, end_j) = read_raw_word(&chars, j);
            if let Some(w) = word {
                let res = w.resolve(vars);
                has_unresolved |= res.has_unresolved;
                out.push(res.text);
            } else {
                has_unresolved = true;
            }
            at_word_start = true;
            i = end_j;
            continue;
        }
        at_word_start = ch.is_whitespace();
        i += 1;
    }

    (out, has_unresolved)
}

/// Union keys of two `VarMap`s: keep `Static(v)` iff both maps agree on the exact same static
/// value; otherwise mark `VarEntry::Dynamic` so missing/divergent branches never appear unset.
pub(crate) fn merge_var_maps(dst: &mut VarMap, other: &VarMap) {
    for (k, v) in dst.iter_mut() {
        match (&*v, other.get(k)) {
            (VarEntry::Static(a), Some(VarEntry::Static(b))) if a == b => {}
            _ => *v = VarEntry::Dynamic,
        }
    }
    for k in other.keys() {
        if !dst.contains_key(k) {
            dst.insert(k.clone(), VarEntry::Dynamic);
        }
    }
}
