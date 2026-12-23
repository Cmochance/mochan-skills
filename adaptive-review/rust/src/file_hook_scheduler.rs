//! Six-clock monotonic scheduler for `Gemini.app` tri-source file-hook waiting:
//! independent `overall_deadline`, dynamic `next_watchdog_at`, first-signal fixed-window
//! `pending_diag_probe_at`, orthogonal `next_proc_exit_recheck_at`, anti-compression
//! `next_strike_at`, and anti-spin `next_stall_check_at`.

use std::time::{Duration, Instant};

use crate::config::WebConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitTimingPolicy {
    pub watchdog_with_diag: Duration,
    pub watchdog_without_diag: Duration,
    pub diag_coalesce_window: Duration,
    pub strike_confirm_interval: Duration,
    pub stall_threshold: Duration,
    pub stall_recheck_interval: Duration,
}

impl WaitTimingPolicy {
    pub fn from_config(cfg: &WebConfig) -> Self {
        if cfg.poll_interval_ms <= 200 {
            Self {
                watchdog_with_diag: Duration::from_secs(30),
                watchdog_without_diag: Duration::from_millis(cfg.poll_interval_ms.clamp(25, 100)),
                diag_coalesce_window: Duration::from_millis(60),
                strike_confirm_interval: Duration::from_millis(30),
                stall_threshold: Duration::from_millis(600),
                stall_recheck_interval: Duration::from_millis(120),
            }
        } else {
            Self {
                watchdog_with_diag: Duration::from_secs(300),
                watchdog_without_diag: Duration::from_secs(30),
                diag_coalesce_window: Duration::from_millis(200),
                strike_confirm_interval: Duration::from_secs(1),
                stall_threshold: Duration::from_secs(45),
                stall_recheck_interval: Duration::from_secs(15),
            }
        }
    }
}

pub(crate) struct WaitScheduler {
    policy: WaitTimingPolicy,
    diag_healthy: bool,
    overall_deadline: Instant,
    next_watchdog_at: Instant,
    pending_diag_probe_at: Option<Instant>,
    next_proc_exit_recheck_at: Option<Instant>,
    next_strike_at: Option<Instant>,
    next_stall_check_at: Option<Instant>,
    last_probe_at: Option<Instant>,
    last_partial_bytes: Option<u64>,
    partial_stall_since: Option<Instant>,
    missing_file_strikes: usize,
}

impl WaitScheduler {
    pub(crate) fn new(
        now: Instant,
        overall_deadline: Instant,
        policy: WaitTimingPolicy,
        diag_healthy: bool,
        had_initial_probe: bool,
    ) -> Self {
        let cur_wd = if diag_healthy {
            policy.watchdog_with_diag
        } else {
            policy.watchdog_without_diag
        };
        let (last_probe_at, next_watchdog_at) = if had_initial_probe {
            (Some(now), now + cur_wd)
        } else {
            (None, now)
        };
        Self {
            policy,
            diag_healthy,
            overall_deadline,
            next_watchdog_at,
            pending_diag_probe_at: None,
            next_proc_exit_recheck_at: None,
            next_strike_at: None,
            next_stall_check_at: None,
            last_probe_at,
            last_partial_bytes: None,
            partial_stall_since: None,
            missing_file_strikes: 0,
        }
    }

    pub(crate) fn cur_watchdog(&self) -> Duration {
        if self.diag_healthy {
            self.policy.watchdog_with_diag
        } else {
            self.policy.watchdog_without_diag
        }
    }

    pub(crate) fn on_diag_health_changed(&mut self, now: Instant, healthy: bool) {
        if self.diag_healthy && !healthy {
            self.diag_healthy = false;
            let tightened = self
                .last_probe_at
                .map_or(now, |t| t + self.policy.watchdog_without_diag);
            self.next_watchdog_at = self.next_watchdog_at.min(tightened);
        }
    }

    /// Fixed-window coalescing anchored to the FIRST signal in the burst.
    pub(crate) fn on_diag_signal(&mut self, now: Instant) {
        if self.pending_diag_probe_at.is_none() {
            self.pending_diag_probe_at = Some(now + self.policy.diag_coalesce_window);
        }
    }

