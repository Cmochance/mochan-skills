//! Safe leaf file I/O, atomic private writes, `fstatat` stat, and directory listing helpers.

use super::{
    FileStatInfo, VerifiedDir, cstr_from_bytes, current_euid, fstat_fd, last_errno,
    validate_clean_abs_path, validate_leaf_name,
};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn open_regular_owned(
    dir: &VerifiedDir,
    name: &str,
) -> Result<Option<(OwnedFd, libc::stat)>, &'static str> {
    validate_leaf_name(name)?;
    let cname = cstr_from_bytes(name.as_bytes())?;
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
    // SAFETY: `dir` is open and `cname` is NUL-terminated.
    let raw_fd = unsafe { libc::openat(dir.as_raw_fd(), cname.as_ptr(), flags) };
    if raw_fd < 0 {
        return match last_errno() {
            libc::ENOENT => Ok(None),
            libc::ELOOP => Err("symlink_leaf"),
            libc::EACCES | libc::EPERM => Err("permission_denied"),
            _ => Err("open_failed"),
        };
    }
    // SAFETY: `raw_fd >= 0` is an owned fd.
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let st = fstat_fd(owned.as_raw_fd()).map_err(|_| "fstat_failed")?;
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err("not_regular_file");
    }
    if st.st_uid != current_euid() {
        return Err("owner_mismatch");
    }
    Ok(Some((owned, st)))
}

fn split_parent_leaf(abs_path: &Path) -> Result<(Option<VerifiedDir>, &str), &'static str> {
    validate_clean_abs_path(abs_path.to_str().ok_or("invalid_path")?)?;
    let parent = abs_path.parent().ok_or("invalid_path")?;
    let leaf = abs_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("invalid_path")?;
    match VerifiedDir::open_existing(parent) {
        Ok(d) => Ok((Some(d), leaf)),
        Err("not_found") => Ok((None, leaf)),
        Err(e) => Err(e),
    }
}

pub fn read_regular_owned_in_dir(
    dir: &VerifiedDir,
    name: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, &'static str> {
    let Some((owned, st)) = open_regular_owned(dir, name)? else {
        return Ok(None);
    };
    if st.st_size < 0 || (st.st_size as usize) > max_bytes {
        return Err("file_too_large");
    }
    let mut file = File::from(owned);
    let mut buf = Vec::with_capacity((st.st_size as usize).min(65_536));
    (&mut file)
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|_| "read_failed")?;
    if buf.len() > max_bytes {
        return Err("file_too_large");
    }
    Ok(Some(buf))
}

pub fn read_regular_owned_private_in_dir(
    dir: &VerifiedDir,
    name: &str,
    max_bytes: usize,
) -> Result<Option<(Vec<u8>, FileStatInfo)>, &'static str> {
    let Some((owned, st)) = open_regular_owned(dir, name)? else {
        return Ok(None);
    };
    if (st.st_mode & 0o7777) != 0o600 {
        return Err("insecure_file_permissions");
    }
    if st.st_size < 0 || (st.st_size as usize) > max_bytes {
        return Err("file_too_large");
    }
    let stat_info = FileStatInfo {
        exists: true,
        is_regular: true,
        len: st.st_size.max(0) as u64,
        mtime_ns: (st.st_mtime as i128) * 1_000_000_000 + (st.st_mtime_nsec as i128),
        #[allow(clippy::unnecessary_cast)]
        dev: st.st_dev as u64,
        #[allow(clippy::unnecessary_cast)]
        ino: st.st_ino as u64,
    };
    let mut file = File::from(owned);
    let mut buf = Vec::with_capacity((st.st_size as usize).min(65_536));
    (&mut file)
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|_| "read_failed")?;
    if buf.len() > max_bytes {
        return Err("file_too_large");
    }
    Ok(Some((buf, stat_info)))
}

pub fn read_regular_owned_utf8(
    abs_path: &Path,
    max_bytes: usize,
) -> Result<Option<String>, &'static str> {
    let (Some(dir), leaf) = split_parent_leaf(abs_path)? else {
        return Ok(None);
    };
    let Some(bytes) = read_regular_owned_in_dir(&dir, leaf, max_bytes)? else {
        return Ok(None);
    };
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| "invalid_utf8")
}

pub fn read_regular_head(
    abs_path: &Path,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, &'static str> {
    let (Some(dir), leaf) = split_parent_leaf(abs_path)? else {
        return Ok(None);
    };
    let Some((owned, st)) = open_regular_owned(&dir, leaf)? else {
        return Ok(None);
    };
    let cap = usize::try_from(st.st_size.max(0))
        .unwrap_or(max_bytes)
        .min(max_bytes);
    let mut buf = Vec::with_capacity(cap);
    (&mut File::from(owned))
        .take(max_bytes as u64)
        .read_to_end(&mut buf)
        .map_err(|_| "read_failed")?;
    Ok(Some(buf))
}

