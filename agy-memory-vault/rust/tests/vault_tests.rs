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

fn parse_lsp_frames(raw: &[u8]) -> Vec<Value> {
    let mut out = Vec::new();
    let mut rest = raw;
    while !rest.is_empty() {
        let sep = rest
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("expected CRLFCRLF header terminator");
        let header = std::str::from_utf8(&rest[..sep]).expect("utf8 header");
        let len: usize = header
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())
                    .flatten()
            })
            .expect("content-length in output frame");
        let body_start = sep + 4;
        let body_end = body_start + len;
        let msg: Value = serde_json::from_slice(&rest[body_start..body_end]).expect("json body");
        out.push(msg);
        rest = &rest[body_end..];
    }
    out
}

fn lsp_frame(msg: &Value) -> String {
    let body = serde_json::to_string(msg).unwrap();
    format!("Content-Length: {}\r\n\r\n{body}", body.len())
}

#[test]
fn override_root_through_symlink_parent_enforces_symlink_boundary() {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let base = std::env::temp_dir().join(format!(
        "agy-memory-vault-override-{}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&base);
    let real_base = base.join("real");
    let sym_base = base.join("sym");
    let repo = real_base.join("repo");
    let home = real_base.join("home");
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(&home).unwrap();
    symlink(&real_base, &sym_base).unwrap();

    // 1. Fresh non-existent override beneath a symlinked parent (simulates macOS /var -> /private/var) works.
    let fresh_ov = sym_base.join("fresh-override");
    let fresh_roots = resolve_vault_roots(
        Some(&repo),
        Some(&home),
        Some(fresh_ov.to_str().unwrap()),
        None,
    )
    .unwrap();
    initialize_vault(&fresh_roots, None).unwrap();
    let saved = save_memory(
        &fresh_roots,
        SaveInput {
            id: Some("mem_20261206_ov000001".to_string()),
            title: "Override via symlink parent".to_string(),
            body: "Safe regular directories under override root.".to_string(),
            kind: "note".to_string(),
            scope: "project".to_string(),
            source_harness: "agy".to_string(),
            target_harnesses: vec!["all".to_string()],
            tags: vec![],
            links: vec![],
        },
    )
    .unwrap();
    let read_back = read_memory_by_id(&fresh_roots, &saved.memory.id, None, None).unwrap();
    assert_eq!(read_back.memory.id, saved.memory.id);

    // 2. Symlink inside override pointing *within* boundary (`project -> team`) must be rejected.
    let bad_ov_real = real_base.join("bad-ov");
    fs::create_dir_all(bad_ov_real.join("team")).unwrap();
    symlink(bad_ov_real.join("team"), bad_ov_real.join("project")).unwrap();
    let bad_ov_via_sym = sym_base.join("bad-ov");
    let bad_roots = resolve_vault_roots(
        Some(&repo),
        Some(&home),
        Some(bad_ov_via_sym.to_str().unwrap()),
        None,
    )
    .unwrap();
    assert!(initialize_vault(&bad_roots, None).is_err());

    // 3. Symlinked kind directory inside override (`project/notes -> ../team`) must be rejected.
    let bad_dir_real = real_base.join("bad-dir-ov");
    fs::create_dir_all(bad_dir_real.join("project")).unwrap();
    fs::create_dir_all(bad_dir_real.join("team")).unwrap();
    symlink(
        bad_dir_real.join("team"),
        bad_dir_real.join("project").join("notes"),
    )
    .unwrap();
    let bad_dir_via_sym = sym_base.join("bad-dir-ov");
    let bad_dir_roots = resolve_vault_roots(
        Some(&repo),
        Some(&home),
        Some(bad_dir_via_sym.to_str().unwrap()),
        None,
    )
    .unwrap();
    assert!(initialize_vault(&bad_dir_roots, None).is_err());

    // 4. User override pointing directly at a symlink must still be rejected.
    let real_user = real_base.join("real-user");
    let sym_user = real_base.join("sym-user");
    fs::create_dir_all(&real_user).unwrap();
    symlink(&real_user, &sym_user).unwrap();
    let user_sym_roots = resolve_vault_roots(
        Some(&repo),
        Some(&home),
        None,
        Some(sym_user.to_str().unwrap()),
    )
    .unwrap();
    assert!(initialize_vault(&user_sym_roots, Some(&["user".to_string()])).is_err());

    // 5. F3a: Project override pointing directly at a symlink (`sym-proj -> real-proj`) must also be rejected.
    let real_proj = real_base.join("real-proj");
    let sym_proj = real_base.join("sym-proj");
    fs::create_dir_all(&real_proj).unwrap();
    symlink(&real_proj, &sym_proj).unwrap();
    let proj_sym_roots = resolve_vault_roots(
        Some(&repo),
        Some(&home),
        Some(sym_proj.to_str().unwrap()),
        None,
    )
    .unwrap();
    assert!(initialize_vault(&proj_sym_roots, None).is_err());

    // 6. F3c: Post-startup symlink swap of a previously non-existent override ancestor must be rejected.
    let deferred_ov = sym_base.join("deferred-parent").join("nested-vault");
    let deferred_roots = resolve_vault_roots(
        Some(&repo),
        Some(&home),
        Some(deferred_ov.to_str().unwrap()),
        None,
    )
    .unwrap();
    let outside_target = base.join("outside-swap");
    fs::create_dir_all(&outside_target).unwrap();
    symlink(&outside_target, real_base.join("deferred-parent")).unwrap();
    assert!(initialize_vault(&deferred_roots, None).is_err());

    // 7. R2-1: Post-startup symlink swap of a pre-existing CANONICAL override directory must be rejected.
    let canonical_base = fs::canonicalize(&real_base).unwrap();
    let canonical_ov = canonical_base.join("canonical-ov");
    fs::create_dir_all(&canonical_ov).unwrap();
    let canonical_roots = resolve_vault_roots(
        Some(&repo),
        Some(&home),
        Some(canonical_ov.to_str().unwrap()),
        None,
    )
    .unwrap();
    fs::remove_dir(&canonical_ov).unwrap();
    symlink(&outside_target, &canonical_ov).unwrap();
    assert!(initialize_vault(&canonical_roots, None).is_err());

    // 8. Legitimate relative override (`../rel-vault`) still works with POSIX realpath resolution.
    let rel_roots =
        resolve_vault_roots(Some(&repo), Some(&home), Some("../rel-vault"), None).unwrap();
    initialize_vault(&rel_roots, None).unwrap();

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn parse_memory_document_handles_lf_crlf_and_no_trailing_newline() {
    let rec = MemoryRecord {
        schema: MEMORY_SCHEMA_VERSION.to_string(),
        id: "mem_20261206_fmt00001".to_string(),
        title: "Line ending normalization".to_string(),
        kind: "note".to_string(),
        scope: "project".to_string(),
        trust: "unreviewed".to_string(),
        status: "active".to_string(),
        source_harness: "agy".to_string(),
        target_harnesses: vec!["all".to_string()],
        tags: vec![],
        links: vec![],
        created_at: "2026-12-06T10:00:00.000Z".to_string(),
        updated_at: "2026-12-06T10:00:00.000Z".to_string(),
        body: "Line one\nLine two".to_string(),
    };
    let lf_doc = serialize_memory_document(&rec).unwrap();
    let crlf_doc = lf_doc.replace('\n', "\r\n");
    let no_trailing_nl = lf_doc.trim_end_matches('\n').to_string();
    let mixed_doc = format!("{}\r\n", lf_doc.trim_end_matches('\n'));

    for (variant, expected) in [
        (&lf_doc, "Line one\nLine two"),
        (&crlf_doc, "Line one\r\nLine two"),
        (&no_trailing_nl, "Line one\nLine two"),
        (&mixed_doc, "Line one\nLine two"),
    ] {
        let parsed = parse_memory_document(variant, "variant.md").unwrap();
        assert_eq!(parsed.body, expected);
    }
}

#[test]
fn mcp_lsp_framing_handles_zero_invalid_conflicting_and_oversized_headers() {
    let (base, roots) = temp_vault();
    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "agy-test", "version": "1.0" }
        }
    });
    let list_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": {}
    });

    // 1. Content-Length: 0 reports invalid/missing Content-Length (NOT "too large") and keeps stream in sync.
    {
        let mut service =
            MemoryMcpService::new(roots.clone(), ServiceSecurity::new("agy", false).unwrap());
        let stream = format!("Content-Length: 0\r\n\r\n{}", lsp_frame(&init_req));
        let mut out = Vec::new();
        run_stdio_loop(&mut service, Cursor::new(stream), &mut out).unwrap();
        let responses = parse_lsp_frames(&out);
        assert_eq!(responses.len(), 2);
        assert_eq!(responses[0]["error"]["code"], -32700);
        let msg = responses[0]["error"]["message"].as_str().unwrap();
        assert!(
            msg.contains("Content-Length") && !msg.contains("too large"),
            "unexpected Content-Length: 0 error: {msg}"
        );
        assert_eq!(responses[1]["id"], 1);
        assert_eq!(
            responses[1]["result"]["serverInfo"]["name"],
            "ecc-memory-vault"
        );
    }

    // 2. Oversized header line drains remaining headers + declared body so the next valid frame succeeds.
    {
        let mut service =
            MemoryMcpService::new(roots.clone(), ServiceSecurity::new("agy", false).unwrap());
        let initialized_notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        });
        let ignored_body = r#"{"ignored":"payload"}"#;
        let huge_val = "A".repeat(9000);
        let stream = format!(
            "{}{}Content-Length: {}\r\nX-Huge: {huge_val}\r\nX-After: ok\r\n\r\n{ignored_body}{}",
            lsp_frame(&init_req),
            lsp_frame(&initialized_notif),
            ignored_body.len(),
            lsp_frame(&list_req),
        );
        let mut out = Vec::new();
        run_stdio_loop(&mut service, Cursor::new(stream), &mut out).unwrap();
        let responses = parse_lsp_frames(&out);
        assert_eq!(
            responses.len(),
            3,
            "expected 3 synced frames, got {responses:?}"
        );
        assert_eq!(responses[0]["id"], 1);
        assert_eq!(responses[1]["error"]["code"], -32700);
        assert!(
            responses[1]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("header"),
            "expected header error, got {:?}",
            responses[1]
        );
        assert_eq!(responses[2]["id"], 2);
        assert_eq!(responses[2]["result"]["tools"].as_array().unwrap().len(), 4);
    }

    // 3. Oversized FIRST header line also drains cleanly and stays synced when Content-Length follows.
    {
        let mut service =
            MemoryMcpService::new(roots.clone(), ServiceSecurity::new("agy", false).unwrap());
        let huge_val = "B".repeat(9000);
        let ignored_body = "{}";
        let stream = format!(
            "X-First-Huge: {huge_val}\r\nContent-Length: {}\r\n\r\n{ignored_body}{}",
            ignored_body.len(),
            lsp_frame(&init_req),
        );
        let mut out = Vec::new();
        run_stdio_loop(&mut service, Cursor::new(stream), &mut out).unwrap();
        let responses = parse_lsp_frames(&out);
        assert_eq!(
            responses.len(),
            2,
            "expected 2 synced frames, got {responses:?}"
        );
        assert_eq!(responses[0]["error"]["code"], -32700);
        assert_eq!(responses[1]["id"], 1);
    }

    // 4. Missing, conflicting, signed, or non-numeric Content-Length fail closed even with a trailing valid frame.
    for bad_stream in [
        format!("X-Custom: hello\r\n\r\n{}", lsp_frame(&init_req)),
        format!(
            "Content-Length: 10\r\nContent-Length: 20\r\n\r\n0123456789{}",
            lsp_frame(&init_req)
        ),
        format!("Content-Length: nope\r\n\r\n{}", lsp_frame(&init_req)),
        format!("Content-Length: +2\r\n\r\n{{}}{}", lsp_frame(&init_req)),
    ] {
        let mut service =
            MemoryMcpService::new(roots.clone(), ServiceSecurity::new("agy", false).unwrap());
        let mut out = Vec::new();
        run_stdio_loop(&mut service, Cursor::new(bad_stream), &mut out).unwrap();
        let responses = parse_lsp_frames(&out);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["error"]["code"], -32700);
        let msg = responses[0]["error"]["message"].as_str().unwrap();
        assert!(
            msg.contains("Content-Length") && !msg.contains("too large"),
            "unexpected error for bad Content-Length: {msg}"
        );
    }

    // 5. F1: Oversized duplicate Content-Length on line 2+ MUST fail closed (no smuggling).
    {
        let mut service =
            MemoryMcpService::new(roots.clone(), ServiceSecurity::new("agy", false).unwrap());
        let pad = " ".repeat(9000);
        let stream = format!(
            "Content-Length: 2\r\nContent-Length: {pad}99\r\n\r\n{{}}{}",
            lsp_frame(&init_req)
        );
        let mut out = Vec::new();
        run_stdio_loop(&mut service, Cursor::new(stream), &mut out).unwrap();
        let responses = parse_lsp_frames(&out);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["error"]["code"], -32700);
    }

    // 6. F2: First LSP header exceeding MAX_MESSAGE_BYTES (1 MiB) fails closed with LSP framing (never executes body).
    {
        let mut service =
            MemoryMcpService::new(roots.clone(), ServiceSecurity::new("agy", false).unwrap());
        let huge = "A".repeat(agy_memory_vault::mcp::MAX_MESSAGE_BYTES + 32);
        let stream = format!("X-Huge: {huge}\r\n{}", lsp_frame(&init_req));
        let mut out = Vec::new();
        run_stdio_loop(&mut service, Cursor::new(stream), &mut out).unwrap();
        let responses = parse_lsp_frames(&out);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["error"]["code"], -32700);
        assert!(
            responses[0]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("header")
        );
    }

    // 7. F6: Whitespace-only header terminator, space before ':', and malformed header line fail closed.
    for bad_header in [
        format!("Content-Length: 2\r\n   \r\n{{}}{}", lsp_frame(&init_req)),
        format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\nContent-Length : 2\r\n\r\n{{}}{}",
            lsp_frame(&init_req)
        ),
        format!(
            "Content-Length: 2\r\nMalformedHeaderLine\r\n\r\n{{}}{}",
            lsp_frame(&init_req)
        ),
    ] {
        let mut service =
            MemoryMcpService::new(roots.clone(), ServiceSecurity::new("agy", false).unwrap());
        let mut out = Vec::new();
        run_stdio_loop(&mut service, Cursor::new(bad_header), &mut out).unwrap();
        let responses = parse_lsp_frames(&out);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["error"]["code"], -32700);
    }

    // 8. F7 + F5: Oversized body drain/recover vs > MAX_DRAIN_BYTES fail-closed, > MAX_HEADER_LINES,
    //    oversized header without Content-Length, oversized Content-Length on line 1, multi-header happy path,
    //    and unbounded non-newline stream drain cap.
    {
        // Drain and recover when MAX_MESSAGE_BYTES < len <= MAX_DRAIN_BYTES
        let mut service =
            MemoryMcpService::new(roots.clone(), ServiceSecurity::new("agy", false).unwrap());
        let big_len = agy_memory_vault::mcp::MAX_MESSAGE_BYTES + 16;
        let big_body = "x".repeat(big_len);
        let stream = format!(
            "Content-Length: {big_len}\r\n\r\n{big_body}{}",
            lsp_frame(&init_req)
        );
        let mut out = Vec::new();
        run_stdio_loop(&mut service, Cursor::new(stream), &mut out).unwrap();
        let responses = parse_lsp_frames(&out);
        assert_eq!(responses.len(), 2);
        assert_eq!(responses[0]["error"]["code"], -32700);
        assert_eq!(responses[1]["id"], 1);
    }
    {
        // > MAX_DRAIN_BYTES fails closed without blocking/draining
        let mut service =
            MemoryMcpService::new(roots.clone(), ServiceSecurity::new("agy", false).unwrap());
        let stream = format!("Content-Length: 999999999\r\n\r\n{}", lsp_frame(&init_req));
        let mut out = Vec::new();
        run_stdio_loop(&mut service, Cursor::new(stream), &mut out).unwrap();
        let responses = parse_lsp_frames(&out);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["error"]["code"], -32700);
    }
    {
        // > MAX_HEADER_LINES (65 headers) fails closed
        let mut service =
            MemoryMcpService::new(roots.clone(), ServiceSecurity::new("agy", false).unwrap());
        let mut stream = String::new();
        for i in 0..65 {
            stream.push_str(&format!("X-H{i}: v\r\n"));
        }
        stream.push_str(&lsp_frame(&init_req));
        let mut out = Vec::new();
        run_stdio_loop(&mut service, Cursor::new(stream), &mut out).unwrap();
        let responses = parse_lsp_frames(&out);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["error"]["code"], -32700);
    }
    {
        // Oversized header without Content-Length and oversized Content-Length on line 1 fail closed
        for stream in [
            format!(
                "X-Huge: {}\r\n\r\n{}",
                "C".repeat(9000),
                lsp_frame(&init_req)
            ),
            format!(
                "Content-Length: {}2\r\n\r\n{{}}{}",
                " ".repeat(9000),
                lsp_frame(&init_req)
            ),
        ] {
            let mut service =
                MemoryMcpService::new(roots.clone(), ServiceSecurity::new("agy", false).unwrap());
            let mut out = Vec::new();
            run_stdio_loop(&mut service, Cursor::new(stream), &mut out).unwrap();
            let responses = parse_lsp_frames(&out);
            assert_eq!(responses.len(), 1);
            assert_eq!(responses[0]["error"]["code"], -32700);
        }
    }
    {
        // Happy-path multi-header LSP frame (Content-Type before Content-Length)
        let mut service =
            MemoryMcpService::new(roots.clone(), ServiceSecurity::new("agy", false).unwrap());
        let body = serde_json::to_string(&init_req).unwrap();
        let stream = format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut out = Vec::new();
        run_stdio_loop(&mut service, Cursor::new(stream), &mut out).unwrap();
        let responses = parse_lsp_frames(&out);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["id"], 1);
    }
    {
        // F5: Unbounded non-newline header stream hits MAX_DRAIN_BYTES cap and exits cleanly
        let mut service =
            MemoryMcpService::new(roots.clone(), ServiceSecurity::new("agy", false).unwrap());
        let mut raw = Vec::from(&b"Content-Length: 10\r\nX-Pad: "[..]);
        raw.resize(raw.len() + 5 * 1024 * 1024, b'A');
        let mut out = Vec::new();
        run_stdio_loop(&mut service, Cursor::new(raw), &mut out).unwrap();
        let responses = parse_lsp_frames(&out);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["error"]["code"], -32700);
    }
    {
        // F8: Invalid UTF-8 in NDJSON line emits -32700 Invalid UTF-8 instead of silently mutating bytes
        let mut service =
            MemoryMcpService::new(roots.clone(), ServiceSecurity::new("agy", false).unwrap());
        let mut raw = Vec::new();
        raw.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"initialize\",\"params\":{\"bad\":\"\xff\"}}\n");
        raw.extend_from_slice(serde_json::to_string(&init_req).unwrap().as_bytes());
        raw.push(b'\n');
        let mut out = Vec::new();
        run_stdio_loop(&mut service, Cursor::new(raw), &mut out).unwrap();
        let out_str = String::from_utf8(out).unwrap();
        let responses: Vec<Value> = out_str
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(responses.len(), 2);
        assert_eq!(responses[0]["error"]["code"], -32700);
        assert!(
            responses[0]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("Invalid UTF-8")
        );
        assert_eq!(responses[1]["id"], 1);
    }

    // 9. R2-2 & R2-3: Malformed line-1 headers (both mid-LSP session and frame 1) and invalid UTF-8
    //    on frame-1 LSP header must fail closed without executing trailing frames.
    {
        // Mid-LSP session malformed header line fails closed with LSP framing
        let mut service =
            MemoryMcpService::new(roots.clone(), ServiceSecurity::new("agy", false).unwrap());
        let stream = format!(
            "{}Content-Length : 2\r\n{}",
            lsp_frame(&init_req),
            lsp_frame(&list_req)
        );
        let mut out = Vec::new();
        run_stdio_loop(&mut service, Cursor::new(stream), &mut out).unwrap();
        let responses = parse_lsp_frames(&out);
        assert_eq!(responses.len(), 2);
        assert_eq!(responses[0]["id"], 1);
        assert_eq!(responses[1]["error"]["code"], -32700);
    }
    {
        // Frame 1 non-JSON malformed line fails closed (does not execute trailing LSP frame)
        let mut service =
            MemoryMcpService::new(roots.clone(), ServiceSecurity::new("agy", false).unwrap());
        let stream = format!("Content-Length : 2\r\n{}", lsp_frame(&init_req));
        let mut out = Vec::new();
        run_stdio_loop(&mut service, Cursor::new(stream), &mut out).unwrap();
        let out_str = String::from_utf8(out).unwrap();
        let lines: Vec<Value> = out_str
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["error"]["code"], -32700);
    }
    {
        // R2-3: Frame 1 LSP header with invalid UTF-8 emits LSP-framed error and fails closed
        let mut service =
            MemoryMcpService::new(roots.clone(), ServiceSecurity::new("agy", false).unwrap());
        let mut raw = Vec::from(&b"X-Meta: \xff\r\n"[..]);
        raw.extend_from_slice(lsp_frame(&init_req).as_bytes());
        let mut out = Vec::new();
        run_stdio_loop(&mut service, Cursor::new(raw), &mut out).unwrap();
        let responses = parse_lsp_frames(&out);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["error"]["code"], -32700);
        assert!(
            responses[0]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("Invalid UTF-8")
        );
    }

    // 10. Clean EOF mid-header or mid-body terminates without error or spurious frame.
    for truncated in [
        "Content-Length: 10\r\n",
        "Content-Length: 50\r\n\r\n{\"cut\"",
    ] {
        let mut service =
            MemoryMcpService::new(roots.clone(), ServiceSecurity::new("agy", false).unwrap());
        let mut out = Vec::new();
        run_stdio_loop(&mut service, Cursor::new(truncated), &mut out).unwrap();
        assert!(out.is_empty(), "expected clean EOF with no error frame");
    }

    let _ = fs::remove_dir_all(&base);
}
