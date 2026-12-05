//! 0-Token deterministic static danger scanner with language-aware comment/string handling.

use std::collections::BTreeSet;

use crate::diff::{DiffSummary, Lang};

pub const MAX_EMITTED_FLAGS: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FlagSeverity {
    High,
    Medium,
    Info,
}

impl FlagSeverity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Medium => "medium",
            Self::Info => "info",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticFlag {
    pub category: &'static str,
    pub severity: FlagSeverity,
    pub file: String,
    pub line: u32,
    pub in_test: bool,
    pub snippet: String,
}

#[derive(Debug, Clone, Default)]
pub struct StaticScanResult {
    pub flags: Vec<StaticFlag>,
    pub total_count: usize,
    pub flags_truncated: bool,
    pub prod_high_count: usize,
    pub prod_medium_count: usize,
    pub prod_unsafe_count: usize,
    pub prod_destructive_fs_count: usize,
    pub prod_secret_count: usize,
    pub linter_config_tamper_count: usize,
    /// Complete prod file sets decoupled from `MAX_EMITTED_FLAGS` display cap.
    pub prod_security_files: BTreeSet<String>,
    pub prod_pitfall_files: BTreeSet<String>,
}

/// Scan effective non-doc code additions for deterministic danger patterns.
pub fn scan_static_flags(summary: &DiffSummary) -> StaticScanResult {
    let mut res = StaticScanResult::default();
    let mut all_flags: Vec<StaticFlag> = Vec::new();

    for file in &summary.files {
        // Flag modifications or deletions of existing linter/formatter/ignore config files (ECC config-protection).
        if !file.is_binary
            && !file.is_new_file
            && (!file.added_lines.is_empty()
                || !file.removed_lines.is_empty()
                || file.is_deleted_file)
            && is_linter_or_formatter_config(&file.path)
        {
            res.linter_config_tamper_count += 1;
            res.prod_security_files.insert(file.path.clone());
            let first_line = file.added_lines.first().map_or(1, |l| l.line);
            record_flag(
                &mut res,
                &mut all_flags,
                "linter-config-tamper",
                FlagSeverity::Medium,
                &file.path,
                first_line,
                false,
                &format!("modified existing linter/formatter config `{}`", file.path),
            );
        }

        if !file.is_effective_code() {
            continue;
        }
        for dl in &file.added_lines {
            let trimmed = dl.text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let in_test = file.is_test_file || dl.in_test_context;

            // Debug / unfinished markers (allowed inside comments too).
            if trimmed.contains("FIXME") || trimmed.contains("HACK") {
                record_flag(
                    &mut res,
                    &mut all_flags,
                    "debug-leftover",
                    FlagSeverity::Info,
                    &file.path,
                    dl.line,
                    in_test,
                    trimmed,
                );
            }

            if is_comment_only(trimmed, file.lang) {
                continue;
            }

            let code = strip_comments(trimmed, file.lang);
            let masked = mask_string_literals(&code, file.lang);

            // 0-Token hardcoded secret scan across all code languages (ECC pre-bash-commit-quality).
            if let Some(secret_kind) = detect_hardcoded_secret(&code) {
                let sev = if in_test {
                    FlagSeverity::Info
                } else {
                    res.prod_secret_count += 1;
                    res.prod_security_files.insert(file.path.clone());
                    FlagSeverity::High
                };
                record_flag(
                    &mut res,
                    &mut all_flags,
                    "hardcoded-secret",
                    sev,
                    &file.path,
                    dl.line,
                    in_test,
                    secret_kind,
                );
            }

            match file.lang {
                Lang::Rust => {
                    if masked.contains(".unwrap()") || masked.contains(".expect(") {
                        let sev = if in_test {
                            FlagSeverity::Info
                        } else {
                            res.prod_pitfall_files.insert(file.path.clone());
                            FlagSeverity::High
                        };
                        record_flag(
                            &mut res,
                            &mut all_flags,
                            "rust-unwrap-expect",
                            sev,
                            &file.path,
                            dl.line,
                            in_test,
                            trimmed,
                        );
                    }
                    if contains_word(&masked, "unsafe") {
                        let sev = if in_test {
                            FlagSeverity::Info
                        } else {
                            res.prod_unsafe_count += 1;
                            res.prod_security_files.insert(file.path.clone());
                            res.prod_pitfall_files.insert(file.path.clone());
                            FlagSeverity::High
                        };
                        record_flag(
                            &mut res,
                            &mut all_flags,
                            "rust-unsafe",
                            sev,
                            &file.path,
                            dl.line,
                            in_test,
                            trimmed,
                        );
                    }
                    if masked.contains("todo!(") || masked.contains("unimplemented!(") {
                        let sev = if in_test {
                            FlagSeverity::Info
                        } else {
                            res.prod_pitfall_files.insert(file.path.clone());
                            FlagSeverity::High
                        };
                        record_flag(
                            &mut res,
                            &mut all_flags,
                            "rust-unimplemented",
                            sev,
                            &file.path,
                            dl.line,
                            in_test,
                            trimmed,
                        );
                    }
                    if masked.contains("dbg!(") {
                        record_flag(
                            &mut res,
                            &mut all_flags,
                            "debug-leftover",
                            FlagSeverity::Info,
                            &file.path,
                            dl.line,
                            in_test,
                            trimmed,
                        );
                    }
                    if masked.contains("Command::new") {
                        let sev = if in_test {
                            FlagSeverity::Info
                        } else {
                            res.prod_security_files.insert(file.path.clone());
                            FlagSeverity::Medium
                        };
                        record_flag(
                            &mut res,
                            &mut all_flags,
                            "process-exec",
                            sev,
                            &file.path,
                            dl.line,
                            in_test,
                            trimmed,
                        );
                    }
                    if masked.contains("remove_dir_all")
                        || (code.contains("\"--force\"") && !is_benign_output_line(&masked))
                    {
                        let sev = if in_test {
                            FlagSeverity::Info
                        } else {
                            res.prod_destructive_fs_count += 1;
                            res.prod_security_files.insert(file.path.clone());
                            FlagSeverity::High
                        };
                        record_flag(
                            &mut res,
                            &mut all_flags,
                            "destructive-fs",
                            sev,
                            &file.path,
                            dl.line,
                            in_test,
                            trimmed,
                        );
                    }
                }
                Lang::Python => {
                    if masked.contains("subprocess.")
                        || masked.contains("os.system(")
                        || contains_standalone_call(&masked, "eval")
                        || contains_standalone_call(&masked, "exec")
                    {
                        let sev = if in_test {
                            FlagSeverity::Info
                        } else {
                            res.prod_security_files.insert(file.path.clone());
                            FlagSeverity::Medium
                        };
                        record_flag(
                            &mut res,
                            &mut all_flags,
                            "process-exec",
                            sev,
                            &file.path,
                            dl.line,
                            in_test,
                            trimmed,
                        );
                    }
                    if masked.contains("shutil.rmtree")
                        || (code.contains("\"--force\"") && !is_benign_output_line(&masked))
                    {
                        let sev = if in_test {
                            FlagSeverity::Info
                        } else {
                            res.prod_destructive_fs_count += 1;
                            res.prod_security_files.insert(file.path.clone());
                            FlagSeverity::High
                        };
                        record_flag(
                            &mut res,
                            &mut all_flags,
                            "destructive-fs",
                            sev,
                            &file.path,
                            dl.line,
                            in_test,
                            trimmed,
                        );
                    }
                    let mtrim = masked.trim();
                    if mtrim == "except:" || mtrim.starts_with("except:") {
                        let sev = if in_test {
                            FlagSeverity::Info
                        } else {
                            res.prod_pitfall_files.insert(file.path.clone());
                            FlagSeverity::Medium
                        };
                        record_flag(
                            &mut res,
                            &mut all_flags,
                            "silent-swallow",
                            sev,
                            &file.path,
                            dl.line,
                            in_test,
                            trimmed,
                        );
                    }
                }
                Lang::TypeScript | Lang::JavaScript => {
                    if code.contains("child_process")
                        || contains_standalone_call(&masked, "eval")
                        || masked.contains("execSync(")
                        || masked.contains("spawnSync(")
                        || masked.contains("execFile(")
                    {
                        let sev = if in_test {
                            FlagSeverity::Info
                        } else {
                            res.prod_security_files.insert(file.path.clone());
                            FlagSeverity::Medium
                        };
                        record_flag(
                            &mut res,
                            &mut all_flags,
                            "process-exec",
                            sev,
                            &file.path,
                            dl.line,
                            in_test,
                            trimmed,
                        );
                    }
                    if masked.contains("rmSync(")
                        || masked.contains("force: true")
                        || (code.contains("\"--force\"") && !is_benign_output_line(&masked))
                    {
                        let sev = if in_test {
                            FlagSeverity::Info
                        } else {
                            res.prod_destructive_fs_count += 1;
                            res.prod_security_files.insert(file.path.clone());
                            FlagSeverity::High
                        };
                        record_flag(
                            &mut res,
                            &mut all_flags,
                            "destructive-fs",
                            sev,
                            &file.path,
                            dl.line,
                            in_test,
                            trimmed,
                        );
                    }
                    if masked.contains("catch {}") || masked.contains("catch () {}") {
                        let sev = if in_test {
                            FlagSeverity::Info
                        } else {
                            res.prod_pitfall_files.insert(file.path.clone());
                            FlagSeverity::Medium
                        };
                        record_flag(
                            &mut res,
                            &mut all_flags,
                            "silent-swallow",
                            sev,
                            &file.path,
                            dl.line,
                            in_test,
                            trimmed,
                        );
                    }
                    if contains_word(&masked, "debugger") {
                        let sev = if in_test {
                            FlagSeverity::Info
                        } else {
                            res.prod_pitfall_files.insert(file.path.clone());
                            FlagSeverity::High
                        };
                        record_flag(
                            &mut res,
                            &mut all_flags,
                            "js-debugger",
                            sev,
                            &file.path,
                            dl.line,
                            in_test,
                            trimmed,
                        );
                    }
                    if masked.contains("console.log(") {
                        record_flag(
                            &mut res,
                            &mut all_flags,
                            "debug-leftover",
                            FlagSeverity::Info,
                            &file.path,
                            dl.line,
                            in_test,
                            trimmed,
                        );
                    }
                }
                Lang::Shell => {
                    if has_shell_destructive_fs(&masked) {
                        let sev = if in_test {
                            FlagSeverity::Info
                        } else {
                            res.prod_destructive_fs_count += 1;
                            res.prod_security_files.insert(file.path.clone());
                            FlagSeverity::High
                        };
                        record_flag(
                            &mut res,
                            &mut all_flags,
                            "destructive-fs",
                            sev,
                            &file.path,
                            dl.line,
                            in_test,
                            trimmed,
                        );
                    }
                    if contains_word(&masked, "eval") {
                        let sev = if in_test {
                            FlagSeverity::Info
                        } else {
                            res.prod_security_files.insert(file.path.clone());
                            FlagSeverity::Medium
                        };
                        record_flag(
                            &mut res,
                            &mut all_flags,
                            "process-exec",
                            sev,
                            &file.path,
                            dl.line,
                            in_test,
                            trimmed,
                        );
                    }
                }
                Lang::Go | Lang::Swift | Lang::CCpp | Lang::Sql | Lang::Config | Lang::Other => {
                    if masked.contains(" --force") || masked.contains("rm -rf") {
                        let sev = if in_test {
                            FlagSeverity::Info
                        } else {
                            res.prod_destructive_fs_count += 1;
                            res.prod_security_files.insert(file.path.clone());
                            FlagSeverity::High
                        };
                        record_flag(
                            &mut res,
                            &mut all_flags,
                            "destructive-fs",
                            sev,
                            &file.path,
                            dl.line,
                            in_test,
                            trimmed,
                        );
                    }
                }
                Lang::Markdown => {}
            }
        }
    }

    // Prioritize production High -> production Medium -> production Info -> test Info before capping.
    all_flags.sort_by(|a, b| {
        a.in_test
            .cmp(&b.in_test)
            .then_with(|| a.severity.cmp(&b.severity))
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
    });
    if all_flags.len() > MAX_EMITTED_FLAGS {
        res.flags_truncated = true;
        all_flags.truncate(MAX_EMITTED_FLAGS);
    }
    res.flags = all_flags;
    res
}

