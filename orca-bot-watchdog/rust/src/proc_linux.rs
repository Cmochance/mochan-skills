//! Linux native `/proc` + `fdinfo` octal flags process snapshot.

use super::{
    RawProcInfo, canonical_or_raw, detect_xdg_cargo_lock, is_codex_jsonl, parse_env_session_id,
};
use crate::model::{IncompleteReason, WritableOpenFile};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

fn parse_euid(txt: &str) -> Option<u32> {
    txt.lines()
        .find_map(|l| l.strip_prefix("Uid:"))?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

fn parse_stat(txt: &str) -> Option<(u32, u64, u64)> {
    let cols: Vec<&str> = txt.get(txt.rfind(')')? + 2..)?.split_whitespace().collect();
    if cols.len() <= 19 {
        return None;
    }
    let ppid = cols[1].parse().ok()?;
    let cpu = cols[11]
        .parse::<u64>()
        .ok()?
        .saturating_add(cols[12].parse().ok()?);
    let start = cols[19].parse().ok()?;
    Some((ppid, cpu, start))
}

fn is_fd_writable(txt: &str) -> bool {
    txt.lines()
        .find_map(|l| l.strip_prefix("flags:"))
        .is_some_and(|raw| {
            u32::from_str_radix(raw.trim(), 8).is_ok_and(|fl| {
                let acc = fl & (libc::O_ACCMODE as u32);
                acc == (libc::O_WRONLY as u32) || acc == (libc::O_RDWR as u32)
            })
        })
}

pub(super) fn snapshot_all(
    codex_dir: &Path,
    xdg_home: &Path,
) -> Result<Vec<RawProcInfo>, IncompleteReason> {
    let tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if tck <= 0 {
        return Err(IncompleteReason::InvalidTimebase);
    }
    let (tck, my_uid) = (tck as u128, unsafe { libc::geteuid() });
    let (codex_canon, xdg_canon) = (canonical_or_raw(codex_dir), canonical_or_raw(xdg_home));
    let mut out = Vec::new();
    for ent in fs::read_dir("/proc")
        .map_err(|_| IncompleteReason::KernelCallFailed)?
        .flatten()
    {
        let Ok(pid) = ent.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let pdir = ent.path();
        if fs::read_to_string(pdir.join("status"))
            .ok()
            .and_then(|s| parse_euid(&s))
            != Some(my_uid)
        {
            continue;
        }
        let Some((ppid, cpu_t, start_t)) = fs::read_to_string(pdir.join("stat"))
            .ok()
            .and_then(|s| parse_stat(&s))
        else {
            continue;
        };
        let cpu_total_ns =
            ((u128::from(cpu_t) * 1_000_000_000) / tck).min(u128::from(u64::MAX)) as u64;
        let start_time_us = ((u128::from(start_t) * 1_000_000) / tck).max(1) as u64;
        let exe_path = fs::read_link(pdir.join("exe"))
            .ok()
            .map(|p| {
                let s = p.to_string_lossy();
                s.strip_suffix(" (deleted)").unwrap_or(&s).to_string()
            })
            .unwrap_or_default();
        let argv = fs::read(pdir.join("cmdline"))
            .ok()
            .map(|b| {
                b.split(|&c| c == 0)
                    .take(2)
                    .filter(|s| !s.is_empty())
                    .map(|s| String::from_utf8_lossy(s).to_string())
                    .collect()
            })
            .unwrap_or_default();
        let session_env_id = fs::read(pdir.join("environ"))
            .ok()
            .and_then(|b| parse_env_session_id(&b));
        let cwd_path = fs::read_link(pdir.join("cwd")).ok();
        let (mut writable_files, mut open_lock_paths) = (Vec::new(), Vec::new());
        if let Ok(fds) = fs::read_dir(pdir.join("fd")) {
            for fd_ent in fds.flatten().take(2048) {
                let Ok(fd_name) = fd_ent.file_name().into_string() else {
                    continue;
                };
                let Ok(target) = fs::read_link(fd_ent.path()) else {
                    continue;
                };
                if let Some(l) = detect_xdg_cargo_lock(&target, &xdg_canon, xdg_home) {
                    open_lock_paths.push(l);
                }
                if is_codex_jsonl(&target, &codex_canon, codex_dir)
                    && fs::read_to_string(pdir.join("fdinfo").join(&fd_name))
                        .is_ok_and(|t| is_fd_writable(&t))
                    && let Ok(meta) = fs::symlink_metadata(&target)
                    && meta.file_type().is_file()
                {
                    writable_files.push(WritableOpenFile {
                        dev: meta.dev(),
                        ino: meta.ino(),
                        path: target,
                    });
                }
            }
        }
        out.push(RawProcInfo {
            pid,
            ppid,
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
