//! Local transport and disposable fake binaries only, no model/network access.
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    env, fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::Command,
};
use update_advisor_probe::{
    analyzer::analyze,
    github_releases::{Range, fetch},
    model::*,
    subprocess::{Request, Response, System, Transport},
    tags::{binding, set_preference},
};

struct Mock(Value);
impl Transport for Mock {
    fn model(&self, _: &Path, _: &[String]) -> Res<String> {
        if self.0.is_null() {
            return Err("process_timeout");
        }
        Ok(json!({"type":"text","part":{"text":self.0.to_string()}}).to_string())
    }
    fn request(&self, req: &Request) -> Res<Response> {
        let body = if req.url.ends_with(".yml") {
            "version: 1.4.330".to_owned()
        } else if req.url.ends_with("page=1") && self.0 == "full" {
            Value::Array(
                (0..20)
                    .map(|i| json!({"tag_name":format!("v1.4.{}",330-i),"body":"Browser"}))
                    .collect(),
            )
            .to_string()
        } else if self.0 == "fail" {
            return Err("network");
        } else {
            "malformed".into()
        };
        Ok(Response {
            status: 200,
            body,
            etag: None,
        })
    }
}
fn series(bodies: &[&str]) -> Range {
    let releases: Vec<_> = bodies
        .iter()
        .enumerate()
        .rev()
        .map(|(i, body)| Release {
            version: format!("1.4.{}", 306 + i),
            body: body.to_string(),
        })
        .collect();
    Range {
        remote: releases[0].version.clone(),
        releases,
        partial: false,
    }
}
fn run(r: &Range, backend: &str, output: Value) -> Value {
    let opts = Options {
        analysis_backend: backend.into(),
        ..Default::default()
    };
    let profile = Profile {
        browser: true,
        orchestration: true,
        ..Default::default()
    };
    let p = analyze(&Mock(output), &opts, r, &Preferences::default(), &profile).unwrap();
    json!(p)
}
#[test]
fn t01_resolve_opencode_discovers_standard_bins_and_skips_non_executable() {
    // Use a child test process so HOME and PATH never leak into parallel tests.
    if env::var_os("CHX127_CHILD").is_some() {
        let home = env::var_os("HOME").unwrap();
        let result = System.model(Path::new(&home), &[]).unwrap();
        let path: Vec<_> = env::split_paths(result.trim()).collect();
        let root = Path::new(&home);
        assert_eq!(
            path,
            [
                root.join("bin"),
                root.join(".opencode/bin"),
                root.join(".local/bin"),
                "/opt/homebrew/bin".into(),
                "/usr/local/bin".into()
            ]
        );
        return;
    }
    let root = env::temp_dir().join(format!("advisor-chx127-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    for dir in ["bin", ".opencode/bin", ".local/bin"] {
        fs::create_dir_all(root.join(dir)).unwrap()
    }
    let blocked = root.join(".opencode/bin/opencode");
    fs::write(&blocked, "not executable").unwrap();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o600)).unwrap();
    let mock = root.join("mock");
    fs::write(&mock, "#!/bin/sh\nprintf '%s' \"$PATH\"\n").unwrap();
    fs::set_permissions(&mock, fs::Permissions::from_mode(0o700)).unwrap();
    symlink(mock, root.join(".local/bin/opencode")).unwrap();
    let dir = root.join("bin");
    let path = env::join_paths([dir.as_path(), Path::new("."), dir.as_path()]).unwrap();
    let result = Command::new(env::current_exe().unwrap())
        .arg("t01_resolve_opencode")
        .env_clear()
        .env("CHX127_CHILD", "1")
        .env("HOME", &root)
        .env("PATH", path)
        .output();
    fs::remove_dir_all(&root).unwrap();
    let out = result.unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn t02_per_release_offline_scores_critical_digests_and_malformed_digest_isolation() {
    let r = series(&["Linux", "Browser", "Browser critical fix", "Browser #309"]);
    let output = json!({"summary":"版本摘要","modelScore":53,"hasCriticalFix":false,
        "suggestedTags":[{"slug":"browser","label":"浏览器","version":"1.4.309","summary":"仅新版","prs":[309,808],"versions":["1.4.100"]}],
        "releaseDigests":[null,{"version":"1.4.306","modelScore":101,"hasCriticalFix":false},
          {"version":"v1.4.307","modelScore":42,"hasCriticalFix":true,"summary":"修复 #307"},
          {"version":"1.4.307","modelScore":80,"hasCriticalFix":false},
          {"version":"1.4.308","modelScore":30,"hasCriticalFix":false},
          {"version":"1.4.123","modelScore":99,"hasCriticalFix":true}],
        "fallbackReason":"spoofed","criticalVersions":["1.4.306"]});
    let p = run(&r, "opencode", output);
    assert_eq!(p["source"], "opencode");
    assert_eq!(p["releaseDigests"].as_array().unwrap().len(), 4);
    assert_eq!(p["releaseDigests"][3]["modelScore"], 35);
    assert_eq!(p["releaseDigests"][2]["modelScore"], 42);
    assert!(
        !p["releaseDigests"][2]["summary"]
            .as_str()
            .unwrap()
            .contains('#')
    );
    assert_eq!(p["releaseDigests"][1]["hasCriticalFix"], true);
    assert_eq!(p["criticalVersions"], json!(["1.4.308", "1.4.307"]));
    assert_eq!(p["hasCriticalFix"], true);
    assert_eq!(p["activeDomains"], json!(["代理编排", "浏览器"]));
    assert!(p.get("fallbackReason").is_none());
    let tag = &p["suggestedTags"][0];
    assert_eq!(tag["version"], "1.4.309");
    assert_eq!(tag["summary"], "仅新版");
    assert_eq!(tag["versions"], json!(["1.4.309", "1.4.308", "1.4.307"]));
    assert_eq!(tag["prs"], json!([309]));
    let fallback = run(&r, "opencode", Value::Null);
    assert_eq!(fallback["fallbackReason"], "process_timeout");
    assert_eq!(fallback["releaseDigests"][1]["modelScore"], 65);
    assert_eq!(fallback["releaseDigests"][2]["modelScore"], 62);
    let old: Push = serde_json::from_str("{}").unwrap();
    assert!(json!(old).get("releaseDigests").is_none());
}
#[test]
fn t03_25_releases_full_cap_mixed_unmatched_and_cross_version_coverage() {
    let mut bodies = vec!["Documentation"; 25];
    bodies[..12].copy_from_slice(&[
        "Worker",
        "Browser",
        "Worktree",
        "Usage",
        "Bot integration",
        "MCP",
        "Terminal",
        "macos",
        "linux",
        "Windows",
        "Android",
        "Crash",
    ]);
    let r = series(&bodies);
    let tags: Vec<_> = (0..13)
        .map(
            |i| json!({"slug":format!("topic-{i}"),"label":format!("变化{i}"),"version":"1.4.330"}),
        )
        .collect();
    for backend in ["offline_only", "opencode"] {
        let p = run(
            &r,
            backend,
            json!({"modelScore":20,"hasCriticalFix":true,"summary":"简报","suggestedTags":tags}),
        );
        let list = p["suggestedTags"].as_array().unwrap();
        assert_eq!(list.len(), if backend == "offline_only" { 13 } else { 25 });
        assert_eq!(p["releaseDigests"].as_array().unwrap().len(), 25);
        let covered: BTreeSet<_> = list
            .iter()
            .flat_map(|t| t["versions"].as_array().unwrap())
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(covered.len(), 25);
        assert!(
            list.iter()
                .any(|t| t["slug"] == "release-notes" && t["label"] == "常规维护与修复")
        );
        assert!(list.iter().all(|t| t["summary"] == ""));
        assert!(p.get("criticalVersions").is_none());
    }
    let short = run(
        &series(&["Browser terminal linux mobile"]),
        "offline_only",
        Value::Null,
    );
    assert_eq!(short["suggestedTags"].as_array().unwrap().len(), 2);
}
#[test]
fn t04_bidirectional_rejudge_and_remove_across_distinct_slugs_with_same_label() {
    let mut s = PersistedStateV1::default();
    for (slug, side, expected) in [
        ("browser", "effective", (1, 0)),
        ("web", "skip", (0, 1)),
        ("tabs", "effective", (1, 0)),
        ("other", "remove", (0, 0)),
    ] {
        let o = Options {
            slug: slug.into(),
            side: side.into(),
            label: if slug == "web" {
                "WEB   TAB"
            } else {
                "Web tab"
            }
            .into(),
            ..Default::default()
        };
        assert!(set_preference(&mut s, &o).unwrap());
        let p = &s.tag_preferences;
        assert_eq!((p.effective_tags.len(), p.skip_tags.len()), expected);
    }
    let key = |versions: Value| {
        let p: Push =
            serde_json::from_value(json!({"suggestedTags":[{"slug":"web","versions":versions}]}))
                .unwrap();
        binding(&p, &s.tag_preferences, 1)
    };
    assert_ne!(key(json!(["1.4.306"])), key(json!(["1.4.307"])));
}
#[test]
fn t05_fetch_preserves_first_page_no_cache_and_github_invalid_while_page2_stays_partial() {
    let fetch_range = |mode: &str| {
        fetch(
            &Mock(json!(mode)),
            "1.4.305",
            None,
            &mut GithubCache::default(),
            mode == "offline",
        )
    };
    assert_eq!(fetch_range("offline").err(), Some("no_cache"));
    assert_eq!(fetch_range("invalid").err(), Some("github_invalid"));
    assert_eq!(fetch_range("fail").err(), Some("releases_unavailable"));
    let r = fetch_range("full").unwrap();
    assert!(r.partial);
    assert_eq!(r.releases.len(), 20);
}
