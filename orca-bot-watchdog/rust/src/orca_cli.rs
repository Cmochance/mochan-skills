//! L2 Orca CLI runner with sanitized environment execution, bounded pipe draining,
//! and read-only SQLite keyset pagination for `open_bot_requests`.

#[path = "orca_parse.rs"]
mod parse;

pub use parse::parse_leading_handoff_envelope;
pub(crate) use parse::{is_valid_uuid, sanitize_line};

use crate::fs_guard::read_regular_head;
use crate::model::{
    AgentListResult, BotChatsResult, BotInfo, OpenBotRequest, OpenRequestsSnapshot,
};
use parse::{extract_error_fields, parse_agent_list, parse_bot_chats, parse_bot_list};
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

pub(crate) const DEFAULT_STDOUT_CAP: usize = 256 * 1024;
const BOT_CHATS_ALL_STDOUT_CAP: usize = 4 * 1024 * 1024;
const SQLITE_STDOUT_CAP: usize = 1024 * 1024;
const SQLITE_PAGE_LIMIT: usize = 256;
const SQLITE_MAX_PAGES: usize = 64;
const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
const STDERR_CAP: usize = 64 * 1024;
const HARD_DRAIN_CAP: usize = 16 * 1024 * 1024;
const SAFE_ENV_KEYS: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliCallError {
    pub code: String,
    pub summary: String,
    pub truncated: bool,
}

#[derive(Debug, Clone)]
pub struct OrchSendReq<'a> {
    pub recipient: &'a str,
    pub subject: &'a str,
    pub body_file: &'a Path,
    pub body_text: &'a str,
    pub retry_request_id: &'a str,
}

#[derive(Debug, Clone)]
pub struct AgentSendReq<'a> {
    pub recipient: &'a str,
    pub body_text: &'a str,
    pub retry_request_id: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendCallResult {
    Delivered {
        receipt_id: Option<String>,
    },
    NotDispatched {
        code: String,
        summary: String,
    },
    Ambiguous {
        code: String,
        summary: String,
        server_request_id: Option<String>,
    },
    CompatibilityFallback {
        code: String,
        summary: String,
    },
    TerminalRejected {
        code: String,
        summary: String,
    },
}