    pub(crate) fn on_partial_bytes(&mut self, now: Instant, cur_partial: Option<u64>) {
        match cur_partial {
            Some(sz) => {
                self.reset_strikes();
                if self.last_partial_bytes != Some(sz) {
                    self.last_partial_bytes = Some(sz);
                    self.partial_stall_since = Some(now);
                    self.next_stall_check_at = Some(now + self.policy.stall_threshold);
                }
            }
            None => {
                self.last_partial_bytes = None;
                self.partial_stall_since = None;
                self.next_stall_check_at = None;
            }
        }
    }

    pub(crate) fn on_lock_aborted_new_progress(&mut self, now: Instant, cur_bytes: Option<u64>) {
        self.reset_strikes();
        match cur_bytes {
            Some(sz) => {
                self.last_partial_bytes = Some(sz);
                self.partial_stall_since = Some(now);
                self.next_stall_check_at = Some(now + self.policy.stall_threshold);
            }
            None => {
                self.last_partial_bytes = None;
                self.partial_stall_since = None;
                self.next_stall_check_at = None;
            }
        }
    }

    pub(crate) fn has_partial(&self) -> bool {
        self.last_partial_bytes.is_some()
    }

    pub(crate) fn is_proc_exit_recheck_due(&self, now: Instant) -> bool {
        self.next_proc_exit_recheck_at.is_some_and(|t| now >= t)
    }

    pub(crate) fn has_pending_proc_exit_recheck(&self) -> bool {
        self.next_proc_exit_recheck_at.is_some()
    }

    pub(crate) fn schedule_proc_exit_recheck(&mut self, after_probe: Instant) {
        if self.next_proc_exit_recheck_at.is_none() {
            self.next_proc_exit_recheck_at =
                Some(after_probe + self.policy.strike_confirm_interval);
        }
    }

    pub(crate) fn should_probe_now(&self, now: Instant) -> bool {
        now >= self.next_watchdog_at
            || self.pending_diag_probe_at.is_some_and(|t| now >= t)
            || self.is_proc_exit_recheck_due(now)
            || self.next_strike_at.is_some_and(|t| now >= t)
            || self.next_stall_check_at.is_some_and(|t| now >= t)
    }

    pub(crate) fn mark_probe_executed(&mut self, probe_start: Instant, after_probe: Instant) {
        self.last_probe_at = Some(after_probe);
        self.next_watchdog_at = after_probe + self.cur_watchdog();
        if self
            .pending_diag_probe_at
            .is_some_and(|due| probe_start >= due)
        {
            self.pending_diag_probe_at = None;
        }
        if self
            .next_proc_exit_recheck_at
            .is_some_and(|due| probe_start >= due)
        {
            self.next_proc_exit_recheck_at = None;
        }
    }

    pub(crate) fn record_definitive_missing_file(
        &mut self,
        probe_start: Instant,
        after_probe: Instant,
    ) -> usize {
        let can_score =
            self.missing_file_strikes == 0 || self.next_strike_at.is_none_or(|t| probe_start >= t);
        if can_score {
            self.missing_file_strikes += 1;
            if self.missing_file_strikes < 3 {
                self.next_strike_at = Some(after_probe + self.policy.strike_confirm_interval);
            } else {
                self.next_strike_at = None;
            }
        }
        self.missing_file_strikes
    }

    pub(crate) fn reset_strikes(&mut self) {
        self.missing_file_strikes = 0;
        self.next_strike_at = None;
    }

    pub(crate) fn stalled_partial_bytes(&self, now: Instant) -> Option<u64> {
        let sz = self.last_partial_bytes?;
        let since = self.partial_stall_since?;
        (now.saturating_duration_since(since) >= self.policy.stall_threshold).then_some(sz)
    }

    /// Defer the next stall recheck without resetting `partial_stall_since`, preventing `0ms` UI spin.
    pub(crate) fn defer_stall_recheck_if_due(&mut self, after_probe: Instant) {
        if self.last_partial_bytes.is_some()
            && self.next_stall_check_at.is_some_and(|t| after_probe >= t)
        {
            self.next_stall_check_at = Some(after_probe + self.policy.stall_recheck_interval);
        }
    }

