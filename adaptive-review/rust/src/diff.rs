//! Anti-noise unified diff parser and bounded, safe git diff collector.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::process::{Command, Stdio};

pub use crate::diff_classify::{
    is_doc_path, is_lock_or_generated_path, is_manifest_path, is_test_path,
};
use crate::diff_classify::{
    normalize_header_path, parse_diff_git_paths, parse_hunk_header, unquote_git_path,
};
use crate::diff_rust_tests::RustTestTracker;

/// Hard cap (32 MiB) on raw diff ingestion to guard against accidental huge blobs.
pub const MAX_DIFF_BYTES: usize = 32 * 1024 * 1024;
const MAX_STDERR_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Rust,
    TypeScript,
    JavaScript,
    Python,
    Go,
    Swift,
    Shell,
    CCpp,
    Sql,
    Config,
    Markdown,
    Other,
}

impl Lang {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::TypeScript => "ts",
            Self::JavaScript => "js",
            Self::Python => "python",
            Self::Go => "go",
            Self::Swift => "swift",
            Self::Shell => "shell",
            Self::CCpp => "c_cpp",
            Self::Sql => "sql",
            Self::Config => "config",
            Self::Markdown => "markdown",
            Self::Other => "other",
        }
    }

    pub fn from_path(path: &str) -> Self {
        let lower = path.to_ascii_lowercase();
        let base = lower.rsplit('/').next().unwrap_or(&lower);
        if base == "makefile" || base.ends_with(".mk") || base == "cmakelists.txt" {
            return Self::Shell;
        }
        if base == "dockerfile"
            || base.ends_with(".dockerfile")
            || (base.starts_with("requirements") && base.ends_with(".txt"))
        {
            return Self::Config;
        }
        let ext = base.rsplit('.').next().unwrap_or("");
        if ext == base {
            return Self::Other;
        }
        match ext {
            "rs" => Self::Rust,
            "ts" | "tsx" | "mts" | "cts" => Self::TypeScript,
            "js" | "jsx" | "mjs" | "cjs" => Self::JavaScript,
            "py" | "pyi" => Self::Python,
            "go" => Self::Go,
            "swift" => Self::Swift,
            "sh" | "bash" | "zsh" => Self::Shell,
            "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "m" | "mm" => Self::CCpp,
            "sql" => Self::Sql,
            "json" | "toml" | "yaml" | "yml" | "ini" | "cfg" | "xml" | "plist" => Self::Config,
            "md" | "markdown" | "rst" | "txt" => Self::Markdown,
            _ => Self::Other,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub line: u32,
    pub text: String,
    pub in_test_context: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HunkLine {
    pub line: u32,
    pub text: String,
    pub is_changed: bool,
    pub in_test_context: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    pub path: String,
    pub old_path: Option<String>,
    pub lang: Lang,
    pub is_binary: bool,
    pub is_lock_or_generated: bool,
    pub is_manifest: bool,
    pub is_test_file: bool,
    pub is_doc_file: bool,
    pub is_new_file: bool,
    pub is_deleted_file: bool,
    pub max_new_line: u32,
    pub added_lines: Vec<DiffLine>,
    pub removed_lines: Vec<DiffLine>,
    pub hunk_new_lines: Vec<HunkLine>,
    pub hunk_old_lines: Vec<HunkLine>,
}

impl FileDiff {
    pub fn new(path: String) -> Self {
        let lang = Lang::from_path(&path);
        let is_lock_or_generated = is_lock_or_generated_path(&path);
        let is_manifest = is_manifest_path(&path);
        let is_test_file = is_test_path(&path);
        let is_doc_file = is_doc_path(&path);
        Self {
            path,
            old_path: None,
            lang,
            is_binary: false,
            is_lock_or_generated,
            is_manifest,
            is_test_file,
            is_doc_file,
            is_new_file: false,
            is_deleted_file: false,
            max_new_line: 0,
            added_lines: Vec::new(),
            removed_lines: Vec::new(),
            hunk_new_lines: Vec::new(),
            hunk_old_lines: Vec::new(),
        }
    }

    pub fn is_effective_code(&self) -> bool {
        !self.is_binary && !self.is_lock_or_generated && !self.is_doc_file
    }

    pub fn is_effective_prod_code(&self) -> bool {
        self.is_effective_code() && !self.is_test_file
    }
}

#[derive(Debug, Clone, Default)]
pub struct DiffSummary {
    pub files: Vec<FileDiff>,
    pub untracked_files: Vec<String>,
    pub truncated: bool,
}

impl DiffSummary {
    pub fn total_files(&self) -> usize {
        self.files.len()
    }

    pub fn effective_files(&self) -> usize {
        self.files
            .iter()
            .filter(|f| !f.is_binary && !f.is_lock_or_generated)
            .count()
    }

    pub fn code_files(&self) -> usize {
        self.files.iter().filter(|f| f.is_effective_code()).count()
    }

    pub fn prod_code_files(&self) -> usize {
        self.files
            .iter()
            .filter(|f| f.is_effective_prod_code())
            .count()
    }

    pub fn touched_prod_code_files(&self) -> usize {
        self.files
            .iter()
            .filter(|f| {
                f.is_effective_prod_code()
                    && (f.added_lines.iter().any(|l| !l.in_test_context)
                        || f.removed_lines.iter().any(|l| !l.in_test_context))
            })
            .count()
    }

    pub fn test_files(&self) -> usize {
        self.files
            .iter()
            .filter(|f| f.is_effective_code() && f.is_test_file)
            .count()
    }

    pub fn doc_files(&self) -> usize {
        self.files
            .iter()
            .filter(|f| !f.is_binary && !f.is_lock_or_generated && f.is_doc_file)
            .count()
    }

    pub fn lock_or_generated_files(&self) -> usize {
        self.files.iter().filter(|f| f.is_lock_or_generated).count()
    }

    pub fn binary_files(&self) -> usize {
        self.files.iter().filter(|f| f.is_binary).count()
    }

    pub fn effective_code_added(&self) -> usize {
        self.files
            .iter()
            .filter(|f| f.is_effective_code())
            .map(|f| f.added_lines.len())
            .sum()
    }

    pub fn effective_code_removed(&self) -> usize {
        self.files
            .iter()
            .filter(|f| f.is_effective_code())
            .map(|f| f.removed_lines.len())
            .sum()
    }

    pub fn effective_prod_added(&self) -> usize {
        self.files
            .iter()
            .filter(|f| f.is_effective_prod_code())
            .map(|f| f.added_lines.iter().filter(|l| !l.in_test_context).count())
            .sum()
    }

    pub fn effective_prod_removed(&self) -> usize {
        self.files
            .iter()
            .filter(|f| f.is_effective_prod_code())
            .map(|f| {
                f.removed_lines
                    .iter()
                    .filter(|l| !l.in_test_context)
                    .count()
            })
            .sum()
    }

    pub fn effective_total_added(&self) -> usize {
        self.files
            .iter()
            .filter(|f| !f.is_binary && !f.is_lock_or_generated)
            .map(|f| f.added_lines.len())
            .sum()
    }

    pub fn effective_total_removed(&self) -> usize {
        self.files
            .iter()
            .filter(|f| !f.is_binary && !f.is_lock_or_generated)
            .map(|f| f.removed_lines.len())
            .sum()
    }

    pub fn ignored_noise_lines(&self) -> usize {
        self.files
            .iter()
            .filter(|f| f.is_lock_or_generated)
            .map(|f| f.added_lines.len() + f.removed_lines.len())
            .sum()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffSource {
    WorkingTree,
    Staged,
    Range(String),
    File(String),
}

/// Parse unified diff text (e.g. `git diff` or `diff -ru` output) into structured per-file hunks.
pub fn parse_unified_diff(raw: &str, truncated: bool) -> DiffSummary {
    let mut summary = DiffSummary {
        files: Vec::new(),
        untracked_files: Vec::new(),
        truncated,
    };

    let mut current: Option<FileDiff> = None;
    let mut current_from_git_header = false;
    let mut current_seen_hunk = false;
    let mut old_line: u32 = 0;
    let mut new_line: u32 = 0;
    let mut old_rem: u32 = 0;
    let mut new_rem: u32 = 0;
    let mut in_hunk = false;
    let mut rust_tests_old = RustTestTracker::default();
    let mut rust_tests_new = RustTestTracker::default();
    let mut pending_old_path: Option<String> = None;

    for raw_line in raw.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);

        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(file) = current.take() {
                summary.files.push(file);
            }
            in_hunk = false;
            current_from_git_header = true;
            current_seen_hunk = false;
            old_rem = 0;
            new_rem = 0;
            rust_tests_old.reset();
            rust_tests_new.reset();
            pending_old_path = None;

            let (a_path, b_path) = parse_diff_git_paths(rest);
            let mut fd = FileDiff::new(b_path.clone());
            if a_path != b_path {
                fd.old_path = Some(a_path);
            }
            current = Some(fd);
            continue;
        }

        // Support standalone multi-file unified diffs (`diff -ru`, no `diff --git` header).
        if !in_hunk && (!current_from_git_header || current.is_none()) {
            if let Some(rest) = line.strip_prefix("diff ") {
                if let Some(file) = current.take() {
                    summary.files.push(file);
                }
                current_seen_hunk = false;
                rust_tests_old.reset();
                rust_tests_new.reset();
                pending_old_path = None;
                let _ = rest;
                continue;
            }
            if let Some(rest) = line.strip_prefix("--- ") {
                if current_seen_hunk && let Some(file) = current.take() {
                    summary.files.push(file);
                    current_seen_hunk = false;
                    rust_tests_old.reset();
                    rust_tests_new.reset();
                }
                if current.is_none() {
                    let p = normalize_header_path(rest);
                    pending_old_path = if p == "/dev/null" { None } else { Some(p) };
                    continue;
                }
            }
            if current.is_none()
                && let Some(rest) = line.strip_prefix("+++ ")
            {
                let p = normalize_header_path(rest);
                let is_deleted = p == "/dev/null";
                let had_old = pending_old_path.is_some();
                let old_p = pending_old_path.take();
                let path = if is_deleted { old_p.unwrap_or(p) } else { p };
                let mut fd = FileDiff::new(path);
                if is_deleted {
                    fd.is_deleted_file = true;
                } else if !had_old {
                    fd.is_new_file = true;
                }
                current = Some(fd);
                current_from_git_header = false;
                current_seen_hunk = false;
                in_hunk = false;
                rust_tests_old.reset();
                rust_tests_new.reset();
                continue;
            }
        }

        let Some(file) = current.as_mut() else {
            continue;
        };

        if !in_hunk {
            if line.starts_with("new file mode ") {
                file.is_new_file = true;
                continue;
            }
            if line.starts_with("deleted file mode ") {
                file.is_deleted_file = true;
                continue;
            }
            if let Some(from) = line
                .strip_prefix("rename from ")
                .or_else(|| line.strip_prefix("copy from "))
            {
                file.old_path = Some(unquote_git_path(from.trim()));
                continue;
            }
            if let Some(to) = line
                .strip_prefix("rename to ")
                .or_else(|| line.strip_prefix("copy to "))
            {
                let new_p = unquote_git_path(to.trim());
                update_file_path(file, new_p);
                continue;
            }
            if line.starts_with("Binary files ") || line == "GIT binary patch" {
                file.is_binary = true;
                continue;
            }
            if let Some(rest) = line.strip_prefix("--- ") {
                if normalize_header_path(rest) == "/dev/null" {
                    file.is_new_file = true;
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("+++ ") {
                let norm = normalize_header_path(rest);
                if norm == "/dev/null" {
                    file.is_deleted_file = true;
                } else if norm != file.path {
                    update_file_path(file, norm);
                }
                continue;
            }
        }

        if let Some((o_start, o_count, n_start, n_count, header_ctx)) = parse_hunk_header(line) {
            in_hunk = o_count > 0 || n_count > 0;
            current_seen_hunk = true;
            old_line = o_start;
            new_line = n_start;
            let hunk_end = n_start.saturating_add(n_count.saturating_sub(1));
            if hunk_end > file.max_new_line {
                file.max_new_line = hunk_end;
            }
            old_rem = o_count;
            new_rem = n_count;
            if file.lang == Lang::Rust {
                rust_tests_old.on_hunk_header(header_ctx);
                rust_tests_new.on_hunk_header(header_ctx);
            }
            continue;
        }

        if !in_hunk || file.is_binary {
            continue;
        }

        if line == "\\ No newline at end of file" {
            continue;
        }

        if let Some(content) = line.strip_prefix('+') {
            let line_in_test = if file.is_test_file {
                true
            } else if file.lang == Lang::Rust {
                rust_tests_new.on_line(content)
            } else {
                false
            };
            file.added_lines.push(DiffLine {
                line: new_line,
                text: content.to_string(),
                in_test_context: line_in_test,
            });
            file.hunk_new_lines.push(HunkLine {
                line: new_line,
                text: content.to_string(),
                is_changed: true,
                in_test_context: line_in_test,
            });
            new_line = new_line.saturating_add(1);
            new_rem = new_rem.saturating_sub(1);
        } else if let Some(content) = line.strip_prefix('-') {
            let line_in_test = if file.is_test_file {
                true
            } else if file.lang == Lang::Rust {
                rust_tests_old.on_line(content)
            } else {
                false
            };
            file.removed_lines.push(DiffLine {
                line: old_line,
                text: content.to_string(),
                in_test_context: line_in_test,
            });
            file.hunk_old_lines.push(HunkLine {
                line: old_line,
                text: content.to_string(),
                is_changed: true,
                in_test_context: line_in_test,
            });
            old_line = old_line.saturating_add(1);
            old_rem = old_rem.saturating_sub(1);
        } else if let Some(content) = line.strip_prefix(' ') {
            let (old_in_test, new_in_test) = if file.is_test_file {
                (true, true)
            } else if file.lang == Lang::Rust {
                (
                    rust_tests_old.on_line(content),
                    rust_tests_new.on_line(content),
                )
            } else {
                (false, false)
            };
            file.hunk_old_lines.push(HunkLine {
                line: old_line,
                text: content.to_string(),
                is_changed: false,
                in_test_context: old_in_test,
            });
            file.hunk_new_lines.push(HunkLine {
                line: new_line,
                text: content.to_string(),
                is_changed: false,
                in_test_context: new_in_test,
            });
            old_line = old_line.saturating_add(1);
            new_line = new_line.saturating_add(1);
            old_rem = old_rem.saturating_sub(1);
            new_rem = new_rem.saturating_sub(1);
        }

        if old_rem == 0 && new_rem == 0 {
            in_hunk = false;
        }
    }

    if let Some(file) = current.take() {
        summary.files.push(file);
    }

    summary
}

fn update_file_path(file: &mut FileDiff, new_path: String) {
    file.lang = Lang::from_path(&new_path);
    file.is_lock_or_generated = is_lock_or_generated_path(&new_path);
    file.is_manifest = is_manifest_path(&new_path);
    file.is_test_file = is_test_path(&new_path);
    file.is_doc_file = is_doc_path(&new_path);
    file.path = new_path;
}

/// Validate a git revision/range string against option injection.
pub fn validate_git_range(range: &str) -> Result<(), String> {
    if range.is_empty() {
        return Err("empty git range".to_string());
    }
    if range.starts_with('-') {
        return Err(format!(
            "refusing git range starting with '-': {range} (option injection guard)"
        ));
    }
    if range.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r') {
        return Err("git range contains forbidden control characters".to_string());
    }
    Ok(())
}

/// Collect unified diff text according to `source` and parse into `DiffSummary`.
pub fn load_diff(repo: &Path, source: &DiffSource) -> Result<DiffSummary, String> {
    load_diff_with_raw(repo, source).map(|(_, summary)| summary)
}

/// Collect both raw unified diff text and parsed `DiffSummary` in a single pass.
pub fn load_diff_with_raw(
    repo: &Path,
    source: &DiffSource,
) -> Result<(String, DiffSummary), String> {
    const SAFE_DIFF_FLAGS: &[&str] = &[
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-relative",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--no-color",
        "--unified=3",
    ];
    match source {
        DiffSource::File(path) => {
            let (text, truncated) = read_limited_file_or_stdin(path)?;
            let summary = parse_unified_diff(&text, truncated);
            Ok((text, summary))
        }
        DiffSource::Staged => {
            let mut args: Vec<&str> = SAFE_DIFF_FLAGS.to_vec();
            args.push("--cached");
            let (text, truncated) = run_git_diff(repo, &args)?;
            let summary = parse_unified_diff(&text, truncated);
            Ok((text, summary))
        }
        DiffSource::Range(range) => {
            validate_git_range(range)?;
            let mut args: Vec<&str> = SAFE_DIFF_FLAGS.to_vec();
            args.push(range.as_str());
            args.push("--");
            let (text, truncated) = run_git_diff(repo, &args)?;
            let summary = parse_unified_diff(&text, truncated);
            Ok((text, summary))
        }
        DiffSource::WorkingTree => {
            let has_head = Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(["rev-parse", "--verify", "HEAD"])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            let mut args: Vec<&str> = SAFE_DIFF_FLAGS.to_vec();
            if has_head {
                args.push("HEAD");
                args.push("--");
            } else {
                args.push("--cached");
            }
            let (text, truncated) = run_git_diff(repo, &args)?;
            let mut summary = parse_unified_diff(&text, truncated);
            summary.untracked_files = collect_untracked_files(repo);
            Ok((text, summary))
        }
    }
}

fn trim_truncated_to_newline(buf: &mut Vec<u8>) {
    if let Some(pos) = buf.iter().rposition(|&b| b == b'\n') {
        buf.truncate(pos + 1);
    }
}

fn read_limited_file_or_stdin(path: &str) -> Result<(String, bool), String> {
    let mut buf = Vec::new();
    let limit = (MAX_DIFF_BYTES as u64).saturating_add(1);
    if path == "-" {
        io::stdin()
            .take(limit)
            .read_to_end(&mut buf)
            .map_err(|e| format!("failed to read stdin: {e}"))?;
    } else {
        let canon = crate::diff_classify::validate_diff_input_path(Path::new(path))?;
        let f =
            File::open(&canon).map_err(|e| format!("failed to open diff file '{path}': {e}"))?;
        f.take(limit)
            .read_to_end(&mut buf)
            .map_err(|e| format!("failed to read diff file '{path}': {e}"))?;
    }
    let truncated = buf.len() > MAX_DIFF_BYTES;
    if truncated {
        buf.truncate(MAX_DIFF_BYTES);
        trim_truncated_to_newline(&mut buf);
    }
    Ok((String::from_utf8_lossy(&buf).into_owned(), truncated))
}

fn run_git_diff(repo: &Path, args: &[&str]) -> Result<(String, bool), String> {
    let mut child = Command::new("git")
        .arg("--no-pager")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to invoke git: {e}"))?;

    let stderr_handle = child.stderr.take().map(|err_pipe| {
        std::thread::spawn(move || {
            let mut err_buf = Vec::new();
            let _ = err_pipe.take(MAX_STDERR_BYTES).read_to_end(&mut err_buf);
            err_buf
        })
    });

    let mut raw = Vec::new();
    let limit = (MAX_DIFF_BYTES as u64).saturating_add(1);
    if let Some(out_pipe) = child.stdout.take() {
        out_pipe
            .take(limit)
            .read_to_end(&mut raw)
            .map_err(|e| format!("failed to read git stdout: {e}"))?;
    }

    let truncated = raw.len() > MAX_DIFF_BYTES;
    if truncated {
        raw.truncate(MAX_DIFF_BYTES);
        trim_truncated_to_newline(&mut raw);
        let _ = child.kill();
        let _ = child.wait();
        if let Some(h) = stderr_handle {
            let _ = h.join();
        }
        return Ok((String::from_utf8_lossy(&raw).into_owned(), true));
    }

    let status = child
        .wait()
        .map_err(|e| format!("failed waiting on git: {e}"))?;
    let stderr_bytes = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
        return Err(format!(
            "git {} failed (exit {:?}): {}",
            args.first().copied().unwrap_or("diff"),
            status.code(),
            stderr
        ));
    }

    Ok((String::from_utf8_lossy(&raw).into_owned(), false))
}

fn collect_untracked_files(repo: &Path) -> Vec<String> {
    let output = match Command::new("git")
        .arg("--no-pager")
        .arg("-C")
        .arg(repo)
        .args([
            "-c",
            "core.quotepath=false",
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
        ])
        .output()
    {
        Ok(o) if o.status.success() => o,
        _ => return Vec::new(),
    };
    output
        .stdout
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .filter(|p| !is_lock_or_generated_path(p))
        .take(50)
        .collect()
}
