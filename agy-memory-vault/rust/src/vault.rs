//! Core vault storage, symlink-safe I/O, fail-closed `.gitignore`, lexical search,
//! derived backlinks, and integrity doctor.
//!
//! Reference: affaan-m/ECC@4adeee6 (scripts/lib/memory-vault.js, scripts/lib/path-safety.js, MIT)

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::format::{
    MAX_DOCUMENT_BYTES, MEMORY_KINDS, MEMORY_SCHEMA_VERSION, MEMORY_SCOPES, MEMORY_TRUST_STATES,
    MemoryRecord, as_non_empty_string, find_potential_secrets, has_unsafe_control_chars,
    normalize_memory, now_iso8601_utc, parse_memory_document, serialize_memory_document,
    unique_strings, validate_enum, validate_memory_id, validate_slug,
};

pub const DEFAULT_RECALL_SCOPES: &[&str] = &["project", "team"];
pub const MAX_FILES: usize = 5000;
pub const MAX_SCAN_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_DIAGNOSTICS: usize = 100;
pub const MAX_QUERY_CHARS: usize = 500;
pub const MAX_RESULTS: usize = 100;
pub const PROJECT_MEMORY_GITIGNORE: &str = "*\n!.gitignore\n";

static ID_SEQ: AtomicU64 = AtomicU64::new(1);
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct VaultError {
    pub code: Option<&'static str>,
    pub message: String,
}

impl VaultError {
    pub fn plain(msg: impl Into<String>) -> Self {
        Self {
            code: None,
            message: msg.into(),
        }
    }

    pub fn coded(code: &'static str, msg: impl Into<String>) -> Self {
        Self {
            code: Some(code),
            message: msg.into(),
        }
    }

    pub fn incomplete() -> Self {
        Self::coded(
            "ECC_MEMORY_INCOMPLETE",
            "Memory lookup is incomplete. Inspect the authorized vault before retrying.",
        )
    }
}

impl std::fmt::Display for VaultError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl From<String> for VaultError {
    fn from(message: String) -> Self {
        Self::plain(message)
    }
}

#[derive(Debug, Clone)]
pub struct VaultRoots {
    pub project: PathBuf,
    pub team: PathBuf,
    pub user: PathBuf,
    project_boundary: PathBuf,
    team_boundary: PathBuf,
    user_boundary: PathBuf,
    project_boundary_anchor: Option<PathBuf>,
    team_boundary_anchor: Option<PathBuf>,
    user_boundary_anchor: Option<PathBuf>,
}

impl VaultRoots {
    pub fn root_for(&self, scope: &str) -> Result<&Path, VaultError> {
        match scope {
            "project" => Ok(&self.project),
            "team" => Ok(&self.team),
            "user" => Ok(&self.user),
            other => Err(VaultError::plain(format!(
                "No memory root is configured for scope \"{other}\"."
            ))),
        }
    }

    pub fn boundary_for(&self, scope: &str) -> Result<&Path, VaultError> {
        match scope {
            "project" => Ok(&self.project_boundary),
            "team" => Ok(&self.team_boundary),
            "user" => Ok(&self.user_boundary),
            other => Err(VaultError::plain(format!(
                "No trusted boundary policy is configured for memory scope \"{other}\"."
            ))),
        }
    }

    fn boundary_anchor_for(&self, scope: &str) -> Option<&Path> {
        match scope {
            "project" => self.project_boundary_anchor.as_deref(),
            "team" => self.team_boundary_anchor.as_deref(),
            "user" => self.user_boundary_anchor.as_deref(),
            _ => None,
        }
    }
}

pub fn find_nearest_project_root(cwd: &Path) -> PathBuf {
    let mut current = normalize_lexical(cwd);
    loop {
        if current.join(".git").exists() {
            return current;
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent.to_path_buf(),
            _ => return normalize_lexical(cwd),
        }
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolve `target` to `(canonical_nearest_existing_ancestor, full_canonical_path)` using
/// POSIX component semantics: whenever `..` (`Component::ParentDir`) appears, the preceding
/// prefix is canonicalized on disk before popping so `<symlink>/..` resolves to the parent
/// of the symlink's target rather than lexically cancelling the symlink.
fn realpath_nearest_existing_with_anchor(target: &Path) -> Result<(PathBuf, PathBuf), VaultError> {
    let abs = if target.is_absolute() {
        target.to_path_buf()
    } else {
        env::current_dir()
            .map_err(|e| VaultError::plain(format!("Failed to resolve current directory: {e}")))?
            .join(target)
    };

    let has_parent_dir = abs.components().any(|c| matches!(c, Component::ParentDir));
    let mut current = if has_parent_dir {
        let mut cur = PathBuf::new();
        for comp in abs.components() {
            match comp {
                Component::CurDir => {}
                Component::ParentDir => match fs::symlink_metadata(&cur) {
                    Ok(_) => {
                        let resolved = fs::canonicalize(&cur).map_err(|e| {
                            VaultError::plain(format!(
                                "Failed to resolve realpath for '{}': {e}",
                                cur.display()
                            ))
                        })?;
                        if !resolved.is_dir() {
                            return Err(VaultError::plain(format!(
                                "Cannot traverse '..' through non-directory path '{}'.",
                                cur.display()
                            )));
                        }
                        cur = resolved;
                        cur.pop();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        return Err(VaultError::plain(format!(
                            "Cannot traverse '..' through non-existent path '{}'.",
                            cur.display()
                        )));
                    }
                    Err(e) => {
                        return Err(VaultError::plain(format!(
                            "Failed to inspect path '{}': {e}",
                            cur.display()
                        )));
                    }
                },
                other => cur.push(other.as_os_str()),
            }
        }
        cur
    } else {
        let mut cur = PathBuf::new();
        for comp in abs.components() {
            if !matches!(comp, Component::CurDir) {
                cur.push(comp.as_os_str());
            }
        }
        cur
    };

    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match fs::symlink_metadata(&current) {
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = current.file_name().map(ToOwned::to_owned) else {
                    break;
                };
                let Some(parent) = current.parent() else {
                    break;
                };
                if parent == current {
                    break;
                }
                tail.push(name);
                current = parent.to_path_buf();
            }
            Err(e) => {
                return Err(VaultError::plain(format!(
                    "Failed to inspect path '{}': {e}",
                    current.display()
                )));
            }
        }
    }
    let anchor = fs::canonicalize(&current).map_err(|e| {
        VaultError::plain(format!(
            "Failed to resolve realpath for '{}': {e}",
            current.display()
        ))
    })?;
    let mut real = anchor.clone();
    for seg in tail.into_iter().rev() {
        real.push(seg);
    }
    Ok((anchor, real))
}

