//! Shared 4-state liveness & zombie-DOM poll tracker used by both Orca browser and Chrome drivers.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::config::WebConfig;
use crate::orca_exec::{WebDriverError, WebSessionState};
use crate::orca_poll::GEMINI_APP_URL;
use crate::orca_snapshot::extract_review_json;

const MAX_IN_PAGE_LONG_POLL_MS: u64 = 8_000;
const UNBOUNDED_IDLE_START_GUARD_SECS: u64 = 120;
const ZOMBIE_DOM_BUSY_STAGNANT_SECS: u64 = 45;

pub enum PollStepOutcome {
    Ready {
        url: String,
        text: String,
        parsed_json: Value,
    },
    Continue {
        sleep_dur: Duration,
    },
    Failed(WebDriverError),
}

pub struct TurnPollTracker {
    started_at: Instant,
    deadline: Option<Instant>,
    fast_test_mode: bool,
    prev_progress: Option<(usize, usize)>,
    ever_saw_activity: bool,
    settled_stopped_new_turn_polls: u32,
    settled_idle_since: Option<Instant>,
    settled_ui_error_polls: u32,
    zombie_dom_busy_since: Option<Instant>,
    pub last_url: String,
}

impl TurnPollTracker {
    pub fn new(cfg: &WebConfig) -> Self {
        let started_at = Instant::now();
        let deadline = (cfg.task_timeout_secs > 0)
            .then(|| started_at + Duration::from_secs(cfg.task_timeout_secs));
        Self {
            started_at,
            deadline,
            fast_test_mode: cfg.poll_interval_ms <= 200,
            prev_progress: None,
            ever_saw_activity: false,
            settled_stopped_new_turn_polls: 0,
            settled_idle_since: None,
            settled_ui_error_polls: 0,
            zombie_dom_busy_since: None,
            last_url: GEMINI_APP_URL.to_string(),
        }
    }

    pub fn next_in_page_wait_ms(&self, cfg: &WebConfig) -> u64 {
        if self.fast_test_mode {
            0
        } else if let Some(dl) = self.deadline {
            let rem_ms = dl.saturating_duration_since(Instant::now()).as_millis() as u64;
            rem_ms.min(cfg.poll_interval_ms.clamp(250, MAX_IN_PAGE_LONG_POLL_MS))
        } else {
            cfg.poll_interval_ms.clamp(250, MAX_IN_PAGE_LONG_POLL_MS)
        }
    }

    pub fn step(&mut self, cfg: &WebConfig, page_id: &str, payload: &Value) -> PollStepOutcome {
        if let Some(u) = payload.get("url").and_then(Value::as_str)
            && !u.is_empty()
        {
            self.last_url = u.to_string();
        }

        if payload
            .get("authBlocked")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return PollStepOutcome::Failed(
                WebDriverError::new(
                    "WEB_AUTH_OR_CAPTCHA",
                    "Gemini Web redirected to login or challenge during task execution",
                )
                .with_session(
                    WebSessionState::AuthBlocked,
                    Some(self.last_url.clone()),
                    Some(page_id.to_string()),
                ),
            );
        }

