//! Anti-noise unified diff parser and bounded, safe git diff collector.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::process::{Command, Stdio};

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
            .map(|f| f.added_lines.len())
            .sum()
    }

    pub fn effective_prod_removed(&self) -> usize {
        self.files
            .iter()
            .filter(|f| f.is_effective_prod_code())
            .map(|f| f.removed_lines.len())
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

pub fn is_lock_or_generated_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let segs: Vec<&str> = lower.split('/').filter(|s| !s.is_empty()).collect();
    let base = segs.last().copied().unwrap_or("");
    if matches!(
        base,
        "cargo.lock"
            | "package-lock.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "bun.lock"
            | "bun.lockb"
            | "poetry.lock"
            | "uv.lock"
            | "go.sum"
            | "gemfile.lock"
            | "composer.lock"
            | "flake.lock"
            | "package.resolved"
            | "pipfile.lock"
    ) {
        return true;
    }
    if base.ends_with(".min.js")
        || base.ends_with(".min.css")
        || base.ends_with(".pb.go")
        || base.ends_with(".pb.rs")
        || base.ends_with(".generated.ts")
        || base.ends_with(".generated.js")
        || base.ends_with(".generated.rs")
        || base.ends_with(".gen.go")
        || base.ends_with(".gen.rs")
        || base.ends_with(".snap")
    {
        return true;
    }

    // Only inspect parent directory segments (never match the filename itself).
    if segs.len() < 2 {
        return false;
    }
    let dir_segs = &segs[..segs.len() - 1];
    let mut seen_source_root = false;
    for (idx, &seg) in dir_segs.iter().enumerate() {
        if matches!(seg, "node_modules" | ".build" | "__pycache__") {
            return true;
        }
        if matches!(seg, "src" | "lib" | "pkg" | "internal" | "cmd" | "sources") {
            seen_source_root = true;
            continue;
        }
        if seg == "target" && !seen_source_root {
            let next = segs.get(idx + 1).copied().unwrap_or("");
            let prev = if idx > 0 { dir_segs[idx - 1] } else { "" };
            if idx == 0
                || prev == "rust"
                || matches!(next, "debug" | "release" | "doc" | "tmp" | "package")
            {
                return true;
            }
        }
        if seg == "dist" && !seen_source_root {
            return true;
        }
    }
    false
}

pub fn is_manifest_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    matches!(
        base,
        "cargo.toml"
            | "cargo.lock"
            | "package.json"
            | "package-lock.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "bun.lock"
            | "pyproject.toml"
            | "poetry.lock"
            | "uv.lock"
            | "go.mod"
            | "go.sum"
            | "package.swift"
            | "package.resolved"
            | "gemfile"
            | "gemfile.lock"
    ) || (base.starts_with("requirements") && base.ends_with(".txt"))
}

pub fn is_test_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let segs: Vec<&str> = lower.split('/').filter(|s| !s.is_empty()).collect();
    let base = segs.last().copied().unwrap_or("");
    let is_js_ts_rb = base.ends_with(".ts")
        || base.ends_with(".tsx")
        || base.ends_with(".js")
        || base.ends_with(".jsx")
        || base.ends_with(".rb");

    if segs.len() >= 2 {
        for &seg in &segs[..segs.len() - 1] {
            if matches!(seg, "tests" | "test" | "__tests__") {
                return true;
            }
            if is_js_ts_rb && matches!(seg, "spec" | "specs") {
                return true;
            }
        }
    }

    (base.starts_with("test_") && base.ends_with(".py"))
        || base.ends_with("_test.rs")
        || base.ends_with("_tests.rs")
        || base.ends_with("_test.go")
        || base.ends_with("_test.py")
        || base.ends_with(".test.ts")
        || base.ends_with(".test.tsx")
        || base.ends_with(".test.js")
        || base.ends_with(".test.jsx")
        || base.ends_with(".spec.ts")
        || base.ends_with(".spec.tsx")
        || base.ends_with(".spec.js")
        || base.ends_with(".spec.rb")
        || base.ends_with("tests.swift")
        || base.ends_with("test.swift")
}

