//! APFS `F_GETPATH` path canonicalization, safe `..` normalization, glob matching,
//! worktree path template rendering, and pure-Rust SHA-256 hashing.

use std::env;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use crate::config::default_config;

const ALLOWED_TEMPLATE_KEYS: &[&str] = &["repo", "branch_slug", "repo_parent"];

/// Resolve user home directory without panicking.
pub fn home_dir() -> PathBuf {
    if let Ok(h) = env::var("HOME")
        && !h.is_empty()
    {
        return PathBuf::from(h);
    }
    PathBuf::from("/")
}

fn lookup_user_home(username: &str) -> Option<PathBuf> {
    if username.is_empty()
        || username.starts_with('-')
        || !username
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return None;
    }
    let c_user = CString::new(username).ok()?;
    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::zeroed();
    let mut buf_size: usize = 4096;
    for _ in 0..4 {
        let mut buf = vec![0u8; buf_size];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: `c_user` is NUL-terminated; `pwd` and `buf` are valid writable buffers
        // for `getpwnam_r`, and `result` receives a pointer to `pwd` or null.
        let rc = unsafe {
            libc::getpwnam_r(
                c_user.as_ptr(),
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                &mut result,
            )
        };
        if rc == 0 {
            if result.is_null() {
                return None;
            }
            // SAFETY: `rc == 0` and `result` is non-null, so `pw_dir` is a valid C string
            // backed by `buf` (still alive in this scope).
            let pw_dir = unsafe { (*result).pw_dir };
            if pw_dir.is_null() {
                return None;
            }
            let bytes = unsafe { CStr::from_ptr(pw_dir).to_bytes() };
            if bytes.is_empty() {
                return None;
            }
            return Some(PathBuf::from(OsStr::from_bytes(bytes)));
        }
        if rc == libc::ERANGE {
            buf_size = buf_size.saturating_mul(2);
            continue;
        }
        return None;
    }
    None
}

/// Expand leading `~`, `~/...`, and `~<user>[/...]` safely without failing on literals
/// like `~notes.txt`, `~$temp`, or `~-`.
pub fn safe_expanduser(raw: &str) -> PathBuf {
    if raw == "~" {
        return home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    if let Some(after_tilde) = raw.strip_prefix('~') {
        let (user, rest) = match after_tilde.find('/') {
            Some(slash) => (&after_tilde[..slash], Some(&after_tilde[slash + 1..])),
            None => (after_tilde, None),
        };
        if let Some(user_home) = lookup_user_home(user) {
            return match rest {
                Some(r) if !r.is_empty() => user_home.join(r),
                _ => user_home,
            };
        }
    }
    PathBuf::from(raw)
}

/// Canonicalize on-disk casing on macOS APFS/HFS+ via non-blocking `O_EVTONLY` + `F_GETPATH`
/// without opening FIFOs, sockets, device nodes, or following symlinks (`O_NOFOLLOW`).
#[cfg(target_os = "macos")]
fn canonical_darwin_path(path: &Path) -> PathBuf {
    let mut cur = path.to_path_buf();
    let mut tail: Vec<OsString> = Vec::new();
    let open_flags = libc::O_EVTONLY | libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOFOLLOW;

    loop {
        if let Ok(st) = fs::symlink_metadata(&cur) {
            let ft = st.file_type();
            if (ft.is_file() || ft.is_dir())
                && let Ok(cstr) = CString::new(cur.as_os_str().as_bytes())
            {
                // SAFETY: `cstr` is a valid NUL-terminated path; `O_EVTONLY | O_NONBLOCK | O_CLOEXEC`
                // opens only verified regular files or directories without blocking.
                let fd = unsafe { libc::open(cstr.as_ptr(), open_flags) };
                if fd >= 0 {
                    let mut buf = [0u8; libc::MAXPATHLEN as usize];
                    // SAFETY: `buf` is MAXPATHLEN (1024) bytes as required by macOS `F_GETPATH`.
                    let rc = unsafe { libc::fcntl(fd, libc::F_GETPATH, buf.as_mut_ptr()) };
                    // SAFETY: closing valid owned fd.
                    unsafe {
                        libc::close(fd);
                    }
                    if rc != -1 {
                        let nul_pos = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                        if nul_pos > 0 {
                            let mut out = PathBuf::from(OsStr::from_bytes(&buf[..nul_pos]));
                            for part in tail.iter().rev() {
                                out.push(part);
                            }
                            return out;
                        }
                    }
                }
            }
        }

        let Some(parent) = cur.parent() else {
            return path.to_path_buf();
        };
        if parent == cur {
            return path.to_path_buf();
        }
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        cur = parent.to_path_buf();
    }
}

#[cfg(not(target_os = "macos"))]
fn canonical_darwin_path(path: &Path) -> PathBuf {
    path.to_path_buf()
}

/// Lexically collapse `.` and `..` segments cleanly (matching `os.path.normpath`).
pub fn lexical_normalize(path: &Path) -> PathBuf {
    let mut stack: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                Some(Component::RootDir) => {}
                _ => stack.push(Component::ParentDir),
            },
            other => stack.push(other),
        }
    }
    if stack.is_empty() {
        return PathBuf::from(".");
    }
    let mut out = PathBuf::new();
    for c in stack {
        out.push(c.as_os_str());
    }
    out
}

