use std::fs;
use std::path::PathBuf;
use std::process::Command;

use ar_route::diff::{DiffSource, load_diff, parse_unified_diff};
use ar_route::router::{R2Action, ReviewTier, evaluate_r2_gate, route_diff};
use ar_route::scanner::scan_static_flags;
use serde_json::Value;

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ar-route"))
}

fn temp_dir(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "ar_route_test_{}_{}_{}",
        name,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).expect("create temp dir");
    p
}

#[test]
fn test_anti_noise_lockfile_and_binary_filtering() {
    let mut diff = String::from(
        "diff --git a/Cargo.toml b/Cargo.toml\n\
         --- a/Cargo.toml\n\
         +++ b/Cargo.toml\n\
         @@ -1,3 +1,4 @@\n\
          [dependencies]\n\
         +serde_json = \"1\"\n\
         diff --git a/Cargo.lock b/Cargo.lock\n\
         --- a/Cargo.lock\n\
         +++ b/Cargo.lock\n\
         @@ -1,2 +1,120 @@\n",
    );
    for i in 0..120 {
        diff.push_str(&format!("+name = \"dep-{i}\"\n"));
    }
    diff.push_str(
        "diff --git a/assets/logo.png b/assets/logo.png\n\
         Binary files a/assets/logo.png and b/assets/logo.png differ\n",
    );

    let summary = parse_unified_diff(&diff, false);
    assert_eq!(summary.total_files(), 3);
    assert_eq!(summary.lock_or_generated_files(), 1);
    assert_eq!(summary.binary_files(), 1);
    assert_eq!(summary.effective_code_added(), 1);
    assert_eq!(summary.ignored_noise_lines(), 120);

    let scan = scan_static_flags(&summary);
    let route = route_diff(&summary, &scan, None);
    let names: Vec<&str> = route.selected_lenses.iter().map(|l| l.name).collect();
    assert!(names.contains(&"dependency"));
    assert!(
        !names.contains(&"simplification"),
        "120 Cargo.lock lines must NOT trigger simplification"
    );
    assert_ne!(route.tier, ReviewTier::Thorough);
}

#[test]
fn test_exempt_fast_path_and_quick_tier() {
    // F13: single-file <=10-line comment-only tweak -> Exempt.
    let comment_tweak = "\
diff --git a/src/util.rs b/src/util.rs
--- a/src/util.rs
+++ b/src/util.rs
@@ -10,3 +10,4 @@
 fn helper(x: u32) -> u32 {
+    // clearer comment explaining formula
     x.saturating_add(1)
 }
";
    let summary = parse_unified_diff(comment_tweak, false);
    let scan = scan_static_flags(&summary);
    let route = route_diff(&summary, &scan, None);
    assert_eq!(route.tier, ReviewTier::Exempt);
    assert_eq!(route.subagent_plan.max_subagents, 0);
    assert!(route.selected_lenses.is_empty());

    // Explicit --tier quick override still works on exempt diff.
    let overridden = route_diff(&summary, &scan, Some(ReviewTier::Quick));
    assert_eq!(overridden.tier, ReviewTier::Quick);
    assert_eq!(overridden.auto_tier, ReviewTier::Exempt);
    assert!(overridden.selected_lenses.len() <= 3);

    // F13: <=10-line actual production logic edit -> Quick (NOT Exempt).
    let logic_tweak = "\
diff --git a/src/util.rs b/src/util.rs
--- a/src/util.rs
+++ b/src/util.rs
@@ -10,3 +10,4 @@
 fn helper(x: u32) -> u32 {
-    x + 1
+    x.saturating_add(1)
 }
";
    let logic_summary = parse_unified_diff(logic_tweak, false);
    let logic_scan = scan_static_flags(&logic_summary);
    let logic_route = route_diff(&logic_summary, &logic_scan, None);
    assert_eq!(logic_route.tier, ReviewTier::Quick);

    // Docs-only change routes to quick (not exempt when > 10 lines).
    let mut doc_diff = String::from(
        "diff --git a/docs/guide.md b/docs/guide.md\n\
         --- a/docs/guide.md\n\
         +++ b/docs/guide.md\n\
         @@ -1,2 +1,18 @@\n",
    );
    for i in 0..16 {
        doc_diff.push_str(&format!("+Line {i} explaining workflow\n"));
    }
    let doc_summary = parse_unified_diff(&doc_diff, false);
    let doc_scan = scan_static_flags(&doc_summary);
    let doc_route = route_diff(&doc_summary, &doc_scan, None);
    assert_eq!(doc_route.tier, ReviewTier::Quick);
    assert_eq!(doc_summary.code_files(), 0);
}