pub fn stat_entry_nofollow(dir: &VerifiedDir, name: &str) -> Result<FileStatInfo, &'static str> {
    validate_leaf_name(name)?;
    let cname = cstr_from_bytes(name.as_bytes())?;
    let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `dir` is open and `cname` is NUL-terminated.
    let rc = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            cname.as_ptr(),
            st.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return match last_errno() {
            libc::ENOENT => Ok(FileStatInfo::default()),
            libc::EACCES | libc::EPERM => Err("permission_denied"),
            _ => Err("stat_failed"),
        };
    }
    // SAFETY: `fstatat` succeeded.
    let st = unsafe { st.assume_init() };
    Ok(FileStatInfo {
        exists: true,
        is_regular: (st.st_mode & libc::S_IFMT) == libc::S_IFREG,
        len: st.st_size.max(0) as u64,
        mtime_ns: (st.st_mtime as i128) * 1_000_000_000 + (st.st_mtime_nsec as i128),
        #[allow(clippy::unnecessary_cast)]
        dev: st.st_dev as u64,
        #[allow(clippy::unnecessary_cast)]
        ino: st.st_ino as u64,
    })
}

pub fn stat_path_nofollow(abs_path: &Path) -> Result<FileStatInfo, &'static str> {
    let (Some(dir), leaf) = split_parent_leaf(abs_path)? else {
        return Ok(FileStatInfo::default());
    };
    stat_entry_nofollow(&dir, leaf)
}

pub fn write_temp_file_in_dir(
    dir: &VerifiedDir,
    prefix: &str,
    content: &[u8],
    mode: u32,
) -> Result<String, String> {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = format!(".{prefix}-{}-{seq}.tmp", std::process::id());
    let cname = cstr_from_bytes(name.as_bytes()).map_err(str::to_string)?;
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `dir` is open and `cname` is NUL-terminated.
    let raw_fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            cname.as_ptr(),
            flags,
            (mode & 0o777) as libc::c_uint,
        )
    };
    if raw_fd < 0 {
        return Err(format!("open_tmp_failed:{}", last_errno()));
    }
    // SAFETY: `raw_fd >= 0` is an owned fd.
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let _ = unsafe { libc::fchmod(owned.as_raw_fd(), (mode & 0o777) as libc::mode_t) };
    let mut file = File::from(owned);
    if let Err(e) = file.write_all(content).and_then(|()| file.sync_all()) {
        let _ = unsafe { libc::unlinkat(dir.as_raw_fd(), cname.as_ptr(), 0) };
        return Err(format!("write_tmp_failed:{e}"));
    }
    Ok(name)
}

pub fn write_private_atomic(dir: &VerifiedDir, name: &str, content: &[u8]) -> Result<(), String> {
    validate_leaf_name(name).map_err(str::to_string)?;
    let tmp = write_temp_file_in_dir(dir, "watchdog-state", content, 0o600)?;
    let ctmp = cstr_from_bytes(tmp.as_bytes()).map_err(str::to_string)?;
    let cdst = cstr_from_bytes(name.as_bytes()).map_err(str::to_string)?;
    // SAFETY: Atomic rename inside verified `dir`.
    let rc = unsafe {
        libc::renameat(
            dir.as_raw_fd(),
            ctmp.as_ptr(),
            dir.as_raw_fd(),
            cdst.as_ptr(),
        )
    };
    if rc != 0 {
        let err = last_errno();
        let _ = unsafe { libc::unlinkat(dir.as_raw_fd(), ctmp.as_ptr(), 0) };
        return Err(format!("renameat_failed:{err}"));
    }
    dir.fsync();
    Ok(())
}

pub fn unlink_if_exists(dir: &VerifiedDir, name: &str) -> Result<(), String> {
    validate_leaf_name(name).map_err(str::to_string)?;
    let cname = cstr_from_bytes(name.as_bytes()).map_err(str::to_string)?;
    // SAFETY: `dir` is open and `cname` is NUL-terminated.
    let rc = unsafe { libc::unlinkat(dir.as_raw_fd(), cname.as_ptr(), 0) };
    if rc != 0 && last_errno() != libc::ENOENT {
        return Err(format!("unlinkat_failed:{}", last_errno()));
    }
    dir.fsync();
    Ok(())
}

fn clear_errno() {
    #[cfg(target_os = "macos")]
    // SAFETY: Thread-local errno pointer on macOS.
    unsafe {
        *libc::__error() = 0;
    }
    #[cfg(target_os = "linux")]
    // SAFETY: Thread-local errno pointer on Linux.
    unsafe {
        *libc::__errno_location() = 0;
    }
}

pub fn try_list_verified_dir_names(dir: &VerifiedDir) -> Result<Vec<String>, String> {
    let dot = cstr_from_bytes(b".").map_err(str::to_string)?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
    // SAFETY: Opens a fresh directory stream fd for `.` inside verified `dir`.
    let dup_fd = unsafe { libc::openat(dir.as_raw_fd(), dot.as_ptr(), flags) };
    if dup_fd < 0 {
        return Err(format!("openat_dot_failed:{}", last_errno()));
    }
    // SAFETY: `fdopendir` takes ownership of `dup_fd` on success.
    let dptr = unsafe { libc::fdopendir(dup_fd) };
    if dptr.is_null() {
        let err = last_errno();
        unsafe {
            libc::close(dup_fd);
        }
        return Err(format!("fdopendir_failed:{err}"));
    }
    let (mut names, mut read_err) = (Vec::new(), None);
    loop {
        clear_errno();
        // SAFETY: `dptr` is a valid `DIR*`.
        let ent = unsafe { libc::readdir(dptr) };
        if ent.is_null() {
            let err = last_errno();
            if err != 0 {
                read_err = Some(err);
            }
            break;
        }
        // SAFETY: `d_name` is NUL-terminated.
        if let Ok(s) = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) }.to_str()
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
