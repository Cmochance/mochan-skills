//! Filesystem safety, XML rendering, WatchPaths computation, and layered directory-chain
//! ownership verification for macOS `launchd` LaunchAgent plists.

#![cfg(unix)]

use crate::cli_paths::validate_orca_bin_value;
use crate::config::{ProbeRequest, load_effective_config_readonly, validate_clean_abs_path};
use crate::hash::sha256_hex;
use crate::launchd::LaunchdConfig;
use crate::path_guard::{VerifiedDir, cstr_from_bytes, last_errno, write_temp_file_in_dir};
use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

const MAX_PLIST_BYTES: usize = 256 * 1024;
const THROTTLE_INTERVAL_SECS: u32 = 5;
const START_INTERVAL_SECS: u32 = 120;

pub(crate) enum ExistingPlist {
    Absent,
    Managed { bytes: Vec<u8>, text: String },
}

pub(crate) fn current_euid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and never fails.
    unsafe { libc::geteuid() }
}

fn fstat_fd(fd: RawFd) -> Result<libc::stat, i32> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `st` points to writable `libc::stat` storage.
    if unsafe { libc::fstat(fd, st.as_mut_ptr()) } != 0 {
        return Err(last_errno());
    }
    // SAFETY: `fstat` succeeded.
    Ok(unsafe { st.assume_init() })
}

fn open_dir_step(parent_fd: RawFd, name: &CString) -> Result<OwnedFd, i32> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `parent_fd` is an open directory fd and `name` is NUL-terminated.
    let fd = unsafe { libc::openat(parent_fd, name.as_ptr(), flags) };
    if fd < 0 {
        return Err(last_errno());
    }
    // SAFETY: `fd >= 0` is a freshly opened owned fd.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Validates a single-segment ASCII `[A-Za-z0-9.-]+` LaunchAgent label (no `/`, `..`, spaces, or controls).
pub fn validate_launchd_label(label: &str) -> Result<(), &'static str> {
    if label.is_empty()
        || label.len() > 128
        || label == "."
        || label.contains("..")
        || !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return Err("invalid_launchd_label");
    }
    Ok(())
}

/// Strictly validates XML 1.0 characters and escapes `&`, `<`, `>`, `"`, `'`.
pub fn escape_xml_strict(raw: &str) -> Result<String, &'static str> {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let cp = ch as u32;
        if (cp < 0x20 && !matches!(ch, '\t' | '\n' | '\r')) || cp == 0x7f {
            return Err("invalid_xml_char");
        }
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    Ok(out)
}

/// Computes canonical sorted `WatchPaths` and its SHA-256 hash using strictly read-only config loading.
pub fn compute_watch_paths_and_hash(
    req: &ProbeRequest,
    home_dir: &Path,
    state_dir: &Path,
) -> Result<(Vec<String>, String), (&'static str, String)> {
    let (eff, cfg_path, _) = load_effective_config_readonly(req, None, home_dir, state_dir)?;
    let mut set = BTreeSet::new();

    if let Some(cfg_parent) = cfg_path.parent() {
        set.insert(cfg_parent.to_string_lossy().to_string());
    }
    set.insert(cfg_path.to_string_lossy().to_string());

    if eff.global_enabled {
        for target in &eff.global_targets {
            if let Some(parent) = target.path.parent() {
                set.insert(parent.to_string_lossy().to_string());
            }
            if fs::symlink_metadata(&target.path).is_ok_and(|m| m.file_type().is_file()) {
                set.insert(target.path.to_string_lossy().to_string());
            }
        }
    }

    for repo in &eff.repos {
        if !repo.enabled {
            continue;
        }
        set.insert(repo.repo_path.to_string_lossy().to_string());
        let agents_md = repo.repo_path.join("AGENTS.md");
        if fs::symlink_metadata(&agents_md).is_ok_and(|m| m.file_type().is_file()) {
            set.insert(agents_md.to_string_lossy().to_string());
        }
    }

    let paths: Vec<String> = set.into_iter().collect();
    let hash = sha256_hex(paths.join("\n").as_bytes());
    Ok((paths, hash))
}

