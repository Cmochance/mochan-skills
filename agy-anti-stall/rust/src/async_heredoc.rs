//! Quote-aware POSIX heredoc delimiter parser and unquoted logical-line body scanner.

use std::{iter::Peekable, str::Chars};

use super::async_shell::{ParsedSegment, consume_cmd_subst};

#[derive(Debug, Clone)]
pub(super) struct PendingHeredoc {
    pub delim: String,
    pub strip_tabs: bool,
    pub quoted: bool,
    pub owner_seg_idx: usize,
}

pub(super) fn read_heredoc_delim(
    chars: &mut Peekable<Chars<'_>>,
    owner_seg_idx: usize,
) -> Option<PendingHeredoc> {
    let strip_tabs = if chars.peek() == Some(&'-') {
        chars.next();
        true
    } else {
        false
    };
    while matches!(chars.peek(), Some(' ' | '\t')) {
        chars.next();
    }
    if chars.peek() == Some(&'#') {
        return None;
    }
    let mut delim = String::new();
    let mut in_s = false;
    let mut in_d = false;
    let mut quoted = false;
    while let Some(&ch) = chars.peek() {
        if in_s {
            chars.next();
            if ch == '\'' {
                in_s = false;
            } else {
                delim.push(ch);
            }
        } else if in_d {
            chars.next();
            if ch == '"' {
                in_d = false;
            } else if ch == '\\' && matches!(chars.peek(), Some('"' | '\\' | '$' | '`')) {
                delim.push(chars.next()?);
            } else {
                delim.push(ch);
            }
        } else {
            if ch.is_ascii_whitespace() || matches!(ch, ';' | '|' | '&' | '<' | '>' | '(' | ')') {
                break;
            }
            chars.next();
            match ch {
                '\'' => {
                    in_s = true;
                    quoted = true;
                }
                '"' => {
                    in_d = true;
                    quoted = true;
                }
                '\\' => {
                    quoted = true;
                    delim.push(chars.next()?);
                }
                _ => delim.push(ch),
            }
        }
    }
    (!in_s && !in_d && !delim.is_empty()).then_some(PendingHeredoc {
        delim,
        strip_tabs,
        quoted,
        owner_seg_idx,
    })
}

/// Read one physical line (excluding `\n`) alongside `(saw_any_chars, ended_with_newline)`.
fn read_physical_line(chars: &mut Peekable<Chars<'_>>) -> (String, bool, bool) {
    let mut line = String::new();
    let mut saw_any = false;
    let mut ended_nl = false;
    for ch in chars.by_ref() {
        saw_any = true;
        if ch == '\n' {
            ended_nl = true;
            break;
        }
        line.push(ch);
    }
    (line, saw_any, ended_nl)
}

/// Read heredoc body up to matching `hd.delim`.
///
/// For unquoted delimiters (`!hd.quoted`), POSIX folds physical lines ending with an odd number
/// of backslashes (`\<newline>`) into a single logical line *before* checking the closing
/// delimiter or expanding `$(...)` / `` `...` ``. Quoted delimiters never fold lines.
fn read_one_heredoc_body(chars: &mut Peekable<Chars<'_>>, hd: &PendingHeredoc) -> Option<String> {
    let mut body = String::new();
    if hd.quoted {
        loop {
            let (phys, saw_any, ended_nl) = read_physical_line(chars);
            if !saw_any {
                return None;
            }
            let no_cr = phys.strip_suffix('\r').unwrap_or(phys.as_str());
            let candidate = if hd.strip_tabs {
                no_cr.trim_start_matches('\t')
            } else {
                no_cr
            };
            if candidate == hd.delim {
                return Some(body);
            }
            body.push_str(no_cr);
            if ended_nl {
                body.push('\n');
            }
        }
    }

    loop {
        let mut logical = String::new();
        let mut saw_any = false;
        let mut ended_nl = false;
        loop {
            let (phys, phys_saw, phys_nl) = read_physical_line(chars);
            if !phys_saw {
                break;
            }
            saw_any = true;
            let no_cr = phys.strip_suffix('\r').unwrap_or(phys.as_str());
            let trailing_bs = no_cr.bytes().rev().take_while(|&b| b == b'\\').count();
            if phys_nl && !trailing_bs.is_multiple_of(2) {
                // Strip only the single continuation backslash + newline; keep preceding `\\` pairs.
                logical.push_str(&no_cr[..no_cr.len() - 1]);
                continue;
            }
            logical.push_str(no_cr);
            ended_nl = phys_nl;
            break;
        }
        if !saw_any {
            return None;
        }
        let candidate = if hd.strip_tabs {
            logical.trim_start_matches('\t')
        } else {
            logical.as_str()
        };
        if candidate == hd.delim {
            return Some(body);
        }
        body.push_str(&logical);
        if ended_nl {
            body.push('\n');
        }
    }
}

/// Scan an unquoted POSIX heredoc body (after `\<newline>` folding) for unescaped `$(...)` and `` ` ``.
fn scan_unquoted_heredoc_body(
    body: &str,
    subst_depth: usize,
    cmd_substs: &mut Vec<String>,
    has_backtick: &mut bool,
) -> bool {
    let mut chars = body.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                if matches!(chars.peek(), Some('$' | '`' | '\\')) {
                    chars.next();
                }
            }
            '$' if chars.peek() == Some(&'(') => {
                chars.next();
                let mut sub = String::new();
                if !consume_cmd_subst(
                    &mut chars,
                    &mut sub,
                    subst_depth + 1,
                    cmd_substs,
                    has_backtick,
                ) {
                    return false;
                }
                sub.pop();
                cmd_substs.push(sub);
            }
            '`' => {
                *has_backtick = true;
            }
            _ => {}
        }
    }
    true
}

pub(super) fn drain_top_heredocs(
    chars: &mut Peekable<Chars<'_>>,
    pending: &mut Vec<PendingHeredoc>,
    segments: &mut [ParsedSegment],
) -> bool {
    for hd in std::mem::take(pending) {
        let Some(body) = read_one_heredoc_body(chars, &hd) else {
            return false;
        };
        if !hd.quoted {
            let Some(owner) = segments.get_mut(hd.owner_seg_idx) else {
                return false;
            };
            if !scan_unquoted_heredoc_body(
                &body,
                0,
                &mut owner.cmd_substs,
                &mut owner.has_unquoted_backtick,
            ) {
                return false;
            }
        }
    }
    true
}

pub(super) fn drain_sub_heredocs(
    chars: &mut Peekable<Chars<'_>>,
    pending: &mut Vec<PendingHeredoc>,
    subst_depth: usize,
    cmd_substs: &mut Vec<String>,
    has_backtick: &mut bool,
) -> bool {
    for hd in std::mem::take(pending) {
        let Some(body) = read_one_heredoc_body(chars, &hd) else {
            return false;
        };
        if !hd.quoted && !scan_unquoted_heredoc_body(&body, subst_depth, cmd_substs, has_backtick) {
            return false;
        }
    }
    true
}