pub fn is_doc_path(path: &str) -> bool {
    if is_manifest_path(path) {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    if base == "cmakelists.txt" {
        return false;
    }
    if matches!(base, "license" | "notice" | "copying")
        || base.starts_with("changelog")
        || base.starts_with("readme")
    {
        return true;
    }
    matches!(Lang::from_path(path), Lang::Markdown)
}

#[derive(Debug, Default)]
struct RustTestTracker {
    pending_cfg_test: bool,
    in_block: bool,
    brace_depth: i32,
}

impl RustTestTracker {
    fn reset(&mut self) {
        self.pending_cfg_test = false;
        self.in_block = false;
        self.brace_depth = 0;
    }

    fn on_hunk_header(&mut self, header_ctx: &str) {
        let raw = header_ctx.strip_prefix(' ').unwrap_or(header_ctx);
        let ctx = raw.trim();
        if ctx.contains("mod tests") || ctx.contains("#[cfg(test)]") {
            self.pending_cfg_test = false;
            self.in_block = true;
            self.brace_depth = self.brace_depth.max(1);
        } else if !raw.starts_with([' ', '\t']) && is_rust_top_level_prod_header(raw) {
            self.reset();
        }
    }

    /// Update state for a new-file line (added or context) and report whether this line is in test context.
    fn on_new_line(&mut self, line: &str) -> bool {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") {
            return self.in_block;
        }

        if self.in_block {
            let delta = count_rust_braces(trimmed);
            self.brace_depth += delta;
            if self.brace_depth <= 0 {
                self.in_block = false;
                self.brace_depth = 0;
            }
            return true;
        }

        if let Some(after_attr) = strip_cfg_test_attr(trimmed) {
            let rest = after_attr.trim();
            if rest.is_empty() {
                self.pending_cfg_test = true;
                return true;
            }
            return self.enter_item_after_cfg_test(rest);
        }

        if self.pending_cfg_test {
            // Allow stacked attributes (e.g. `#[allow(...)]`) between `#[cfg(test)]` and item.
            if trimmed.starts_with("#[") {
                return true;
            }
            self.pending_cfg_test = false;
            return self.enter_item_after_cfg_test(trimmed);
        }

        // Bare inline `mod tests {` (must have `{`, never `mod tests;`).
        if (trimmed.starts_with("mod tests") || trimmed.starts_with("pub mod tests"))
            && trimmed.contains('{')
        {
            let delta = count_rust_braces(trimmed);
            if delta > 0 {
                self.in_block = true;
                self.brace_depth = delta;
            }
            return true;
        }

        false
    }

    fn enter_item_after_cfg_test(&mut self, item: &str) -> bool {
        let code = crate::scanner::strip_comments(item, Lang::Rust);
        let masked = crate::scanner::mask_string_literals(&code, Lang::Rust);
        let c = masked.trim();
        let delta = count_rust_braces(item);
        if c.contains('{') {
            if delta > 0 {
                self.in_block = true;
                self.brace_depth = delta;
            }
            return true;
        }
        if c.ends_with(';') {
            // Single-line `#[cfg(test)] use ...;` or `#[cfg(test)] mod tests;` — do not latch.
            return true;
        }
        // Multi-line signature before `{` (e.g. `fn helper(\n    x: u32\n) {`): stay pending until `{` or `;`.
        self.pending_cfg_test = true;
        true
    }
}

fn strip_cfg_test_attr(trimmed: &str) -> Option<&str> {
    trimmed.strip_prefix("#[cfg(test)]")
}