/// Renders a LaunchAgent XML plist with independent `ProgramArguments`, `WatchPaths`,
/// `ThrottleInterval = 5`, `StartInterval = 120`, `RunAtLoad = true`, and `AGENTS_SYNC_WATCH_HASH`.
pub fn render_launchd_plist(
    cfg: &LaunchdConfig,
    watch_paths: &[String],
    watch_hash: &str,
) -> Result<String, (&'static str, String)> {
    validate_launchd_label(&cfg.label)
        .map_err(|c| (c, format!("invalid launchd label: {}", cfg.label)))?;
    let bin_s = cfg
        .bin_path
        .to_str()
        .ok_or(("invalid_path", "non-UTF8 bin path".to_string()))?;
    validate_clean_abs_path(bin_s).map_err(|c| (c, "invalid bin path".to_string()))?;
    let log_s = cfg
        .log_path
        .to_str()
        .ok_or(("invalid_path", "non-UTF8 log path".to_string()))?;
    validate_clean_abs_path(log_s).map_err(|c| (c, "invalid log path".to_string()))?;

    let mut prog_args: Vec<String> = vec![bin_s.to_string(), "run".to_string()];
    if cfg.explicit_home_dir {
        let home_s = cfg
            .home_dir
            .to_str()
            .ok_or(("invalid_path", "non-UTF8 home dir".to_string()))?;
        validate_clean_abs_path(home_s).map_err(|c| (c, "invalid home dir".to_string()))?;
        prog_args.push("--home-dir".to_string());
        prog_args.push(home_s.to_string());
    }
    if cfg.explicit_config_path {
        let cfg_s = cfg
            .config_path
            .to_str()
            .ok_or(("invalid_path", "non-UTF8 config path".to_string()))?;
        validate_clean_abs_path(cfg_s).map_err(|c| (c, "invalid config path".to_string()))?;
        prog_args.push("--config".to_string());
        prog_args.push(cfg_s.to_string());
    }
    if cfg.explicit_state_dir {
        let state_s = cfg
            .state_dir
            .to_str()
            .ok_or(("invalid_path", "non-UTF8 state dir".to_string()))?;
        validate_clean_abs_path(state_s).map_err(|c| (c, "invalid state dir".to_string()))?;
        prog_args.push("--state-dir".to_string());
        prog_args.push(state_s.to_string());
    }
    if let Some(ob) = cfg
        .orca_bin
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let validated =
            validate_orca_bin_value(ob).map_err(|c| (c, "invalid orcaBin".to_string()))?;
        prog_args.push("--orca-bin".to_string());
        prog_args.push(validated.to_string());
    }
    if let Some(rec) = cfg
        .curator_recipient
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        prog_args.push("--curator-recipient".to_string());
        prog_args.push(rec.to_string());
    }
    prog_args.push("--json".to_string());

    let esc = |s: &str| {
        escape_xml_strict(s).map_err(|c| (c, format!("XML validation failed for value: {c}")))
    };

    let mut xml = String::new();
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    xml.push_str(
        "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
    );
    xml.push_str("<plist version=\"1.0\">\n<dict>\n");
    xml.push_str(&format!(
        "  <key>Label</key>\n  <string>{}</string>\n",
        esc(&cfg.label)?
    ));

    xml.push_str("  <key>ProgramArguments</key>\n  <array>\n");
    for arg in &prog_args {
        xml.push_str(&format!("    <string>{}</string>\n", esc(arg)?));
    }
    xml.push_str("  </array>\n");

    xml.push_str("  <key>EnvironmentVariables</key>\n  <dict>\n");
    xml.push_str(&format!(
        "    <key>AGENTS_SYNC_WATCH_HASH</key>\n    <string>{}</string>\n",
        esc(watch_hash)?
    ));
    xml.push_str("  </dict>\n");

    if !watch_paths.is_empty() {
        xml.push_str("  <key>WatchPaths</key>\n  <array>\n");
        for wp in watch_paths {
            xml.push_str(&format!("    <string>{}</string>\n", esc(wp)?));
        }
        xml.push_str("  </array>\n");
    }

    xml.push_str(&format!(
        "  <key>ThrottleInterval</key>\n  <integer>{THROTTLE_INTERVAL_SECS}</integer>\n"
    ));
    xml.push_str(&format!(
        "  <key>StartInterval</key>\n  <integer>{START_INTERVAL_SECS}</integer>\n"
    ));
    xml.push_str("  <key>RunAtLoad</key>\n  <true/>\n");
    let log_esc = esc(log_s)?;
    xml.push_str(&format!(
        "  <key>StandardOutPath</key>\n  <string>{log_esc}</string>\n"
    ));
    xml.push_str(&format!(
        "  <key>StandardErrorPath</key>\n  <string>{log_esc}</string>\n"
    ));
    xml.push_str("</dict>\n</plist>\n");
    Ok(xml)
}

