use super::*;
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_paths() -> (std::path::PathBuf, ProbePaths) {
    let dir = std::env::temp_dir().join(format!(
        "qb-macos-state-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let mut p = ProbePaths::default_from_env();
    p.runtime_dir = dir.join("runtime");
    p.cache_file = dir.join("cache/cache-v1.json");
    p.e2b_config_path = dir.join("e2b/config.json");
    p.telemetry_snapshot_file = dir.join("runtime/telemetry.json");
    (dir, p)
}

#[test]
fn t5_busy_queues_e2b_in_next_open_and_preserves_500_error_until_committed_success() {
    let (dir, paths) = temp_paths();
    fs::create_dir_all(paths.e2b_config_path.parent().unwrap()).unwrap();
    fs::write(
        &paths.e2b_config_path,
        serde_json::json!({
            "version": 2,
            "identity": {"email": "tester@example.invalid"},
            "tokens": {"access_token": "tok_ok", "refresh_token": "rt_ok"},
            "projectId": "proj_1"
        })
        .to_string(),
    )
    .unwrap();
    let cfg = crate::e2b::read_and_validate_e2b_config(&paths.e2b_config_path).unwrap();
    let mut state = State::new(paths.clone());
    state.tab = ProviderTab::E2b;
    state.view = SubView::Quota;

    // 1. Busy (simulating Models scan in flight) -> start(Job::E2b) queues in next_open and launches on finish()
    let (tx, rx) = mpsc::channel();
    state.busy = Some(rx);
    state.start(Job::E2b);
    assert_eq!(state.next_open, Some(Job::E2b));
    tx.send(Snapshot::read(&paths)).unwrap();
    assert!(state.finish());
    assert!(state.next_open.is_none());
    assert!(state.busy.is_some());
    state.busy = None;

    // 2. HTTP 500 failure sets e2b_health; reopen retains diagnostic until a valid committed snapshot succeeds
    let fail_res = E2bProbeResult {
        snapshot: E2bSnapshot {
            scope_tag: cfg.scope_tag,
            workspace_tag: 0,
            has_project: true,
            credit_state_ok: true,
            remaining_usd: None,
            ledger_balance_usd: None,
            total_granted_usd: None,
            month_to_date_usd: 0.0,
            today_utc_used_usd: 0.0,
            lifetime_used_usd: 0.0,
            lifetime_vcpu_usd: 0.0,
            lifetime_ram_usd: 0.0,
            lifetime_vcpu_secs: 0.0,
            lifetime_ram_gib_secs: 0.0,
            today_sandboxes: 0,
            month_sandboxes: 0,
            lifetime_sandboxes: 0,
            running_sandboxes: None,
            paused_sandboxes: None,
            nearest_expires_at_ms: None,
            daily_30d: vec![],
            invoices: vec![],
            updated_at_ms: 1_766_200_000_000,
            stale: false,
            diag: Some(ProbeErrorCode::HttpStatusFailure),
        },
        expected_epoch: 0,
        should_persist: false,
        skipped_asleep: false,
    };
    state.snapshot.apply_e2b_probe_result(&paths, &fail_res);
    assert_eq!(
        state.snapshot.e2b_health,
        Some((
            cfg.scope_tag,
            false,
            ProbeErrorCode::HttpStatusFailure,
            fail_res.snapshot.updated_at_ms
        ))
    );
    // Simulate hide + reopen (clears transient message, keeps e2b_health)
    state.snapshot.message = "";
    let reopened = state.build_popover_state(1_766_200_000_000);
    assert_eq!(reopened.e2b["diag"], "http_error");
    assert!(!reopened.message.is_empty());

    let ok_res = E2bProbeResult {
        snapshot: E2bSnapshot {
            workspace_tag: 99,
            remaining_usd: Some(99.49),
            ledger_balance_usd: Some(99.93),
            total_granted_usd: Some(100.0),
            diag: None,
            ..fail_res.snapshot.clone()
        },
        expected_epoch: 0,
        should_persist: true,
        skipped_asleep: false,
    };

    // 2b. Closure runs (committed == true) but final save_cache rename fails (EISDIR on cache_file) -> MUST keep e2b_health!
    fs::create_dir_all(&paths.cache_file).unwrap();
    state.snapshot.apply_e2b_probe_result(&paths, &ok_res);
    fs::remove_dir(&paths.cache_file).unwrap();
    assert!(
        state.snapshot.e2b_health.is_some(),
        "save_cache rename failure must NOT clear e2b_health"
    );
    let after_save_fail = state.build_popover_state(1_766_200_000_000);
    assert_eq!(after_save_fail.e2b["diag"], "http_error");

    // 2c. Old expected_epoch rejected when disk epoch moved to 2 -> MUST keep e2b_health!
    update_cache_locked(&paths.cache_file, |c| {
        c.e2b_switch_epoch = 2;
        c.e2b_scope_tag = cfg.scope_tag;
        c.e2b_workspace_tag = Some(99);
        c.e2b = None;
    })
    .unwrap();
    state.snapshot.apply_e2b_probe_result(&paths, &ok_res);
    assert!(
        state.snapshot.e2b_health.is_some(),
        "stale expected_epoch reject must NOT clear e2b_health"
    );

    // 2d. Background commit at epoch 2 with newer timestamp + reload_cache -> MUST clear e2b_health!
    let bg_res = E2bProbeResult {
        snapshot: E2bSnapshot {
            updated_at_ms: fail_res.snapshot.updated_at_ms + 5_000,
            ..ok_res.snapshot.clone()
        },
        expected_epoch: 2,
        should_persist: true,
        skipped_asleep: false,
    };
    update_cache_locked(&paths.cache_file, |c| {
        assert!(commit_e2b_snapshot(c, &paths, &bg_res));
    })
    .unwrap();
    state.snapshot.reload_cache(&paths);
    assert!(
        state.snapshot.e2b_health.is_none(),
        "background recovery on disk must clear e2b_health on reload_cache"
    );
    let recovered = state.build_popover_state(1_766_200_010_000);
    assert!(recovered.e2b["diag"].is_null());
    assert!(recovered.message.is_empty());

    // 3. Login dispatch allows same-tab E2B and blocks cross-tab
    assert_eq!(
        dispatch_login_job(ProviderTab::E2b, ProviderTab::E2b),
        Some(Job::Login(ProviderTab::E2b))
    );
    assert_eq!(
        dispatch_login_job(ProviderTab::Codex, ProviderTab::E2b),
        None
    );

    // 4. CHX-189: Show(E2b) directly starts Job::E2b; Hide and SuppressSameItemReopen do not trigger requests
    assert_eq!(
        job_for_toggle_decision(ToggleDecision::Show(ProviderTab::E2b)),
        Some(Job::E2b)
    );
    assert_eq!(job_for_toggle_decision(ToggleDecision::Hide), None);
    assert_eq!(
        job_for_toggle_decision(ToggleDecision::SuppressSameItemReopen),
        None
    );

    let _ = fs::remove_dir_all(&dir);
}
