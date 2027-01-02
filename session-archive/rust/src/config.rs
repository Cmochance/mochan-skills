use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::fs_guard::{
    open_regular_nofollow, parent_dir_or_cwd, resolve_canonical_with_tail,
    write_private_file_atomic,
};
use crate::model::{ArchiveError, SCHEMA_VERSION};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchBackendConfig {
    pub kind: String,
    #[serde(default = "default_pg_dsn_env")]
    pub pg_dsn_env: String,
}

fn default_pg_dsn_env() -> String {
    "SESSION_ARCHIVE_PG_DSN".to_string()
}

pub const DEFAULT_UPLOAD_BATCH_SIZE: usize = 16;
pub const MAX_UPLOAD_BATCH_SIZE: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveStoreConfig {
    pub kind: String,
    pub archive_dir: String,
    pub local_archive_dir: String,
    #[serde(default = "default_true")]
    pub evict_after_upload: bool,
    #[serde(default = "default_true")]
    pub re_evict_after_restore: bool,
    #[serde(default = "default_upload_timeout_secs")]
    pub upload_timeout_secs: u64,
    #[serde(default = "default_upload_batch_size")]
    pub upload_batch_size: usize,
}

fn default_true() -> bool {
    true
}

fn default_upload_timeout_secs() -> u64 {
    120
}

