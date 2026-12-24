//! Quote-, redirection-, heredoc-, and bounded command-substitution-aware shell segmenter
//! for verifying active `orca orchestration send`/`reply` dispatches and post-handoff bookkeeping.

use std::{iter::Peekable, str::Chars};

pub(crate) const MAX_CMD_SUBST_DEPTH: usize = 8;

/// A parsed shell command segment capturing tokens alongside all active (non-single-quoted)
/// command substitutions and unquoted/double-quoted backtick presence discovered in a single pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ParsedSegment {
    pub tokens: Vec<String>,
    pub cmd_substs: Vec<String>,
    pub has_unquoted_backtick: bool,
}

fn flush_redir_prefix_tok(has_tok: &mut bool, cur_tok: &mut String, cur_seg: &mut Vec<String>) {
    if *has_tok {
        if !cur_tok.is_empty() && cur_tok.bytes().all(|b| b.is_ascii_digit()) {
            cur_tok.clear();
        } else {
            cur_seg.push(std::mem::take(cur_tok));
        }
        *has_tok = false;
    }
}

fn read_heredoc_delim(chars: &mut Peekable<Chars<'_>>) -> Option<(String, bool)> {
    let strip_tabs = if chars.peek() == Some(&'-') {
        chars.next();
        true
    } else {
        false
    };
    while matches!(chars.peek(), Some(' ' | '\t')) {
        chars.next();
    }
    let mut delim = String::new();
    let mut in_s = false;
    let mut in_d = false;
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
                if let Some(esc) = chars.next() {
                    delim.push(esc);
                }
            } else {
                delim.push(ch);
            }
        } else {
            if ch.is_ascii_whitespace() || matches!(ch, ';' | '|' | '&' | '<' | '>' | '(' | ')') {
                break;
            }
            chars.next();
            match ch {
                '\'' => in_s = true,
                '"' => in_d = true,
                '\\' => delim.push(chars.next()?),
                _ => delim.push(ch),
            }
        }
    }
    if in_s || in_d || delim.is_empty() {
        None
    } else {
        Some((delim, strip_tabs))
    }
}

fn drain_pending_heredocs(
    chars: &mut Peekable<Chars<'_>>,
    pending: &mut Vec<(String, bool)>,
) -> bool {
    for (delim, strip_tabs) in std::mem::take(pending) {
        let mut matched = false;
        loop {
            let mut line = String::new();
            let mut saw_any = false;
            for ch in chars.by_ref() {
                saw_any = true;
                if ch == '\n' {
                    break;
                }
                line.push(ch);
            }
            if line.ends_with('\r') {
                line.pop();
            }
            let candidate = if strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line.as_str()
            };
            if saw_any && candidate == delim {
                matched = true;
                break;
            }
            if !saw_any {
                break;
            }
        }
        if !matched {
            return false;
        }
    }
    true
}