pub fn realpath_nearest_existing(target: &Path) -> Result<PathBuf, VaultError> {
    realpath_nearest_existing_with_anchor(target).map(|(_, real)| real)
}

pub fn assert_within_trusted_root(
    target: &Path,
    trusted_root: &Path,
    action: &str,
) -> Result<PathBuf, VaultError> {
    let real_root = realpath_nearest_existing(trusted_root)?;
    let real_target = realpath_nearest_existing(target)?;
    if !real_target.starts_with(&real_root) {
        return Err(VaultError::plain(format!(
            "Refusing to {action} outside the trusted root: '{}' is not within '{}'.",
            target.display(),
            trusted_root.display()
        )));
    }
    Ok(real_target)
}

pub fn resolve_vault_roots(
    cwd_opt: Option<&Path>,
    home_opt: Option<&Path>,
    project_override: Option<&str>,
    user_override: Option<&str>,
) -> Result<VaultRoots, VaultError> {
    let cwd = match cwd_opt {
        Some(p) => normalize_lexical(p),
        None => env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
    };
    let home_dir = match home_opt {
        Some(p) => normalize_lexical(p),
        None => env::var("HOME")
            .ok()
            .filter(|s| !s.is_empty())
            .map(|s| normalize_lexical(Path::new(&s)))
            .unwrap_or_else(|| PathBuf::from("/")),
    };
    let env_proj = env::var("ECC_MEMORY_PROJECT_ROOT").ok();
    let proj_ov = project_override
        .or(env_proj.as_deref())
        .filter(|s| !s.trim().is_empty());
    let env_user = env::var("ECC_MEMORY_USER_ROOT").ok();
    let user_ov = user_override
        .or(env_user.as_deref())
        .filter(|s| !s.trim().is_empty());

    let project_root = find_nearest_project_root(&cwd);
    let project_vault = match proj_ov {
        Some(raw) => {
            let s = as_non_empty_string(raw, "memory root override", 4096)?;
            normalize_lexical(&cwd.join(s))
        }
        None => project_root.join(".ecc").join("memory"),
    };
    let user_vault = match user_ov {
        Some(raw) => {
            let s = as_non_empty_string(raw, "memory root override", 4096)?;
            normalize_lexical(&cwd.join(s))
        }
        None => home_dir.join(".ecc").join("memory"),
    };

    let (project_boundary_anchor, project_boundary) = if proj_ov.is_some() {
        let (anchor, real) = realpath_nearest_existing_with_anchor(&project_vault)?;
        (Some(anchor), real)
    } else {
        (None, project_root.clone())
    };
    let (user_boundary_anchor, user_boundary) = if user_ov.is_some() {
        let (anchor, real) = realpath_nearest_existing_with_anchor(&user_vault)?;
        (Some(anchor), real)
    } else {
        (None, home_dir)
    };

    Ok(VaultRoots {
        project: project_vault.join("project"),
        team: project_vault.join("team"),
        user: user_vault,
        project_boundary: project_boundary.clone(),
        team_boundary: project_boundary,
        user_boundary,
        project_boundary_anchor: project_boundary_anchor.clone(),
        team_boundary_anchor: project_boundary_anchor,
        user_boundary_anchor,
    })
}

/// Walk every existing component strictly beneath `boundary` down to `target` and reject any
/// symlink (prevents intermediate ancestor symlinks like `.ecc/memory -> ..` inside a cloned repo
/// or symlinked subdirectories under an override root whose ancestor traverses macOS `/var -> /private/var`).
///
/// Fails closed if `target` contains raw `..` segments, if a re-anchored boundary component
/// itself is a symlink, or if `target` cannot be anchored beneath `boundary`.
fn assert_no_symlink_components(target: &Path, boundary: &Path) -> Result<(), VaultError> {
    if target
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(VaultError::plain(format!(
            "Refusing to access memory path containing parent traversal '..': {}",
            target.display()
        )));
    }
    let norm_boundary = normalize_lexical(boundary);
    let norm_target = normalize_lexical(target);
    let (mut cur, tail_components): (PathBuf, Vec<&std::ffi::OsStr>) = if let Ok(rel) =
        norm_target.strip_prefix(&norm_boundary)
    {
        (
            norm_boundary,
            rel.components().map(|c| c.as_os_str()).collect(),
        )
    } else {
        // Re-anchor across OS-level ancestor symlinks (e.g. macOS `/var -> /private/var`
        // or `/tmp -> /private/tmp`) by locating the first lexical prefix of `norm_target`
        // whose nearest-existing realpath matches `real_boundary`. Choosing the first match
        // ensures self-loop symlinks inside `boundary` (e.g. `sub -> .`) remain in `tail`.
        let real_boundary = realpath_nearest_existing(&norm_boundary)?;
        let comps: Vec<_> = norm_target.components().collect();
        let mut prefix = PathBuf::new();
        let mut anchor_idx: Option<usize> = None;
        for (i, comp) in comps.iter().enumerate() {
            prefix.push(comp.as_os_str());
            if realpath_nearest_existing(&prefix)? == real_boundary {
                anchor_idx = Some(i);
                break;
            }
        }
        let Some(idx) = anchor_idx else {
            return Err(VaultError::plain(format!(
                "Refusing to access memory outside the trusted boundary: '{}' is not within '{}'.",
                target.display(),
                boundary.display()
            )));
        };
        // Reject when the anchor component itself is a direct symlink (e.g. symlinked
        // `ECC_MEMORY_PROJECT_ROOT` or `evil_link -> sub`). OS-level ancestor symlinks
        // above `prefix` (like `/var -> /private/var`) yield `S_IFDIR` or `NotFound` from `lstat`.
        match fs::symlink_metadata(&prefix) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(VaultError::plain(format!(
                    "Refusing to access memory through symlink path component: {}",
                    prefix.display()
                )));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(VaultError::plain(format!(
                    "Failed inspecting path component '{}': {e}",
                    prefix.display()
                )));
            }
        }
        let tail = comps[idx + 1..].iter().map(|c| c.as_os_str()).collect();
        (prefix, tail)
    };

    for comp in tail_components {
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(VaultError::plain(format!(
                    "Refusing to access memory through symlink path component: {}",
                    cur.display()
                )));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => {
                return Err(VaultError::plain(format!(
                    "Failed inspecting path component '{}': {e}",
                    cur.display()
                )));
            }
        }
    }
    Ok(())
}

