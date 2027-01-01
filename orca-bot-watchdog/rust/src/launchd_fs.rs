//! LaunchAgent XML rendering, layered directory-chain ownership checks, and managed plist inspection.

use super::LaunchdConfig;
use crate::fs_guard::{
    VerifiedDir, cstr_from_bytes, current_euid, fstat_fd, last_errno, open_dir_step, open_root_dir,
    validate_clean_abs_path, write_temp_file_in_dir,
};
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

const MAX_PLIST_BYTES: usize = 256 * 1024;
const MANAGED_ENV_KEY: &str = "ORCA_BOT_WATCHDOG_MANAGED";

pub(super) enum ExistingPlist {
    Absent,
    Managed { bytes: Vec<u8> },
}

pub fn validate_launchd_label(label: &str) -> Result<(), &'static str> {
    let ok = !label.is_empty()
        && label.len() <= 128
        && label != "."
        && !label.contains("..")
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    ok.then_some(()).ok_or("invalid_launchd_label")
}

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

fn clean_path_str<'a>(p: &'a Path, label: &str) -> Result<&'a str, (&'static str, String)> {
    let s = p
        .to_str()
        .ok_or(("invalid_path", format!("non-UTF8 {label}")))?;
    validate_clean_abs_path(s).map_err(|c| (c, format!("invalid {label}")))?;
    Ok(s)
}

/// Renders zero-resident `StartInterval` plist with `ORCA_BOT_WATCHDOG_MANAGED=1` and no `KeepAlive`.
pub fn render_launchd_plist(cfg: &LaunchdConfig) -> Result<String, (&'static str, String)> {
    validate_launchd_label(&cfg.label).map_err(|c| (c, "invalid launchd label".to_string()))?;
    let bin_s = clean_path_str(&cfg.bin_path, "bin path")?;
    let log_s = clean_path_str(&cfg.log_path, "log path")?;
    let mut args = vec![bin_s.to_string(), "run".to_string()];
    if cfg.explicit_config_path {
        args.extend([
            "--config".to_string(),
            clean_path_str(&cfg.config_path, "config path")?.to_string(),
        ]);
    }
    if cfg.explicit_state_dir {
        args.extend([
            "--state-dir".to_string(),
            clean_path_str(&cfg.state_dir, "state dir")?.to_string(),
        ]);
    }
    if cfg.explicit_relay_state_dir {
        args.extend([
            "--relay-state-dir".to_string(),
            clean_path_str(&cfg.relay_state_dir, "relay state dir")?.to_string(),
        ]);
    }
    if let Some(ob) = cfg.orca_bin.as_deref().filter(|s| !s.trim().is_empty()) {
        validate_clean_abs_path(ob).map_err(|c| (c, "invalid orca_bin".to_string()))?;
        args.extend(["--orca-bin".to_string(), ob.to_string()]);
    }
    if cfg.explicit_interval {
        args.extend(["--interval".to_string(), cfg.interval_secs.to_string()]);
    }
    args.push("--json".to_string());

    let esc = |s: &str| escape_xml_strict(s).map_err(|c| (c, format!("XML escape failed: {c}")));
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n",
    );
    xml.push_str(&format!(
        "  <key>Label</key>\n  <string>{}</string>\n  <key>ProgramArguments</key>\n  <array>\n",
        esc(&cfg.label)?
    ));
    for a in &args {
        xml.push_str(&format!("    <string>{}</string>\n", esc(a)?));
    }
    let log_esc = esc(log_s)?;
    xml.push_str(&format!(
        "  </array>\n  <key>EnvironmentVariables</key>\n  <dict>\n    <key>{MANAGED_ENV_KEY}</key>\n    <string>1</string>\n  </dict>\n  <key>StartInterval</key>\n  <integer>{}</integer>\n  <key>RunAtLoad</key>\n  <true/>\n  <key>StandardOutPath</key>\n  <string>{log_esc}</string>\n  <key>StandardErrorPath</key>\n  <string>{log_esc}</string>\n</dict>\n</plist>\n",
        cfg.interval_secs
    ));
    Ok(xml)
}

