//! Native process inspector & launchd lifecycle tests (T11, T12).

use orca_bot_watchdog::launchd::{
    LaunchctlOutput, LaunchctlRunner, LaunchdConfig, launchd_install, launchd_status,
    launchd_uninstall,
};
use orca_bot_watchdog::model::ObservationStatus;
use orca_bot_watchdog::proc_inspect::{ProcessInspector, SystemProcessInspector};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_home(tag: &str) -> PathBuf {
    let base = fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
    let dir = base.join(format!(
        "obw-plat-{tag}-{}-{}",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join(".codex/sessions")).unwrap();
    dir
}

#[test]
fn t11_real_system_process_inspector_self_test() {
    let home = temp_home("t11");
    let codex_dir = home.join(".codex/sessions");
    let (rw, ro) = (
        codex_dir.join("rollout-live.jsonl"),
        codex_dir.join("rollout-ro.jsonl"),
    );
    fs::write(&rw, "{}\n").unwrap();
    fs::write(&ro, "{}\n").unwrap();
    let sid = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
    let py = format!(
        "import time\na=open({:?},'r+')\nb=open({:?},'r')\nt=time.monotonic()\nx=0\nwhile time.monotonic()-t<0.25: x+=1\ntime.sleep(1.5)\n",
        rw.to_string_lossy(),
        ro.to_string_lossy()
    );
    let mut child = std::process::Command::new("python3")
        .arg("-c")
        .arg(&py)
        .env("ORCA_AGENT_SESSION_ID", sid)
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(400));
    let snap = SystemProcessInspector.collect_snapshot(
        &[sid.to_string()],
        &codex_dir,
        &home.join(".cache"),
        1_000,
    );
    let _ = child.kill();
    let _ = child.wait();

    let s = snap.get(sid).unwrap();
    assert_eq!(s.status, ObservationStatus::Complete);
    let leaf = s.leaf_procs.iter().find(|p| p.pid == child.id()).unwrap();
    assert!(leaf.cpu_total_ns >= 10_000_000 && leaf.start_time_us > 0);
    assert!(
        s.writable_files
            .iter()
            .any(|f| f.path.ends_with("rollout-live.jsonl"))
    );
    assert!(
        !s.writable_files
            .iter()
            .any(|f| f.path.ends_with("rollout-ro.jsonl"))
    );
    let _ = fs::remove_dir_all(&home);
}

#[derive(Default)]
struct MockLaunchctl {
    loaded: Mutex<bool>,
    bootout_n: Mutex<u32>,
}

impl LaunchctlRunner for MockLaunchctl {
    fn bootout(&self, _: u32, _: &str) -> Result<LaunchctlOutput, String> {
        *self.bootout_n.lock().unwrap() += 1;
        *self.loaded.lock().unwrap() = false;
        Ok(LaunchctlOutput {
            status_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        })
    }
    fn bootstrap(&self, _: u32, _: &Path) -> Result<LaunchctlOutput, String> {
        *self.loaded.lock().unwrap() = true;
        Ok(LaunchctlOutput {
            status_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        })
    }
    fn print_loaded(&self, _: u32, _: &str) -> Result<bool, String> {
        Ok(*self.loaded.lock().unwrap())
    }
}

#[test]
fn t12_launchd_lifecycle_xml_escape_and_unmanaged_protection() {
    let home = temp_home("t12");
    fs::create_dir_all(home.join("Library/LaunchAgents")).unwrap();
    fs::create_dir_all(home.join("Library/Logs")).unwrap();
    let plist = home.join("Library/LaunchAgents/com.cmochance.orca-bot-watchdog.plist");
    let cfg = LaunchdConfig {
        label: "com.cmochance.orca-bot-watchdog".to_string(),
        interval_secs: 60,
        bin_path: home.join("bin/orca-bot-watchdog&test"),
        plist_path: plist.clone(),
        log_path: home.join("Library/Logs/orca-bot-watchdog.log"),
        home_dir: home.clone(),
        config_path: home.join(".config/orca-bot-watchdog/config.local.json"),
        explicit_config_path: false,
        state_dir: home.join(".local/state/orca-bot-watchdog"),
        explicit_state_dir: false,
        relay_state_dir: home.join(".local/state/orca-bot-relay"),
        explicit_relay_state_dir: false,
        explicit_interval: false,
        orca_bin: None,
    };
    let ctl = MockLaunchctl::default();

    fs::write(
        &plist,
        "<plist><dict><key>Label</key><string>foreign</string></dict></plist>",
    )
    .unwrap();
    assert_eq!(
        launchd_install(&cfg, false, &ctl).error_code.as_deref(),
        Some("unmanaged_plist_conflict")
    );
    assert!(!launchd_uninstall(&cfg, false, &ctl).ok);
    assert_eq!(*ctl.bootout_n.lock().unwrap(), 0);
    fs::remove_file(&plist).unwrap();

    let dry = launchd_install(&cfg, true, &ctl);
    let xml = dry.plist_xml.as_deref().unwrap();
    assert!(
        dry.ok
            && xml.contains("<key>StartInterval</key>\n  <integer>60</integer>")
            && !xml.contains("KeepAlive")
    );
    assert!(
        xml.contains("<key>ORCA_BOT_WATCHDOG_MANAGED</key>\n    <string>1</string>")
            && xml.contains("orca-bot-watchdog&amp;test")
    );
    assert!(!plist.exists());

    assert!(launchd_install(&cfg, false, &ctl).installed);
    let st = launchd_status(&cfg, &ctl);
    assert!(st.ok && st.installed && st.loaded);
    assert!(launchd_uninstall(&cfg, false, &ctl).ok && !plist.exists());
    let _ = fs::remove_dir_all(&home);
}
