use crate::model::{CollectConfig, ProbeErrorCode, ProviderTab};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum IpcCommand {
    Toggle {
        provider: ProviderTab,
        config: CollectConfig,
    },
    Close,
}
#[derive(Debug, Clone)]
pub struct IpcEndpoints {
    pub sock_path: PathBuf,
    pub lock_path: PathBuf,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToggleDecision {
    Show(ProviderTab),
    Hide,
    SuppressSameItemReopen,
}
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const IO_FAILURE: ProbeErrorCode = ProbeErrorCode::SubprocessFailed;
const IO_WAIT: Duration = Duration::from_millis(300);
fn euid() -> u32 {
    // SAFETY: geteuid has no arguments or preconditions.
    unsafe { libc::geteuid() }
}
fn private_dir(dir: &Path, uid: u32) -> Result<PathBuf, ProbeErrorCode> {
    if !dir.is_absolute() || uid != euid() {
        return Err(IO_FAILURE);
    }
    DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(dir)
        .map_err(|_| IO_FAILURE)?;
    let meta = fs::symlink_metadata(dir).map_err(|_| IO_FAILURE)?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o022 != 0 {
        return Err(IO_FAILURE);
    }
    dir.canonicalize().map_err(|_| IO_FAILURE)
}

pub fn resolve_ipc_endpoints(runtime_dir: &Path, uid: u32) -> Result<IpcEndpoints, ProbeErrorCode> {
    let dir = private_dir(runtime_dir, uid)?;
    let mut sock_path = dir.join("popover-v1.sock");
    if sock_path.as_os_str().len() > 96 {
        let hash = crate::model::fnv1a64(dir.as_os_str().as_encoded_bytes());
        let short = PathBuf::from(format!("/tmp/orca-qb-{uid}"));
        private_dir(&short, uid)?;
        if fs::metadata(&short).map_err(|_| IO_FAILURE)?.mode() & 0o077 != 0 {
            return Err(IO_FAILURE);
        }
        sock_path = short.join(format!("qb-{hash:016x}.sock"));
    }
    Ok(IpcEndpoints {
        sock_path,
        lock_path: dir.join("popover-v1.lock"),
    })
}

pub fn decide_toggle_action(
    visible: bool,
    current_tab: ProviderTab,
    last_auto_hide: Option<(i64, ProviderTab)>,
    incoming_tab: ProviderTab,
    now_ms: i64,
) -> ToggleDecision {
    if visible && current_tab == incoming_tab {
        return ToggleDecision::Hide;
    }
    if !visible
        && last_auto_hide
            .is_some_and(|(time, tab)| tab == incoming_tab && now_ms.saturating_sub(time) < 300)
    {
        return ToggleDecision::SuppressSameItemReopen;
    }
    ToggleDecision::Show(incoming_tab)
}

/// When the request is the Antigravity item itself, Models is the same window.
pub fn toggle_identity(entry: ProviderTab, incoming: ProviderTab) -> ProviderTab {
    if incoming == ProviderTab::Antigravity && entry == ProviderTab::Models {
        ProviderTab::Antigravity
    } else {
        entry
    }
}

/// Model-only users have no quota body, so opening their Antigravity item lands on Models.
pub fn normalize_toggle_target(incoming: ProviderTab, cfg: &CollectConfig) -> ProviderTab {
    if incoming == ProviderTab::Antigravity && !cfg.enable_agy && cfg.enable_agy_model {
        ProviderTab::Models
    } else {
        incoming
    }
}

/// Single entry for status-bar/command toggles. Identity and debounce use the raw
/// provider; only an actual open/switch is remapped to its landing entry.
pub fn decide_entry_toggle(
    visible: bool,
    current_entry: ProviderTab,
    last_auto_hide: Option<(i64, ProviderTab)>,
    provider: ProviderTab,
    cfg: &CollectConfig,
    now_ms: i64,
) -> ToggleDecision {
    let current = toggle_identity(current_entry, provider);
    let auto_hide = last_auto_hide.map(|(t, p)| (t, toggle_identity(p, provider)));
    match decide_toggle_action(visible, current, auto_hide, provider, now_ms) {
        ToggleDecision::Show(raw) => ToggleDecision::Show(normalize_toggle_target(raw, cfg)),
        other => other,
    }
}

/// Only the lock holder owns and removes this socket. Closing a losing process must
/// never unlink the winner's endpoint, even when several callers race on startup.
pub struct Daemon {
    listener: UnixListener,
    socket: PathBuf,
    _lock: File,
}
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket);
    }
}
impl Daemon {
    pub fn bind(dir: &Path) -> Result<Option<Self>, ProbeErrorCode> {
        let ep = resolve_ipc_endpoints(dir, euid())?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(ep.lock_path)
            .map_err(|_| IO_FAILURE)?;
        let meta = lock.metadata().map_err(|_| IO_FAILURE)?;
        if !meta.is_file() || meta.nlink() != 1 || meta.uid() != euid() || meta.mode() & 0o077 != 0
        {
            return Err(IO_FAILURE);
        }
        // SAFETY: the live File keeps this descriptor and its advisory lock alive.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return if io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock {
                Ok(None)
            } else {
                Err(IO_FAILURE)
            };
        }
        if let Ok(m) = fs::symlink_metadata(&ep.sock_path) {
            if !m.file_type().is_socket() || m.uid() != euid() {
                return Err(IO_FAILURE);
            }
            fs::remove_file(&ep.sock_path).map_err(|_| IO_FAILURE)?;
        }
        let listener = UnixListener::bind(&ep.sock_path).map_err(|_| IO_FAILURE)?;
        let daemon = Self {
            listener,
            socket: ep.sock_path,
            _lock: lock,
        };
        fs::set_permissions(&daemon.socket, fs::Permissions::from_mode(0o600))
            .map_err(|_| IO_FAILURE)?;
        daemon
            .listener
            .set_nonblocking(true)
            .map_err(|_| IO_FAILURE)?;
        Ok(Some(daemon))
    }

    pub fn receive(&self) -> io::Result<Option<IpcCommand>> {
        let (mut stream, _) = match self.listener.accept() {
            Ok(conn) => conn,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            Err(e) => return Err(e),
        };
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(IO_WAIT))?;
        stream.set_write_timeout(Some(IO_WAIT))?;
        let mut bytes = Vec::new();
        (&mut stream).take(4097).read_to_end(&mut bytes)?;
        if bytes.len() > 4096 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let cmd = serde_json::from_slice(&bytes).map_err(|_| io::ErrorKind::InvalidData)?;
        let _ = stream.write_all(b"1");
        Ok(Some(cmd))
    }
}
fn connect(path: &Path) -> Result<Option<UnixStream>, ProbeErrorCode> {
    match UnixStream::connect(path) {
        Ok(stream) => Ok(Some(stream)),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(None)
        }
        Err(_) => Err(IO_FAILURE),
    }
}

