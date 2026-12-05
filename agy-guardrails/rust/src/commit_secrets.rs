//! Staged-commit hardcoded secret and `debugger` PreToolUse gate.
//!
//! Reference: affaan-m/ECC@4adeee6 (scripts/hooks/pre-bash-commit-quality.js, MIT)

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use regex::Regex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedFinding {
    pub file: String,
    pub line: usize,
    pub kind: &'static str,
    pub detail: String,
}

/// Return true if a captured generic api-key value is an explicit non-secret placeholder.
/// Deliberately narrow (matches ECC's `isPlaceholderSecret`) so real high-entropy secrets still flag.
pub fn is_placeholder_secret(value: &str) -> bool {
    let v = value.trim();
    if v.is_empty() {
        return true;
    }
    static ENV_RE: OnceLock<Regex> = OnceLock::new();
    let env_re = ENV_RE.get_or_init(|| {
        Regex::new(r"^(?:process\.env\.[A-Za-z0-9_]+|\$\{[^}]*\}|<[^<>]*>)$")
            .unwrap_or_else(|_| unreachable!())
    });
    if env_re.is_match(v) {
        return true;
    }
    static PLACEHOLDER_RE: OnceLock<Regex> = OnceLock::new();
    let placeholder_re = PLACEHOLDER_RE.get_or_init(|| {
        Regex::new(r"(?i)^(REPLACE_ME|CHANGE_?ME|YOUR[_-]?API[_-]?KEY|YOUR[_-]?KEY[_-]?HERE|API[_-]?KEY|SECRET|TOKEN|KEY|TODO|TBD|FIXME|XXX+|EXAMPLE[_-]?KEY|DUMMY[_-]?KEY|TEST[_-]?KEY)$")
            .unwrap_or_else(|_| unreachable!())
    });
    placeholder_re.is_match(v)
}

fn secret_regexes() -> &'static [(Regex, &'static str, bool)] {
    static PATS: OnceLock<Vec<(Regex, &'static str, bool)>> = OnceLock::new();
    PATS.get_or_init(|| {
        vec![
            (
                Regex::new(r"sk-ant-[A-Za-z0-9_-]{20,}").unwrap_or_else(|_| unreachable!()),
                "Anthropic API key",
                false,
            ),
            (
                Regex::new(r"sk-(?:proj-|live-|test-)?[A-Za-z0-9_-]{20,}")
                    .unwrap_or_else(|_| unreachable!()),
                "OpenAI / Stripe style secret key",
                false,
            ),
            (
                Regex::new(r"gh[pousr]_[A-Za-z0-9]{30,}").unwrap_or_else(|_| unreachable!()),
                "GitHub token",
                false,
            ),
            (
                Regex::new(r"github_pat_[A-Za-z0-9_]{30,}").unwrap_or_else(|_| unreachable!()),
                "GitHub fine-grained PAT",
                false,
            ),
            (
                Regex::new(r"AKIA[0-9A-Z]{16}").unwrap_or_else(|_| unreachable!()),
                "AWS Access Key ID",
                false,
            ),
            (
                Regex::new(r"AIza[0-9A-Za-z_-]{35}").unwrap_or_else(|_| unreachable!()),
                "Google API key",
                false,
            ),
            (
                Regex::new(r"-----BEGIN (?:RSA |EC |OPENSSH |DSA |PGP )?PRIVATE KEY-----")
                    .unwrap_or_else(|_| unreachable!()),
                "Private key header",
                false,
            ),
            (
                Regex::new(r#"(?i)(?:api[_-]?key|secret[_-]?key|access[_-]?token)\s*[=:]\s*['"]([^'"\r\n]+)['"]"#)
                    .unwrap_or_else(|_| unreachable!()),
                "Hardcoded API key / secret",
                true,
            ),
            (
                Regex::new(r"(?i)(?:api[_-]?key|secret[_-]?key)\s*[=:]\s*([A-Za-z0-9_-]{16,})")
                    .unwrap_or_else(|_| unreachable!()),
                "Unquoted API key / secret",
                true,
            ),
        ]
    })
}

fn debugger_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\bdebugger\b").unwrap_or_else(|_| unreachable!()))
}

fn is_test_or_doc_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".md")
        || lower.ends_with(".txt")
        || lower.ends_with(".example")
        || lower.contains(".example.")
        || lower.contains("fixtures/")
        || lower.contains("testdata/")
    {
        return true;
    }
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    lower.contains("/tests/")
        || lower.starts_with("tests/")
        || lower.contains("__tests__/")
        || base.starts_with("test_")
        || base.ends_with("_test.rs")
        || base.ends_with("_test.go")
        || base.ends_with("_tests.rs")
        || base.contains(".test.")
        || base.contains(".spec.")
}