#[allow(clippy::too_many_arguments)]
fn record_flag(
    res: &mut StaticScanResult,
    all_flags: &mut Vec<StaticFlag>,
    category: &'static str,
    severity: FlagSeverity,
    file: &str,
    line: u32,
    in_test: bool,
    snippet: &str,
) {
    res.total_count += 1;
    if !in_test {
        match severity {
            FlagSeverity::High => res.prod_high_count += 1,
            FlagSeverity::Medium => res.prod_medium_count += 1,
            FlagSeverity::Info => {}
        }
    }
    all_flags.push(StaticFlag {
        category,
        severity,
        file: file.to_string(),
        line,
        in_test,
        snippet: truncate_chars(snippet, 100),
    });
}

fn is_benign_output_line(masked: &str) -> bool {
    let m = masked.trim();
    m.starts_with("println!(")
        || m.starts_with("eprintln!(")
        || m.starts_with("print!(")
        || m.starts_with("writeln!(")
        || m.starts_with("write!(")
        || m.starts_with("let _ = writeln!(")
        || m.starts_with("console.log(")
        || m.starts_with("echo ")
        || m.starts_with("@echo ")
        || m.starts_with("print(")
}

fn has_shell_destructive_fs(masked: &str) -> bool {
    let m = masked.trim();
    if m.starts_with("echo ") || m.starts_with("@echo ") {
        return false;
    }
    m.contains("rm -rf") || m.contains("rm -fr") || m.contains(" --force") || m.ends_with("--force")
}