fn assert_memory_root_safe<'a>(roots: &'a VaultRoots, scope: &str) -> Result<&'a Path, VaultError> {
    let root = roots.root_for(scope)?;
    let boundary = roots.boundary_for(scope)?;
    if let Some(anchor) = roots.boundary_anchor_for(scope) {
        match fs::symlink_metadata(anchor) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(VaultError::plain(format!(
                    "Refusing to access memory through symlink boundary anchor: {}",
                    anchor.display()
                )));
            }
            Ok(_) => {}
            Err(e) => {
                return Err(VaultError::plain(format!(
                    "Failed inspecting boundary anchor '{}': {e}",
                    anchor.display()
                )));
            }
        }
        if realpath_nearest_existing(anchor)? != anchor {
            return Err(VaultError::plain(format!(
                "Refusing to access memory after boundary anchor changed: {}",
                anchor.display()
            )));
        }
        assert_no_symlink_components(boundary, anchor)?;
    }
    assert_no_symlink_components(root, boundary)?;
    assert_within_trusted_root(root, boundary, "access memory through a symlink")?;
    if let Ok(meta) = fs::symlink_metadata(root)
        && meta.file_type().is_symlink()
    {
        return Err(VaultError::plain(format!(
            "Refusing to access memory through symlink root: {}",
            root.display()
        )));
    }
    Ok(root)
}

fn assert_memory_dir_safe(dir: &Path, root: &Path) -> Result<(), VaultError> {
    assert_no_symlink_components(dir, root)?;
    assert_within_trusted_root(dir, root, "access memory directory")?;
    if let Ok(meta) = fs::symlink_metadata(dir)
        && meta.file_type().is_symlink()
    {
        return Err(VaultError::plain(format!(
            "Refusing to access memory through symlink directory: {}",
            dir.display()
        )));
    }
    Ok(())
}

pub fn read_regular_text_file(
    file_path: &Path,
    label: &str,
    max_bytes: usize,
    trusted_root: Option<&Path>,
) -> Result<String, VaultError> {
    if let Some(root) = trusted_root {
        assert_within_trusted_root(file_path, root, &format!("read {label}"))?;
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(file_path)
        .map_err(|e| VaultError::plain(format!("Cannot open {label}: {e}")))?;

    let opened = file
        .metadata()
        .map_err(|e| VaultError::plain(format!("Cannot stat {label}: {e}")))?;
    if !opened.file_type().is_file() {
        return Err(VaultError::plain(format!(
            "{label} must be a regular, non-symlink file."
        )));
    }
    let after = fs::symlink_metadata(file_path)
        .map_err(|e| VaultError::plain(format!("Cannot lstat {label}: {e}")))?;
    if after.file_type().is_symlink()
        || !after.file_type().is_file()
        || after.ino() != opened.ino()
        || after.dev() != opened.dev()
    {
        return Err(VaultError::plain(format!(
            "{label} must remain a regular, non-symlink file while it is opened."
        )));
    }
    if let Some(root) = trusted_root {
        assert_within_trusted_root(file_path, root, &format!("read {label}"))?;
    }
    if opened.len() > max_bytes as u64 {
        return Err(VaultError::plain(format!(
            "{label} is too large ({} bytes).",
            opened.len()
        )));
    }

    let mut buf = Vec::with_capacity((opened.len() as usize).min(max_bytes) + 1);
    let mut limited = (&mut file).take((max_bytes + 1) as u64);
    limited
        .read_to_end(&mut buf)
        .map_err(|e| VaultError::plain(format!("Failed reading {label}: {e}")))?;
    if buf.len() > max_bytes {
        return Err(VaultError::plain(format!(
            "{label} is too large (maximum {max_bytes} bytes)."
        )));
    }
    String::from_utf8(buf)
        .map_err(|_| VaultError::plain(format!("{label} must contain valid UTF-8 text.")))
}

fn write_create_only_text_file(
    file_path: &Path,
    content: &str,
    trusted_root: &Path,
) -> Result<(), std::io::Error> {
    assert_within_trusted_root(file_path, trusted_root, "write memory")
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e.message))?;
    let parent = file_path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Missing parent directory.",
        )
    })?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".ecc-memory-{}-{seq}.tmp", std::process::id()));

    let res = (|| -> Result<(), std::io::Error> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp_path)?;
        let opened = f.metadata()?;
        let after = fs::symlink_metadata(&tmp_path)?;
        assert_within_trusted_root(&tmp_path, trusted_root, "write memory")
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e.message))?;
        if !opened.file_type().is_file()
            || after.file_type().is_symlink()
            || !after.file_type().is_file()
            || after.ino() != opened.ino()
            || after.dev() != opened.dev()
        {
            return Err(std::io::Error::other(
                "Memory destination changed while it was being created.",
            ));
        }
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        drop(f);
        assert_within_trusted_root(file_path, trusted_root, "write memory")
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e.message))?;
        fs::hard_link(&tmp_path, file_path)?;
        Ok(())
    })();

    let _ = fs::remove_file(&tmp_path);
    res
}

fn ensure_dir_0700(dir: &Path) -> Result<(), VaultError> {
    fs::create_dir_all(dir).map_err(|e| {
        VaultError::plain(format!("Cannot create directory '{}': {e}", dir.display()))
    })?;
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    Ok(())
}

