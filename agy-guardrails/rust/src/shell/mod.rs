//! Quote-aware POSIX/bash/zsh shell lexer shared by `config_protection` and `commit_secrets`.
//!
//! Submodules:
//! - `segments`: top-level command splitting, heredoc consumption, subshell/case scoping
//! - `wrappers`: transparent command prefix unwrapping (`env`, `sudo`, `exec`, `nohup`, `time`) & `cd`

mod branch;
mod builtins;
mod redir;
mod segments;
#[cfg(test)]
mod tests;
mod vars;
mod wrappers;

use std::path::{Path, PathBuf};

pub(crate) use branch::{BranchTracker, NavMerge};
pub(crate) use builtins::{ShellStateEffect, classify_shell_builtin};
#[allow(unused_imports)]
pub(crate) use redir::{
    extract_redirections_and_clean, extract_redirections_and_clean_raw,
    extract_redirections_and_clean_raw_with_flag,
};
pub(crate) use segments::{Connector, ShellSegment, split_segments};
#[allow(unused_imports)]
pub(crate) use vars::{
    AssignOp, RawRedirTarget, RawWord, ResolvedWord, VarEntry, VarMap, WordPart,
    extract_here_strings_resolved, extract_pure_assignments, merge_var_maps,
    resolve_unquoted_heredoc, resolve_words, tokenize_raw_words,
};
#[allow(unused_imports)]
pub(crate) use wrappers::{
    CdTarget, ResolvedUnwrappedCommand, UnwrappedCommand, parse_cd_target,
    parse_cd_target_resolved, resolved_slice, unwrap_command_prefix,
    unwrap_command_prefix_resolved,
};

pub(crate) const MAX_SUBST_DEPTH: usize = 4;

pub(crate) const COMPOUND_PREFIX_KEYWORDS: &[&str] = &[
    "if",
    "then",
    "elif",
    "else",
    "do",
    "while",
    "until",
    "!",
    "noglob",
    "nocorrect",
];

pub(crate) fn basename(tok: &str) -> &str {
    tok.rsplit('/').next().unwrap_or(tok)
}

pub(crate) fn resolve_rel(base: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    }
}

pub(crate) fn is_valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub(crate) fn split_env_assignment(tok: &str) -> Option<(&str, &str)> {
    let (name, val) = tok.split_once('=')?;
    is_valid_env_name(name).then_some((name, val))
}

pub(super) fn slice_eq(chars: &[char], i: usize, pat: &[char]) -> bool {
    chars.get(i..i + pat.len()) == Some(pat)
}

/// Shared quote/escape tracker so every scanner handles `'...'`, `"..."`, `$"..."`, `$'...'`,
/// and backslash escapes identically without state-machine drift.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct QuoteState {
    pub in_single: bool,
    pub in_double: bool,
    pub in_ansi_c: bool,
}

impl QuoteState {
    pub(super) fn is_quoted(self) -> bool {
        self.in_single || self.in_double || self.in_ansi_c
    }

    /// Consume quote/escape characters starting at `i` (preserving raw text into `buf` when `Some`).
    /// Returns `Some(next_i)` if consumed, or `None` when `chars[i]` is unquoted (or an inner
    /// command/arithmetic substitution `$(` / `` ` `` inside double quotes).
    pub(super) fn step(
        &mut self,
        chars: &[char],
        i: usize,
        mut buf: Option<&mut Vec<char>>,
    ) -> Option<usize> {
        let n = chars.len();
        let ch = chars[i];
        if self.in_ansi_c {
            if ch == '\\' && i + 1 < n {
                if let Some(b) = buf.as_deref_mut() {
                    b.extend([ch, chars[i + 1]]);
                }
                return Some(i + 2);
            }
            if ch == '\'' {
                self.in_ansi_c = false;
            }
            if let Some(b) = buf {
                b.push(ch);
            }
            return Some(i + 1);
        }
        if self.in_single {
            if ch == '\'' {
                self.in_single = false;
            }
            if let Some(b) = buf {
                b.push(ch);
            }
            return Some(i + 1);
        }
        if self.in_double {
            if ch == '\\' && i + 1 < n {
                if let Some(b) = buf.as_deref_mut() {
                    b.extend([ch, chars[i + 1]]);
                }
                return Some(i + 2);
            }
            if slice_eq(chars, i, &['$', '(']) || ch == '`' {
                return None;
            }
            if ch == '"' {
                self.in_double = false;
            }
            if let Some(b) = buf {
                b.push(ch);
            }
            return Some(i + 1);
        }
        if ch == '\\' && i + 1 < n {
            if let Some(b) = buf.as_deref_mut() {
                b.extend([ch, chars[i + 1]]);
            }
            return Some(i + 2);
        }
        if ch == '$' && i + 1 < n && chars[i + 1] == '\'' {
            self.in_ansi_c = true;
            if let Some(b) = buf {
                b.extend(['$', '\'']);
            }
            return Some(i + 2);
        }
        if ch == '$' && i + 1 < n && chars[i + 1] == '"' {
            self.in_double = true;
            if let Some(b) = buf {
                b.extend(['$', '"']);
            }
            return Some(i + 2);
        }
        if ch == '\'' {
            self.in_single = true;
            if let Some(b) = buf {
                b.push(ch);
            }
            return Some(i + 1);
        }
        if ch == '"' {
            self.in_double = true;
            if let Some(b) = buf {
                b.push(ch);
            }
            return Some(i + 1);
        }
        None
    }
}

