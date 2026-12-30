use std::collections::{BTreeMap, HashSet};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::{Map, Value};

use crate::cli::DoctorOptions;
use crate::config::ResolvedConfig;
use crate::error::{SearchError, redact_secrets};
use crate::format::{SearchItem, SearchReport, canonicalize_x_status_url, normalize_single_line};
use crate::isolation::{
    check_twitter_bin_isolation, ensure_browser_cookie3_stub, resolve_twitter_bin,
};
use crate::lease::{
    inspect_lease_readonly_with, is_pid_alive_posix, verify_lease_access_readonly_with,
    verify_lease_admission_with,
};
use crate::query::{ProviderChoice, ProviderName, SearchRequest, SearchTab};
use crate::state::{
    acquire_tier3_slot_gated, inspect_tier3_state_readonly, persist_tier3_trip,
    should_trip_circuit_breaker, system_now_secs,
};

pub const XAI_RESPONSES_URL: &str = "https://api.x.ai/v1/responses";
const MAX_IO_CHUNKS_PER_TICK: usize = 4;

const TWITTER_STRIPPED_ENV_KEYS: &[&str] = &[
    "TWITTER_BROWSER",
    "TWITTER_CHROME_PROFILE",
    "TWITTER_CHROMIUM_USER_DATA_DIR",
    "TWITTER_COOKIE_STRING",
    "TWITTER_PROXY",
    "PYTHONINSPECT",
    "PYTHONSTARTUP",
    "XAI_API_KEY",
    "X_SEARCH_CONFIG",
];

const XAI_STRIPPED_ENV_KEYS: &[&str] = &[
    "XAI_API_KEY",
    "X_SEARCH_CONFIG",
    "TWITTER_AUTH_TOKEN",
    "TWITTER_CT0",
    "TWITTER_COOKIE_STRING",
    "TWITTER_BROWSER",
    "TWITTER_CHROME_PROFILE",
    "TWITTER_CHROMIUM_USER_DATA_DIR",
    "TWITTER_PROXY",
];

#[derive(Debug, Clone)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub stdin: Option<String>,
    pub timeout_secs: u64,
}

#[derive(Debug, Clone)]
pub struct CommandOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

pub trait CommandRunner {
    fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, SearchError>;
}

pub struct ProcessRunner;

fn set_fd_nonblocking(fd: libc::c_int) -> Result<(), SearchError> {
    // SAFETY: `fd` is a valid open pipe descriptor owned by the caller.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        let err = std::io::Error::last_os_error();
        return Err(SearchError::Io(format!("fcntl(F_GETFL) failed: {err}")));
    }
    // SAFETY: `fd` is open and `flags | O_NONBLOCK` is valid.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        let err = std::io::Error::last_os_error();
        return Err(SearchError::Io(format!("fcntl(F_SETFL) failed: {err}")));
    }
    Ok(())
}

