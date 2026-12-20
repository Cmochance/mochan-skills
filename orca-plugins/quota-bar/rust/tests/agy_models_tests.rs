use rusqlite::Connection;
use serde_json::{Value, json};
use std::fs::{self, File};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "qb-models-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn var(mut n: usize) -> Vec<u8> {
    let mut data = vec![];
    while n >= 128 {
        data.push((n as u8) | 0x80);
        n >>= 7;
    }
    data.push(n as u8);
    data
}
fn field(id: usize, v: &[u8]) -> Vec<u8> {
    let mut data = var(id * 8 + 2);
    data.extend(var(v.len()));
    data.extend(v);
    data
}
fn model(name: &str) -> Vec<u8> {
    field(1, &field(19, name.as_bytes()))
}
fn db(file: &Path, names: &[&str]) {
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let conn = Connection::open(file).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS gen_metadata(idx INTEGER PRIMARY KEY,data BLOB);BEGIN;",
    )
    .unwrap();
    for name in names {
        conn.execute("INSERT INTO gen_metadata(data) VALUES(?1)", [model(name)])
            .unwrap();
    }
    conn.execute_batch("COMMIT").unwrap();
}
fn stamp(file: &Path, sec: u64) {
    File::options()
        .write(true)
        .open(file)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(sec))
        .unwrap();
}

