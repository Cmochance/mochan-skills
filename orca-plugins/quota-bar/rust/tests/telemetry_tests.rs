use quota_bar_probe::{
    http_curl::*,
    model::*,
    orca_accounts::*,
    popover_html::{SubView, UiAction},
    telemetry_cache as tc,
    telemetry_model::*,
};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};
const NOW: i64 = 1800000000000;
const SECRET: &str = "SECRET_PII_SENTINEL_9941";
struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "qb-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("orca")).unwrap();
        Self(root)
    }
    fn paths(&self) -> ProbePaths {
        let root = &self.0;
        ProbePaths {
            telemetry_snapshot_file: root.join("runtime/telemetry-snapshot-v1.json"),
            telemetry_cursors_file: root.join("runtime/telemetry-cursors-v1.json"),
            telemetry_archive_file: root.join("runtime/telemetry-archive-v1.json"),
            orca_profile_db: root.join("orca/profile-state.db"),
            orca_session_db: root.join("orca/agent-session-domain.db"),
            orca_orchestration_db: root.join("orca/orchestration.db"),
            orca_agy_sessions_dir: root.join("orca/agy-sessions"),
            agy_cli_dir: root.join("agy"),
            kiro_sessions_dir: root.join("kiro/sessions"),
            runtime_dir: root.join("runtime"),
            orca_bin: None,
            cache_file: root.join("runtime/cache-v1.json"),
            agy_quota_snapshot: root.join("agy/cache/quota_snapshot.json"),
            orca_usage_readings: root.join("orca/readings.json"),
            codex_session_dirs: vec![root.join("codex/sessions")],
            codex_auth_files: vec![],
            kiro_db_path: root.join("none"),
            opencode_db_path: root.join("opencode/opencode.db"),
            opencode_config_path: root.join("opencode/opencode.json"),
            e2b_config_path: root.join("e2b/config.json"),
        }
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
struct NoCalls;
impl SubprocessRunner for NoCalls {
    fn run(
        &self,
        _: &str,
        _: &[&str],
        _: &[(&str, &str)],
        _: Option<&[u8]>,
        _: Duration,
    ) -> Result<ProcessOutput, ProbeErrorCode> {
        panic!("unexpected subprocess")
    }
}
impl HttpClient for NoCalls {
    fn send(&self, _: &CurlRequest, _: Duration) -> Result<HttpResponse, ProbeErrorCode> {
        panic!("unexpected network")
    }
}
#[test]
fn test_cli_provider_arg_and_window_action_isolation() {
    use ProviderTab::*;
    for t in [Antigravity, Models, Codex, Kiro, OpenCode, Session] {
        assert_eq!(ProviderTab::from_arg(t.key()), Some(t))
    }
    assert_eq!(
        quota_bar_probe::run_cli(["popover-open", "--provider", "other"]),
        2
    );
    let t = Temp::new();
    let p = t.paths();
    let cfg = CollectConfig::default();
    let h = Host {
        paths: &p,
        cfg: &cfg,
        runner: &NoCalls,
        http: &NoCalls,
        clock: &SystemClock,
    };
    assert_eq!(
        select_orca_account(&h, &Accounts::default(), Session, "A"),
        Err(AccountError::InvalidSelection)
    );
    for tab in [Antigravity, OpenCode, Session] {
        assert_eq!(
            open_provider_login_terminal(&h, tab),
            Err(AccountError::InvalidSelection)
        )
    }
    assert_eq!(
        select_orca_account(&h, &Accounts::default(), OpenCode, "A"),
        Err(AccountError::InvalidSelection)
    );
    assert!(
        !UiAction::Select {
            provider: Codex,
            id: "A".into()
        }
        .allowed(Session, SubView::ContextWindow)
    );
    assert!(!UiAction::Login { provider: Kiro }.allowed(Codex, SubView::Quota));
    assert!(
        !UiAction::SetSubView {
            view: SubView::Quota
        }
        .allowed(Session, SubView::ContextWindow)
    );
    assert!(
        UiAction::SetSubView {
            view: SubView::SessionStats
        }
        .allowed(Session, SubView::ContextWindow)
    );
    assert_eq!(
        sha256_hex_prefix32("abc"),
        "ba7816bf8f01cfea414140de5dae2223"
    );
}
fn write_line(path: &Path, v: Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    writeln!(
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap(),
        "{v}"
    )
    .unwrap();
}
fn json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}
fn focus(p: &ProbePaths, id: &str, rev: u64, provider: &str, native: &str) {
    let c = Connection::open(&p.orca_profile_db).unwrap();
    c.execute_batch("PRAGMA journal_mode=WAL;CREATE TABLE IF NOT EXISTS profile_state_document_parts(domain TEXT,part_key TEXT,payload TEXT,PRIMARY KEY(domain,part_key)); CREATE TABLE IF NOT EXISTS profile_state_document_parts_meta(domain TEXT PRIMARY KEY,revision INTEGER)").unwrap();
    c.execute(
        "INSERT OR REPLACE INTO profile_state_document_parts_meta VALUES('workspaceSession',?)",
        [rev],
    )
    .unwrap();
    for (k, v) in [
        (json!(["activeWorktreeId"]), json!("w")),
        (json!(["activeTabIdByWorktree", "w"]), json!("tab")),
        (
            json!(["unifiedTabs", "w"]),
            json!([{"id":"tab","contentType":"agent-session","entityId":id,"label":SECRET}]),
        ),
    ] {
        c.execute(
            "INSERT OR REPLACE INTO profile_state_document_parts VALUES('workspaceSession',?,?)",
            [k.to_string(), v.to_string()],
        )
        .unwrap();
    }
    let c = Connection::open(&p.orca_session_db).unwrap();
    c.execute_batch("CREATE TABLE IF NOT EXISTS agent_session_records(session_id TEXT PRIMARY KEY,record_json TEXT, adopted_native_id TEXT);CREATE INDEX IF NOT EXISTS native_id ON agent_session_records(adopted_native_id);").unwrap();
    c.execute("INSERT OR REPLACE INTO agent_session_records VALUES(?,?,?)",[id,&json!({"provider":provider,"conversationName":SECRET,"conversationNameSource":"prompt","launchedAccount":{"accountId":"test-A","email":"hidden@example.invalid"}}).to_string(),native]).unwrap();
}
fn refresh(p: &ProbePaths) {
    tc::refresh(p, None, false, NOW, Instant::now() + Duration::from_secs(5)).unwrap();
}
fn cx(f: &Path, time: i64, kind: &str, mut v: Value) {
    v["type"] = json!(kind);
    write_line(
        f,
        json!({"timestamp":NOW+time,"type":if kind.contains("tool_call"){"response_item"}else{"event_msg"},"payload":v}),
    )
}
fn first(f: &Path) {
    write_line(
        f,
        json!({"type":"session_meta","payload":{"id":"native-a","title":SECRET}}),
    );
    cx(f, -9000, "task_started", json!({"turn_id":"t"}));
    cx(
        f,
        -8000,
        "custom_tool_call",
        json!({"call_id":"call","input":SECRET}),
    );
    cx(
        f,
        -6000,
        "custom_tool_call_output",
        json!({"call_id":"call"}),
    );
    let usage = json!({"input_tokens":200,"cached_input_tokens":50,"output_tokens":100,"reasoning_output_tokens":45,"total_tokens":300});
    cx(
        f,
        -5000,
        "token_count",
        json!({"turn_id":"t","info":{"last_token_usage":usage,"total_token_usage":usage}}),
    );
    write_line(
        f,
        json!({"type":"token_usage_record","timestamp":NOW-5000,"payload":{"turn_id":"t","usage":usage}}),
    );
}
fn last(f: &Path) {
    cx(
        f,
        -4000,
        "task_complete",
        json!({"duration_ms":5000,"time_to_first_token_ms":1000}),
    )
}
fn cursor(p: &ProbePaths) -> Value {
    json(&p.telemetry_cursors_file)["files"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap()
        .clone()
}
fn snap(p: &ProbePaths) -> Value {
    json(&p.telemetry_snapshot_file)
}
fn clean(p: &ProbePaths) {
    use std::os::unix::fs::PermissionsExt;
    for path in [
        &p.telemetry_archive_file,
        &p.telemetry_cursors_file,
        &p.telemetry_snapshot_file,
    ] {
        let text = fs::read_to_string(path).unwrap();
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        for v in [
            SECRET,
            "test-A",
            "hidden@example.invalid",
            "native-a",
            "user-prompt",
            "/sessions/",
        ] {
            assert!(!text.contains(v), "{v}")
        }
    }
}
#[test]
fn test_turn_boundary_cursor_split_tool_speed_rotation_truncation_and_focus_fence() {
    let tmp = Temp::new();
    let p = tmp.paths();
    focus(&p, "a", 5, "codex", "native-a");
    let f = p.codex_session_dirs[0].join("rollout-native-a.jsonl");
    first(&f);
    refresh(&p);
    assert_eq!(cursor(&p)["safe_byte_offset"], 0);
    assert_eq!(cursor(&p)["cursor_epoch"], 1);
    assert_eq!(snap(&p)["active_session"]["pages"][0]["requests"], 1);
    last(&f);
    refresh(&p);
    assert_eq!(
        cursor(&p)["safe_byte_offset"],
        fs::metadata(&f).unwrap().len()
    );
    let v = snap(&p);
    assert_eq!(v["session_badge"]["average_tps"], 50.);
    assert_eq!(v["session_badge"]["cache_hit_pct"], 25.);
    assert_eq!(v["active_session"]["pages"][0]["thinking"], 45);
    assert_eq!(v["active_session"]["pages"][0]["visible"], 55);
    assert_eq!(
        json(&p.telemetry_archive_file)["events"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    clean(&p);
    fs::write(&f, "").unwrap();
    last(&f);
    refresh(&p);
    assert_eq!(cursor(&p)["cursor_epoch"], 2);
    // Ensure the stale process really scanned new data from a nonzero
    // epoch-2 offset; an unchanged file would skip prepare() altogether.
    let epoch_two_offset = cursor(&p)["safe_byte_offset"].as_u64().unwrap();
    assert!(epoch_two_offset > 0);
    cx(&f, -2000, "task_started", json!({"turn_id":"stale"}));
    last(&f);
    let stale = tc::scan(
        &p,
        None,
        false,
        NOW,
        Instant::now() + Duration::from_secs(4),
    )
    .unwrap();
    let next = f.with_extension("tmp");
    first(&next);
    last(&next);
    fs::rename(&next, &f).unwrap();
    refresh(&p);
    assert_eq!(cursor(&p)["cursor_epoch"], 3);
    focus(&p, "b", 6, "codex", "native-b");
    tc::refresh(&p, None, true, NOW, Instant::now() + Duration::from_secs(3)).unwrap();
    tc::commit(&p, stale, NOW).unwrap();
    assert_eq!(cursor(&p)["cursor_epoch"], 3);
    assert_eq!(
        cursor(&p)["safe_byte_offset"],
        fs::metadata(&f).unwrap().len()
    );
    assert_eq!(snap(&p)["committed_focus_rev"], 6);
    assert_eq!(
        snap(&p)["session_badge"]["title"],
        public_title(ProviderTab::Codex, "b")
    );
    assert!(snap(&p)["session_badge"]["average_tps"].is_null());
    fs::remove_file(&p.telemetry_cursors_file).unwrap();
    refresh(&p);
    assert_eq!(
        json(&p.telemetry_archive_file)["events"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}
#[test]
fn test_kiro_5d_codex_reasoning_weighted_totals_and_evidence_attribution() {
    use quota_bar_probe::{telemetry_codex as c, telemetry_kiro as k};
    assert_eq!(k::est_tok_code_cjk("代码 test{}"), 5);
    assert_eq!(k::thinking("...", 1086), 102);
    assert_eq!(k::thinking(&"a".repeat(1000), 1086), 260);
    assert_eq!(k::cache_prefix(200, Some(150), Some(1), 300001), 150);
    assert_eq!(k::cache_prefix(200, Some(150), Some(1), 300002), 0);
    assert_eq!(k::dedupe_delegated_credits(12., 3.), 9.);
    assert_eq!(
        c::usage(
            &json!({"output_tokens":100,"reasoning_output_tokens":40}),
            false
        )
        .generated,
        140
    );
    assert_eq!(
        c::usage(
            &json!({"output_tokens":100,"reasoning_output_tokens":40}),
            true
        )
        .generated,
        100
    );
    let tmp = Temp::new();
    let p = tmp.paths();
    let id = "sess_01234567-89ab-cdef-1234-0123456789ab";
    focus(&p, "a", 1, "kiro", id);
    let file = p
        .kiro_sessions_dir
        .join("ws")
        .join(id)
        .join("messages.jsonl");
    let send = |t: i64, v: Value| write_line(&file, json!({"timestamp":NOW+t,"payload":v}));
    send(-9000, json!({"type":"turn_start","turnId":"turn"}));
    send(
        -8000,
        json!({"type":"assistant","operationType":"Say","content":"a".repeat(385)}),
    );
    send(
        -7500,
        json!({"type":"assistant","operationType":"Reasoning","content":"...","reasoningSignature":"A".repeat(1448)}),
    );
    send(
        -7000,
        json!({"type":"tool_call","toolCallId":"tool","args":{}}),
    );
    send(
        -5000,
        json!({"type":"tool_result","toolCallId":"tool","content":SECRET}),
    );
    send(
        -4500,
        json!({"type":"session_metadata","key":"creditSplit","value":{"main":1,"delegated":1,"auxiliary":0.5}}),
    );
    send(
        -4200,
        json!({"type":"session_metadata","key":"contextUsage","value":{"usagePercentage":10.0}}),
    );
    refresh(&p);
    assert_eq!(cursor(&p)["safe_byte_offset"], 0);
    send(
        -4000,
        json!({"type":"usage_summary","elapsedTime":5000,"contextBreakdown":{"window":{"sizeTokens":200000}}}),
    );
    send(-3500, json!({"type":"turn_end"}));
    refresh(&p);
    let v = snap(&p);
    let page = &v["active_session"]["pages"][0];
    assert_eq!(page["fresh"], 20000);
    assert_eq!(page["thinking"], 102);
    assert_eq!(page["timed_ms"], 3000);
    assert_eq!(page["direct_cost_usd"], 0.1);
    assert!(page["average_ttft"].is_null());
    assert_eq!(page["estimated_cache"], true);
    let e = json(&p.telemetry_archive_file);
    assert_eq!(
        e["events"][0]["account_tag"],
        hash_account_tag("kiro", "test-A")
    );
    clean(&p);
    let e1 = CompactRequestEvent {
        fresh: 20,
        cached: 80,
        generated: 150,
        timed_ms: 1000,
        timed_gen: 150,
        ..Default::default()
    };
    let e2 = CompactRequestEvent {
        provider: ProviderTab::Kiro,
        fresh: 900,
        generated: 80,
        timed_ms: 2000,
        timed_gen: 80,
        ..Default::default()
    };
    let totals = quota_bar_probe::telemetry_analytics::stats(&[&e1, &e2]);
    assert_eq!(totals.cache_hit_pct, Some(8.));
    assert_eq!(totals.average_tps, Some(76.7));
    assert!(totals.estimated_tps);
}
#[test]
fn test_cached_only_precomputed_fallback_and_existing_contract() {
    let tmp = Temp::new();
    let p = tmp.paths();
    fs::write(
        &p.orca_usage_readings,
        json!({"series":{"local|antigravity|A|gemini-5h":{"points":[[1770000000,34]]}}})
            .to_string(),
    )
    .unwrap();
    let cfg = CollectConfig {
        enable_codex: false,
        enable_kiro: false,
        ..Default::default()
    };
    let run = |fast| {
        quota_bar_probe::collect_all(
            &CollectConfig {
                cached_only: fast,
                ..cfg.clone()
            },
            &p,
            &SystemClock,
            &NoCalls,
            &NoCalls,
        )
    };
    quota_bar_probe::cache::update_cache_locked(&p.cache_file, |c| {
        c.switch(
            ProviderTab::Antigravity,
            hash_account_tag("antigravity", "A"),
            1,
        )
    })
    .unwrap();
    assert!(run(false).items.antigravity.text.contains("66/--"));
    fs::remove_file(&p.orca_usage_readings).unwrap();
    assert!(run(true).items.antigravity.text.contains("66/--"));
    quota_bar_probe::cache::update_cache_locked(&p.cache_file, |c| {
        c.unbind(ProviderTab::Antigravity, 2)
    })
    .unwrap();
    assert!(!run(true).items.antigravity.text.contains("66/--"));
}
#[test]
fn test_20k_archive_perf_90d_heatmap_retention_and_zero_pii_persistence() {
    let tmp = Temp::new();
    let p = tmp.paths();
    let f = p.codex_session_dirs[0].join("rollout-native-a.jsonl");
    focus(&p, "a", 1, "codex", "native-a");
    fs::create_dir_all(f.parent().unwrap()).unwrap();
    let mut writer = std::io::BufWriter::new(fs::File::create(&f).unwrap());
    for i in 0..20000 {
        writeln!(writer,"{}",json!({"timestamp":NOW-1000000+i,"type":"token_usage_record","payload":{"turn_id":i.to_string(),"model":"gpt-5","usage":{"input_tokens":70,"output_tokens":32,"total_tokens":102},"prompt":SECRET}})).unwrap();
    }
    drop(writer);
    last(&f);
    refresh(&p);
    assert_eq!(
        json(&p.telemetry_archive_file)["events"]
            .as_array()
            .unwrap()
            .len(),
        20000
    );
    clean(&p);
    let t = Instant::now();
    let r = quota_bar_probe::collect_all(
        &CollectConfig {
            cached_only: true,
            ..Default::default()
        },
        &p,
        &SystemClock,
        &NoCalls,
        &NoCalls,
    );
    assert!(r.items.session.text.contains("0.0%"));
    let elapsed = t.elapsed();
    eprintln!("cached-only 20k: {elapsed:?}");
    assert!(elapsed < Duration::from_millis(if cfg!(debug_assertions) { 50 } else { 10 }));
    assert!(quota_bar_probe::telemetry_analytics::outside_retention(
        NOW - 91 * 86400000,
        NOW
    ));
    let out = Command::new(env!("CARGO_BIN_EXE_quota-bar-probe"))
        .env_clear()
        .env("HOME", &tmp.0)
        .args(["popover-open", "--provider", "bogus"])
        .status()
        .unwrap();
    assert_eq!(out.code(), Some(2));
}

fn var(mut n: u64) -> Vec<u8> {
    let mut b = Vec::new();
    while n >= 128 {
        b.push((n as u8) | 128);
        n >>= 7
    }
    b.push(n as u8);
    b
}
fn field(n: u64, b: &[u8]) -> Vec<u8> {
    [var(8 * n + 2), var(b.len() as u64), b.to_vec()].concat()
}
fn int(n: u64, x: u64) -> Vec<u8> {
    [var(8 * n), var(x)].concat()
}
#[test]
fn ag_native_wire_wins_over_transcript_and_bot_remains_separate() {
    let tmp = Temp::new();
    let p = tmp.paths();
    focus(&p, "b", 1, "codex", "child");
    focus(&p, "a", 2, "antigravity", "native-a");
    let g = Connection::open(&p.orca_orchestration_db).unwrap();
    g.execute_batch("CREATE TABLE dispatch_contexts(creator_orca_session_id TEXT,assignee_orca_session_id TEXT);INSERT INTO dispatch_contexts VALUES('a','b');CREATE TABLE worker_dock_delegations(source TEXT,target TEXT);INSERT INTO worker_dock_delegations VALUES('a','b'),('b','a')").unwrap();
    let f = p.codex_session_dirs[0].join("rollout-child.jsonl");
    write_line(&f, json!({"type":"session_meta","payload":{"id":"child"}}));
    cx(
        &f,
        -10000,
        "token_count",
        json!({"turn_id":"child","info":{"last_token_usage":{"input_tokens":20,"output_tokens":40,"total_tokens":60}}}),
    );
    last(&f);
    let base = p.orca_agy_sessions_dir.join(sha256_hex_prefix32("a"));
    fs::create_dir_all(base.join("conversations")).unwrap();
    let db = Connection::open(base.join("conversations/native-a.db")).unwrap();
    db.execute_batch("CREATE TABLE gen_metadata(idx INTEGER PRIMARY KEY,data BLOB);CREATE TABLE steps(idx INTEGER PRIMARY KEY,step_type INTEGER,metadata BLOB);").unwrap();
    let groups = [
        "System Prompt",
        "Subagents",
        "Skills",
        "Rules",
        "Unspecified",
        "Tools",
        "Chat Messages",
    ]
    .map(|s| field(1, &[field(1, s.as_bytes()), int(4, 20)].concat()))
    .concat();
    let context = field(
        9,
        &field(
            10,
            &[int(1, 140), field(3, &groups), int(4, 200000)].concat(),
        ),
    );
    let usage = field(
        4,
        &[int(2, 25), int(3, 100), int(5, 75), int(9, 40), int(10, 60)].concat(),
    );
    let chat = [
        field(1, SECRET.as_bytes()),
        usage,
        context,
        field(11, &int(2, 500000000)),
        field(12, &int(1, 2)),
        field(19, b"gemini-4-neon"),
        field(21, b"requested-alias"),
    ]
    .concat();
    let generation = [field(1, &chat), int(2, 1)].concat();
    db.execute("INSERT INTO gen_metadata VALUES(1,?)", [generation])
        .unwrap();
    db.execute(
        "INSERT INTO steps VALUES(1,1,?)",
        [field(1, &int(1, (NOW / 1000) as u64 - 1))],
    )
    .unwrap();
    let log = base.join("brain/native-a/.system_generated/logs/transcript.jsonl");
    write_line(
        &log,
        json!({"type":"USER_INPUT","content":SECRET,"timestamp":NOW-3000}),
    );
    write_line(
        &log,
        json!({"type":"PLANNER_RESPONSE","input_tokens":25,"output_tokens":100,"model":"requested-alias","timestamp":NOW-1200}),
    );
    for _ in 0..2 {
        refresh(&p);
        let s = snap(&p);
        assert_eq!(s["providers"]["antigravity"].as_array().unwrap().len(), 1);
        let active = &s["active_session"];
        assert_eq!(active["pages"].as_array().unwrap().len(), 3);
        assert_eq!(active["pages"][0]["requests"], 2);
        assert_eq!(active["pages"][1]["steps"], 2);
        let c = &active["cards"][0]["context"]["categories"];
        assert_eq!(c.as_array().unwrap().len(), 7);
        assert_eq!(
            c.as_array()
                .unwrap()
                .iter()
                .map(|r| r["tokens"].as_u64().unwrap())
                .sum::<u64>(),
            100
        );
        assert_eq!(s["session_badge"]["cache_hit_pct"], 75.);
        assert_eq!(s["session_badge"]["average_tps"], 50.);
        assert_eq!(s["session_badge"]["estimated_tps"], false);
        assert_eq!(s["session_badge"]["model"], "gemini-4-neon");
        assert_eq!(active["pages"][1]["average_ttft"], 500.);
        clean(&p);
    }
}
#[test]
fn global_cli_without_evidence_stays_unattributed_in_spite_of_selected_account() {
    let tmp = Temp::new();
    let p = tmp.paths();
    let f = p.codex_session_dirs[0].join("rollout-native-a.jsonl");
    first(&f);
    last(&f);
    let a = parse_accounts(
        &json!({"result":{"codex":{"activeAccountId":"A","accounts":[{"id":"A","email":"hidden@example.invalid"}]}}}),
    );
    tc::refresh(
        &p,
        Some(&a),
        false,
        NOW,
        Instant::now() + Duration::from_secs(3),
    )
    .unwrap();
    let archive = json(&p.telemetry_archive_file);
    assert!(archive["events"][0]["account_tag"].is_null());
    assert!(snap(&p)["active_session"].is_null());
    clean(&p);
}

#[test]
fn loss_of_profile_focus_never_displays_the_last_account_or_session() {
    let tmp = Temp::new();
    let p = tmp.paths();
    focus(&p, "a", 9, "codex", "native-a");
    let f = p.codex_session_dirs[0].join("rollout-native-a.jsonl");
    first(&f);
    last(&f);
    refresh(&p);
    assert_eq!(tc::badge(&p).unwrap().average_tps, Some(50.));
    fs::rename(&p.orca_profile_db, p.orca_profile_db.with_extension("gone")).unwrap();
    refresh(&p);
    assert!(tc::badge(&p).is_none());
    assert!(snap(&p)["active_session"].is_null());
    assert_eq!(snap(&p)["providers"]["codex"].as_array().unwrap().len(), 1);
}

#[test]
fn integration_action_matrix_and_source_identity() {
    use ProviderTab::{
        Antigravity as A, Codex as C, Kiro as K, Models as M, OpenCode as O, Session as S,
    };
    use SubView::*;
    use quota_bar_probe::{
        popover_html::poll_snapshot, telemetry_orca_session::parse_agent_provider,
    };
    for tab in [A, M, C, K, O, S] {
        assert_eq!(
            parse_agent_provider(tab.key()),
            matches!(tab, A | C | K | O).then_some(tab)
        );
        for v in [Quota, Analytics, Models, ContextWindow, SessionStats] {
            assert_eq!(
                v.width(),
                if matches!(v, Quota | Models) {
                    440.
                } else {
                    540.
                }
            );
            let valid = matches!(
                (tab, v),
                (A, Quota | Analytics | Models)
                    | (C | K, Quota | Analytics)
                    | (O, Analytics)
                    | (S, ContextWindow | SessionStats)
            );
            assert_eq!(v.valid(tab), valid);
            for p in [A, M, C, K, O, S] {
                assert_eq!(
                    UiAction::Login { provider: p }.allowed(tab, v),
                    valid && v == Quota && p == tab && matches!(p, C | K)
                );
                assert_eq!(
                    UiAction::Select {
                        provider: p,
                        id: "x".into()
                    }
                    .allowed(tab, v),
                    valid && v == Quota && p == tab && matches!(p, A | C)
                );
            }
            for view in [Quota, Analytics, Models, ContextWindow, SessionStats] {
                assert_eq!(
                    UiAction::SetSubView { view }.allowed(tab, v),
                    valid && view.valid(tab)
                );
            }
            assert_eq!(
                UiAction::Refresh.allowed(tab, v),
                valid && matches!(v, Quota | Models)
            );
            assert_eq!(
                UiAction::RefreshTelemetry.allowed(tab, v),
                valid && matches!(v, Analytics | ContextWindow | SessionStats)
            );
            assert_eq!(
                UiAction::Dropdown { open: true }.allowed(tab, v),
                valid && matches!(v, Analytics | Models)
            );
            if valid {
                assert!(UiAction::Dropdown { open: false }.allowed(tab, v));
            }
        }
    }
    let mut id = Some("A".to_string());
    assert!(!poll_snapshot(true, &mut id, || panic!(
        "menu must defer file checks"
    )));
    assert_eq!(id.as_deref(), Some("A"));
    assert!(poll_snapshot(false, &mut id, || Some("B".into())));
    assert!(!poll_snapshot(false, &mut id, || Some("B".into())));
}
#[test]
fn integration_conflicting_fast_flags_exit_two() {
    for args in [
        ["collect", "--cached-only", "--models-only"],
        ["collect", "--models-only", "--force-refresh"],
        ["collect", "--force-refresh", "--cached-only"],
    ] {
        assert_eq!(quota_bar_probe::run_cli(args), 2);
    }
    for f in ["--models-only", "--cached-only", "--force-refresh"] {
        assert_eq!(quota_bar_probe::run_cli(["refresh-session", f]), 2);
    }
}

fn create_opencode_v2(path: &Path, with_part: bool) -> Connection {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let c = Connection::open(path).unwrap();
    let mut ddl = String::from(
        "PRAGMA journal_mode=WAL;
        CREATE TABLE session_v2(id TEXT PRIMARY KEY, parent_id TEXT, fork_session_id TEXT, time_created INTEGER, time_updated INTEGER);
        CREATE TABLE session_message(id TEXT PRIMARY KEY, session_id TEXT, type TEXT, data TEXT, time_created INTEGER, time_updated INTEGER);",
    );
    if with_part {
        ddl.push_str("CREATE TABLE session_part(id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, type TEXT, data TEXT, time_created INTEGER, time_updated INTEGER);");
    }
    c.execute_batch(&ddl).unwrap();
    c
}

#[test]
fn test_snapshot_v04_smooth_upgrade_and_focus_fence() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = Temp::new();
    let p = tmp.paths();
    fs::create_dir_all(&p.runtime_dir).unwrap();
    // Legacy v0.4.0 2-line header + legacy numeric slot 7 in providers
    let legacy = format!(
        "{{\"session_badge\":{{\"title\":\"codex #aaaaaaaa\",\"model\":\"gpt-5\",\"cache_hit_pct\":50.0,\"average_tps\":40.0,\"estimated_cache\":false,\"estimated_tps\":true,\"used\":100,\"window\":400000}},\n\"committed_focus_rev\":9,\"active_session\":{{\"title\":\"codex #aaaaaaaa\",\"cards\":[],\"pages\":[]}},\"updated_at_ms\":{NOW},\n\"providers\":{{\"codex\":[[{NOW},null,\"gpt-5\",100,60,40,0.001,0.0005,false]]}}}}"
    );
    fs::write(&p.telemetry_snapshot_file, legacy).unwrap();
    fs::set_permissions(
        &p.telemetry_snapshot_file,
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();

    assert_eq!(tc::badge(&p).unwrap().average_tps, Some(40.0));
    assert!(tc::opencode_badge(&p).is_none());
    let header_view = tc::view(&p, false);
    assert_eq!(header_view["committed_focus_rev"], 9);
    let parsed: TelemetrySnapshotV1 = tc::snapshot(&p);
    assert_eq!(parsed.committed_focus_rev, 9);
    assert_eq!(parsed.providers["codex"].len(), 1);
    assert_eq!(parsed.providers["codex"][0].7, None);
    assert!(!parsed.providers["codex"][0].8);

    // A stale focus revision 4 scan committed against v0.4.0 snapshot must not downgrade committed_focus_rev 9
    focus(&p, "older", 4, "codex", "native-old");
    let stale_scan = tc::scan(
        &p,
        None,
        false,
        NOW,
        Instant::now() + Duration::from_secs(3),
    )
    .unwrap();
    focus(&p, "newer", 9, "codex", "native-new");
    tc::commit(&p, stale_scan, NOW).unwrap();
    assert_eq!(snap(&p)["committed_focus_rev"], 9);
    assert_eq!(snap(&p)["session_badge"]["title"], "codex #aaaaaaaa");
}

#[test]
fn test_opencode_v2_split_and_v1_inclusive_exact_calculation_and_privacy() {
    let tmp = Temp::new();
    let p = tmp.paths();
    let c = create_opencode_v2(&p.opencode_db_path, true);
    let t0 = NOW - 10_000;
    c.execute(
        "INSERT INTO session_v2 VALUES('ses_main', NULL, NULL, ?1, ?2)",
        (t0, t0 + 5000),
    )
    .unwrap();
    c.execute(
        "INSERT INTO session_message VALUES('m_user', 'ses_main', 'user', ?1, ?2, ?2)",
        (json!({"content": SECRET}).to_string(), t0),
    )
    .unwrap();
    let msg_data = json!({
        "model": {"id": "google/gemini-4-hydrogen", "providerID": "google-vertex"},
        "cost": 0,
        "tokens": {"input": 1000, "output": 100, "reasoning": 20, "cache": {"read": 4000, "write": 500}},
        "time": {"created": t0 + 1000, "firstToken": t0 + 1400, "streamed": t0 + 2400, "completed": t0 + 5000},
        "error": null,
        "content": SECRET
    });
    c.execute(
        "INSERT INTO session_message VALUES('m_asst', 'ses_main', 'assistant', ?1, ?2, ?3)",
        (msg_data.to_string(), t0 + 1000, t0 + 5000),
    )
    .unwrap();
    // Overlapping tool intervals [2200, 3200] & [2700, 4200] -> merged 2000ms
    c.execute(
        "INSERT INTO session_part VALUES('p1', 'm_asst', 'ses_main', 'tool', ?1, ?2, ?3)",
        (
            json!({"time": {"created": t0 + 2000, "ran": t0 + 2200, "completed": t0 + 3200}, "input": SECRET}).to_string(),
            t0 + 2000,
            t0 + 3200,
        ),
    )
    .unwrap();
    c.execute(
        "INSERT INTO session_part VALUES('p2', 'm_asst', 'ses_main', 'tool', ?1, ?2, ?3)",
        (
            json!({"time": {"created": t0 + 2600, "ran": t0 + 2700, "completed": t0 + 4200}, "output": SECRET}).to_string(),
            t0 + 2600,
            t0 + 4200,
        ),
    )
    .unwrap();
    // Incomplete empty-usage message without error should be skipped
    c.execute(
        "INSERT INTO session_message VALUES('m_streaming', 'ses_main', 'assistant', ?1, ?2, ?2)",
        (
            json!({"model": {"id": "gemini-4-hydrogen"}, "tokens": {}}).to_string(),
            t0 + 5100,
        ),
    )
    .unwrap();
    // Malformed JSON row should be skipped cleanly
    c.execute(
        "INSERT INTO session_message VALUES('m_bad', 'ses_main', 'assistant', '{broken', ?1, ?1)",
        [t0 + 5200],
    )
    .unwrap();
    drop(c);

    focus(&p, "oc-main", 1, "opencode", "ses_main");
    refresh(&p);

    let archive = json(&p.telemetry_archive_file);
    let events = archive["events"].as_array().unwrap();
    assert_eq!(events.len(), 1);
    let ev = &events[0];
    assert_eq!(ev["provider"], "opencode");
    assert_eq!(ev["fresh"], 1500);
    assert_eq!(ev["cached"], 4000);
    assert_eq!(ev["visible"], 100);
    assert_eq!(ev["thinking"], 20);
    assert_eq!(ev["generated"], 120);
    assert_eq!(ev["ttft"], 400);
    assert_eq!(ev["tool_ms"], 2000);
    assert_eq!(ev["tools"], 2);
    assert_eq!(ev["timed_ms"], 1000);
    assert_eq!(ev["timed_gen"], 120);
    assert_eq!(ev["error"], false);

    let s = snap(&p);
    assert_eq!(s["opencode_badge"]["tokens_30d"], 5620);
    assert_eq!(s["opencode_badge"]["requests_30d"], 1);
    assert_eq!(tc::opencode_badge(&p).unwrap().tokens_30d, 5620);
    assert_eq!(s["session_badge"]["average_tps"], 120.0);
    assert_eq!(s["session_badge"]["estimated_tps"], false);
    let page = &s["active_session"]["pages"][1];
    assert!((page["direct_cost_usd"].as_f64().unwrap() - 0.00345).abs() < 1e-8);
    assert_eq!(page["turns"], 1);
    assert_eq!(page["steps"], 2);
    clean(&p);

    // Backfill previously streaming empty-usage message once completed
    let c_upd = Connection::open(&p.opencode_db_path).unwrap();
    c_upd
        .execute(
            "UPDATE session_message SET data = ?1, time_updated = ?2 WHERE id = 'm_streaming'",
            (
                json!({
                    "model": {"id": "gemini-4-hydrogen", "providerID": "google-vertex"},
                    "tokens": {"input": 500, "output": 50, "reasoning": 0, "cache": {"read": 0, "write": 0}},
                    "time": {"created": t0 + 5100, "completed": t0 + 5600}
                })
                .to_string(),
                t0 + 5600,
            ),
        )
        .unwrap();
    drop(c_upd);
    refresh(&p);
    assert_eq!(
        json(&p.telemetry_archive_file)["events"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(tc::opencode_badge(&p).unwrap().tokens_30d, 5620 + 550);

    // V1 inclusive output fixture (output=100 includes reasoning=20, total=5100, no streamed -> completed - firstToken - tool_ms)
    let tmp1 = Temp::new();
    let p1 = tmp1.paths();
    fs::create_dir_all(p1.opencode_db_path.parent().unwrap()).unwrap();
    let c1 = Connection::open(&p1.opencode_db_path).unwrap();
    c1.execute_batch(
        "CREATE TABLE session(id TEXT PRIMARY KEY, time_created INTEGER, time_updated INTEGER);
         CREATE TABLE message(id TEXT PRIMARY KEY, session_id TEXT, data TEXT, time_created INTEGER, time_updated INTEGER);
         CREATE TABLE part(id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, data TEXT, time_created INTEGER, time_updated INTEGER);",
    )
    .unwrap();
    c1.execute(
        "INSERT INTO session VALUES('ses_v1', ?1, ?2)",
        (t0, t0 + 3200),
    )
    .unwrap();
    let v1_msg = json!({
        "role": "assistant",
        "modelID": "gemini-4-hydrogen",
        "providerID": "invalid provider!!",
        "tokens": {"input": 1000, "output": 100, "reasoning": 20, "cache": {"read": 4000, "write": 0}, "total": 5100},
        "time": {"created": t0 + 1000, "firstToken": t0 + 1200, "completed": t0 + 3200}
    });
    c1.execute(
        "INSERT INTO message VALUES('m1', 'ses_v1', ?1, ?2, ?3)",
        (v1_msg.to_string(), t0 + 1000, t0 + 3200),
    )
    .unwrap();
    c1.execute(
        "INSERT INTO part VALUES('p1', 'm1', 'ses_v1', ?1, ?2, ?3)",
        (
            json!({"type": "tool", "state": {"time": {"start": t0 + 1800, "end": t0 + 2800}}})
                .to_string(),
            t0 + 1800,
            t0 + 2800,
        ),
    )
    .unwrap();
    drop(c1);

    refresh(&p1);
    let a1 = json(&p1.telemetry_archive_file);
    let ev1 = &a1["events"][0];
    assert_eq!(ev1["fresh"], 1000);
    assert_eq!(ev1["cached"], 4000);
    assert_eq!(ev1["visible"], 80);
    assert_eq!(ev1["thinking"], 20);
    assert_eq!(ev1["generated"], 100);
    assert_eq!(ev1["tool_ms"], 1000);
    assert_eq!(ev1["timed_ms"], 1000);
    assert_eq!(ev1["timed_gen"], 100);
    assert!(
        ev1["account_tag"].is_null(),
        "invalid providerID must stay unattributed"
    );
    let s1 = snap(&p1);
    assert_eq!(s1["opencode_badge"]["tokens_30d"], 5100);
    let pt_cost = s1["providers"]["opencode"][0][6].as_f64().unwrap();
    let expected_cost = (1000. * 1.5 + 4000. * 0.075 + 100. * 7.5) / 1e6;
    assert!((pt_cost - expected_cost).abs() < 1e-9);
    assert!(
        !fs::read_to_string(&p1.telemetry_snapshot_file)
            .unwrap()
            .contains("invalid provider")
    );
}

#[test]
fn test_opencode_joint_high_water_incremental_part_updates_and_edges() {
    use quota_bar_probe::telemetry_opencode as oc;
    let tmp = Temp::new();
    let p = tmp.paths();
    let c = create_opencode_v2(&p.opencode_db_path, true);
    let base = NOW - 50_000;
    c.execute(
        "INSERT INTO session_v2 VALUES('s1', NULL, NULL, ?1, ?2)",
        (base, base + 100),
    )
    .unwrap();
    c.execute(
        "INSERT INTO session_message VALUES('m1', 's1', 'assistant', ?1, ?2, ?3)",
        (
            json!({
                "model": {"id": "gpt-6.3-astra", "providerID": "openai"},
                "tokens": {"input": 500, "output": 50, "reasoning": 0, "cache": {"read": 0, "write": 0}},
                "time": {"created": base + 10, "firstToken": base + 20, "streamed": base + 60, "completed": base + 100}
            })
            .to_string(),
            base + 10,
            base + 100,
        ),
    )
    .unwrap();
    // Step 1: initial scan -> full_rescan == true, high_water_ms == base + 100
    let s1 = oc::scan(
        &p,
        &[],
        None,
        false,
        Instant::now() + Duration::from_secs(5),
    )
    .unwrap();
    assert!(s1.full_rescan);
    assert_eq!(s1.next.high_water_ms, base + 100);
    assert_eq!(s1.events.len(), 1);
    assert_eq!(s1.events[0].tool_ms, 0);

    // Step 2: add first session_part at base + 120 (session_message stays at base + 100)
    c.execute(
        "INSERT INTO session_part VALUES('p1', 'm1', 's1', 'tool', ?1, ?2, ?3)",
        (
            json!({"time": {"ran": base + 100, "completed": base + 120}}).to_string(),
            base + 100,
            base + 120,
        ),
    )
    .unwrap();
    let s2 = oc::scan(
        &p,
        &[],
        Some(&s1.next),
        false,
        Instant::now() + Duration::from_secs(5),
    )
    .unwrap();
    assert!(!s2.full_rescan);
    assert_eq!(s2.next.high_water_ms, base + 120);
    assert_eq!(s2.events.len(), 1);
    assert_eq!(s2.events[0].tool_ms, 20);

    // Step 3: add second session_part at base + 130 (session_message STILL at base + 100!)
    // Must stay incremental (full_rescan == false) with joint high_water_ms == base + 130
    c.execute(
        "INSERT INTO session_part VALUES('p2', 'm1', 's1', 'tool', ?1, ?2, ?3)",
        (
            json!({"time": {"ran": base + 120, "completed": base + 130}}).to_string(),
            base + 120,
            base + 130,
        ),
    )
    .unwrap();
    let s3 = oc::scan(
        &p,
        &[],
        Some(&s2.next),
        false,
        Instant::now() + Duration::from_secs(5),
    )
    .unwrap();
    assert!(
        !s3.full_rescan,
        "joint high water must avoid spurious full rescan"
    );
    assert_eq!(s3.next.high_water_ms, base + 130);
    assert_eq!(s3.events.len(), 1);
    assert_eq!(s3.events[0].tool_ms, 30);

    // Fork filtering & error object three-state & net row deletion triggering full rescan
    c.execute(
        "INSERT INTO session_v2 VALUES('s_fork', 's1', 's1', ?1, ?2)",
        (base + 200, base + 250),
    )
    .unwrap();
    // Inherited message created BEFORE fork time -> must be skipped
    c.execute(
        "INSERT INTO session_message VALUES('m_inh', 's_fork', 'assistant', ?1, ?2, ?3)",
        (
            json!({"model": {"id": "gpt-6.3-astra"}, "tokens": {"input": 999, "output": 10}, "time": {"created": base + 50}}).to_string(),
            base + 50,
            base + 210,
        ),
    )
    .unwrap();
    // New message in fork with object error -> must be counted with error = true even with 0 tokens
    c.execute(
        "INSERT INTO session_message VALUES('m_err', 's_fork', 'assistant', ?1, ?2, ?3)",
        (
            json!({"model": {"id": "gpt-6.3-astra"}, "tokens": {}, "error": {"name": "APIError"}, "time": {"created": base + 220}}).to_string(),
            base + 220,
            base + 220,
        ),
    )
    .unwrap();
    let s4 = oc::scan(
        &p,
        &[],
        Some(&s3.next),
        false,
        Instant::now() + Duration::from_secs(5),
    )
    .unwrap();
    assert!(!s4.full_rescan);
    // Inclusive >= since_ms replays boundary m1 plus new m_err; inherited m_inh is filtered out.
    assert_eq!(s4.events.len(), 2);
    assert!(s4.events.iter().any(|e| e.error));
    assert!(s4.events.iter().all(|e| e.fresh != 999));

    // Net row deletion triggers full_rescan == true
    c.execute("DELETE FROM session_message WHERE id='m_err'", [])
        .unwrap();
    let s5 = oc::scan(
        &p,
        &[],
        Some(&s4.next),
        false,
        Instant::now() + Duration::from_secs(5),
    )
    .unwrap();
    assert!(s5.full_rescan);

    // DB replacement (new inode -> full_rescan), symlink rejection, expired deadline & SQLITE_BUSY
    drop(c);
    let tmp_rep = p.opencode_db_path.with_extension("replaced");
    let c_rep = create_opencode_v2(&tmp_rep, true);
    c_rep
        .execute(
            "INSERT INTO session_v2 VALUES('s_new', NULL, NULL, ?1, ?1)",
            [base + 500],
        )
        .unwrap();
    c_rep
        .execute(
            "INSERT INTO session_message VALUES('m_new', 's_new', 'assistant', ?1, ?2, ?2)",
            (
                json!({"model": {"id": "gpt-6.3-astra"}, "tokens": {"input": 100, "output": 10}, "time": {"created": base + 500}})
                    .to_string(),
                base + 500,
            ),
        )
        .unwrap();
    drop(c_rep);
    fs::rename(&tmp_rep, &p.opencode_db_path).unwrap();
    let s_rep = oc::scan(
        &p,
        &[],
        Some(&s5.next),
        false,
        Instant::now() + Duration::from_secs(5),
    )
    .unwrap();
    assert!(s_rep.full_rescan, "new inode must trigger full_rescan");

    let sym_tmp = Temp::new();
    let p_sym = sym_tmp.paths();
    fs::create_dir_all(p_sym.opencode_db_path.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&p.opencode_db_path, &p_sym.opencode_db_path).unwrap();
    assert!(
        oc::scan(
            &p_sym,
            &[],
            None,
            false,
            Instant::now() + Duration::from_secs(2)
        )
        .is_none()
    );

    assert!(
        oc::scan(
            &p,
            &[],
            Some(&s_rep.next),
            false,
            Instant::now() - Duration::from_secs(1)
        )
        .is_none()
    );
    let busy_tmp = Temp::new();
    let p_busy = busy_tmp.paths();
    fs::create_dir_all(p_busy.opencode_db_path.parent().unwrap()).unwrap();
    let busy_conn = Connection::open(&p_busy.opencode_db_path).unwrap();
    busy_conn
        .execute_batch(
            "PRAGMA journal_mode=DELETE;
             CREATE TABLE session_v2(id TEXT PRIMARY KEY, parent_id TEXT, fork_session_id TEXT, time_created INTEGER, time_updated INTEGER);
             CREATE TABLE session_message(id TEXT PRIMARY KEY, session_id TEXT, type TEXT, data TEXT, time_created INTEGER, time_updated INTEGER);
             BEGIN EXCLUSIVE;",
        )
        .unwrap();
    assert!(
        oc::scan(
            &p_busy,
            &[],
            None,
            false,
            Instant::now() + Duration::from_secs(2)
        )
        .is_none()
    );
    drop(busy_conn);

    // Early V2 without session_part table degrades cleanly
    let tmp_early = Temp::new();
    let p_early = tmp_early.paths();
    let ce = create_opencode_v2(&p_early.opencode_db_path, false);
    ce.execute(
        "INSERT INTO session_v2 VALUES('se', NULL, NULL, ?1, ?1)",
        [base],
    )
    .unwrap();
    ce.execute(
        "INSERT INTO session_message VALUES('me', 'se', 'assistant', ?1, ?2, ?2)",
        (
            json!({"model": {"id": "gpt-6.2-sol", "providerID": "openai"}, "tokens": {"input": 100, "output": 20}, "time": {"created": base}}).to_string(),
            base,
        ),
    )
    .unwrap();
    drop(ce);
    let se = oc::scan(
        &p_early,
        &[],
        None,
        false,
        Instant::now() + Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(se.events.len(), 1);
    assert_eq!(se.events[0].tools, 0);
    assert_eq!(se.events[0].tool_ms, 0);

    // opencode.json per-provider context window isolation + symlink rejection
    fs::create_dir_all(p.opencode_config_path.parent().unwrap()).unwrap();
    fs::write(
        &p.opencode_config_path,
        json!({
            "provider": {
                "provA": {"models": {"shared-m": {"limit": {"context": 128000}}, "unique-m": {"limit": {"context": 256000}}}},
                "provB": {"models": {"shared-m": {"limit": {"context": 512000}}}}
            }
        })
        .to_string(),
    )
    .unwrap();
    let limits = oc::load_config_context_limits(&p.opencode_config_path);
    assert_eq!(limits.lookup(Some("provA"), "shared-m"), Some(128_000));
    assert_eq!(limits.lookup(Some("provB"), "shared-m"), Some(512_000));
    assert_eq!(limits.lookup(None, "shared-m"), None);
    assert_eq!(limits.lookup(None, "unique-m"), Some(256_000));
    std::os::unix::fs::symlink(&p.opencode_config_path, &p_sym.opencode_config_path).unwrap();
    assert_eq!(
        oc::load_config_context_limits(&p_sym.opencode_config_path)
            .lookup(Some("provA"), "shared-m"),
        None
    );
}

#[test]
fn test_opencode_focused_refresh_stale_epoch_and_per_provider_20k_cap() {
    let tmp = Temp::new();
    let p = tmp.paths();
    let c = create_opencode_v2(&p.opencode_db_path, true);
    let base = NOW - 100_000;
    c.execute(
        "INSERT INTO session_v2 VALUES('sA', NULL, NULL, ?1, ?1)",
        [base],
    )
    .unwrap();
    c.execute(
        "INSERT INTO session_v2 VALUES('sB', NULL, NULL, ?1, ?1)",
        [base],
    )
    .unwrap();
    c.execute(
        "INSERT INTO session_message VALUES('mA', 'sA', 'assistant', ?1, ?2, ?2)",
        (json!({"model": {"id": "gpt-6.3-astra", "providerID": "openai"}, "tokens": {"input": 100, "output": 20}, "time": {"created": base}}).to_string(), base),
    ).unwrap();
    c.execute(
        "INSERT INTO session_message VALUES('mB', 'sB', 'assistant', ?1, ?2, ?2)",
        (json!({"model": {"id": "gpt-6.3-astra", "providerID": "openai"}, "tokens": {"input": 200, "output": 30}, "time": {"created": base + 10}}).to_string(), base + 10),
    ).unwrap();
    // Focused refresh on session A MUST scan whole DB and NOT drop session B
    focus(&p, "oc-A", 1, "opencode", "sA");
    tc::refresh(&p, None, true, NOW, Instant::now() + Duration::from_secs(5)).unwrap();
    assert_eq!(
        json(&p.telemetry_archive_file)["events"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // Out-of-order stale basis_epoch commit must be rejected
    c.execute(
        "INSERT INTO session_message VALUES('mA2', 'sA', 'assistant', ?1, ?2, ?2)",
        (json!({"model": {"id": "gpt-6.3-astra", "providerID": "openai"}, "tokens": {"input": 50, "output": 10}, "time": {"created": base + 20}}).to_string(), base + 20),
    ).unwrap();
    let stale = tc::scan(
        &p,
        None,
        false,
        NOW,
        Instant::now() + Duration::from_secs(5),
    )
    .unwrap();
    c.execute(
        "INSERT INTO session_message VALUES('mA3', 'sA', 'assistant', ?1, ?2, ?2)",
        (json!({"model": {"id": "gpt-6.3-astra", "providerID": "openai"}, "tokens": {"input": 60, "output": 10}, "time": {"created": base + 30}}).to_string(), base + 30),
    ).unwrap();
    refresh(&p);
    let epoch_after = json(&p.telemetry_cursors_file)["opencode"]["cursor_epoch"]
        .as_u64()
        .unwrap();
    tc::commit(&p, stale, NOW).unwrap();
    assert_eq!(
        json(&p.telemetry_cursors_file)["opencode"]["cursor_epoch"]
            .as_u64()
            .unwrap(),
        epoch_after
    );
    assert_eq!(
        json(&p.telemetry_archive_file)["events"]
            .as_array()
            .unwrap()
            .len(),
        4
    );

    // Independent 20,000 cap per provider: 20,000 Codex events must NOT evict OpenCode events
    let codex_file = p.codex_session_dirs[0].join("rollout-cap.jsonl");
    fs::create_dir_all(codex_file.parent().unwrap()).unwrap();
    let mut w = std::io::BufWriter::new(fs::File::create(&codex_file).unwrap());
    for i in 0..20_005 {
        writeln!(w, "{}", json!({"timestamp": NOW - 50_000 + i, "type": "token_usage_record", "payload": {"turn_id": i.to_string(), "model": "gpt-5", "usage": {"input_tokens": 10, "output_tokens": 10, "total_tokens": 20}}})).unwrap();
    }
    drop(w);
    last(&codex_file);
    refresh(&p);
    let s = snap(&p);
    assert_eq!(s["providers"]["codex"].as_array().unwrap().len(), 20_000);
    assert_eq!(s["providers"]["opencode"].as_array().unwrap().len(), 4);
}

#[test]
fn test_gemini_helium_pricing_and_opencode_default_context_window() {
    use quota_bar_probe::pricing::resolve_event_pricing;
    use quota_bar_probe::telemetry_opencode::default_context_window;

    let make_event = |model: &str, role: Option<&str>| CompactRequestEvent {
        provider: ProviderTab::Antigravity,
        model: Some(model.to_owned()),
        fresh: 1_000_000,
        cached: 2_000_000,
        generated: 100_000,
        direct_cost: None,
        context: role.map(|r| Context {
            role: Some(r.to_owned()),
            ..Default::default()
        }),
        ..Default::default()
    };

    for raw in [
        "gemini-helium",
        "gemini-helium-minimal",
        "gemini-helium-low",
        "gemini-helium-medium",
        "google/gemini-helium-xhigh",
        "qdev::gemini-helium-high",
    ] {
        let resolved = resolve_event_pricing(&make_event(raw, None))
            .unwrap_or_else(|| panic!("expected static rate for {raw}"));
        assert_eq!(resolved.rate_key, "gemini-helium", "rate_key for {raw}");
        assert!(
            (resolved.cost_usd - 2.40).abs() < 1e-9,
            "expected $2.40 for {raw}, got {}",
            resolved.cost_usd
        );
    }

    for neg in ["gemini-heliumfoo", "gemini-neon", "gemini-4-helium"] {
        assert!(
            resolve_event_pricing(&make_event(neg, None)).is_none(),
            "unexpected static rate match for {neg}"
        );
    }

    let orch = resolve_event_pricing(&make_event("gemini-pro-orchestrator", Some("execution")))
        .expect("orchestrator execution role should still resolve");
    assert_eq!(orch.rate_key, "gemini-4-hydrogen");

    assert_eq!(
        default_context_window("gemini-helium-medium"),
        Some(1_048_576)
    );
    assert_eq!(
        default_context_window("google/gemini-helium"),
        Some(1_048_576)
    );
    assert_eq!(default_context_window("gemini-heliumfoo"), None);
}
