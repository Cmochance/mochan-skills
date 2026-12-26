//! Unit tests for `orca_automation` pre-spawn deadline classification,
//! remove grace window, marker stage transitions, and `poll_until_dispatched` expiry.

use super::*;
use std::cell::Cell;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static UNIT_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static EXPIRE_BEFORE_RUN: Cell<bool> = const { Cell::new(false) };
}

pub(super) fn take_expire_deadline_before_run() -> bool {
    EXPIRE_BEFORE_RUN.with(|flag| flag.replace(false))
}

struct ExpireGuard;

impl ExpireGuard {
    fn arm() -> Self {
        EXPIRE_BEFORE_RUN.with(|flag| flag.set(true));
        Self
    }
}

impl Drop for ExpireGuard {
    fn drop(&mut self) {
        EXPIRE_BEFORE_RUN.with(|flag| flag.set(false));
    }
}

struct TempUnitDir {
    root: PathBuf,
    state: PathBuf,
    body: PathBuf,
}

impl TempUnitDir {
    fn new(tag: &str) -> Self {
        let base = fs::canonicalize(std::env::temp_dir()).expect("canonicalize tmp");
        let n = UNIT_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = base.join(format!("as-auto-unit-{tag}-{}-{n}", std::process::id()));
        let state = root.join("state");
        let handoffs = state.join("handoffs");
        fs::create_dir_all(&handoffs).expect("mkdir handoffs");
        let body = handoffs.join("h-unit.md");
        fs::write(&body, "unit payload\n").expect("write body");
        Self { root, state, body }
    }

    fn write_script(&self, name: &str, body: &str) -> PathBuf {
        let p = self.root.join(name);
        fs::write(&p, body).expect("write script");
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).expect("chmod");
        p
    }
}

impl Drop for TempUnitDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn step2_deadline_before_spawn_removes_with_grace_and_returns_definite_failure() {
    let dir = TempUnitDir::new("step2-rm-ok");
    let call_log = dir.root.join("calls.log");
    let fake_orca = dir.write_script(
        "orca.sh",
        &format!(
            r#"#!/bin/sh
set -eu
printf '%s:%s\n' "$1" "$2" >> '{}'
case "$1:$2" in
  automations:create)
    printf '{{"id":"rpc1","ok":true,"result":{{"automation":{{"id":"auto_exp_ok"}}}}}}'
    ;;
  automations:run)
    printf '{{"id":"rpc2","ok":true,"result":{{"runId":"run_never"}}}}'
    ;;
  automations:remove)
    printf '{{"id":"rpc4","ok":true,"result":{{"removed":true}}}}'
    ;;
esac
"#,
            call_log.display()
        ),
    );

    let _guard = ExpireGuard::arm();
    let out = dispatch_via_automation(
        &fake_orca.to_string_lossy(),
        "curator",
        "Subject",
        "prompt",
        &dir.body,
        "as-unit-s1-aaa-bbb",
        Instant::now() + Duration::from_secs(5),
    );

    assert!(
        matches!(
            out,
            SendOutcome::DefiniteFailure {
                code: "orca_spawn_failed",
                ..
            }
        ),
        "expected DefiniteFailure(orca_spawn_failed), got {out:?}"
    );
    let calls: Vec<String> = fs::read_to_string(&call_log)
        .expect("read calls")
        .lines()
        .map(String::from)
        .collect();
    assert!(
        !calls.iter().any(|c| c == "automations:run"),
        "automations:run MUST NOT be spawned after pre-spawn deadline: {calls:?}"
    );
    assert!(
        calls.iter().any(|c| c == "automations:remove"),
        "remove_grace_deadline MUST still allow automations:remove: {calls:?}"
    );
    assert!(
        !dir.state
            .join("automation_cleanup/auto_exp_ok.json")
            .exists(),
        "protection marker must be unlinked after confirmed remove"
    );
}

