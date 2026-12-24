#![cfg(unix)]

use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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
    CallInputV1, MAX_KEEPALIVE_FRAMES, MAX_STDIN_JSON_BYTES, PROTOCOL_VERSION, ServeInputV1,
    SystemClock, constant_time_eq,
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

type UpstreamServer = (Arc<AtomicUsize>, Arc<AtomicBool>, thread::JoinHandle<()>);

fn spawn_fake_upstream(
    dir: &Path,
    rt_id: &str,
    tok: &str,
    handler: impl Fn(Value, &mut UnixStream) + Send + Sync + 'static,
) -> UpstreamServer {
    let sock_dir = dir.join("rt");
    fs::create_dir_all(&sock_dir).unwrap();
    fs::set_permissions(&sock_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let sock = sock_dir.join("orca.sock");
    let _ = fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).unwrap();
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let rt = json!({"runtimeId": rt_id, "authToken": tok, "pid": std::process::id(), "transports": [{"kind": "unix", "endpoint": sock.to_string_lossy()}]});
    write_0600(
        &dir.join("orca-runtime.json"),
        &serde_json::to_vec(&rt).unwrap(),
    );
    let (hits, stop) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicBool::new(false)),
    );
    let (hits_c, stop_c) = (Arc::clone(&hits), Arc::clone(&stop));
    let handle = thread::spawn(move || {
        while !stop_c.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    hits_c.fetch_add(1, Ordering::SeqCst);
                    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut line = String::new();
                    if BufReader::new(s.try_clone().unwrap())
                        .read_line(&mut line)
                        .unwrap_or(0)
                        > 0
                        && let Ok(val) = serde_json::from_str::<Value>(&line)
                    {
                        handler(val, &mut s);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(_) => break,
            }
        }
    });
    (hits, stop, handle)
}

