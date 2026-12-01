//! Session state persistence (`scratch/worktree.json`), transcript watermarks,
//! atomic private `0600` writes, and private `/tmp/agy-wt-ctx-<uid>` session hints.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

use crate::config::default_data_dir;
use crate::path_util::{repo_hash, safe_expanduser};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
const MAX_HINT_BYTES: u64 = 64 * 1024;

pub fn current_uid() -> u32 {
    // SAFETY: `getuid` has no preconditions and never fails.
    unsafe { libc::getuid() }
}

/// Validate conversation/session ID is a safe single path segment (`^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$`).
pub fn is_safe_session_id(cid: &str) -> bool {
    let bytes = cid.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Normalize `<appDataDir>/brain/<cid>/artifacts` -> `<appDataDir>/brain/<cid>`.
pub fn normalize_brain_dir(path: &Path) -> PathBuf {
    if path.file_name().is_some_and(|n| n == "artifacts")
        && let Some(parent) = path.parent()
        && parent
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|n| n == "brain")
    {
        return parent.to_path_buf();
    }
    path.to_path_buf()
}

/// Resolve `<appDataDir>/brain/<cid>` from a hook payload (supports camelCase & snake_case).
pub fn brain_dir_from_hook_payload(
    payload: &Map<String, Value>,
    data_dir: Option<&Path>,
) -> Option<PathBuf> {
    let art_conv = ["artifactDirectoryPath", "artifact_directory_path"]
        .into_iter()
        .find_map(|k| {
            let trimmed = payload.get(k).and_then(Value::as_str)?.trim();
            if trimmed.is_empty() || trimmed.contains('\0') {
                return None;
            }
            let art_p = safe_expanduser(trimmed);
            if art_p
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|n| n == "brain")
            {
                return Some(art_p);
            }
            let parent = art_p.parent()?;
            (art_p.file_name().is_some_and(|n| n == "artifacts")
                && parent
                    .parent()
                    .and_then(Path::file_name)
                    .is_some_and(|n| n == "brain"))
            .then(|| parent.to_path_buf())
        });

    let tp_conv = ["transcriptPath", "transcript_path"]
        .into_iter()
        .find_map(|k| {
            let trimmed = payload.get(k).and_then(Value::as_str)?.trim();
            if trimmed.is_empty() || trimmed.contains('\0') {
                return None;
            }
            let tp_p = safe_expanduser(trimmed);
            let logs_dir = tp_p.parent()?;
            let sys_gen = logs_dir.parent()?;
            (logs_dir.file_name().is_some_and(|n| n == "logs")
                && sys_gen
                    .file_name()
                    .is_some_and(|n| n == ".system_generated"))
            .then(|| sys_gen.parent().map(Path::to_path_buf))
            .flatten()
        });

    let cid_conv = ["conversationId", "session_id", "conversation_id"]
        .into_iter()
        .find_map(|k| {
            payload
                .get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .filter(|cid| is_safe_session_id(cid))
        .map(|cid| {
            data_dir
                .map(Path::to_path_buf)
                .unwrap_or_else(default_data_dir)
                .join("brain")
                .join(cid)
        });

    let candidates = [art_conv, tp_conv, cid_conv];
    candidates
        .iter()
        .flatten()
        .find(|p| p.is_dir())
        .or_else(|| candidates.iter().flatten().next())
        .cloned()
}

pub fn state_file_for_brain_dir(brain_dir: &Path) -> PathBuf {
    brain_dir.join("scratch").join("worktree.json")
}

/// Measure byte sizes of `transcript.jsonl` and `transcript_full.jsonl` for exact watermarks.
pub fn read_transcript_offsets(
    brain_dir: Option<&Path>,
    extra_tp: Option<&Path>,
) -> (u64, BTreeMap<String, u64>) {
    let mut offsets = BTreeMap::new();
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(tp) = extra_tp {
        candidates.push(tp.to_path_buf());
    }
    if let Some(bd) = brain_dir {
        let logs_dir = bd.join(".system_generated").join("logs");
        candidates.push(logs_dir.join("transcript.jsonl"));
        candidates.push(logs_dir.join("transcript_full.jsonl"));
    }

    for p in candidates {
        let Some(name) = p.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        if name.is_empty() || offsets.contains_key(&name) {
            continue;
        }
        if let Ok(meta) = fs::metadata(&p) {
            offsets.insert(name, meta.len());
        }
    }

    let mut compat_offset = offsets.get("transcript.jsonl").copied().unwrap_or(0);
    if compat_offset == 0
        && let Some(tp) = extra_tp
        && let Some(name) = tp.file_name().map(|n| n.to_string_lossy().into_owned())
        && let Some(&sz) = offsets.get(&name)
    {
        compat_offset = sz;
    }
    (compat_offset, offsets)
}

/// Read `scratch/worktree.json` distinguishing `NotFound` from corruption/permission errors.
pub fn read_worktree_state_strict(
    state_file: &Path,
) -> (Option<Map<String, Value>>, Option<String>) {
    let raw = match fs::read_to_string(state_file) {
        Ok(s) => s,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return (None, None),
        Err(err) => {
            return (
                None,
                Some(format!(
                    "Unreadable state file {}: {err}",
                    state_file.display()
                )),
            );
        }
    };
    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(err) => {
            return (
                None,
                Some(format!(
                    "Corrupt state file {}: {err}",
                    state_file.display()
                )),
            );
        }
    };
    match parsed {
        Value::Object(map) => (Some(map), None),
        _ => (
            None,
            Some(format!(
                "State file root is not a JSON object: {}",
                state_file.display()
            )),
        ),
    }
}

