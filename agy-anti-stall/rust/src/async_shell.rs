//! Quote-, redirection-, heredoc-, comment-, and bounded command-substitution-aware shell segmenter
//! for verifying active `orca orchestration send`/`reply` dispatches and post-handoff bookkeeping.

use std::{iter::Peekable, str::Chars};

use super::async_heredoc::{
    PendingHeredoc, drain_sub_heredocs, drain_top_heredocs, read_heredoc_delim,
};

pub(crate) const MAX_CMD_SUBST_DEPTH: usize = 8;

/// A parsed shell command segment capturing tokens alongside all active (non-single-quoted)
/// command substitutions, unquoted/double-quoted backtick presence, and file-write redirections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ParsedSegment {
    pub tokens: Vec<String>,
    pub cmd_substs: Vec<String>,
    pub has_unquoted_backtick: bool,
    pub has_file_write_redir: bool,
}

/// Platform-aware null-device check (`"/dev/null"` on all OSes; case-insensitive `"nul"` on Windows).
pub(crate) fn is_blackhole_redir_target_for_os(target: &str, is_windows: bool) -> bool {
    target == "/dev/null" || (is_windows && target.eq_ignore_ascii_case("nul"))
}

fn is_blackhole_redir_target(target: &str) -> bool {
    is_blackhole_redir_target_for_os(target, cfg!(windows))
}

fn is_fd_dup_or_close_target(target: &str) -> bool {
    target == "-"
        || (!target.is_empty() && target.bytes().all(|b| b.is_ascii_digit()))
        || target
            .strip_suffix('-')
            .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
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

fn push_opt_ch(dst: &mut Option<&mut String>, ch: char) {
    if let Some(out) = dst.as_deref_mut() {
        out.push(ch);
    }
}

fn push_opt_str(dst: &mut Option<&mut String>, s: &str) {
    if let Some(out) = dst.as_deref_mut() {
        out.push_str(s);
    }
}

fn consume_redirection_target(
    chars: &mut Peekable<Chars<'_>>,
    subst_depth: usize,
    mut raw_out: Option<&mut String>,
    cmd_substs: &mut Vec<String>,
    has_backtick: &mut bool,
) -> Option<String> {
    if subst_depth > MAX_CMD_SUBST_DEPTH {
        return None;
    }
    while matches!(chars.peek(), Some(' ' | '\t')) {
        chars.next();
    }
    if chars.peek() == Some(&'#') {
        return None;
    }
    push_opt_ch(&mut raw_out, ' ');
    let mut buf = String::new();
    let mut in_s = false;
    let mut in_d = false;
    while let Some(&ch) = chars.peek() {
        if in_s {
            chars.next();
            push_opt_ch(&mut raw_out, ch);
            if ch == '\'' {
                in_s = false;
            } else {
                buf.push(ch);
            }
        } else if in_d {
            chars.next();
            if ch == '"' {
                in_d = false;
                push_opt_ch(&mut raw_out, '"');
            } else if ch == '\\' {
                if matches!(chars.peek(), Some('"' | '\\' | '$' | '`')) {
                    let esc = chars.next()?;
                    buf.push(esc);
                    push_opt_ch(&mut raw_out, '\\');
                    push_opt_ch(&mut raw_out, esc);
                } else {
                    buf.push('\\');
                    push_opt_ch(&mut raw_out, '\\');
                }
            } else if ch == '$' && chars.peek() == Some(&'(') {
                chars.next();
                let mut sub = String::new();
                if !consume_cmd_subst(chars, &mut sub, subst_depth + 1, cmd_substs, has_backtick) {
                    return None;
                }
                buf.push_str("$(");
                buf.push_str(&sub);
                push_opt_str(&mut raw_out, "$(");
                push_opt_str(&mut raw_out, &sub);
                sub.pop();
                cmd_substs.push(sub);
            } else if ch == '`' {
                *has_backtick = true;
                buf.push('`');
                push_opt_ch(&mut raw_out, '`');
            } else {
                buf.push(ch);
                push_opt_ch(&mut raw_out, ch);
            }
        } else {
            if ch.is_ascii_whitespace() || matches!(ch, ';' | '|' | '&' | '<' | '>' | '(' | ')') {
                break;
            }
            chars.next();
            match ch {
                '\'' => {
                    in_s = true;
                    push_opt_ch(&mut raw_out, '\'');
                }
                '"' => {
                    in_d = true;
                    push_opt_ch(&mut raw_out, '"');
                }
                '\\' => {
                    let esc = chars.next()?;
                    buf.push(esc);
                    push_opt_ch(&mut raw_out, '\\');
                    push_opt_ch(&mut raw_out, esc);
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
                        return None;
                    }
                    buf.push_str("$(");
                    buf.push_str(&sub);
                    push_opt_str(&mut raw_out, "$(");
                    push_opt_str(&mut raw_out, &sub);
                    sub.pop();
                    cmd_substs.push(sub);
                }
                '`' => {
                    *has_backtick = true;
                    buf.push('`');
                    push_opt_ch(&mut raw_out, '`');
                }
                _ => {
                    buf.push(ch);
                    push_opt_ch(&mut raw_out, ch);
                }
            }
        }
    }
    (!in_s && !in_d && !buf.is_empty()).then_some(buf)
}