#[test]
fn models_only_cli_is_local_and_preserves_quota_fallback() {
    let tmp = Temp::new();
    db(
        &tmp.0.join(".gemini/antigravity-cli/conversations/local.db"),
        &["gemini-4-neon-s"],
    );
    let orca = tmp.0.join("Library/Application Support/orca");
    fs::create_dir_all(&orca).unwrap();
    let readings = json!({"series":{"local|antigravity|A|gemini-5h":{"points":[[1770000000,34]]}}});
    fs::write(orca.join("orca-usage-readings.json"), readings.to_string()).unwrap();
    for mode in ["--models-only", "--cached-only"] {
        let out = Command::new(env!("CARGO_BIN_EXE_quota-bar-probe"))
            .env_clear()
            .env("HOME", &tmp.0)
            .env("XDG_DATA_HOME", tmp.0.join("Library/Application Support"))
            .env("ORCA_CLI_COMMAND", "missing")
            .env("PATH", &tmp.0)
            .args(["collect", mode, "--enable-agy-model", "true"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{mode} rejected");
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(v["items"].get("agy-model").is_none());
        assert_eq!(
            v["items"]["antigravity"]["text"],
            "\u{e900} 66/-- · --/--* · neon-s"
        );
        assert_eq!(v["ag_model_badge"], "neon-s");
    }
}

use AgModelSelectionV1::*;
use quota_bar_probe::{
    SystemClock,
    agy_models::*,
    cache::{load_cache, update_cache_locked},
    collect_all,
    format::{compose_antigravity_item, format_antigravity_item},
    http_curl::*,
    model::*,
    orca_accounts::*,
};
fn paths(root: &Path) -> ProbePaths {
    ProbePaths {
        telemetry_snapshot_file: root.join("cache/telemetry-snapshot-v1.json"),
        telemetry_cursors_file: root.join("cache/telemetry-cursors-v1.json"),
        telemetry_archive_file: root.join("cache/telemetry-archive-v1.json"),
        orca_profile_db: root.join("orca/profile-state.db"),
        orca_session_db: root.join("orca/agent-session-domain.db"),
        orca_orchestration_db: root.join("orca/orchestration.db"),
        orca_agy_sessions_dir: root.join("orca/agy-sessions"),
        agy_cli_dir: root.join("antigravity-cli"),
        kiro_sessions_dir: root.join("kiro/sessions"),
        cache_file: root.join("cache/cache-v1.json"),
        runtime_dir: root.join("cache"),
        orca_usage_readings: root.join("orca/orca-usage-readings.json"),
        agy_quota_snapshot: root.join("antigravity-cli/cache/quota_snapshot.json"),
        orca_bin: Some("/synthetic/orca".into()),
        codex_session_dirs: vec![],
        codex_auth_files: vec![],
        kiro_db_path: root.join("kiro.db"),
        opencode_db_path: root.join("opencode.db"),
        opencode_config_path: root.join("opencode.json"),
        e2b_config_path: root.join("e2b/config.json"),
    }
}
fn slot(root: &Path, sid: &str) -> PathBuf {
    root.join("orca/agy-sessions")
        .join(sha256_hex_32(sid.as_bytes()))
        .join("conversations/s1.db")
}
fn bind(root: &Path, sid: &str, account: &str) {
    let domain = root.join("orca/agent-session-domain.db");
    let c = Connection::open(domain).unwrap();
    c.execute_batch("CREATE TABLE IF NOT EXISTS agent_session_records(session_id TEXT PRIMARY KEY,record_json TEXT);").unwrap();
    let row = json!({"provider":"antigravity","launchedAccount":{"accountId":account,"email":"hidden@example.invalid"}});
    c.execute(
        "INSERT OR REPLACE INTO agent_session_records VALUES(?1,?2)",
        (sid, row.to_string()),
    )
    .unwrap();
}
fn tag(id: &str) -> u64 {
    hash_account_tag("antigravity", id)
}
fn scan(p: &ProbePaths) -> PersistedModelStatsV1 {
    collect_model_stats(p, &SystemClock, Instant::now() + Duration::from_secs(10))
}
const BASE: &str = "gemini-4-neon";
const S: &str = "gemini-4-neon-s";
const A: &str = "gemini-4-neon-a";
const CARBON: &str = "gemini-4-carbon";

#[test]
fn test_sha256_vectors_wire_scanner_3mb_blob_and_corrupt_frames() {
    for (msg, expected) in [
        ("", "e3b0c44298fc1c149afbf4c8996fb924"),
        ("abc", "ba7816bf8f01cfea414140de5dae2223"),
        (
            "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
            "248d6a61d20638b8e5c026930c3e6039",
        ),
        (
            "123e4567-e89b-12d3-a456-426614174000",
            "986c0dc956dc822b5d8f698661b9eb1e",
        ),
    ] {
        assert_eq!(sha256_hex_32(msg.as_bytes()), expected);
    }
    let mut chat = field(1, b"prompt");
    chat.extend(field(2, &vec![0; 3 * 1024 * 1024]));
    chat.extend(field(21, b"requested alias"));
    assert!(extract_chat_actual_model(&field(1, &chat)).is_none());
    for name in [BASE, S, ""] {
        chat.extend(field(19, name.as_bytes()));
    }
    let mut frame = field(2, b"skip");
    frame.extend(field(1, &chat));
    assert_eq!(extract_chat_actual_model(&frame).as_deref(), Some(S));
    for invalid in [
        model(""),
        vec![10, 3, 1],
        vec![11],
        vec![12],
        vec![15],
        vec![128; 11],
        field(1, &[10, 255, 255, 255, 255, 255, 255, 255, 255, 255, 1]),
        model(&"a".repeat(129)),
        model("foo\u{202e}bar"),
    ] {
        assert!(extract_chat_actual_model(&invalid).is_none());
    }
    assert!(extract_chat_actual_model(&vec![1; 32 * 1024 * 1024 + 1]).is_none());
}

#[test]
fn test_parse_model_route_all_families_heuristics_and_tail_preserving_truncation() {
    for (raw, label) in [
        (BASE, "neon·base"),
        (A, "neon-a"),
        (S, "neon-s"),
        (CARBON, "carbon·base"),
        ("gemini-4-hydrogen-tiered-high", "hydrogen-tiered-high"),
        ("gemini-4-argon-trial", "argon-trial"),
        ("gemini-3.8-flash-n", "3.8-flash-n"),
        ("gemini-pro-orchestrator-g1-pro", "pro-orchestrator-g1-pro"),
        ("claude-opus-5-5-medium", "opus-5-5-medium"),
        ("claude-future-9-7-x", "future-9-7-x"),
        ("gemini-5-xenon-ultra", "5-xenon-ultra"),
        ("other-123", "other-123·base"),
        ("future", "future·base"),
    ] {
        let route = parse_model_route(raw).unwrap();
        assert_eq!(route.badge_label, label);
        assert_eq!(route.has_variant_suffix, !label.ends_with("·base"));
    }
    for (raw, family, suffix, has_variant_suffix, label) in [
        ("gemini-helium", "helium", "base", false, "helium·base"),
        (
            "gemini-helium-minimal",
            "helium",
            "-minimal",
            true,
            "helium-minimal",
        ),
        ("gemini-helium-low", "helium", "-low", true, "helium-low"),
        (
            "gemini-helium-medium",
            "helium",
            "-medium",
            true,
            "helium-medium",
        ),
        ("gemini-helium-high", "helium", "-high", true, "helium-high"),
        (
            "gemini-helium-xhigh",
            "helium",
            "-xhigh",
            true,
            "helium-xhigh",
        ),
        // Synthetic compound-suffix regression case for unversioned gemini-helium family
        (
            "gemini-helium-tiered-high",
            "helium",
            "-tiered-high",
            true,
            "helium-tiered-high",
        ),
    ] {
        let route = parse_model_route(raw).unwrap();
        assert_eq!(route.family, family, "family mismatch for {raw}");
        assert_eq!(route.suffix, suffix, "suffix mismatch for {raw}");
        assert_eq!(
            route.has_variant_suffix, has_variant_suffix,
            "has_variant_suffix mismatch for {raw}"
        );
        assert_eq!(route.badge_label, label, "badge_label mismatch for {raw}");
    }
    let tmp = Temp::new();
    let long = format!("gemini-4-{}-tiered-high", "x".repeat(60));
    let generic = parse_model_route(&format!("{}-tiered-high", "x".repeat(60))).unwrap();
    assert_eq!(generic.suffix, "-high");
    assert!(generic.badge_label.ends_with("…-tiered-high"));
    db(
        &tmp.0.join("antigravity-cli/conversations/local.db"),
        &[BASE, S, A, A, CARBON, &long],
    );
    let summary = summarize_scope(&scan(&paths(&tmp.0)), LOCAL_CLI_ACCOUNT_TAG);
    assert_eq!(summary.total, 6);
    let a = summary.entries.iter().find(|r| r.raw_model == A).unwrap();
    assert_eq!(a.count, 2);
    assert!((a.total_pct - 100. / 3.).abs() < 0.001);
    assert_eq!(a.family_pct, 50.);
    let cfg_only_model = CollectConfig {
        enable_agy: false,
        enable_agy_model: true,
        ..Default::default()
    };
    let q_empty = format_antigravity_item(None, false, &cfg_only_model, 0);
    let (item, _, badge, tip) = compose_antigravity_item(&q_empty, Some(&summary), &cfg_only_model);
    assert!(item.text.ends_with("…-tiered-high") && item.text.chars().count() <= 64);
    assert_eq!(item.tone, StatusTone::Success);
    assert!(badge.as_deref().unwrap().ends_with("…-tiered-high"));
    assert!(tip.as_deref().unwrap().contains("模型统计"));
    let (empty_item, _, _, _) = compose_antigravity_item(&q_empty, None, &cfg_only_model);
    for tooltip in [&item.tooltip, &empty_item.tooltip] {
        assert!(tooltip.contains("模型统计"));
        assert!(!tooltip.contains(concat!("后", "缀")));
    }
    assert_eq!(empty_item.text, "\u{e900} --");
    // Merged quota + model preserves diagnostic on quota tooltip
    let cfg_both = CollectConfig {
        enable_agy: true,
        enable_agy_model: true,
        ..Default::default()
    };
    let mut q_diag = format_antigravity_item(None, true, &cfg_both, 0);
    q_diag.tooltip = "Unavailable (cli_unavailable)".into();
    let (merged, q_body, m_badge, m_tip) =
        compose_antigravity_item(&q_diag, Some(&summary), &cfg_both);
    assert!(merged.text.starts_with("\u{e900} --/-- · --/-- · "));
    assert!(merged.text.chars().count() <= 64);
    assert!(
        merged
            .tooltip
            .starts_with("Unavailable (cli_unavailable) | ")
    );
    assert_eq!(q_body.as_deref(), Some("--/-- · --/--"));
    assert!(m_badge.is_some() && m_tip.is_some());
    for name in ["", " ", "m\u{200b}", "neon\ns"] {
        assert!(parse_model_route(name).is_none());
    }
}

struct Fake<'a> {
    calls: AtomicUsize,
    reply: Option<Value>,
    switch: Option<&'a ProbePaths>,
}
impl SubprocessRunner for Fake<'_> {
    fn run(
        &self,
        _: &str,
        args: &[&str],
        _: &[(&str, &str)],
        _: Option<&[u8]>,
        _: Duration,
    ) -> Result<ProcessOutput, ProbeErrorCode> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(args, ["account", "list", "--json"]);
        if let Some(p) = self.switch {
            let c = update_cache_locked(&p.cache_file, |c| {
                c.switch(ProviderTab::Antigravity, tag("B"), 200)
            })
            .unwrap();
            record_ag_selection_switch(p, Bound(tag("B")), c.ag_switch_epoch);
        }
        let data = self.reply.as_ref().expect("no subprocess");
        Ok(ProcessOutput {
            status_code: Some(0),
            stdout: data.to_string().into_bytes(),
            ..Default::default()
        })
    }
}
impl HttpClient for Fake<'_> {
    fn send(&self, _: &CurlRequest, _: Duration) -> Result<HttpResponse, ProbeErrorCode> {
        panic!("no HTTP")
    }
}
fn fake(id: Value) -> Fake<'static> {
    Fake {
        calls: AtomicUsize::new(0),
        switch: None,
        reply: Some(json!({"ok":true,"result":{"antigravity":{"selectedAccountId":id}}})),
    }
}
#[test]
fn test_collect_output_json_key_agy_model_and_three_state_selection_concurrency() {
    assert_eq!(LOCAL_CLI_ACCOUNT_TAG, tag("local-cli"));
    for state in [Unknown, Unbound, Bound(tag("A"))] {
        assert_eq!(
            serde_json::from_value::<AgModelSelectionV1>(serde_json::to_value(state).unwrap())
                .unwrap(),
            state
        );
    }
    let tmp = Temp::new();
    let p = paths(&tmp.0);
    db(&slot(&tmp.0, "sid-a"), &[S]);
    bind(&tmp.0, "sid-a", "A");
    db(&slot(&tmp.0, "sid-b"), &[CARBON]);
    bind(&tmp.0, "sid-b", "B");
    db(&tmp.0.join("antigravity/conversations/global.db"), &[A]);
    let cfg = CollectConfig {
        enable_agy: false,
        enable_agy_model: true,
        enable_kiro: false,
        enable_codex: false,
        ..Default::default()
    };
    let run = |cfg: &CollectConfig, f: &Fake<'_>| collect_all(cfg, &p, &SystemClock, f, f);
    let f = fake(json!("A"));
    let out = serde_json::to_value(run(&cfg, &f)).unwrap();
    assert_eq!(f.calls.load(Ordering::SeqCst), 1);
    assert!(out["items"].get("agy-model").is_none());
    assert_eq!(out["items"]["antigravity"]["tone"], "success");
    assert_eq!(out["items"]["antigravity"]["text"], "\u{e900} neon-s");
    assert_eq!(out["ag_model_badge"], "neon-s");
    assert!(
        load_cache(&p.cache_file)
            .unwrap_or_default()
            .ag_account_tag
            .is_none()
    );
    let slow = Fake {
        switch: Some(&p),
        ..fake(json!("A"))
    };
    assert_eq!(
        run(&cfg, &slow).items.antigravity.text,
        "\u{e900} carbon·base"
    );
    assert_eq!(
        load_cached_model_stats(&p).unwrap().selection,
        Bound(tag("B"))
    );
    assert_eq!(
        run(&cfg, &fake(json!(7))).items.antigravity.tone,
        StatusTone::Neutral
    );
    assert_eq!(
        run(&cfg, &fake(json!(null))).items.antigravity.text,
        "\u{e900} neon-a"
    );
    assert_eq!(load_cached_model_stats(&p).unwrap().selection, Unbound);
    let no_calls = Fake {
        reply: None,
        ..fake(json!(null))
    };
    for cached_only in [true, false] {
        let fast = CollectConfig {
            cached_only,
            models_only: !cached_only,
            ..cfg.clone()
        };
        assert_eq!(
            run(&fast, &no_calls).items.antigravity.text,
            "\u{e900} neon-a"
        );
        assert!(
            !run(
                &CollectConfig {
                    enable_agy_model: false,
                    ..fast
                },
                &no_calls
            )
            .items
            .antigravity
            .visible
        );
    }
    assert_eq!(no_calls.calls.load(Ordering::SeqCst), 0);
}
#[test]
fn test_slot_reattribution_on_static_db_deletion_pruning_truncation_reset_and_budget_continuation()
{
    let tmp = Temp::new();
    let p = paths(&tmp.0);
    let file = slot(&tmp.0, "test-session");
    db(&file, &[S, A, S]);
    let local = LOCAL_CLI_ACCOUNT_TAG;
    assert_eq!(summarize_scope(&scan(&p), local).total, 3);
    bind(&tmp.0, "test-session", "account-A");
    let t = tag("account-A");
    let s = scan(&p);
    assert_eq!(summarize_scope(&s, t).total, 3);
    assert_eq!(summarize_scope(&s, local).total, 0);
    let domain = Connection::open(tmp.0.join("orca/agent-session-domain.db")).unwrap();
    domain.execute_batch("BEGIN EXCLUSIVE").unwrap();
    assert_eq!(summarize_scope(&scan(&p), t).total, 3);
    drop(domain);
    Connection::open(&file)
        .unwrap()
        .execute_batch("DELETE FROM gen_metadata WHERE idx>1;")
        .unwrap();
    stamp(&file, 100);
    assert_eq!(summarize_scope(&scan(&p), t).total, 1);
    fs::remove_file(&file).unwrap();
    let many = tmp.0.join("antigravity-cli/conversations/big.db");
    db(&many, &[S; 145]);
    let partial = collect_model_stats(&p, &SystemClock, Instant::now());
    assert_eq!(summarize_scope(&partial, t).total, 1);
    assert_eq!(summarize_scope(&partial, local).total, 64);
    assert!(
        partial
            .dbs
            .values()
            .any(|d| d.incomplete && d.last_valid_idx == 64)
    );
    let next = scan(&p);
    assert_eq!(summarize_scope(&next, t).total, 0);
    assert_eq!(summarize_scope(&next, local).total, 145);
    assert!(next.dbs.values().all(|d| !d.incomplete));
    assert_eq!(summarize_scope(&scan(&p), local).total, 145);
    let path = p.cache_file.with_file_name("agy-model-stats-v1.json");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let body = fs::read_to_string(&path).unwrap();
    for private in [
        "test-session",
        "account-A",
        "hidden@example.invalid",
        "big.db",
        "/conversations",
    ] {
        assert!(!body.contains(private));
    }
    for corrupt in [vec![b'x'; 512 * 1024 + 1], b"{}".to_vec()] {
        fs::write(&path, corrupt).unwrap();
        assert_eq!(summarize_scope(&scan(&p), local).total, 145);
    }
}

