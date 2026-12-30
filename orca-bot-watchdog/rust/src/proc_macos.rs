//! macOS native `libproc` + `KERN_PROCARGS2` + `mach_timebase_info` process snapshot.

use super::{
    RawProcInfo, canonical_or_raw, decode_procargs2_bytes, detect_xdg_cargo_lock, is_codex_jsonl,
};
use crate::model::{IncompleteReason, WritableOpenFile};
use std::mem::{size_of, size_of_val};
use std::path::{Path, PathBuf};

const PROC_ALL_PIDS: u32 = 1;
const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;
const FWRITE: u32 = 0x0002;

#[repr(C)]
struct ProcFileInfo {
    fi_openflags: u32,
    fi_status: u32,
    fi_offset: libc::off_t,
    fi_type: i32,
    fi_guardflags: u32,
}

#[repr(C)]
struct VnodeFdInfoWithPath {
    pfi: ProcFileInfo,
    pvip: libc::vnode_info_path,
}

#[repr(C)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

unsafe extern "C" {
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> libc::c_int;
}

fn pidinfo_struct<T>(pid: libc::c_int, flavor: libc::c_int) -> Option<T> {
    let mut val: T = unsafe { std::mem::zeroed() };
    let sz = size_of::<T>() as libc::c_int;
    let r = unsafe { libc::proc_pidinfo(pid, flavor, 0, (&mut val as *mut T).cast(), sz) };
    (r == sz).then_some(val)
}

fn vip_path(buf: &[[libc::c_char; 32]; 32]) -> Option<PathBuf> {
    // SAFETY: `buf` is a contiguous 1024-byte `vip_path` array.
    let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), size_of_val(buf)) };
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    if end == 0 {
        return None;
    }
    std::str::from_utf8(&bytes[..end])
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn parse_procargs2(pid: libc::c_int) -> (String, Vec<String>, Option<String>) {
    const MAX_PROCARGS_BYTES: usize = 2 * 1024 * 1024;
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    for _ in 0..3 {
        let mut est: libc::size_t = 0;
        let ok_sz = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                std::ptr::null_mut(),
                &mut est,
                std::ptr::null_mut(),
                0,
            )
        } == 0;
        if !ok_sz || !(4..=MAX_PROCARGS_BYTES).contains(&est) {
            return (String::new(), Vec::new(), None);
        }
        let cap = est.saturating_add(4096).min(MAX_PROCARGS_BYTES);
        let mut buf = vec![0u8; cap];
        let mut read_len: libc::size_t = cap;
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                buf.as_mut_ptr().cast(),
                &mut read_len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc == 0 {
            if read_len < 4 || read_len > buf.len() {
                return (String::new(), Vec::new(), None);
            }
            buf.truncate(read_len);
            return decode_procargs2_bytes(&buf);
        }
        if unsafe { *libc::__error() } != libc::ENOMEM {
            break;
        }
    }
    (String::new(), Vec::new(), None)
}

fn inspect_pid_fds(
    pid: libc::c_int,
    codex_canon: &Path,
    codex_dir: &Path,
    xdg_canon: &Path,
    xdg_home: &Path,
) -> (Vec<WritableOpenFile>, Vec<String>) {
    let (mut writable_files, mut open_lock_paths) = (Vec::new(), Vec::new());
    let fdb = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    if fdb <= 0 {
        return (writable_files, open_lock_paths);
    }
    let cap = (fdb as usize / size_of::<libc::proc_fdinfo>()).min(2048);
    let mut fds: Vec<libc::proc_fdinfo> = vec![unsafe { std::mem::zeroed() }; cap];
    let fg = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            fds.as_mut_ptr().cast(),
            (fds.len() * size_of::<libc::proc_fdinfo>()) as libc::c_int,
        )
    };
    let n = fg.max(0) as usize / size_of::<libc::proc_fdinfo>();
    for ent in &fds[..n] {
        if ent.proc_fdtype != libc::PROX_FDTYPE_VNODE as u32 {
            continue;
        }
        let mut fvi: VnodeFdInfoWithPath = unsafe { std::mem::zeroed() };
        let sz = size_of::<VnodeFdInfoWithPath>() as libc::c_int;
        let r = unsafe {
            libc::proc_pidfdinfo(
                pid,
                ent.proc_fd,
                PROC_PIDFDVNODEPATHINFO,
                (&mut fvi as *mut VnodeFdInfoWithPath).cast(),
                sz,
            )
        };
        if r != sz {
            continue;
        }
        let Some(path) = vip_path(&fvi.pvip.vip_path) else {
            continue;
        };
        if let Some(l) = detect_xdg_cargo_lock(&path, xdg_canon, xdg_home) {
            open_lock_paths.push(l);
        }
        if (fvi.pfi.fi_openflags & FWRITE) != 0 && is_codex_jsonl(&path, codex_canon, codex_dir) {
            writable_files.push(WritableOpenFile {
                dev: fvi.pvip.vip_vi.vi_stat.vst_dev as u64,
                ino: fvi.pvip.vip_vi.vi_stat.vst_ino,
                path,
            });
        }
    }
    (writable_files, open_lock_paths)
}

