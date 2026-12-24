//! Parallel `-1/-2/-3` session pool selector, R2 strong slot affinity, ticket reservation
//! avoidance, approval fast-fail, and zero-power `TriSourceWakeupWatcher` slot queuing with
//! `PoolDiskFingerprint` anti-self-wakeup filtering.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde_json::Value;

use crate::config::{WebConfig, resolve_effective_diag_log_dir};
use crate::file_hook::{ParsedHandoffReport, parse_strict_handoff_report};
use crate::gemini_app_ax::{
    GeminiAppFrame, PoolRowLookup, SidebarTaskState, SidebarThreadMatch, parse_gemini_app_frame,
    scan_sidebar_pool_in_snapshot,
};
use crate::gemini_app_wait::{
    WindowLookupOutcome, capture_gemini_app_state, lookup_gemini_app_window_and_pid,
    read_consistent_session_and_handoff_unlocked,
};
use crate::gemini_app_wakeup::TriSourceWakeupWatcher;
use crate::orca_exec::{BrowserLockGuard, WebDriverError, WebSessionState};
use crate::orca_snapshot::is_reusable_app_thread_url;
use crate::project_lease::{
    SlotLeaseObservation, SlotLeaseStatus, collect_matching_lease_keys_for_slot,
    inspect_slot_lease_readonly, reclaim_and_classify_slot_lease_locked,
};
use crate::project_thread::project_thread_file_path;
use crate::router::ReviewTier;
use crate::web_driver_routing::{SessionDriverKind, classify_session_driver};
use crate::web_gemini::{WebReviewMode, WebReviewOutcome, WebReviewOverrides, WebReviewRequest};
use crate::web_state::SessionState;
use crate::web_state_handoff::{
    HandoffStateMeta, gemini_app_thread_url, is_reusable_gemini_app_url,
    validate_bound_gemini_thread_for_project,
};

/// Runtime pool queuing options kept separate from `WebConfig` and `WebReviewOverrides` to
/// guarantee 100% zero-breaking compatibility with existing public structs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GeminiAppPoolOptions {
    pub slot_wait_timeout: Option<Duration>,
    pub local_safety_net_interval: Option<Duration>,
}

pub(crate) struct SelectedPoolSlot {
    pub lock: BrowserLockGuard,
    pub pre_observed_token: Option<String>,
    pub slot_thread: String,
    pub session_url: String,
    pub wid: String,
    pub app_pid: Option<u32>,
    pub page_id: String,
    pub snap_val: Value,
    pub frame: GeminiAppFrame,
    pub sidebar_match: SidebarThreadMatch,
}

pub(crate) enum PoolSelectionOutcome {
    Selected(Box<SelectedPoolSlot>),
    ReenterInflight {
        prior: Box<SessionState>,
        meta: Box<HandoffStateMeta>,
    },
    ReuseConcurrentCompleted(WebReviewOutcome),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    mtime_nanos: u128,
    #[cfg(unix)]
    ino: u64,
}

/// Snapshot of relevant state/lease file stamps in `state_dir`, ignoring dotfiles such as
/// `.orca-browser.lock` so releasing `BrowserLockGuard` never causes a self-wakeup spin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PoolDiskFingerprint {
    stamps: BTreeMap<String, Option<FileStamp>>,
}

