use std::fs;
use std::io::Cursor;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

use agy_memory_vault::format::{
    MEMORY_SCHEMA_VERSION, MemoryRecord, parse_memory_document, serialize_memory_document,
};
use agy_memory_vault::mcp::{MemoryMcpService, ServiceSecurity, run_stdio_loop};
use agy_memory_vault::vault::{
    PROJECT_MEMORY_GITIGNORE, SaveInput, SearchOptions, VaultRoots, doctor_memory_vault,
    initialize_vault, read_memory_by_id, resolve_vault_roots, save_memory, search_memories,
};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_vault() -> (PathBuf, VaultRoots) {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let base = std::env::temp_dir().join(format!(
        "agy-memory-vault-test-{}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&base);
    let repo = base.join("repo");
    let home = base.join("home");
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(&home).unwrap();
    let roots = resolve_vault_roots(Some(&repo), Some(&home), None, None).unwrap();
    (base, roots)
}

#[test]
fn frontmatter_round_trip_matches_ecc_v1() {
    let rec = MemoryRecord {
        schema: MEMORY_SCHEMA_VERSION.to_string(),
        id: "mem_20261205_abcd1234ef567890".to_string(),
        title: "Use offline cargo cache in sandbox".to_string(),
        kind: "lesson".to_string(),
        scope: "project".to_string(),
        trust: "unreviewed".to_string(),
        status: "active".to_string(),
        source_harness: "agy".to_string(),
        target_harnesses: vec!["all".to_string()],
        tags: vec!["rust".to_string(), "sandbox".to_string()],
        links: vec![],
        created_at: "2026-12-05T10:00:00.000Z".to_string(),
        updated_at: "2026-12-05T10:00:00.000Z".to_string(),
        body: "Set RUSTC_WRAPPER=\"\" and pass --offline.".to_string(),
    };
    let doc = serialize_memory_document(&rec).unwrap();
    assert!(doc.starts_with("---\nschema: \"ecc.memory.v1\"\n"));
    let parsed = parse_memory_document(&doc, "test.md").unwrap();
    assert_eq!(parsed, rec);
}

#[test]
fn save_search_read_backlinks_and_create_only() {
    let (base, roots) = temp_vault();
    initialize_vault(&roots, None).unwrap();
    assert_eq!(
        fs::read_to_string(roots.project.join(".gitignore")).unwrap(),
        PROJECT_MEMORY_GITIGNORE
    );

    let first = save_memory(
        &roots,
        SaveInput {
            id: Some("mem_20261205_root0001".to_string()),
            title: "Shared worktree build cache".to_string(),
            body: "Always build via Makefile to serialize lockf.".to_string(),
            kind: "decision".to_string(),
            scope: "project".to_string(),
            source_harness: "agy".to_string(),
            target_harnesses: vec!["all".to_string()],
            tags: vec!["worktree".to_string()],
            links: vec![],
        },
    )
    .unwrap();

    // Create-only: duplicate ID fails.
    let dup = save_memory(
        &roots,
        SaveInput {
            id: Some(first.memory.id.clone()),
            title: "Overwrite attempt".to_string(),
            body: "Should be rejected.".to_string(),
            kind: "decision".to_string(),
            scope: "project".to_string(),
            source_harness: "agy".to_string(),
            target_harnesses: vec!["all".to_string()],
            tags: vec![],
            links: vec![],
        },
    );
    assert!(dup.is_err());

    // Second memory links to first -> appears as backlink on read.
    let second = save_memory(
        &roots,
        SaveInput {
            id: Some("mem_20261205_child002".to_string()),
            title: "Handoff for Codex".to_string(),
            body: "Continue Wave 3 using shared cache.".to_string(),
            kind: "handoff".to_string(),
            scope: "team".to_string(),
            source_harness: "agy".to_string(),
            target_harnesses: vec!["codex".to_string(), "agy".to_string()],
            tags: vec!["handoff".to_string()],
            links: vec![first.memory.id.clone()],
        },
    )
    .unwrap();

    let found = search_memories(
        &roots,
        "worktree lockf",
        SearchOptions {
            scopes: None,
            kinds: None,
            trust: None,
            target_harness: None,
            limit: 10,
        },
    )
    .unwrap();
    assert_eq!(found.results.len(), 1);
    assert_eq!(found.results[0].memory.id, first.memory.id);

    let read = read_memory_by_id(&roots, &first.memory.id, None, None).unwrap();
    assert_eq!(read.backlinks.len(), 1);
    assert_eq!(read.backlinks[0].id, second.memory.id);

    let doc_report = doctor_memory_vault(&roots, None, None).unwrap();
    assert!(doc_report.ok);
    assert_eq!(doc_report.memory_count, 2);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn rejects_secrets_tampered_gitignore_symlinks_and_corrupt_siblings() {
    let (base, roots) = temp_vault();
    initialize_vault(&roots, None).unwrap();

    // 1. Suspected secret rejection (constructed dynamically to avoid triggering repo scanners).
    let fake_secret = format!("{}{}", "sk-live-secret-", "0123456789abcdef");
    let err = save_memory(
        &roots,
        SaveInput {
            id: None,
            title: "Leaked key".to_string(),
            body: format!("api_key = {fake_secret}"),
            kind: "note".to_string(),
            scope: "project".to_string(),
            source_harness: "agy".to_string(),
            target_harnesses: vec!["all".to_string()],
            tags: vec![],
            links: vec![],
        },
    )
    .unwrap_err();
    assert_eq!(err.code, Some("ECC_MEMORY_SECRET"));

    // 2. Save valid record first.
    let valid = save_memory(
        &roots,
        SaveInput {
            id: Some("mem_20261205_valid001".to_string()),
            title: "Valid entry".to_string(),
            body: "Safe architectural context.".to_string(),
            kind: "note".to_string(),
            scope: "project".to_string(),
            source_harness: "agy".to_string(),
            target_harnesses: vec!["all".to_string()],
            tags: vec![],
            links: vec![],
        },
    )
    .unwrap();

    // 3. Corrupt sibling causes direct read to fail closed with ECC_MEMORY_INCOMPLETE.
    let corrupt_path = roots.project.join("notes").join("mem_corrupt.md");
    fs::write(&corrupt_path, "not valid frontmatter").unwrap();
    let incomplete = read_memory_by_id(&roots, &valid.memory.id, None, None).unwrap_err();
    assert_eq!(incomplete.code, Some("ECC_MEMORY_INCOMPLETE"));
    fs::remove_file(&corrupt_path).unwrap();

    // 4. Symlink inside vault is skipped and reported by doctor.
    let outside = base.join("outside.md");
    fs::write(&outside, "outside").unwrap();
    let sym_path = roots.project.join("notes").join("mem_symlink.md");
    symlink(&outside, &sym_path).unwrap();
    let report = doctor_memory_vault(&roots, None, None).unwrap();
    assert!(!report.ok);
    assert_eq!(report.skipped_symlink_count, 1);
    fs::remove_file(&sym_path).unwrap();

    // 5. Tampered project .gitignore blocks subsequent project writes.
    fs::write(roots.project.join(".gitignore"), "# emptied\n").unwrap();
    let tamper_err = save_memory(
        &roots,
        SaveInput {
            id: None,
            title: "After tamper".to_string(),
            body: "Should fail closed.".to_string(),
            kind: "note".to_string(),
            scope: "project".to_string(),
            source_harness: "agy".to_string(),
            target_harnesses: vec!["all".to_string()],
            tags: vec![],
            links: vec![],
        },
    );
    assert!(tamper_err.is_err());

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn mcp_stdio_roundtrip_and_user_scope_gate() {
    let (base, roots) = temp_vault();
    let security = ServiceSecurity::new("agy", false).unwrap();
    let mut service = MemoryMcpService::new(roots, security);

    let input_msgs = [
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "agy-test", "version": "1.0" }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "memory_save",
                "arguments": {
                    "title": "MCP saved lesson",
                    "body": "Use ecc-ref before creating new skills.",
                    "kind": "lesson",
                    "scope": "project",
                    "tags": ["workflow"]
                }
            }
        }),
        // Attempting user scope while disabled must fail with -32602.
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "memory_search",
                "arguments": {
                    "query": "ecc-ref",
                    "scopes": ["user"]
                }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "memory_search",
                "arguments": {
                    "query": "ecc-ref"
                }
            }
        }),
    ];

    let mut raw_in = String::new();
    for m in &input_msgs {
        raw_in.push_str(&serde_json::to_string(m).unwrap());
        raw_in.push('\n');
    }
    let mut raw_out = Vec::new();
    run_stdio_loop(&mut service, Cursor::new(raw_in), &mut raw_out).unwrap();

    let out_str = String::from_utf8(raw_out).unwrap();
    let responses: Vec<Value> = out_str
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(responses.len(), 5); // notification produces no response
    assert_eq!(
        responses[0]["result"]["serverInfo"]["name"],
        "ecc-memory-vault"
    );
    assert_eq!(responses[1]["result"]["tools"].as_array().unwrap().len(), 4);
    assert!(
        responses[2]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("MCP saved lesson")
    );
    assert_eq!(responses[3]["error"]["code"], -32602);
    assert!(
        responses[4]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("MCP saved lesson")
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn hardening_regressions_unicode_ancestors_and_mcp_scope_bypass() {
    let (base, roots) = temp_vault();

    // 1. Unicode fullwidth digits in timestamp must fail cleanly (no panic)
    assert!(
        agy_memory_vault::format::validate_timestamp(
            "２０２６-１２-０５T１０:００:００.０００Z",
            "created_at"
        )
        .is_err()
    );

    // 2. Case-expanding Unicode 'İ' in body must not panic in excerpt search
    initialize_vault(&roots, None).unwrap();
    let long_i = format!("{} needle-token", "İ".repeat(300));
    save_memory(
        &roots,
        SaveInput {
            id: Some("mem_20261205_unicode01".to_string()),
            title: "Turkish I test".to_string(),
            body: long_i,
            kind: "note".to_string(),
            scope: "project".to_string(),
            source_harness: "agy".to_string(),
            target_harnesses: vec!["all".to_string()],
            tags: vec![],
            links: vec![],
        },
    )
    .unwrap();
    let hits = search_memories(
        &roots,
        "needle-token",
        SearchOptions {
            scopes: None,
            kinds: None,
            trust: None,
            target_harness: None,
            limit: 10,
        },
    )
    .unwrap();
    assert_eq!(hits.results.len(), 1);
    assert!(hits.results[0].excerpt.contains("needle-token"));

    // 3. MCP whitespace user-scope bypass & non-string scope coercion rejected with -32602
    let sec = ServiceSecurity::new("agy", false).unwrap();
    let mut svc = MemoryMcpService::new(roots, sec);
    let init = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"} }
    });
    assert!(svc.handle(&init).is_some());
    svc.handle(&json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}));

    let bypass_search = svc
        .handle(&json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "memory_search", "arguments": { "scopes": [" user "] } }
        }))
        .unwrap();
    assert_eq!(bypass_search["error"]["code"], -32602);

    let bypass_save = svc
        .handle(&json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": "memory_save", "arguments": { "title": "x", "body": "y", "scope": " user " } }
        }))
        .unwrap();
    assert_eq!(bypass_save["error"]["code"], -32602);

    let mistyped_scope = svc
        .handle(&json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": { "name": "memory_search", "arguments": { "query": 123 } }
        }))
        .unwrap();
    assert_eq!(mistyped_scope["error"]["code"], -32602);

    // 4. Intermediate ancestor symlink `.ecc/memory -> ..` inside repo must be rejected
    let evil_repo = base.join("evil-repo");
    fs::create_dir_all(evil_repo.join(".git")).unwrap();
    fs::create_dir_all(evil_repo.join(".ecc")).unwrap();
    fs::create_dir_all(evil_repo.join("project")).unwrap();
    symlink("..", evil_repo.join(".ecc").join("memory")).unwrap();
    let evil_roots =
        resolve_vault_roots(Some(&evil_repo), Some(&base.join("home")), None, None).unwrap();
    assert!(initialize_vault(&evil_roots, None).is_err());

    let _ = fs::remove_dir_all(&base);
}
