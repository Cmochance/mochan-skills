//! Quote-aware POSIX shell analyzer for strict read-only command validation.

const SAFE_INSPECT_BINS: &[&str] = &[
    "rg", "grep", "egrep", "fgrep", "fd", "ls", "stat", "wc", "head", "tail", "cat", "nl", "cut",
    "tr", "sort", "uniq", "jq", "diff", "file", "du", "pwd", "which", "basename", "dirname",
    "realpath", "tree", "true", "false", "echo", "printf",
];

/// Trusted system binary directories allowed when an executable is invoked with a path.
const TRUSTED_BIN_DIRS: &[&str] = &["/bin", "/usr/bin", "/usr/local/bin", "/opt/homebrew/bin"];

/// Strict allowlist of harmless display/locale environment variables permitted as prefixes.
const SAFE_ENV_ALLOWLIST: &[&str] = &[
    "LANG",
    "TZ",
    "NO_COLOR",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "TERM",
    "COLORTERM",
    "COLUMNS",
    "LINES",
    "RUST_BACKTRACE",
    "RUST_LOG",
];

const FIND_FORBIDDEN_PREFIXES: &[&str] = &[
    "-delete", "-exec", "-execdir", "-ok", "-okdir", "-fprint", "-fls", "-fprintf",
];

const GIT_READONLY_SUBCMDS: &[&str] = &[
    "status",
    "diff",
    "log",
    "show",
    "rev-parse",
    "ls-files",
    "ls-tree",
    "cat-file",
    "blame",
    "grep",
    "describe",
    "shortlog",
    "symbolic-ref",
    "for-each-ref",
    "merge-base",
    "rev-list",
    "branch",
    "tag",
];

const SAFE_GIT_CONFIG_PREFIXES: &[&str] = &[
    "core.quotepath=",
    "color.",
    "diff.algorithm=",
    "diff.context=",
];

const GIT_BRANCH_LIST_FLAGS: &[&str] = &[
    "-l",
    "--list",
    "-a",
    "--all",
    "-r",
    "--remotes",
    "--show-current",
];

const GIT_BRANCH_EXTRA_FLAGS: &[&str] = &[
    "-v",
    "-vv",
    "--verbose",
    "--contains",
    "--no-contains",
    "--merged",
    "--no-merged",
    "--points-at",
    "--no-color",
    "--color",
    "--sort",
    "--format",
];

const GIT_TAG_EXTRA_FLAGS: &[&str] = &[
    "-n",
    "-i",
    "--ignore-case",
    "--contains",
    "--no-contains",
    "--merged",
    "--no-merged",
    "--points-at",
    "--no-color",
    "--color",
    "--sort",
    "--format",
];

const GIT_LIST_VALUE_FLAGS: &[&str] = &[
    "--contains",
    "--no-contains",
    "--merged",
    "--no-merged",
    "--points-at",
    "--sort",
    "--format",
];

const GIT_LIST_PREFIXES: &[&str] = &[
    "--sort=",
    "--format=",
    "--color=",
    "--contains=",
    "--merged=",
    "--no-merged=",
    "--points-at=",
];

const GIT_SYMBOLIC_REF_SAFE_FLAGS: &[&str] = &["-q", "--quiet", "--short", "--no-recurse"];

fn is_ascii_shell_ws(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\r' | '\n')
}

