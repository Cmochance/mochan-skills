//! Local, passive routing evidence. Only chat.19 is a model identifier, never chat.21.
use crate::{
    cache::{self, PersistedCacheV1},
    format::is_unsafe_display_char,
    http_curl::Clock,
    model::{ProbePaths, hash_account_tag},
    orca_accounts::valid_id,
};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{ErrorKind, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
const MAX_GEN_METADATA_BLOB_BYTES: usize = 32 * 1024 * 1024;
const MAX_MODEL_STATS_CACHE_BYTES: usize = 512 * 1024;
// hash_account_tag("antigravity", "local-cli"); kept aligned by the wire-contract test.
pub const LOCAL_CLI_ACCOUNT_TAG: u64 = 14_940_366_612_590_035_315;

/// FIPS 180-4 SHA-256, first 128 bits as lowercase hex (Orca's per-session slot).
pub fn sha256_hex_32(data: &[u8]) -> String {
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
    let mut padded = data.to_vec();
    padded.push(128);
    padded.resize((padded.len() + 8).next_multiple_of(64) - 8, 0);
    padded.extend_from_slice(&(data.len() as u64).wrapping_mul(8).to_be_bytes());
    for block in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, b) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*b);
        }
        for t in 16..64 {
            let (x, y) = (w[t - 15], w[t - 2]);
            w[t] = w[t - 16]
                .wrapping_add(x.rotate_right(7) ^ x.rotate_right(18) ^ (x >> 3))
                .wrapping_add(w[t - 7])
                .wrapping_add(y.rotate_right(17) ^ y.rotate_right(19) ^ (y >> 10));
        }
        let mut v = h;
        for (k, m) in K.into_iter().zip(w) {
            let [a, b, c, d, e, f, g, z] = v;
            let s = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let t = z
                .wrapping_add(s)
                .wrapping_add((e & f) ^ (!e & g))
                .wrapping_add(k)
                .wrapping_add(m);
            let q = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let u = q.wrapping_add((a & b) ^ (a & c) ^ (b & c));
            v = [t.wrapping_add(u), a, b, c, d.wrapping_add(t), e, f, g];
        }
        for (sum, word) in h.iter_mut().zip(v) {
            *sum = sum.wrapping_add(word);
        }
    }
    format!("{:08x}{:08x}{:08x}{:08x}", h[0], h[1], h[2], h[3])
}

