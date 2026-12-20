//! 0-Token deterministic static danger scanner with language-aware comment/string handling.

use std::collections::BTreeSet;

use crate::diff::{DiffSummary, Lang};
use crate::scanner_lex::truncate_string_in_place;
pub use crate::scanner_lex::{
    contains_standalone_call, contains_word, is_comment_only, mask_string_literals, strip_comments,
};
use crate::scanner_select::{classify_frontend_select_file, scan_frontend_hunk_selects};

pub const MAX_EMITTED_FLAGS: usize = 100;
const MAX_SNIPPET_CHARS: usize = 100;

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

impl StaticScanResult {
    fn record_flag(&mut self, mut flag: StaticFlag) {
        self.total_count += 1;
        if !flag.in_test {
            match flag.severity {
                FlagSeverity::High => self.prod_high_count += 1,
                FlagSeverity::Medium => self.prod_medium_count += 1,
                FlagSeverity::Info => {}
            }
        }
        truncate_string_in_place(&mut flag.snippet, MAX_SNIPPET_CHARS);
        self.flags.push(flag);
    }
}

struct FlagCtx<'a> {
    file: &'a str,
    line: u32,
    in_test: bool,
}

impl FlagCtx<'_> {
    fn flag(
        &self,
        category: &'static str,
        severity: FlagSeverity,
        snippet: impl Into<String>,
    ) -> StaticFlag {
        StaticFlag {
            category,
            severity,
            file: self.file.to_string(),
            line: self.line,
            in_test: self.in_test,
            snippet: snippet.into(),
        }
    }
}

