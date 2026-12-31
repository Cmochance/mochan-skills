//! Shell payload extraction helpers (`echo`, `printf`, heredocs, here-strings, command substitutions)
//! with completeness proofs for `commit_attribution`.

use crate::shell::{self, Connector, MAX_SUBST_DEPTH, ResolvedWord, VarMap};

/// Decode simple escapes (`\n`, `\r`, `\t`, `\\`) while marking unhandled octal/hex/Unicode/
/// control escapes or trailing bare `\` as `complete = false`.
pub(super) fn unescape_checked(s: &str) -> (String, bool) {
    let (mut out, mut chars) = (String::with_capacity(s.len()), s.chars());
    let mut complete = true;
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('\\') => out.push('\\'),
            Some(c @ ('0'..='7' | 'x' | 'u' | 'U' | 'c' | 'e' | 'E' | 'a' | 'b' | 'f' | 'v')) => {
                complete = false;
                out.push('\\');
                out.push(c);
            }
            Some(c) => {
                out.push('\\');
                out.push(c);
            }
            None => {
                complete = false;
                out.push('\\');
            }
        }
    }
    (out, complete)
}

/// Format `printf` operands while certifying `complete == true` ONLY for bare `%%`, `%s`, `%b`
/// without width/precision/other conversion specifiers, unhandled escapes, or unused extra args.
pub(super) fn format_printf_checked(args: &[String]) -> (String, bool) {
    let Some((fmt, rest)) = args.split_first() else {
        return (String::new(), true);
    };
    let (decoded, mut complete) = unescape_checked(fmt);
    let mut out = String::new();
    let mut idx = 0usize;

    loop {
        let mut chars = decoded.chars().peekable();
        let start = idx;
        let mut saw_arg_spec = false;
        while let Some(ch) = chars.next() {
            if ch != '%' {
                out.push(ch);
                continue;
            }
            match chars.next() {
                Some('%') => out.push('%'),
                Some('s') => {
                    saw_arg_spec = true;
                    if let Some(v) = rest.get(idx) {
                        out.push_str(v);
                    }
                    idx += 1;
                }
                Some('b') => {
                    saw_arg_spec = true;
                    if let Some(v) = rest.get(idx) {
                        let (u, c) = unescape_checked(v);
                        complete &= c;
                        out.push_str(&u);
                    }
                    idx += 1;
                }
                Some(other) => {
                    complete = false;
                    out.push('%');
                    out.push(other);
                }
                None => {
                    complete = false;
                    out.push('%');
                }
            }
        }
        if !rest.is_empty() && !saw_arg_spec {
            complete = false;
            break;
        }
        if idx >= rest.len() || idx == start {
            break;
        }
    }
    (out, complete)
}

/// Resolve all heredoc bodies on a segment against `vars`, expanding only unquoted heredocs.
pub(super) fn resolve_heredocs(
    heredocs: &[String],
    heredoc_quoted: &[bool],
    vars: &VarMap,
) -> (Vec<String>, bool) {
    let mut out = Vec::with_capacity(heredocs.len());
    let mut has_unresolved = false;
    for (idx, body) in heredocs.iter().enumerate() {
        let quoted = heredoc_quoted.get(idx).copied().unwrap_or(false);
        if quoted {
            out.push(body.clone());
        } else {
            let (expanded, unres) = shell::resolve_unquoted_heredoc(body, vars);
            has_unresolved |= unres;
            out.push(expanded);
        }
    }
    (out, has_unresolved)
}

fn printf_has_var_flag(args: &[ResolvedWord]) -> bool {
    for arg in args {
        if arg.text == "--" {
            return false;
        }
        if arg.text == "-v" || (arg.text.starts_with("-v") && arg.text.len() > 2) {
            return true;
        }
        if arg.text.starts_with('-') && arg.text.len() > 1 {
            continue;
        }
        return false;
    }
    false
}

