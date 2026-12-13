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
    for t in [Antigravity, Models, Codex, Kiro, Session] {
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
    for tab in [Antigravity, Session] {
        assert_eq!(
            open_provider_login_terminal(&h, tab),
            Err(AccountError::InvalidSelection)
        )
    }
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
    use ProviderTab::{Antigravity as A, Codex as C, Kiro as K, Models as M, Session as S};
    use SubView::*;
    use quota_bar_probe::{
        popover_html::poll_snapshot, telemetry_orca_session::parse_agent_provider,
    };
    for tab in [A, M, C, K, S] {
        assert_eq!(
            parse_agent_provider(tab.key()),
            matches!(tab, A | C | K).then_some(tab)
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
                    | (S, ContextWindow | SessionStats)
            );
            assert_eq!(v.valid(tab), valid);
            for p in [A, M, C, K, S] {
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