/// Scan effective non-doc code additions for deterministic danger patterns.
pub fn scan_static_flags(summary: &DiffSummary) -> StaticScanResult {
    let mut res = StaticScanResult::default();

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
            res.record_flag(StaticFlag {
                category: "linter-config-tamper",
                severity: FlagSeverity::Medium,
                file: file.path.clone(),
                line: first_line,
                in_test: false,
                snippet: format!("modified existing linter/formatter config `{}`", file.path),
            });
        }

        if !file.is_effective_code() {
            continue;
        }

        // Context-aware per-file ratchet for native HTML `<select>` additions.
        if let Some(fe_kind) = classify_frontend_select_file(&file.path) {
            let new_counts =
                scan_frontend_hunk_selects(&file.hunk_new_lines, fe_kind, file.is_test_file);
            let old_counts =
                scan_frontend_hunk_selects(&file.hunk_old_lines, fe_kind, file.is_test_file);
            if new_counts.prod_total > old_counts.prod_total {
                res.prod_pitfall_files.insert(file.path.clone());
                let (line, snippet) = new_counts
                    .first_prod
                    .unwrap_or((1, "native <select>".to_string()));
                res.record_flag(StaticFlag {
                    category: "native-html-select",
                    severity: FlagSeverity::High,
                    file: file.path.clone(),
                    line,
                    in_test: false,
                    snippet,
                });
            }
            if new_counts.test_total > old_counts.test_total {
                let (line, snippet) = new_counts
                    .first_test
                    .unwrap_or((1, "native <select>".to_string()));
                res.record_flag(StaticFlag {
                    category: "native-html-select",
                    severity: FlagSeverity::Info,
                    file: file.path.clone(),
                    line,
                    in_test: true,
                    snippet,
                });
            }
        }
        for dl in &file.added_lines {
            let trimmed = dl.text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let in_test = file.is_test_file || dl.in_test_context;
            let ctx = FlagCtx {
                file: &file.path,
                line: dl.line,
                in_test,
            };

            // Debug / unfinished markers (allowed inside comments too).
            if trimmed.contains("FIXME") || trimmed.contains("HACK") {
                res.record_flag(ctx.flag("debug-leftover", FlagSeverity::Info, trimmed));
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
                res.record_flag(ctx.flag("hardcoded-secret", sev, secret_kind));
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
                        res.record_flag(ctx.flag("rust-unwrap-expect", sev, trimmed));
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
                        res.record_flag(ctx.flag("rust-unsafe", sev, trimmed));
                    }
                    if masked.contains("todo!(") || masked.contains("unimplemented!(") {
                        let sev = if in_test {
                            FlagSeverity::Info
                        } else {
                            res.prod_pitfall_files.insert(file.path.clone());
                            FlagSeverity::High
                        };
                        res.record_flag(ctx.flag("rust-unimplemented", sev, trimmed));
                    }
                    if masked.contains("dbg!(") {
                        res.record_flag(ctx.flag("debug-leftover", FlagSeverity::Info, trimmed));
                    }
                    if masked.contains("Command::new") {
                        let sev = if in_test {
                            FlagSeverity::Info
                        } else {
                            res.prod_security_files.insert(file.path.clone());
                            FlagSeverity::Medium
                        };
                        res.record_flag(ctx.flag("process-exec", sev, trimmed));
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
                        res.record_flag(ctx.flag("destructive-fs", sev, trimmed));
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
                        res.record_flag(ctx.flag("process-exec", sev, trimmed));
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
                        res.record_flag(ctx.flag("destructive-fs", sev, trimmed));
                    }
                    let mtrim = masked.trim();
                    if mtrim == "except:" || mtrim.starts_with("except:") {
                        let sev = if in_test {
                            FlagSeverity::Info
                        } else {
                            res.prod_pitfall_files.insert(file.path.clone());
                            FlagSeverity::Medium
                        };
                        res.record_flag(ctx.flag("silent-swallow", sev, trimmed));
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
                        res.record_flag(ctx.flag("process-exec", sev, trimmed));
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
                        res.record_flag(ctx.flag("destructive-fs", sev, trimmed));
                    }
                    if masked.contains("catch {}") || masked.contains("catch () {}") {
                        let sev = if in_test {
                            FlagSeverity::Info
                        } else {
                            res.prod_pitfall_files.insert(file.path.clone());
                            FlagSeverity::Medium
                        };
                        res.record_flag(ctx.flag("silent-swallow", sev, trimmed));
                    }
                    if contains_word(&masked, "debugger") {
                        let sev = if in_test {
                            FlagSeverity::Info
                        } else {
                            res.prod_pitfall_files.insert(file.path.clone());
                            FlagSeverity::High
                        };
                        res.record_flag(ctx.flag("js-debugger", sev, trimmed));
                    }
                    if masked.contains("console.log(") {
                        res.record_flag(ctx.flag("debug-leftover", FlagSeverity::Info, trimmed));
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
                        res.record_flag(ctx.flag("destructive-fs", sev, trimmed));
                    }
                    if contains_word(&masked, "eval") {
                        let sev = if in_test {
                            FlagSeverity::Info
                        } else {
                            res.prod_security_files.insert(file.path.clone());
                            FlagSeverity::Medium
                        };
                        res.record_flag(ctx.flag("process-exec", sev, trimmed));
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
                        res.record_flag(ctx.flag("destructive-fs", sev, trimmed));
                    }
                }
                Lang::Markdown => {}
            }
        }
    }

    // Prioritize production High -> production Medium -> production Info -> test Info before capping.
    res.flags.sort_by(|a, b| {
        a.in_test
            .cmp(&b.in_test)
            .then_with(|| a.severity.cmp(&b.severity))
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
    });
    if res.flags.len() > MAX_EMITTED_FLAGS {
        res.flags_truncated = true;
        res.flags.truncate(MAX_EMITTED_FLAGS);
    }
    res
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
            | ".oxlintrc"
            | ".oxlintrc.json"
            | ".oxlintrc.jsonc"
            | "oxlintrc.json"
            | "oxlintrc.jsonc"
            | ".oxlintignore"
            | ".oxfmtrc"
            | ".oxfmtrc.json"
            | ".oxfmtrc.jsonc"
            | "oxfmtrc.json"
            | "oxfmtrc.jsonc"
            | ".oxfmtignore"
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
        "oxfmt.config.",
        ".eslintrc.",
        ".oxlintrc.",
        ".oxfmtrc.",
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
    if has_pem_private_key_header(code) {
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

fn has_pem_private_key_header(code: &str) -> bool {
    const PREFIX: &str = "-----BEGIN ";
    const SUFFIX: &str = "PRIVATE KEY-----";
    const MAX_LABEL_BYTES: usize = 32;
    let mut start = 0usize;
    while let Some(rel) = code[start..].find(PREFIX) {
        let after_prefix = start + rel + PREFIX.len();
        let rest = &code[after_prefix..];
        if let Some(suf_rel) = rest.find(SUFFIX) {
            let between = &rest.as_bytes()[..suf_rel];
            if between.len() <= MAX_LABEL_BYTES
                && between
                    .iter()
                    .all(|&b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b' ')
            {
                return true;
            }
        }
        start = after_prefix;
    }
    false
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::parse_unified_diff;

    #[test]
    fn record_flag_updates_prod_and_test_counters_and_truncates_snippet() {
        let mut res = StaticScanResult::default();
        let over_limit = "你".repeat(MAX_SNIPPET_CHARS + 1);
        let prod_ctx = FlagCtx {
            file: "src/lib.rs",
            line: 10,
            in_test: false,
        };
        let test_ctx = FlagCtx {
            file: "tests/lib_test.rs",
            line: 20,
            in_test: true,
        };

        res.record_flag(prod_ctx.flag("rust-unsafe", FlagSeverity::High, over_limit));
        res.record_flag(prod_ctx.flag(
            "process-exec",
            FlagSeverity::Medium,
            "Command::new(\"ls\")",
        ));
        res.record_flag(prod_ctx.flag("debug-leftover", FlagSeverity::Info, "dbg!(x)"));
        res.record_flag(test_ctx.flag("rust-unsafe", FlagSeverity::High, "unsafe {}"));
        res.record_flag(test_ctx.flag(
            "process-exec",
            FlagSeverity::Medium,
            "Command::new(\"ls\")",
        ));
        res.record_flag(test_ctx.flag("debug-leftover", FlagSeverity::Info, "dbg!(x)"));

        assert_eq!(res.total_count, 6);
        assert_eq!(res.prod_high_count, 1);
        assert_eq!(res.prod_medium_count, 1);
        assert_eq!(res.flags.len(), 6);
        assert_eq!(
            res.flags[0].snippet,
            format!("{}...", "你".repeat(MAX_SNIPPET_CHARS))
        );
    }

    #[test]
    fn truncate_string_in_place_respects_utf8_boundaries_and_limits() {
        let mut empty = String::new();
        truncate_string_in_place(&mut empty, 0);
        assert_eq!(empty, "");

        let mut single = String::from("a");
        truncate_string_in_place(&mut single, 0);
        assert_eq!(single, "...");

        let exact_src = "a".repeat(MAX_SNIPPET_CHARS);
        let mut exact = exact_src.clone();
        truncate_string_in_place(&mut exact, MAX_SNIPPET_CHARS);
        assert_eq!(exact, exact_src);

        let mut utf8 = String::from("🚀你好世界");
        truncate_string_in_place(&mut utf8, 3);
        assert_eq!(utf8, "🚀你好...");
    }

    #[test]
    fn scan_static_flags_prioritizes_prod_high_before_truncating_at_cap() {
        let mut diff = String::from(
            "diff --git a/tests/many_tests.rs b/tests/many_tests.rs\n\
             --- /dev/null\n\
             +++ b/tests/many_tests.rs\n\
             @@ -0,0 +1,105 @@\n",
        );
        for i in 0..105 {
            diff.push_str(&format!("+fn t_{i}() {{ dbg!({i}); }}\n"));
        }
        diff.push_str(
            "diff --git a/src/prod.rs b/src/prod.rs\n\
             --- /dev/null\n\
             +++ b/src/prod.rs\n\
             @@ -0,0 +1,1 @@\n\
             +pub fn danger() { unsafe {} }\n",
        );

        let summary = parse_unified_diff(&diff, false);
        let scan = scan_static_flags(&summary);

        assert_eq!(scan.total_count, 106);
        assert_eq!(scan.prod_high_count, 1);
        assert!(scan.flags_truncated);
        assert_eq!(scan.flags.len(), MAX_EMITTED_FLAGS);
        assert_eq!(scan.flags[0].file, "src/prod.rs");
        assert_eq!(scan.flags[0].category, "rust-unsafe");
        assert_eq!(scan.flags[0].severity, FlagSeverity::High);
        assert!(!scan.flags[0].in_test);
    }
}
