//! Shell command segmentation, redirection extraction, command-substitution extraction,
//! quote-aware tokenization (full ANSI-C `$'...'`), and transparent wrapper unwrapping
//! for `worktree-guard`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use wt_core::path_util::resolve_path_safe;

const SHELL_COMPOUND_KEYWORDS: &[&str] =
    &["if", "then", "elif", "else", "do", "while", "until", "!"];

const SHELL_CMD_START_PREFIXES: &[&str] = &[
    "if",
    "then",
    "elif",
    "else",
    "do",
    "while",
    "until",
    "!",
    "time",
    "coproc",
    "noglob",
    "nocorrect",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellSegment {
    pub text: String,
    pub opens: usize,
    pub closes: usize,
    pub in_pipe: bool,
    pub substitutions: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParenKind {
    Subshell,
    Inline,
}

pub fn is_env_assignment(tok: &str) -> bool {
    let Some((name, _)) = tok.split_once('=') else {
        return false;
    };
    is_valid_ident(name)
}

fn is_valid_ident(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn slice_eq(chars: &[char], i: usize, pat: &[char]) -> bool {
    chars.get(i..i + pat.len()) == Some(pat)
}

/// Returns true when `buf` contains only whitespace or compound/precommand prefix keywords
/// (e.g. `if `, `! `, `time `, `noglob `), meaning the next token starts a command.
fn is_cmd_start_prefix(buf: &str) -> bool {
    let trimmed = buf.trim();
    if trimmed.is_empty() {
        return true;
    }
    trimmed
        .split_whitespace()
        .all(|w| SHELL_CMD_START_PREFIXES.contains(&w))
}

/// Returns true when `buf` is at a position where `(( ... ))` can be arithmetic syntax
/// (command start, compound keyword prefix, or `for ((...))`).
fn is_arith_start_prefix(buf: &str) -> bool {
    let trimmed = buf.trim();
    if trimmed.is_empty() {
        return true;
    }
    trimmed
        .split_whitespace()
        .all(|w| SHELL_CMD_START_PREFIXES.contains(&w) || w == "for")
}

/// Look ahead from `open_idx` (where `chars[open_idx..open_idx+2] == ['(', '(']`) to verify
/// whether the matching close of the outer `(` is immediately followed by `)`.
/// Returns `false` for nested subshells like `((echo ok); git commit -m x)`.
fn is_valid_arith_double_paren(chars: &[char], open_idx: usize) -> bool {
    let n = chars.len();
    let mut j = open_idx + 2;
    let mut depth: usize = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_ansi_c = false;

    while j < n {
        let ch = chars[j];
        if in_ansi_c {
            if ch == '\\' && j + 1 < n {
                j += 2;
                continue;
            }
            if ch == '\'' {
                in_ansi_c = false;
            }
            j += 1;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            j += 1;
            continue;
        }
        if ch == '\\' && j + 1 < n {
            j += 2;
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
            }
            j += 1;
            continue;
        }
        if ch == '$' && j + 1 < n && chars[j + 1] == '\'' {
            in_ansi_c = true;
            j += 2;
            continue;
        }
        if ch == '\'' {
            in_single = true;
            j += 1;
            continue;
        }
        if ch == '"' {
            in_double = true;
            j += 1;
            continue;
        }
        if ch == '(' {
            depth += 1;
            j += 1;
            continue;
        }
        if ch == ')' {
            if depth > 0 {
                depth -= 1;
                j += 1;
                continue;
            }
            return j + 1 < n && chars[j + 1] == ')';
        }
        j += 1;
    }
    false
}

/// Look ahead from `start` (right after `[[`) to confirm a matching unquoted `]]` exists.
fn has_closing_double_bracket(chars: &[char], start: usize) -> bool {
    let n = chars.len();
    let mut j = start;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_ansi_c = false;

    while j < n {
        let ch = chars[j];
        if in_ansi_c {
            if ch == '\\' && j + 1 < n {
                j += 2;
                continue;
            }
            if ch == '\'' {
                in_ansi_c = false;
            }
            j += 1;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            j += 1;
            continue;
        }
        if ch == '\\' && j + 1 < n {
            j += 2;
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
            }
            j += 1;
            continue;
        }
        if ch == '$' && j + 1 < n && chars[j + 1] == '\'' {
            in_ansi_c = true;
            j += 2;
            continue;
        }
        if ch == '\'' {
            in_single = true;
            j += 1;
            continue;
        }
        if ch == '"' {
            in_double = true;
            j += 1;
            continue;
        }
        if slice_eq(chars, j, &[']', ']']) {
            return true;
        }
        j += 1;
    }
    false
}

/// Decode a POSIX / bash / zsh ANSI-C `$'...'` escape starting at `slash_idx` (`chars[slash_idx] == '\\'`).
/// Appends decoded char(s) to `out` and returns the next index to resume scanning.
fn push_ansi_c_escape(chars: &[char], slash_idx: usize, out: &mut String) -> usize {
    let n = chars.len();
    if slash_idx + 1 >= n {
        out.push('\\');
        return n;
    }
    match chars[slash_idx + 1] {
        'a' => {
            out.push('\x07');
            slash_idx + 2
        }
        'b' => {
            out.push('\x08');
            slash_idx + 2
        }
        'e' | 'E' => {
            out.push('\x1b');
            slash_idx + 2
        }
        'f' => {
            out.push('\x0c');
            slash_idx + 2
        }
        'n' => {
            out.push('\n');
            slash_idx + 2
        }
        'r' => {
            out.push('\r');
            slash_idx + 2
        }
        't' => {
            out.push('\t');
            slash_idx + 2
        }
        'v' => {
            out.push('\x0b');
            slash_idx + 2
        }
        '\\' => {
            out.push('\\');
            slash_idx + 2
        }
        '\'' => {
            out.push('\'');
            slash_idx + 2
        }
        '"' => {
            out.push('"');
            slash_idx + 2
        }
        '?' => {
            out.push('?');
            slash_idx + 2
        }
        'x' => {
            let mut j = slash_idx + 2;
            let mut val: u32 = 0;
            let mut digits = 0;
            while j < n && digits < 2 {
                if let Some(d) = chars[j].to_digit(16) {
                    val = (val << 4) | d;
                    digits += 1;
                    j += 1;
                } else {
                    break;
                }
            }
            if digits > 0 {
                if let Some(c) = char::from_u32(val) {
                    out.push(c);
                }
                j
            } else {
                out.push('\\');
                out.push('x');
                slash_idx + 2
            }
        }
        'u' | 'U' => {
            let max_digits = if chars[slash_idx + 1] == 'u' { 4 } else { 8 };
            let mut j = slash_idx + 2;
            let mut val: u32 = 0;
            let mut digits = 0;
            while j < n && digits < max_digits {
                if let Some(d) = chars[j].to_digit(16) {
                    val = (val << 4) | d;
                    digits += 1;
                    j += 1;
                } else {
                    break;
                }
            }
            if digits > 0 {
                if let Some(c) = char::from_u32(val) {
                    out.push(c);
                }
                j
            } else {
                out.push('\\');
                out.push(chars[slash_idx + 1]);
                slash_idx + 2
            }
        }
        '0'..='7' => {
            let mut j = slash_idx + 1;
            let mut val: u32 = 0;
            let mut digits = 0;
            while j < n && digits < 3 {
                if let Some(d) = chars[j].to_digit(8) {
                    val = (val << 3) | d;
                    digits += 1;
                    j += 1;
                } else {
                    break;
                }
            }
            out.push((val & 0xff) as u8 as char);
            j
        }
        'c' => {
            if slash_idx + 2 < n {
                let ctrl = (chars[slash_idx + 2] as u32) & 0x1f;
                if let Some(c) = char::from_u32(ctrl) {
                    out.push(c);
                }
                slash_idx + 3
            } else {
                out.push('\\');
                out.push('c');
                slash_idx + 2
            }
        }
        other => {
            out.push('\\');
            out.push(other);
            slash_idx + 2
        }
    }
}

/// Read and unquote a single shell word starting at `start`, also returning whether
/// any quote or escape occurred (used to distinguish quoted vs unquoted heredoc delimiters).
fn read_shell_word_with_quoted(chars: &[char], start: usize) -> (String, bool, usize) {
    let n = chars.len();
    let mut j = start;
    let mut word = String::new();
    let mut was_quoted = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_ansi_c = false;

    while j < n {
        let ch = chars[j];
        if in_ansi_c {
            if ch == '\'' {
                in_ansi_c = false;
                j += 1;
                continue;
            }
            if ch == '\\' && j + 1 < n {
                j = push_ansi_c_escape(chars, j, &mut word);
                continue;
            }
            word.push(ch);
            j += 1;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                word.push(ch);
            }
            j += 1;
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
                j += 1;
                continue;
            }
            if ch == '\\' && j + 1 < n && matches!(chars[j + 1], '"' | '\\' | '$' | '`' | '\n') {
                if chars[j + 1] != '\n' {
                    word.push(chars[j + 1]);
                }
                j += 2;
                continue;
            }
            word.push(ch);
            j += 1;
            continue;
        }

        if ch.is_whitespace() || matches!(ch, ';' | '|' | '&' | '<' | '>' | '(' | ')') {
            break;
        }
        if ch == '$' && j + 1 < n && chars[j + 1] == '\'' {
            was_quoted = true;
            in_ansi_c = true;
            j += 2;
            continue;
        }
        if ch == '\'' {
            was_quoted = true;
            in_single = true;
            j += 1;
            continue;
        }
        if ch == '"' {
            was_quoted = true;
            in_double = true;
            j += 1;
            continue;
        }
        if ch == '\\' && j + 1 < n {
            was_quoted = true;
            if chars[j + 1] != '\n' {
                word.push(chars[j + 1]);
            }
            j += 2;
            continue;
        }
        word.push(ch);
        j += 1;
    }

    (word, was_quoted, j)
}

