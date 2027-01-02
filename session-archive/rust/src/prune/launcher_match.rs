pub(super) fn split_first_ws(s: &str) -> (&str, &str) {
    match s.find(char::is_whitespace) {
        Some(idx) => (&s[..idx], &s[idx..]),
        None => (s, ""),
    }
}

pub(super) fn parse_ps_line(line: &str) -> Result<Option<(u32, u32, &str)>, ()> {
    let s = line.trim_start();
    if s.is_empty() {
        return Ok(None);
    }
    let (pid_tok, rest1) = split_first_ws(s);
    let pid: u32 = pid_tok.parse().map_err(|_| ())?;
    let rest1 = rest1.trim_start();
    if rest1.is_empty() {
        return Err(());
    }
    let (ppid_tok, rest2) = split_first_ws(rest1);
    let ppid: u32 = ppid_tok.parse().map_err(|_| ())?;
    Ok(Some((pid, ppid, rest2.trim_start())))
}

fn is_direct_bin_or_shim(token: &str) -> bool {
    let base = token.rsplit('/').next().unwrap_or(token);
    matches!(base, "session-archive" | "session-archive.mjs")
}

fn is_known_exec_head(token: &str) -> bool {
    let base = token.rsplit('/').next().unwrap_or(token);
    let shell_base = base.strip_prefix('-').unwrap_or(base);
    is_direct_bin_or_shim(token)
        || matches!(base, "node" | "nodejs" | "env")
        || matches!(shell_base, "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish")
}

fn looks_like_script_file(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    [".js", ".mjs", ".cjs", ".ts", ".sh", ".py", ".rb"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

fn next_quoted_or_path_word(s: &str) -> Option<(String, &str)> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[0] == b'\'' {
        let rest = &s[1..];
        let close = rest.find('\'')?;
        return Some((rest[..close].to_string(), &rest[close + 1..]));
    }
    if bytes[0] == b'"' {
        let mut out = String::new();
        let mut escaped = false;
        for (idx, ch) in s[1..].char_indices() {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                return Some((out, &s[1 + idx + 1..]));
            } else {
                out.push(ch);
            }
        }
        return None;
    }

    let (first, rest1) = split_first_ws(s);
    if !first.starts_with('/') || is_known_exec_head(first) || looks_like_script_file(first) {
        return Some((first.to_string(), rest1));
    }

    // Unquoted absolute path may contain spaces inside parent directories (e.g. `/Users/Alice Smith/.../session-archive.mjs`)
    let mut last_slash_end: Option<usize> = None;
    let mut cursor = first.len();
    while cursor < s.len() {
        let after_ws = &s[cursor..];
        let ws_len = after_ws.len() - after_ws.trim_start().len();
        if ws_len == 0 {
            break;
        }
        let tok_start = cursor + ws_len;
        if tok_start >= s.len() {
            break;
        }
        let (tok, _) = split_first_ws(&s[tok_start..]);
        if tok.is_empty() || tok.starts_with('/') || tok.starts_with('-') {
            break;
        }
        let tok_end = tok_start + tok.len();
        if tok.contains('/') {
            last_slash_end = Some(tok_end);
        }
        cursor = tok_end;
        if looks_like_script_file(tok) || is_direct_bin_or_shim(tok) {
            break;
        }
    }

    if let Some(end) = last_slash_end {
        Some((s[..end].to_string(), &s[end..]))
    } else {
        Some((first.to_string(), rest1))
    }
}

fn is_valid_env_assignment(tok: &str) -> bool {
    let Some((k, _)) = tok.split_once('=') else {
        return false;
    };
    let mut chars = k.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_node_launcher(mut rest: &str) -> bool {
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            return false;
        }
        if !rest.starts_with('-') {
            break;
        }
        let (tok, after) = split_first_ws(rest);
        if tok == "--" {
            rest = after;
            break;
        }
        if matches!(tok, "-e" | "--eval" | "-p" | "--print" | "--input-type")
            || tok.starts_with("--eval=")
            || tok.starts_with("--print=")
            || tok.starts_with("--input-type=")
        {
            return false;
        }
        if matches!(
            tok,
            "--no-warnings" | "--enable-source-maps" | "--trace-warnings" | "--no-deprecation"
        ) || (tok.starts_with("--") && tok.contains('='))
        {
            rest = after;
            continue;
        }
        return false;
    }
    let Some((script, _)) = next_quoted_or_path_word(rest) else {
        return false;
    };
    is_direct_bin_or_shim(&script)
}