fn resolve_existing_ancestor(p: &Path, depth: u8) -> (PathBuf, Vec<OsString>) {
    let comps: Vec<Component<'_>> = p.components().collect();
    for split in (1..=comps.len()).rev() {
        let mut prefix = PathBuf::new();
        for c in &comps[..split] {
            prefix.push(c.as_os_str());
        }
        if let Ok(meta) = fs::symlink_metadata(&prefix) {
            let tail: Vec<OsString> = comps[split..]
                .iter()
                .map(|c| c.as_os_str().to_os_string())
                .collect();
            if meta.file_type().is_symlink() {
                if let Ok(c) = fs::canonicalize(&prefix) {
                    return (canonical_darwin_path(&c), tail);
                }
                if depth < 40
                    && let Ok(link_target) = fs::read_link(&prefix)
                {
                    let mut joined = if link_target.is_absolute() {
                        link_target
                    } else {
                        prefix
                            .parent()
                            .unwrap_or_else(|| Path::new("/"))
                            .join(link_target)
                    };
                    for part in &tail {
                        joined.push(part);
                    }
                    return resolve_existing_ancestor(&joined, depth + 1);
                }
                if let (Some(par), Some(name)) = (prefix.parent(), prefix.file_name()) {
                    let par_c = fs::canonicalize(par).unwrap_or_else(|_| par.to_path_buf());
                    return (canonical_darwin_path(&par_c).join(name), tail);
                }
                return (prefix, tail);
            }
            let c = fs::canonicalize(&prefix).unwrap_or_else(|_| prefix.clone());
            return (canonical_darwin_path(&c), tail);
        }
    }
    (lexical_normalize(p), Vec::new())
}

/// Resolve a path safely, normalizing `..` even over nonexistent segments and macOS APFS casing.
pub fn resolve_path_safe(raw_path: &str, base_dir: Option<&Path>) -> Result<PathBuf, String> {
    if raw_path.contains('\0') {
        return Err("Path contains embedded NUL byte".to_string());
    }
    let mut p = safe_expanduser(raw_path);
    if !p.is_absolute() {
        if let Some(bd) = base_dir {
            p = bd.join(&p);
        } else if let Ok(cwd) = env::current_dir() {
            p = cwd.join(&p);
        }
    }

    let (mut base, tail) = resolve_existing_ancestor(&p, 0);
    let mut has_dot_or_dotdot = false;
    for part in &tail {
        if part == ".." || part == "." {
            has_dot_or_dotdot = true;
        }
        base.push(part);
    }

    if has_dot_or_dotdot {
        let norm = lexical_normalize(&base);
        let (mut base2, tail2) = resolve_existing_ancestor(&norm, 0);
        for part in &tail2 {
            base2.push(part);
        }
        return Ok(base2);
    }

    Ok(base)
}

/// Convenience wrapper for resolving an existing `&Path`.
pub fn resolve_path_buf_safe(path: &Path, base_dir: Option<&Path>) -> Result<PathBuf, String> {
    resolve_path_safe(&path.to_string_lossy(), base_dir)
}

