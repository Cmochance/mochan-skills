use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

use crate::config::normalize_lexical;
use crate::model::ArchiveError;

pub fn is_non_symlink_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
}

#[cfg(target_os = "macos")]
fn is_macos_system_root_symlink(path: &Path) -> bool {
    matches!(path.to_str(), Some("/var") | Some("/tmp") | Some("/etc"))
}

#[cfg(not(target_os = "macos"))]
fn is_macos_system_root_symlink(_path: &Path) -> bool {
    false
}

/// Anchors a non-empty path to `std::env::current_dir()` if relative.
pub fn anchor_to_cwd(path: &Path) -> Result<PathBuf, ArchiveError> {
    if path.as_os_str().is_empty() {
        return Err(ArchiveError::InvalidArgs(
            "path cannot be empty".to_string(),
        ));
    }
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

/// Returns the non-empty parent directory of `path` after anchoring relative paths to `cwd`.
pub fn parent_dir_or_cwd(path: &Path) -> Result<PathBuf, ArchiveError> {
    let anchored = anchor_to_cwd(path)?;
    match anchored.parent() {
        Some(p) if !p.as_os_str().is_empty() => Ok(p.to_path_buf()),
        _ => Ok(PathBuf::from("/")),
    }
}

/// Rejects ANY `..` component across the entire path first, then checks all existing ancestors
/// for symlinks (allowing only macOS system root links `/var`, `/tmp`, `/etc`).
pub fn check_ancestors_no_symlink(path: &Path) -> Result<(), ArchiveError> {
    let abs = anchor_to_cwd(path)?;
    for comp in abs.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(ArchiveError::SafetyRefused(format!(
                "parent traversal '..' forbidden in path: {}",
                path.display()
            )));
        }
    }
    let mut cur = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::RootDir => cur.push("/"),
            Component::CurDir => {}
            Component::ParentDir => unreachable!(),
            Component::Normal(seg) => {
                cur.push(seg);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() && !is_macos_system_root_symlink(&cur) {
                            return Err(ArchiveError::SafetyRefused(format!(
                                "symlink forbidden in path ancestor: {}",
                                cur.display()
                            )));
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                    Err(e) => return Err(ArchiveError::RuntimeIo(e.to_string())),
                }
            }
            Component::Prefix(_) => {}
        }
    }
    Ok(())
}

/// Validates or creates a parent directory WITHOUT altering permissions of already-existing dirs
/// (e.g. user `cwd`, `/tmp`, or existing `--out` parent). Newly created segments get `0700`.
pub fn ensure_parent_dir_exists(parent: &Path) -> Result<(), ArchiveError> {
    let anchored = anchor_to_cwd(parent)?;
    check_ancestors_no_symlink(&anchored)?;
    match fs::symlink_metadata(&anchored) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(ArchiveError::SafetyRefused(format!(
                    "expected non-symlink parent directory: {}",
                    anchored.display()
                )));
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => create_missing_dirs_0700(&anchored),
        Err(e) => Err(ArchiveError::RuntimeIo(e.to_string())),
    }
}

/// Creates or validates an owned private directory and enforces `0700` on the leaf directory.
pub fn ensure_dir_0700(dir: &Path) -> Result<(), ArchiveError> {
    let anchored = anchor_to_cwd(dir)?;
    check_ancestors_no_symlink(&anchored)?;
    match fs::symlink_metadata(&anchored) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(ArchiveError::SafetyRefused(format!(
                    "expected non-symlink directory: {}",
                    anchored.display()
                )));
            }
            fs::set_permissions(&anchored, fs::Permissions::from_mode(0o700))?;
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            create_missing_dirs_0700(&anchored)?;
            if !is_non_symlink_dir(&anchored) {
                return Err(ArchiveError::SafetyRefused(format!(
                    "directory changed to non-dir or symlink: {}",
                    anchored.display()
                )));
            }
            Ok(())
        }
        Err(e) => Err(ArchiveError::RuntimeIo(e.to_string())),
    }
}

fn create_missing_dirs_0700(target: &Path) -> Result<(), ArchiveError> {
    let mut cur = PathBuf::new();
    for comp in target.components() {
        match comp {
            Component::RootDir => cur.push("/"),
            Component::CurDir => {}
            Component::Normal(seg) => {
                cur.push(seg);
                match fs::symlink_metadata(&cur) {
                    Ok(m)
                        if (!m.file_type().is_symlink() && m.file_type().is_dir())
                            || is_macos_system_root_symlink(&cur) => {}
                    Ok(_) => {
                        return Err(ArchiveError::SafetyRefused(format!(
                            "expected non-symlink directory component: {}",
                            cur.display()
                        )));
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        fs::create_dir(&cur)?;
                        fs::set_permissions(&cur, fs::Permissions::from_mode(0o700))?;
                    }
                    Err(e) => return Err(ArchiveError::RuntimeIo(e.to_string())),
                }
            }
            Component::ParentDir | Component::Prefix(_) => {
                return Err(ArchiveError::SafetyRefused(format!(
                    "unsupported path component in '{}'",
                    target.display()
                )));
            }
        }
    }
    Ok(())
}

/// Anchors `path` to `cwd`, normalizes lexically, canonicalizes the longest existing ancestor
/// (failing closed on non-`NotFound` errors), and appends any non-existing tail segments.
pub fn resolve_canonical_with_tail(path: &Path) -> Result<PathBuf, ArchiveError> {
    let anchored = anchor_to_cwd(path)?;
    let norm = normalize_lexical(&anchored);
    let mut tail = Vec::new();
    let mut cur = norm.as_path();
    loop {
        match fs::symlink_metadata(cur) {
            Ok(_) => {
                let mut full = fs::canonicalize(cur)?;
                for seg in tail.into_iter().rev() {
                    full.push(seg);
                }
                return Ok(full);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let Some(name) = cur.file_name() else {
                    return Err(ArchiveError::RuntimeIo(format!(
                        "no existing ancestor for '{}'",
                        path.display()
                    )));
                };
                tail.push(name.to_os_string());
                let Some(parent) = cur.parent() else {
                    return Err(ArchiveError::RuntimeIo(format!(
                        "no parent directory for '{}'",
                        cur.display()
                    )));
                };
                cur = parent;
            }
            Err(e) => {
                return Err(ArchiveError::RuntimeIo(format!(
                    "cannot inspect ancestor '{}': {e}",
                    cur.display()
                )));
            }
        }
    }
}

pub fn validate_archive_rel_key(rel_key: &str) -> Result<(), ArchiveError> {
    if rel_key.is_empty() || rel_key.contains('\0') || rel_key.starts_with('/') {
        return Err(ArchiveError::SafetyRefused(format!(
            "invalid archive_rel_key: '{rel_key}'"
        )));
    }
    for seg in rel_key.split('/') {
        if seg.is_empty()
            || seg == "."
            || seg == ".."
            || seg.starts_with('.')
            || !seg
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
        {
            return Err(ArchiveError::SafetyRefused(format!(
                "unsafe segment '{seg}' in archive_rel_key '{rel_key}'"
            )));
        }
    }
    Ok(())
}

pub fn validate_tar_rel_path(rel_path: &str) -> Result<(), ArchiveError> {
    if rel_path.is_empty() || rel_path.contains('\0') || rel_path.starts_with('/') {
        return Err(ArchiveError::IntegrityViolation(format!(
            "invalid tar entry path: '{rel_path}'"
        )));
    }
    for seg in rel_path.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(ArchiveError::IntegrityViolation(format!(
                "path traversal or empty segment in tar entry: '{rel_path}'"
            )));
        }
    }
    Ok(())
}
