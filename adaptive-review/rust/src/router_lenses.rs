//! Signal detectors for the 13 review lenses and high-risk security primitive classification.

use std::collections::BTreeSet;

use crate::diff::{DiffSummary, FileDiff, Lang, is_doc_path, is_manifest_path, is_test_path};
use crate::router::{LensBucket, LensMatch};
use crate::scanner::{
    StaticScanResult, contains_standalone_call, contains_word, is_comment_only,
    mask_string_literals, strip_comments,
};

pub(crate) fn detect_security_boundary(
    summary: &DiffSummary,
    scan: &StaticScanResult,
) -> Option<LensMatch> {
    let mut files = BTreeSet::new();
    let mut reasons = BTreeSet::new();

    for f in &summary.files {
        if f.is_binary || f.is_lock_or_generated || f.is_doc_file || f.is_test_file {
            continue;
        }
        let lower = f.path.to_ascii_lowercase();
        if is_security_sensitive_path(&lower) {
            files.insert(f.path.clone());
            reasons.insert("security-sensitive path");
        }
        for dl in &f.added_lines {
            if dl.in_test_context {
                continue;
            }
            let trimmed = dl.text.trim();
            if is_comment_only(trimmed, f.lang) {
                continue;
            }
            let code = strip_comments(trimmed, f.lang);
            let masked = mask_string_literals(&code, f.lang);
            if has_security_code_signal(&code, &masked, f.lang) {
                files.insert(f.path.clone());
                reasons.insert("security/syscall/exec/fs/sql/auth primitive");
                break;
            }
        }
    }

    // Also inspect untracked non-test, non-doc file paths for security sensitivity.
    for p in &summary.untracked_files {
        if !is_doc_path(p)
            && !is_test_path(p)
            && is_security_sensitive_path(&p.to_ascii_lowercase())
        {
            files.insert(p.clone());
            reasons.insert("security-sensitive untracked path");
        }
    }

    // Union complete static-gate security files (decoupled from MAX_EMITTED_FLAGS).
    for p in &scan.prod_security_files {
        files.insert(p.clone());
        reasons.insert("static-gate security/exec/unsafe/fs flag");
    }

    if files.is_empty() {
        return None;
    }
    let reason_str: Vec<&str> = reasons.into_iter().collect();
    Some(LensMatch {
        name: "security-boundary",
        priority: 1,
        bucket: LensBucket::Security,
        reason: format!(
            "matched {} in {} file(s)",
            reason_str.join(", "),
            files.len()
        ),
        files: files.into_iter().collect(),
    })
}

pub fn is_security_sensitive_path(lower: &str) -> bool {
    if lower.contains(".github/workflows/") {
        return true;
    }
    let base = lower.rsplit('/').next().unwrap_or(lower);
    if matches!(base, "hooks.json" | "permissions.json" | "schema.sql") {
        return true;
    }

    let is_frontend_ui_hook = base.starts_with("use")
        && (base.ends_with(".ts")
            || base.ends_with(".tsx")
            || base.ends_with(".js")
            || base.ends_with(".jsx"));

    for tok in lower.split(|c: char| !c.is_ascii_alphanumeric()) {
        if matches!(
            tok,
            "guard"
                | "guards"
                | "auth"
                | "authn"
                | "authz"
                | "oauth"
                | "keychain"
                | "crypto"
                | "secret"
                | "secrets"
                | "credential"
                | "credentials"
                | "sandbox"
                | "permission"
                | "permissions"
                | "migration"
                | "migrations"
        ) {
            return true;
        }
        if matches!(tok, "hook" | "hooks") && !is_frontend_ui_hook {
            return true;
        }
    }
    false
}

/// Narrow high-risk execution/privilege primitives that escalate `recommend_tier` to `Thorough`.
pub(crate) fn has_high_risk_security_primitive(_code: &str, masked: &str, lang: Lang) -> bool {
    const HIGH_RISK_MASKED: &[&str] = &[
        "os.system(",
        "execSync(",
        "BypassSandbox",
        "libc::",
        "chmod",
        "chown",
        "sigaction",
        "tcsetattr",
    ];
    if HIGH_RISK_MASKED.iter().any(|p| masked.contains(p)) {
        return true;
    }
    if contains_standalone_call(masked, "eval") || contains_standalone_call(masked, "exec") {
        return true;
    }
    lang == Lang::Shell && contains_word(masked, "eval")
}