fn default_upload_batch_size() -> usize {
    DEFAULT_UPLOAD_BATCH_SIZE
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourcesConfig {
    pub orca_db_path: String,
    pub orca_agy_sessions_dir: String,
    pub agy_cli_dir: String,
    pub codex_sessions_dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackagingConfig {
    #[serde(default = "default_true")]
    pub include_media: bool,
    #[serde(default = "default_true")]
    pub include_orca_resume_state: bool,
    #[serde(default = "default_zstd_level")]
    pub zstd_level: i32,
    #[serde(default = "default_max_single_file_mib")]
    pub max_single_file_mib: u64,
    #[serde(default = "default_max_archive_unpacked_mib")]
    pub max_archive_unpacked_mib: u64,
    #[serde(default = "default_max_archive_entries")]
    pub max_archive_entries: usize,
}

impl Default for PackagingConfig {
    fn default() -> Self {
        Self {
            include_media: true,
            include_orca_resume_state: true,
            zstd_level: default_zstd_level(),
            max_single_file_mib: default_max_single_file_mib(),
            max_archive_unpacked_mib: default_max_archive_unpacked_mib(),
            max_archive_entries: default_max_archive_entries(),
        }
    }
}

fn default_zstd_level() -> i32 {
    6
}

fn default_max_single_file_mib() -> u64 {
    256
}

fn default_max_archive_unpacked_mib() -> u64 {
    1024
}

fn default_max_archive_entries() -> usize {
    4096
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PruneConfig {
    #[serde(default = "default_older_than_days")]
    pub default_older_than_days: u64,
    #[serde(default = "default_min_older_than_days")]
    pub min_older_than_days: u64,
}

impl Default for PruneConfig {
    fn default() -> Self {
        Self {
            default_older_than_days: default_older_than_days(),
            min_older_than_days: default_min_older_than_days(),
        }
    }
}

fn default_older_than_days() -> u64 {
    14
}

fn default_min_older_than_days() -> u64 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub schema_version: u32,
    pub index_db_path: String,
    pub staging_dir: String,
    pub restore_root_dir: String,
    pub passphrase_file: String,
    pub search_backend: SearchBackendConfig,
    pub archive_store: ArchiveStoreConfig,
    pub sources: SourcesConfig,
    #[serde(default)]
    pub packaging: PackagingConfig,
    #[serde(default)]
    pub prune: PruneConfig,
}

impl Config {
    pub fn example() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            index_db_path: "~/.local/share/session-archive/index.sqlite".to_string(),
            staging_dir: "~/.local/share/session-archive/staging".to_string(),
            restore_root_dir: "~/.cache/session-archive/restored".to_string(),
            passphrase_file: "~/.config/session-archive/passphrase.local.txt".to_string(),
            search_backend: SearchBackendConfig {
                kind: "sqlite_fts5".to_string(),
                pg_dsn_env: "SESSION_ARCHIVE_PG_DSN".to_string(),
            },
            archive_store: ArchiveStoreConfig {
                kind: "google_drive_stream".to_string(),
                archive_dir:
                    "~/Library/CloudStorage/GoogleDrive-YOUR_ACCOUNT/My Drive/session-archives"
                        .to_string(),
                local_archive_dir: "~/.local/share/session-archive/local-archives".to_string(),
                evict_after_upload: true,
                re_evict_after_restore: true,
                upload_timeout_secs: 120,
                upload_batch_size: DEFAULT_UPLOAD_BATCH_SIZE,
            },
            sources: SourcesConfig {
                orca_db_path: "~/Library/Application Support/orca/agent-session-domain.db"
                    .to_string(),
                orca_agy_sessions_dir: "~/Library/Application Support/orca/agy-sessions"
                    .to_string(),
                agy_cli_dir: "~/.gemini/antigravity-cli".to_string(),
                codex_sessions_dir: "~/.codex/sessions".to_string(),
            },
            packaging: PackagingConfig::default(),
            prune: PruneConfig::default(),
        }
    }

    pub fn validate(&self) -> Result<(), ArchiveError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(ArchiveError::InvalidConfig(format!(
                "unsupported schema_version {} (expected {SCHEMA_VERSION})",
                self.schema_version
            )));
        }
        if !matches!(
            self.search_backend.kind.as_str(),
            "sqlite_fts5" | "pg_hybrid"
        ) {
            return Err(ArchiveError::InvalidConfig(format!(
                "invalid search_backend.kind '{}' (expected sqlite_fts5|pg_hybrid)",
                self.search_backend.kind
            )));
        }
        if !matches!(
            self.archive_store.kind.as_str(),
            "google_drive_stream" | "local"
        ) {
            return Err(ArchiveError::InvalidConfig(format!(
                "invalid archive_store.kind '{}' (expected google_drive_stream|local)",
                self.archive_store.kind
            )));
        }
        if !(1..=19).contains(&self.packaging.zstd_level) {
            return Err(ArchiveError::InvalidConfig(format!(
                "packaging.zstd_level {} out of range 1..=19",
                self.packaging.zstd_level
            )));
        }
        if self.packaging.max_single_file_mib == 0
            || self.packaging.max_archive_unpacked_mib == 0
            || self.packaging.max_archive_entries < 2
        {
            return Err(ArchiveError::InvalidConfig(
                "packaging limits require max_single_file_mib >= 1, max_archive_unpacked_mib >= 1, max_archive_entries >= 2".to_string(),
            ));
        }
        if !(5..=600).contains(&self.archive_store.upload_timeout_secs) {
            return Err(ArchiveError::InvalidConfig(format!(
                "archive_store.upload_timeout_secs {} out of range 5..=600",
                self.archive_store.upload_timeout_secs
            )));
        }
        if !(1..=MAX_UPLOAD_BATCH_SIZE).contains(&self.archive_store.upload_batch_size) {
            return Err(ArchiveError::InvalidConfig(format!(
                "archive_store.upload_batch_size {} out of range 1..={MAX_UPLOAD_BATCH_SIZE}",
                self.archive_store.upload_batch_size
            )));
        }
        if self.prune.min_older_than_days < 1
            || self.prune.default_older_than_days < self.prune.min_older_than_days
        {
            return Err(ArchiveError::InvalidConfig(
                "prune requires default_older_than_days >= min_older_than_days >= 1".to_string(),
            ));
        }

        let archive_dir = self.archive_dir_path()?;
        let local_dir = self.local_archive_dir_path()?;
        if has_dot_final_component(&archive_dir) {
            return Err(ArchiveError::InvalidConfig(format!(
                "archive_store.archive_dir final component must not start with '.': {}",
                archive_dir.display()
            )));
        }
        if paths_overlap(&archive_dir, &local_dir) {
            return Err(ArchiveError::InvalidConfig(
                "archive_store.archive_dir and archive_store.local_archive_dir must not be equal or nested"
                    .to_string(),
            ));
        }
        Ok(())
    }

    pub fn index_db_path(&self) -> Result<PathBuf, ArchiveError> {
        expand_path(&self.index_db_path)
    }
    pub fn staging_dir_path(&self) -> Result<PathBuf, ArchiveError> {
        expand_path(&self.staging_dir)
    }
    pub fn restore_root_path(&self) -> Result<PathBuf, ArchiveError> {
        expand_path(&self.restore_root_dir)
    }
    pub fn passphrase_file_path(&self) -> Result<PathBuf, ArchiveError> {
        expand_path(&self.passphrase_file)
    }
    pub fn archive_dir_path(&self) -> Result<PathBuf, ArchiveError> {
        expand_path(&self.archive_store.archive_dir)
    }
    pub fn local_archive_dir_path(&self) -> Result<PathBuf, ArchiveError> {
        expand_path(&self.archive_store.local_archive_dir)
    }
    pub fn orca_db_path(&self) -> Result<PathBuf, ArchiveError> {
        expand_path(&self.sources.orca_db_path)
    }
    pub fn orca_agy_sessions_dir_path(&self) -> Result<PathBuf, ArchiveError> {
        expand_path(&self.sources.orca_agy_sessions_dir)
    }
    pub fn agy_cli_dir_path(&self) -> Result<PathBuf, ArchiveError> {
        expand_path(&self.sources.agy_cli_dir)
    }
    pub fn codex_sessions_dir_path(&self) -> Result<PathBuf, ArchiveError> {
        expand_path(&self.sources.codex_sessions_dir)
    }
    pub fn lock_file_path(&self) -> Result<PathBuf, ArchiveError> {
        let db = self.index_db_path()?;
        Ok(parent_dir_or_cwd(&db)?.join("archive.lock"))
    }
}