/// Detect modifications to canonical linter/formatter/ignore config filenames.
/// Reference: affaan-m/ECC@4adeee6 (scripts/hooks/config-protection.js, MIT)
pub fn is_linter_or_formatter_config(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    if matches!(
        base,
        ".eslintrc"
            | ".eslintrc.js"
            | ".eslintrc.cjs"
            | ".eslintrc.json"
            | ".eslintrc.yml"
            | ".eslintrc.yaml"
            | ".eslintignore"
            | ".prettierrc"
            | ".prettierrc.js"
            | ".prettierrc.cjs"
            | ".prettierrc.json"
            | ".prettierrc.yml"
            | ".prettierrc.yaml"
            | ".prettierignore"
            | "biome.json"
            | "biome.jsonc"
            | ".biome.json"
            | ".biome.jsonc"
            | "ruff.toml"
            | ".ruff.toml"
            | "clippy.toml"
            | ".clippy.toml"
            | "rustfmt.toml"
            | ".rustfmt.toml"
            | ".shellcheckrc"
            | ".stylelintrc"
            | ".stylelintignore"
            | ".markdownlintrc"
            | ".markdownlintignore"
    ) {
        return true;
    }
    let config_prefixes = [
        "eslint.config.",
        "prettier.config.",
        "stylelint.config.",
        "commitlint.config.",
        "oxlint.config.",
        ".eslintrc.",
        ".prettierrc.",
        ".stylelintrc.",
        ".markdownlint.",
        ".markdownlint-cli2.",
    ];
    config_prefixes.iter().any(|p| base.starts_with(p))
}