fn kill_unreaped_process_group(child: &mut Child) {
    if let Ok(pgid) = libc::pid_t::try_from(child.id())
        && pgid > 1
    {
        // SAFETY: `child` has not been reaped yet so its process group id (`pgid == child.id()`)
        // cannot have been recycled by the OS; `-pgid` signals the entire isolated process group.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

impl CommandRunner for ProcessRunner {
    fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, SearchError> {
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args)
            .env_clear()
            .envs(&spec.env)
            .stdin(if spec.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);

        let mut child = cmd
            .spawn()
            .map_err(|e| SearchError::Io(format!("Failed to spawn '{}': {e}", spec.program)))?;

        let mut stdin_state: Option<(std::process::ChildStdin, Vec<u8>, usize)> =
            match (spec.stdin.as_ref(), child.stdin.take()) {
                (Some(payload), Some(pipe)) => {
                    if payload.is_empty() {
                        drop(pipe);
                        None
                    } else {
                        Some((pipe, payload.as_bytes().to_vec(), 0))
                    }
                }
                _ => None,
            };
        let mut stdout_opt = child.stdout.take();
        let mut stderr_opt = child.stderr.take();

        let setup_res = (|| -> Result<(), SearchError> {
            if let Some((ref pipe, _, _)) = stdin_state {
                set_fd_nonblocking(pipe.as_raw_fd())?;
            }
            if let Some(ref pipe) = stdout_opt {
                set_fd_nonblocking(pipe.as_raw_fd())?;
            }
            if let Some(ref pipe) = stderr_opt {
                set_fd_nonblocking(pipe.as_raw_fd())?;
            }
            Ok(())
        })();
        if let Err(err) = setup_res {
            drop(stdin_state);
            drop(stdout_opt);
            drop(stderr_opt);
            kill_unreaped_process_group(&mut child);
            return Err(err);
        }

        let deadline = Instant::now() + Duration::from_secs(spec.timeout_secs.max(1));
        let mut stdout_buf: Vec<u8> = Vec::new();
        let mut stderr_buf: Vec<u8> = Vec::new();
        let mut timed_out = false;

        // Phase A: unified non-blocking poll loop with bounded per-tick chunks (never reaps leader early)
        while stdin_state.is_some() || stdout_opt.is_some() || stderr_opt.is_some() {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                timed_out = true;
                break;
            }

            let mut fds: Vec<libc::pollfd> = Vec::with_capacity(3);
            let mut stdin_slot: Option<usize> = None;
            let mut stdout_slot: Option<usize> = None;
            let mut stderr_slot: Option<usize> = None;

            if let Some((ref pipe, _, _)) = stdin_state {
                stdin_slot = Some(fds.len());
                fds.push(libc::pollfd {
                    fd: pipe.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                });
            }
            if let Some(ref pipe) = stdout_opt {
                stdout_slot = Some(fds.len());
                fds.push(libc::pollfd {
                    fd: pipe.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            if let Some(ref pipe) = stderr_opt {
                stderr_slot = Some(fds.len());
                fds.push(libc::pollfd {
                    fd: pipe.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }

            let timeout_ms = rem.as_millis().min(50) as libc::c_int;
            // SAFETY: `fds` points to valid `pollfd` entries with open pipe descriptors.
            let poll_rc =
                unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
            if poll_rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == ErrorKind::Interrupted {
                    continue;
                }
                drop(stdin_state);
                drop(stdout_opt);
                drop(stderr_opt);
                kill_unreaped_process_group(&mut child);
                return Err(SearchError::Io(format!("poll() failed: {err}")));
            }
            if poll_rc == 0 {
                continue;
            }

            if let Some(slot) = stdin_slot
                && fds[slot].revents != 0
            {
                let mut close_stdin = false;
                if let Some((ref mut pipe, ref buf, ref mut written)) = stdin_state {
                    for _ in 0..MAX_IO_CHUNKS_PER_TICK {
                        if *written >= buf.len() {
                            close_stdin = true;
                            break;
                        }
                        let end = (*written + 8192).min(buf.len());
                        match pipe.write(&buf[*written..end]) {
                            Ok(0) => {
                                close_stdin = true;
                                break;
                            }
                            Ok(n) => {
                                *written += n;
                                if *written >= buf.len() {
                                    close_stdin = true;
                                    break;
                                }
                            }
                            Err(ref e)
                                if e.kind() == ErrorKind::WouldBlock
                                    || e.kind() == ErrorKind::Interrupted =>
                            {
                                break;
                            }
                            Err(_) => {
                                close_stdin = true;
                                break;
                            }
                        }
                    }
                }
                if close_stdin {
                    stdin_state = None;
                }
            }

            if let Some(slot) = stdout_slot
                && fds[slot].revents != 0
            {
                let mut close_stdout = false;
                if let Some(ref mut pipe) = stdout_opt {
                    let mut chunk = [0u8; 8192];
                    for _ in 0..MAX_IO_CHUNKS_PER_TICK {
                        match pipe.read(&mut chunk) {
                            Ok(0) => {
                                close_stdout = true;
                                break;
                            }
                            Ok(n) => stdout_buf.extend_from_slice(&chunk[..n]),
                            Err(ref e)
                                if e.kind() == ErrorKind::WouldBlock
                                    || e.kind() == ErrorKind::Interrupted =>
                            {
                                break;
                            }
                            Err(_) => {
                                close_stdout = true;
                                break;
                            }
                        }
                    }
                }
                if close_stdout {
                    stdout_opt = None;
                }
            }

            if let Some(slot) = stderr_slot
                && fds[slot].revents != 0
            {
                let mut close_stderr = false;
                if let Some(ref mut pipe) = stderr_opt {
                    let mut chunk = [0u8; 8192];
                    for _ in 0..MAX_IO_CHUNKS_PER_TICK {
                        match pipe.read(&mut chunk) {
                            Ok(0) => {
                                close_stderr = true;
                                break;
                            }
                            Ok(n) => stderr_buf.extend_from_slice(&chunk[..n]),
                            Err(ref e)
                                if e.kind() == ErrorKind::WouldBlock
                                    || e.kind() == ErrorKind::Interrupted =>
                            {
                                break;
                            }
                            Err(_) => {
                                close_stderr = true;
                                break;
                            }
                        }
                    }
                }
                if close_stderr {
                    stderr_opt = None;
                }
            }
        }

        // Phase B: unified cleanup & reaping within the same deadline
        drop(stdin_state);
        drop(stdout_opt);
        drop(stderr_opt);

        let stdout = String::from_utf8_lossy(&stdout_buf).into_owned();
        let stderr = String::from_utf8_lossy(&stderr_buf).into_owned();

        if timed_out {
            kill_unreaped_process_group(&mut child);
            return Ok(CommandOutput {
                exit_code: 124,
                stdout,
                stderr,
                timed_out: true,
            });
        }

        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    return Ok(CommandOutput {
                        exit_code: status.code().unwrap_or(1),
                        stdout,
                        stderr,
                        timed_out: false,
                    });
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        kill_unreaped_process_group(&mut child);
                        return Ok(CommandOutput {
                            exit_code: 124,
                            stdout,
                            stderr,
                            timed_out: true,
                        });
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    kill_unreaped_process_group(&mut child);
                    return Err(SearchError::Io(format!(
                        "Failed waiting on '{}': {e}",
                        spec.program
                    )));
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum TwitterCliAction {
    Search {
        tab: SearchTab,
        max: usize,
        composed_query: String,
    },
    Status,
}

#[derive(Debug, Clone)]
pub struct ProviderSearchOutcome {
    pub provider_used: ProviderName,
    pub items: Vec<SearchItem>,
    pub xai_summary: Option<String>,
    pub estimated_cost_usd: Option<f64>,
}

pub struct Tier3RuntimeHooks<'a> {
    pub now_fn: &'a dyn Fn() -> f64,
    pub jitter_fn: &'a dyn Fn() -> f64,
    pub sleep_fn: &'a dyn Fn(f64),
    pub pid_alive_fn: &'a dyn Fn(u32) -> bool,
}

impl Default for Tier3RuntimeHooks<'static> {
    fn default() -> Self {
        Self::production()
    }
}

impl Tier3RuntimeHooks<'static> {
    #[must_use]
    pub fn production() -> Self {
        Self {
            now_fn: &system_now_secs,
            jitter_fn: &default_jitter_secs,
            sleep_fn: &sleep_secs,
            pid_alive_fn: &is_pid_alive_posix,
        }
    }
}

fn default_jitter_secs() -> f64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    0.05 + ((nanos % 451) as f64) / 1000.0
}

fn sleep_secs(secs: f64) {
    if secs > 0.0 {
        thread::sleep(Duration::from_secs_f64(secs));
    }
}

fn tweet_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9]{1,25}$").expect("valid tweet id regex"))
}

