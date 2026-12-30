use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs;
use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt, fs::symlink};
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use x_search::cli::{Command, parse_args};
use x_search::config::resolve_config;
use x_search::error::SearchError;
use x_search::lease::*;
use x_search::providers::*;
use x_search::query::{ProviderName, compose_x_query};
use x_search::run_cli_with_runner;
use x_search::state::{StateFileLock, record_tier3_failure};

const TOK_L: &str = "0123456789abcdef0123456789abcdef";
const TOK_U: &str = "0123456789ABCDEF0123456789abcdef";
const TOK_BAD: &str = "ffffffffffffffffffffffffffffffff";
const TOK_ZERO: &str = "00000000000000000000000000000000";

struct Forbid;
impl CommandRunner for Forbid {
    fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, SearchError> {
        panic!("runner must not be called: {}", spec.program)
    }
}

struct DualMock(Mutex<Vec<String>>);
impl CommandRunner for DualMock {
    fn run(&self, sp: &CommandSpec) -> Result<CommandOutput, SearchError> {
        self.0.lock().unwrap().push(sp.program.clone());
        let is_st = sp.args.first().map(String::as_str) == Some("status");
        let out = if !sp.program.ends_with("twitter") {
            "{\"status\":\"completed\",\"output_text\":\"ok\",\"citations\":[\"https://x.com/d/status/9\"]}\n200"
        } else if is_st {
            r#"{"ok":true,"data":{"screenName":"b"}}"#
        } else {
            r#"{"ok":true,"data":[{"id":"123","text":"r","author":{"screenName":"d"}}]}"#
        };
        Ok(CommandOutput {
            exit_code: 0,
            stdout: out.into(),
            stderr: String::new(),
            timed_out: false,
        })
    }
}

