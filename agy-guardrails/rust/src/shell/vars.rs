//! Quote-aware static shell variable expansion (`RawWord` / `ResolvedWord`), pure assignment
//! extraction, and shared conditional branch state merger (`BranchTracker<S: NavMerge>`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::{
    COMPOUND_PREFIX_KEYWORDS, Connector, QuoteState, is_line_continuation, is_valid_env_name,
    is_word_delimiter, push_ansi_c_escape, scan_arith_sub, scan_backtick, scan_command_sub,
    slice_eq,
};

pub(crate) const MAX_CANDIDATE_STATES: usize = 4;

pub(crate) type VarMap = BTreeMap<String, String>;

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
    pub bare_assignment_name: Option<String>,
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
    pub bare_prefix: bool,
    pub bare_assignment_name: Option<String>,
}

impl RawWord {
    /// Single-pass expansion against `vars` (never re-scanning substituted values).
    pub(crate) fn resolve(&self, vars: &VarMap) -> ResolvedWord {
        let mut text = String::new();
        let mut has_unresolved = false;
        for part in &self.parts {
            match part {
                WordPart::Literal(s) => text.push_str(s),
                WordPart::SimpleVar(name) => {
                    if let Some(val) = vars.get(name) {
                        text.push_str(val);
                    } else {
                        has_unresolved = true;
                        text.push('$');
                        text.push_str(name);
                    }
                }
                WordPart::Dynamic(raw) => {
                    has_unresolved = true;
                    text.push_str(raw);
                }
            }
        }
        ResolvedWord {
            text,
            has_unresolved,
            bare_prefix: self.bare_prefix,
            bare_assignment_name: self.bare_assignment_name.clone(),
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

/// Scan `${ ... }` starting immediately after `${`.
/// Returns `(end_idx_after_rbrace, closed)`.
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
/// Returns `(WordPart, next_idx)`.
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
/// syntax markers (`bare_prefix`, `bare_assignment_name`, `is_bare_brace`).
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
    let mut bare_assignment_name: Option<String> = None;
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
            if !prefix_tainted && is_valid_env_name(&prefix_before_eq) {
                bare_assignment_name = Some(prefix_before_eq.clone());
                just_after_bare_eq = true;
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

    (
        Some(RawWord {
            parts,
            is_bare_brace,
            bare_prefix,
            bare_assignment_name,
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

/// Extract pure shell variable assignments (`[bare compound prefixes...] NAME=VAL ...`) prior to
/// wrapper unwrapping. Returns `Some((negated, pairs))` iff at least one bare assignment exists
/// and every remaining token is a bare `NAME=...` assignment.
pub(crate) fn extract_pure_assignments(
    words: &[RawWord],
) -> Option<(bool, Vec<(String, RawWord)>)> {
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
        let name = w.bare_assignment_name.as_ref()?;
        pairs.push((name.clone(), w.clone()));
    }
    Some((negated, pairs))
}

/// Resolve a slice of `RawWord`s once against `vars`.
pub(crate) fn resolve_words(words: &[RawWord], vars: &VarMap) -> Vec<ResolvedWord> {
    words.iter().map(|w| w.resolve(vars)).collect()
}

/// Intersect two `VarMap`s keeping only keys bound to identical static values on all incoming paths.
pub(crate) fn merge_var_maps(dst: &mut VarMap, other: &VarMap) {
    dst.retain(|k, v| other.get(k) == Some(v));
}

pub(crate) trait NavMerge: Clone + Eq {
    type NavKey: Eq;
    fn nav_key(&self) -> Self::NavKey;
    fn shell_vars(&self) -> &VarMap;
    fn merge_same_nav(&mut self, other: &Self);
    fn fold_into_overflow(&mut self, dropped: &Self);
    fn overflow_fallback(cwd: &Path) -> Self;
    fn inherit_subshell_side_effects(&mut self, _sub_exits: &[Self]) {}
}

pub(crate) fn merge_states<S: NavMerge>(states: Vec<S>, cwd: &Path) -> Vec<S> {
    let mut merged: Vec<S> = Vec::new();
    for st in states {
        let key = st.nav_key();
        if let Some(existing) = merged.iter_mut().find(|m| m.nav_key() == key) {
            existing.merge_same_nav(&st);
        } else {
            merged.push(st);
        }
    }
    if merged.len() > MAX_CANDIDATE_STATES {
        let mut sentinel = S::overflow_fallback(cwd);
        for dropped in merged.drain(MAX_CANDIDATE_STATES - 1..) {
            sentinel.fold_into_overflow(&dropped);
        }
        let s_key = sentinel.nav_key();
        if let Some(existing) = merged.iter_mut().find(|m| m.nav_key() == s_key) {
            existing.merge_same_nav(&sentinel);
        } else {
            merged.push(sentinel);
        }
    }
    merged
}

/// Shared `Start` / `&&` / `||` / `;` / `|` / subshell branch state tracker.
pub(crate) struct BranchTracker<S: NavMerge> {
    cwd: PathBuf,
    started: bool,
    pub active: Vec<S>,
    pub bypass_ok: Vec<S>,
    pub bypass_fail: Vec<S>,
    pub last_succ: Vec<S>,
    pub last_fail: Vec<S>,
    stack: Vec<(Vec<S>, Vec<S>, Vec<S>)>,
}

impl<S: NavMerge> BranchTracker<S> {
    pub(crate) fn new(initial: &[S], cwd: &Path) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
            started: false,
            active: initial.to_vec(),
            bypass_ok: Vec::new(),
            bypass_fail: Vec::new(),
            last_succ: Vec::new(),
            last_fail: Vec::new(),
            stack: Vec::new(),
        }
    }

    pub(crate) fn on_connector(&mut self, conn: Connector) {
        if !self.started {
            self.started = true;
            return;
        }
        match conn {
            Connector::Start => {}
            Connector::Pipe => {
                if !self.last_succ.is_empty() {
                    self.active = self.last_succ.clone();
                }
            }
            Connector::And => {
                let mut next_active = std::mem::take(&mut self.last_succ);
                next_active.append(&mut self.bypass_ok);
                self.active = merge_states(next_active, &self.cwd);

                let mut next_fail = std::mem::take(&mut self.last_fail);
                next_fail.append(&mut self.bypass_fail);
                self.bypass_fail = merge_states(next_fail, &self.cwd);
            }
            Connector::Or => {
                let mut next_active = std::mem::take(&mut self.last_fail);
                next_active.append(&mut self.bypass_fail);
                self.active = merge_states(next_active, &self.cwd);

                let mut next_ok = std::mem::take(&mut self.last_succ);
                next_ok.append(&mut self.bypass_ok);
                self.bypass_ok = merge_states(next_ok, &self.cwd);
            }
            Connector::Seq => {
                let mut all = std::mem::take(&mut self.last_succ);
                all.append(&mut self.last_fail);
                all.append(&mut self.bypass_ok);
                all.append(&mut self.bypass_fail);
                self.active = merge_states(all, &self.cwd);
            }
        }
    }

    pub(crate) fn open_subshells(&mut self, count: usize) {
        for _ in 0..count {
            self.stack.push((
                self.active.clone(),
                std::mem::take(&mut self.bypass_ok),
                std::mem::take(&mut self.bypass_fail),
            ));
        }
    }

    pub(crate) fn finish_segment(&mut self, succ: Vec<S>, fail: Vec<S>, negated: bool) {
        let (s, f) = if negated { (fail, succ) } else { (succ, fail) };
        self.last_succ = merge_states(s, &self.cwd);
        self.last_fail = merge_states(f, &self.cwd);
    }

    pub(crate) fn close_subshells(&mut self, count: usize) {
        for _ in 0..count {
            if let Some((saved_active, saved_ok, saved_fail)) = self.stack.pop() {
                let mut sub_succ = std::mem::take(&mut self.last_succ);
                sub_succ.append(&mut self.bypass_ok);
                let sub_succ = merge_states(sub_succ, &self.cwd);

                let mut sub_fail = std::mem::take(&mut self.last_fail);
                sub_fail.append(&mut self.bypass_fail);
                let sub_fail = merge_states(sub_fail, &self.cwd);

                self.last_succ = if sub_succ.is_empty() {
                    Vec::new()
                } else {
                    let mut out = saved_active.clone();
                    for st in &mut out {
                        st.inherit_subshell_side_effects(&sub_succ);
                    }
                    out
                };
                self.last_fail = if sub_fail.is_empty() {
                    Vec::new()
                } else {
                    let mut out = saved_active;
                    for st in &mut out {
                        st.inherit_subshell_side_effects(&sub_fail);
                    }
                    out
                };
                self.bypass_ok = saved_ok;
                self.bypass_fail = saved_fail;
            }
        }
    }
}
