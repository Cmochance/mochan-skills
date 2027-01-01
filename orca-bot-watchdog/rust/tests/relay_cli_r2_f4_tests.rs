//! R2 adversarial tests for `orca-bot-relay`: F3 (hop-0 fencing & `--silent` priority),
//! F4 (`requestSent` 3-way classification & rollback error exit 3), F6 (body-file & redaction),
//! and F7 (`lookup_valid_target_chat` `--all` error & truncation propagation).

mod common;

use common::relay::{MockTransport, T0, base_dispatch, chat_row, env_at, setup_dirs};
use common::{CALLER_ID, CHAT_1, CHAT_2};
use orca_bot_watchdog::model::BotChatsResult;
use orca_bot_watchdog::orca_cli::{AgentSendReq, CliCallError, OrcaCliRunner, SendCallResult};
use orca_bot_watchdog::relay_cli::parse_relay_cli_args;
use orca_bot_watchdog::relay_model::RelayRecord;
use orca_bot_watchdog::relay_ops::{
    ChatTarget, TerminalReq, run_complete, run_complete_with_writer, run_dispatch,
    run_dispatch_with_writer,
};
use orca_bot_watchdog::relay_store::{RelayRecordWriter, RelayStore};
use orca_bot_watchdog::relay_transport::{AutoCallResult, AutoCreateReq, RelayOrcaTransport};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

struct FailRollbackWriter {
    writes_left: AtomicUsize,
}

impl RelayRecordWriter for FailRollbackWriter {
    fn write_relay(&self, store: &RelayStore, rec: &RelayRecord) -> Result<(), String> {
        let prev = self.writes_left.load(Ordering::SeqCst);
        if prev == 0 {
            return Err("injected_rollback_write_failure".to_string());
        }
        self.writes_left.fetch_sub(1, Ordering::SeqCst);
        store.write_relay(rec)
    }
    fn delete_relay(&self, _store: &RelayStore, _relay_id: &str) -> Result<(), String> {
        Err("injected_rollback_delete_failure".to_string())
    }
}