/// Zero-dependency deterministic hardcoded secret detector with narrow placeholder allowlist.
/// Reference: affaan-m/ECC@4adeee6 (scripts/hooks/pre-bash-commit-quality.js, MIT)
pub fn detect_hardcoded_secret(code: &str) -> Option<&'static str> {
    if code.contains("-----BEGIN ") && code.contains("PRIVATE KEY-----") {
        return Some("potential private key header");
    }
    if has_token_with_prefix(code, "sk-ant-", 20, true) {
        return Some("potential Anthropic API key");
    }
    if has_token_with_prefix(code, "sk-proj-", 20, true)
        || has_token_with_prefix(code, "sk-live-", 20, true)
        || has_token_with_prefix(code, "sk_live_", 16, false)
        || has_token_with_prefix(code, "rk_live_", 16, false)
        || has_token_with_prefix(code, "sk-", 24, false)
    {
        return Some("potential OpenAI/Stripe-style secret key");
    }
    if has_token_with_prefix(code, "ghp_", 30, false)
        || has_token_with_prefix(code, "gho_", 30, false)
        || has_token_with_prefix(code, "github_pat_", 30, true)
    {
        return Some("potential GitHub PAT");
    }
    if has_aws_access_key(code) {
        return Some("potential AWS access key");
    }
    if has_token_with_prefix(code, "AIza", 32, true) {
        return Some("potential Google API key");
    }
    if has_generic_quoted_secret(code) {
        return Some("potential hardcoded api_key/secret_key literal");
    }
    None
}

