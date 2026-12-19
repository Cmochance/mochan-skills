use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use ecc_ref::config::{AppConfig, SourceConfig, default_local_equivalents};
use ecc_ref::indexer::{MAX_LLMS_LINES, build_index, extract_script_summary, parse_markdown_meta};
use ecc_ref::query::{FindOptions, find_by_id, load_index_entries, search_entries};

fn make_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("ecc-ref-test-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn parses_bom_crlf_and_folded_frontmatter() {
    let md = "\u{FEFF}---\r\nname: \"demo-skill\"\r\ndescription: >-\r\n  First line of folded\r\n  description text.\r\n---\r\n\r\n# Heading\r\n\r\nBody paragraph.\r\n";
    let (name, desc, heading, para) = parse_markdown_meta(md);
    assert_eq!(name.as_deref(), Some("demo-skill"));
    assert_eq!(
        desc.as_deref(),
        Some("First line of folded description text.")
    );
    assert_eq!(heading.as_deref(), Some("Heading"));
    assert_eq!(para.as_deref(), Some("Body paragraph."));
}

#[test]
fn extracts_js_and_python_docstrings() {
    let js = "#!/usr/bin/env node\n/**\n * Config Protection Hook\n * Blocks edits to linter configs.\n * Exit codes:\n *   0 = ok\n */\n'use strict';\n";
    let sum = extract_script_summary(js, "config-protection");
    assert!(sum.contains("Config Protection Hook"));
    assert!(sum.contains("Blocks edits to linter configs."));

    let py = "#!/usr/bin/env python3\n\"\"\"\nconfig-health — runtime monitor.\n\"\"\"\n";
    let py_sum = extract_script_summary(py, "config-health");
    assert!(py_sum.contains("runtime monitor"));
}