pub(super) fn consume_cmd_subst(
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
    let mut at_word_start = true;
    let mut sub_heredocs: Vec<PendingHeredoc> = Vec::new();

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
                at_word_start = false;
                out.push(ch);
            }
            '"' => {
                sub_d = true;
                at_word_start = false;
                out.push(ch);
            }
            '\\' => {
                let Some(esc) = chars.next() else {
                    return false;
                };
                out.push('\\');
                out.push(esc);
                at_word_start = false;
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
                at_word_start = false;
            }
            '`' => {
                *has_backtick = true;
                at_word_start = false;
                out.push('`');
            }
            '#' if at_word_start => {
                while chars.peek().is_some_and(|&c| c != '\n') {
                    chars.next();
                }
            }
            '<' => {
                out.push('<');
                if chars.peek() == Some(&'<') {
                    chars.next();
                    out.push('<');
                    if chars.peek() == Some(&'<') {
                        chars.next();
                        out.push('<');
                        if consume_redirection_target(
                            chars,
                            subst_depth,
                            Some(out),
                            cmd_substs,
                            has_backtick,
                        )
                        .is_none()
                        {
                            return false;
                        }
                    } else {
                        // `owner_seg_idx = 0` is a placeholder; `drain_sub_heredocs` never indexes
                        // top-level `segments`, and omitting delim/body from `out` keeps nested
                        // bookkeeping heredocs fail-closed while preserving `send` body heredocs.
                        let Some(hd) = read_heredoc_delim(chars, 0) else {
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
                    if consume_redirection_target(
                        chars,
                        subst_depth,
                        Some(out),
                        cmd_substs,
                        has_backtick,
                    )
                    .is_none()
                    {
                        return false;
                    }
                }
                at_word_start = true;
            }
            '>' => {
                out.push('>');
                if matches!(chars.peek(), Some('>' | '|' | '&'))
                    && let Some(op) = chars.next()
                {
                    out.push(op);
                }
                if consume_redirection_target(
                    chars,
                    subst_depth,
                    Some(out),
                    cmd_substs,
                    has_backtick,
                )
                .is_none()
                {
                    return false;
                }
                at_word_start = true;
            }
            '&' if chars.peek() == Some(&'>') => {
                chars.next();
                out.push_str("&>");
                if chars.peek() == Some(&'>') {
                    chars.next();
                    out.push('>');
                }
                if consume_redirection_target(
                    chars,
                    subst_depth,
                    Some(out),
                    cmd_substs,
                    has_backtick,
                )
                .is_none()
                {
                    return false;
                }
                at_word_start = true;
            }
            '\n' => {
                out.push('\n');
                at_word_start = true;
                if !sub_heredocs.is_empty()
                    && !drain_sub_heredocs(
                        chars,
                        &mut sub_heredocs,
                        subst_depth,
                        cmd_substs,
                        has_backtick,
                    )
                {
                    return false;
                }
            }
            '(' => {
                paren_depth += 1;
                out.push('(');
                at_word_start = true;
            }
            ')' => {
                paren_depth -= 1;
                out.push(')');
                if paren_depth == 0 {
                    return sub_heredocs.is_empty();
                }
                at_word_start = true;
            }
            ';' | '|' | '&' => {
                out.push(ch);
                at_word_start = true;
            }
            c if c.is_ascii_whitespace() => {
                out.push(ch);
                at_word_start = true;
            }
            _ => {
                out.push(ch);
                at_word_start = false;
            }
        }
    }
    false
}