fn has_token_with_prefix(
    hay: &str,
    prefix: &str,
    min_tail: usize,
    allow_dash_underscore: bool,
) -> bool {
    let mut start = 0usize;
    while let Some(rel) = hay[start..].find(prefix) {
        let idx = start + rel;
        let prev_ok = idx == 0 || !hay.as_bytes()[idx - 1].is_ascii_alphanumeric();
        if prev_ok {
            let tail = &hay[idx + prefix.len()..];
            let len = tail
                .bytes()
                .take_while(|b| {
                    b.is_ascii_alphanumeric()
                        || (allow_dash_underscore && (*b == b'_' || *b == b'-'))
                })
                .count();
            if len >= min_tail {
                return true;
            }
        }
        start = idx + prefix.len();
    }
    false
}

fn has_aws_access_key(hay: &str) -> bool {
    let bytes = hay.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = hay[start..].find("AKIA") {
        let idx = start + rel;
        let prev_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        if prev_ok && idx + 20 <= bytes.len() {
            let tail = &bytes[idx + 4..idx + 20];
            let next_ok = idx + 20 == bytes.len() || !bytes[idx + 20].is_ascii_alphanumeric();
            if next_ok
                && tail
                    .iter()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            {
                return true;
            }
        }
        start = idx + 4;
    }
    false
}

fn has_generic_quoted_secret(code: &str) -> bool {
    let lower = code.to_ascii_lowercase();
    for key in ["api_key", "apikey", "api-key", "secret_key", "secret-key"] {
        let mut start = 0usize;
        while let Some(rel) = lower[start..].find(key) {
            let after = &code[start + rel + key.len()..];
            // Allow an optional closing quote around JSON/dict keys (`"api_key": "..."`, `'secret_key': '...'`).
            let after_key = after
                .strip_prefix('"')
                .or_else(|| after.strip_prefix('\''))
                .unwrap_or(after);
            let trimmed = after_key.trim_start();
            if let Some(rhs) = trimmed
                .strip_prefix('=')
                .or_else(|| trimmed.strip_prefix(':'))
            {
                let rhs = rhs.trim_start();
                if let Some(quote) = rhs.bytes().next().filter(|b| *b == b'"' || *b == b'\'') {
                    let rest = &rhs[1..];
                    if let Some(end) = rest.find(quote as char) {
                        let val = rest[..end].trim();
                        if val.len() >= 12
                            && !is_placeholder_secret(val)
                            && val.chars().any(|c| c.is_ascii_digit())
                        {
                            return true;
                        }
                    }
                }
            }
            start += rel + key.len();
        }
    }
    false
}

fn is_placeholder_secret(v: &str) -> bool {
    let t = v.trim();
    if t.is_empty()
        || t.starts_with("process.env.")
        || (t.starts_with("${") && t.ends_with('}'))
        || (t.starts_with('<') && t.ends_with('>'))
    {
        return true;
    }
    matches!(
        t.to_ascii_uppercase().as_str(),
        "REPLACE_ME"
            | "CHANGEME"
            | "CHANGE_ME"
            | "YOUR_API_KEY"
            | "YOUR-API-KEY"
            | "YOUR_KEY_HERE"
            | "API_KEY"
            | "SECRET"
            | "TOKEN"
            | "TODO"
            | "TBD"
            | "FIXME"
            | "EXAMPLE_KEY"
            | "DUMMY_KEY"
            | "TEST_KEY"
    )
}

/// Returns true only when the line contains no executable code after stripping comments.
pub fn is_comment_only(trimmed: &str, lang: Lang) -> bool {
    if trimmed.is_empty() {
        return true;
    }
    match lang {
        Lang::Rust | Lang::TypeScript | Lang::JavaScript | Lang::Go | Lang::Swift | Lang::CCpp => {
            if trimmed == "*" {
                return true;
            }
            if let Some(after) = trimmed.strip_prefix("*/") {
                return strip_comments(after.trim(), lang).trim().is_empty();
            }
            if trimmed.starts_with("* ")
                && !trimmed.contains('=')
                && !trimmed.contains(';')
                && !trimmed.contains('{')
                && !trimmed.contains('}')
                && !trimmed.contains("->")
                && !trimmed.contains("::")
                && !trimmed.contains('(')
            {
                return true;
            }
            strip_comments(trimmed, lang).trim().is_empty()
        }
        Lang::Python | Lang::Shell | Lang::Config => trimmed.starts_with('#'),
        Lang::Sql => strip_comments(trimmed, lang).trim().is_empty(),
        Lang::Markdown | Lang::Other => false,
    }
}