/// Read and unquote a single shell word starting at `start` (UTF-8 char-indexed, panic-free).
pub fn read_shell_word(chars: &[char], start: usize) -> (String, usize) {
    let (word, _, end_j) = read_shell_word_with_quoted(chars, start);
    (word, end_j)
}

/// Scan the interior of a `$(...)`, `<(...)`, or `>(...)` starting right after the opening `(`.
/// Respects nested quotes, backticks, parentheses, comments, and heredocs so embedded `)` do
/// not terminate early.
fn scan_balanced_subst_paren(chars: &[char], start: usize) -> (String, usize) {
    let n = chars.len();
    let mut i = start;
    let mut depth: usize = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_ansi_c = false;
    let mut pending_heredocs: Vec<(String, bool)> = Vec::new();
    let mut prev_ws_or_start = true;

    while i < n {
        let ch = chars[i];
        if in_ansi_c {
            if ch == '\\' && i + 1 < n {
                i += 2;
                continue;
            }
            if ch == '\'' {
                in_ansi_c = false;
            }
            i += 1;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if ch == '\\' && i + 1 < n {
            i += 2;
            prev_ws_or_start = false;
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
                i += 1;
                prev_ws_or_start = false;
                continue;
            }
            if ch == '$' && i + 1 < n && chars[i + 1] == '(' {
                let (_, end_j) = scan_balanced_subst_paren(chars, i + 2);
                i = end_j;
                continue;
            }
            if ch == '`' {
                let (_, end_j) = scan_backtick(chars, i + 1, true);
                i = end_j;
                continue;
            }
            i += 1;
            continue;
        }

        if ch == '#' && prev_ws_or_start {
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if ch == '$' && i + 1 < n && chars[i + 1] == '\'' {
            in_ansi_c = true;
            i += 2;
            prev_ws_or_start = false;
            continue;
        }
        if ch == '\'' {
            in_single = true;
            i += 1;
            prev_ws_or_start = false;
            continue;
        }
        if ch == '"' {
            in_double = true;
            i += 1;
            prev_ws_or_start = false;
            continue;
        }
        if ch == '`' {
            let (_, end_j) = scan_backtick(chars, i + 1, false);
            i = end_j;
            prev_ws_or_start = false;
            continue;
        }
        if slice_eq(chars, i, &['<', '<']) && (i + 2 >= n || chars[i + 2] != '<') {
            let strip_tabs = i + 2 < n && chars[i + 2] == '-';
            let mut j = i + if strip_tabs { 3 } else { 2 };
            while j < n && matches!(chars[j], ' ' | '\t') {
                j += 1;
            }
            let (delim, _, end_j) = read_shell_word_with_quoted(chars, j);
            if !delim.is_empty() {
                pending_heredocs.push((delim, strip_tabs));
            }
            i = end_j;
            prev_ws_or_start = false;
            continue;
        }
        if ch == '\n' {
            i += 1;
            prev_ws_or_start = true;
            if !pending_heredocs.is_empty() {
                for (delim, strip_tabs) in pending_heredocs.drain(..) {
                    while i < n {
                        let start_line = i;
                        while i < n && chars[i] != '\n' {
                            i += 1;
                        }
                        let mut line: String = chars[start_line..i].iter().collect();
                        if i < n && chars[i] == '\n' {
                            i += 1;
                        }
                        if strip_tabs {
                            line = line.trim_start_matches('\t').to_string();
                        }
                        if line.trim_end_matches('\r') == delim {
                            break;
                        }
                    }
                }
            }
            continue;
        }
        if ch == '(' {
            depth += 1;
            i += 1;
            prev_ws_or_start = true;
            continue;
        }
        if ch == ')' {
            if depth == 0 {
                let inner: String = chars[start..i].iter().collect();
                return (inner, i + 1);
            }
            depth -= 1;
            i += 1;
            prev_ws_or_start = false;
            continue;
        }
        prev_ws_or_start = ch.is_whitespace() || matches!(ch, ';' | '|' | '&');
        i += 1;
    }

    let inner: String = chars[start..n].iter().collect();
    (inner, n)
}

/// Scan the interior of a backtick command substitution `` `...` `` starting right after the opening `` ` ``.
fn scan_backtick(chars: &[char], start: usize, in_double: bool) -> (String, usize) {
    let n = chars.len();
    let mut i = start;
    let mut inner = String::new();
    while i < n {
        let ch = chars[i];
        if ch == '\\' && i + 1 < n {
            let next = chars[i + 1];
            if matches!(next, '$' | '`' | '\\') || (in_double && next == '"') {
                inner.push(next);
                i += 2;
                continue;
            }
            if next == '\n' {
                i += 2;
                continue;
            }
            inner.push('\\');
            inner.push(next);
            i += 2;
            continue;
        }
        if ch == '`' {
            return (inner, i + 1);
        }
        inner.push(ch);
        i += 1;
    }
    (inner, n)
}

/// Extract inner command scripts from `$(...)`, `` `...` ``, `<(...)`, and `>(...)`
/// across unquoted shell text and double-quoted strings, while strictly skipping
/// single-quoted `'...'`, ANSI-C `$'...'`, escaped `\$`/`` \` ``, comments, and `$((...))`
/// arithmetic wrappers (while still extracting nested `$(...)` inside `$((...))`).
pub fn extract_command_substitutions(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut out = Vec::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut in_ansi_c = false;
    let mut prev_ws_or_start = true;
    let mut i = 0;

    while i < n {
        let ch = chars[i];
        if in_ansi_c {
            if ch == '\\' && i + 1 < n {
                i += 2;
                continue;
            }
            if ch == '\'' {
                in_ansi_c = false;
            }
            i += 1;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if ch == '\\' && i + 1 < n {
            if in_double {
                if matches!(chars[i + 1], '"' | '\\' | '$' | '`' | '\n') {
                    i += 2;
                } else {
                    i += 1;
                }
            } else {
                i += 2;
            }
            prev_ws_or_start = false;
            continue;
        }
        if !in_double && ch == '#' && prev_ws_or_start {
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if !in_double && ch == '$' && i + 1 < n && chars[i + 1] == '\'' {
            in_ansi_c = true;
            i += 2;
            prev_ws_or_start = false;
            continue;
        }
        if !in_double && ch == '\'' {
            in_single = true;
            i += 1;
            prev_ws_or_start = false;
            continue;
        }
        if ch == '"' {
            in_double = !in_double;
            i += 1;
            prev_ws_or_start = false;
            continue;
        }

        // Skip `$((` arithmetic opener itself (not a command substitution), but keep scanning
        // inside so nested `$(cmd)` or `` `cmd` `` inside arithmetic is still caught.
        if slice_eq(&chars, i, &['$', '(', '(']) {
            i += 3;
            prev_ws_or_start = true;
            continue;
        }

        if slice_eq(&chars, i, &['$', '('])
            || (!in_double
                && (slice_eq(&chars, i, &['<', '(']) || slice_eq(&chars, i, &['>', '('])))
        {
            let (inner, end_j) = scan_balanced_subst_paren(&chars, i + 2);
            let trimmed = inner.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
            i = end_j;
            prev_ws_or_start = false;
            continue;
        }

        if ch == '`' {
            let (inner, end_j) = scan_backtick(&chars, i + 1, in_double);
            let trimmed = inner.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
            i = end_j;
            prev_ws_or_start = false;
            continue;
        }

        prev_ws_or_start = !in_double && (ch.is_whitespace() || matches!(ch, ';' | '|' | '&'));
        i += 1;
    }

    out
}

/// Extract command substitutions (`$(...)`, `` `...` ``) from an **unquoted** heredoc body.
/// Inside an unquoted heredoc, `'` and `"` are literal (they do NOT suppress expansion);
/// only `\$`, `` \` ``, `\\`, and `\<newline>` escape expansion.
fn extract_unquoted_heredoc_substitutions(body: &str) -> Vec<String> {
    let chars: Vec<char> = body.chars().collect();
    let n = chars.len();
    let mut out = Vec::new();
    let mut i = 0;

    while i < n {
        let ch = chars[i];
        if ch == '\\' && i + 1 < n {
            if matches!(chars[i + 1], '$' | '`' | '\\' | '\n') {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if slice_eq(&chars, i, &['$', '(', '(']) {
            i += 3;
            continue;
        }
        if slice_eq(&chars, i, &['$', '(']) {
            let (inner, end_j) = scan_balanced_subst_paren(&chars, i + 2);
            let trimmed = inner.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
            i = end_j;
            continue;
        }
        if ch == '`' {
            let (inner, end_j) = scan_backtick(&chars, i + 1, false);
            let trimmed = inner.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
            i = end_j;
            continue;
        }
        i += 1;
    }

    out
}

/// Split shell command into segments while skipping heredoc bodies (`<<` / `<<-`),
/// extracting command substitutions from both command segments and unquoted heredocs,
/// and respecting `#` comments, `[[ ... ]]`, `(( ... ))`, `$(( ... ))`, subshells `( ... )`,
/// brace groups `{ ...; }`, pipelines, and zsh operators.
pub fn parse_shell_segments(cmd: &str) -> Vec<ShellSegment> {
    let chars: Vec<char> = cmd.chars().collect();
    let n = chars.len();
    let mut results: Vec<ShellSegment> = Vec::new();
    let mut buf = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut in_ansi_c = false;
    let mut bracket_depth: usize = 0;
    let mut arith_depth: usize = 0;
    let mut seg_opens: usize = 0;
    let mut seg_closes: usize = 0;
    let mut seg_in_pipe = false;
    let mut paren_stack: Vec<ParenKind> = Vec::new();
    // (delimiter, strip_tabs, was_quoted, target_segment_index)
    let mut pending_heredocs: Vec<(String, bool, bool, usize)> = Vec::new();

    let flush = |buf: &mut String,
                 seg_opens: &mut usize,
                 seg_closes: &mut usize,
                 seg_in_pipe: &mut bool,
                 results: &mut Vec<ShellSegment>,
                 is_pipe_end: bool| {
        let text = buf.trim().to_string();
        buf.clear();
        let in_p = *seg_in_pipe || is_pipe_end;
        if !text.is_empty() || *seg_opens > 0 || *seg_closes > 0 {
            let substitutions = extract_command_substitutions(&text);
            results.push(ShellSegment {
                text,
                opens: *seg_opens,
                closes: *seg_closes,
                in_pipe: in_p,
                substitutions,
            });
        }
        *seg_opens = 0;
        *seg_closes = 0;
        *seg_in_pipe = is_pipe_end;
    };

    let mut i = 0;
    while i < n {
        let ch = chars[i];

        if in_ansi_c {
            if ch == '\\' && i + 1 < n {
                buf.push(ch);
                buf.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if ch == '\'' {
                in_ansi_c = false;
            }
            buf.push(ch);
            i += 1;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            buf.push(ch);
            i += 1;
            continue;
        }
        if ch == '\\' && i + 1 < n {
            if chars[i + 1] == '\n' {
                i += 2;
                continue;
            }
            buf.push(ch);
            buf.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
            }
            buf.push(ch);
            i += 1;
            continue;
        }

        // Comments outside quotes run to newline
        if ch == '#' && buf.chars().last().is_none_or(char::is_whitespace) {
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }

        if ch == '$' && i + 1 < n && chars[i + 1] == '\'' {
            in_ansi_c = true;
            buf.push('$');
            buf.push('\'');
            i += 2;
            continue;
        }
        if ch == '\'' {
            in_single = true;
            buf.push(ch);
            i += 1;
            continue;
        }
        if ch == '"' {
            in_double = true;
            buf.push(ch);
            i += 1;
            continue;
        }

        // Keep backtick command substitutions intact inside the current segment so embedded
        // separators don't split the outer segment (extract_command_substitutions inspects them).
        if ch == '`' {
            let (_, end_j) = scan_backtick(&chars, i + 1, false);
            for &c in &chars[i..end_j] {
                buf.push(c);
            }
            i = end_j;
            continue;
        }

        // Keep `$(( ... ))` arithmetic expansion intact
        if slice_eq(&chars, i, &['$', '(', '(']) {
            arith_depth += 1;
            buf.push_str("$((");
            i += 3;
            continue;
        }

        // Keep inline `$(...)`, `<(...)`, `>(...)` intact inside the current segment so their
        // embedded `;`/`&&`/`|`/`>` don't split or desync the outer subshell stack; the inner
        // command script is extracted by `extract_command_substitutions` and recursively audited.
        if slice_eq(&chars, i, &['$', '('])
            || slice_eq(&chars, i, &['<', '('])
            || slice_eq(&chars, i, &['>', '('])
        {
            let (_, end_j) = scan_balanced_subst_paren(&chars, i + 2);
            for &c in &chars[i..end_j] {
                buf.push(c);
            }
            i = end_j;
            continue;
        }

        // Arithmetic `(( ... ))` ONLY at command/for start AND when balanced lookahead closes with `))`
        if arith_depth == 0
            && bracket_depth == 0
            && slice_eq(&chars, i, &['(', '('])
            && is_arith_start_prefix(&buf)
            && is_valid_arith_double_paren(&chars, i)
        {
            arith_depth += 1;
            buf.push_str("((");
            i += 2;
            continue;
        }
        if arith_depth > 0 && slice_eq(&chars, i, &[')', ')']) {
            arith_depth -= 1;
            buf.push_str("))");
            i += 2;
            continue;
        }

        // Conditional `[[ ... ]]` ONLY as standalone keyword at command start with matching `]]`
        if bracket_depth == 0
            && arith_depth == 0
            && slice_eq(&chars, i, &['[', '['])
            && is_cmd_start_prefix(&buf)
            && i + 2 < n
            && chars[i + 2].is_whitespace()
            && has_closing_double_bracket(&chars, i + 2)
        {
            bracket_depth += 1;
            buf.push_str("[[");
            i += 2;
            continue;
        }
        if bracket_depth > 0 && slice_eq(&chars, i, &[']', ']']) {
            bracket_depth -= 1;
            buf.push_str("]]");
            i += 2;
            continue;
        }
        if bracket_depth > 0 || arith_depth > 0 {
            buf.push(ch);
            i += 1;
            continue;
        }

        // Detect heredoc operator << or <<- (not <<<)
        if slice_eq(&chars, i, &['<', '<']) && (i + 2 >= n || chars[i + 2] != '<') {
            let strip_tabs = i + 2 < n && chars[i + 2] == '-';
            let op_len = if strip_tabs { 3 } else { 2 };
            let mut j = i + op_len;
            while j < n && matches!(chars[j], ' ' | '\t') {
                j += 1;
            }
            let (delim, was_quoted, end_j) = read_shell_word_with_quoted(&chars, j);
            if !delim.is_empty() {
                pending_heredocs.push((delim, strip_tabs, was_quoted, results.len()));
            }
            for &c in &chars[i..end_j] {
                buf.push(c);
            }
            i = end_j;
            continue;
        }

        // Subshell vs inline parentheses outside quotes
        if ch == '(' {
            if is_cmd_start_prefix(&buf) {
                seg_opens += 1;
                paren_stack.push(ParenKind::Subshell);
                i += 1;
                continue;
            }
            paren_stack.push(ParenKind::Inline);
            buf.push(ch);
            i += 1;
            continue;
        }

        if ch == ')' {
            if matches!(paren_stack.last(), Some(ParenKind::Subshell)) {
                paren_stack.pop();
                seg_closes += 1;
                i += 1;
                continue;
            }
            if matches!(paren_stack.last(), Some(ParenKind::Inline)) {
                paren_stack.pop();
            }
            buf.push(ch);
            i += 1;
            continue;
        }

        if ch == '{' && is_cmd_start_prefix(&buf) && i + 1 < n && chars[i + 1].is_whitespace() {
            i += 1;
            continue;
        }
        if ch == '}'
            && buf.chars().last().is_none_or(char::is_whitespace)
            && (i + 1 >= n || matches!(chars[i + 1], ' ' | '\t' | ';' | '\n' | '&' | '|'))
        {
            i += 1;
            continue;
        }

        // Keep 3-char / 2-char redirection operators intact
        if slice_eq(&chars, i, &['<', '<', '<'])
            || slice_eq(&chars, i, &['>', '>', '|'])
            || slice_eq(&chars, i, &['>', '>', '!'])
            || slice_eq(&chars, i, &['&', '>', '>'])
            || slice_eq(&chars, i, &['&', '>', '|'])
            || slice_eq(&chars, i, &['&', '>', '!'])
        {
            for &c in &chars[i..i + 3] {
                buf.push(c);
            }
            i += 3;
            continue;
        }
        if slice_eq(&chars, i, &['>', '|'])
            || slice_eq(&chars, i, &['>', '!'])
            || slice_eq(&chars, i, &['&', '>'])
            || slice_eq(&chars, i, &['>', '&'])
            || slice_eq(&chars, i, &['<', '&'])
            || slice_eq(&chars, i, &['<', '>'])
        {
            buf.push(chars[i]);
            buf.push(chars[i + 1]);
            i += 2;
            continue;
        }

        // Do not split on separators inside inline parens (e.g. `arr=(a b)`)
        if matches!(paren_stack.last(), Some(ParenKind::Inline)) {
            buf.push(ch);
            i += 1;
            continue;
        }

        // Segment separators
        if slice_eq(&chars, i, &['&', '&']) || slice_eq(&chars, i, &['|', '|']) {
            flush(
                &mut buf,
                &mut seg_opens,
                &mut seg_closes,
                &mut seg_in_pipe,
                &mut results,
                false,
            );
            i += 2;
            continue;
        }
        if slice_eq(&chars, i, &['|', '&']) {
            flush(
                &mut buf,
                &mut seg_opens,
                &mut seg_closes,
                &mut seg_in_pipe,
                &mut results,
                true,
            );
            i += 2;
            continue;
        }
        if ch == '|' {
            flush(
                &mut buf,
                &mut seg_opens,
                &mut seg_closes,
                &mut seg_in_pipe,
                &mut results,
                true,
            );
            i += 1;
            continue;
        }
        if matches!(ch, ';' | '&') {
            flush(
                &mut buf,
                &mut seg_opens,
                &mut seg_closes,
                &mut seg_in_pipe,
                &mut results,
                false,
            );
            i += 1;
            continue;
        }
        if ch == '\n' {
            flush(
                &mut buf,
                &mut seg_opens,
                &mut seg_closes,
                &mut seg_in_pipe,
                &mut results,
                false,
            );
            i += 1;
            // Consume pending heredoc body lines before resuming command parsing;
            // for UNQUOTED heredocs, extract any `$(...)` / backticks from the body.
            if !pending_heredocs.is_empty() {
                for (delim, strip_tabs, was_quoted, seg_idx) in pending_heredocs.drain(..) {
                    let mut body = String::new();
                    while i < n {
                        let start_line = i;
                        while i < n && chars[i] != '\n' {
                            i += 1;
                        }
                        let mut line: String = chars[start_line..i].iter().collect();
                        let had_nl = i < n && chars[i] == '\n';
                        if had_nl {
                            i += 1;
                        }
                        if strip_tabs {
                            line = line.trim_start_matches('\t').to_string();
                        }
                        if line.trim_end_matches('\r') == delim {
                            break;
                        }
                        if !was_quoted {
                            body.push_str(&line);
                            if had_nl {
                                body.push('\n');
                            }
                        }
                    }
                    if !was_quoted && !body.is_empty() {
                        let mut hd_substs = extract_unquoted_heredoc_substitutions(&body);
                        if !hd_substs.is_empty() {
                            if let Some(seg) = results.get_mut(seg_idx) {
                                seg.substitutions.append(&mut hd_substs);
                            } else if let Some(seg) = results.last_mut() {
                                seg.substitutions.append(&mut hd_substs);
                            }
                        }
                    }
                }
            }
            continue;
        }

        buf.push(ch);
        i += 1;
    }

    if !buf.is_empty() || seg_opens > 0 || seg_closes > 0 {
        flush(
            &mut buf,
            &mut seg_opens,
            &mut seg_closes,
            &mut seg_in_pipe,
            &mut results,
            false,
        );
    }

    results
}

fn pop_leading_fd(out_chars: &mut Vec<char>) {
    let mut k = out_chars.len();
    while k > 0 && out_chars[k - 1].is_ascii_digit() {
        k -= 1;
    }
    if k < out_chars.len() && (k == 0 || out_chars[k - 1].is_whitespace()) {
        out_chars.truncate(k);
    }
}

/// Strip shell redirections (output, input, fd-dup, heredoc, here-string) and return
/// `(cleaned_segment, output_target_paths)`.
pub fn strip_redirections_for_tokens(seg: &str) -> (String, Vec<String>) {
    let chars: Vec<char> = seg.chars().collect();
    let n = chars.len();
    let mut targets: Vec<String> = Vec::new();
    let mut out_chars: Vec<char> = Vec::with_capacity(n);
    let mut in_single = false;
    let mut in_double = false;
    let mut in_ansi_c = false;
    let mut bracket_depth: usize = 0;
    let mut arith_depth: usize = 0;
    let mut i = 0;

    while i < n {
        let ch = chars[i];
        if in_ansi_c {
            if ch == '\\' && i + 1 < n {
                out_chars.push(ch);
                out_chars.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if ch == '\'' {
                in_ansi_c = false;
            }
            out_chars.push(ch);
            i += 1;
            continue;
        }
        if ch == '\\' && !in_single && i + 1 < n {
            out_chars.push(ch);
            out_chars.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if !in_single && !in_double && ch == '$' && i + 1 < n && chars[i + 1] == '\'' {
            in_ansi_c = true;
            out_chars.push('$');
            out_chars.push('\'');
            i += 2;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            out_chars.push(ch);
            i += 1;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            out_chars.push(ch);
            i += 1;
            continue;
        }

        if !in_single && !in_double {
            // Preserve inline `$(...)`, `<(...)`, `>(...)`, and backticks intact for outer tokens
            // (their inner scripts are checked recursively via `extract_command_substitutions`).
            if ch == '`' {
                let (_, end_j) = scan_backtick(&chars, i + 1, false);
                out_chars.extend(&chars[i..end_j]);
                i = end_j;
                continue;
            }
            if slice_eq(&chars, i, &['$', '(', '(']) {
                arith_depth += 1;
                out_chars.extend(['$', '(', '(']);
                i += 3;
                continue;
            }
            if slice_eq(&chars, i, &['$', '('])
                || slice_eq(&chars, i, &['<', '('])
                || slice_eq(&chars, i, &['>', '('])
            {
                let (_, end_j) = scan_balanced_subst_paren(&chars, i + 2);
                out_chars.extend(&chars[i..end_j]);
                i = end_j;
                continue;
            }

            let out_prefix: String = out_chars.iter().collect();
            if arith_depth == 0
                && bracket_depth == 0
                && slice_eq(&chars, i, &['(', '('])
                && is_arith_start_prefix(&out_prefix)
                && is_valid_arith_double_paren(&chars, i)
            {
                arith_depth += 1;
                out_chars.extend(['(', '(']);
                i += 2;
                continue;
            }
            if arith_depth > 0 && slice_eq(&chars, i, &[')', ')']) {
                arith_depth -= 1;
                out_chars.extend([')', ')']);
                i += 2;
                continue;
            }
            if bracket_depth == 0
                && arith_depth == 0
                && slice_eq(&chars, i, &['[', '['])
                && is_cmd_start_prefix(&out_prefix)
                && i + 2 < n
                && chars[i + 2].is_whitespace()
                && has_closing_double_bracket(&chars, i + 2)
            {
                bracket_depth += 1;
                out_chars.extend(['[', '[']);
                i += 2;
                continue;
            }
            if bracket_depth > 0 && slice_eq(&chars, i, &[']', ']']) {
                bracket_depth -= 1;
                out_chars.extend([']', ']']);
                i += 2;
                continue;
            }
            if bracket_depth > 0 || arith_depth > 0 {
                out_chars.push(ch);
                i += 1;
                continue;
            }

            // Combined stdout+stderr file redirect: &>, &>>, &>|, &>!, &>>|, &>>!
            if slice_eq(&chars, i, &['&', '>']) {
                let mut j = i + 2;
                if j < n && chars[j] == '>' {
                    j += 1;
                }
                if j < n && matches!(chars[j], '|' | '!') {
                    j += 1;
                }
                while j < n && chars[j].is_whitespace() {
                    j += 1;
                }
                let (word, end_j) = read_shell_word(&chars, j);
                if !word.is_empty() {
                    targets.push(word);
                }
                out_chars.push(' ');
                i = end_j;
                continue;
            }

            // Here-string <<< or heredoc << / <<-
            if slice_eq(&chars, i, &['<', '<', '<']) {
                pop_leading_fd(&mut out_chars);
                let mut j = i + 3;
                while j < n && chars[j].is_whitespace() {
                    j += 1;
                }
                let (_, end_j) = read_shell_word(&chars, j);
                out_chars.push(' ');
                i = end_j;
                continue;
            }
            if slice_eq(&chars, i, &['<', '<']) {
                pop_leading_fd(&mut out_chars);
                let mut j = i + 2;
                if j < n && chars[j] == '-' {
                    j += 1;
                }
                while j < n && chars[j].is_whitespace() {
                    j += 1;
                }
                let (_, end_j) = read_shell_word(&chars, j);
                out_chars.push(' ');
                i = end_j;
                continue;
            }

            // POSIX read-write redirection <> (O_RDWR | O_CREAT) -> output target
            if slice_eq(&chars, i, &['<', '>']) {
                pop_leading_fd(&mut out_chars);
                let mut j = i + 2;
                while j < n && chars[j].is_whitespace() {
                    j += 1;
                }
                let (word, end_j) = read_shell_word(&chars, j);
                if !word.is_empty() {
                    targets.push(word);
                }
                out_chars.push(' ');
                i = end_j;
                continue;
            }

            // Output redirect: >, >>, >|, >!, >>|, >>!, >& <fd-or-file>
            if ch == '>' {
                pop_leading_fd(&mut out_chars);
                let is_amp = i + 1 < n && chars[i + 1] == '&';
                let mut j = i + 1;
                if is_amp {
                    j += 1;
                } else {
                    if j < n && chars[j] == '>' {
                        j += 1;
                    }
                    if j < n && matches!(chars[j], '|' | '!') {
                        j += 1;
                    }
                }
                while j < n && chars[j].is_whitespace() {
                    j += 1;
                }
                let (word, end_j) = read_shell_word(&chars, j);
                let is_fd_dup = is_amp
                    && (word == "-"
                        || (!word.is_empty() && word.chars().all(|c| c.is_ascii_digit())));
                if !word.is_empty() && !is_fd_dup {
                    targets.push(word);
                }
                out_chars.push(' ');
                i = end_j;
                continue;
            }

            // Input redirect: < file or <& fd
            if ch == '<' {
                pop_leading_fd(&mut out_chars);
                let mut j = i + 1;
                if j < n && chars[j] == '&' {
                    j += 1;
                }
                while j < n && chars[j].is_whitespace() {
                    j += 1;
                }
                let (_, end_j) = read_shell_word(&chars, j);
                out_chars.push(' ');
                i = end_j;
                continue;
            }
        }

        out_chars.push(ch);
        i += 1;
    }

    (out_chars.into_iter().collect(), targets)
}

/// POSIX `shlex.split` with `comments` support and full ANSI-C `$'...'` decoding.
pub fn shlex_split(input: &str, comments: bool) -> Result<Vec<String>, String> {
    let chars: Vec<char> = input.chars().collect();
    let n = chars.len();
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut i = 0;

    while i < n {
        let ch = chars[i];
        if ch.is_whitespace() {
            if in_token {
                tokens.push(std::mem::take(&mut cur));
                in_token = false;
            }
            i += 1;
            continue;
        }
        if comments && !in_token && ch == '#' {
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }

        in_token = true;
        if ch == '$' && i + 1 < n && chars[i + 1] == '\'' {
            i += 2;
            let mut closed = false;
            while i < n {
                if chars[i] == '\'' {
                    closed = true;
                    i += 1;
                    break;
                }
                if chars[i] == '\\' && i + 1 < n {
                    i = push_ansi_c_escape(&chars, i, &mut cur);
                    continue;
                }
                cur.push(chars[i]);
                i += 1;
            }
            if !closed {
                return Err("No closing quotation".to_string());
            }
            continue;
        }

        match ch {
            '\'' => {
                i += 1;
                let mut closed = false;
                while i < n {
                    if chars[i] == '\'' {
                        closed = true;
                        i += 1;
                        break;
                    }
                    cur.push(chars[i]);
                    i += 1;
                }
                if !closed {
                    return Err("No closing quotation".to_string());
                }
            }
            '"' => {
                i += 1;
                let mut closed = false;
                while i < n {
                    if chars[i] == '"' {
                        closed = true;
                        i += 1;
                        break;
                    }
                    if chars[i] == '\\' {
                        if i + 1 >= n {
                            return Err("No escaped character".to_string());
                        }
                        match chars[i + 1] {
                            n_ch @ ('"' | '\\' | '$' | '`' | '\n') => {
                                if n_ch != '\n' {
                                    cur.push(n_ch);
                                }
                                i += 2;
                            }
                            _ => {
                                cur.push('\\');
                                i += 1;
                            }
                        }
                    } else {
                        cur.push(chars[i]);
                        i += 1;
                    }
                }
                if !closed {
                    return Err("No closing quotation".to_string());
                }
            }
            '\\' => {
                if i + 1 >= n {
                    return Err("No escaped character".to_string());
                }
                if chars[i + 1] != '\n' {
                    cur.push(chars[i + 1]);
                }
                i += 2;
            }
            _ => {
                cur.push(ch);
                i += 1;
            }
        }
    }

    if in_token {
        tokens.push(cur);
    }
    Ok(tokens)
}

pub fn tokenize_segment(clean_seg: &str) -> Vec<String> {
    match shlex_split(clean_seg, true) {
        Ok(toks) => toks,
        Err(_) => clean_seg.split_whitespace().map(str::to_string).collect(),
    }
}

pub fn basename_str(tok: &str) -> &str {
    Path::new(tok)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(tok)
}

fn apply_env_chdir(chdir_arg: &str, eff_cwd: &mut PathBuf) {
    if !chdir_arg.is_empty()
        && !chdir_arg.starts_with('$')
        && let Ok(p) = resolve_path_safe(chdir_arg, Some(eff_cwd))
    {
        *eff_cwd = p;
    }
}

fn splice_env_split_string(split_val: &str, toks: &mut Vec<String>) {
    let mut spliced = match shlex_split(split_val, false) {
        Ok(v) => v,
        Err(_) => split_val.split_whitespace().map(str::to_string).collect(),
    };
    spliced.append(toks);
    *toks = spliced;
}

/// Unwrap shell keywords, env assignments, and transparent wrappers (`env`, `command`,
/// `builtin`, `time`, `exec`, `nice`, `caffeinate`, `sudo`, `nohup`, `noglob`,
/// `nocorrect`, `coproc`), starting from `inherited_env`.
pub fn unwrap_tokens(
    tokens: &[String],
    seg_cwd: &Path,
    inherited_env: &HashMap<String, String>,
) -> (Vec<String>, HashMap<String, String>, PathBuf) {
    let mut toks: Vec<String> = tokens.to_vec();
    let mut seg_env: HashMap<String, String> = inherited_env.clone();
    let mut eff_cwd = seg_cwd.to_path_buf();

    let mut changed = true;
    while changed && !toks.is_empty() {
        changed = false;
        while !toks.is_empty() && SHELL_COMPOUND_KEYWORDS.contains(&toks[0].as_str()) {
            toks.remove(0);
            changed = true;
        }
        while !toks.is_empty() && is_env_assignment(&toks[0]) {
            let assign = toks.remove(0);
            if let Some((k, v)) = assign.split_once('=') {
                seg_env.insert(k.to_string(), v.to_string());
            }
            changed = true;
        }
        if toks.is_empty() {
            break;
        }

        let head = basename_str(&toks[0]).to_string();
        match head.as_str() {
            "nohup" | "noglob" | "nocorrect" => {
                toks.remove(0);
                changed = true;
            }
            "coproc" => {
                toks.remove(0);
                // Bash `coproc NAME compound_cmd`: strip optional identifier before compound keyword
                if toks.len() >= 2
                    && is_valid_ident(&toks[0])
                    && matches!(
                        toks[1].as_str(),
                        "if" | "while" | "until" | "for" | "{" | "(" | "case"
                    )
                {
                    toks.remove(0);
                }
                changed = true;
            }
            "env" => {
                toks.remove(0);
                while !toks.is_empty() {
                    let t = toks[0].clone();
                    if t == "--" {
                        toks.remove(0);
                        break;
                    }
                    if t == "-" || t == "--ignore-environment" {
                        toks.remove(0);
                        seg_env.clear();
                        continue;
                    }
                    if t == "--chdir" && toks.len() >= 2 {
                        toks.remove(0);
                        let chdir_arg = toks.remove(0);
                        apply_env_chdir(&chdir_arg, &mut eff_cwd);
                        continue;
                    }
                    if let Some(chdir_arg) = t.strip_prefix("--chdir=") {
                        let chdir_owned = chdir_arg.to_string();
                        toks.remove(0);
                        apply_env_chdir(&chdir_owned, &mut eff_cwd);
                        continue;
                    }
                    if t == "--split-string" && toks.len() >= 2 {
                        toks.remove(0);
                        let split_val = toks.remove(0);
                        splice_env_split_string(&split_val, &mut toks);
                        continue;
                    }
                    if let Some(split_val) = t.strip_prefix("--split-string=") {
                        let sv = split_val.to_string();
                        toks.remove(0);
                        splice_env_split_string(&sv, &mut toks);
                        continue;
                    }
                    if t == "--unset" && toks.len() >= 2 {
                        toks.remove(0);
                        let var = toks.remove(0);
                        seg_env.remove(&var);
                        continue;
                    }
                    if let Some(var) = t.strip_prefix("--unset=") {
                        let var_owned = var.to_string();
                        toks.remove(0);
                        seg_env.remove(&var_owned);
                        continue;
                    }
                    if t.starts_with("--") {
                        toks.remove(0);
                        continue;
                    }
                    if let Some(short) = t.strip_prefix('-')
                        && !short.is_empty()
                    {
                        toks.remove(0);
                        let s_chars: Vec<char> = short.chars().collect();
                        let mut k = 0;
                        while k < s_chars.len() {
                            match s_chars[k] {
                                'i' => {
                                    seg_env.clear();
                                    k += 1;
                                }
                                'C' => {
                                    let rest: String = s_chars[k + 1..].iter().collect();
                                    if !rest.is_empty() {
                                        apply_env_chdir(&rest, &mut eff_cwd);
                                    } else if !toks.is_empty() {
                                        let arg = toks.remove(0);
                                        apply_env_chdir(&arg, &mut eff_cwd);
                                    }
                                    break;
                                }
                                'S' => {
                                    let rest: String = s_chars[k + 1..].iter().collect();
                                    if !rest.is_empty() {
                                        splice_env_split_string(&rest, &mut toks);
                                    } else if !toks.is_empty() {
                                        let arg = toks.remove(0);
                                        splice_env_split_string(&arg, &mut toks);
                                    }
                                    break;
                                }
                                'u' => {
                                    let rest: String = s_chars[k + 1..].iter().collect();
                                    if !rest.is_empty() {
                                        seg_env.remove(&rest);
                                    } else if !toks.is_empty() {
                                        let var = toks.remove(0);
                                        seg_env.remove(&var);
                                    }
                                    break;
                                }
                                'P' => {
                                    let rest_empty = k + 1 >= s_chars.len();
                                    if rest_empty && !toks.is_empty() {
                                        toks.remove(0);
                                    }
                                    break;
                                }
                                _ => {
                                    k += 1;
                                }
                            }
                        }
                        continue;
                    }
                    if is_env_assignment(&t) {
                        let assign = toks.remove(0);
                        if let Some((k, v)) = assign.split_once('=') {
                            seg_env.insert(k.to_string(), v.to_string());
                        }
                        continue;
                    }
                    break;
                }
                changed = true;
            }
            "command" => {
                toks.remove(0);
                let mut is_lookup = false;
                while !toks.is_empty() && toks[0].starts_with('-') {
                    let t = toks.remove(0);
                    if t == "--" {
                        break;
                    }
                    if t.contains('v') || t.contains('V') {
                        is_lookup = true;
                    }
                }
                if is_lookup {
                    return (Vec::new(), seg_env, eff_cwd);
                }
                changed = true;
            }
            "builtin" | "time" => {
                toks.remove(0);
                while !toks.is_empty() && toks[0].starts_with('-') {
                    let t = toks.remove(0);
                    if t == "--" {
                        break;
                    }
                }
                changed = true;
            }
            "exec" => {
                toks.remove(0);
                while !toks.is_empty() && toks[0].starts_with('-') {
                    let t = toks.remove(0);
                    if t == "--" {
                        break;
                    }
                    if t == "-a" && !toks.is_empty() {
                        toks.remove(0);
                    }
                }
                changed = true;
            }
            "nice" => {
                toks.remove(0);
                while !toks.is_empty() && toks[0].starts_with('-') {
                    let t = toks.remove(0);
                    if t == "--" {
                        break;
                    }
                    if matches!(t.as_str(), "-n" | "--adjustment") && !toks.is_empty() {
                        toks.remove(0);
                    }
                }
                changed = true;
            }
            "caffeinate" => {
                toks.remove(0);
                while !toks.is_empty() && toks[0].starts_with('-') {
                    let t = toks.remove(0);
                    if t == "--" {
                        break;
                    }
                    if matches!(t.as_str(), "-t" | "-w") && !toks.is_empty() {
                        toks.remove(0);
                    }
                }
                changed = true;
            }
            "sudo" => {
                toks.remove(0);
                while !toks.is_empty() && toks[0].starts_with('-') {
                    let t = toks.remove(0);
                    if t == "--" {
                        break;
                    }
                    if matches!(t.as_str(), "-D" | "--chdir") && !toks.is_empty() {
                        let chdir_arg = toks.remove(0);
                        apply_env_chdir(&chdir_arg, &mut eff_cwd);
                        continue;
                    }
                    if let Some(chdir_arg) = t.strip_prefix("--chdir=") {
                        apply_env_chdir(chdir_arg, &mut eff_cwd);
                        continue;
                    }
                    if matches!(
                        t.as_str(),
                        "-u" | "-g" | "-C" | "-p" | "-h" | "-r" | "-t" | "-U"
                    ) && !toks.is_empty()
                    {
                        toks.remove(0);
                    }
                }
                changed = true;
            }
            _ => {}
        }
    }

    (toks, seg_env, eff_cwd)
}