        if payload
            .get("ready")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            return PollStepOutcome::Ready {
                url: self.last_url.clone(),
                text: text.to_string(),
                parsed_json: parse_or_fallback_json(text),
            };
        }

        let raw_is_generating = payload
            .get("isGenerating")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_stop_or_answer = payload
            .get("hasStopOrAnswerBtn")
            .and_then(Value::as_bool)
            .unwrap_or(raw_is_generating);
        let dom_busy = payload
            .get("domBusy")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_markers = payload
            .get("hasMarkers")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_new_turn = payload
            .get("isNewTurn")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let ui_error = payload
            .get("uiError")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();

        let (text_len, thinking_len) = if is_new_turn {
            let tl = payload.get("textLen").and_then(Value::as_u64);
            let thl = payload.get("thinkingLen").and_then(Value::as_u64);
            match (tl, thl) {
                (Some(a), Some(b)) => (a as usize, b as usize),
                _ => (
                    payload
                        .get("progressLen")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize,
                    0,
                ),
            }
        } else {
            (0, 0)
        };

        let progress_grew = is_new_turn
            && self
                .prev_progress
                .is_some_and(|(pt, pth)| text_len > pt || thinking_len > pth);
        if is_new_turn {
            self.prev_progress = Some((text_len, thinking_len));
        }

        let zombie_grace = compute_zombie_grace(cfg, self.fast_test_mode);
        let mut zombie_expired = false;
        let is_generating = if has_stop_or_answer {
            self.zombie_dom_busy_since = None;
            true
        } else if raw_is_generating && dom_busy {
            if progress_grew {
                self.zombie_dom_busy_since = None;
                true
            } else {
                let z_start = *self.zombie_dom_busy_since.get_or_insert_with(Instant::now);
                if z_start.elapsed() >= zombie_grace {
                    zombie_expired = true;
                    false
                } else {
                    true
                }
            }
        } else {
            self.zombie_dom_busy_since = None;
            raw_is_generating
        };

        // Rescue completed review output when orphan `aria-busy="true"` lingered after generation ended.
        if zombie_expired {
            let candidate_text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            if (has_markers || candidate_text.contains("<<<REVIEW_JSON_START>>>"))
                && candidate_text.contains("<<<REVIEW_JSON_END>>>")
            {
                return PollStepOutcome::Ready {
                    url: self.last_url.clone(),
                    text: candidate_text.to_string(),
                    parsed_json: parse_or_fallback_json(candidate_text),
                };
            }
        }

        let active_now = is_generating || progress_grew;

        if active_now {
            self.ever_saw_activity = true;
            self.settled_stopped_new_turn_polls = 0;
            self.settled_idle_since = None;
            self.settled_ui_error_polls = 0;
        } else if !ui_error.is_empty() {
            self.settled_ui_error_polls += 1;
            if self.settled_ui_error_polls >= 2 {
                return PollStepOutcome::Failed(
                    WebDriverError::new(
                        "WEB_SESSION_FAILED_VERIFIED",
                        format!("Gemini Web session stopped with UI error: {ui_error}"),
                    )
                    .with_session(
                        WebSessionState::FailedVerified,
                        Some(self.last_url.clone()),
                        Some(page_id.to_string()),
                    ),
                );
            }
        } else if is_new_turn {
            self.ever_saw_activity = true;
            if zombie_expired {
                return PollStepOutcome::Failed(
                    WebDriverError::new(
                        "WEB_SESSION_STOPPED_WITHOUT_OUTPUT",
                        "Gemini Web stream severed with stagnant orphan aria-busy and no review JSON markers",
                    )
                    .with_session(
                        WebSessionState::FailedVerified,
                        Some(self.last_url.clone()),
                        Some(page_id.to_string()),
                    ),
                );
            }
            self.settled_stopped_new_turn_polls += 1;
            let idle_start = *self.settled_idle_since.get_or_insert_with(Instant::now);
            let min_idle_secs = if cfg.task_timeout_secs > 0 && cfg.task_timeout_secs <= 60 {
                (cfg.task_timeout_secs / 6).clamp(1, 6)
            } else {
                6
            };
            let min_idle_elapsed = self.fast_test_mode
                || cfg.task_timeout_secs < 15
                || idle_start.elapsed() >= Duration::from_secs(min_idle_secs);
            if self.settled_stopped_new_turn_polls >= 3 && min_idle_elapsed {
                return PollStepOutcome::Failed(
                    WebDriverError::new(
                        "WEB_SESSION_STOPPED_WITHOUT_OUTPUT",
                        "Gemini Web generation stopped across 3 consecutive checks without producing review JSON markers",
                    )
                    .with_session(
                        WebSessionState::FailedVerified,
                        Some(self.last_url.clone()),
                        Some(page_id.to_string()),
                    ),
                );
            }
        }

        if let Some(dl) = self.deadline
            && Instant::now() >= dl
        {
            if active_now {
                return PollStepOutcome::Failed(
                    WebDriverError::new(
                        "WEB_SESSION_STILL_RUNNING",
                        format!(
                            "Gemini Web session is still actively generating after {}s window; continue waiting via `ar-route web-wait`",
                            cfg.task_timeout_secs
                        ),
                    )
                    .with_session(
                        WebSessionState::StillRunning,
                        Some(self.last_url.clone()),
                        Some(page_id.to_string()),
                    ),
                );
            }
            return PollStepOutcome::Failed(
                WebDriverError::new(
                    "WEB_REVIEW_TIMEOUT",
                    format!(
                        "timed out after {}s with Gemini Web idle and no review output",
                        cfg.task_timeout_secs
                    ),
                )
                .with_session(
                    WebSessionState::FailedVerified,
                    Some(self.last_url.clone()),
                    Some(page_id.to_string()),
                ),
            );
        }

        if self.deadline.is_none()
            && !self.ever_saw_activity
            && self.started_at.elapsed() >= Duration::from_secs(UNBOUNDED_IDLE_START_GUARD_SECS)
        {
            return PollStepOutcome::Failed(
                WebDriverError::new(
                    "WEB_SESSION_STOPPED_WITHOUT_OUTPUT",
                    format!(
                        "Gemini Web did not start generating within {}s after prompt submission",
                        UNBOUNDED_IDLE_START_GUARD_SECS
                    ),
                )
                .with_session(
                    WebSessionState::FailedVerified,
                    Some(self.last_url.clone()),
                    Some(page_id.to_string()),
                ),
            );
        }

        let sleep_dur = if self.fast_test_mode {
            Duration::from_millis(cfg.poll_interval_ms)
        } else if !ui_error.is_empty() {
            Duration::from_millis(1500)
        } else {
            Duration::from_millis(50)
        };
        PollStepOutcome::Continue { sleep_dur }
    }
}

fn compute_zombie_grace(cfg: &WebConfig, fast_test_mode: bool) -> Duration {
    if fast_test_mode || (cfg.task_timeout_secs > 0 && cfg.task_timeout_secs < 15) {
        Duration::from_millis(cfg.poll_interval_ms.saturating_mul(4).max(120))
    } else if cfg.task_timeout_secs > 0 && cfg.task_timeout_secs <= 60 {
        Duration::from_secs((cfg.task_timeout_secs / 2).max(3))
    } else {
        Duration::from_secs(ZOMBIE_DOM_BUSY_STAGNANT_SECS)
    }
}

fn parse_or_fallback_json(text: &str) -> Value {
    extract_review_json(text).unwrap_or_else(|| {
        json!({
            "decision": "UNKNOWN",
            "parse_fallback": true
        })
    })
}
