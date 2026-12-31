//! Standalone `run` drain loop with write-settle re-read, out-of-lock `state_lock_busy`
//! retries, bounded backoff sleep (`<= 22s`), and `45s` new-step start cap.

#![cfg(unix)]

use crate::ProbeCommand;
use crate::config::{
    ProbeRequest, ProbeResponse, UnitOutcome, load_effective_config_readonly,
    validate_clean_abs_path,
};
use crate::execute_request_with_options;
use crate::launchd::compute_watch_paths_and_hash;
use crate::orca_send::CuratorSender;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const EXIT_TEMPFAIL: i32 = 75;

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub startup: bool,
    pub manual: bool,
    pub enforce_quiet_period: bool,
    pub max_steps: usize,
    pub watch_hash_env: Option<String>,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            startup: false,
            manual: false,
            enforce_quiet_period: false,
            max_steps: 16,
            watch_hash_env: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RunPolicy {
    pub lock_retry_delays_ms: [u64; 3],
    pub max_backoff_sleeps: usize,
    pub max_backoff_wait_ms: u64,
    pub max_cumulative_backoff_sleep_ms: u64,
    pub max_new_step_elapsed_ms: u64,
    pub write_settle_recent_ms: u64,
    pub write_settle_poll_ms: u64,
    pub write_settle_cap_ms: u64,
}