fn is_env_launcher(mut rest: &str) -> bool {
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            return false;
        }
        let (tok, after) = split_first_ws(rest);
        if tok == "--" {
            rest = after;
            break;
        }
        if matches!(tok, "-i" | "-0") || tok.starts_with("--unset=") {
            rest = after;
            continue;
        }
        if tok == "-u" {
            let after_u = after.trim_start();
            let (var_name, after_var) = split_first_ws(after_u);
            if var_name.is_empty() || var_name.starts_with('-') {
                return false;
            }
            rest = after_var;
            continue;
        }
        if is_valid_env_assignment(tok) {
            rest = after;
            continue;
        }
        break;
    }
    let Some((cmd, cmd_rest)) = next_quoted_or_path_word(rest) else {
        return false;
    };
    if is_direct_bin_or_shim(&cmd) {
        return true;
    }
    let base = cmd.rsplit('/').next().unwrap_or(&cmd);
    matches!(base, "node" | "nodejs") && is_node_launcher(cmd_rest)
}

fn strip_enclosing_outer_quotes(payload: &str) -> &str {
    let trimmed = payload.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() < 2 {
        return trimmed;
    }
    let q = bytes[0];
    if (q != b'\'' && q != b'"') || bytes[bytes.len() - 1] != q {
        return trimmed;
    }
    if q == b'\'' {
        // Only strip if the opening single quote does not close before the final byte
        if trimmed[1..trimmed.len() - 1].contains('\'') {
            return trimmed;
        }
        return trimmed[1..trimmed.len() - 1].trim();
    }
    let mut escaped = false;
    for &b in &bytes[1..bytes.len() - 1] {
        if escaped {
            escaped = false;
            continue;
        }
        if b == b'\\' {
            escaped = true;
            continue;
        }
        if b == b'"' {
            return trimmed;
        }
    }
    if escaped {
        return trimmed;
    }
    trimmed[1..trimmed.len() - 1].trim()
}

fn is_shell_c_launcher(mut rest: &str) -> bool {
    let mut saw_c = false;
    loop {
        rest = rest.trim_start();
        if !rest.starts_with('-') {
            break;
        }
        let (tok, after) = split_first_ws(rest);
        if tok == "--" || tok == "-i" || tok == "--interactive" {
            return false;
        }
        if tok == "-o" {
            let after_o = after.trim_start();
            let (opt, after_opt) = split_first_ws(after_o);
            if opt.is_empty() || opt == "interactive" {
                return false;
            }
            rest = after_opt;
            continue;
        }
        if tok == "-c" {
            saw_c = true;
            rest = after.trim_start();
            break;
        }
        if tok.starts_with("--") {
            rest = after;
            continue;
        }
        let flags = &tok[1..];
        if flags.is_empty() || flags.contains('i') {
            return false;
        }
        if flags.contains('c') {
            if !flags.bytes().all(|b| b.is_ascii_alphabetic()) {
                return false;
            }
            saw_c = true;
            rest = after.trim_start();
            break;
        }
        rest = after;
    }
    if !saw_c || rest.is_empty() {
        return false;
    }

    let payload = strip_enclosing_outer_quotes(rest);
    if payload.is_empty() {
        return false;
    }

    let bytes = payload.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut first_pipe_idx: Option<usize> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' || b == b'\r' {
            return false;
        }
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if b == b'\\' {
            escaped = true;
            i += 1;
            continue;
        }
        if in_double {
            if b == b'"' {
                in_double = false;
            } else if b == b'`' || (b == b'$' && bytes.get(i + 1) == Some(&b'(')) {
                return false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' => in_single = true,
            b'"' => in_double = true,
            b';' | b'`' => return false,
            b'$' if bytes.get(i + 1) == Some(&b'(') => return false,
            b'&' if bytes.get(i + 1) == Some(&b'&') => return false,
            b'|' => {
                if bytes.get(i + 1) == Some(&b'|') {
                    return false;
                }
                if first_pipe_idx.is_none() {
                    first_pipe_idx = Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    if in_single || in_double || escaped {
        return false;
    }

    let first_seg = first_pipe_idx.map_or(payload, |idx| &payload[..idx]).trim();
    is_direct_bin_node_or_env(first_seg)
}

fn is_direct_bin_node_or_env(args: &str) -> bool {
    let Some((cmd0, rest0)) = next_quoted_or_path_word(args) else {
        return false;
    };
    if is_direct_bin_or_shim(&cmd0) {
        return true;
    }
    let base0 = cmd0.rsplit('/').next().unwrap_or(&cmd0);
    if matches!(base0, "node" | "nodejs") {
        return is_node_launcher(rest0);
    }
    if base0 == "env" {
        return is_env_launcher(rest0);
    }
    false
}

pub(super) fn is_direct_session_archive_launcher(args: &str) -> bool {
    let Some((cmd0, rest0)) = next_quoted_or_path_word(args) else {
        return false;
    };
    if is_direct_bin_or_shim(&cmd0) {
        return true;
    }
    let raw_base0 = cmd0.rsplit('/').next().unwrap_or(&cmd0);
    if matches!(raw_base0, "node" | "nodejs") {
        return is_node_launcher(rest0);
    }
    if raw_base0 == "env" {
        return is_env_launcher(rest0);
    }
    let shell_base0 = raw_base0.strip_prefix('-').unwrap_or(raw_base0);
    if matches!(shell_base0, "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish") {
        return is_shell_c_launcher(rest0);
    }
    false
}
