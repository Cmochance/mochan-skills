use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};
use update_advisor_probe::{
    cli::execute,
    local_signals::LocalSignalReader,
    model::*,
    subprocess::{Request, Response, Transport},
    tags::*,
};
static SERIAL: AtomicUsize = AtomicUsize::new(0);
type Hook = RefCell<Option<Box<dyn FnOnce(&Lab)>>>;
struct Lab {
    dir: PathBuf,
    local: Cell<u32>,
    check: Cell<i64>,
    pending: Cell<u32>,
    remote: Cell<u32>,
    fail: Cell<bool>,
    model: Cell<usize>,
    calls: RefCell<Vec<String>>,
    answers: RefCell<Value>,
    summary: RefCell<Value>,
    on_decision: Hook,
    on_model: Hook,
    page_mode: Cell<u8>,
    bad_tool: Cell<bool>,
    prompt: RefCell<String>,
}
impl Lab {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "advisor-fixture-{}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        Self {
            dir,
            local: Cell::new(305),
            check: Cell::new(42),
            pending: Cell::new(0),
            remote: Cell::new(308),
            fail: Cell::new(false),
            model: Cell::new(0),
            calls: RefCell::default(),
            answers: RefCell::new(
                json!({"answers":{"tag_0":{"choice":"effective","probabilities":{"effective":0.88,"none":0.12}}}}),
            ),
            summary: RefCell::new(
                json!({"modelScore":35,"summary":"Improved delegation","hasCriticalFix":false,"suggestedTags":[{"slug":"codex-astra-delegation","label":"Delegation","summary":"Delegation fix","version":"1.4.308","prs":[306,308,999]}]}),
            ),
            on_decision: RefCell::default(),
            on_model: RefCell::default(),
            page_mode: Cell::new(0),
            bad_tool: Cell::new(false),
            prompt: RefCell::default(),
        }
    }
    fn run(&self, cmd: &str, mut data: Value) -> Value {
        data["stateDir"] = json!(self.dir.join("state"));
        data["tempDir"] = json!(self.dir);
        if data.get("decisionKey").is_none() {
            data["decisionKey"] = json!("mock-decision")
        }
        let opts: Options = serde_json::from_value(data).unwrap();
        execute(cmd, &opts, self, self).unwrap()
    }
    fn start(&self) -> Value {
        self.run("startup-sync", json!({}))
    }
    fn push(&self) -> Value {
        self.pending.set(307);
        self.run("check-push", json!({}))
    }
    fn pref(&self, side: &str) -> Value {
        self.run(
            "set-tag-pref",
            json!({"side":side,"slug":"agent-orchestration","label":"Agent"}),
        )
    }
    fn decisions(&self) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|s| s.contains("decisions"))
            .count()
    }
    fn disk(&self) -> Value {
        serde_json::from_slice(&fs::read(self.dir.join("state/state-v1.json")).unwrap()).unwrap()
    }
}
impl Drop for Lab {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}
impl LocalSignalReader for Lab {
    fn version(&self) -> Result<String, Error> {
        Ok(format!("1.4.{}", self.local.get()))
    }
    fn read(&self) -> Signals {
        let p = self.pending.get();
        Signals {
            sample: SignalTuple {
                pending_version: (p > 0).then(|| format!("1.4.{p}")),
                pending_mtime_ms: (p > 0).then_some(50),
                ui_update_check_at_ms: Some(self.check.get()),
                ui_dismissed_version: (p > 0).then(|| format!("1.4.{p}")),
            },
            profile: Profile::default(),
        }
    }
}
impl Transport for Lab {
    fn model(&self, dir: &Path, args: &[String]) -> Result<String, Error> {
        self.model.set(self.model.get() + 1);
        assert_eq!(
            fs::metadata(dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let cfg: Value =
            serde_json::from_slice(&fs::read(dir.join("opencode.json")).unwrap()).unwrap();
        assert_eq!(
            cfg["agent"]["advisor"],
            json!({"mode":"primary","tools":{"*":false},"permission":{"*":"deny"}})
        );
        assert_eq!(
            args[..8],
            [
                "run",
                "--archived",
                "--agent",
                "advisor",
                "--format",
                "json",
                "-m",
                "google-ai-plan/gemini-4-hydrogen#low"
            ]
        );
        self.prompt.replace(args[8].clone());
        let hook = self.on_model.borrow_mut().take();
        if let Some(f) = hook {
            f(self)
        }
        let text =
            json!({"type":"text","part":{"text":self.summary.borrow().to_string()}}).to_string();
        Ok(if self.bad_tool.get() {
            format!("{text}\n{{\"type\":\"tool_use\"}}")
        } else {
            text
        })
    }
    fn request(&self, r: &Request) -> Result<Response, Error> {
        self.calls.borrow_mut().push(r.url.clone());
        if self.fail.get() {
            return Err("fetch_failed");
        }
        let mut status = 200;
        let body = if r.url.ends_with("/decisions") {
            let data = r.body.as_ref().unwrap();
            assert_eq!(data["model"], "gemini-decision-1");
            for q in data["questions"].as_object().unwrap().values() {
                assert_eq!(q["type"], "choice");
                assert!((2..=3).contains(&q["criteria"].as_object().unwrap().len()))
            }
            let reply = self.answers.borrow().to_string();
            let hook = self.on_decision.borrow_mut().take();
            if let Some(f) = hook {
                f(self)
            }
            reply
        } else if r.url.ends_with("latest-mac.yml") {
            format!("version: 1.4.{}\n", self.remote.get())
        } else if r.url.contains("api.github.com") {
            if self.page_mode.get() == 1 && r.url.ends_with("page=2") {
                return Err("network");
            }
            if self.page_mode.get() == 2 {
                String::from("[]")
            } else if self.page_mode.get() == 3 && r.etag.is_some() {
                status = 304;
                String::new()
            } else if matches!(self.page_mode.get(), 1 | 4) {
                let first = if r.url.ends_with("page=2") { 328 } else { 348 };
                Value::Array((0..20).map(|i|json!({"tag_name":format!("v1.4.{}",first-i),"body":"Fix browser tabs"})).collect()).to_string()
            } else {
                include_str!("fixtures/sample_releases.json").into()
            }
        } else {
            return Err("custom_failed");
        };
        Ok(Response {
            status,
            body,
            etag: Some(format!("\"page:{}\"", r.url.chars().last().unwrap())),
        })
    }
}
#[test]
fn t01_startup_sync_cold_bootstrap_and_upgrade_resolution() {
    let lab = Lab::new();
    let fresh = lab.start();
    assert_eq!(fresh["localVersion"], "1.4.305");
    assert_eq!(fresh["badge"]["visible"], false);
    assert!(lab.calls.borrow().is_empty());
    assert_eq!(lab.disk()["processedCursor"]["uiUpdateCheckAtMs"], 42);
    lab.summary.borrow_mut()["modelScore"] = json!(62);
    // The .307 push cannot legitimately contain any .308 release tags.
    lab.summary.borrow_mut()["suggestedTags"][0]["version"] = json!("1.4.307");
    lab.remote.set(307);
    lab.push();
    lab.calls.borrow_mut().clear();
    assert_eq!(lab.start()["badge"]["text"], "1.4.307 · 有效更新");
    assert!(lab.calls.borrow().is_empty());
    lab.local.set(307);
    lab.remote.set(308);
    lab.pending.set(308);
    let next = lab.start();
    assert_eq!(next["activePush"]["remoteVersion"], "1.4.308");
    assert_eq!(lab.disk()["lastResolvedPush"]["remoteVersion"], "1.4.307");
    lab.local.set(308);
    assert_eq!(lab.start()["badge"]["visible"], false);
}
#[test]
fn t02_dedup_cursor_and_failed_attempt_short_circuit_prevent_repeated_network_calls() {
    let l = Lab::new();
    l.start();
    let old = l.push();
    assert_eq!(old["pushCount"], 1);
    assert_eq!(old["activePush"]["remoteVersion"], "1.4.308");
    l.calls.borrow_mut().clear();
    l.push();
    assert!(l.calls.borrow().is_empty());
    assert_eq!(l.model.get(), 1);
    l.check.set(43);
    l.fail.set(true);
    let failed = l.push();
    assert_eq!(failed["retryPending"], true);
    assert_eq!(failed["activePush"], old["activePush"]);
    assert_eq!(l.disk()["processedCursor"]["uiUpdateCheckAtMs"], 42);
    l.calls.borrow_mut().clear();
    l.push();
    assert!(l.calls.borrow().is_empty());
    l.fail.set(false);
    let retry = l.run("check-push", json!({"manualRetry":true}));
    assert_eq!(retry["retryPending"], false);
    assert_eq!(l.model.get(), 2);
    assert_eq!(
        l.calls
            .borrow()
            .iter()
            .filter(|s| s.ends_with(".yml"))
            .count(),
        1
    );
}
#[test]
fn t03_push_generation_fences_stale_concurrent_completion_and_protects_newer_active_push_on_upgrade()
 {
    let l = Lab::new();
    l.start();
    l.on_model.replace(Some(Box::new(|lab| {
        lab.pref("effective");
        lab.on_decision.replace(Some(Box::new(|newer| {
            newer.remote.set(309);
            newer.pending.set(309);
            newer.check.set(99);
            newer.run("check-push", json!({}));
            newer.local.set(308);
        })));
    })));
    let v = l.push();
    assert_eq!(v["activePush"]["remoteVersion"], "1.4.309");
    assert_eq!(v["pushCount"], 1);
    assert_eq!(l.disk()["processedCursor"]["uiUpdateCheckAtMs"], 99);
    assert_eq!(v["prefGeneration"], 1);
    assert!(l.disk()["lastResolvedPush"].is_null());
}
#[test]
fn t04_per_page_etag_cache_empty_304_recovery_and_zero_body_vs_partial_coverage() {
    let l = Lab::new();
    l.start();
    l.remote.set(348);
    l.page_mode.set(4);
    assert_eq!(l.push()["activePush"]["coverageStatus"], "partial");
    let mut disk = l.disk();
    assert_ne!(
        disk["githubCache"]["pages"]["1"]["etag"],
        disk["githubCache"]["pages"]["2"]["etag"]
    );
    disk["githubCache"]["pages"]["1"]["releases"] = json!([]);
    fs::write(l.dir.join("state/state-v1.json"), disk.to_string()).unwrap();
    l.page_mode.set(3);
    l.check.set(100);
    l.calls.borrow_mut().clear();
    l.push();
    assert_eq!(
        l.calls
            .borrow()
            .iter()
            .filter(|s| s.ends_with("page=1"))
            .count(),
        2
    );
    let old = l.disk()["activePush"].clone();
    l.check.set(101);
    l.page_mode.set(2);
    assert_eq!(l.push()["retryPending"], true);
    assert_eq!(l.disk()["activePush"], old);
}
#[test]
fn t05_opencode_zero_tool_sandbox_prewrite_guard_prompt_priors_and_per_version_pr_grounding() {
    let l = Lab::new();
    l.start();
    l.pref("effective");
    l.run(
        "set-tag-pref",
        json!({"side":"skip","slug":"mobile-view","label":"Mobile"}),
    );
    let v = l.push();
    assert_eq!(v["activePush"]["suggestedTags"][0]["prs"], json!([308]));
    for s in [
        "effectiveTags",
        "skipTags",
        "agent-orchestration",
        "mobile-view",
    ] {
        assert!(l.prompt.borrow().contains(s))
    }
    assert!(fs::read_dir(&l.dir).unwrap().flatten().all(|e| {
        !e.file_name()
            .to_string_lossy()
            .starts_with("orca-update-advisor-oc-")
    }));
    l.check.set(80);
    l.bad_tool.set(true);
    assert_eq!(l.push()["activePush"]["source"], "offline_fallback");
    let bad = l.dir.join("not-directory");
    fs::write(&bad, "x").unwrap();
    let mut opts: Options = serde_json::from_value(
        json!({"stateDir":l.dir.join("state"),"tempDir":bad,"manualRetry":true}),
    )
    .unwrap();
    opts.analysis_backend = "opencode".into();
    opts.sync_policy = true;
    let n = l.model.get();
    let r = execute("reanalyze", &opts, &l, &l).unwrap();
    assert_eq!(r["activePush"]["source"], "offline_fallback");
    assert_eq!(l.model.get(), n);
}
#[test]
fn t06_1a_core_domain_stem_and_exact_jaccard_half_matching_and_unique_scoring_formula() {
    for (a, b) in [
        ("linux-desktop-tray", "linux-kernel-panel"),
        ("agent-orchestration-panel", "subagent-worker-timeout"),
        ("dark-theme", "theme"),
    ] {
        assert!(similar(a, b))
    }
    assert!(!similar("custom-theme", "theme-contrast"));
    let golden: Value =
        serde_json::from_str(include_str!("fixtures/snapshot_v1_sample.json")).unwrap();
    let l = Lab::new();
    l.start();
    l.pref("effective");
    l.run(
        "set-tag-pref",
        json!({"side":"skip","slug":"linux","label":"Linux"}),
    );
    l.summary.replace(golden["activePush"].clone());
    let v = l.run("check-push", json!({"manualRetry":true,"decisionKey":null}));
    assert_eq!(v["activePush"]["finalScore"], 57);
    assert_eq!(v["badge"]["text"], "1.4.308 · 有效更新");
    assert_eq!(score(49, 0, 0, false), 49);
    assert_eq!(score(50, 0, 0, false), 50);
    assert_eq!(score(10, 0, 90, true), 65);
    assert_eq!(score(30, 100, 0, false), 90);
    assert_eq!(score(80, 0, 100, false), 30);
}
#[test]
fn t07_gemini_decision_api_semantic_binding_invalidation_and_graceful_1a_fallback() {
    let l = Lab::new();
    l.start();
    l.pref("effective");
    let v = l.push();
    assert_eq!(v["activePush"]["finalScore"], 55);
    let old = l.disk();
    l.on_decision.replace(Some(Box::new(|s| {
        s.pref("remove");
    })));
    let r = l.run("refresh-semantic", json!({}));
    assert_eq!(r["activePush"]["finalScore"], 35);
    let n = l.decisions();
    l.run("refresh-semantic", json!({}));
    assert_eq!(l.decisions(), n);
    l.pref("effective");
    l.on_decision.replace(Some(Box::new(|s| {
        s.pref("skip");
        s.answers.replace(
            json!({"answers":{"tag_0":{"choice":"skip","probabilities":{"skip":0.9,"none":0.1}}}}),
        );
        s.run("refresh-semantic", json!({}));
    })));
    let r = l.run("refresh-semantic", json!({}));
    assert_eq!(r["activePush"]["finalScore"], 20);
    for field in ["processedCursor", "pushCount", "pushGeneration"] {
        assert_eq!(l.disk()[field], old[field])
    }
    l.on_decision.replace(Some(Box::new(|s| {
        s.run(
            "get-state",
            json!({"syncPolicy":true,"analysisBackend":"offline_only","decisionKey":null}),
        );
    })));
    assert_eq!(
        l.run("refresh-semantic", json!({}))["activePush"]["finalScore"],
        35
    );
}
#[test]
fn t08_strict_privacy_whitelist_secret_zero_leak_and_offline_only_contract() {
    let l = Lab::new();
    l.start();
    let decision = concat!("AIza", "FakeDecisionKeyUnitTest123456789");
    let custom = concat!("sk-", "fake-advisor-secret-99887766");
    l.pending.set(307);
    l.run("check-push",json!({"decisionKey":decision,"advisorKey":custom,"plugins":["private-package-id"],"botName":"private-alias","unknownTelemetry":99}));
    l.pref("effective");
    l.calls.borrow_mut().clear();
    let n = l.model.get();
    let r=l.run("reanalyze",json!({"analysisBackend":"offline_only","syncPolicy":true,"advisorKey":"mock-custom","unknown":"private-package-id"}));
    assert!(l.calls.borrow().is_empty());
    assert_eq!(l.model.get(), n);
    assert_eq!(r["activePush"]["source"], "offline_only");
    for s in [
        decision,
        custom,
        "mock-decision",
        "mock-custom",
        "private-package-id",
        "private-alias",
        "unknownTelemetry",
    ] {
        assert!(!l.disk().to_string().contains(s));
        assert!(!r.to_string().contains(s));
        assert!(!l.prompt.borrow().contains(s));
    }
    let r = l.run(
        "reanalyze",
        json!({"analysisBackend":"custom_api","syncPolicy":true,"decisionKey":null}),
    );
    assert_eq!(r["error"], "custom_unavailable");
    assert_eq!(l.model.get(), n);
}

#[test]
fn t09_real_cli_readonly_sqlite_projection_atomic_modes_and_private_wal() {
    let lab = Lab::new();
    let root = lab.dir.join("profiles/local-default");
    fs::create_dir_all(&root).unwrap();
    let db = root.join("profile-state.db");
    let sql = r#"CREATE TABLE profile_state_documents(domain TEXT, payload TEXT);
 INSERT INTO profile_state_documents VALUES ('ui','{"lastUpdateCheckAt":12345}'),
 ('settings','{"botsEnabled":true,"customId":"private-app-id","botName":"private-alias"}'),
 ('featureInteractionTelemetryBuckets','{"agent-orchestration":5,"unknown_telemetry":100}');"#;
    if Path::new("/usr/bin/sqlite3").exists() {
        assert!(
            std::process::Command::new("/usr/bin/sqlite3")
                .arg(&db)
                .arg(sql)
                .status()
                .unwrap()
                .success()
        );
    }
    let build = lab.dir.join("build.json");
    fs::write(&build, r#"{"version":"v1.4.305"}"#).unwrap();
    let dir = lab.dir.join("state");
    let opts:Options=serde_json::from_value(json!({"stateDir":dir,"localBuildPath":build,"profilesDir":lab.dir.join("profiles"),"analysisBackend":"offline_only"})).unwrap();
    let actual = update_advisor_probe::local_signals::LocalFiles(&opts);
    let first = execute("startup-sync", &opts, &actual, &lab).unwrap();
    assert_eq!(first["localVersion"], "1.4.305");
    assert!(lab.calls.borrow().is_empty());
    if db.exists() {
        assert_eq!(lab.disk()["processedCursor"]["uiUpdateCheckAtMs"], 12345);
        let profile = json!(actual.read().profile);
        assert_eq!(profile["usesBots"], true);
        assert_eq!(profile["orchestration"], true);
        for term in ["private-app-id", "private-alias", "unknown_telemetry"] {
            assert!(!profile.to_string().contains(term));
            assert!(!lab.disk().to_string().contains(term));
        }
    }
    for (path, mode) in [
        (&dir, 0o700),
        (&dir.join("state-v1.json"), 0o600),
        (&dir.join("state-v1.lock"), 0o600),
    ] {
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            mode
        );
    }
    let symlink = lab.dir.join("link");
    std::os::unix::fs::symlink(&dir, &symlink).unwrap();
    assert!(update_advisor_probe::state::locked(&symlink, |_| Ok(())).is_err());
}
#[test]
fn key_tests_and_custom_backend_never_switch_models() {
    let l = Lab::new();
    l.start();
    l.push();
    let count = l.model.get();
    let old = l.disk()["activePush"].clone();
    let opts: Options = serde_json::from_value(json!({"decisionKey":"fixture"})).unwrap();
    assert!(execute("test-decision-key", &opts, &l, &l).is_ok());
    l.answers.replace(json!({"malformed":true}));
    assert!(execute("test-decision-key", &opts, &l, &l).is_err());
    l.calls.borrow_mut().clear();
    let failed=l.run("reanalyze",json!({"analysisBackend":"custom_api","customApiBaseUrl":"https://example.org/v1","approvedApiOrigin":"https://example.org","advisorKey":"mock-custom","syncPolicy":true}));
    assert_eq!(failed["error"], "custom_failed");
    assert_eq!(l.model.get(), count);
    assert_eq!(l.disk()["activePush"], old);
    assert!(
        l.calls
            .borrow()
            .iter()
            .any(|s| s == "https://example.org/v1/chat/completions")
    );
}
#[test]
fn second_page_outage_never_claims_complete_coverage() {
    let l = Lab::new();
    l.start();
    l.remote.set(348);
    l.page_mode.set(1);
    let r = l.push();
    assert_eq!(r["activePush"]["coverageStatus"], "partial");
    assert_eq!(r["activePush"]["versions"].as_array().unwrap().len(), 20);
    assert!(l.calls.borrow().iter().any(|s| s.ends_with("page=2")));
}

#[test]
fn malformed_choices_do_not_erase_other_topics() {
    let l = Lab::new();
    l.start();
    l.pref("effective");
    l.summary.borrow_mut()["suggestedTags"] = json!([
 {"slug":"bot-support","label":"Bots","version":"1.4.308"},
 {"slug":"subagent-worker","label":"Worker","version":"1.4.307"}]);
    l.answers.replace(json!({"answers":{"tag_0":{"choice":"effective","probabilities":{"effective":0.88,"none":0.12}},
 "tag_1":{"choice":"effective","probabilities":{"effective":-0.1,"none":1.1}}}}));
    let result = l.push();
    let topics = &result["activePush"]["suggestedTags"];
    assert_eq!(topics[0]["matchSource"], "gemini_decision_1");
    assert_eq!(topics[1]["matchSource"], "lexical_1a");
    assert_eq!(result["activePush"]["effectiveTagBonus"], 40);
    l.on_decision.replace(Some(Box::new(|s| {
        s.run("get-state", json!({"syncPolicy":true,"decisionKey":null}));
    })));
    let result = l.run("refresh-semantic", json!({}));
    assert_eq!(result["activePush"]["effectiveTagBonus"], 20);
}
