use crate::model::*;
use serde_json::Value;
use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub struct Request {
    pub url: String,
    pub body: Option<Value>,
    pub etag: Option<String>,
    pub auth: Option<String>,
    pub timeout: u64,
    pub follow: bool,
}
pub struct Response {
    pub status: u16,
    pub etag: Option<String>,
    pub body: String,
}
pub trait Transport {
    fn request(&self, r: &Request) -> Res<Response>;
    fn model(&self, dir: &Path, args: &[String]) -> Res<String>;
}
pub struct System;

// Worker deactivation should reap any separately grouped model/curl before
// the RAII sandbox is removed. The signal handler only flips an atomic flag.
use std::sync::atomic::{AtomicBool, Ordering};
static CANCELLED: AtomicBool = AtomicBool::new(false);
extern "C" fn cancel(_: libc::c_int) {
    CANCELLED.store(true, Ordering::Relaxed);
}
pub fn install_shutdown() {
    // SAFETY: an extern C signal handler with process lifetime, installed once
    // at CLI startup, before any I/O threads are started.
    unsafe {
        libc::signal(libc::SIGTERM, cancel as *const () as libc::sighandler_t);
    }
}
pub fn cancelled() -> bool {
    CANCELLED.load(Ordering::Relaxed)
}

pub fn process(cmd: &mut Command, input: Vec<u8>, secs: u64) -> Res<Vec<u8>> {
    if cancelled() {
        return Err("cancelled");
    }
    cmd.process_group(0)
        .stdin(if input.is_empty() {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|_| "process_unavailable")?;
    let deadline = Instant::now() + Duration::from_secs(secs);
    if let Some(mut pipe) = child.stdin.take() {
        std::thread::spawn(move || {
            let _ = pipe.write_all(&input);
        });
    }
    let out = child.stdout.take().ok_or("process_io")?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let read = out.take(2_097_153).read_to_end(&mut buf);
        let _ = tx.send(if read.is_ok() && buf.len() <= 2_097_152 {
            Ok(buf)
        } else {
            Err("output_limit")
        });
    });
    loop {
        let status = child.try_wait();
        if cancelled() || status.is_err() || Instant::now() >= deadline {
            // SAFETY: this child is the leader of our own newly isolated process group.
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGKILL);
            }
            let _ = child.wait();
            return Err("process_timeout");
        }
        if let Ok(Some(exit)) = status {
            if !exit.success() {
                return Err("process_failed");
            }
            return rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|_| "process_timeout")?;
        }
        std::thread::sleep(Duration::from_millis(10))
    }
}

fn quote(s: &str) -> Res<String> {
    if s.chars().any(char::is_control) {
        return Err("invalid_header");
    }
    Ok(format!(
        "\"{}\"",
        s.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}
impl Request {
    pub fn get(url: &str, etag: Option<String>, follow: bool) -> Self {
        Self {
            url: url.into(),
            body: None,
            etag,
            auth: None,
            timeout: 8,
            follow,
        }
    }
    pub fn post(url: &str, body: Value, auth: String, timeout: u64) -> Self {
        Self {
            url: url.into(),
            body: Some(body),
            etag: None,
            auth: Some(auth),
            timeout,
            follow: false,
        }
    }
    pub fn config(&self) -> Res<Vec<u8>> {
        if !self.url.starts_with("https://")
            || self.follow && (self.auth.is_some() || self.body.is_some())
        {
            return Err("unsafe_origin");
        }
        let mut config = format!("url = {}\nmax-time = {}\n", quote(&self.url)?, self.timeout);
        if self.follow {
            config.push_str("location\nmax-redirs = 5\nproto-redir = \"=https\"\n")
        }
        if let Some(ref e) = self.etag {
            config.push_str(&format!(
                "header = {}\n",
                quote(&format!("If-None-Match: {e}"))?
            ))
        }
        if let Some(ref h) = self.auth {
            config.push_str(&format!("header = {}\n", quote(h)?))
        }
        if let Some(ref b) = self.body {
            config.push_str(&format!(
                "header = \"Content-Type: application/json\"\ndata-raw = {}\n",
                quote(&b.to_string())?
            ))
        }
        Ok(config.into_bytes())
    }
}
/// GUI hosts may not inherit the user's shell PATH. Keep explicit absolute
/// entries first, and pass the same search path to launchers using /usr/bin/env.
pub fn resolve_opencode(home: Option<&OsStr>, path_env: Option<&OsStr>) -> (PathBuf, OsString) {
    let mut dirs = Vec::new();
    let mut add = |dir: PathBuf| {
        if dir.is_absolute() && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    };
    if let Some(path) = path_env {
        env::split_paths(path).for_each(&mut add);
    }
    if let Some(root) = home.map(Path::new) {
        add(root.join(".opencode/bin"));
        add(root.join(".local/bin"));
    }
    add("/opt/homebrew/bin".into());
    add("/usr/local/bin".into());
    let binary = dirs
        .iter()
        .map(|dir| dir.join("opencode"))
        .find(|cand| {
            fs::metadata(cand).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
        .unwrap_or_else(|| PathBuf::from("opencode"));
    let merged = env::join_paths(&dirs).unwrap_or_else(|_| path_env.unwrap_or_default().into());
    (binary, merged)
}
impl Transport for System {
    fn model(&self, dir: &Path, args: &[String]) -> Res<String> {
        let (file, path) = resolve_opencode(
            env::var_os("HOME").as_deref(),
            env::var_os("PATH").as_deref(),
        );
        let mut cmd = Command::new(file);
        cmd.current_dir(dir)
            .args(args)
            .env_clear()
            .env("PATH", path);
        for key in [
            "HOME",
            "LANG",
            "TMPDIR",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
        ] {
            if let Some(v) = std::env::var_os(key) {
                cmd.env(key, v);
            }
        }
        cmd.env("OPENCODE_CONFIG", dir.join("opencode.json"))
            .env("OPENCODE_DISABLE_AUTOUPDATE", "true");
        String::from_utf8(process(&mut cmd, vec![], 55)?).map_err(|_| "model_invalid")
    }
    fn request(&self, r: &Request) -> Res<Response> {
        // -q must come first: ignore .curlrc. No key, prompt or URL in argv.
        let mut cmd = Command::new("/usr/bin/curl");
        cmd.env_clear().args([
            "-q",
            "--silent",
            "--proto",
            "=https",
            "--globoff",
            "--connect-timeout",
            "4",
            "--user-agent",
            "orca-update-advisor/0.1",
            "--write-out",
            "\n%{http_code}\n%header{etag}",
            "--config",
            "-",
        ]);
        let out = String::from_utf8(process(&mut cmd, r.config()?, r.timeout + 1)?)
            .map_err(|_| "network")?;
        let (body, tail) = out.rsplit_once('\n').ok_or("network")?;
        let (body, status) = body.rsplit_once('\n').ok_or("network")?;
        let etag = (!tail.is_empty() && tail.len() <= 256 && !tail.chars().any(char::is_control))
            .then(|| tail.to_string());
        Ok(Response {
            status: status.parse().map_err(|_| "network")?,
            body: body.to_string(),
            etag,
        })
    }
}