pub fn case_key_str(s: &str) -> String {
    if cfg!(target_os = "macos") {
        s.to_lowercase()
    } else {
        s.to_string()
    }
}

pub fn case_key(path: &Path) -> String {
    case_key_str(&path.to_string_lossy())
}

fn normalized_components(path: &Path) -> Vec<String> {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect()
}

/// Return true if resolved `child` is equal to or nested under resolved `parent`.
pub fn is_path_within(child: &Path, parent: &Path) -> bool {
    let Ok(c) = resolve_path_buf_safe(child, None) else {
        return false;
    };
    let Ok(p) = resolve_path_buf_safe(parent, None) else {
        return false;
    };
    let c_parts = normalized_components(&c);
    let p_parts = normalized_components(&p);
    if c_parts.len() < p_parts.len() {
        return false;
    }
    for (cp, pp) in c_parts.iter().zip(p_parts.iter()) {
        if case_key_str(cp) != case_key_str(pp) {
            return false;
        }
    }
    true
}

/// Return `child`'s POSIX path relative to `parent` (case-insensitive safe on macOS), or `None` if outside.
pub fn rel_posix_within(child: &Path, parent: &Path) -> Option<String> {
    let c = resolve_path_buf_safe(child, None).ok()?;
    let p = resolve_path_buf_safe(parent, None).ok()?;
    let c_parts = normalized_components(&c);
    let p_parts = normalized_components(&p);
    if c_parts.len() < p_parts.len() {
        return None;
    }
    for (cp, pp) in c_parts.iter().zip(p_parts.iter()) {
        if case_key_str(cp) != case_key_str(pp) {
            return None;
        }
    }
    let rem = &c_parts[p_parts.len()..];
    if rem.is_empty() {
        Some(".".to_string())
    } else {
        Some(rem.join("/"))
    }
}

/// Compare two filesystem paths after resolution (APFS case-insensitive + `samefile` safe).
pub fn same_resolved_path(a: &Path, b: &Path) -> bool {
    if a.as_os_str().is_empty() || b.as_os_str().is_empty() {
        return false;
    }
    let Ok(pa) = resolve_path_buf_safe(a, None) else {
        return false;
    };
    let Ok(pb) = resolve_path_buf_safe(b, None) else {
        return false;
    };
    if let (Ok(ma), Ok(mb)) = (fs::metadata(&pa), fs::metadata(&pb))
        && ma.dev() == mb.dev()
        && ma.ino() == mb.ino()
    {
        return true;
    }
    case_key(&pa) == case_key(&pb)
}

pub fn same_resolved_str(a: &str, b: &Path) -> bool {
    if a.is_empty() || b.as_os_str().is_empty() {
        return false;
    }
    let Ok(pa) = resolve_path_safe(a, None) else {
        return false;
    };
    same_resolved_path(&pa, b)
}

/// Format a path with leading `~` when inside the user's home directory.
pub fn normalize_home_display(path: &Path) -> String {
    let resolved = resolve_path_buf_safe(path, None).unwrap_or_else(|_| path.to_path_buf());
    let home = resolve_path_buf_safe(&home_dir(), None).unwrap_or_else(|_| home_dir());
    if case_key(&resolved) == case_key(&home) {
        return "~".to_string();
    }
    if let Some(rel) = rel_posix_within(&resolved, &home)
        && rel != "."
    {
        return format!("~/{rel}");
    }
    resolved.display().to_string()
}

/// Match a configured repo selector (path or bare repo basename) against `main_root`.
pub fn entry_matches_repo(entry: &str, main_root: &Path) -> bool {
    let s = entry.trim();
    if s.is_empty() {
        return false;
    }
    let Ok(norm_main) = resolve_path_buf_safe(main_root, None) else {
        return false;
    };
    if !s.contains('/') && !s.starts_with('~') {
        let name = norm_main
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        return case_key_str(&name) == case_key_str(s);
    }
    same_resolved_str(s, &norm_main)
}

pub fn is_strict_main_repo_in_list(strict_list: &[Value], main_root: &Path) -> bool {
    strict_list
        .iter()
        .filter_map(Value::as_str)
        .any(|entry| entry_matches_repo(entry, main_root))
}

