//! Project-scoped and global instinct storage, deterministic SHA-256 project hashing,
//! confidence merge/decay, promotion, and watermark persistence.
//!
//! Reference: affaan-m/ECC@4adeee6 (skills/continuous-learning-v2/scripts/instinct-cli.py, MIT)

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::{Map, Value, json};

pub const MIN_CONFIDENCE: f64 = 0.30;
pub const MAX_CONFIDENCE: f64 = 0.90;
pub const CONFIRM_DELTA: f64 = 0.05;
pub const CONTRADICT_DELTA: f64 = 0.10;
pub const PROMOTE_MIN_CONFIDENCE: f64 = 0.80;
pub const PROMOTE_MIN_PROJECTS: usize = 2;
pub const MAX_EVIDENCE: usize = 10;
const MAX_STATE_FILE_BYTES: u64 = 16 * 1024 * 1024;
const STATE_REPAIR_HINT: &str = "back up and repair or remove it before retrying";

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq)]
pub struct Instinct {
    pub id: String,
    pub trigger: String,
    pub action: String,
    pub domain: String,
    pub confidence: f64,
    pub scope: String,
    pub source: String,
    pub project_id: Option<String>,
    pub project_name: Option<String>,
    pub observations: u32,
    pub evidence: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl Instinct {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "trigger": self.trigger,
            "action": self.action,
            "domain": self.domain,
            "confidence": round2(self.confidence),
            "scope": self.scope,
            "source": self.source,
            "project_id": self.project_id,
            "project_name": self.project_name,
            "observations": self.observations,
            "evidence": self.evidence,
            "created_at": self.created_at,
            "updated_at": self.updated_at,
        })
    }

    pub fn from_json(v: &Value) -> Result<Self, String> {
        let obj = v.as_object().ok_or("Instinct JSON must be an object.")?;
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .ok_or("Missing instinct id.")?;
        validate_instinct_id(id)?;
        let trigger = req_non_empty(obj, "trigger")?;
        let action = req_non_empty(obj, "action")?;
        let domain = obj
            .get("domain")
            .and_then(Value::as_str)
            .unwrap_or("workflow")
            .trim()
            .to_string();
        let raw_conf = obj
            .get("confidence")
            .and_then(Value::as_f64)
            .unwrap_or(0.50);
        if !raw_conf.is_finite() {
            return Err("Instinct field 'confidence' must be a finite number.".to_string());
        }
        let confidence = raw_conf.clamp(MIN_CONFIDENCE, MAX_CONFIDENCE);
        let scope = match obj
            .get("scope")
            .and_then(Value::as_str)
            .unwrap_or("project")
        {
            "global" => "global".to_string(),
            "project" => "project".to_string(),
            other => {
                return Err(format!(
                    "Invalid instinct scope '{other}': expected 'project' or 'global'."
                ));
            }
        };
        let source = obj
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("imported")
            .to_string();
        let project_id = if scope == "global" {
            None
        } else {
            let pid = obj
                .get("project_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            if let Some(ref p) = pid {
                validate_project_id(p)?;
            }
            pid
        };
        let project_name = if scope == "global" {
            None
        } else {
            obj.get("project_name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
        };
        let observations = obj
            .get("observations")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .max(1) as u32;
        let evidence = obj
            .get("evidence")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .take(MAX_EVIDENCE)
                    .collect()
            })
            .unwrap_or_default();
        let now = now_iso8601_utc();
        let created_at = obj
            .get("created_at")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| now.clone());
        let updated_at = obj
            .get("updated_at")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or(now);

        Ok(Self {
            id: id.to_string(),
            trigger,
            action,
            domain,
            confidence: round2(confidence),
            scope,
            source,
            project_id,
            project_name,
            observations,
            evidence,
            created_at,
            updated_at,
        })
    }
}

fn req_non_empty(obj: &Map<String, Value>, key: &str) -> Result<String, String> {
    let val = obj
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("Instinct field '{key}' must be a non-empty string."))?;
    Ok(val.to_string())
}

pub fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn id_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9._-]{1,127}$").unwrap())
}

fn project_id_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9_-]{3,31}$").unwrap())
}