fn send(mut stream: UnixStream, cmd: IpcCommand) -> Result<(), ProbeErrorCode> {
    stream
        .set_write_timeout(Some(IO_WAIT))
        .map_err(|_| IO_FAILURE)?;
    stream
        .set_read_timeout(Some(Duration::from_millis(1250)))
        .map_err(|_| IO_FAILURE)?;
    serde_json::to_writer(&mut stream, &cmd).map_err(|_| IO_FAILURE)?;
    stream
        .shutdown(std::net::Shutdown::Write)
        .map_err(|_| IO_FAILURE)?;
    let mut ack = [0];
    stream.read_exact(&mut ack).map_err(|_| IO_FAILURE)?;
    if ack != *b"1" {
        return Err(IO_FAILURE);
    }
    Ok(())
}
fn request_toggle<F: FnOnce() -> Result<(), ProbeErrorCode>>(
    dir: &Path,
    provider: ProviderTab,
    config: &CollectConfig,
    start: F,
) -> Result<(), ProbeErrorCode> {
    let ep = resolve_ipc_endpoints(dir, euid())?;
    let stream = match connect(&ep.sock_path)? {
        Some(s) => s,
        None => {
            let deadline = Instant::now() + Duration::from_secs(2);
            start()?;
            loop {
                if let Some(s) = connect(&ep.sock_path)? {
                    break s;
                }
                if Instant::now() >= deadline {
                    return Err(ProbeErrorCode::DeadlineExceeded);
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    };
    // No retry beyond this point: even if the ack is lost the Toggle may already have run.
    send(
        stream,
        IpcCommand::Toggle {
            provider,
            config: config.clone(),
        },
    )
}

pub fn popover_open_client(
    dir: &Path,
    provider: ProviderTab,
    config: &CollectConfig,
) -> Result<(), ProbeErrorCode> {
    request_toggle(dir, provider, config, || {
        Command::new(std::env::current_exe().map_err(|_| IO_FAILURE)?)
            .arg("popover-daemon")
            .arg("--runtime-dir")
            .arg(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|_| IO_FAILURE)
    })
}
pub fn popover_close_client(dir: &Path) -> Result<(), ProbeErrorCode> {
    if !dir.try_exists().map_err(|_| IO_FAILURE)? {
        return Ok(());
    }
    let ep = resolve_ipc_endpoints(dir, euid())?;
    if let Some(s) = connect(&ep.sock_path)? {
        send(s, IpcCommand::Close)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc, Barrier,
        atomic::{AtomicUsize, Ordering},
    };
    #[test]
    fn session_toggle_roundtrips_and_is_independent_of_quota_tabs() {
        use ProviderTab::{Codex, Session};
        let packet = serde_json::to_vec(&IpcCommand::Toggle {
            provider: Session,
            config: CollectConfig::default(),
        })
        .unwrap();
        let IpcCommand::Toggle { provider, config } = serde_json::from_slice(&packet).unwrap()
        else {
            panic!("expected session toggle")
        };
        assert_eq!(provider, Session);
        assert!(config.enable_session);
        assert_eq!(
            decide_toggle_action(true, Codex, None, provider, 10),
            ToggleDecision::Show(Session)
        );
        assert_eq!(
            decide_toggle_action(true, Session, None, provider, 10),
            ToggleDecision::Hide
        );
        assert_eq!(
            decide_toggle_action(false, Session, Some((9, Session)), Codex, 10),
            ToggleDecision::Show(Codex)
        );
    }
    #[test]
    fn e2b_toggle_roundtrips_and_is_independent() {
        use ProviderTab::{Codex, E2b};
        let packet = serde_json::to_vec(&IpcCommand::Toggle {
            provider: E2b,
            config: CollectConfig::default(),
        })
        .unwrap();
        let IpcCommand::Toggle { provider, config } = serde_json::from_slice(&packet).unwrap()
        else {
            panic!("expected e2b toggle")
        };
        assert_eq!(provider, E2b);
        assert!(config.enable_e2b);
        assert_eq!(
            decide_toggle_action(true, Codex, None, provider, 10),
            ToggleDecision::Show(E2b)
        );
        assert_eq!(
            decide_toggle_action(true, E2b, None, provider, 10),
            ToggleDecision::Hide
        );
    }
    #[test]
    fn concurrent_first_clicks_start_one_daemon_and_send_once_each() {
        let dir =
            std::env::temp_dir().join(format!("qb-{}-{}", std::process::id(), "ipc".repeat(40)));
        let e = resolve_ipc_endpoints(&dir, euid()).unwrap();
        drop(UnixListener::bind(&e.sock_path).unwrap());
        let ready = Arc::new(Barrier::new(2));
        let winners = AtomicUsize::new(0);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            for _ in 0..2 {
                let (ready, tx, dir, winners) = (ready.clone(), tx.clone(), &dir, &winners);
                scope.spawn(move || {
                    request_toggle(dir, ProviderTab::Codex, &CollectConfig::default(), || {
                        ready.wait();
                        if let Some(server) = Daemon::bind(dir)? {
                            winners.fetch_add(1, Ordering::SeqCst);
                            tx.send(server).unwrap();
                        }
                        Ok(())
                    })
                    .unwrap();
                });
            }
            let server = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            let mut visible = false;
            let until = Instant::now() + Duration::from_secs(3);
            for expected in [true, false, true] {
                if !expected {
                    assert!(visible);
                }
                loop {
                    if let Some(IpcCommand::Toggle { provider, .. }) = server.receive().unwrap() {
                        visible = matches!(
                            decide_toggle_action(visible, ProviderTab::Codex, None, provider, 0),
                            ToggleDecision::Show(_)
                        );
                        assert_eq!(visible, expected);
                        break;
                    }
                    assert!(Instant::now() < until);
                    std::thread::sleep(Duration::from_millis(2));
                }
                if !expected {
                    let dir = &dir;
                    scope.spawn(move || {
                        popover_open_client(dir, ProviderTab::Codex, &CollectConfig::default())
                            .unwrap()
                    });
                }
            }
            assert_eq!(winners.load(Ordering::SeqCst), 1);
            assert!(server.receive().unwrap().is_none());
        });
        assert!(popover_close_client(&dir).is_ok());
        fs::remove_dir_all(dir).unwrap();
    }
}