#[test]
fn test_order_independent_latest_model_symlink_rejection_and_models_tab_action_guards() {
    for (x, y) in [("a.db", "z.db"), ("z.db", "a.db")] {
        let tmp = Temp::new();
        let p = paths(&tmp.0);
        let dir = tmp.0.join("antigravity-cli/conversations");
        let older = dir.join(x);
        let newer = dir.join(y);
        db(&older, &[A]);
        db(&newer, &[S]);
        stamp(&older, 1);
        stamp(&newer, 2);
        let latest = || {
            summarize_scope(&scan(&p), LOCAL_CLI_ACCOUNT_TAG)
                .latest_model
                .unwrap()
        };
        assert_eq!(latest(), S);
        db(&older, &[""]);
        stamp(&older, 3);
        assert_eq!(latest(), S);
        Connection::open(&older)
            .unwrap()
            .execute(
                "UPDATE gen_metadata SET data=? WHERE idx=2",
                [model(CARBON)],
            )
            .unwrap();
        stamp(&older, 4);
        assert_eq!(latest(), CARBON);
        symlink(&older, dir.join("bad.db")).unwrap();
        for ext in ["-wal", "-shm", "-journal"] {
            let file = dir.join(format!("bad{ext}.db"));
            db(&file, &[BASE]);
            symlink(&older, dir.join(format!("bad{ext}.db{ext}"))).unwrap();
        }
        assert_eq!(summarize_scope(&scan(&p), LOCAL_CLI_ACCOUNT_TAG).total, 3);
        let f = Fake {
            reply: None,
            ..fake(json!(null))
        };
        let h = Host {
            paths: &p,
            cfg: &CollectConfig::default(),
            clock: &SystemClock,
            runner: &f,
            http: &f,
        };
        assert_eq!(
            select_orca_account(&h, &Accounts::default(), ProviderTab::Models, "A"),
            Err(AccountError::InvalidSelection)
        );
        assert_eq!(
            open_provider_login_terminal(&h, ProviderTab::Models),
            Err(AccountError::InvalidSelection)
        );
        assert_eq!(f.calls.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn model_view_defaults_to_badge_scope_and_exposes_no_account_ids_in_its_selector() {
    use quota_bar_probe::popover_html::PopoverStateJson;
    let tmp = Temp::new();
    let p = paths(&tmp.0);
    db(&slot(&tmp.0, "sid"), &[BASE, S]);
    bind(&tmp.0, "sid", "private-id");
    db(&tmp.0.join("antigravity/conversations/global.db"), &[A]);
    let stats = scan(&p);
    let cache = update_cache_locked(&p.cache_file, |c| {
        c.switch(ProviderTab::Antigravity, tag("private-id"), 11)
    })
    .unwrap();
    let list = parse_accounts(
        &json!({"result":{"antigravity":{"selectedAccountId":"private-id","accounts":[{"id":"private-id","email":"test@example.invalid"}]}}}),
    );
    let page = PopoverStateJson::new(
        ProviderTab::Models,
        &CollectConfig::default(),
        &cache,
        &list,
        42,
        true,
    )
    .with_model_stats(&stats, &cache, &list)
    .model_stats;
    let selected = format!("{:016x}", tag("private-id"));
    assert_eq!(page["selected"], selected);
    assert!(!page.to_string().contains("private-id"));
    let scopes = page["scopes"].as_array().unwrap();
    assert_eq!(scopes.len(), 2);
    for scope in scopes {
        if scope["id"] == selected {
            assert_eq!(scope["latest_model"], S);
            assert_eq!(scope["total"], 2);
        } else {
            assert_eq!(scope["label"], "Local CLI / IDE");
            assert_eq!(scope["latest_model"], A);
            assert_eq!(scope["total"], 1);
        }
    }
}

#[test]
fn reject_private_model_values_and_skip_oversize_writes_without_losing_in_memory_totals() {
    let tmp = Temp::new();
    let p = paths(&tmp.0);
    let f = tmp.0.join("antigravity-cli/conversations/local.db");
    db(
        &f,
        &[
            S,
            "private@example.invalid",
            "123e4567-e89b-12d3-a456-426614174000",
            "/Users/fake/test",
        ],
    );
    let s = scan(&p);
    assert_eq!(summarize_scope(&s, LOCAL_CLI_ACCOUNT_TAG).total, 1);
    let path = ModelStatsPaths::from_probe_paths(&p).stats;
    let before = fs::read(&path).unwrap();
    let mut c = Connection::open(&f).unwrap();
    let tx = c.transaction().unwrap();
    for i in 0..4500 {
        let raw = format!("gemini-4-{}-{i}", "x".repeat(110));
        tx.execute("INSERT INTO gen_metadata(data) VALUES(?)", [model(&raw)])
            .unwrap();
    }
    tx.commit().unwrap();
    let s = scan(&p);
    assert_eq!(summarize_scope(&s, LOCAL_CLI_ACCOUNT_TAG).total, 4501);
    assert_eq!(fs::read(&path).unwrap(), before);
}
