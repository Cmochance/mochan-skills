use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

pub const MAX_UNIX_SOCKET_PATH_LEN: usize = 95;
const MAX_PROFILE_INDEX_BYTES: u64 = 262_144;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeEndpoints {
    pub state_dir: PathBuf,
    pub lock_path: PathBuf,
    pub runtime_json_path: PathBuf,
    pub sock_path: PathBuf,
}

pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

pub fn is_clean_absolute_path(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    if path
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .any(|&b| b < 0x20 || b == 0x7f)
    {
        return false;
    }
    !path.components().any(|c| matches!(c, Component::ParentDir))
}

fn env_nonempty_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub fn resolve_orca_user_data_dir(
    explicit: Option<&str>,
    home: &Path,
) -> Result<PathBuf, &'static str> {
    let candidate = if let Some(raw) = explicit.filter(|s| !s.is_empty()) {
        PathBuf::from(raw)
    } else if let Some(env_dir) = env_nonempty_path("ORCA_USER_DATA_PATH") {
        env_dir
    } else if cfg!(target_os = "macos") {
        home.join("Library")
            .join("Application Support")
            .join("orca")
    } else if cfg!(target_os = "windows") {
        env_nonempty_path("APPDATA")
            .unwrap_or_else(|| home.join("AppData").join("Roaming"))
            .join("orca")
    } else {
        env_nonempty_path("XDG_DATA_HOME")
            .unwrap_or_else(|| home.join(".local").join("share"))
            .join("orca")
    };

    if !is_clean_absolute_path(&candidate) {
        return Err("session_state_unavailable");
    }
    Ok(candidate)
}

pub fn resolve_default_state_dir(
    user_data_dir: &Path,
    explicit: Option<&str>,
) -> Result<PathBuf, &'static str> {
    let candidate = if let Some(raw) = explicit.filter(|s| !s.is_empty()) {
        PathBuf::from(raw)
    } else {
        user_data_dir
            .join("plugins-data")
            .join("host-bridge")
            .join("private")
    };
    if !is_clean_absolute_path(&candidate) {
        return Err("bridge_unavailable");
    }
    Ok(candidate)
}

#[cfg(unix)]
pub fn current_euid() -> u32 {
    // SAFETY: `geteuid` is an always-safe POSIX syscall with no preconditions.
    unsafe { libc::geteuid() }
}

pub fn ensure_private_dir(dir: &Path) -> Result<PathBuf, &'static str> {
    if !is_clean_absolute_path(dir) {
        return Err("bridge_unavailable");
    }
    #[cfg(unix)]
    let euid = current_euid();

    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err("bridge_unavailable");
            }
            #[cfg(unix)]
            {
                if meta.uid() != euid {
                    return Err("bridge_unavailable");
                }
                if (meta.mode() & 0o077) != 0 {
                    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                        .map_err(|_| "bridge_unavailable")?;
                }
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            builder.mode(0o700);
            builder.create(dir).map_err(|_| "bridge_unavailable")?;
            #[cfg(unix)]
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                .map_err(|_| "bridge_unavailable")?;
        }
        Err(_) => return Err("bridge_unavailable"),
    }

    let canon = fs::canonicalize(dir).map_err(|_| "bridge_unavailable")?;
    let canon_meta = fs::symlink_metadata(&canon).map_err(|_| "bridge_unavailable")?;
    if canon_meta.file_type().is_symlink() || !canon_meta.is_dir() {
        return Err("bridge_unavailable");
    }
    #[cfg(unix)]
    if canon_meta.uid() != euid || (canon_meta.mode() & 0o077) != 0 {
        return Err("bridge_unavailable");
    }
    Ok(canon)
}

