//! No-clobber mirror creation (`linkat`) and content-verified atomic mirror exchange
//! (`RENAME_SWAP` / `RENAME_EXCHANGE`) with same-FS live-inode hardlink backup.

#[cfg(unix)]
pub use crate::path_backup::{
    backup_original_file, list_verified_dir_names, try_list_verified_dir_names,
};

#[cfg(unix)]
use crate::path_backup::{RawLeaf, hardlink_live_backup, read_raw_regular_in_dir};
#[cfg(unix)]
use crate::path_guard::{
    MAX_RULE_FILE_BYTES, VerifiedDir, cstr_from_bytes, last_errno, write_temp_file_in_dir,
};
#[cfg(unix)]
use std::ffi::CString;
#[cfg(unix)]
use std::os::fd::RawFd;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::path::Path;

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
#[derive(Default)]
pub(crate) struct SwapHooks<'a> {
    pub after_forward_swap: Option<&'a dyn Fn()>,
    pub after_check_cleaf_before_reverse: Option<&'a dyn Fn()>,
    pub after_backup_before_unlink: Option<&'a dyn Fn()>,
    pub force_hardlink_exdev: bool,
    pub force_reverse_swap_err: bool,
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
    swap_existing_mirror_with_hooks(
        abs_path,
        expected_sha256,
        preserve_mode,
        new_content,
        state_root,
        unit_tag,
        &SwapHooks::default(),
    )
}