fn ensure_project_scope_ignored(roots: &VaultRoots, scope: &str) -> Result<(), VaultError> {
    if scope != "project" {
        return Ok(());
    }
    let root = &roots.project;
    let ignore_path = root.join(".gitignore");
    match write_create_only_text_file(&ignore_path, PROJECT_MEMORY_GITIGNORE, root) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let existing = read_regular_text_file(
                &ignore_path,
                "project memory .gitignore",
                MAX_DOCUMENT_BYTES,
                Some(root),
            )?;
            if existing != PROJECT_MEMORY_GITIGNORE {
                return Err(VaultError::plain(
                    "Project memory .gitignore does not contain the required fail-closed rules.",
                ));
            }
            Ok(())
        }
        Err(e) => Err(VaultError::plain(format!(
            "Failed to create fail-closed project .gitignore: {e}"
        ))),
    }
}

pub fn normalize_scopes(scopes: Option<&[String]>) -> Result<Vec<String>, VaultError> {
    let raw: Vec<String> = match scopes {
        Some(s) if !s.is_empty() => s.to_vec(),
        _ => DEFAULT_RECALL_SCOPES
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
    };
    unique_strings(&raw, "scopes", MEMORY_SCOPES.len(), |v| {
        validate_enum(v, MEMORY_SCOPES, "memory scope")
    })
    .map_err(VaultError::from)
}

pub fn initialize_vault(
    roots: &VaultRoots,
    scopes: Option<&[String]>,
) -> Result<(Vec<String>, Vec<PathBuf>), VaultError> {
    let scopes = normalize_scopes(scopes)?;
    let mut dirs = Vec::new();
    for scope in &scopes {
        let root = assert_memory_root_safe(roots, scope)?;
        ensure_dir_0700(root)?;
        ensure_project_scope_ignored(roots, scope)?;
        for kind in MEMORY_KINDS {
            let dir = root.join(format!("{kind}s"));
            assert_memory_dir_safe(&dir, root)?;
            ensure_dir_0700(&dir)?;
            dirs.push(dir);
        }
    }
    Ok((scopes, dirs))
}

pub fn default_memory_id(now_iso: &str) -> String {
    let day: String = now_iso.chars().take(10).filter(|c| *c != '-').collect();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    // Mix process id, sequence, timestamp, and /dev/urandom bytes for uniqueness.
    let mut rand_bytes = [0u8; 8];
    if let Ok(mut f) = File::open("/dev/urandom") {
        let _ = f.read_exact(&mut rand_bytes);
    }
    let r = u64::from_le_bytes(rand_bytes);
    let mixed = r ^ (nanos as u64).rotate_left(17) ^ ((pid as u64) << 32) ^ seq;
    format!("mem_{day}_{mixed:016x}{:04x}", (seq & 0xffff))
}

#[derive(Debug, Clone)]
pub struct SaveInput {
    pub id: Option<String>,
    pub title: String,
    pub body: String,
    pub kind: String,
    pub scope: String,
    pub source_harness: String,
    pub target_harnesses: Vec<String>,
    pub tags: Vec<String>,
    pub links: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct SaveOutput {
    pub memory: MemoryRecord,
    pub path: PathBuf,
    pub vault_rel_path: String,
}

pub fn save_memory(roots: &VaultRoots, input: SaveInput) -> Result<SaveOutput, VaultError> {
    let now = now_iso8601_utc();
    let id = input.id.unwrap_or_else(|| default_memory_id(&now));
    let target_harnesses = if input.target_harnesses.is_empty() {
        vec!["all".to_string()]
    } else {
        input.target_harnesses
    };
    let memory = normalize_memory(MemoryRecord {
        schema: MEMORY_SCHEMA_VERSION.to_string(),
        id,
        title: input.title,
        kind: if input.kind.is_empty() {
            "note".to_string()
        } else {
            input.kind
        },
        scope: if input.scope.is_empty() {
            "project".to_string()
        } else {
            input.scope
        },
        trust: "unreviewed".to_string(),
        status: "active".to_string(),
        source_harness: if input.source_harness.is_empty() {
            "unknown".to_string()
        } else {
            input.source_harness
        },
        target_harnesses,
        tags: input.tags,
        links: input.links,
        created_at: now.clone(),
        updated_at: now,
        body: input.body,
    })?;

    let secrets = find_potential_secrets(&memory);
    if !secrets.is_empty() {
        return Err(VaultError::coded(
            "ECC_MEMORY_SECRET",
            format!(
                "Refusing to save memory containing a suspected secret ({}).",
                secrets.join(", ")
            ),
        ));
    }

    let root = assert_memory_root_safe(roots, &memory.scope)?;
    ensure_dir_0700(root)?;
    ensure_project_scope_ignored(roots, &memory.scope)?;
    let dir = root.join(format!("{}s", memory.kind));
    assert_memory_dir_safe(&dir, root)?;
    ensure_dir_0700(&dir)?;

    let destination = dir.join(format!("{}.md", memory.id));
    let serialized = serialize_memory_document(&memory)?;
    match write_create_only_text_file(&destination, &serialized, root) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(VaultError::plain(format!(
                "Memory {} already exists; writes are create-only.",
                memory.id
            )));
        }
        Err(e) => {
            return Err(VaultError::plain(format!("Failed to write memory: {e}")));
        }
    }

    let vault_rel_path = format!("{}:{}s/{}.md", memory.scope, memory.kind, memory.id);
    Ok(SaveOutput {
        memory,
        path: destination,
        vault_rel_path,
    })
}

#[derive(Debug, Clone)]
pub struct LoadedEntry {
    pub memory: MemoryRecord,
    pub path: String,
}

#[derive(Debug, Clone)]
pub struct InvalidFileDiag {
    pub path: String,
    pub code: &'static str,
    pub message: &'static str,
}

impl InvalidFileDiag {
    pub fn to_json(&self) -> Value {
        json!({
            "path": self.path,
            "code": self.code,
            "message": self.message,
        })
    }
}

