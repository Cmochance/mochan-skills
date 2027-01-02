#![allow(dead_code)]

pub mod ux_fx;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("hb-rpc-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
        Self(fs::canonicalize(&p).unwrap())
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub type UpstreamServer = (Arc<AtomicUsize>, Arc<AtomicBool>, thread::JoinHandle<()>);

pub fn spawn_fake_upstream(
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
    let rt = json!({
        "runtimeId": rt_id,
        "authToken": tok,
        "pid": std::process::id(),
        "transports": [{"kind": "unix", "endpoint": sock.to_string_lossy()}]
    });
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
                    let _ = s.set_nonblocking(false);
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

pub fn write_0600(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

pub fn write_json_line(stream: &mut UnixStream, val: &Value) {
    let mut b = serde_json::to_vec(val).unwrap();
    b.push(b'\n');
    let _ = stream.write_all(&b);
}

pub fn ok_resp(id: &str, rt: &str, result: Value) -> Value {
    json!({"id": id, "ok": true, "_meta": {"runtimeId": rt}, "result": result})
}
