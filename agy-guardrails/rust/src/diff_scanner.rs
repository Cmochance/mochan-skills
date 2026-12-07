//! Pure content & unified-diff scanner for hardcoded secrets and `debugger` statements.
//!
//! Separated from git subprocess orchestration so both staged unified diffs and raw untracked
//! file contents share the exact same per-line detection rules without synthetic diff parsing.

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

fn scan_added_line(
    findings: &mut Vec<StagedFinding>,
    file: &str,
    line_no: usize,
    is_test: bool,
    is_js_ts: bool,
    line: &str,
) {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return;
    }

    // 1. Check `debugger` in production JS/TS
    if !is_test
        && is_js_ts
        && !trimmed.starts_with("//")
        && !trimmed.starts_with('*')
        && debugger_re().is_match(line)
    {
        findings.push(StagedFinding {
            file: file.to_string(),
            line: line_no,
            kind: "debugger",
            detail: "Leftover `debugger` statement in staged JS/TS file".to_string(),
        });
    }

    // 2. Check hardcoded secrets (in test/doc files only scan unmistakable Private Key headers)
    for (re, label, has_capture) in secret_regexes() {
        if is_test && *label != "Private key header" {
            continue;
        }
        if let Some(caps) = re.captures(line) {
            if *has_capture {
                let val = caps.get(1).map_or("", |m| m.as_str());
                if is_placeholder_secret(val) {
                    continue;
                }
                if *label == "Unquoted API key / secret" && !val.chars().any(|c| c.is_ascii_digit())
                {
                    continue;
                }
            }
            findings.push(StagedFinding {
                file: file.to_string(),
                line: line_no,
                kind: "secret",
                detail: format!("Potential {label} detected in staged diff"),
            });
            break;
        }
    }
}

/// Scan raw text of an untracked file directly line-by-line (never via synthetic unified diff,
/// preventing `++ /dev/null` or `++counter;` lines from spoofing or being skipped as diff headers).
pub(crate) fn scan_file_text(rel_path: &str, text: &str) -> Vec<StagedFinding> {
    let mut findings = Vec::new();
    let is_test = is_test_or_doc_path(rel_path);
    let is_js_ts = is_js_ts_file(rel_path);
    for (idx, line) in text.lines().enumerate() {
        scan_added_line(&mut findings, rel_path, idx + 1, is_test, is_js_ts, line);
    }
    findings
}

/// Parse `@@ -old_start[,old_count] +new_start[,new_count] @@` hunk header into
/// `(new_start, old_count, new_count)`. Omitted counts default to 1 per unified diff spec.
fn parse_hunk_header(raw_line: &str) -> Option<(usize, usize, usize)> {
    let rest = raw_line.strip_prefix("@@ ")?;
    let header_body = rest.split(" @@").next()?;
    let mut parts = header_body.split_whitespace();
    let old_tok = parts.next()?.strip_prefix('-')?;
    let new_tok = parts.next()?.strip_prefix('+')?;

    let parse_range = |tok: &str| -> Option<(usize, usize)> {
        if let Some((start_s, count_s)) = tok.split_once(',') {
            Some((start_s.parse().ok()?, count_s.parse().ok()?))
        } else {
            Some((tok.parse().ok()?, 1))
        }
    };
    let (_, old_count) = parse_range(old_tok)?;
    let (new_start, new_count) = parse_range(new_tok)?;
    Some((new_start, old_count, new_count))
}

/// Scan unified diff text (from `git diff --cached -U0`) for newly added secrets and `debugger`.
/// Tracks hunk line counts so added file lines beginning with `++ ` (such as `++ /dev/null` or
/// `++ b/fake.md`) inside a hunk cannot spoof diff headers or blind subsequent lines.
pub fn scan_staged_diff_text(diff_text: &str) -> Vec<StagedFinding> {
    let mut findings = Vec::new();
    let mut current_file = String::new();
    let mut is_test = false;
    let mut is_js_ts = false;
    let mut current_line = 0usize;
    let mut hunk_old_rem = 0usize;
    let mut hunk_new_rem = 0usize;

    for raw_line in diff_text.lines() {
        let in_hunk = hunk_old_rem > 0 || hunk_new_rem > 0;
        if in_hunk {
            if let Some(added) = raw_line.strip_prefix('+') {
                if !current_file.is_empty() {
                    scan_added_line(
                        &mut findings,
                        &current_file,
                        current_line,
                        is_test,
                        is_js_ts,
                        added,
                    );
                }
                current_line += 1;
                hunk_new_rem = hunk_new_rem.saturating_sub(1);
                continue;
            }
            if raw_line.starts_with('-') {
                hunk_old_rem = hunk_old_rem.saturating_sub(1);
                continue;
            }
            if raw_line.starts_with(' ') {
                current_line += 1;
                hunk_old_rem = hunk_old_rem.saturating_sub(1);
                hunk_new_rem = hunk_new_rem.saturating_sub(1);
                continue;
            }
            if raw_line.starts_with('\\') {
                // `\ No newline at end of file` does not consume hunk counts.
                continue;
            }
            // Any other non-hunk line (e.g. truncated synthetic fixture followed by next header)
            // exits hunk mode and falls through to header parsing.
            hunk_old_rem = 0;
            hunk_new_rem = 0;
        }

        if raw_line.starts_with("diff --git ") {
            current_file.clear();
            is_test = false;
            is_js_ts = false;
            continue;
        }
        if let Some(rest) = raw_line.strip_prefix("+++ b/") {
            current_file = rest.trim().to_string();
            is_test = is_test_or_doc_path(&current_file);
            is_js_ts = is_js_ts_file(&current_file);
            continue;
        }
        if raw_line.starts_with("+++ /dev/null") {
            current_file.clear();
            is_test = false;
            is_js_ts = false;
            continue;
        }
        if let Some((new_start, old_count, new_count)) = parse_hunk_header(raw_line) {
            current_line = new_start;
            hunk_old_rem = old_count;
            hunk_new_rem = new_count;
        }
    }

    findings
}