#[derive(Debug, Clone)]
pub struct ReadVaultResult {
    pub entries: Vec<LoadedEntry>,
    pub invalid_files: Vec<InvalidFileDiag>,
    pub invalid_file_count: usize,
    pub skipped_symlinks: Vec<String>,
    pub skipped_symlink_count: usize,
    pub scanned_bytes: usize,
    pub truncated: bool,
    pub diagnostics_truncated: bool,
}

struct WalkResult {
    paths: Vec<PathBuf>,
    skipped_symlinks: Vec<PathBuf>,
    skipped_symlink_count: usize,
    visited_count: usize,
    truncated: bool,
}

fn walk_memory_root(root: &Path, max_entries: usize) -> Result<WalkResult, VaultError> {
    if !root.exists() {
        return Ok(WalkResult {
            paths: Vec::new(),
            skipped_symlinks: Vec::new(),
            skipped_symlink_count: 0,
            visited_count: 0,
            truncated: false,
        });
    }
    let mut out = WalkResult {
        paths: Vec::new(),
        skipped_symlinks: Vec::new(),
        skipped_symlink_count: 0,
        visited_count: 0,
        truncated: false,
    };

    fn walk(
        dir: &Path,
        depth: usize,
        max_entries: usize,
        out: &mut WalkResult,
    ) -> Result<(), VaultError> {
        if depth > 8 || out.visited_count >= max_entries {
            out.truncated = true;
            return Ok(());
        }
        let rd = fs::read_dir(dir).map_err(|_| VaultError::incomplete())?;
        let mut items: Vec<(String, PathBuf, fs::FileType)> = Vec::new();
        for entry_res in rd {
            let entry = entry_res.map_err(|_| VaultError::incomplete())?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let ft = entry.file_type().map_err(|_| VaultError::incomplete())?;
            items.push((name, entry.path(), ft));
        }
        items.sort_by(|a, b| a.0.cmp(&b.0));

        for (name, path, ft) in items {
            if out.visited_count >= max_entries {
                out.truncated = true;
                break;
            }
            out.visited_count += 1;
            if ft.is_symlink() {
                out.skipped_symlink_count += 1;
                if out.skipped_symlinks.len() < MAX_DIAGNOSTICS {
                    out.skipped_symlinks.push(path);
                }
                continue;
            }
            if ft.is_dir() {
                if !name.starts_with('.') {
                    walk(&path, depth + 1, max_entries, out)?;
                }
                continue;
            }
            if ft.is_file() && name.ends_with(".md") && !name.starts_with('.') {
                out.paths.push(path);
            }
        }
        Ok(())
    }

    walk(root, 0, max_entries, &mut out)?;
    Ok(out)
}

fn vault_rel_path(scope: &str, root: &Path, file_path: &Path) -> String {
    let rel = file_path
        .strip_prefix(root)
        .unwrap_or(file_path)
        .to_string_lossy()
        .replace('\\', "/");
    format!("{scope}:{rel}")
}

fn assert_matches_location(
    memory: &MemoryRecord,
    scope: &str,
    root: &Path,
    file_path: &Path,
) -> Result<(), VaultError> {
    let rel = file_path.strip_prefix(root).unwrap_or(file_path);
    let first_dir = rel
        .components()
        .next()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .unwrap_or_default();
    if memory.scope != scope || first_dir != format!("{}s", memory.kind) {
        return Err(VaultError::coded(
            "ECC_MEMORY_LOCATION_MISMATCH",
            "Memory metadata does not match its vault location.",
        ));
    }
    Ok(())
}

fn public_file_error(err: &VaultError) -> (&'static str, &'static str) {
    match err.code {
        Some("ECC_MEMORY_SECRET") => ("suspected-secret", "Memory document was quarantined."),
        Some("ECC_MEMORY_LOCATION_MISMATCH") => (
            "location-mismatch",
            "Memory metadata does not match its vault location.",
        ),
        _ => (
            "invalid-document",
            "Memory document is invalid or unreadable.",
        ),
    }
}

pub fn read_memory_files(
    roots: &VaultRoots,
    scopes: Option<&[String]>,
) -> Result<ReadVaultResult, VaultError> {
    let scopes = normalize_scopes(scopes)?;
    let mut entries = Vec::new();
    let mut invalid_files = Vec::new();
    let mut skipped_symlinks = Vec::new();
    let mut invalid_file_count = 0usize;
    let mut skipped_symlink_count = 0usize;
    let mut visited_count = 0usize;
    let mut scanned_bytes = 0usize;
    let mut truncated = false;

    for scope in &scopes {
        if visited_count >= MAX_FILES || scanned_bytes >= MAX_SCAN_BYTES {
            truncated = true;
            break;
        }
        let root = assert_memory_root_safe(roots, scope)?;
        let walked = walk_memory_root(root, MAX_FILES - visited_count)?;
        visited_count += walked.visited_count;
        truncated = truncated || walked.truncated;
        skipped_symlink_count += walked.skipped_symlink_count;
        for sym in walked.skipped_symlinks {
            if skipped_symlinks.len() >= MAX_DIAGNOSTICS {
                break;
            }
            skipped_symlinks.push(vault_rel_path(scope, root, &sym));
        }

        for file_path in walked.paths {
            if scanned_bytes >= MAX_SCAN_BYTES {
                truncated = true;
                break;
            }
            let rel = vault_rel_path(scope, root, &file_path);
            let parsed_res = (|| -> Result<MemoryRecord, VaultError> {
                let source = read_regular_text_file(
                    &file_path,
                    "memory document",
                    MAX_DOCUMENT_BYTES,
                    Some(root),
                )?;
                let len = source.len();
                if scanned_bytes + len > MAX_SCAN_BYTES {
                    return Err(VaultError::coded("TRUNCATED", "Scan byte budget exceeded."));
                }
                scanned_bytes += len;
                let mem = parse_memory_document(&source, &rel)?;
                assert_matches_location(&mem, scope, root, &file_path)?;
                if !find_potential_secrets(&mem).is_empty() {
                    return Err(VaultError::coded(
                        "ECC_MEMORY_SECRET",
                        "Memory contains a suspected secret.",
                    ));
                }
                Ok(mem)
            })();

            match parsed_res {
                Ok(memory) => entries.push(LoadedEntry { memory, path: rel }),
                Err(e) if e.code == Some("TRUNCATED") => {
                    truncated = true;
                    break;
                }
                Err(e) => {
                    invalid_file_count += 1;
                    if invalid_files.len() < MAX_DIAGNOSTICS {
                        let (code, message) = public_file_error(&e);
                        invalid_files.push(InvalidFileDiag {
                            path: rel,
                            code,
                            message,
                        });
                    }
                }
            }
        }
    }

    let diagnostics_truncated =
        invalid_file_count > invalid_files.len() || skipped_symlink_count > skipped_symlinks.len();

    Ok(ReadVaultResult {
        entries,
        invalid_files,
        invalid_file_count,
        skipped_symlinks,
        skipped_symlink_count,
        scanned_bytes,
        truncated,
        diagnostics_truncated,
    })
}