struct Ctx {
    dir: PathBuf,
    env: BTreeMap<String, String>,
    tw: PathBuf,
}
impl Ctx {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let (n, ts) = (SEQ.fetch_add(1, Ordering::Relaxed), now_s().to_bits());
        let raw = std::env::temp_dir().join(format!("xl_{tag}_{}_{ts}_{n}", std::process::id()));
        fs::create_dir_all(&raw).unwrap();
        let dir = fs::canonicalize(&raw).unwrap_or(raw);
        let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
        let env = BTreeMap::from([
            ("HOME".into(), dir.to_string_lossy().into()),
            ("PATH".into(), path),
        ]);
        let tw = dir.join("bin/twitter");
        fs::create_dir_all(tw.parent().unwrap()).unwrap();
        fs::write(&tw, "#!/usr/bin/python3\nprint('ok')\n").unwrap();
        fs::set_permissions(&tw, fs::Permissions::from_mode(0o755)).unwrap();
        Self { dir, env, tw }
    }
    fn p(&self, rel: &str) -> PathBuf {
        self.dir.join(rel)
    }
    fn dual_cfg(&self, sd: &Path) -> Value {
        json!({"inherit_x_post_reader":false,"provider_order":["twitter_cli","xai"],"state_dir":sd.to_string_lossy(),"output_spill_dir":self.p("spill").to_string_lossy(),"tier3":{"enabled":true,"twitter_bin":self.tw.to_string_lossy(),"cookie_source":"config_file","auth_token":"tok_b","ct0":"ct0_b","min_interval_seconds":2.5,"circuit_breaker_cooldown_seconds":900},"xai":{"enabled":true,"api_key":"xai_k","curl_bin":"curl"}})
    }
    fn bare_cfg(&self, sd: &Path) -> String {
        self.cfg("c.json", &json!({"inherit_x_post_reader":false,"state_dir":sd.to_string_lossy(),"tier3":{"enabled":false},"xai":{"enabled":false}}))
    }
    fn cfg(&self, name: &str, v: &Value) -> String {
        let p = self.p(name);
        fs::write(&p, serde_json::to_string_pretty(v).unwrap()).unwrap();
        p.to_string_lossy().into()
    }
    fn cli(&self, cmd: &str, cs: &str, r: &dyn CommandRunner) -> Result<String, SearchError> {
        let mut a = words(cmd);
        if !cs.is_empty() {
            a.extend(["--config".into(), cs.into()]);
        }
        run_cli_with_runner(&a, &self.env, None, r)
    }
    fn jf(&self, cmd: &str, cs: &str) -> Value {
        serde_json::from_str(&self.cli(cmd, cs, &Forbid).unwrap()).unwrap()
    }
    fn exit4(&self, cmd: &str, cs: &str) {
        assert_eq!(self.cli(cmd, cs, &Forbid).unwrap_err().exit_code(), 4);
    }
    fn sleep<F: Fn(&Path, &Mutex<f64>)>(
        &self,
        tag: &str,
        tok: Option<String>,
        doc: bool,
        r: &dyn CommandRunner,
        f: F,
    ) -> Result<String, SearchError> {
        let sd = self.p(tag);
        let cs = self.cfg(&format!("{tag}.json"), &self.dual_cfg(&sd));
        let cfg = resolve_config(Some(Path::new(&cs)), &self.env, None).unwrap();
        let clk = Mutex::new(1014.5_f64);
        let now = || *clk.lock().unwrap();
        let jit = || 0.0;
        let slp = |_: f64| f(&sd, &clk);
        let alv = |_: u32| true;
        let hooks = Tier3RuntimeHooks {
            now_fn: &now,
            jitter_fn: &jit,
            sleep_fn: &slp,
            pid_alive_fn: &alv,
        };
        if doc {
            let Ok(Command::Doctor(mut o)) = parse_args(&words("doctor --online --json")) else {
                panic!()
            };
            o.lease_token = tok;
            return run_doctor_with_hooks(&o, &cfg, &self.env, r, &hooks);
        }
        let Ok(Command::Search(mut sr)) = parse_args(&words("rust -n 5 --json")) else {
            panic!()
        };
        sr.lease_token = tok;
        let cq = compose_x_query(&sr).unwrap();
        let rep = execute_search_with_hooks(&sr, &cq, &cfg, &self.env, r, &hooks)?;
        Ok(format!("{:?}", rep.provider_used))
    }
}
impl Drop for Ctx {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn words(s: &str) -> Vec<String> {
    s.split_whitespace().map(str::to_string).collect()
}
fn now_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}
fn mode_of(p: &Path) -> u32 {
    fs::metadata(p).unwrap().permissions().mode() & 0o777
}
fn req(h: &str, ttl: u64) -> LeaseAcquireRequest {
    LeaseAcquireRequest {
        holder: h.into(),
        ttl_secs: ttl,
        pid: None,
        tier3_cooldown_remaining: None,
        xai_fallback_ready: true,
    }
}
fn acq(sd: &Path, h: &str, ttl: u64, t: f64) -> LeaseRecord {
    acquire_lease_with(sd, &req(h, ttl), || t, |_| true).unwrap()
}
fn is_act(sd: &Path, t: f64, alv: bool) -> bool {
    inspect_lease_readonly_with(sd, || t, |_| alv)
        .unwrap()
        .active
}
fn busy_by(e: &SearchError, who: &str) -> bool {
    matches!(e, SearchError::LeaseBusy { holder: Some(h), remaining_secs: Some(_) } if h == who)
}
fn is_corrupt<T>(r: Result<T, SearchError>) -> bool {
    matches!(r, Err(SearchError::StateCorrupt(_)))
}
fn write_priv(p: &Path, body: &str, mode: u32) {
    if let Some(par) = p.parent() {
        fs::create_dir_all(par).unwrap();
        fs::set_permissions(par, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(p, body).unwrap();
    fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
}
fn set_t3(sd: &Path, last: f64, cd: f64) {
    let body = format!(r#"{{"last_call_ts":{last},"cooldown_until":{cd}}}"#);
    write_priv(&sd.join("tier3_state.json"), &body, 0o600);
}
fn trip_cd(sd: &Path, t: f64) {
    let _ = record_tier3_failure(sd, 900, "rate_limited", "HTTP 429", t).unwrap();
}
fn rec_json(t: &str, h: &str, exp: f64) -> String {
    format!(
        r#"{{"version":1,"token":"{t}","holder":"{h}","pid":null,"acquired_at":1000.0,"expires_at":{exp}}}"#
    )
}
fn assert_bad_sd(sd: &Path) {
    let (t, al, r) = (|| 1000.0, |_: u32| true, req("s", 60));
    let (r1, r2) = (
        inspect_lease_readonly_with(sd, t, al),
        verify_lease_access_readonly_with(sd, None, t, al),
    );
    assert!(is_corrupt(r1) && is_corrupt(r2));
    assert!(
        is_corrupt(acquire_lease_with(sd, &r, t, al))
            && is_corrupt(release_lease_with(sd, TOK_L, t, al))
    );
}

#[test]
fn t1_cli_parsing_double_dash_and_reserved_subcommand() {
    let p = |s: &str| parse_args(&words(s));
    let Ok(Command::Lease(LeaseCommand::Acquire(o))) =
        p("lease acquire --holder Arch-A --ttl 120 --pid 42 --json")
    else {
        panic!()
    };
    assert!(
        o.holder.as_deref() == Some("Arch-A") && o.ttl_secs == 120 && o.pid == Some(42) && o.json
    );
    let Ok(Command::Lease(LeaseCommand::Release(ro))) =
        p(&format!("lease release --token {TOK_U} --json"))
    else {
        panic!()
    };
    assert!(ro.token == TOK_L && ro.json);
    assert!(matches!(
        p("lease status --json"),
        Ok(Command::Lease(LeaseCommand::Status(_)))
    ));
    assert!(p("lease --help") == Ok(Command::Help) && p("lease -h") == Ok(Command::Help));
    assert_eq!(p("lease").unwrap_err().exit_code(), 2);

    let Ok(Command::Search(sr)) = p(&format!("rust --lease-token {TOK_U}")) else {
        panic!()
    };
    let Ok(Command::Doctor(dr)) = p(&format!("doctor --online --lease-token {TOK_U}")) else {
        panic!()
    };
    assert!(sr.lease_token.as_deref() == Some(TOK_L) && dr.lease_token.as_deref() == Some(TOK_L));

    let bad = "SECRET_BAD_TOKEN_XYZ_123456789012";
    let e = validate_lease_token(bad, "--token").unwrap_err();
    assert!(e.exit_code() == 2 && !e.to_string().contains(bad));
    assert!(
        ["14", "901", "abc"]
            .iter()
            .all(|v| validate_ttl_secs(v).unwrap_err().exit_code() == 2)
    );
    assert!(
        ["0", "1", "-5"]
            .iter()
            .all(|v| validate_bound_pid(v).unwrap_err().exit_code() == 2)
    );
    assert!(["  ", "a\nb"].iter().all(|v| {
        validate_holder_label(v, "--holder")
            .unwrap_err()
            .exit_code()
            == 2
    }));

    let mut env = BTreeMap::new();
    assert_eq!(resolve_default_holder(None, &env).unwrap(), "cli");
    env.insert("ORCA_AGENT_SESSION_ID".into(), "a".repeat(80));
    let h = resolve_default_holder(None, &env).unwrap();
    assert!(h.starts_with("orca:") && h.chars().count() == 64);
    assert_eq!(
        resolve_default_holder(Some("Arch-A"), &env).unwrap(),
        "Arch-A"
    );

    let c = Ctx::new("t1");
    for cmd in ["--dry-run -- lease", "search --dry-run lease"] {
        let out = c.cli(cmd, "", &Forbid).unwrap();
        assert!(out.contains("dry_run: true") && out.contains("composed_query: lease"));
    }
    // F4: offline doctor rejects --lease-token without --online
    assert_eq!(
        p(&format!("doctor --lease-token {TOK_L}"))
            .unwrap_err()
            .exit_code(),
        2
    );
    // F3: trailing space at 64-char truncation boundary is trimmed and accepted by acquire
    env.insert(
        "ORCA_AGENT_SESSION_ID".into(),
        format!("{} tail", "a".repeat(58)),
    );
    let h_trim = resolve_default_holder(None, &env).unwrap();
    assert_eq!(h_trim, format!("orca:{}", "a".repeat(58)));
    assert_eq!(acq(&c.p("f3_sd"), &h_trim, 60, 1000.0).holder, h_trim);
    // F2: pre-existing 0644 regular lock file is tightened to 0600 on lock open
    let f2_lp = c.p("f2_sd/x_search_lease.lock");
    write_priv(&f2_lp, "", 0o644);
    let f2_g = StateFileLock::try_acquire_shared(&f2_lp).unwrap().unwrap();
    assert_eq!(mode_of(&f2_lp), 0o600);
    drop(f2_g);
}

#[test]
fn t2_pure_readonly_zero_disk_write_invariant() {
    let c = Ctx::new("t2");
    let sd = c.p("missing");
    let cs = c.bare_cfg(&sd);
    assert_eq!(c.jf("lease status --json", &cs)["active"], false);
    let doc = c.jf("doctor --json", &cs);
    assert!(doc["ok"] == false && doc["lease"]["active"] == false);
    let rel = c.jf(&format!("lease release --token {TOK_L} --json"), &cs);
    assert!(rel["status"] == "not_held" && !sd.exists());
}

#[test]
fn t3_nonblocking_lock_contention_and_single_winner_race() {
    let c = Ctx::new("t3");
    let sd = c.p("state");
    let held = StateFileLock::acquire(&sd.join("x_search_lease.lock")).unwrap();
    let (tx, rx) = mpsc::channel();
    let sd_c = sd.clone();
    let th = thread::spawn(move || {
        let (t0, t, al) = (Instant::now(), || 1000.0, |_: u32| true);
        let e1 = acquire_lease_with(&sd_c, &req("c", 60), t, al).unwrap_err();
        let e2 = release_lease_with(&sd_c, TOK_L, t, al).unwrap_err();
        let e3 = verify_lease_admission_with(&sd_c, None, t, al).unwrap_err();
        tx.send((e1, e2, e3, t0.elapsed())).unwrap();
    });
    let (e1, e2, e3, _dt) = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("must not block");
    drop(held);
    th.join().unwrap();
    let exp = SearchError::LeaseBusy {
        holder: None,
        remaining_secs: None,
    };
    for e in [e1, e2, e3] {
        assert!(e == exp && e.exit_code() == 4 && e.to_string() == "lease_busy:lock_contended");
    }

    let cs = c.bare_cfg(&sd);
    let a = c.jf("lease acquire --holder Arch-A --ttl 120 --json", &cs);
    assert!(a["holder"] == "Arch-A" && mode_of(&sd.join("x_search_lease.json")) == 0o600);
    let eb = c
        .cli("lease acquire --holder Arch-B --json", &cs, &Forbid)
        .unwrap_err();
    assert!(busy_by(&eb, "Arch-A"));

    let tok_a = a["token"].as_str().unwrap();
    let sd_idle = c.p("idle_sh");
    let sh_a = StateFileLock::try_acquire_shared(&sd.join("x_search_lease.lock"))
        .unwrap()
        .unwrap();
    let sh_idle = StateFileLock::try_acquire_shared(&sd_idle.join("x_search_lease.lock"))
        .unwrap()
        .unwrap();
    // (1) Shared read locks never block concurrent read admissions (leased or unleased)
    assert!(verify_lease_admission_with(&sd, Some(tok_a), now_s, |_| true).is_ok());
    assert!(verify_lease_admission_with(&sd_idle, None, now_s, |_| true).is_ok());
    // (2) Contenders hit lockless fast-path (holder=Arch-A) without contending on LOCK_EX
    let e_fast_acq = acquire_lease_with(&sd, &req("Arch-B", 60), now_s, |_| true).unwrap_err();
    let e_fast_rel = release_lease_with(&sd, TOK_ZERO, now_s, |_| true).unwrap_err();
    assert!(busy_by(&e_fast_acq, "Arch-A") && busy_by(&e_fast_rel, "Arch-A"));
    // (3) Shared read locks DO block real LOCK_EX writes (idle acquire & valid-token release)
    let e_sh_acq = acquire_lease_with(&sd_idle, &req("Idle-W", 60), now_s, |_| true).unwrap_err();
    let e_sh_rel = release_lease_with(&sd, tok_a, now_s, |_| true).unwrap_err();
    assert!(e_sh_acq == exp && !sd_idle.join("x_search_lease.json").exists());
    assert!(e_sh_rel == exp && is_act(&sd, now_s(), true));
    // (4) Once shared locks drop, both exclusive writes immediately succeed
    drop(sh_a);
    drop(sh_idle);
    assert_eq!(acq(&sd_idle, "Idle-W", 60, now_s()).holder, "Idle-W");
    assert_eq!(
        release_lease_with(&sd, tok_a, now_s, |_| true).unwrap(),
        ReleaseOutcome::Released {
            holder: "Arch-A".into()
        }
    );

    let (rsd, bar) = (Arc::new(c.p("race")), Arc::new(Barrier::new(6)));
    let hs: Vec<_> = (0..6)
        .map(|i| {
            let (b, d) = (Arc::clone(&bar), Arc::clone(&rsd));
            thread::spawn(move || {
                b.wait();
                acquire_lease_with(&d, &req(&format!("w-{i}"), 60), || 2000.0, |_| true)
            })
        })
        .collect();
    let wins = hs
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(|r| match r {
            Ok(_) => true,
            Err(SearchError::LeaseBusy { .. }) => false,
            Err(e) => panic!("unexpected: {e:?}"),
        })
        .count();
    assert_eq!(wins, 1);
}

#[test]
fn t4_entry_precheck_zero_xai_fallback_explicit_xai_exempt_and_valid_token() {
    let c = Ctx::new("t4");
    let sd = c.p("state");
    let base = c.dual_cfg(&sd);
    let (cs, rec) = (c.cfg("dual.json", &base), acq(&sd, "Arch-A", 300, now_s()));
    c.exit4("rust --json", &cs);
    c.exit4(&format!("rust --lease-token {TOK_BAD} --json"), &cs);
    assert!(!sd.join("tier3_state.json").exists());

    for (name, is_off) in [("xf.json", false), ("off.json", true)] {
        let mut v = base.clone();
        if is_off {
            v["tier3"]["enabled"] = json!(false);
        } else {
            v["provider_order"] = json!(["xai", "twitter_cli"]);
        }
        c.exit4("rust --json", &c.cfg(name, &v));
    }

    let csd = c.p("corrupt_t3");
    let _ = acq(&csd, "Arch-C", 300, now_s());
    write_priv(&csd.join("tier3_state.json"), "{broken", 0o600);
    let ccs = c.cfg("cc.json", &c.dual_cfg(&csd));
    c.exit4("rust", &ccs);
    c.exit4("doctor --online", &ccs);

    let (r, t) = (DualMock(Mutex::new(vec![])), &rec.token);
    assert!(
        c.cli("rust --provider xai --json", &cs, &r)
            .unwrap()
            .contains("\"xai\"")
    );
    for prefix in ["rust", "rust --provider twitter_cli", "doctor --online"] {
        let cmd = format!("{prefix} --lease-token {t} --json");
        assert!(!c.cli(&cmd, &cs, &r).unwrap().contains(t));
    }
    let od = c.cli("doctor --json", &cs, &Forbid).unwrap();
    let dv: Value = serde_json::from_str(&od).unwrap();
    assert!(dv["lease"]["active"] == true && dv["lease"]["holder"] == "Arch-A" && !od.contains(t));
}

#[test]
fn t5_sleep_handoff_expiry_with_cooldown_and_valid_holder_fallback() {
    let c = Ctx::new("t5");
    let sd1 = c.p("s1");
    let _ = acq(&sd1, "other", 120, 1000.0);
    set_t3(&sd1, 999.0, 1500.0);
    let e1 = c
        .sleep("s1", Some(TOK_BAD.into()), false, &Forbid, |_, _| {})
        .unwrap_err();
    let s1_raw = fs::read_to_string(sd1.join("tier3_state.json")).unwrap();
    assert!(e1.exit_code() == 4 && s1_raw.contains("999"));

    let sd2 = c.p("s2");
    let r2 = acq(&sd2, "arch-a", 15, 1000.0);
    set_t3(&sd2, 1014.0, 0.0);
    let e2 = c
        .sleep("s2", Some(r2.token.clone()), false, &Forbid, |d, cl| {
            *cl.lock().unwrap() = 1020.0;
            let _ = acq(d, "arch-b", 120, 1020.0);
            trip_cd(d, 1020.0);
        })
        .unwrap_err();
    let rel2 = release_lease_with(&sd2, &r2.token, || 1020.0, |_| true).unwrap_err();
    assert!(busy_by(&e2, "arch-b") && busy_by(&rel2, "arch-b"));

    for (tag, doc) in [("s3s", false), ("s3d", true)] {
        let sd3 = c.p(tag);
        let r3 = acq(&sd3, "arch-a", 15, 1000.0);
        set_t3(&sd3, 1014.0, 0.0);
        let e3 = c
            .sleep(tag, Some(r3.token), doc, &Forbid, |d, cl| {
                *cl.lock().unwrap() = 1020.0;
                trip_cd(d, 1020.0);
            })
            .unwrap_err();
        assert_eq!(e3, SearchError::LeaseExpired);
    }

    set_t3(&c.p("s4"), 1014.0, 0.0);
    let e4 = c
        .sleep("s4", None, false, &Forbid, |d, cl| {
            *cl.lock().unwrap() = 1016.0;
            let _ = acq(d, "arch-b", 60, 1016.0);
            trip_cd(d, 1016.0);
        })
        .unwrap_err();
    assert!(busy_by(&e4, "arch-b"));

    let sd5 = c.p("s5");
    let r5 = acq(&sd5, "arch-a", 300, 1000.0);
    set_t3(&sd5, 1014.0, 0.0);
    let r = DualMock(Mutex::new(vec![]));
    let out = c
        .sleep("s5", Some(r5.token), false, &r, |d, cl| {
            *cl.lock().unwrap() = 1016.0;
            trip_cd(d, 1016.0);
        })
        .unwrap();
    assert!(
        out == format!("{:?}", Some(ProviderName::Xai)) && *r.0.lock().unwrap() == vec!["curl"]
    );
}

#[test]
fn t6_safe_release_wrong_token_and_corrupt_tier3_isolation() {
    let (c, fb_ok) = (Ctx::new("t6"), |s: &str, cs: &str, c: &Ctx| c.jf(s, cs));
    let (sd, cs) = (c.p("state"), c.bare_cfg(&c.p("state")));
    let a = fb_ok("lease acquire --holder Arch-A --json", &cs, &c);
    let tok = a["token"].as_str().unwrap();
    c.exit4(&format!("lease release --token {TOK_ZERO} --json"), &cs);
    assert!(sd.join("x_search_lease.json").exists());
    write_priv(&sd.join("tier3_state.json"), "{corrupt", 0o600);
    let rel = format!("lease release --token {tok} --json");
    assert!(c.jf(&rel, &cs)["status"] == "released" && !sd.join("x_search_lease.json").exists());
    assert_eq!(c.jf(&rel, &cs)["status"], "not_held");
    let acq_b = "lease acquire --holder Arch-B --json";
    assert!(is_corrupt(c.cli(acq_b, &cs, &Forbid)));
    fs::remove_file(sd.join("tier3_state.json")).unwrap();
    assert_eq!(c.jf(acq_b, &cs)["holder"], "Arch-B");
}

#[test]
fn t7_no_lease_compat_and_expired_token_core_and_cli() {
    let (c, r) = (Ctx::new("t7"), DualMock(Mutex::new(vec![])));
    let sd = c.p("st");
    let cs = c.cfg("c.json", &c.dual_cfg(&sd));
    assert!(
        c.cli("rust --json", &cs, &r)
            .unwrap()
            .contains("\"twitter_cli\"")
    );

    let rec = acq(&sd, "arch-a", 30, 1000.0);
    let (tok, al) = (Some(rec.token.as_str()), |_: u32| true);
    for t in [1030.0, 1031.0] {
        let now = || t;
        let r1 = verify_lease_access_readonly_with(&sd, tok, now, al);
        let r2 = verify_lease_admission_with(&sd, tok, now, al);
        assert!(r1 == Err(SearchError::LeaseExpired) && r2 == Err(SearchError::LeaseExpired));
        assert!(verify_lease_access_readonly_with(&sd, None, now, al).is_ok());
        assert!(verify_lease_admission_with(&sd, None, now, al).is_ok());
    }

    write_priv(
        &sd.join("x_search_lease.json"),
        &rec_json(TOK_L, "old", 1300.0),
        0o600,
    );
    let e = c
        .cli(&format!("rust --lease-token {TOK_L} --json"), &cs, &Forbid)
        .unwrap_err();
    assert_eq!(e, SearchError::LeaseExpired);
    assert!(
        c.cli("rust --json", &cs, &r)
            .unwrap()
            .contains("\"twitter_cli\"")
    );
}

#[test]
fn t8_wall_clock_boundaries_skew_grace_and_pid_reclaim() {
    let c = Ctx::new("t8");
    let sd = c.p("state");
    let _ = acq(&sd, "clock-a", 60, 1000.0);
    assert!(!is_act(&sd, 1060.0, true) && is_act(&sd, 940.0, true));
    assert!(
        !is_act(&sd, 939.999, true)
            && sd.join("x_search_lease.json").exists()
            && is_act(&sd, 1010.0, true)
    );
    assert_eq!(acq(&sd, "clock-b", 60, 939.999).holder, "clock-b");

    assert!(is_pid_alive_posix(std::process::id()));
    let mut ch = StdCommand::new("/bin/sh")
        .args(["-c", "exit 0"])
        .spawn()
        .unwrap();
    let dead = ch.id();
    let _ = ch.wait().unwrap();
    assert!(!is_pid_alive_posix(dead));

    let mut dr = req("dead", 60);
    dr.pid = Some(dead);
    let e = acquire_lease_with(&sd, &dr, || 2000.0, is_pid_alive_posix).unwrap_err();
    assert_eq!(e.exit_code(), 2);

    let sdp = c.p("state_pid");
    let mut pr = req("pid-a", 300);
    pr.pid = Some(99999);
    let _ = acquire_lease_with(&sdp, &pr, || 2000.0, |_| true).unwrap();
    assert!(!is_act(&sdp, 2010.0, false));
    let taken = acquire_lease_with(&sdp, &req("pid-b", 60), || 2010.0, |_| false).unwrap();
    assert_eq!(taken.holder, "pid-b");
}

#[test]
fn t9_cooldown_fast_fail_and_xai_reachability_matrix() {
    let (c, cd) = (Ctx::new("t9"), now_s() + 600.0);
    let cases = [
        ("no_key", json!(["twitter_cli", "xai"]), true, "", false),
        ("xai_off", json!(["twitter_cli", "xai"]), false, "k", false),
        ("not_in_order", json!(["twitter_cli"]), true, "k", false),
        ("xai_ready", json!(["twitter_cli", "xai"]), true, "k", true),
    ];
    for (name, order, xai_en, key, ok) in cases {
        let sd = c.p(&format!("sd_{name}"));
        set_t3(&sd, 0.0, cd);
        let mut v = c.dual_cfg(&sd);
        v["provider_order"] = order;
        v["xai"]["enabled"] = json!(xai_en);
        v["xai"]["api_key"] = json!(key);
        let cs = c.cfg(&format!("c_{name}.json"), &v);
        let acq_cmd = format!("lease acquire --holder {name} --json");
        let res = c.cli(&acq_cmd, &cs, &Forbid);
        if !ok {
            let e = res.unwrap_err();
            assert!(matches!(e, SearchError::CircuitBreakerOpen { .. }) && e.exit_code() == 3);
            assert!(!sd.join("x_search_lease.json").exists());
        } else {
            let j: Value = serde_json::from_str(&res.unwrap()).unwrap();
            assert!(j["tier3_cooldown_remaining_secs"].as_u64().unwrap_or(0) > 0);
            let cmd = format!("rust --lease-token {} --json", j["token"].as_str().unwrap());
            let out = c.cli(&cmd, &cs, &DualMock(Mutex::new(vec![]))).unwrap();
            assert!(out.contains("\"xai\""));
        }
    }
}

#[test]
fn t10_symlink_fifo_oversize_mode_and_corrupt_json_fail_closed() {
    let c = Ctx::new("t10");
    let (real_sd, sym_sd, ext, s1) = (c.p("real"), c.p("sym"), c.p("ext.txt"), c.p("s1"));
    fs::create_dir_all(&real_sd).unwrap();
    symlink(&real_sd, &sym_sd).unwrap();
    assert_bad_sd(&sym_sd);

    fs::write(&ext, "KEEP").unwrap();
    fs::create_dir_all(&s1).unwrap();
    symlink(&ext, s1.join("x_search_lease.json")).unwrap();
    assert_bad_sd(&s1);
    assert_eq!(fs::read_to_string(&ext).unwrap(), "KEEP");

    for (tag, file) in [("s2", "x_search_lease.json"), ("s3", "x_search_lease.lock")] {
        let d = c.p(tag);
        fs::create_dir_all(&d).unwrap();
        symlink(c.p("missing"), d.join(file)).unwrap();
        assert_bad_sd(&d);
    }

    let (s4, s5, s6) = (c.p("s4"), c.p("s5"), c.p("s6"));
    fs::create_dir_all(&s4).unwrap();
    let cf = CString::new(s4.join("x_search_lease.json").as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(cf.as_ptr(), 0o600) }, 0);
    assert_bad_sd(&s4);

    write_priv(&s5.join("x_search_lease.json"), &" ".repeat(70_000), 0o600);
    assert_bad_sd(&s5);

    let s6_f = s6.join("x_search_lease.json");
    write_priv(&s6_f, &rec_json(TOK_L, "ok", 1060.0), 0o644);
    assert!(is_corrupt(inspect_lease_readonly_with(
        &s6,
        || 1010.0,
        |_| true
    )));
    assert!(!s6.join("x_search_lease.lock").exists() && mode_of(&s6_f) == 0o644);
    assert_bad_sd(&s6);

    let bad_tok = format!(" {TOK_L} ");
    let bad_rows = [
        (TOK_L, "ok", 1000.0),
        (TOK_L, "ok", 1014.0),
        (TOK_L, "ok", 1901.0),
        (TOK_U, "ok", 1060.0),
        (bad_tok.as_str(), "ok", 1060.0),
        (TOK_L, " ok ", 1060.0),
        (TOK_L, "bad\\nh", 1060.0),
    ];
    for (i, (t, h, exp)) in bad_rows.iter().enumerate() {
        let sd = c.p(&format!("sb_{i}"));
        let body = rec_json(t, h, *exp);
        write_priv(&sd.join("x_search_lease.json"), &body, 0o600);
        assert_bad_sd(&sd);
    }
    let (sec, s_bad) = ("deadbeefdeadbeefdeadbeefdeadbeef", c.p("sb_json"));
    let broken = format!(r#"{{"token":"{sec}", broken"#);
    write_priv(&s_bad.join("x_search_lease.json"), &broken, 0o600);
    let e = inspect_lease_readonly_with(&s_bad, || 1010.0, |_| true).unwrap_err();
    assert!(matches!(e, SearchError::StateCorrupt(_)) && !e.to_string().contains(sec));
    assert_bad_sd(&s_bad);
}

#[test]
fn t11_binary_subprocess_dual_channel_contract_and_redaction() {
    let c = Ctx::new("t11");
    let cs = c.bare_cfg(&c.p("state"));
    let bin = env!("CARGO_BIN_EXE_x-search");
    let run = |a: &str| StdCommand::new(bin).args(words(a)).output().unwrap();
    let oa = run(&format!(
        "lease acquire --holder Sub-A --ttl 120 --config {cs} --json"
    ));
    assert!(oa.status.success());
    let va: Value = serde_json::from_slice(&oa.stdout).unwrap();
    let tok_a = va["token"].as_str().unwrap();

    let t0 = Instant::now();
    let ob = run(&format!(
        "lease acquire --holder Sub-B --config {cs} --json"
    ));
    let _dt = t0.elapsed();
    assert_eq!(ob.status.code(), Some(4));
    let (so, se) = (
        String::from_utf8_lossy(&ob.stdout),
        String::from_utf8_lossy(&ob.stderr),
    );
    let vb: Value = serde_json::from_str(so.trim()).unwrap();
    assert!(vb["ok"] == false && vb["error"]["code"] == "lease_busy");
    assert!(
        vb["error"]["holder"] == "Sub-A" && vb["error"]["remaining_secs"].as_u64().unwrap_or(0) > 0
    );
    assert!(se.contains("error [lease_busy]:") && !so.contains(tok_a) && !se.contains(tok_a));
}