pub(super) fn is_line_continuation(chars: &[char], i: usize) -> Option<usize> {
    if chars.get(i) != Some(&'\\') {
        return None;
    }
    if chars.get(i + 1) == Some(&'\n') {
        return Some(i + 2);
    }
    if chars.get(i + 1) == Some(&'\r') && chars.get(i + 2) == Some(&'\n') {
        return Some(i + 3);
    }
    None
}

pub(super) fn push_ansi_c_escape(chars: &[char], slash_idx: usize, out: &mut String) -> usize {
    let n = chars.len();
    if slash_idx + 1 >= n {
        out.push('\\');
        return n;
    }
    let next = chars[slash_idx + 1];
    let simple = match next {
        'a' => Some('\x07'),
        'b' => Some('\x08'),
        'e' | 'E' => Some('\x1b'),
        'f' => Some('\x0c'),
        'n' => Some('\n'),
        'r' => Some('\r'),
        't' => Some('\t'),
        'v' => Some('\x0b'),
        '\\' => Some('\\'),
        '\'' => Some('\''),
        '"' => Some('"'),
        '?' => Some('?'),
        _ => None,
    };
    if let Some(decoded) = simple {
        out.push(decoded);
        return slash_idx + 2;
    }
    if matches!(next, '0'..='7') {
        let (mut j, mut val, mut digits) = (slash_idx + 1, 0u32, 0usize);
        while j < n && digits < 3 {
            let Some(d) = chars[j].to_digit(8) else {
                break;
            };
            val = (val << 3) | d;
            digits += 1;
            j += 1;
        }
        if let Some(c) = char::from_u32(val & 0xff) {
            out.push(c);
        }
        return j;
    }
    let hex_max = match next {
        'x' => Some(2usize),
        'u' => Some(4usize),
        'U' => Some(8usize),
        _ => None,
    };
    if let Some(limit) = hex_max {
        let (mut j, mut val, mut digits) = (slash_idx + 2, 0u32, 0usize);
        while j < n && digits < limit {
            let Some(d) = chars[j].to_digit(16) else {
                break;
            };
            val = (val << 4) | d;
            digits += 1;
            j += 1;
        }
        if digits > 0 {
            if let Some(c) = char::from_u32(val) {
                out.push(c);
            }
            return j;
        }
    }
    out.push('\\');
    out.push(next);
    slash_idx + 2
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CasePhase {
    ExpectIn,
    Pattern,
    Body,
}

fn finish_case_word(word_buf: &mut String, at_cmd_pos: bool, case_stack: &mut Vec<CasePhase>) {
    if word_buf.is_empty() {
        return;
    }
    match word_buf.as_str() {
        "case" if at_cmd_pos => case_stack.push(CasePhase::ExpectIn),
        "in" if case_stack.last() == Some(&CasePhase::ExpectIn) => {
            if let Some(top) = case_stack.last_mut() {
                *top = CasePhase::Pattern;
            }
        }
        "esac" if !case_stack.is_empty() => {
            case_stack.pop();
        }
        _ => {}
    }
    word_buf.clear();
}

/// Scan `$(...)` starting immediately after `$(`. Uses an isolated `QuoteState` and handles
/// comments (`#`), heredoc bodies (`<<`/`<<-`), and `case ... in pat)` arms so unmatched quotes
/// or pattern `)` inside `$(...)` never terminate scanning early or desync outer double quotes.
pub(super) fn scan_command_sub(chars: &[char], start: usize) -> (String, usize) {
    let n = chars.len();
    let mut i = start;
    let mut depth = 0usize;
    let mut q = QuoteState::default();
    let mut at_word_start = true;
    let mut at_cmd_pos = true;
    let mut word_buf = String::new();
    let mut case_stack: Vec<CasePhase> = Vec::new();
    let mut pending_heredocs = Vec::new();

    while i < n {
        if !q.is_quoted()
            && let Some(next_i) = is_line_continuation(chars, i)
        {
            i = next_i;
            continue;
        }
        if let Some(next_i) = q.step(chars, i, None) {
            word_buf.clear();
            at_word_start = false;
            at_cmd_pos = false;
            i = next_i;
            continue;
        }
        let ch = chars[i];
        if slice_eq(chars, i, &['$', '(', '('])
            && let Some(end_j) = scan_arith_sub(chars, i + 3, None)
        {
            word_buf.clear();
            at_word_start = false;
            at_cmd_pos = false;
            i = end_j;
            continue;
        }
        if slice_eq(chars, i, &['$', '(']) {
            let (_, end_j) = scan_command_sub(chars, i + 2);
            word_buf.clear();
            at_word_start = false;
            at_cmd_pos = false;
            i = end_j;
            continue;
        }
        if ch == '`' {
            let (_, end_j) = scan_backtick(chars, i + 1, q.in_double);
            word_buf.clear();
            at_word_start = false;
            at_cmd_pos = false;
            i = end_j;
            continue;
        }

        // Unquoted state only below.
        if ch == '#' && at_word_start {
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if slice_eq(chars, i, &['<', '<']) && !slice_eq(chars, i, &['<', '<', '<']) {
            finish_case_word(&mut word_buf, at_cmd_pos, &mut case_stack);
            let (spec, end_j) = segments::parse_heredoc_spec(chars, i + 2);
            if let Some(s) = spec {
                pending_heredocs.push(s);
            }
            at_word_start = false;
            at_cmd_pos = false;
            i = end_j;
            continue;
        }
        if ch == '\n' {
            finish_case_word(&mut word_buf, at_cmd_pos, &mut case_stack);
            if !pending_heredocs.is_empty() {
                i = segments::consume_heredocs(chars, i + 1, &mut pending_heredocs, None);
            } else {
                i += 1;
            }
            at_word_start = true;
            at_cmd_pos = true;
            continue;
        }
        if ch == ';' {
            finish_case_word(&mut word_buf, at_cmd_pos, &mut case_stack);
            if slice_eq(chars, i, &[';', ';']) || slice_eq(chars, i, &[';', '&']) {
                if case_stack.last() == Some(&CasePhase::Body)
                    && let Some(top) = case_stack.last_mut()
                {
                    *top = CasePhase::Pattern;
                }
                i += if slice_eq(chars, i, &[';', ';', '&']) {
                    3
                } else {
                    2
                };
            } else {
                i += 1;
            }
            at_word_start = true;
            at_cmd_pos = true;
            continue;
        }
        if ch == '(' {
            finish_case_word(&mut word_buf, at_cmd_pos, &mut case_stack);
            if case_stack.last() != Some(&CasePhase::Pattern) {
                depth += 1;
            }
            at_word_start = true;
            at_cmd_pos = true;
            i += 1;
            continue;
        }
        if ch == ')' {
            finish_case_word(&mut word_buf, at_cmd_pos, &mut case_stack);
            if depth == 0 && case_stack.last() == Some(&CasePhase::Pattern) {
                if let Some(top) = case_stack.last_mut() {
                    *top = CasePhase::Body;
                }
                at_word_start = true;
                at_cmd_pos = true;
                i += 1;
                continue;
            }
            if depth == 0 {
                let body: String = chars[start..i].iter().collect();
                return (body, i + 1);
            }
            depth -= 1;
            at_word_start = true;
            at_cmd_pos = false;
            i += 1;
            continue;
        }
        if ch.is_whitespace() || matches!(ch, '&' | '|') {
            let was_cmd_kw = COMPOUND_PREFIX_KEYWORDS.contains(&word_buf.as_str());
            finish_case_word(&mut word_buf, at_cmd_pos, &mut case_stack);
            at_word_start = true;
            if matches!(ch, '&' | '|') {
                at_cmd_pos = true;
            } else if !was_cmd_kw {
                at_cmd_pos = false;
            }
            i += 1;
            continue;
        }
        if ch.is_ascii_alphabetic() {
            if at_word_start || !word_buf.is_empty() {
                word_buf.push(ch);
            }
        } else {
            word_buf.clear();
        }
        at_word_start = false;
        i += 1;
    }
    (chars[start..n].iter().collect(), n)
}

/// Scan `` `...` `` starting immediately after the opening backtick.
pub(super) fn scan_backtick(chars: &[char], start: usize, in_double: bool) -> (String, usize) {
    let n = chars.len();
    let mut i = start;
    let mut body = String::new();
    while i < n {
        let ch = chars[i];
        if ch == '\\' && i + 1 < n {
            let next = chars[i + 1];
            if next == '$' || next == '`' || next == '\\' || (in_double && next == '"') {
                body.push(next);
            } else {
                body.push('\\');
                body.push(next);
            }
            i += 2;
            continue;
        }
        if ch == '`' {
            return (body, i + 1);
        }
        body.push(ch);
        i += 1;
    }
    (body, n)
}

/// Atomically consume a balanced `$(( ... ))` arithmetic expansion (starting immediately after
/// `$((`) regardless of whether it occurs unquoted or inside double quotes.
/// Returns `Some(end_after_double_rparen)` on a genuine balanced `))`, pushing any nested
/// command substitutions into `substs`; returns `None` when a single `)` closes first (indicating
/// `$( (subshell) ... )` rather than arithmetic expansion).
pub(super) fn scan_arith_sub(
    chars: &[char],
    start: usize,
    substs: Option<&mut Vec<String>>,
) -> Option<usize> {
    let n = chars.len();
    let mut i = start;
    let mut depth = 0usize;
    let mut q = QuoteState::default();
    let mut nested = Vec::new();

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
            && let Some(end_j) = scan_arith_sub(chars, i + 3, Some(&mut nested))
        {
            i = end_j;
            continue;
        }
        if slice_eq(chars, i, &['$', '(']) {
            let (body, end_j) = scan_command_sub(chars, i + 2);
            if !body.trim().is_empty() {
                nested.push(body);
            }
            i = end_j;
            continue;
        }
        if chars[i] == '`' {
            let (body, end_j) = scan_backtick(chars, i + 1, q.in_double);
            if !body.trim().is_empty() {
                nested.push(body);
            }
            i = end_j;
            continue;
        }
        if !q.is_quoted() {
            if chars[i] == '(' {
                depth += 1;
            } else if chars[i] == ')' {
                if depth == 0 {
                    if chars.get(i + 1) == Some(&')') {
                        if let Some(out) = substs {
                            out.extend(nested);
                        }
                        return Some(i + 2);
                    }
                    return None;
                }
                depth -= 1;
            }
        }
        i += 1;
    }
    None
}

pub(super) fn has_closing_double_bracket(chars: &[char], start: usize) -> bool {
    let n = chars.len();
    let mut i = start;
    let mut q = QuoteState::default();
    let mut at_word_start = true;
    while i < n {
        if !q.is_quoted()
            && let Some(next_i) = is_line_continuation(chars, i)
        {
            i = next_i;
            continue;
        }
        if let Some(next_i) = q.step(chars, i, None) {
            at_word_start = false;
            i = next_i;
            continue;
        }
        if slice_eq(chars, i, &['$', '(', '('])
            && let Some(end_j) = scan_arith_sub(chars, i + 3, None)
        {
            at_word_start = false;
            i = end_j;
            continue;
        }
        if slice_eq(chars, i, &['$', '(']) {
            let (_, end_j) = scan_command_sub(chars, i + 2);
            at_word_start = false;
            i = end_j;
            continue;
        }
        if chars[i] == '`' {
            let (_, end_j) = scan_backtick(chars, i + 1, q.in_double);
            at_word_start = false;
            i = end_j;
            continue;
        }
        if !q.is_quoted() {
            if chars[i] == '#' && at_word_start {
                while i < n && chars[i] != '\n' {
                    i += 1;
                }
                at_word_start = true;
                continue;
            }
            if slice_eq(chars, i, &[']', ']']) {
                return true;
            }
            at_word_start = chars[i].is_whitespace();
        }
        i += 1;
    }
    false
}

pub(super) fn is_cmd_start_prefix(buf: &[char]) -> bool {
    let s: String = buf.iter().collect();
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return true;
    }
    trimmed
        .split_whitespace()
        .all(|w| COMPOUND_PREFIX_KEYWORDS.contains(&w) || matches!(w, "time" | "{" | "("))
}

