//! Comprehensive host-isolated integration tests for the `agy-statusline` management CLI
//! (`install`, `uninstall`, `status`, `doctor`, `preview`, `init-config`, `pet`) and pixel pet engine.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Map, Value, json};

use agy_statusline::cli::{
    backup_legacy_file, parse_shell_command, scenario_payload, shell_quote_path,
};
use agy_statusline::config::{build_palette, deep_merge, default_config};
use agy_statusline::fs_util::{ensure_executable, home_dir};
use agy_statusline::pet::{
    ALIGNS_LIST, SPECIES_LIST, STYLES_LIST, render_pet_lines, resolve_pet_mood,
};
use agy_statusline::render::{RenderOptions, render};
use agy_statusline::text::{display_width, strip_ansi_csi};

static CLI_TEST_SEQ: AtomicU64 = AtomicU64::new(0);

const ISOLATED_ENV_KEYS: &[&str] = &[
    "NO_COLOR",
    "AGY_STATUSLINE_CONFIG",
    "AGY_STATUSLINE_NO_SNAPSHOT",
    "AGY_STATUSLINE_DEBUG",
    "AGY_STATUSLINE_PET",
    "AGY_STATUSLINE_PET_FRAME",
    "AGY_DATA_DIR",
    "AGY_STATUSLINE_SKILL_ROOT",
    "COLUMNS",
];

struct CliSandbox {
    root: PathBuf,
    data_dir: PathBuf,
    fake_skill_root: PathBuf,
}

impl CliSandbox {
    fn new(name: &str) -> Self {
        let seq = CLI_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "agy-sl-cli-test-{name}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let data_dir = root.join("agy-data");
        let fake_skill_root = root.join("fake-skill");
        fs::create_dir_all(&data_dir).expect("mkdir data_dir");
        fs::create_dir_all(&fake_skill_root).expect("mkdir fake_skill_root");
        Self {
            root,
            data_dir,
            fake_skill_root,
        }
    }

    fn bin_path() -> PathBuf {
        PathBuf::from(env!("CARGO_BIN_EXE_agy-statusline"))
    }

