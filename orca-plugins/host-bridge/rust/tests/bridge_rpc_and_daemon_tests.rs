#![cfg(unix)]

use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use host_bridge_probe::ax_safety::UnsupportedAxBackend;
use host_bridge_probe::bridge_client::{
    DaemonCallError, call_daemon, is_mutating_bridge_request, read_bridge_runtime_metadata,
};
use host_bridge_probe::bridge_daemon::BridgeDaemon;
use host_bridge_probe::cli::execute_call_input;
use host_bridge_probe::paths::{MAX_UNIX_SOCKET_PATH_LEN, resolve_bridge_endpoints};
use host_bridge_probe::protocol::{
    CallInputV1, MAX_KEEPALIVE_FRAMES, PROTOCOL_VERSION, ServeInputV1, SystemClock,
    constant_time_eq,
};
use host_bridge_probe::runtime_rpc::{
    RPC_POLICY_TABLE, RpcAccessClass, authorize_rpc_call, call_runtime_rpc, is_denied_rpc_method,
    load_runtime_socket_info, rpc_allowlist_snapshot, sanitize_upstream_error_code,
    validate_ui_set_params,
};

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("hb-rpc-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
        Self(fs::canonicalize(&p).unwrap())
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn spawn_fake_upstream(
    user_data_dir: &Path,
    runtime_id: &str,
    auth_token: &str,
    handler: impl Fn(Value, &mut UnixStream) + Send + Sync + 'static,
) -> (
    PathBuf,
    Arc<AtomicUsize>,
    Arc<AtomicBool>,
    thread::JoinHandle<()>,
) {
    let sock_dir = user_data_dir.join("rt");
    fs::create_dir_all(&sock_dir).unwrap();
    fs::set_permissions(&sock_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let sock_path = sock_dir.join("orca.sock");
    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).unwrap();
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();

    let rt_json = json!({
        "runtimeId": runtime_id,
        "authToken": auth_token,
        "pid": std::process::id(),
        "transports": [{ "kind": "unix", "endpoint": sock_path.to_string_lossy() }]
    });
    let rt_path = user_data_dir.join("orca-runtime.json");
    fs::write(&rt_path, serde_json::to_vec(&rt_json).unwrap()).unwrap();
    fs::set_permissions(&rt_path, fs::Permissions::from_mode(0o600)).unwrap();

    let hits = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let hits_c = Arc::clone(&hits);
    let stop_c = Arc::clone(&stop);
    let handler = Arc::new(handler);
    let handle = thread::spawn(move || {
        while !stop_c.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    hits_c.fetch_add(1, Ordering::SeqCst);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut line = String::new();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    if reader.read_line(&mut line).unwrap_or(0) > 0
                        && let Ok(val) = serde_json::from_str::<Value>(&line)
                    {
                        handler(val, &mut stream);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (sock_path, hits, stop, handle)
}

#[test]
fn rpc_policy_table_exact_counts_disjoint_and_screen_methods_removed() {
    let mut read_only = HashSet::new();
    let mut mutating = HashSet::new();
    for spec in RPC_POLICY_TABLE {
        assert!(
            !is_denied_rpc_method(spec.method),
            "denied collision: {}",
            spec.method
        );
        match spec.access {
            RpcAccessClass::ReadOnly => {
                assert!(read_only.insert(spec.method), "dup RO {}", spec.method)
            }
            RpcAccessClass::Mutating => {
                assert!(mutating.insert(spec.method), "dup RW {}", spec.method)
            }
        }
    }
    assert_eq!(read_only.len(), 32);
    assert_eq!(mutating.len(), 18);
    assert_eq!(read_only.intersection(&mutating).count(), 0);

    for banned in [
        "terminal.list",
        "terminal.show",
        "terminal.read",
        "plugins.getLogs",
    ] {
        assert_eq!(
            authorize_rpc_call(banned, None, true),
            Err("method_not_allowlisted")
        );
    }
    for forbidden in [
        "secrets.get",
        "browser.eval",
        "files.read",
        "accounts.apiKeyList",
        "ui.hookTrust",
    ] {
        assert!(is_denied_rpc_method(forbidden));
        assert_eq!(
            authorize_rpc_call(forbidden, None, true),
            Err("forbidden_method")
        );
    }

    let snap = rpc_allowlist_snapshot(false);
    assert_eq!(snap.read_only_methods.len(), 32);
    assert_eq!(snap.mutating_methods.len(), 18);
    assert!(!snap.allow_mutating_rpc);
    assert!(constant_time_eq(b"secret-123", b"secret-123"));
    assert!(!constant_time_eq(b"secret-123", b"secret-124"));
    assert!(!constant_time_eq(b"", b""));
}

#[test]
fn rpc_projection_scrubs_secrets_preview_scrollback_and_normalizes_unknown_errors() {
    let tmp = TempDir::new("scrub");
    let (_sock, hits, stop, th) =
        spawn_fake_upstream(tmp.path(), "rt-scrub", "tok-1", |req, stream| {
            let id = req["id"].as_str().unwrap_or("");
            let method = req["method"].as_str().unwrap_or("");
            let resp = match method {
                "status.get" => json!({
                    "id": id, "ok": true, "_meta": {"runtimeId": "rt-scrub"},
                    "result": {
                        "runtimeId": "rt-scrub",
                        "appVersion": "1.4.320",
                        "graphStatus": "ready",
                        "hostPlatform": "darwin",
                        "agentCliReceiptToken": "SYNTH_RECEIPT_TOKEN",
                        "extraSecret": "SYNTH_EXTRA"
                    }
                }),
                "ui.get" => json!({
                    "id": id, "ok": true, "_meta": {"runtimeId": "rt-scrub"},
                    "result": {
                        "ui": {
                            "uiZoomLevel": 0.0,
                            "petVisible": true,
                            "browserKagiSessionLink": "SYNTH_KAGI_LINK",
                            "trustedOrcaHooks": ["SYNTH_HOOK"],
                            "hideWorkspacesFromOtherDevices": true
                        }
                    }
                }),
                "accounts.list" => json!({
                    "id": id, "ok": true, "_meta": {"runtimeId": "rt-scrub"},
                    "result": {
                        "items": [{
                            "id": "acc-1",
                            "nested": {
                                "accessToken": "SYNTH_ACCESS_TOKEN",
                                "apiKey": "SYNTH_API_KEY",
                                "headers": {"Authorization": "SYNTH_AUTH"}
                            }
                        }]
                    }
                }),
                "terminal.resolvePane" => json!({
                    "id": id, "ok": true, "_meta": {"runtimeId": "rt-scrub"},
                    "result": {
                        "handle": "term-1",
                        "preview": "SYNTH_SCREEN_TEXT",
                        "scrollback": "SYNTH_SCROLL",
                        "rawOutput": "SYNTH_RAW"
                    }
                }),
                _ => json!({
                    "id": id, "ok": false, "_meta": {"runtimeId": "rt-scrub"},
                    "error": {"code": "custom_SYNTH_ERR", "message": "SYNTH_INTERNAL_STACK"}
                }),
            };
            let mut bytes = serde_json::to_vec(&resp).unwrap();
            bytes.push(b'\n');
            let _ = stream.write_all(&bytes);
        });

    let clock = SystemClock;
    for m in [
        "status.get",
        "ui.get",
        "accounts.list",
        "terminal.resolvePane",
    ] {
        let res =
            call_runtime_rpc(tmp.path(), m, None, false, Duration::from_secs(2), &clock).unwrap();
        let dumped = serde_json::to_string(&res).unwrap();
        assert!(
            !dumped.contains("SYNTH_"),
            "leaked synthetic secret in {m}: {dumped}"
        );
    }
    let err = call_runtime_rpc(
        tmp.path(),
        "repo.list",
        None,
        false,
        Duration::from_secs(2),
        &clock,
    )
    .unwrap_err();
    assert_eq!(err.code, "rpc_upstream_error");
    assert_eq!(err.upstream_code.as_deref(), Some("runtime_error"));
    assert_eq!(
        sanitize_upstream_error_code(Some("terminal_busy")),
        "terminal_busy"
    );
    assert_eq!(
        sanitize_upstream_error_code(Some("custom_SYNTH_ERR")),
        "runtime_error"
    );

    // ui.set rejects disallowed keys with ZERO upstream requests.
    let before_hits = hits.load(Ordering::SeqCst);
    assert_eq!(
        validate_ui_set_params(Some(&json!({"trustedOrcaHooks": []}))),
        Err("forbidden_params")
    );
    let ui_err = call_runtime_rpc(
        tmp.path(),
        "ui.set",
        Some(json!({"trustedOrcaHooks": ["bad"]})),
        true,
        Duration::from_secs(2),
        &clock,
    )
    .unwrap_err();
    assert_eq!(ui_err.code, "forbidden_params");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        before_hits,
        "forbidden ui.set must not touch upstream"
    );

    stop.store(true, Ordering::SeqCst);
    let _ = th.join();
}

#[test]
fn direct_read_only_blocks_mutations_before_connecting_even_when_daemon_online() {
    let tmp = TempDir::new("dro");
    let state_dir = tmp.path().join("state");
    let (_sock, upstream_hits, stop_up, th_up) =
        spawn_fake_upstream(tmp.path(), "rt-dro", "tok-dro", |req, stream| {
            let resp = json!({
                "id": req["id"], "ok": true, "_meta": {"runtimeId": "rt-dro"}, "result": {}
            });
            let mut b = serde_json::to_vec(&resp).unwrap();
            b.push(b'\n');
            let _ = stream.write_all(&b);
        });

    let mut daemon = BridgeDaemon::bind_with_backend(
        tmp.path().to_path_buf(),
        &state_dir,
        true, // daemon online with allowMutatingRpc = true!
        Arc::new(UnsupportedAxBackend),
        Arc::new(SystemClock),
    )
    .unwrap();
    let shutdown = daemon.shutdown_handle();
    let d_thread = thread::spawn(move || daemon.serve_until_shutdown());

    // Spy socket replaced? Even better: verify ServeInputV1 default fail-closed too.
    let default_serve: ServeInputV1 = serde_json::from_str("{}").unwrap();
    assert!(
        !default_serve.allow_mutating_rpc,
        "ServeInputV1 must default allow_mutating_rpc to false"
    );

    // Remove nothing: daemon is live and accepts mutating requests normally,
    // yet direct_read_only=true MUST reject BEFORE connecting!
    assert!(is_mutating_bridge_request(
        "ax.appendToComposer",
        Some(&json!({"text": "hi"}))
    ));
    assert!(is_mutating_bridge_request(
        "rpc.call",
        Some(&json!({"method": "accounts.selectCodex"}))
    ));
    assert!(!is_mutating_bridge_request(
        "rpc.call",
        Some(&json!({"method": "status.get"}))
    ));

    let clock = SystemClock;
    for (method, params) in [
        ("rpc.call", Some(json!({"method": "accounts.selectCodex"}))),
        ("ax.appendToComposer", Some(json!({"text": "hello"}))),
    ] {
        let out = execute_call_input(
            &CallInputV1 {
                user_data_dir: Some(tmp.path().to_string_lossy().into_owned()),
                state_dir: Some(state_dir.to_string_lossy().into_owned()),
                method: method.to_string(),
                params,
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
        upstream_hits.load(Ordering::SeqCst),
        0,
        "direct_read_only must send 0 upstream requests"
    );

    // Also prove 0 daemon connections by replacing socket with a counting listener for this check.
    shutdown.store(true, Ordering::SeqCst);
    let _ = d_thread.join();

    let spy_hits = Arc::new(AtomicUsize::new(0));
    let spy_sock = state_dir.join("bridge-v1.sock");
    let _ = fs::remove_file(&spy_sock);
    let spy_listener = UnixListener::bind(&spy_sock).unwrap();
    fs::set_permissions(&spy_sock, fs::Permissions::from_mode(0o600)).unwrap();
    spy_listener.set_nonblocking(true).unwrap();
    let meta = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "bridgeId": "spy-bridge",
        "pid": std::process::id(),
        "socketPath": spy_sock.to_string_lossy(),
        "authToken": "tok-spy",
        "startedAtMs": 1,
        "allowMutatingRpc": true
    });
    let meta_path = state_dir.join("bridge-runtime.json");
    fs::write(&meta_path, serde_json::to_vec(&meta).unwrap()).unwrap();
    fs::set_permissions(&meta_path, fs::Permissions::from_mode(0o600)).unwrap();
    let spy_stop = Arc::new(AtomicBool::new(false));
    let spy_hits_c = Arc::clone(&spy_hits);
    let spy_stop_c = Arc::clone(&spy_stop);
    let spy_th = thread::spawn(move || {
        while !spy_stop_c.load(Ordering::Relaxed) {
            if spy_listener.accept().is_ok() {
                spy_hits_c.fetch_add(1, Ordering::SeqCst);
            } else {
                thread::sleep(Duration::from_millis(5));
            }
        }
    });

    let blocked = execute_call_input(
        &CallInputV1 {
            user_data_dir: Some(tmp.path().to_string_lossy().into_owned()),
            state_dir: Some(state_dir.to_string_lossy().into_owned()),
            method: "rpc.call".to_string(),
            params: Some(json!({"method": "accounts.selectCodex"})),
            timeout_ms: Some(1500),
            direct_read_only: true,
        },
        tmp.path(),
        &clock,
    );
    assert_eq!(
        blocked.error.as_ref().map(|e| e.code.as_str()),
        Some("mutating_disabled")
    );
    thread::sleep(Duration::from_millis(25));
    assert_eq!(
        spy_hits.load(Ordering::SeqCst),
        0,
        "must connect 0 times to daemon"
    );

    spy_stop.store(true, Ordering::SeqCst);
    let _ = spy_th.join();
    stop_up.store(true, Ordering::SeqCst);
    let _ = th_up.join();
}

#[test]
fn runtime_endpoint_permission_checks_and_transport_mismatch_latching() {
    let tmp = TempDir::new("rt-sec");
    let sock_dir = tmp.path().join("rt");
    fs::create_dir_all(&sock_dir).unwrap();
    fs::set_permissions(&sock_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let regular_file = sock_dir.join("not-a-sock");
    fs::write(&regular_file, b"hello").unwrap();
    fs::set_permissions(&regular_file, fs::Permissions::from_mode(0o600)).unwrap();

    // 1. Endpoint is regular file (not socket) -> refused.
    let rt_path = tmp.path().join("orca-runtime.json");
    let write_rt = |endpoint: &Path, mode: u32| {
        let _ = fs::remove_file(&rt_path);
        fs::write(
            &rt_path,
            serde_json::to_vec(&json!({
                "runtimeId": "rt-1", "authToken": "tok-1", "pid": 1,
                "transports": [{"kind": "unix", "endpoint": endpoint.to_string_lossy()}]
            }))
            .unwrap(),
        )
        .unwrap();
        fs::set_permissions(&rt_path, fs::Permissions::from_mode(mode)).unwrap();
    };
    write_rt(&regular_file, 0o600);
    assert!(load_runtime_socket_info(tmp.path()).is_none());

    // 2. Wide permissions on orca-runtime.json (0o644) -> refused.
    let real_sock = sock_dir.join("orca.sock");
    let listener = UnixListener::bind(&real_sock).unwrap();
    fs::set_permissions(&real_sock, fs::Permissions::from_mode(0o600)).unwrap();
    write_rt(&real_sock, 0o644);
    assert!(load_runtime_socket_info(tmp.path()).is_none());

    // 3. Symlinked orca-runtime.json -> refused.
    let target_json = tmp.path().join("real.json");
    fs::rename(&rt_path, &target_json).unwrap();
    fs::set_permissions(&target_json, fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::symlink(&target_json, &rt_path).unwrap();
    assert!(load_runtime_socket_info(tmp.path()).is_none());
    let _ = fs::remove_file(&rt_path);
    drop(listener);

    // 4. Upstream wrong runtimeId / wrong id / post-write EOF / >64 keepalives -> latched single send, rpc_transport_unconfirmed.
    for case in ["wrong_rt", "wrong_id", "eof", "too_many_keepalives"] {
        let sub = TempDir::new(case);
        let case_s = case.to_string();
        let (_s, hits, stop, th) = spawn_fake_upstream(
            sub.path(),
            "rt-ok",
            "tok",
            move |req, stream| {
                let id = req["id"].as_str().unwrap_or("");
                match case_s.as_str() {
                    "wrong_rt" => {
                        let b = serde_json::to_vec(&json!({"id": id, "ok": true, "_meta": {"runtimeId": "rt-other"}, "result": {}})).unwrap();
                        let _ = stream.write_all(&b);
                        let _ = stream.write_all(b"\n");
                    }
                    "wrong_id" => {
                        let b = serde_json::to_vec(&json!({"id": "wrong-id", "ok": true, "_meta": {"runtimeId": "rt-ok"}, "result": {}})).unwrap();
                        let _ = stream.write_all(&b);
                        let _ = stream.write_all(b"\n");
                    }
                    "eof" => {}
                    "too_many_keepalives" => {
                        for _ in 0..=(MAX_KEEPALIVE_FRAMES + 2) {
                            let _ = stream.write_all(b"{\"_keepalive\":true}\n");
                        }
                    }
                    _ => {}
                }
            },
        );
        let err = call_runtime_rpc(
            sub.path(),
            "updater.check",
            None,
            true,
            Duration::from_secs(2),
            &SystemClock,
        )
        .unwrap_err();
        assert_eq!(err.code, "rpc_transport_unconfirmed", "case {case}");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "mutating call must never retry ({case})"
        );
        stop.store(true, Ordering::SeqCst);
        let _ = th.join();
    }
}

#[test]
fn socket_path_length_boundary_auth_lock_recovery_and_idempotent_cleanup() {
    let tmp = TempDir::new("bounds");
    // Construct state dirs whose `<dir>/bridge-v1.sock` lengths are 95, 96, 97 bytes.
    let base = tmp.path().to_string_lossy().into_owned();
    let suffix = "/bridge-v1.sock";
    for target_len in [95usize, 96usize, 97usize] {
        let pad_len = target_len.saturating_sub(base.len() + 1 + suffix.len());
        let dir = tmp.path().join("a".repeat(pad_len.max(1)));
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let canon = fs::canonicalize(&dir).unwrap();
        let direct_len = canon.join("bridge-v1.sock").as_os_str().len();
        let ep = resolve_bridge_endpoints(&canon).unwrap();
        assert!(ep.sock_path.as_os_str().len() <= MAX_UNIX_SOCKET_PATH_LEN);
        if direct_len <= MAX_UNIX_SOCKET_PATH_LEN {
            assert_eq!(ep.sock_path, canon.join("bridge-v1.sock"));
        } else {
            assert_ne!(ep.sock_path, canon.join("bridge-v1.sock"));
            assert!(
                ep.sock_path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("hb-")
            );
        }
    }

    // Lock contention loser must NOT delete winner's socket/metadata; wrong/empty token rejected.
    let state_dir = tmp.path().join("daemon-state");
    let mut winner = BridgeDaemon::bind_with_backend(
        tmp.path().to_path_buf(),
        &state_dir,
        false,
        Arc::new(UnsupportedAxBackend),
        Arc::new(SystemClock),
    )
    .unwrap();
    let winner_sock = winner.endpoints.sock_path.clone();
    let winner_meta_path = winner.endpoints.runtime_json_path.clone();
    let winner_bridge_id = winner.metadata.bridge_id.clone();

    let loser = BridgeDaemon::bind_with_backend(
        tmp.path().to_path_buf(),
        &state_dir,
        false,
        Arc::new(UnsupportedAxBackend),
        Arc::new(SystemClock),
    );
    assert!(matches!(loser, Err("daemon_already_running")));
    assert!(
        winner_sock.exists(),
        "lock loser must not remove winner socket"
    );
    assert!(
        winner_meta_path.exists(),
        "lock loser must not remove winner runtime json"
    );

    let shutdown = winner.shutdown_handle();
    let th = thread::spawn(move || {
        winner.serve_until_shutdown();
        winner
    });

    // Empty / wrong auth token -> unauthorized.
    for bad_tok in ["", "wrong-token"] {
        let mut s = UnixStream::connect(&winner_sock).unwrap();
        let frame = json!({"id": "r1", "authToken": bad_tok, "method": "bridge.health"});
        let mut b = serde_json::to_vec(&frame).unwrap();
        b.push(b'\n');
        s.write_all(&b).unwrap();
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).unwrap();
        let resp: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["error"]["code"], "unauthorized");
    }

    // Valid client call works and verifies bridge_id + protocol_version.
    let meta = read_bridge_runtime_metadata(&state_dir).unwrap();
    assert_eq!(meta.bridge_id, winner_bridge_id);
    let health = call_daemon(
        &state_dir,
        "bridge.health",
        None,
        Duration::from_secs(2),
        false,
        &SystemClock,
    )
    .unwrap();
    assert_eq!(health["ok"], true);
    assert_eq!(health["allowMutatingRpc"], false);

    // Bridge-level wrong bridgeId / post-write EOF returns TransportAfterWrite.
    shutdown.store(true, Ordering::SeqCst);
    let mut stopped_winner = th.join().unwrap();
    assert!(stopped_winner.is_cleaned_up());
    assert!(!winner_sock.exists());

    // Simulate SIGKILL leftover stale socket + runtime json -> next daemon self-heals while locked.
    let stale_listener = UnixListener::bind(&winner_sock).unwrap();
    drop(stale_listener);
    fs::write(&winner_meta_path, b"{\"stale\":true}").unwrap();
    fs::set_permissions(&winner_meta_path, fs::Permissions::from_mode(0o600)).unwrap();

    let mut healed = BridgeDaemon::bind_with_backend(
        tmp.path().to_path_buf(),
        &state_dir,
        false,
        Arc::new(UnsupportedAxBackend),
        Arc::new(SystemClock),
    )
    .unwrap();
    assert!(healed.endpoints.sock_path.exists());
    // Dropping already-cleaned `stopped_winner` MUST NOT delete `healed`'s socket!
    stopped_winner.cleanup_endpoints_while_locked();
    drop(stopped_winner);
    assert!(
        healed.endpoints.sock_path.exists(),
        "idempotent cleaned_up must protect new daemon"
    );
    healed.cleanup_endpoints_while_locked();
    assert!(!healed.endpoints.sock_path.exists());

    // Verify bridge client post-write wrong bridgeId -> TransportAfterWrite { mutating: true }.
    let bad_listener = UnixListener::bind(&winner_sock).unwrap();
    fs::set_permissions(&winner_sock, fs::Permissions::from_mode(0o600)).unwrap();
    let bad_meta = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "bridgeId": "expected-bridge",
        "pid": std::process::id(),
        "socketPath": winner_sock.to_string_lossy(),
        "authToken": "tok-good",
        "startedAtMs": 1,
        "allowMutatingRpc": true
    });
    fs::write(&winner_meta_path, serde_json::to_vec(&bad_meta).unwrap()).unwrap();
    fs::set_permissions(&winner_meta_path, fs::Permissions::from_mode(0o600)).unwrap();
    let bad_th = thread::spawn(move || {
        if let Ok((mut s, _)) = bad_listener.accept() {
            let mut l = String::new();
            let _ = BufReader::new(s.try_clone().unwrap()).read_line(&mut l);
            let req: Value = serde_json::from_str(&l).unwrap();
            let resp = json!({
                "id": req["id"], "ok": true,
                "_meta": {"bridgeId": "wrong-bridge", "protocolVersion": 1},
                "result": {}
            });
            let mut b = serde_json::to_vec(&resp).unwrap();
            b.push(b'\n');
            let _ = s.write_all(&b);
        }
    });
    let err = call_daemon(
        &state_dir,
        "ax.appendToComposer",
        Some(json!({"text": "x"})),
        Duration::from_secs(2),
        true,
        &SystemClock,
    )
    .unwrap_err();
    assert_eq!(err, DaemonCallError::TransportAfterWrite { mutating: true });
    let _ = bad_th.join();
    let _ = Instant::now();
}