fn is_ascii_shell_ws_byte(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

fn is_comment_start_prev(prev: Option<u8>) -> bool {
    match prev {
        None => true,
        Some(b) => is_ascii_shell_ws_byte(b) || matches!(b, b';' | b'&' | b'|'),
    }
}

fn is_word_boundary_prev(prev: Option<u8>) -> bool {
    match prev {
        None => true,
        Some(b) => !(b.is_ascii_alphanumeric() || b == b'_'),
    }
}

fn is_redir_boundary_next(next: Option<u8>) -> bool {
    match next {
        None => true,
        Some(b) => is_ascii_shell_ws_byte(b) || matches!(b, b';' | b'&' | b'|'),
    }
}

/// Try to match a harmless redirection starting at byte index `i` outside quotes:
/// `2>&1`, `1>&2`, or `[12]?>>?\s*/dev/null` bounded cleanly on both sides.
fn match_safe_redirection(bytes: &[u8], i: usize) -> Option<usize> {
    let prev = if i > 0 { Some(bytes[i - 1]) } else { None };
    if !is_word_boundary_prev(prev) {
        return None;
    }

    let rest = &bytes[i..];

    if (rest.starts_with(b"2>&1") || rest.starts_with(b"1>&2"))
        && is_redir_boundary_next(rest.get(4).copied())
    {
        return Some(i + 4);
    }

    let mut pos = i;
    if matches!(bytes.get(pos), Some(b'1' | b'2')) {
        pos += 1;
    }
    if bytes.get(pos) != Some(&b'>') {
        return None;
    }
    pos += 1;
    if bytes.get(pos) == Some(&b'>') {
        pos += 1;
    }
    while pos < bytes.len() && is_ascii_shell_ws_byte(bytes[pos]) {
        pos += 1;
    }
    if bytes[pos..].starts_with(b"/dev/null") {
        let end = pos + b"/dev/null".len();
        if is_redir_boundary_next(bytes.get(end).copied()) {
            return Some(end);
        }
    }
    None
}

/// Strip harmless `2>&1`, `1>&2`, and `[12]?>>? /dev/null` outside single and double quotes.
pub fn strip_safe_redirections(cmd: &str) -> String {
    let bytes = cmd.as_bytes();
    let n = bytes.len();
    let mut out = String::with_capacity(n);
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0;

    while i < n {
        let b = bytes[i];
        if b == b'\\' && !in_single && i + 1 < n {
            // Preserve backslash-newline intact so split_shell_segments rejects it cleanly.
            if matches!(bytes[i + 1], b'\n' | b'\r') {
                out.push('\\');
                out.push(bytes[i + 1] as char);
                i += 2;
                continue;
            }
            let next_char = cmd[i + 1..].chars().next();
            let step = 1 + next_char.map_or(0, char::len_utf8);
            out.push_str(&cmd[i..i + step]);
            i += step;
            continue;
        }
        if b == b'\'' && !in_double {
            in_single = !in_single;
            out.push('\'');
            i += 1;
            continue;
        }
        if b == b'"' && !in_single {
            in_double = !in_double;
            out.push('"');
            i += 1;
            continue;
        }
        // Stop stripping inside an unquoted shell comment so split_shell_segments sees and rejects it.
        if !in_single && !in_double && b == b'#' {
            let prev = if i > 0 { Some(bytes[i - 1]) } else { None };
            if is_comment_start_prev(prev) {
                out.push('#');
                i += 1;
                continue;
            }
        }
        if !in_single
            && !in_double
            && let Some(end) = match_safe_redirection(bytes, i)
        {
            i = end;
            continue;
        }

        if let Some(ch) = cmd[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    out
}

/// Quote-aware splitter that rejects expansions, redirections, comments, line continuations,
/// ANSI-C quotes, and subshell/grouping delimiters, and splits on `&&`, `||`, `;`, `|`, `&`, `\n`.
pub fn split_shell_segments(cmd: &str) -> Result<Vec<String>, String> {
    let bytes = cmd.as_bytes();
    let n = bytes.len();
    let mut segments = Vec::new();
    let mut buf = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0;

    while i < n {
        let b = bytes[i];

        if in_single {
            if b == b'\'' {
                in_single = false;
                buf.push('\'');
                i += 1;
            } else if let Some(ch) = cmd[i..].chars().next() {
                buf.push(ch);
                i += ch.len_utf8();
            } else {
                break;
            }
            continue;
        }

        if b == b'\\' && i + 1 < n {
            if matches!(bytes[i + 1], b'\n' | b'\r') {
                return Err(
                    "Line continuation (\\<newline>) is forbidden in read-only mode.".to_string(),
                );
            }
            let next_char = cmd[i + 1..].chars().next();
            let step = 1 + next_char.map_or(0, char::len_utf8);
            buf.push_str(&cmd[i..i + step]);
            i += step;
            continue;
        }

        if in_double {
            if b == b'"' {
                in_double = false;
                buf.push('"');
                i += 1;
            } else if b == b'`' || (b == b'$' && bytes.get(i + 1) == Some(&b'(')) {
                return Err(
                    "Command substitution (`...` or $(...)) is forbidden in read-only mode."
                        .to_string(),
                );
            } else if let Some(ch) = cmd[i..].chars().next() {
                buf.push(ch);
                i += ch.len_utf8();
            } else {
                break;
            }
            continue;
        }

        // Outside quotes
        if b == b'#' {
            let prev = if i > 0 { Some(bytes[i - 1]) } else { None };
            if is_comment_start_prev(prev) {
                return Err("Shell comments ('#') are forbidden in read-only mode.".to_string());
            }
        }
        if b == b'$' && matches!(bytes.get(i + 1), Some(b'\'' | b'"')) {
            return Err(
                "ANSI-C or locale quoting ($'...' / $\"...\") is forbidden in read-only mode."
                    .to_string(),
            );
        }
        if b == b'\'' {
            in_single = true;
            buf.push('\'');
            i += 1;
            continue;
        }
        if b == b'"' {
            in_double = true;
            buf.push('"');
            i += 1;
            continue;
        }
        if b == b'`' || (matches!(b, b'$' | b'<' | b'>') && bytes.get(i + 1) == Some(&b'(')) {
            return Err(
                "Subshell or process substitution is forbidden in read-only mode.".to_string(),
            );
        }
        if matches!(b, b'(' | b')' | b'{' | b'}') {
            return Err(
                "Subshell, grouping, or glob qualifier syntax ('(', ')', '{', '}') is forbidden in read-only mode."
                    .to_string(),
            );
        }
        if b == b'>' {
            return Err("Output redirection ('>') is forbidden in read-only mode.".to_string());
        }

        // Segment delimiters outside quotes
        if (b == b'&' && bytes.get(i + 1) == Some(&b'&'))
            || (b == b'|' && bytes.get(i + 1) == Some(&b'|'))
        {
            segments.push(std::mem::take(&mut buf));
            i += 2;
            continue;
        }
        if matches!(b, b';' | b'|' | b'&' | b'\n') {
            segments.push(std::mem::take(&mut buf));
            i += 1;
            continue;
        }

        if let Some(ch) = cmd[i..].chars().next() {
            buf.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    if in_single || in_double {
        return Err("Unbalanced quotes in shell command.".to_string());
    }
    if !buf.is_empty() {
        segments.push(buf);
    }
    Ok(segments)
}

/// POSIX shlex splitter aligned with Python `shlex.split(s, posix=True)` using ASCII whitespace.
pub fn shlex_split(input: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = input.chars();

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }

        if in_double {
            match ch {
                '"' => {
                    in_double = false;
                }
                '\\' => match chars.next() {
                    Some(esc @ ('"' | '\\')) => current.push(esc),
                    Some(other) => {
                        current.push('\\');
                        current.push(other);
                    }
                    None => {
                        return Err("Invalid shell quoting: No closing quotation".to_string());
                    }
                },
                _ => current.push(ch),
            }
            continue;
        }

        if is_ascii_shell_ws(ch) {
            if in_token {
                tokens.push(std::mem::take(&mut current));
                in_token = false;
            }
            continue;
        }

        match ch {
            '\'' => {
                in_single = true;
                in_token = true;
            }
            '"' => {
                in_double = true;
                in_token = true;
            }
            '\\' => match chars.next() {
                Some(esc) => {
                    current.push(esc);
                    in_token = true;
                }
                None => {
                    return Err("Invalid shell quoting: No escaped character".to_string());
                }
            },
            _ => {
                current.push(ch);
                in_token = true;
            }
        }
    }

    if in_single || in_double {
        return Err("Invalid shell quoting: No closing quotation".to_string());
    }
    if in_token {
        tokens.push(current);
    }
    Ok(tokens)
}

/// Match `^[A-Za-z_][A-Za-z0-9_]*=.*$` and return the variable name.
fn parse_env_assignment(tok: &str) -> Option<&str> {
    let (name, _val) = tok.split_once('=')?;
    let mut bytes = name.bytes();
    let first = bytes.next()?;
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    if bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        Some(name)
    } else {
        None
    }
}

fn is_safe_env_var(var_name: &str) -> bool {
    SAFE_ENV_ALLOWLIST.contains(&var_name) || var_name.starts_with("LC_")
}

fn is_safe_git_config_kv(kv_lower: &str) -> bool {
    SAFE_GIT_CONFIG_PREFIXES
        .iter()
        .any(|prefix| kv_lower.starts_with(prefix))
}

fn short_cluster_contains(arg: &str, needle: char) -> bool {
    if let Some(rest) = arg.strip_prefix('-')
        && !rest.is_empty()
        && !rest.starts_with('-')
    {
        return rest.contains(needle);
    }
    false
}

fn validate_git_branch(rest: &[String]) -> Result<(), String> {
    let mut has_list_flag = false;
    let mut has_positional = false;
    let mut skip_next = false;

    for arg in rest {
        let a = arg.as_str();
        if skip_next {
            if a.starts_with('-') {
                return Err(format!(
                    "Unexpected flag `{a}` as value in `git branch` in read-only mode."
                ));
            }
            skip_next = false;
            continue;
        }
        if GIT_BRANCH_LIST_FLAGS.contains(&a) {
            has_list_flag = true;
            continue;
        }
        if GIT_BRANCH_EXTRA_FLAGS.contains(&a) || GIT_LIST_PREFIXES.iter().any(|p| a.starts_with(p))
        {
            if GIT_LIST_VALUE_FLAGS.contains(&a) {
                skip_next = true;
            }
            continue;
        }
        if a.starts_with('-') {
            return Err(format!(
                "Mutating or unrecognized `git branch` flag `{a}` is forbidden in read-only mode."
            ));
        }
        has_positional = true;
    }

    if skip_next {
        return Err("Missing value for `git branch` flag.".to_string());
    }
    if has_positional && !has_list_flag {
        return Err(
            "`git branch` creation/modification is forbidden in read-only mode.".to_string(),
        );
    }
    Ok(())
}

fn validate_git_tag(rest: &[String]) -> Result<(), String> {
    let mut has_list_flag = false;
    let mut has_positional = false;
    let mut skip_next = false;

    for arg in rest {
        let a = arg.as_str();
        if skip_next {
            if a.starts_with('-') {
                return Err(format!(
                    "Unexpected flag `{a}` as value in `git tag` in read-only mode."
                ));
            }
            skip_next = false;
            continue;
        }
        if a == "-l" || a == "--list" {
            has_list_flag = true;
            continue;
        }
        if a == "-n"
            || a.strip_prefix("-n")
                .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        if GIT_TAG_EXTRA_FLAGS.contains(&a) || GIT_LIST_PREFIXES.iter().any(|p| a.starts_with(p)) {
            if GIT_LIST_VALUE_FLAGS.contains(&a) {
                skip_next = true;
            }
            continue;
        }
        if a.starts_with('-') {
            return Err(format!(
                "Mutating or unrecognized `git tag` flag `{a}` is forbidden in read-only mode."
            ));
        }
        has_positional = true;
    }

    if skip_next {
        return Err("Missing value for `git tag` flag.".to_string());
    }
    if has_positional && !has_list_flag {
        return Err("`git tag` creation/modification is forbidden in read-only mode.".to_string());
    }
    Ok(())
}

fn validate_git_symbolic_ref(rest: &[String]) -> Result<(), String> {
    let mut positionals = 0usize;
    let mut after_double_dash = false;

    for arg in rest {
        let a = arg.as_str();
        if !after_double_dash && a == "--" {
            after_double_dash = true;
            continue;
        }
        if !after_double_dash && a.starts_with('-') {
            if GIT_SYMBOLIC_REF_SAFE_FLAGS.contains(&a) {
                continue;
            }
            return Err(format!(
                "Mutating or unrecognized `git symbolic-ref` flag `{a}` is forbidden in read-only mode."
            ));
        }
        positionals += 1;
    }

    if positionals != 1 {
        return Err(
            "`git symbolic-ref` only permits reading a single ref in read-only mode.".to_string(),
        );
    }
    Ok(())
}

fn validate_git_tokens(tokens: &[String]) -> Result<(), String> {
    let mut idx = 1;
    let n = tokens.len();

    while idx < n {
        let tok = tokens[idx].as_str();
        if tok == "-C" || tok == "--namespace" {
            if idx + 1 >= n {
                return Err(format!("Missing value for `git {tok}`."));
            }
            idx += 2;
            continue;
        }
        if tok == "-c" {
            if idx + 1 >= n {
                return Err("Missing value for `git -c`.".to_string());
            }
            let kv = tokens[idx + 1].to_ascii_lowercase();
            if !is_safe_git_config_kv(&kv) {
                return Err(format!(
                    "Git config override `-c {}` is forbidden in read-only mode.",
                    tokens[idx + 1]
                ));
            }
            idx += 2;
            continue;
        }
        if let Some(rest_kv) = tok.strip_prefix("-c") {
            let kv = rest_kv.to_ascii_lowercase();
            if !is_safe_git_config_kv(&kv) {
                return Err(format!(
                    "Git config override `{tok}` is forbidden in read-only mode."
                ));
            }
            idx += 1;
            continue;
        }
        if matches!(tok, "--git-dir" | "--work-tree" | "-p" | "--paginate")
            || tok.starts_with("--git-dir=")
            || tok.starts_with("--work-tree=")
        {
            return Err(format!("Git flag `{tok}` is forbidden in read-only mode."));
        }
        if matches!(tok, "--no-pager" | "--bare" | "--no-replace-objects") {
            idx += 1;
            continue;
        }
        if tok.starts_with('-') {
            return Err(format!(
                "Unsupported git global flag `{tok}` in read-only mode."
            ));
        }
        break;
    }

    if idx >= n {
        return Err("Missing git subcommand.".to_string());
    }

    let subcmd = tokens[idx].as_str();
    if !GIT_READONLY_SUBCMDS.contains(&subcmd) {
        return Err(format!(
            "Git subcommand `{subcmd}` is not in the read-only allowlist."
        ));
    }

    let rest = &tokens[idx + 1..];
    for arg in rest {
        let a = arg.as_str();
        if a == "--output" || a.starts_with("--output=") {
            return Err("Git `--output` file writing is forbidden in read-only mode.".to_string());
        }
        if a == "--ext-diff" || a.starts_with("--ext-diff=") {
            return Err(
                "Git `--ext-diff` external execution is forbidden in read-only mode.".to_string(),
            );
        }
    }

    match subcmd {
        "branch" => validate_git_branch(rest)?,
        "tag" => validate_git_tag(rest)?,
        "symbolic-ref" => validate_git_symbolic_ref(rest)?,
        "grep" => {
            for arg in rest {
                let a = arg.as_str();
                if a == "--" {
                    break;
                }
                if a == "--open-files-in-pager"
                    || a.starts_with("--open-files-in-pager=")
                    || short_cluster_contains(a, 'O')
                {
                    return Err(format!(
                        "`git grep {a}` external pager execution is forbidden in read-only mode."
                    ));
                }
            }
        }
        _ => {}
    }

    Ok(())
}

fn validate_uniq_args(args: &[String]) -> Result<(), String> {
    let mut positionals = 0usize;
    let mut after_double_dash = false;
    let mut skip_next = false;

    for arg in args {
        let a = arg.as_str();
        if skip_next {
            skip_next = false;
            continue;
        }
        if !after_double_dash && a == "--" {
            after_double_dash = true;
            continue;
        }
        if !after_double_dash && a.starts_with('-') && a != "-" {
            if matches!(
                a,
                "-f" | "-s" | "-w" | "--skip-fields" | "--skip-chars" | "--check-chars"
            ) {
                skip_next = true;
            } else if let Some(rest) = a.strip_prefix('-')
                && !rest.starts_with('-')
            {
                // In bundled short options (e.g. -cf 2), trailing f/s/w consumes the next arg.
                if let Some(last) = rest.chars().last()
                    && matches!(last, 'f' | 's' | 'w')
                {
                    skip_next = true;
                }
            }
            continue;
        }
        positionals += 1;
        if positionals > 1 {
            return Err(
                "`uniq` output file operand (2nd positional argument) is forbidden in read-only mode."
                    .to_string(),
            );
        }
    }
    Ok(())
}

/// Resolve an executable token to a trusted command name.
/// Allows bare command names or clean canonical paths inside TRUSTED_BIN_DIRS.
fn resolve_command_name(raw: &str) -> Result<&str, String> {
    if raw.is_empty() || raw == "." || raw == ".." {
        return Err(format!(
            "Command `{raw}` is not permitted in read-only mode."
        ));
    }
    if !raw.contains('/') {
        return Ok(raw);
    }
    if raw.ends_with('/') {
        return Err(format!(
            "Path `{raw}` is not a valid executable in read-only mode."
        ));
    }
    if raw.split('/').any(|seg| seg == "." || seg == "..") {
        return Err(format!(
            "Path `{raw}` containing `.` or `..` is forbidden in read-only mode."
        ));
    }
    let Some((dir, name)) = raw.rsplit_once('/') else {
        return Err(format!(
            "Command `{raw}` is not permitted in read-only mode."
        ));
    };
    if !TRUSTED_BIN_DIRS.contains(&dir) || name.is_empty() {
        return Err(format!(
            "Executable path `{raw}` outside trusted system directories is forbidden in read-only mode."
        ));
    }
    Ok(name)
}

/// Validate that a shell command line is strictly read-only.
pub fn is_safe_readonly_shell(cmd_str: &str) -> Result<(), String> {
    if cmd_str.trim_matches(is_ascii_shell_ws).is_empty() {
        return Err("Empty command is not allowed.".to_string());
    }
    if cmd_str.contains('\0') {
        return Err("Null byte in command is forbidden.".to_string());
    }

    let sanitized = strip_safe_redirections(cmd_str);
    let segments = split_shell_segments(&sanitized)?;

    for seg in segments {
        let seg_stripped = seg.trim_matches(is_ascii_shell_ws);
        if seg_stripped.is_empty() {
            continue;
        }
        let tokens = shlex_split(seg_stripped)?;
        if tokens.is_empty() {
            continue;
        }

        let mut start = 0;
        while start < tokens.len()
            && let Some(var_name) = parse_env_assignment(&tokens[start])
        {
            if !is_safe_env_var(var_name) {
                return Err(format!(
                    "Setting `{var_name}` is forbidden in read-only mode."
                ));
            }
            start += 1;
        }

        if start >= tokens.len() {
            return Err(
                "Standalone environment assignment without a read-only command is forbidden in read-only mode."
                    .to_string(),
            );
        }

        let cmd_tokens = &tokens[start..];
        let cmd0 = resolve_command_name(&cmd_tokens[0])?;

        if cmd0 == "find" {
            for arg in &cmd_tokens[1..] {
                if FIND_FORBIDDEN_PREFIXES.iter().any(|p| arg.starts_with(p)) {
                    return Err(format!("`find {arg}` is forbidden in read-only mode."));
                }
            }
            continue;
        }

        if cmd0 == "git" {
            validate_git_tokens(cmd_tokens)?;
            continue;
        }

        if SAFE_INSPECT_BINS.contains(&cmd0) {
            match cmd0 {
                "rg" => {
                    for arg in &cmd_tokens[1..] {
                        if arg == "--" {
                            break;
                        }
                        if arg == "--pre" || arg.starts_with("--pre=") {
                            return Err(
                                "`rg --pre` preprocessor execution is forbidden in read-only mode."
                                    .to_string(),
                            );
                        }
                    }
                }
                "fd" => {
                    for arg in &cmd_tokens[1..] {
                        if arg == "--" {
                            break;
                        }
                        if arg == "--exec"
                            || arg.starts_with("--exec=")
                            || arg == "--exec-batch"
                            || arg.starts_with("--exec-batch=")
                            || short_cluster_contains(arg, 'x')
                            || short_cluster_contains(arg, 'X')
                        {
                            return Err(format!(
                                "`fd {arg}` command execution is forbidden in read-only mode."
                            ));
                        }
                    }
                }
                "sort" => {
                    for arg in &cmd_tokens[1..] {
                        if arg == "--" {
                            break;
                        }
                        if arg == "--output"
                            || arg.starts_with("--output=")
                            || arg == "--compress-program"
                            || arg.starts_with("--compress-program=")
                            || short_cluster_contains(arg, 'o')
                        {
                            return Err(format!(
                                "`sort {arg}` file output or external command is forbidden in read-only mode."
                            ));
                        }
                    }
                }
                "uniq" => {
                    validate_uniq_args(&cmd_tokens[1..])?;
                }
                "tree" => {
                    for arg in &cmd_tokens[1..] {
                        if arg == "--" {
                            break;
                        }
                        if arg == "--output"
                            || arg.starts_with("--output=")
                            || short_cluster_contains(arg, 'o')
                        {
                            return Err(format!(
                                "`tree {arg}` file output is forbidden in read-only mode."
                            ));
                        }
                    }
                }
                "printf" => {
                    for arg in &cmd_tokens[1..] {
                        if arg == "--" {
                            break;
                        }
                        if short_cluster_contains(arg, 'v') {
                            return Err(format!(
                                "`printf {arg}` shell variable mutation is forbidden in read-only mode."
                            ));
                        }
                    }
                }
                _ => {}
            }
            continue;
        }

        return Err(format!(
            "Command `{cmd0}` is blocked in read-only specialist mode. \
             Use `read_file` or read-only inspection commands (`rg`, `git diff/log/status/show`, `ls`, `find`)."
        ));
    }

    Ok(())
}