fn tokenize(value: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    for ch in value.chars() {
        if ch.is_alphanumeric() || ch == '_' || ch == '-' {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            tokens.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn count_occurrences(haystack: &str, needle: &str) -> u32 {
    if needle.is_empty() {
        return 0;
    }
    let mut count = 0u32;
    let mut start = 0usize;
    while count < 8 {
        match haystack[start..].find(needle) {
            Some(pos) => {
                count += 1;
                start += pos + needle.len();
            }
            None => break,
        }
    }
    count
}

fn score_memory(memory: &MemoryRecord, query: &str) -> u32 {
    let norm_q = query.to_lowercase();
    let mut uniq = Vec::new();
    let mut seen = HashSet::new();
    for tok in tokenize(query) {
        if seen.insert(tok.clone()) {
            uniq.push(tok);
        }
    }
    let title = memory.title.to_lowercase();
    let body = memory.body.to_lowercase();
    let tags: Vec<String> = memory.tags.iter().map(|t| t.to_lowercase()).collect();
    let mut meta_parts = vec![
        memory.kind.as_str(),
        memory.scope.as_str(),
        memory.source_harness.as_str(),
    ];
    for th in &memory.target_harnesses {
        meta_parts.push(th.as_str());
    }
    let metadata = meta_parts.join(" ").to_lowercase();

    let mut score: u32 = if !norm_q.is_empty() && title.contains(&norm_q) {
        20
    } else if !norm_q.is_empty() && body.contains(&norm_q) {
        5
    } else {
        0
    };

    for tok in &uniq {
        if title.contains(tok.as_str()) {
            score += 8;
        }
        if tags.iter().any(|t| t == tok) {
            score += 6;
        }
        if metadata.contains(tok.as_str()) {
            score += 3;
        }
        score += count_occurrences(&body, tok).min(5);
    }
    score
}

fn build_excerpt(body: &str, query: &str, max_chars: usize) -> String {
    let normalized = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = normalized.chars().collect();
    if chars.len() <= max_chars {
        return normalized;
    }
    // Map each byte in the lowercased string back to its original char index in `chars`
    // so case-expanding Unicode characters (e.g. 'İ' -> "i\u{307}") never cause OOB slices.
    let mut lower_str = String::with_capacity(normalized.len());
    let mut lower_byte_to_orig_char: Vec<(usize, usize)> = Vec::with_capacity(chars.len());
    for (orig_idx, ch) in chars.iter().enumerate() {
        let byte_start = lower_str.len();
        for lc in ch.to_lowercase() {
            lower_str.push(lc);
        }
        lower_byte_to_orig_char.push((byte_start, orig_idx));
    }

    let mut best_char_idx: Option<usize> = None;
    for tok in tokenize(query) {
        if let Some(byte_pos) = lower_str.find(&tok) {
            let orig_pos =
                match lower_byte_to_orig_char.binary_search_by_key(&byte_pos, |&(b, _)| b) {
                    Ok(i) => lower_byte_to_orig_char[i].1,
                    Err(i) => lower_byte_to_orig_char
                        .get(i.saturating_sub(1))
                        .map_or(0, |&(_, idx)| idx),
                };
            best_char_idx = Some(match best_char_idx {
                Some(b) => b.min(orig_pos),
                None => orig_pos,
            });
        }
    }
    let start = best_char_idx
        .unwrap_or(0)
        .min(chars.len())
        .saturating_sub(60);
    let end = (start + max_chars).min(chars.len());
    let slice: String = chars[start..end].iter().collect();
    let prefix = if start > 0 { "…" } else { "" };
    let suffix = if end < chars.len() { "…" } else { "" };
    format!("{prefix}{slice}{suffix}")
}

#[derive(Debug, Clone)]
pub struct SearchOptions {
    pub scopes: Option<Vec<String>>,
    pub kinds: Option<Vec<String>>,
    pub trust: Option<String>,
    pub target_harness: Option<String>,
    pub limit: usize,
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub memory: MemoryRecord,
    pub score: u32,
    pub excerpt: String,
}

#[derive(Debug, Clone)]
pub struct SearchOutput {
    pub results: Vec<SearchHit>,
    pub diagnostics: ReadVaultResult,
}

pub fn search_memories(
    roots: &VaultRoots,
    query: &str,
    opts: SearchOptions,
) -> Result<SearchOutput, VaultError> {
    let normalized_query = query.trim();
    if normalized_query.chars().count() > MAX_QUERY_CHARS {
        return Err(VaultError::plain(format!(
            "memory search query is too long (maximum {MAX_QUERY_CHARS} characters)."
        )));
    }
    if has_unsafe_control_chars(normalized_query, false) {
        return Err(VaultError::plain(
            "memory search query must not contain control characters.",
        ));
    }

    let kinds = match opts.kinds {
        Some(ref ks) if !ks.is_empty() => {
            Some(unique_strings(ks, "kinds", MEMORY_KINDS.len(), |v| {
                validate_enum(v, MEMORY_KINDS, "memory kind")
            })?)
        }
        _ => None,
    };
    let trust = match opts.trust {
        Some(ref t) if !t.is_empty() => {
            Some(validate_enum(t, MEMORY_TRUST_STATES, "memory trust")?)
        }
        _ => None,
    };
    let target_harness = match opts.target_harness {
        Some(ref h) if !h.is_empty() => Some(validate_slug(h, "target harness")?),
        _ => None,
    };
    let limit = opts.limit.clamp(1, MAX_RESULTS);

    let loaded = read_memory_files(roots, opts.scopes.as_deref())?;
    let mut hits: Vec<SearchHit> = loaded
        .entries
        .iter()
        .filter(|e| e.memory.status == "active")
        .filter(|e| kinds.as_ref().is_none_or(|ks| ks.contains(&e.memory.kind)))
        .filter(|e| trust.as_ref().is_none_or(|t| &e.memory.trust == t))
        .filter(|e| {
            target_harness.as_ref().is_none_or(|h| {
                e.memory
                    .target_harnesses
                    .iter()
                    .any(|t| t == "all" || t == h)
            })
        })
        .map(|e| {
            let score = if normalized_query.is_empty() {
                0
            } else {
                score_memory(&e.memory, normalized_query)
            };
            SearchHit {
                memory: e.memory.clone(),
                score,
                excerpt: build_excerpt(&e.memory.body, normalized_query, 240),
            }
        })
        .filter(|h| normalized_query.is_empty() || h.score > 0)
        .collect();

    hits.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.memory.updated_at.cmp(&a.memory.updated_at))
            .then_with(|| a.memory.id.cmp(&b.memory.id))
    });
    hits.truncate(limit);

    Ok(SearchOutput {
        results: hits,
        diagnostics: loaded,
    })
}

