//! Raw regular-file inspection, private `0o600` & same-FS live-inode backups,
//! and fallible `VerifiedDir` directory entry enumeration.

#[cfg(unix)]
use crate::hash::{sha256_hex, short12};
#[cfg(unix)]
use crate::path_guard::{
    VerifiedDir, cstr_from_bytes, last_errno, next_tmp_seq, now_ms, unlink_if_exists,
    write_private_atomic,
};
#[cfg(unix)]
use std::ffi::CString;
#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::io::Read;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(unix)]
use std::path::Path;

#[cfg(unix)]
const MAX_BACKUP_PAIRS: usize = 50;

#[cfg(unix)]
#[derive(Debug, Clone)]
pub(crate) struct RawFile {
    pub dev: u64,
    pub ino: u64,
    pub mode: u32,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub bytes: Vec<u8>,
    pub sha256: String,
}

#[cfg(unix)]
#[derive(Debug, Clone)]
pub(crate) enum RawLeaf {
    Regular(RawFile),
    TooLarge,
    Missing,
    Other,
}

#[cfg(unix)]
pub(crate) fn read_raw_regular_in_dir(dir: &VerifiedDir, name: &str, max_bytes: usize) -> RawLeaf {
    let Ok(cname) = cstr_from_bytes(name.as_bytes()) else {
        return RawLeaf::Other;
    };
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
    // SAFETY: `dir.as_raw_fd()` is an open directory fd and `cname` is NUL-terminated.
    let raw_fd = unsafe { libc::openat(dir.as_raw_fd(), cname.as_ptr(), flags) };
    if raw_fd < 0 {
        return if last_errno() == libc::ENOENT {
            RawLeaf::Missing
        } else {
            RawLeaf::Other
        };
    }
    // SAFETY: `raw_fd >= 0` is a freshly opened owned descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `st` points to writable `libc::stat` storage.
    if unsafe { libc::fstat(owned.as_raw_fd(), st.as_mut_ptr()) } != 0 {
        return RawLeaf::Other;
    }
    // SAFETY: `fstat` succeeded and initialized `st`.
    let st = unsafe { st.assume_init() };
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return RawLeaf::Other;
    }
    if st.st_size < 0 || (st.st_size as usize) > max_bytes {
        return RawLeaf::TooLarge;
    }
    let mut file = File::from(owned);
    let mut bytes = Vec::with_capacity((st.st_size as usize).min(65_536));
    if (&mut file)
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .is_err()
    {
        return RawLeaf::Other;
    }
    if bytes.len() > max_bytes {
        return RawLeaf::TooLarge;
    }
    let sha256 = sha256_hex(&bytes);
    RawLeaf::Regular(RawFile {
        #[allow(clippy::unnecessary_cast)]
        dev: st.st_dev as u64,
        ino: st.st_ino,
        #[allow(clippy::unnecessary_cast)]
        mode: (st.st_mode as u32) & 0o777,
        size: bytes.len() as u64,
        mtime_sec: st.st_mtime,
        mtime_nsec: st.st_mtime_nsec,
        bytes,
        sha256,
    })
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
pub(crate) fn hardlink_live_backup(
    state_root: &VerifiedDir,
    unit_tag: &str,
    orig_path: &Path,
    parent_dir: &VerifiedDir,
    ctmp: &CString,
    digest_hint: &str,
    mode_hint: u32,
) -> Result<(), String> {
    let backups_dir = state_root.open_or_create_private_child("backups")?;
    let ts = now_ms();
    let seq = next_tmp_seq();
    let stem = format!("{ts:016}-{seq:06}-{unit_tag}-{}", short12(digest_hint));
    let dst_md = format!("{stem}.md");
    let c_dst_md = cstr_from_bytes(dst_md.as_bytes()).map_err(str::to_string)?;
    // SAFETY: Both directory fds are verified open and both names are NUL-terminated.
    let rc = unsafe {
        libc::linkat(
            parent_dir.as_raw_fd(),
            ctmp.as_ptr(),
            backups_dir.as_raw_fd(),
            c_dst_md.as_ptr(),
            0,
        )
    };
    if rc != 0 {
        return Err(format!("hardlink_backup_failed:{}", last_errno()));
    }
    backups_dir.fsync();
    let meta = serde_json::json!({
        "originalPath": orig_path.to_string_lossy(),
        "originalMode": format!("{:04o}", mode_hint & 0o777),
        "sha256": digest_hint,
        "backedUpAtMs": ts,
        "liveHardlink": true,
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
    let Ok(names) = try_list_verified_dir_names(backups_dir) else {
        return;
    };
    let mut stems: Vec<String> = names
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

#[cfg(target_os = "macos")]
fn clear_errno() {
    // SAFETY: `__error` returns the thread-local errno pointer on macOS.
    unsafe {
        *libc::__error() = 0;
    }
}

#[cfg(target_os = "linux")]
fn clear_errno() {
    // SAFETY: `__errno_location` returns the thread-local errno pointer on Linux.
    unsafe {
        *libc::__errno_location() = 0;
    }
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn clear_errno() {}

#[cfg(unix)]
pub fn try_list_verified_dir_names(dir: &VerifiedDir) -> Result<Vec<String>, String> {
    // SAFETY: `dup` creates an independent fd for `fdopendir` so `dir` stays valid.
    let dup_fd = unsafe { libc::dup(dir.as_raw_fd()) };
    if dup_fd < 0 {
        return Err(format!("dup_failed:{}", last_errno()));
    }
    // SAFETY: `dup_fd` is a valid directory fd; rewind to start before reading.
    unsafe {
        libc::lseek(dup_fd, 0, libc::SEEK_SET);
    }
    // SAFETY: `dup_fd` ownership transfers to `fdopendir`.
    let dptr = unsafe { libc::fdopendir(dup_fd) };
    if dptr.is_null() {
        let err = last_errno();
        // SAFETY: Close `dup_fd` if `fdopendir` failed.
        unsafe {
            libc::close(dup_fd);
        }
        return Err(format!("fdopendir_failed:{err}"));
    }
    let mut names = Vec::new();
    let mut read_err: Option<i32> = None;
    loop {
        clear_errno();
        // SAFETY: `dptr` is a valid `DIR*` stream.
        let ent = unsafe { libc::readdir(dptr) };
        if ent.is_null() {
            let err = last_errno();
            if err != 0 {
                read_err = Some(err);
            }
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
    if let Some(err) = read_err {
        return Err(format!("readdir_failed:{err}"));
    }
    names.sort();
    Ok(names)
}

#[cfg(unix)]
pub fn list_verified_dir_names(dir: &VerifiedDir) -> Vec<String> {
    try_list_verified_dir_names(dir).unwrap_or_default()
}