pub trait OrcaClient {
    fn agent_list(&self, deadline: Instant) -> Result<AgentListResult, CliCallError>;
    fn bot_list(&self, deadline: Instant) -> Result<Vec<BotInfo>, CliCallError>;
    fn bot_chats(
        &self,
        bot_name: &str,
        include_all: bool,
        deadline: Instant,
    ) -> Result<BotChatsResult, CliCallError>;
    fn orchestration_send(&self, req: &OrchSendReq<'_>, deadline: Instant) -> SendCallResult;
    fn agent_send(&self, req: &AgentSendReq<'_>, deadline: Instant) -> SendCallResult;
    fn open_bot_requests(
        &self,
        _orca_app_support_dir: &Path,
        _deadline: Instant,
    ) -> OpenRequestsSnapshot {
        OpenRequestsSnapshot::Unavailable
    }
}

#[derive(Debug, Clone)]
pub struct OrcaCliRunner {
    pub orca_bin: String,
    pub cmd_timeout_ms: u64,
}

pub(crate) enum RawJsonOutcome {
    Ok(serde_json::Map<String, serde_json::Value>),
    NotDispatched {
        code: &'static str,
        summary: String,
    },
    Rejected {
        code: Option<String>,
        summary: String,
        server_request_id: Option<String>,
        request_sent: Option<bool>,
    },
    Truncated,
    Ambiguous {
        code: &'static str,
        summary: String,
    },
}

pub(crate) enum RawCommandOutput {
    Exited { code: i32, stdout: Vec<u8> },
    Truncated,
    DeadlineBeforeSpawn,
    SpawnFailed(std::io::ErrorKind),
    TimedOut(&'static str),
    Signaled,
}

fn read_bounded_and_drain<R: Read>(mut reader: R, limit: usize) -> (Vec<u8>, bool) {
    let (mut buf, mut trunc, mut drained) = (Vec::new(), false, 0usize);
    let mut chunk = [0u8; 4096];
    loop {
        let n = match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        drained = drained.saturating_add(n);
        if buf.len() < limit {
            let take = n.min(limit - buf.len());
            buf.extend_from_slice(&chunk[..take]);
            trunc |= take < n;
        } else {
            trunc = true;
        }
        if drained >= HARD_DRAIN_CAP {
            break;
        }
    }
    (buf, trunc)
}

fn spawn_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
    limit: usize,
) -> mpsc::Receiver<(Vec<u8>, bool)> {
    let (tx, rx) = mpsc::sync_channel(1);
    if let Some(r) = pipe {
        thread::spawn(move || {
            let _ = tx.send(read_bounded_and_drain(r, limit));
        });
    } else {
        let _ = tx.send((Vec::new(), false));
    }
    rx
}

pub(crate) fn run_bounded_command(
    program: &Path,
    args: &[&str],
    cmd_timeout_ms: u64,
    stdout_cap: usize,
    tick_deadline: Instant,
) -> RawCommandOutput {
    let deadline = (Instant::now() + Duration::from_millis(cmd_timeout_ms)).min(tick_deadline);
    if Instant::now() >= deadline {
        return RawCommandOutput::DeadlineBeforeSpawn;
    }
    let mut spawn_attempt = 0u32;
    let mut child = loop {
        if Instant::now() >= deadline {
            return RawCommandOutput::DeadlineBeforeSpawn;
        }
        let mut cmd = Command::new(program);
        cmd.env_clear();
        for key in SAFE_ENV_KEYS {
            if let Ok(val) = std::env::var(key) {
                cmd.env(key, val);
            }
        }
        #[cfg(unix)]
        cmd.process_group(0);
        match cmd
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(c) => break c,
            #[cfg(unix)]
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && spawn_attempt < 5 => {
                spawn_attempt += 1;
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return RawCommandOutput::DeadlineBeforeSpawn;
                }
                thread::sleep(rem.min(Duration::from_millis(10)));
            }
            Err(e) => return RawCommandOutput::SpawnFailed(e.kind()),
        }
    };
    let pgid = i32::try_from(child.id()).unwrap_or(0);
    let kill_pgrp = || {
        #[cfg(unix)]
        if pgid > 0 {
            // SAFETY: `child` was spawned with `process_group(0)`, so `pgid` is its dedicated process group.
            unsafe {
                let _ = libc::kill(-pgid, libc::SIGKILL);
            }
        }
    };
    let out_rx = spawn_reader(child.stdout.take(), stdout_cap);
    let err_rx = spawn_reader(child.stderr.take(), STDERR_CAP);
    let drain_after_kill = |o: &mpsc::Receiver<(Vec<u8>, bool)>,
                            e: &mpsc::Receiver<(Vec<u8>, bool)>| {
        let g_dl = Instant::now() + Duration::from_millis(50);
        let _ = o.recv_timeout(g_dl.saturating_duration_since(Instant::now()));
        let _ = e.recv_timeout(g_dl.saturating_duration_since(Instant::now()));
    };
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() < deadline => {
                let rem = deadline.saturating_duration_since(Instant::now());
                thread::sleep(rem.min(Duration::from_millis(15)));
            }
            _ => {
                kill_pgrp();
                let _ = child.kill();
                let _ = child.wait();
                drain_after_kill(&out_rx, &err_rx);
                break None;
            }
        }
    };
    let Some(status) = status else {
        return RawCommandOutput::TimedOut("cli timed out");
    };
    let pipe_dl = deadline.max(Instant::now() + Duration::from_millis(25));
    let out_res = out_rx.recv_timeout(pipe_dl.saturating_duration_since(Instant::now()));
    let err_res = out_res
        .is_ok()
        .then(|| err_rx.recv_timeout(pipe_dl.saturating_duration_since(Instant::now())));
    let (Ok((out_b, out_t)), Some(Ok((_, err_t)))) = (out_res, err_res) else {
        kill_pgrp();
        drain_after_kill(&out_rx, &err_rx);
        return RawCommandOutput::TimedOut("stdio pipe held open");
    };
    if out_t || err_t {
        return RawCommandOutput::Truncated;
    }
    let Some(code) = status.code() else {
        return RawCommandOutput::Signaled;
    };
    RawCommandOutput::Exited {
        code,
        stdout: out_b,
    }
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        std::fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