fn handle_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_]{1,15}$").expect("valid handle regex"))
}

/// Single shared safe execution entrypoint for `twitter-cli` (`search` and `doctor --online`) with injectable runtime hooks.
pub fn exec_isolated_twitter_cli_with_hooks(
    action: &TwitterCliAction,
    lease_token: Option<&str>,
    config: &ResolvedConfig,
    env_map: &BTreeMap<String, String>,
    runner: &dyn CommandRunner,
    hooks: &Tier3RuntimeHooks<'_>,
) -> Result<Value, SearchError> {
    verify_lease_access_readonly_with(
        &config.state_dir,
        lease_token,
        hooks.now_fn,
        hooks.pid_alive_fn,
    )?;
    if !config.tier3.enabled {
        return Err(SearchError::Unavailable("tier3_disabled".to_string()));
    }
    let (Some(auth_token), Some(ct0)) = (&config.tier3.auth_token, &config.tier3.ct0) else {
        let issue = config
            .tier3
            .credentials_issue
            .as_deref()
            .unwrap_or("alt_account_cookie_not_configured");
        return Err(SearchError::Unavailable(issue.to_string()));
    };

    let twitter_bin = resolve_twitter_bin(&config.tier3.twitter_bin, env_map)?;
    check_twitter_bin_isolation(&twitter_bin)?;
    acquire_tier3_slot_gated(
        &config.state_dir,
        config.tier3.min_interval_seconds,
        hooks.now_fn,
        hooks.jitter_fn,
        hooks.sleep_fn,
        || {
            verify_lease_admission_with(
                &config.state_dir,
                lease_token,
                hooks.now_fn,
                hooks.pid_alive_fn,
            )
        },
    )?;
    let stub_dir = ensure_browser_cookie3_stub(&config.state_dir)?;

    let mut child_env = env_map.clone();
    for key in TWITTER_STRIPPED_ENV_KEYS {
        child_env.remove(*key);
    }
    child_env.insert("TWITTER_AUTH_TOKEN".to_string(), auth_token.clone());
    child_env.insert("TWITTER_CT0".to_string(), ct0.clone());
    child_env.insert("PYTHONSAFEPATH".to_string(), "1".to_string());

    let stub_str = stub_dir.to_string_lossy().into_owned();
    let next_pythonpath = match child_env.get("PYTHONPATH") {
        Some(existing) if !existing.is_empty() => format!("{stub_str}:{existing}"),
        _ => stub_str,
    };
    child_env.insert("PYTHONPATH".to_string(), next_pythonpath);

    if let Some(proxy) = &config.proxy {
        child_env.insert("TWITTER_PROXY".to_string(), proxy.clone());
    }

    let args = match action {
        TwitterCliAction::Search {
            tab,
            max,
            composed_query,
        } => vec![
            "search".to_string(),
            "--json".to_string(),
            "-t".to_string(),
            tab.as_str().to_string(),
            "-n".to_string(),
            max.to_string(),
            "--".to_string(),
            composed_query.clone(),
        ],
        TwitterCliAction::Status => vec!["status".to_string(), "--json".to_string()],
    };

    let spec = CommandSpec {
        program: twitter_bin.to_string_lossy().into_owned(),
        args,
        env: child_env,
        stdin: None,
        timeout_secs: config.tier3.timeout_seconds,
    };

    verify_lease_admission_with(
        &config.state_dir,
        lease_token,
        hooks.now_fn,
        hooks.pid_alive_fn,
    )?;
    let out = runner.run(&spec).map_err(|e| match e {
        SearchError::Io(msg) => SearchError::ProviderFailed {
            provider: "twitter_cli".to_string(),
            code: "tier3_exec_error".to_string(),
            message: redact_secrets(&msg, &config.known_secrets),
        },
        other => other,
    })?;

    if out.timed_out {
        return Err(SearchError::ProviderFailed {
            provider: "twitter_cli".to_string(),
            code: "tier3_timeout".to_string(),
            message: format!(
                "twitter-cli timed out after {}s",
                config.tier3.timeout_seconds
            ),
        });
    }

    let stdout_trimmed = out.stdout.trim();
    let stderr_trimmed = out.stderr.trim();
    let payload: Option<Map<String, Value>> = if stdout_trimmed.is_empty() {
        None
    } else {
        serde_json::from_str::<Value>(stdout_trimmed)
            .ok()
            .and_then(|v| v.as_object().cloned())
    };

    let is_ok = payload
        .as_ref()
        .and_then(|p| p.get("ok"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if out.exit_code != 0 || !is_ok {
        let (err_code, raw_msg) = match payload.as_ref().and_then(|p| p.get("error")) {
            Some(Value::Object(err_obj)) => {
                let code = err_obj
                    .get("code")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("tier3_failed")
                    .to_string();
                let msg = err_obj
                    .get("message")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| {
                        if !stderr_trimmed.is_empty() {
                            stderr_trimmed.to_string()
                        } else if !stdout_trimmed.is_empty() {
                            stdout_trimmed.to_string()
                        } else {
                            format!("exit code {}", out.exit_code)
                        }
                    });
                (code, msg)
            }
            Some(Value::String(s)) if !s.trim().is_empty() => {
                ("tier3_failed".to_string(), s.trim().to_string())
            }
            _ => {
                let fallback = if !stderr_trimmed.is_empty() {
                    stderr_trimmed.to_string()
                } else if !stdout_trimmed.is_empty() {
                    stdout_trimmed.to_string()
                } else {
                    format!("exit code {}", out.exit_code)
                };
                ("tier3_failed".to_string(), fallback)
            }
        };

        let (safe_code, combined_raw) = match sanitize_tier3_error_code(&err_code) {
            Some(c) => (c, raw_msg),
            None => ("tier3_failed", format!("[{err_code}] {raw_msg}")),
        };
        let full_redacted = redact_secrets(&combined_raw, &config.known_secrets);
        let redacted_msg: String = full_redacted.chars().take(400).collect();
        // Fail closed (StateCorrupt exit 3) if circuit breaker state cannot be persisted!
        if should_trip_circuit_breaker(&err_code, &full_redacted) {
            persist_tier3_trip(
                &config.state_dir,
                config.tier3.circuit_breaker_cooldown_seconds,
                safe_code,
                &redacted_msg,
                (hooks.now_fn)(),
            )?;
        }

        return Err(SearchError::ProviderFailed {
            provider: "twitter_cli".to_string(),
            code: safe_code.to_string(),
            message: redacted_msg,
        });
    }

    Ok(payload
        .and_then(|mut p| p.remove("data"))
        .unwrap_or(Value::Null))
}

/// Single shared safe execution entrypoint for `twitter-cli` (`search` and `doctor --online`).
pub fn exec_isolated_twitter_cli(
    action: &TwitterCliAction,
    config: &ResolvedConfig,
    env_map: &BTreeMap<String, String>,
    runner: &dyn CommandRunner,
) -> Result<Value, SearchError> {
    exec_isolated_twitter_cli_with_hooks(
        action,
        None,
        config,
        env_map,
        runner,
        &Tier3RuntimeHooks::production(),
    )
}

fn sanitize_tier3_error_code(raw: &str) -> Option<&'static str> {
    match raw.trim() {
        "rate_limited" => Some("rate_limited"),
        "not_authenticated" => Some("not_authenticated"),
        "not_found" => Some("not_found"),
        "invalid_input" => Some("invalid_input"),
        "tier3_empty" => Some("tier3_empty"),
        "tier3_no_article" => Some("tier3_no_article"),
        "tier3_timeout" => Some("tier3_timeout"),
        "tier3_failed" => Some("tier3_failed"),
        "tier3_invalid_payload" => Some("tier3_invalid_payload"),
        _ => None,
    }
}