fn push_segment_if_nonempty(
    segments: &mut Vec<ParsedSegment>,
    cur_seg: &mut Vec<String>,
    cur_substs: &mut Vec<String>,
    cur_backtick: &mut bool,
    cur_write_redir: &mut bool,
    cur_has_heredoc: &mut bool,
) {
    if !cur_seg.is_empty()
        || !cur_substs.is_empty()
        || *cur_backtick
        || *cur_write_redir
        || *cur_has_heredoc
    {
        let _ = std::mem::take(cur_has_heredoc);
        segments.push(ParsedSegment {
            tokens: std::mem::take(cur_seg),
            cmd_substs: std::mem::take(cur_substs),
            has_unquoted_backtick: std::mem::take(cur_backtick),
            has_file_write_redir: std::mem::take(cur_write_redir),
        });
    }
}

/// Quote- and escape-aware shell segmenter that handles IO redirections, heredocs, word-initial
/// comments, and bounded command substitutions while capturing active `$(...)`, backticks, and
/// non-blackhole file-write redirections per segment.
///
/// Malformed quotes, empty redirection targets, unclosed heredocs, or excessive nesting fail
/// closed by returning an empty vector.
pub(super) fn split_shell_segments_detailed(cmd: &str) -> Vec<ParsedSegment> {
    let mut segments: Vec<ParsedSegment> = Vec::new();
    let mut cur_seg: Vec<String> = Vec::new();
    let mut cur_substs: Vec<String> = Vec::new();
    let mut cur_backtick = false;
    let mut cur_write_redir = false;
    let mut cur_has_heredoc = false;
    let mut cur_tok = String::new();
    let mut has_tok = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut pending_heredocs: Vec<PendingHeredoc> = Vec::new();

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
            '#' if !has_tok => {
                while chars.peek().is_some_and(|&c| c != '\n') {
                    chars.next();
                }
            }
            '<' => {
                flush_redir_prefix_tok(&mut has_tok, &mut cur_tok, &mut cur_seg);
                if chars.peek() == Some(&'<') {
                    chars.next();
                    if chars.peek() == Some(&'<') {
                        chars.next();
                        if consume_redirection_target(
                            &mut chars,
                            0,
                            None,
                            &mut cur_substs,
                            &mut cur_backtick,
                        )
                        .is_none()
                        {
                            return Vec::new();
                        }
                    } else {
                        let Some(hd) = read_heredoc_delim(&mut chars, segments.len()) else {
                            return Vec::new();
                        };
                        pending_heredocs.push(hd);
                        cur_has_heredoc = true;
                    }
                } else {
                    let op = if matches!(chars.peek(), Some('&' | '>')) {
                        chars.next()
                    } else {
                        None
                    };
                    let Some(target) = consume_redirection_target(
                        &mut chars,
                        0,
                        None,
                        &mut cur_substs,
                        &mut cur_backtick,
                    ) else {
                        return Vec::new();
                    };
                    if op == Some('>') && !is_blackhole_redir_target(&target) {
                        cur_write_redir = true;
                    }
                }
            }
            '>' => {
                flush_redir_prefix_tok(&mut has_tok, &mut cur_tok, &mut cur_seg);
                let op = if matches!(chars.peek(), Some('>' | '|' | '&')) {
                    chars.next()
                } else {
                    None
                };
                let Some(target) = consume_redirection_target(
                    &mut chars,
                    0,
                    None,
                    &mut cur_substs,
                    &mut cur_backtick,
                ) else {
                    return Vec::new();
                };
                let writes_file = if op == Some('&') {
                    !is_fd_dup_or_close_target(&target) && !is_blackhole_redir_target(&target)
                } else {
                    !is_blackhole_redir_target(&target)
                };
                if writes_file {
                    cur_write_redir = true;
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
                let Some(target) = consume_redirection_target(
                    &mut chars,
                    0,
                    None,
                    &mut cur_substs,
                    &mut cur_backtick,
                ) else {
                    return Vec::new();
                };
                if !is_blackhole_redir_target(&target) {
                    cur_write_redir = true;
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
                    &mut cur_write_redir,
                    &mut cur_has_heredoc,
                );
                if !pending_heredocs.is_empty()
                    && !drain_top_heredocs(&mut chars, &mut pending_heredocs, &mut segments)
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
                    &mut cur_write_redir,
                    &mut cur_has_heredoc,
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
        &mut cur_write_redir,
        &mut cur_has_heredoc,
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
