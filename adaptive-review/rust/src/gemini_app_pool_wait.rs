//! Zero-power `TriSourceWakeupWatcher` pool slot waiter with `PoolDiskFingerprint`
//! anti-`.orca-browser.lock` self-wakeup filtering and `diag_signal` short coalescing
//! (submodule of `gemini_app_pool`).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use crate::gemini_app_wakeup::TriSourceWakeupWatcher;
use crate::project_lease::collect_matching_lease_keys_for_slot;
use crate::project_thread::project_thread_file_path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FileStamp {
    len: u64,
    mtime_nanos: u128,
    #[cfg(unix)]
    ino: u64,
}

/// Snapshot of relevant state/lease file stamps in `state_dir`, ignoring dotfiles such as
/// `.orca-browser.lock` so releasing `BrowserLockGuard` never causes a self-wakeup spin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PoolDiskFingerprint {
    stamps: BTreeMap<String, Option<FileStamp>>,
}

impl PoolDiskFingerprint {
    pub(super) fn stamp_of(path: &Path) -> Option<FileStamp> {
        let meta = fs::metadata(path).ok()?;
        let mtime_nanos = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        #[cfg(unix)]
        let ino = {
            use std::os::unix::fs::MetadataExt;
            meta.ino()
        };
        Some(FileStamp {
            len: meta.len(),
            mtime_nanos,
            #[cfg(unix)]
            ino,
        })
    }

    pub(super) fn capture(
        state_dir: &Path,
        spath: &Path,
        base_project: &str,
        candidate_slots: &[String],
    ) -> Self {
        let mut stamps = BTreeMap::new();
        if let Some(name) = spath.file_name().and_then(|n| n.to_str()) {
            stamps.insert(name.to_string(), Self::stamp_of(spath));
        }
        for slot in candidate_slots {
            for key in collect_matching_lease_keys_for_slot(state_dir, base_project, slot) {
                let lp = project_thread_file_path(state_dir, &key);
                if let Some(name) = lp.file_name().and_then(|n| n.to_str()) {
                    stamps.insert(name.to_string(), Self::stamp_of(&lp));
                }
            }
        }
        if let Ok(entries) = fs::read_dir(state_dir) {
            for ent in entries.flatten() {
                let Some(name) = ent.file_name().to_str().map(ToOwned::to_owned) else {
                    continue;
                };
                if name.starts_with('.') {
                    continue;
                }
                if name.ends_with(".state.json") || name.ends_with(".project-thread.json") {
                    stamps
                        .entry(name)
                        .or_insert_with(|| Self::stamp_of(&ent.path()));
                }
            }
        }
        Self { stamps }
    }
}

/// Block zero-power on `TriSourceWakeupWatcher` until a real disk state/lease fingerprint change,
/// `Gemini.app` process exit, coalesced diagnostic lifecycle signal, safety-net timer, or overall
/// `wait_deadline` arrives. Real disk changes and process exit bypass `diag_coalesce_win` immediately.
#[allow(clippy::too_many_arguments)]
pub(super) fn wait_for_pool_slot_change(
    state_dir: &Path,
    base_project: &str,
    spath: &Path,
    candidate_slots: &[String],
    mut watcher: Option<TriSourceWakeupWatcher>,
    fp_before: &PoolDiskFingerprint,
    wait_deadline: Instant,
    safety_net_interval: Duration,
    diag_coalesce_win: Duration,
) {
    let next_safety_net = Instant::now() + safety_net_interval;
    let mut diag_coalesce_deadline: Option<Instant> = None;

    loop {
        let now = Instant::now();
        if now >= wait_deadline
            || now >= next_safety_net
            || diag_coalesce_deadline.is_some_and(|d| now >= d)
        {
            return;
        }
        let mut wake_at = wait_deadline.min(next_safety_net);
        if let Some(d) = diag_coalesce_deadline {
            wake_at = wake_at.min(d);
        }
        let rem = wake_at.saturating_duration_since(now);
        if let Some(ref mut w) = watcher {
            match w.wait_next(rem) {
                Ok(wake) => {
                    if wake.process_exited {
                        return;
                    }
                    if wake.turn_dir_event {
                        let fp_now = PoolDiskFingerprint::capture(
                            state_dir,
                            spath,
                            base_project,
                            candidate_slots,
                        );
                        if fp_now != *fp_before {
                            return;
                        }
                    }
                    if wake.diag_signal.is_some() && diag_coalesce_deadline.is_none() {
                        let capped = (Instant::now() + diag_coalesce_win)
                            .min(wait_deadline)
                            .min(next_safety_net);
                        diag_coalesce_deadline = Some(capped);
                    }
                }
                Err(_) => {
                    thread::sleep(rem.min(Duration::from_millis(500)));
                    return;
                }
            }
        } else {
            thread::sleep(rem.min(Duration::from_millis(500)));
            return;
        }
    }
}