fn consume_redirection_target(
    chars: &mut Peekable<Chars<'_>>,
    subst_depth: usize,
    mut raw_out: Option<&mut String>,
    cmd_substs: &mut Vec<String>,
    has_backtick: &mut bool,
) -> bool {
    if subst_depth > MAX_CMD_SUBST_DEPTH {
        return false;
    }
    while matches!(chars.peek(), Some(' ' | '\t')) {
        chars.next();
    }
    if let Some(out) = raw_out.as_deref_mut() {
        out.push(' ');
    }
    let mut buf = String::new();
    let mut in_s = false;
    let mut in_d = false;
    while let Some(&ch) = chars.peek() {
        if in_s {
            chars.next();
            if let Some(out) = raw_out.as_deref_mut() {
                out.push(ch);
            }
            if ch == '\'' {
                in_s = false;
            } else {
                buf.push(ch);
            }
        } else if in_d {
            chars.next();
            if ch == '"' {
                in_d = false;
                if let Some(out) = raw_out.as_deref_mut() {
                    out.push('"');
                }
            } else if ch == '\\' {
                if matches!(chars.peek(), Some('"' | '\\' | '$' | '`')) {
                    let Some(esc) = chars.next() else {
                        return false;
                    };
                    buf.push(esc);
                    if let Some(out) = raw_out.as_deref_mut() {
                        out.push('\\');
                        out.push(esc);
                    }
                } else {
                    buf.push('\\');
                    if let Some(out) = raw_out.as_deref_mut() {
                        out.push('\\');
                    }
                }
            } else if ch == '$' && chars.peek() == Some(&'(') {
                chars.next();
                let mut sub = String::new();
                if !consume_cmd_subst(chars, &mut sub, subst_depth + 1, cmd_substs, has_backtick) {
                    return false;
                }
                buf.push_str("$(");
                buf.push_str(&sub);
                if let Some(out) = raw_out.as_deref_mut() {
                    out.push_str("$(");
                    out.push_str(&sub);
                }
                sub.pop();
                cmd_substs.push(sub);
            } else if ch == '`' {
                *has_backtick = true;
                buf.push('`');
                if let Some(out) = raw_out.as_deref_mut() {
                    out.push('`');
                }
            } else {
                buf.push(ch);
                if let Some(out) = raw_out.as_deref_mut() {
                    out.push(ch);
                }
            }
        } else {
            if ch.is_ascii_whitespace() || matches!(ch, ';' | '|' | '&' | '<' | '>' | '(' | ')') {
                break;
            }
            chars.next();
            match ch {
                '\'' => {
                    in_s = true;
                    if let Some(out) = raw_out.as_deref_mut() {
                        out.push('\'');
                    }
                }
                '"' => {
                    in_d = true;
                    if let Some(out) = raw_out.as_deref_mut() {
                        out.push('"');
                    }
                }
                '\\' => {
                    let Some(esc) = chars.next() else {
                        return false;
                    };
                    buf.push(esc);
                    if let Some(out) = raw_out.as_deref_mut() {
                        out.push('\\');
                        out.push(esc);
                    }
                }
                '$' if chars.peek() == Some(&'(') => {
                    chars.next();
                    let mut sub = String::new();
                    if !consume_cmd_subst(
                        chars,
                        &mut sub,
                        subst_depth + 1,
                        cmd_substs,
                        has_backtick,
                    ) {
                        return false;
                    }
                    buf.push_str("$(");
                    buf.push_str(&sub);
                    if let Some(out) = raw_out.as_deref_mut() {
                        out.push_str("$(");
                        out.push_str(&sub);
                    }
                    sub.pop();
                    cmd_substs.push(sub);
                }
                '`' => {
                    *has_backtick = true;
                    buf.push('`');
                    if let Some(out) = raw_out.as_deref_mut() {
                        out.push('`');
                    }
                }
                _ => {
                    buf.push(ch);
                    if let Some(out) = raw_out.as_deref_mut() {
                        out.push(ch);
                    }
                }
            }
        }
    }
    !in_s && !in_d && !buf.is_empty()
}

fn consume_cmd_subst(
    chars: &mut Peekable<Chars<'_>>,
    out: &mut String,
    subst_depth: usize,
    cmd_substs: &mut Vec<String>,
    has_backtick: &mut bool,
) -> bool {
    if subst_depth > MAX_CMD_SUBST_DEPTH {
        return false;
    }
    let mut paren_depth = 1usize;
    let mut sub_s = false;
    let mut sub_d = false;
    let mut sub_heredocs: Vec<(String, bool)> = Vec::new();

    while let Some(ch) = chars.next() {
        if sub_s {
            out.push(ch);
            if ch == '\'' {
                sub_s = false;
            }
            continue;
        }
        if sub_d {
            if ch == '"' {
                sub_d = false;
                out.push(ch);
            } else if ch == '\\' {
                if matches!(chars.peek(), Some('"' | '\\' | '$' | '`')) {
                    let Some(esc) = chars.next() else {
                        return false;
                    };
                    out.push('\\');
                    out.push(esc);
                } else {
                    out.push('\\');
                }
            } else if ch == '$' && chars.peek() == Some(&'(') {
                chars.next();
                let mut nested = String::new();
                if !consume_cmd_subst(
                    chars,
                    &mut nested,
                    subst_depth + 1,
                    cmd_substs,
                    has_backtick,
                ) {
                    return false;
                }
                out.push_str("$(");
                out.push_str(&nested);
                nested.pop();
                cmd_substs.push(nested);
            } else if ch == '`' {
                *has_backtick = true;
                out.push('`');
            } else {
                out.push(ch);
            }
            continue;
        }

        match ch {
            '\'' => {
                sub_s = true;
                out.push(ch);
            }
            '"' => {
                sub_d = true;
                out.push(ch);
            }
            '\\' => {
                let Some(esc) = chars.next() else {
                    return false;
                };
                out.push('\\');
                out.push(esc);
            }
            '$' if chars.peek() == Some(&'(') => {
                chars.next();
                let mut nested = String::new();
                if !consume_cmd_subst(
                    chars,
                    &mut nested,
                    subst_depth + 1,
                    cmd_substs,
                    has_backtick,
                ) {
                    return false;
                }
                out.push_str("$(");
                out.push_str(&nested);
                nested.pop();
                cmd_substs.push(nested);
            }
            '`' => {
                *has_backtick = true;
                out.push('`');
            }
            '<' => {
                out.push('<');
                if chars.peek() == Some(&'<') {
                    chars.next();
                    out.push('<');
                    if chars.peek() == Some(&'<') {
                        chars.next();
                        out.push('<');
                        if !consume_redirection_target(
                            chars,
                            subst_depth,
                            Some(out),
                            cmd_substs,
                            has_backtick,
                        ) {
                            return false;
                        }
                    } else {
                        let Some(hd) = read_heredoc_delim(chars) else {
                            return false;
                        };
                        sub_heredocs.push(hd);
                    }
                } else {
                    if matches!(chars.peek(), Some('&' | '>'))
                        && let Some(op) = chars.next()
                    {
                        out.push(op);
                    }
                    if !consume_redirection_target(
                        chars,
                        subst_depth,
                        Some(out),
                        cmd_substs,
                        has_backtick,
                    ) {
                        return false;
                    }
                }
            }
            '>' => {
                out.push('>');
                if matches!(chars.peek(), Some('>' | '|' | '&'))
                    && let Some(op) = chars.next()
                {
                    out.push(op);
                }
                if !consume_redirection_target(
                    chars,
                    subst_depth,
                    Some(out),
                    cmd_substs,
                    has_backtick,
                ) {
                    return false;
                }
            }
            '&' if chars.peek() == Some(&'>') => {
                chars.next();
                out.push_str("&>");
                if chars.peek() == Some(&'>') {
                    chars.next();
                    out.push('>');
                }
                if !consume_redirection_target(
                    chars,
                    subst_depth,
                    Some(out),
                    cmd_substs,
                    has_backtick,
                ) {
                    return false;
                }
            }
            '\n' => {
                out.push('\n');
                if !sub_heredocs.is_empty() && !drain_pending_heredocs(chars, &mut sub_heredocs) {
                    return false;
                }
            }
            '(' => {
                paren_depth += 1;
                out.push('(');
            }
            ')' => {
                paren_depth -= 1;
                out.push(')');
                if paren_depth == 0 {
                    return sub_heredocs.is_empty();
                }
            }
            _ => out.push(ch),
        }
    }
    false
}