fn is_rust_top_level_prod_header(ctx: &str) -> bool {
    if ctx.is_empty() {
        return false;
    }
    if ctx.contains("mod tests") || ctx.contains("#[cfg(test)]") {
        return false;
    }
    ctx.starts_with("pub fn ")
        || ctx.starts_with("pub async fn ")
        || ctx.starts_with("pub(crate) fn ")
        || ctx.starts_with("fn ")
        || ctx.starts_with("async fn ")
        || ctx.starts_with("impl ")
        || ctx.starts_with("impl<")
        || ctx.starts_with("pub struct ")
        || ctx.starts_with("struct ")
        || ctx.starts_with("pub enum ")
        || ctx.starts_with("enum ")
        || ctx.starts_with("pub trait ")
        || ctx.starts_with("trait ")
        || ctx.starts_with("pub mod ")
        || ctx.starts_with("mod ")
}

fn count_rust_braces(line: &str) -> i32 {
    let code = crate::scanner::strip_comments(line, Lang::Rust);
    let masked = crate::scanner::mask_string_literals(&code, Lang::Rust);
    let mut depth = 0i32;
    for b in masked.bytes() {
        if b == b'{' {
            depth += 1;
        } else if b == b'}' {
            depth -= 1;
        }
    }
    depth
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
    let mut rust_tests = RustTestTracker::default();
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
            rust_tests.reset();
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
                rust_tests.reset();
                pending_old_path = None;
                let _ = rest;
                continue;
            }
            if let Some(rest) = line.strip_prefix("--- ") {
                if current_seen_hunk && let Some(file) = current.take() {
                    summary.files.push(file);
                    current_seen_hunk = false;
                    rust_tests.reset();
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
                rust_tests.reset();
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
                rust_tests.on_hunk_header(header_ctx);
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
                rust_tests.on_new_line(content)
            } else {
                false
            };
            file.added_lines.push(DiffLine {
                line: new_line,
                text: content.to_string(),
                in_test_context: line_in_test,
            });
            new_line = new_line.saturating_add(1);
            new_rem = new_rem.saturating_sub(1);
        } else if let Some(content) = line.strip_prefix('-') {
            let line_in_test = file.is_test_file || rust_tests.in_block;
            file.removed_lines.push(DiffLine {
                line: old_line,
                text: content.to_string(),
                in_test_context: line_in_test,
            });
            old_line = old_line.saturating_add(1);
            old_rem = old_rem.saturating_sub(1);
        } else if let Some(content) = line.strip_prefix(' ') {
            if !file.is_test_file && file.lang == Lang::Rust {
                let _ = rust_tests.on_new_line(content);
            }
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

fn parse_diff_git_paths(rest: &str) -> (String, String) {
    let rest = rest.trim();

    // Fast exact-midpoint check for identical unquoted `a/<X> b/<X>` paths (even containing " b/").
    if rest.starts_with("a/") && rest.len() >= 5 && rest.len() % 2 == 1 {
        let mid = rest.len() / 2;
        if rest.as_bytes()[mid] == b' ' {
            let left = &rest[..mid];
            let right = &rest[mid + 1..];
            if let (Some(a_inner), Some(b_inner)) =
                (left.strip_prefix("a/"), right.strip_prefix("b/"))
                && a_inner == b_inner
            {
                return (a_inner.to_string(), b_inner.to_string());
            }
        }
    }

    // Quoted first token: `"a/..." ...`
    if let Some((first, tail)) = parse_quoted_token(rest) {
        let second_raw = tail.trim_start();
        let second = parse_quoted_token(second_raw)
            .map(|(s, _)| s)
            .unwrap_or_else(|| unquote_git_path(second_raw.trim()));
        return (strip_ab_prefix(&first), strip_ab_prefix(&second));
    }

    // Mixed unquoted first token + quoted second token: `a/old.rs "b/..."`
    if let Some(idx) = rest.find(" \"b/") {
        let a = &rest[..idx];
        let b_raw = &rest[idx + 1..];
        let b = parse_quoted_token(b_raw)
            .map(|(s, _)| s)
            .unwrap_or_else(|| unquote_git_path(b_raw.trim()));
        return (strip_ab_prefix(a), strip_ab_prefix(&b));
    }

    // Standard unquoted split on last " b/".
    if let Some(idx) = rest.rfind(" b/") {
        let a = &rest[..idx];
        let b = &rest[idx + 1..];
        return (strip_ab_prefix(a), strip_ab_prefix(b));
    }

    let mut parts = rest.splitn(2, ' ');
    let a = parts.next().unwrap_or("");
    let b = parts.next().unwrap_or(a);
    (
        strip_ab_prefix(&unquote_git_path(a)),
        strip_ab_prefix(&unquote_git_path(b)),
    )
}

fn parse_quoted_token(s: &str) -> Option<(String, &str)> {
    if !s.starts_with('"') {
        return None;
    }
    let bytes = s.as_bytes();
    let mut i = 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = i.saturating_add(2);
            continue;
        }
        if bytes[i] == b'"' {
            let quoted = &s[..=i];
            let tail = &s[i + 1..];
            return Some((unquote_git_path(quoted), tail));
        }
        i += 1;
    }
    None
}