#[test]
fn step2_deadline_before_spawn_with_remove_failure_downgrades_marker_to_aborted() {
    let dir = TempUnitDir::new("step2-rm-fail");
    let call_log = dir.root.join("calls.log");
    let fake_orca = dir.write_script(
        "orca.sh",
        &format!(
            r#"#!/bin/sh
set -eu
printf '%s:%s\n' "$1" "$2" >> '{}'
case "$1:$2" in
  automations:create)
    printf '{{"id":"rpc1","ok":true,"result":{{"automation":{{"id":"auto_exp_fail"}}}}}}'
    ;;
  automations:run)
    printf '{{"id":"rpc2","ok":true,"result":{{"runId":"run_never"}}}}'
    ;;
  automations:remove)
    printf '{{"ok":false,"error":{{"code":"E_BUSY","message":"transient"}}}}'
    exit 1
    ;;
esac
"#,
            call_log.display()
        ),
    );

    let _guard = ExpireGuard::arm();
    let out = dispatch_via_automation(
        &fake_orca.to_string_lossy(),
        "curator",
        "Subject",
        "prompt",
        &dir.body,
        "as-unit-s2-aaa-bbb",
        Instant::now() + Duration::from_secs(5),
    );

    assert!(
        matches!(
            out,
            SendOutcome::DefiniteFailure {
                code: "orca_spawn_failed",
                ..
            }
        ),
        "expected DefiniteFailure(orca_spawn_failed), got {out:?}"
    );
    let calls: Vec<String> = fs::read_to_string(&call_log)
        .expect("read calls")
        .lines()
        .map(String::from)
        .collect();
    assert!(!calls.iter().any(|c| c == "automations:run"));
    assert!(calls.iter().any(|c| c == "automations:remove"));

    let marker_path = dir.state.join("automation_cleanup/auto_exp_fail.json");
    assert!(marker_path.exists(), "marker must remain on remove failure");
    let marker: AutomationCleanupMarker =
        serde_json::from_str(&fs::read_to_string(&marker_path).expect("read marker"))
            .expect("parse marker");
    assert_eq!(marker.stage, CleanupStage::AbortedNotRunPendingRemove);
}

#[test]
fn poll_until_dispatched_expired_deadline_returns_error_preserving_unknown_outcome() {
    let expired = Instant::now() - Duration::from_millis(1);
    let err = poll_until_dispatched("/nonexistent/orca", "auto_poll_1", "run_poll_1", expired)
        .expect_err("expired deadline in poll_until_dispatched must return Err");
    assert_eq!(err, "orca command deadline exceeded before spawn");
}

#[test]
fn write_ahead_failure_with_remove_failure_surfaces_validated_auto_id_in_detail() {
    let dir = TempUnitDir::new("wa-rm-fail");
    let cleanup = dir.state.join("automation_cleanup");
    fs::create_dir_all(&cleanup).expect("mkdir cleanup");
    fs::set_permissions(&cleanup, fs::Permissions::from_mode(0o500)).expect("chmod 500");

    let fake_orca = dir.write_script(
        "orca.sh",
        r#"#!/bin/sh
set -eu
case "$1:$2" in
  automations:create)
    printf '{"id":"rpc1","ok":true,"result":{"automation":{"id":"auto_orphan_42"}}}'
    ;;
  automations:remove)
    printf '{"ok":false,"error":{"code":"E_BUSY","message":"cannot remove"}}'
    exit 1
    ;;
esac
"#,
    );

    let out = dispatch_via_automation(
        &fake_orca.to_string_lossy(),
        "curator",
        "Subject",
        "SECRET_DO_NOT_ECHO",
        &dir.body,
        "as-unit-s3-aaa-bbb",
        Instant::now() + Duration::from_secs(5),
    );
    let _ = fs::set_permissions(&cleanup, fs::Permissions::from_mode(0o700));

    match out {
        SendOutcome::DefiniteFailure { code, detail } => {
            assert_eq!(code, "state_write_failed");
            assert!(
                detail.contains("unremoved automation auto_orphan_42"),
                "detail must include validated auto_id when remove also failed: {detail}"
            );
            assert!(!detail.contains("SECRET_DO_NOT_ECHO"));
        }
        other => panic!("expected DefiniteFailure(state_write_failed), got {other:?}"),
    }
}
