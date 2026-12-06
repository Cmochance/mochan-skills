//! Lexical Git hook-bypass protection (`--no-verify`, `-n` short clusters,
//! `-c core.hooksPath=`, `include.path`, `GIT_CONFIG_*`, and static `echo/printf | sh`).
//!
//! Reference: affaan-m/ECC@4adeee6 (scripts/hooks/block-no-verify.js, MIT)

use std::collections::HashMap;
use std::env;

pub const PROTECTED_GIT_SUBCMDS: &[&str] =
    &["commit", "push", "merge", "cherry-pick", "rebase", "am"];

const COMMIT_OPTIONS_WITH_VALUE: &[&str] = &[
    "-m",
    "--message",
    "-F",
    "--file",
    "-C",
    "--reuse-message",
    "-c",
    "--reedit-message",
    "--author",
    "--date",
    "--template",
    "--fixup",
    "--squash",
    "--pathspec-from-file",
    "--trailer",
];

const COMMIT_OPTIONS_WITH_INLINE_VALUE: &[&str] = &[
    "--message=",
    "--file=",
    "--reuse-message=",
    "--reedit-message=",
    "--author=",
    "--date=",
    "--template=",
    "--fixup=",
    "--squash=",
    "--pathspec-from-file=",
    "--trailer=",
];

const PUSH_OPTIONS_WITH_VALUE: &[&str] =
    &["-o", "--push-option", "--receive-pack", "--exec", "--repo"];
const MERGE_OPTIONS_WITH_VALUE: &[&str] = &[
    "-m",
    "-F",
    "--file",
    "-s",
    "--strategy",
    "-X",
    "--strategy-option",
    "--into-name",
];
const REBASE_OPTIONS_WITH_VALUE: &[&str] = &[
    "--onto",
    "-s",
    "--strategy",
    "-X",
    "--strategy-option",
    "--exec",
    "-x",
    "--empty",
];
const CHERRY_PICK_OPTIONS_WITH_VALUE: &[&str] = &[
    "-s",
    "--strategy",
    "-X",
    "--strategy-option",
    "-m",
    "--mainline",
];
const AM_OPTIONS_WITH_VALUE: &[&str] = &[
    "--directory",
    "--exclude",
    "--include",
    "-C",
    "-p",
    "--whitespace",
    "--quoted-cr",
    "--patch-format",
    "--resolvemsg",
    "--empty",
];

/// Return true ONLY when host process env `AGY_ALLOW_NO_VERIFY` grants an explicit user override.
/// Inline command-line `AGY_ALLOW_NO_VERIFY=1` inside `seg_env` is intentionally NOT honored
/// so agents or prompt injections cannot self-exempt.
pub fn is_no_verify_env_exempt(_seg_env: &HashMap<String, String>) -> bool {
    let check = |v: &str| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes");
    env::var("AGY_ALLOW_NO_VERIFY").is_ok_and(|v| check(&v))
}

/// Git config keys that redirect or disable Git hooks (`core.hooksPath`, `include.path`, `includeIf.*.path`).
pub fn is_hook_redirect_config_key(raw_key: &str) -> bool {
    let key = raw_key
        .split_once('=')
        .map_or(raw_key, |(k, _)| k)
        .trim()
        .to_ascii_lowercase();
    if key == "core.hookspath" || key == "include.path" {
        return true;
    }
    key.starts_with("includeif.") && key.ends_with(".path") && key.len() > "includeif..path".len()
}

/// Fail closed on any `alias.*` override because quoted/escaped values (`alias.x="am"`,
/// `alias.x=a\m`), shell `!` escapes, or alias chains can invoke protected commands unseen.
fn is_alias_config_key(raw_key: &str) -> bool {
    raw_key
        .split_once('=')
        .map_or(raw_key, |(k, _)| k)
        .trim()
        .to_ascii_lowercase()
        .starts_with("alias.")
}

