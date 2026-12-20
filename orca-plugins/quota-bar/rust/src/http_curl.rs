use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::model::ProbeErrorCode;

const MAX_PIPE_BYTES: usize = 512 * 1024;
const MIN_BUDGET: Duration = Duration::from_millis(200);
const POLL_STEP: Duration = Duration::from_millis(15);
const HTTP_STATUS_MARKER: &[u8] = b"\n__HTTP_STATUS__:";

pub trait Clock: Send + Sync {
    fn now_instant(&self) -> Instant;
    fn now_epoch_ms(&self) -> i64;
    fn sleep(&self, d: Duration);
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_instant(&self) -> Instant {
        Instant::now()
    }

    fn now_epoch_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64)
    }

    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }
}

#[derive(Debug, Clone, Default)]
pub struct ProcessOutput {
    pub status_code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub trait SubprocessRunner: Send + Sync {
    fn run(
        &self,
        program: &str,
        args: &[&str],
        env_overrides: &[(&str, &str)],
        stdin_bytes: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<ProcessOutput, ProbeErrorCode>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct OsSubprocessRunner;

fn drain_bounded<R: Read>(mut reader: R, limit: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if out.len() < limit {
                    let take = n.min(limit - out.len());
                    out.extend_from_slice(&buf[..take]);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    out
}

fn kill_process_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        if let Ok(pid) = i32::try_from(child.id())
            && pid > 0
        {
            // SAFETY: `child` was spawned in its own process group (`process_group(0)`),
            // and has not been waited on yet, so `-pid` targets only this child's process group.
            unsafe {
                let _ = libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
}

impl SubprocessRunner for OsSubprocessRunner {
    fn run(
        &self,
        program: &str,
        args: &[&str],
        env_overrides: &[(&str, &str)],
        stdin_bytes: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<ProcessOutput, ProbeErrorCode> {
        if timeout < MIN_BUDGET {
            return Err(ProbeErrorCode::DeadlineExceeded);
        }

        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        cmd.process_group(0);
        for &(k, v) in env_overrides {
            cmd.env(k, v);
        }

        let mut child = cmd.spawn().map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                ProbeErrorCode::CliUnavailable
            } else {
                ProbeErrorCode::SubprocessFailed
            }
        })?;

        let stdin_pipe = child.stdin.take();
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();

        let (timed_out, status_code, stdout, stderr) = std::thread::scope(|scope| {
            let stdin_handle = stdin_pipe.map(|mut pipe| {
                scope.spawn(move || {
                    if let Some(data) = stdin_bytes {
                        let _ = pipe.write_all(data);
                    }
                    drop(pipe);
                })
            });

            let stdout_handle =
                stdout_pipe.map(|pipe| scope.spawn(move || drain_bounded(pipe, MAX_PIPE_BYTES)));
            let stderr_handle =
                stderr_pipe.map(|pipe| scope.spawn(move || drain_bounded(pipe, MAX_PIPE_BYTES)));

            let deadline = Instant::now() + timeout;
            let mut timed_out = false;
            let mut status_code = None;

            loop {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        status_code = status.code();
                        break;
                    }
                    Ok(None) => {
                        let now = Instant::now();
                        if now >= deadline {
                            timed_out = true;
                            kill_process_group(&mut child);
                            let _ = child.wait();
                            break;
                        }
                        let rem = deadline.saturating_duration_since(now);
                        std::thread::sleep(POLL_STEP.min(rem));
                    }
                    Err(_) => {
                        kill_process_group(&mut child);
                        let _ = child.wait();
                        break;
                    }
                }
            }

            if let Some(h) = stdin_handle {
                let _ = h.join();
            }
            let stdout = stdout_handle
                .and_then(|h| h.join().ok())
                .unwrap_or_default();
            let stderr = stderr_handle
                .and_then(|h| h.join().ok())
                .unwrap_or_default();

            (timed_out, status_code, stdout, stderr)
        });

        if timed_out {
            return Err(ProbeErrorCode::DeadlineExceeded);
        }

        Ok(ProcessOutput {
            status_code,
            stdout,
            stderr,
        })
    }
}

#[derive(Debug, Clone)]
pub struct CurlRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub max_time: Duration,
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

pub trait HttpClient: Send + Sync {
    fn send(
        &self,
        req: &CurlRequest,
        deadline_remaining: Duration,
    ) -> Result<HttpResponse, ProbeErrorCode>;
}

pub struct CurlHttpClient<'a> {
    pub runner: &'a dyn SubprocessRunner,
}

impl<'a> CurlHttpClient<'a> {
    pub fn new(runner: &'a dyn SubprocessRunner) -> Self {
        Self { runner }
    }
}

pub fn has_control_byte(s: &str) -> bool {
    s.bytes().any(|b| b <= 0x1F || b == 0x7F)
}

/// Pure ASCII AWS region validator: `[a-z]{2}-[a-z]{1,16}-[0-9]{1,2}`.
pub fn is_valid_aws_region_ascii(region: &str) -> bool {
    let mut parts = region.split('-');
    let Some(p1) = parts.next() else {
        return false;
    };
    let Some(p2) = parts.next() else {
        return false;
    };
    let Some(p3) = parts.next() else {
        return false;
    };
    if parts.next().is_some() {
        return false;
    }
    p1.len() == 2
        && p1.bytes().all(|b| b.is_ascii_lowercase())
        && (1..=16).contains(&p2.len())
        && p2.bytes().all(|b| b.is_ascii_lowercase())
        && (1..=2).contains(&p3.len())
        && p3.bytes().all(|b| b.is_ascii_digit())
}

