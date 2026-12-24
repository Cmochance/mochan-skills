#![cfg(unix)]

mod common;

use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::{Value, json};

use common::{TempDir, ok_resp, spawn_fake_upstream, write_json_line};
use host_bridge_probe::cli::execute_call_input;
use host_bridge_probe::protocol::{CallInputV1, SystemClock};
use host_bridge_probe::runtime_rpc::{
    RpcAccessClass, authorize_rpc_call, call_runtime_rpc, sanitize_upstream_error_code,
};

#[test]
fn agent_session_rename_and_close_param_bounds_unicode_and_prefix_guards() {
    let tmp = TempDir::new("closeout-bounds");
    let (hits, stop, th) = spawn_fake_upstream(tmp.path(), "rt-close", "tok-1", |req, stream| {
        let id = req["id"].as_str().unwrap_or("");
        let resp = match req["method"].as_str().unwrap_or("") {
            "agentSession.rename" => ok_resp(
                id,
                "rt-close",
                json!({
                    "name": req["params"]["name"].clone(),
                    "applied": true
                }),
            ),
            "agentSession.close" => ok_resp(id, "rt-close", json!({"ok": true})),
            _ => ok_resp(id, "rt-close", json!({})),
        };
        write_json_line(stream, &resp);
    });

    let clock = SystemClock;
    let too_long_id = "a".repeat(129);
    let bad_session_ids = [
        "",
        "abc1234",
        too_long_id.as_str(),
        "orca_session_id:0bc87550-56b4-4fb7-a68a-a2b0dc5f1212",
        "term_abc",
        "term_123",
    ];

    for bad_id in bad_session_ids {
        let rename_params = json!({"sessionId": bad_id, "name": "[已合并] CHX-176"});
        assert_eq!(
            authorize_rpc_call("agentSession.rename", Some(&rename_params), true),
            Err("forbidden_params"),
            "rename should reject sessionId={bad_id:?}"
        );
        let err = call_runtime_rpc(
            tmp.path(),
            "agentSession.rename",
            Some(rename_params),
            true,
            Duration::from_secs(2),
            &clock,
        )
        .unwrap_err();
        assert_eq!(err.code, "forbidden_params");

        let close_params = json!({"sessionId": bad_id});
        assert_eq!(
            authorize_rpc_call("agentSession.close", Some(&close_params), true),
            Err("forbidden_params"),
            "close should reject sessionId={bad_id:?}"
        );
        let err = call_runtime_rpc(
            tmp.path(),
            "agentSession.close",
            Some(close_params),
            true,
            Duration::from_secs(2),
            &clock,
        )
        .unwrap_err();
        assert_eq!(err.code, "forbidden_params");
    }

    let extra_and_shape_cases: &[(&str, Option<Value>)] = &[
        (
            "agentSession.rename",
            Some(json!({"sessionId": "abcd1234", "name": "ok", "legacyAlias": true})),
        ),
        (
            "agentSession.close",
            Some(json!({"sessionId": "abcd1234", "extra": true})),
        ),
        ("agentSession.rename", None),
        ("agentSession.close", None),
        ("agentSession.rename", Some(json!(["abcd1234", "ok"]))),
        ("agentSession.close", Some(json!(["abcd1234"]))),
    ];
    for (method, params) in extra_and_shape_cases {
        assert_eq!(
            authorize_rpc_call(method, params.as_ref(), true),
            Err("forbidden_params"),
            "{method} should reject shape={params:?}"
        );
        let err = call_runtime_rpc(
            tmp.path(),
            method,
            params.clone(),
            true,
            Duration::from_secs(2),
            &clock,
        )
        .unwrap_err();
        assert_eq!(err.code, "forbidden_params");
    }

    let too_long_name = "x".repeat(513);
    let bad_rename_name_cases = [
        json!({"sessionId": "abcd1234"}),
        json!({"sessionId": "abcd1234", "name": "   "}),
        json!({"sessionId": "abcd1234", "name": too_long_name}),
        json!({"sessionId": "abcd1234", "name": "bad\ntitle"}),
        json!({"sessionId": "abcd1234", "name": "bad\u{0085}title"}),
        json!({"sessionId": "abcd1234", "name": "bad\u{202E}title"}),
        json!({"sessionId": "abcd1234", "name": "\u{200B}"}),
        json!({"sessionId": "abcd1234", "name": "\u{FEFF}"}),
        json!({"sessionId": "abcd1234", "name": "\u{2060}"}),
        json!({"sessionId": "abcd1234", "name": "\u{200D}"}),
        json!({"sessionId": "abcd1234", "name": "\u{200C}"}),
        json!({"sessionId": "abcd1234", "name": "\u{00AD}"}),
        json!({"sessionId": "abcd1234", "name": " \u{200D} "}),
        json!({"sessionId": "abcd1234", "name": "bad\u{2028}title"}),
        json!({"sessionId": "abcd1234", "name": "bad\u{2029}title"}),
    ];
    for params in bad_rename_name_cases {
        assert_eq!(
            authorize_rpc_call("agentSession.rename", Some(&params), true),
            Err("forbidden_params"),
            "rename should reject name params={params:?}"
        );
        let err = call_runtime_rpc(
            tmp.path(),
            "agentSession.rename",
            Some(params),
            true,
            Duration::from_secs(2),
            &clock,
        )
        .unwrap_err();
        assert_eq!(err.code, "forbidden_params");
    }

    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "invalid rename/close params must send 0 upstream requests"
    );

    let valid_min_id = "abcd1234";
    let valid_max_id = "a".repeat(128);
    let valid_title = "[已合并] CHX-176 状态栏去重与静默收口";

    let rename_min = json!({"sessionId": valid_min_id, "name": valid_title});
    assert_eq!(
        authorize_rpc_call("agentSession.rename", Some(&rename_min), true),
        Ok(RpcAccessClass::Mutating)
    );
    let res = call_runtime_rpc(
        tmp.path(),
        "agentSession.rename",
        Some(rename_min),
        true,
        Duration::from_secs(2),
        &clock,
    )
    .unwrap();
    assert_eq!(res.data, json!({"name": valid_title, "applied": true}));

    let rename_max = json!({"sessionId": valid_max_id, "name": valid_title});
    let res = call_runtime_rpc(
        tmp.path(),
        "agentSession.rename",
        Some(rename_max),
        true,
        Duration::from_secs(2),
        &clock,
    )
    .unwrap();
    assert_eq!(res.data, json!({"name": valid_title, "applied": true}));

    let valid_zwj_title = "[已合并] CHX-176 👨‍💻 测试";
    let rename_zwj = json!({"sessionId": valid_min_id, "name": valid_zwj_title});
    assert_eq!(
        authorize_rpc_call("agentSession.rename", Some(&rename_zwj), true),
        Ok(RpcAccessClass::Mutating)
    );
    let res = call_runtime_rpc(
        tmp.path(),
        "agentSession.rename",
        Some(rename_zwj),
        true,
        Duration::from_secs(2),
        &clock,
    )
    .unwrap();
    assert_eq!(res.data, json!({"name": valid_zwj_title, "applied": true}));

    let close_min = json!({"sessionId": valid_min_id});
    assert_eq!(
        authorize_rpc_call("agentSession.close", Some(&close_min), true),
        Ok(RpcAccessClass::Mutating)
    );
    let res = call_runtime_rpc(
        tmp.path(),
        "agentSession.close",
        Some(close_min),
        true,
        Duration::from_secs(2),
        &clock,
    )
    .unwrap();
    assert_eq!(res.data, json!({"ok": true}));

    let close_max = json!({"sessionId": "a".repeat(128)});
    let res = call_runtime_rpc(
        tmp.path(),
        "agentSession.close",
        Some(close_max),
        true,
        Duration::from_secs(2),
        &clock,
    )
    .unwrap();
    assert_eq!(res.data, json!({"ok": true}));
    assert_eq!(hits.load(Ordering::SeqCst), 5);

    stop.store(true, Ordering::SeqCst);
    let _ = th.join();
}

