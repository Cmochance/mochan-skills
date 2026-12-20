//! Shell payload extraction helpers (`echo`, `printf`, heredocs, here-strings, command substitutions)
//! for `commit_attribution`.

use crate::shell::{self, Connector, MAX_SUBST_DEPTH};

fn unescape(s: &str) -> String {
    let (mut out, mut chars) = (String::with_capacity(s.len()), s.chars());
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
            Some(c) => {
                out.push('\\');
                out.push(c);
            }
            None => out.push('\\'),
        }
    }
    out
}

fn format_printf(args: &[String]) -> String {
    let Some((fmt, rest)) = args.split_first() else {
        return String::new();
    };
    let decoded = unescape(fmt);
    if rest.is_empty() {
        return decoded;
    }
    let (mut out, mut idx) = (String::new(), 0usize);
    loop {
        let (mut chars, start) = (decoded.chars().peekable(), idx);
        while let Some(ch) = chars.next() {
            if ch == '%' && matches!(chars.peek(), Some('%' | 's' | 'b')) {
                if let Some(spec) = chars.next() {
                    if spec == '%' {
                        out.push('%');
                    } else if let Some(v) = rest.get(idx) {
                        out.push_str(&if spec == 'b' { unescape(v) } else { v.clone() });
                        idx += 1;
                    }
                }
            } else {
                out.push(ch);
            }
        }
        if idx >= rest.len() || idx == start {
            break;
        }
    }
    out
}

pub(super) fn extract_here_strings(raw: &str) -> Vec<String> {
    let (mut out, b, mut i, mut s, mut d) = (Vec::new(), raw.as_bytes(), 0, false, false);
    while i < b.len() {
        match b[i] {
            b'\\' if !s && i + 1 < b.len() => i += 2,
            b'\'' if !d => {
                s = !s;
                i += 1;
            }
            b'"' if !s => {
                d = !d;
                i += 1;
            }
            b'<' if !s && !d && raw[i..].starts_with("<<<") => {
                out.extend(shell::tokenize_words(&raw[i + 3..]).into_iter().next());
                i += 3;
            }
            _ => i += 1,
        }
    }
    out
}

pub(super) fn extract_stdout_payloads(
    cmd0: &str,
    args: &[String],
    heredocs: &[String],
    here_strings: &[String],
    prev_pipe: &[String],
) -> Vec<String> {
    match cmd0 {
        "echo" => {
            let (mut idx, mut esc) = (0usize, false);
            while let Some(a) = args.get(idx) {
                if a.starts_with('-')
                    && a.len() > 1
                    && a[1..].chars().all(|c| matches!(c, 'n' | 'e' | 'E'))
                {
                    esc = (esc || a[1..].contains('e')) && !a[1..].contains('E');
                    idx += 1;
                } else {
                    break;
                }
            }
            let joined = args[idx..].join(" ");
            if joined.is_empty() {
                Vec::new()
            } else {
                vec![if esc { unescape(&joined) } else { joined }]
            }
        }
        "printf" => {
            let start = usize::from(args.first().map(String::as_str) == Some("--"));
            let s = format_printf(&args[start..]);
            if s.is_empty() { Vec::new() } else { vec![s] }
        }
        "cat" | "tee" => heredocs
            .iter()
            .chain(here_strings)
            .chain(prev_pipe)
            .cloned()
            .collect(),
        _ => heredocs.iter().chain(here_strings).cloned().collect(),
    }
}

pub(super) fn extract_subst_payloads(subst: &str, depth: usize, out: &mut Vec<String>) {
    if depth > MAX_SUBST_DEPTH {
        return;
    }
    let mut prev_pipe: Vec<String> = Vec::new();
    for seg in shell::split_segments(subst) {
        if seg.connector != Connector::Pipe {
            prev_pipe.clear();
        }
        let hs = extract_here_strings(&seg.text);
        out.extend(seg.heredocs.iter().chain(&hs).cloned());
        for sub in &seg.substitutions {
            extract_subst_payloads(sub, depth + 1, out);
        }
        let (clean, _) = shell::extract_redirections_and_clean(&seg.text);
        let toks = shell::tokenize_words(&clean);
        let u = shell::unwrap_command_prefix(&toks);
        prev_pipe = u.words.split_first().map_or_else(Vec::new, |(c, a)| {
            extract_stdout_payloads(shell::basename(c), a, &seg.heredocs, &hs, &prev_pipe)
        });
        out.extend(prev_pipe.iter().cloned());
    }
}
