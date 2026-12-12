use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::matcher::normalize_name;
use crate::model::{
    LinearProjectSummaryV1, MilestoneOptionV1, ProjectBindingTargetV1, RawLinearIssueV1,
    env_nonempty_path, home_dir,
};

pub const CATALOG_TTL_MS: i64 = 600_000;
const MAX_CACHE_BYTES: u64 = 4 * 1024 * 1024;
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedCatalogEntryV1 {
    pub fetched_at_ms: i64,
    pub viewer_id: Option<String>,
    pub viewer_display_name: Option<String>,
    pub organization_id: String,
    pub organization_name: Option<String>,
    pub projects: Vec<LinearProjectSummaryV1>,
    pub projects_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedProjectIssuesV1 {
    pub fetched_at_ms: i64,
    pub organization_id: String,
    pub project: LinearProjectSummaryV1,
    pub issues: Vec<RawLinearIssueV1>,
    pub issues_truncated: bool,
    pub milestones: Vec<MilestoneOptionV1>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedCacheV1 {
    pub schema_version: u32,
    pub catalogs: BTreeMap<String, CachedCatalogEntryV1>,
    pub snapshots: BTreeMap<String, CachedProjectIssuesV1>,
}

impl Default for PersistedCacheV1 {
    fn default() -> Self {
        Self {
            schema_version: 1,
            catalogs: BTreeMap::new(),
            snapshots: BTreeMap::new(),
        }
    }
}

/// Rule 1A: ONLY Mode B GraphQL partitions may be persisted to or read from disk.
pub fn is_persistable_source_kind(source_kind: &str) -> bool {
    matches!(source_kind, "graphql_secret" | "graphql_linear_idx")
}

fn is_valid_key_segment(seg: &str) -> bool {
    !seg.is_empty() && !seg.contains(':') && !seg.bytes().any(|b| b <= 0x1F || b == 0x7F)
}

pub fn catalog_partition_key(source_kind: &str, auth_fingerprint: &str) -> Option<String> {
    if !is_persistable_source_kind(source_kind) || !is_valid_key_segment(auth_fingerprint) {
        return None;
    }
    Some(format!("{source_kind}:{auth_fingerprint}"))
}

pub fn snapshot_partition_key(
    source_kind: &str,
    auth_fingerprint: &str,
    organization_id: &str,
    project_id: &str,
) -> Option<String> {
    if !is_persistable_source_kind(source_kind)
        || !is_valid_key_segment(auth_fingerprint)
        || !is_valid_key_segment(organization_id)
        || !is_valid_key_segment(project_id)
    {
        return None;
    }
    Some(format!(
        "{source_kind}:{auth_fingerprint}:{organization_id}:{project_id}"
    ))
}

pub fn default_cache_path() -> PathBuf {
    if let Some(custom) = env_nonempty_path("LINEAR_ISSUES_CACHE_PATH") {
        return custom;
    }
    let home = home_dir();
    if cfg!(target_os = "macos") {
        home.join("Library")
            .join("Application Support")
            .join("orca")
            .join("plugins-data")
            .join("linear-issues")
            .join("cache-v1.json")
    } else {
        let base = env_nonempty_path("XDG_CACHE_HOME").unwrap_or_else(|| home.join(".cache"));
        base.join("orca-linear-issues").join("cache-v1.json")
    }
}

#[cfg(unix)]
fn current_euid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and never fails.
    unsafe { libc::geteuid() }
}

fn check_existing_parent_safe(parent: &Path) -> Result<(), String> {
    let meta =
        fs::symlink_metadata(parent).map_err(|e| format!("cannot stat cache parent dir: {e}"))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err("cache parent path is not a regular directory".to_string());
    }
    #[cfg(unix)]
    {
        let mode = meta.permissions().mode();
        let uid = meta.uid();
        if uid != current_euid() {
            return Err("cache parent directory is not owned by current user".to_string());
        }
        let group_or_world_writable = (mode & 0o022) != 0;
        let sticky = (mode & 0o1000) != 0;
        if group_or_world_writable && !sticky {
            return Err(
                "refusing to write cache in non-sticky group/world-writable directory".to_string(),
            );
        }
    }
    Ok(())
}

pub fn is_safe_parent_dir(parent: &Path) -> bool {
    match fs::symlink_metadata(parent) {
        Ok(_) => check_existing_parent_safe(parent).is_ok(),
        Err(err) if err.kind() == io::ErrorKind::NotFound => parent
            .ancestors()
            .skip(1)
            .find(|a| a.exists())
            .is_some_and(|a| check_existing_parent_safe(a).is_ok()),
        Err(_) => false,
    }
}

fn ensure_safe_parent_dir(parent: &Path) -> Result<(), String> {
    match fs::symlink_metadata(parent) {
        Ok(_) => check_existing_parent_safe(parent),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let mut builder = DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            builder.mode(0o700);
            builder
                .create(parent)
                .map_err(|e| format!("failed to create cache directory: {e}"))?;
            #[cfg(unix)]
            {
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
            check_existing_parent_safe(parent)
        }
        Err(err) => Err(format!("cannot stat cache parent directory: {err}")),
    }
}