fn is_js_ts_file(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".js")
        || lower.ends_with(".jsx")
        || lower.ends_with(".ts")
        || lower.ends_with(".tsx")
        || lower.ends_with(".mjs")
        || lower.ends_with(".cjs")
}

/// Scan unified diff text (from `git diff --cached -U0`) for newly added secrets and `debugger`.
pub fn scan_staged_diff_text(diff_text: &str) -> Vec<StagedFinding> {
    let mut findings = Vec::new();
    let mut current_file = String::new();
    let mut current_line = 0usize;

    for raw_line in diff_text.lines() {
        if let Some(rest) = raw_line.strip_prefix("+++ b/") {
            current_file = rest.trim().to_string();
            continue;
        }
        if raw_line.starts_with("+++ /dev/null") {
            current_file.clear();
            continue;
        }
        if let Some(after_plus) = raw_line.strip_prefix("@@ ") {
            if let Some(plus_part) = after_plus.split('+').nth(1) {
                let num_str: String = plus_part
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                if let Ok(n) = num_str.parse::<usize>() {
                    current_line = n;
                }
            }
            continue;
        }
        if current_file.is_empty() || raw_line.starts_with("+++") || !raw_line.starts_with('+') {
            continue;
        }

        let line_no = current_line;
        current_line += 1;
        let line = &raw_line[1..];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Skip test fixtures & docs for heuristic checks, EXCEPT unmistakable private key headers
        // or provider-prefixed live tokens in non-test files.
        let is_test = is_test_or_doc_path(&current_file);

        // 1. Check debugger in production JS/TS
        if !is_test
            && is_js_ts_file(&current_file)
            && !trimmed.starts_with("//")
            && !trimmed.starts_with('*')
            && debugger_re().is_match(line)
        {
            findings.push(StagedFinding {
                file: current_file.clone(),
                line: line_no,
                kind: "debugger",
                detail: "Leftover `debugger` statement in staged JS/TS file".to_string(),
            });
        }

        // 2. Check hardcoded secrets
        if is_test {
            continue;
        }
        for (re, label, has_capture) in secret_regexes() {
            if let Some(caps) = re.captures(line) {
                if *has_capture {
                    let val = caps.get(1).map_or("", |m| m.as_str());
                    if is_placeholder_secret(val) {
                        continue;
                    }
                    // For unquoted generic match, require at least one digit so bare identifiers
                    // like `api_key = some_config_identifier` do not false-positive.
                    if *label == "Unquoted API key / secret"
                        && !val.chars().any(|c| c.is_ascii_digit())
                    {
                        continue;
                    }
                }
                findings.push(StagedFinding {
                    file: current_file.clone(),
                    line: line_no,
                    kind: "secret",
                    detail: format!("Potential {label} detected in staged diff"),
                });
                break;
            }
        }
    }

    findings
}