fn write_0600(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn write_json_line(stream: &mut UnixStream, val: &Value) {
    let mut b = serde_json::to_vec(val).unwrap();
    b.push(b'\n');
    let _ = stream.write_all(&b);
}

fn ok_resp(id: &str, rt: &str, result: Value) -> Value {
    json!({"id": id, "ok": true, "_meta": {"runtimeId": rt}, "result": result})
}

fn write_bridge_meta(path: &Path, bridge_id: &str, sock: &Path, tok: &str) {
    let val = json!({
        "protocolVersion": PROTOCOL_VERSION, "bridgeId": bridge_id,
        "pid": std::process::id(), "socketPath": sock.to_string_lossy(),
        "authToken": tok, "startedAtMs": 1, "allowMutatingRpc": true
    });
    write_0600(path, &serde_json::to_vec(&val).unwrap());
}

fn read_json_line(r: &mut impl BufRead) -> Value {
    let mut line = String::new();
    r.read_line(&mut line).unwrap();
    serde_json::from_str(line.trim()).unwrap()
}

fn spawn_serve(bin: &str) -> std::process::Child {
    Command::new(bin)
        .arg("serve")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

fn dro_call(root: &Path, state: &Path, method: &str, params: Option<Value>) -> Option<String> {
    let out = execute_call_input(
        &CallInputV1 {
            user_data_dir: Some(root.to_string_lossy().into_owned()),
            state_dir: Some(state.to_string_lossy().into_owned()),
            method: method.to_string(),
            params,
            timeout_ms: Some(1500),
            direct_read_only: true,
        },
        root,
        &SystemClock,
    );
    assert!(!out.ok);
    out.error.map(|e| e.code)
}

fn bind_test_daemon(
    root: &Path,
    state_dir: &Path,
    allow: bool,
) -> Result<BridgeDaemon, &'static str> {
    BridgeDaemon::bind_with_backend(
        root.to_path_buf(),
        state_dir,
        allow,
        Arc::new(UnsupportedAxBackend),
        Arc::new(SystemClock),
    )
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
    assert_eq!(
        (
            snap.read_only_methods.len(),
            snap.mutating_methods.len(),
            snap.allow_mutating_rpc
        ),
        (32, 18, false)
    );
    assert!(
        constant_time_eq(b"secret-123", b"secret-123")
            && !constant_time_eq(b"secret-123", b"secret-124")
            && !constant_time_eq(b"", b"")
    );
}

#[test]
fn rpc_projection_scrubs_secrets_preview_scrollback_and_normalizes_unknown_errors() {
    let tmp = TempDir::new("scrub");
    let (hits, stop, th) = spawn_fake_upstream(tmp.path(), "rt-scrub", "tok-1", |req, stream| {
        let id = req["id"].as_str().unwrap_or("");
        let resp = match req["method"].as_str().unwrap_or("") {
            "status.get" => ok_resp(
                id,
                "rt-scrub",
                json!({
                    "runtimeId": "rt-scrub", "appVersion": "1.4.320", "graphStatus": "ready",
                    "hostPlatform": "darwin", "agentCliReceiptToken": "SYNTH_RECEIPT_TOKEN",
                    "extraSecret": "SYNTH_EXTRA"
                }),
            ),
            "ui.get" => ok_resp(
                id,
                "rt-scrub",
                json!({"ui": {
                    "uiZoomLevel": 0.0, "petVisible": true,
                    "browserKagiSessionLink": "SYNTH_KAGI_LINK",
                    "trustedOrcaHooks": ["SYNTH_HOOK"],
                    "hideWorkspacesFromOtherDevices": true
                }}),
            ),
            "accounts.list" => ok_resp(
                id,
                "rt-scrub",
                json!({"items": [{"id": "acc-1", "nested": {
                    "accessToken": "SYNTH_ACCESS_TOKEN", "apiKey": "SYNTH_API_KEY",
                    "headers": {"Authorization": "SYNTH_AUTH"}
                }}]}),
            ),
            "terminal.resolvePane" => ok_resp(
                id,
                "rt-scrub",
                json!({
                    "handle": "term-1", "preview": "SYNTH_SCREEN_TEXT",
                    "scrollback": "SYNTH_SCROLL", "rawOutput": "SYNTH_RAW"
                }),
            ),
            _ => json!({
                "id": id, "ok": false, "_meta": {"runtimeId": "rt-scrub"},
                "error": {"code": "custom_SYNTH_ERR", "message": "SYNTH_INTERNAL_STACK"}
            }),
        };
        write_json_line(stream, &resp);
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
    let (upstream_hits, stop_up, th_up) = spawn_fake_upstream(
        tmp.path(),
        "rt-dro",
        "tok-dro",
        |req, stream| {
            write_json_line(
                stream,
                &json!({"id": req["id"], "ok": true, "_meta": {"runtimeId": "rt-dro"}, "result": {}}),
            );
        },
    );

    let mut daemon = bind_test_daemon(tmp.path(), &state_dir, true).unwrap();
    let shutdown = daemon.shutdown_handle();
    let d_thread = thread::spawn(move || daemon.serve_until_shutdown());

    let default_serve: ServeInputV1 = serde_json::from_str("{}").unwrap();
    assert!(
        !default_serve.allow_mutating_rpc,
        "ServeInputV1 must default allow_mutating_rpc to false"
    );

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

    for (method, params) in [
        ("rpc.call", Some(json!({"method": "accounts.selectCodex"}))),
        ("ax.appendToComposer", Some(json!({"text": "hello"}))),
    ] {
        assert_eq!(
            dro_call(tmp.path(), &state_dir, method, params).as_deref(),
            Some("mutating_disabled")
        );
    }
    assert_eq!(
        upstream_hits.load(Ordering::SeqCst),
        0,
        "direct_read_only must send 0 upstream requests"
    );

    shutdown.store(true, Ordering::SeqCst);
    let _ = d_thread.join();

    let spy_hits = Arc::new(AtomicUsize::new(0));
    let spy_sock = state_dir.join("bridge-v1.sock");
    let _ = fs::remove_file(&spy_sock);
    let spy_listener = UnixListener::bind(&spy_sock).unwrap();
    fs::set_permissions(&spy_sock, fs::Permissions::from_mode(0o600)).unwrap();
    spy_listener.set_nonblocking(true).unwrap();
    write_bridge_meta(
        &state_dir.join("bridge-runtime.json"),
        "spy-bridge",
        &spy_sock,
        "tok-spy",
    );
    let spy_stop = Arc::new(AtomicBool::new(false));
    let (spy_hits_c, spy_stop_c) = (Arc::clone(&spy_hits), Arc::clone(&spy_stop));
    let spy_th = thread::spawn(move || {
        while !spy_stop_c.load(Ordering::Relaxed) {
            if spy_listener.accept().is_ok() {
                spy_hits_c.fetch_add(1, Ordering::SeqCst);
            } else {
                thread::sleep(Duration::from_millis(5));
            }
        }
    });

    assert_eq!(
        dro_call(
            tmp.path(),
            &state_dir,
            "rpc.call",
            Some(json!({"method": "accounts.selectCodex"}))
        )
        .as_deref(),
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
    write_0600(&regular_file, b"hello");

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

    let real_sock = sock_dir.join("orca.sock");
    let listener = UnixListener::bind(&real_sock).unwrap();
    fs::set_permissions(&real_sock, fs::Permissions::from_mode(0o600)).unwrap();
    write_rt(&real_sock, 0o644);
    assert!(load_runtime_socket_info(tmp.path()).is_none());

    let target_json = tmp.path().join("real.json");
    fs::rename(&rt_path, &target_json).unwrap();
    fs::set_permissions(&target_json, fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::symlink(&target_json, &rt_path).unwrap();
    assert!(load_runtime_socket_info(tmp.path()).is_none());
    let _ = fs::remove_file(&rt_path);
    drop(listener);

    for case in ["wrong_rt", "wrong_id", "eof", "too_many_keepalives"] {
        let sub = TempDir::new(case);
        let case_s = case.to_string();
        let (hits, stop, th) = spawn_fake_upstream(sub.path(), "rt-ok", "tok", move |req, s| {
            let id = req["id"].as_str().unwrap_or("");
            match case_s.as_str() {
                "wrong_rt" => write_json_line(s, &ok_resp(id, "rt-other", json!({}))),
                "wrong_id" => write_json_line(s, &ok_resp("wrong-id", "rt-ok", json!({}))),
                "too_many_keepalives" => {
                    for _ in 0..=(MAX_KEEPALIVE_FRAMES + 2) {
                        let _ = s.write_all(b"{\"_keepalive\":true}\n");
                    }
                }
                _ => {}
            }
        });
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
    let mut winner = bind_test_daemon(tmp.path(), &state_dir, false).unwrap();
    let winner_sock = winner.endpoints.sock_path.clone();
    let winner_meta_path = winner.endpoints.runtime_json_path.clone();
    let winner_bridge_id = winner.metadata.bridge_id.clone();

    let loser = bind_test_daemon(tmp.path(), &state_dir, false);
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

    for bad_tok in ["", "wrong-token"] {
        let mut s = UnixStream::connect(&winner_sock).unwrap();
        write_json_line(
            &mut s,
            &json!({"id": "r1", "authToken": bad_tok, "method": "bridge.health"}),
        );
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).unwrap();
        let resp: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            (&resp["ok"], &resp["error"]["code"]),
            (&json!(false), &json!("unauthorized"))
        );
    }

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
    assert_eq!(
        (&health["ok"], &health["allowMutatingRpc"]),
        (&json!(true), &json!(false))
    );

    shutdown.store(true, Ordering::SeqCst);
    let mut stopped_winner = th.join().unwrap();
    assert!(stopped_winner.is_cleaned_up() && !winner_sock.exists());

    drop(UnixListener::bind(&winner_sock).unwrap());
    write_0600(&winner_meta_path, b"{\"stale\":true}");

    let mut healed = bind_test_daemon(tmp.path(), &state_dir, false).unwrap();
    assert!(healed.endpoints.sock_path.exists());
    stopped_winner.cleanup_endpoints_while_locked();
    drop(stopped_winner);
    assert!(
        healed.endpoints.sock_path.exists(),
        "idempotent cleaned_up must protect new daemon"
    );
    healed.cleanup_endpoints_while_locked();
    assert!(!healed.endpoints.sock_path.exists());

    let bad_listener = UnixListener::bind(&winner_sock).unwrap();
    fs::set_permissions(&winner_sock, fs::Permissions::from_mode(0o600)).unwrap();
    write_bridge_meta(
        &winner_meta_path,
        "expected-bridge",
        &winner_sock,
        "tok-good",
    );
    let bad_th = thread::spawn(move || {
        if let Ok((mut s, _)) = bad_listener.accept() {
            let mut l = String::new();
            let _ = BufReader::new(s.try_clone().unwrap()).read_line(&mut l);
            let req: Value = serde_json::from_str(&l).unwrap();
            write_json_line(
                &mut s,
                &json!({"id": req["id"], "ok": true, "_meta": {"bridgeId": "wrong-bridge", "protocolVersion": 1}, "result": {}}),
            );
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
}

#[test]
fn cli_serve_bounded_first_line_crlf_and_status_doctor_invalid_inputs() {
    let bin = env!("CARGO_BIN_EXE_host-bridge-probe");

    // 1. Oversized first line with NO newline and stdin kept OPEN must exit on its own with request_too_large.
    let mut child = spawn_serve(bin);
    let mut stdin = child.stdin.take().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let _ = stdin.write_all(&vec![b'a'; MAX_STDIN_JSON_BYTES + 2]);
    let _ = stdin.flush();
    let deadline = Instant::now() + Duration::from_secs(3);
    let exit = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("serve did not truncate oversized stdin line while write end stayed open");
        }
        thread::sleep(Duration::from_millis(15));
    };
    drop(stdin);
    assert!(!exit.success());
    assert_eq!(read_json_line(&mut out)["errorCode"], "request_too_large");

    // 2. Valid CRLF first line becomes ready and exits 0 when stdin closes.
    let tmp = TempDir::new("crlf");
    let mut child2 = spawn_serve(bin);
    let mut stdin2 = child2.stdin.take().unwrap();
    let mut out2 = BufReader::new(child2.stdout.take().unwrap());
    let cfg = json!({"userDataDir": tmp.path(), "stateDir": tmp.path().join("st")});
    write!(stdin2, "{cfg}\r\n").unwrap();
    stdin2.flush().unwrap();
    assert_eq!(read_json_line(&mut out2)["ready"], true);
    drop(stdin2);
    assert!(child2.wait().unwrap().success());

    // 3. status rejects invalid paths and invalid UTF-8 with non-zero exit + invalid_input.
    for raw in [
        &br#"{"userDataDir":"/tmp/../escape"}"#[..],
        &br#"{"stateDir":"relative/bad"}"#[..],
        &[0xff, 0xfe][..],
    ] {
        let mut c = Command::new(bin)
            .arg("status")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(raw).unwrap();
        let res = c.wait_with_output().unwrap();
        assert!(!res.status.success());
        let v: Value = serde_json::from_slice(&res.stdout).unwrap();
        assert!(v["ok"] == false && v["errorCode"] == "invalid_input");
    }

    // 4. doctor with invalid ORCA_USER_DATA_PATH exits 0 with ok=true, status.ok=false, daemon.errorCode=invalid_input.
    let res = Command::new(bin)
        .arg("doctor")
        .env("ORCA_USER_DATA_PATH", "relative/bad")
        .output()
        .unwrap();
    assert!(res.status.success());
    let d: Value = serde_json::from_slice(&res.stdout).unwrap();
    assert!(d["ok"] == true && d["status"]["ok"] == false);
    assert_eq!(d["status"]["daemon"]["errorCode"], "invalid_input");
}