impl Default for RunPolicy {
    fn default() -> Self {
        Self {
            lock_retry_delays_ms: [300, 800, 1_500],
            max_backoff_sleeps: 2,
            max_backoff_wait_ms: 16_000,
            max_cumulative_backoff_sleep_ms: 22_000,
            max_new_step_elapsed_ms: 45_000,
            write_settle_recent_ms: 300,
            write_settle_poll_ms: 200,
            write_settle_cap_ms: 600,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunSummary {
    pub ok: bool,
    pub status: String,
    pub exit_code: i32,
    pub steps_executed: usize,
    pub dispatched_count: usize,
    pub failed_count: usize,
    pub retryable: bool,
    pub has_more_pending: bool,
    pub watch_paths_stale: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(default)]
    pub units: Vec<UnitOutcome>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    size: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
}

fn read_regular_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    Some(FileStamp {
        size: meta.len(),
        mtime_sec: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
    })
}

fn is_stamp_recent(stamp: FileStamp, now_ms: u128, recent_ms: u64) -> bool {
    if stamp.mtime_sec < 0 {
        return false;
    }
    let mtime_ms = (stamp.mtime_sec as u128)
        .saturating_mul(1_000)
        .saturating_add((stamp.mtime_nsec.max(0) as u128) / 1_000_000);
    if mtime_ms >= now_ms {
        mtime_ms.saturating_sub(now_ms) <= 1_000
    } else {
        now_ms.saturating_sub(mtime_ms) < (recent_ms as u128)
    }
}

pub(crate) fn is_target_within_quiet_period(
    path: &Path,
    now_ms: u128,
    quiet_period_secs: u64,
) -> bool {
    if quiet_period_secs == 0 {
        return false;
    }
    let Some(stamp) = read_regular_stamp(path) else {
        return false;
    };
    is_stamp_recent(stamp, now_ms, quiet_period_secs.saturating_mul(1_000))
}

/// Waits up to `cap_ms` for any recently modified (`mtime < recent_ms`) regular target files
/// to stabilize across consecutive `(size, mtime_sec, mtime_nsec)` readings.
pub fn wait_for_recent_writes_to_settle(
    paths: &[PathBuf],
    recent_ms: u64,
    poll_ms: u64,
    cap_ms: u64,
) {
    if paths.is_empty() || recent_ms == 0 || poll_ms == 0 || cap_ms == 0 {
        return;
    }
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut watched: Vec<(PathBuf, Option<FileStamp>)> = paths
        .iter()
        .filter_map(|p| {
            let st = read_regular_stamp(p)?;
            is_stamp_recent(st, now_ms, recent_ms).then_some((p.clone(), Some(st)))
        })
        .collect();
    if watched.is_empty() {
        return;
    }
    let mut waited = 0u64;
    while waited < cap_ms {
        let step = poll_ms.min(cap_ms - waited);
        thread::sleep(Duration::from_millis(step));
        waited += step;
        let mut all_stable = true;
        for (p, prev) in &mut watched {
            let cur = read_regular_stamp(p);
            if cur != *prev {
                *prev = cur;
                all_stable = false;
            }
        }
        if all_stable {
            break;
        }
    }
}

fn check_watch_paths_stale(req_base: &ProbeRequest, watch_hash_env: Option<&str>) -> bool {
    let Some(expected) = watch_hash_env.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let Ok(home_dir) = validate_clean_abs_path(req_base.home_dir.trim()) else {
        return false;
    };
    let Ok(state_dir) = validate_clean_abs_path(req_base.state_dir.trim()) else {
        return false;
    };
    match compute_watch_paths_and_hash(req_base, home_dir, state_dir) {
        Ok((_, actual)) => actual != expected,
        Err(_) => false,
    }
}

fn collect_settle_paths(req_base: &ProbeRequest) -> Vec<PathBuf> {
    let Ok(home_dir) = validate_clean_abs_path(req_base.home_dir.trim()) else {
        return Vec::new();
    };
    let Ok(state_dir) = validate_clean_abs_path(req_base.state_dir.trim()) else {
        return Vec::new();
    };
    let Ok((eff, _, _)) = load_effective_config_readonly(req_base, None, home_dir, state_dir)
    else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    if eff.global_enabled {
        for t in &eff.global_targets {
            paths.push(t.path.clone());
        }
    }
    for r in &eff.repos {
        if r.enabled {
            paths.push(r.repo_path.join("AGENTS.md"));
        }
    }
    paths
}

fn build_summary(
    status: &str,
    exit_code: i32,
    ok: bool,
    steps_executed: usize,
    dispatched_count: usize,
    watch_paths_stale: bool,
    last: &ProbeResponse,
) -> RunSummary {
    RunSummary {
        ok,
        status: status.to_string(),
        exit_code,
        steps_executed,
        dispatched_count,
        failed_count: last.failed_count,
        retryable: last.retryable || exit_code == EXIT_TEMPFAIL,
        has_more_pending: last.has_more_pending,
        watch_paths_stale,
        error_code: last.error_code.clone(),
        last_error: last.last_error.clone(),
        retry_after_ms: last.retry_after_ms,
        units: last.units.clone(),
    }
}

/// Core drain/retry loop parameterized with injectable execution, sleep, and monotonic clock hooks.
pub fn execute_run_loop_with_hooks<FExec, FSleep, FNow>(
    req_base: &ProbeRequest,
    opts: &RunOptions,
    policy: &RunPolicy,
    mut exec_fn: FExec,
    mut sleep_fn: FSleep,
    mut now_fn: FNow,
) -> RunSummary
where
    FExec: FnMut(ProbeCommand, &ProbeRequest) -> ProbeResponse,
    FSleep: FnMut(u64),
    FNow: FnMut() -> u64,
{
    let start_ms = now_fn();
    let max_steps = opts.max_steps.clamp(1, 64);
    let watch_paths_stale = check_watch_paths_stale(req_base, opts.watch_hash_env.as_deref());

    let mut total_steps = 0usize;
    let mut total_dispatched = 0usize;
    let mut backoff_sleeps_done = 0usize;
    let mut cumulative_backoff_sleep_ms = 0u64;
    let mut batch_idx = 0usize;
    let mut last_resp: Option<ProbeResponse> = None;

    loop {
        let mut batch_excluded: BTreeSet<String> = BTreeSet::new();
        let mut batch_covered_fps: BTreeSet<String> = BTreeSet::new();
        let mut steps_in_batch = 0usize;
        let mut stopped_by_time_cap = false;
        let mut stopped_by_lock_busy = false;

        while steps_in_batch < max_steps {
            if total_steps > 0
                && now_fn().saturating_sub(start_ms) >= policy.max_new_step_elapsed_ms
            {
                stopped_by_time_cap = true;
                break;
            }

            let cmd = if batch_idx == 0 && opts.manual {
                ProbeCommand::ManualSync
            } else if batch_idx == 0 && steps_in_batch == 0 && opts.startup {
                ProbeCommand::StartupSync
            } else {
                ProbeCommand::SyncNow
            };

            let mut step_req = req_base.clone();
            step_req.max_dispatches_per_run = 1;
            step_req.exclude_unit_ids = batch_excluded.iter().cloned().collect();
            step_req.manual_covered_fingerprints = batch_covered_fps.iter().cloned().collect();

            let mut resp = exec_fn(cmd, &step_req);
            let mut lock_retry_idx = 0usize;
            while resp.error_code.as_deref() == Some("state_lock_busy")
                && lock_retry_idx < policy.lock_retry_delays_ms.len()
            {
                let delay = policy.lock_retry_delays_ms[lock_retry_idx];
                if now_fn().saturating_sub(start_ms).saturating_add(delay)
                    >= policy.max_new_step_elapsed_ms
                {
                    break;
                }
                sleep_fn(delay);
                lock_retry_idx += 1;
                resp = exec_fn(cmd, &step_req);
            }

            steps_in_batch += 1;
            total_steps += 1;
            total_dispatched += resp.dispatched_count;

            if resp.error_code.as_deref() == Some("state_lock_busy") {
                last_resp = Some(resp);
                stopped_by_lock_busy = true;
                break;
            }

            for uid in &resp.attempted_unit_ids {
                batch_excluded.insert(uid.clone());
            }
            if let Some(ref fp) = resp.delivered_breach_fingerprint {
                batch_covered_fps.insert(fp.clone());
            }

            let has_more = resp.has_more_pending;
            let no_progress = resp.attempted_unit_ids.is_empty();
            last_resp = Some(resp);

            if !has_more || no_progress {
                break;
            }
        }

        let Some(ref resp) = last_resp else {
            let empty = ProbeResponse::error("run_loop_empty", "no step executed", false);
            return build_summary(
                "error",
                1,
                false,
                total_steps,
                total_dispatched,
                watch_paths_stale,
                &empty,
            );
        };

        if stopped_by_time_cap || stopped_by_lock_busy {
            return build_summary(
                "pending_retry",
                EXIT_TEMPFAIL,
                false,
                total_steps,
                total_dispatched,
                watch_paths_stale,
                resp,
            );
        }

        if steps_in_batch >= max_steps && resp.has_more_pending {
            return build_summary(
                "drain_step_limit",
                EXIT_TEMPFAIL,
                false,
                total_steps,
                total_dispatched,
                watch_paths_stale,
                resp,
            );
        }

        if let Some(wait_ms) = resp.retry_after_ms {
            let sleep_ms = wait_ms.saturating_add(100);
            let within_budget = wait_ms <= policy.max_backoff_wait_ms
                && backoff_sleeps_done < policy.max_backoff_sleeps
                && cumulative_backoff_sleep_ms.saturating_add(sleep_ms)
                    <= policy.max_cumulative_backoff_sleep_ms
                && now_fn().saturating_sub(start_ms).saturating_add(sleep_ms)
                    < policy.max_new_step_elapsed_ms;
            if within_budget {
                sleep_fn(sleep_ms);
                backoff_sleeps_done += 1;
                cumulative_backoff_sleep_ms += sleep_ms;
                batch_idx += 1;
                continue;
            }
            return build_summary(
                "pending_retry",
                EXIT_TEMPFAIL,
                false,
                total_steps,
                total_dispatched,
                watch_paths_stale,
                resp,
            );
        }

        if resp.ok {
            return build_summary(
                "ok",
                0,
                true,
                total_steps,
                total_dispatched,
                watch_paths_stale,
                resp,
            );
        }
        if resp.retryable {
            return build_summary(
                "pending_retry",
                EXIT_TEMPFAIL,
                false,
                total_steps,
                total_dispatched,
                watch_paths_stale,
                resp,
            );
        }
        return build_summary(
            "error",
            1,
            false,
            total_steps,
            total_dispatched,
            watch_paths_stale,
            resp,
        );
    }
}

/// Runs the standalone drain loop against the real filesystem, state lock, and `sender`.
pub fn execute_run_loop(
    req_base: &ProbeRequest,
    opts: &RunOptions,
    policy: &RunPolicy,
    sender: &dyn CuratorSender,
) -> RunSummary {
    let settle_paths = collect_settle_paths(req_base);
    wait_for_recent_writes_to_settle(
        &settle_paths,
        policy.write_settle_recent_ms,
        policy.write_settle_poll_ms,
        policy.write_settle_cap_ms,
    );
    let started = Instant::now();
    execute_run_loop_with_hooks(
        req_base,
        opts,
        policy,
        |cmd, req| {
            execute_request_with_options(
                cmd,
                req,
                opts.enforce_quiet_period && cmd == ProbeCommand::SyncNow,
                sender,
            )
        },
        |ms| thread::sleep(Duration::from_millis(ms)),
        || started.elapsed().as_millis() as u64,
    )
}
