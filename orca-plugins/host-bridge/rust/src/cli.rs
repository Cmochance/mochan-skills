use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use crate::bridge_client::{
    DaemonCallError, call_daemon, is_mutating_bridge_request, read_bridge_runtime_metadata,
};
use crate::bridge_daemon::{BridgeDaemon, default_ax_backend};
use crate::paths::{resolve_default_state_dir, resolve_orca_user_data_dir};
use crate::protocol::{
    BridgeCallOutputV1, BridgeErrorPayloadV1, BridgeStatusReportV1, CallInputV1, Clock,
    DaemonStatusV1, DoctorOutputV1, MAX_STDIN_JSON_BYTES, PROTOCOL_VERSION, RuntimeChannelStatusV1,
    ServeInputV1, SessionChannelStatusV1, StatusInputV1, SystemClock, sanitized_error_message,
};
use crate::runtime_rpc::{
    call_runtime_rpc, probe_runtime_channel, read_expected_orca_pid, rpc_allowlist_snapshot,
};
use crate::session_db::read_session_topology;

static SIGNAL_SHUTDOWN: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn handle_termination_signal(_sig: libc::c_int) {
    SIGNAL_SHUTDOWN.store(true, Ordering::SeqCst);
}

#[cfg(unix)]
fn install_signal_handlers() {
    SIGNAL_SHUTDOWN.store(false, Ordering::SeqCst);
    // SAFETY: `handle_termination_signal` only stores to an `AtomicBool`, which is async-signal-safe.
    unsafe {
        libc::signal(
            libc::SIGTERM,
            handle_termination_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            handle_termination_signal as *const () as libc::sighandler_t,
        );
    }
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn read_stdin_bounded() -> Result<Vec<u8>, &'static str> {
    let mut out = Vec::new();
    let mut handle = io::stdin().take((MAX_STDIN_JSON_BYTES + 1) as u64);
    handle.read_to_end(&mut out).map_err(|_| "invalid_input")?;
    if out.len() > MAX_STDIN_JSON_BYTES {
        return Err("request_too_large");
    }
    Ok(out)
}

fn call_err(code: &str, upstream_code: Option<String>) -> BridgeCallOutputV1 {
    BridgeCallOutputV1 {
        ok: false,
        via: None,
        result: None,
        error: Some(BridgeErrorPayloadV1 {
            code: code.to_string(),
            message: sanitized_error_message(code).to_string(),
            upstream_code,
        }),
    }
}

fn execute_direct_read_only(
    user_data_dir: &Path,
    method: &str,
    params: Option<Value>,
    timeout: Duration,
    clock: &dyn Clock,
) -> BridgeCallOutputV1 {
    match method {
        "bridge.health" => call_err("bridge_unavailable", None),
        "rpc.allowlist" => BridgeCallOutputV1 {
            ok: true,
            via: Some("direct_read_only".to_string()),
            result: Some(
                serde_json::to_value(rpc_allowlist_snapshot(false)).unwrap_or(Value::Null),
            ),
            error: None,
        },
        "rpc.call" => {
            let Some(rpc_method) = params
                .as_ref()
                .and_then(Value::as_object)
                .and_then(|m| m.get("method"))
                .and_then(Value::as_str)
            else {
                return call_err("invalid_method", None);
            };
            let rpc_params = params
                .as_ref()
                .and_then(Value::as_object)
                .and_then(|m| m.get("params"))
                .cloned();
            match call_runtime_rpc(user_data_dir, rpc_method, rpc_params, false, timeout, clock) {
                Ok(res) => BridgeCallOutputV1 {
                    ok: true,
                    via: Some("direct_read_only".to_string()),
                    result: Some(serde_json::to_value(res).unwrap_or(Value::Null)),
                    error: None,
                },
                Err(err) => call_err(err.code, err.upstream_code),
            }
        }
        "session.activeTarget" => match read_session_topology(user_data_dir) {
            Ok(topo) => BridgeCallOutputV1 {
                ok: true,
                via: Some("direct_read_only".to_string()),
                result: Some(serde_json::to_value(topo).unwrap_or(Value::Null)),
                error: None,
            },
            Err(code) => call_err(code, None),
        },
        "ax.status" => {
            let backend = default_ax_backend();
            let status = backend.status(read_expected_orca_pid(user_data_dir));
            BridgeCallOutputV1 {
                ok: true,
                via: Some("direct_read_only".to_string()),
                result: Some(serde_json::to_value(status).unwrap_or(Value::Null)),
                error: None,
            }
        }
        "ax.inspectComposer" => {
            let backend = default_ax_backend();
            let pid = read_expected_orca_pid(user_data_dir);
            match backend.inspect_composer(user_data_dir, pid, clock) {
                Ok(info) => BridgeCallOutputV1 {
                    ok: true,
                    via: Some("direct_read_only".to_string()),
                    result: Some(serde_json::to_value(info).unwrap_or(Value::Null)),
                    error: None,
                },
                Err(code) => call_err(code, None),
            }
        }
        _ => call_err("mutating_disabled", None),
    }
}