/// Safely read `scratch/worktree.json` (logs warning to stderr on corruption/unreadable).
pub fn read_worktree_state(state_file: &Path) -> Option<Map<String, Value>> {
    let (state, err) = read_worktree_state_strict(state_file);
    if let Some(msg) = err {
        eprintln!("Warning: {msg}");
    }
    state
}

/// Atomically write text to `dest` with mode `0600`, refusing symlinks, non-regular files,
/// or foreign-owned files.
pub fn atomic_write_private(dest: &Path, content: &str, mode: u32) -> io::Result<()> {
    let Some(parent) = dest.parent() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "destination has no parent",
        ));
    };
    fs::create_dir_all(parent)?;

    match fs::symlink_metadata(dest) {
        Ok(st) => {
            if !st.file_type().is_file() {
                return Err(io::Error::other(format!(
                    "Refusing to overwrite non-regular file: {}",
                    dest.display()
                )));
            }
            if st.uid() != current_uid() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "Refusing to overwrite foreign-owned file: {}",
                        dest.display()
                    ),
                ));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let base_name = dest
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tmp".to_string());
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());

    let mut opened: Option<(File, PathBuf)> = None;
    for attempt in 0..16u64 {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let cand = parent.join(format!(".{base_name}.{pid}.{nanos:x}.{seq}.{attempt}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(mode)
            .open(&cand)
        {
            Ok(file) => {
                opened = Some((file, cand));
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    let Some((mut file, tmp_path)) = opened else {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("Failed to allocate temp file next to {}", dest.display()),
        ));
    };

    let res = (|| -> io::Result<()> {
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.write_all(content.as_bytes())?;
        file.flush()?;
        drop(file);
        fs::rename(&tmp_path, dest)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    res
}

pub fn hint_dir_path() -> PathBuf {
    PathBuf::from(format!("/tmp/agy-wt-ctx-{}", current_uid()))
}

fn ensure_private_hint_dir() -> Option<PathBuf> {
    let d = hint_dir_path();
    if let Err(err) = fs::DirBuilder::new().recursive(true).mode(0o700).create(&d) {
        eprintln!(
            "Warning: failed to prepare agy-wt hint dir {}: {err}",
            d.display()
        );
        return None;
    }
    let st = match fs::symlink_metadata(&d) {
        Ok(m) => m,
        Err(err) => {
            eprintln!(
                "Warning: failed to inspect agy-wt hint dir {}: {err}",
                d.display()
            );
            return None;
        }
    };
    if !st.file_type().is_dir() {
        eprintln!(
            "Warning: agy-wt hint path is not a directory: {}",
            d.display()
        );
        return None;
    }
    if st.uid() != current_uid() {
        eprintln!(
            "Warning: agy-wt hint dir owned by another user: {}",
            d.display()
        );
        return None;
    }
    if (st.permissions().mode() & 0o7777) != 0o700
        && let Err(err) = fs::set_permissions(&d, fs::Permissions::from_mode(0o700))
    {
        eprintln!(
            "Warning: failed to secure agy-wt hint dir {}: {err}",
            d.display()
        );
        return None;
    }
    Some(d)
}

pub fn unix_now_secs_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Write a short-lived private session hint in `/tmp/agy-wt-ctx-<uid>`.
pub fn write_session_hint(main_root: &Path, mut hint: Map<String, Value>) {
    let Some(d) = ensure_private_hint_dir() else {
        return;
    };
    let dest = d.join(format!("{}.json", repo_hash(main_root)));
    hint.insert("ts".to_string(), Value::from(unix_now_secs_f64()));
    let serialized = Value::Object(hint).to_string();
    if let Err(err) = atomic_write_private(&dest, &serialized, 0o600) {
        eprintln!(
            "Warning: failed to write agy-wt session hint {}: {err}",
            dest.display()
        );
    }
}

/// Read a fresh private session hint for `main_root` using `O_NOFOLLOW | O_NONBLOCK` + atomic claim.
pub fn read_session_hint(
    main_root: &Path,
    max_age_sec: f64,
    consume: bool,
) -> Option<Map<String, Value>> {
    let d = hint_dir_path();
    let st_d = fs::symlink_metadata(&d).ok()?;
    if !st_d.file_type().is_dir()
        || st_d.uid() != current_uid()
        || (st_d.permissions().mode() & 0o077) != 0
    {
        return None;
    }

    let src = d.join(format!("{}.json", repo_hash(main_root)));
    let mut claimed_tmp: Option<PathBuf> = None;
    let read_target = if consume {
        let pid = std::process::id();
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = src
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "hint.json".to_string());
        let cand = d.join(format!(".claim.{name}.{pid}.{seq}"));
        fs::rename(&src, &cand).ok()?;
        claimed_tmp = Some(cand.clone());
        cand
    } else {
        src
    };

    let read_result = (|| -> Option<Map<String, Value>> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&read_target)
            .ok()?;
        let st = file.metadata().ok()?;
        if !st.file_type().is_file() || st.uid() != current_uid() {
            return None;
        }
        let mut buf = Vec::new();
        file.take(MAX_HINT_BYTES).read_to_end(&mut buf).ok()?;
        let parsed: Value = serde_json::from_slice(&buf).ok()?;
        let map = parsed.as_object()?.clone();
        let ts = map.get("ts").and_then(Value::as_f64)?;
        if !ts.is_finite() || (unix_now_secs_f64() - ts) > max_age_sec {
            return None;
        }
        Some(map)
    })();

    if let Some(tmp) = claimed_tmp {
        let _ = fs::remove_file(tmp);
    }
    read_result
}

/// Convert Unix days since 1970-01-01 to proleptic Gregorian `(year, month, day)` (Howard Hinnant).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

/// Return current UTC timestamp formatted as `YYYY-MM-DDTHH:MM:SS.ffffff+00:00`.
pub fn utc_now_iso() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let total_secs = dur.as_secs() as i64;
    let micros = dur.subsec_micros();
    let days = total_secs.div_euclid(86_400);
    let sec_of_day = total_secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = sec_of_day / 3600;
    let min = (sec_of_day % 3600) / 60;
    let sec = sec_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{micros:06}+00:00")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmp_root(tag: &str) -> PathBuf {
        let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("wt-core-session-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).expect("mkdir tmp");
        p
    }

    #[test]
    fn brain_dir_prefers_existing_candidate_over_foreign_transcript_path() {
        let root = tmp_root("foreign");
        let data_dir = root.join("agy-data");
        let cid = "conv-foreign-1";
        let real_conv = data_dir.join("brain").join(cid);
        fs::create_dir_all(real_conv.join("scratch")).expect("mkdir");
        let foreign_tp = root
            .join("foreign-data/brain")
            .join(cid)
            .join(".system_generated/logs/transcript.jsonl");

        let payload = json!({
            "session_id": cid,
            "transcript_path": foreign_tp.display().to_string()
        });
        assert_eq!(
            brain_dir_from_hook_payload(payload.as_object().unwrap(), Some(&data_dir)),
            Some(real_conv.clone())
        );

        let artifact = json!({
            "artifactDirectoryPath": real_conv.join("artifacts").display().to_string(),
            "transcript_path": foreign_tp.display().to_string()
        });
        assert_eq!(
            brain_dir_from_hook_payload(artifact.as_object().unwrap(), Some(&data_dir)),
            Some(real_conv.clone())
        );

        let no_cid = json!({ "transcript_path": foreign_tp.display().to_string() });
        assert_eq!(
            brain_dir_from_hook_payload(no_cid.as_object().unwrap(), Some(&data_dir)),
            Some(root.join("foreign-data/brain").join(cid))
        );

        let nothing_exists = json!({ "session_id": "conv-missing" });
        assert_eq!(
            brain_dir_from_hook_payload(nothing_exists.as_object().unwrap(), Some(&data_dir)),
            Some(data_dir.join("brain").join("conv-missing"))
        );

        let _ = fs::remove_dir_all(&root);
    }
}
