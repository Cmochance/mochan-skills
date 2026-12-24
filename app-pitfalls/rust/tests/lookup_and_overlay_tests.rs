use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use app_pitfalls::config::{
    ResolvedPaths, read_regular_file_bounded, resolve_default_local_dir_for_os,
};
use app_pitfalls::model::{
    LLMS_MAX_LINES, PitfallEntry, render_llms_txt, serialize_index_pretty, validate_entry,
};
use app_pitfalls::search::{FindOptions, find_entries, show_entry};
use app_pitfalls::store::{
    Layer, LayerFilter, MAX_ADD_INPUT_BYTES, MAX_BUILTIN_INDEX_BYTES, MAX_OVERLAY_BYTES,
    PromoteOptions, StdRenameOps, append_local_entry_with_limits, atomic_write_bytes_with_limit,
    load_index_file, load_store_snapshot, promote_local_entry_with_ops, read_bounded_reader,
};

static TMP_SEQ: AtomicUsize = AtomicUsize::new(0);

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "app-pitfalls-lookup-{label}-{}-{nanos}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    }
    dir
}

fn repo_resources_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("app-pitfalls dir")
        .join("resources")
}

fn sample_entry(id: &str) -> PitfallEntry {
    PitfallEntry {
        id: id.to_string(),
        title: format!("Sample pitfall {id}"),
        summary: format!("Concise summary for {id} background invocation issue"),
        apps: vec![
            "Gemini.app".to_string(),
            "com.google.GeminiMacOS".to_string(),
        ],
        tools: vec!["orca computer".to_string()],
        symptoms: vec!["window list returns empty".to_string()],
        error_signatures: vec![format!("ERR_{}", id.to_uppercase().replace('-', "_"))],
        keywords: vec!["background".to_string(), id.to_string()],
        root_cause: "Target app state machine hides window without restoring".to_string(),
        diagnosis: vec!["Run app-pitfalls doctor --json".to_string()],
        fix_sop: vec!["Use background-safe restore command".to_string()],
        avoid: vec!["Never call activate".to_string()],
        verified_on: "2026-12-24".to_string(),
        source_issue: Some("CHX-174".to_string()),
        in_l0: true,
    }
}

fn setup_fake_checkout(base: &Path, entries: &[PitfallEntry]) -> PathBuf {
    let repo = base.join("main-checkout");
    fs::create_dir_all(repo.join("manifests")).expect("manifests");
    fs::create_dir_all(repo.join("app-pitfalls/rust")).expect("rust");
    fs::create_dir_all(repo.join("app-pitfalls/resources")).expect("resources");
    fs::create_dir_all(repo.join(".git")).expect(".git dir");
    fs::write(repo.join("manifests/modules.json"), "{}\n").expect("modules.json");
    fs::write(
        repo.join("app-pitfalls/SKILL.md"),
        "---\nname: app-pitfalls\ndescription: test\n---\n",
    )
    .expect("SKILL.md");
    fs::write(
        repo.join("app-pitfalls/rust/Cargo.toml"),
        "[package]\nname = \"app-pitfalls\"\nversion = \"0.1.0\"\n",
    )
    .expect("Cargo.toml");
    let idx = serialize_index_pretty(entries).expect("serialize builtin");
    let llms = render_llms_txt(entries).expect("render llms");
    fs::write(repo.join("app-pitfalls/resources/index.json"), idx).expect("index.json");
    fs::write(repo.join("app-pitfalls/resources/llms.txt"), llms).expect("llms.txt");
    repo
}

fn paths_for(builtin_root: PathBuf, local_dir: PathBuf) -> ResolvedPaths {
    ResolvedPaths {
        builtin_root,
        builtin_source: "--root".to_string(),
        local_dir,
        local_source: "--local-dir".to_string(),
        config_path: None,
        skill_dir: None,
        skill_dir_source: None,
    }
}

fn sample_seed(id: &str, apps: &[&str], tools: &[&str], sigs: &[&str]) -> PitfallEntry {
    let mut e = sample_entry(id);
    e.apps = apps.iter().map(|s| (*s).to_string()).collect();
    e.tools = tools.iter().map(|s| (*s).to_string()).collect();
    e.error_signatures = sigs.iter().map(|s| (*s).to_string()).collect();
    e.keywords = sigs.iter().map(|s| (*s).to_string()).collect();
    e
}