pub fn execute_call_input(
    input: &CallInputV1,
    home: &Path,
    clock: &dyn Clock,
) -> BridgeCallOutputV1 {
    let is_mutating = is_mutating_bridge_request(&input.method, input.params.as_ref());

    // Hard pre-connect gate: `direct_read_only` MUST reject mutating methods before
    // connecting to any daemon, touching runtime RPC, or invoking AX.
    if input.direct_read_only && is_mutating {
        return call_err("mutating_disabled", None);
    }

    let user_data_dir = match resolve_orca_user_data_dir(input.user_data_dir.as_deref(), home) {
        Ok(d) => d,
        Err(code) => return call_err(code, None),
    };
    let state_dir = match resolve_default_state_dir(&user_data_dir, input.state_dir.as_deref()) {
        Ok(d) => d,
        Err(code) => return call_err(code, None),
    };
    let timeout = Duration::from_millis(input.timeout_ms.unwrap_or(5_000).clamp(200, 30_000));

    match call_daemon(
        &state_dir,
        &input.method,
        input.params.clone(),
        timeout,
        is_mutating,
        clock,
    ) {
        Ok(res) => BridgeCallOutputV1 {
            ok: true,
            via: Some("daemon".to_string()),
            result: Some(res),
            error: None,
        },
        Err(DaemonCallError::TransportAfterWrite { mutating: true }) => {
            call_err("bridge_transport_unconfirmed", None)
        }
        Err(DaemonCallError::TransportAfterWrite { mutating: false }) => {
            call_err("bridge_unavailable", None)
        }
        Err(DaemonCallError::Protocol(code, upstream)) => call_err(code, upstream),
        Err(DaemonCallError::UnavailableBeforeWrite) => {
            if !is_mutating && input.direct_read_only {
                execute_direct_read_only(
                    &user_data_dir,
                    &input.method,
                    input.params.clone(),
                    timeout,
                    clock,
                )
            } else {
                call_err("bridge_unavailable", None)
            }
        }
    }
}

pub fn try_build_status_report(
    input: &StatusInputV1,
    home: &Path,
    clock: &dyn Clock,
) -> Result<BridgeStatusReportV1, &'static str> {
    let user_data_dir = resolve_orca_user_data_dir(input.user_data_dir.as_deref(), home)
        .map_err(|_| "invalid_input")?;
    let state_dir = resolve_default_state_dir(&user_data_dir, input.state_dir.as_deref())
        .map_err(|_| "invalid_input")?;

    let daemon = match read_bridge_runtime_metadata(&state_dir) {
        Ok(meta) => {
            let sock_name = Path::new(&meta.socket_path)
                .file_name()
                .and_then(|s| s.to_str())
                .map(ToString::to_string);
            match call_daemon(
                &state_dir,
                "bridge.health",
                None,
                Duration::from_millis(1_000),
                false,
                clock,
            ) {
                Ok(_) => DaemonStatusV1 {
                    running: true,
                    pid: Some(meta.pid),
                    bridge_id: Some(meta.bridge_id),
                    socket_name: sock_name,
                    allow_mutating_rpc: Some(meta.allow_mutating_rpc),
                    error_code: None,
                },
                Err(_) => DaemonStatusV1 {
                    running: false,
                    pid: None,
                    bridge_id: None,
                    socket_name: sock_name,
                    allow_mutating_rpc: None,
                    error_code: Some("bridge_unavailable".to_string()),
                },
            }
        }
        Err(code) => DaemonStatusV1 {
            running: false,
            pid: None,
            bridge_id: None,
            socket_name: None,
            allow_mutating_rpc: None,
            error_code: Some(code.to_string()),
        },
    };

    let channel_a = probe_runtime_channel(&user_data_dir);
    let channel_b = match read_session_topology(&user_data_dir) {
        Ok(topo) => SessionChannelStatusV1 {
            available: true,
            topology: Some(topo),
            error_code: None,
        },
        Err(code) => SessionChannelStatusV1 {
            available: false,
            topology: None,
            error_code: Some(code.to_string()),
        },
    };
    let channel_c = default_ax_backend().status(read_expected_orca_pid(&user_data_dir));

    Ok(BridgeStatusReportV1 {
        ok: true,
        protocol_version: PROTOCOL_VERSION,
        daemon,
        channel_a,
        channel_b,
        channel_c,
    })
}