fn push_segment_if_nonempty(
    segments: &mut Vec<ParsedSegment>,
    cur_seg: &mut Vec<String>,
    cur_substs: &mut Vec<String>,
    cur_backtick: &mut bool,
) {
    if !cur_seg.is_empty() || !cur_substs.is_empty() || *cur_backtick {
        segments.push(ParsedSegment {
            tokens: std::mem::take(cur_seg),
            cmd_substs: std::mem::take(cur_substs),
            has_unquoted_backtick: std::mem::take(cur_backtick),
        });
    }
}

/// Quote- and escape-aware shell segmenter that handles IO redirections, heredocs, and bounded
/// command substitutions while capturing active `$(...)` payloads and unquoted backticks per segment.
///
/// Malformed quotes, empty redirection targets, unclosed heredocs, or excessive nesting fail
/// closed by returning an empty vector.
pub(super) fn split_shell_segments_detailed(cmd: &str) -> Vec<ParsedSegment> {
    let mut segments: Vec<ParsedSegment> = Vec::new();
    let mut cur_seg: Vec<String> = Vec::new();
    let mut cur_substs: Vec<String> = Vec::new();
    let mut cur_backtick = false;
    let mut cur_tok = String::new();
    let mut has_tok = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut pending_heredocs: Vec<(String, bool)> = Vec::new();

    let mut chars = cmd.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur_tok.push(ch);
                has_tok = true;
            }
            continue;
        }

        if in_double {
            if ch == '"' {
                in_double = false;
            } else if ch == '\\' {
                if matches!(chars.peek(), Some('"' | '\\' | '$' | '`')) {
                    let Some(escaped) = chars.next() else {
                        return Vec::new();
                    };
                    cur_tok.push(escaped);
                } else {
                    cur_tok.push('\\');
                }
                has_tok = true;
            } else if ch == '$' && chars.peek() == Some(&'(') {
                chars.next();
                let mut sub = String::new();
                if !consume_cmd_subst(&mut chars, &mut sub, 1, &mut cur_substs, &mut cur_backtick) {
                    return Vec::new();
                }
                cur_tok.push_str("$(");
                cur_tok.push_str(&sub);
                sub.pop();
                cur_substs.push(sub);
                has_tok = true;
            } else if ch == '`' {
                cur_backtick = true;
                cur_tok.push('`');
                has_tok = true;
            } else {
                cur_tok.push(ch);
                has_tok = true;
            }
            continue;
        }

        match ch {
            '\'' => {
                in_single = true;
                has_tok = true;
            }
            '"' => {
                in_double = true;
                has_tok = true;
            }
            '\\' => {
                if let Some(next) = chars.next() {
                    cur_tok.push(next);
                } else {
                    cur_tok.push('\\');
                }
                has_tok = true;
            }
            '$' if chars.peek() == Some(&'(') => {
                chars.next();
                let mut sub = String::new();
                if !consume_cmd_subst(&mut chars, &mut sub, 1, &mut cur_substs, &mut cur_backtick) {
                    return Vec::new();
                }
                cur_tok.push_str("$(");
                cur_tok.push_str(&sub);
                sub.pop();
                cur_substs.push(sub);
                has_tok = true;
            }
            '`' => {
                cur_backtick = true;
                cur_tok.push('`');
                has_tok = true;
            }
            '<' => {
                flush_redir_prefix_tok(&mut has_tok, &mut cur_tok, &mut cur_seg);
                if chars.peek() == Some(&'<') {
                    chars.next();
                    if chars.peek() == Some(&'<') {
                        chars.next();
                        if !consume_redirection_target(
                            &mut chars,
                            0,
                            None,
                            &mut cur_substs,
                            &mut cur_backtick,
                        ) {
                            return Vec::new();
                        }
                    } else {
                        let Some(hd) = read_heredoc_delim(&mut chars) else {
                            return Vec::new();
                        };
                        pending_heredocs.push(hd);
                    }
                } else {
                    if matches!(chars.peek(), Some('&' | '>')) {
                        chars.next();
                    }
                    if !consume_redirection_target(
                        &mut chars,
                        0,
                        None,
                        &mut cur_substs,
                        &mut cur_backtick,
                    ) {
                        return Vec::new();
                    }
                }
            }
            '>' => {
                flush_redir_prefix_tok(&mut has_tok, &mut cur_tok, &mut cur_seg);
                if matches!(chars.peek(), Some('>' | '|' | '&')) {
                    chars.next();
                }
                if !consume_redirection_target(
                    &mut chars,
                    0,
                    None,
                    &mut cur_substs,
                    &mut cur_backtick,
                ) {
                    return Vec::new();
                }
            }
            '&' if chars.peek() == Some(&'>') => {
                if has_tok {
                    cur_seg.push(std::mem::take(&mut cur_tok));
                    has_tok = false;
                }
                chars.next();
                if chars.peek() == Some(&'>') {
                    chars.next();
                }
                if !consume_redirection_target(
                    &mut chars,
                    0,
                    None,
                    &mut cur_substs,
                    &mut cur_backtick,
                ) {
                    return Vec::new();
                }
            }
            '\n' => {
                if has_tok {
                    cur_seg.push(std::mem::take(&mut cur_tok));
                    has_tok = false;
                }
                push_segment_if_nonempty(
                    &mut segments,
                    &mut cur_seg,
                    &mut cur_substs,
                    &mut cur_backtick,
                );
                if !pending_heredocs.is_empty()
                    && !drain_pending_heredocs(&mut chars, &mut pending_heredocs)
                {
                    return Vec::new();
                }
            }
            ';' | '\r' | '|' | '&' => {
                if has_tok {
                    cur_seg.push(std::mem::take(&mut cur_tok));
                    has_tok = false;
                }
                push_segment_if_nonempty(
                    &mut segments,
                    &mut cur_seg,
                    &mut cur_substs,
                    &mut cur_backtick,
                );
            }
            '(' | ')' => {
                if has_tok {
                    cur_seg.push(std::mem::take(&mut cur_tok));
                    has_tok = false;
                }
            }
            c if c.is_ascii_whitespace() => {
                if has_tok {
                    cur_seg.push(std::mem::take(&mut cur_tok));
                    has_tok = false;
                }
            }
            _ => {
                cur_tok.push(ch);
                has_tok = true;
            }
        }
    }

    if in_single || in_double || !pending_heredocs.is_empty() {
        return Vec::new();
    }
    if has_tok {
        cur_seg.push(cur_tok);
    }
    push_segment_if_nonempty(
        &mut segments,
        &mut cur_seg,
        &mut cur_substs,
        &mut cur_backtick,
    );
    segments
}

#[cfg(test)]
pub(crate) fn split_shell_segments(cmd: &str) -> Vec<Vec<String>> {
    split_shell_segments_detailed(cmd)
        .into_iter()
        .filter(|s| !s.tokens.is_empty())
        .map(|s| s.tokens)
        .collect()
}
