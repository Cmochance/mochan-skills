use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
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
