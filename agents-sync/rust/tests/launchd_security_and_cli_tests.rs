#![cfg(unix)]

use agents_sync_probe::config::ProbeRequest;
use agents_sync_probe::launchd::{
    DEFAULT_LAUNCHD_LABEL, LaunchctlOutput, LaunchctlRunner, LaunchdConfig,
    compute_watch_paths_and_hash, escape_xml_strict, launchd_install, launchd_status,
    launchd_uninstall, render_launchd_plist, validate_launchd_label, verify_launchd_parent_dir,
};
use agents_sync_probe::orca_send::{CuratorSender, SendOutcome, SendRequest};
use agents_sync_probe::run_loop::{RunOptions, RunPolicy, execute_run_loop};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct LaunchdEnv {
    root: PathBuf,
    home: PathBuf,
    state: PathBuf,
    config_path: PathBuf,
    bin_path: PathBuf,
}

impl LaunchdEnv {
    fn new(tag: &str) -> Self {
        let base = fs::canonicalize(std::env::temp_dir()).expect("canonicalize tmp");
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = base.join(format!("as-ld-{tag}-{}-{n}", std::process::id()));
        let home = root.join("home");
        let state = root.join("state");
        let config_path = home.join(".config/agents-sync/config.local.json");
        let bin_path = root.join("agents-sync-probe");
        fs::create_dir_all(home.join("Library")).expect("mkdir Library");
        fs::set_permissions(home.join("Library"), fs::Permissions::from_mode(0o755))
            .expect("chmod Library 755");
        fs::write(&bin_path, "#!/bin/sh\n").expect("write dummy bin");
        fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o755)).expect("chmod bin");
        Self {
            root,
            home,
            state,
            config_path,
            bin_path,
        }
    }

    fn cfg(&self) -> LaunchdConfig {
        LaunchdConfig {
            label: DEFAULT_LAUNCHD_LABEL.to_string(),
            bin_path: self.bin_path.clone(),
            plist_path: self.home.join(format!(
                "Library/LaunchAgents/{DEFAULT_LAUNCHD_LABEL}.plist"
            )),
            log_path: self.home.join("Library/Logs/agents-sync.log"),
            home_dir: self.home.clone(),
            explicit_home_dir: false,
            config_path: self.config_path.clone(),
            explicit_config_path: false,
            state_dir: self.state.clone(),
            explicit_state_dir: false,
            orca_bin: None,
            curator_recipient: None,
        }
    }
}

impl Drop for LaunchdEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[derive(Default)]
struct MockLaunchctl {
    calls: Mutex<Vec<String>>,
    bootout_result: Mutex<Option<LaunchctlOutput>>,
    bootstrap_result: Mutex<Option<LaunchctlOutput>>,
    loaded: Mutex<bool>,
}

impl LaunchctlRunner for MockLaunchctl {
    fn bootout(&self, uid: u32, label: &str) -> Result<LaunchctlOutput, String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("bootout:gui/{uid}/{label}"));
        if let Some(out) = self.bootout_result.lock().unwrap().clone() {
            return Ok(out);
        }
        Ok(LaunchctlOutput {
            status_code: Some(3),
            stdout: String::new(),
            stderr: "No such process".to_string(),
        })
    }

    fn bootstrap(&self, uid: u32, plist_path: &Path) -> Result<LaunchctlOutput, String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("bootstrap:gui/{uid}:{}", plist_path.display()));
        if let Some(out) = self.bootstrap_result.lock().unwrap().clone() {
            return Ok(out);
        }
        *self.loaded.lock().unwrap() = true;
        Ok(LaunchctlOutput {
            status_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        })
    }

    fn print_loaded(&self, _uid: u32, _label: &str) -> Result<bool, String> {
        Ok(*self.loaded.lock().unwrap())
    }
}

#[derive(Default)]
struct NoopSender;
impl CuratorSender for NoopSender {
    fn send(&self, _req: &SendRequest<'_>) -> SendOutcome {
        SendOutcome::Delivered { message_id: None }
    }
}