fn has_security_code_signal(code: &str, masked: &str, lang: Lang) -> bool {
    // Code-level tokens checked on string-masked code (prevents log/echo false positives).
    const MASKED_PATTERNS: &[&str] = &[
        "O_NOFOLLOW",
        "O_CREAT",
        "F_GETPATH",
        "canonicalize",
        "symlink",
        "read_link",
        "Command::new",
        "subprocess.",
        "os.system(",
        "execSync(",
        "spawnSync(",
        "execFile(",
        "remove_dir_all",
        "remove_file",
        "shutil.rmtree",
        "rmSync(",
        "SQLITE_OPEN_",
        "chmod",
        "chown",
        "codesign",
        "BypassSandbox",
        "sigaction",
        "tcsetattr",
        "libc::",
    ];
    if MASKED_PATTERNS.iter().any(|p| masked.contains(p)) {
        return true;
    }
    if contains_word(masked, "unsafe")
        || contains_standalone_call(masked, "eval")
        || contains_standalone_call(masked, "exec")
    {
        return true;
    }
    if lang == Lang::Shell && contains_word(masked, "eval") {
        return true;
    }
    // Intentionally string-embedded security primitives checked on unmasked code.
    code.contains("PRAGMA ") || code.contains("child_process")
}

pub(crate) fn detect_silent_failure(summary: &DiffSummary) -> Option<LensMatch> {
    let mut files = BTreeSet::new();
    for f in &summary.files {
        if !f.is_effective_code() || f.is_test_file {
            continue;
        }
        for dl in &f.added_lines {
            if dl.in_test_context {
                continue;
            }
            let trimmed = dl.text.trim();
            if is_comment_only(trimmed, f.lang) {
                continue;
            }
            let code = strip_comments(trimmed, f.lang);
            let masked = mask_string_literals(&code, f.lang);
            if masked.contains("unwrap_or")
                || masked.contains(".ok()")
                || masked.contains("let _ =")
                || contains_word(&masked, "catch")
                || contains_word(&masked, "except")
                || contains_word(&masked, "fallback")
                || masked.contains("|| default")
                || masked.contains("|| null")
                || masked.contains("|| None")
                || masked.contains("2>/dev/null")
            {
                files.insert(f.path.clone());
                break;
            }
        }
    }
    if files.is_empty() {
        return None;
    }
    Some(LensMatch {
        name: "silent-failure",
        priority: 2,
        bucket: LensBucket::Correctness,
        reason: format!(
            "fallback/error-handling constructs in {} file(s)",
            files.len()
        ),
        files: files.into_iter().collect(),
    })
}

pub(crate) fn detect_cross_file_impact(summary: &DiffSummary) -> Option<LensMatch> {
    let mut files = BTreeSet::new();
    for f in &summary.files {
        if f.is_binary || f.is_lock_or_generated || f.is_test_file {
            continue;
        }
        let lower = f.path.to_ascii_lowercase();
        let base = lower.rsplit('/').next().unwrap_or(&lower);
        if matches!(
            base,
            "hooks.json" | "plugin.json" | "mcp_config.json" | "makefile" | "cmakelists.txt"
        ) {
            files.insert(f.path.clone());
            continue;
        }
        if f.is_doc_file {
            continue;
        }
        let removed_pub = f
            .removed_lines
            .iter()
            .any(|l| !l.in_test_context && is_public_signature_line(&l.text, f.lang));
        let added_pub = f
            .added_lines
            .iter()
            .any(|l| !l.in_test_context && is_public_signature_line(&l.text, f.lang));
        if removed_pub || (added_pub && !f.is_new_file && summary.prod_code_files() >= 2) {
            files.insert(f.path.clone());
        }
    }
    if files.is_empty() {
        return None;
    }
    Some(LensMatch {
        name: "cross-file-impact",
        priority: 4,
        bucket: LensBucket::Correctness,
        reason: format!(
            "public signature / contract / manifest changes in {} file(s)",
            files.len()
        ),
        files: files.into_iter().collect(),
    })
}