pub(super) fn verify_parent_dir(
    target: &Path,
    home: &Path,
    allow_create: bool,
) -> Result<VerifiedDir, (&'static str, String)> {
    clean_path_str(target, "target path")?;
    clean_path_str(home, "home dir")?;
    let parent = target
        .parent()
        .ok_or(("invalid_path", "missing parent".to_string()))?;
    let segs: Vec<_> = parent
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s),
            _ => None,
        })
        .collect();
    if segs.is_empty() {
        return Err(("owner_mismatch", "refusing root parent".to_string()));
    }
    let (euid, library_dir) = (current_euid(), home.join("Library"));
    let mut cur = open_root_dir().map_err(|c| (c, "open / failed".to_string()))?;
    let mut cur_path = PathBuf::from("/");
    for (idx, seg) in segs.iter().enumerate() {
        let is_final = idx + 1 == segs.len();
        let next_path = cur_path.join(seg);
        let cname = cstr_from_bytes(seg.as_bytes()).map_err(|c| (c, "bad seg".to_string()))?;
        let next_fd = match open_dir_step(cur.as_raw_fd(), &cname) {
            Ok(fd) => fd,
            Err(e) if e == libc::ENOENT => {
                if allow_create
                    && is_final
                    && cur_path == library_dir
                    && matches!(seg.to_str(), Some("LaunchAgents" | "Logs"))
                {
                    // SAFETY: Creating verified `$HOME/Library/{LaunchAgents,Logs}`.
                    let rc = unsafe { libc::mkdirat(cur.as_raw_fd(), cname.as_ptr(), 0o755) };
                    if rc != 0 && last_errno() != libc::EEXIST {
                        return Err(("permission_denied", "mkdirat failed".to_string()));
                    }
                    open_dir_step(cur.as_raw_fd(), &cname).map_err(|_| {
                        ("symlink_or_not_dir", "open created dir failed".to_string())
                    })?
                } else {
                    return Err(("not_found", format!("missing dir: {}", next_path.display())));
                }
            }
            Err(e) if e == libc::ELOOP || e == libc::ENOTDIR => {
                return Err(("symlink_or_not_dir", "symlink in parent chain".to_string()));
            }
            Err(_) => return Err(("permission_denied", "open parent failed".to_string())),
        };
        let st = fstat_fd(next_fd.as_raw_fd())
            .map_err(|_| ("permission_denied", "fstat failed".to_string()))?;
        let needs_euid = next_path == home || next_path.starts_with(home) || is_final;
        if (st.st_uid != 0 || needs_euid) && st.st_uid != euid {
            return Err(("owner_mismatch", "directory owner mismatch".to_string()));
        }
        if (st.st_mode & 0o002) != 0 && (st.st_mode & 0o1000) == 0 {
            return Err((
                "world_writable_parent",
                "unsafe non-sticky world-writable parent directory".to_string(),
            ));
        }
        cur = next_fd;
        cur_path = next_path;
    }
    Ok(VerifiedDir::from_owned_fd(cur))
}

pub(super) fn verify_log_safe(
    log_path: &Path,
    home: &Path,
    allow_create: bool,
) -> Result<(), (&'static str, String)> {
    let dir = match verify_parent_dir(log_path, home, allow_create) {
        Ok(d) => d,
        Err(("not_found", _)) if !allow_create => return Ok(()),
        Err(e) => return Err(e),
    };
    let leaf = log_path
        .file_name()
        .ok_or(("invalid_path", "missing log leaf".to_string()))?;
    let cleaf = cstr_from_bytes(leaf.as_bytes()).map_err(|c| (c, "bad log leaf".to_string()))?;
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
    let raw_fd = unsafe { libc::openat(dir.as_raw_fd(), cleaf.as_ptr(), flags) };
    if raw_fd < 0 {
        return match last_errno() {
            libc::ENOENT => Ok(()),
            libc::ELOOP => Err(("symlink_leaf", "log path is a symlink".to_string())),
            _ => Err(("permission_denied", "open log failed".to_string())),
        };
    }
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let st = fstat_fd(owned.as_raw_fd())
        .map_err(|_| ("permission_denied", "fstat log failed".to_string()))?;
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err((
            "not_regular_file",
            "log target is not regular file".to_string(),
        ));
    }
    if st.st_uid != current_euid() {
        return Err(("owner_mismatch", "log owner mismatch".to_string()));
    }
    Ok(())
}