pub fn validate_project_id(pid: &str) -> Result<(), String> {
    if pid.is_empty()
        || pid.contains('/')
        || pid.contains('\\')
        || pid.contains("..")
        || pid.contains('.')
        || pid == "global"
        || !project_id_regex().is_match(pid)
    {
        return Err(format!(
            "Invalid project_id '{pid}': must match ^[a-z0-9][a-z0-9_-]{{3,31}}$ without path characters."
        ));
    }
    Ok(())
}

pub fn validate_instinct_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.len() > 128
        || id.contains('/')
        || id.contains('\\')
        || id.contains("..")
        || id.starts_with('.')
        || !id_regex().is_match(id)
    {
        return Err(format!(
            "Invalid instinct id '{id}': must match ^[a-z0-9][a-z0-9._-]{{1,127}}$"
        ));
    }
    Ok(())
}

pub fn slugify_id(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 64 {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.len() < 2 {
        format!("instinct-{}", &sha256_hex(raw.as_bytes())[..8])
    } else {
        out
    }
}

/// Pure-Rust FIPS 180-4 SHA-256 (zero external crate dependency).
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
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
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
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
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

    let mut hex = String::with_capacity(64);
    for word in h {
        use std::fmt::Write as _;
        let _ = write!(hex, "{word:08x}");
    }
    hex
}

pub fn now_iso8601_utc() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let total_secs = dur.as_secs() as i64;
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let hh = secs_of_day / 3600;
    let mm = (secs_of_day % 3600) / 60;
    let ss = secs_of_day % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    format!("{year:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

pub fn resolve_data_dir(override_dir: Option<&Path>) -> PathBuf {
    if let Some(p) = override_dir {
        return p.to_path_buf();
    }
    if let Ok(raw) = env::var("AGY_INSTINCTS_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && Path::new(trimmed).is_absolute() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(xdg) = env::var("XDG_DATA_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() && Path::new(trimmed).is_absolute() {
            return PathBuf::from(trimmed).join("agy-instincts");
        }
    }
    let home = env::var("HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    home.join(".local").join("share").join("agy-instincts")
}

pub fn normalize_remote_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    static CRED_RE: OnceLock<Regex> = OnceLock::new();
    static SCHEME_RE: OnceLock<Regex> = OnceLock::new();
    static SCP_RE: OnceLock<Regex> = OnceLock::new();
    let cred_re = CRED_RE.get_or_init(|| Regex::new(r"://[^@]+@").unwrap());
    let scheme_re = SCHEME_RE.get_or_init(|| Regex::new(r"^[A-Za-z][A-Za-z0-9+.-]*://").unwrap());
    let scp_re = SCP_RE.get_or_init(|| Regex::new(r"^[^@/:]+@([^:/]+):").unwrap());

    let is_network =
        !trimmed.starts_with("file://") && (trimmed.contains("://") || scp_re.is_match(trimmed));
    let s = cred_re.replace(trimmed, "://");
    let s = scheme_re.replace(&s, "");
    let s = scp_re.replace(&s, "$1/");
    let mut norm = s.trim_end_matches('/').to_string();
    if let Some(stripped) = norm.strip_suffix(".git") {
        norm = stripped.trim_end_matches('/').to_string();
    }
    if is_network {
        norm.to_lowercase()
    } else {
        norm
    }
}

pub fn project_hash(source: &str) -> String {
    sha256_hex(source.as_bytes())[..12].to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectContext {
    pub id: String,
    pub name: String,
    pub root: String,
    pub remote: String,
}

fn run_git(cwd: &Path, args: &[&str]) -> Option<String> {
    if cwd.as_os_str().is_empty() {
        return None;
    }
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(cwd).args(args);
    for (k, _) in env::vars_os() {
        let bytes = k.as_bytes();
        // Preserve GIT_EXEC_PATH so portable/NixOS git installations keep locating helpers.
        if bytes.starts_with(b"GIT_") && bytes != b"GIT_EXEC_PATH" {
            cmd.env_remove(&k);
        }
    }
    cmd.env("GIT_OPTIONAL_LOCKS", "0");
    let out = cmd.output().ok()?;
    if out.status.success() {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !s.is_empty() {
            return Some(s);
        }
    }
    None
}

pub fn detect_project(cwd: &Path) -> ProjectContext {
    let Some(repo_root) = run_git(cwd, &["rev-parse", "--show-toplevel"]) else {
        return ProjectContext {
            id: "global".to_string(),
            name: "global".to_string(),
            root: String::new(),
            remote: String::new(),
        };
    };
    let clean_root = repo_root.trim_end_matches('/').to_string();
    let name = Path::new(&clean_root)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".to_string());

    let remote_raw =
        run_git(Path::new(&clean_root), &["remote", "get-url", "origin"]).unwrap_or_default();
    let norm_remote = normalize_remote_url(&remote_raw);

    let hash_source = if !norm_remote.is_empty() {
        norm_remote.clone()
    } else {
        // Resolve linked worktree back to main worktree root so all worktrees share project instincts.
        run_git(Path::new(&clean_root), &["worktree", "list", "--porcelain"])
            .and_then(|out| {
                out.lines()
                    .find_map(|l| l.strip_prefix("worktree ").map(|s| s.trim().to_string()))
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| clean_root.clone())
    };

    ProjectContext {
        id: project_hash(&hash_source),
        name,
        root: clean_root,
        remote: norm_remote,
    }
}

fn assert_no_symlink_components_under(root: &Path, path: &Path) -> Result<(), String> {
    if root.as_os_str().is_empty() {
        return Err("Refusing empty data_dir path.".to_string());
    }
    // Strip trailing slashes so `lstat` inspects `root` itself instead of following a symlink.
    let root_norm: PathBuf = root.components().collect();
    let rel = path.strip_prefix(&root_norm).map_err(|_| {
        format!(
            "Refusing state path outside data_dir ({}): {}",
            root_norm.display(),
            path.display()
        )
    })?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => parts.push(part),
            Component::CurDir => continue,
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "Refusing non-normalized state path: {}",
                    path.display()
                ));
            }
        }
    }
    match fs::symlink_metadata(&root_norm) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(format!(
                "Refusing symbolic link data_dir: {}",
                root_norm.display()
            ));
        }
        Ok(meta) if !meta.file_type().is_dir() => {
            return Err(format!(
                "Refusing non-directory data_dir: {}",
                root_norm.display()
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(format!("Failed inspecting {}: {e}", root_norm.display()));
        }
    }
    let mut cur = root_norm;
    for part in parts {
        cur.push(part);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!(
                    "Refusing symbolic link component: {}",
                    cur.display()
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(e) => {
                return Err(format!("Failed inspecting {}: {e}", cur.display()));
            }
        }
    }
    Ok(())
}