/// Detect whether a shell command invokes `git ... commit` (excluding `--dry-run` / `--help`)
/// and return the effective repo directory to inspect staged changes.
pub fn detect_git_commit_repo(cmd: &str, cwd: &Path) -> Option<PathBuf> {
    if !cmd.contains("git") || !cmd.contains("commit") {
        return None;
    }

    let mut cur_dir = cwd.to_path_buf();
    for segment in split_simple_segments(cmd) {
        let toks = split_simple_tokens(&segment);
        if toks.is_empty() {
            continue;
        }
        let mut i = 0usize;
        while i < toks.len() && toks[i].contains('=') && !toks[i].starts_with('-') {
            i += 1;
        }
        if i >= toks.len() {
            continue;
        }
        let cmd0 = toks[i].rsplit('/').next().unwrap_or(toks[i].as_str());
        if cmd0 == "cd" {
            if let Some(next) = toks.get(i + 1)
                && !next.starts_with('-')
                && !next.starts_with('$')
            {
                let p = PathBuf::from(next);
                cur_dir = if p.is_absolute() { p } else { cur_dir.join(p) };
            }
            continue;
        }
        if cmd0 != "git" {
            continue;
        }

        let mut git_dir = cur_dir.clone();
        let mut j = i + 1;
        let mut subcmd = None;
        while j < toks.len() {
            let t = toks[j].as_str();
            if t == "-C" && j + 1 < toks.len() {
                let p = PathBuf::from(&toks[j + 1]);
                git_dir = if p.is_absolute() { p } else { git_dir.join(p) };
                j += 2;
                continue;
            }
            if let Some(rest) = t.strip_prefix("-C")
                && !rest.is_empty()
            {
                let p = PathBuf::from(rest);
                git_dir = if p.is_absolute() { p } else { git_dir.join(p) };
                j += 1;
                continue;
            }
            if matches!(t, "-c" | "--git-dir" | "--work-tree" | "--config-env")
                && j + 1 < toks.len()
            {
                j += 2;
                continue;
            }
            if t.starts_with('-') {
                j += 1;
                continue;
            }
            subcmd = Some(t);
            break;
        }
        if subcmd == Some("commit") {
            let rest = &toks[j + 1..];
            if rest
                .iter()
                .any(|a| matches!(a.as_str(), "--dry-run" | "-h" | "--help"))
            {
                continue;
            }
            return Some(git_dir);
        }
    }
    None
}

pub fn check_git_commit_command(cmd: &str, cwd: &Path) -> (bool, String) {
    let Some(repo_dir) = detect_git_commit_repo(cmd, cwd) else {
        return (true, String::new());
    };

    let output = Command::new("git")
        .args([
            "-C",
            &repo_dir.to_string_lossy(),
            "diff",
            "--cached",
            "-U0",
            "--no-color",
        ])
        .output();
    let Ok(out) = output else {
        return (true, String::new());
    };
    if !out.status.success() {
        return (true, String::new());
    }

    let diff_text = String::from_utf8_lossy(&out.stdout);
    let findings = scan_staged_diff_text(&diff_text);
    if findings.is_empty() {
        return (true, String::new());
    }

    let summary: Vec<String> = findings
        .iter()
        .take(5)
        .map(|f| format!("{}:{} [{}] {}", f.file, f.line, f.kind, f.detail))
        .collect();
    (
        false,
        format!(
            "BLOCKED `git commit`: {} staged security/quality issue(s) found: {}. Remove hardcoded secrets/debugger before committing (set AGY_ALLOW_COMMIT_SECRETS=1 only for verified false positives).",
            findings.len(),
            summary.join("; ")
        ),
    )
}

fn split_simple_segments(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && !in_single {
            cur.push(c);
            if let Some(n) = chars.next() {
                cur.push(n);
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
            if c == ';' || c == '\n' {
                out.push(std::mem::take(&mut cur));
                continue;
            }
            if (c == '&' || c == '|') && chars.peek() == Some(&c) {
                chars.next();
                out.push(std::mem::take(&mut cur));
                continue;
            }
            if c == '|' {
                out.push(std::mem::take(&mut cur));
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

fn split_simple_tokens(seg: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = seg.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && !in_single {
            if let Some(n) = chars.next() {
                cur.push(n);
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
        if !in_single && !in_double && c.is_whitespace() {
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
