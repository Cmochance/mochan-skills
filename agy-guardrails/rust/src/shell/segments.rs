//! Top-level shell command segmentation, heredoc body consumption, subshell/case scoping,
//! and command substitution extraction.

use super::{
    COMPOUND_PREFIX_KEYWORDS, QuoteState, has_closing_double_bracket, is_cmd_start_prefix,
    is_line_continuation, read_shell_word, scan_arith_sub, scan_backtick, scan_command_sub,
    skip_spaces, slice_eq,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Connector {
    Start,
    Seq,
    And,
    Or,
    Pipe,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShellSegment {
    pub text: String,
    pub connector: Connector,
    pub opens: usize,
    pub closes: usize,
    pub in_pipe: bool,
    pub substitutions: Vec<String>,
    pub heredocs: Vec<String>,
    pub heredoc_quoted: Vec<bool>,
}

#[derive(Debug, Clone)]
pub(super) struct PendingHeredoc {
    pub delimiter: String,
    pub strip_tabs: bool,
    pub quoted: bool,
    pub owner_seg_idx: Option<usize>,
}

pub(super) fn parse_heredoc_spec(chars: &[char], start: usize) -> (Option<PendingHeredoc>, usize) {
    let mut j = start;
    let strip_tabs = chars.get(j) == Some(&'-');
    if strip_tabs {
        j += 1;
    }
    j = skip_spaces(chars, j);
    let raw_start = j;
    let (word, end_j) = read_shell_word(chars, j);
    let Some(delim) = word.filter(|w| !w.is_empty()) else {
        return (None, end_j);
    };
    let quoted = chars[raw_start..end_j]
        .iter()
        .any(|c| matches!(c, '\'' | '"' | '\\'));
    (
        Some(PendingHeredoc {
            delimiter: delim,
            strip_tabs,
            quoted,
            owner_seg_idx: None,
        }),
        end_j,
    )
}

/// Extract command substitutions (including multiline `$(...)` and backticks) from the full
/// accumulated body of an unquoted heredoc, skipping escaped `\$` / `` \` ``.
fn extract_heredoc_substs(body: &[char], substs: &mut Vec<String>) {
    let n = body.len();
    let mut i = 0usize;
    while i < n {
        let ch = body[i];
        if ch == '\\' && i + 1 < n && matches!(body[i + 1], '$' | '`' | '\\') {
            i += 2;
            continue;
        }
        if slice_eq(body, i, &['$', '(', '('])
            && let Some(end_j) = scan_arith_sub(body, i + 3, Some(substs))
        {
            i = end_j;
            continue;
        }
        if slice_eq(body, i, &['$', '(']) {
            let (inner, end_j) = scan_command_sub(body, i + 2);
            if !inner.trim().is_empty() {
                substs.push(inner);
            }
            i = end_j;
            continue;
        }
        if ch == '`' {
            let (inner, end_j) = scan_backtick(body, i + 1, false);
            if !inner.trim().is_empty() {
                substs.push(inner);
            }
            i = end_j;
            continue;
        }
        i += 1;
    }
}

/// Consume all pending heredoc bodies starting after `\n`, preventing unmatched quotes inside
/// heredocs from desynchronizing subsequent commands, and extracting multiline substitutions
/// from unquoted heredocs when `substs` is `Some`.
pub(super) fn consume_heredocs(
    chars: &[char],
    mut i: usize,
    pending: &mut Vec<PendingHeredoc>,
    mut substs: Option<&mut Vec<String>>,
) -> usize {
    let n = chars.len();
    for spec in pending.drain(..) {
        let mut body_lines: Vec<String> = Vec::new();
        while i < n {
            let line_start = i;
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            let mut line_end = i;
            if line_end > line_start && chars[line_end - 1] == '\r' {
                line_end -= 1;
            }
            if i < n && chars[i] == '\n' {
                i += 1;
            }
            let mut body_slice = &chars[line_start..line_end];
            if spec.strip_tabs {
                while body_slice.first() == Some(&'\t') {
                    body_slice = &body_slice[1..];
                }
            }
            let line_str: String = body_slice.iter().collect();
            if line_str == spec.delimiter {
                break;
            }
            if !spec.quoted && substs.is_some() {
                body_lines.push(line_str);
            }
        }
        if !spec.quoted
            && !body_lines.is_empty()
            && let Some(out) = substs.as_deref_mut()
        {
            let full: Vec<char> = body_lines.join("\n").chars().collect();
            extract_heredoc_substs(&full, out);
        }
    }
    i
}

/// Consume all pending heredoc bodies starting after `\n`, attaching each full body to its owning
/// `ShellSegment::heredocs` and extracting command substitutions into that segment's
/// `substitutions` only when the heredoc delimiter was unquoted.
fn consume_heredocs_for_segments(
    chars: &[char],
    mut i: usize,
    pending: &mut Vec<PendingHeredoc>,
    out: &mut [ShellSegment],
) -> usize {
    let n = chars.len();
    for spec in pending.drain(..) {
        let mut body_lines: Vec<String> = Vec::new();
        while i < n {
            let line_start = i;
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            let mut line_end = i;
            if line_end > line_start && chars[line_end - 1] == '\r' {
                line_end -= 1;
            }
            if i < n && chars[i] == '\n' {
                i += 1;
            }
            let mut body_slice = &chars[line_start..line_end];
            if spec.strip_tabs {
                while body_slice.first() == Some(&'\t') {
                    body_slice = &body_slice[1..];
                }
            }
            let line_str: String = body_slice.iter().collect();
            if line_str == spec.delimiter {
                break;
            }
            body_lines.push(line_str);
        }
        let owner_idx = spec.owner_seg_idx.or_else(|| out.len().checked_sub(1));
        if let Some(idx) = owner_idx
            && let Some(seg) = out.get_mut(idx)
        {
            let body = body_lines.join("\n");
            if !spec.quoted && !body.is_empty() {
                let full: Vec<char> = body.chars().collect();
                extract_heredoc_substs(&full, &mut seg.substitutions);
            }
            seg.heredocs.push(body);
            seg.heredoc_quoted.push(spec.quoted);
        }
    }
    i
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrevRedirOp {
    None,
    Lt,
    Gt,
    GtAmp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScopeKind {
    Subshell,
    CaseExpectIn,
    CasePattern,
    CaseBody,
}

fn finish_scope_word(word_buf: &mut String, at_cmd_pos: bool, scope_stack: &mut Vec<ScopeKind>) {
    if word_buf.is_empty() {
        return;
    }
    match word_buf.as_str() {
        "case" if at_cmd_pos => scope_stack.push(ScopeKind::CaseExpectIn),
        "in" if scope_stack.last() == Some(&ScopeKind::CaseExpectIn) => {
            if let Some(top) = scope_stack.last_mut() {
                *top = ScopeKind::CasePattern;
            }
        }
        "esac"
            if matches!(
                scope_stack.last(),
                Some(ScopeKind::CaseExpectIn | ScopeKind::CasePattern | ScopeKind::CaseBody)
            ) =>
        {
            scope_stack.pop();
        }
        _ => {}
    }
    word_buf.clear();
}

/// Split a shell command into top-level `ShellSegment`s with subshell paren counts, connector types,
/// pipeline flags, and extracted command substitutions (`$(...)` / `` `...` `` / `<(...)`).
pub(crate) fn split_segments(cmd: &str) -> Vec<ShellSegment> {
    let chars: Vec<char> = cmd.chars().collect();
    let n = chars.len();
    let mut out: Vec<ShellSegment> = Vec::new();
    let mut cur: Vec<char> = Vec::new();
    let mut cur_substs: Vec<String> = Vec::new();
    let mut cur_opens = 0usize;
    let mut cur_closes = 0usize;
    let mut scope_stack: Vec<ScopeKind> = Vec::new();
    let mut word_buf = String::new();
    let mut at_cmd_pos = true;
    let mut next_connector = Connector::Start;
    let mut q = QuoteState::default();
    let mut bracket_depth = 0usize;
    let mut at_word_start = true;
    let mut prev_op = PrevRedirOp::None;
    let mut pending_heredocs: Vec<PendingHeredoc> = Vec::new();
    let mut i = 0usize;

    let flush = |out: &mut Vec<ShellSegment>,
                 cur: &mut Vec<char>,
                 cur_substs: &mut Vec<String>,
                 cur_opens: &mut usize,
                 cur_closes: &mut usize,
                 pending_heredocs: &mut [PendingHeredoc],
                 conn: Connector,
                 ends_in_pipe: bool| {
        let text: String = cur.iter().collect();
        cur.clear();
        let has_content = !text.trim().is_empty() || !cur_substs.is_empty();
        if has_content {
            out.push(ShellSegment {
                text,
                connector: conn,
                opens: std::mem::take(cur_opens),
                closes: std::mem::take(cur_closes),
                in_pipe: conn == Connector::Pipe || ends_in_pipe,
                substitutions: std::mem::take(cur_substs),
                heredocs: Vec::new(),
                heredoc_quoted: Vec::new(),
            });
            let seg_idx = out.len() - 1;
            for hd in pending_heredocs.iter_mut() {
                if hd.owner_seg_idx.is_none() {
                    hd.owner_seg_idx = Some(seg_idx);
                }
            }
        } else if *cur_closes > 0
            && let Some(prev) = out.last_mut()
        {
            prev.closes += std::mem::take(cur_closes);
        }
    };

    while i < n {
        if !q.is_quoted()
            && let Some(next_i) = is_line_continuation(&chars, i)
        {
            i = next_i;
            continue;
        }
        if let Some(next_i) = q.step(&chars, i, Some(&mut cur)) {
            word_buf.clear();
            at_word_start = false;
            at_cmd_pos = false;
            prev_op = PrevRedirOp::None;
            i = next_i;
            continue;
        }
        let ch = chars[i];

        // Atomic `$(( ... ))` arithmetic expansion (works identically both unquoted and in `"..."`).
        if slice_eq(&chars, i, &['$', '(', '('])
            && let Some(end_j) = scan_arith_sub(&chars, i + 3, Some(&mut cur_substs))
        {
            cur.extend(&chars[i..end_j]);
            word_buf.clear();
            at_word_start = false;
            at_cmd_pos = false;
            prev_op = PrevRedirOp::None;
            i = end_j;
            continue;
        }
        if slice_eq(&chars, i, &['$', '(']) {
            let (body, end_j) = scan_command_sub(&chars, i + 2);
            if !body.trim().is_empty() {
                cur_substs.push(body);
            }
            cur.extend(&chars[i..end_j]);
            word_buf.clear();
            at_word_start = false;
            at_cmd_pos = false;
            prev_op = PrevRedirOp::None;
            i = end_j;
            continue;
        }
        if ch == '`' {
            let (body, end_j) = scan_backtick(&chars, i + 1, q.in_double);
            if !body.trim().is_empty() {
                cur_substs.push(body);
            }
            cur.extend(&chars[i..end_j]);
            word_buf.clear();
            at_word_start = false;
            at_cmd_pos = false;
            prev_op = PrevRedirOp::None;
            i = end_j;
            continue;
        }

        // Unquoted state only below.
        // Comments `# ... \n` must be handled before `bracket_depth` so `# ]]` inside multiline
        // `[[ ... ]]` cannot terminate bracket mode early.
        if ch == '#' && at_word_start {
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }

        // Process substitution `<(` / `>(` — inspect body even inside `[[ ... ]]`.
        if slice_eq(&chars, i, &['<', '(']) || slice_eq(&chars, i, &['>', '(']) {
            let (body, end_j) = scan_command_sub(&chars, i + 2);
            if !body.trim().is_empty() {
                cur_substs.push(body);
            }
            cur.extend(&chars[i..end_j]);
            word_buf.clear();
            at_word_start = false;
            at_cmd_pos = false;
            prev_op = PrevRedirOp::None;
            i = end_j;
            continue;
        }

        if bracket_depth == 0
            && is_cmd_start_prefix(&cur)
            && slice_eq(&chars, i, &['[', '['])
            && i + 2 < n
            && chars[i + 2].is_whitespace()
            && has_closing_double_bracket(&chars, i + 2)
        {
            bracket_depth = 1;
            cur.extend(['[', '[']);
            word_buf.clear();
            at_word_start = false;
            at_cmd_pos = false;
            prev_op = PrevRedirOp::None;
            i += 2;
            continue;
        }
        if bracket_depth > 0 && slice_eq(&chars, i, &[']', ']']) {
            bracket_depth = 0;
            cur.extend([']', ']']);
            word_buf.clear();
            at_word_start = false;
            prev_op = PrevRedirOp::None;
            i += 2;
            continue;
        }
        if bracket_depth > 0 {
            cur.push(ch);
            at_word_start = ch.is_whitespace();
            prev_op = PrevRedirOp::None;
            i += 1;
            continue;
        }

        // Heredoc opener `<<` / `<<-` (exclude `<<<`)
        if slice_eq(&chars, i, &['<', '<']) && !slice_eq(&chars, i, &['<', '<', '<']) {
            finish_scope_word(&mut word_buf, at_cmd_pos, &mut scope_stack);
            let (spec, end_j) = parse_heredoc_spec(&chars, i + 2);
            if let Some(s) = spec {
                pending_heredocs.push(s);
            }
            cur.extend(&chars[i..end_j]);
            at_word_start = false;
            at_cmd_pos = false;
            prev_op = PrevRedirOp::None;
            i = end_j;
            continue;
        }

        // Subshell grouping `(` / `)` vs `case ... in (pat)` pattern arm.
        if ch == '(' {
            finish_scope_word(&mut word_buf, at_cmd_pos, &mut scope_stack);
            if scope_stack.last() == Some(&ScopeKind::CasePattern) {
                at_word_start = true;
                prev_op = PrevRedirOp::None;
                i += 1;
                continue;
            }
            if is_cmd_start_prefix(&cur) {
                cur_opens += 1;
                scope_stack.push(ScopeKind::Subshell);
                at_word_start = true;
                at_cmd_pos = true;
                prev_op = PrevRedirOp::None;
                i += 1;
                continue;
            }
        }
        if ch == ')' {
            finish_scope_word(&mut word_buf, at_cmd_pos, &mut scope_stack);
            match scope_stack.last().copied() {
                Some(ScopeKind::CasePattern) => {
                    if let Some(top) = scope_stack.last_mut() {
                        *top = ScopeKind::CaseBody;
                    }
                    flush(
                        &mut out,
                        &mut cur,
                        &mut cur_substs,
                        &mut cur_opens,
                        &mut cur_closes,
                        &mut pending_heredocs,
                        next_connector,
                        false,
                    );
                    next_connector = Connector::Seq;
                }
                Some(ScopeKind::Subshell) => {
                    scope_stack.pop();
                    cur_closes += 1;
                    // Flush immediately on subshell close so any trailing redirection after `)`
                    // (e.g. `(cd /tmp && echo '{}') > .eslintrc.json`) executes in parent scope.
                    flush(
                        &mut out,
                        &mut cur,
                        &mut cur_substs,
                        &mut cur_opens,
                        &mut cur_closes,
                        &mut pending_heredocs,
                        next_connector,
                        false,
                    );
                    next_connector = Connector::Seq;
                }
                _ => {
                    flush(
                        &mut out,
                        &mut cur,
                        &mut cur_substs,
                        &mut cur_opens,
                        &mut cur_closes,
                        &mut pending_heredocs,
                        next_connector,
                        false,
                    );
                    next_connector = Connector::Seq;
                }
            }
            at_word_start = true;
            at_cmd_pos = true;
            prev_op = PrevRedirOp::None;
            i += 1;
            continue;
        }

        if ch == '\n' {
            finish_scope_word(&mut word_buf, at_cmd_pos, &mut scope_stack);
            flush(
                &mut out,
                &mut cur,
                &mut cur_substs,
                &mut cur_opens,
                &mut cur_closes,
                &mut pending_heredocs,
                next_connector,
                false,
            );
            if !pending_heredocs.is_empty() {
                i = consume_heredocs_for_segments(&chars, i + 1, &mut pending_heredocs, &mut out);
            } else {
                i += 1;
            }
            next_connector = Connector::Seq;
            at_word_start = true;
            at_cmd_pos = true;
            prev_op = PrevRedirOp::None;
            continue;
        }
        if ch == ';' {
            finish_scope_word(&mut word_buf, at_cmd_pos, &mut scope_stack);
            if slice_eq(&chars, i, &[';', ';']) || slice_eq(&chars, i, &[';', '&']) {
                if scope_stack.last() == Some(&ScopeKind::CaseBody)
                    && let Some(top) = scope_stack.last_mut()
                {
                    *top = ScopeKind::CasePattern;
                }
                i += if slice_eq(&chars, i, &[';', ';', '&']) {
                    3
                } else {
                    2
                };
            } else {
                i += 1;
            }
            flush(
                &mut out,
                &mut cur,
                &mut cur_substs,
                &mut cur_opens,
                &mut cur_closes,
                &mut pending_heredocs,
                next_connector,
                false,
            );
            next_connector = Connector::Seq;
            at_word_start = true;
            at_cmd_pos = true;
            prev_op = PrevRedirOp::None;
            continue;
        }
        if ch == '&' {
            finish_scope_word(&mut word_buf, at_cmd_pos, &mut scope_stack);
            if slice_eq(&chars, i, &['&', '&']) {
                flush(
                    &mut out,
                    &mut cur,
                    &mut cur_substs,
                    &mut cur_opens,
                    &mut cur_closes,
                    &mut pending_heredocs,
                    next_connector,
                    false,
                );
                next_connector = Connector::And;
                at_word_start = true;
                at_cmd_pos = true;
                prev_op = PrevRedirOp::None;
                i += 2;
                continue;
            }
            // Keep `&>` / `&>>` / `&>|` and unescaped `>&` / `>>&` / `<&` redirections intact.
            if chars.get(i + 1) == Some(&'>')
                || matches!(prev_op, PrevRedirOp::Gt | PrevRedirOp::Lt)
            {
                cur.push(ch);
                at_word_start = false;
                at_cmd_pos = false;
                prev_op = if prev_op == PrevRedirOp::Gt {
                    PrevRedirOp::GtAmp
                } else {
                    PrevRedirOp::None
                };
                i += 1;
                continue;
            }
            flush(
                &mut out,
                &mut cur,
                &mut cur_substs,
                &mut cur_opens,
                &mut cur_closes,
                &mut pending_heredocs,
                next_connector,
                false,
            );
            next_connector = Connector::Seq;
            at_word_start = true;
            at_cmd_pos = true;
            prev_op = PrevRedirOp::None;
            i += 1;
            continue;
        }
        if ch == '|' {
            finish_scope_word(&mut word_buf, at_cmd_pos, &mut scope_stack);
            // Preserve unescaped `>|`, `&>|`, `>&|`, `>>&|` noclobber redirections.
            if matches!(prev_op, PrevRedirOp::Gt | PrevRedirOp::GtAmp) {
                cur.push(ch);
                at_word_start = false;
                at_cmd_pos = false;
                prev_op = PrevRedirOp::None;
                i += 1;
                continue;
            }
            let is_or = slice_eq(&chars, i, &['|', '|']);
            flush(
                &mut out,
                &mut cur,
                &mut cur_substs,
                &mut cur_opens,
                &mut cur_closes,
                &mut pending_heredocs,
                next_connector,
                !is_or,
            );
            next_connector = if is_or {
                Connector::Or
            } else {
                Connector::Pipe
            };
            at_word_start = true;
            at_cmd_pos = true;
            prev_op = PrevRedirOp::None;
            i += if is_or { 2 } else { 1 };
            continue;
        }

        if ch.is_whitespace() {
            let was_cmd_kw = COMPOUND_PREFIX_KEYWORDS.contains(&word_buf.as_str())
                || word_buf.as_str() == "time";
            finish_scope_word(&mut word_buf, at_cmd_pos, &mut scope_stack);
            if !was_cmd_kw && !cur.iter().all(|c| c.is_whitespace()) {
                at_cmd_pos = false;
            }
            at_word_start = true;
            prev_op = PrevRedirOp::None;
        } else {
            if ch.is_ascii_alphabetic() {
                if at_word_start || !word_buf.is_empty() {
                    word_buf.push(ch);
                }
            } else {
                word_buf.clear();
            }
            // Only whitespace sets `at_word_start`; `{` and `}` do NOT (prevents `${#x}` comment bug).
            at_word_start = false;
            prev_op = match ch {
                '<' => PrevRedirOp::Lt,
                '>' => PrevRedirOp::Gt,
                _ => PrevRedirOp::None,
            };
        }
        cur.push(ch);
        i += 1;
    }

    finish_scope_word(&mut word_buf, at_cmd_pos, &mut scope_stack);
    flush(
        &mut out,
        &mut cur,
        &mut cur_substs,
        &mut cur_opens,
        &mut cur_closes,
        &mut pending_heredocs,
        next_connector,
        false,
    );
    if !pending_heredocs.is_empty() {
        let _ = consume_heredocs_for_segments(&chars, i, &mut pending_heredocs, &mut out);
    }
    out
}