fn check_overwrite_target(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(format!("Refusing to overwrite symlink: {}", path.display()))
        }
        Ok(meta) if !meta.file_type().is_file() => Err(format!(
            "Refusing to overwrite non-regular file: {}",
            path.display()
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Failed inspecting {}: {e}", path.display())),
    }
}

fn same_regular_inode(path: &Path, opened: &fs::Metadata) -> bool {
    fs::symlink_metadata(path).is_ok_and(|after| {
        !after.file_type().is_symlink()
            && after.file_type().is_file()
            && after.dev() == opened.dev()
            && after.ino() == opened.ino()
    })
}

fn write_atomic_private_impl(
    trusted_root: Option<&Path>,
    path: &Path,
    content: &[u8],
) -> Result<(), String> {
    if let Some(root) = trusted_root {
        assert_no_symlink_components_under(root, path)?;
    }
    let parent = path.parent().ok_or("Missing parent directory.")?;
    fs::create_dir_all(parent).map_err(|e| format!("Failed creating {}: {e}", parent.display()))?;
    if let Some(root) = trusted_root {
        assert_no_symlink_components_under(root, path)?;
    }
    check_overwrite_target(path)?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".agy-instincts-{}-{seq}.tmp", std::process::id()));
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .map_err(|e| format!("Failed creating temp file: {e}"))?;
    let tmp_meta = f
        .metadata()
        .map_err(|e| format!("Failed inspecting temp file: {e}"))?;
    let cleanup_tmp = |tmp_path: &Path| {
        let root_ok = trusted_root
            .is_none_or(|root| assert_no_symlink_components_under(root, tmp_path).is_ok());
        if root_ok && same_regular_inode(tmp_path, &tmp_meta) {
            let _ = fs::remove_file(tmp_path);
        }
    };
    let res = (|| -> Result<(), String> {
        if let Some(root) = trusted_root {
            assert_no_symlink_components_under(root, &tmp)?;
        }
        if !same_regular_inode(&tmp, &tmp_meta) {
            return Err(format!("Temp file changed before write: {}", tmp.display()));
        }
        let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
        f.write_all(content)
            .map_err(|e| format!("Atomic write failed for {}: {e}", path.display()))?;
        f.sync_all()
            .map_err(|e| format!("Atomic write failed for {}: {e}", path.display()))?;
        drop(f);
        if let Some(root) = trusted_root {
            assert_no_symlink_components_under(root, path)?;
        }
        check_overwrite_target(path)?;
        if !same_regular_inode(&tmp, &tmp_meta) {
            return Err(format!(
                "Temp file changed before rename: {}",
                tmp.display()
            ));
        }
        fs::rename(&tmp, path)
            .map_err(|e| format!("Atomic write failed for {}: {e}", path.display()))?;
        Ok(())
    })();
    if let Err(e) = res {
        cleanup_tmp(&tmp);
        return Err(e);
    }
    Ok(())
}