#[test]
fn label_and_xml_validation_reject_traversal_and_control_chars() {
    assert!(validate_launchd_label("com.cmochance.agents-sync").is_ok());
    assert!(validate_launchd_label("a.b-c.1").is_ok());
    for bad in [
        "",
        "..",
        "a..b",
        "com/evil",
        "com evil",
        "com\nline",
        &"a".repeat(129),
    ] {
        assert!(validate_launchd_label(bad).is_err(), "must reject {bad:?}");
    }

    assert_eq!(
        escape_xml_strict(r#"a&b<c>d"e'f"#).unwrap(),
        "a&amp;b&lt;c&gt;d&quot;e&apos;f"
    );
    assert!(escape_xml_strict("ok\t\n\r").is_ok());
    assert!(escape_xml_strict("bad\x00char").is_err());
    assert!(escape_xml_strict("bad\x07bell").is_err());
}

#[test]
fn plist_render_preserves_explicit_args_watch_paths_and_detects_stale_hash() {
    let env = LaunchdEnv::new("render");
    fs::create_dir_all(env.home.join(".agents")).unwrap();
    fs::write(env.home.join(".agents/AGENTS.md"), "V1\n").unwrap();
    let repo = env.root.join("repo-x&y");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("AGENTS.md"), "R1\n").unwrap();

    let custom_cfg = env.root.join("my-config.json");
    fs::write(
        &custom_cfg,
        serde_json::json!({
            "global_group": {
                "enabled": true,
                "targets": ["~/.agents/AGENTS.md"]
            },
            "repos": [{
                "id": "xy",
                "repo_path": repo.to_string_lossy(),
                "enabled": true
            }]
        })
        .to_string(),
    )
    .unwrap();

    let mut cfg = env.cfg();
    cfg.config_path = custom_cfg.clone();
    cfg.explicit_config_path = true;
    cfg.explicit_state_dir = true;

    let req = ProbeRequest {
        state_dir: cfg.state_dir.to_string_lossy().to_string(),
        config_path: cfg.config_path.to_string_lossy().to_string(),
        explicit_config_path: true,
        home_dir: cfg.home_dir.to_string_lossy().to_string(),
        orca_bin: "/nonexistent/orca".to_string(),
        curator_recipient: "bot:curator".to_string(),
        enabled: true,
        max_dispatches_per_run: 1,
        exclude_unit_ids: Vec::new(),
        manual_covered_fingerprints: Vec::new(),
    };
    let (watch_paths, watch_hash) =
        compute_watch_paths_and_hash(&req, &cfg.home_dir, &cfg.state_dir).expect("watch");
    assert!(
        !env.state.exists(),
        "compute_watch_paths_and_hash must be strictly read-only"
    );
    assert!(
        watch_paths
            .iter()
            .any(|p| p == &custom_cfg.to_string_lossy())
    );
    assert!(watch_paths.iter().any(|p| p == &repo.to_string_lossy()));

    let xml = render_launchd_plist(&cfg, &watch_paths, &watch_hash).expect("render");
    assert!(xml.contains("<key>Label</key>"));
    assert!(xml.contains("<string>com.cmochance.agents-sync</string>"));
    assert!(xml.contains("<key>ThrottleInterval</key>\n  <integer>5</integer>"));
    assert!(xml.contains("<key>StartInterval</key>\n  <integer>120</integer>"));
    assert!(xml.contains("<key>RunAtLoad</key>\n  <true/>"));
    assert!(xml.contains("<string>--config</string>"));
    assert!(xml.contains("<string>--state-dir</string>"));
    assert!(xml.contains("<key>AGENTS_SYNC_WATCH_HASH</key>"));
    assert!(
        xml.contains("repo-x&amp;y"),
        "XML must escape & in repo path"
    );

    // Mutate config to add another global target -> run loop detects watchPathsStale = true!
    fs::write(
        &custom_cfg,
        serde_json::json!({
            "global_group": {
                "enabled": true,
                "targets": ["~/.agents/AGENTS.md", "~/.codex/AGENTS.md"]
            },
            "repos": [{
                "id": "xy",
                "repo_path": repo.to_string_lossy(),
                "enabled": true
            }]
        })
        .to_string(),
    )
    .unwrap();
    let run_sum = execute_run_loop(
        &req,
        &RunOptions {
            startup: true,
            watch_hash_env: Some(watch_hash),
            ..Default::default()
        },
        &RunPolicy::default(),
        &NoopSender,
    );
    assert!(run_sum.ok, "{run_sum:?}");
    assert!(
        run_sum.watch_paths_stale,
        "adding a target must mark watchPathsStale=true"
    );
}