fn value_as_u64(v: Option<&Value>) -> Option<u64> {
    v.and_then(Value::as_u64)
}

fn parse_twitter_cli_items(
    data: &Value,
    max_results: usize,
) -> Result<Vec<SearchItem>, SearchError> {
    let Some(arr) = data.as_array() else {
        return Err(SearchError::ProviderFailed {
            provider: "twitter_cli".to_string(),
            code: "tier3_invalid_payload".to_string(),
            message: "Unexpected twitter-cli search payload: expected JSON array in 'data'"
                .to_string(),
        });
    };
    let mut seen_ids = HashSet::new();
    let mut out = Vec::new();

    for entry in arr {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let raw_id = obj
            .get("id")
            .and_then(|v| {
                v.as_str()
                    .map(ToString::to_string)
                    .or_else(|| v.as_u64().map(|n| n.to_string()))
            })
            .unwrap_or_default();
        let id = raw_id.trim().to_string();
        if !tweet_id_re().is_match(&id) || !seen_ids.insert(id.clone()) {
            continue;
        }

        let author = obj.get("author").and_then(Value::as_object);
        let raw_handle = author
            .and_then(|a| a.get("screenName").or_else(|| a.get("screen_name")))
            .and_then(Value::as_str)
            .map(|s| s.trim().trim_start_matches('@'))
            .filter(|s| handle_re().is_match(s));

        let url_handle = raw_handle.unwrap_or("i");
        let canonical_url = format!("https://x.com/{url_handle}/status/{id}");

        let author_handle = raw_handle.map(ToString::to_string);
        let author_name = author
            .and_then(|a| a.get("name"))
            .and_then(Value::as_str)
            .map(|s| normalize_single_line(s, 120))
            .filter(|s| !s.is_empty());

        let created_at = obj
            .get("createdAtISO")
            .or_else(|| obj.get("createdAt"))
            .or_else(|| obj.get("created_at"))
            .and_then(Value::as_str)
            .map(|s| normalize_single_line(s, 64))
            .filter(|s| !s.is_empty());

        let article_title = obj
            .get("articleTitle")
            .or_else(|| obj.get("article_title"))
            .and_then(Value::as_str)
            .map(|s| normalize_single_line(s, 200))
            .filter(|s| !s.is_empty());

        let text = obj
            .get("text")
            .and_then(Value::as_str)
            .map(|s| normalize_single_line(s, 280))
            .filter(|s| !s.is_empty());

        let metrics = obj.get("metrics").and_then(Value::as_object);
        let likes = value_as_u64(
            metrics
                .and_then(|m| m.get("likes"))
                .or_else(|| obj.get("likes")),
        );
        let retweets = value_as_u64(
            metrics
                .and_then(|m| m.get("retweets"))
                .or_else(|| obj.get("retweets")),
        );
        let replies = value_as_u64(
            metrics
                .and_then(|m| m.get("replies"))
                .or_else(|| obj.get("replies")),
        );
        let quotes = value_as_u64(
            metrics
                .and_then(|m| m.get("quotes"))
                .or_else(|| obj.get("quotes")),
        );
        let views = value_as_u64(
            metrics
                .and_then(|m| m.get("views"))
                .or_else(|| obj.get("views")),
        );
        let is_retweet = obj
            .get("isRetweet")
            .or_else(|| obj.get("is_retweet"))
            .and_then(Value::as_bool);

        out.push(SearchItem {
            id,
            url: canonical_url,
            author_handle,
            author_name,
            created_at,
            article_title,
            text,
            likes,
            retweets,
            replies,
            quotes,
            views,
            is_retweet,
        });

        if out.len() >= max_results {
            break;
        }
    }

    Ok(out)
}