#[derive(Debug, Clone)]
pub struct ReadMemoryOutput {
    pub memory: MemoryRecord,
    pub path: String,
    pub backlinks: Vec<MemoryRecord>,
    pub backlinks_truncated: bool,
}

pub fn read_memory_by_id(
    roots: &VaultRoots,
    id: &str,
    scopes: Option<&[String]>,
    target_harness: Option<&str>,
) -> Result<ReadMemoryOutput, VaultError> {
    let memory_id = validate_memory_id(id)?;
    let target = match target_harness {
        Some(h) if !h.is_empty() => Some(validate_slug(h, "target harness")?),
        _ => None,
    };
    let loaded = read_memory_files(roots, scopes)?;
    if loaded.truncated || loaded.invalid_file_count > 0 {
        return Err(VaultError::incomplete());
    }
    let matches: Vec<&LoadedEntry> = loaded
        .entries
        .iter()
        .filter(|e| e.memory.id == memory_id)
        .filter(|e| {
            target.as_ref().is_none_or(|h| {
                e.memory
                    .target_harnesses
                    .iter()
                    .any(|t| t == "all" || t == h)
            })
        })
        .collect();

    if matches.is_empty() {
        return Err(VaultError::plain(format!(
            "Memory {memory_id} was not found."
        )));
    }
    if matches.len() > 1 {
        return Err(VaultError::plain(format!(
            "Memory {memory_id} is duplicated in {} files.",
            matches.len()
        )));
    }

    let mut all_backlinks: Vec<MemoryRecord> = loaded
        .entries
        .iter()
        .filter(|e| e.memory.status == "active" && e.memory.links.contains(&memory_id))
        .filter(|e| {
            target.as_ref().is_none_or(|h| {
                e.memory
                    .target_harnesses
                    .iter()
                    .any(|t| t == "all" || t == h)
            })
        })
        .map(|e| e.memory.clone())
        .collect();
    all_backlinks.sort_by(|a, b| a.id.cmp(&b.id));
    let backlinks_truncated = all_backlinks.len() > MAX_RESULTS;
    all_backlinks.truncate(MAX_RESULTS);

    Ok(ReadMemoryOutput {
        memory: matches[0].memory.clone(),
        path: matches[0].path.clone(),
        backlinks: all_backlinks,
        backlinks_truncated,
    })
}

#[derive(Debug, Clone)]
pub struct DoctorReport {
    pub ok: bool,
    pub memory_count: usize,
    pub invalid_files: Vec<InvalidFileDiag>,
    pub invalid_file_count: usize,
    pub duplicate_ids: Vec<(String, Vec<String>)>,
    pub duplicate_id_count: usize,
    pub broken_links: Vec<(String, String, String)>,
    pub broken_link_count: usize,
    pub skipped_symlinks: Vec<String>,
    pub skipped_symlink_count: usize,
    pub scanned_bytes: usize,
    pub truncated: bool,
    pub diagnostics_truncated: bool,
}

impl DoctorReport {
    pub fn to_json(&self) -> Value {
        json!({
            "schemaVersion": "ecc.memory.doctor.v1",
            "ok": self.ok,
            "memoryCount": self.memory_count,
            "invalidFiles": self.invalid_files.iter().map(InvalidFileDiag::to_json).collect::<Vec<_>>(),
            "invalidFileCount": self.invalid_file_count,
            "duplicateIds": self.duplicate_ids.iter().map(|(id, paths)| json!({"id": id, "paths": paths})).collect::<Vec<_>>(),
            "duplicateIdCount": self.duplicate_id_count,
            "brokenLinks": self.broken_links.iter().map(|(s, t, p)| json!({"sourceId": s, "targetId": t, "path": p})).collect::<Vec<_>>(),
            "brokenLinkCount": self.broken_link_count,
            "skippedSymlinks": self.skipped_symlinks,
            "skippedSymlinkCount": self.skipped_symlink_count,
            "scannedBytes": self.scanned_bytes,
            "truncated": self.truncated,
            "diagnosticsTruncated": self.diagnostics_truncated,
        })
    }
}