fn builtin_or_e2b_resources(tmp: &Path) -> PathBuf {
    let real = repo_resources_dir();
    if real.join("index.json").exists() {
        return real;
    }
    assert_eq!(
        env!("CARGO_MANIFEST_DIR"),
        "/workspace/src",
        "resources/index.json missing outside E2B sandbox"
    );
    let synthetic = tmp.join("e2b-resources");
    fs::create_dir_all(&synthetic).expect("create e2b resources");
    let seeds = vec![
        sample_seed(
            "external-app-zero-focus-steal",
            &["Gemini.app", "Safari"],
            &["orca computer", "osascript"],
            &["activate", "--restore-window", "focus"],
        ),
        sample_seed(
            "gemini-app-minichat-ishidden",
            &["Gemini.app", "com.google.GeminiMacOS"],
            &["orca computer"],
            &["GEMINI_APP_WINDOW_NOT_FOUND", "MinichatState", "isHidden"],
        ),
        sample_seed(
            "gemini-app-sidebar-subtree",
            &["Gemini.app", "com.google.GeminiMacOS"],
            &["orca computer"],
            &["Sidebar", "maxNodes", "Notebooks", "All"],
        ),
        sample_seed(
            "macos-notifyd-fake-screen-lock",
            &["Gemini.app", "Safari"],
            &["orca computer"],
            &["exposes no accessibility window", "notifyd"],
        ),
        sample_seed(
            "orca-computer-no-screenshot",
            &["Gemini.app", "Safari"],
            &["orca computer", "screencapture"],
            &["screencapture", "--no-screenshot"],
        ),
        sample_seed(
            "safari-dirty-draft-beforeunload",
            &["Safari", "com.apple.Safari"],
            &["Safari", "orca computer"],
            &["beforeunload", "location.reload"],
        ),
    ];
    fs::write(
        synthetic.join("index.json"),
        serialize_index_pretty(&seeds).expect("ser"),
    )
    .expect("write index");
    fs::write(
        synthetic.join("llms.txt"),
        render_llms_txt(&seeds).expect("llms"),
    )
    .expect("write llms");
    synthetic
}