fn check_git_env_hook_redirect(seg_env: &HashMap<String, String>) -> Option<String> {
    for cfg_var in ["GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM"] {
        if seg_env.get(cfg_var).is_some_and(|v| !v.trim().is_empty()) {
            return Some(format!(
                "Blocked Git config redirection via `{cfg_var}`. Fix hook issues instead of bypassing Git hooks."
            ));
        }
    }

    if let Some(count_raw) = seg_env.get("GIT_CONFIG_COUNT") {
        let trimmed = count_raw.trim().trim_start_matches('+');
        if let Ok(count) = trimmed.parse::<usize>()
            && count > 0
            && count <= seg_env.len()
        {
            for i in 0..count {
                let key_name = format!("GIT_CONFIG_KEY_{i}");
                let val_name = format!("GIT_CONFIG_VALUE_{i}");
                let Some(key_val) = seg_env.get(&key_name) else {
                    break;
                };
                if !seg_env.contains_key(&val_name) {
                    break;
                }
                if is_hook_redirect_config_key(key_val) || is_alias_config_key(key_val) {
                    return Some(format!(
                        "Blocked Git hook redirect/alias via `GIT_CONFIG_KEY_{i}={key_val}`. Fix hook issues instead of bypassing Git hooks."
                    ));
                }
            }
        }
    }

    if let Some(params) = seg_env.get("GIT_CONFIG_PARAMETERS") {
        // Scan quoted or bare `key=value` entries inside GIT_CONFIG_PARAMETERS.
        let lower = params.to_ascii_lowercase();
        if lower.contains("core.hookspath")
            || lower.contains("include.path")
            || lower.contains("alias.")
            || (lower.contains("includeif.") && lower.contains(".path"))
        {
            return Some(
                "Blocked Git hook redirect/alias via `GIT_CONFIG_PARAMETERS`. Fix hook issues instead of bypassing Git hooks."
                    .to_string(),
            );
        }
    }

    None
}

fn option_consumes_next_value(value: &str, options_with_value: &[&str]) -> bool {
    if options_with_value.contains(&value) {
        return true;
    }
    if !value.starts_with("--") || value.len() <= 2 || value.contains('=') {
        return false;
    }
    let mut matches = 0usize;
    for opt in options_with_value {
        if opt.starts_with("--") && opt.starts_with(value) {
            matches += 1;
        }
    }
    matches == 1
}

/// Classify combined short-option tokens for `git commit`:
/// - Value-taking shorts: `m`, `F`, `C`, `c`, `t`
/// - Optional inline-value shorts: `u`, `S` (rest of token is their value, e.g. `-uno`, `-Skeyn`)
fn is_commit_no_verify_short_flag(value: &str) -> bool {
    if !value.starts_with('-') || value.starts_with("--") || value == "-" {
        return false;
    }
    for ch in value[1..].chars() {
        if ch == 'n' {
            return true;
        }
        if matches!(ch, 'm' | 'F' | 'C' | 'c' | 't' | 'u' | 'S') {
            return false;
        }
    }
    false
}

fn commit_short_consumes_next(value: &str) -> bool {
    if !value.starts_with('-') || value.starts_with("--") || value == "-" {
        return false;
    }
    let chars: Vec<char> = value[1..].chars().collect();
    for (i, &ch) in chars.iter().enumerate() {
        if matches!(ch, 'm' | 'F' | 'C' | 'c' | 't') {
            return i + 1 == chars.len();
        }
        if matches!(ch, 'u' | 'S') {
            return false;
        }
    }
    false
}

fn commit_option_consumes_next(value: &str) -> bool {
    if is_commit_no_verify_short_flag(value) {
        return false;
    }
    if COMMIT_OPTIONS_WITH_INLINE_VALUE
        .iter()
        .any(|p| value.starts_with(p))
    {
        return false;
    }
    option_consumes_next_value(value, COMMIT_OPTIONS_WITH_VALUE)
        || commit_short_consumes_next(value)
}