/// Strip single-line and inline block comments while accurately respecting language string/literal rules.
pub fn strip_comments(line: &str, lang: Lang) -> String {
    match lang {
        Lang::Rust | Lang::TypeScript | Lang::JavaScript | Lang::Go | Lang::Swift | Lang::CCpp => {
            lex_c_family(line, lang, false)
        }
        Lang::Python => lex_python_or_shell(line, false, false),
        Lang::Shell => lex_python_or_shell(line, true, false),
        Lang::Config => {
            if line.trim_start().starts_with('#') {
                String::new()
            } else {
                line.to_string()
            }
        }
        Lang::Sql => lex_sql(line, false),
        Lang::Markdown | Lang::Other => line.to_string(),
    }
}

/// Replace string literal contents with spaces (preserving delimiters) so keyword/symbol checks
/// do not false-positive on log/help text or self-referential pattern strings.
pub fn mask_string_literals(code: &str, lang: Lang) -> String {
    match lang {
        Lang::Rust | Lang::TypeScript | Lang::JavaScript | Lang::Go | Lang::Swift | Lang::CCpp => {
            lex_c_family(code, lang, true)
        }
        Lang::Python => lex_python_or_shell(code, false, true),
        Lang::Shell => lex_python_or_shell(code, true, true),
        Lang::Sql => lex_sql(code, true),
        Lang::Config | Lang::Markdown | Lang::Other => code.to_string(),
    }
}

