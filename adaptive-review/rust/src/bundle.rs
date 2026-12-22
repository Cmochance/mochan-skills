//! Deterministic, secret-gated, line-numbered context + diff bundler for Web Gemini review.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use crate::bundle_diff::{check_sanitized_diff_for_secrets, filter_sensitive_diff_sections};
use crate::config::{atomic_write_private, atomic_write_shared_md, validate_slug};
use crate::diff::{
    DiffSource, DiffSummary, Lang, is_lock_or_generated_path, is_test_path, load_diff_with_raw,
    validate_git_range,
};
use crate::router::{ReviewTier, route_diff};
use crate::scanner::{StaticScanResult, detect_hardcoded_secret, scan_static_flags};

pub const DEFAULT_MAX_BUNDLE_BYTES: usize = 600 * 1024;
pub const DEFAULT_FILE_HOOK_SNAPSHOT_BYTES: usize = 4 * 1024 * 1024;
pub const MIN_MAX_BUNDLE_BYTES: usize = 32 * 1024;
pub const HARD_CAP_MAX_BUNDLE_BYTES: usize = 8 * 1024 * 1024;
const MAX_SINGLE_SOURCE_FILE_BYTES: u64 = 256 * 1024;

pub fn validate_max_bundle_bytes(val: usize) -> Result<usize, String> {
    if !(MIN_MAX_BUNDLE_BYTES..=HARD_CAP_MAX_BUNDLE_BYTES).contains(&val) {
        return Err(format!(
            "max_bundle_bytes {val} out of allowed range [{MIN_MAX_BUNDLE_BYTES}..={HARD_CAP_MAX_BUNDLE_BYTES}] (32 KiB .. 8 MiB)"
        ));
    }
    Ok(val)
}
const MAX_SIBLING_FILE_BYTES: u64 = 32 * 1024;
const MAX_CONTRACT_FILE_BYTES: u64 = 128 * 1024;
const MAX_SIBLING_FILES: usize = 8;