fn open_unique_temp_0600(parent: &Path) -> Result<(File, PathBuf), String> {
    let pid = std::process::id();
    for _ in 0..16 {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let tmp_path = parent.join(format!(".cache-v1.{pid}.{seq}.{nanos}.tmp"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        match opts.open(&tmp_path) {
            Ok(file) => return Ok((file, tmp_path)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(format!("failed to create cache temp file: {err}")),
        }
    }
    Err("exhausted attempts creating unique temp cache file".to_string())
}

pub fn load_cache(path: &Path) -> Option<PersistedCacheV1> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_CACHE_BYTES {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    let mut parsed: PersistedCacheV1 = serde_json::from_slice(&bytes).ok()?;
    if parsed.schema_version != 1 {
        return None;
    }
    // Enforce Rule 1A on load as well: drop any non-GraphQL partition keys.
    parsed
        .catalogs
        .retain(|k, _| k.starts_with("graphql_secret:") || k.starts_with("graphql_linear_idx:"));
    parsed
        .snapshots
        .retain(|k, _| k.starts_with("graphql_secret:") || k.starts_with("graphql_linear_idx:"));
    Some(parsed)
}

pub fn save_cache(path: &Path, cache: &PersistedCacheV1) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Err("cache path has no parent directory".to_string());
    };
    ensure_safe_parent_dir(parent)?;

    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err("refusing to overwrite symlink cache file".to_string());
    }

    // Double-check invariant: never persist any non-GraphQL partition.
    for key in cache.catalogs.keys().chain(cache.snapshots.keys()) {
        if !key.starts_with("graphql_secret:") && !key.starts_with("graphql_linear_idx:") {
            return Err("refusing to persist non-GraphQL cache partition".to_string());
        }
    }

    let payload =
        serde_json::to_vec(cache).map_err(|e| format!("failed to serialize cache: {e}"))?;
    if payload.len() as u64 > MAX_CACHE_BYTES {
        return Err("cache payload exceeds maximum allowed size".to_string());
    }

    let (mut tmp_file, tmp_path) = open_unique_temp_0600(parent)?;
    let write_res = (|| -> Result<(), String> {
        tmp_file
            .write_all(&payload)
            .map_err(|e| format!("failed to write cache temp file: {e}"))?;
        tmp_file
            .sync_all()
            .map_err(|e| format!("failed to sync cache temp file: {e}"))?;
        Ok(())
    })();
    drop(tmp_file);

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed to atomically replace cache file: {err}"));
    }

    #[cfg(unix)]
    {
        let _ = File::open(parent).and_then(|d| d.sync_all());
    }

    Ok(())
}

pub fn put_catalog(
    cache: &mut PersistedCacheV1,
    source_kind: &str,
    auth_fingerprint: &str,
    entry: CachedCatalogEntryV1,
) -> Result<(), String> {
    let key = catalog_partition_key(source_kind, auth_fingerprint)
        .ok_or_else(|| "refusing to cache non-GraphQL catalog partition".to_string())?;
    cache.catalogs.insert(key, entry);
    Ok(())
}

pub fn get_catalog<'a>(
    cache: &'a PersistedCacheV1,
    source_kind: &str,
    auth_fingerprint: &str,
) -> Option<&'a CachedCatalogEntryV1> {
    let key = catalog_partition_key(source_kind, auth_fingerprint)?;
    cache.catalogs.get(&key)
}

pub fn put_snapshot(
    cache: &mut PersistedCacheV1,
    source_kind: &str,
    auth_fingerprint: &str,
    organization_id: &str,
    project_id: &str,
    entry: CachedProjectIssuesV1,
) -> Result<(), String> {
    let key = snapshot_partition_key(source_kind, auth_fingerprint, organization_id, project_id)
        .ok_or_else(|| "refusing to cache non-GraphQL snapshot partition".to_string())?;
    cache.snapshots.insert(key, entry);
    Ok(())
}

pub fn get_snapshot<'a>(
    cache: &'a PersistedCacheV1,
    source_kind: &str,
    auth_fingerprint: &str,
    organization_id: &str,
    project_id: &str,
) -> Option<&'a CachedProjectIssuesV1> {
    let key = snapshot_partition_key(source_kind, auth_fingerprint, organization_id, project_id)?;
    cache.snapshots.get(&key)
}

/// Rule 1A offline lookup: ONLY matches entries whose key starts with `{source_kind}:{auth_fingerprint}:`.
pub fn find_offline_snapshot<'a>(
    cache: &'a PersistedCacheV1,
    source_kind: &str,
    auth_fingerprint: &str,
    binding: Option<&ProjectBindingTargetV1>,
    candidate_names: &[String],
) -> Option<&'a CachedProjectIssuesV1> {
    if !is_persistable_source_kind(source_kind) || !is_valid_key_segment(auth_fingerprint) {
        return None;
    }
    let prefix = format!("{source_kind}:{auth_fingerprint}:");
    let scoped: Vec<&CachedProjectIssuesV1> = cache
        .snapshots
        .iter()
        .filter(|(k, _)| k.starts_with(&prefix))
        .map(|(_, v)| v)
        .collect();

    if let Some(target) = binding {
        return scoped
            .into_iter()
            .filter(|entry| {
                entry.project.id == target.project_id
                    && target
                        .workspace_id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .is_none_or(|ws| {
                            entry.organization_id == ws
                                || entry.project.workspace_id.as_deref() == Some(ws)
                        })
            })
            .max_by_key(|e| e.fetched_at_ms);
    }

    let normalized_candidates: Vec<String> = candidate_names
        .iter()
        .map(|s| normalize_name(s))
        .filter(|s| !s.is_empty())
        .collect();

    if normalized_candidates.is_empty() {
        return None;
    }

    scoped
        .into_iter()
        .filter(|entry| {
            let norm = normalize_name(&entry.project.name);
            normalized_candidates.iter().any(|c| c == &norm)
        })
        .max_by_key(|e| e.fetched_at_ms)
}