pub fn is_valid_e2b_id_ascii(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn is_valid_e2b_domain_ascii(domain: &str) -> bool {
    if domain.is_empty() || domain.len() > 253 {
        return false;
    }
    let valid_suffix = domain == "e2b.dev"
        || domain == "e2b.app"
        || domain.ends_with(".e2b.dev")
        || domain.ends_with(".e2b.app");
    if !valid_suffix {
        return false;
    }
    domain.split('.').all(|label| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

pub fn validate_allowed_https_url(url: &str) -> Result<(), ProbeErrorCode> {
    if url.is_empty()
        || has_control_byte(url)
        || url
            .bytes()
            .any(|b| b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b'\\' | b'@' | b'#'))
        || url.contains("..")
    {
        return Err(ProbeErrorCode::UnsafeHeaderOrPayload);
    }

    if matches!(
        url,
        "https://chatgpt.com/backend-api/wham/usage"
            | "https://q.eu-central-1.amazonaws.com/"
            | "https://auth.e2b.dev/oauth2/token"
            | "https://auth.e2b.app/oauth2/token"
            | "https://workspace-api.e2b.dev/v1/me"
    ) {
        return Ok(());
    }

    if let Some(rest) = url.strip_prefix("https://codewhisperer.")
        && let Some(region) = rest.strip_suffix(".amazonaws.com/")
        && is_valid_aws_region_ascii(region)
    {
        return Ok(());
    }

    if let Some(rest) = url.strip_prefix("https://workspace-api.e2b.dev/v1/workspaces/")
        && let Some((ws_id, tail)) = rest.split_once('/')
        && is_valid_e2b_id_ascii(ws_id)
        && matches!(tail, "credit" | "invoices" | "usage" | "usage?grain=day")
    {
        return Ok(());
    }

    if let Some(rest) = url.strip_prefix("https://api.")
        && let Some((domain, tail)) = rest.split_once('/')
        && is_valid_e2b_domain_ascii(domain)
        && matches!(
            tail,
            "v2/sandboxes" | "v2/sandboxes?state=running" | "v2/sandboxes?state=paused"
        )
    {
        return Ok(());
    }

    Err(ProbeErrorCode::UnsafeHeaderOrPayload)
}

pub fn escape_curl_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            _ => out.push(ch),
        }
    }
    out
}

pub fn encode_curl_config(req: &CurlRequest) -> Result<Vec<u8>, ProbeErrorCode> {
    if req.method != "GET" && req.method != "POST" {
        return Err(ProbeErrorCode::UnsafeHeaderOrPayload);
    }
    validate_allowed_https_url(&req.url)?;

    let mut cfg = String::new();
    cfg.push_str(&format!("url = \"{}\"\n", escape_curl_quoted(&req.url)));
    cfg.push_str(&format!("request = \"{}\"\n", req.method));

    for (name, value) in &req.headers {
        if name.is_empty()
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || has_control_byte(value)
        {
            return Err(ProbeErrorCode::UnsafeHeaderOrPayload);
        }
        cfg.push_str(&format!(
            "header = \"{}: {}\"\n",
            name,
            escape_curl_quoted(value)
        ));
    }

    if let Some(ref body) = req.body {
        if req.method != "POST" || has_control_byte(body) {
            return Err(ProbeErrorCode::UnsafeHeaderOrPayload);
        }
        cfg.push_str(&format!("data-raw = \"{}\"\n", escape_curl_quoted(body)));
    }

    Ok(cfg.into_bytes())
}

impl HttpClient for CurlHttpClient<'_> {
    fn send(
        &self,
        req: &CurlRequest,
        deadline_remaining: Duration,
    ) -> Result<HttpResponse, ProbeErrorCode> {
        let cfg_bytes = encode_curl_config(req)?;
        let effective = req.max_time.min(deadline_remaining);
        if effective < MIN_BUDGET {
            return Err(ProbeErrorCode::DeadlineExceeded);
        }
        let curl_max_secs = effective.as_secs().clamp(1, 15).to_string();
        let args = [
            "-q",
            "--silent",
            "--show-error",
            "--max-time",
            curl_max_secs.as_str(),
            "--write-out",
            "\n__HTTP_STATUS__:%{http_code}",
            "--config",
            "-",
        ];

        let subprocess_timeout = effective + Duration::from_millis(500);
        let output = self
            .runner
            .run("curl", &args, &[], Some(&cfg_bytes), subprocess_timeout)?;

        // Intentionally discard `output.stderr` to prevent leaking curl diagnostics/headers.
        let Some(pos) = output
            .stdout
            .windows(HTTP_STATUS_MARKER.len())
            .rposition(|w| w == HTTP_STATUS_MARKER)
        else {
            return Err(if output.status_code == Some(28) {
                ProbeErrorCode::DeadlineExceeded
            } else {
                ProbeErrorCode::SubprocessFailed
            });
        };

        let body = output.stdout[..pos].to_vec();
        let status_bytes = &output.stdout[pos + HTTP_STATUS_MARKER.len()..];
        let status_str = std::str::from_utf8(status_bytes)
            .map_err(|_| ProbeErrorCode::MalformedResponse)?
            .trim();
        let status: u16 = status_str
            .parse()
            .map_err(|_| ProbeErrorCode::MalformedResponse)?;

        match status {
            200..=299 => Ok(HttpResponse { status, body }),
            300..=399 => Err(ProbeErrorCode::RedirectRefused),
            401 => Err(ProbeErrorCode::HttpUnauthorized),
            403 => Err(ProbeErrorCode::HttpForbidden),
            429 => Err(ProbeErrorCode::HttpRateLimited),
            0 => Err(if output.status_code == Some(28) {
                ProbeErrorCode::DeadlineExceeded
            } else {
                ProbeErrorCode::SubprocessFailed
            }),
            _ => Err(ProbeErrorCode::HttpStatusFailure),
        }
    }
}