fn curl_quoted_line(directive: &str, val: &str) -> String {
    let mut escaped = String::with_capacity(val.len() + 16);
    for ch in val.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            c => escaped.push(c),
        }
    }
    debug_assert!(!escaped.contains('\n') && !escaped.contains('\r'));
    format!("{directive} = \"{escaped}\"\n")
}

/// Execute a single non-retried xAI Responses `x_search` query via `curl -q ... -K -`.
pub fn run_xai_search(
    req: &SearchRequest,
    composed_query: &str,
    max_results: usize,
    config: &ResolvedConfig,
    env_map: &BTreeMap<String, String>,
    runner: &dyn CommandRunner,
) -> Result<ProviderSearchOutcome, SearchError> {
    if !config.xai.enabled {
        return Err(SearchError::Unavailable("xai_disabled".to_string()));
    }
    let Some(api_key) = &config.xai.api_key else {
        return Err(SearchError::Unavailable(
            "xai_api_key_not_configured".to_string(),
        ));
    };

    let mut tool = Map::new();
    tool.insert("type".to_string(), Value::String("x_search".to_string()));
    if let Some(from) = &req.from {
        let handle = from.trim().trim_start_matches('@');
        if !handle.is_empty() {
            tool.insert("allowed_x_handles".to_string(), serde_json::json!([handle]));
        }
    }
    if let Some(since) = &req.since {
        tool.insert(
            "from_date".to_string(),
            Value::String(since.trim().to_string()),
        );
    }
    if let Some(until) = &req.until {
        tool.insert(
            "to_date".to_string(),
            Value::String(until.trim().to_string()),
        );
    }

    let payload = serde_json::json!({
        "model": config.xai.model,
        "tools": [Value::Object(tool)],
        "input": [
            {
                "role": "system",
                "content": "You are a read-only X search assistant. Summarize only real posts returned by x_search and include their exact X status URLs. Never fabricate tweet IDs, handles, or metrics."
            },
            {
                "role": "user",
                "content": format!(
                    "Search X (tab: {}, up to {} results) for query: {}",
                    req.tab.as_str(),
                    max_results,
                    composed_query
                )
            }
        ]
    });
    let payload_json =
        serde_json::to_string(&payload).map_err(|e| SearchError::ProviderFailed {
            provider: "xai".to_string(),
            code: "serialize_error".to_string(),
            message: redact_secrets(&e.to_string(), &config.known_secrets),
        })?;

    let mut stdin_cfg = String::new();
    stdin_cfg.push_str(&curl_quoted_line("url", XAI_RESPONSES_URL));
    stdin_cfg.push_str(&curl_quoted_line(
        "header",
        &format!("Authorization: Bearer {api_key}"),
    ));
    stdin_cfg.push_str(&curl_quoted_line(
        "header",
        "Content-Type: application/json",
    ));
    stdin_cfg.push_str(&curl_quoted_line("header", "Accept: application/json"));
    stdin_cfg.push_str(&curl_quoted_line(
        "header",
        "User-Agent: mochan-x-search/0.1.0",
    ));
    if let Some(proxy) = &config.proxy {
        stdin_cfg.push_str(&curl_quoted_line("proxy", proxy));
    }
    stdin_cfg.push_str(&curl_quoted_line("data-raw", &payload_json));

    let mut child_env = env_map.clone();
    for key in XAI_STRIPPED_ENV_KEYS {
        child_env.remove(*key);
    }

    let timeout_str = config.xai.timeout_seconds.to_string();
    let args = vec![
        "-q".to_string(),
        "-sS".to_string(),
        "--globoff".to_string(),
        "--proto".to_string(),
        "=https".to_string(),
        "--max-redirs".to_string(),
        "0".to_string(),
        "--retry".to_string(),
        "0".to_string(),
        "--connect-timeout".to_string(),
        "10".to_string(),
        "--max-time".to_string(),
        timeout_str,
        "-w".to_string(),
        "\n%{http_code}".to_string(),
        "-K".to_string(),
        "-".to_string(),
    ];

    let spec = CommandSpec {
        program: config.xai.curl_bin.clone(),
        args,
        env: child_env,
        stdin: Some(stdin_cfg),
        timeout_secs: config.xai.timeout_seconds.saturating_add(5),
    };

    let out = runner.run(&spec).map_err(|e| match e {
        SearchError::Io(msg) => SearchError::ProviderFailed {
            provider: "xai".to_string(),
            code: "curl_exec_error".to_string(),
            message: redact_secrets(&msg, &config.known_secrets),
        },
        other => other,
    })?;

    if out.timed_out {
        return Err(SearchError::ProviderFailed {
            provider: "xai".to_string(),
            code: "xai_timeout".to_string(),
            message: format!("xAI curl timed out after {}s", config.xai.timeout_seconds),
        });
    }

    if out.exit_code != 0 {
        let raw_err = if !out.stderr.trim().is_empty() {
            out.stderr.trim().to_string()
        } else {
            format!("curl exited with code {}", out.exit_code)
        };
        return Err(SearchError::ProviderFailed {
            provider: "xai".to_string(),
            code: "xai_curl_error".to_string(),
            message: redact_secrets(&raw_err, &config.known_secrets),
        });
    }

    let Some((body, code_part)) = out.stdout.rsplit_once('\n') else {
        return Err(SearchError::ProviderFailed {
            provider: "xai".to_string(),
            code: "xai_invalid_response".to_string(),
            message: "Unexpected curl response format (missing HTTP status code)".to_string(),
        });
    };
    let http_code = code_part.trim();
    if http_code != "200" {
        let snippet: String = body.trim().chars().take(300).collect();
        let msg = if snippet.is_empty() {
            format!("xAI API returned HTTP {http_code}")
        } else {
            format!("xAI API returned HTTP {http_code}: {snippet}")
        };
        return Err(SearchError::ProviderFailed {
            provider: "xai".to_string(),
            code: format!("http_{http_code}"),
            message: redact_secrets(&msg, &config.known_secrets),
        });
    }

    let parsed: Value = serde_json::from_str(body).map_err(|e| SearchError::ProviderFailed {
        provider: "xai".to_string(),
        code: "xai_invalid_json".to_string(),
        message: redact_secrets(
            &format!("Invalid JSON from xAI API: {e}"),
            &config.known_secrets,
        ),
    })?;

    let Some(root_obj) = parsed.as_object() else {
        return Err(SearchError::ProviderFailed {
            provider: "xai".to_string(),
            code: "xai_invalid_response".to_string(),
            message: "Unexpected xAI response payload: root must be a JSON object".to_string(),
        });
    };

    if let Some(err_val) = root_obj.get("error").filter(|v| !v.is_null()) {
        let upstream_code = err_val
            .get("code")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let raw_msg = err_val
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("xAI returned an error payload");
        let combined = match upstream_code {
            Some(c) => format!("[{c}] {raw_msg}"),
            None => raw_msg.to_string(),
        };
        let redacted = redact_secrets(&combined, &config.known_secrets);
        let message: String = redacted.chars().take(400).collect();
        return Err(SearchError::ProviderFailed {
            provider: "xai".to_string(),
            code: "xai_api_error".to_string(),
            message,
        });
    }

    if let Some(status_val) = root_obj.get("status") {
        let is_completed = status_val
            .as_str()
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("completed"));
        if !is_completed {
            let status_desc = match status_val {
                Value::String(s) => s.trim(),
                Value::Null => "null",
                _ => "non-string",
            };
            let reason = root_obj
                .get("incomplete_details")
                .and_then(|d| d.get("reason"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("response not completed");
            let combined = format!("xAI response status '{status_desc}': {reason}");
            let redacted = redact_secrets(&combined, &config.known_secrets);
            let message: String = redacted.chars().take(400).collect();
            return Err(SearchError::ProviderFailed {
                provider: "xai".to_string(),
                code: "xai_incomplete_response".to_string(),
                message,
            });
        }
    }

    let mut summary_parts: Vec<String> = Vec::new();
    let mut raw_urls: Vec<String> = Vec::new();

    if let Some(cites) = parsed.get("citations").and_then(Value::as_array) {
        for c in cites {
            if let Some(url) = c.as_str() {
                raw_urls.push(url.to_string());
            } else if let Some(url) = c.get("url").and_then(Value::as_str) {
                raw_urls.push(url.to_string());
            }
        }
    }

    if let Some(outputs) = parsed.get("output").and_then(Value::as_array) {
        for block in outputs {
            if let Some(contents) = block.get("content").and_then(Value::as_array) {
                for item in contents {
                    if let Some(text) = item.get("text").and_then(Value::as_str) {
                        let cleaned = normalize_single_line(text, 2000);
                        if !cleaned.is_empty() {
                            summary_parts.push(cleaned);
                        }
                    }
                    if let Some(annos) = item.get("annotations").and_then(Value::as_array) {
                        for anno in annos {
                            let is_url_cite = anno
                                .get("type")
                                .and_then(Value::as_str)
                                .is_none_or(|t| t == "url_citation");
                            if is_url_cite
                                && let Some(url) = anno.get("url").and_then(Value::as_str)
                            {
                                raw_urls.push(url.to_string());
                            }
                        }
                    }
                }
            }
        }
    }

    if summary_parts.is_empty()
        && let Some(ot) = parsed.get("output_text").and_then(Value::as_str)
    {
        let cleaned = normalize_single_line(ot, 2000);
        if !cleaned.is_empty() {
            summary_parts.push(cleaned);
        }
    }

    let mut seen_ids = HashSet::new();
    let mut items = Vec::new();
    for raw_url in raw_urls {
        if let Some((id, author_handle, canonical_url)) = canonicalize_x_status_url(&raw_url)
            && seen_ids.insert(id.clone())
        {
            items.push(SearchItem {
                id,
                url: canonical_url,
                author_handle,
                author_name: None,
                created_at: None,
                article_title: None,
                text: None,
                likes: None,
                retweets: None,
                replies: None,
                quotes: None,
                views: None,
                is_retweet: None,
            });
            if items.len() >= max_results {
                break;
            }
        }
    }

    let xai_summary = if summary_parts.is_empty() {
        None
    } else {
        Some(normalize_single_line(&summary_parts.join(" "), 2000))
    };

    let estimated_cost_usd = parsed
        .get("usage")
        .and_then(|u| u.get("cost_in_usd_ticks"))
        .and_then(Value::as_u64)
        .map(|ticks| ticks as f64 / 10_000_000_000.0);

    Ok(ProviderSearchOutcome {
        provider_used: ProviderName::Xai,
        items,
        xai_summary,
        estimated_cost_usd,
    })
}

fn run_single_provider(
    provider: ProviderName,
    req: &SearchRequest,
    composed_query: &str,
    config: &ResolvedConfig,
    env_map: &BTreeMap<String, String>,
    runner: &dyn CommandRunner,
    hooks: &Tier3RuntimeHooks<'_>,
) -> Result<ProviderSearchOutcome, SearchError> {
    let max_results = req.max.unwrap_or(config.default_max_results);
    match provider {
        ProviderName::TwitterCli => {
            let data = exec_isolated_twitter_cli_with_hooks(
                &TwitterCliAction::Search {
                    tab: req.tab,
                    max: max_results,
                    composed_query: composed_query.to_string(),
                },
                req.lease_token.as_deref(),
                config,
                env_map,
                runner,
                hooks,
            )?;
            let items = parse_twitter_cli_items(&data, max_results)?;
            Ok(ProviderSearchOutcome {
                provider_used: ProviderName::TwitterCli,
                items,
                xai_summary: None,
                estimated_cost_usd: Some(0.0),
            })
        }
        ProviderName::Xai => {
            run_xai_search(req, composed_query, max_results, config, env_map, runner)
        }
    }
}

pub fn execute_search_with_hooks(
    req: &SearchRequest,
    composed_query: &str,
    config: &ResolvedConfig,
    env_map: &BTreeMap<String, String>,
    runner: &dyn CommandRunner,
    hooks: &Tier3RuntimeHooks<'_>,
) -> Result<SearchReport, SearchError> {
    if matches!((&req.since, &req.until), (Some(s), Some(u)) if s.trim() == u.trim()) {
        return Ok(SearchReport {
            query: req.query.clone(),
            composed_query: composed_query.to_string(),
            tab: req.tab,
            provider_used: None,
            total_result_count: 0,
            estimated_cost_usd: Some(0.0),
            truncated: false,
            spilled_to: None,
            xai_summary: None,
            items: Vec::new(),
        });
    }

    if req.provider != ProviderChoice::Explicit(ProviderName::Xai) {
        verify_lease_access_readonly_with(
            &config.state_dir,
            req.lease_token.as_deref(),
            hooks.now_fn,
            hooks.pid_alive_fn,
        )?;
    }

    let outcome = match req.provider {
        ProviderChoice::Explicit(p) => {
            run_single_provider(p, req, composed_query, config, env_map, runner, hooks)?
        }
        ProviderChoice::Auto => {
            let mut last_provider_failed: Option<SearchError> = None;
            let mut cooldown_err: Option<SearchError> = None;
            let mut notes: Vec<String> = Vec::new();
            let mut winner: Option<ProviderSearchOutcome> = None;

            for &provider in &config.provider_order {
                match run_single_provider(
                    provider,
                    req,
                    composed_query,
                    config,
                    env_map,
                    runner,
                    hooks,
                ) {
                    Ok(ok) => {
                        winner = Some(ok);
                        break;
                    }
                    Err(
                        e @ (SearchError::IsolationViolation(_)
                        | SearchError::StateCorrupt(_)
                        | SearchError::LeaseBusy { .. }
                        | SearchError::LeaseExpired),
                    ) => {
                        return Err(e);
                    }
                    Err(SearchError::Unavailable(reason)) => {
                        notes.push(format!("{}: unconfigured ({reason})", provider.as_str()));
                    }
                    Err(e @ SearchError::CircuitBreakerOpen { .. }) => {
                        notes.push(format!("{}: cooldown ({e})", provider.as_str()));
                        if cooldown_err.is_none() {
                            cooldown_err = Some(e);
                        }
                    }
                    Err(e @ SearchError::ProviderFailed { .. }) => {
                        notes.push(format!("{}: failed ({e})", provider.as_str()));
                        last_provider_failed = Some(e);
                    }
                    Err(e @ SearchError::Io(_)) => {
                        notes.push(format!("{}: io ({e})", provider.as_str()));
                        last_provider_failed = Some(SearchError::ProviderFailed {
                            provider: provider.as_str().to_string(),
                            code: "io_error".to_string(),
                            message: redact_secrets(&e.to_string(), &config.known_secrets),
                        });
                    }
                    Err(e @ SearchError::Usage(_)) => return Err(e),
                }
            }

            if let Some(ok) = winner {
                ok
            } else if let Some(SearchError::ProviderFailed {
                provider,
                code,
                message,
            }) = last_provider_failed
            {
                let summary = if notes.len() > 1 {
                    format!("{message} [attempts: {}]", notes.join("; "))
                } else {
                    message
                };
                return Err(SearchError::ProviderFailed {
                    provider,
                    code,
                    message: redact_secrets(&summary, &config.known_secrets),
                });
            } else if let Some(cd) = cooldown_err {
                return Err(cd);
            } else {
                let detail = if notes.is_empty() {
                    "No configured search providers available".to_string()
                } else {
                    format!(
                        "No configured search providers available ({})",
                        notes.join("; ")
                    )
                };
                return Err(SearchError::Unavailable(detail));
            }
        }
    };

    let total_result_count = outcome.items.len();
    Ok(SearchReport {
        query: req.query.clone(),
        composed_query: composed_query.to_string(),
        tab: req.tab,
        provider_used: Some(outcome.provider_used),
        total_result_count,
        estimated_cost_usd: outcome.estimated_cost_usd,
        truncated: false,
        spilled_to: None,
        xai_summary: outcome.xai_summary,
        items: outcome.items,
    })
}

pub fn execute_search(
    req: &SearchRequest,
    composed_query: &str,
    config: &ResolvedConfig,
    env_map: &BTreeMap<String, String>,
    runner: &dyn CommandRunner,
) -> Result<SearchReport, SearchError> {
    execute_search_with_hooks(
        req,
        composed_query,
        config,
        env_map,
        runner,
        &Tier3RuntimeHooks::production(),
    )
}

pub fn run_doctor_with_hooks(
    opts: &DoctorOptions,
    config: &ResolvedConfig,
    env_map: &BTreeMap<String, String>,
    runner: &dyn CommandRunner,
    hooks: &Tier3RuntimeHooks<'_>,
) -> Result<String, SearchError> {
    if opts.online {
        verify_lease_access_readonly_with(
            &config.state_dir,
            opts.lease_token.as_deref(),
            hooks.now_fn,
            hooks.pid_alive_fn,
        )?;
    }

    let now = (hooks.now_fn)();
    let state_snap = inspect_tier3_state_readonly(&config.state_dir)?;
    let cooldown_remaining = if state_snap.cooldown_until > now {
        Some((state_snap.cooldown_until - now).max(0.0) as u64)
    } else {
        None
    };

    let mut tier3_status = "ready".to_string();
    let mut tier3_ok = true;
    let mut twitter_bin_resolved: Option<String> = None;

    if !config.tier3.enabled {
        tier3_ok = false;
        tier3_status = "tier3_disabled".to_string();
    } else if config.tier3.auth_token.is_none() || config.tier3.ct0.is_none() {
        tier3_ok = false;
        tier3_status = config
            .tier3
            .credentials_issue
            .clone()
            .unwrap_or_else(|| "alt_account_cookie_not_configured".to_string());
    } else {
        match resolve_twitter_bin(&config.tier3.twitter_bin, env_map) {
            Ok(bin_path) => {
                twitter_bin_resolved = Some(bin_path.to_string_lossy().into_owned());
                check_twitter_bin_isolation(&bin_path)?;
                if let Some(rem) = cooldown_remaining {
                    tier3_ok = false;
                    tier3_status = format!("circuit_breaker_open:{rem}s");
                }
            }
            Err(e) => {
                tier3_ok = false;
                tier3_status = e.to_string();
            }
        }
    }

    let mut online_probe: Option<Value> = None;
    if opts.online {
        let status_data = exec_isolated_twitter_cli_with_hooks(
            &TwitterCliAction::Status,
            opts.lease_token.as_deref(),
            config,
            env_map,
            runner,
            hooks,
        )?;
        online_probe = Some(status_data);
        tier3_ok = true;
        tier3_status = "authenticated".to_string();
    }

    let lease_snap =
        inspect_lease_readonly_with(&config.state_dir, hooks.now_fn, hooks.pid_alive_fn)?;

    let xai_ready = config.xai.enabled && config.xai.api_key.is_some();
    let xai_status = if !config.xai.enabled {
        "xai_disabled"
    } else if xai_ready {
        "configured"
    } else {
        "xai_api_key_not_configured"
    };

    let overall_ok = tier3_ok || xai_ready;

    if opts.json {
        let payload = serde_json::json!({
            "ok": overall_ok,
            "mode": if opts.online { "online" } else { "offline" },
            "provider_order": config.provider_order.iter().map(ProviderName::as_str).collect::<Vec<_>>(),
            "user_config": config.user_config_used.as_ref().map(|p| p.to_string_lossy().into_owned()),
            "inherited_x_post_reader_config": config.x_post_reader_config_used.as_ref().map(|p| p.to_string_lossy().into_owned()),
            "state_dir": config.state_dir.to_string_lossy(),
            "lease": {
                "active": lease_snap.active,
                "holder": lease_snap.holder,
                "pid": lease_snap.pid,
                "remaining_secs": lease_snap.remaining_secs,
            },
            "twitter_cli": {
                "enabled": config.tier3.enabled,
                "ready": tier3_ok,
                "status": tier3_status,
                "cookie_source": config.tier3.cookie_source.as_str(),
                "credentials_source": config.tier3.credentials_source,
                "twitter_bin": twitter_bin_resolved.unwrap_or_else(|| config.tier3.twitter_bin.clone()),
                "timeout_seconds": config.tier3.timeout_seconds,
                "cooldown_remaining_secs": cooldown_remaining,
                "online_status": online_probe,
            },
            "xai": {
                "enabled": config.xai.enabled,
                "ready": xai_ready,
                "status": xai_status,
                "key_source": config.xai.key_source,
                "model": config.xai.model,
                "endpoint": XAI_RESPONSES_URL,
            }
        });
        Ok(format!(
            "{}\n",
            serde_json::to_string_pretty(&payload).unwrap_or_default()
        ))
    } else {
        let t3_tag = if tier3_ok { "OK" } else { "WARN" };
        let xai_tag = if xai_ready { "OK" } else { "INFO" };
        let mut out = String::new();
        out.push_str(&format!(
            "[{t3_tag}] twitter_cli: {tier3_status} (state_dir={}, timeout={}s)\n",
            config.state_dir.display(),
            config.tier3.timeout_seconds
        ));
        out.push_str(&format!(
            "[{xai_tag}] xai: {xai_status} (model={}, endpoint={XAI_RESPONSES_URL})\n",
            config.xai.model
        ));
        if lease_snap.active {
            out.push_str(&format!(
                "[INFO] lease: active (holder={}, remaining={}s)\n",
                lease_snap.holder.as_deref().unwrap_or("unknown"),
                lease_snap.remaining_secs.unwrap_or(0)
            ));
        } else {
            out.push_str("[INFO] lease: idle\n");
        }
        Ok(out)
    }
}

pub fn run_doctor(
    opts: &DoctorOptions,
    config: &ResolvedConfig,
    env_map: &BTreeMap<String, String>,
    runner: &dyn CommandRunner,
) -> Result<String, SearchError> {
    run_doctor_with_hooks(
        opts,
        config,
        env_map,
        runner,
        &Tier3RuntimeHooks::production(),
    )
}
