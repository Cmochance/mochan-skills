use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;
use ui_atlas::query::{
    contains_token, count_lines, has_gpl_license, is_es_whitespace, parse_js_number,
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_ui-atlas")
}

fn fixtures_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
}

fn make_temp_dir(prefix: &str) -> PathBuf {
    let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn run_bin(args: &[&str], envs: &[(&str, &str)]) -> (i32, String, String) {
    let mut cmd = Command::new(bin_path());
    cmd.args(args);
    cmd.env_remove("UI_ATLAS_ROOT");
    cmd.env_remove("UI_ATLAS_CONFIG");
    cmd.env_remove("UI_ATLAS_SKILL_ROOT");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn ui-atlas");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn parity_with_node_query_fixtures_byte_for_byte() {
    let froot = fixtures_root();
    let atlas_dir = froot.join("atlas");
    let expected_dir = froot.join("expected");
    let cases_raw =
        fs::read_to_string(expected_dir.join("cases.json")).expect("read expected/cases.json");
    let cases: Vec<Value> = serde_json::from_str(&cases_raw).expect("parse expected/cases.json");
    assert!(
        cases.len() >= 18,
        "expected at least 18 parity cases, got {}",
        cases.len()
    );

    let atlas_str = atlas_dir.to_string_lossy().into_owned();
    for case in &cases {
        let name = case["name"].as_str().expect("case name");
        let expected_code = case["exitCode"].as_i64().expect("case exitCode") as i32;
        let argv_vals = case["argv"].as_array().expect("case argv");
        let mut args: Vec<String> = vec!["--root".to_string(), atlas_str.clone()];
        for a in argv_vals {
            args.push(a.as_str().expect("argv string").to_string());
        }
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();

        let expected_stdout =
            fs::read_to_string(expected_dir.join(format!("{name}.stdout"))).expect("read stdout");
        let expected_stderr =
            fs::read_to_string(expected_dir.join(format!("{name}.stderr"))).expect("read stderr");

        let (code, stdout, stderr) = run_bin(&arg_refs, &[]);
        assert_eq!(
            code, expected_code,
            "parity case '{name}' exit code mismatch (stderr: {stderr})"
        );
        assert_eq!(
            stdout, expected_stdout,
            "parity case '{name}' stdout mismatch"
        );
        assert_eq!(
            stderr, expected_stderr,
            "parity case '{name}' stderr mismatch"
        );
    }
}

#[test]
fn help_and_version_work_without_atlas_data() {
    let (code, stdout, stderr) = run_bin(&["--help"], &[]);
    assert_eq!(code, 0);
    assert!(stdout.contains("ui-atlas — Progressive lookup CLI"));
    assert!(stdout.contains("doctor [--json]"));
    assert!(stderr.is_empty());

    let (code, stdout, stderr) = run_bin(&["--version"], &[]);
    assert_eq!(code, 0);
    assert!(stdout.starts_with("ui-atlas "));
    assert!(stderr.is_empty());
}

#[test]
fn root_precedence_cli_env_config_and_symlink_rejection() {
    let atlas_dir = fixtures_root().join("atlas");
    let atlas_str = atlas_dir.to_string_lossy().into_owned();
    let tmp = make_temp_dir("ui-atlas-cfg");

    // 1. UI_ATLAS_ROOT works
    let (code, stdout, stderr) = run_bin(&["status"], &[("UI_ATLAS_ROOT", &atlas_str)]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("Mochan UI Atlas Status"));

    // 2. --root overrides broken UI_ATLAS_ROOT
    let missing_dir = tmp.join("does-not-exist");
    let missing_str = missing_dir.to_string_lossy().into_owned();
    let (code, stdout, _) = run_bin(
        &["--root", &atlas_str, "status"],
        &[("UI_ATLAS_ROOT", &missing_str)],
    );
    assert_eq!(code, 0);
    assert!(stdout.contains("Mochan UI Atlas Status"));

    // 3. UI_ATLAS_CONFIG with atlas_root string works
    let cfg_path = tmp.join("config.json");
    let cfg_json = serde_json::json!({ "atlas_root": atlas_str });
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg_json).unwrap()).unwrap();
    let cfg_str = cfg_path.to_string_lossy().into_owned();
    let (code, stdout, stderr) = run_bin(&["status"], &[("UI_ATLAS_CONFIG", &cfg_str)]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("Mochan UI Atlas Status"));

    // 4. UI_ATLAS_ROOT overrides invalid UI_ATLAS_CONFIG
    let bad_cfg = tmp.join("bad.json");
    fs::write(&bad_cfg, "{not valid json").unwrap();
    let bad_cfg_str = bad_cfg.to_string_lossy().into_owned();
    let (code, _, _) = run_bin(
        &["status"],
        &[
            ("UI_ATLAS_ROOT", &atlas_str),
            ("UI_ATLAS_CONFIG", &bad_cfg_str),
        ],
    );
    assert_eq!(code, 0);

    // 5. Invalid JSON config rejected when active
    let (code, _, stderr) = run_bin(&["status"], &[("UI_ATLAS_CONFIG", &bad_cfg_str)]);
    assert_eq!(code, 1);
    assert!(stderr.contains("invalid JSON"));

    // 6. Symlinked config file refused (Unix)
    #[cfg(unix)]
    {
        let link_cfg = tmp.join("link.json");
        std::os::unix::fs::symlink(&cfg_path, &link_cfg).unwrap();
        let link_str = link_cfg.to_string_lossy().into_owned();
        let (code, _, stderr) = run_bin(&["status"], &[("UI_ATLAS_CONFIG", &link_str)]);
        assert_eq!(code, 1);
        assert!(stderr.contains("refusing to load symlinked config file"));

        let (dcode, dstdout, _) = run_bin(&["doctor", "--json"], &[("UI_ATLAS_CONFIG", &link_str)]);
        assert_eq!(dcode, 1);
        let parsed: Value = serde_json::from_str(&dstdout).unwrap();
        assert_eq!(parsed["ok"], Value::Bool(false));
    }

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn skill_root_env_resolves_resources_and_local_config_with_correct_precedence() {
    let atlas_dir = fixtures_root().join("atlas");
    let atlas_str = atlas_dir.to_string_lossy().into_owned();
    let tmp = make_temp_dir("ui-atlas-skill-root");

    // 1. UI_ATLAS_SKILL_ROOT resolves <skill>/resources when config.local.json absent or null
    let skill_a = tmp.join("skill-a");
    let skill_a_res = skill_a.join("resources");
    fs::create_dir_all(&skill_a_res).unwrap();
    fs::copy(atlas_dir.join("index.json"), skill_a_res.join("index.json")).unwrap();
    fs::copy(atlas_dir.join("llms.txt"), skill_a_res.join("llms.txt")).unwrap();
    fs::write(
        skill_a.join("config.example.json"),
        "{\"atlas_root\": null}\n",
    )
    .unwrap();
    let skill_a_str = skill_a.to_string_lossy().into_owned();

    let (code, stdout, stderr) = run_bin(
        &["doctor", "--json"],
        &[("UI_ATLAS_SKILL_ROOT", &skill_a_str)],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let parsed: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(parsed["ok"], Value::Bool(true));
    assert_eq!(
        parsed["source"],
        Value::String("UI_ATLAS_SKILL_ROOT/resources".to_string())
    );
    assert_eq!(
        parsed["skill_dir_source"],
        Value::String("UI_ATLAS_SKILL_ROOT".to_string())
    );

    let (fcode, fstdout, fstderr) = run_bin(
        &["find", "数字滚动"],
        &[("UI_ATLAS_SKILL_ROOT", &skill_a_str)],
    );
    assert_eq!(fcode, 0, "stderr: {fstderr}");
    assert!(fstdout.contains("ola"));

    // 2. config.local.json inside UI_ATLAS_SKILL_ROOT overrides <skill>/resources
    let alt_atlas = tmp.join("alt-atlas");
    fs::create_dir_all(&alt_atlas).unwrap();
    fs::write(
        alt_atlas.join("index.json"),
        r#"{"schemaVersion": 1, "name": "alt", "entries": [], "sources": []}"#,
    )
    .unwrap();
    fs::write(alt_atlas.join("llms.txt"), "# alt\n").unwrap();
    let alt_str = alt_atlas.to_string_lossy().into_owned();
    fs::write(
        skill_a.join("config.local.json"),
        serde_json::to_string_pretty(&serde_json::json!({ "atlas_root": alt_str })).unwrap(),
    )
    .unwrap();

    let (code, stdout, stderr) = run_bin(
        &["doctor", "--json"],
        &[("UI_ATLAS_SKILL_ROOT", &skill_a_str)],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let parsed: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(parsed["ok"], Value::Bool(true));
    assert_eq!(parsed["atlas_root"], Value::String(alt_str.clone()));
    assert!(
        parsed["source"]
            .as_str()
            .unwrap()
            .contains("skill config via UI_ATLAS_SKILL_ROOT")
    );

    // 3. UI_ATLAS_ROOT overrides UI_ATLAS_SKILL_ROOT + its config.local.json
    let (code, stdout, _) = run_bin(
        &["doctor", "--json"],
        &[
            ("UI_ATLAS_SKILL_ROOT", &skill_a_str),
            ("UI_ATLAS_ROOT", &atlas_str),
        ],
    );
    assert_eq!(code, 0);
    let parsed: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(parsed["source"], Value::String("UI_ATLAS_ROOT".to_string()));
    assert_eq!(parsed["atlas_root"], Value::String(atlas_str.clone()));

    // 4. --root overrides UI_ATLAS_ROOT and UI_ATLAS_SKILL_ROOT
    let (code, stdout, _) = run_bin(
        &["--root", &atlas_str, "doctor", "--json"],
        &[
            ("UI_ATLAS_SKILL_ROOT", &skill_a_str),
            ("UI_ATLAS_ROOT", &alt_str),
        ],
    );
    assert_eq!(code, 0);
    let parsed: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(parsed["source"], Value::String("--root".to_string()));
    assert_eq!(parsed["atlas_root"], Value::String(atlas_str));

    // 5. Invalid UI_ATLAS_SKILL_ROOT fails explicitly with clear diagnostic (no silent fallback)
    let missing_skill = tmp.join("no-such-skill-dir");
    let missing_skill_str = missing_skill.to_string_lossy().into_owned();
    let (code, _, stderr) = run_bin(&["status"], &[("UI_ATLAS_SKILL_ROOT", &missing_skill_str)]);
    assert_eq!(code, 1);
    assert!(stderr.contains("UI_ATLAS_SKILL_ROOT"));
    assert!(stderr.contains("does not exist or is not a directory"));

    let (dcode, dstdout, _) = run_bin(
        &["doctor", "--json"],
        &[("UI_ATLAS_SKILL_ROOT", &missing_skill_str)],
    );
    assert_eq!(dcode, 1);
    let parsed: Value = serde_json::from_str(&dstdout).unwrap();
    assert_eq!(parsed["ok"], Value::Bool(false));
    assert!(
        parsed["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "skill_root" && c["ok"] == Value::Bool(false))
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn rejects_unsupported_schema_version_and_doctor_reports_hints() {
    let tmp = make_temp_dir("ui-atlas-schema");
    let atlas_dir = fixtures_root().join("atlas");
    let atlas_str = atlas_dir.to_string_lossy().into_owned();

    // Healthy doctor (text & json)
    let (code, stdout, stderr) = run_bin(&["--root", &atlas_str, "doctor"], &[]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("Mochan UI Atlas Doctor (OK)"));

    let (code, stdout, _) = run_bin(&["--root", &atlas_str, "doctor", "--json"], &[]);
    assert_eq!(code, 0);
    let parsed: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(parsed["ok"], Value::Bool(true));

    // schemaVersion != 1 rejected
    fs::write(
        tmp.join("index.json"),
        r#"{"schemaVersion": 2, "entries": [], "sources": []}"#,
    )
    .unwrap();
    fs::write(tmp.join("llms.txt"), "# ok\n").unwrap();
    let tmp_str = tmp.to_string_lossy().into_owned();

    let (code, _, stderr) = run_bin(&["--root", &tmp_str, "status"], &[]);
    assert_eq!(code, 1);
    assert!(stderr.contains("unsupported schemaVersion 2"));

    let (code, stdout, _) = run_bin(&["--root", &tmp_str, "doctor", "--json"], &[]);
    assert_eq!(code, 1);
    let parsed: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(parsed["ok"], Value::Bool(false));
    assert!(!parsed["hints"].as_array().unwrap().is_empty());

    // Over-budget llms.txt (> 80 lines) flagged by doctor
    fs::write(
        tmp.join("index.json"),
        r#"{"schemaVersion": 1, "entries": [], "sources": []}"#,
    )
    .unwrap();
    let bloated: String = (1..=81).map(|i| format!("line {i}\n")).collect();
    fs::write(tmp.join("llms.txt"), bloated).unwrap();
    let (code, stdout, _) = run_bin(&["--root", &tmp_str, "doctor"], &[]);
    assert_eq!(code, 1);
    assert!(stdout.contains("OVER BUDGET"));
    assert!(stdout.contains("Hints:"));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn equal_score_tiebreaker_sorts_by_id() {
    let tmp = make_temp_dir("ui-atlas-tie");
    let synthetic = serde_json::json!({
        "schemaVersion": 1,
        "name": "tie-test",
        "entries": [],
        "sources": [
            {
                "id": "zeta-lib",
                "name": "Zeta",
                "url": "https://example.com/zeta",
                "scope": "frontend-runtime",
                "domain": "motion",
                "slot": "tween",
                "kinds": ["tween"],
                "frameworks": ["agnostic"],
                "styling": "agnostic",
                "install_mode": "npm",
                "install_hint": "npm i zeta-lib",
                "license": "MIT",
                "pricing": "oss",
                "status": "verified",
                "maintenance": "active",
                "summary": "Shared summary",
                "triggers": ["same-trigger", "t2", "t3"],
                "use_when": ["a"],
                "avoid_when": ["b"],
                "catalog_file": "catalog/motion.json"
            },
            {
                "id": "alpha-lib",
                "name": "Alpha",
                "url": "https://example.com/alpha",
                "scope": "frontend-runtime",
                "domain": "motion",
                "slot": "tween",
                "kinds": ["tween"],
                "frameworks": ["agnostic"],
                "styling": "agnostic",
                "install_mode": "npm",
                "install_hint": "npm i alpha-lib",
                "license": "MIT",
                "pricing": "oss",
                "status": "verified",
                "maintenance": "active",
                "summary": "Shared summary",
                "triggers": ["same-trigger", "t2", "t3"],
                "use_when": ["a"],
                "avoid_when": ["b"],
                "catalog_file": "catalog/motion.json"
            }
        ]
    });
    fs::write(
        tmp.join("index.json"),
        serde_json::to_string_pretty(&synthetic).unwrap(),
    )
    .unwrap();
    fs::write(tmp.join("llms.txt"), "# tie\n").unwrap();
    let tmp_str = tmp.to_string_lossy().into_owned();

    let (code, stdout, stderr) =
        run_bin(&["--root", &tmp_str, "find", "same-trigger", "--json"], &[]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let parsed: Value = serde_json::from_str(&stdout).unwrap();
    let ids: Vec<&str> = parsed["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["alpha-lib", "zeta-lib"]);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn unit_helpers_match_js_edge_cases() {
    assert_eq!(count_lines(""), 0);
    assert_eq!(count_lines("\n"), 0);
    assert_eq!(count_lines("a"), 1);
    assert_eq!(count_lines("a\n"), 1);
    assert_eq!(count_lines("a\nb\n"), 2);

    assert!(has_gpl_license("GPL-3.0"));
    assert!(has_gpl_license("AGPL-3.0-only"));
    assert!(has_gpl_license("MIT OR gpl"));
    assert!(!has_gpl_license("LGPL-2.1"));
    assert!(!has_gpl_license("MIT"));

    // Multiple occurrences where first is mid-word and second is boundary-aligned
    assert!(contains_token("foo3d 3d", "3d"));
    assert!(!contains_token("foo3d", "3d"));
    assert!(contains_token("3d scene", "3d"));
    assert!(contains_token("数字滚动效果", "数字滚动"));

    // ECMAScript whitespace vs U+0085 (NEL)
    assert!(is_es_whitespace('\u{FEFF}'));
    assert!(is_es_whitespace('\u{3000}'));
    assert!(is_es_whitespace('\u{00A0}'));
    assert!(!is_es_whitespace('\u{0085}'));

    // JS Number() semantics
    assert_eq!(parse_js_number(""), 0.0);
    assert_eq!(parse_js_number("\u{FEFF}2\u{FEFF}"), 2.0);
    assert!(parse_js_number("\u{0085}2").is_nan());
    assert_eq!(parse_js_number("1.0"), 1.0);
    assert_eq!(parse_js_number("1e1"), 10.0);
    assert_eq!(parse_js_number("0x2"), 2.0);
    assert_eq!(parse_js_number("0b10"), 2.0);
    assert_eq!(parse_js_number("0o10"), 8.0);
    assert!(parse_js_number("1e400").is_infinite());
    assert!(parse_js_number("inf").is_nan());
    assert!(parse_js_number("abc").is_nan());
}

#[test]
fn load_index_validates_entries_and_sources_shape_and_aligns_missing_fields() {
    let tmp = make_temp_dir("ui-atlas-index-shape");
    let tmp_str = tmp.to_string_lossy().into_owned();
    fs::write(tmp.join("llms.txt"), "# shape\n").unwrap();

    // Positive: valid empty arrays
    fs::write(
        tmp.join("index.json"),
        r#"{"schemaVersion": 1, "entries": [], "sources": []}"#,
    )
    .unwrap();
    let (code, _, stderr) = run_bin(&["--root", &tmp_str, "doctor", "--json"], &[]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let (code, _, _) = run_bin(&["--root", &tmp_str, "status"], &[]);
    assert_eq!(code, 0);

    // Positive: missing entries/sources fields align with Node (`index.entries || []`)
    fs::write(tmp.join("index.json"), r#"{"schemaVersion": 1}"#).unwrap();
    let (code, _, stderr) = run_bin(&["--root", &tmp_str, "doctor", "--json"], &[]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let (code, _, _) = run_bin(&["--root", &tmp_str, "find", "motion"], &[]);
    assert_eq!(code, 0);

    // Negative: entries is not an array
    fs::write(
        tmp.join("index.json"),
        r#"{"schemaVersion": 1, "entries": "nope", "sources": []}"#,
    )
    .unwrap();
    let (code, _, stderr) = run_bin(&["--root", &tmp_str, "find", "x"], &[]);
    assert_eq!(code, 1);
    assert!(stderr.contains("entries must be an array"));
    let (dcode, dstdout, _) = run_bin(&["--root", &tmp_str, "doctor", "--json"], &[]);
    assert_eq!(dcode, 1);
    let parsed: Value = serde_json::from_str(&dstdout).unwrap();
    assert_eq!(parsed["ok"], Value::Bool(false));

    // Negative: sources[0].id is non-string
    fs::write(
        tmp.join("index.json"),
        r#"{"schemaVersion": 1, "entries": [], "sources": [{"id": 7}]}"#,
    )
    .unwrap();
    let (code, _, stderr) = run_bin(&["--root", &tmp_str, "find", "x"], &[]);
    assert_eq!(code, 1);
    assert!(stderr.contains("sources[0].id must be a non-empty string"));
    let (dcode, dstdout, _) = run_bin(&["--root", &tmp_str, "doctor", "--json"], &[]);
    assert_eq!(dcode, 1);
    let parsed: Value = serde_json::from_str(&dstdout).unwrap();
    assert_eq!(parsed["ok"], Value::Bool(false));

    // Negative: entries[0] is not an object
    fs::write(
        tmp.join("index.json"),
        r#"{"schemaVersion": 1, "entries": [null], "sources": []}"#,
    )
    .unwrap();
    let (code, _, stderr) = run_bin(&["--root", &tmp_str, "status"], &[]);
    assert_eq!(code, 1);
    assert!(stderr.contains("entries[0] must be a JSON object"));

    // Negative: entries[0].name is empty
    fs::write(
        tmp.join("index.json"),
        r#"{"schemaVersion": 1, "entries": [{"name": "  "}], "sources": []}"#,
    )
    .unwrap();
    let (code, _, stderr) = run_bin(&["--root", &tmp_str, "status"], &[]);
    assert_eq!(code, 1);
    assert!(stderr.contains("entries[0].name must be a non-empty string"));

    // Negative: --limit overflow above MAX_SAFE_INTEGER is cleanly rejected
    fs::write(
        tmp.join("index.json"),
        r#"{"schemaVersion": 1, "entries": [], "sources": []}"#,
    )
    .unwrap();
    let (code, _, stderr) = run_bin(&["--root", &tmp_str, "find", "--limit", "1e20"], &[]);
    assert_eq!(code, 1);
    assert!(stderr.contains("exceeds maximum supported integer"));

    let _ = fs::remove_dir_all(&tmp);
}