fn find_sqlite3_bin() -> Option<PathBuf> {
    let preferred = PathBuf::from("/usr/bin/sqlite3");
    if is_executable_file(&preferred) {
        return Some(preferred);
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join("sqlite3");
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Queries `open_bot_requests` joined with `messages` from `db_path` using read-only
/// `sqlite3` keyset pagination (`m.sequence > after_seq`). Fails closed to `Unavailable`
/// on header mismatch, timeout, truncation, non-zero exit, malformed JSON, missing fields,
/// or page limit exhaustion.
pub fn query_open_bot_requests_with_bin(
    sqlite3_bin: &Path,
    db_path: &Path,
    cmd_timeout_ms: u64,
    deadline: Instant,
) -> OpenRequestsSnapshot {
    let Ok(Some(head)) = read_regular_head(db_path, SQLITE_MAGIC.len()) else {
        return OpenRequestsSnapshot::Unavailable;
    };
    if head.as_slice() != SQLITE_MAGIC {
        return OpenRequestsSnapshot::Unavailable;
    }
    let Some(db_str) = db_path.to_str() else {
        return OpenRequestsSnapshot::Unavailable;
    };

    let mut after_seq: i64 = 0;
    let mut rows = Vec::new();
    for _ in 0..SQLITE_MAX_PAGES {
        let sql = format!(
            "SELECT m.sequence AS seq, obr.from_handle AS from_handle, obr.message_id AS message_id, m.to_handle AS to_handle, CAST(strftime('%s', m.created_at) AS INTEGER) * 1000 AS created_at_ms FROM open_bot_requests obr JOIN messages m ON m.id = obr.message_id WHERE m.sequence > {after_seq} AND m.created_at >= '2026-12-26 00:00:00' AND obr.from_handle LIKE 'orca_session_id:%' AND m.to_handle LIKE 'orca_session_id:%' ORDER BY m.sequence ASC LIMIT {SQLITE_PAGE_LIMIT};"
        );
        let args = [
            "-init",
            "/dev/null",
            "-readonly",
            "-cmd",
            ".timeout 1000",
            "-json",
            db_str,
            &sql,
        ];
        let RawCommandOutput::Exited { code: 0, stdout } = run_bounded_command(
            sqlite3_bin,
            &args,
            cmd_timeout_ms,
            SQLITE_STDOUT_CAP,
            deadline,
        ) else {
            return OpenRequestsSnapshot::Unavailable;
        };
        if stdout.iter().all(u8::is_ascii_whitespace) {
            return OpenRequestsSnapshot::Authoritative(rows);
        }
        let Ok(serde_json::Value::Array(arr)) =
            serde_json::from_slice::<serde_json::Value>(&stdout)
        else {
            return OpenRequestsSnapshot::Unavailable;
        };
        for item in &arr {
            let Some(obj) = item.as_object() else {
                return OpenRequestsSnapshot::Unavailable;
            };
            let Some(seq) = obj.get("seq").and_then(|v| v.as_i64()) else {
                return OpenRequestsSnapshot::Unavailable;
            };
            if seq <= after_seq {
                return OpenRequestsSnapshot::Unavailable;
            }
            let Some(from_raw) = obj.get("from_handle").and_then(|v| v.as_str()) else {
                return OpenRequestsSnapshot::Unavailable;
            };
            let Some(msg_id) = obj
                .get("message_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            else {
                return OpenRequestsSnapshot::Unavailable;
            };
            let Some(to_raw) = obj.get("to_handle").and_then(|v| v.as_str()) else {
                return OpenRequestsSnapshot::Unavailable;
            };
            let Some(created_at_ms) = obj
                .get("created_at_ms")
                .and_then(|v| v.as_u64())
                .filter(|&ms| ms > 0)
            else {
                return OpenRequestsSnapshot::Unavailable;
            };
            after_seq = seq;
            let Some(caller_raw) = from_raw.strip_prefix("orca_session_id:") else {
                continue;
            };
            let Some(target_raw) = to_raw.strip_prefix("orca_session_id:") else {
                continue;
            };
            if !is_valid_uuid(caller_raw) || !is_valid_uuid(target_raw) {
                continue;
            }
            let caller = caller_raw.to_ascii_lowercase();
            let target = target_raw.to_ascii_lowercase();
            if caller == target {
                continue;
            }
            rows.push(OpenBotRequest {
                sequence: seq,
                caller_session_id: caller,
                message_id: msg_id.to_string(),
                target_chat_id: target,
                created_at_ms,
            });
        }
        if arr.len() < SQLITE_PAGE_LIMIT {
            return OpenRequestsSnapshot::Authoritative(rows);
        }
    }
    OpenRequestsSnapshot::Unavailable
}

impl OrcaCliRunner {
    pub(crate) fn run_json(
        &self,
        args: &[&str],
        stdout_cap: usize,
        tick_deadline: Instant,
    ) -> RawJsonOutcome {
        match run_bounded_command(
            Path::new(&self.orca_bin),
            args,
            self.cmd_timeout_ms,
            stdout_cap,
            tick_deadline,
        ) {
            RawCommandOutput::DeadlineBeforeSpawn => RawJsonOutcome::NotDispatched {
                code: "runtime_timeout",
                summary: "orca deadline exceeded before spawn".to_string(),
            },
            RawCommandOutput::SpawnFailed(kind) => RawJsonOutcome::NotDispatched {
                code: "runtime_unavailable",
                summary: sanitize_line(&format!("spawn failed: {kind}")),
            },
            RawCommandOutput::TimedOut(detail) => RawJsonOutcome::Ambiguous {
                code: "runtime_timeout",
                summary: format!("orca {detail}"),
            },
            RawCommandOutput::Truncated => RawJsonOutcome::Truncated,
            RawCommandOutput::Signaled => RawJsonOutcome::Ambiguous {
                code: "operation_unknown",
                summary: "cli terminated by signal".to_string(),
            },
            RawCommandOutput::Exited { code, stdout } => {
                let parsed = serde_json::from_slice::<serde_json::Value>(&stdout)
                    .ok()
                    .and_then(|v| v.as_object().cloned());
                match (code, parsed) {
                    (0, Some(o)) if o.get("ok").and_then(|v| v.as_bool()) == Some(true) => {
                        RawJsonOutcome::Ok(o)
                    }
                    (0, _) => RawJsonOutcome::Ambiguous {
                        code: "operation_unknown",
                        summary: "exit 0 without ok:true JSON".to_string(),
                    },
                    (c, Some(o)) if o.get("ok").and_then(|v| v.as_bool()) == Some(false) => {
                        let (code, summary, server_request_id, request_sent) =
                            extract_error_fields(&o, c);
                        RawJsonOutcome::Rejected {
                            code,
                            summary,
                            server_request_id,
                            request_sent,
                        }
                    }
                    (c, _) => RawJsonOutcome::Ambiguous {
                        code: "operation_unknown",
                        summary: format!("exit {c} without JSON"),
                    },
                }
            }
        }
    }
}

fn map_cli_err(
    out: RawJsonOutcome,
) -> Result<serde_json::Map<String, serde_json::Value>, CliCallError> {
    match out {
        RawJsonOutcome::Ok(o) => Ok(o),
        RawJsonOutcome::Truncated => Err(CliCallError {
            code: "stdout_truncated".to_string(),
            summary: "stdout exceeded cap".to_string(),
            truncated: true,
        }),
        RawJsonOutcome::Rejected { code, summary, .. } => Err(CliCallError {
            code: code.unwrap_or_else(|| "cli_rejected".to_string()),
            summary,
            truncated: false,
        }),
        RawJsonOutcome::NotDispatched { code, summary }
        | RawJsonOutcome::Ambiguous { code, summary } => Err(CliCallError {
            code: code.to_string(),
            summary,
            truncated: false,
        }),
    }
}

impl OrcaClient for OrcaCliRunner {
    fn agent_list(&self, deadline: Instant) -> Result<AgentListResult, CliCallError> {
        let obj = map_cli_err(self.run_json(
            &["agent", "list", "--environment", "local", "--json"],
            DEFAULT_STDOUT_CAP,
            deadline,
        ))?;
        parse_agent_list(&obj)
    }

    fn bot_list(&self, deadline: Instant) -> Result<Vec<BotInfo>, CliCallError> {
        let obj = map_cli_err(self.run_json(
            &["bot", "list", "--environment", "local", "--json"],
            DEFAULT_STDOUT_CAP,
            deadline,
        ))?;
        parse_bot_list(&obj)
    }

    fn bot_chats(
        &self,
        bot_name: &str,
        include_all: bool,
        deadline: Instant,
    ) -> Result<BotChatsResult, CliCallError> {
        let (args, cap) = if include_all {
            (
                vec![
                    "bot",
                    "chats",
                    "--bot",
                    bot_name,
                    "--all",
                    "--environment",
                    "local",
                    "--json",
                ],
                BOT_CHATS_ALL_STDOUT_CAP,
            )
        } else {
            (
                vec![
                    "bot",
                    "chats",
                    "--bot",
                    bot_name,
                    "--environment",
                    "local",
                    "--json",
                ],
                DEFAULT_STDOUT_CAP,
            )
        };
        let obj = map_cli_err(self.run_json(&args, cap, deadline))?;
        parse_bot_chats(&obj)
    }

    fn orchestration_send(&self, req: &OrchSendReq<'_>, deadline: Instant) -> SendCallResult {
        let Some(body_path) = req.body_file.to_str() else {
            return SendCallResult::TerminalRejected {
                code: "invalid_path".to_string(),
                summary: "non-UTF8 alert path".to_string(),
            };
        };
        let req_args = [
            "orchestration",
            "send",
            "--environment",
            "local",
            "--from",
            "orca:background-tasks",
            "--to",
            req.recipient,
            "--type",
            "handoff",
            "--priority",
            "high",
            "--subject",
            req.subject,
            "--body-file",
            body_path,
            "--retry-request",
            req.retry_request_id,
            "--json",
        ];
        let out = self.run_json(&req_args, DEFAULT_STDOUT_CAP, deadline);
        parse::decode_orch_send(out)
    }

    fn agent_send(&self, req: &AgentSendReq<'_>, deadline: Instant) -> SendCallResult {
        let mut args = vec!["agent", "send", "--environment", "local"];
        if let Some(rid) = req.retry_request_id {
            args.extend(["--retry-request", rid]);
        }
        args.extend([req.recipient, req.body_text, "--json"]);
        parse::decode_agent_send(self.run_json(&args, DEFAULT_STDOUT_CAP, deadline))
    }

    fn open_bot_requests(
        &self,
        orca_app_support_dir: &Path,
        deadline: Instant,
    ) -> OpenRequestsSnapshot {
        let Some(sqlite3_bin) = find_sqlite3_bin() else {
            return OpenRequestsSnapshot::Unavailable;
        };
        query_open_bot_requests_with_bin(
            &sqlite3_bin,
            &orca_app_support_dir.join("orchestration.db"),
            self.cmd_timeout_ms,
            deadline,
        )
    }
}