pub(super) fn skip_spaces(chars: &[char], mut j: usize) -> usize {
    while j < chars.len() {
        if let Some(next_j) = is_line_continuation(chars, j) {
            j = next_j;
        } else if chars[j].is_whitespace() {
            j += 1;
        } else {
            break;
        }
    }
    j
}

pub(super) fn is_word_delimiter(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, ';' | '|' | '&' | '<' | '>' | '(' | ')')
}

/// Read and unquote one shell word starting at `start`.
/// Preserves explicit empty quotes (`""`/`''`) as `Some("")`, skips unquoted `\<LF>` continuations
/// without emitting phantom empty tokens, and decodes ANSI-C (`$'...'`) and bash `$"..."` strings.
pub(super) fn read_shell_word(chars: &[char], start: usize) -> (Option<String>, usize) {
    let n = chars.len();
    let mut i = start;
    let mut out = String::new();
    let mut consumed_any = false;
    let (mut in_single, mut in_double, mut in_ansi_c) = (false, false, false);

    while i < n {
        let ch = chars[i];
        if in_ansi_c {
            if ch == '\\' {
                i = push_ansi_c_escape(chars, i, &mut out);
                continue;
            }
            if ch == '\'' {
                in_ansi_c = false;
            } else {
                out.push(ch);
            }
            i += 1;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                out.push(ch);
            }
            i += 1;
            continue;
        }
        if in_double {
            if ch == '\\' && i + 1 < n {
                let next = chars[i + 1];
                if matches!(next, '$' | '`' | '"' | '\\' | '\n') {
                    if next != '\n' {
                        out.push(next);
                    }
                } else {
                    out.push('\\');
                    out.push(next);
                }
                i += 2;
                continue;
            }
            if ch == '"' {
                in_double = false;
            } else {
                out.push(ch);
            }
            i += 1;
            continue;
        }

        if let Some(next_i) = is_line_continuation(chars, i) {
            i = next_i;
            continue;
        }
        if is_word_delimiter(ch) {
            break;
        }
        if ch == '\\' {
            if i + 1 < n {
                consumed_any = true;
                out.push(chars[i + 1]);
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        consumed_any = true;
        if ch == '$' && i + 1 < n && chars[i + 1] == '\'' {
            in_ansi_c = true;
            i += 2;
            continue;
        }
        if ch == '$' && i + 1 < n && chars[i + 1] == '"' {
            in_double = true;
            i += 2;
            continue;
        }
        if ch == '\'' || ch == '"' {
            in_single = ch == '\'';
            in_double = ch == '"';
            i += 1;
            continue;
        }
        out.push(ch);
        i += 1;
    }

    (consumed_any.then_some(out), i)
}

/// Tokenize a redirection-stripped segment into unquoted words.
/// Strips standalone `{` / `}` command-group tokens without splitting mid-word `${#x}`.
pub(crate) fn tokenize_words(seg: &str) -> Vec<String> {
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
        let raw_start = i;
        let (word, next_i) = read_shell_word(&chars, i);
        if let Some(w) = word {
            let is_bare_brace = (w == "{" && chars[raw_start..next_i] == ['{'])
                || (w == "}" && chars[raw_start..next_i] == ['}']);
            if !is_bare_brace {
                out.push(w);
            }
        }
        i = if next_i == i { i + 1 } else { next_i };
    }
    out
}