/// Walks `/` down to `target_path.parent()` with `O_DIRECTORY | O_NOFOLLOW` and layered ownership:
/// - System ancestors outside `$HOME` (and not the final target parent) allow `st_uid == 0 || euid`.
/// - `$HOME`, all descendants under `$HOME`, and the actual final parent directory require `st_uid == euid`.
/// - NEVER calls `fchmod` on existing directories; if `allow_create_library_leaf` is true and the
///   missing final parent is `$HOME/Library/LaunchAgents` or `$HOME/Library/Logs`, creates only that
///   leaf directory with `0o755`.
pub fn verify_launchd_parent_dir(
    target_path: &Path,
    home_dir: &Path,
    allow_create_library_leaf: bool,
) -> Result<VerifiedDir, (&'static str, String)> {
    let target_s = target_path
        .to_str()
        .ok_or(("invalid_path", "non-UTF8 target path".to_string()))?;
    validate_clean_abs_path(target_s).map_err(|c| (c, "invalid target path".to_string()))?;
    let home_s = home_dir
        .to_str()
        .ok_or(("invalid_path", "non-UTF8 home dir".to_string()))?;
    validate_clean_abs_path(home_s).map_err(|c| (c, "invalid home dir".to_string()))?;

    let parent = target_path
        .parent()
        .ok_or(("invalid_path", "target path has no parent".to_string()))?;
    let segs: Vec<&std::ffi::OsStr> = parent
        .components()
        .filter_map(|c| match c {
            Component::Normal(seg) => Some(seg),
            _ => None,
        })
        .collect();
    if segs.is_empty() {
        return Err((
            "owner_mismatch",
            "refusing root directory as target parent".to_string(),
        ));
    }

    let euid = current_euid();
    let root_c = cstr_from_bytes(b"/").map_err(|c| (c, "invalid root path".to_string()))?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `root_c` is `"/"`.
    let root_fd = unsafe { libc::open(root_c.as_ptr(), flags) };
    if root_fd < 0 {
        return Err(("permission_denied", "failed opening /".to_string()));
    }
    // SAFETY: `root_fd >= 0` is a freshly opened owned fd.
    let mut cur = unsafe { OwnedFd::from_raw_fd(root_fd) };
    let root_st = fstat_fd(cur.as_raw_fd())
        .map_err(|e| ("permission_denied", format!("fstat / failed: {e}")))?;
    if root_st.st_uid != 0 && root_st.st_uid != euid {
        return Err((
            "owner_mismatch",
            "root directory owner mismatch".to_string(),
        ));
    }

    let library_dir = home_dir.join("Library");
    let mut cur_path = PathBuf::from("/");

    for (idx, seg) in segs.iter().enumerate() {
        let is_final_parent = idx + 1 == segs.len();
        let next_path = cur_path.join(seg);
        let cname = cstr_from_bytes(seg.as_bytes())
            .map_err(|c| (c, "invalid directory segment".to_string()))?;

        let next_fd = match open_dir_step(cur.as_raw_fd(), &cname) {
            Ok(fd) => fd,
            Err(e) if e == libc::ENOENT => {
                let seg_str = seg.to_str().unwrap_or("");
                let can_create = allow_create_library_leaf
                    && is_final_parent
                    && cur_path == library_dir
                    && matches!(seg_str, "LaunchAgents" | "Logs");
                if can_create {
                    // SAFETY: `cur` is verified `$HOME/Library` owned by `euid`; create leaf with `0o755`.
                    let rc = unsafe { libc::mkdirat(cur.as_raw_fd(), cname.as_ptr(), 0o755) };
                    if rc != 0 && last_errno() != libc::EEXIST {
                        return Err((
                            "permission_denied",
                            format!("mkdirat {} failed: {}", next_path.display(), last_errno()),
                        ));
                    }
                    open_dir_step(cur.as_raw_fd(), &cname).map_err(|err| {
                        let code = if err == libc::ELOOP || err == libc::ENOTDIR {
                            "symlink_or_not_dir"
                        } else {
                            "permission_denied"
                        };
                        (code, format!("open {} failed: {err}", next_path.display()))
                    })?
                } else {
                    return Err((
                        "not_found",
                        format!("directory does not exist: {}", next_path.display()),
                    ));
                }
            }
            Err(e) if e == libc::ELOOP || e == libc::ENOTDIR => {
                return Err((
                    "symlink_or_not_dir",
                    format!("symlink or non-directory in path: {}", next_path.display()),
                ));
            }
            Err(e) => {
                return Err((
                    "permission_denied",
                    format!("open {} failed: {e}", next_path.display()),
                ));
            }
        };

        let st = fstat_fd(next_fd.as_raw_fd())
            .map_err(|e| ("permission_denied", format!("fstat failed: {e}")))?;
        let requires_euid =
            next_path == home_dir || next_path.starts_with(home_dir) || is_final_parent;
        if requires_euid {
            if st.st_uid != euid {
                return Err((
                    "owner_mismatch",
                    format!("directory owner mismatch at {}", next_path.display()),
                ));
            }
        } else if st.st_uid != 0 && st.st_uid != euid {
            return Err((
                "owner_mismatch",
                format!("system ancestor owner mismatch at {}", next_path.display()),
            ));
        }

        cur = next_fd;
        cur_path = next_path;
    }

    Ok(VerifiedDir::from_owned_fd(cur))
}