pub fn resolve_bridge_endpoints(state_dir: &Path) -> Result<BridgeEndpoints, &'static str> {
    let canon_state = ensure_private_dir(state_dir)?;
    let lock_path = canon_state.join("bridge-v1.lock");
    let runtime_json_path = canon_state.join("bridge-runtime.json");
    let mut sock_path = canon_state.join("bridge-v1.sock");

    if sock_path.as_os_str().len() > MAX_UNIX_SOCKET_PATH_LEN {
        #[cfg(unix)]
        let euid = current_euid();
        #[cfg(not(unix))]
        let euid = 0u32;

        let tmp_root =
            fs::canonicalize(Path::new("/tmp")).unwrap_or_else(|_| PathBuf::from("/tmp"));
        let short_dir = ensure_private_dir(&tmp_root.join(format!("orca-hb-{euid}")))?;
        let hash = fnv1a64(canon_state.as_os_str().as_encoded_bytes());
        sock_path = short_dir.join(format!("hb-{hash:016x}.sock"));
    }

    if sock_path.as_os_str().len() > MAX_UNIX_SOCKET_PATH_LEN {
        return Err("bridge_unavailable");
    }

    Ok(BridgeEndpoints {
        state_dir: canon_state,
        lock_path,
        runtime_json_path,
        sock_path,
    })
}

pub fn valid_profile_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id != "."
        && id != ".."
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub fn resolve_active_profile_db(user_data_dir: &Path) -> Result<(String, PathBuf), &'static str> {
    let profiles_dir = user_data_dir.join("profiles");
    let profiles_meta =
        fs::symlink_metadata(&profiles_dir).map_err(|_| "session_state_unavailable")?;
    if profiles_meta.file_type().is_symlink() || !profiles_meta.is_dir() {
        return Err("session_state_unavailable");
    }
    let canon_profiles =
        fs::canonicalize(&profiles_dir).map_err(|_| "session_state_unavailable")?;

    let index_path = user_data_dir.join("orca-profile-index.json");
    let candidates: Vec<String> = match fs::symlink_metadata(&index_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink()
                || !meta.is_file()
                || meta.len() > MAX_PROFILE_INDEX_BYTES
            {
                return Err("invalid_profile");
            }
            let raw = fs::read_to_string(&index_path).map_err(|_| "invalid_profile")?;
            let parsed: Value = serde_json::from_str(&raw).map_err(|_| "invalid_profile")?;
            match parsed.get("activeProfileId") {
                Some(Value::Null) | None => {
                    vec!["local-default".to_string(), "default".to_string()]
                }
                Some(Value::String(id)) if valid_profile_id(id) => vec![id.clone()],
                Some(_) => return Err("invalid_profile"),
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            vec!["local-default".to_string(), "default".to_string()]
        }
        Err(_) => return Err("session_state_unavailable"),
    };

    for id in candidates {
        if !valid_profile_id(&id) {
            return Err("invalid_profile");
        }
        let profile_dir = profiles_dir.join(&id);
        let dir_meta = match fs::symlink_metadata(&profile_dir) {
            Ok(m) => m,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err("session_state_unavailable"),
        };
        if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
            return Err("session_state_unavailable");
        }
        let db_path = profile_dir.join("profile-state.db");
        let db_meta = fs::symlink_metadata(&db_path).map_err(|_| "session_state_unavailable")?;
        if db_meta.file_type().is_symlink() || !db_meta.is_file() {
            return Err("session_state_unavailable");
        }
        let canon_dir = fs::canonicalize(&profile_dir).map_err(|_| "session_state_unavailable")?;
        let canon_db = fs::canonicalize(&db_path).map_err(|_| "session_state_unavailable")?;
        let expected_dir = canon_profiles.join(&id);
        if canon_dir != expected_dir
            || canon_dir.parent() != Some(canon_profiles.as_path())
            || canon_db.parent() != Some(canon_dir.as_path())
        {
            return Err("session_state_unavailable");
        }
        check_db_and_sidecars(&canon_db)?;
        return Ok((id, canon_db));
    }

    Err("session_state_unavailable")
}

pub fn check_db_and_sidecars(profile_db: &Path) -> Result<(), &'static str> {
    for ext in ["", "-wal", "-shm", "-journal"] {
        let mut p = profile_db.as_os_str().to_owned();
        p.push(ext);
        match fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() || !m.is_file() => {
                return Err("session_state_unavailable");
            }
            Err(e) if ext.is_empty() || e.kind() != std::io::ErrorKind::NotFound => {
                return Err("session_state_unavailable");
            }
            _ => {}
        }
    }
    Ok(())
}
