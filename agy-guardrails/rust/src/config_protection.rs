//! Linter/formatter config protection guard.
//!
//! Reference: affaan-m/ECC@4adeee6 (scripts/hooks/config-protection.js, MIT)

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Map, Value};

const PROTECTED_EXACT: &[&str] = &[
    // ESLint
    ".eslintrc",
    ".eslintrc.js",
    ".eslintrc.cjs",
    ".eslintrc.json",
    ".eslintrc.yml",
    ".eslintrc.yaml",
    "eslint.config.js",
    "eslint.config.mjs",
    "eslint.config.cjs",
    "eslint.config.ts",
    "eslint.config.mts",
    "eslint.config.cts",
    ".eslintignore",
    // Prettier
    ".prettierrc",
    ".prettierrc.js",
    ".prettierrc.cjs",
    ".prettierrc.json",
    ".prettierrc.yml",
    ".prettierrc.yaml",
    "prettier.config.js",
    "prettier.config.cjs",
    "prettier.config.mjs",
    ".prettierignore",
    // Biome
    "biome.json",
    "biome.jsonc",
    ".biome.json",
    ".biome.jsonc",
    // Ruff (Python)
    ".ruff.toml",
    "ruff.toml",
    // Rust (Clippy / Rustfmt)
    "clippy.toml",
    ".clippy.toml",
    "rustfmt.toml",
    ".rustfmt.toml",
    // Shell / Style / Markdown
    ".shellcheckrc",
    ".stylelintrc",
    ".stylelintrc.json",
    ".stylelintrc.yml",
    ".stylelintrc.yaml",
    ".stylelintrc.js",
    ".stylelintrc.cjs",
    ".stylelintrc.mjs",
    "stylelint.config.js",
    "stylelint.config.cjs",
    "stylelint.config.mjs",
    "stylelint.config.ts",
    "stylelint.config.mts",
    "stylelint.config.cts",
    ".stylelintignore",
    ".markdownlint.json",
    ".markdownlint.jsonc",
    ".markdownlint.yaml",
    ".markdownlint.yml",
    ".markdownlint.cjs",
    ".markdownlint.mjs",
    ".markdownlintrc",
    ".markdownlint-cli2.jsonc",
    ".markdownlint-cli2.yaml",
    ".markdownlint-cli2.cjs",
    ".markdownlint-cli2.mjs",
    ".markdownlintignore",
];

fn split_config_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^(eslint|prettier|stylelint|commitlint|oxlint)\.config(\.[A-Za-z0-9_-]+)*\.(js|mjs|cjs|ts|mts|cts)$",
        )
        .unwrap_or_else(|_| unreachable!("static regex must compile"))
    })
}

fn rc_variant_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^\.(eslintrc|prettierrc|stylelintrc|markdownlintrc)(\.[A-Za-z0-9_-]+)*\.(js|cjs|mjs|ts|mts|cts|json|jsonc|json5|yml|yaml|toml)$",
        )
        .unwrap_or_else(|_| unreachable!("static regex must compile"))
    })
}

/// Match case-insensitively to prevent macOS APFS case-variant bypasses (e.g. `.ESLINTRC.JS`).
pub fn is_protected_config_name(basename: &str) -> bool {
    let lower = basename.to_ascii_lowercase();
    PROTECTED_EXACT.contains(&lower.as_str())
        || split_config_regex().is_match(basename)
        || rc_variant_regex().is_match(basename)
}

/// Extract all candidate target file paths from tool arguments, including batch `edits[].file_path`.
pub fn extract_target_paths(args: &Map<String, Value>, cwd: &Path) -> Vec<PathBuf> {
    let mut raw_paths: Vec<String> = Vec::new();
    for key in [
        "Path",
        "TargetFile",
        "path",
        "file_path",
        "target_file",
        "file",
    ] {
        if let Some(s) = args.get(key).and_then(Value::as_str)
            && !s.trim().is_empty()
        {
            raw_paths.push(s.trim().to_string());
        }
    }
    if let Some(edits) = args.get("edits").and_then(Value::as_array) {
        for edit in edits {
            if let Some(obj) = edit.as_object() {
                for key in ["file_path", "path", "Path", "TargetFile"] {
                    if let Some(s) = obj.get(key).and_then(Value::as_str)
                        && !s.trim().is_empty()
                    {
                        raw_paths.push(s.trim().to_string());
                    }
                }
            }
        }
    }

    let mut out = Vec::new();
    for raw in raw_paths {
        let p = PathBuf::from(&raw);
        let resolved = if p.is_absolute() { p } else { cwd.join(p) };
        if !out.contains(&resolved) {
            out.push(resolved);
        }
    }
    out
}

/// Block writes to existing protected linter/formatter configs while allowing first-time creation.
/// Uses `symlink_metadata` (lstat) and ALSO inspects symlinks whose target resolves to a protected
/// config basename (defeating `safe.json -> .eslintrc.json` aliases).
pub fn check_protected_config_write(target: &Path) -> (bool, String) {
    let base = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();

    if is_protected_config_name(base) {
        return match fs::symlink_metadata(target) {
            Err(e) if e.kind() == ErrorKind::NotFound => (true, String::new()),
            Ok(_) | Err(_) => (
                false,
                format!(
                    "BLOCKED: Modifying existing linter/formatter config '{base}' is prohibited. Fix source code to satisfy lint/format checks instead of weakening config (set AGY_ALLOW_CONFIG_EDIT=1 for explicit user-approved config updates)."
                ),
            ),
        };
    }

    // Even if `target` itself has a benign name (e.g. `safe.json`), check whether it is a symlink
    // pointing to an existing protected config file.
    if let Ok(meta) = fs::symlink_metadata(target)
        && meta.file_type().is_symlink()
    {
        let resolved_opt = fs::canonicalize(target).ok().or_else(|| {
            fs::read_link(target).ok().map(|link| {
                if link.is_absolute() {
                    link
                } else {
                    target.parent().unwrap_or_else(|| Path::new(".")).join(link)
                }
            })
        });
        if let Some(resolved) = resolved_opt
            && let Some(rbase) = resolved.file_name().and_then(|s| s.to_str())
            && is_protected_config_name(rbase)
        {
            return (
                false,
                format!(
                    "BLOCKED: Symlink '{base}' targets protected linter/formatter config '{rbase}'. Fix source code instead of weakening config (set AGY_ALLOW_CONFIG_EDIT=1 for explicit user-approved config updates)."
                ),
            );
        }
    }

    (true, String::new())
}