pub(crate) fn verify_log_path_safe(
    log_path: &Path,
    home_dir: &Path,
    allow_create_library_leaf: bool,
) -> Result<(), (&'static str, String)> {
    let parent_dir = match verify_launchd_parent_dir(log_path, home_dir, allow_create_library_leaf)
    {
        Ok(d) => d,
        Err(("not_found", _)) if !allow_create_library_leaf => return Ok(()),
        Err(e) => return Err(e),
    };
    let leaf = log_path
        .file_name()
        .ok_or(("invalid_path", "invalid log file name".to_string()))?;
    let cleaf =
        cstr_from_bytes(leaf.as_bytes()).map_err(|c| (c, "invalid log leaf name".to_string()))?;
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
    // SAFETY: `parent_dir` is a verified directory fd and `cleaf` is NUL-terminated.
    let raw_fd = unsafe { libc::openat(parent_dir.as_raw_fd(), cleaf.as_ptr(), flags) };
    if raw_fd < 0 {
        return match last_errno() {
            libc::ENOENT => Ok(()),
            libc::ELOOP => Err((
                "symlink_leaf",
                format!("symlink log rejected: {}", log_path.display()),
            )),
            e => Err(("permission_denied", format!("open log failed: {e}"))),
        };
    }
    // SAFETY: `raw_fd >= 0` is a freshly opened owned fd.
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let st = fstat_fd(owned.as_raw_fd())
        .map_err(|e| ("permission_denied", format!("fstat log failed: {e}")))?;
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err((
            "not_regular_file",
            format!("log target is not a regular file: {}", log_path.display()),
        ));
    }
    if st.st_uid != current_euid() {
        return Err((
            "owner_mismatch",
            format!("log file owner mismatch: {}", log_path.display()),
        ));
    }
    Ok(())
}

fn is_managed_plist_content(text: &str, expected_label: &str) -> bool {
    let Ok(escaped_label) = escape_xml_strict(expected_label) else {
        return false;
    };
    if !text.contains("<key>AGENTS_SYNC_WATCH_HASH</key>") && !text.contains("agents-sync-probe") {
        return false;
    }
    let Some(pos) = text.find("<key>Label</key>") else {
        return false;
    };
    let after = text[pos + "<key>Label</key>".len()..].trim_start();
    after.starts_with(&format!("<string>{escaped_label}</string>"))
}

