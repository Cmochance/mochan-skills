//! Read-only `status` and `doctor` diagnostics for `orca-bot-watchdog`.

use super::EngineError;
use super::relay::check_relay_snapshot_health;
use crate::config::WatchdogConfig;
use crate::fs_guard::now_ms;
use crate::launchd::{LaunchctlRunner, LaunchdConfig, launchd_status};
use crate::relay_store::read_relay_snapshot_readonly;
use crate::state_store::load_state_readonly;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusReport {
    pub ok: bool,
    pub state_exists: bool,
    pub last_full_reconcile_at_ms: u64,
    pub pending_reconcile: bool,
    pub tracked_turns: usize,
    pub inflight_deliveries: usize,
    pub total_deliveries: usize,
    pub active_relays: usize,
    pub pending_relays: usize,
    pub relay_state_healthy: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_summaries: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorReport {
    pub ok: bool,
    pub checks: Vec<DoctorCheck>,
}

pub fn build_status(cfg: &WatchdogConfig) -> Result<StatusReport, EngineError> {
    let relay_snap = read_relay_snapshot_readonly(&cfg.relay_state_dir);
    let (relay_healthy, _, active_relays, pending_relays) =
        check_relay_snapshot_health(&relay_snap, now_ms());
    let Some(st) = load_state_readonly(&cfg.state_dir)
        .map_err(|e| EngineError::state_err(e.code, e.message))?
    else {
        return Ok(StatusReport {
            ok: true,
            state_exists: false,
            active_relays,
            pending_relays,
            relay_state_healthy: relay_healthy,
            ..Default::default()
        });
    };
    let active_summaries = st
        .tracked_turns
        .values()
        .map(|t| {
            let leaves: Vec<&str> = t
                .leaf_procs
                .iter()
                .map(|l| l.command_summary.as_str())
                .collect();
            format!(
                "{}:{} (dropped={}, leaves=[{}])",
                t.bot_name,
                t.chat_id,
                t.dropped_ticks,
                leaves.join(",")
            )
        })
        .collect();
    Ok(StatusReport {
        ok: true,
        state_exists: true,
        last_full_reconcile_at_ms: st.last_full_reconcile_at_ms,
        pending_reconcile: st.pending_reconcile,
        tracked_turns: st.tracked_turns.len(),
        inflight_deliveries: st.deliveries.values().filter(|d| d.is_inflight()).count(),
        total_deliveries: st.deliveries.len(),
        active_relays,
        pending_relays,
        relay_state_healthy: relay_healthy,
        active_summaries,
    })
}

pub fn run_doctor(
    cfg: &WatchdogConfig,
    launchctl: &dyn LaunchctlRunner,
) -> Result<DoctorReport, EngineError> {
    let orca_ok = std::fs::metadata(&cfg.orca_bin).is_ok_and(|m| m.is_file())
        && std::ffi::CString::new(cfg.orca_bin.as_bytes())
            .is_ok_and(|c| unsafe { libc::access(c.as_ptr(), libc::X_OK) } == 0);
    let state_chk = match load_state_readonly(&cfg.state_dir) {
        Ok(Some(_)) => (true, "valid schema v1".to_string()),
        Ok(None) => (true, "not initialized yet".to_string()),
        Err(e) => (false, format!("{}: {}", e.code, e.message)),
    };
    let relay_snap = read_relay_snapshot_readonly(&cfg.relay_state_dir);
    let (relay_ok, relay_detail, _, _) = check_relay_snapshot_health(&relay_snap, now_ms());
    let ls = launchd_status(&LaunchdConfig::from_watchdog(cfg), launchctl);
    let checks = vec![
        DoctorCheck {
            name: "orca_bin".to_string(),
            ok: orca_ok,
            detail: if orca_ok {
                "executable".to_string()
            } else {
                "configured orca_bin is missing or not executable".to_string()
            },
        },
        DoctorCheck {
            name: "state_file".to_string(),
            ok: state_chk.0,
            detail: state_chk.1,
        },
        DoctorCheck {
            name: "relay_state".to_string(),
            ok: relay_ok,
            detail: relay_detail,
        },
        DoctorCheck {
            name: "launchd".to_string(),
            ok: ls.ok,
            detail: if ls.ok {
                format!("installed={}, loaded={}", ls.installed, ls.loaded)
            } else {
                ls.detail
                    .unwrap_or_else(|| "launchd check failed".to_string())
            },
        },
    ];
    Ok(DoctorReport {
        ok: checks.iter().all(|c| c.ok),
        checks,
    })
}
