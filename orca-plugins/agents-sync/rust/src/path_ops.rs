//! Private 0o600 backups, no-clobber mirror creation (`linkat`),
//! and atomic mirror exchange (`RENAME_SWAP` / `RENAME_EXCHANGE`) with race restoration.

#[cfg(unix)]
use crate::hash::{sha256_hex, short12};
#[cfg(unix)]
use crate::path_guard::{
    LeafObservation, MAX_RULE_FILE_BYTES, VerifiedDir, cstr_from_bytes, last_errno, next_tmp_seq,
    now_ms, observe_utf8_in_dir, unlink_if_exists, write_private_atomic, write_temp_file_in_dir,
};
#[cfg(unix)]
use std::ffi::CString;
#[cfg(unix)]
use std::os::fd::RawFd;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::path::Path;

#[cfg(unix)]
const MAX_BACKUP_PAIRS: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwapResult {
    Swapped,
    RaceRestored,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreateResult {
    Created { mode: u32 },
    AlreadyExists,
}

#[cfg(unix)]
pub fn backup_original_file(
    state_root: &VerifiedDir,
    unit_tag: &str,
    orig_path: &Path,
    orig_bytes: &[u8],
    orig_mode: u32,
) -> Result<(), String> {
    let backups_dir = state_root.open_or_create_private_child("backups")?;
    let ts = now_ms();
    let seq = next_tmp_seq();
    let digest = sha256_hex(orig_bytes);
    let stem = format!("{ts:016}-{seq:06}-{unit_tag}-{}", short12(&digest));
    write_private_atomic(&backups_dir, &format!("{stem}.md"), orig_bytes)?;
    let meta = serde_json::json!({
        "originalPath": orig_path.to_string_lossy(),
        "originalMode": format!("{:04o}", orig_mode & 0o777),
        "sha256": digest,
        "backedUpAtMs": ts,
    });
    write_private_atomic(
        &backups_dir,
        &format!("{stem}.meta.json"),
        meta.to_string().as_bytes(),
    )?;
    prune_backups(&backups_dir, MAX_BACKUP_PAIRS);
    Ok(())
}

#[cfg(unix)]
fn prune_backups(backups_dir: &VerifiedDir, keep_pairs: usize) {
    let mut stems: Vec<String> = list_verified_dir_names(backups_dir)
        .into_iter()
        .filter_map(|n| n.strip_suffix(".md").map(String::from))
        .collect();
    stems.sort();
    if stems.len() <= keep_pairs {
        return;
    }
    let remove_count = stems.len() - keep_pairs;
    for stem in stems.into_iter().take(remove_count) {
        let _ = unlink_if_exists(backups_dir, &format!("{stem}.md"));
        let _ = unlink_if_exists(backups_dir, &format!("{stem}.meta.json"));
    }
}

#[cfg(unix)]
pub fn create_missing_mirror_no_clobber(
    abs_path: &Path,
    content: &[u8],
) -> Result<CreateResult, String> {
    let parent = abs_path
        .parent()
        .ok_or_else(|| "invalid_path".to_string())?;
    let leaf = abs_path
        .file_name()
        .ok_or_else(|| "invalid_path".to_string())?;
    let parent_dir = VerifiedDir::open_existing(parent).map_err(str::to_string)?;
    let tmp = write_temp_file_in_dir(&parent_dir, "agents-sync-new", content, 0o644)?;
    let ctmp = cstr_from_bytes(tmp.as_bytes()).map_err(str::to_string)?;
    let cleaf = cstr_from_bytes(leaf.as_bytes()).map_err(str::to_string)?;
    // SAFETY: Both names are NUL-terminated inside verified `parent_dir`.
    let rc = unsafe {
        libc::linkat(
            parent_dir.as_raw_fd(),
            ctmp.as_ptr(),
            parent_dir.as_raw_fd(),
            cleaf.as_ptr(),
            0,
        )
    };
    let link_err = if rc != 0 { Some(last_errno()) } else { None };
    // SAFETY: Always remove temporary name regardless of `linkat` outcome.
    let _ = unsafe { libc::unlinkat(parent_dir.as_raw_fd(), ctmp.as_ptr(), 0) };
    parent_dir.fsync();
    match link_err {
        None => Ok(CreateResult::Created { mode: 0o644 }),
        Some(e) if e == libc::EEXIST => Ok(CreateResult::AlreadyExists),
        Some(e) => Err(format!("linkat_failed:{e}")),
    }
}

#[cfg(target_os = "macos")]
fn atomic_swap_in_dir(dir_fd: RawFd, a: &CString, b: &CString) -> Result<(), i32> {
    // SAFETY: `dir_fd` is an open directory fd, `a` and `b` are NUL-terminated names.
    let rc =
        unsafe { libc::renameatx_np(dir_fd, a.as_ptr(), dir_fd, b.as_ptr(), libc::RENAME_SWAP) };
    if rc == 0 { Ok(()) } else { Err(last_errno()) }
}

#[cfg(target_os = "linux")]
fn atomic_swap_in_dir(dir_fd: RawFd, a: &CString, b: &CString) -> Result<(), i32> {
    // SAFETY: `SYS_renameat2` with `RENAME_EXCHANGE` swaps two entries atomically in `dir_fd`.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            dir_fd,
            a.as_ptr(),
            dir_fd,
            b.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if rc == 0 { Ok(()) } else { Err(last_errno()) }
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn atomic_swap_in_dir(_dir_fd: RawFd, _a: &CString, _b: &CString) -> Result<(), i32> {
    Err(libc::ENOSYS)
}

#[cfg(unix)]
pub fn swap_existing_mirror_preserve_mode(
    abs_path: &Path,
    expected_sha256: &str,
    preserve_mode: u32,
    new_content: &[u8],
    state_root: &VerifiedDir,
    unit_tag: &str,
) -> Result<SwapResult, String> {
    let parent = abs_path
        .parent()
        .ok_or_else(|| "invalid_path".to_string())?;
    let leaf = abs_path
        .file_name()
        .ok_or_else(|| "invalid_path".to_string())?;
    let parent_dir = VerifiedDir::open_existing(parent).map_err(str::to_string)?;
    let mode = preserve_mode & 0o777;
    let tmp = write_temp_file_in_dir(&parent_dir, "agents-sync-swap", new_content, mode)?;
    let ctmp = cstr_from_bytes(tmp.as_bytes()).map_err(str::to_string)?;
    let cleaf = cstr_from_bytes(leaf.as_bytes()).map_err(str::to_string)?;

    if let Err(err) = atomic_swap_in_dir(parent_dir.as_raw_fd(), &ctmp, &cleaf) {
        // SAFETY: Cleanup temporary file when swap fails.
        let _ = unsafe { libc::unlinkat(parent_dir.as_raw_fd(), ctmp.as_ptr(), 0) };
        return Err(format!("atomic_swap_failed:{err}"));
    }

    let swapped_out = observe_utf8_in_dir(&parent_dir, tmp.as_bytes(), MAX_RULE_FILE_BYTES);
    let matches_expected =
        matches!(&swapped_out, LeafObservation::Valid(f) if f.sha256 == expected_sha256);

    if matches_expected {
        // SAFETY: Expected previous file is now at `ctmp`; remove it cleanly.
        let _ = unsafe { libc::unlinkat(parent_dir.as_raw_fd(), ctmp.as_ptr(), 0) };
        parent_dir.fsync();
        return Ok(SwapResult::Swapped);
    }

    if let LeafObservation::Valid(raced) = &swapped_out {
        let _ = backup_original_file(state_root, unit_tag, abs_path, &raced.bytes, raced.mode);
    }
    let _ = atomic_swap_in_dir(parent_dir.as_raw_fd(), &ctmp, &cleaf);
    // SAFETY: Remove our attempted mirror content now back at `ctmp`.
    let _ = unsafe { libc::unlinkat(parent_dir.as_raw_fd(), ctmp.as_ptr(), 0) };
    parent_dir.fsync();
    Ok(SwapResult::RaceRestored)
}

#[cfg(unix)]
pub fn list_verified_dir_names(dir: &VerifiedDir) -> Vec<String> {
    // SAFETY: `dup` creates an independent fd for `fdopendir` so `dir` stays valid.
    let dup_fd = unsafe { libc::dup(dir.as_raw_fd()) };
    if dup_fd < 0 {
        return Vec::new();
    }
    // SAFETY: `dup_fd` is a valid directory fd; rewind to start before reading.
    unsafe {
        libc::lseek(dup_fd, 0, libc::SEEK_SET);
    }
    // SAFETY: `dup_fd` ownership transfers to `fdopendir`.
    let dptr = unsafe { libc::fdopendir(dup_fd) };
    if dptr.is_null() {
        // SAFETY: Close `dup_fd` if `fdopendir` failed.
        unsafe {
            libc::close(dup_fd);
        }
        return Vec::new();
    }
    let mut names = Vec::new();
    loop {
        // SAFETY: `dptr` is a valid `DIR*` stream.
        let ent = unsafe { libc::readdir(dptr) };
        if ent.is_null() {
            break;
        }
        // SAFETY: `d_name` in `dirent` is NUL-terminated.
        let cname = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
        if let Ok(s) = cname.to_str()
            && s != "."
            && s != ".."
        {
            names.push(s.to_string());
        }
    }
    // SAFETY: Closes `dptr` and its owned `dup_fd`.
    unsafe {
        libc::closedir(dptr);
    }
    names.sort();
    names
}