#[test]
fn test_static_scanner_distinguishes_prod_comments_and_inline_tests() {
    let diff = "\
diff --git a/src/engine.rs b/src/engine.rs
--- a/src/engine.rs
+++ b/src/engine.rs
@@ -1,4 +1,22 @@
+pub fn process(url: &str) -> usize {
+    // Do not call .unwrap() here; https://example.com
+    let s = \"https://example.com\"; // .expect( in trailing comment ignored
+    let n = url.parse::<usize>().unwrap();
+    unsafe { std::hint::black_box(n + s.len()) }
+}
+
+#[cfg(test)]
+mod tests {
+    #[test]
+    fn ok() {
+        let x = \"42\".parse::<usize>().unwrap();
+        assert_eq!(x, 42);
+    }
+}
diff --git a/tests/integration_test.rs b/tests/integration_test.rs
--- a/tests/integration_test.rs
+++ b/tests/integration_test.rs
@@ -1,2 +1,5 @@
+fn helper() {
+    let _ = \"1\".parse::<u32>().expect(\"test ok\");
+}
";
    let summary = parse_unified_diff(diff, false);
    let scan = scan_static_flags(&summary);

    // Prod has exactly 1 unwrap + 1 unsafe = 2 prod high flags.
    assert_eq!(scan.prod_high_count, 2, "flags: {:?}", scan.flags);
    assert_eq!(scan.prod_unsafe_count, 1);

    // Inline #[cfg(test)] and tests/integration_test.rs are tagged in_test=true (info).
    let test_flags: Vec<_> = scan.flags.iter().filter(|f| f.in_test).collect();
    assert_eq!(test_flags.len(), 2);

    // Production unsafe triggers Thorough tier with max 3 subagents & concurrency 2.
    let route = route_diff(&summary, &scan, None);
    assert_eq!(route.tier, ReviewTier::Thorough);
    assert_eq!(route.subagent_plan.max_subagents, 3);
    assert_eq!(route.subagent_plan.max_concurrency, 2);
}

#[test]
fn test_lens_priority_capping_and_dropped_lenses_transparency() {
    // Construct a diff that triggers > 6 lenses without security-boundary (Standard cap = 6).
    let mut diff = String::from(
        "diff --git a/src/proxy_adapter.rs b/src/proxy_adapter.rs\n\
         --- a/src/proxy_adapter.rs\n\
         +++ b/src/proxy_adapter.rs\n\
         @@ -1,8 +1,98 @@\n\
         -pub fn old_forward(a: u32) -> u32 {\n\
         -    let x = a + 1;\n\
         -    let y = x + 2;\n\
         -    let z = y + 3;\n\
         -    z\n\
         -}\n\
         +// Wire protocol invariant: HTTP schema v2\n\
         +pub struct ProxyAdapter { pub count: u32 }\n\
         +pub async fn forward_req(a: u64) -> u32 {\n\
         +    let v = Some(a as u32).unwrap_or(0);\n\
         +    let _ = std::sync::Mutex::new(v);\n",
    );
    for i in 0..85 {
        diff.push_str(&format!("+    let step_{i} = v.saturating_add({i});\n"));
    }
    diff.push_str(
        "+    v\n\
         +}\n\
         diff --git a/Cargo.toml b/Cargo.toml\n\
         --- a/Cargo.toml\n\
         +++ b/Cargo.toml\n\
         @@ -1,2 +1,3 @@\n\
         +serde_json = \"1\"\n",
    );

    let summary = parse_unified_diff(&diff, false);
    let scan = scan_static_flags(&summary);
    let route = route_diff(&summary, &scan, Some(ReviewTier::Standard));

    assert_eq!(route.selected_lenses.len(), 6);
    assert!(
        !route.dropped_lenses.is_empty(),
        "overflowing lenses must be reported in dropped_lenses"
    );
    // Strict priority ordering preserved.
    for w in route.selected_lenses.windows(2) {
        assert!(w[0].priority <= w[1].priority);
    }
    let selected_names: Vec<&str> = route.selected_lenses.iter().map(|l| l.name).collect();
    assert!(selected_names.contains(&"silent-failure"));
    assert!(selected_names.contains(&"correctness-linescan"));
    assert!(selected_names.contains(&"cross-file-impact"));
    assert!(selected_names.contains(&"removed-behavior"));
    assert!(selected_names.contains(&"concurrency"));
}

#[test]
fn test_r2_convergence_gate_decisions() {
    let small_fix = "\
diff --git a/src/math.rs b/src/math.rs
--- a/src/math.rs
+++ b/src/math.rs
@@ -5,3 +5,4 @@
 fn calc(a: u64, b: u64) -> u64 {
-    a + b
+    a.saturating_add(b)
 }
";
    let s = parse_unified_diff(small_fix, false);
    let sc = scan_static_flags(&s);

    // R1 small low-risk fix -> main agent closes directly.
    let d1 = evaluate_r2_gate(&s, &sc, 1, false);
    assert_eq!(d1.action, R2Action::MainAgentClose);
    assert_eq!(d1.max_subagents, 0);

    // Same fix when previous round had BLOCKER/HIGH -> triggers R2 incremental (1 subagent).
    let d2 = evaluate_r2_gate(&s, &sc, 1, true);
    assert_eq!(d2.action, R2Action::RunR2Incremental);
    assert_eq!(d2.max_subagents, 1);

    // Round >= 2 -> hard circuit breaker ESCALATE_OR_STOP.
    let d3 = evaluate_r2_gate(&s, &sc, 2, true);
    assert_eq!(d3.action, R2Action::EscalateOrStop);
    assert_eq!(d3.max_subagents, 0);

    // Security-touching fix -> triggers R2 incremental even without --prev-had-high.
    let sec_fix = "\
diff --git a/src/guard.rs b/src/guard.rs
--- a/src/guard.rs
+++ b/src/guard.rs
@@ -1,2 +1,4 @@
+fn check(p: &std::path::Path) -> bool {
+    std::fs::read_link(p).is_ok()
+}
";
    let ss = parse_unified_diff(sec_fix, false);
    let ssc = scan_static_flags(&ss);
    let d4 = evaluate_r2_gate(&ss, &ssc, 1, false);
    assert_eq!(d4.action, R2Action::RunR2Incremental);
    assert_eq!(d4.max_subagents, 1);
}

