#[cfg(unix)]
use std::fs::{self, File, OpenOptions};
#[cfg(unix)]
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::thread;
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
use serde_json::{Value, json};

#[cfg(not(target_os = "macos"))]
use crate::ax_safety::UnsupportedAxBackend;
use crate::ax_safety::{ComposerAxBackend, validate_composer_append_text};
#[cfg(target_os = "macos")]
use crate::macos_ax::MacosAxBackend;
use crate::paths::BridgeEndpoints;
#[cfg(unix)]
use crate::paths::{current_euid, resolve_bridge_endpoints};
use crate::protocol::{
    BridgeRequestFrameV1, BridgeResponseFrameV1, BridgeRuntimeMetadataV1, Clock,
    MAX_BRIDGE_FRAME_BYTES, PROTOCOL_VERSION, SystemClock, constant_time_eq,
};
#[cfg(unix)]
use crate::runtime_rpc::{
    RpcAccessClass, authorize_rpc_call, call_runtime_rpc, read_expected_orca_pid,
    rpc_allowlist_snapshot,
};
#[cfg(unix)]
use crate::session_db::read_session_topology;

#[cfg(unix)]
const LOCK_RETRY_STEP: Duration = Duration::from_millis(25);
#[cfg(unix)]
const LOCK_RETRY_BUDGET: Duration = Duration::from_millis(1_200);
#[cfg(unix)]
const SHUTDOWN_DRAIN_BUDGET: Duration = Duration::from_millis(300);
#[cfg(unix)]
const MAX_CONCURRENT_CONNS: usize = 16;

pub fn default_ax_backend() -> Arc<dyn ComposerAxBackend> {
    #[cfg(target_os = "macos")]
    {
        Arc::new(MacosAxBackend)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Arc::new(UnsupportedAxBackend)
    }
}

#[cfg(unix)]
fn random_hex(num_bytes: usize) -> Result<String, &'static str> {
    let mut f = File::open("/dev/urandom").map_err(|_| "bridge_unavailable")?;
    let mut buf = vec![0u8; num_bytes];
    f.read_exact(&mut buf).map_err(|_| "bridge_unavailable")?;
    let mut out = String::with_capacity(num_bytes * 2);
    for b in buf {
        out.push_str(&format!("{b:02x}"));
    }
    Ok(out)
}

#[cfg(unix)]
fn acquire_exclusive_lock(lock_path: &Path) -> Result<File, &'static str> {
    let euid = current_euid();
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(lock_path)
        .map_err(|_| "bridge_unavailable")?;
    let meta = file.metadata().map_err(|_| "bridge_unavailable")?;
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != euid {
        return Err("bridge_unavailable");
    }
    if (meta.mode() & 0o077) != 0 {
        let _ = fs::set_permissions(lock_path, fs::Permissions::from_mode(0o600));
    }

    let deadline = Instant::now() + LOCK_RETRY_BUDGET;
    loop {
        // SAFETY: `file.as_raw_fd()` is a live open file descriptor owned by `file`.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(file);
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) || err.raw_os_error() == Some(libc::EAGAIN)
        {
            if Instant::now() >= deadline {
                return Err("daemon_already_running");
            }
            thread::sleep(LOCK_RETRY_STEP);
            continue;
        }
        return Err("bridge_unavailable");
    }
}

#[cfg(unix)]
fn remove_stale_endpoints_locked(ep: &BridgeEndpoints) {
    let euid = current_euid();
    if let Ok(m) = fs::symlink_metadata(&ep.sock_path)
        && !m.file_type().is_symlink()
        && m.file_type().is_socket()
        && m.uid() == euid
    {
        let _ = fs::remove_file(&ep.sock_path);
    }
    if let Ok(m) = fs::symlink_metadata(&ep.runtime_json_path)
        && !m.file_type().is_symlink()
        && m.is_file()
        && m.uid() == euid
    {
        let _ = fs::remove_file(&ep.runtime_json_path);
    }
}