fn is_public_signature_line(line: &str, lang: Lang) -> bool {
    let t = line.trim();
    match lang {
        Lang::Rust => {
            t.starts_with("pub fn ")
                || t.starts_with("pub async fn ")
                || t.starts_with("pub struct ")
                || t.starts_with("pub enum ")
                || t.starts_with("pub trait ")
                || t.starts_with("pub type ")
                || t.starts_with("pub const ")
        }
        Lang::TypeScript | Lang::JavaScript => {
            t.starts_with("export function ")
                || t.starts_with("export async function ")
                || t.starts_with("export class ")
                || t.starts_with("export interface ")
                || t.starts_with("export type ")
                || t.starts_with("export const ")
        }
        Lang::Python => t.starts_with("def ") && !t.starts_with("def _"),
        Lang::Go => {
            t.starts_with("func ")
                && t.strip_prefix("func ")
                    .and_then(|s| s.chars().next())
                    .is_some_and(|c| c.is_ascii_uppercase())
        }
        Lang::Swift => {
            t.starts_with("public func ")
                || t.starts_with("public struct ")
                || t.starts_with("public class ")
                || t.starts_with("public enum ")
                || t.starts_with("public protocol ")
        }
        _ => false,
    }
}

pub(crate) fn detect_removed_behavior(summary: &DiffSummary) -> Option<LensMatch> {
    let mut files = BTreeSet::new();
    let mut removed_substantive = 0usize;

    for f in &summary.files {
        if !f.is_effective_prod_code() {
            continue;
        }
        let count = f
            .removed_lines
            .iter()
            .filter(|l| !l.in_test_context && !is_comment_only(l.text.trim(), f.lang))
            .count();
        if count > 0 {
            removed_substantive += count;
            files.insert(f.path.clone());
        }
    }

    if removed_substantive < 3 {
        return None;
    }
    Some(LensMatch {
        name: "removed-behavior",
        priority: 5,
        bucket: LensBucket::Correctness,
        reason: format!(
            "{removed_substantive} substantive prod code lines removed across {} file(s)",
            files.len()
        ),
        files: files.into_iter().collect(),
    })
}

pub(crate) fn detect_concurrency(summary: &DiffSummary) -> Option<LensMatch> {
    let mut files = BTreeSet::new();
    const PATTERNS: &[&str] = &[
        "Mutex",
        "RwLock",
        "Arc<",
        "tokio::",
        "rayon::",
        "par_iter",
        "thread::",
        "Ordering::",
        "Atomic",
        "lockf",
        "flock",
        "sigaction",
        "libc::pipe",
        "libc::poll",
        "mpsc::",
        "Condvar",
    ];
    for f in &summary.files {
        if !f.is_effective_code() || f.is_test_file {
            continue;
        }
        for dl in &f.added_lines {
            if dl.in_test_context {
                continue;
            }
            let trimmed = dl.text.trim();
            if is_comment_only(trimmed, f.lang) {
                continue;
            }
            let code = strip_comments(trimmed, f.lang);
            let masked = mask_string_literals(&code, f.lang);
            if PATTERNS.iter().any(|p| masked.contains(p))
                || contains_word(&masked, "async")
                || contains_word(&masked, "await")
                || contains_word(&masked, "spawn")
            {
                files.insert(f.path.clone());
                break;
            }
        }
    }
    if files.is_empty() {
        return None;
    }
    Some(LensMatch {
        name: "concurrency",
        priority: 6,
        bucket: LensBucket::Security,
        reason: format!(
            "async/threading/locking/signal primitives in {} file(s)",
            files.len()
        ),
        files: files.into_iter().collect(),
    })
}

