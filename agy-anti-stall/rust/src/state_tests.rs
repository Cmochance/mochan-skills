use super::*;
use std::sync::{Arc, Barrier};

fn unique_tmp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "agy-anti-stall-state-{tag}-{}-{nanos}",
        std::process::id()
    ));
    let _ = fs::create_dir_all(&dir);
    dir
}

#[test]
fn counter_persists_caps_and_prunes_oldest() {
    let dir = unique_tmp_dir("prune");
    assert_eq!(get_turn_continue_count(&dir, "cid:1"), 0);
    assert_eq!(
        try_increment_turn_continue(&dir, "cid:1", 2).expect("inc 1"),
        IncrementOutcome::Incremented(1)
    );
    assert_eq!(
        try_increment_turn_continue(&dir, "cid:1", 2).expect("inc 2"),
        IncrementOutcome::Incremented(2)
    );
    assert_eq!(
        try_increment_turn_continue(&dir, "cid:1", 2).expect("cap 3"),
        IncrementOutcome::Capped(2)
    );

    for i in 0..110 {
        let _ = try_increment_turn_continue(&dir, &format!("bulk:{i}"), 2).expect("bulk");
    }
    let state = read_state_file(&dir.join("state.json"));
    assert!(state.entries.len() <= MAX_STATE_ENTRIES);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn concurrent_increments_never_lose_updates_or_exceed_cap() {
    let dir = unique_tmp_dir("concurrent");
    let n = 8usize;
    let barrier = Arc::new(Barrier::new(n));
    let mut handles = Vec::new();
    for i in 0..n {
        let b = Arc::clone(&barrier);
        let d = dir.clone();
        handles.push(thread::spawn(move || {
            b.wait();
            let distinct =
                try_increment_turn_continue(&d, &format!("sess-{i}:u0"), 2).expect("distinct");
            let shared = try_increment_turn_continue(&d, "shared:u0", 2).expect("shared");
            (distinct, shared)
        }));
    }

    let mut shared_incremented = 0usize;
    for h in handles {
        let (distinct, shared) = h.join().expect("join");
        assert_eq!(distinct, IncrementOutcome::Incremented(1));
        if matches!(shared, IncrementOutcome::Incremented(_)) {
            shared_incremented += 1;
        }
    }
    assert_eq!(shared_incremented, 2);
    assert_eq!(get_turn_continue_count(&dir, "shared:u0"), 2);
    for i in 0..n {
        assert_eq!(get_turn_continue_count(&dir, &format!("sess-{i}:u0")), 1);
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn audit_log_writes_jsonl_and_rotates_safely_under_concurrency() {
    let dir = unique_tmp_dir("audit-rot");
    let audit_path = dir.join("audit.jsonl");
    // Pre-fill right at rotation threshold
    let big = format!("{}\n", "x".repeat(MAX_AUDIT_BYTES as usize));
    fs::write(&audit_path, big).expect("seed audit");

    let n = 8usize;
    let barrier = Arc::new(Barrier::new(n));
    let mut handles = Vec::new();
    for i in 0..n {
        let b = Arc::clone(&barrier);
        let d = dir.clone();
        handles.push(thread::spawn(move || {
            b.wait();
            append_audit_record(
                &d,
                &AuditRecord {
                    ts_ms: now_ms(),
                    cid: &format!("conv-{i}"),
                    termination_reason: "NO_TOOL_CALL",
                    fully_idle: true,
                    execution_num: 0,
                    continuation_active: false,
                    decision: "continue",
                    why: "progress_narration_stall",
                },
            );
        }));
    }
    for h in handles {
        h.join().expect("join");
    }

    let backup_len = fs::metadata(dir.join("audit.jsonl.1"))
        .expect("rotated backup exists")
        .len();
    assert!(
        backup_len >= MAX_AUDIT_BYTES,
        "rotated backup should not be clobbered, len={backup_len}"
    );
    let cur_lines = fs::read_to_string(&audit_path)
        .expect("current audit")
        .lines()
        .count();
    assert_eq!(cur_lines, n);
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn rejects_symlink_state_dir_and_audit_target() {
    use std::os::unix::fs::symlink;

    let dir = unique_tmp_dir("symlink");
    let real_dir = dir.join("real");
    fs::create_dir_all(&real_dir).expect("mkdir real");
    let link_dir = dir.join("link_dir");
    symlink(&real_dir, &link_dir).expect("symlink dir");
    assert!(ensure_private_dir(&link_dir).is_err());

    let victim = dir.join("victim.txt");
    fs::write(&victim, "untouched").expect("write victim");
    let audit_link = real_dir.join("audit.jsonl");
    symlink(&victim, &audit_link).expect("symlink audit");

    append_audit_record(
        &real_dir,
        &AuditRecord {
            ts_ms: now_ms(),
            cid: "c",
            termination_reason: "NO_TOOL_CALL",
            fully_idle: true,
            execution_num: 0,
            continuation_active: false,
            decision: "allow",
            why: "test",
        },
    );
    assert_eq!(fs::read_to_string(&victim).expect("victim"), "untouched");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn progress_reminder_legacy_v1_compat_interleave_debounce_cap_and_turn_reset() {
    let dir = unique_tmp_dir("remind-v1");
    let state_path = dir.join("state.json");
    // Legacy v1 state.json without remind_count or last_remind_inv fields.
    fs::write(
        &state_path,
        r#"{"version":1,"entries":[{"key":"conv-1:u0","count":1,"updated_ms":100}]}"#,
    )
    .expect("write v1 state");

    assert_eq!(
        try_record_progress_reminder(&dir, "conv-1:u0", 4, 4, 2, 0).expect("rec 1"),
        RemindOutcome::Recorded(1)
    );
    // Stop count is preserved across reminder writes.
    assert_eq!(get_turn_continue_count(&dir, "conv-1:u0"), 1);

    // Interleaved Stop increment preserves remind_count / last_remind_inv.
    assert_eq!(
        try_increment_turn_continue(&dir, "conv-1:u0", 2).expect("stop inc"),
        IncrementOutcome::Incremented(2)
    );
    assert_eq!(get_turn_continue_count(&dir, "conv-1:u0"), 2);

    // Same invocation_num=4 and subsequent 5, 6, 7 are debounced by min_step_gap=4.
    for inv in [4, 5, 6, 7] {
        assert_eq!(
            try_record_progress_reminder(&dir, "conv-1:u0", inv, 4, 2, 0).expect("debounce"),
            RemindOutcome::Debounced(4),
            "expected debounce at inv={inv}"
        );
    }

    // invocation_num=8 records the 2nd reminder, then invocation_num=12 is capped at 2.
    assert_eq!(
        try_record_progress_reminder(&dir, "conv-1:u0", 8, 4, 2, 0).expect("rec 2"),
        RemindOutcome::Recorded(2)
    );
    assert_eq!(
        try_record_progress_reminder(&dir, "conv-1:u0", 12, 4, 2, 0).expect("capped"),
        RemindOutcome::Capped(2)
    );

    // New user turn u10 resets independently.
    assert_eq!(
        try_record_progress_reminder(&dir, "conv-1:u10", 4, 4, 2, 0).expect("new turn"),
        RemindOutcome::Recorded(1)
    );

    // Zero threshold or cap short-circuits before touching disk.
    let untouched = dir.join("never_created");
    assert_eq!(
        try_record_progress_reminder(&untouched, "conv-1:u0", 4, 0, 2, 0).expect("zero gap"),
        RemindOutcome::Capped(0)
    );
    assert_eq!(
        try_record_progress_reminder(&untouched, "conv-1:u0", 4, 4, 0, 0).expect("zero cap"),
        RemindOutcome::Capped(0)
    );
    assert!(!untouched.exists());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn corrupt_state_file_is_not_overwritten_by_progress_reminder_while_stop_recovers() {
    let dir = unique_tmp_dir("corrupt-strict");
    let state_path = dir.join("state.json");
    let corrupt_bytes = b"{ broken";
    fs::write(&state_path, corrupt_bytes).expect("write corrupt state");

    let err = try_record_progress_reminder(&dir, "conv-c:u0", 4, 4, 6, 0)
        .expect_err("corrupt state must fail closed/open without clobbering");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        fs::read(&state_path).expect("read corrupt"),
        corrupt_bytes,
        "corrupt state.json bytes must remain untouched"
    );

    // Stop path preserves legacy recovery semantics.
    assert_eq!(
        try_increment_turn_continue(&dir, "conv-c:u0", 2).expect("stop recover"),
        IncrementOutcome::Incremented(1)
    );
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn concurrent_progress_reminders_record_strictly_once() {
    let dir = unique_tmp_dir("remind-conc");
    let n = 8usize;
    let barrier = Arc::new(Barrier::new(n));
    let mut handles = Vec::new();
    for _ in 0..n {
        let b = Arc::clone(&barrier);
        let d = dir.clone();
        handles.push(thread::spawn(move || {
            b.wait();
            try_record_progress_reminder(&d, "shared:u0", 4, 4, 6, 0).expect("record")
        }));
    }

    let mut recorded = 0usize;
    let mut debounced = 0usize;
    for h in handles {
        match h.join().expect("join") {
            RemindOutcome::Recorded(1) => recorded += 1,
            RemindOutcome::Debounced(4) => debounced += 1,
            other => panic!("unexpected outcome: {other:?}"),
        }
    }
    assert_eq!(recorded, 1);
    assert_eq!(debounced, n - 1);
    let _ = fs::remove_dir_all(&dir);
}