pub(super) fn inspect_existing_plist(
    parent: &VerifiedDir,
    leaf: &std::ffi::OsStr,
    label: &str,
) -> Result<ExistingPlist, (&'static str, String)> {
    let cleaf = cstr_from_bytes(leaf.as_bytes()).map_err(|c| (c, "bad plist name".to_string()))?;
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
    let raw_fd = unsafe { libc::openat(parent.as_raw_fd(), cleaf.as_ptr(), flags) };
    if raw_fd < 0 {
        return match last_errno() {
            libc::ENOENT => Ok(ExistingPlist::Absent),
            libc::ELOOP => Err(("symlink_leaf", "symlink plist rejected".to_string())),
            _ => Err(("permission_denied", "open plist failed".to_string())),
        };
    }
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let st = fstat_fd(owned.as_raw_fd())
        .map_err(|_| ("permission_denied", "fstat plist failed".to_string()))?;
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(("not_regular_file", "plist is not regular file".to_string()));
    }
    if st.st_uid != current_euid() {
        return Err(("owner_mismatch", "plist owner mismatch".to_string()));
    }
    if st.st_size < 0 || (st.st_size as usize) > MAX_PLIST_BYTES {
        return Err(("unmanaged_plist_conflict", "plist too large".to_string()));
    }
    let mut bytes = Vec::new();
    if (&mut File::from(owned))
        .take((MAX_PLIST_BYTES as u64) + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() > MAX_PLIST_BYTES
    {
        return Err(("unmanaged_plist_conflict", "plist read failed".to_string()));
    }
    let Ok(text) = String::from_utf8(bytes.clone()) else {
        return Err(("unmanaged_plist_conflict", "plist is not UTF-8".to_string()));
    };
    let esc_label = escape_xml_strict(label).unwrap_or_default();
    let has_marker = text
        .find(&format!("<key>{MANAGED_ENV_KEY}</key>"))
        .is_some_and(|p| {
            text[p + MANAGED_ENV_KEY.len() + 11..]
                .trim_start()
                .starts_with("<string>1</string>")
        });
    let has_label = text.find("<key>Label</key>").is_some_and(|p| {
        text[p + 16..]
            .trim_start()
            .starts_with(&format!("<string>{esc_label}</string>"))
    });
    if !has_marker || !has_label {
        return Err((
            "unmanaged_plist_conflict",
            "existing plist lacks managed marker and matching Label".to_string(),
        ));
    }
    Ok(ExistingPlist::Managed { bytes })
}

pub(super) fn write_plist_atomic(
    parent: &VerifiedDir,
    leaf: &str,
    bytes: &[u8],
) -> Result<(), String> {
    let tmp = write_temp_file_in_dir(parent, "obw-plist", bytes, 0o644)?;
    let ctmp = cstr_from_bytes(tmp.as_bytes()).map_err(str::to_string)?;
    let cdst = cstr_from_bytes(leaf.as_bytes()).map_err(str::to_string)?;
    if unsafe {
        libc::renameat(
            parent.as_raw_fd(),
            ctmp.as_ptr(),
            parent.as_raw_fd(),
            cdst.as_ptr(),
        )
    } != 0
    {
        let _ = unsafe { libc::unlinkat(parent.as_raw_fd(), ctmp.as_ptr(), 0) };
        return Err(format!("renameat_failed:{}", last_errno()));
    }
    parent.fsync();
    Ok(())
}