fn run_serve() -> ExitCode {
    let mut stdin_lock = io::BufReader::new(io::stdin());
    let mut first_line = Vec::new();
    let input: ServeInputV1 = match (&mut stdin_lock)
        .take((MAX_STDIN_JSON_BYTES + 2) as u64)
        .read_until(b'\n', &mut first_line)
    {
        Ok(0) => ServeInputV1::default(),
        Ok(_) => {
            let line_bytes = match first_line.strip_suffix(b"\n") {
                Some(without_lf) => without_lf.strip_suffix(b"\r").unwrap_or(without_lf),
                None => first_line.as_slice(),
            };
            if line_bytes.len() > MAX_STDIN_JSON_BYTES {
                println!(
                    "{}",
                    json!({"ok": false, "ready": false, "errorCode": "request_too_large"})
                );
                return ExitCode::FAILURE;
            }
            match serde_json::from_slice(line_bytes) {
                Ok(v) => v,
                Err(_) => {
                    println!(
                        "{}",
                        json!({"ok": false, "ready": false, "errorCode": "invalid_input"})
                    );
                    return ExitCode::FAILURE;
                }
            }
        }
        Err(_) => {
            println!(
                "{}",
                json!({"ok": false, "ready": false, "errorCode": "invalid_input"})
            );
            return ExitCode::FAILURE;
        }
    };

    let home = home_dir();
    let user_data_dir = match resolve_orca_user_data_dir(input.user_data_dir.as_deref(), &home) {
        Ok(d) => d,
        Err(code) => {
            println!(
                "{}",
                json!({"ok": false, "ready": false, "errorCode": code})
            );
            return ExitCode::FAILURE;
        }
    };
    let state_dir = match resolve_default_state_dir(&user_data_dir, input.state_dir.as_deref()) {
        Ok(d) => d,
        Err(code) => {
            println!(
                "{}",
                json!({"ok": false, "ready": false, "errorCode": code})
            );
            return ExitCode::FAILURE;
        }
    };

    let mut daemon = match BridgeDaemon::bind(user_data_dir, &state_dir, input.allow_mutating_rpc) {
        Ok(d) => d,
        Err(code) => {
            println!(
                "{}",
                json!({"ok": false, "ready": false, "errorCode": code})
            );
            return ExitCode::FAILURE;
        }
    };

    #[cfg(unix)]
    install_signal_handlers();

    let shutdown = daemon.shutdown_handle();
    let sig_shutdown = std::sync::Arc::clone(&shutdown);
    thread::spawn(move || {
        while !sig_shutdown.load(Ordering::SeqCst) {
            if SIGNAL_SHUTDOWN.load(Ordering::SeqCst) {
                sig_shutdown.store(true, Ordering::SeqCst);
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
    });

    // Watch stdin EOF so parent worker exit or stdin close triggers graceful shutdown.
    let eof_shutdown = std::sync::Arc::clone(&shutdown);
    thread::spawn(move || {
        let mut scratch = [0u8; 64];
        loop {
            match stdin_lock.read(&mut scratch) {
                Ok(0) | Err(_) => {
                    eof_shutdown.store(true, Ordering::SeqCst);
                    break;
                }
                Ok(_) => {}
            }
        }
    });

    let sock_name = daemon
        .endpoints
        .sock_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("bridge-v1.sock");
    let ready_line = json!({
        "ok": true,
        "ready": true,
        "protocolVersion": PROTOCOL_VERSION,
        "bridgeId": daemon.metadata.bridge_id,
        "pid": daemon.metadata.pid,
        "socketName": sock_name,
        "allowMutatingRpc": daemon.metadata.allow_mutating_rpc,
    });
    println!("{ready_line}");
    let _ = io::stdout().flush();

    daemon.serve_until_shutdown();
    ExitCode::SUCCESS
}

pub fn run_from_env() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let sub = args.first().map(String::as_str).unwrap_or("doctor");
    let home = home_dir();
    let clock = SystemClock;

    match sub {
        "doctor" => {
            let status = match try_build_status_report(&StatusInputV1::default(), &home, &clock) {
                Ok(report) => report,
                Err(code) => {
                    let allow = rpc_allowlist_snapshot(false);
                    BridgeStatusReportV1 {
                        ok: false,
                        protocol_version: PROTOCOL_VERSION,
                        daemon: DaemonStatusV1 {
                            running: false,
                            pid: None,
                            bridge_id: None,
                            socket_name: None,
                            allow_mutating_rpc: None,
                            error_code: Some(code.to_string()),
                        },
                        channel_a: RuntimeChannelStatusV1 {
                            available: false,
                            runtime_id: None,
                            read_only_count: allow.read_only_methods.len(),
                            mutating_count: allow.mutating_methods.len(),
                            error_code: Some(code.to_string()),
                        },
                        channel_b: SessionChannelStatusV1 {
                            available: false,
                            topology: None,
                            error_code: Some(code.to_string()),
                        },
                        channel_c: default_ax_backend().status(None),
                    }
                }
            };
            let out = DoctorOutputV1 {
                ok: true,
                binary: "host-bridge-probe",
                version: env!("CARGO_PKG_VERSION"),
                platform: std::env::consts::OS,
                status,
            };
            println!(
                "{}",
                serde_json::to_string(&out).unwrap_or_else(|_| "{}".into())
            );
            ExitCode::SUCCESS
        }
        "status" => {
            let raw = match read_stdin_bounded() {
                Ok(b) => b,
                Err(code) => {
                    println!("{}", json!({"ok": false, "errorCode": code}));
                    return ExitCode::FAILURE;
                }
            };
            let Ok(text) = std::str::from_utf8(&raw) else {
                println!("{}", json!({"ok": false, "errorCode": "invalid_input"}));
                return ExitCode::FAILURE;
            };
            let trimmed = text.trim();
            let input: StatusInputV1 = if trimmed.is_empty() {
                StatusInputV1::default()
            } else {
                match serde_json::from_str(trimmed) {
                    Ok(v) => v,
                    Err(_) => {
                        println!("{}", json!({"ok": false, "errorCode": "invalid_input"}));
                        return ExitCode::FAILURE;
                    }
                }
            };
            let report = match try_build_status_report(&input, &home, &clock) {
                Ok(r) => r,
                Err(code) => {
                    println!("{}", json!({"ok": false, "errorCode": code}));
                    return ExitCode::FAILURE;
                }
            };
            println!(
                "{}",
                serde_json::to_string(&report).unwrap_or_else(|_| "{}".into())
            );
            ExitCode::SUCCESS
        }
        "call" => {
            let raw = match read_stdin_bounded() {
                Ok(b) => b,
                Err(code) => {
                    let out = call_err(code, None);
                    println!(
                        "{}",
                        serde_json::to_string(&out).unwrap_or_else(|_| "{}".into())
                    );
                    return ExitCode::FAILURE;
                }
            };
            let input: CallInputV1 = match serde_json::from_slice(&raw) {
                Ok(v) => v,
                Err(_) => {
                    let out = call_err("invalid_input", None);
                    println!(
                        "{}",
                        serde_json::to_string(&out).unwrap_or_else(|_| "{}".into())
                    );
                    return ExitCode::FAILURE;
                }
            };
            let out = execute_call_input(&input, &home, &clock);
            println!(
                "{}",
                serde_json::to_string(&out).unwrap_or_else(|_| "{}".into())
            );
            if out.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        "serve" => run_serve(),
        _ => {
            let out = call_err("invalid_method", None);
            println!(
                "{}",
                serde_json::to_string(&out).unwrap_or_else(|_| "{}".into())
            );
            ExitCode::FAILURE
        }
    }
}