#[test]
fn r2_high3_layered_ownership_zero_chmod_unmanaged_conflict_symlink_log_and_dry_run_readonly() {
    let env = LaunchdEnv::new("sec-install");
    let cfg = env.cfg();
    let runner = MockLaunchctl::default();

    // 1. dry-run and status must have ZERO side effects (no state_dir, no LaunchAgents dir, no launchctl calls)
    let dry = launchd_install(&cfg, true, &runner);
    assert!(dry.ok, "dry-run must succeed: {dry:?}");
    assert!(dry.dry_run);
    assert!(
        dry.plist_xml
            .as_deref()
            .unwrap_or("")
            .contains("StartInterval")
    );
    assert!(!env.state.exists(), "dry-run must not create state_dir");
    assert!(
        !env.home.join("Library/LaunchAgents").exists(),
        "dry-run must not create LaunchAgents"
    );
    assert!(runner.calls.lock().unwrap().is_empty());

    let st0 = launchd_status(&cfg, &runner);
    assert!(st0.ok, "status must succeed: {st0:?}");
    assert!(!st0.installed);
    assert!(!env.state.exists(), "status must not create state_dir");

    // 2. Real install creates missing LaunchAgents & Logs with 0o755 and NEVER chmods ~/Library to 0o700!
    let inst = launchd_install(&cfg, false, &runner);
    assert!(inst.ok, "install must succeed: {inst:?}");
    assert!(cfg.plist_path.exists());
    assert_eq!(
        fs::metadata(&cfg.plist_path).unwrap().permissions().mode() & 0o777,
        0o644
    );
    assert_eq!(
        fs::metadata(env.home.join("Library"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "~/Library mode MUST NOT be changed to 0700"
    );
    assert_eq!(
        fs::metadata(env.home.join("Library/LaunchAgents"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "~/Library/LaunchAgents mode MUST stay 0755"
    );
    assert_eq!(
        fs::metadata(env.home.join("Library/Logs"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "~/Library/Logs mode MUST stay 0755"
    );

    // 3. Explicit --plist-path inside user-owned directory succeeds;
    //    real non-symlink root-owned /usr fails owner_mismatch; symlink parent fails symlink_or_not_dir!
    let custom_dir = env.root.join("custom-plists");
    fs::create_dir_all(&custom_dir).unwrap();
    let custom_plist = custom_dir.join("custom.plist");
    assert!(verify_launchd_parent_dir(&custom_plist, &env.home, false).is_ok());

    let sym_parent = env.root.join("sym-parent");
    symlink(&custom_dir, &sym_parent).unwrap();
    assert!(
        matches!(
            verify_launchd_parent_dir(&sym_parent.join("a.plist"), &env.home, false),
            Err(("symlink_or_not_dir", _))
        ),
        "symlink parent dir must fail symlink_or_not_dir"
    );

    // Unless tests run as root (uid 0), /usr is a real non-symlink dir owned by uid 0 != euid -> must reject!
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        let usr_res = verify_launchd_parent_dir(
            Path::new("/usr/com.cmochance.agents-sync.plist"),
            &env.home,
            false,
        );
        assert!(
            matches!(usr_res, Err(("owner_mismatch", _))),
            "explicit --plist-path in root-owned /usr must fail owner_mismatch, got {:?}",
            usr_res.err()
        );
    }

    // 4. Symlink log file rejected!
    let evil_log = env.root.join("evil.log");
    fs::write(&evil_log, "keep\n").unwrap();
    symlink(&evil_log, &cfg.log_path).unwrap();
    let r_symlog = launchd_install(&cfg, false, &runner);
    assert!(!r_symlog.ok);
    assert_eq!(r_symlog.error_code.as_deref(), Some("symlink_leaf"));
    fs::remove_file(&cfg.log_path).unwrap();

    // 5. Unmanaged plist conflict rejected on BOTH install AND uninstall!
    fs::write(
        &cfg.plist_path,
        "<?xml version=\"1.0\"?><plist><dict><key>Label</key><string>other.app</string></dict></plist>",
    )
    .unwrap();
    let r_unm_inst = launchd_install(&cfg, false, &runner);
    assert!(!r_unm_inst.ok);
    assert_eq!(
        r_unm_inst.error_code.as_deref(),
        Some("unmanaged_plist_conflict")
    );
    assert!(
        fs::read_to_string(&cfg.plist_path)
            .unwrap()
            .contains("other.app"),
        "unmanaged plist must NOT be overwritten"
    );
    let r_unm_uninst = launchd_uninstall(&cfg, false, &runner);
    assert!(!r_unm_uninst.ok);
    assert_eq!(
        r_unm_uninst.error_code.as_deref(),
        Some("unmanaged_plist_conflict")
    );
    assert!(
        cfg.plist_path.exists(),
        "unmanaged plist must NOT be deleted"
    );

    // 6. Managed plist: bootout non-ESRCH aborts before overwrite; bootstrap failure rolls back previous plist!
    fs::remove_file(&cfg.plist_path).unwrap();
    assert!(launchd_install(&cfg, false, &runner).ok);
    let prev_xml = fs::read_to_string(&cfg.plist_path).unwrap();
    assert!(launchd_status(&cfg, &runner).installed);

    *runner.bootout_result.lock().unwrap() = Some(LaunchctlOutput {
        status_code: Some(1),
        stdout: String::new(),
        stderr: "Operation not permitted".to_string(),
    });
    let r_bo_fail = launchd_install(&cfg, false, &runner);
    assert!(!r_bo_fail.ok);
    assert_eq!(
        r_bo_fail.error_code.as_deref(),
        Some("launchctl_bootout_failed")
    );
    *runner.bootout_result.lock().unwrap() = None;

    *runner.bootstrap_result.lock().unwrap() = Some(LaunchctlOutput {
        status_code: Some(5),
        stdout: String::new(),
        stderr: "Input/output error".to_string(),
    });
    let r_bs_fail = launchd_install(&cfg, false, &runner);
    assert!(!r_bs_fail.ok);
    assert_eq!(
        r_bs_fail.error_code.as_deref(),
        Some("launchctl_bootstrap_failed")
    );
    assert_eq!(
        fs::read_to_string(&cfg.plist_path).unwrap(),
        prev_xml,
        "bootstrap failure must roll back to previous managed plist"
    );
    *runner.bootstrap_result.lock().unwrap() = None;

    // 7. Managed plist uninstall succeeds cleanly
    let r_uninst = launchd_uninstall(&cfg, false, &runner);
    assert!(r_uninst.ok, "managed uninstall must succeed: {r_uninst:?}");
    assert!(!cfg.plist_path.exists());
}

#[test]
fn cli_binary_run_and_launchd_dry_run_status_e2e() {
    let env = LaunchdEnv::new("cli-e2e");
    fs::create_dir_all(env.home.join(".agents")).unwrap();
    fs::write(env.home.join(".agents/AGENTS.md"), "CLI_V1\n").unwrap();

    let bin = env!("CARGO_BIN_EXE_agents-sync-probe");

    // 1. `launchd install --dry-run --json`
    let dry_out = Command::new(bin)
        .args([
            "launchd",
            "install",
            "--dry-run",
            "--json",
            "--home-dir",
            &env.home.to_string_lossy(),
            "--state-dir",
            &env.state.to_string_lossy(),
        ])
        .output()
        .expect("run launchd dry-run");
    assert!(dry_out.status.success(), "{dry_out:?}");
    let dry_json: serde_json::Value = serde_json::from_slice(&dry_out.stdout).expect("json");
    assert_eq!(dry_json["ok"], true);
    assert_eq!(dry_json["dryRun"], true);
    assert!(!env.state.exists());

    // 2. `launchd status --json`
    let st_out = Command::new(bin)
        .args([
            "launchd",
            "status",
            "--json",
            "--home-dir",
            &env.home.to_string_lossy(),
            "--state-dir",
            &env.state.to_string_lossy(),
        ])
        .output()
        .expect("run launchd status");
    assert!(st_out.status.success(), "{st_out:?}");
    let st_json: serde_json::Value = serde_json::from_slice(&st_out.stdout).expect("json");
    assert_eq!(st_json["ok"], true);
    assert_eq!(st_json["installed"], false);
    assert!(!env.state.exists());

    // 3. `run --startup --json`
    let run_out = Command::new(bin)
        .args([
            "run",
            "--startup",
            "--json",
            "--home-dir",
            &env.home.to_string_lossy(),
            "--state-dir",
            &env.state.to_string_lossy(),
        ])
        .output()
        .expect("run startup");
    assert!(run_out.status.success(), "{run_out:?}");
    let run_json: serde_json::Value = serde_json::from_slice(&run_out.stdout).expect("json");
    assert_eq!(run_json["ok"], true);
    assert_eq!(run_json["dispatchedCount"], 0);
    assert!(env.state.join("globals/agents.json").exists());
}

fn extract_xml_array_strings(xml: &str, key: &str) -> Vec<String> {
    let marker = format!("<key>{key}</key>");
    let Some(pos) = xml.find(&marker) else {
        return Vec::new();
    };
    let rest = &xml[pos + marker.len()..];
    let Some(arr_start) = rest.find("<array>") else {
        return Vec::new();
    };
    let arr_body = &rest[arr_start + "<array>".len()..];
    let Some(arr_end) = arr_body.find("</array>") else {
        return Vec::new();
    };
    let mut slice = &arr_body[..arr_end];
    let mut out = Vec::new();
    while let Some(s) = slice.find("<string>") {
        let after = &slice[s + "<string>".len()..];
        let Some(e) = after.find("</string>") else {
            break;
        };
        let val = after[..e]
            .replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'");
        out.push(val);
        slice = &after[e + "</string>".len()..];
    }
    out
}

fn extract_xml_env_var(xml: &str, key: &str) -> Option<String> {
    let marker = format!("<key>{key}</key>");
    let pos = xml.find(&marker)?;
    let after = xml[pos + marker.len()..].trim_start();
    let rest = after.strip_prefix("<string>")?;
    let end = rest.find("</string>")?;
    Some(rest[..end].to_string())
}

#[derive(Default)]
struct CaptureSender {
    calls: Mutex<Vec<(String, String, String)>>,
}

impl CuratorSender for CaptureSender {
    fn send(&self, req: &SendRequest<'_>) -> SendOutcome {
        self.calls.lock().unwrap().push((
            req.orca_bin.to_string(),
            req.recipient.to_string(),
            req.handoff_id.to_string(),
        ));
        SendOutcome::Delivered {
            message_id: Some(format!("chat-{}", req.handoff_id)),
        }
    }
}

#[test]
fn f1_custom_bin_managed_plist_lifecycle_and_negative_conflicts() {
    let env = LaunchdEnv::new("f1-custom-bin");
    let custom_bin = env.root.join("custom-bin/my-rules-sync");
    fs::create_dir_all(custom_bin.parent().unwrap()).unwrap();
    fs::write(&custom_bin, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&custom_bin, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        !custom_bin.to_string_lossy().contains("agents-sync-probe"),
        "fixture path must not accidentally contain agents-sync-probe"
    );

    let mut cfg = env.cfg();
    cfg.bin_path = custom_bin;
    let runner = MockLaunchctl::default();

    // 1. Positive: install -> status -> reinstall overwrite -> uninstall all succeed with custom --bin
    let r_inst = launchd_install(&cfg, false, &runner);
    assert!(r_inst.ok, "custom bin install must succeed: {r_inst:?}");
    let disk_xml = fs::read_to_string(&cfg.plist_path).expect("read installed plist");
    assert!(
        !disk_xml.contains("agents-sync-probe"),
        "generated plist must not contain agents-sync-probe: {disk_xml}"
    );
    assert!(disk_xml.contains("<key>AGENTS_SYNC_WATCH_HASH</key>"));

    let r_st = launchd_status(&cfg, &runner);
    assert!(
        r_st.ok,
        "status must recognize custom-bin managed plist: {r_st:?}"
    );
    assert!(r_st.installed);

    let r_reinst = launchd_install(&cfg, false, &runner);
    assert!(
        r_reinst.ok,
        "second install overwrite must succeed for custom-bin managed plist: {r_reinst:?}"
    );

    let r_uninst = launchd_uninstall(&cfg, false, &runner);
    assert!(
        r_uninst.ok,
        "uninstall must succeed for custom-bin managed plist: {r_uninst:?}"
    );
    assert!(!cfg.plist_path.exists());

    // 2. Negative A: same Label, NO managed marker (neither AGENTS_SYNC_WATCH_HASH nor agents-sync-probe)
    let foreign_same_label = format!(
        "<?xml version=\"1.0\"?>\n<plist><dict>\n  <key>Label</key>\n  <string>{DEFAULT_LAUNCHD_LABEL}</string>\n  <key>ProgramArguments</key><array><string>/usr/bin/true</string></array>\n</dict></plist>\n"
    );
    fs::write(&cfg.plist_path, &foreign_same_label).unwrap();
    let r_neg_a_inst = launchd_install(&cfg, false, &runner);
    assert!(!r_neg_a_inst.ok);
    assert_eq!(
        r_neg_a_inst.error_code.as_deref(),
        Some("unmanaged_plist_conflict")
    );
    assert_eq!(
        fs::read_to_string(&cfg.plist_path).unwrap(),
        foreign_same_label,
        "Negative A install must not mutate foreign plist"
    );
    let r_neg_a_uninst = launchd_uninstall(&cfg, false, &runner);
    assert!(!r_neg_a_uninst.ok);
    assert_eq!(
        r_neg_a_uninst.error_code.as_deref(),
        Some("unmanaged_plist_conflict")
    );
    assert_eq!(
        fs::read_to_string(&cfg.plist_path).unwrap(),
        foreign_same_label,
        "Negative A uninstall must not delete foreign plist"
    );

    // 3. Negative B: has AGENTS_SYNC_WATCH_HASH marker, but Label does NOT match
    let foreign_wrong_label = "<?xml version=\"1.0\"?>\n<plist><dict>\n  <key>Label</key>\n  <string>com.other.label</string>\n  <key>EnvironmentVariables</key><dict><key>AGENTS_SYNC_WATCH_HASH</key><string>abc</string></dict>\n</dict></plist>\n";
    fs::write(&cfg.plist_path, foreign_wrong_label).unwrap();
    let r_neg_b_inst = launchd_install(&cfg, false, &runner);
    assert!(!r_neg_b_inst.ok);
    assert_eq!(
        r_neg_b_inst.error_code.as_deref(),
        Some("unmanaged_plist_conflict")
    );
    assert_eq!(
        fs::read_to_string(&cfg.plist_path).unwrap(),
        foreign_wrong_label
    );
    let r_neg_b_uninst = launchd_uninstall(&cfg, false, &runner);
    assert!(!r_neg_b_uninst.ok);
    assert_eq!(
        r_neg_b_uninst.error_code.as_deref(),
        Some("unmanaged_plist_conflict")
    );
    assert_eq!(
        fs::read_to_string(&cfg.plist_path).unwrap(),
        foreign_wrong_label
    );
}

#[test]
fn f2_launchd_freezes_explicit_and_env_args_with_spaces_and_rejects_invalid_values() {
    let env = LaunchdEnv::new("f2-args");
    let custom_home = env.root.join("custom-home");
    fs::create_dir_all(custom_home.join(".agents")).unwrap();
    fs::write(custom_home.join(".agents/AGENTS.md"), "F2_V1\n").unwrap();
    let spaced_orca = "/Users/test/Tools With Spaces/orca";

    let bin = env!("CARGO_BIN_EXE_agents-sync-probe");

    // 1. Explicit --home-dir, spaced --orca-bin, --curator-recipient (NO --config, default config absent)
    let dry_out = Command::new(bin)
        .env_remove("ORCA_USER_DATA_PATH")
        .env_remove("ORCA_CLI_COMMAND")
        .env_remove("XDG_DATA_HOME")
        .args([
            "launchd",
            "install",
            "--dry-run",
            "--json",
            "--home-dir",
            &custom_home.to_string_lossy(),
            "--orca-bin",
            spaced_orca,
            "--curator-recipient",
            "bot:curator-alt",
        ])
        .output()
        .expect("launchd dry-run");
    assert!(
        dry_out.status.success(),
        "f2 dry-run must succeed: stdout={} stderr={}",
        String::from_utf8_lossy(&dry_out.stdout),
        String::from_utf8_lossy(&dry_out.stderr)
    );
    let dry_json: serde_json::Value = serde_json::from_slice(&dry_out.stdout).expect("json");
    assert_eq!(dry_json["ok"], true);
    let xml = dry_json["plistXml"].as_str().expect("plistXml");
    let prog_args = extract_xml_array_strings(xml, "ProgramArguments");
    assert!(
        prog_args
            .windows(2)
            .any(|w| w[0] == "--home-dir" && w[1] == custom_home.to_string_lossy()),
        "ProgramArguments must freeze --home-dir: {prog_args:?}"
    );
    assert!(
        prog_args
            .windows(2)
            .any(|w| w[0] == "--orca-bin" && w[1] == spaced_orca),
        "ProgramArguments must freeze spaced --orca-bin as single element: {prog_args:?}"
    );
    assert!(
        prog_args
            .windows(2)
            .any(|w| w[0] == "--curator-recipient" && w[1] == "bot:curator-alt"),
        "ProgramArguments must freeze --curator-recipient: {prog_args:?}"
    );
    assert!(
        !prog_args.iter().any(|a| a == "--config"),
        "must NOT freeze default --config when not explicitly passed: {prog_args:?}"
    );

    // Round-trip generated ProgramArguments + AGENTS_SYNC_WATCH_HASH in clean env with RecordingSender
    let extracted_hash =
        extract_xml_env_var(xml, "AGENTS_SYNC_WATCH_HASH").expect("AGENTS_SYNC_WATCH_HASH");
    let mut overrides = agents_sync_probe::cli_paths::CliPathOverrides::default();
    let mut i = 2usize; // skip bin + "run"
    while i < prog_args.len() {
        match prog_args[i].as_str() {
            "--home-dir" => {
                overrides.home_dir = Some(prog_args[i + 1].clone());
                i += 2;
            }
            "--config" => {
                overrides.config_path = Some(prog_args[i + 1].clone());
                i += 2;
            }
            "--state-dir" => {
                overrides.state_dir = Some(prog_args[i + 1].clone());
                i += 2;
            }
            "--orca-bin" => {
                overrides.orca_bin = Some(prog_args[i + 1].clone());
                i += 2;
            }
            "--curator-recipient" => {
                overrides.curator_recipient = Some(prog_args[i + 1].clone());
                i += 2;
            }
            _ => i += 1,
        }
    }
    let resolved = agents_sync_probe::cli_paths::resolve_cli_paths_with_env(
        &overrides,
        Some("/Users/unrelated-default"),
        None,
        None,
        None,
        cfg!(target_os = "macos"),
        false,
    )
    .expect("resolve round-trip");
    let req = ProbeRequest {
        state_dir: resolved.state_dir.to_string_lossy().to_string(),
        config_path: resolved.config_path.to_string_lossy().to_string(),
        explicit_config_path: resolved.explicit_config_path,
        home_dir: resolved.home_dir.to_string_lossy().to_string(),
        orca_bin: resolved.orca_bin,
        curator_recipient: resolved.curator_recipient,
        enabled: true,
        max_dispatches_per_run: 1,
        exclude_unit_ids: Vec::new(),
        manual_covered_fingerprints: Vec::new(),
    };
    let sender = CaptureSender::default();
    let r_seed = execute_run_loop(
        &req,
        &RunOptions {
            startup: true,
            watch_hash_env: Some(extracted_hash.clone()),
            ..Default::default()
        },
        &RunPolicy::default(),
        &sender,
    );
    assert!(r_seed.ok, "round-trip startup must succeed: {r_seed:?}");
    assert!(
        !r_seed.watch_paths_stale,
        "matching hash must report watch_paths_stale=false"
    );
    assert!(
        resolved.state_dir.starts_with(&custom_home)
            && resolved.state_dir.join("globals/agents.json").exists(),
        "state files must land under custom_home default state_dir: {}",
        resolved.state_dir.display()
    );

    // Control check: tampered hash reports watch_paths_stale=true
    let r_stale = execute_run_loop(
        &req,
        &RunOptions {
            watch_hash_env: Some("0000000000000000".to_string()),
            ..Default::default()
        },
        &RunPolicy::default(),
        &sender,
    );
    assert!(r_stale.watch_paths_stale);

    // Trigger an edit -> verify RecordingSender receives exact spaced orca_bin and bot:curator-alt!
    fs::write(custom_home.join(".agents/AGENTS.md"), "F2_V2\n").unwrap();
    let r_edit = execute_run_loop(
        &req,
        &RunOptions {
            watch_hash_env: Some(extracted_hash),
            ..Default::default()
        },
        &RunPolicy::default(),
        &sender,
    );
    assert!(r_edit.ok, "edit dispatch must succeed: {r_edit:?}");
    assert_eq!(r_edit.dispatched_count, 1);
    let sent = sender.calls.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, spaced_orca);
    assert_eq!(sent[0].1, "bot:curator-alt");

    // 2. Environment-injected ORCA_USER_DATA_PATH & ORCA_CLI_COMMAND (with space) are frozen in plist!
    let custom_data = env.root.join("orca-data-env");
    let env_orca = "/opt/Orca App/bin/orca";
    let env_out = Command::new(bin)
        .env("ORCA_USER_DATA_PATH", &custom_data)
        .env("ORCA_CLI_COMMAND", env_orca)
        .args([
            "launchd",
            "install",
            "--dry-run",
            "--json",
            "--home-dir",
            &env.home.to_string_lossy(),
        ])
        .output()
        .expect("launchd env dry-run");
    assert!(env_out.status.success(), "{env_out:?}");
    let env_json: serde_json::Value = serde_json::from_slice(&env_out.stdout).expect("json");
    let env_args =
        extract_xml_array_strings(env_json["plistXml"].as_str().unwrap(), "ProgramArguments");
    let expected_state = custom_data
        .join("plugins-data/agents-sync/private")
        .to_string_lossy()
        .to_string();
    assert!(
        env_args
            .windows(2)
            .any(|w| w[0] == "--state-dir" && w[1] == expected_state),
        "ORCA_USER_DATA_PATH must freeze --state-dir: {env_args:?}"
    );
    assert!(
        env_args
            .windows(2)
            .any(|w| w[0] == "--orca-bin" && w[1] == env_orca),
        "ORCA_CLI_COMMAND must freeze --orca-bin: {env_args:?}"
    );

    // 3. Invalid values rejected
    let invalid_cases: &[(&[&str], &str)] = &[
        (&["--orca-bin", "relative/orca"], "relative orca-bin"),
        (&["--orca-bin", "-inject"], "option-like orca-bin"),
        (&["--orca-bin", "orca bad"], "whitespace bare orca-bin"),
        (&["--curator-recipient", "bad"], "invalid recipient"),
    ];
    for (extra, desc) in invalid_cases {
        let mut cmd = Command::new(bin);
        cmd.args([
            "launchd",
            "install",
            "--dry-run",
            "--json",
            "--home-dir",
            &env.home.to_string_lossy(),
        ]);
        cmd.args(*extra);
        let out = cmd.output().expect("invalid cli");
        assert!(
            !out.status.success(),
            "{desc} must fail with non-zero exit: stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}