impl PoolDiskFingerprint {
    fn stamp_of(path: &Path) -> Option<FileStamp> {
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

    pub(crate) fn capture(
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

fn round_ordinal(round: &str) -> Option<u32> {
    let trimmed = round.trim();
    let digits = trimmed
        .strip_prefix('R')
        .or_else(|| trimmed.strip_prefix('r'))
        .unwrap_or(trimmed);
    digits.parse::<u32>().ok()
}

fn try_build_concurrent_completed_outcome(
    cfg: &WebConfig,
    req: &WebReviewRequest,
    tier: ReviewTier,
    prior: &SessionState,
    hm: &HandoffStateMeta,
) -> Option<WebReviewOutcome> {
    let report_path = cfg.state_dir.join(format!(
        "{}-{}-{}-gemini.md",
        req.project, req.task, req.round
    ));
    if !report_path.is_file() {
        return None;
    }
    let decision = fs::read_to_string(&report_path).ok().and_then(|raw| {
        match parse_strict_handoff_report(&raw, &hm.turn_token) {
            ParsedHandoffReport::Complete { decision, .. } => Some(decision),
            _ => crate::orca_snapshot::extract_review_json(&raw).and_then(|v| {
                v.get("decision")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            }),
        }
    });
    Some(WebReviewOutcome {
        mode: WebReviewMode::WebCompleted,
        tier,
        session_url: Some(prior.session_url.clone()),
        raw_report_path: Some(report_path),
        bundle_path: prior.bundle_path.clone(),
        review_decision: decision,
        error_code: None,
        warning: None,
    })
}

enum CandidateOutcome {
    Free { owned_by_caller_reservation: bool },
    BlockedApproval(String),
    BusyRunning(String),
    ReservedByOtherTicket(String),
}

enum AttemptStep {
    Ready(PoolSelectionOutcome),
    Wait {
        watcher: Option<TriSourceWakeupWatcher>,
        fp_before: PoolDiskFingerprint,
        candidate_slots: Vec<String>,
    },
}

struct QueueBaseline {
    pre_observed_token: Option<String>,
    initial_same_round_completed: Option<Option<String>>,
    initial_prior_round: Option<String>,
    initialized: bool,
}

#[allow(clippy::too_many_arguments)]
fn evaluate_pool_attempt_locked(
    cfg: &WebConfig,
    req: &WebReviewRequest,
    overrides: &WebReviewOverrides,
    spath: &Path,
    tier: ReviewTier,
    cu_session: &str,
    mount_folder_name: &str,
    effective_model: &str,
    slot_wait_timeout: Duration,
    wait_deadline: Instant,
    attempt: usize,
    baseline: &mut QueueBaseline,
) -> Result<AttemptStep, WebDriverError> {
    let lock = BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(60))?;
    let is_r1 = req.round.trim().eq_ignore_ascii_case("R1");
    let cur_pair = read_consistent_session_and_handoff_unlocked(spath, &req.project, &req.task)?;

    if !baseline.initialized {
        baseline.initialized = true;
        if let Some((ref prior, ref hm)) = cur_pair {
            baseline.pre_observed_token = hm.as_ref().map(|m| m.turn_token.clone());
            if !prior.archived {
                baseline.initial_prior_round = Some(prior.last_round.clone());
                if !prior.in_progress
                    && prior.last_round_succeeded
                    && prior.last_round.eq_ignore_ascii_case(&req.round)
                {
                    baseline.initial_same_round_completed =
                        Some(hm.as_ref().map(|m| m.turn_token.clone()));
                }
            }
        }
    }

    let mut affinity_slot: Option<String> = None;
    if let Some((prior, hm)) = cur_pair
        && !prior.archived
    {
        if prior.in_progress && !prior.last_round.eq_ignore_ascii_case(&req.round) {
            return Err(WebDriverError::new(
                "WEB_INFLIGHT_UNCONFIRMED",
                format!(
                    "task '{}/{}' already has an in-progress turn for round '{}'; harvest via `web-wait` before starting '{}'",
                    req.project, req.task, prior.last_round, req.round
                ),
            )
            .with_session(
                WebSessionState::FailedVerified,
                Some(prior.session_url),
                prior.browser_page_id,
            ));
        }

        let prior_kind = classify_session_driver(cfg, &prior);
        if prior.in_progress && prior.last_round.eq_ignore_ascii_case(&req.round) {
            if prior_kind != SessionDriverKind::GeminiApp {
                return Err(WebDriverError::new(
                    "WEB_DRIVER_MISMATCH",
                    format!(
                        "in-progress turn for '{}/{}' belongs to driver '{}', not 'gemini-app'",
                        req.project,
                        req.task,
                        prior_kind.as_str()
                    ),
                )
                .with_session(
                    WebSessionState::FailedVerified,
                    Some(prior.session_url),
                    prior.browser_page_id,
                ));
            }
            let Some(meta) = hm else {
                return Err(WebDriverError::new(
                    "WEB_STATE_CORRUPT",
                    "in-progress Gemini.app session state is missing required handoff_v1 metadata",
                )
                .with_session(
                    WebSessionState::FailedVerified,
                    Some(prior.session_url),
                    prior.browser_page_id,
                ));
            };
            drop(lock);
            return Ok(AttemptStep::Ready(PoolSelectionOutcome::ReenterInflight {
                prior: Box::new(prior),
                meta: Box::new(meta),
            }));
        }

        let prior_reusable = is_reusable_app_thread_url(&prior.session_url)
            || is_reusable_gemini_app_url(&prior.session_url);
        if !is_r1
            && prior_kind != SessionDriverKind::GeminiApp
            && prior_reusable
            && (prior.last_round_succeeded || !prior.last_round.eq_ignore_ascii_case("R1"))
        {
            return Err(WebDriverError::new(
                "WEB_DRIVER_MISMATCH",
                format!(
                    "cannot run {} on 'gemini-app' for a session created in '{}'",
                    req.round,
                    prior_kind.as_str()
                ),
            )
            .with_session(
                WebSessionState::NotStarted,
                Some(prior.session_url),
                prior.browser_page_id,
            ));
        }

        if !prior.in_progress
            && prior.last_round_succeeded
            && prior.last_round.eq_ignore_ascii_case(&req.round)
            && let Some(ref meta) = hm
            && Some(Some(meta.turn_token.clone())) != baseline.initial_same_round_completed
            && let Some(outcome) =
                try_build_concurrent_completed_outcome(cfg, req, tier, &prior, meta)
        {
            drop(lock);
            return Ok(AttemptStep::Ready(
                PoolSelectionOutcome::ReuseConcurrentCompleted(outcome),
            ));
        }

        if attempt > 0
            && !prior.in_progress
            && !prior.last_round.eq_ignore_ascii_case(&req.round)
            && baseline
                .initial_prior_round
                .as_deref()
                .is_none_or(|r| !r.eq_ignore_ascii_case(&prior.last_round))
            && round_ordinal(&prior.last_round) > round_ordinal(&req.round)
        {
            return Err(WebDriverError::new(
                "WEB_PROJECT_THREAD_OWNERSHIP_LOST",
                format!(
                    "task '{}/{}' advanced to round '{}' while queued for '{}'",
                    req.project, req.task, prior.last_round, req.round
                ),
            )
            .with_session(
                WebSessionState::FailedVerified,
                Some(prior.session_url),
                prior.browser_page_id,
            ));
        }

        if !is_r1 {
            affinity_slot = Some(validate_bound_gemini_thread_for_project(
                &req.project,
                &prior.session_url,
            )?);
        }
    }

    let (wid, app_pid) = match lookup_gemini_app_window_and_pid(cfg, &req.project, None) {
        WindowLookupOutcome::Found { wid, app_pid } => (wid, app_pid),
        WindowLookupOutcome::WindowNotFound(msg) => {
            return Err(
                WebDriverError::new("GEMINI_APP_WINDOW_NOT_FOUND", msg).with_session(
                    WebSessionState::NotStarted,
                    None,
                    None,
                ),
            );
        }
        WindowLookupOutcome::OrcaTransientError(e) => {
            return Err(WebDriverError::new(
                "GEMINI_APP_WINDOW_NOT_FOUND",
                format!("failed listing Gemini.app windows: {}", e.message),
            )
            .with_session(WebSessionState::NotStarted, None, None));
        }
    };
    let page_id = format!("gemini-app:{wid}");
    let default_url = gemini_app_thread_url(affinity_slot.as_deref().unwrap_or(&req.project));

    let snap_val = capture_gemini_app_state(cfg, &wid, cu_session)?;
    let scan = scan_sidebar_pool_in_snapshot(&snap_val, &req.project);

    let candidates: Vec<(String, SidebarThreadMatch)> = if let Some(ref bound) = affinity_slot {
        match scan.lookup_slot(bound) {
            Some(PoolRowLookup::FoundEnabled(m)) => vec![(bound.clone(), m.clone())],
            Some(PoolRowLookup::Ambiguous(ids)) => {
                return Err(WebDriverError::new(
                    "WEB_PROJECT_THREAD_AMBIGUOUS",
                    format!(
                        "multiple threads named '{bound}' found in Gemini.app Sidebar 'All' section (indexes {ids:?})"
                    ),
                )
                .with_session(WebSessionState::NotStarted, Some(default_url), Some(page_id)));
            }
            _ => {
                return Err(WebDriverError::new(
                    "WEB_PROJECT_THREAD_NOT_FOUND",
                    format!(
                        "bound R2 Gemini.app thread '{bound}' not found or disabled in Sidebar 'All' section"
                    ),
                )
                .with_session(WebSessionState::NotStarted, Some(default_url), Some(page_id)));
            }
        }
    } else if scan.has_any_numbered_slot() {
        let mut enabled = Vec::new();
        let mut ambiguous_desc: Option<(String, Vec<u64>)> = None;
        for (slot_name, lookup) in &scan.numbered {
            match lookup {
                PoolRowLookup::FoundEnabled(m) => enabled.push((slot_name.clone(), m.clone())),
                PoolRowLookup::Ambiguous(ids) if ambiguous_desc.is_none() => {
                    ambiguous_desc = Some((slot_name.clone(), ids.clone()));
                }
                _ => {}
            }
        }
        if enabled.is_empty() {
            if let Some((slot_name, ids)) = ambiguous_desc {
                return Err(WebDriverError::new(
                    "WEB_PROJECT_THREAD_AMBIGUOUS",
                    format!(
                        "multiple threads named '{slot_name}' found in Gemini.app Sidebar 'All' section (indexes {ids:?})"
                    ),
                )
                .with_session(WebSessionState::NotStarted, Some(default_url), Some(page_id)));
            }
            return Err(WebDriverError::new(
                "WEB_PROJECT_THREAD_NOT_FOUND",
                format!(
                    "numbered pool slots for '{}' exist in Gemini.app Sidebar 'All' section but none are enabled; refusing fallback to un-suffixed thread",
                    req.project
                ),
            )
            .with_session(WebSessionState::NotStarted, Some(default_url), Some(page_id)));
        }
        enabled
    } else {
        match &scan.legacy_unsuffixed {
            (name, PoolRowLookup::FoundEnabled(m)) => vec![(name.clone(), m.clone())],
            (name, PoolRowLookup::Ambiguous(ids)) => {
                return Err(WebDriverError::new(
                    "WEB_PROJECT_THREAD_AMBIGUOUS",
                    format!(
                        "multiple threads named '{name}' found in Gemini.app Sidebar 'All' section (indexes {ids:?})"
                    ),
                )
                .with_session(WebSessionState::NotStarted, Some(default_url), Some(page_id)));
            }
            _ => {
                return Err(WebDriverError::new(
                    "WEB_PROJECT_THREAD_NOT_FOUND",
                    format!(
                        "no project thread named '{}' (or '-1/-2/-3') found in Gemini.app Sidebar 'All' section",
                        req.project
                    ),
                )
                .with_session(WebSessionState::NotStarted, Some(default_url), Some(page_id)));
            }
        }
    };

    let active_pane_probe =
        parse_gemini_app_frame(&snap_val, &req.project, mount_folder_name, effective_model);
    let mut evaluated: Vec<(String, SidebarThreadMatch, CandidateOutcome)> =
        Vec::with_capacity(candidates.len());

    for (slot_name, m) in candidates {
        let outcome = if m.task_state() == Some(SidebarTaskState::NeedsAttention) {
            CandidateOutcome::BlockedApproval(format!("{slot_name}: Needs attention"))
        } else if m.is_selected
            && let Some(ref banner) = active_pane_probe.approval_banner
        {
            CandidateOutcome::BlockedApproval(format!("{slot_name}: approval banner '{banner}'"))
        } else if m.task_state() == Some(SidebarTaskState::InProgress)
            || (m.is_selected && active_pane_probe.has_stop)
        {
            let detail = match inspect_slot_lease_readonly(
                &cfg.state_dir,
                &req.project,
                &slot_name,
                &req.task,
            ) {
                Ok(SlotLeaseObservation::BusyRunning { holder_task, .. }) => {
                    format!("{slot_name}: running {holder_task}")
                }
                _ => format!("{slot_name}: running (UI In progress)"),
            };
            CandidateOutcome::BusyRunning(detail)
        } else {
            match reclaim_and_classify_slot_lease_locked(
                &lock,
                &cfg.state_dir,
                &req.project,
                &slot_name,
                &req.task,
            )? {
                SlotLeaseStatus::Free {
                    owned_by_caller_reservation,
                } => CandidateOutcome::Free {
                    owned_by_caller_reservation,
                },
                SlotLeaseStatus::BlockedApproval {
                    holder_task,
                    holder_round,
                    ..
                } => CandidateOutcome::BlockedApproval(format!(
                    "{slot_name}: approval required ({holder_task}/{holder_round})"
                )),
                SlotLeaseStatus::BusyRunning { holder_task, .. } => {
                    CandidateOutcome::BusyRunning(format!("{slot_name}: running {holder_task}"))
                }
                SlotLeaseStatus::ReservedByOtherTicket { holder_task, .. } => {
                    CandidateOutcome::ReservedByOtherTicket(format!(
                        "{slot_name}: reserved by {holder_task}"
                    ))
                }
            }
        };
        evaluated.push((slot_name, m, outcome));
    }

    let chosen_idx = evaluated
        .iter()
        .position(|(_, _, o)| {
            matches!(
                o,
                CandidateOutcome::Free {
                    owned_by_caller_reservation: true
                }
            )
        })
        .or_else(|| {
            evaluated
                .iter()
                .position(|(_, _, o)| matches!(o, CandidateOutcome::Free { .. }))
        });

    if let Some(idx) = chosen_idx {
        let (slot_thread, sidebar_match, _) = evaluated.swap_remove(idx);
        let session_url = gemini_app_thread_url(&slot_thread);
        let frame =
            parse_gemini_app_frame(&snap_val, &slot_thread, mount_folder_name, effective_model);
        return Ok(AttemptStep::Ready(PoolSelectionOutcome::Selected(
            Box::new(SelectedPoolSlot {
                lock,
                pre_observed_token: baseline.pre_observed_token.clone(),
                slot_thread,
                session_url,
                wid,
                app_pid,
                page_id,
                snap_val,
                frame,
                sidebar_match,
            }),
        )));
    }

    let all_approval = evaluated
        .iter()
        .all(|(_, _, o)| matches!(o, CandidateOutcome::BlockedApproval(_)));
    let summaries: Vec<&str> = evaluated
        .iter()
        .filter_map(|(_, _, o)| match o {
            CandidateOutcome::BlockedApproval(s)
            | CandidateOutcome::BusyRunning(s)
            | CandidateOutcome::ReservedByOtherTicket(s) => Some(s.as_str()),
            CandidateOutcome::Free { .. } => None,
        })
        .collect();

    if all_approval {
        return Err(WebDriverError::new(
            "WEB_INTERACTIVE_APPROVAL_REQUIRED",
            format!(
                "all candidate Gemini.app slots require manual approval ({})",
                summaries.join(", ")
            ),
        )
        .with_session(
            WebSessionState::FailedVerified,
            Some(default_url),
            Some(page_id),
        ));
    }

    if slot_wait_timeout.is_zero() || Instant::now() >= wait_deadline {
        return Err(WebDriverError::new(
            "WEB_PROJECT_THREAD_BUSY",
            format!(
                "all candidate Gemini.app slots for '{}' are busy or reserved ({})",
                req.project,
                summaries.join(", ")
            ),
        )
        .with_session(
            WebSessionState::NotStarted,
            Some(default_url),
            Some(page_id),
        ));
    }

    let candidate_slots: Vec<String> = evaluated.into_iter().map(|(name, _, _)| name).collect();
    let fp_before =
        PoolDiskFingerprint::capture(&cfg.state_dir, spath, &req.project, &candidate_slots);
    let diag_log_dir =
        resolve_effective_diag_log_dir(cfg, overrides.gemini_app_log_dir_override.as_deref());
    let watcher =
        TriSourceWakeupWatcher::new(&cfg.state_dir, app_pid, diag_log_dir.as_deref()).ok();
    drop(lock);
    Ok(AttemptStep::Wait {
        watcher,
        fp_before,
        candidate_slots,
    })
}

#[allow(clippy::too_many_arguments)]
fn wait_for_pool_slot_change(
    state_dir: &Path,
    base_project: &str,
    spath: &Path,
    candidate_slots: &[String],
    mut watcher: Option<TriSourceWakeupWatcher>,
    fp_before: &PoolDiskFingerprint,
    wait_deadline: Instant,
    safety_net_interval: Duration,
) {
    let next_safety_net = Instant::now() + safety_net_interval;
    loop {
        let now = Instant::now();
        if now >= wait_deadline || now >= next_safety_net {
            return;
        }
        let rem = wait_deadline
            .min(next_safety_net)
            .saturating_duration_since(now);
        if let Some(ref mut w) = watcher {
            match w.wait_next(rem) {
                Ok(wake) => {
                    if wake.process_exited || wake.diag_signal.is_some() {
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

/// Select an available slot from the project's `-1/-2/-3` pool (or D1 fallback), queuing with
/// zero-power `TriSourceWakeupWatcher` until a slot opens or `slot_wait_timeout` expires.
#[allow(clippy::too_many_arguments)]
pub(crate) fn select_or_wait_pool_slot(
    cfg: &WebConfig,
    req: &WebReviewRequest,
    overrides: &WebReviewOverrides,
    pool_opts: GeminiAppPoolOptions,
    spath: &Path,
    tier: ReviewTier,
    cu_session: &str,
    mount_folder_name: &str,
    effective_model: &str,
) -> Result<PoolSelectionOutcome, WebDriverError> {
    let slot_wait_timeout = pool_opts.slot_wait_timeout.unwrap_or(Duration::ZERO);
    let safety_net_interval = pool_opts.local_safety_net_interval.unwrap_or_else(|| {
        if cfg.poll_interval_ms <= 200 {
            Duration::from_millis(250)
        } else {
            Duration::from_secs(5)
        }
    });
    let wait_deadline = Instant::now() + slot_wait_timeout;
    let mut baseline = QueueBaseline {
        pre_observed_token: None,
        initial_same_round_completed: None,
        initial_prior_round: None,
        initialized: false,
    };

    let mut attempt = 0usize;
    loop {
        match evaluate_pool_attempt_locked(
            cfg,
            req,
            overrides,
            spath,
            tier,
            cu_session,
            mount_folder_name,
            effective_model,
            slot_wait_timeout,
            wait_deadline,
            attempt,
            &mut baseline,
        )? {
            AttemptStep::Ready(outcome) => return Ok(outcome),
            AttemptStep::Wait {
                watcher,
                fp_before,
                candidate_slots,
            } => {
                wait_for_pool_slot_change(
                    &cfg.state_dir,
                    &req.project,
                    spath,
                    &candidate_slots,
                    watcher,
                    &fp_before,
                    wait_deadline,
                    safety_net_interval,
                );
                attempt = attempt.saturating_add(1);
            }
        }
    }
}