    pub(crate) fn is_past_deadline(&self, now: Instant) -> bool {
        now >= self.overall_deadline
    }

    pub(crate) fn next_sleep_duration(&self, now: Instant) -> Duration {
        let earliest = [
            Some(self.overall_deadline),
            Some(self.next_watchdog_at),
            self.pending_diag_probe_at,
            self.next_proc_exit_recheck_at,
            self.next_strike_at,
            self.next_stall_check_at,
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(self.overall_deadline);
        earliest.saturating_duration_since(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_policy() -> WaitTimingPolicy {
        WaitTimingPolicy {
            watchdog_with_diag: Duration::from_secs(300),
            watchdog_without_diag: Duration::from_secs(30),
            diag_coalesce_window: Duration::from_millis(200),
            strike_confirm_interval: Duration::from_secs(1),
            stall_threshold: Duration::from_secs(45),
            stall_recheck_interval: Duration::from_secs(15),
        }
    }

    #[test]
    fn scheduler_early_probe_does_not_cancel_pending_diag_probe() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(600);
        let policy = test_policy();
        let mut sched = WaitScheduler::new(t0, deadline, policy, true, true);

        sched.on_diag_signal(t0);
        let due = t0 + Duration::from_millis(200);

        // Early probe started at t0 + 10ms, ended at t0 + 50ms: must NOT clear `pending_diag_probe_at`.
        sched.mark_probe_executed(
            t0 + Duration::from_millis(10),
            t0 + Duration::from_millis(50),
        );
        assert!(sched.should_probe_now(due));
        assert_eq!(
            sched.next_sleep_duration(t0 + Duration::from_millis(50)),
            Duration::from_millis(150)
        );

        // Probe started at or after `due` clears `pending_diag_probe_at`.
        sched.mark_probe_executed(due, due + Duration::from_millis(5));
        assert!(!sched.should_probe_now(due + Duration::from_millis(5)));
    }

    #[test]
    fn scheduler_proc_exit_recheck_preserved_across_early_and_straddling_probes() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(600);
        let policy = test_policy();
        let mut sched = WaitScheduler::new(t0, deadline, policy, true, true);

        // Immediate post-exit probe schedules recheck at due = t0 + 1s.
        sched.schedule_proc_exit_recheck(t0);
        let due = t0 + Duration::from_secs(1);
        assert!(sched.has_pending_proc_exit_recheck());
        assert!(!sched.is_proc_exit_recheck_due(t0 + Duration::from_millis(999)));

        // Calling schedule again while pending must NOT overwrite the original `due`.
        sched.schedule_proc_exit_recheck(t0 + Duration::from_millis(400));
        assert_eq!(
            sched.next_sleep_duration(t0 + Duration::from_millis(400)),
            Duration::from_millis(600)
        );

        // Two early diag probes at t0 + 200ms and t0 + 500ms must preserve `next_proc_exit_recheck_at`
        // AND keep `pending_diag_probe_at` orthogonal.
        for ms in [200u64, 500u64] {
            let sig_at = t0 + Duration::from_millis(ms - 10);
            sched.on_diag_signal(sig_at);
            let p_start = t0 + Duration::from_millis(ms);
            let p_end = p_start + Duration::from_millis(10);
            sched.mark_probe_executed(p_start, p_end);
            assert!(sched.has_pending_proc_exit_recheck());
            assert!(sched.is_proc_exit_recheck_due(due));
        }

        // Straddling probe: starts at t0 + 950ms (< due), ends at t0 + 1050ms (> due).
        // Because `probe_start < due`, it must NOT clear `next_proc_exit_recheck_at`!
        let straddle_start = t0 + Duration::from_millis(950);
        let straddle_end = t0 + Duration::from_millis(1050);
        sched.mark_probe_executed(straddle_start, straddle_end);
        assert!(sched.has_pending_proc_exit_recheck());
        assert!(sched.is_proc_exit_recheck_due(straddle_end));
        assert!(sched.should_probe_now(straddle_end));

        // Now run the actual due probe at `straddle_end` (>= due) -> clears recheck clock!
        sched.mark_probe_executed(straddle_end, straddle_end + Duration::from_millis(5));
        assert!(!sched.has_pending_proc_exit_recheck());
    }
}