#[test]
fn builtin_seed_entries_validate_and_match_llms_txt_byte_for_byte() {
    let tmp = make_temp_dir("builtin-seed");
    let res_dir = builtin_or_e2b_resources(&tmp);
    let entries = load_index_file(&res_dir.join("index.json"), MAX_BUILTIN_INDEX_BYTES, true)
        .expect("load builtin seed index");
    assert_eq!(entries.len(), 6, "must ship 6 seed pitfalls (01..06)");
    for entry in &entries {
        validate_entry(entry, true).unwrap_or_else(|e| panic!("{} invalid: {e}", entry.id));
        assert!(entry.in_l0, "seed {} should be in_l0", entry.id);
    }
    let rendered = render_llms_txt(&entries).expect("render llms.txt");
    assert!(rendered.lines().count() <= LLMS_MAX_LINES);
    let disk_llms = fs::read_to_string(res_dir.join("llms.txt")).expect("read disk llms.txt");
    assert_eq!(
        rendered, disk_llms,
        "disk llms.txt must match render_llms_txt byte-for-byte"
    );
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn search_top1_hits_all_six_seed_pitfalls() {
    let tmp = make_temp_dir("search-top1");
    let res_dir = builtin_or_e2b_resources(&tmp);
    let paths = paths_for(res_dir, tmp.join("missing-local"));
    let snap = load_store_snapshot(&paths).expect("snapshot");
    assert!(
        !paths.local_dir.exists(),
        "readonly snapshot must not create local_dir"
    );

    let cases = [
        (
            "exposes no accessibility window",
            "macos-notifyd-fake-screen-lock",
        ),
        (
            "GEMINI_APP_WINDOW_NOT_FOUND MinichatState",
            "gemini-app-minichat-ishidden",
        ),
        (
            "Sidebar maxNodes Notebooks All",
            "gemini-app-sidebar-subtree",
        ),
        (
            "beforeunload location.reload Safari",
            "safari-dirty-draft-beforeunload",
        ),
        (
            "screencapture --no-screenshot",
            "orca-computer-no-screenshot",
        ),
        (
            "activate --restore-window focus",
            "external-app-zero-focus-steal",
        ),
    ];
    for (query, expected_id) in cases {
        let hits = find_entries(
            &snap,
            &FindOptions {
                query: Some(query.to_string()),
                ..FindOptions::default()
            },
        );
        assert!(!hits.is_empty(), "expected non-empty hits for '{query}'");
        assert_eq!(
            hits[0].entry.id, expected_id,
            "query '{query}' top-1 was '{}' instead of '{expected_id}'",
            hits[0].entry.id
        );
    }
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn layer_filtering_and_local_override_semantics() {
    let tmp = make_temp_dir("layer-override");
    let res_dir = builtin_or_e2b_resources(&tmp);
    let local_dir = tmp.join("local");
    let paths = paths_for(res_dir, local_dir);

    let mut overridden = sample_entry("orca-computer-no-screenshot");
    overridden.title = "Custom local override title".to_string();

    let dup = append_local_entry_with_limits(
        &paths,
        overridden.clone(),
        false,
        MAX_OVERLAY_BYTES,
        5,
        Duration::from_millis(10),
    );
    assert!(dup.unwrap_err().contains("duplicate_id"));

    let replaced = append_local_entry_with_limits(
        &paths,
        overridden,
        true,
        MAX_OVERLAY_BYTES,
        5,
        Duration::from_millis(10),
    )
    .expect("overwrite local");
    assert!(!replaced);

    let snap = load_store_snapshot(&paths).expect("snapshot");
    let b = show_entry(&snap, "orca-computer-no-screenshot", LayerFilter::Builtin).expect("b");
    assert_eq!(b.layer, Layer::Builtin);
    assert!(!b.overrides_builtin);
    assert_ne!(b.entry.title, "Custom local override title");

    let l = show_entry(&snap, "orca-computer-no-screenshot", LayerFilter::Local).expect("l");
    assert_eq!(l.layer, Layer::Local);
    assert!(l.overrides_builtin);
    assert_eq!(l.entry.title, "Custom local override title");

    let a = show_entry(&snap, "orca-computer-no-screenshot", LayerFilter::All).expect("a");
    assert_eq!(a.layer, Layer::Local);
    assert!(a.overrides_builtin);
    assert_eq!(a.entry.title, "Custom local override title");

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn default_local_dir_and_validation_reject_controls_bidi_and_secrets() {
    let home = Path::new("/tmp/mock-home");
    assert_eq!(
        resolve_default_local_dir_for_os(false, home, Some("/opt/xdg-data"), None),
        PathBuf::from("/opt/xdg-data/mochan-skills/app-pitfalls")
    );
    assert_eq!(
        resolve_default_local_dir_for_os(false, home, Some("relative/xdg"), None),
        PathBuf::from("/tmp/mock-home/.local/share/mochan-skills/app-pitfalls")
    );
    assert_eq!(
        resolve_default_local_dir_for_os(true, home, None, Some("C:\\LocalData")),
        PathBuf::from("C:\\LocalData")
            .join("mochan-skills")
            .join("app-pitfalls")
    );
    assert_eq!(
        resolve_default_local_dir_for_os(true, home, None, Some("  ")),
        home.join("AppData")
            .join("Local")
            .join("mochan-skills")
            .join("app-pitfalls")
    );

    let mut bad_ctrl = sample_entry("ctrl-check");
    bad_ctrl.summary = "line1\nline2".to_string();
    assert!(validate_entry(&bad_ctrl, false).is_err());

    let mut bad_bidi = sample_entry("bidi-check");
    bad_bidi.title = "safe\u{202E}reversed".to_string();
    assert!(validate_entry(&bad_bidi, false).is_err());

    let mut bad_zw = sample_entry("zw-check");
    bad_zw.title = "zero\u{200B}width".to_string();
    assert!(validate_entry(&bad_zw, false).is_err());

    // Runtime-constructed fake secrets (avoid static literals in source)
    let fake_secrets = [
        format!("{}{}", "sk-", "AbCdEfGhIjKlMnOpQrStUvWx"),
        format!("{}{}", "lin_api_", "1234567890abcdef123456"),
        format!("{}{}", "ghp_", "abcdefghijklmnopqrstuvwxyz1234567890"),
        format!("{}{}", "AKIA", "IOSFODNN7EXAMPLE"),
        format!("{}{}{}", "-----BEGIN ", "RSA ", "PRIVATE KEY-----"),
        format!(
            "{}.{}.{}",
            "eyJhbGciOiJIUzI1NiJ9AAAA",
            "eyJzdWIiOiIxMjM0NTY3ODkwIn0",
            "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV"
        ),
        format!("{} {}", "Bearer", "tok_0123456789abcdefghijkl"),
    ];
    for (idx, secret) in fake_secrets.iter().enumerate() {
        let mut e = sample_entry(&format!("sec-case-{idx}"));
        e.root_cause = format!("leaked token {secret}");
        let err = validate_entry(&e, false).expect_err("must reject secret");
        assert!(err.contains("secret_detected"), "case {idx}: {err}");
    }
}

#[test]
fn byte_limits_enforced_for_overlay_stdin_and_promote_dry_run() {
    let tmp = make_temp_dir("byte-limits");
    let local_dir = tmp.join("local");
    let entry = sample_entry("size-edge");
    let exact_len = serialize_index_pretty(std::slice::from_ref(&entry))
        .expect("serialize")
        .len();

    let repo = setup_fake_checkout(&tmp, &[sample_entry("seed-one")]);
    let paths = paths_for(repo.join("app-pitfalls/resources"), local_dir.clone());

    append_local_entry_with_limits(
        &paths,
        entry.clone(),
        false,
        exact_len,
        5,
        Duration::from_millis(10),
    )
    .expect("exact overlay limit succeeds");
    let before_overlay = fs::read(local_dir.join("overlay.json")).expect("read overlay");

    let err = append_local_entry_with_limits(
        &paths,
        sample_entry("size-edge-2"),
        false,
        exact_len,
        5,
        Duration::from_millis(10),
    )
    .expect_err("exceeding overlay limit must fail");
    assert!(err.contains("size_limit_exceeded") || err.contains("too_large"));
    assert_eq!(
        fs::read(local_dir.join("overlay.json")).expect("after overlay"),
        before_overlay
    );

    let before_idx = fs::read(repo.join("app-pitfalls/resources/index.json")).expect("idx");
    let merged_len = serialize_index_pretty(&[sample_entry("seed-one"), entry])
        .expect("merged ser")
        .len();
    let p_ok = promote_local_entry_with_ops(
        &paths,
        &PromoteOptions {
            repo_root: &repo,
            id: "size-edge",
            in_l0_override: None,
            prune_local: false,
            dry_run: true,
            max_builtin_bytes: merged_len,
            max_overlay_bytes: MAX_OVERLAY_BYTES,
            lock_attempts: 5,
            lock_retry_delay: Duration::from_millis(10),
        },
        &StdRenameOps,
    )
    .expect("dry-run at exact merged_len succeeds");
    assert!(p_ok.dry_run);

    let p_err = promote_local_entry_with_ops(
        &paths,
        &PromoteOptions {
            repo_root: &repo,
            id: "size-edge",
            in_l0_override: None,
            prune_local: false,
            dry_run: true,
            max_builtin_bytes: merged_len - 1,
            max_overlay_bytes: MAX_OVERLAY_BYTES,
            lock_attempts: 5,
            lock_retry_delay: Duration::from_millis(10),
        },
        &StdRenameOps,
    )
    .expect_err("dry-run at merged_len - 1 must enforce max_builtin_bytes");
    assert!(
        p_err.contains("builtin_index_size_limit_exceeded"),
        "got: {p_err}"
    );
    assert_eq!(
        fs::read(repo.join("app-pitfalls/resources/index.json")).expect("idx after"),
        before_idx
    );

    let oversized = vec![b'a'; MAX_ADD_INPUT_BYTES + 1];
    let r_err = read_bounded_reader(Cursor::new(oversized), MAX_ADD_INPUT_BYTES)
        .expect_err("oversized stdin must fail");
    assert!(r_err.contains("input_too_large"));

    let dst = tmp.join("bound.txt");
    atomic_write_bytes_with_limit(&dst, b"12345", 5, 0o600, &StdRenameOps).expect("== limit");
    assert_eq!(
        read_regular_file_bounded(&dst, 5).expect("== limit"),
        "12345"
    );
    assert!(atomic_write_bytes_with_limit(&dst, b"123456", 5, 0o600, &StdRenameOps).is_err());
    assert_eq!(fs::read(&dst).expect("unchanged"), b"12345");

    let _ = fs::remove_dir_all(&tmp);
}