pub(crate) fn detect_language_pitfall(
    summary: &DiffSummary,
    scan: &StaticScanResult,
) -> Option<LensMatch> {
    let mut files: BTreeSet<String> = scan.prod_pitfall_files.clone();
    for f in &summary.files {
        if !f.is_effective_prod_code() {
            continue;
        }
        for dl in &f.added_lines {
            if dl.in_test_context {
                continue;
            }
            let trimmed = dl.text.trim();
            if is_comment_only(trimmed, f.lang) {
                continue;
            }
            let code = strip_comments(trimmed, f.lang);
            let masked = mask_string_literals(&code, f.lang);
            let hit = match f.lang {
                Lang::Rust => {
                    masked.contains("mem::")
                        || masked.contains(" as u32")
                        || masked.contains(" as i32")
                        || masked.contains(" as usize")
                        || masked.contains(" as i64")
                        || masked.contains("panic!(")
                }
                Lang::TypeScript | Lang::JavaScript => {
                    masked.contains(": any")
                        || masked.contains("as any")
                        || masked.contains(" == ")
                        || masked.contains(" != ")
                }
                Lang::Python => masked.contains("shell=True") || masked.contains("pickle."),
                Lang::Go => masked.contains("_ = ") || masked.contains("panic("),
                _ => false,
            };
            if hit {
                files.insert(f.path.clone());
                break;
            }
        }
    }
    if files.is_empty() {
        return None;
    }
    Some(LensMatch {
        name: "language-pitfall",
        priority: 7,
        bucket: LensBucket::Correctness,
        reason: format!(
            "language-specific hazard patterns in {} file(s)",
            files.len()
        ),
        files: files.into_iter().collect(),
    })
}

pub(crate) fn detect_type_design(summary: &DiffSummary) -> Option<LensMatch> {
    let mut files = BTreeSet::new();
    for f in &summary.files {
        if !f.is_effective_prod_code() {
            continue;
        }
        for dl in &f.added_lines {
            if dl.in_test_context {
                continue;
            }
            let trimmed = dl.text.trim();
            if is_comment_only(trimmed, f.lang) {
                continue;
            }
            let code = strip_comments(trimmed, f.lang);
            let masked = mask_string_literals(&code, f.lang);
            if contains_word(&masked, "struct")
                || contains_word(&masked, "enum")
                || contains_word(&masked, "trait")
                || contains_word(&masked, "interface")
                || contains_word(&masked, "protocol")
                || (matches!(f.lang, Lang::TypeScript | Lang::Python | Lang::Swift)
                    && contains_word(&masked, "class"))
            {
                files.insert(f.path.clone());
                break;
            }
        }
    }
    if files.is_empty() {
        return None;
    }
    Some(LensMatch {
        name: "type-design",
        priority: 8,
        bucket: LensBucket::Correctness,
        reason: format!(
            "new/changed type/trait/interface definitions in {} file(s)",
            files.len()
        ),
        files: files.into_iter().collect(),
    })
}

pub(crate) fn detect_test_coverage(summary: &DiffSummary) -> Option<LensMatch> {
    let prod_added = summary.effective_prod_added();
    if prod_added < 15 {
        return None;
    }
    let has_test_changes = summary.test_files() > 0
        || summary
            .files
            .iter()
            .any(|f| f.is_effective_code() && f.added_lines.iter().any(|l| l.in_test_context));
    if has_test_changes {
        return None;
    }
    let files: Vec<String> = summary
        .files
        .iter()
        .filter(|f| f.is_effective_prod_code() && !f.added_lines.is_empty())
        .map(|f| f.path.clone())
        .collect();
    Some(LensMatch {
        name: "test-coverage",
        priority: 9,
        bucket: LensBucket::Correctness,
        reason: format!(
            "+{prod_added} prod lines added across {} file(s) with zero test changes",
            files.len()
        ),
        files,
    })
}