pub fn default_config_path() -> Result<PathBuf, ArchiveError> {
    if let Ok(raw) = std::env::var("SESSION_ARCHIVE_CONFIG") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return expand_path(trimmed);
        }
    }
    expand_path("~/.config/session-archive/config.local.json")
}

pub fn resolve_config_path(override_path: Option<&Path>) -> Result<PathBuf, ArchiveError> {
    match override_path {
        Some(p) => expand_path(&p.to_string_lossy()),
        None => default_config_path(),
    }
}

pub fn load_config(path: &Path) -> Result<Config, ArchiveError> {
    if !path.exists() {
        return Err(ArchiveError::InvalidConfig(format!(
            "config file not found at '{}'; run `session-archive init-config` or pass `--config <path>`",
            path.display()
        )));
    }
    let (mut f, meta) = open_regular_nofollow(path).map_err(|e| {
        ArchiveError::InvalidConfig(format!("cannot open config '{}': {e}", path.display()))
    })?;
    if meta.len() > 256 * 1024 {
        return Err(ArchiveError::InvalidConfig(
            "config file exceeds 256 KiB limit".to_string(),
        ));
    }
    let mut raw = String::new();
    std::io::Read::read_to_string(&mut f, &mut raw)
        .map_err(|e| ArchiveError::InvalidConfig(format!("cannot read config: {e}")))?;
    let cfg: Config = serde_json::from_str(&raw)
        .map_err(|e| ArchiveError::InvalidConfig(format!("invalid config JSON: {e}")))?;
    cfg.validate()?;
    Ok(cfg)
}

pub fn init_config(path: &Path, force: bool) -> Result<(), ArchiveError> {
    if path.symlink_metadata().is_ok() && !force {
        return Err(ArchiveError::SafetyRefused(format!(
            "config already exists at '{}'; pass --force to overwrite",
            path.display()
        )));
    }
    let cfg = Config::example();
    let json =
        serde_json::to_string_pretty(&cfg).map_err(|e| ArchiveError::RuntimeIo(e.to_string()))?;
    write_private_file_atomic(path, format!("{json}\n").as_bytes(), force)
}

pub fn expand_path(raw: &str) -> Result<PathBuf, ArchiveError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ArchiveError::InvalidConfig(
            "empty path in config".to_string(),
        ));
    }
    if trimmed == "~" || trimmed.starts_with("~/") {
        let home = std::env::var("HOME").map_err(|_| {
            ArchiveError::InvalidConfig("HOME environment variable is not set".to_string())
        })?;
        if trimmed == "~" {
            return Ok(PathBuf::from(home));
        }
        return Ok(PathBuf::from(home).join(&trimmed[2..]));
    }
    Ok(PathBuf::from(trimmed))
}

fn has_dot_final_component(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with('.'))
}

pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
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

fn paths_overlap(a: &Path, b: &Path) -> bool {
    let Ok(ca) = resolve_canonical_with_tail(a) else {
        return true;
    };
    let Ok(cb) = resolve_canonical_with_tail(b) else {
        return true;
    };
    ca == cb || ca.starts_with(&cb) || cb.starts_with(&ca)
}