pub(super) fn snapshot_all(
    codex_dir: &Path,
    xdg_home: &Path,
) -> Result<Vec<RawProcInfo>, IncompleteReason> {
    let mut tb = MachTimebaseInfo { numer: 0, denom: 0 };
    if unsafe { mach_timebase_info(&mut tb) } != 0 || tb.denom == 0 {
        return Err(IncompleteReason::InvalidTimebase);
    }
    let (numer, denom) = (u128::from(tb.numer), u128::from(tb.denom));
    let my_uid = unsafe { libc::geteuid() };
    let (codex_canon, xdg_canon) = (canonical_or_raw(codex_dir), canonical_or_raw(xdg_home));

    let nbytes = unsafe { libc::proc_listpids(PROC_ALL_PIDS, 0, std::ptr::null_mut(), 0) };
    if nbytes <= 0 {
        return Err(IncompleteReason::KernelCallFailed);
    }
    let mut cap = ((nbytes as usize) / size_of::<libc::pid_t>())
        .saturating_add(128)
        .min(131_072);
    let (pids, count) = loop {
        let mut buf = vec![0 as libc::pid_t; cap];
        let buf_bytes = (buf.len() * size_of::<libc::pid_t>()) as libc::c_int;
        let got =
            unsafe { libc::proc_listpids(PROC_ALL_PIDS, 0, buf.as_mut_ptr().cast(), buf_bytes) };
        if got <= 0 {
            return Err(IncompleteReason::KernelCallFailed);
        }
        let got_usize = got as usize;
        if got_usize < buf.len() * size_of::<libc::pid_t>() {
            break (buf, got_usize / size_of::<libc::pid_t>());
        }
        if cap >= 131_072 {
            return Err(IncompleteReason::KernelCallFailed);
        }
        cap = (cap * 2).min(131_072);
    };

    let mut out = Vec::new();
    for &pid in &pids[..count] {
        if pid <= 0 {
            continue;
        }
        let Some(bsd) = pidinfo_struct::<libc::proc_bsdinfo>(pid, libc::PROC_PIDTBSDINFO) else {
            continue;
        };
        if bsd.pbi_uid != my_uid {
            continue;
        }
        let Some(task) = pidinfo_struct::<libc::proc_taskinfo>(pid, libc::PROC_PIDTASKINFO) else {
            continue;
        };
        let raw_ticks =
            u128::from(task.pti_total_user).saturating_add(u128::from(task.pti_total_system));
        let cpu_total_ns =
            ((raw_ticks.saturating_mul(numer)) / denom).min(u128::from(u64::MAX)) as u64;
        let start_time_us = bsd
            .pbi_start_tvsec
            .saturating_mul(1_000_000)
            .saturating_add(bsd.pbi_start_tvusec);
        let (exe_path, argv, session_env_id) = parse_procargs2(pid);
        let cwd_path = pidinfo_struct::<libc::proc_vnodepathinfo>(pid, libc::PROC_PIDVNODEPATHINFO)
            .and_then(|v| vip_path(&v.pvi_cdir.vip_path));
        let (writable_files, open_lock_paths) =
            inspect_pid_fds(pid, &codex_canon, codex_dir, &xdg_canon, xdg_home);
        out.push(RawProcInfo {
            pid: pid as u32,
            ppid: bsd.pbi_ppid,
            start_time_us,
            exe_path,
            argv,
            session_env_id,
            cpu_total_ns,
            cwd_path,
            writable_files,
            open_lock_paths,
        });
    }
    Ok(out)
}
