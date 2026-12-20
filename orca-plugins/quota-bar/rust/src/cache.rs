use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::model::{
    AgSnapshot, CodexPlanTierCode, CodexSnapshot, E2bDayBucket, E2bInvoiceSummary, E2bSnapshot,
    KiroAccountingMode, KiroSnapshot, PoolWindow, env_nonempty_path, home_dir,
};

const MAX_CACHE_BYTES: u64 = 256 * 1024;
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PersistedWindowV1 {
    pub used_pct: f64,
    pub resets_at_ms: Option<i64>,
}

impl PersistedWindowV1 {
    pub fn from_pool(w: PoolWindow) -> Option<Self> {
        if !w.used_pct.is_finite() {
            return None;
        }
        Some(Self {
            used_pct: w.used_pct.clamp(0.0, 100.0),
            resets_at_ms: w.resets_at_ms,
        })
    }

    pub fn to_pool(&self) -> Option<PoolWindow> {
        if !self.used_pct.is_finite() {
            return None;
        }
        Some(PoolWindow {
            used_pct: self.used_pct.clamp(0.0, 100.0),
            resets_at_ms: self.resets_at_ms,
        })
    }

    fn is_valid(&self) -> bool {
        self.used_pct.is_finite()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PersistedAgCacheV1 {
    pub updated_at_ms: i64,
    pub gemini_5h: Option<PersistedWindowV1>,
    pub gemini_7d: Option<PersistedWindowV1>,
    pub third_party_5h: Option<PersistedWindowV1>,
    pub third_party_7d: Option<PersistedWindowV1>,
}

impl PersistedAgCacheV1 {
    pub fn from_snapshot(snap: &AgSnapshot) -> Self {
        Self {
            updated_at_ms: snap.updated_at_ms,
            gemini_5h: snap.gemini_5h.and_then(PersistedWindowV1::from_pool),
            gemini_7d: snap.gemini_7d.and_then(PersistedWindowV1::from_pool),
            third_party_5h: snap.third_party_5h.and_then(PersistedWindowV1::from_pool),
            third_party_7d: snap.third_party_7d.and_then(PersistedWindowV1::from_pool),
        }
    }

    pub fn to_snapshot(
        &self,
        stale: bool,
        diag: Option<crate::model::ProbeErrorCode>,
    ) -> AgSnapshot {
        AgSnapshot {
            gemini_5h: self.gemini_5h.as_ref().and_then(PersistedWindowV1::to_pool),
            gemini_7d: self.gemini_7d.as_ref().and_then(PersistedWindowV1::to_pool),
            third_party_5h: self
                .third_party_5h
                .as_ref()
                .and_then(PersistedWindowV1::to_pool),
            third_party_7d: self
                .third_party_7d
                .as_ref()
                .and_then(PersistedWindowV1::to_pool),
            updated_at_ms: self.updated_at_ms,
            stale,
            diag,
        }
    }

    fn is_valid(&self) -> bool {
        [
            &self.gemini_5h,
            &self.gemini_7d,
            &self.third_party_5h,
            &self.third_party_7d,
        ]
        .iter()
        .all(|w| w.as_ref().is_none_or(PersistedWindowV1::is_valid))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PersistedCodexCacheV1 {
    pub updated_at_ms: i64,
    pub plan_tier: CodexPlanTierCode,
    pub session_5h: Option<PersistedWindowV1>,
    pub weekly_7d: Option<PersistedWindowV1>,
}

impl PersistedCodexCacheV1 {
    pub fn from_snapshot(snap: &CodexSnapshot) -> Self {
        Self {
            updated_at_ms: snap.updated_at_ms,
            plan_tier: snap.plan_tier,
            session_5h: snap.session_5h.and_then(PersistedWindowV1::from_pool),
            weekly_7d: snap.weekly_7d.and_then(PersistedWindowV1::from_pool),
        }
    }

    pub fn to_snapshot(
        &self,
        stale: bool,
        diag: Option<crate::model::ProbeErrorCode>,
    ) -> CodexSnapshot {
        CodexSnapshot {
            session_5h: self
                .session_5h
                .as_ref()
                .and_then(PersistedWindowV1::to_pool),
            weekly_7d: self.weekly_7d.as_ref().and_then(PersistedWindowV1::to_pool),
            plan_tier: self.plan_tier,
            updated_at_ms: self.updated_at_ms,
            stale,
            diag,
        }
    }

    fn is_valid(&self) -> bool {
        self.session_5h
            .as_ref()
            .is_none_or(PersistedWindowV1::is_valid)
            && self
                .weekly_7d
                .as_ref()
                .is_none_or(PersistedWindowV1::is_valid)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PersistedKiroCacheV1 {
    pub updated_at_ms: i64,
    pub resets_at_ms: Option<i64>,
    pub mode: KiroAccountingMode,
    pub plan_used: f64,
    pub plan_limit: f64,
    pub bonus_used: f64,
    pub bonus_limit: f64,
    pub trial_used: f64,
    pub trial_limit: f64,
    pub addon_used: f64,
    pub addon_limit: f64,
    pub combined_total_known: bool,
}

impl PersistedKiroCacheV1 {
    pub fn from_snapshot(snap: &KiroSnapshot) -> Self {
        Self {
            updated_at_ms: snap.updated_at_ms,
            resets_at_ms: snap.resets_at_ms,
            mode: snap.mode,
            plan_used: snap.plan_used,
            plan_limit: snap.plan_limit,
            bonus_used: snap.bonus_used,
            bonus_limit: snap.bonus_limit,
            trial_used: snap.trial_used,
            trial_limit: snap.trial_limit,
            addon_used: snap.addon_used,
            addon_limit: snap.addon_limit,
            combined_total_known: snap.combined_total_known,
        }
    }

    pub fn to_snapshot(
        &self,
        stale: bool,
        diag: Option<crate::model::ProbeErrorCode>,
    ) -> KiroSnapshot {
        KiroSnapshot {
            mode: self.mode,
            plan_used: self.plan_used,
            plan_limit: self.plan_limit,
            bonus_used: self.bonus_used,
            bonus_limit: self.bonus_limit,
            trial_used: self.trial_used,
            trial_limit: self.trial_limit,
            addon_used: self.addon_used,
            addon_limit: self.addon_limit,
            combined_total_known: self.combined_total_known,
            resets_at_ms: self.resets_at_ms,
            updated_at_ms: self.updated_at_ms,
            stale,
            diag,
        }
    }

    fn is_valid(&self) -> bool {
        [
            self.plan_used,
            self.plan_limit,
            self.bonus_used,
            self.bonus_limit,
            self.trial_used,
            self.trial_limit,
            self.addon_used,
            self.addon_limit,
        ]
        .iter()
        .all(|v| v.is_finite() && *v >= 0.0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PersistedE2bCacheV1 {
    pub scope_tag: u64,
    pub workspace_tag: u64,
    pub updated_at_ms: i64,
    #[serde(default)]
    pub has_project: bool,
    pub credit_state_ok: bool,
    pub remaining_usd: Option<f64>,
    pub ledger_balance_usd: Option<f64>,
    pub total_granted_usd: Option<f64>,
    pub month_to_date_usd: f64,
    pub today_utc_used_usd: f64,
    pub lifetime_used_usd: f64,
    pub lifetime_vcpu_usd: f64,
    pub lifetime_ram_usd: f64,
    pub lifetime_vcpu_secs: f64,
    pub lifetime_ram_gib_secs: f64,
    pub today_sandboxes: u64,
    pub month_sandboxes: u64,
    pub lifetime_sandboxes: u64,
    pub running_sandboxes: Option<u64>,
    pub paused_sandboxes: Option<u64>,
    pub nearest_expires_at_ms: Option<i64>,
    #[serde(default)]
    pub daily_30d: Vec<E2bDayBucket>,
    #[serde(default)]
    pub invoices: Vec<E2bInvoiceSummary>,
}

impl PersistedE2bCacheV1 {
    pub fn from_snapshot(snap: &E2bSnapshot) -> Option<Self> {
        let scope_tag = snap.scope_tag.filter(|&s| s != 0)?;
        if snap.workspace_tag == 0 {
            return None;
        }
        Some(Self {
            scope_tag,
            workspace_tag: snap.workspace_tag,
            updated_at_ms: snap.updated_at_ms,
            has_project: snap.has_project,
            credit_state_ok: snap.credit_state_ok,
            remaining_usd: snap.remaining_usd,
            ledger_balance_usd: snap.ledger_balance_usd,
            total_granted_usd: snap.total_granted_usd,
            month_to_date_usd: snap.month_to_date_usd,
            today_utc_used_usd: snap.today_utc_used_usd,
            lifetime_used_usd: snap.lifetime_used_usd,
            lifetime_vcpu_usd: snap.lifetime_vcpu_usd,
            lifetime_ram_usd: snap.lifetime_ram_usd,
            lifetime_vcpu_secs: snap.lifetime_vcpu_secs,
            lifetime_ram_gib_secs: snap.lifetime_ram_gib_secs,
            today_sandboxes: snap.today_sandboxes,
            month_sandboxes: snap.month_sandboxes,
            lifetime_sandboxes: snap.lifetime_sandboxes,
            running_sandboxes: snap.running_sandboxes,
            paused_sandboxes: snap.paused_sandboxes,
            nearest_expires_at_ms: snap.nearest_expires_at_ms,
            daily_30d: snap.daily_30d.clone(),
            invoices: snap.invoices.clone(),
        })
    }

    pub fn to_snapshot(
        &self,
        stale: bool,
        diag: Option<crate::model::ProbeErrorCode>,
    ) -> E2bSnapshot {
        E2bSnapshot {
            scope_tag: Some(self.scope_tag),
            workspace_tag: self.workspace_tag,
            has_project: self.has_project,
            credit_state_ok: self.credit_state_ok,
            remaining_usd: self.remaining_usd,
            ledger_balance_usd: self.ledger_balance_usd,
            total_granted_usd: self.total_granted_usd,
            month_to_date_usd: self.month_to_date_usd,
            today_utc_used_usd: self.today_utc_used_usd,
            lifetime_used_usd: self.lifetime_used_usd,
            lifetime_vcpu_usd: self.lifetime_vcpu_usd,
            lifetime_ram_usd: self.lifetime_ram_usd,
            lifetime_vcpu_secs: self.lifetime_vcpu_secs,
            lifetime_ram_gib_secs: self.lifetime_ram_gib_secs,
            today_sandboxes: self.today_sandboxes,
            month_sandboxes: self.month_sandboxes,
            lifetime_sandboxes: self.lifetime_sandboxes,
            running_sandboxes: self.running_sandboxes,
            paused_sandboxes: self.paused_sandboxes,
            nearest_expires_at_ms: self.nearest_expires_at_ms,
            daily_30d: self.daily_30d.clone(),
            invoices: self.invoices.clone(),
            updated_at_ms: self.updated_at_ms,
            stale,
            diag,
        }
    }

    fn is_valid(&self) -> bool {
        let non_neg = |v: f64| v.is_finite() && v >= 0.0;
        self.scope_tag != 0
            && self.workspace_tag != 0
            && self.daily_30d.len() <= 35
            && self.invoices.len() <= 24
            && [
                self.remaining_usd,
                self.ledger_balance_usd,
                self.total_granted_usd,
            ]
            .into_iter()
            .flatten()
            .all(f64::is_finite)
            && [
                self.month_to_date_usd,
                self.today_utc_used_usd,
                self.lifetime_used_usd,
                self.lifetime_vcpu_usd,
                self.lifetime_ram_usd,
                self.lifetime_vcpu_secs,
                self.lifetime_ram_gib_secs,
            ]
            .into_iter()
            .all(non_neg)
            && self
                .daily_30d
                .iter()
                .all(|b| non_neg(b.total_usd) && non_neg(b.vcpu_usd) && non_neg(b.ram_usd))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PersistedCacheV1 {
    pub schema_version: u8,
    #[serde(default)]
    pub ag_account_tag: Option<u64>,
    #[serde(default)]
    pub ag_switch_epoch: u64,
    #[serde(default)]
    pub ag_switched_at_ms: i64,
    #[serde(default)]
    pub codex_account_tag: Option<u64>,
    #[serde(default)]
    pub codex_switch_epoch: u64,
    #[serde(default)]
    pub codex_switched_at_ms: i64,
    #[serde(default)]
    pub e2b_scope_tag: Option<u64>,
    #[serde(default)]
    pub e2b_workspace_tag: Option<u64>,
    #[serde(default)]
    pub e2b_switch_epoch: u64,
    pub antigravity: Option<PersistedAgCacheV1>,
    pub codex: Option<PersistedCodexCacheV1>,
    pub kiro: Option<PersistedKiroCacheV1>,
    #[serde(default)]
    pub e2b: Option<PersistedE2bCacheV1>,
}

impl Default for PersistedCacheV1 {
    fn default() -> Self {
        Self {
            schema_version: 1,
            ag_account_tag: None,
            ag_switch_epoch: 0,
            ag_switched_at_ms: 0,
            codex_account_tag: None,
            codex_switch_epoch: 0,
            codex_switched_at_ms: 0,
            e2b_scope_tag: None,
            e2b_workspace_tag: None,
            e2b_switch_epoch: 0,
            antigravity: None,
            codex: None,
            kiro: None,
            e2b: None,
        }
    }
}

pub fn default_cache_path() -> PathBuf {
    let home = home_dir();
    if cfg!(target_os = "macos") {
        home.join("Library")
            .join("Application Support")
            .join("orca")
            .join("plugins-data")
            .join("quota-bar")
            .join("cache-v1.json")
    } else {
        let base = env_nonempty_path("XDG_CACHE_HOME").unwrap_or_else(|| home.join(".cache"));
        base.join("orca-quota-bar").join("cache-v1.json")
    }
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
    if parsed.antigravity.as_ref().is_some_and(|ag| !ag.is_valid()) {
        parsed.antigravity = None;
    }
    if parsed.codex.as_ref().is_some_and(|cx| !cx.is_valid()) {
        parsed.codex = None;
    }
    if parsed.kiro.as_ref().is_some_and(|k| !k.is_valid()) {
        parsed.kiro = None;
    }
    if parsed.e2b.as_ref().is_some_and(|e| !e.is_valid()) {
        parsed.e2b = None;
    }
    Some(parsed)
}

#[cfg(unix)]
fn current_euid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and never fails.
    unsafe { libc::geteuid() }
}

fn ensure_safe_parent_dir(parent: &Path) -> Result<(), String> {
    match fs::symlink_metadata(parent) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err("cache parent path is not a regular directory".to_string());
            }
            #[cfg(unix)]
            {
                let mode = meta.permissions().mode();
                let uid = meta.uid();
                let my_euid = current_euid();
                if uid != my_euid {
                    return Err("cache parent directory is not owned by current user".to_string());
                }
                let group_or_world_writable = (mode & 0o022) != 0;
                let sticky = (mode & 0o1000) != 0;
                if group_or_world_writable && !sticky {
                    return Err(
                        "refusing to write cache in non-sticky group/world-writable directory"
                            .to_string(),
                    );
                }
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let mut builder = DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            builder.mode(0o700);
            builder
                .create(parent)
                .map_err(|e| format!("failed to create cache directory: {e}"))?;
            // Ensure leaf directory itself is 0700 even if umask was stricter/looser on new dir
            #[cfg(unix)]
            {
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
            Ok(())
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

pub fn save_cache(path: &Path, cache: &PersistedCacheV1) -> Result<(), String> {
    save_cache_with_hook(path, cache, |_| Ok(()))
}

pub fn save_cache_with_hook<F>(
    path: &Path,
    cache: &PersistedCacheV1,
    before_rename: F,
) -> Result<(), String>
where
    F: FnOnce(&Path) -> Result<(), String>,
{
    let payload =
        serde_json::to_vec(cache).map_err(|e| format!("failed to serialize cache: {e}"))?;
    atomic_save(path, &payload, before_rename)
}

pub(crate) fn atomic_save<F: FnOnce(&Path) -> Result<(), String>>(
    path: &Path,
    payload: &[u8],
    before_rename: F,
) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Err("cache path has no parent directory".to_string());
    };
    ensure_safe_parent_dir(parent)?;

    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err("refusing to overwrite symlink cache file".to_string());
    }

    let (mut tmp_file, tmp_path) = open_unique_temp_0600(parent)?;

    let write_res = (|| -> Result<(), String> {
        tmp_file
            .write_all(payload)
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

    if let Err(err) = before_rename(&tmp_path) {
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

/// Identity shared with the worker, as lossless decimal fields rather than JS numbers.
#[cfg(unix)]
pub fn cache_file_identity(path: &Path) -> Option<String> {
    let m = fs::symlink_metadata(path).ok()?;
    m.is_file().then(|| {
        format!(
            "{}:{}:{}:{}:{}",
            m.dev(),
            m.ino(),
            m.mtime(),
            m.mtime_nsec(),
            m.size()
        )
    })
}

#[cfg(not(unix))]
pub fn cache_file_identity(_: &Path) -> Option<String> {
    None
}

/// Bound lock acquisition and serialize the complete load / merge / rename sequence.
/// The lock inode is stable across atomic replacements of the data file.
pub fn update_cache_locked<F: FnOnce(&mut PersistedCacheV1)>(
    path: &Path,
    mutate: F,
) -> Result<PersistedCacheV1, String> {
    update_cache_locked_with_id(path, mutate).map(|(cache, _)| cache)
}

/// Only an actual replacement earns a receipt, before another writer can take the lock.
pub fn update_cache_locked_with_id<F: FnOnce(&mut PersistedCacheV1)>(
    path: &Path,
    mutate: F,
) -> Result<(PersistedCacheV1, Option<String>), String> {
    let _guard = lock_cache(path)?;
    let mut latest = load_cache(path).unwrap_or_default();
    let before = latest.clone();
    mutate(&mut latest);
    let write_id = if before != latest {
        save_cache(path, &latest)?;
        cache_file_identity(path)
    } else {
        None
    };
    Ok((latest, write_id))
}

pub(crate) fn lock_cache(path: &Path) -> Result<Option<File>, String> {
    lock_cache_with_timeout(path, 2000)
}

pub(crate) fn lock_cache_with_timeout(path: &Path, wait_ms: u64) -> Result<Option<File>, String> {
    let parent = path.parent().ok_or("cache parent missing")?;
    ensure_safe_parent_dir(parent)?;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        use std::time::{Duration, Instant};
        let mut lock_name = path.as_os_str().to_owned();
        lock_name.push(".lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(lock_name)
            .map_err(|_| "cache lock unavailable")?;
        let meta = file.metadata().map_err(|_| "cannot stat cache lock")?;
        if !meta.is_file()
            || meta.uid() != current_euid()
            || meta.nlink() != 1
            || meta.mode() & 0o077 != 0
        {
            return Err("unsafe cache lock".into());
        }
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        loop {
            // SAFETY: the descriptor stays owned until the merged write completes.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                break;
            }
            let err = io::Error::last_os_error();
            if !matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) || Instant::now() >= deadline
            {
                return Err("cache lock busy".into());
            }
            std::thread::sleep(
                Duration::from_millis(15).min(deadline.saturating_duration_since(Instant::now())),
            );
        }
        Ok(Some(file))
    }
    #[cfg(not(unix))]
    Ok(None)
}

impl PersistedCacheV1 {
    pub fn ag_unbound(&self) -> bool {
        self.ag_account_tag.is_none() && self.ag_switch_epoch > 0
    }

    pub fn codex_unbound(&self) -> bool {
        self.codex_account_tag.is_none() && self.codex_switch_epoch > 0
    }

    pub fn unbind(&mut self, provider: crate::model::ProviderTab, now: i64) {
        self.replace_binding(provider, None, now);
    }

    pub fn switch(&mut self, provider: crate::model::ProviderTab, tag: u64, now: i64) {
        self.replace_binding(provider, Some(tag), now);
    }

    fn replace_binding(&mut self, provider: crate::model::ProviderTab, tag: Option<u64>, now: i64) {
        use crate::model::ProviderTab::*;
        match provider {
            Antigravity => {
                self.antigravity = None;
                self.ag_account_tag = tag;
                self.ag_switch_epoch = self.ag_switch_epoch.wrapping_add(1);
                self.ag_switched_at_ms = now;
            }
            Codex => {
                self.codex = None;
                self.codex_account_tag = tag;
                self.codex_switch_epoch = self.codex_switch_epoch.wrapping_add(1);
                self.codex_switched_at_ms = now;
            }
            Kiro | Models | OpenCode | E2b | Session => {}
        }
    }
}