fn lex_c_family(line: &str, lang: Lang, mask_strings: bool) -> String {
    // Strip leading closing block-comment delimiter (`*/`) so same-line code (`*/ unsafe { ... }`) is preserved.
    let line_trimmed = line.trim_start();
    let effective = line_trimmed.strip_prefix("*/").unwrap_or(line);
    let bytes = effective.as_bytes();
    let len = bytes.len();
    let mut out = Vec::with_capacity(len);
    let mut i = 0;
    // Stack of nested brace depths for JS/TS template literal `${...}` interpolations.
    let mut template_braces: Vec<u32> = Vec::new();
    let mut in_template_text = false;

    while i < len {
        // Inside JS/TS/Go backtick literal text segment (outside `${...}`).
        if in_template_text {
            let allow_escape = lang != Lang::Go;
            let allow_interp = matches!(lang, Lang::TypeScript | Lang::JavaScript);
            if allow_escape && bytes[i] == b'\\' && i + 1 < len {
                if mask_strings {
                    out.push(b' ');
                    out.push(b' ');
                } else {
                    out.push(bytes[i]);
                    out.push(bytes[i + 1]);
                }
                i += 2;
                continue;
            }
            if allow_interp && bytes[i] == b'$' && i + 1 < len && bytes[i + 1] == b'{' {
                out.push(b'$');
                out.push(b'{');
                i += 2;
                template_braces.push(0);
                in_template_text = false;
                continue;
            }
            if bytes[i] == b'`' {
                out.push(b'`');
                i += 1;
                in_template_text = false;
                continue;
            }
            out.push(if mask_strings { b' ' } else { bytes[i] });
            i += 1;
            continue;
        }

        let b = bytes[i];

        // Track `{` / `}` inside JS/TS template literal `${...}` expressions.
        if !template_braces.is_empty() {
            if b == b'{' {
                if let Some(top) = template_braces.last_mut() {
                    *top = top.saturating_add(1);
                }
                out.push(b'{');
                i += 1;
                continue;
            }
            if b == b'}' {
                if let Some(top) = template_braces.last_mut()
                    && *top > 0
                {
                    *top -= 1;
                    out.push(b'}');
                    i += 1;
                    continue;
                }
                template_braces.pop();
                out.push(b'}');
                i += 1;
                in_template_text = true;
                continue;
            }
        }

        // Line comment `//`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            break;
        }

        // Inline or unclosed block comment `/* ... */`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut closed = false;
            while i + 1 < len {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                break;
            }
            out.push(b' ');
            continue;
        }

        // Rust raw string literal: `r"..."`, `r#"..."#`, `br#"..."#`
        if lang == Lang::Rust && (b == b'r' || (b == b'b' && i + 1 < len && bytes[i + 1] == b'r')) {
            let prev_ok = i == 0 || !is_ident_byte(bytes[i - 1]);
            if prev_ok && let Some((prefix_end, hashes)) = parse_rust_raw_str_start(bytes, i) {
                // Emit prefix (`r#"`)
                out.extend_from_slice(&bytes[i..prefix_end]);
                i = prefix_end;
                while i < len {
                    if bytes[i] == b'"' && has_n_hashes(bytes, i + 1, hashes) {
                        out.push(b'"');
                        out.extend(std::iter::repeat_n(b'#', hashes));
                        i += 1 + hashes;
                        break;
                    }
                    out.push(if mask_strings { b' ' } else { bytes[i] });
                    i += 1;
                }
                continue;
            }
        }

        // Double-quoted string `"..."`
        if b == b'"' {
            out.push(b'"');
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    if mask_strings {
                        out.push(b' ');
                        out.push(b' ');
                    } else {
                        out.push(bytes[i]);
                        out.push(bytes[i + 1]);
                    }
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    out.push(b'"');
                    i += 1;
                    break;
                }
                out.push(if mask_strings { b' ' } else { bytes[i] });
                i += 1;
            }
            continue;
        }

        // Backtick literal in JS/TS/Go
        if b == b'`' && matches!(lang, Lang::TypeScript | Lang::JavaScript | Lang::Go) {
            out.push(b'`');
            i += 1;
            in_template_text = true;
            continue;
        }

        // Single-quoted literal: in Rust distinguish char literals from lifetimes (`'a`, `'static`).
        if b == b'\'' {
            if lang == Lang::Rust {
                if let Some(end_idx) = match_rust_char_literal(bytes, i) {
                    if mask_strings {
                        out.push(b'\'');
                        out.extend(std::iter::repeat_n(b' ', end_idx.saturating_sub(i + 1)));
                        out.push(b'\'');
                    } else {
                        out.extend_from_slice(&bytes[i..=end_idx]);
                    }
                    i = end_idx + 1;
                    continue;
                }
                // Lifetime token (`'static`, `'a`) — keep verbatim and do NOT enter string mode.
                out.push(b'\'');
                i += 1;
                continue;
            } else {
                out.push(b'\'');
                i += 1;
                while i < len {
                    if bytes[i] == b'\\' && i + 1 < len {
                        if mask_strings {
                            out.push(b' ');
                            out.push(b' ');
                        } else {
                            out.push(bytes[i]);
                            out.push(bytes[i + 1]);
                        }
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b'\'' {
                        out.push(b'\'');
                        i += 1;
                        break;
                    }
                    out.push(if mask_strings { b' ' } else { bytes[i] });
                    i += 1;
                }
                continue;
            }
        }

        out.push(b);
        i += 1;
    }

    String::from_utf8_lossy(&out).trim_end().to_string()
}

fn parse_rust_raw_str_start(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    let mut i = start;
    if bytes.get(i) == Some(&b'b') {
        i += 1;
    }
    if bytes.get(i) != Some(&b'r') {
        return None;
    }
    i += 1;
    let mut hashes = 0usize;
    while bytes.get(i) == Some(&b'#') {
        hashes += 1;
        i += 1;
    }
    if bytes.get(i) == Some(&b'"') {
        Some((i + 1, hashes))
    } else {
        None
    }
}

fn has_n_hashes(bytes: &[u8], start: usize, hashes: usize) -> bool {
    if start + hashes > bytes.len() {
        return false;
    }
    bytes[start..start + hashes].iter().all(|&b| b == b'#')
}

fn match_rust_char_literal(bytes: &[u8], start: usize) -> Option<usize> {
    let len = bytes.len();
    if start + 2 >= len || bytes[start] != b'\'' {
        return None;
    }
    if bytes[start + 1] == b'\\' {
        // Escaped char: `'\n'`, `'\''`, `'\x7f'`, `'\u{1f600}'`
        let mut j = start + 2;
        if j < len {
            j += 1;
        }
        let max_scan = (start + 12).min(len);
        while j < max_scan {
            if bytes[j] == b'\'' {
                return Some(j);
            }
            j += 1;
        }
        return None;
    }
    // Single ASCII or UTF-8 char followed by closing `'`
    let rest = std::str::from_utf8(&bytes[start + 1..]).ok()?;
    let ch = rest.chars().next()?;
    if ch == '\'' {
        return None;
    }
    let close_idx = start + 1 + ch.len_utf8();
    if close_idx < len && bytes[close_idx] == b'\'' {
        Some(close_idx)
    } else {
        None
    }
}