    fn run(
        &self,
        args: &[&str],
        stdin_data: Option<&str>,
        extra_env: &[(&str, &str)],
    ) -> (i32, String, String) {
        let mut cmd = Command::new(Self::bin_path());
        for k in ISOLATED_ENV_KEYS {
            cmd.env_remove(k);
        }
        cmd.env("AGY_DATA_DIR", &self.data_dir)
            .env("AGY_STATUSLINE_SKILL_ROOT", &self.fake_skill_root)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if stdin_data.is_some() {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn agy-statusline");
        if let Some(data) = stdin_data
            && let Some(mut sin) = child.stdin.take()
        {
            sin.write_all(data.as_bytes()).expect("write stdin");
        }
        let out = child.wait_with_output().expect("wait");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }
}

impl Drop for CliSandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn obj(v: Value) -> Map<String, Value> {
    v.as_object().cloned().expect("expected object")
}

#[test]
fn install_preserves_0600_extra_keys_symlinks_and_prior_bak() {
    let sb = CliSandbox::new("install-preserve");
    let real_settings = sb.root.join("dotfiles").join("settings.json");
    fs::create_dir_all(real_settings.parent().unwrap()).expect("mkdir");
    let original = json!({
        "colorScheme": "tokyo night",
        "model": "Gemini 4 Neon (XHigh)",
        "statusLine": {
            "type": "command",
            "command": "old.py",
            "enabled": false,
            "padding": 1,
            "stack_with_default": true
        },
        "trustedWorkspaces": ["/tmp/a"]
    });
    fs::write(
        &real_settings,
        serde_json::to_string_pretty(&original).unwrap(),
    )
    .expect("write");
    fs::set_permissions(&real_settings, fs::Permissions::from_mode(0o600)).expect("chmod");

    let settings_link = sb.data_dir.join("settings.json");
    symlink(&real_settings, &settings_link).expect("symlink");
    let legacy = sb.data_dir.join("statusline.py");
    fs::write(&legacy, "#!/usr/bin/env python3\nprint('old')\n").expect("write legacy");

    let bin_str = CliSandbox::bin_path().display().to_string();
    let dd_str = sb.data_dir.display().to_string();
    let (code, out, err) = sb.run(
        &["install", "--data-dir", &dd_str, "--command", &bin_str],
        None,
        &[],
    );
    assert_eq!(code, 0, "err={err}");
    assert!(out.contains("Installed statusLine"));
    assert!(
        fs::symlink_metadata(&settings_link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::metadata(&real_settings).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let updated: Value =
        serde_json::from_str(&fs::read_to_string(&real_settings).unwrap()).unwrap();
    assert_eq!(updated["trustedWorkspaces"], json!(["/tmp/a"]));
    assert_eq!(updated["statusLine"]["padding"], json!(1));
    assert_eq!(updated["statusLine"]["stack_with_default"], json!(true));
    assert_eq!(updated["statusLine"]["command"], json!(bin_str));
    assert_eq!(updated["statusLine"]["enabled"], json!(true));
    assert!(!legacy.exists());
    assert!(sb.data_dir.join("statusline.py.legacy.bak").is_file());

    let first_bak = sb.data_dir.join("settings.json.bak");
    assert!(first_bak.is_file());
    assert_eq!(
        fs::metadata(&first_bak).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let first_bak_content = fs::read_to_string(&first_bak).unwrap();

    // Second install must NOT overwrite the original settings.json.bak
    let (code2, _, err2) = sb.run(
        &["install", "--data-dir", &dd_str, "--command", &bin_str],
        None,
        &[],
    );
    assert_eq!(code2, 0, "err2={err2}");
    assert_eq!(fs::read_to_string(&first_bak).unwrap(), first_bak_content);
    let extra_baks: Vec<_> = fs::read_dir(&sb.data_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.starts_with("settings.json.") && n.ends_with(".bak") && n != "settings.json.bak"
        })
        .collect();
    assert!(!extra_baks.is_empty());
}

#[test]
fn install_link_legacy_dry_run_and_no_self_archive() {
    let sb = CliSandbox::new("install-link");
    let dd_str = sb.data_dir.display().to_string();

    // --dry-run makes zero changes
    let (code_d, out_d, _) = sb.run(
        &[
            "install",
            "--data-dir",
            &dd_str,
            "--link-legacy",
            "--dry-run",
        ],
        None,
        &[],
    );
    assert_eq!(code_d, 0);
    assert!(out_d.contains("Dry run"));
    assert!(!sb.data_dir.join("settings.json").exists());
    assert!(!sb.data_dir.join("statusline.py").exists());

    // --link-legacy symlinks <data_dir>/statusline.py -> renderer binary
    let (code_l, _, err_l) = sb.run(
        &["install", "--data-dir", &dd_str, "--link-legacy"],
        None,
        &[],
    );
    assert_eq!(code_l, 0, "err={err_l}");
    let legacy = sb.data_dir.join("statusline.py");
    assert!(
        fs::symlink_metadata(&legacy)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::canonicalize(&legacy).unwrap(),
        fs::canonicalize(CliSandbox::bin_path()).unwrap()
    );
    let saved: Value =
        serde_json::from_str(&fs::read_to_string(sb.data_dir.join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(
        saved["statusLine"]["command"],
        json!(shell_quote_path(&legacy))
    );

    // Executing symlinked statusline.py runs hot path cleanly (pet on = 6 lines, pet off = 1 line)
    let sample = Value::Object(scenario_payload("default").unwrap()).to_string();
    let mut cmd_on = Command::new(&legacy);
    for k in ISOLATED_ENV_KEYS {
        cmd_on.env_remove(k);
    }
    cmd_on
        .env("AGY_DATA_DIR", &sb.data_dir)
        .env("AGY_STATUSLINE_SKILL_ROOT", &sb.fake_skill_root)
        .env("AGY_STATUSLINE_NO_SNAPSHOT", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child_on = cmd_on.spawn().expect("spawn symlink");
    child_on
        .stdin
        .take()
        .unwrap()
        .write_all(sample.as_bytes())
        .unwrap();
    let out_on = child_on.wait_with_output().unwrap();
    assert!(out_on.status.success());
    assert_eq!(String::from_utf8_lossy(&out_on.stdout).lines().count(), 6);

    let mut cmd_off = Command::new(&legacy);
    for k in ISOLATED_ENV_KEYS {
        cmd_off.env_remove(k);
    }
    cmd_off
        .env("AGY_DATA_DIR", &sb.data_dir)
        .env("AGY_STATUSLINE_SKILL_ROOT", &sb.fake_skill_root)
        .env("AGY_STATUSLINE_NO_SNAPSHOT", "1")
        .env("AGY_STATUSLINE_PET", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child_off = cmd_off.spawn().expect("spawn symlink off");
    child_off
        .stdin
        .take()
        .unwrap()
        .write_all(sample.as_bytes())
        .unwrap();
    let out_off = child_off.wait_with_output().unwrap();
    assert!(out_off.status.success());
    assert_eq!(String::from_utf8_lossy(&out_off.stdout).lines().count(), 1);

    // --command pointing to standalone legacy must NOT archive itself
    let alt_dir = sb.root.join("alt-agy");
    fs::create_dir_all(&alt_dir).unwrap();
    let standalone = alt_dir.join("statusline.py");
    fs::write(&standalone, "#!/bin/sh\necho ok\n").unwrap();
    fs::set_permissions(&standalone, fs::Permissions::from_mode(0o755)).unwrap();
    let resolved_standalone = fs::canonicalize(&standalone).unwrap().display().to_string();
    let (code_same, _, err_same) = sb.run(
        &[
            "install",
            "--data-dir",
            &alt_dir.display().to_string(),
            "--command",
            &resolved_standalone,
        ],
        None,
        &[],
    );
    assert_eq!(code_same, 0, "err={err_same}");
    assert!(standalone.is_file());
}

#[test]
fn ensure_executable_backup_collision_and_shell_quoting() {
    let sb = CliSandbox::new("util");

    let f600 = sb.root.join("priv.sh");
    fs::write(&f600, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&f600, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(ensure_executable(&f600).unwrap());
    assert_eq!(
        fs::metadata(&f600).unwrap().permissions().mode() & 0o777,
        0o700
    );

    let f640 = sb.root.join("grp.sh");
    fs::write(&f640, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&f640, fs::Permissions::from_mode(0o640)).unwrap();
    assert!(ensure_executable(&f640).unwrap());
    assert_eq!(
        fs::metadata(&f640).unwrap().permissions().mode() & 0o777,
        0o750
    );

    let leg = sb.data_dir.join("statusline.py");
    let mut created = Vec::new();
    for idx in 0..3 {
        fs::write(&leg, format!("v{idx}")).unwrap();
        created.push(backup_legacy_file(&leg).unwrap());
    }
    let unique: std::collections::HashSet<_> = created.iter().collect();
    assert_eq!(unique.len(), 3);
    let contents: Vec<String> = created
        .iter()
        .map(|p| fs::read_to_string(p).unwrap())
        .collect();
    assert_eq!(contents, vec!["v0", "v1", "v2"]);

    // Shell quoting & parsing
    let spaced = Path::new("/tmp/my dir/statusline.py");
    let quoted = shell_quote_path(spaced);
    assert_eq!(quoted, "'/tmp/my dir/statusline.py'");
    let (err, parsed_path, is_direct) = parse_shell_command(&quoted);
    assert!(err.is_none());
    assert_eq!(parsed_path.as_deref(), Some(spaced));
    assert!(is_direct);

    let (err2, parsed_py, is_direct2) =
        parse_shell_command("AGY_X=1 python3 '/tmp/my dir/statusline.py'");
    assert!(err2.is_none());
    assert_eq!(parsed_py.as_deref(), Some(spaced));
    assert!(!is_direct2);

    let home_spaced = home_dir().join("My Projects").join("statusline.py");
    let q_home = shell_quote_path(&home_spaced);
    assert!(q_home.starts_with("~/"), "q_home={q_home}");
    assert!(
        q_home.contains("'My Projects/statusline.py'"),
        "q_home={q_home}"
    );
}

#[test]
fn settings_strict_validation_and_uninstall_edge_cases() {
    let sb = CliSandbox::new("uninstall");
    let settings_path = sb.data_dir.join("settings.json");
    let dd_str = sb.data_dir.display().to_string();

    // 0-byte file rejected
    fs::write(&settings_path, "").unwrap();
    let (c1, _, e1) = sb.run(&["install", "--data-dir", &dd_str], None, &[]);
    assert_eq!(c1, 1);
    assert!(e1.contains("malformed"), "e1={e1}");

    // Malformed JSON rejected
    fs::write(&settings_path, "{bad").unwrap();
    let (c2, _, e2) = sb.run(&["uninstall", "--data-dir", &dd_str], None, &[]);
    assert_eq!(c2, 1);
    assert!(e2.contains("malformed"), "e2={e2}");

    // Valid uninstall preserves command/padding on disable, removes block on --remove, no-ops on --dry-run
    let bin_str = CliSandbox::bin_path().display().to_string();
    fs::write(
        &settings_path,
        json!({
            "model": "M",
            "statusLine": {"type": "command", "command": bin_str, "enabled": true, "padding": 2}
        })
        .to_string(),
    )
    .unwrap();

    let (c_dr, _, _) = sb.run(
        &["uninstall", "--data-dir", &dd_str, "--dry-run"],
        None,
        &[],
    );
    assert_eq!(c_dr, 0);
    let after_dr: Value =
        serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(after_dr["statusLine"]["enabled"], json!(true));

    let (c_dis, _, _) = sb.run(&["uninstall", "--data-dir", &dd_str], None, &[]);
    assert_eq!(c_dis, 0);
    let parsed: Value = serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(parsed["statusLine"]["enabled"], json!(false));
    assert_eq!(parsed["statusLine"]["command"], json!(bin_str));
    assert_eq!(parsed["statusLine"]["padding"], json!(2));

    let (c_rm, _, _) = sb.run(&["uninstall", "--data-dir", &dd_str, "--remove"], None, &[]);
    assert_eq!(c_rm, 0);
    let removed: Value =
        serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert!(removed.get("statusLine").is_none());
}

#[test]
fn preview_status_doctor_init_config_and_hot_path_malformed_stdin() {
    let sb = CliSandbox::new("cli-matrix");
    let dd_str = sb.data_dir.display().to_string();

    // Missing --config fails fast
    let missing_cfg = sb.root.join("missing.json").display().to_string();
    let (c_bad, _, e_bad) = sb.run(
        &["preview", "--config", &missing_cfg, "--data-dir", &dd_str],
        None,
        &[],
    );
    assert_eq!(c_bad, 1);
    assert!(e_bad.contains("not found"), "e_bad={e_bad}");

    // Negative --width rejected with exit code 2
    let (c_neg, _, _) = sb.run(&["preview", "--width", "-10"], None, &[]);
    assert_eq!(c_neg, 2);

    // Custom --config applied
    let custom_cfg = sb.root.join("custom.json");
    fs::write(&custom_cfg, json!({"separator": " || "}).to_string()).unwrap();
    let (c_ok, out_ok, err_ok) = sb.run(
        &[
            "preview",
            "--scenario",
            "default",
            "--config",
            &custom_cfg.display().to_string(),
            "--width",
            "100",
            "--no-color",
            "--data-dir",
            &dd_str,
        ],
        None,
        &[],
    );
    assert_eq!(c_ok, 0, "err={err_ok}");
    assert!(out_ok.contains(" || "));
    assert!(!out_ok.contains("OVERFLOW!"));

    // --from-debug uses live settings.json fallback & handles bad terminal_width
    fs::write(
        sb.data_dir.join("settings.json"),
        json!({"model": "Gemini 4 Live", "agentMode": "plan"}).to_string(),
    )
    .unwrap();
    let dbg = sb.root.join("dump.json");
    fs::write(&dbg, json!({"terminal_width": "bad"}).to_string()).unwrap();
    let (c_dbg, out_dbg, err_dbg) = sb.run(
        &[
            "preview",
            "--from-debug",
            &dbg.display().to_string(),
            "--no-color",
            "--data-dir",
            &dd_str,
        ],
        None,
        &[],
    );
    assert_eq!(c_dbg, 0, "err={err_dbg}");
    assert!(
        out_dbg.contains("plan · Gemini 4 Live"),
        "out_dbg={out_dbg}"
    );

    // --json-input - reads stdin cleanly
    let (c_in, out_in, err_in) = sb.run(
        &[
            "preview",
            "--json-input",
            "-",
            "--width",
            "90",
            "--no-color",
            "--data-dir",
            &dd_str,
        ],
        Some(
            &json!({"workspace": {"current_dir": "/tmp/stdin-demo"}, "cycle_mode": "plan"})
                .to_string(),
        ),
        &[],
    );
    assert_eq!(c_in, 0, "err={err_in}");
    assert!(out_in.contains("stdin-demo"));

    // Missing settings -> doctor fails cleanly without complaining about missing statusLine block
    fs::remove_file(sb.data_dir.join("settings.json")).unwrap();
    let (c_m, out_m, _) = sb.run(&["doctor", "--data-dir", &dd_str], None, &[]);
    assert_eq!(c_m, 1);
    assert!(out_m.contains("settings.json not found"));
    assert!(!out_m.contains("missing statusLine block"));

    // Valid settings.json missing statusLine block -> reports FAIL and continues checks 3..6 cleanly (A-12)
    fs::write(sb.data_dir.join("settings.json"), "{}\n").unwrap();
    let (c_nosl, out_nosl, _) = sb.run(&["doctor", "--data-dir", &dd_str], None, &[]);
    assert_eq!(c_nosl, 1);
    assert!(out_nosl.contains("[OK] settings.json valid JSON"));
    assert!(out_nosl.contains("[FAIL] settings.json missing statusLine block"));
    assert!(out_nosl.contains("Config"));
    assert!(out_nosl.contains("Renderer smoke (fallback skill renderer)"));
    assert!(out_nosl.contains("quota_snapshot.json"));

    // Directory configured as statusLine.command -> rejected by status and doctor
    fs::write(
        sb.data_dir.join("settings.json"),
        json!({"statusLine": {"type": "command", "command": dd_str, "enabled": true}}).to_string(),
    )
    .unwrap();
    let (c_ds, out_ds, _) = sb.run(&["status", "--json", "--data-dir", &dd_str], None, &[]);
    assert_eq!(c_ds, 0);
    let st_json: Value = serde_json::from_str(&out_ds).unwrap();
    assert_eq!(st_json["command_exists"], json!(false));
    assert_eq!(st_json["command_executable"], json!(false));

    let (c_dd, out_dd, _) = sb.run(&["doctor", "--data-dir", &dd_str], None, &[]);
    assert_eq!(c_dd, 1);
    assert!(out_dd.contains("not a file"));

    // Corrupt quota_snapshot.json surfaced in status text
    let snap_path = sb.data_dir.join("cache").join("quota_snapshot.json");
    fs::create_dir_all(snap_path.parent().unwrap()).unwrap();
    fs::write(&snap_path, "{corrupt").unwrap();
    let (c_st, out_st, _) = sb.run(&["status", "--data-dir", &dd_str], None, &[]);
    assert_eq!(c_st, 0);
    assert!(
        out_st.contains("Quota snapshot   : ERROR"),
        "out_st={out_st}"
    );
    fs::remove_file(&snap_path).unwrap();

    // Non-string theme emits WARN + doctor smoke passes without polluting quota_snapshot.json
    fs::write(
        sb.data_dir.join("statusline.json"),
        json!({"theme": ["minimal"]}).to_string(),
    )
    .unwrap();
    let cmd_str = shell_quote_path(&CliSandbox::bin_path());
    let (c_i, _, e_i) = sb.run(
        &["install", "--data-dir", &dd_str, "--command", &cmd_str],
        None,
        &[],
    );
    assert_eq!(c_i, 0, "e_i={e_i}");
    let (c_okd, out_okd, err_okd) = sb.run(&["doctor", "--data-dir", &dd_str], None, &[]);
    assert_eq!(c_okd, 0, "out={out_okd}\nerr={err_okd}");
    assert!(out_okd.contains("theme must be a string"));
    assert!(out_okd.contains("Renderer smoke passed"));
    assert!(!snap_path.exists());

    // init-config protects dangling symlinks unless --force
    fs::write(
        sb.fake_skill_root.join("config.example.json"),
        "{\"theme\": \"tokyo-night\"}\n",
    )
    .unwrap();
    let outside = sb.root.join("outside.json");
    let local = sb.fake_skill_root.join("config.local.json");
    symlink(&outside, &local).unwrap();
    let (c_sym, out_sym, _) = sb.run(&["init-config"], None, &[]);
    assert_eq!(c_sym, 0);
    assert!(out_sym.contains("already exists"));
    assert!(!outside.exists());

    let (c_f, _, _) = sb.run(&["init-config", "--force"], None, &[]);
    assert_eq!(c_f, 0);
    assert!(
        local.is_file()
            && !fs::symlink_metadata(&local)
                .unwrap()
                .file_type()
                .is_symlink()
    );
    assert!(!outside.exists());

    // Hot-path malformed stdin fallback to settings.json
    fs::remove_file(&local).unwrap();
    fs::remove_file(sb.data_dir.join("statusline.json")).unwrap();
    fs::write(
        sb.data_dir.join("settings.json"),
        json!({"model": "Gemini 4 Fallback", "agentMode": "plan"}).to_string(),
    )
    .unwrap();
    for bad_in in ["", "{malformed", "[]", "null"] {
        let (cb, ob, eb) = sb.run(&[], Some(bad_in), &[("AGY_STATUSLINE_NO_SNAPSHOT", "1")]);
        assert_eq!(cb, 0, "bad_in={bad_in:?} eb={eb}");
        assert_eq!(eb, "");
        let lines: Vec<&str> = ob.lines().collect();
        assert_eq!(lines.len(), 6);
        assert!(strip_ansi_csi(lines.last().unwrap()).contains("plan · Gemini 4 Fallback"));
    }
}

#[test]
fn pet_mood_styles_alignment_positions_animation_no_color_and_cli() {
    let sb = CliSandbox::new("pet-full");
    let cfg = default_config();
    let empty_settings = Map::new();

    // Mood state machine
    assert_eq!(
        resolve_pet_mood(&obj(json!({"agent_state": "error"})), &cfg),
        ("error", "".to_string())
    );
    assert_eq!(
        resolve_pet_mood(
            &obj(json!({"agent_state": "tool_use", "tool_confirmation_pending": true})),
            &cfg
        ),
        ("confirm", "".to_string())
    );
    assert_eq!(
        resolve_pet_mood(
            &obj(
                json!({"agent_state": "tool_use", "subagents": [{"status": "running"}, {"status": "completed"}, {"status": "running"}]})
            ),
            &cfg
        ),
        ("tool_use", "+2 sub".to_string())
    );
    assert_eq!(
        resolve_pet_mood(&obj(json!({"agent_state": "working"})), &cfg),
        ("working", "".to_string())
    );
    assert_eq!(
        resolve_pet_mood(&obj(json!({"agent_state": "initializing"})), &cfg),
        ("working", "".to_string())
    );
    assert_eq!(
        resolve_pet_mood(&obj(json!({"agent_state": "reviewing"})), &cfg),
        ("reviewing", "".to_string())
    );
    assert_eq!(
        resolve_pet_mood(
            &obj(json!({"context_window": {"used_percentage": 90.0}})),
            &cfg
        ),
        ("tired", "".to_string())
    );
    assert_eq!(
        resolve_pet_mood(
            &obj(json!({"quota": {"g-5h": {"remaining_fraction": 0.12}}})),
            &cfg
        ),
        ("hungry", "".to_string())
    );
    assert_eq!(
        resolve_pet_mood(
            &obj(json!({"agent_state": "idle", "context_window": {}})),
            &cfg
        ),
        ("sleep", "".to_string())
    );
    assert_eq!(
        resolve_pet_mood(
            &obj(
                json!({"agent_state": "idle", "context_window": {"current_usage": {"input_tokens": 100}}})
            ),
            &cfg
        ),
        ("idle", "".to_string())
    );

    // Alignment, animation, prism, no_color
    let payload = obj(json!({
        "workspace": {"current_dir": "/tmp/demo"},
        "agent_state": "working",
        "model": "G4",
        "terminal_width": 90
    }));
    let pal_color = build_palette(&cfg, false);
    let pal_plain = build_palette(&cfg, true);

    let out_default = render(
        &payload,
        RenderOptions {
            config: Some(&cfg),
            settings: Some(&empty_settings),
            now: Some(0.0),
            ..Default::default()
        },
    );
    let default_lines: Vec<&str> = out_default.lines().collect();
    assert_eq!(default_lines.len(), 6);
    for ln in &default_lines[..5] {
        assert_eq!(display_width(ln), 88);
    }
    assert!(strip_ansi_csi(default_lines[1]).contains("─╮"));
    assert!(strip_ansi_csi(default_lines[2]).contains("╰─"));

    let f0 = render_pet_lines(&payload, &cfg, &pal_color, 90, Some(88), Some(0.0));
    let f1 = render_pet_lines(&payload, &cfg, &pal_color, 90, Some(88), Some(0.5));
    assert_ne!(f0, f1);

    let static_cfg = deep_merge(&cfg, &json!({"pet": {"animate": false}}));
    assert_eq!(
        render_pet_lines(&payload, &static_cfg, &pal_color, 90, Some(88), Some(0.0)),
        render_pet_lines(&payload, &static_cfg, &pal_color, 90, Some(88), Some(0.5))
    );

    let below_cfg = deep_merge(
        &cfg,
        &json!({"pet": {"position": "below", "species": "prism"}}),
    );
    let out_below = render(
        &payload,
        RenderOptions {
            config: Some(&below_cfg),
            settings: Some(&empty_settings),
            now: Some(0.0),
            ..Default::default()
        },
    );
    let lines_below: Vec<&str> = out_below.lines().collect();
    assert_eq!(lines_below.len(), 6);
    assert!(strip_ansi_csi(lines_below[0]).contains("/tmp/demo"));
    assert!(strip_ansi_csi(lines_below[2]).contains("prism"));

    let prism_lines = render_pet_lines(
        &payload,
        &deep_merge(&cfg, &json!({"pet": {"species": "prism"}})),
        &pal_color,
        90,
        Some(88),
        Some(0.0),
    );
    assert_ne!(f0, prism_lines);

    for sp in SPECIES_LIST {
        for st in STYLES_LIST {
            for al in ALIGNS_LIST {
                let c = deep_merge(
                    &cfg,
                    &json!({"pet": {"species": sp, "style": st, "align": al}}),
                );
                let out = render(
                    &payload,
                    RenderOptions {
                        config: Some(&c),
                        settings: Some(&empty_settings),
                        no_color: true,
                        now: Some(0.0),
                        ..Default::default()
                    },
                );
                assert!(!out.contains('\x1b'), "ANSI leak for {sp}/{st}/{al}");
                for ln in out.lines() {
                    assert!(display_width(ln) <= 90);
                }
                if *st == "inline" {
                    assert_eq!(out.lines().count(), 1);
                } else {
                    assert_eq!(out.lines().count(), 6);
                }
            }
        }
    }

    let mono = render_pet_lines(&payload, &cfg, &pal_plain, 90, Some(88), Some(0.0));
    assert_eq!(mono.len(), 5);
    assert!(mono.iter().all(|ln| !ln.contains('\x1b')));

    // AGY_STATUSLINE_PET_FRAME pinning via binary
    let (cp0, op0, _) = sb.run(
        &[],
        Some(&Value::Object(payload.clone()).to_string()),
        &[("AGY_STATUSLINE_PET_FRAME", "0")],
    );
    let (cp1, op1, _) = sb.run(
        &[],
        Some(&Value::Object(payload.clone()).to_string()),
        &[("AGY_STATUSLINE_PET_FRAME", "1")],
    );
    assert_eq!((cp0, cp1), (0, 0));
    assert_ne!(op0, op1);

    // Pet CLI mutations + config preservation + demo + --no-pet override
    let dd_str = sb.data_dir.display().to_string();
    let local_cfg = sb.fake_skill_root.join("config.local.json");
    fs::write(
        &local_cfg,
        json!({"theme": "minimal", "separator": " | "}).to_string(),
    )
    .unwrap();

    let (co, out_o, err_o) = sb.run(&["pet", "off", "--data-dir", &dd_str], None, &[]);
    assert_eq!(co, 0, "err={err_o}");
    assert!(out_o.contains("OFF"));
    let saved: Value = serde_json::from_str(&fs::read_to_string(&local_cfg).unwrap()).unwrap();
    assert_eq!(saved["theme"], json!("minimal"));
    assert_eq!(saved["separator"], json!(" | "));
    assert_eq!(saved["pet"]["enabled"], json!(false));

    // --data-dir BEFORE sub-action
    let (ct, out_t, err_t) = sb.run(&["pet", "--data-dir", &dd_str, "toggle"], None, &[]);
    assert_eq!(ct, 0, "err={err_t}");
    assert!(out_t.contains("ON"));
    let saved2: Value = serde_json::from_str(&fs::read_to_string(&local_cfg).unwrap()).unwrap();
    assert_eq!(saved2["pet"]["enabled"], json!(true));

    for argv in [
        vec!["pet", "species", "prism", "--data-dir", &dd_str],
        vec!["pet", "style", "inline", "--data-dir", &dd_str],
        vec!["pet", "align", "left", "--data-dir", &dd_str],
        vec!["pet", "position", "below", "--data-dir", &dd_str],
        vec!["pet", "name", "墨酱\x1b]0;bad\x07", "--data-dir", &dd_str],
        vec!["pet", "bubble", "off", "--data-dir", &dd_str],
        vec!["pet", "animate", "off", "--data-dir", &dd_str],
    ] {
        let (c, _, e) = sb.run(&argv, None, &[]);
        assert_eq!(c, 0, "failed {argv:?}: {e}");
    }

    let (cs, out_s, _) = sb.run(
        &["pet", "status", "--json", "--data-dir", &dd_str],
        None,
        &[],
    );
    assert_eq!(cs, 0);
    let info: Value = serde_json::from_str(&out_s).unwrap();
    assert_eq!(info["enabled"], json!(true));
    assert_eq!(info["species"], json!("prism"));
    assert_eq!(info["style"], json!("inline"));
    assert_eq!(info["align"], json!("left"));
    assert_eq!(info["position"], json!("below"));
    assert_eq!(info["name"], json!("墨酱"));
    assert_eq!(info["show_bubble"], json!(false));
    assert_eq!(info["animate"], json!(false));

    let (c_clr, _, _) = sb.run(
        &["pet", "name", "--clear", "--data-dir", &dd_str],
        None,
        &[],
    );
    assert_eq!(c_clr, 0);
    let cleared: Value = serde_json::from_str(&fs::read_to_string(&local_cfg).unwrap()).unwrap();
    assert_eq!(cleared["pet"]["name"], json!(""));

    let (c_all, out_all, err_all) = sb.run(
        &[
            "pet",
            "demo",
            "--species",
            "all",
            "--static",
            "--no-color",
            "--data-dir",
            &dd_str,
        ],
        None,
        &[],
    );
    assert_eq!(c_all, 0, "err={err_all}");
    for sp in SPECIES_LIST {
        assert!(out_all.contains(&format!("[{sp}")));
    }

    let (c_one, out_one, err_one) = sb.run(
        &[
            "pet",
            "demo",
            "--species",
            "gemini",
            "--style",
            "ascii",
            "--static",
            "--no-color",
            "--data-dir",
            &dd_str,
        ],
        None,
        &[],
    );
    assert_eq!(c_one, 0, "err={err_one}");
    assert!(out_one.contains("[gemini · working]"));

    // Preview --no-pet overrides even when AGY_STATUSLINE_PET=1 is set in env
    let (c_prev, out_prev, err_prev) = sb.run(
        &[
            "preview",
            "--scenario",
            "working",
            "--no-pet",
            "--no-color",
            "--width",
            "100",
            "--data-dir",
            &dd_str,
        ],
        None,
        &[("AGY_STATUSLINE_PET", "1")],
    );
    assert_eq!(c_prev, 0, "err={err_prev}");
    assert!(!out_prev.contains("OVERFLOW!"));
    assert_eq!(out_prev.trim().lines().count(), 2);

    // If only <data_dir>/statusline.json exists, pet mutates it instead of shadowing
    fs::remove_file(&local_cfg).unwrap();
    let global_cfg = sb.data_dir.join("statusline.json");
    fs::write(&global_cfg, json!({"theme": "tokyo-night"}).to_string()).unwrap();
    let (c_glob, _, err_glob) = sb.run(&["pet", "off", "--data-dir", &dd_str], None, &[]);
    assert_eq!(c_glob, 0, "err={err_glob}");
    assert!(!local_cfg.exists());
    let g_after: Value = serde_json::from_str(&fs::read_to_string(&global_cfg).unwrap()).unwrap();
    assert_eq!(g_after["pet"]["enabled"], json!(false));
}

#[test]
fn review_regressions_f1_f4_f5_f8_f12_f13_cli_safety() {
    let sb = CliSandbox::new("cli-regressions");
    let dd_str = sb.data_dir.display().to_string();

    // F1 + F8: Huge --width clamped cleanly; string terminal_width respected in preview
    let (cw, out_w, err_w) = sb.run(
        &[
            "preview",
            "--scenario",
            "default",
            "--width",
            "999999999999",
            "--no-color",
            "--data-dir",
            &dd_str,
        ],
        None,
        &[],
    );
    assert_eq!(cw, 0, "err_w={err_w}");
    assert!(out_w.contains("/4096]"), "out_w={out_w}");

    let (c_stw, out_stw, err_stw) = sb.run(
        &[
            "preview",
            "--json-input",
            "-",
            "--no-color",
            "--no-pet",
            "--data-dir",
            &dd_str,
        ],
        Some(&json!({"workspace": {"current_dir": "/tmp/a"}, "terminal_width": "80"}).to_string()),
        &[],
    );
    assert_eq!(c_stw, 0, "err_stw={err_stw}");
    assert!(out_stw.contains("/80]"), "out_stw={out_stw}");

    // F8: Boolean flags reject `=value` (e.g. `uninstall --remove=false` MUST NOT delete statusLine)
    let settings_path = sb.data_dir.join("settings.json");
    fs::write(
        &settings_path,
        json!({"statusLine": {"type": "command", "command": "/bin/true", "enabled": true}})
            .to_string(),
    )
    .unwrap();
    let (c_bf, _, _) = sb.run(
        &["uninstall", "--remove=false", "--data-dir", &dd_str],
        None,
        &[],
    );
    assert_eq!(c_bf, 2);
    let kept: Value = serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert!(kept.get("statusLine").is_some());

    // F5: parse_shell_command handles env flags/assignments, nested wrappers, empty quotes, and PATH lookup
    let (e_empty, _, _) = parse_shell_command("''");
    assert!(e_empty.is_some());
    let (e_env_only, _, _) = parse_shell_command("env");
    assert!(e_env_only.is_some());
    let (e_env1, p_env1, d_env1) = parse_shell_command("env AGY_STATUSLINE_PET=0 /tmp/mybin");
    assert!(e_env1.is_none());
    assert_eq!(p_env1.as_deref(), Some(Path::new("/tmp/mybin")));
    assert!(d_env1);
    let (e_env2, p_env2, d_env2) = parse_shell_command("env -u NO_COLOR /tmp/mybin");
    assert!(e_env2.is_none());
    assert_eq!(p_env2.as_deref(), Some(Path::new("/tmp/mybin")));
    assert!(d_env2);
    let (e_env3, p_env3, d_env3) = parse_shell_command("env python3 '/tmp/my dir/s.py'");
    assert!(e_env3.is_none());
    assert_eq!(p_env3.as_deref(), Some(Path::new("/tmp/my dir/s.py")));
    assert!(!d_env3);

    let (c_empty_cmd, _, _) = sb.run(
        &["install", "--data-dir", &dd_str, "--command", "''"],
        None,
        &[],
    );
    assert_eq!(c_empty_cmd, 1);

    // F5: Bare command name resolved via $PATH in `status --json`
    let path_dir = sb.root.join("bin-on-path");
    fs::create_dir_all(&path_dir).unwrap();
    let bare_link = path_dir.join("agy-statusline-testbin");
    symlink(CliSandbox::bin_path(), &bare_link).unwrap();
    fs::write(
        &settings_path,
        json!({"statusLine": {"type": "command", "command": "agy-statusline-testbin", "enabled": true}}).to_string(),
    )
    .unwrap();
    let new_path = format!(
        "{}:{}",
        path_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let (c_ps, out_ps, _) = sb.run(
        &["status", "--json", "--data-dir", &dd_str],
        None,
        &[("PATH", &new_path)],
    );
    assert_eq!(c_ps, 0);
    let st_ps: Value = serde_json::from_str(&out_ps).unwrap();
    assert_eq!(st_ps["command_exists"], json!(true));
    assert_eq!(st_ps["command_executable"], json!(true));
    assert_eq!(st_ps["points_to_skill_renderer"], json!(true));

    // F12: Dangling settings.json symlink is surfaced as error in status and doctor
    fs::remove_file(&settings_path).unwrap();
    symlink(sb.root.join("does-not-exist.json"), &settings_path).unwrap();
    let (c_ds, out_ds, _) = sb.run(&["status", "--json", "--data-dir", &dd_str], None, &[]);
    assert_eq!(c_ds, 0);
    let st_ds: Value = serde_json::from_str(&out_ds).unwrap();
    assert!(
        st_ds["settings_error"]
            .as_str()
            .unwrap_or("")
            .contains("dangling symlink")
    );
    let (c_dd, out_dd, _) = sb.run(&["doctor", "--data-dir", &dd_str], None, &[]);
    assert_eq!(c_dd, 1);
    assert!(out_dd.contains("dangling symlink"));

    // F13: `pet status` sanitizes raw escape sequences from hand-edited config.local.json
    let local_cfg = sb.fake_skill_root.join("config.local.json");
    fs::write(
        &local_cfg,
        json!({"pet": {"name": "mochi\x1b]0;pwn\x07\nline2"}}).to_string(),
    )
    .unwrap();
    let (c_pstat, out_pstat, _) = sb.run(&["pet", "status", "--data-dir", &dd_str], None, &[]);
    assert_eq!(c_pstat, 0);
    assert!(!out_pstat.contains("\x1b]"));
    assert!(!out_pstat.contains('\x07'));
    assert!(out_pstat.contains("Name         : mochi line2"));

    // F4: doctor does not hang indefinitely when statusLine.command spawns a descendant holding stdout
    fs::remove_file(&settings_path).unwrap();
    let rogue = sb.root.join("rogue.sh");
    fs::write(&rogue, "#!/bin/sh\nsleep 30 &\necho ok\n").unwrap();
    fs::set_permissions(&rogue, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        &settings_path,
        json!({"statusLine": {"type": "command", "command": rogue.display().to_string(), "enabled": true}}).to_string(),
    )
    .unwrap();
    let t0 = std::time::Instant::now();
    let (c_rogue, out_rogue, _) = sb.run(&["doctor", "--data-dir", &dd_str], None, &[]);
    let elapsed = t0.elapsed();
    assert_eq!(c_rogue, 1);
    assert!(elapsed.as_secs() < 12, "doctor hung for {elapsed:?}");
    assert!(out_rogue.contains("timed out"), "out_rogue={out_rogue}");
}