fn unquote_shell_token(tok: &str) -> String {
    let mut out = String::with_capacity(tok.len());
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = tok.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && !in_single {
            if let Some(next) = chars.next() {
                out.push(next);
            }
            continue;
        }
        if c == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if c == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        out.push(c);
    }
    out
}

fn split_shell_segments_basic(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && !in_single {
            cur.push(c);
            if let Some(next) = chars.next() {
                cur.push(next);
            }
            continue;
        }
        if c == '\'' && !in_double {
            in_single = !in_single;
            cur.push(c);
            continue;
        }
        if c == '"' && !in_single {
            in_double = !in_double;
            cur.push(c);
            continue;
        }
        if !in_single && !in_double {
            if matches!(c, ';' | '\n') {
                if !cur.trim().is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                continue;
            }
            if c == '&' && chars.peek() == Some(&'&') {
                chars.next();
                if !cur.trim().is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                continue;
            }
            if c == '|' {
                // Preserve POSIX noclobber redirection `>|` inside the same segment.
                if cur.ends_with('>') {
                    cur.push(c);
                    continue;
                }
                if chars.peek() == Some(&'|') {
                    chars.next();
                }
                if !cur.trim().is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                continue;
            }
        }
        cur.push(c);
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

fn split_shell_words_unquoted(seg: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = seg.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && !in_single {
            if let Some(next) = chars.next() {
                cur.push(next);
            }
            continue;
        }
        if c == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if c == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if !in_single && !in_double && c.is_ascii_whitespace() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            continue;
        }
        cur.push(c);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Detect shell redirections (`>`, `>>`, `>|`, `<>`, `&>`), `tee`, `sed -i`, `perl -pi`,
/// `cp`/`mv`/`rm` mutating an existing protected config file, with quote unquoting & `cd` tracking.
pub fn check_shell_config_mutation(cmd: &str, cwd: &Path) -> (bool, String) {
    static REDIR_RE: OnceLock<Regex> = OnceLock::new();
    let redir_re = REDIR_RE.get_or_init(|| {
        Regex::new(r"(?:^|[\s;|&])(?:1?(?:>>|>\||>|<>)|&>)\s*([^\s;|&]+)")
            .unwrap_or_else(|_| unreachable!("static regex must compile"))
    });

    let mut cur_dir = cwd.to_path_buf();
    for seg in split_shell_segments_basic(cmd) {
        let words = split_shell_words_unquoted(&seg);
        if words.is_empty() {
            continue;
        }
        let mut idx = 0usize;
        while idx < words.len() && words[idx].contains('=') && !words[idx].starts_with('-') {
            idx += 1;
        }
        if idx < words.len() {
            let cmd0 = words[idx]
                .trim_start_matches('(')
                .rsplit('/')
                .next()
                .unwrap_or("");
            if cmd0 == "cd" {
                if let Some(next) = words.get(idx + 1)
                    && !next.starts_with('-')
                    && !next.starts_with('$')
                {
                    let p = PathBuf::from(next);
                    cur_dir = if p.is_absolute() { p } else { cur_dir.join(p) };
                }
                continue;
            }
        }

        // 1. Check redirection targets in this segment (unquoting quote-concatenation & escapes).
        for caps in redir_re.captures_iter(&seg) {
            if let Some(m) = caps.get(1) {
                let raw = unquote_shell_token(m.as_str());
                if raw.is_empty() || raw == "/dev/null" || raw.starts_with('$') {
                    continue;
                }
                let p = if Path::new(&raw).is_absolute() {
                    PathBuf::from(&raw)
                } else {
                    cur_dir.join(&raw)
                };
                let (ok, reason) = check_protected_config_write(&p);
                if !ok {
                    return (false, reason);
                }
            }
        }

        // 2. Check mutating commands (`sed -i`, `perl -pi/-i`, `tee`, `cp`, `mv`, `rm`, `unlink`, `truncate`).
        if idx < words.len() {
            let cmd0 = words[idx]
                .trim_start_matches('(')
                .rsplit('/')
                .next()
                .unwrap_or("");
            let args = &words[idx + 1..];
            let is_mutator = match cmd0 {
                "sed" => args.iter().any(|a| a == "-i" || a.starts_with("-i")),
                "perl" => args.iter().any(|a| {
                    a == "-i"
                        || a.starts_with("-i")
                        || (a.starts_with('-') && !a.starts_with("--") && a.contains('i'))
                }),
                "tee" | "cp" | "mv" | "rm" | "unlink" | "truncate" => true,
                _ => false,
            };
            if is_mutator {
                for tok in args {
                    if tok.is_empty() || tok.starts_with('-') {
                        continue;
                    }
                    let p = if Path::new(tok).is_absolute() {
                        PathBuf::from(tok)
                    } else {
                        cur_dir.join(tok)
                    };
                    let (ok, reason) = check_protected_config_write(&p);
                    if !ok {
                        return (false, reason);
                    }
                }
            }
        }
    }

    (true, String::new())
}