fn write_fake_orca(dir: &Path, name: &str, script: &str) -> PathBuf {
    let p = dir.join(name);
    fs::write(&p, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
    p
}

fn silent_term(relay_id: &str, exp_hop: Option<u32>, exp_inst: Option<&str>) -> TerminalReq {
    TerminalReq {
        relay_id: relay_id.to_string(),
        subject: None,
        reason: Some("r".to_string()),
        body: None,
        silent: true,
        from_chat: None,
        expected_hop: exp_hop,
        expected_inst: exp_inst.map(str::to_string),
        dry_run: false,
    }
}

fn body_term(
    relay_id: &str,
    body: &str,
    exp_hop: Option<u32>,
    exp_inst: Option<&str>,
) -> TerminalReq {
    TerminalReq {
        relay_id: relay_id.to_string(),
        subject: Some("subj".to_string()),
        reason: Some("r".to_string()),
        body: Some(body.to_string()),
        silent: false,
        from_chat: None,
        expected_hop: exp_hop,
        expected_inst: exp_inst.map(str::to_string),
        dry_run: false,
    }
}

#[test]
fn r2_f3_hop0_initializing_fencing_and_silent_priority() {
    let (home, sd, bots) = setup_dirs("r2-f3");
    let tr = MockTransport::default();

    let mut bad_new = base_dispatch("R-NEW", "developer");
    bad_new.expected_inst = Some("NOT_HEX".into());
    let e_new = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &bad_new,
        &tr,
    )
    .unwrap_err();
    assert_eq!(
        (e_new.exit_code, e_new.code),
        (2, "invalid_chain_instance_id")
    );

    tr.create_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok("a0".into()));
    tr.run_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ambiguous {
            code: "runtime_timeout".into(),
            summary: "to".into(),
        });
    assert_eq!(
        run_dispatch(
            &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
            &base_dispatch("R0", "developer"),
            &tr
        )
        .unwrap_err()
        .exit_code,
        4
    );

    let e_bad_inst = run_complete(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 10),
        &silent_term("R0", None, Some("NOT_HEX")),
        &tr,
    )
    .unwrap_err();
    assert_eq!(
        (e_bad_inst.exit_code, e_bad_inst.code),
        (2, "invalid_chain_instance_id")
    );

    for (ambient, explicit) in [(Some(CHAT_1), None), (None, Some(CHAT_1)), (None, None)] {
        let mut sreq = silent_term("R0", None, None);
        sreq.from_chat = explicit.map(str::to_string);
        let ec =
            run_complete(&env_at(&home, &sd, &bots, ambient, T0 + 20), &sreq, &tr).unwrap_err();
        assert_eq!((ec.exit_code, ec.code), (4, "stale_hop_conflict"));

        let mut dreq = base_dispatch("R0", "developer");
        dreq.from_chat = explicit.map(str::to_string);
        let ed =
            run_dispatch(&env_at(&home, &sd, &bots, ambient, T0 + 25), &dreq, &tr).unwrap_err();
        assert_eq!((ed.exit_code, ed.code), (4, "stale_hop_conflict"));
    }

    let mut hop_req = base_dispatch("R0", "developer");
    hop_req.expected_hop = Some(1);
    assert_eq!(
        run_dispatch(
            &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 30),
            &hop_req,
            &tr
        )
        .unwrap_err()
        .code,
        "stale_hop_conflict"
    );

    let e_sil = run_complete(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 40),
        &silent_term("R0", None, None),
        &tr,
    )
    .unwrap_err();
    assert_eq!((e_sil.exit_code, e_sil.code), (4, "pending_op_unresolved"));
    assert!(
        RelayStore::open_writable(&sd, &home)
            .unwrap()
            .read_relay("R0")
            .unwrap()
            .unwrap()
            .pending_op
            .is_some()
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn r2_f4_request_sent_false_vs_missing_and_deterministic_reject_with_req_id() {
    let (home, sd, bots) = setup_dirs("r2-f4-sent");
    let dl = Instant::now() + Duration::from_secs(5);

    let fake_not_sent = write_fake_orca(
        &home,
        "orca-not-sent.sh",
        r#"case "$1 $2" in
          "automations create") echo '{"ok":true,"result":{"automation":{"id":"auto-ns"}}}' ;;
          "automations run") echo '{"ok":false,"error":{"code":"runtime_timeout","message":"connect failed","data":{"requestSent":false}}}'; exit 1 ;;
          "automations remove") echo '{"ok":true,"result":{"removed":true}}' ;;
          "agent list") echo '{"ok":true,"result":{"agents":[],"truncated":false}}' ;;
          "agent send") echo '{"ok":false,"error":{"code":"runtime_timeout","message":"pre-send","data":{"requestSent":false}}}'; exit 1 ;;
          *) echo '{"ok":true,"result":{}}' ;;
        esac"#,
    );
    let runner_ns = OrcaCliRunner {
        orca_bin: fake_not_sent.to_string_lossy().to_string(),
        cmd_timeout_ms: 4_000,
    };
    assert!(matches!(
        runner_ns.send_agent_message(
            &AgentSendReq {
                recipient: "orca_session_id:bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
                body_text: "hi",
                retry_request_id: None
            },
            dl
        ),
        SendCallResult::NotDispatched { .. }
    ));
    let err_ns = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &base_dispatch("R-NS", "developer"),
        &runner_ns,
    )
    .unwrap_err();
    assert_eq!(err_ns.exit_code, 4);
    assert!(!sd.join("relays/R-NS.json").exists());
    assert!(!sd.join("automation_cleanup/auto-ns.json").exists());

    let removed_flag = home.join("removed-ambig.flag");
    let fake_ambig = write_fake_orca(
        &home,
        "orca-ambig.sh",
        &format!(
            r#"case "$1 $2" in
              "automations create") echo '{{"ok":true,"result":{{"automation":{{"id":"auto-amb"}}}}}}' ;;
              "automations run") echo '{{"ok":false,"error":{{"code":"runtime_timeout","message":"after write"}}}}'; exit 1 ;;
              "automations remove") touch {:?}; echo '{{"ok":true,"result":{{"removed":true}}}}' ;;
              "agent list") echo '{{"ok":true,"result":{{"agents":[],"truncated":false}}}}' ;;
              "agent send") echo '{{"ok":false,"error":{{"code":"invalid_target","message":"bad","data":{{"orchestrationRequestId":"req-det"}}}}}}'; exit 1 ;;
            esac"#,
            removed_flag
        ),
    );
    let runner_amb = OrcaCliRunner {
        orca_bin: fake_ambig.to_string_lossy().to_string(),
        cmd_timeout_ms: 4_000,
    };
    let err_amb = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &base_dispatch("R-AMB", "developer"),
        &runner_amb,
    )
    .unwrap_err();
    assert_eq!(
        (err_amb.exit_code, err_amb.code),
        (4, "pending_delivery_unconfirmed")
    );
    assert!(!removed_flag.exists());
    assert!(sd.join("relays/R-AMB.json").exists());
    assert!(sd.join("automation_cleanup/auto-amb.json").exists());

    assert!(matches!(
        runner_amb.send_agent_message(
            &AgentSendReq {
                recipient: "orca_session_id:bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
                body_text: "hi",
                retry_request_id: None
            },
            dl
        ),
        SendCallResult::TerminalRejected { .. }
    ));

    let tr = MockTransport::default();
    tr.create_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok("a-runs-nd".into()));
    tr.run_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::Ok("run-1".into()));
    tr.runs_res
        .lock()
        .unwrap()
        .push_back(AutoCallResult::NotDispatched {
            code: "runtime_unavailable".into(),
            summary: "not spawned".into(),
        });
    let err_runs = run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &base_dispatch("R-RND", "developer"),
        &tr,
    )
    .unwrap_err();
    assert_eq!(
        (err_runs.exit_code, err_runs.code),
        (4, "pending_delivery_unconfirmed")
    );
    assert!(tr.removed.lock().unwrap().is_empty());
    assert!(sd.join("relays/R-RND.json").exists());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn r2_f4_rollback_write_fail_exit_3_and_replay_not_dispatched_keeps_req_id() {
    let (home, sd, bots) = setup_dirs("r2-f4-rb");
    let tr = MockTransport::default();
    tr.set_chats(
        "developer",
        false,
        vec![chat_row(CHAT_1, false, false, Some("settled"), Some(T0))],
    );
    tr.send_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::NotDispatched {
            code: "runtime_unavailable".into(),
            summary: "spawn failed".into(),
        });
    let mut req = base_dispatch("R-RB", "developer");
    req.chat = ChatTarget::Existing(CHAT_1.to_string());
    let w = FailRollbackWriter {
        writes_left: AtomicUsize::new(1),
    };
    let e_rb = run_dispatch_with_writer(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &req,
        &tr,
        &w,
    )
    .unwrap_err();
    assert_eq!((e_rb.exit_code, e_rb.code), (3, "state_write_failed"));

    tr.push_auto_ok("a1", "r1", "dispatched", CHAT_2);
    run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0),
        &base_dispatch("R-REP", "developer"),
        &tr,
    )
    .unwrap();
    tr.set_chats(
        "developer",
        false,
        vec![chat_row(CHAT_2, false, false, Some("settled"), Some(T0))],
    );
    tr.send_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::Ambiguous {
            code: "runtime_timeout".into(),
            summary: "to".into(),
            server_request_id: Some("srv-keep".into()),
        });
    let mut d2 = base_dispatch("R-REP", "developer");
    d2.issue = None;
    d2.root_session = None;
    assert_eq!(
        run_dispatch(
            &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 100),
            &d2,
            &tr
        )
        .unwrap_err()
        .exit_code,
        4
    );

    tr.send_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::NotDispatched {
            code: "runtime_unavailable".into(),
            summary: "pre-spawn".into(),
        });
    assert_eq!(
        run_dispatch(
            &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 200),
            &d2,
            &tr
        )
        .unwrap_err()
        .exit_code,
        4
    );
    let rec = RelayStore::open_writable(&sd, &home)
        .unwrap()
        .read_relay("R-REP")
        .unwrap()
        .unwrap();
    assert_eq!(
        rec.pending_op
            .as_ref()
            .and_then(|p| p.server_request_id.as_deref()),
        Some("srv-keep")
    );

    tr.send_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::Delivered { receipt_id: None });
    run_dispatch(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 300),
        &d2,
        &tr,
    )
    .unwrap();
    tr.send_res
        .lock()
        .unwrap()
        .push_back(SendCallResult::NotDispatched {
            code: "runtime_unavailable".into(),
            summary: "pre".into(),
        });
    let wc = FailRollbackWriter {
        writes_left: AtomicUsize::new(1),
    };
    let ec = run_complete_with_writer(
        &env_at(&home, &sd, &bots, Some(CALLER_ID), T0 + 400),
        &body_term("R-REP", "done", None, None),
        &tr,
        &wc,
    )
    .unwrap_err();
    assert_eq!((ec.exit_code, ec.code), (3, "state_write_failed"));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn r2_f6_body_file_symlink_owner_and_error_echo_truncation() {
    let (home, _, _) = setup_dirs("r2-f6");
    let real = home.join("body.txt");
    let link = home.join("body.lnk");
    fs::write(&real, "hello").unwrap();
    symlink(&real, &link).unwrap();
    let args: Vec<String> = [
        "dispatch",
        "--relay-id",
        "R1",
        "--to-bot",
        "developer",
        "--subject",
        "s",
        "--body-file",
        link.to_str().unwrap(),
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let e_sym = parse_relay_cli_args(&args).unwrap_err();
    assert_eq!((e_sym.exit_code, e_sym.code), (2, "body_file_symlink"));

    if unsafe { libc::geteuid() } != 0 && Path::new("/etc/hosts").exists() {
        let host_args: Vec<String> = [
            "dispatch",
            "--relay-id",
            "R1",
            "--to-bot",
            "developer",
            "--subject",
            "s",
            "--body-file",
            "/etc/hosts",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let e_own = parse_relay_cli_args(&host_args).unwrap_err();
        assert_eq!(
            (e_own.exit_code, e_own.code),
            (2, "body_file_owner_mismatch")
        );
    }

    let dl = Instant::now() + Duration::from_secs(5);
    let f_obj = write_fake_orca(
        &home,
        "orca-obj-err.sh",
        r#"echo '{"ok":false,"error":{"code":"runtime_error","message":"failed args --prompt SECRET_ONE"}}'; exit 1"#,
    );
    let r_obj = OrcaCliRunner {
        orca_bin: f_obj.to_string_lossy().to_string(),
        cmd_timeout_ms: 4_000,
    };
    if let AutoCallResult::Rejected { summary, .. } = r_obj.create_disabled_automation(
        &AutoCreateReq {
            bot_name: "developer",
            name: "n",
            prompt: "SECRET_ONE",
            agent: None,
            model: None,
            effort: None,
        },
        dl,
    ) {
        assert!(!summary.contains("SECRET_ONE"));
    } else {
        panic!("expected Rejected");
    }

    let f_str = write_fake_orca(
        &home,
        "orca-str-err.sh",
        r#"echo '{"ok":false,"error":"send failed [orca-bot-relay relay_id=r1] SECRET_TWO"}'; exit 1"#,
    );
    let r_str = OrcaCliRunner {
        orca_bin: f_str.to_string_lossy().to_string(),
        cmd_timeout_ms: 4_000,
    };
    if let SendCallResult::Ambiguous { summary, .. } = r_str.send_agent_message(
        &AgentSendReq {
            recipient: "orca_session_id:bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
            body_text: "SECRET_TWO",
            retry_request_id: None,
        },
        dl,
    ) {
        assert!(summary.contains("send failed"));
        assert!(!summary.contains("SECRET_TWO"));
    } else {
        panic!("expected Ambiguous for string error without code");
    }
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn r2_f7_lookup_valid_target_chat_all_error_and_truncation() {
    let (home, sd, bots) = setup_dirs("r2-f7");
    let tr = MockTransport::default();
    tr.set_chats("developer", false, Vec::new());

    tr.chats.lock().unwrap().insert(
        ("developer".into(), true),
        Err(CliCallError {
            code: "runtime_timeout".into(),
            summary: "to".into(),
            truncated: false,
        }),
    );
    let mut req = base_dispatch("R1", "developer");
    req.chat = ChatTarget::Existing(CHAT_1.to_string());
    let e1 = run_dispatch(&env_at(&home, &sd, &bots, Some(CALLER_ID), T0), &req, &tr).unwrap_err();
    assert_eq!((e1.exit_code, e1.code), (4, "orca_unavailable"));

    tr.chats.lock().unwrap().insert(
        ("developer".into(), true),
        Ok(BotChatsResult {
            chats: Vec::new(),
            truncated: true,
        }),
    );
    let e2 = run_dispatch(&env_at(&home, &sd, &bots, Some(CALLER_ID), T0), &req, &tr).unwrap_err();
    assert_eq!((e2.exit_code, e2.code), (4, "orca_unavailable"));

    tr.chats.lock().unwrap().insert(
        ("developer".into(), true),
        Ok(BotChatsResult {
            chats: vec![chat_row(CHAT_1, false, false, Some("settled"), Some(T0))],
            truncated: true,
        }),
    );
    assert!(run_dispatch(&env_at(&home, &sd, &bots, Some(CALLER_ID), T0), &req, &tr).is_ok());
    let _ = fs::remove_dir_all(&home);
}