/// Classify combined short-option tokens for `git am`:
/// - Value-taking shorts: `C`, `p` (swallow the rest of the token as their argument, e.g. `-C1`, `-p1`)
/// - Optional inline-value short: `S` (`--gpg-sign[=<key-id>]`, e.g. `-Skeyn`)
///
/// Unlike `git commit`, `-m` (`--message-id`), `-c` (`--scissors`), and `-u` (`--utf8`)
/// are boolean flags in `git am`, so `-mn`, `-cn`, and `-un` invoke `-n` (`--no-verify`).
fn is_am_no_verify_short_flag(value: &str) -> bool {
    if !value.starts_with('-') || value.starts_with("--") || value == "-" {
        return false;
    }
    for ch in value[1..].chars() {
        if ch == 'n' {
            return true;
        }
        if matches!(ch, 'C' | 'p' | 'S') {
            return false;
        }
    }
    false
}

fn am_short_consumes_next(value: &str) -> bool {
    if !value.starts_with('-') || value.starts_with("--") || value == "-" {
        return false;
    }
    let mut chars = value[1..].chars();
    while let Some(ch) = chars.next() {
        if matches!(ch, 'C' | 'p') {
            return chars.next().is_none();
        }
        if ch == 'S' {
            return false;
        }
    }
    false
}

/// Git accepts unambiguous long-option prefixes. For subcommands with `--verbose`
/// (`commit`, `push`, `rebase`), `--no-veri`..`--no-verify` resolve to `--no-verify`
/// while `--no-v`..`--no-ver` are rejected by Git as ambiguous with `--no-verbose`.
/// For `git merge`, `--[no-]verify-signatures` also makes `--no-veri`..`--no-verif`
/// ambiguous so only exact `--no-verify` resolves. For `git am`, which has neither
/// `--verbose` nor `--verify-signatures`, `--no-v` itself (as well as `--no-ve` and
/// `--no-ver`) is an actual unambiguous hook bypass.
/// Refusing all prefixes from `--no-v` up to `--no-verify` blocks every real bypass
/// abbreviation across all protected subcommands without false positives.
pub fn is_no_verify_long_flag(value: &str) -> bool {
    value.len() >= "--no-v".len() && "--no-verify".starts_with(value)
}

