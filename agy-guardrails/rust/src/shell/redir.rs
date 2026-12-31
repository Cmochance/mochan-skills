//! Quote-aware POSIX/bash/zsh redirection extraction for a single command segment.

use super::vars::{RawRedirTarget, read_raw_word};
use super::{
    QuoteState, has_closing_double_bracket, is_cmd_start_prefix, is_line_continuation,
    read_shell_word, scan_arith_sub, scan_backtick, scan_command_sub, skip_spaces, slice_eq,
};

fn strip_trailing_fd(out: &mut Vec<char>) {
    let mut k = out.len();
    while k > 0 && out[k - 1].is_ascii_digit() {
        k -= 1;
    }
    if k < out.len() && (k == 0 || out[k - 1].is_whitespace() || matches!(out[k - 1], '(' | '{')) {
        out.truncate(k);
    }
}

/// Extract unquoted output/read-write redirection targets as quote-preserving `RawRedirTarget`s
/// alongside `(clean_segment_without_redirections, targets, had_any_redir, had_file_input_redir)`.
pub(crate) fn extract_redirections_and_clean_raw_with_flag(
    seg: &str,
) -> (String, Vec<RawRedirTarget>, bool, bool) {
    let chars: Vec<char> = seg.chars().collect();
    let n = chars.len();
    let mut clean: Vec<char> = Vec::with_capacity(n);
    let mut targets: Vec<RawRedirTarget> = Vec::new();
    let mut had_any_redir = false;
    let mut had_file_input_redir = false;
    let mut q = QuoteState::default();
    let mut bracket_depth = 0usize;
    let mut at_word_start = true;
    let mut i = 0usize;

    while i < n {
        if !q.is_quoted()
            && let Some(next_i) = is_line_continuation(&chars, i)
        {
            i = next_i;
            continue;
        }
        if let Some(next_i) = q.step(&chars, i, Some(&mut clean)) {
            at_word_start = false;
            i = next_i;
            continue;
        }
        let ch = chars[i];

        if slice_eq(&chars, i, &['$', '(', '('])
            && let Some(end_j) = scan_arith_sub(&chars, i + 3, None)
        {
            clean.extend(&chars[i..end_j]);
            at_word_start = false;
            i = end_j;
            continue;
        }
        if slice_eq(&chars, i, &['$', '(']) {
            let (_, end_j) = scan_command_sub(&chars, i + 2);
            clean.extend(&chars[i..end_j]);
            at_word_start = false;
            i = end_j;
            continue;
        }
        if ch == '`' {
            let (_, end_j) = scan_backtick(&chars, i + 1, q.in_double);
            clean.extend(&chars[i..end_j]);
            at_word_start = false;
            i = end_j;
            continue;
        }

        // Unquoted state only below.
        if ch == '#' && at_word_start {
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            at_word_start = true;
            continue;
        }
        if bracket_depth == 0
            && is_cmd_start_prefix(&clean)
            && slice_eq(&chars, i, &['[', '['])
            && i + 2 < n
            && chars[i + 2].is_whitespace()
            && has_closing_double_bracket(&chars, i + 2)
        {
            bracket_depth = 1;
            clean.extend(['[', '[']);
            at_word_start = false;
            i += 2;
            continue;
        }
        if bracket_depth > 0 && slice_eq(&chars, i, &[']', ']']) {
            bracket_depth = 0;
            clean.extend([']', ']']);
            at_word_start = false;
            i += 2;
            continue;
        }
        if bracket_depth > 0 {
            clean.push(ch);
            at_word_start = ch.is_whitespace();
            i += 1;
            continue;
        }

        // Combined stdout+stderr file redirect: &>, &>>, &>|, &>!, &>>|, &>>!
        if slice_eq(&chars, i, &['&', '>']) {
            had_any_redir = true;
            let mut j = i + 2;
            let is_append = chars.get(j) == Some(&'>');
            if is_append {
                j += 1;
            }
            if matches!(chars.get(j), Some('|' | '!')) {
                j += 1;
            }
            let (word, end_j) = read_raw_word(&chars, skip_spaces(&chars, j));
            if let Some(w) = word.filter(|w| !w.is_empty()) {
                targets.push(RawRedirTarget {
                    word: w,
                    append: is_append,
                });
            }
            clean.push(' ');
            at_word_start = true;
            i = end_j;
            continue;
        }

        // Input / read-write redirections starting with `<`
        if ch == '<' {
            if chars.get(i + 1) == Some(&'(') {
                let (_, end_j) = scan_command_sub(&chars, i + 2);
                clean.extend(&chars[i..end_j]);
                at_word_start = false;
                i = end_j;
                continue;
            }
            had_any_redir = true;
            strip_trailing_fd(&mut clean);
            let is_rw = slice_eq(&chars, i, &['<', '>']);
            let is_here_string = slice_eq(&chars, i, &['<', '<', '<']);
            let is_heredoc = !is_here_string && slice_eq(&chars, i, &['<', '<']);
            if !is_heredoc && !is_here_string {
                had_file_input_redir = true;
            }
            let mut j = i + 1;
            if is_rw {
                j = i + 2;
            } else if is_here_string {
                j = i + 3;
            } else if is_heredoc {
                j = i + 2 + usize::from(chars.get(i + 2) == Some(&'-'));
            } else if chars.get(j) == Some(&'&') {
                j += 1;
            }
            let (word, end_j) = read_raw_word(&chars, skip_spaces(&chars, j));
            if is_rw && let Some(w) = word.filter(|w| !w.is_empty()) {
                targets.push(RawRedirTarget {
                    word: w,
                    append: true,
                });
            }
            clean.push(' ');
            at_word_start = true;
            i = end_j;
            continue;
        }

        // Output redirections: `>`, `>>`, `>|`, `>!`, `>&`, `>&|`, `>&!`, `>>&`, `>>&|`, `>>&!`
        if ch == '>' {
            if chars.get(i + 1) == Some(&'(') {
                let (_, end_j) = scan_command_sub(&chars, i + 2);
                clean.extend(&chars[i..end_j]);
                at_word_start = false;
                i = end_j;
                continue;
            }
            had_any_redir = true;
            strip_trailing_fd(&mut clean);
            let mut j = i + 1;
            let is_append = chars.get(j) == Some(&'>');
            if is_append {
                j += 1;
            }
            let is_amp = chars.get(j) == Some(&'&');
            if is_amp {
                j += 1;
            }
            let is_clobber = matches!(chars.get(j), Some('|' | '!'));
            if is_clobber {
                j += 1;
            }
            let (word, end_j) = read_raw_word(&chars, skip_spaces(&chars, j));
            if let Some(w) = word.filter(|w| !w.is_empty()) {
                let is_fd_dup = !is_append
                    && is_amp
                    && !is_clobber
                    && w.as_single_literal()
                        .is_some_and(|s| s == "-" || s.chars().all(|c| c.is_ascii_digit()));
                if !is_fd_dup {
                    targets.push(RawRedirTarget {
                        word: w,
                        append: is_append,
                    });
                }
            }
            clean.push(' ');
            at_word_start = true;
            i = end_j;
            continue;
        }

        clean.push(ch);
        at_word_start = ch.is_whitespace();
        i += 1;
    }

    (
        clean.into_iter().collect(),
        targets,
        had_any_redir,
        had_file_input_redir,
    )
}

