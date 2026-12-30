use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::ResolvedConfig;
use crate::error::SearchError;
use crate::isolation::atomic_write_private;
use crate::query::ProviderName;
use crate::state::{StateFileLock, inspect_tier3_state_readonly, system_now_secs};

pub const LEASE_SCHEMA_VERSION: u32 = 1;
pub const MIN_LEASE_TTL_SECS: u64 = 15;
pub const DEFAULT_LEASE_TTL_SECS: u64 = 300;
pub const MAX_LEASE_TTL_SECS: u64 = 900;
pub const MAX_HOLDER_CHARS: usize = 64;
const MAX_LEASE_FILE_BYTES: u64 = 65_536;
const CLOCK_SKEW_GRACE_SECS: f64 = 60.0;
const LEASE_TTL_EPS_SECS: f64 = 1e-3;
const LEASE_LOCK_FILE: &str = "x_search_lease.lock";
const LEASE_STATE_FILE: &str = "x_search_lease.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseAcquireOptions {
    pub holder: Option<String>,
    pub ttl_secs: u64,
    pub pid: Option<u32>,
    pub config_path: Option<PathBuf>,
    pub json: bool,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseReleaseOptions {
    pub token: String,
    pub config_path: Option<PathBuf>,
    pub json: bool,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseStatusOptions {
    pub config_path: Option<PathBuf>,
    pub json: bool,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseCommand {
    Acquire(LeaseAcquireOptions),
    Release(LeaseReleaseOptions),
    Status(LeaseStatusOptions),
}
impl LeaseCommand {
    #[must_use]
    pub fn config_path(&self) -> Option<&Path> {
        match self {
            Self::Acquire(o) => o.config_path.as_deref(),
            Self::Release(o) => o.config_path.as_deref(),
            Self::Status(o) => o.config_path.as_deref(),
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseAcquireRequest {
    pub holder: String,
    pub ttl_secs: u64,
    pub pid: Option<u32>,
    pub tier3_cooldown_remaining: Option<u64>,
    pub xai_fallback_ready: bool,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LeaseRecord {
    pub version: u32,
    pub token: String,
    pub holder: String,
    pub pid: Option<u32>,
    pub acquired_at: f64,
    pub expires_at: f64,
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PublicLeaseSnapshot {
    pub active: bool,
    pub holder: Option<String>,
    pub pid: Option<u32>,
    pub remaining_secs: Option<u64>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseOutcome {
    Released { holder: String },
    NotHeld,
    AlreadyExpired,
}

fn corrupt(msg: impl Into<String>) -> SearchError {
    SearchError::StateCorrupt(msg.into())
}
fn usage(msg: impl Into<String>) -> SearchError {
    SearchError::Usage(msg.into())
}
fn ok_corrupt(ok: bool, p: &Path, why: &str) -> Result<(), SearchError> {
    ok.then_some(())
        .ok_or_else(|| corrupt(format!("{why}: {}", p.display())))
}
fn ok_use(ok: bool, msg: &str) -> Result<(), SearchError> {
    ok.then_some(()).ok_or_else(|| usage(msg))
}
fn busy(h: String, rem: u64) -> SearchError {
    SearchError::LeaseBusy {
        holder: Some(h),
        remaining_secs: Some(rem),
    }
}
fn valid_pid(pid: u32) -> bool {
    (2..=(i32::MAX as u32)).contains(&pid)
}

pub fn validate_lease_token(raw: &str, flag: &str) -> Result<String, SearchError> {
    let norm = raw.trim().to_ascii_lowercase();
    let ok = norm.len() == 32 && norm.bytes().all(|b| b.is_ascii_hexdigit());
    ok_use(ok, &format!("Invalid {flag}: expected 32-char hex token"))?;
    Ok(norm)
}

pub fn validate_holder_label(raw: &str, flag: &str) -> Result<String, SearchError> {
    let t = raw.trim();
    let ok =
        (1..=MAX_HOLDER_CHARS).contains(&t.chars().count()) && !t.chars().any(char::is_control);
    ok_use(
        ok,
        &format!("Invalid {flag}: expected 1..={MAX_HOLDER_CHARS} non-control chars"),
    )?;
    Ok(t.to_string())
}

pub fn resolve_default_holder(
    explicit: Option<&str>,
    env: &BTreeMap<String, String>,
) -> Result<String, SearchError> {
    if let Some(s) = explicit {
        return validate_holder_label(s, "--holder");
    }
    if let Some(raw) = env.get("ORCA_AGENT_SESSION_ID") {
        let t = raw.trim();
        if !t.is_empty() && !t.chars().any(char::is_control) {
            let s: String = format!("orca:{t}").chars().take(MAX_HOLDER_CHARS).collect();
            return Ok(s.trim_end().to_string());
        }
    }
    Ok("cli".to_string())
}

pub fn validate_ttl_secs(raw: &str) -> Result<u64, SearchError> {
    let msg = format!("Invalid --ttl: expected {MIN_LEASE_TTL_SECS}..={MAX_LEASE_TTL_SECS}");
    let n: u64 = raw.trim().parse().map_err(|_| usage(&msg))?;
    ok_use((MIN_LEASE_TTL_SECS..=MAX_LEASE_TTL_SECS).contains(&n), &msg)?;
    Ok(n)
}

pub fn validate_bound_pid(raw: &str) -> Result<u32, SearchError> {
    let msg = format!("Invalid --pid: expected 2..={}", i32::MAX);
    let n: u32 = raw.trim().parse().map_err(|_| usage(&msg))?;
    ok_use(valid_pid(n), &msg)?;
    Ok(n)
}

#[must_use]
pub fn is_xai_fallback_ready(cfg: &ResolvedConfig) -> bool {
    cfg.provider_order.contains(&ProviderName::Xai) && cfg.xai.enabled && cfg.xai.api_key.is_some()
}

fn validate_clock_now(now: f64) -> Result<f64, SearchError> {
    (now.is_finite() && now >= 0.0)
        .then_some(now)
        .ok_or_else(|| corrupt("Invalid system clock timestamp"))
}

fn generate_lease_token() -> Result<String, SearchError> {
    let fl = libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let mut f = OpenOptions::new()
        .read(true)
        .custom_flags(fl)
        .open("/dev/urandom")
        .map_err(|e| SearchError::Io(format!("open /dev/urandom: {e}")))?;
    let mut bytes = [0u8; 16];
    f.read_exact(&mut bytes)
        .map_err(|e| SearchError::Io(format!("read /dev/urandom: {e}")))?;
    let mut hex = String::with_capacity(32);
    for b in bytes {
        let _ = write!(hex, "{b:02x}");
    }
    Ok(hex)
}

fn interpret_pid_probe(rc: libc::c_int, os_err: Option<i32>) -> bool {
    rc == 0 || os_err != Some(libc::ESRCH)
}

#[must_use]
pub fn is_pid_alive_posix(pid: u32) -> bool {
    if !valid_pid(pid) {
        return false;
    }
    // SAFETY: signal 0 checks process existence without delivering a signal.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    let err = (rc != 0)
        .then(|| std::io::Error::last_os_error().raw_os_error())
        .flatten();
    interpret_pid_probe(rc, err)
}

fn check_kind(p: &Path, expect_dir: bool) -> Result<bool, SearchError> {
    match fs::symlink_metadata(p) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(corrupt(format!("Cannot stat {}: {e}", p.display()))),
        Ok(m) => {
            let ok =
                !m.file_type().is_symlink() && if expect_dir { m.is_dir() } else { m.is_file() };
            ok_corrupt(ok, p, "Invalid lease path")?;
            Ok(true)
        }
    }
}

fn try_lock(sd: &Path, shared: bool) -> Result<StateFileLock, SearchError> {
    let lp = sd.join(LEASE_LOCK_FILE);
    let res = if shared {
        StateFileLock::try_acquire_shared(&lp)?
    } else {
        StateFileLock::try_acquire(&lp)?
    };
    res.ok_or(SearchError::LeaseBusy {
        holder: None,
        remaining_secs: None,
    })
}

fn active_lease<P: Fn(u32) -> bool>(
    sd: &Path,
    now: f64,
    alive: &P,
) -> Result<Option<(LeaseRecord, u64)>, SearchError> {
    Ok(load_lease_unlocked(sd)?.and_then(|r| evaluate_active(&r, now, alive).map(|rem| (r, rem))))
}

fn load_lease_unlocked(sd: &Path) -> Result<Option<LeaseRecord>, SearchError> {
    if !check_kind(sd, true)? {
        return Ok(None);
    }
    let _ = check_kind(&sd.join(LEASE_LOCK_FILE), false)?;
    let p = sd.join(LEASE_STATE_FILE);
    let fl = libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    let mut f = match OpenOptions::new().read(true).custom_flags(fl).open(&p) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(corrupt(format!("Open {}: {e}", p.display()))),
    };
    let m = f
        .metadata()
        .map_err(|e| corrupt(format!("Stat {}: {e}", p.display())))?;
    ok_corrupt(m.is_file(), &p, "Non-regular lease file")?;
    ok_corrupt(
        (m.permissions().mode() & 0o077) == 0,
        &p,
        "Lease file must be 0600",
    )?;
    ok_corrupt(
        m.len() <= MAX_LEASE_FILE_BYTES,
        &p,
        "Lease file exceeds max size",
    )?;
    let mut raw = String::new();
    f.read_to_string(&mut raw)
        .map_err(|e| corrupt(format!("Read {}: {e}", p.display())))?;
    let rec: LeaseRecord = serde_json::from_str(&raw).map_err(|e| {
        let (ln, col) = (e.line(), e.column());
        corrupt(format!(
            "Corrupt JSON in {} (line {ln}, column {col})",
            p.display()
        ))
    })?;
    validate_disk_record(&rec, &p)?;
    Ok(Some(rec))
}

fn validate_disk_record(r: &LeaseRecord, p: &Path) -> Result<(), SearchError> {
    let tok_ok = validate_lease_token(&r.token, "lease.token").is_ok_and(|n| n == r.token);
    let h_ok = validate_holder_label(&r.holder, "lease.holder").is_ok_and(|n| n == r.holder);
    let (span, lo, hi) = (
        r.expires_at - r.acquired_at,
        (MIN_LEASE_TTL_SECS as f64) - LEASE_TTL_EPS_SECS,
        (MAX_LEASE_TTL_SECS as f64) + LEASE_TTL_EPS_SECS,
    );
    let ts_ok = r.acquired_at.is_finite()
        && r.acquired_at >= 0.0
        && r.expires_at.is_finite()
        && span.is_finite()
        && (lo..=hi).contains(&span);
    ok_corrupt(
        r.version == LEASE_SCHEMA_VERSION,
        p,
        "Invalid lease.version",
    )?;
    ok_corrupt(tok_ok, p, "Invalid lease.token")?;
    ok_corrupt(h_ok, p, "Invalid lease.holder")?;
    ok_corrupt(r.pid.is_none_or(valid_pid), p, "Invalid lease.pid")?;
    ok_corrupt(ts_ok, p, "Invalid lease TTL span")
}

fn evaluate_active<P: Fn(u32) -> bool>(r: &LeaseRecord, now: f64, alive: &P) -> Option<u64> {
    let dead = now >= r.expires_at
        || now + CLOCK_SKEW_GRACE_SECS < r.acquired_at
        || r.pid.is_some_and(|p| !alive(p));
    (!dead).then(|| (r.expires_at - now).ceil().max(1.0) as u64)
}

fn save_lease_locked(sd: &Path, r: &LeaseRecord) -> Result<(), SearchError> {
    let body = serde_json::to_string_pretty(r).map_err(|e| corrupt(format!("Serialize: {e}")))?;
    atomic_write_private(&sd.join(LEASE_STATE_FILE), &body)
        .map_err(|e| corrupt(format!("Persist: {e}")))
}

fn remove_lease_locked(sd: &Path) -> Result<(), SearchError> {
    match fs::remove_file(sd.join(LEASE_STATE_FILE)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(corrupt(format!("Remove lease: {e}"))),
    }
}

fn check_access<P: Fn(u32) -> bool>(
    rec: Option<&LeaseRecord>,
    tok: Option<&str>,
    now: f64,
    alive: &P,
) -> Result<(), SearchError> {
    if let Some(a) = rec
        && let Some(rem) = evaluate_active(a, now, alive)
    {
        return if tok == Some(a.token.as_str()) {
            Ok(())
        } else {
            Err(busy(a.holder.clone(), rem))
        };
    }
    if tok.is_some() {
        Err(SearchError::LeaseExpired)
    } else {
        Ok(())
    }
}

pub fn acquire_lease_with<C: Fn() -> f64, P: Fn(u32) -> bool>(
    sd: &Path,
    req: &LeaseAcquireRequest,
    now_fn: C,
    alive: P,
) -> Result<LeaseRecord, SearchError> {
    let holder = validate_holder_label(&req.holder, "--holder")?;
    ok_use(
        holder == req.holder,
        "Invalid --holder: leading/trailing whitespace",
    )?;
    ok_use(
        (MIN_LEASE_TTL_SECS..=MAX_LEASE_TTL_SECS).contains(&req.ttl_secs),
        "Invalid --ttl",
    )?;
    if let Some(rem) = req.tier3_cooldown_remaining
        && !req.xai_fallback_ready
    {
        return Err(SearchError::CircuitBreakerOpen {
            remaining_secs: rem,
        });
    }
    if let Some(p) = req.pid {
        ok_use(valid_pid(p), "Invalid --pid")?;
        ok_use(alive(p), &format!("--pid {p} is not a running process"))?;
    }
    if let Some((cur, rem)) = active_lease(sd, validate_clock_now(now_fn())?, &alive)? {
        return Err(busy(cur.holder, rem));
    }
    let _lock = try_lock(sd, false)?;
    let now = validate_clock_now(now_fn())?;
    if let Some((cur, rem)) = active_lease(sd, now, &alive)? {
        return Err(busy(cur.holder, rem));
    }
    let rec = LeaseRecord {
        version: LEASE_SCHEMA_VERSION,
        token: generate_lease_token()?,
        holder,
        pid: req.pid,
        acquired_at: now,
        expires_at: now + (req.ttl_secs as f64),
    };
    save_lease_locked(sd, &rec)?;
    Ok(rec)
}

pub fn release_lease_with<C: Fn() -> f64, P: Fn(u32) -> bool>(
    sd: &Path,
    token: &str,
    now_fn: C,
    alive: P,
) -> Result<ReleaseOutcome, SearchError> {
    let token = validate_lease_token(token, "--token")?;
    if !check_kind(sd, true)? {
        let _ = validate_clock_now(now_fn())?;
        return Ok(ReleaseOutcome::NotHeld);
    }
    if let Some((cur, rem)) = active_lease(sd, validate_clock_now(now_fn())?, &alive)?
        && cur.token != token
    {
        return Err(busy(cur.holder, rem));
    }
    let _lock = try_lock(sd, false)?;
    let now = validate_clock_now(now_fn())?;
    let Some(cur) = load_lease_unlocked(sd)? else {
        return Ok(ReleaseOutcome::NotHeld);
    };
    let Some(rem) = evaluate_active(&cur, now, &alive) else {
        remove_lease_locked(sd)?;
        return Ok(ReleaseOutcome::AlreadyExpired);
    };
    if cur.token == token {
        remove_lease_locked(sd)?;
        Ok(ReleaseOutcome::Released { holder: cur.holder })
    } else {
        Err(busy(cur.holder, rem))
    }
}

pub fn inspect_lease_readonly_with<C: Fn() -> f64, P: Fn(u32) -> bool>(
    sd: &Path,
    now_fn: C,
    alive: P,
) -> Result<PublicLeaseSnapshot, SearchError> {
    let now = validate_clock_now(now_fn())?;
    if let Some((r, rem)) = active_lease(sd, now, &alive)? {
        return Ok(PublicLeaseSnapshot {
            active: true,
            holder: Some(r.holder),
            pid: r.pid,
            remaining_secs: Some(rem),
        });
    }
    Ok(PublicLeaseSnapshot::default())
}

pub fn inspect_lease_readonly(sd: &Path, now: f64) -> Result<PublicLeaseSnapshot, SearchError> {
    inspect_lease_readonly_with(sd, || now, is_pid_alive_posix)
}

fn verify_inner<C: Fn() -> f64, P: Fn(u32) -> bool>(
    sd: &Path,
    tok: Option<&str>,
    lock: bool,
    now_fn: C,
    alive: P,
) -> Result<(), SearchError> {
    let norm = tok
        .map(|r| validate_lease_token(r, "--lease-token"))
        .transpose()?;
    let _lock = if lock {
        Some(try_lock(sd, true)?)
    } else {
        None
    };
    let now = validate_clock_now(now_fn())?;
    check_access(
        load_lease_unlocked(sd)?.as_ref(),
        norm.as_deref(),
        now,
        &alive,
    )
}

pub fn verify_lease_access_readonly_with<C: Fn() -> f64, P: Fn(u32) -> bool>(
    sd: &Path,
    tok: Option<&str>,
    now_fn: C,
    alive: P,
) -> Result<(), SearchError> {
    verify_inner(sd, tok, false, now_fn, alive)
}

pub fn verify_lease_admission_with<C: Fn() -> f64, P: Fn(u32) -> bool>(
    sd: &Path,
    tok: Option<&str>,
    now_fn: C,
    alive: P,
) -> Result<(), SearchError> {
    verify_inner(sd, tok, true, now_fn, alive)
}

fn cooldown_now(sd: &Path) -> Result<Option<u64>, SearchError> {
    let (s, now) = (inspect_tier3_state_readonly(sd)?, system_now_secs());
    Ok((s.cooldown_until > now).then(|| (s.cooldown_until - now).max(0.0) as u64))
}

fn render(as_json: bool, val: &Value, text: String) -> String {
    if as_json {
        serde_json::to_string_pretty(val).unwrap_or_default() + "\n"
    } else {
        text
    }
}

pub fn run_lease(
    cmd: &LeaseCommand,
    cfg: &ResolvedConfig,
    env: &BTreeMap<String, String>,
) -> Result<String, SearchError> {
    let (sd, now, alive) = (&cfg.state_dir, system_now_secs, is_pid_alive_posix);
    match cmd {
        LeaseCommand::Acquire(o) => {
            let cd = cooldown_now(sd)?;
            let req = LeaseAcquireRequest {
                holder: resolve_default_holder(o.holder.as_deref(), env)?,
                ttl_secs: o.ttl_secs,
                pid: o.pid,
                tier3_cooldown_remaining: cd,
                xai_fallback_ready: is_xai_fallback_ready(cfg),
            };
            let r = acquire_lease_with(sd, &req, now, alive)?;
            let (tok, h, ttl) = (&r.token, &r.holder, o.ttl_secs);
            let j = json!({"ok":true,"action":"acquire","token":tok,"holder":h,"pid":r.pid,"ttl_secs":ttl,"expires_at_epoch_secs":r.expires_at.max(0.0) as u64,"tier3_cooldown_remaining_secs":cd});
            let txt = format!("lease: acquired\ntoken: {tok}\nholder: {h}\nttl_secs: {ttl}\n");
            Ok(render(o.json, &j, txt))
        }
        LeaseCommand::Release(o) => {
            let (rel, st, h) = match release_lease_with(sd, &o.token, now, alive)? {
                ReleaseOutcome::Released { holder } => (true, "released", Some(holder)),
                ReleaseOutcome::NotHeld => (false, "not_held", None),
                ReleaseOutcome::AlreadyExpired => (false, "already_expired", None),
            };
            let j = json!({"ok":true,"action":"release","released":rel,"status":st,"holder":h});
            let txt = match h {
                Some(x) => format!("lease: released (holder={x})\n"),
                None => format!("lease: {st}\n"),
            };
            Ok(render(o.json, &j, txt))
        }
        LeaseCommand::Status(o) => {
            let s = inspect_lease_readonly_with(sd, now, alive)?;
            let cd = cooldown_now(sd)?;
            let j = json!({"ok":true,"action":"status","active":s.active,"holder":s.holder,"pid":s.pid,"remaining_secs":s.remaining_secs,"tier3_cooldown_remaining_secs":cd});
            let mut txt = match (&s.holder, s.remaining_secs) {
                (Some(h), Some(rem)) if s.active => {
                    format!("lease: active (holder={h}, remaining={rem}s)\n")
                }
                _ => "lease: idle\n".into(),
            };
            if let Some(c) = cd {
                let _ = writeln!(txt, "tier3_cooldown_remaining_secs: {c}");
            }
            Ok(render(o.json, &j, txt))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::interpret_pid_probe;
    #[test]
    fn pid_probe_treats_esrch_dead_and_eperm_alive() {
        assert!(interpret_pid_probe(0, None) && !interpret_pid_probe(-1, Some(libc::ESRCH)));
        assert!(interpret_pid_probe(-1, Some(libc::EPERM)) && interpret_pid_probe(-1, None));
    }
}