/// Strip any combination of leading `/` and `./` prefixes without stripping leading dots from dotfiles.
pub fn strip_rel_prefix(path_str: &str) -> String {
    let mut s = path_str.trim();
    loop {
        if let Some(rest) = s.strip_prefix('/') {
            s = rest;
        } else if let Some(rest) = s.strip_prefix("./") {
            s = rest;
        } else {
            break;
        }
    }
    s.to_string()
}

/// POSIX `fnmatch`-style glob matcher supporting `*`, `?`, and `[...]` / `[!...]` character classes.
pub fn glob_match(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    glob_match_slice(&t, &p)
}

fn glob_match_slice(t: &[char], p: &[char]) -> bool {
    let mut ti = 0usize;
    let mut pi = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < t.len() {
        if pi < p.len() {
            match p[pi] {
                '*' => {
                    star_pi = Some(pi);
                    star_ti = ti;
                    pi += 1;
                    continue;
                }
                '?' => {
                    ti += 1;
                    pi += 1;
                    continue;
                }
                '[' => {
                    if let Some((matched, next_pi)) = match_char_class(t[ti], p, pi) {
                        if matched {
                            ti += 1;
                            pi = next_pi;
                            continue;
                        }
                    } else if t[ti] == '[' {
                        ti += 1;
                        pi += 1;
                        continue;
                    }
                }
                c if c == t[ti] => {
                    ti += 1;
                    pi += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn match_char_class(ch: char, p: &[char], start: usize) -> Option<(bool, usize)> {
    let mut i = start + 1;
    if i >= p.len() {
        return None;
    }
    let negate = if matches!(p[i], '!' | '^') {
        i += 1;
        true
    } else {
        false
    };
    let mut j = i;
    if j < p.len() && p[j] == ']' {
        j += 1;
    }
    while j < p.len() && p[j] != ']' {
        j += 1;
    }
    if j >= p.len() {
        return None; // Unclosed '[' -> treat '[' as literal
    }
    let class_slice = &p[i..j];
    let mut hit = false;
    let mut k = 0;
    while k < class_slice.len() {
        if k + 2 < class_slice.len() && class_slice[k + 1] == '-' {
            if ch >= class_slice[k] && ch <= class_slice[k + 2] {
                hit = true;
            }
            k += 3;
        } else {
            if ch == class_slice[k] {
                hit = true;
            }
            k += 1;
        }
    }
    Some((if negate { !hit } else { hit }, j + 1))
}

/// Return true if a repo-relative POSIX path matches any allowlist glob or directory prefix.
pub fn match_allow_path(rel_posix: &str, patterns: &[String]) -> bool {
    let norm_rel = strip_rel_prefix(rel_posix);
    let cmp_rel = case_key_str(&norm_rel);
    for pat in patterns {
        if pat.trim().is_empty() {
            continue;
        }
        let clean_pat = strip_rel_prefix(pat);
        let cmp_pat = case_key_str(&clean_pat);
        if let Some(dir_prefix) = cmp_pat.strip_suffix('/') {
            if cmp_rel == dir_prefix || cmp_rel.starts_with(&cmp_pat) {
                return true;
            }
        } else if cmp_rel == cmp_pat || glob_match(&cmp_rel, &cmp_pat) {
            return true;
        }
    }
    false
}

/// Convert a git branch name to a safe single-segment worktree slug.
pub fn slugify_branch(branch: &str, sep: &str) -> Result<String, String> {
    if sep.is_empty()
        || sep.contains('/')
        || sep.contains('\\')
        || sep.contains('\0')
        || sep.contains("..")
    {
        return Err(format!("Invalid branch_slug_separator: {sep:?}"));
    }
    let s = branch.trim().trim_matches('/');
    let replaced = s.replace('/', sep);

    // Replace runs of non-[A-Za-z0-9._-] with `sep`
    let mut step1 = String::with_capacity(replaced.len());
    let mut in_bad = false;
    for ch in replaced.chars() {
        let ok = ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-');
        if ok {
            in_bad = false;
            step1.push(ch);
        } else if !in_bad {
            in_bad = true;
            step1.push_str(sep);
        }
    }

    // Collapse repeated `sep` and strip leading/trailing `sep`
    let mut collapsed = String::with_capacity(step1.len());
    let mut rem = step1.as_str();
    let mut last_was_sep = false;
    while !rem.is_empty() {
        if let Some(after) = rem.strip_prefix(sep) {
            if !last_was_sep {
                collapsed.push_str(sep);
                last_was_sep = true;
            }
            rem = after;
        } else {
            let mut it = rem.chars();
            if let Some(ch) = it.next() {
                collapsed.push(ch);
                last_was_sep = false;
                rem = it.as_str();
            }
        }
    }
    let mut trimmed = collapsed.as_str();
    while let Some(r) = trimmed.strip_prefix(sep) {
        trimmed = r;
    }
    while let Some(r) = trimmed.strip_suffix(sep) {
        trimmed = r;
    }

    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return Ok("worktree".to_string());
    }
    Ok(trimmed.to_string())
}

/// Compute default worktree path from `path_template` using strict allowlisted placeholders.
pub fn render_worktree_path(
    main_root: &Path,
    branch: &str,
    repo_cfg: &Value,
) -> Result<PathBuf, String> {
    let sep = repo_cfg
        .get("branch_slug_separator")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("-");
    let def_tpl = default_config()
        .get("path_template")
        .and_then(Value::as_str)
        .unwrap_or("../{repo}-worktree/{repo}-{branch_slug}")
        .to_string();
    let template = repo_cfg
        .get("path_template")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&def_tpl);

    let norm_main = resolve_path_buf_safe(main_root, None)?;
    let slug = slugify_branch(branch, sep)?;
    let repo_name = norm_main
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let repo_parent = norm_main
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    // Parse placeholders directly on template BEFORE substituting values (so `{app}` in repo_name works!)
    let mut rendered = String::with_capacity(template.len() + 64);
    let mut chars = template.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '{' => {
                let mut key = String::new();
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == '{' {
                        return Err(format!("Malformed braces in path_template: {template:?}"));
                    }
                    if c == '}' {
                        closed = true;
                        break;
                    }
                    key.push(c);
                }
                if !closed {
                    return Err(format!("Malformed braces in path_template: {template:?}"));
                }
                match key.as_str() {
                    "repo" => rendered.push_str(&repo_name),
                    "branch_slug" => rendered.push_str(&slug),
                    "repo_parent" => rendered.push_str(&repo_parent),
                    _ => {
                        return Err(format!(
                            "Unknown placeholder '{{{key}}}' in path_template {template:?}. Allowed placeholders: {}.",
                            ALLOWED_TEMPLATE_KEYS.join(", ")
                        ));
                    }
                }
            }
            '}' => {
                return Err(format!("Malformed braces in path_template: {template:?}"));
            }
            other => rendered.push(other),
        }
    }

    let cand = safe_expanduser(&rendered);
    if cand.is_absolute() {
        resolve_path_buf_safe(&cand, None)
    } else {
        resolve_path_buf_safe(&norm_main.join(cand), None)
    }
}