#[test]
fn agent_session_rename_and_close_mutating_gate_and_direct_read_only() {
    let tmp = TempDir::new("closeout-gate");
    let state_dir = tmp.path().join("state");
    let (hits, stop, th) = spawn_fake_upstream(tmp.path(), "rt-gate", "tok-1", |req, stream| {
        let id = req["id"].as_str().unwrap_or("");
        write_json_line(stream, &ok_resp(id, "rt-gate", json!({"ok": true})));
    });

    let clock = SystemClock;
    let rename_params = json!({"sessionId": "abcd1234", "name": "[已合并] CHX-176"});
    let close_params = json!({"sessionId": "abcd1234"});

    let rename_err = call_runtime_rpc(
        tmp.path(),
        "agentSession.rename",
        Some(rename_params.clone()),
        false,
        Duration::from_secs(2),
        &clock,
    )
    .unwrap_err();
    assert_eq!(rename_err.code, "mutating_disabled");

    let close_err = call_runtime_rpc(
        tmp.path(),
        "agentSession.close",
        Some(close_params.clone()),
        false,
        Duration::from_secs(2),
        &clock,
    )
    .unwrap_err();
    assert_eq!(close_err.code, "mutating_disabled");

    for (target, params) in [
        ("agentSession.rename", rename_params),
        ("agentSession.close", close_params),
    ] {
        let out = execute_call_input(
            &CallInputV1 {
                user_data_dir: Some(tmp.path().to_string_lossy().into_owned()),
                state_dir: Some(state_dir.to_string_lossy().into_owned()),
                method: "rpc.call".to_string(),
                params: Some(json!({"method": target, "params": params})),
                timeout_ms: Some(1500),
                direct_read_only: true,
            },
            tmp.path(),
            &clock,
        );
        assert!(!out.ok);
        assert_eq!(
            out.error.as_ref().map(|e| e.code.as_str()),
            Some("mutating_disabled")
        );
    }

    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "mutating gate and direct_read_only must send 0 upstream requests"
    );

    stop.store(true, Ordering::SeqCst);
    let _ = th.join();
}