#[cfg(unix)]
fn write_runtime_metadata_atomic(
    path: &Path,
    meta: &BridgeRuntimeMetadataV1,
) -> Result<(), &'static str> {
    let parent = path.parent().ok_or("bridge_unavailable")?;
    let nonce = random_hex(6)?;
    let tmp = parent.join(format!(
        ".bridge-runtime.{}.{nonce}.tmp",
        std::process::id()
    ));
    let payload = serde_json::to_vec(meta).map_err(|_| "bridge_unavailable")?;
    let mut f = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .map_err(|_| "bridge_unavailable")?;
    if f.write_all(&payload).is_err() || f.sync_all().is_err() {
        drop(f);
        let _ = fs::remove_file(&tmp);
        return Err("bridge_unavailable");
    }
    drop(f);
    if fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(&tmp);
        return Err("bridge_unavailable");
    }
    Ok(())
}

#[cfg(unix)]
fn peer_matches_euid(stream: &UnixStream) -> bool {
    let expected = current_euid();
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    {
        let mut euid: libc::uid_t = 0;
        let mut egid: libc::gid_t = 0;
        // SAFETY: `stream.as_raw_fd()` is a valid Unix domain socket fd.
        unsafe {
            libc::getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) == 0 && euid == expected
        }
    }
    #[cfg(target_os = "linux")]
    {
        let mut cred = libc::ucred {
            pid: 0,
            uid: u32::MAX,
            gid: u32::MAX,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: `stream.as_raw_fd()` is a valid Unix domain socket fd and `cred` matches `SO_PEERCRED`.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        rc == 0 && cred.uid == expected
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "linux"
    )))]
    {
        let _ = (stream, expected);
        false
    }
}

pub struct BridgeDaemon {
    pub endpoints: BridgeEndpoints,
    pub metadata: BridgeRuntimeMetadataV1,
    #[cfg(unix)]
    listener: UnixListener,
    #[cfg(unix)]
    _lock: Option<File>,
    cleaned_up: bool,
    user_data_dir: PathBuf,
    composer_write_lock: Arc<Mutex<()>>,
    ax_backend: Arc<dyn ComposerAxBackend>,
    clock: Arc<dyn Clock>,
    shutting_down: Arc<AtomicBool>,
    in_flight: Arc<AtomicUsize>,
}