/// Check a `git` command token list and segment environment for hook bypass attempts.
pub fn check_git_no_verify(tokens: &[String], seg_env: &HashMap<String, String>) -> (bool, String) {
    if is_no_verify_env_exempt(seg_env) {
        return (true, String::new());
    }

    if let Some(reason) = check_git_env_hook_redirect(seg_env) {
        return (false, reason);
    }

    // 1. Walk git global options before the subcommand to catch `-c core.hooksPath=...`,
    //    `--config-env=core.hooksPath=...`, `-c include.path=...`, `-c includeIf.*.path=...`.
    let n = tokens.len();
    let mut idx = 1usize;
    let mut subcmd: Option<&str> = None;
    let mut rest_start = n;

    while idx < n {
        let tok = tokens[idx].as_str();
        if tok == "-c" && idx + 1 < n {
            let kv = tokens[idx + 1].as_str();
            if is_hook_redirect_config_key(kv) || is_alias_config_key(kv) {
                return (
                    false,
                    format!(
                        "Blocked `git -c {kv}` (Git hook redirect/alias bypass). Fix hook issues instead of bypassing Git hooks (set host env AGY_ALLOW_NO_VERIFY=1 for explicit override)."
                    ),
                );
            }
            idx += 2;
            continue;
        }
        if tok == "--config-env" && idx + 1 < n {
            let kv = tokens[idx + 1].as_str();
            // Fail closed on any `alias.*` via --config-env because its value comes indirectly from an env var.
            if is_hook_redirect_config_key(kv) || is_alias_config_key(kv) {
                return (
                    false,
                    format!(
                        "Blocked `git --config-env {kv}` (Git hook redirect/alias bypass). Fix hook issues instead of bypassing Git hooks."
                    ),
                );
            }
            idx += 2;
            continue;
        }
        if let Some(kv) = tok.strip_prefix("-c")
            && !kv.is_empty()
        {
            if is_hook_redirect_config_key(kv) || is_alias_config_key(kv) {
                return (
                    false,
                    format!(
                        "Blocked `git {tok}` (Git hook redirect/alias bypass). Fix hook issues instead of bypassing Git hooks."
                    ),
                );
            }
            idx += 1;
            continue;
        }
        if let Some(kv) = tok.strip_prefix("--config-env=") {
            if is_hook_redirect_config_key(kv) || is_alias_config_key(kv) {
                return (
                    false,
                    format!(
                        "Blocked `git {tok}` (Git hook redirect/alias bypass). Fix hook issues instead of bypassing Git hooks."
                    ),
                );
            }
            idx += 1;
            continue;
        }
        if matches!(
            tok,
            "-C" | "--git-dir" | "--work-tree" | "--namespace" | "--super-prefix" | "--attr-source"
        ) && idx + 1 < n
        {
            idx += 2;
            continue;
        }
        if tok.starts_with('-') {
            idx += 1;
            continue;
        }
        subcmd = Some(tok);
        rest_start = idx + 1;
        break;
    }

    let Some(sub) = subcmd else {
        return (true, String::new());
    };
    if !PROTECTED_GIT_SUBCMDS.contains(&sub) {
        return (true, String::new());
    }

    let rest = &tokens[rest_start..];
    let mut skip_next = false;
    for arg in rest {
        if skip_next {
            skip_next = false;
            continue;
        }
        if arg == "--" {
            break;
        }
        if is_no_verify_long_flag(arg) {
            return (
                false,
                format!(
                    "Blocked `git {sub} {arg}`: skipping Git hooks via `--no-verify` is prohibited. Fix hook issues directly (or set AGY_ALLOW_NO_VERIFY=1 for explicit override)."
                ),
            );
        }
        if sub == "commit" && is_commit_no_verify_short_flag(arg) {
            return (
                false,
                format!(
                    "Blocked `git commit {arg}`: `-n` (`--no-verify`) skips pre-commit/commit-msg hooks. Fix hook issues directly (or set AGY_ALLOW_NO_VERIFY=1 for explicit override)."
                ),
            );
        }
        if sub == "am" && is_am_no_verify_short_flag(arg) {
            return (
                false,
                format!(
                    "Blocked `git am {arg}`: `-n` (`--no-verify`) skips pre-applypatch/applypatch-msg hooks. Fix hook issues directly (or set AGY_ALLOW_NO_VERIFY=1 for explicit override)."
                ),
            );
        }

        let consumes = match sub {
            "commit" => commit_option_consumes_next(arg),
            "push" => option_consumes_next_value(arg, PUSH_OPTIONS_WITH_VALUE),
            "merge" => option_consumes_next_value(arg, MERGE_OPTIONS_WITH_VALUE),
            "rebase" => option_consumes_next_value(arg, REBASE_OPTIONS_WITH_VALUE),
            "cherry-pick" => option_consumes_next_value(arg, CHERRY_PICK_OPTIONS_WITH_VALUE),
            "am" => {
                option_consumes_next_value(arg, AM_OPTIONS_WITH_VALUE)
                    || am_short_consumes_next(arg)
            }
            _ => false,
        };
        if consumes {
            skip_next = true;
        }
    }

    (true, String::new())
}

