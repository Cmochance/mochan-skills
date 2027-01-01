//! Path classification and unified diff header/hunk parsing helpers for `diff`.

use std::fs;
use std::path::{Path, PathBuf};

use crate::diff::Lang;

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
        || base.starts_with("passphrase.local.")
        || base.starts_with("mcp_config.local.")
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

pub(crate) fn validate_diff_input_path(path: &Path) -> Result<PathBuf, String> {
    let path_str = path.to_string_lossy();
    if is_sensitive_bundle_path(&path_str) {
        return Err(format!(
            "refusing sensitive path as --diff-file: '{}'",
            path.display()
        ));
    }
    let sym_meta = fs::symlink_metadata(path)
        .map_err(|e| format!("failed to stat diff file '{}': {e}", path.display()))?;
    if sym_meta.file_type().is_symlink() {
        return Err(format!(
            "refusing symlinked --diff-file: '{}'",
            path.display()
        ));
    }
    let canon = fs::canonicalize(path)
        .map_err(|e| format!("failed to resolve diff file '{}': {e}", path.display()))?;
    if is_sensitive_bundle_path(&canon.to_string_lossy()) {
        return Err(format!(
            "refusing sensitive canonical target for --diff-file: '{}'",
            canon.display()
        ));
    }
    let meta = fs::metadata(&canon)
        .map_err(|e| format!("failed to stat diff file '{}': {e}", canon.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "refusing non-regular file as --diff-file: '{}'",
            canon.display()
        ));
    }
    Ok(canon)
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
    let js_ts_stem = [".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"]
        .iter()
        .find_map(|ext| base.strip_suffix(ext));
    let is_js_ts_rb = js_ts_stem.is_some() || base.ends_with(".rb");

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
        || js_ts_stem.is_some_and(|stem| {
            stem.starts_with("test_")
                || stem.ends_with(".test")
                || stem.ends_with(".spec")
                || stem.ends_with("_test")
                || stem.ends_with("_tests")
        })
        || base == "tests.rs"
        || base.ends_with("_test.rs")
        || base.ends_with("_tests.rs")
        || base.ends_with("_test.go")
        || base.ends_with("_test.py")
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

pub(crate) fn parse_diff_git_paths(rest: &str) -> (String, String) {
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

pub(crate) fn parse_quoted_token(s: &str) -> Option<(String, &str)> {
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

pub(crate) fn normalize_header_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let no_ts = trimmed.split('\t').next().unwrap_or(trimmed).trim();
    if no_ts == "/dev/null" {
        return "/dev/null".to_string();
    }
    let unquoted = unquote_git_path(no_ts);
    strip_ab_prefix(&unquoted)
}

pub(crate) fn strip_ab_prefix(p: &str) -> String {
    if let Some(s) = p.strip_prefix("a/") {
        s.to_string()
    } else if let Some(s) = p.strip_prefix("b/") {
        s.to_string()
    } else {
        p.to_string()
    }
}

pub(crate) fn unquote_git_path(s: &str) -> String {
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

pub(crate) fn parse_hunk_header(line: &str) -> Option<(u32, u32, u32, u32, &str)> {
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

pub(crate) fn parse_range_pair(s: &str) -> Option<(u32, u32)> {
    if let Some((start_s, count_s)) = s.split_once(',') {
        Some((start_s.parse::<u32>().ok()?, count_s.parse::<u32>().ok()?))
    } else {
        Some((s.parse::<u32>().ok()?, 1))
    }
}