pub fn write_atomic_private(path: &Path, content: &[u8]) -> Result<(), String> {
    write_atomic_private_impl(None, path, content)
}

pub fn serialize_instinct(inst: &Instinct) -> String {
    let mut fm = vec![
        format!("id: {}", serde_json::to_string(&inst.id).unwrap()),
        format!("trigger: {}", serde_json::to_string(&inst.trigger).unwrap()),
        format!("action: {}", serde_json::to_string(&inst.action).unwrap()),
        format!("domain: {}", serde_json::to_string(&inst.domain).unwrap()),
        format!("confidence: {:.2}", round2(inst.confidence)),
        format!("scope: {}", serde_json::to_string(&inst.scope).unwrap()),
        format!("source: {}", serde_json::to_string(&inst.source).unwrap()),
        format!("observations: {}", inst.observations),
        format!(
            "created_at: {}",
            serde_json::to_string(&inst.created_at).unwrap()
        ),
        format!(
            "updated_at: {}",
            serde_json::to_string(&inst.updated_at).unwrap()
        ),
    ];
    if let Some(ref pid) = inst.project_id {
        fm.push(format!(
            "project_id: {}",
            serde_json::to_string(pid).unwrap()
        ));
    }
    if let Some(ref pname) = inst.project_name {
        fm.push(format!(
            "project_name: {}",
            serde_json::to_string(pname).unwrap()
        ));
    }
    let ev_lines = if inst.evidence.is_empty() {
        "- (none recorded)".to_string()
    } else {
        inst.evidence
            .iter()
            .map(|e| format!("- {e}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "---\n{}\n---\n\n# {}\n\n## Action\n{}\n\n## Evidence\n{}\n",
        fm.join("\n"),
        inst.id,
        inst.action,
        ev_lines
    )
}

pub fn parse_instinct_markdown(source: &str) -> Result<Instinct, String> {
    let rem = source
        .strip_prefix("---\n")
        .or_else(|| source.strip_prefix("---\r\n"))
        .ok_or("Missing YAML frontmatter opening ---")?;
    let mut fm_map: Map<String, Value> = Map::new();
    let mut body_offset = None;
    let mut offset = 0usize;
    for chunk in rem.split_inclusive('\n') {
        offset += chunk.len();
        let line = chunk.trim_end_matches(['\r', '\n']);
        if line == "---" {
            body_offset = Some(offset);
            break;
        }
        if let Some(sep) = line.find(':') {
            let k = line[..sep].trim();
            let raw_v = line[sep + 1..].trim();
            let val = serde_json::from_str::<Value>(raw_v)
                .unwrap_or_else(|_| Value::String(raw_v.trim_matches('"').to_string()));
            fm_map.insert(k.to_string(), val);
        }
    }
    let body = &rem[body_offset.ok_or("Missing closing ---")?..];
    let mut evidence: Vec<String> = Vec::new();
    let mut in_evidence = false;
    for line in body.lines() {
        let t = line.trim();
        if t.starts_with("## ") {
            in_evidence = t.eq_ignore_ascii_case("## evidence");
            continue;
        }
        if in_evidence
            && let Some(item) = t.strip_prefix("- ")
            && item != "(none recorded)"
        {
            evidence.push(item.trim().to_string());
        }
    }
    fm_map.insert(
        "evidence".to_string(),
        Value::Array(evidence.into_iter().map(Value::String).collect()),
    );
    Instinct::from_json(&Value::Object(fm_map))
}

#[derive(Debug, Clone)]
pub struct InstinctStore {
    pub data_dir: PathBuf,
}

impl InstinctStore {
    pub fn new(data_dir: PathBuf) -> Self {
        Self { data_dir }
    }

    pub fn global_dir(&self) -> PathBuf {
        self.data_dir.join("global").join("instincts")
    }

    pub fn project_dir(&self, project_id: &str) -> PathBuf {
        self.data_dir
            .join("projects")
            .join(project_id)
            .join("instincts")
    }

    pub fn watermarks_path(&self) -> PathBuf {
        self.data_dir.join("watermarks.json")
    }

    fn read_optional_state_file(
        &self,
        path: &Path,
        label: &str,
    ) -> Result<Option<Vec<u8>>, String> {
        assert_no_symlink_components_under(&self.data_dir, path)?;
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
                return Err(format!(
                    "Refusing symbolic link for {label}: {}",
                    path.display()
                ));
            }
            Err(e) => {
                return Err(format!("Failed reading {label} {}: {e}", path.display()));
            }
        };
        let meta = file
            .metadata()
            .map_err(|e| format!("Failed inspecting {label} {}: {e}", path.display()))?;
        if !meta.file_type().is_file() {
            return Err(format!(
                "Refusing non-regular {label} {}: expected a regular file.",
                path.display()
            ));
        }
        if !same_regular_inode(path, &meta) {
            return Err(format!(
                "Refusing {label} that changed while opening: {}",
                path.display()
            ));
        }
        assert_no_symlink_components_under(&self.data_dir, path)?;
        if meta.len() > MAX_STATE_FILE_BYTES {
            return Err(format!(
                "{label} {} exceeds {} byte limit ({} bytes).",
                path.display(),
                MAX_STATE_FILE_BYTES,
                meta.len()
            ));
        }
        let mut buf = Vec::with_capacity(meta.len().min(64 * 1024) as usize);
        file.take(MAX_STATE_FILE_BYTES + 1)
            .read_to_end(&mut buf)
            .map_err(|e| format!("Failed reading {label} {}: {e}", path.display()))?;
        if buf.len() as u64 > MAX_STATE_FILE_BYTES {
            return Err(format!(
                "{label} {} exceeds {} byte limit.",
                path.display(),
                MAX_STATE_FILE_BYTES
            ));
        }
        Ok(Some(buf))
    }

    pub fn watermarks_path_for_project(&self, project_id: &str) -> Result<PathBuf, String> {
        if project_id == "global" {
            Ok(self.watermarks_path())
        } else {
            validate_project_id(project_id)?;
            Ok(self
                .data_dir
                .join("projects")
                .join(project_id)
                .join("watermarks.json"))
        }
    }

    pub fn load_watermarks_for(&self, project_id: &str) -> Result<BTreeMap<String, u64>, String> {
        let path = self.watermarks_path_for_project(project_id)?;
        let Some(bytes) = self.read_optional_state_file(&path, "watermarks file")? else {
            return Ok(BTreeMap::new());
        };
        let map: BTreeMap<String, u64> = serde_json::from_slice(&bytes).map_err(|e| {
            format!(
                "Invalid watermarks file {}: {e} ({STATE_REPAIR_HINT})",
                path.display()
            )
        })?;
        if map.contains_key("") {
            return Err(format!(
                "Invalid watermarks file {}: conversation id key must not be empty ({STATE_REPAIR_HINT})",
                path.display()
            ));
        }
        Ok(map)
    }

    pub fn save_watermarks_for(
        &self,
        project_id: &str,
        wm: &BTreeMap<String, u64>,
    ) -> Result<(), String> {
        if wm.contains_key("") {
            return Err("Invalid watermarks: conversation id key must not be empty.".to_string());
        }
        let path = self.watermarks_path_for_project(project_id)?;
        let obj: Map<String, Value> = wm
            .iter()
            .map(|(k, v)| (k.clone(), Value::from(*v)))
            .collect();
        let bytes = serde_json::to_vec_pretty(&Value::Object(obj))
            .map_err(|e| format!("Serialize watermarks failed: {e}"))?;
        write_atomic_private_impl(Some(&self.data_dir), &path, &bytes)
    }

    pub fn registry_path(&self) -> PathBuf {
        self.data_dir.join("projects.json")
    }

    pub fn register_project(&self, ctx: &ProjectContext) -> Result<(), String> {
        if ctx.id == "global" {
            return Ok(());
        }
        validate_project_id(&ctx.id)?;
        let mut reg = self.load_projects_registry()?;
        reg.insert(
            ctx.id.clone(),
            json!({
                "id": ctx.id,
                "name": ctx.name,
                "root": ctx.root,
                "remote": ctx.remote,
                "last_seen": now_iso8601_utc(),
            }),
        );
        let path = self.registry_path();
        let bytes = serde_json::to_vec_pretty(&Value::Object(reg))
            .map_err(|e| format!("Serialize registry failed: {e}"))?;
        write_atomic_private_impl(Some(&self.data_dir), &path, &bytes)
    }

    pub fn load_projects_registry(&self) -> Result<Map<String, Value>, String> {
        let path = self.registry_path();
        let Some(bytes) = self.read_optional_state_file(&path, "projects registry")? else {
            return Ok(Map::new());
        };
        let raw: BTreeMap<String, Map<String, Value>> =
            serde_json::from_slice(&bytes).map_err(|e| {
                format!(
                    "Invalid projects registry {}: {e} ({STATE_REPAIR_HINT})",
                    path.display()
                )
            })?;
        if raw.contains_key("") {
            return Err(format!(
                "Invalid projects registry {}: project id key must not be empty ({STATE_REPAIR_HINT})",
                path.display()
            ));
        }
        Ok(raw
            .into_iter()
            .map(|(k, obj)| (k, Value::Object(obj)))
            .collect())
    }

    fn load_dir(&self, dir: &Path) -> Vec<Instinct> {
        let Ok(rd) = fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in rd.flatten() {
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                continue;
            }
            if p.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            if let Ok(text) = fs::read_to_string(&p)
                && let Ok(inst) = parse_instinct_markdown(&text)
            {
                out.push(inst);
            }
        }
        out.sort_by(|a, b| {
            b.confidence
                .partial_cmp(&a.confidence)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.id.cmp(&b.id))
        });
        out
    }

    pub fn list_global(&self) -> Vec<Instinct> {
        self.load_dir(&self.global_dir())
    }

    pub fn list_project(&self, project_id: &str) -> Vec<Instinct> {
        if project_id == "global" {
            return Vec::new();
        }
        self.load_dir(&self.project_dir(project_id))
    }

    pub fn list_all_projects(&self) -> BTreeMap<String, Vec<Instinct>> {
        let mut map = BTreeMap::new();
        let root = self.data_dir.join("projects");
        let Ok(rd) = fs::read_dir(root) else {
            return map;
        };
        for entry in rd.flatten() {
            if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                let pid = entry.file_name().to_string_lossy().into_owned();
                let insts = self.load_dir(&entry.path().join("instincts"));
                map.insert(pid, insts);
            }
        }
        map
    }

    /// Upsert an instinct: if the same ID already exists in the scope, confirm (+0.05) or
    /// contradict (-0.10) and merge evidence rather than creating duplicates.
    pub fn upsert(
        &self,
        mut incoming: Instinct,
        contradict: bool,
    ) -> Result<(Instinct, bool), String> {
        validate_instinct_id(&incoming.id)?;
        if !incoming.confidence.is_finite() {
            return Err("Instinct confidence must be a finite number.".to_string());
        }
        // Always redact suspected secrets before persistence.
        incoming.trigger = crate::transcript::redact_secrets(&incoming.trigger);
        incoming.action = crate::transcript::redact_secrets(&incoming.action);
        incoming.evidence = incoming
            .evidence
            .into_iter()
            .map(|e| crate::transcript::redact_secrets(&e))
            .collect();

        let dir = if incoming.scope == "global" {
            incoming.project_id = None;
            incoming.project_name = None;
            self.global_dir()
        } else {
            let pid = incoming
                .project_id
                .as_deref()
                .ok_or("Project-scoped instinct requires project_id.")?;
            validate_project_id(pid)?;
            self.project_dir(pid)
        };
        let path = dir.join(format!("{}.md", incoming.id));

        let (merged, created) =
            if let Some(existing_bytes) = self.read_optional_state_file(&path, "instinct file")? {
                let existing_raw = String::from_utf8(existing_bytes)
                    .map_err(|e| format!("Failed decoding {}: {e}", path.display()))?;
                let mut cur = parse_instinct_markdown(&existing_raw)?;
                cur.observations = cur
                    .observations
                    .saturating_add(incoming.observations.max(1));
                let next_conf = if contradict {
                    cur.confidence - CONTRADICT_DELTA
                } else {
                    cur.confidence + CONFIRM_DELTA
                };
                cur.confidence = round2(next_conf.clamp(MIN_CONFIDENCE, MAX_CONFIDENCE));
                if !incoming.action.is_empty() && !contradict {
                    cur.action = incoming.action;
                }
                if !incoming.trigger.is_empty() && !contradict {
                    cur.trigger = incoming.trigger;
                }
                let mut seen: HashSet<String> = cur.evidence.iter().cloned().collect();
                for ev in incoming.evidence {
                    if seen.insert(ev.clone()) && cur.evidence.len() < MAX_EVIDENCE {
                        cur.evidence.push(ev);
                    }
                }
                cur.updated_at = now_iso8601_utc();
                (cur, false)
            } else {
                let mut fresh = incoming;
                fresh.confidence = round2(fresh.confidence.clamp(MIN_CONFIDENCE, MAX_CONFIDENCE));
                (fresh, true)
            };

        let content = serialize_instinct(&merged);
        write_atomic_private_impl(Some(&self.data_dir), &path, content.as_bytes())?;
        Ok((merged, created))
    }

    /// Promote a project-scoped instinct to global scope.
    /// Requires `>= 2` projects & avg confidence `>= 0.80`, unless `force == true`.
    pub fn promote(&self, id: &str, force: bool) -> Result<Instinct, String> {
        validate_instinct_id(id)?;
        let by_proj = self.list_all_projects();
        let mut matches: Vec<(String, Instinct)> = Vec::new();
        for (pid, list) in by_proj {
            if let Some(found) = list.into_iter().find(|i| i.id == id) {
                matches.push((pid, found));
            }
        }
        if matches.is_empty() {
            return Err(format!("Instinct '{id}' not found in any project scope."));
        }
        let avg_conf =
            matches.iter().map(|(_, i)| i.confidence).sum::<f64>() / matches.len() as f64;
        if !force
            && (matches.len() < PROMOTE_MIN_PROJECTS || avg_conf + 1e-9 < PROMOTE_MIN_CONFIDENCE)
        {
            return Err(format!(
                "Instinct '{id}' does not meet auto-promotion threshold (found in {} project(s), avg confidence {:.2}; requires >= {PROMOTE_MIN_PROJECTS} projects and >= {PROMOTE_MIN_CONFIDENCE:.2}, or pass --force).",
                matches.len(),
                avg_conf
            ));
        }

        let base = &matches[0].1;
        let mut combined_ev: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        for (pid, inst) in &matches {
            let tag = format!("project:{pid} (conf {:.2})", inst.confidence);
            if seen.insert(tag.clone()) && combined_ev.len() < MAX_EVIDENCE {
                combined_ev.push(tag);
            }
            for e in &inst.evidence {
                if seen.insert(e.clone()) && combined_ev.len() < MAX_EVIDENCE {
                    combined_ev.push(e.clone());
                }
            }
        }
        let now = now_iso8601_utc();
        let promoted = Instinct {
            id: base.id.clone(),
            trigger: base.trigger.clone(),
            action: base.action.clone(),
            domain: base.domain.clone(),
            confidence: round2(avg_conf.clamp(MIN_CONFIDENCE, MAX_CONFIDENCE)),
            scope: "global".to_string(),
            source: "promoted".to_string(),
            project_id: None,
            project_name: None,
            observations: matches.iter().map(|(_, i)| i.observations).sum(),
            evidence: combined_ev,
            created_at: base.created_at.clone(),
            updated_at: now,
        };
        let (saved, _) = self.upsert(promoted, false)?;
        Ok(saved)
    }
}