#[allow(dead_code)]
pub(crate) fn extract_redirections_and_clean_raw(seg: &str) -> (String, Vec<RawRedirTarget>) {
    let (clean, targets, _, _) = extract_redirections_and_clean_raw_with_flag(seg);
    (clean, targets)
}

/// Extract unquoted output/read-write redirection targets from a single segment and return
/// `(clean_segment_without_redirections, write_targets)`.
pub(crate) fn extract_redirections_and_clean(seg: &str) -> (String, Vec<String>) {
    let chars: Vec<char> = seg.chars().collect();
    let n = chars.len();
    let mut clean: Vec<char> = Vec::with_capacity(n);
    let mut targets: Vec<String> = Vec::new();
    let mut q = QuoteState::default();
    let mut bracket_depth = 0usize;
    let mut at_word_start = true;
    let mut i = 0usize;

    while i < n {
        if !q.is_quoted()
            && let Some(next_i) = is_line_continuation(&chars, i)
        {
            i = next_i;
            continue;
        }
        if let Some(next_i) = q.step(&chars, i, Some(&mut clean)) {
            at_word_start = false;
            i = next_i;
            continue;
        }
        let ch = chars[i];

        if slice_eq(&chars, i, &['$', '(', '('])
            && let Some(end_j) = scan_arith_sub(&chars, i + 3, None)
        {
            clean.extend(&chars[i..end_j]);
            at_word_start = false;
            i = end_j;
            continue;
        }
        if slice_eq(&chars, i, &['$', '(']) {
            let (_, end_j) = scan_command_sub(&chars, i + 2);
            clean.extend(&chars[i..end_j]);
            at_word_start = false;
            i = end_j;
            continue;
        }
        if ch == '`' {
            let (_, end_j) = scan_backtick(&chars, i + 1, q.in_double);
            clean.extend(&chars[i..end_j]);
            at_word_start = false;
            i = end_j;
            continue;
        }

        // Unquoted state only below.
        if ch == '#' && at_word_start {
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            at_word_start = true;
            continue;
        }
        if bracket_depth == 0
            && is_cmd_start_prefix(&clean)
            && slice_eq(&chars, i, &['[', '['])
            && i + 2 < n
            && chars[i + 2].is_whitespace()
            && has_closing_double_bracket(&chars, i + 2)
        {
            bracket_depth = 1;
            clean.extend(['[', '[']);
            at_word_start = false;
            i += 2;
            continue;
        }
        if bracket_depth > 0 && slice_eq(&chars, i, &[']', ']']) {
            bracket_depth = 0;
            clean.extend([']', ']']);
            at_word_start = false;
            i += 2;
            continue;
        }
        if bracket_depth > 0 {
            clean.push(ch);
            at_word_start = ch.is_whitespace();
            i += 1;
            continue;
        }

        // Combined stdout+stderr file redirect: &>, &>>, &>|, &>!, &>>|, &>>!
        if slice_eq(&chars, i, &['&', '>']) {
            let mut j = i + 2;
            if chars.get(j) == Some(&'>') {
                j += 1;
            }
            if matches!(chars.get(j), Some('|' | '!')) {
                j += 1;
            }
            let (word, end_j) = read_shell_word(&chars, skip_spaces(&chars, j));
            if let Some(w) = word.filter(|w| !w.is_empty()) {
                targets.push(w);
            }
            clean.push(' ');
            at_word_start = true;
            i = end_j;
            continue;
        }

        // Input / read-write redirections starting with `<`
        if ch == '<' {
            if chars.get(i + 1) == Some(&'(') {
                let (_, end_j) = scan_command_sub(&chars, i + 2);
                clean.extend(&chars[i..end_j]);
                at_word_start = false;
                i = end_j;
                continue;
            }
            strip_trailing_fd(&mut clean);
            let is_rw = slice_eq(&chars, i, &['<', '>']);
            let mut j = i + 1;
            if is_rw {
                j = i + 2;
            } else if slice_eq(&chars, i, &['<', '<', '<']) {
                j = i + 3;
            } else if slice_eq(&chars, i, &['<', '<']) {
                j = i + 2 + usize::from(chars.get(i + 2) == Some(&'-'));
            } else if chars.get(j) == Some(&'&') {
                j += 1;
            }
            let (word, end_j) = read_shell_word(&chars, skip_spaces(&chars, j));
            if is_rw && let Some(w) = word.filter(|w| !w.is_empty()) {
                targets.push(w);
            }
            clean.push(' ');
            at_word_start = true;
            i = end_j;
            continue;
        }

        // Output redirections: `>`, `>>`, `>|`, `>!`, `>&`, `>&|`, `>&!`, `>>&`, `>>&|`, `>>&!`
        if ch == '>' {
            if chars.get(i + 1) == Some(&'(') {
                let (_, end_j) = scan_command_sub(&chars, i + 2);
                clean.extend(&chars[i..end_j]);
                at_word_start = false;
                i = end_j;
                continue;
            }
            strip_trailing_fd(&mut clean);
            let mut j = i + 1;
            let is_append = chars.get(j) == Some(&'>');
            if is_append {
                j += 1;
            }
            let is_amp = chars.get(j) == Some(&'&');
            if is_amp {
                j += 1;
            }
            let is_clobber = matches!(chars.get(j), Some('|' | '!'));
            if is_clobber {
                j += 1;
            }
            let (word, end_j) = read_shell_word(&chars, skip_spaces(&chars, j));
            if let Some(w) = word.filter(|w| !w.is_empty()) {
                let is_fd_dup = !is_append
                    && is_amp
                    && !is_clobber
                    && (w == "-" || w.chars().all(|c| c.is_ascii_digit()));
                if !is_fd_dup {
                    targets.push(w);
                }
            }
            clean.push(' ');
            at_word_start = true;
            i = end_j;
            continue;
        }

        clean.push(ch);
        at_word_start = ch.is_whitespace();
        i += 1;
    }

    (clean.into_iter().collect(), targets)
}