/// Extract modeled stdout payloads along with `payload_complete` certification.
#[allow(clippy::too_many_arguments)]
pub(super) fn extract_stdout_payloads_resolved(
    cmd0: &str,
    args: &[ResolvedWord],
    heredocs: &[String],
    here_strings: &[String],
    prev_pipe: &[String],
    is_pipe_consumer: bool,
    had_file_input_redir: bool,
    stdin_unresolved: bool,
) -> (Vec<String>, bool) {
    match cmd0 {
        "echo" => {
            if args.iter().any(|a| a.has_unresolved) {
                return (Vec::new(), false);
            }
            let (mut idx, mut esc) = (0usize, false);
            while let Some(a) = args.get(idx) {
                if a.text.starts_with('-')
                    && a.text.len() > 1
                    && a.text[1..].chars().all(|c| matches!(c, 'n' | 'e' | 'E'))
                {
                    esc = (esc || a.text[1..].contains('e')) && !a.text[1..].contains('E');
                    idx += 1;
                } else {
                    break;
                }
            }
            let joined = args[idx..]
                .iter()
                .map(|a| a.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            if joined.is_empty() {
                (Vec::new(), true)
            } else if esc {
                let (decoded, complete) = unescape_checked(&joined);
                (
                    if decoded.is_empty() {
                        Vec::new()
                    } else {
                        vec![decoded]
                    },
                    complete,
                )
            } else {
                (vec![joined], true)
            }
        }
        "printf" => {
            if printf_has_var_flag(args) {
                return (Vec::new(), true);
            }
            if args.iter().any(|a| a.has_unresolved) {
                return (Vec::new(), false);
            }
            let start = usize::from(args.first().is_some_and(|w| w.text == "--"));
            let plain: Vec<String> = args[start..].iter().map(|w| w.text.clone()).collect();
            let (formatted, complete) = format_printf_checked(&plain);
            (
                if formatted.is_empty() {
                    Vec::new()
                } else {
                    vec![formatted]
                },
                complete,
            )
        }
        ":" | "true" => (Vec::new(), true),
        "cat" => {
            let mut after_dd = false;
            for arg in args {
                if arg.has_unresolved {
                    return (Vec::new(), false);
                }
                if !after_dd && arg.text == "--" {
                    after_dd = true;
                    continue;
                }
                if !after_dd && arg.text.starts_with('-') && arg.text.len() > 1 {
                    continue;
                }
                if arg.text == "-" {
                    continue;
                }
                // Concrete file operand: cannot reconstruct file contents statically.
                return (Vec::new(), false);
            }
            let has_stdin = !heredocs.is_empty() || !here_strings.is_empty() || is_pipe_consumer;
            let stdin_texts: Vec<String> = heredocs
                .iter()
                .chain(here_strings)
                .chain(prev_pipe)
                .cloned()
                .collect();
            let complete = !had_file_input_redir && has_stdin && !stdin_unresolved;
            (stdin_texts, complete)
        }
        "tee" => {
            let mut after_dd = false;
            let mut flag_unresolved = false;
            for arg in args {
                if !after_dd && arg.text == "--" {
                    after_dd = true;
                    continue;
                }
                if !after_dd && arg.text.starts_with('-') && arg.text.len() > 1 {
                    if arg.has_unresolved {
                        flag_unresolved = true;
                    }
                    continue;
                }
            }
            let has_stdin = !heredocs.is_empty() || !here_strings.is_empty() || is_pipe_consumer;
            let stdin_texts: Vec<String> = heredocs
                .iter()
                .chain(here_strings)
                .chain(prev_pipe)
                .cloned()
                .collect();
            let complete =
                !had_file_input_redir && has_stdin && !stdin_unresolved && !flag_unresolved;
            (stdin_texts, complete)
        }
        _ => (
            heredocs.iter().chain(here_strings).cloned().collect(),
            false,
        ),
    }
}

pub(super) fn extract_subst_payloads(subst: &str, depth: usize, out: &mut Vec<String>) {
    if depth > MAX_SUBST_DEPTH {
        return;
    }
    let empty_vars = VarMap::new();
    let empty_unset = std::collections::BTreeSet::new();
    let mut prev_pipe: Vec<String> = Vec::new();
    for seg in shell::split_segments(subst) {
        if seg.connector != Connector::Pipe {
            prev_pipe.clear();
        }
        let (hs, _) = shell::extract_here_strings_resolved(&seg.text, &empty_vars);
        out.extend(seg.heredocs.iter().chain(&hs).cloned());
        for sub in &seg.substitutions {
            extract_subst_payloads(sub, depth + 1, out);
        }
        let (clean, _, _, had_file_in) =
            shell::extract_redirections_and_clean_raw_with_flag(&seg.text);
        let raw_words = shell::tokenize_raw_words(&clean);
        let resolved = shell::resolve_words(&raw_words, &empty_vars);
        let u = shell::unwrap_command_prefix_resolved(&resolved, &empty_vars, &empty_unset);
        prev_pipe = u.words.split_first().map_or_else(Vec::new, |(c, a)| {
            extract_stdout_payloads_resolved(
                shell::basename(&c.text),
                a,
                &seg.heredocs,
                &hs,
                &prev_pipe,
                seg.connector == Connector::Pipe,
                had_file_in,
                false,
            )
            .0
        });
        out.extend(prev_pipe.iter().cloned());
    }
}