/// Pure-Rust SHA-256 returning lowercase 64-char hex digest (FIPS 180-4, zero external crates).
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9 + 63) & !63);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word_bytes) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word_bytes);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(out, "{word:08x}");
    }
    out
}

/// Stable 16-hex-char hash for a resolved main repository path (matches `wt_common.repo_hash`).
pub fn repo_hash(main_root: &Path) -> String {
    let norm = resolve_path_buf_safe(main_root, None).unwrap_or_else(|_| main_root.to_path_buf());
    let key = case_key(&norm);
    sha256_hex(key.as_bytes())[..16].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_standard_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn glob_and_strip_and_slug() {
        assert_eq!(
            strip_rel_prefix("/./.git/info/exclude"),
            ".git/info/exclude"
        );
        assert!(match_allow_path(
            "docs/notes.md",
            &["docs/*.md".to_string()]
        ));
        assert!(match_allow_path("notes/a/b.txt", &["notes/".to_string()]));
        assert!(!match_allow_path("env.local", &[".env.local".to_string()]));
        assert!(!match_allow_path(
            "git/info/exclude",
            &[".git/info/exclude".to_string()]
        ));
        assert_eq!(
            slugify_branch("feat/status-item", "-").unwrap(),
            "feat-status-item"
        );
        assert!(slugify_branch("feat/x", "/").is_err());
    }
}