fn varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut n = 0;
    for shift in (0..64).step_by(7) {
        let (&b, rest) = bytes.split_first()?;
        *bytes = rest;
        if shift == 63 && b > 1 {
            return None;
        }
        n |= u64::from(b & 127) << shift;
        if b < 128 {
            return Some(n);
        }
    }
    None
}
// Borrow rather than deserialize prompt, response or any other length-delimited field.
fn next_field<'a>(bytes: &mut &'a [u8]) -> Option<(u64, &'a [u8])> {
    let key = varint(bytes)?;
    if !(8..=u32::MAX as u64).contains(&key) {
        return None;
    }
    let len = match key & 7 {
        0 => {
            varint(bytes)?;
            0
        }
        1 => 8,
        2 => usize::try_from(varint(bytes)?).ok()?,
        5 => 4,
        _ => return None,
    };
    let (v, rest) = bytes.split_at_checked(len)?;
    *bytes = rest;
    Some((key, v))
}
fn safe_model(s: &str) -> Option<&str> {
    let s = s.trim();
    (!s.is_empty() && s.len() <= 128 && !s.chars().any(is_unsafe_display_char)).then_some(s)
}
// A corrupt chat.19 must not smuggle an email, account/session UUID or a local path
// into the display or cache. Route names are not restricted to a fixed allowlist.
fn public_model(s: &str) -> bool {
    !s.contains(['@', '\\'])
        && !["/", "~/", "../", "./"].iter().any(|p| s.starts_with(p))
        && !s.as_bytes().windows(36).any(|w| {
            w.iter().enumerate().all(|(i, b)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    *b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            })
        })
}
pub fn extract_chat_actual_model(mut blob: &[u8]) -> Option<String> {
    if blob.len() > MAX_GEN_METADATA_BLOB_BYTES {
        return None;
    }
    let mut raw = None;
    while !blob.is_empty() {
        let (key, mut chat) = next_field(&mut blob)?;
        if key != 10 {
            continue;
        }
        while !chat.is_empty() {
            let (field, v) = next_field(&mut chat)?;
            if field == 19 * 8 + 2 && !v.is_empty() {
                raw = Some(safe_model(std::str::from_utf8(v).ok()?)?);
            }
        }
    }
    raw.filter(|name| public_model(name)).map(str::to_owned)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRouteInfo {
    pub family: String,
    pub suffix: String,
    pub has_variant_suffix: bool,
    pub badge_label: String,
}
fn parts(raw: &str) -> (String, Option<&str>) {
    const KNOWN: [(&str, &str); 13] = [
        ("gemini-4-neon", "neon"),
        ("gemini-4-carbon", "carbon"),
        ("gemini-4-hydrogen", "hydrogen"),
        ("gemini-4-argon", "argon"),
        ("gemini-helium", "helium"),
        ("gemini-3.8-flash", "3.8-flash"),
        ("gemini-3.5-flash", "3.5-flash"),
        ("gemini-3-flash", "3-flash"),
        ("gemini-pro-orchestrator", "pro-orchestrator"),
        ("gemini-pro-default", "pro-default"),
        ("gemini-flash-worker", "flash-worker"),
        ("claude-opus-5-5", "opus-5-5"),
        ("claude-sonnet-4-5", "sonnet-4-5"),
    ];
    let suffix = |s: &&str| s.starts_with('-') && s.len() > 1;
    if let Some((prefix, name)) = KNOWN
        .into_iter()
        .filter(|(p, _)| raw == *p || raw.strip_prefix(p).filter(suffix).is_some())
        .max_by_key(|(p, _)| p.len())
    {
        return (name.into(), raw.strip_prefix(prefix).filter(suffix));
    }
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|x| x.is_ascii_digit());
    let mut it = raw.splitn(5, '-');
    if let (Some(brand), Some(a), Some(b)) = (it.next(), it.next(), it.next()) {
        if brand == "gemini"
            && a.matches('.').count() <= 1
            && a.split('.').all(digits)
            && !b.is_empty()
        {
            let family = if a == "4" {
                b.into()
            } else {
                format!("{a}-{b}")
            };
            return (family, raw.get(8 + a.len() + b.len()..).filter(suffix));
        }
        if brand == "claude"
            && !a.is_empty()
            && digits(b)
            && let Some(c) = it.next()
            && digits(c)
        {
            let family = format!("{a}-{b}-{c}");
            return (family.clone(), raw.get(7 + family.len()..).filter(suffix));
        }
    }
    if let Some((head, tail)) = raw.rsplit_once('-')
        && !head.is_empty()
        && (1..=12).contains(&tail.len())
        && tail.bytes().all(|c| c.is_ascii_lowercase())
    {
        return (head.into(), raw.get(head.len()..));
    }
    (raw.into(), None)
}
pub fn parse_model_route(raw: &str) -> Option<ModelRouteInfo> {
    let (family, variant) = parts(safe_model(raw)?);
    let tail = variant.unwrap_or("·base");
    let mut badge_label = format!("{family}{tail}");
    if badge_label.chars().count() > 48 {
        // Generic parsing groups by the final segment only. Keep compound endings
        // like "-tiered-high" legible even after a very long, unknown family.
        let tail = match family.rsplit_once('-') {
            Some((head, _))
                if variant.is_some()
                    && head.chars().count() > 47
                    && badge_label[head.len()..].chars().count() < 47 =>
            {
                &badge_label[head.len()..]
            }
            _ => tail,
        };
        let end = tail.chars().count();
        let keep = 47usize.saturating_sub(end);
        badge_label = format!(
            "{}…{}",
            family.chars().take(keep).collect::<String>(),
            tail.chars()
                .skip(end.saturating_sub(47))
                .collect::<String>()
        );
    }
    Some(ModelRouteInfo {
        family,
        suffix: variant.unwrap_or("base").into(),
        has_variant_suffix: variant.is_some(),
        badge_label,
    })
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(tag = "state", content = "tag", rename_all = "snake_case")]
pub enum AgModelSelectionV1 {
    #[default]
    Unknown,
    Unbound,
    Bound(u64),
}
use AgModelSelectionV1::*;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct DbFingerprintV1 {
    db: (u64, u64, i128),
    wal: (u64, u64, i128),
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedDbStatsV1 {
    pub source_slot: Option<String>,
    pub account_tag: u64,
    pub fingerprint: DbFingerprintV1,
    pub last_valid_idx: i64,
    pub incomplete: bool,
    pub last_activity_ns: i128,
    pub latest_model: Option<String>,
    pub counts: BTreeMap<String, u64>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedModelStatsV1 {
    pub schema_version: u8,
    pub updated_at_ms: i64,
    pub selection: AgModelSelectionV1,
    pub selection_epoch: u64,
    pub synced_cache_ag_epoch: u64,
    pub slot_tags: BTreeMap<String, u64>,
    pub dbs: BTreeMap<String, PersistedDbStatsV1>,
}
impl Default for PersistedModelStatsV1 {
    fn default() -> Self {
        Self {
            schema_version: 1,
            updated_at_ms: 0,
            selection: Unknown,
            selection_epoch: 0,
            synced_cache_ag_epoch: 0,
            slot_tags: BTreeMap::new(),
            dbs: BTreeMap::new(),
        }
    }
}
pub struct ModelStatsPaths {
    pub stats: PathBuf,
    domain: PathBuf,
    slots: PathBuf,
    local: Vec<PathBuf>,
}
impl ModelStatsPaths {
    pub fn from_probe_paths(p: &ProbePaths) -> Self {
        let orca = p.orca_usage_readings.parent().unwrap_or(Path::new("."));
        let mut local = vec![];
        if let Some(agy) = p.agy_quota_snapshot.parent().and_then(Path::parent) {
            local.push(agy.join("conversations"));
            if agy.ends_with("antigravity-cli") {
                local.push(agy.with_file_name("antigravity").join("conversations"));
            }
        }
        Self {
            stats: p.cache_file.with_file_name("agy-model-stats-v1.json"),
            domain: orca.join("agent-session-domain.db"),
            slots: orca.join("agy-sessions"),
            local,
        }
    }
}
fn digest(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|c| c.is_ascii_hexdigit())
}
pub fn load_cached_model_stats(paths: &ProbePaths) -> Option<PersistedModelStatsV1> {
    let path = ModelStatsPaths::from_probe_paths(paths).stats;
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let m = f.metadata().ok()?;
    if !m.is_file()
        || m.nlink() != 1
        || m.mode() & 0o077 != 0
        || m.len() > MAX_MODEL_STATS_CACHE_BYTES as u64
    {
        return None;
    }
    let mut bytes = Vec::new();
    f.take(MAX_MODEL_STATS_CACHE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_MODEL_STATS_CACHE_BYTES {
        return None;
    }
    let s: PersistedModelStatsV1 = serde_json::from_slice(&bytes).ok()?;
    (s.schema_version == 1
        && s.slot_tags.keys().all(|k| digest(k))
        && s.dbs.iter().all(|(k, d)| {
            digest(k)
                && d.source_slot.as_deref().is_none_or(digest)
                && d.counts
                    .keys()
                    .all(|name| safe_model(name) == Some(name) && public_model(name))
                && d.latest_model
                    .as_ref()
                    .is_none_or(|name| d.counts.contains_key(name))
        }))
    .then_some(s)
}
fn persist(path: &Path, s: &mut PersistedModelStatsV1) {
    let Ok(mut data) = serde_json::to_vec(s) else {
        return;
    };
    if data.len() > MAX_MODEL_STATS_CACHE_BYTES {
        s.dbs.retain(|_, d| d.incomplete || !d.counts.is_empty());
        let Ok(small) = serde_json::to_vec(s) else {
            return;
        };
        data = small;
    }
    if data.len() <= MAX_MODEL_STATS_CACHE_BYTES {
        let _ = cache::atomic_save(path, &data, |_| Ok(()));
    }
}
fn newer_cache(s: &PersistedModelStatsV1, c: &PersistedCacheV1) -> Option<AgModelSelectionV1> {
    (c.ag_switch_epoch > s.synced_cache_ag_epoch).then(|| c.ag_account_tag.map_or(Unbound, Bound))
}
pub fn resolve_effective_ag_tag(s: &PersistedModelStatsV1, c: &PersistedCacheV1) -> u64 {
    match newer_cache(s, c).unwrap_or(s.selection) {
        Bound(t) => t,
        _ => LOCAL_CLI_ACCOUNT_TAG,
    }
}
fn advance(s: &mut PersistedModelStatsV1, selection: AgModelSelectionV1, epoch: u64) {
    s.selection = selection;
    s.selection_epoch = s.selection_epoch.wrapping_add(1);
    s.synced_cache_ag_epoch = epoch;
}
pub fn record_ag_selection_switch(paths: &ProbePaths, selection: AgModelSelectionV1, epoch: u64) {
    let path = ModelStatsPaths::from_probe_paths(paths).stats;
    let Ok(_guard) = cache::lock_cache(&path) else {
        return;
    };
    let mut s = load_cached_model_stats(paths).unwrap_or_default();
    if epoch > s.synced_cache_ag_epoch {
        advance(&mut s, selection, epoch);
        persist(&path, &mut s);
    }
}

fn file_stamp(m: &fs::Metadata) -> (u64, u64, i128) {
    (
        m.ino(),
        m.len(),
        i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec()),
    )
}
// Check the main file AND SQLite's implicit sidecars before opening either database.
fn fingerprint(path: &Path) -> Option<DbFingerprintV1> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut wal = (0, 0, 0);
    for ext in ["-wal", "-shm", "-journal"] {
        let mut p = path.as_os_str().to_owned();
        p.push(ext);
        match fs::symlink_metadata(p) {
            Ok(m) if !m.is_file() => return None,
            Ok(m) if ext == "-wal" => wal = file_stamp(&m),
            Err(e) if e.kind() != ErrorKind::NotFound => return None,
            _ => {}
        }
    }
    Some(DbFingerprintV1 {
        db: file_stamp(&meta),
        wal,
    })
}
fn readonly(path: &Path) -> rusqlite::Result<Connection> {
    let c = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    c.execute_batch("PRAGMA query_only=ON;")?;
    c.busy_timeout(Duration::from_millis(150))?;
    Ok(c)
}
fn read_slots(path: &Path) -> Option<BTreeMap<String, u64>> {
    fingerprint(path)?;
    let c = readonly(path).ok()?;
    let mut q = c
        .prepare(
            "SELECT session_id, json_extract(record_json,'$.launchedAccount.accountId')
         FROM agent_session_records WHERE json_extract(record_json,'$.provider')='antigravity'",
        )
        .ok()?;
    let mut rows = q.query([]).ok()?;
    let mut map = BTreeMap::new();
    while let Some(row) = rows.next().ok()? {
        let sid = row.get_ref(0).ok()?.as_str().ok()?;
        let id = row.get::<_, Option<String>>(1).ok()?;
        let tag = match id.as_deref() {
            Some(id) if valid_id(id) && !matches!(id, "system" | "default") => {
                hash_account_tag("antigravity", id)
            }
            None => LOCAL_CLI_ACCOUNT_TAG,
            _ => continue,
        };
        map.insert(sha256_hex_32(sid.as_bytes()), tag);
    }
    Some(map)
}
fn entries(dir: &Path, complete: &mut bool) -> Vec<fs::DirEntry> {
    let result = fs::symlink_metadata(dir).and_then(|m| {
        if !m.is_dir() {
            return Err(ErrorKind::InvalidInput.into());
        }
        fs::read_dir(dir)
    });
    match result {
        Ok(items) => items
            .filter_map(|v| v.map_err(|_| *complete = false).ok())
            .collect(),
        Err(e) => {
            if e.kind() != ErrorKind::NotFound {
                *complete = false
            };
            Vec::new()
        }
    }
}
fn scan_db(
    path: &Path,
    d: &mut PersistedDbStatsV1,
    clock: &dyn Clock,
    deadline: Instant,
) -> rusqlite::Result<()> {
    let c = readonly(path)?;
    let max: i64 = c.query_row("SELECT COALESCE(MAX(idx),-1) FROM gen_metadata", [], |r| {
        r.get(0)
    })?;
    if max < d.last_valid_idx {
        d.last_valid_idx = -1;
        d.counts.clear();
        d.latest_model = None;
        d.last_activity_ns = 0;
    }
    let mut q = c.prepare(
        "SELECT idx, CASE WHEN length(data)<=?2 THEN data ELSE NULL END
         FROM gen_metadata WHERE idx>?1 ORDER BY idx ASC",
    )?;
    let mut rows = q.query((d.last_valid_idx, MAX_GEN_METADATA_BLOB_BYTES as i64))?;
    d.incomplete = false;
    let mut n = 0;
    while let Some(row) = rows.next()? {
        if let Ok(blob) = row.get_ref(1)?.as_blob()
            && let Some(raw) = extract_chat_actual_model(blob)
        {
            let window = d.counts.entry(raw.clone()).or_default();
            *window = window.saturating_add(1);
            d.last_valid_idx = row.get(0)?;
            d.latest_model = Some(raw);
            // Approximation only: a historical WAL checkpoint can influence the first scan.
            d.last_activity_ns = d.fingerprint.db.2.max(d.fingerprint.wal.2);
        }
        n += 1;
        if n % 64 == 0 && clock.now_instant() >= deadline {
            d.incomplete = true;
            break;
        }
    }
    Ok(())
}