fn normalize_header_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let no_ts = trimmed.split('\t').next().unwrap_or(trimmed).trim();
    if no_ts == "/dev/null" {
        return "/dev/null".to_string();
    }
    let unquoted = unquote_git_path(no_ts);
    strip_ab_prefix(&unquoted)
}

fn strip_ab_prefix(p: &str) -> String {
    if let Some(s) = p.strip_prefix("a/") {
        s.to_string()
    } else if let Some(s) = p.strip_prefix("b/") {
        s.to_string()
    } else {
        p.to_string()
    }
}

fn unquote_git_path(s: &str) -> String {
    let Some(inner) = s.strip_prefix('"').and_then(|x| x.strip_suffix('"')) else {
        return s.to_string();
    };
    let mut out = Vec::with_capacity(inner.len());
    let bytes = inner.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                }
                b't' => {
                    out.push(b'\t');
                    i += 2;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 2;
                }
                b'"' => {
                    out.push(b'"');
                    i += 2;
                }
                b'\\' => {
                    out.push(b'\\');
                    i += 2;
                }
                b'0'..=b'7' if i + 3 < bytes.len() => {
                    let d1 = bytes[i + 1];
                    let d2 = bytes[i + 2];
                    let d3 = bytes[i + 3];
                    if (b'0'..=b'7').contains(&d2) && (b'0'..=b'7').contains(&d3) {
                        let val = ((d1 - b'0') << 6) | ((d2 - b'0') << 3) | (d3 - b'0');
                        out.push(val);
                        i += 4;
                    } else {
                        out.push(bytes[i + 1]);
                        i += 2;
                    }
                }
                other => {
                    out.push(other);
                    i += 2;
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_hunk_header(line: &str) -> Option<(u32, u32, u32, u32, &str)> {
    let rest = line.strip_prefix("@@ ")?;
    let end_idx = rest.find(" @@")?;
    let ranges = &rest[..end_idx];
    let ctx = &rest[end_idx + 3..];
    let mut parts = ranges.split_whitespace();
    let old_part = parts.next()?.strip_prefix('-')?;
    let new_part = parts.next()?.strip_prefix('+')?;
    let (old_start, old_count) = parse_range_pair(old_part)?;
    let (new_start, new_count) = parse_range_pair(new_part)?;
    Some((old_start, old_count, new_start, new_count, ctx))
}

fn parse_range_pair(s: &str) -> Option<(u32, u32)> {
    if let Some((start_s, count_s)) = s.split_once(',') {
        Some((start_s.parse::<u32>().ok()?, count_s.parse::<u32>().ok()?))
    } else {
        Some((s.parse::<u32>().ok()?, 1))
    }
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
        let f = File::open(path).map_err(|e| format!("failed to open diff file '{path}': {e}"))?;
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