#[test]
fn agent_session_rename_and_close_projection_and_upstream_error_allowlist() {
    let tmp = TempDir::new("closeout-proj");
    let (hits, stop, th) = spawn_fake_upstream(tmp.path(), "rt-proj", "tok-1", |req, stream| {
        let id = req["id"].as_str().unwrap_or("");
        let method = req["method"].as_str().unwrap_or("");
        let sid = req["params"]["sessionId"].as_str().unwrap_or("");
        let resp = match (method, sid) {
            ("agentSession.rename", "proj1234") => ok_resp(
                id,
                "rt-proj",
                json!({
                    "name": "[已合并] CHX-176",
                    "applied": true,
                    "agentCliReceiptToken": "SYNTH_TOK",
                    "nested": {"secret": "SYNTH_SEC"}
                }),
            ),
            ("agentSession.close", "proj1234") => ok_resp(
                id,
                "rt-proj",
                json!({
                    "ok": true,
                    "preview": "SYNTH_PREVIEW",
                    "extra": "SYNTH_EXTRA"
                }),
            ),
            (_, err_sid) => {
                let err_code = match err_sid {
                    "err_ident" => "agent_session_identity_required",
                    "err_oper1" => "agent_session_operation_invalid",
                    "err_struc" => "structured_agent_session_unsupported",
                    "err_param" => "invalid_params",
                    "err_notfd" => "agent_session_not_found",
                    _ => "custom_SYNTH_ERR",
                };
                json!({
                    "id": id,
                    "ok": false,
                    "_meta": {"runtimeId": "rt-proj"},
                    "error": {"code": err_code, "message": "SYNTH_RAW_MSG"}
                })
            }
        };
        write_json_line(stream, &resp);
    });

    let clock = SystemClock;
    let rename_res = call_runtime_rpc(
        tmp.path(),
        "agentSession.rename",
        Some(json!({"sessionId": "proj1234", "name": "[已合并] CHX-176"})),
        true,
        Duration::from_secs(2),
        &clock,
    )
    .unwrap();
    assert_eq!(
        rename_res.data,
        json!({"name": "[已合并] CHX-176", "applied": true})
    );
    assert!(
        !serde_json::to_string(&rename_res)
            .unwrap()
            .contains("SYNTH_")
    );

    let close_res = call_runtime_rpc(
        tmp.path(),
        "agentSession.close",
        Some(json!({"sessionId": "proj1234"})),
        true,
        Duration::from_secs(2),
        &clock,
    )
    .unwrap();
    assert_eq!(close_res.data, json!({"ok": true}));
    assert!(
        !serde_json::to_string(&close_res)
            .unwrap()
            .contains("SYNTH_")
    );

    for (sid, raw_code, expected) in [
        (
            "err_ident",
            "agent_session_identity_required",
            "agent_session_identity_required",
        ),
        (
            "err_oper1",
            "agent_session_operation_invalid",
            "agent_session_operation_invalid",
        ),
        (
            "err_struc",
            "structured_agent_session_unsupported",
            "structured_agent_session_unsupported",
        ),
        ("err_param", "invalid_params", "invalid_params"),
        ("err_notfd", "agent_session_not_found", "runtime_error"),
        ("err_synth", "custom_SYNTH_ERR", "runtime_error"),
    ] {
        assert_eq!(sanitize_upstream_error_code(Some(raw_code)), expected);
        let err = call_runtime_rpc(
            tmp.path(),
            "agentSession.close",
            Some(json!({"sessionId": sid})),
            true,
            Duration::from_secs(2),
            &clock,
        )
        .unwrap_err();
        assert_eq!(err.code, "rpc_upstream_error");
        assert_eq!(err.upstream_code.as_deref(), Some(expected));
    }

    assert_eq!(hits.load(Ordering::SeqCst), 8);

    stop.store(true, Ordering::SeqCst);
    let _ = th.join();
}