/// Static extraction for simple literal `echo ... | sh` or `printf ... | sh` pipelines
/// so piped bypass commands are inspected through `check_run_command`.
pub fn extract_piped_shell_literal(prev_tokens: &[String]) -> Option<String> {
    if prev_tokens.is_empty() {
        return None;
    }
    let cmd = prev_tokens[0]
        .rsplit('/')
        .next()
        .unwrap_or(prev_tokens[0].as_str());
    match cmd {
        "echo" => {
            let mut idx = 1usize;
            while idx < prev_tokens.len() {
                let t = prev_tokens[idx].as_str();
                if t == "--" {
                    idx += 1;
                    break;
                }
                if t.starts_with('-')
                    && t.len() > 1
                    && t[1..].chars().all(|c| matches!(c, 'n' | 'e' | 'E'))
                {
                    idx += 1;
                    continue;
                }
                break;
            }
            if idx >= prev_tokens.len() {
                return None;
            }
            Some(prev_tokens[idx..].join(" "))
        }
        "printf" => {
            let mut idx = 1usize;
            if prev_tokens.get(idx).map(String::as_str) == Some("--") {
                idx += 1;
            }
            let fmt = prev_tokens.get(idx)?;
            let args = &prev_tokens[idx + 1..];
            Some(expand_simple_printf(fmt, args))
        }
        _ => None,
    }
}

fn expand_simple_printf(fmt: &str, args: &[String]) -> String {
    let mut out = String::new();
    let chars: Vec<char> = fmt.chars().collect();
    let mut arg_idx = 0usize;
    let mut i = 0usize;
    let max_passes = if args.is_empty() { 1 } else { args.len() + 1 };

    for _ in 0..max_passes {
        i = 0;
        let start_arg = arg_idx;
        while i < chars.len() {
            if chars[i] == '\\' && i + 1 < chars.len() {
                match chars[i + 1] {
                    'n' => {
                        out.push('\n');
                        i += 2;
                    }
                    't' => {
                        out.push('\t');
                        i += 2;
                    }
                    '\\' => {
                        out.push('\\');
                        i += 2;
                    }
                    'x' if i + 3 < chars.len() => {
                        let hex: String = chars[i + 2..i + 4].iter().collect();
                        if let Ok(b) = u8::from_str_radix(&hex, 16) {
                            out.push(b as char);
                            i += 4;
                        } else {
                            out.push('x');
                            i += 2;
                        }
                    }
                    c if ('0'..='7').contains(&c) => {
                        // Decode POSIX printf octal escape (\0NNN or \NNN, up to 3 octal digits after optional leading 0).
                        let mut j = i + 1;
                        if chars[j] == '0'
                            && j + 1 < chars.len()
                            && ('0'..='7').contains(&chars[j + 1])
                        {
                            j += 1;
                        }
                        let mut val = 0u32;
                        let mut digits = 0usize;
                        while j < chars.len() && digits < 3 && ('0'..='7').contains(&chars[j]) {
                            val = val * 8 + (chars[j] as u32 - '0' as u32);
                            j += 1;
                            digits += 1;
                        }
                        if digits > 0 && val <= 0x7f {
                            out.push((val as u8) as char);
                        }
                        i = j;
                    }
                    other => {
                        out.push(other);
                        i += 2;
                    }
                }
                continue;
            }
            if chars[i] == '%' && i + 1 < chars.len() {
                match chars[i + 1] {
                    '%' => {
                        out.push('%');
                        i += 2;
                        continue;
                    }
                    's' | 'b' => {
                        if let Some(a) = args.get(arg_idx) {
                            out.push_str(a);
                        }
                        arg_idx += 1;
                        i += 2;
                        continue;
                    }
                    'c' => {
                        if let Some(a) = args.get(arg_idx)
                            && let Some(ch) = a.chars().next()
                        {
                            out.push(ch);
                        }
                        arg_idx += 1;
                        i += 2;
                        continue;
                    }
                    _ => {}
                }
            }
            out.push(chars[i]);
            i += 1;
        }
        if arg_idx >= args.len() || arg_idx == start_arg {
            break;
        }
    }
    let _ = i;
    out
}