#[derive(Debug, Clone)]
pub struct BundleRequest {
    pub repo: PathBuf,
    pub source: DiffSource,
    pub project: String,
    pub task: String,
    pub round: String,
    pub tier_override: Option<ReviewTier>,
    pub contract_file: Option<PathBuf>,
    pub max_bundle_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BundleError {
    SecretDetected { details: Vec<String> },
    Other(String),
}

impl BundleError {
    pub fn message(&self) -> String {
        match self {
            Self::SecretDetected { details } => format!(
                "hardcoded secret detected; aborting upload: {}",
                details.join("; ")
            ),
            Self::Other(msg) => msg.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct VerifiedBundleMarkdown {
    pub tier: ReviewTier,
    pub selected_lenses: Vec<String>,
    pub dropped_lenses: Vec<String>,
    pub bundled_files: Vec<String>,
    pub skipped_files: Vec<String>,
    pub snapshot_truncated: bool,
    pub markdown: String,
}

#[derive(Debug, Clone)]
pub struct BundleOutcome {
    pub tier: ReviewTier,
    pub selected_lenses: Vec<String>,
    pub dropped_lenses: Vec<String>,
    pub bundled_files: Vec<String>,
    pub skipped_files: Vec<String>,
    pub state_bundle_path: PathBuf,
    pub drive_bundle_path: PathBuf,
    pub bytes_written: usize,
}

pub fn build_review_bundle(
    req: &BundleRequest,
    state_dir: &Path,
    drive_root: &Path,
) -> Result<BundleOutcome, BundleError> {
    if drive_root.as_os_str().is_empty() {
        return Err(BundleError::Other(
            "missing required drive_root (empty path); configure drive_root before building Drive review bundles"
                .to_string(),
        ));
    }
    validate_slug("project", &req.project).map_err(BundleError::Other)?;
    validate_slug("task", &req.task).map_err(BundleError::Other)?;
    validate_slug("round", &req.round).map_err(BundleError::Other)?;

    let repo_canon = fs::canonicalize(&req.repo).map_err(|e| {
        BundleError::Other(format!(
            "failed to canonicalize repository '{}': {e}",
            req.repo.display()
        ))
    })?;

    let (raw_diff, summary) =
        load_diff_with_raw(&repo_canon, &req.source).map_err(BundleError::Other)?;
    let scan = scan_static_flags(&summary);
    build_review_bundle_from_loaded(
        req,
        &repo_canon,
        &raw_diff,
        &summary,
        &scan,
        state_dir,
        drive_root,
    )
}

pub fn build_review_bundle_from_loaded(
    req: &BundleRequest,
    repo_canon: &Path,
    raw_diff: &str,
    summary: &DiffSummary,
    scan: &StaticScanResult,
    state_dir: &Path,
    drive_root: &Path,
) -> Result<BundleOutcome, BundleError> {
    if drive_root.as_os_str().is_empty() {
        return Err(BundleError::Other(
            "missing required drive_root (empty path); configure drive_root before building Drive review bundles"
                .to_string(),
        ));
    }
    let assembled = assemble_verified_bundle_markdown(req, repo_canon, raw_diff, summary, scan)?;
    let state_bundle_path = state_dir.join(format!(
        "{}-{}-{}-bundle.md",
        req.project, req.task, req.round
    ));
    let drive_bundle_path = drive_root
        .join("OrcaSync")
        .join(&req.project)
        .join(&req.task)
        .join(format!("{}_review_bundle.md", req.round));

    atomic_write_private(&state_bundle_path, assembled.markdown.as_bytes())
        .map_err(BundleError::Other)?;
    atomic_write_shared_md(&drive_bundle_path, assembled.markdown.as_bytes())
        .map_err(BundleError::Other)?;

    Ok(BundleOutcome {
        tier: assembled.tier,
        selected_lenses: assembled.selected_lenses,
        dropped_lenses: assembled.dropped_lenses,
        bundled_files: assembled.bundled_files,
        skipped_files: assembled.skipped_files,
        state_bundle_path,
        drive_bundle_path,
        bytes_written: assembled.markdown.len(),
    })
}

/// Assemble a secret-scanned, sensitive-path-filtered Markdown review snapshot without writing to
/// Google Drive (reused identically by both `Bundle` uploads and `FileHook` local snapshots).
pub fn assemble_verified_bundle_markdown(
    req: &BundleRequest,
    repo_canon: &Path,
    raw_diff: &str,
    summary: &DiffSummary,
    scan: &StaticScanResult,
) -> Result<VerifiedBundleMarkdown, BundleError> {
    validate_slug("project", &req.project).map_err(BundleError::Other)?;
    validate_slug("task", &req.task).map_err(BundleError::Other)?;
    validate_slug("round", &req.round).map_err(BundleError::Other)?;

    // Gate 1: Block immediately if diff static scan detected any hardcoded secret.
    if scan.prod_secret_count > 0
        || scan
            .flags
            .iter()
            .any(|f| f.category == "hardcoded-secret" && !f.in_test)
    {
        let details: Vec<String> = scan
            .flags
            .iter()
            .filter(|f| f.category == "hardcoded-secret")
            .map(|f| format!("{}:{}", f.file, f.line))
            .collect();
        return Err(BundleError::SecretDetected {
            details: if details.is_empty() {
                vec!["static_gate.prod_secret_count > 0".to_string()]
            } else {
                details
            },
        });
    }

    // Filter sensitive hunks (checking both a/ and b/ paths, quoted paths, and raw unified headers).
    let sanitized_diff = filter_sensitive_diff_sections(raw_diff);

    // Gate 2: Scan EVERY non-header line (+, -, and context) of sanitized_diff so removed secrets,
    // deleted secret files, >256KiB files, and *.md/*.txt diffs cannot leak to Google Drive.
    check_sanitized_diff_for_secrets(&sanitized_diff)?;

    let contract_text = match &req.contract_file {
        Some(p) => Some(load_and_scan_contract_file(p)?),
        None => None,
    };

    let decision = route_diff(summary, scan, req.tier_override);
    let selected_lenses: Vec<String> = decision
        .selected_lenses
        .iter()
        .map(|l| l.name.to_string())
        .collect();
    let dropped_lenses: Vec<String> = decision
        .dropped_lenses
        .iter()
        .map(|l| l.name.to_string())
        .collect();

    // Collect primary changed files + same-module sibling interface files.
    let mut primary_rels: Vec<String> = Vec::new();
    let mut seen = BTreeSet::new();
    let mut skipped_files: Vec<String> = Vec::new();
    let mut touched_dirs = BTreeSet::new();

    for f in &summary.files {
        if f.is_deleted_file || f.is_binary || f.is_lock_or_generated {
            continue;
        }
        if seen.insert(f.path.clone()) {
            if let Some((dir, _)) = f.path.rsplit_once('/') {
                touched_dirs.insert(dir.to_string());
            }
            primary_rels.push(f.path.clone());
        }
    }
    for u in &summary.untracked_files {
        if !is_lock_or_generated_path(u) && seen.insert(u.clone()) {
            if let Some((dir, _)) = u.rsplit_once('/') {
                touched_dirs.insert(dir.to_string());
            }
            primary_rels.push(u.clone());
        }
    }

    let sibling_rels = if matches!(req.source, DiffSource::File(_)) {
        Vec::new()
    } else {
        discover_sibling_interface_files(repo_canon, &req.source, &touched_dirs, &mut seen)
    };

    // Load & secret-scan candidate files matching `req.source` revision before writing any output.
    let mut primary_loaded: Vec<(String, String)> = Vec::new();
    let mut primary_size_or_read_skipped = false;
    if !matches!(req.source, DiffSource::File(_)) {
        for rel in primary_rels {
            match load_source_at_diff_target(
                repo_canon,
                &req.source,
                &rel,
                MAX_SINGLE_SOURCE_FILE_BYTES,
            ) {
                Ok(Some(content)) => {
                    check_file_for_secrets(&rel, &content, false)?;
                    primary_loaded.push((rel, content));
                }
                Ok(None) => {
                    if !is_sensitive_bundle_path(&rel) && !is_lock_or_generated_path(&rel) {
                        primary_size_or_read_skipped = true;
                    }
                    skipped_files.push(rel);
                }
                Err(e) => return Err(e),
            }
        }
    }

    let mut sibling_loaded: Vec<(String, String)> = Vec::new();
    for rel in sibling_rels {
        if let Ok(Some(content)) =
            load_source_at_diff_target(repo_canon, &req.source, &rel, MAX_SIBLING_FILE_BYTES)
        {
            check_file_for_secrets(&rel, &content, false)?;
            sibling_loaded.push((rel, content));
        }
    }

    // Assemble Markdown bundle within max_bundle_bytes budget.
    let max_bytes = validate_max_bundle_bytes(req.max_bundle_bytes).map_err(BundleError::Other)?;
    let mut body = String::with_capacity(64 * 1024);
    let mut snapshot_truncated = summary.truncated || primary_size_or_read_skipped;

    if let Some(contract) = contract_text
        && !contract.trim().is_empty()
    {
        let _ = writeln!(body, "\n## 2. Approved Task Spec / Contract\n");
        let contract_budget = max_bytes / 6;
        let trimmed_contract = contract.trim_end();
        if trimmed_contract.len() > contract_budget {
            snapshot_truncated = true;
        }
        body.push_str(truncate_utf8(trimmed_contract, contract_budget));
        body.push('\n');
    }

    let _ = writeln!(body, "\n## 3. Unified Diff\n");
    body.push_str("```diff\n");
    let diff_budget = max_bytes.saturating_mul(2) / 3;
    if sanitized_diff.len() <= diff_budget {
        body.push_str(sanitized_diff.trim_end());
    } else {
        snapshot_truncated = true;
        body.push_str(truncate_utf8(&sanitized_diff, diff_budget));
        body.push_str("\n... [diff truncated to fit bundle budget]");
    }
    body.push_str("\n```\n");

    let _ = writeln!(body, "\n## 4. Line-Numbered Source Context\n");
    let header_reserve = 2048usize;
    let mut bundled_files = Vec::new();
    for (label, list) in [
        ("Changed File", primary_loaded),
        ("Module Context", sibling_loaded),
    ] {
        for (rel, content) in list {
            let formatted = format_numbered_file(label, &rel, &content);
            if header_reserve + body.len() + formatted.len() > max_bytes {
                snapshot_truncated = true;
                skipped_files.push(format!("{rel} (budget-cap)"));
                continue;
            }
            body.push_str(&formatted);
            bundled_files.push(rel);
        }
    }

    if !skipped_files.is_empty() {
        let _ = writeln!(body, "\n## 5. Excluded / Skipped Paths\n");
        for s in &skipped_files {
            let _ = writeln!(body, "- `{s}`");
        }
    }

    let mut md = String::with_capacity(body.len() + header_reserve);
    let _ = writeln!(
        md,
        "# Adaptive Review Bundle — {} / {} ({})",
        req.project, req.task, req.round
    );
    let _ = writeln!(md, "\n## 1. Routing & Gate Metadata\n");
    let _ = writeln!(md, "- **Project**: `{}`", req.project);
    let _ = writeln!(md, "- **Task**: `{}`", req.task);
    let _ = writeln!(md, "- **Round**: `{}`", req.round);
    let _ = writeln!(md, "- **Tier**: `{}`", decision.tier.as_str());
    let _ = writeln!(md, "- **Snapshot Truncated**: `{snapshot_truncated}`");
    let _ = writeln!(
        md,
        "- **Selected Lenses**: {}",
        if selected_lenses.is_empty() {
            "`none`".to_string()
        } else {
            selected_lenses
                .iter()
                .map(|s| format!("`{s}`"))
                .collect::<Vec<_>>()
                .join(", ")
        }
    );
    let _ = writeln!(
        md,
        "- **Dropped Lenses**: {}",
        if dropped_lenses.is_empty() {
            "`none`".to_string()
        } else {
            dropped_lenses
                .iter()
                .map(|s| format!("`{s}`"))
                .collect::<Vec<_>>()
                .join(", ")
        }
    );

    let safe_flags: Vec<_> = scan
        .flags
        .iter()
        .filter(|fl| !is_sensitive_bundle_path(&fl.file))
        .collect();
    if !safe_flags.is_empty() {
        let _ = writeln!(md, "\n### Static Gate Signals (`ar-route`)\n");
        for fl in safe_flags {
            let snippet = if fl.category == "hardcoded-secret" {
                "[REDACTED SECRET CANDIDATE]"
            } else {
                fl.snippet.as_str()
            };
            let _ = writeln!(
                md,
                "- `[{}|{}]` `{}:{}` — `{snippet}`",
                fl.severity.as_str(),
                fl.category,
                fl.file,
                fl.line
            );
        }
    }

    md.push_str(&body);

    Ok(VerifiedBundleMarkdown {
        tier: decision.tier,
        selected_lenses,
        dropped_lenses,
        bundled_files,
        skipped_files,
        snapshot_truncated,
        markdown: md,
    })
}

fn load_and_scan_contract_file(path: &Path) -> Result<String, BundleError> {
    let path_str = path.to_string_lossy();
    if is_sensitive_bundle_path(&path_str) {
        return Err(BundleError::Other(format!(
            "refusing sensitive path as --contract-file: '{}'",
            path.display()
        )));
    }
    let sym_meta = fs::symlink_metadata(path).map_err(|e| {
        BundleError::Other(format!(
            "failed to stat contract file '{}': {e}",
            path.display()
        ))
    })?;
    if sym_meta.file_type().is_symlink() {
        return Err(BundleError::Other(format!(
            "refusing symlinked --contract-file: '{}'",
            path.display()
        )));
    }
    let canon = fs::canonicalize(path).map_err(|e| {
        BundleError::Other(format!(
            "failed to resolve contract file '{}': {e}",
            path.display()
        ))
    })?;
    if is_sensitive_bundle_path(&canon.to_string_lossy()) {
        return Err(BundleError::Other(format!(
            "refusing sensitive canonical target for --contract-file: '{}'",
            canon.display()
        )));
    }
    let meta = fs::metadata(&canon).map_err(|e| {
        BundleError::Other(format!(
            "failed to stat contract file '{}': {e}",
            canon.display()
        ))
    })?;
    if !meta.is_file() || meta.len() > MAX_CONTRACT_FILE_BYTES {
        return Err(BundleError::Other(format!(
            "contract file '{}' is not a regular file or exceeds 128 KiB",
            path.display()
        )));
    }
    let content = fs::read_to_string(&canon).map_err(|e| {
        BundleError::Other(format!(
            "failed to read contract file '{}': {e}",
            canon.display()
        ))
    })?;
    check_file_for_secrets("contract-file", &content, true)?;
    Ok(content)
}

fn check_file_for_secrets(
    rel: &str,
    content: &str,
    force_scan_even_if_test: bool,
) -> Result<(), BundleError> {
    if !force_scan_even_if_test && is_test_path(rel) {
        return Ok(());
    }
    let mut hits = Vec::new();
    for (idx, line) in content.lines().enumerate() {
        if detect_hardcoded_secret(line).is_some() {
            hits.push(format!("{rel}:{}", idx + 1));
            if hits.len() >= 5 {
                break;
            }
        }
    }
    if !hits.is_empty() {
        return Err(BundleError::SecretDetected { details: hits });
    }
    Ok(())
}

pub fn is_sensitive_bundle_path(rel: &str) -> bool {
    let norm = rel.replace('\\', "/");
    let lower = norm.to_ascii_lowercase();
    for seg in lower.split('/') {
        if matches!(
            seg,
            "resources" | "node_modules" | "target" | "dist" | ".git" | ".workflow"
        ) {
            return true;
        }
    }
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    if base == ".env" || base.starts_with(".env.") {
        return !matches!(
            base,
            ".env.example" | ".env.sample" | ".env.template" | ".env.test.example"
        );
    }
    if base.starts_with("config.local.")
        || base.ends_with(".pem")
        || base.ends_with(".key")
        || base.ends_with(".p12")
        || base.ends_with(".pfx")
        || base.starts_with("id_rsa")
        || base.starts_with("id_ed25519")
    {
        return true;
    }
    if (base.contains("credential") || base.contains("secret"))
        && (base.ends_with(".json") || base.ends_with(".yaml") || base.ends_with(".yml"))
    {
        return true;
    }
    false
}

fn load_source_at_diff_target(
    repo_canon: &Path,
    source: &DiffSource,
    rel: &str,
    max_bytes: u64,
) -> Result<Option<String>, BundleError> {
    if rel.is_empty() || is_sensitive_bundle_path(rel) || is_lock_or_generated_path(rel) {
        return Ok(None);
    }
    if Path::new(rel).is_absolute()
        || Path::new(rel)
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Ok(None);
    }

    match source {
        DiffSource::WorkingTree => load_safe_repo_file(repo_canon, rel, max_bytes),
        DiffSource::Staged => load_git_blob_file(repo_canon, "", rel, max_bytes),
        DiffSource::Range(range) => {
            validate_git_range(range).map_err(BundleError::Other)?;
            if let Some(rev) = extract_range_target_rev(range) {
                validate_git_range(&rev).map_err(BundleError::Other)?;
                load_git_blob_file(repo_canon, &rev, rel, max_bytes)
            } else {
                load_safe_repo_file(repo_canon, rel, max_bytes)
            }
        }
        DiffSource::File(_) => Ok(None),
    }
}

fn extract_range_target_rev(range: &str) -> Option<String> {
    if let Some((_, rhs)) = range.rsplit_once("...") {
        Some(if rhs.is_empty() { "HEAD" } else { rhs }.to_string())
    } else if let Some((_, rhs)) = range.rsplit_once("..") {
        Some(if rhs.is_empty() { "HEAD" } else { rhs }.to_string())
    } else {
        None
    }
}

fn load_git_blob_file(
    repo_canon: &Path,
    rev: &str,
    rel: &str,
    max_bytes: u64,
) -> Result<Option<String>, BundleError> {
    // Check that committed entry is a regular blob (mode 100644/100755), never a symlink (120000)!
    let tree_rev = if rev.is_empty() { "HEAD" } else { rev };
    if !rev.is_empty()
        && let Ok(ls_out) = Command::new("git")
            .arg("--no-pager")
            .arg("-C")
            .arg(repo_canon)
            .args(["ls-tree", tree_rev, "--", rel])
            .output()
        && ls_out.status.success()
    {
        let line = String::from_utf8_lossy(&ls_out.stdout);
        let mode = line.split_whitespace().next().unwrap_or("");
        if mode == "120000" || mode == "160000" {
            return Ok(None);
        }
    } else if rev.is_empty()
        && let Ok(ls_idx) = Command::new("git")
            .arg("--no-pager")
            .arg("-C")
            .arg(repo_canon)
            .args(["ls-files", "--stage", "--", rel])
            .output()
        && ls_idx.status.success()
    {
        let line = String::from_utf8_lossy(&ls_idx.stdout);
        let mode = line.split_whitespace().next().unwrap_or("");
        if mode == "120000" || mode == "160000" {
            return Ok(None);
        }
    }

    let spec = format!("{rev}:{rel}");
    let mut child = match Command::new("git")
        .arg("--no-pager")
        .arg("-C")
        .arg(repo_canon)
        .args(["show", &spec])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return Ok(None),
    };

    let mut bytes = Vec::new();
    let limit = max_bytes.saturating_add(1);
    if let Some(out) = child.stdout.take() {
        let _ = out.take(limit).read_to_end(&mut bytes);
    }
    let Ok(status) = child.wait() else {
        return Ok(None);
    };
    if !status.success() || (bytes.len() as u64) > max_bytes || bytes.contains(&0) {
        return Ok(None);
    }
    String::from_utf8(bytes).map(Some).or(Ok(None))
}

fn load_safe_repo_file(
    repo_canon: &Path,
    rel: &str,
    max_bytes: u64,
) -> Result<Option<String>, BundleError> {
    let rel_path = Path::new(rel);
    let mut cur = repo_canon.to_path_buf();
    for comp in rel_path.components() {
        match comp {
            Component::Normal(part) => {
                cur.push(part);
                let meta = match fs::symlink_metadata(&cur) {
                    Ok(m) => m,
                    Err(_) => return Ok(None),
                };
                if meta.file_type().is_symlink() {
                    return Ok(None);
                }
            }
            _ => return Ok(None),
        }
    }

    let canon = match fs::canonicalize(&cur) {
        Ok(c) => c,
        Err(_) => return Ok(None),
    };
    if !canon.starts_with(repo_canon) {
        return Ok(None);
    }
    let meta = match fs::metadata(&canon) {
        Ok(m) => m,
        Err(_) => return Ok(None),
    };
    if !meta.is_file() || meta.len() > max_bytes {
        return Ok(None);
    }
    let bytes = match fs::read(&canon) {
        Ok(b) => b,
        Err(_) => return Ok(None),
    };
    if bytes.contains(&0) {
        return Ok(None);
    }
    String::from_utf8(bytes).map(Some).or(Ok(None))
}

fn discover_sibling_interface_files(
    repo_canon: &Path,
    source: &DiffSource,
    touched_dirs: &BTreeSet<String>,
    seen: &mut BTreeSet<String>,
) -> Vec<String> {
    const INTERFACE_BASENAMES: &[&str] = &[
        "types.rs",
        "mod.rs",
        "lib.rs",
        "error.rs",
        "types.ts",
        "index.ts",
        "schema.ts",
        "models.py",
    ];
    let mut out = Vec::new();
    for dir in touched_dirs {
        for cand in INTERFACE_BASENAMES {
            if out.len() >= MAX_SIBLING_FILES {
                return out;
            }
            let rel = format!("{dir}/{cand}");
            if seen.contains(&rel) {
                continue;
            }
            let exists = match source {
                DiffSource::WorkingTree => repo_canon.join(&rel).is_file(),
                DiffSource::Staged | DiffSource::Range(_) => {
                    load_source_at_diff_target(repo_canon, source, &rel, MAX_SIBLING_FILE_BYTES)
                        .ok()
                        .flatten()
                        .is_some()
                }
                DiffSource::File(_) => false,
            };
            if exists && seen.insert(rel.clone()) {
                out.push(rel);
            }
        }
    }
    out
}

fn format_numbered_file(label: &str, rel: &str, content: &str) -> String {
    let lang = Lang::from_path(rel).as_str();
    let mut buf = String::with_capacity(content.len() + 256);
    let _ = writeln!(buf, "### {label}: `{rel}`\n");
    let _ = writeln!(buf, "```{lang}");
    for (idx, line) in content.lines().enumerate() {
        let _ = writeln!(buf, "{:>4} | {}", idx + 1, line);
    }
    buf.push_str("```\n\n");
    buf
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}