#[cfg(unix)]
fn is_our_mirror(leaf: &RawLeaf, dev: u64, ino: u64, sha: &str) -> bool {
    matches!(leaf, RawLeaf::Regular(f) if f.dev == dev && f.ino == ino && f.sha256 == sha)
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn preserve_and_cleanup_branch3(
    parent_dir: &VerifiedDir,
    state_root: &VerifiedDir,
    unit_tag: &str,
    abs_path: &Path,
    tmp: &str,
    ctmp: &CString,
    swapped_out: &RawLeaf,
    hooks: &SwapHooks<'_>,
) -> Result<SwapResult, String> {
    let (hint_sha, hint_mode) = match swapped_out {
        RawLeaf::Regular(v1) => (v1.sha256.as_str(), v1.mode),
        _ => ("000000000000", 0o600),
    };
    let hardlinked = !hooks.force_hardlink_exdev
        && hardlink_live_backup(
            state_root, unit_tag, abs_path, parent_dir, ctmp, hint_sha, hint_mode,
        )
        .is_ok();

    if hardlinked {
        if let Some(cb) = hooks.after_backup_before_unlink {
            cb();
        }
        // SAFETY: `ctmp` inode is already hardlinked in `backups/`; unlink from `parent_dir`.
        let _ = unsafe { libc::unlinkat(parent_dir.as_raw_fd(), ctmp.as_ptr(), 0) };
        parent_dir.fsync();
        return Ok(SwapResult::RaceRestored);
    }

    let RawLeaf::Regular(v1) = swapped_out else {
        return Err(format!("race_unbacked_preserved:{tmp}"));
    };
    backup_original_file(state_root, unit_tag, abs_path, &v1.bytes, v1.mode)
        .map_err(|e| format!("race_backup_failed:{e}:preserved={tmp}"))?;

    if let Some(cb) = hooks.after_backup_before_unlink {
        cb();
    }

    let recheck = read_raw_regular_in_dir(parent_dir, tmp, MAX_RULE_FILE_BYTES);
    let unchanged = matches!(
        &recheck,
        RawLeaf::Regular(after)
            if after.size == v1.size
                && after.mtime_sec == v1.mtime_sec
                && after.mtime_nsec == v1.mtime_nsec
                && after.sha256 == v1.sha256
    );
    if !unchanged {
        return Err(format!("race_ctmp_mutated:preserved={tmp}"));
    }

    // SAFETY: Verified `ctmp` matches copied backup byte-for-byte; safe to unlink.
    let _ = unsafe { libc::unlinkat(parent_dir.as_raw_fd(), ctmp.as_ptr(), 0) };
    parent_dir.fsync();
    Ok(SwapResult::RaceRestored)
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn swap_existing_mirror_with_hooks(
    abs_path: &Path,
    expected_sha256: &str,
    preserve_mode: u32,
    new_content: &[u8],
    state_root: &VerifiedDir,
    unit_tag: &str,
    hooks: &SwapHooks<'_>,
) -> Result<SwapResult, String> {
    let parent = abs_path
        .parent()
        .ok_or_else(|| "invalid_path".to_string())?;
    let leaf = abs_path
        .file_name()
        .ok_or_else(|| "invalid_path".to_string())?;
    let leaf_str = leaf.to_str().ok_or_else(|| "invalid_path".to_string())?;
    let parent_dir = VerifiedDir::open_existing(parent).map_err(str::to_string)?;
    let mode = preserve_mode & 0o777;
    let tmp = write_temp_file_in_dir(&parent_dir, "agents-sync-swap", new_content, mode)?;
    let RawLeaf::Regular(our_meta) =
        read_raw_regular_in_dir(&parent_dir, &tmp, MAX_RULE_FILE_BYTES)
    else {
        return Err("stat_mirror_tmp_failed".to_string());
    };
    let (our_dev, our_ino, our_sha) = (our_meta.dev, our_meta.ino, our_meta.sha256);
    let ctmp = cstr_from_bytes(tmp.as_bytes()).map_err(str::to_string)?;
    let cleaf = cstr_from_bytes(leaf.as_bytes()).map_err(str::to_string)?;

    if let Err(err) = atomic_swap_in_dir(parent_dir.as_raw_fd(), &ctmp, &cleaf) {
        // SAFETY: Cleanup temporary file when forward swap fails.
        let _ = unsafe { libc::unlinkat(parent_dir.as_raw_fd(), ctmp.as_ptr(), 0) };
        return Err(format!("atomic_swap_failed:{err}"));
    }
    if let Some(cb) = hooks.after_forward_swap {
        cb();
    }

    let swapped_out = read_raw_regular_in_dir(&parent_dir, &tmp, MAX_RULE_FILE_BYTES);
    if matches!(&swapped_out, RawLeaf::Regular(f) if f.sha256 == expected_sha256) {
        // SAFETY: Expected previous file is now at `ctmp`; remove cleanly.
        let _ = unsafe { libc::unlinkat(parent_dir.as_raw_fd(), ctmp.as_ptr(), 0) };
        parent_dir.fsync();
        return Ok(SwapResult::Swapped);
    }

    let current_leaf = read_raw_regular_in_dir(&parent_dir, leaf_str, MAX_RULE_FILE_BYTES);
    match &current_leaf {
        RawLeaf::Missing => {
            // SAFETY: Restore `ctmp` back into `cleaf` via `linkat` without clobbering.
            let rc = unsafe {
                libc::linkat(
                    parent_dir.as_raw_fd(),
                    ctmp.as_ptr(),
                    parent_dir.as_raw_fd(),
                    cleaf.as_ptr(),
                    0,
                )
            };
            if rc == 0 {
                // SAFETY: `ctmp` has been linked back to `cleaf`; remove temp name.
                let _ = unsafe { libc::unlinkat(parent_dir.as_raw_fd(), ctmp.as_ptr(), 0) };
                parent_dir.fsync();
                return Ok(SwapResult::RaceRestored);
            }
            if last_errno() != libc::EEXIST {
                return Err(format!("race_restore_link_failed:preserved={tmp}"));
            }
        }
        _ if is_our_mirror(&current_leaf, our_dev, our_ino, &our_sha) => {
            let v1_backed_up = if let RawLeaf::Regular(v1) = &swapped_out {
                backup_original_file(state_root, unit_tag, abs_path, &v1.bytes, v1.mode).is_ok()
            } else {
                false
            };
            if let Some(cb) = hooks.after_check_cleaf_before_reverse {
                cb();
            }
            if hooks.force_reverse_swap_err
                || atomic_swap_in_dir(parent_dir.as_raw_fd(), &ctmp, &cleaf).is_err()
            {
                return Err(format!("race_reverse_swap_failed:preserved={tmp}"));
            }
            let after_ctmp = read_raw_regular_in_dir(&parent_dir, &tmp, MAX_RULE_FILE_BYTES);
            if is_our_mirror(&after_ctmp, our_dev, our_ino, &our_sha) {
                // SAFETY: `ctmp` holds our mirror content again; safe to unlink.
                let _ = unsafe { libc::unlinkat(parent_dir.as_raw_fd(), ctmp.as_ptr(), 0) };
                parent_dir.fsync();
                return Ok(SwapResult::RaceRestored);
            }
            if let RawLeaf::Regular(d_file) = &after_ctmp {
                let _ = backup_original_file(
                    state_root,
                    unit_tag,
                    abs_path,
                    &d_file.bytes,
                    d_file.mode,
                );
            }
            if v1_backed_up && atomic_swap_in_dir(parent_dir.as_raw_fd(), &ctmp, &cleaf).is_ok() {
                let v1_back = read_raw_regular_in_dir(&parent_dir, &tmp, MAX_RULE_FILE_BYTES);
                return preserve_and_cleanup_branch3(
                    &parent_dir,
                    state_root,
                    unit_tag,
                    abs_path,
                    &tmp,
                    &ctmp,
                    &v1_back,
                    hooks,
                );
            }
            return Err(format!("race_double_swap_preserved:preserved={tmp}"));
        }
        _ => {}
    }

    if let RawLeaf::Regular(d_file) = &current_leaf {
        let _ = backup_original_file(state_root, unit_tag, abs_path, &d_file.bytes, d_file.mode);
    }
    preserve_and_cleanup_branch3(
        &parent_dir,
        state_root,
        unit_tag,
        abs_path,
        &tmp,
        &ctmp,
        &swapped_out,
        hooks,
    )
}

#[cfg(all(test, unix))]
#[path = "path_ops_tests.rs"]
mod path_ops_tests;