pub(crate) fn extract_watch_hash_from_plist(text: &str) -> Option<String> {
    let key = "<key>AGENTS_SYNC_WATCH_HASH</key>";
    let pos = text.find(key)?;
    let after = text[pos + key.len()..].trim_start();
    let rest = after.strip_prefix("<string>")?;
    let end = rest.find("</string>")?;
    Some(rest[..end].to_string())
}

pub(crate) fn inspect_existing_plist(
    parent_dir: &VerifiedDir,
    leaf: &std::ffi::OsStr,
    expected_label: &str,
) -> Result<ExistingPlist, (&'static str, String)> {
    let cleaf =
        cstr_from_bytes(leaf.as_bytes()).map_err(|c| (c, "invalid plist name".to_string()))?;
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
    // SAFETY: `parent_dir` is a verified open directory fd and `cleaf` is NUL-terminated.
    let raw_fd = unsafe { libc::openat(parent_dir.as_raw_fd(), cleaf.as_ptr(), flags) };
    if raw_fd < 0 {
        return match last_errno() {
            libc::ENOENT => Ok(ExistingPlist::Absent),
            libc::ELOOP => Err(("symlink_leaf", "refusing symlink plist target".to_string())),
            e => Err(("permission_denied", format!("open plist failed: {e}"))),
        };
    }
    // SAFETY: `raw_fd >= 0` is a freshly opened owned fd.
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let st = fstat_fd(owned.as_raw_fd())
        .map_err(|e| ("permission_denied", format!("fstat plist failed: {e}")))?;
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err((
            "not_regular_file",
            "plist target is not a regular file".to_string(),
        ));
    }
    if st.st_uid != current_euid() {
        return Err((
            "owner_mismatch",
            "existing plist owner mismatch".to_string(),
        ));
    }
    if st.st_size < 0 || (st.st_size as usize) > MAX_PLIST_BYTES {
        return Err((
            "unmanaged_plist_conflict",
            "existing plist exceeds managed size limit".to_string(),
        ));
    }
    let mut file = File::from(owned);
    let mut bytes = Vec::with_capacity((st.st_size as usize).min(16_384));
    let mut limited = (&mut file).take((MAX_PLIST_BYTES as u64) + 1);
    if limited.read_to_end(&mut bytes).is_err() || bytes.len() > MAX_PLIST_BYTES {
        return Err((
            "unmanaged_plist_conflict",
            "failed reading existing plist".to_string(),
        ));
    }
    let Ok(text) = String::from_utf8(bytes.clone()) else {
        return Err((
            "unmanaged_plist_conflict",
            "existing plist is not UTF-8 XML".to_string(),
        ));
    };
    if !is_managed_plist_content(&text, expected_label) {
        return Err((
            "unmanaged_plist_conflict",
            format!(
                "refusing to overwrite or remove unmanaged plist lacking Label '{expected_label}' and managed agents-sync marker"
            ),
        ));
    }
    Ok(ExistingPlist::Managed { bytes, text })
}

pub(crate) fn write_plist_atomic(
    parent_dir: &VerifiedDir,
    leaf_name: &str,
    content: &[u8],
) -> Result<(), String> {
    if leaf_name.is_empty() || leaf_name.contains('/') || leaf_name == "." || leaf_name == ".." {
        return Err("invalid_file_name".to_string());
    }
    let tmp = write_temp_file_in_dir(parent_dir, "agents-sync-plist", content, 0o644)?;
    let ctmp = cstr_from_bytes(tmp.as_bytes()).map_err(str::to_string)?;
    let cdst = cstr_from_bytes(leaf_name.as_bytes()).map_err(str::to_string)?;
    // SAFETY: Both temp and destination names are NUL-terminated inside verified `parent_dir`.
    let rc = unsafe {
        libc::renameat(
            parent_dir.as_raw_fd(),
            ctmp.as_ptr(),
            parent_dir.as_raw_fd(),
            cdst.as_ptr(),
        )
    };
    if rc != 0 {
        let err = last_errno();
        // SAFETY: Cleanup temp file on rename failure.
        let _ = unsafe { libc::unlinkat(parent_dir.as_raw_fd(), ctmp.as_ptr(), 0) };
        return Err(format!("renameat_failed:{err}"));
    }
    parent_dir.fsync();
    Ok(())
}