fn lex_python_or_shell(line: &str, is_shell: bool, mask_strings: bool) -> String {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut out = Vec::with_capacity(len);
    let mut i = 0;

    while i < len {
        let b = bytes[i];

        // Outside-string backslash escape in Shell (`\#`, `\"`, `\'`)
        if is_shell && b == b'\\' && i + 1 < len {
            out.push(bytes[i]);
            out.push(bytes[i + 1]);
            i += 2;
            continue;
        }

        // Comment `#`: in Shell only when at start or preceded by whitespace or command delimiter.
        if b == b'#' {
            let is_comment = !is_shell
                || i == 0
                || matches!(
                    bytes[i - 1],
                    b' ' | b'\t' | b';' | b'&' | b'|' | b'(' | b'\n'
                );
            if is_comment {
                break;
            }
            out.push(b);
            i += 1;
            continue;
        }

        if b == b'"' {
            out.push(b'"');
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    if mask_strings {
                        out.push(b' ');
                        out.push(b' ');
                    } else {
                        out.push(bytes[i]);
                        out.push(bytes[i + 1]);
                    }
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    out.push(b'"');
                    i += 1;
                    break;
                }
                out.push(if mask_strings { b' ' } else { bytes[i] });
                i += 1;
            }
            continue;
        }

        if b == b'\'' {
            out.push(b'\'');
            i += 1;
            while i < len {
                // In POSIX shell, single-quoted strings have NO backslash escaping!
                if !is_shell && bytes[i] == b'\\' && i + 1 < len {
                    if mask_strings {
                        out.push(b' ');
                        out.push(b' ');
                    } else {
                        out.push(bytes[i]);
                        out.push(bytes[i + 1]);
                    }
                    i += 2;
                    continue;
                }
                if bytes[i] == b'\'' {
                    out.push(b'\'');
                    i += 1;
                    break;
                }
                out.push(if mask_strings { b' ' } else { bytes[i] });
                i += 1;
            }
            continue;
        }

        out.push(b);
        i += 1;
    }

    String::from_utf8_lossy(&out).trim_end().to_string()
}

fn lex_sql(line: &str, mask_strings: bool) -> String {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut out = Vec::with_capacity(len);
    let mut i = 0;

    while i < len {
        let b = bytes[i];
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
            break;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut closed = false;
            while i + 1 < len {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                break;
            }
            out.push(b' ');
            continue;
        }
        if b == b'\'' {
            out.push(b'\'');
            i += 1;
            while i < len {
                if bytes[i] == b'\'' {
                    if i + 1 < len && bytes[i + 1] == b'\'' {
                        if mask_strings {
                            out.push(b' ');
                            out.push(b' ');
                        } else {
                            out.push(b'\'');
                            out.push(b'\'');
                        }
                        i += 2;
                        continue;
                    }
                    out.push(b'\'');
                    i += 1;
                    break;
                }
                out.push(if mask_strings { b' ' } else { bytes[i] });
                i += 1;
            }
            continue;
        }
        out.push(b);
        i += 1;
    }
    String::from_utf8_lossy(&out).trim_end().to_string()
}

/// Match standalone function call `name(` that is NOT a method call (`.name(`) or identifier suffix.
pub fn contains_standalone_call(haystack: &str, name: &str) -> bool {
    let needle = format!("{name}(");
    if needle.len() > haystack.len() {
        return false;
    }
    let hb = haystack.as_bytes();
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(&needle) {
        let abs = start + pos;
        let prev_ok = abs == 0 || (!is_ident_byte(hb[abs - 1]) && hb[abs - 1] != b'.');
        if prev_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

/// ASCII identifier word-boundary match (zero regex, zero ReDoS).
pub fn contains_word(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    let hb = haystack.as_bytes();
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs = start + pos;
        let end = abs + needle.len();
        let before_ok = abs == 0 || !is_ident_byte(hb[abs - 1]);
        let after_ok = end == hb.len() || !is_ident_byte(hb[end]);
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}...")
    } else {
        taken
    }
}
