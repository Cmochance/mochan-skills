//! Linter/formatter config protection guard.
//!
//! Reference: affaan-m/ECC@4adeee6 (scripts/hooks/config-protection.js, MIT)

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Map, Value};

use crate::shell::{self, CdTarget, Connector, MAX_SUBST_DEPTH, resolve_rel};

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
    // Oxlint / Oxfmt
    ".oxlintrc",
    ".oxlintrc.json",
    ".oxlintrc.jsonc",
    "oxlintrc.json",
    "oxlintrc.jsonc",
    ".oxlintignore",
    ".oxfmtrc",
    ".oxfmtrc.json",
    ".oxfmtrc.jsonc",
    "oxfmtrc.json",
    "oxfmtrc.jsonc",
    ".oxfmtignore",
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
            r"(?i)^(eslint|prettier|stylelint|commitlint|oxlint|oxfmt)\.config(\.[A-Za-z0-9_-]+)*\.(js|mjs|cjs|ts|mts|cts)$",
        )
        .unwrap_or_else(|_| unreachable!("static regex must compile"))
    })
}

fn rc_variant_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^\.(eslintrc|prettierrc|stylelintrc|markdownlintrc|oxlintrc|oxfmtrc)(\.[A-Za-z0-9_-]+)*\.(js|cjs|mjs|ts|mts|cts|json|jsonc|json5|yml|yaml|toml)$",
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
    for batch_key in ["edits", "Edits", "ReplacementChunks"] {
        if let Some(edits) = args.get(batch_key).and_then(Value::as_array) {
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

const MAX_DIR_WALK_DEPTH: usize = 8;
const MAX_DIR_WALK_ENTRIES: usize = 512;
const MAX_CANDIDATE_DIRS: usize = 8;

/// Bounded walk of a source directory copied/moved into `dst_root`, emitting destination paths
/// for any protected linter/formatter config names present in `src_root`.
fn collect_dir_protected_overlay(
    src_root: &Path,
    dst_root: &Path,
    depth: usize,
    visited: &mut usize,
    out: &mut Vec<PathBuf>,
) {
    if depth > MAX_DIR_WALK_DEPTH || *visited >= MAX_DIR_WALK_ENTRIES {
        return;
    }
    let Ok(entries) = fs::read_dir(src_root) else {
        return;
    };
    for entry in entries.flatten() {
        if *visited >= MAX_DIR_WALK_ENTRIES {
            break;
        }
        *visited += 1;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(name_str.as_ref(), ".git" | "node_modules" | "target") {
            continue;
        }
        let child_src = entry.path();
        let child_dst = dst_root.join(&name);
        if is_protected_config_name(&name_str) {
            out.push(child_dst.clone());
        }
        if let Ok(meta) = fs::symlink_metadata(&child_src)
            && meta.file_type().is_dir()
        {
            collect_dir_protected_overlay(&child_src, &child_dst, depth + 1, visited, out);
        }
    }
}

fn push_dir_overlay_targets(
    src_raw: &str,
    src_path: &Path,
    dest_dir: &Path,
    recursive_or_mv: bool,
    targets: &mut Vec<PathBuf>,
) {
    if let Some(fname) = src_path.file_name() {
        targets.push(dest_dir.join(fname));
    }
    if recursive_or_mv
        && let Ok(meta) = fs::symlink_metadata(src_path)
        && meta.file_type().is_dir()
    {
        // `cp -r evil/. .` and BSD `cp -R evil/ .` copy contents directly into `dest_dir`.
        let copies_contents = src_raw == "." || src_raw.ends_with('/') || src_raw.ends_with("/.");
        let dst_root = if copies_contents {
            dest_dir.to_path_buf()
        } else if let Some(fname) = src_path.file_name() {
            dest_dir.join(fname)
        } else {
            dest_dir.to_path_buf()
        };
        let mut visited = 0usize;
        collect_dir_protected_overlay(src_path, &dst_root, 0, &mut visited, targets);
    }
}

/// Resolve paths mutated by `cp` (`include_sources = false`, sources are read-only)
/// or `mv` (`include_sources = true`, moving a protected config removes it from its active path).
fn resolve_cp_mv_targets(args: &[String], cur_dir: &Path, include_sources: bool) -> Vec<PathBuf> {
    let mut target_dir: Option<&str> = None;
    let mut no_target_dir = false;
    let mut recursive = false;
    let mut positionals: Vec<&str> = Vec::new();
    let mut after_dd = false;
    let mut i = 0usize;

    while i < args.len() {
        let tok = args[i].as_str();
        if !after_dd {
            if tok == "--" {
                after_dd = true;
                i += 1;
                continue;
            }
            if tok == "-T" || tok == "--no-target-directory" {
                no_target_dir = true;
                i += 1;
                continue;
            }
            if matches!(tok, "--recursive" | "--archive") {
                recursive = true;
                i += 1;
                continue;
            }
            if tok == "-t" || tok == "--target-directory" {
                if let Some(dir) = args.get(i + 1) {
                    target_dir = Some(dir.as_str());
                }
                i += 2;
                continue;
            }
            if let Some(dir) = tok.strip_prefix("--target-directory=") {
                target_dir = Some(dir);
                i += 1;
                continue;
            }
            if matches!(tok, "-S" | "--suffix" | "--no-preserve" | "--sparse") {
                i += 2;
                continue;
            }
            if tok.starts_with("--") {
                i += 1;
                continue;
            }
            if tok.starts_with('-') && tok.len() > 1 {
                let mut consumed_next = false;
                for (idx, ch) in tok[1..].char_indices() {
                    let next_pos = 1 + idx + ch.len_utf8();
                    match ch {
                        'T' => no_target_dir = true,
                        'r' | 'R' | 'a' => recursive = true,
                        't' => {
                            if next_pos < tok.len() {
                                target_dir = Some(&tok[next_pos..]);
                            } else if let Some(dir) = args.get(i + 1) {
                                target_dir = Some(dir.as_str());
                                consumed_next = true;
                            }
                            break;
                        }
                        'S' => {
                            if next_pos == tok.len() {
                                consumed_next = true;
                            }
                            break;
                        }
                        _ => {}
                    }
                }
                i += if consumed_next { 2 } else { 1 };
                continue;
            }
        }
        positionals.push(tok);
        i += 1;
    }

    let mut targets = Vec::new();
    let rec_or_mv = recursive || include_sources;
    if let Some(td) = target_dir {
        let td_path = resolve_rel(cur_dir, td);
        for src in &positionals {
            if src.is_empty() {
                continue;
            }
            let src_path = resolve_rel(cur_dir, src);
            if include_sources {
                targets.push(src_path.clone());
            }
            push_dir_overlay_targets(src, &src_path, &td_path, rec_or_mv, &mut targets);
        }
        return targets;
    }

    if positionals.len() < 2 {
        if include_sources {
            for src in &positionals {
                if !src.is_empty() {
                    targets.push(resolve_rel(cur_dir, src));
                }
            }
        }
        return targets;
    }

    let dest = positionals[positionals.len() - 1];
    let srcs = &positionals[..positionals.len() - 1];
    let dest_path = resolve_rel(cur_dir, dest);

    if include_sources {
        for src in srcs {
            if !src.is_empty() {
                targets.push(resolve_rel(cur_dir, src));
            }
        }
    }

    // Always check `dest_path` itself when it is not an existing directory or trailing-slash dir,
    // preventing unknown value-taking flags from shifting `srcs.len() > 1` and masking a file target.
    let dest_is_dir = dest.ends_with('/') || dest_path.is_dir();
    if !dest.is_empty() && !dest_is_dir {
        targets.push(dest_path.clone());
    }
    let treat_dest_as_dir = !no_target_dir && (srcs.len() > 1 || dest_is_dir);
    if treat_dest_as_dir {
        for src in srcs {
            if src.is_empty() {
                continue;
            }
            let src_path = resolve_rel(cur_dir, src);
            push_dir_overlay_targets(src, &src_path, &dest_path, rec_or_mv, &mut targets);
        }
    }

    targets
}

fn extract_sed_targets(args: &[String], cur_dir: &Path) -> Vec<PathBuf> {
    let mut in_place = false;
    let mut positionals: Vec<&str> = Vec::new();
    let mut after_dd = false;
    let mut i = 0usize;

    while i < args.len() {
        let tok = args[i].as_str();
        if !after_dd {
            if tok == "--" {
                after_dd = true;
                i += 1;
                continue;
            }
            if tok == "--in-place" || tok.starts_with("--in-place=") {
                in_place = true;
                i += 1;
                continue;
            }
            if tok == "-e" || tok == "-f" || tok == "--expression" || tok == "--file" {
                i += 2;
                continue;
            }
            if tok.starts_with("--") {
                i += 1;
                continue;
            }
            if tok.starts_with('-') && tok.len() > 1 {
                let mut consumed_next = false;
                for (idx, ch) in tok[1..].char_indices() {
                    // Match both GNU/BSD `-i` and macOS BSD uppercase `-I`.
                    if matches!(ch, 'i' | 'I') {
                        in_place = true;
                        break;
                    }
                    if matches!(ch, 'e' | 'f') {
                        if idx + ch.len_utf8() == tok.len() - 1 {
                            consumed_next = true;
                        }
                        break;
                    }
                }
                i += if consumed_next { 2 } else { 1 };
                continue;
            }
        }
        positionals.push(tok);
        i += 1;
    }

    if !in_place {
        return Vec::new();
    }
    positionals
        .into_iter()
        .filter(|s| !s.is_empty())
        .map(|s| resolve_rel(cur_dir, s))
        .collect()
}

fn extract_perl_targets(args: &[String], cur_dir: &Path) -> Vec<PathBuf> {
    let mut in_place = false;
    let mut positionals: Vec<&str> = Vec::new();
    let mut after_dd = false;
    let mut i = 0usize;

    while i < args.len() {
        let tok = args[i].as_str();
        if !after_dd {
            if tok == "--" {
                after_dd = true;
                i += 1;
                continue;
            }
            if tok.starts_with("--") {
                i += 1;
                continue;
            }
            if tok.starts_with('-') && tok.len() > 1 {
                let mut consumed_next = false;
                for (idx, ch) in tok[1..].char_indices() {
                    if ch == 'i' {
                        in_place = true;
                        break;
                    }
                    // Value-taking / inline-code switches terminate short-option clustering so
                    // characters like `i` inside `-e'print 1'` are never mistaken for `-i`.
                    // Note: `-f` is a boolean switch in Perl (`-fi`/`-fpi`), NOT value-taking.
                    if matches!(ch, 'e' | 'E' | 'I' | 'm' | 'M' | 'C' | 'F' | 'x' | 'd') {
                        if matches!(ch, 'e' | 'E' | 'I' | 'F')
                            && idx + ch.len_utf8() == tok.len() - 1
                        {
                            consumed_next = true;
                        }
                        break;
                    }
                }
                i += if consumed_next { 2 } else { 1 };
                continue;
            }
        }
        positionals.push(tok);
        i += 1;
    }

    if !in_place {
        return Vec::new();
    }
    positionals
        .into_iter()
        .filter(|s| !s.is_empty())
        .map(|s| resolve_rel(cur_dir, s))
        .collect()
}

fn extract_truncate_targets(args: &[String], cur_dir: &Path) -> Vec<PathBuf> {
    let mut targets = Vec::new();
    let mut after_dd = false;
    let mut i = 0usize;

    while i < args.len() {
        let tok = args[i].as_str();
        if !after_dd {
            if tok == "--" {
                after_dd = true;
                i += 1;
                continue;
            }
            if matches!(tok, "-s" | "--size" | "-r" | "--reference") {
                i += 2;
                continue;
            }
            if tok.starts_with("--") {
                i += 1;
                continue;
            }
            if tok.starts_with('-') && tok.len() > 1 {
                let mut consumed_next = false;
                for (idx, ch) in tok[1..].char_indices() {
                    if matches!(ch, 's' | 'r') {
                        if 1 + idx + ch.len_utf8() == tok.len() {
                            consumed_next = true;
                        }
                        break;
                    }
                }
                i += if consumed_next { 2 } else { 1 };
                continue;
            }
        }
        if !tok.is_empty() {
            targets.push(resolve_rel(cur_dir, tok));
        }
        i += 1;
    }
    targets
}

fn extract_positional_targets(args: &[String], cur_dir: &Path) -> Vec<PathBuf> {
    let mut targets = Vec::new();
    let mut after_dd = false;
    for tok in args {
        if !after_dd {
            if tok == "--" {
                after_dd = true;
                continue;
            }
            if tok.starts_with('-') && tok.len() > 1 {
                continue;
            }
        }
        if !tok.is_empty() {
            targets.push(resolve_rel(cur_dir, tok));
        }
    }
    targets
}

fn extract_mutator_targets(cmd0: &str, args: &[String], cur_dir: &Path) -> Vec<PathBuf> {
    match cmd0 {
        "cp" => resolve_cp_mv_targets(args, cur_dir, false),
        "mv" => resolve_cp_mv_targets(args, cur_dir, true),
        "sed" => extract_sed_targets(args, cur_dir),
        "perl" => extract_perl_targets(args, cur_dir),
        "truncate" => extract_truncate_targets(args, cur_dir),
        "tee" | "rm" | "unlink" => extract_positional_targets(args, cur_dir),
        _ => Vec::new(),
    }
}

fn push_unique_dir(dirs: &mut Vec<PathBuf>, dir: PathBuf) {
    if dirs.len() < MAX_CANDIDATE_DIRS && !dirs.contains(&dir) {
        dirs.push(dir);
    }
}

fn check_shell_config_mutation_inner(
    cmd: &str,
    initial_dirs: &[PathBuf],
    depth: usize,
) -> (bool, String) {
    if depth > MAX_SUBST_DEPTH {
        return (true, String::new());
    }

    let mut cur_dirs: Vec<PathBuf> = initial_dirs.to_vec();
    let mut dir_stack: Vec<(Vec<PathBuf>, Option<Vec<PathBuf>>)> = Vec::new();
    let mut pre_cd_dirs: Option<Vec<PathBuf>> = None;

    for seg in shell::split_segments(cmd) {
        match seg.connector {
            Connector::Or => {
                if let Some(prev) = pre_cd_dirs.clone() {
                    for d in prev {
                        push_unique_dir(&mut cur_dirs, d);
                    }
                }
            }
            Connector::Seq => {
                // If an earlier `cd` targeted a nonexistent directory, `;` still executes the
                // following command in the original working directory.
                if let Some(prev) = pre_cd_dirs.take()
                    && cur_dirs.iter().any(|d| !d.is_dir())
                {
                    for d in prev {
                        push_unique_dir(&mut cur_dirs, d);
                    }
                }
            }
            // Keep `pre_cd_dirs` alive across `&&` so `cd /bad && true || rm ...` still restores cwd.
            Connector::Start | Connector::And | Connector::Pipe => {}
        }

        for _ in 0..seg.opens {
            dir_stack.push((cur_dirs.clone(), pre_cd_dirs.clone()));
        }

        // Recursively inspect `$(...)`, backticks, and process substitutions in isolated scope.
        for sub in &seg.substitutions {
            let (ok, reason) = check_shell_config_mutation_inner(sub, &cur_dirs, depth + 1);
            if !ok {
                return (false, reason);
            }
        }

        let (clean_seg, redir_targets) = shell::extract_redirections_and_clean(&seg.text);

        // 1. Check write/read-write redirection targets before executing any `cd`.
        for raw in redir_targets {
            if raw.is_empty() || raw == "/dev/null" || raw.starts_with('$') {
                continue;
            }
            for base in &cur_dirs {
                let p = resolve_rel(base, &raw);
                let (ok, reason) = check_protected_config_write(&p);
                if !ok {
                    return (false, reason);
                }
            }
        }

        let words = shell::tokenize_words(&clean_seg);
        let unwrapped = shell::unwrap_command_prefix(&words);
        if let Some((cmd0_raw, args)) = unwrapped.words.split_first() {
            let cmd0 = shell::basename(cmd0_raw);
            if cmd0 == "cd" {
                if !seg.in_pipe {
                    let before = cur_dirs.clone();
                    pre_cd_dirs = Some(before.clone());
                    let is_conditional = matches!(seg.connector, Connector::And | Connector::Or);
                    let mut next_dirs = if is_conditional {
                        before.clone()
                    } else {
                        Vec::new()
                    };
                    match shell::parse_cd_target(args) {
                        CdTarget::Static(dir) => {
                            for base in &before {
                                push_unique_dir(&mut next_dirs, resolve_rel(base, dir));
                            }
                        }
                        CdTarget::Home => {
                            if let Some(home) = std::env::var_os("HOME") {
                                push_unique_dir(&mut next_dirs, PathBuf::from(home));
                            } else {
                                next_dirs = before;
                            }
                        }
                        CdTarget::Previous | CdTarget::Dynamic => {
                            next_dirs = before;
                        }
                    }
                    if !next_dirs.is_empty() {
                        cur_dirs = next_dirs;
                    }
                }
            } else {
                for base in &cur_dirs {
                    let mut seg_dir = base.clone();
                    for chdir in &unwrapped.chdirs {
                        seg_dir = resolve_rel(&seg_dir, chdir);
                    }
                    for p in extract_mutator_targets(cmd0, args, &seg_dir) {
                        let (ok, reason) = check_protected_config_write(&p);
                        if !ok {
                            return (false, reason);
                        }
                    }
                }
            }
        }

        for _ in 0..seg.closes {
            if let Some((saved_dirs, saved_pre)) = dir_stack.pop() {
                cur_dirs = saved_dirs;
                pre_cd_dirs = saved_pre;
            }
        }
    }

    (true, String::new())
}

/// Detect shell redirections (`>`, `>>`, `>|`, `<>`, `&>`, `&>>`, `2>`, zsh `>>&`/`>&|`), `tee`,
/// `sed -i/-I`, `perl -pi`, `cp`/`mv`/`rm`/`unlink`/`truncate` mutating an existing protected
/// config file, with quote-aware lexical scanning, subshell scoping, substitution recursion,
/// wrapper unwrapping, and conditional `cd` tracking.
pub fn check_shell_config_mutation(cmd: &str, cwd: &Path) -> (bool, String) {
    check_shell_config_mutation_inner(cmd, &[cwd.to_path_buf()], 0)
}