#[test]
fn test_cli_end_to_end_real_git_repo_and_security_guards() {
    let dir = temp_dir("git_e2e");
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };

    run_git(&["init", "-q", "-b", "main"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test"]);

    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("src/lib.rs"), "pub fn base() -> u32 { 1 }\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-q", "-m", "init"]);

    // Modify tracked file + add untracked file.
    fs::write(
        dir.join("src/lib.rs"),
        "pub fn base() -> u32 { 1 }\n\
         pub fn run_cmd(arg: &str) -> bool {\n\
             std::process::Command::new(\"echo\").arg(arg).status().is_ok()\n\
         }\n",
    )
    .unwrap();
    fs::write(dir.join("src/new_untracked.rs"), "fn brand_new() {}\n").unwrap();

    // 1. Default working-tree route --json.
    let out = Command::new(bin_path())
        .args(["-C", dir.to_str().unwrap(), "--json"])
        .output()
        .expect("run ar-route");
    assert_eq!(out.status.code(), Some(0));
    let val: Value = serde_json::from_slice(&out.stdout).expect("valid json");
    assert_eq!(val["mode"], "route");
    assert_eq!(val["tier"], "standard"); // Command::new stays Standard with security-boundary lens
    assert_eq!(val["subagent_plan"]["max_subagents"], 2);
    assert_eq!(val["untracked_files"][0], "src/new_untracked.rs");

    // 2. Quoted path / space filename parsing via load_diff (--staged).
    fs::write(dir.join("src/my file.rs"), "fn a() { let _ = 1; }\n").unwrap();
    run_git(&["add", "src/my file.rs"]);
    let staged = load_diff(&dir, &DiffSource::Staged).expect("load staged");
    assert_eq!(staged.files.len(), 1);
    assert_eq!(staged.files[0].path, "src/my file.rs");

    // 3. Option injection guard on --range.
    let inj = Command::new(bin_path())
        .args(["-C", dir.to_str().unwrap(), "--range=--output=/tmp/evil"])
        .output()
        .expect("run ar-route injection");
    assert_eq!(inj.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&inj.stderr).contains("option injection"),
        "stderr: {}",
        String::from_utf8_lossy(&inj.stderr)
    );

    // 4. Conflicting diff sources rejected with exit 2.
    let conflict = Command::new(bin_path())
        .args(["--staged", "--range", "HEAD~1..HEAD"])
        .output()
        .expect("run ar-route conflict");
    assert_eq!(conflict.status.code(), Some(2));

    // 5. Invalid --round 0 rejected with exit 2.
    let bad_round = Command::new(bin_path())
        .args(["--mode", "r2-check", "--round", "0"])
        .output()
        .expect("run ar-route bad round");
    assert_eq!(bad_round.status.code(), Some(2));

    // 6. --help and --version exit 0.
    let help = Command::new(bin_path()).arg("--help").output().unwrap();
    assert_eq!(help.status.code(), Some(0));
    let ver = Command::new(bin_path()).arg("--version").output().unwrap();
    assert_eq!(ver.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&ver.stdout).contains("ar-route 1.0.0"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_standard_review_regressions_f1_to_f13() {
    // F1: #[cfg(test)] use/mod/fn must NOT permanently latch in_test_context for later prod code.
    let f1_diff = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,11 @@
+#[cfg(test)]
+use crate::mock::Fake;
+#[cfg(test)]
+fn helper() { let _ = \"1\".parse::<u32>().unwrap(); }
+pub fn real_prod(x: &str) -> usize {
+    let v = x.parse::<usize>().unwrap();
+    unsafe { std::hint::black_box(v) }
+}
";
    let f1_sum = parse_unified_diff(f1_diff, false);
    let f1_scan = scan_static_flags(&f1_sum);
    assert_eq!(
        f1_scan.prod_unsafe_count, 1,
        "F1: prod unsafe after closed #[cfg(test)] fn"
    );
    assert_eq!(
        f1_scan.prod_high_count, 2,
        "F1: prod unwrap + unsafe must remain High"
    );
    let f1_route = route_diff(&f1_sum, &f1_scan, None);
    assert_eq!(f1_route.tier, ReviewTier::Thorough);

    // F2: Pointer dereference `*ptr = ...` and inline `/* SAFETY */ unsafe` must NOT be skipped.
    let f2_diff = "\
diff --git a/src/ptr.rs b/src/ptr.rs
--- a/src/ptr.rs
+++ b/src/ptr.rs
@@ -1,2 +1,5 @@
+pub fn write_it(ptr: *mut u32, s: &str) {
+    *ptr = s.parse::<u32>().unwrap();
+    /* tag */ unsafe { std::ptr::write(ptr, 1) };
+}
";
    let f2_sum = parse_unified_diff(f2_diff, false);
    let f2_scan = scan_static_flags(&f2_sum);
    assert_eq!(f2_scan.prod_high_count, 2, "F2 flags: {:?}", f2_scan.flags);
    assert_eq!(f2_scan.prod_unsafe_count, 1);

    // F3: Rust lifetimes, Rust raw strings, JS backticks, Shell $# / single-quote backslash.
    let f3_diff = "\
diff --git a/src/lt.rs b/src/lt.rs
--- a/src/lt.rs
+++ b/src/lt.rs
@@ -1,2 +1,6 @@
+pub fn f(s: &'static str) -> usize { s.len() } // avoid .unwrap() and unsafe
+pub fn g() -> &'static str { r#\"raw \"quote\" here\"# } // avoid unsafe
diff --git a/src/web.ts b/src/web.ts
--- a/src/web.ts
+++ b/src/web.ts
@@ -1,2 +1,4 @@
+const u = `https://example.com`; eval(userInput);
diff --git a/scripts/run.sh b/scripts/run.sh
--- a/scripts/run.sh
+++ b/scripts/run.sh
@@ -1,2 +1,5 @@
+if [ $# -gt 0 ]; then rm -rf /tmp/x; fi
+echo 'a\\' ; eval \"$cmd\"
";
    let f3_sum = parse_unified_diff(f3_diff, false);
    let f3_scan = scan_static_flags(&f3_sum);
    // Rust lifetime + raw string comments must NOT trigger false flags.
    assert!(
        !f3_scan.flags.iter().any(|f| f.file == "src/lt.rs"),
        "F3: Rust lifetime/raw-string comment triggered false flag: {:?}",
        f3_scan.flags
    );
    // JS backtick + eval MUST trigger process-exec.
    assert!(
        f3_scan
            .flags
            .iter()
            .any(|f| f.file == "src/web.ts" && f.category == "process-exec"),
        "F3: JS backtick evasion missed eval: {:?}",
        f3_scan.flags
    );
    // Shell $# + rm -rf and single-quote backslash + eval MUST both trigger.
    assert!(
        f3_scan
            .flags
            .iter()
            .any(|f| f.file == "scripts/run.sh" && f.category == "destructive-fs"),
        "F3: Shell $# evasion missed rm -rf: {:?}",
        f3_scan.flags
    );
    assert!(
        f3_scan
            .flags
            .iter()
            .any(|f| f.file == "scripts/run.sh" && f.category == "process-exec"),
        "F3: Shell single-quote backslash missed eval: {:?}",
        f3_scan.flags
    );

    // F4: Small Shell eval / Python exec / bare except must NEVER route to Exempt.
    for (file, body) in [
        ("scripts/s.sh", "+eval \"$1\"\n"),
        ("src/api.py", "+exec(user_code)\n"),
        ("src/cli.ts", "+execSync(cmd)\n"),
        ("src/worker.py", "+except:\n+    pass\n"),
    ] {
        let d = format!(
            "diff --git a/{file} b/{file}\n--- a/{file}\n+++ b/{file}\n@@ -1,1 +1,3 @@\n{body}"
        );
        let s = parse_unified_diff(&d, false);
        let sc = scan_static_flags(&s);
        let r = route_diff(&s, &sc, None);
        assert_ne!(
            r.tier,
            ReviewTier::Exempt,
            "F4: {file} must never be Exempt"
        );
    }

    // F5: Untracked-only working tree must never return Exempt / empty lenses / MAIN_AGENT_CLOSE.
    let mut f5_sum = parse_unified_diff("", false);
    f5_sum.untracked_files = vec!["src/auth.rs".to_string(), "src/worker.rs".to_string()];
    let f5_scan = scan_static_flags(&f5_sum);
    let f5_route = route_diff(&f5_sum, &f5_scan, None);
    assert_eq!(f5_route.tier, ReviewTier::Thorough);
    assert!(!f5_route.selected_lenses.is_empty());
    let f5_r2 = evaluate_r2_gate(&f5_sum, &f5_scan, 1, false);
    assert_eq!(f5_r2.action, R2Action::RunR2Incremental);

    // F6: Truncated diff must fail closed to Thorough and RUN_R2_INCREMENTAL.
    let f6_sum = parse_unified_diff(
        "diff --git a/README.md b/README.md\n--- a/README.md\n+++ b/README.md\n@@ -1,1 +1,2 @@\n+hi\n",
        true,
    );
    let f6_scan = scan_static_flags(&f6_sum);
    let f6_route = route_diff(&f6_sum, &f6_scan, None);
    assert_eq!(f6_route.tier, ReviewTier::Thorough);
    let f6_r2 = evaluate_r2_gate(&f6_sum, &f6_scan, 1, false);
    assert_eq!(f6_r2.action, R2Action::RunR2Incremental);

    // F7: 110 early test Info flags must NOT crowd out a late prod destructive-fs High flag.
    let mut f7_diff = String::from(
        "diff --git a/tests/a_lots_test.rs b/tests/a_lots_test.rs\n\
         --- a/tests/a_lots_test.rs\n\
         +++ b/tests/a_lots_test.rs\n\
         @@ -1,1 +1,111 @@\n",
    );
    for i in 0..110 {
        f7_diff.push_str(&format!("+let x_{i} = \"1\".parse::<u32>().unwrap();\n"));
    }
    f7_diff.push_str(
        "diff --git a/scripts/z_clean.sh b/scripts/z_clean.sh\n\
         --- a/scripts/z_clean.sh\n\
         +++ b/scripts/z_clean.sh\n\
         @@ -1,1 +1,2 @@\n\
         +rm -rf \"$TARGET\"\n",
    );
    let f7_sum = parse_unified_diff(&f7_diff, false);
    let f7_scan = scan_static_flags(&f7_sum);
    assert!(f7_scan.flags_truncated);
    assert_eq!(
        f7_scan.flags[0].file, "scripts/z_clean.sh",
        "F7: prod High must sort first"
    );
    let f7_route = route_diff(&f7_sum, &f7_scan, None);
    assert_eq!(f7_route.tier, ReviewTier::Thorough);
    assert!(
        f7_route.security_lenses.contains(&"security-boundary"),
        "F7: security-boundary must survive flag truncation"
    );

    // F8: Standalone multi-file diff + tab-timestamp /dev/null deletion.
    let f8_diff = "\
--- a/README.md\t2026-01-01 00:00:00
+++ b/README.md\t2026-01-02 00:00:00
@@ -1,1 +1,2 @@
 title
+extra doc
--- a/src/auth.rs\t2026-01-01 00:00:00
+++ /dev/null\t1970-01-01 00:00:00
@@ -1,1 +0,0 @@
-pub fn verify() {}
";
    let f8_sum = parse_unified_diff(f8_diff, false);
    assert_eq!(
        f8_sum.files.len(),
        2,
        "F8: both standalone files must be parsed"
    );
    assert_eq!(f8_sum.files[1].path, "src/auth.rs");
    assert!(f8_sum.files[1].is_deleted_file);
    assert!(!f8_sum.files[1].is_new_file);

    // F9: Path containing " b/" and mixed unquoted->quoted header.
    let f9_diff = "\
diff --git a/foo b/bar.rs b/foo b/bar.rs
--- a/foo b/bar.rs
+++ b/foo b/bar.rs
@@ -1,1 +1,2 @@
 fn a() {}
+fn b() {}
diff --git a/old.rs \"b/src/\\344\\270\\255.rs\"
copy from old.rs
copy to \"src/\\344\\270\\255.rs\"
";
    let f9_sum = parse_unified_diff(f9_diff, false);
    assert_eq!(f9_sum.files.len(), 2);
    assert_eq!(f9_sum.files[0].path, "foo b/bar.rs");
    assert!(f9_sum.files[0].old_path.is_none());
    assert_eq!(f9_sum.files[1].path, "src/中.rs");

    // F10: String literals & method `.eval()` / `exception_msg` must NOT false-positive.
    let f10_diff = "\
diff --git a/src/info.rs b/src/info.rs
--- a/src/info.rs
+++ b/src/info.rs
@@ -1,1 +1,6 @@
+pub fn msg() {
+    println!(\"avoid .unwrap() and unsafe symlink --force\");
+    let exception_msg = \"ok\";
+    let _ = exception_msg.len();
+}
diff --git a/src/ml.py b/src/ml.py
--- a/src/ml.py
+++ b/src/ml.py
@@ -1,1 +1,3 @@
+def infer(model):
+    model.eval()
";
    let f10_sum = parse_unified_diff(f10_diff, false);
    let f10_scan = scan_static_flags(&f10_sum);
    assert_eq!(
        f10_scan.prod_high_count, 0,
        "F10 flags: {:?}",
        f10_scan.flags
    );
    assert_eq!(
        f10_scan.prod_medium_count, 0,
        "F10 flags: {:?}",
        f10_scan.flags
    );
    let f10_route = route_diff(&f10_sum, &f10_scan, None);
    assert_ne!(f10_route.tier, ReviewTier::Thorough);

    // F11: src/target/sandbox.rs, src/test_auth.rs, src/spec/policy.rs, requirements.txt, CMakeLists.txt.
    let f11_diff = "\
diff --git a/src/target/sandbox.rs b/src/target/sandbox.rs
--- a/src/target/sandbox.rs
+++ b/src/target/sandbox.rs
@@ -1,1 +1,2 @@
+pub fn run() { unsafe {} }
diff --git a/src/test_auth.rs b/src/test_auth.rs
--- a/src/test_auth.rs
+++ b/src/test_auth.rs
@@ -1,1 +1,2 @@
+pub fn check() {}
diff --git a/src/spec/policy.rs b/src/spec/policy.rs
--- a/src/spec/policy.rs
+++ b/src/spec/policy.rs
@@ -1,1 +1,2 @@
+pub fn rule() {}
diff --git a/requirements.txt b/requirements.txt
--- a/requirements.txt
+++ b/requirements.txt
@@ -1,1 +1,2 @@
+requests==2.32.0
diff --git a/CMakeLists.txt b/CMakeLists.txt
--- a/CMakeLists.txt
+++ b/CMakeLists.txt
@@ -1,1 +1,2 @@
+project(demo)
";
    let f11_sum = parse_unified_diff(f11_diff, false);
    assert!(
        !f11_sum.files[0].is_lock_or_generated,
        "F11: src/target/ must not be ignored"
    );
    assert!(
        !f11_sum.files[1].is_test_file,
        "F11: src/test_auth.rs is prod Rust"
    );
    assert!(
        !f11_sum.files[2].is_test_file,
        "F11: src/spec/policy.rs is prod Rust"
    );
    assert!(
        !f11_sum.files[3].is_doc_file,
        "F11: requirements.txt is manifest, not doc"
    );
    assert!(
        !f11_sum.files[4].is_doc_file,
        "F11: CMakeLists.txt is build script, not doc"
    );

    // F12: author.rs and React hooks/useTheme.ts must NOT trigger security-boundary.
    let f12_diff = "\
diff --git a/src/author.rs b/src/author.rs
--- a/src/author.rs
+++ b/src/author.rs
@@ -1,1 +1,3 @@
+pub fn author_name() -> &'static str { \"alice\" }
diff --git a/src/hooks/useTheme.ts b/src/hooks/useTheme.ts
--- a/src/hooks/useTheme.ts
+++ b/src/hooks/useTheme.ts
@@ -1,1 +1,3 @@
+export function useTheme() { return \"dark\"; }
";
    let f12_sum = parse_unified_diff(f12_diff, false);
    let f12_scan = scan_static_flags(&f12_sum);
    let f12_route = route_diff(&f12_sum, &f12_scan, None);
    assert!(
        !f12_route.security_lenses.contains(&"security-boundary"),
        "F12: author.rs and useTheme.ts must not trigger security-boundary"
    );

    // F13: binary-only diff reason + round>=2 without high risk closes instead of escalating.
    let bin_only = parse_unified_diff(
        "diff --git a/assets/app.bin b/assets/app.bin\nBinary files a/assets/app.bin and b/assets/app.bin differ\n",
        false,
    );
    let bin_scan = scan_static_flags(&bin_only);
    let bin_route = route_diff(&bin_only, &bin_scan, None);
    assert_eq!(bin_route.tier, ReviewTier::Quick);
    assert!(
        bin_route.tier_reasons[0].contains("binary-only"),
        "F13 reason: {:?}",
        bin_route.tier_reasons
    );

    let low_r2_sum = parse_unified_diff(
        "diff --git a/src/x.rs b/src/x.rs\n--- a/src/x.rs\n+++ b/src/x.rs\n@@ -1,1 +1,2 @@\n+let y = 2;\n",
        false,
    );
    let low_r2_scan = scan_static_flags(&low_r2_sum);
    assert_eq!(
        evaluate_r2_gate(&low_r2_sum, &low_r2_scan, 2, false).action,
        R2Action::MainAgentClose
    );
    assert_eq!(
        evaluate_r2_gate(&low_r2_sum, &low_r2_scan, 2, true).action,
        R2Action::EscalateOrStop
    );
}

#[test]
fn test_r2_incremental_regressions() {
    // R2-1: #[cfg(test)] item with trailing comment + raw-string/block-comment brace inside test block.
    let r2_1 = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,14 @@
+#[cfg(test)]
+use crate::mock::Fake; // test-only import
+#[cfg(test)]
+mod tests {
+    fn t() {
+        let _ = r#\"say \"hi\" {\"#; /* { */
+    }
+}
+pub fn prod_after(x: &str) -> usize {
+    let v = x.parse::<usize>().unwrap();
+    unsafe { std::hint::black_box(v) }
+}
";
    let s1 = parse_unified_diff(r2_1, false);
    let sc1 = scan_static_flags(&s1);
    assert_eq!(sc1.prod_unsafe_count, 1, "R2-1 flags: {:?}", sc1.flags);
    assert_eq!(sc1.prod_high_count, 2, "R2-1 flags: {:?}", sc1.flags);
    assert_eq!(route_diff(&s1, &sc1, None).tier, ReviewTier::Thorough);

    // R2-2: Multi-hunk edits inside `mod tests` must NOT treat indented hunk header `    fn test_b()` as prod.
    let r2_2 = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -100,4 +100,6 @@ mod tests {
     #[test]
     fn test_a() {
+        let _ = \"1\".parse::<u32>().unwrap();
     }
@@ -140,3 +142,5 @@     fn test_b() {
         let a = 1;
+        let _ = \"2\".parse::<u32>().unwrap();
     }
";
    let s2 = parse_unified_diff(r2_2, false);
    let sc2 = scan_static_flags(&s2);
    assert_eq!(sc2.prod_high_count, 0, "R2-2 flags: {:?}", sc2.flags);
    assert!(sc2.flags.iter().all(|f| f.in_test));

    // R2-3: Closing block comment followed by executable code `*/ unsafe { ... }`.
    let r2_3 = "\
diff --git a/src/blk.rs b/src/blk.rs
--- a/src/blk.rs
+++ b/src/blk.rs
@@ -1,2 +1,4 @@
+pub fn f(p: *mut u32) {
+    */ unsafe { std::ptr::write(p, 1) };
+}
";
    let s3 = parse_unified_diff(r2_3, false);
    let sc3 = scan_static_flags(&s3);
    assert_eq!(sc3.prod_unsafe_count, 1, "R2-3 flags: {:?}", sc3.flags);
    assert_eq!(route_diff(&s3, &sc3, None).tier, ReviewTier::Thorough);

    // R2-4: JS/TS template literal `${...}` interpolations must remain visible to scanner & router.
    let r2_4 = "\
diff --git a/src/tpl.ts b/src/tpl.ts
--- a/src/tpl.ts
+++ b/src/tpl.ts
@@ -1,2 +1,5 @@
+export function run(cmd: string, userInput: string) {
+    const a = `result: ${execSync(cmd)}`;
+    const b = `nested: ${fn(`inner ${eval(userInput)}`)}`;
+    return a + b;
+}
";
    let s4 = parse_unified_diff(r2_4, false);
    let sc4 = scan_static_flags(&s4);
    assert_eq!(sc4.prod_medium_count, 2, "R2-4 flags: {:?}", sc4.flags);
    let r4 = route_diff(&s4, &sc4, None);
    assert_eq!(r4.tier, ReviewTier::Thorough);
    assert!(r4.security_lenses.contains(&"security-boundary"));
}

#[test]
fn r2_gate_ignores_test_line_additions_for_small_prod_fix() {
    // 1. Pure test additions (0 prod lines + 110 lines in tests/foo_test.rs) -> MainAgentClose.
    let mut pure_test_diff = String::from(
        "diff --git a/tests/foo_test.rs b/tests/foo_test.rs\n\
         --- a/tests/foo_test.rs\n\
         +++ b/tests/foo_test.rs\n\
         @@ -1,1 +1,111 @@\n\
          fn base() {}\n",
    );
    for i in 0..110 {
        pure_test_diff.push_str(&format!(
            "+fn test_case_{i}() {{ assert_eq!({i}, {i}); }}\n"
        ));
    }
    let pure_sum = parse_unified_diff(&pure_test_diff, false);
    assert_eq!(
        pure_sum.effective_prod_added() + pure_sum.effective_prod_removed(),
        0
    );
    assert_eq!(pure_sum.effective_code_added(), 110);
    let pure_scan = scan_static_flags(&pure_sum);
    let pure_dec = evaluate_r2_gate(&pure_sum, &pure_scan, 1, false);
    assert_eq!(
        pure_dec.action,
        R2Action::MainAgentClose,
        "pure test additions must close directly: {:?}",
        pure_dec.reasons
    );
    assert_eq!(pure_dec.max_subagents, 0);

    // 2. 12 prod lines in src/foo.rs + 110 test lines (inline #[cfg(test)] + tests/foo_test.rs).
    let mut mixed_diff = String::from(
        "diff --git a/src/foo.rs b/src/foo.rs\n\
         --- a/src/foo.rs\n\
         +++ b/src/foo.rs\n\
         @@ -1,2 +1,70 @@\n\
          fn compute(x: u64) -> u64 {\n",
    );
    for i in 0..12 {
        mixed_diff.push_str(&format!("+    let step_{i} = x.saturating_add({i});\n"));
    }
    mixed_diff.push_str("     x\n }\n+#[cfg(test)]\n+mod inline_tests {\n");
    for i in 0..53 {
        mixed_diff.push_str(&format!(
            "+    fn inline_t_{i}() {{ assert_eq!({i}, {i}); }}\n"
        ));
    }
    mixed_diff.push_str(
        "+}\n\
         diff --git a/tests/foo_test.rs b/tests/foo_test.rs\n\
         --- a/tests/foo_test.rs\n\
         +++ b/tests/foo_test.rs\n\
         @@ -1,1 +1,55 @@\n\
          fn base() {}\n",
    );
    for i in 0..54 {
        mixed_diff.push_str(&format!("+fn ext_t_{i}() {{ assert_eq!({i}, {i}); }}\n"));
    }
    let mixed_sum = parse_unified_diff(&mixed_diff, false);
    assert_eq!(
        mixed_sum.effective_prod_added() + mixed_sum.effective_prod_removed(),
        12
    );
    assert_eq!(mixed_sum.effective_code_added(), 122);
    let mixed_scan = scan_static_flags(&mixed_sum);
    let mixed_dec = evaluate_r2_gate(&mixed_sum, &mixed_scan, 1, false);
    assert_eq!(
        mixed_dec.action,
        R2Action::MainAgentClose,
        "12 prod lines + 110 test lines without risk signals must close directly: {:?}",
        mixed_dec.reasons
    );
    assert!(
        mixed_dec.reasons[0].contains("12 effective prod code lines <=80"),
        "unexpected reason: {:?}",
        mixed_dec.reasons
    );
}

#[test]
fn r2_gate_prod_line_boundary_80_vs_81_and_high_risk_override() {
    let make_prod_diff = |lines: usize| {
        let mut diff = format!(
            "diff --git a/src/calc.rs b/src/calc.rs\n\
             --- a/src/calc.rs\n\
             +++ b/src/calc.rs\n\
             @@ -1,2 +1,{} @@\n\
              fn calc(x: u64) -> u64 {{\n",
            lines + 2
        );
        for i in 0..lines {
            diff.push_str(&format!("+    let v_{i} = x.saturating_add({i});\n"));
        }
        diff.push_str("     x\n }\n");
        diff
    };

    // 80 pure prod lines -> MainAgentClose.
    let s80 = parse_unified_diff(&make_prod_diff(80), false);
    assert_eq!(s80.effective_prod_added(), 80);
    let sc80 = scan_static_flags(&s80);
    let d80 = evaluate_r2_gate(&s80, &sc80, 1, false);
    assert_eq!(
        d80.action,
        R2Action::MainAgentClose,
        "80 prod lines should close: {:?}",
        d80.reasons
    );
    assert!(
        d80.reasons[0].contains("80 effective prod code lines <=80"),
        "reason: {:?}",
        d80.reasons
    );

    // 81 pure prod lines -> RunR2Incremental.
    let s81 = parse_unified_diff(&make_prod_diff(81), false);
    assert_eq!(s81.effective_prod_added(), 81);
    let sc81 = scan_static_flags(&s81);
    let d81 = evaluate_r2_gate(&s81, &sc81, 1, false);
    assert_eq!(d81.action, R2Action::RunR2Incremental);
    assert!(
        d81.reasons
            .iter()
            .any(|r| r.contains("81 effective prod code lines (>80)")),
        "reasons: {:?}",
        d81.reasons
    );

    // 5 prod lines + prev_had_high -> RunR2Incremental.
    let s5 = parse_unified_diff(&make_prod_diff(5), false);
    let sc5 = scan_static_flags(&s5);
    assert_eq!(
        evaluate_r2_gate(&s5, &sc5, 1, true).action,
        R2Action::RunR2Incremental
    );

    // 5 prod lines + security-boundary -> RunR2Incremental.
    let sec_diff = "\
diff --git a/src/guard.rs b/src/guard.rs
--- a/src/guard.rs
+++ b/src/guard.rs
@@ -1,1 +1,6 @@
+fn check_path(p: &std::path::Path) -> bool {
+    let ok = std::fs::read_link(p).is_ok();
+    let a = 1;
+    let b = a + 1;
+    ok && b > 0
+}
";
    let s_sec = parse_unified_diff(sec_diff, false);
    let sc_sec = scan_static_flags(&s_sec);
    let d_sec = evaluate_r2_gate(&s_sec, &sc_sec, 1, false);
    assert_eq!(d_sec.action, R2Action::RunR2Incremental);
    assert!(d_sec.matched_lenses.contains(&"security-boundary"));

    // 5 prod lines + concurrency -> RunR2Incremental.
    let conc_diff = "\
diff --git a/src/state.rs b/src/state.rs
--- a/src/state.rs
+++ b/src/state.rs
@@ -1,1 +1,6 @@
+fn touch_lock(v: u32) -> u32 {
+    let m = std::sync::Mutex::new(v);
+    let a = 1;
+    let b = a + 1;
+    b + usize::from(m.try_lock().is_ok()) as u32
+}
";
    let s_conc = parse_unified_diff(conc_diff, false);
    let sc_conc = scan_static_flags(&s_conc);
    let d_conc = evaluate_r2_gate(&s_conc, &sc_conc, 1, false);
    assert_eq!(d_conc.action, R2Action::RunR2Incremental);
    assert!(d_conc.matched_lenses.contains(&"concurrency"));

    // 5 prod lines + cross-file-impact (public API signature change) -> RunR2Incremental.
    let api_diff = "\
diff --git a/src/api.rs b/src/api.rs
--- a/src/api.rs
+++ b/src/api.rs
@@ -1,4 +1,6 @@
-pub fn exposed_api(x: u32) -> u32 {
-    x + 1
+pub fn exposed_api(x: u64) -> u64 {
+    let a = x.saturating_add(1);
+    let b = a.saturating_add(2);
+    b
 }
";
    let s_api = parse_unified_diff(api_diff, false);
    let sc_api = scan_static_flags(&s_api);
    let d_api = evaluate_r2_gate(&s_api, &sc_api, 1, false);
    assert_eq!(d_api.action, R2Action::RunR2Incremental);
    assert!(d_api.matched_lenses.contains(&"cross-file-impact"));

    // 5 prod lines + prod_high_count > 0 (.unwrap()) -> RunR2Incremental.
    let high_diff = "\
diff --git a/src/parse.rs b/src/parse.rs
--- a/src/parse.rs
+++ b/src/parse.rs
@@ -1,1 +1,6 @@
+fn parse_num(raw: &str) -> u32 {
+    let n = raw.parse::<u32>().unwrap();
+    let a = n.saturating_add(1);
+    let b = a.saturating_add(2);
+    b
+}
";
    let s_high = parse_unified_diff(high_diff, false);
    let sc_high = scan_static_flags(&s_high);
    assert!(sc_high.prod_high_count > 0);
    let d_high = evaluate_r2_gate(&s_high, &sc_high, 1, false);
    assert_eq!(d_high.action, R2Action::RunR2Incremental);
}

#[test]
fn f7_classifies_rust_inline_tests_rs_submodule_as_test_file_without_touching_test_auth() {
    let diff = "\
diff --git a/agy-guardrails/rust/src/shell/tests.rs b/agy-guardrails/rust/src/shell/tests.rs
--- a/agy-guardrails/rust/src/shell/tests.rs
+++ b/agy-guardrails/rust/src/shell/tests.rs
@@ -1,2 +1,6 @@
+#[test]
+fn sample() {
+    let _ = Some(1).expect(\"pure assignment\");
+}
diff --git a/src/test_auth.rs b/src/test_auth.rs
--- a/src/test_auth.rs
+++ b/src/test_auth.rs
@@ -1,1 +1,3 @@
+pub fn check() {
+    let _ = \"1\".parse::<u32>().unwrap();
+}
";
    let summary = parse_unified_diff(diff, false);
    assert_eq!(summary.files.len(), 2);
    assert!(
        summary.files[0].is_test_file,
        "src/**/tests.rs must be classified as test file"
    );
    assert!(
        !summary.files[1].is_test_file,
        "src/test_auth.rs must remain a production file"
    );
    assert_eq!(
        summary.effective_prod_added(),
        3,
        "only src/test_auth.rs lines count toward effective_prod_added"
    );
    let scan = scan_static_flags(&summary);
    assert_eq!(
        scan.prod_high_count, 1,
        "only src/test_auth.rs unwrap should be prod high, flags: {:?}",
        scan.flags
    );
    assert!(
        scan.flags
            .iter()
            .any(|f| f.file == "agy-guardrails/rust/src/shell/tests.rs" && f.in_test),
        "shell/tests.rs expect should be tagged in_test=true"
    );
}