#[test]
fn builds_index_llms_and_supports_bilingual_search() {
    let root = make_temp_dir("bilingual");
    let repo = root.join("ECC");
    fs::create_dir_all(repo.join("skills/tdd-workflow")).expect("mkdir skill");
    fs::write(
        repo.join("skills/tdd-workflow/SKILL.md"),
        "---\nname: tdd-workflow\ndescription: Test-driven development workflow with RED/GREEN checkpoints.\n---\n# TDD\n",
    )
    .expect("write skill");
    fs::create_dir_all(repo.join("scripts/hooks")).expect("mkdir hooks");
    fs::write(
        repo.join("scripts/hooks/block-no-verify.js"),
        "/**\n * Blocks git --no-verify and core.hooksPath bypass.\n */\n",
    )
    .expect("write hook");
    fs::create_dir_all(repo.join("agents")).expect("mkdir agents");
    fs::write(
        repo.join("agents/security-reviewer.md"),
        "# Security Reviewer\n\nAudit auth, secrets, and injection boundaries.\n",
    )
    .expect("write agent");

    let index_dir = root.join("index");
    let cfg = AppConfig {
        index_dir: index_dir.clone(),
        sources: vec![SourceConfig {
            id: "ecc".to_string(),
            repo: "affaan-m/ECC".to_string(),
            branch: "main".to_string(),
            license: "MIT".to_string(),
            path: repo,
            enabled: true,
        }],
        local_equivalents: default_local_equivalents(),
        config_path: None,
    };

    let stats = build_index(&cfg, None).expect("build index");
    assert_eq!(stats.total_entries, 3);
    assert!(stats.llms_lines <= MAX_LLMS_LINES);

    let entries = load_index_entries(&index_dir).expect("load index");
    assert_eq!(entries.len(), 3);

    // Chinese query finds English hook
    let res = search_entries(
        &entries,
        &FindOptions {
            query: vec!["护栏".to_string(), "提交".to_string()],
            limit: 5,
            ..FindOptions::default()
        },
    );
    assert!(!res.is_empty());
    assert_eq!(res[0].entry.id, "ecc:hook:block-no-verify");
    assert_eq!(res[0].entry.agy_compat, "adapt-rust");
    assert!(
        res[0]
            .entry
            .local_equivalent
            .as_deref()
            .unwrap_or("")
            .contains("agy-worktree")
    );

    // Agent classified as checklist-only
    let sec = find_by_id(&entries, "security-reviewer").expect("find by suffix");
    assert_eq!(sec.agy_compat, "checklist-only");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn fails_closed_on_corrupted_jsonl() {
    let root = make_temp_dir("corrupt");
    fs::write(root.join("index.jsonl"), "{not valid json\n").expect("write bad jsonl");
    let err = load_index_entries(&root).expect_err("must fail closed");
    assert!(err.contains("corrupted index line 1"));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn unmapped_filter_excludes_mapped_entries() {
    let root = make_temp_dir("unmapped");
    let repo = root.join("ECC");
    fs::create_dir_all(repo.join("skills/novel-tool")).expect("mkdir");
    fs::write(
        repo.join("skills/novel-tool/SKILL.md"),
        "---\nname: novel-tool\ndescription: Brand new capability.\n---\n",
    )
    .expect("write");
    fs::create_dir_all(repo.join("skills/tdd-workflow")).expect("mkdir");
    fs::write(
        repo.join("skills/tdd-workflow/SKILL.md"),
        "---\nname: tdd-workflow\ndescription: TDD workflow.\n---\n",
    )
    .expect("write");

    let mut eq = BTreeMap::new();
    eq.insert("tdd-workflow".to_string(), "local-tdd".to_string());
    let cfg = AppConfig {
        index_dir: root.join("idx"),
        sources: vec![SourceConfig {
            id: "ecc".to_string(),
            repo: "affaan-m/ECC".to_string(),
            branch: "main".to_string(),
            license: "MIT".to_string(),
            path: repo,
            enabled: true,
        }],
        local_equivalents: eq,
        config_path: None,
    };
    build_index(&cfg, None).expect("build");
    let entries = load_index_entries(&cfg.index_dir).expect("load");
    let unmapped = search_entries(
        &entries,
        &FindOptions {
            unmapped_only: true,
            limit: 10,
            ..FindOptions::default()
        },
    );
    assert_eq!(unmapped.len(), 1);
    assert_eq!(unmapped[0].entry.name, "novel-tool");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn scans_all_markdown_and_script_categories_via_scan_context() {
    let root = make_temp_dir("all-kinds");
    let repo = root.join("ECC");
    fs::create_dir_all(repo.join("skills/alpha")).expect("mkdir skills");
    fs::write(
        repo.join("skills/alpha/SKILL.md"),
        "---\nname: alpha\ndescription: Alpha skill.\n---\n# Alpha\n",
    )
    .expect("write skill");
    fs::create_dir_all(repo.join("agents")).expect("mkdir agents");
    fs::write(
        repo.join("agents/reviewer.md"),
        "# Reviewer\n\nAudit diffs.\n",
    )
    .expect("write");
    fs::create_dir_all(repo.join("rules/rust")).expect("mkdir rules");
    fs::write(
        repo.join("rules/rust/safety.md"),
        "# Safety\n\nNo unwrap.\n",
    )
    .expect("write");
    fs::create_dir_all(repo.join("commands")).expect("mkdir commands");
    fs::write(repo.join("commands/check.md"), "# Check\n\nRun checks.\n").expect("write");
    fs::create_dir_all(repo.join("scripts/hooks")).expect("mkdir hooks");
    fs::write(
        repo.join("scripts/hooks/pre-commit.js"),
        "// Pre-commit guard.\n",
    )
    .expect("write");
    fs::create_dir_all(repo.join(".antigravity-plugin")).expect("mkdir plugin");
    fs::write(repo.join(".antigravity-plugin/hooks.json"), "{}\n").expect("write");
    fs::create_dir_all(repo.join("hooks")).expect("mkdir root hooks");
    fs::write(repo.join("hooks/hooks.json"), "{}\n").expect("write");
    fs::create_dir_all(repo.join("scripts/ci")).expect("mkdir scripts/ci");
    fs::write(repo.join("scripts/runner.mjs"), "// Top runner.\n").expect("write");
    fs::write(
        repo.join("scripts/ci/scan.sh"),
        "#!/bin/sh\n# CI scanner.\n",
    )
    .expect("write");
    fs::create_dir_all(repo.join("docs/design")).expect("mkdir docs");
    fs::write(
        repo.join("docs/design/canvas.md"),
        "# Canvas\n\nLoopback UI.\n",
    )
    .expect("write");

    let cfg = AppConfig {
        index_dir: root.join("idx"),
        sources: vec![SourceConfig {
            id: "ecc".to_string(),
            repo: "affaan-m/ECC".to_string(),
            branch: "main".to_string(),
            license: "MIT".to_string(),
            path: repo,
            enabled: true,
        }],
        local_equivalents: BTreeMap::new(),
        config_path: None,
    };
    let stats = build_index(&cfg, None).expect("build index");
    assert_eq!(stats.total_entries, 10);

    let entries = load_index_entries(&cfg.index_dir).expect("load index");
    for (expected_id, expected_name, summary_substr, expected_rel, expected_lines) in [
        (
            "ecc:skill:alpha",
            "alpha",
            "Alpha skill.",
            "skills/alpha/SKILL.md",
            5usize,
        ),
        (
            "ecc:agent-checklist:reviewer",
            "Reviewer",
            "Audit diffs.",
            "agents/reviewer.md",
            3usize,
        ),
        (
            "ecc:rule:rust/safety",
            "Safety",
            "No unwrap.",
            "rules/rust/safety.md",
            3usize,
        ),
        (
            "ecc:command:check",
            "Check",
            "Run checks.",
            "commands/check.md",
            3usize,
        ),
        (
            "ecc:hook:pre-commit",
            "pre-commit",
            "Pre-commit guard.",
            "scripts/hooks/pre-commit.js",
            1usize,
        ),
        (
            "ecc:hook:antigravity-plugin/hooks",
            "antigravity-plugin/hooks",
            "antigravity-plugin/hooks",
            ".antigravity-plugin/hooks.json",
            1usize,
        ),
        (
            "ecc:hook:hooks-manifest",
            "hooks-manifest",
            "hooks-manifest",
            "hooks/hooks.json",
            1usize,
        ),
        (
            "ecc:script:runner",
            "runner",
            "Top runner.",
            "scripts/runner.mjs",
            1usize,
        ),
        (
            "ecc:script:ci/scan",
            "ci/scan",
            "CI scanner.",
            "scripts/ci/scan.sh",
            2usize,
        ),
        (
            "ecc:design-doc:canvas",
            "Canvas",
            "Loopback UI.",
            "docs/design/canvas.md",
            3usize,
        ),
    ] {
        let entry = entries
            .iter()
            .find(|e| e.id == expected_id)
            .unwrap_or_else(|| panic!("missing indexed id {expected_id}"));
        assert_eq!(entry.name, expected_name, "name mismatch for {expected_id}");
        assert!(
            entry.summary.contains(summary_substr),
            "summary mismatch for {expected_id}: got {:?}",
            entry.summary
        );
        assert_eq!(
            entry.rel_path, expected_rel,
            "rel_path mismatch for {expected_id}"
        );
        assert_eq!(
            entry.line_count, expected_lines,
            "line_count mismatch for {expected_id}"
        );
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn instincts_mapping_uses_helium_medium_across_defaults_example_and_llms_txt() {
    assert_eq!(
        default_local_equivalents()
            .get("continuous-learning-v2")
            .map(String::as_str),
        Some("agy-instincts (Rust transcript + helium-medium)")
    );

    let example_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../config.example.json");
    if example_path.exists() {
        let raw_example = fs::read_to_string(&example_path).expect("read config.example.json");
        let example_json: serde_json::Value =
            serde_json::from_str(&raw_example).expect("parse config.example.json");
        assert_eq!(
            example_json["local_equivalents"]["continuous-learning-v2"].as_str(),
            Some("agy-instincts (Rust transcript + helium-medium)")
        );
    }

    let root = make_temp_dir("instincts-helium-medium");
    let repo = root.join("ECC");
    fs::create_dir_all(repo.join("skills/continuous-learning-v2")).expect("mkdir skill");
    fs::write(
        repo.join("skills/continuous-learning-v2/SKILL.md"),
        "---\nname: continuous-learning-v2\ndescription: Project-scoped instinct learning.\n---\n# Continuous Learning v2\n",
    )
    .expect("write skill");

    let index_dir = root.join("index");
    let cfg = AppConfig {
        index_dir: index_dir.clone(),
        sources: vec![SourceConfig {
            id: "ecc".to_string(),
            repo: "affaan-m/ECC".to_string(),
            branch: "main".to_string(),
            license: "MIT".to_string(),
            path: repo,
            enabled: true,
        }],
        local_equivalents: default_local_equivalents(),
        config_path: None,
    };
    build_index(&cfg, None).expect("build index");

    let llms = fs::read_to_string(index_dir.join("llms.txt")).expect("read llms.txt");
    assert!(
        llms.contains("Project-scoped instincts -> agy-instincts (helium-medium)"),
        "expected helium-medium anchor in llms.txt, got:\n{llms}"
    );
    assert!(
        !llms.contains("hydrogen-low"),
        "unexpected hydrogen-low reference in llms.txt:\n{llms}"
    );

    let _ = fs::remove_dir_all(&root);
}