pub(crate) fn detect_wrapper_proxy(summary: &DiffSummary) -> Option<LensMatch> {
    let mut files = BTreeSet::new();
    const KEYWORDS: &[&str] = &[
        "wrapper",
        "proxy",
        "adapter",
        "middleware",
        "passthrough",
        "router",
    ];
    for f in &summary.files {
        if !f.is_effective_prod_code() {
            continue;
        }
        let lower = f.path.to_ascii_lowercase();
        if KEYWORDS.iter().any(|k| lower.contains(k)) {
            files.insert(f.path.clone());
            continue;
        }
        for dl in &f.added_lines {
            let trimmed = dl.text.trim();
            if is_comment_only(trimmed, f.lang) {
                continue;
            }
            let code = strip_comments(trimmed, f.lang);
            let masked = mask_string_literals(&code, f.lang).to_ascii_lowercase();
            if KEYWORDS.iter().any(|k| contains_word(&masked, k)) {
                files.insert(f.path.clone());
                break;
            }
        }
    }
    if files.is_empty() {
        return None;
    }
    Some(LensMatch {
        name: "wrapper-proxy",
        priority: 10,
        bucket: LensBucket::Correctness,
        reason: format!(
            "wrapper/proxy/router/adapter logic in {} file(s)",
            files.len()
        ),
        files: files.into_iter().collect(),
    })
}

pub(crate) fn detect_dependency(summary: &DiffSummary) -> Option<LensMatch> {
    let mut files: BTreeSet<String> = summary
        .files
        .iter()
        .filter(|f| f.is_manifest)
        .map(|f| f.path.clone())
        .collect();
    for p in &summary.untracked_files {
        if is_manifest_path(p) {
            files.insert(p.clone());
        }
    }
    if files.is_empty() {
        return None;
    }
    let list: Vec<String> = files.into_iter().collect();
    Some(LensMatch {
        name: "dependency",
        priority: 11,
        bucket: LensBucket::Security,
        reason: format!("dependency manifest/lockfile changed: {}", list.join(", ")),
        files: list,
    })
}

pub(crate) fn detect_comment_accuracy(summary: &DiffSummary) -> Option<LensMatch> {
    let mut files = BTreeSet::new();
    const CONTRACT_WORDS: &[&str] = &[
        "protocol",
        "wire",
        "schema",
        "endpoint",
        "invariant",
        "safety:",
        "rfc",
        "sqlite",
        "http",
        "api ",
        "contract",
    ];
    for f in &summary.files {
        if f.is_binary || f.is_lock_or_generated {
            continue;
        }
        for dl in &f.added_lines {
            let trimmed = dl.text.trim();
            if !f.is_doc_file && !is_comment_only(trimmed, f.lang) {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();
            if CONTRACT_WORDS.iter().any(|w| lower.contains(w)) {
                files.insert(f.path.clone());
                break;
            }
        }
    }
    if files.is_empty() {
        return None;
    }
    Some(LensMatch {
        name: "comment-accuracy",
        priority: 12,
        bucket: LensBucket::Correctness,
        reason: format!(
            "protocol/SAFETY/schema contract comments or docs in {} file(s)",
            files.len()
        ),
        files: files.into_iter().collect(),
    })
}

pub(crate) fn detect_simplification(summary: &DiffSummary) -> Option<LensMatch> {
    let net_added = summary
        .effective_code_added()
        .saturating_sub(summary.effective_code_removed());
    let code_files = summary.code_files();
    let oversized_files: Vec<String> = summary
        .files
        .iter()
        .filter(|f| f.is_effective_prod_code() && !f.added_lines.is_empty() && f.max_new_line > 800)
        .map(|f| f.path.clone())
        .collect();
    if net_added < 80 && code_files < 5 && oversized_files.is_empty() {
        return None;
    }
    let mut files: Vec<String> = oversized_files.clone();
    for f in summary
        .files
        .iter()
        .filter(|f: &&FileDiff| f.is_effective_code() && !f.added_lines.is_empty())
    {
        if !files.contains(&f.path) {
            files.push(f.path.clone());
        }
        if files.len() >= 8 {
            break;
        }
    }
    let reason = if !oversized_files.is_empty() {
        format!(
            "{} prod file(s) exceed 800-line maintainability ceiling (net +{net_added} lines across {code_files} code file(s))",
            oversized_files.len()
        )
    } else {
        format!(
            "large effective code addition (net +{net_added} lines across {code_files} code file(s))"
        )
    };
    Some(LensMatch {
        name: "simplification",
        priority: 13,
        bucket: LensBucket::Correctness,
        reason,
        files,
    })
}