pub fn doctor_memory_vault(
    roots: &VaultRoots,
    scopes: Option<&[String]>,
    target_harness: Option<&str>,
) -> Result<DoctorReport, VaultError> {
    let target = match target_harness {
        Some(h) if !h.is_empty() => Some(validate_slug(h, "target harness")?),
        _ => None,
    };
    let loaded = read_memory_files(roots, scopes)?;
    let visible: Vec<&LoadedEntry> = loaded
        .entries
        .iter()
        .filter(|e| {
            target.as_ref().is_none_or(|h| {
                e.memory
                    .target_harnesses
                    .iter()
                    .any(|t| t == "all" || t == h)
            })
        })
        .collect();

    let mut by_id: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for e in &visible {
        by_id
            .entry(e.memory.id.clone())
            .or_default()
            .push(e.path.clone());
    }
    let all_dups: Vec<(String, Vec<String>)> = by_id
        .iter()
        .filter(|(_, paths)| paths.len() > 1)
        .map(|(id, paths)| (id.clone(), paths.clone()))
        .collect();
    let duplicate_id_count = all_dups.len();
    let duplicate_ids: Vec<(String, Vec<String>)> =
        all_dups.into_iter().take(MAX_DIAGNOSTICS).collect();

    let mut all_broken: Vec<(String, String, String)> = Vec::new();
    let mut broken_link_count = 0usize;
    for e in &visible {
        for link in &e.memory.links {
            if !by_id.contains_key(link) {
                broken_link_count += 1;
                if all_broken.len() < MAX_DIAGNOSTICS {
                    all_broken.push((e.memory.id.clone(), link.clone(), e.path.clone()));
                }
            }
        }
    }
    all_broken.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let ok = loaded.invalid_file_count == 0
        && duplicate_id_count == 0
        && broken_link_count == 0
        && loaded.skipped_symlink_count == 0
        && !loaded.truncated;
    let diagnostics_truncated = loaded.diagnostics_truncated
        || duplicate_id_count > duplicate_ids.len()
        || broken_link_count > all_broken.len();

    Ok(DoctorReport {
        ok,
        memory_count: visible.len(),
        invalid_files: loaded.invalid_files,
        invalid_file_count: loaded.invalid_file_count,
        duplicate_ids,
        duplicate_id_count,
        broken_links: all_broken,
        broken_link_count,
        skipped_symlinks: loaded.skipped_symlinks,
        skipped_symlink_count: loaded.skipped_symlink_count,
        scanned_bytes: loaded.scanned_bytes,
        truncated: loaded.truncated,
        diagnostics_truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn assert_no_symlink_components_reanchors_across_parent_symlink_and_fails_closed() {
        let base = std::env::temp_dir().join(format!(
            "agy-memory-vault-unit-symlink-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let real_parent = base.join("real");
        let sym_parent = base.join("sym");
        let real_override = real_parent.join("override");
        fs::create_dir_all(&real_override).unwrap();
        symlink(&real_parent, &sym_parent).unwrap();

        // Intermediate self-loop symlink inside override (`override/sub -> .`) pointing WITHIN
        // boundary must still be rejected even when target uses `sym/...` and boundary is canonical `real/...`.
        symlink(".", real_override.join("sub")).unwrap();
        let canonical_boundary = realpath_nearest_existing(&real_override).unwrap();
        let target_via_sym_and_loop = sym_parent.join("override").join("sub").join("project");
        assert!(
            assert_no_symlink_components(&target_via_sym_and_loop, &canonical_boundary).is_err(),
            "expected intermediate symlink under symlink-parent override to be rejected"
        );

        // Completely outside boundary must fail closed (never silent Ok(())).
        let outside = real_parent.join("outside").join("project");
        assert!(
            assert_no_symlink_components(&outside, &canonical_boundary).is_err(),
            "expected out-of-boundary target to fail closed"
        );

        // Non-existent override beneath symlinked parent is allowed.
        let new_boundary = realpath_nearest_existing(&real_parent.join("fresh")).unwrap();
        let new_target = sym_parent.join("fresh").join("project");
        assert!(
            assert_no_symlink_components(&new_target, &new_boundary).is_ok(),
            "expected fresh non-existent override beneath symlink parent to succeed"
        );

        // F3b: Symlink anchor (`evil_link -> sub`) must be rejected.
        let real_sub = real_override.join("sub_real");
        fs::create_dir_all(&real_sub).unwrap();
        symlink(&real_sub, real_override.join("evil_link")).unwrap();
        let sub_boundary = realpath_nearest_existing(&real_sub).unwrap();
        let via_evil_anchor = sym_parent
            .join("override")
            .join("evil_link")
            .join("project");
        assert!(
            assert_no_symlink_components(&via_evil_anchor, &sub_boundary).is_err(),
            "expected direct symlink anchor to be rejected"
        );

        // F4: ParentDir `..` in raw target must be rejected directly by assert_no_symlink_components,
        // and realpath_nearest_existing must follow POSIX symlink resolution before applying `..`.
        let outside_dir = base.join("outside");
        let outside_nested = outside_dir.join("nested");
        fs::create_dir_all(&outside_nested).unwrap();
        fs::write(outside_dir.join("secret.txt"), "top-secret").unwrap();
        symlink(&outside_nested, real_override.join("escape")).unwrap();
        let traversal_target = real_override.join("escape").join("..").join("secret.txt");
        assert!(
            assert_no_symlink_components(&traversal_target, &canonical_boundary).is_err(),
            "expected raw '..' traversal in target to be rejected"
        );
        assert!(
            read_regular_text_file(
                &traversal_target,
                "secret doc",
                4096,
                Some(&canonical_boundary)
            )
            .is_err(),
            "expected symlink/.. escape outside trusted root to be rejected"
        );

        // R2-4: Direct coverage of realpath_nearest_existing `..` branches (happy path, root,
        // non-directory traversal, and non-existent traversal).
        let sibling_via_parent = real_override.join("..").join("rel-vault");
        let expected_sibling = fs::canonicalize(&real_parent).unwrap().join("rel-vault");
        assert_eq!(
            realpath_nearest_existing(&sibling_via_parent).unwrap(),
            expected_sibling
        );
        assert_eq!(
            realpath_nearest_existing(Path::new("/..")).unwrap(),
            PathBuf::from("/")
        );
        let reg_file = real_override.join("plain.txt");
        fs::write(&reg_file, "ok").unwrap();
        assert!(realpath_nearest_existing(&reg_file.join("..")).is_err());
        assert!(
            realpath_nearest_existing(&real_override.join("does-not-exist").join("..")).is_err()
        );

        let _ = fs::remove_dir_all(&base);
    }
}