pub(crate) struct Scan {
    base: PersistedModelStatsV1,
    dbs: BTreeMap<String, PersistedDbStatsV1>,
    slots: Option<BTreeMap<String, u64>>,
}
pub(crate) fn scan_sources(
    paths: &ProbePaths,
    base: PersistedModelStatsV1,
    clock: &dyn Clock,
    deadline: Instant,
) -> Scan {
    let p = ModelStatsPaths::from_probe_paths(paths);
    let slots = read_slots(&p.domain);
    let mut complete = true;
    let mut dirs: Vec<_> = p.local.into_iter().map(|dir| (dir, None)).collect();
    for ent in entries(&p.slots, &mut complete) {
        let name = ent.file_name().to_string_lossy().into_owned();
        if !digest(&name) {
            continue;
        }
        match ent.file_type() {
            Ok(t) if t.is_dir() => dirs.push((ent.path().join("conversations"), Some(name))),
            Err(_) => complete = false,
            _ => {}
        }
    }
    let mut dbs = base.dbs.clone();
    let mut seen = BTreeSet::new();
    let mut interrupted = false;
    let mut started = false;
    'dirs: for (dir, slot) in dirs {
        for file in entries(&dir, &mut complete) {
            let path = file.path();
            if path.extension().is_none_or(|ext| ext != "db") {
                continue;
            }
            let id = sha256_hex_32(path.as_os_str().as_encoded_bytes());
            let Some(fp) = fingerprint(&path) else {
                continue;
            };
            seen.insert(id.clone());
            let old = dbs.get(&id);
            if old.is_some_and(|d| !d.incomplete && d.fingerprint == fp) {
                continue;
            }
            if started && clock.now_instant() >= deadline {
                interrupted = true;
                break 'dirs;
            }
            started = true;
            let mut d = old.cloned().unwrap_or_else(|| PersistedDbStatsV1 {
                source_slot: slot.clone(),
                account_tag: LOCAL_CLI_ACCOUNT_TAG,
                fingerprint: DbFingerprintV1::default(),
                last_valid_idx: -1,
                incomplete: false,
                last_activity_ns: 0,
                latest_model: None,
                counts: BTreeMap::new(),
            });
            d.fingerprint = fp;
            if scan_db(&path, &mut d, clock, deadline).is_err() {
                continue;
            }
            interrupted = d.incomplete;
            dbs.insert(id, d);
            if interrupted {
                break 'dirs;
            }
        }
    }
    if complete && !interrupted {
        dbs.retain(|key, _| seen.contains(key));
    }
    Scan { base, dbs, slots }
}