impl BridgeDaemon {
    pub fn bind(
        user_data_dir: PathBuf,
        state_dir: &Path,
        allow_mutating_rpc: bool,
    ) -> Result<Self, &'static str> {
        Self::bind_with_backend(
            user_data_dir,
            state_dir,
            allow_mutating_rpc,
            default_ax_backend(),
            Arc::new(SystemClock),
        )
    }

    pub fn bind_with_backend(
        user_data_dir: PathBuf,
        state_dir: &Path,
        allow_mutating_rpc: bool,
        ax_backend: Arc<dyn ComposerAxBackend>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, &'static str> {
        #[cfg(not(unix))]
        {
            let _ = (
                user_data_dir,
                state_dir,
                allow_mutating_rpc,
                ax_backend,
                clock,
            );
            return Err("unsupported_platform");
        }

        #[cfg(unix)]
        {
            let ep = resolve_bridge_endpoints(state_dir)?;
            // Step 1: Acquire exclusive lock BEFORE deleting anything.
            let lock_file = acquire_exclusive_lock(&ep.lock_path)?;
            // Step 2: Remove stale endpoints left over from any prior SIGKILL crash.
            remove_stale_endpoints_locked(&ep);
            // Step 3: Bind Unix listener + harden permissions + nonblocking (rollback on failure).
            let listener = UnixListener::bind(&ep.sock_path).map_err(|_| "bridge_unavailable")?;
            if fs::set_permissions(&ep.sock_path, fs::Permissions::from_mode(0o600)).is_err()
                || listener.set_nonblocking(true).is_err()
            {
                drop(listener);
                let _ = fs::remove_file(&ep.sock_path);
                return Err("bridge_unavailable");
            }
            // Step 4: Generate secrets & write 0600 bridge-runtime.json atomically (rollback socket on failure).
            let bridge_id = match random_hex(16) {
                Ok(id) => id,
                Err(e) => {
                    drop(listener);
                    let _ = fs::remove_file(&ep.sock_path);
                    return Err(e);
                }
            };
            let auth_token = match random_hex(32) {
                Ok(tok) => tok,
                Err(e) => {
                    drop(listener);
                    let _ = fs::remove_file(&ep.sock_path);
                    return Err(e);
                }
            };
            let metadata = BridgeRuntimeMetadataV1 {
                protocol_version: PROTOCOL_VERSION,
                bridge_id,
                pid: std::process::id(),
                socket_path: ep.sock_path.to_string_lossy().into_owned(),
                auth_token,
                started_at_ms: clock.now_epoch_ms(),
                allow_mutating_rpc,
            };
            if let Err(e) = write_runtime_metadata_atomic(&ep.runtime_json_path, &metadata) {
                drop(listener);
                let _ = fs::remove_file(&ep.sock_path);
                return Err(e);
            }

            Ok(Self {
                endpoints: ep,
                metadata,
                listener,
                _lock: Some(lock_file),
                cleaned_up: false,
                user_data_dir,
                composer_write_lock: Arc::new(Mutex::new(())),
                ax_backend,
                clock,
                shutting_down: Arc::new(AtomicBool::new(false)),
                in_flight: Arc::new(AtomicUsize::new(0)),
            })
        }
    }

    pub fn shutdown_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shutting_down)
    }

    pub fn request_shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
    }

    pub fn is_cleaned_up(&self) -> bool {
        self.cleaned_up
    }

    pub fn cleanup_endpoints_while_locked(&mut self) {
        if self.cleaned_up {
            return;
        }
        self.cleaned_up = true;
        #[cfg(unix)]
        {
            remove_stale_endpoints_locked(&self.endpoints);
            self._lock = None;
        }
    }

    pub fn serve_until_shutdown(&mut self) {
        #[cfg(unix)]
        {
            while !self.shutting_down.load(Ordering::SeqCst) {
                match self.listener.accept() {
                    Ok((stream, _)) => {
                        if self.shutting_down.load(Ordering::SeqCst)
                            || self.in_flight.load(Ordering::SeqCst) >= MAX_CONCURRENT_CONNS
                        {
                            drop(stream);
                            continue;
                        }
                        let ctx = ConnContext {
                            metadata: self.metadata.clone(),
                            user_data_dir: self.user_data_dir.clone(),
                            composer_write_lock: Arc::clone(&self.composer_write_lock),
                            ax_backend: Arc::clone(&self.ax_backend),
                            clock: Arc::clone(&self.clock),
                            shutting_down: Arc::clone(&self.shutting_down),
                        };
                        let inflight = Arc::clone(&self.in_flight);
                        inflight.fetch_add(1, Ordering::SeqCst);
                        thread::spawn(move || {
                            handle_connection(stream, &ctx);
                            inflight.fetch_sub(1, Ordering::SeqCst);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }

            let drain_end = Instant::now() + SHUTDOWN_DRAIN_BUDGET;
            while self.in_flight.load(Ordering::SeqCst) > 0 && Instant::now() < drain_end {
                thread::sleep(Duration::from_millis(10));
            }
            self.cleanup_endpoints_while_locked();
        }
    }
}

impl Drop for BridgeDaemon {
    fn drop(&mut self) {
        self.cleanup_endpoints_while_locked();
    }
}

#[cfg(unix)]
struct ConnContext {
    metadata: BridgeRuntimeMetadataV1,
    user_data_dir: PathBuf,
    composer_write_lock: Arc<Mutex<()>>,
    ax_backend: Arc<dyn ComposerAxBackend>,
    clock: Arc<dyn Clock>,
    shutting_down: Arc<AtomicBool>,
}

#[cfg(unix)]
fn write_response(stream: &mut UnixStream, resp: &BridgeResponseFrameV1) {
    if let Ok(mut bytes) = serde_json::to_vec(resp) {
        bytes.push(b'\n');
        let _ = stream.write_all(&bytes);
        let _ = stream.flush();
    }
}

#[cfg(unix)]
fn read_frame_bounded(reader: &mut BufReader<UnixStream>) -> Result<Option<Vec<u8>>, &'static str> {
    let mut buf = Vec::new();
    loop {
        let chunk = match reader.fill_buf() {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err("invalid_input"),
        };
        if chunk.is_empty() {
            return if buf.is_empty() {
                Ok(None)
            } else {
                Err("invalid_input")
            };
        }
        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            if buf.len() + pos > MAX_BRIDGE_FRAME_BYTES {
                return Err("request_too_large");
            }
            buf.extend_from_slice(&chunk[..pos]);
            reader.consume(pos + 1);
            return Ok(Some(buf));
        }
        let take = chunk.len();
        if buf.len() + take > MAX_BRIDGE_FRAME_BYTES {
            return Err("request_too_large");
        }
        buf.extend_from_slice(chunk);
        reader.consume(take);
    }
}

#[cfg(unix)]
fn dispatch_request(req: BridgeRequestFrameV1, ctx: &ConnContext) -> BridgeResponseFrameV1 {
    let bid = ctx.metadata.bridge_id.clone();
    let req_id = Some(req.id.clone());

    if !constant_time_eq(
        req.auth_token.as_bytes(),
        ctx.metadata.auth_token.as_bytes(),
    ) {
        return BridgeResponseFrameV1::err(req_id, bid, "unauthorized", None);
    }

    match req.method.as_str() {
        "bridge.health" => BridgeResponseFrameV1::ok(
            req_id,
            bid,
            json!({
                "ok": true,
                "bridgeId": ctx.metadata.bridge_id,
                "protocolVersion": PROTOCOL_VERSION,
                "pid": ctx.metadata.pid,
                "allowMutatingRpc": ctx.metadata.allow_mutating_rpc,
                "startedAtMs": ctx.metadata.started_at_ms,
            }),
        ),
        "rpc.allowlist" => {
            let snap = rpc_allowlist_snapshot(ctx.metadata.allow_mutating_rpc);
            BridgeResponseFrameV1::ok(
                req_id,
                bid,
                serde_json::to_value(snap).unwrap_or(Value::Null),
            )
        }
        "rpc.call" => {
            let Some(params_obj) = req.params.as_ref().and_then(Value::as_object) else {
                return BridgeResponseFrameV1::err(req_id, bid, "invalid_params", None);
            };
            let Some(rpc_method) = params_obj.get("method").and_then(Value::as_str) else {
                return BridgeResponseFrameV1::err(req_id, bid, "invalid_method", None);
            };
            let rpc_params = params_obj.get("params").cloned();
            let access = match authorize_rpc_call(
                rpc_method,
                rpc_params.as_ref(),
                ctx.metadata.allow_mutating_rpc,
            ) {
                Ok(a) => a,
                Err(code) => return BridgeResponseFrameV1::err(req_id, bid, code, None),
            };
            if access == RpcAccessClass::Mutating && ctx.shutting_down.load(Ordering::SeqCst) {
                return BridgeResponseFrameV1::err(req_id, bid, "bridge_unavailable", None);
            }
            let timeout = Duration::from_millis(req.timeout_ms.unwrap_or(5_000).clamp(200, 30_000));
            match call_runtime_rpc(
                &ctx.user_data_dir,
                rpc_method,
                rpc_params,
                ctx.metadata.allow_mutating_rpc,
                timeout,
                &*ctx.clock,
            ) {
                Ok(res) => BridgeResponseFrameV1::ok(
                    req_id,
                    bid,
                    serde_json::to_value(res).unwrap_or(Value::Null),
                ),
                Err(err) => BridgeResponseFrameV1::err(req_id, bid, err.code, err.upstream_code),
            }
        }
        "session.activeTarget" => match read_session_topology(&ctx.user_data_dir) {
            Ok(topo) => BridgeResponseFrameV1::ok(
                req_id,
                bid,
                serde_json::to_value(topo).unwrap_or(Value::Null),
            ),
            Err(code) => BridgeResponseFrameV1::err(req_id, bid, code, None),
        },
        "ax.status" => {
            let expected_pid = read_expected_orca_pid(&ctx.user_data_dir);
            let status = ctx.ax_backend.status(expected_pid);
            BridgeResponseFrameV1::ok(
                req_id,
                bid,
                serde_json::to_value(status).unwrap_or(Value::Null),
            )
        }
        "ax.inspectComposer" => {
            let expected_pid = read_expected_orca_pid(&ctx.user_data_dir);
            match ctx
                .ax_backend
                .inspect_composer(&ctx.user_data_dir, expected_pid, &*ctx.clock)
            {
                Ok(info) => BridgeResponseFrameV1::ok(
                    req_id,
                    bid,
                    serde_json::to_value(info).unwrap_or(Value::Null),
                ),
                Err(code) => BridgeResponseFrameV1::err(req_id, bid, code, None),
            }
        }
        "ax.appendToComposer" => {
            if !ctx.metadata.allow_mutating_rpc {
                return BridgeResponseFrameV1::err(req_id, bid, "mutating_disabled", None);
            }
            if ctx.shutting_down.load(Ordering::SeqCst) {
                return BridgeResponseFrameV1::err(req_id, bid, "bridge_unavailable", None);
            }
            let Some(params_obj) = req.params.as_ref().and_then(Value::as_object) else {
                return BridgeResponseFrameV1::err(req_id, bid, "invalid_params", None);
            };
            let Some(text) = params_obj.get("text").and_then(Value::as_str) else {
                return BridgeResponseFrameV1::err(req_id, bid, "invalid_params", None);
            };
            if let Err(code) = validate_composer_append_text(text) {
                return BridgeResponseFrameV1::err(req_id, bid, code, None);
            }
            let ensure_leading_space = params_obj
                .get("ensureLeadingSpace")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let Ok(_guard) = ctx.composer_write_lock.try_lock() else {
                return BridgeResponseFrameV1::err(req_id, bid, "bridge_busy", None);
            };
            let expected_pid = read_expected_orca_pid(&ctx.user_data_dir);
            match ctx.ax_backend.append_to_composer(
                &ctx.user_data_dir,
                expected_pid,
                text,
                ensure_leading_space,
                &*ctx.clock,
            ) {
                Ok(info) => BridgeResponseFrameV1::ok(
                    req_id,
                    bid,
                    serde_json::to_value(info).unwrap_or(Value::Null),
                ),
                Err(code) => BridgeResponseFrameV1::err(req_id, bid, code, None),
            }
        }
        _ => BridgeResponseFrameV1::err(req_id, bid, "invalid_method", None),
    }
}

#[cfg(unix)]
fn handle_connection(mut stream: UnixStream, ctx: &ConnContext) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    if !peer_matches_euid(&stream) {
        return;
    }
    let Ok(read_clone) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_clone);
    match read_frame_bounded(&mut reader) {
        Ok(Some(line)) => {
            let resp = match serde_json::from_slice::<BridgeRequestFrameV1>(&line) {
                Ok(req) => dispatch_request(req, ctx),
                Err(_) => BridgeResponseFrameV1::err(
                    None,
                    ctx.metadata.bridge_id.clone(),
                    "invalid_input",
                    None,
                ),
            };
            write_response(&mut stream, &resp);
        }
        Ok(None) => {}
        Err(code) => {
            let resp = BridgeResponseFrameV1::err(None, ctx.metadata.bridge_id.clone(), code, None);
            write_response(&mut stream, &resp);
        }
    }
}