// Do the expensive reads without holding either write lock. Compare each DB's
// prior watermark under lock so a delayed scan cannot replace a fresher one.
pub(crate) fn commit_scan(
    paths: &ProbePaths,
    scan: Scan,
    initial: &PersistedCacheV1,
    observed: AgModelSelectionV1,
    now: i64,
) -> PersistedModelStatsV1 {
    let path = ModelStatsPaths::from_probe_paths(paths).stats;
    let lock = cache::lock_cache(&path);
    let mut latest = load_cached_model_stats(paths).unwrap_or_default();
    let before = latest.clone();
    let disk = cache::load_cache(&paths.cache_file).unwrap_or_default();
    if let Some(selection) = newer_cache(&latest, &disk) {
        advance(&mut latest, selection, disk.ag_switch_epoch);
    }
    let Scan { base, dbs, slots } = scan;
    if observed != Unknown
        && observed != latest.selection
        && (latest.selection_epoch, latest.selection) == (base.selection_epoch, base.selection)
        && (disk.ag_switch_epoch, disk.ag_account_tag)
            == (initial.ag_switch_epoch, initial.ag_account_tag)
    {
        advance(&mut latest, observed, disk.ag_switch_epoch);
    }
    if latest.slot_tags == base.slot_tags
        && let Some(tags) = slots
    {
        latest.slot_tags = tags;
    }
    latest
        .dbs
        .retain(|id, d| dbs.contains_key(id) || base.dbs.get(id) != Some(d));
    for (k, d) in dbs {
        if latest.dbs.get(&k) == base.dbs.get(&k) {
            latest.dbs.insert(k, d);
        }
    }
    // Record ownership independently of whether SQLite needed to be reopened.
    for d in latest.dbs.values_mut() {
        d.account_tag = d
            .source_slot
            .as_ref()
            .and_then(|slot| latest.slot_tags.get(slot))
            .copied()
            .unwrap_or(LOCAL_CLI_ACCOUNT_TAG);
    }
    if before != latest {
        latest.updated_at_ms = now;
        if lock.is_ok() {
            persist(&path, &mut latest);
        }
    }
    latest
}
pub fn collect_model_stats(
    paths: &ProbePaths,
    clock: &dyn Clock,
    deadline: Instant,
) -> PersistedModelStatsV1 {
    let base = load_cached_model_stats(paths).unwrap_or_default();
    let scan = scan_sources(paths, base, clock, deadline);
    commit_scan(
        paths,
        scan,
        &PersistedCacheV1::default(),
        Unknown,
        clock.now_epoch_ms(),
    )
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SuffixEntrySummary {
    pub raw_model: String,
    pub family: String,
    pub suffix: String,
    pub count: u64,
    pub total_pct: f64,
    pub family_pct: f64,
}
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ScopeModelSummary {
    pub latest_model: Option<String>,
    pub total: u64,
    pub entries: Vec<SuffixEntrySummary>,
    pub incomplete: bool,
}
pub fn summarize_scope(stats: &PersistedModelStatsV1, tag: u64) -> ScopeModelSummary {
    let mut counts = BTreeMap::<String, u64>::new();
    let mut latest = None;
    let mut incomplete = false;
    for (key, d) in &stats.dbs {
        if d.account_tag != tag {
            continue;
        }
        incomplete |= d.incomplete;
        if let Some(model) = &d.latest_model {
            latest = latest.max(Some((d.last_activity_ns, key, model)));
        }
        for (model, count) in &d.counts {
            let sum = counts.entry(model.clone()).or_default();
            *sum = sum.saturating_add(*count);
        }
    }
    let mut families = BTreeMap::<String, u64>::new();
    let mut total = 0u64;
    let mut entries = Vec::new();
    for (raw_model, count) in counts {
        if count == 0 {
            continue;
        }
        let Some(info) = parse_model_route(&raw_model) else {
            continue;
        };
        let family = families.entry(info.family.clone()).or_default();
        *family = family.saturating_add(count);
        total = total.saturating_add(count);
        entries.push(SuffixEntrySummary {
            raw_model,
            family: info.family,
            suffix: info.suffix,
            count,
            total_pct: 0.,
            family_pct: 0.,
        });
    }
    for row in &mut entries {
        row.total_pct = row.count as f64 * 100. / total as f64;
        row.family_pct = row.count as f64 * 100. / families[&row.family] as f64;
    }
    entries.sort_by_key(|r| std::cmp::Reverse(r.count));
    ScopeModelSummary {
        latest_model: latest.map(|(_, _, m)| m.clone()),
        total,
        entries,
        incomplete,
    }
}
