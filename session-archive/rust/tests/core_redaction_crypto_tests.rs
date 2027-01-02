mod common;

use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};

use serde_json::json;
use session_archive::config::PackagingConfig;
use session_archive::crypto_pack::{
    PASSPHRASE_PLACEHOLDER, init_passphrase, load_passphrase, pack_session,
    restore_archive_exclusive, verify_archive_file,
};
use session_archive::fs_guard::ExclusiveLock;
use session_archive::model::{
    Completeness, ExpectedArchive, POLICY_VERSION, PackInput, PreparedContent, PreparedFile,
    SessionChunk, SessionMeta, SourceFileStat, SourceKind, SourceSnapshot,
    compute_content_fingerprint, sha256_hex,
};
use session_archive::redact::{
    chunk_text, is_sensitive_rel_path, redact_json_value, redact_structured_bytes, redact_text,
};

fn synth_sk() -> String {
    ["sk-", "SyntheticKey9876543210abcd"].concat()
}

fn synth_ghp() -> String {
    ["ghp_", "SyntheticGitHubToken123456"].concat()
}

fn synth_age_key() -> String {
    [
        "AGE-SECRET-KEY-",
        "1QQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQ",
    ]
    .concat()
}

fn synth_pem_complete() -> String {
    [
        "-----BEGIN ",
        "RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEAtestline1\nMIIEpAIBAAKCAQEAtestline2\n-----END ",
        "RSA PRIVATE KEY-----",
    ]
    .concat()
}

fn synth_pem_truncated() -> String {
    [
        "-----BEGIN ",
        "OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAABG5vbmU=\nb3BlbnNzaC1rZXktdjEAAAAABG5vbmU=",
    ]
    .concat()
}

#[test]
fn redacts_structured_json_quoted_keys_escaped_pem_trailing_prose_and_metadata() {
    let sk = synth_sk();
    let ghp = synth_ghp();
    let age_k = synth_age_key();
    let pem = synth_pem_complete();
    let trunc_pem = synth_pem_truncated();

    // 1. Complete PEM + trailing normal prose MUST preserve trailing prose!
    let prose_after = "NORMAL_TRAILING_PROSE_MUST_SURVIVE_12345";
    let with_pem = format!("before\n{pem}\n{prose_after}\n{trunc_pem}\n\n{prose_after}");
    let (redacted_pem, pem_count) = redact_text(&with_pem);
    assert!(
        pem_count >= 2,
        "expected >=2 PEM redactions, got {pem_count}"
    );
    assert!(!redacted_pem.contains("MIIEpAIBAAKCAQEAtestline1"));
    assert!(!redacted_pem.contains("b3BlbnNzaC1rZXktdjEAAAAABG5vbmU"));
    assert_eq!(
        redacted_pem.matches(prose_after).count(),
        2,
        "trailing prose after complete and truncated PEM must survive: {redacted_pem}"
    );

    // 2. Structured JSON with quoted sensitive keys, nested serialized JSON tool args, escaped \n PEM
    let nested_arg = json!({
        "client_secret": "nested-super-secret-value",
        "note": format!("uses {ghp} and {age_k}")
    })
    .to_string();
    let mut payload = json!({
        "api_key": "quoted-secret-9999",
        "authorization": format!("Bearer {sk}"),
        "pem_blob": format!("{pem}\n{prose_after}"),
        "tool_input": nested_arg,
        "enabled": true,
        "safe_field": "hello world"
    });
    let json_count = redact_json_value(&mut payload);
    assert!(json_count >= 4);
    assert_eq!(payload["api_key"], "[REDACTED]");
    assert_eq!(payload["authorization"], "[REDACTED]");
    assert_eq!(payload["enabled"], true);
    assert_eq!(payload["safe_field"], "hello world");
    let serialized = payload.to_string();
    assert!(!serialized.contains("quoted-secret-9999"));
    assert!(!serialized.contains("nested-super-secret-value"));
    assert!(!serialized.contains(&sk));
    assert!(!serialized.contains(&ghp));
    assert!(!serialized.contains(&age_k));
    assert!(serialized.contains(prose_after));

    // 3. Cross 8 KiB chunk boundary secret: redact BEFORE chunking!
    let pad = format!("{} ", "a".repeat(8_184));
    let cross_input = format!("{pad}{sk} tail");
    let (redacted_cross, c_cnt) = redact_text(&cross_input);
    assert_eq!(c_cnt, 1);
    let chunks = chunk_text(&redacted_cross, 8_192);
    assert!(chunks.len() >= 2);
    for ch in &chunks {
        assert!(!ch.contains(&sk));
    }

    // 4. Sensitive relative path detection
    assert!(is_sensitive_rel_path(&format!("logs/run-{sk}.txt")));
    assert!(!is_sensitive_rel_path(
        ".system_generated/logs/transcript.jsonl"
    ));

    // 5. Malformed or >2 MiB JSONL lines must NEVER fall back to raw plaintext
    let big_line = format!(
        "{{\"msg\":\"{}{}\"}}\n",
        "x".repeat(2 * 1024 * 1024 + 64),
        sk
    );
    let malformed = format!("{{\"ok\":true,\"secret\":\"{sk}\"}}\nnot-json-with-{ghp}\n{big_line}");
    let (out_bytes, _rc, had_bad) = redact_structured_bytes("jsonl", malformed.as_bytes());
    assert!(
        had_bad,
        "malformed/oversized JSONL must flag IncompleteCapped"
    );
    let out_str = String::from_utf8(out_bytes).expect("valid utf8");
    assert!(!out_str.contains(&sk));
    assert!(!out_str.contains(&ghp));
    assert!(!out_str.contains("not-json-with-"));
    assert!(out_str.contains("_redacted_skipped"));
}

#[test]
fn age_tar_zst_roundtrip_with_redacted_text_and_exact_media() {
    let td = common::TempTestDir::new("roundtrip");
    let cfg = common::make_test_config(&td.path, "local");
    let cred = common::setup_passphrase(&cfg);

    let sk = synth_sk();
    let raw_md = format!("# Plan\nToken: {sk}\nDone.\n");
    let (redacted_md, rcount) = redact_text(&raw_md);
    assert_eq!(rcount, 1);

    // Media bytes inside hidden subdir `.user_uploaded/shot.png` and `.user_uploaded/doc.pdf`
    let png_bytes: Vec<u8> = vec![
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4, 5,
    ];
    let pdf_bytes: Vec<u8> = b"%PDF-1.7\n%binary\x00\xFF\xFE\n%%EOF\n".to_vec();
    let png_sha = sha256_hex(&png_bytes);
    let pdf_sha = sha256_hex(&pdf_bytes);
    let md_sha = sha256_hex(redacted_md.as_bytes());

    let files_stat = vec![
        SourceFileStat {
            rel_path: "brain/conv1/plan.md".to_string(),
            size: raw_md.len() as u64,
            mtime_ns: 1_700_000_000_000_000_000,
            raw_sha256: sha256_hex(raw_md.as_bytes()),
        },
        SourceFileStat {
            rel_path: "brain/conv1/.user_uploaded/shot.png".to_string(),
            size: png_bytes.len() as u64,
            mtime_ns: 1_700_000_000_000_000_000,
            raw_sha256: png_sha.clone(),
        },
        SourceFileStat {
            rel_path: "brain/conv1/.user_uploaded/doc.pdf".to_string(),
            size: pdf_bytes.len() as u64,
            mtime_ns: 1_700_000_000_000_000_000,
            raw_sha256: pdf_sha.clone(),
        },
    ];
    let fp =
        compute_content_fingerprint(POLICY_VERSION, 1_700_000_000_000, 1, 1, true, &files_stat);
    let meta = SessionMeta {
        session_id: "orca:sess-roundtrip-1".to_string(),
        source: SourceKind::Orca,
        raw_id: "sess-roundtrip-1".to_string(),
        provider: "antigravity".to_string(),
        title: "Roundtrip Test".to_string(),
        workspace: "/tmp/ws".to_string(),
        workspace_path_known: true,
        created_at_ms: 1_700_000_000_000,
        updated_at_ms: 1_700_000_000_000,
        is_open_or_active: false,
        content_fingerprint: fp.clone(),
        completeness: Completeness::Full,
        redaction_count: rcount,
        local_source_bytes: 100,
        source_snapshot: SourceSnapshot::default(),
    };
    let chunks = vec![SessionChunk {
        seq: 0,
        kind: "message".to_string(),
        role: "user".to_string(),
        created_at_ms: 1_700_000_000_000,
        text: redacted_md.clone(),
    }];
    let prepared = vec![
        PreparedFile {
            rel_path: "brain/conv1/plan.md".to_string(),
            bytes: redacted_md.len() as u64,
            sha256: md_sha.clone(),
            redacted: true,
            is_media: false,
            is_resume_state: false,
            content: PreparedContent::Bytes(redacted_md.as_bytes().to_vec()),
        },
        PreparedFile {
            rel_path: "brain/conv1/.user_uploaded/shot.png".to_string(),
            bytes: png_bytes.len() as u64,
            sha256: png_sha.clone(),
            redacted: false,
            is_media: true,
            is_resume_state: false,
            content: PreparedContent::Bytes(png_bytes.clone()),
        },
        PreparedFile {
            rel_path: "brain/conv1/.user_uploaded/doc.pdf".to_string(),
            bytes: pdf_bytes.len() as u64,
            sha256: pdf_sha.clone(),
            redacted: false,
            is_media: true,
            is_resume_state: false,
            content: PreparedContent::Bytes(pdf_bytes.clone()),
        },
    ];

    let staging = td.path.join("staging");
    let artifact = pack_session(
        PackInput {
            meta: &meta,
            chunks: &chunks,
            prepared_files: &prepared,
            excluded_reasons: &[],
            policy_version: POLICY_VERSION,
            packaging: &PackagingConfig::default(),
        },
        &cred,
        &staging,
    )
    .expect("pack_session");
    assert_eq!(artifact.credential_id, cred.credential_id);
    assert!(artifact.credential_id.starts_with("pp_v1:"));
    assert!(!artifact.archive_rel_key.starts_with('.'));

    // Ciphertext must not leak plaintext or secret
    let cipher = fs::read(&artifact.staged_path).expect("read ciphertext");
    assert!(!cipher.windows(sk.len()).any(|w| w == sk.as_bytes()));
    assert!(!cipher.windows(6).any(|w| w == b"# Plan"));

    let expected = ExpectedArchive {
        session_id: &meta.session_id,
        content_fingerprint: &fp,
        expected_archive_sha256: &artifact.archive_sha256,
        expected_archive_bytes: artifact.archive_bytes,
    };

    // Streaming verify-only leaves zero extracted files
    let vrep = verify_archive_file(
        &artifact.staged_path,
        expected,
        &cred,
        &PackagingConfig::default(),
    )
    .expect("verify_archive_file");
    assert_eq!(vrep.file_count, 3);
    assert_eq!(vrep.media_count, 2);

    // Exclusive restore
    let out_dir = td.path.join("restored-1");
    let rrep = restore_archive_exclusive(
        &artifact.staged_path,
        expected,
        &cred,
        &PackagingConfig::default(),
        &out_dir,
        &[],
    )
    .expect("restore_archive_exclusive");
    assert_eq!(rrep.media_count, 2);
    let restored_md = fs::read_to_string(out_dir.join("files/brain/conv1/plan.md")).unwrap();
    assert!(!restored_md.contains(&sk));
    assert!(restored_md.contains("[REDACTED]"));
    assert_eq!(
        fs::read(out_dir.join("files/brain/conv1/.user_uploaded/shot.png")).unwrap(),
        png_bytes
    );
    assert_eq!(
        fs::read(out_dir.join("files/brain/conv1/.user_uploaded/doc.pdf")).unwrap(),
        pdf_bytes
    );
}

#[test]
fn restore_refuses_overwrite_symlink_duplicates_unlisted_entries_and_cleans_up_on_tail_failure() {
    let td = common::TempTestDir::new("restore-adv");
    let cfg = common::make_test_config(&td.path, "local");
    let cred = common::setup_passphrase(&cfg);
    let limits = PackagingConfig::default();

    let meta = SessionMeta {
        session_id: "orca:adv-1".to_string(),
        source: SourceKind::Orca,
        raw_id: "adv-1".to_string(),
        provider: "antigravity".to_string(),
        title: "Adv".to_string(),
        workspace: "/tmp".to_string(),
        workspace_path_known: true,
        created_at_ms: 1_700_000_000_000,
        updated_at_ms: 1_700_000_000_000,
        is_open_or_active: false,
        content_fingerprint: "fp-adv-1".to_string(),
        completeness: Completeness::Full,
        redaction_count: 0,
        local_source_bytes: 10,
        source_snapshot: SourceSnapshot::default(),
    };
    let body = b"hello".to_vec();
    let prepared = vec![PreparedFile {
        rel_path: "brain/a.txt".to_string(),
        bytes: body.len() as u64,
        sha256: sha256_hex(&body),
        redacted: true,
        is_media: false,
        is_resume_state: false,
        content: PreparedContent::Bytes(body),
    }];
    let artifact = pack_session(
        PackInput {
            meta: &meta,
            chunks: &[],
            prepared_files: &prepared,
            excluded_reasons: &[],
            policy_version: POLICY_VERSION,
            packaging: &limits,
        },
        &cred,
        &td.path.join("staging"),
    )
    .expect("pack");
    let expected = ExpectedArchive {
        session_id: &meta.session_id,
        content_fingerprint: &meta.content_fingerprint,
        expected_archive_sha256: &artifact.archive_sha256,
        expected_archive_bytes: artifact.archive_bytes,
    };

    // 1. Existing directory -> exit 4, untouched
    let existing_dir = td.path.join("existing-dir");
    fs::create_dir_all(&existing_dir).unwrap();
    fs::write(existing_dir.join("keep.txt"), "keep").unwrap();
    let err = restore_archive_exclusive(
        &artifact.staged_path,
        expected,
        &cred,
        &limits,
        &existing_dir,
        &[],
    )
    .unwrap_err();
    assert_eq!(err.exit_code(), 4);
    assert_eq!(
        fs::read_to_string(existing_dir.join("keep.txt")).unwrap(),
        "keep"
    );

    // 2. Existing file -> exit 4
    let existing_file = td.path.join("existing-file");
    fs::write(&existing_file, "keep-file").unwrap();
    let err = restore_archive_exclusive(
        &artifact.staged_path,
        expected,
        &cred,
        &limits,
        &existing_file,
        &[],
    )
    .unwrap_err();
    assert_eq!(err.exit_code(), 4);

    // 3. Symlink parent -> exit 4
    let real_parent = td.path.join("real-parent");
    fs::create_dir_all(&real_parent).unwrap();
    let sym_parent = td.path.join("sym-parent");
    symlink(&real_parent, &sym_parent).unwrap();
    let err = restore_archive_exclusive(
        &artifact.staged_path,
        expected,
        &cred,
        &limits,
        &sym_parent.join("out"),
        &[],
    )
    .unwrap_err();
    assert_eq!(err.exit_code(), 4);

    // 4. Tampered 1 byte ciphertext -> exit 4
    let tampered = td.path.join("tampered.age");
    let mut raw = fs::read(&artifact.staged_path).unwrap();
    let idx = raw.len() - 1;
    raw[idx] ^= 0x01;
    fs::write(&tampered, &raw).unwrap();
    let err = verify_archive_file(&tampered, expected, &cred, &limits).unwrap_err();
    assert_eq!(err.exit_code(), 4);

    // Helper to build crafted tar.zst.age directly for duplicate / unlisted / traversal / tail-hash-mismatch
    let craft = |entries: Vec<(&str, Vec<u8>)>| -> (std::path::PathBuf, String, u64) {
        let mut tar_buf = Vec::new();
        {
            let mut tb = tar::Builder::new(&mut tar_buf);
            for (name, data) in entries {
                let mut hdr = tar::Header::new_gnu();
                hdr.set_size(data.len() as u64);
                hdr.set_mode(0o600);
                hdr.set_cksum();
                tb.append_data(&mut hdr, name, &data[..]).unwrap();
            }
            tb.finish().unwrap();
        }
        let mut zst_buf = Vec::new();
        {
            let mut enc = zstd::stream::write::Encoder::new(&mut zst_buf, 3).unwrap();
            enc.write_all(&tar_buf).unwrap();
            enc.finish().unwrap();
        }
        let enc = age::Encryptor::with_recipients(std::iter::once(
            cred.recipient() as &dyn age::Recipient
        ))
        .expect("age encryptor");
        let mut age_buf = Vec::new();
        {
            let mut w = enc.wrap_output(&mut age_buf).unwrap();
            w.write_all(&zst_buf).unwrap();
            w.finish().unwrap();
        }
        let sha = sha256_hex(&age_buf);
        let len = age_buf.len() as u64;
        let p = td.path.join(format!("crafted-{}.age", &sha[..12]));
        fs::write(&p, &age_buf).unwrap();
        (p, sha, len)
    };

    let valid_manifest = |file_sha: &str| {
        json!({
            "schema_version": 1,
            "policy_version": 1,
            "session_id": "orca:adv-1",
            "source": "orca",
            "raw_id": "adv-1",
            "provider": "antigravity",
            "title": "Adv",
            "workspace": "/tmp",
            "workspace_path_known": true,
            "created_at_ms": 1_700_000_000_000i64,
            "updated_at_ms": 1_700_000_000_000i64,
            "content_fingerprint": "fp-adv-1",
            "completeness": "full",
            "redaction_count": 0,
            "included_files": [{
                "rel_path": "brain/a.txt",
                "bytes": 5,
                "sha256": file_sha,
                "redacted": true,
                "is_media": false
            }],
            "excluded_reasons": []
        })
        .to_string()
        .into_bytes()
    };

    // 5. Duplicate entry in tar -> exit 4
    let a_sha = sha256_hex(b"hello");
    let (dup_p, dup_sha, dup_len) = craft(vec![
        ("manifest.json", valid_manifest(&a_sha)),
        ("transcript.ndjson", Vec::new()),
        ("files/brain/a.txt", b"hello".to_vec()),
        ("files/brain/a.txt", b"hello".to_vec()),
    ]);
    let dup_exp = ExpectedArchive {
        session_id: "orca:adv-1",
        content_fingerprint: "fp-adv-1",
        expected_archive_sha256: &dup_sha,
        expected_archive_bytes: dup_len,
    };
    assert_eq!(
        verify_archive_file(&dup_p, dup_exp, &cred, &limits)
            .unwrap_err()
            .exit_code(),
        4
    );

    // 6. Unlisted extra entry -> exit 4
    let (extra_p, extra_sha, extra_len) = craft(vec![
        ("manifest.json", valid_manifest(&a_sha)),
        ("transcript.ndjson", Vec::new()),
        ("files/brain/a.txt", b"hello".to_vec()),
        ("files/brain/sneaky.txt", b"evil".to_vec()),
    ]);
    let extra_exp = ExpectedArchive {
        session_id: "orca:adv-1",
        content_fingerprint: "fp-adv-1",
        expected_archive_sha256: &extra_sha,
        expected_archive_bytes: extra_len,
    };
    assert_eq!(
        verify_archive_file(&extra_p, extra_exp, &cred, &limits)
            .unwrap_err()
            .exit_code(),
        4
    );

    // 7. Tail file SHA-256 mismatch during restore -> exit 4 & ZERO temp dir leftovers
    let (bad_hash_p, bh_sha, bh_len) = craft(vec![
        ("manifest.json", valid_manifest(&sha256_hex(b"wrong"))),
        ("transcript.ndjson", Vec::new()),
        ("files/brain/a.txt", b"hello".to_vec()),
    ]);
    let bh_exp = ExpectedArchive {
        session_id: "orca:adv-1",
        content_fingerprint: "fp-adv-1",
        expected_archive_sha256: &bh_sha,
        expected_archive_bytes: bh_len,
    };
    let clean_parent = td.path.join("clean-parent");
    fs::create_dir_all(&clean_parent).unwrap();
    let target_out = clean_parent.join("should-not-exist");
    assert_eq!(
        restore_archive_exclusive(&bad_hash_p, bh_exp, &cred, &limits, &target_out, &[])
            .unwrap_err()
            .exit_code(),
        4
    );
    assert!(!target_out.exists());
    assert_eq!(
        fs::read_dir(&clean_parent).unwrap().count(),
        0,
        "temp staging dir must be completely cleaned up on tail failure"
    );

    // 8. Tar path traversal (`files/../escape.txt`) -> exit 4
    let mut trav_tar = Vec::new();
    {
        // Write raw tar header with `../` directly so tar::Builder doesn't reject it client-side
        let mut hdr = tar::Header::new_gnu();
        let name_bytes = b"files/../escape.txt";
        hdr.as_gnu_mut().unwrap().name[..name_bytes.len()].copy_from_slice(name_bytes);
        hdr.set_size(4);
        hdr.set_mode(0o600);
        hdr.set_cksum();
        trav_tar.extend_from_slice(hdr.as_bytes());
        let mut block = [0u8; 512];
        block[..4].copy_from_slice(b"evil");
        trav_tar.extend_from_slice(&block);
        trav_tar.extend_from_slice(&[0u8; 1024]);
    }
    let mut trav_zst = Vec::new();
    {
        let mut enc = zstd::stream::write::Encoder::new(&mut trav_zst, 3).unwrap();
        enc.write_all(&trav_tar).unwrap();
        enc.finish().unwrap();
    }
    let enc =
        age::Encryptor::with_recipients(std::iter::once(cred.recipient() as &dyn age::Recipient))
            .expect("age enc");
    let mut trav_age = Vec::new();
    {
        let mut w = enc.wrap_output(&mut trav_age).unwrap();
        w.write_all(&trav_zst).unwrap();
        w.finish().unwrap();
    }
    let trav_sha = sha256_hex(&trav_age);
    let trav_p = td.path.join("traversal.age");
    fs::write(&trav_p, &trav_age).unwrap();
    let trav_exp = ExpectedArchive {
        session_id: "orca:adv-1",
        content_fingerprint: "fp-adv-1",
        expected_archive_sha256: &trav_sha,
        expected_archive_bytes: trav_age.len() as u64,
    };
    assert_eq!(
        verify_archive_file(&trav_p, trav_exp, &cred, &limits)
            .unwrap_err()
            .exit_code(),
        4
    );
}

#[test]
fn init_passphrase_sets_0600_refuses_overwrite_without_force_and_locks_force_rotation() {
    let td = common::TempTestDir::new("init-passphrase");
    let pp_path = td.path.join("keys/passphrase.local.txt");
    let r1 = init_passphrase(&pp_path, None, false).expect("init_passphrase template first");
    assert!(r1.is_template);
    assert!(r1.credential_id.is_none());
    assert!(!r1.overwritten);

    let mode = fs::metadata(&pp_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    let raw_before = fs::read_to_string(&pp_path).unwrap();
    assert!(raw_before.contains(PASSPHRASE_PLACEHOLDER));

    // Refuses overwrite without --force (exit 4)
    let err = init_passphrase(&pp_path, Some("my-secret"), false).unwrap_err();
    assert_eq!(err.exit_code(), 4);
    assert_eq!(fs::read_to_string(&pp_path).unwrap(), raw_before);

    // CLI init-passphrase --force must respect archive.lock (exit 3 when lock held)
    let cfg = common::make_test_config(&td.path, "local");
    let cfg_path = td.path.join("config.json");
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
    let pp_path2 = std::path::PathBuf::from(&cfg.passphrase_file);
    init_passphrase(&pp_path2, Some("initial-pass"), false).unwrap();

    let _lock = ExclusiveLock::try_acquire(&cfg.lock_file_path().unwrap()).expect("acquire lock");
    let args = vec![
        "init-passphrase".to_string(),
        "--config".to_string(),
        cfg_path.to_string_lossy().into_owned(),
        "--force".to_string(),
        "--json".to_string(),
    ];
    let cli_err = session_archive::cli::run_cli(&args).unwrap_err();
    assert_eq!(
        cli_err.exit_code(),
        3,
        "init-passphrase --force must be lock-protected"
    );
    drop(_lock);

    // Without lock held, --force template rewrite succeeds
    let out = session_archive::cli::run_cli(&args).expect("init-passphrase --force succeeds");
    assert!(out.contains("\"is_template\": true"));
    // Loading template placeholder must fail with exit 2
    let err_placeholder = load_passphrase(&pp_path2).unwrap_err();
    assert_eq!(err_placeholder.exit_code(), 2);
}

#[test]
fn f7_redacts_pgp_http_headers_auth_basic_is_idempotent_and_avoids_false_positives() {
    let pgp_complete = [
        "-----BEGIN ",
        "PGP PRIVATE KEY BLOCK-----\nVersion: GnuPG v2\n\nlQOYBGPtestarmordata123456\n=ABCD\n-----END ",
        "PGP PRIVATE KEY BLOCK-----",
    ]
    .concat();
    let pgp_trunc = [
        "-----BEGIN ",
        "PGP PRIVATE KEY BLOCK-----\nVersion: GnuPG v2\n\nlQOYBGPtruncarmordata12345\n=EFGH",
    ]
    .concat();
    let prose = "SAFE_TRAILING_TEXT_9988";
    let e2b = ["e2b_", "syntheticTokenValue123456"].concat();
    let xai = ["xai-", "syntheticXaiToken12345678"].concat();
    let basic_b64 = "dXNlcjpwYXNzMTIz";
    let input = format!(
        "{pgp_complete}\n{prose}\n{pgp_trunc}\n\n{prose}\n\
         Cookie: sid=12345678; ct0=abcdef123456; other=secret999\n\
         curl -H \"Cookie: a=1; b=2\" https://example.com\n\
         Authorization: Basic {basic_b64}\n\
         x-api-key: synthetic-header-val-999\n\
         tokens: {e2b} {xai}\n\
         notsecret: 12345678\n\
         pwd: abc\n\
         Basic configuration guide\n"
    );
    let (once, cnt1) = redact_text(&input);
    assert!(cnt1 >= 7, "expected >=7 redactions, got {cnt1}: {once}");
    assert!(!once.contains("lQOYBGPtestarmordata"));
    assert!(!once.contains("lQOYBGPtruncarmordata"));
    assert!(!once.contains("other=secret999"));
    assert!(!once.contains("a=1; b=2"));
    assert!(!once.contains(basic_b64));
    assert!(!once.contains("synthetic-header-val-999"));
    assert!(!once.contains(&e2b));
    assert!(!once.contains(&xai));
    // Trailing prose & non-secret false-positive guards must survive
    assert_eq!(once.matches(prose).count(), 2, "prose lost: {once}");
    assert!(
        once.contains("notsecret: 12345678"),
        "false positive on notsecret: {once}"
    );
    assert!(
        once.contains("pwd: abc"),
        "short pwd should survive: {once}"
    );
    assert!(
        once.contains("Basic configuration guide"),
        "false positive on Basic prose: {once}"
    );
    // Second pass MUST be strictly idempotent with 0 count and no `[REDACTED]]`
    let (twice, cnt2) = redact_text(&once);
    assert_eq!(cnt2, 0, "second pass must not re-redact: {twice}");
    assert_eq!(twice, once);
    assert!(!twice.contains("[REDACTED]]"));
}

#[test]
fn f2_config_min_entries_and_manifest_duplicate_rel_path_rejected() {
    let td = common::TempTestDir::new("f2-validate");
    let mut cfg = common::make_test_config(&td.path, "local");
    cfg.packaging.max_archive_entries = 1;
    let err = cfg.validate().unwrap_err();
    assert_eq!(err.exit_code(), 2, "max_archive_entries=1 must exit 2");

    // Duplicate rel_path inside manifest.included_files must exit 4
    let cfg_ok = common::make_test_config(&td.path, "local");
    let cred = common::setup_passphrase(&cfg_ok);
    let a_sha = sha256_hex(b"hello");
    let dup_manifest = json!({
        "schema_version": 1,
        "policy_version": 2,
        "session_id": "orca:dup-m",
        "source": "orca",
        "raw_id": "dup-m",
        "provider": "antigravity",
        "title": "Dup",
        "workspace": "/tmp",
        "workspace_path_known": true,
        "created_at_ms": 1_700_000_000_000i64,
        "updated_at_ms": 1_700_000_000_000i64,
        "content_fingerprint": "fp-dup-m",
        "completeness": "full",
        "redaction_count": 0,
        "included_files": [
            {"rel_path": "brain/a.txt", "bytes": 5, "sha256": a_sha, "redacted": true, "is_media": false},
            {"rel_path": "brain/a.txt", "bytes": 5, "sha256": a_sha, "redacted": true, "is_media": false}
        ],
        "excluded_reasons": []
    })
    .to_string()
    .into_bytes();
    let mut tar_buf = Vec::new();
    {
        let mut tb = tar::Builder::new(&mut tar_buf);
        for (name, data) in [
            ("manifest.json", dup_manifest),
            ("transcript.ndjson", Vec::new()),
            ("files/brain/a.txt", b"hello".to_vec()),
        ] {
            let mut hdr = tar::Header::new_gnu();
            hdr.set_size(data.len() as u64);
            hdr.set_mode(0o600);
            hdr.set_cksum();
            tb.append_data(&mut hdr, name, &data[..]).unwrap();
        }
        tb.finish().unwrap();
    }
    let mut zst_buf = Vec::new();
    {
        let mut enc = zstd::stream::write::Encoder::new(&mut zst_buf, 3).unwrap();
        enc.write_all(&tar_buf).unwrap();
        enc.finish().unwrap();
    }
    let enc =
        age::Encryptor::with_recipients(std::iter::once(cred.recipient() as &dyn age::Recipient))
            .expect("age enc");
    let mut age_buf = Vec::new();
    {
        let mut w = enc.wrap_output(&mut age_buf).unwrap();
        w.write_all(&zst_buf).unwrap();
        w.finish().unwrap();
    }
    let p = td.path.join("dup-manifest.age");
    fs::write(&p, &age_buf).unwrap();
    let exp = ExpectedArchive {
        session_id: "orca:dup-m",
        content_fingerprint: "fp-dup-m",
        expected_archive_sha256: &sha256_hex(&age_buf),
        expected_archive_bytes: age_buf.len() as u64,
    };
    let err = verify_archive_file(&p, exp, &cred, &PackagingConfig::default()).unwrap_err();
    assert_eq!(err.exit_code(), 4);
}

#[test]
fn f2a_f2b_subprocess_cwd_relative_out_forbidden_roots_and_parent_perm_preservation() {
    use std::process::Command;

    let td = common::TempTestDir::new("f2-subproc");
    let bin = env!("CARGO_BIN_EXE_session-archive");

    let cfg = common::make_test_config(&td.path, "local");
    let agy_uuid = "11111111-2222-3333-4444-555555555555";
    let conv_dir = cfg.agy_cli_dir_path().unwrap().join("brain").join(agy_uuid);
    fs::create_dir_all(conv_dir.join(".system_generated/logs")).unwrap();
    fs::write(
        conv_dir.join(".system_generated/logs/transcript_full.jsonl"),
        "{\"source\":\"MODEL\",\"status\":\"DONE\",\"created_at\":1700000000000,\"content\":\"ok\"}\n",
    )
    .unwrap();
    fs::create_dir_all(cfg.archive_dir_path().unwrap()).unwrap();
    fs::create_dir_all(cfg.local_archive_dir_path().unwrap()).unwrap();
    let cfg_path = td.path.join("cfg.json");
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

    // 1. Subprocess with 0o755 cwd: single-segment relative `--passphrase-file local_pp.txt` MUST succeed
    //    AND preserve existing cwd permissions 0o755 (never chmod parent to 0o700)!
    let user_cwd = td.path.join("user-cwd-755");
    fs::create_dir_all(&user_cwd).unwrap();
    fs::set_permissions(&user_cwd, fs::Permissions::from_mode(0o755)).unwrap();

    let st_pp = Command::new(bin)
        .current_dir(&user_cwd)
        .args([
            "init-passphrase",
            "--passphrase-file",
            "local_pp.txt",
            "--json",
        ])
        .status()
        .expect("run init-passphrase");
    assert!(st_pp.success());
    assert_eq!(
        fs::metadata(&user_cwd).unwrap().permissions().mode() & 0o777,
        0o755,
        "existing cwd parent permissions must remain 0o755"
    );
    assert_eq!(
        fs::metadata(user_cwd.join("local_pp.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // Init configured passphrase via --stdin + offline sync into local_archive_dir
    {
        use std::io::Write as _;
        use std::process::Stdio;
        let mut child = Command::new(bin)
            .args([
                "init-passphrase",
                "--config",
                cfg_path.to_str().unwrap(),
                "--stdin",
            ])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"subproc-pass\n")
            .unwrap();
        assert!(child.wait().unwrap().success());
    }
    assert!(
        Command::new(bin)
            .args(["sync", "--config", cfg_path.to_str().unwrap(), "--no-cloud"])
            .status()
            .unwrap()
            .success()
    );

    // 2. Relative `--out ./sub` when cwd is inside archive_dir OR local_archive_dir -> exit 4!
    for forbidden_cwd in [
        cfg.archive_dir_path().unwrap(),
        cfg.local_archive_dir_path().unwrap(),
    ] {
        let st = Command::new(bin)
            .current_dir(&forbidden_cwd)
            .args([
                "restore",
                agy_uuid,
                "--config",
                cfg_path.to_str().unwrap(),
                "--out",
                "./sub",
            ])
            .status()
            .unwrap();
        assert_eq!(
            st.code(),
            Some(4),
            "restore inside {} must fail with exit 4",
            forbidden_cwd.display()
        );
    }

    // 3. Restoring local archive with `--out` pointing into primary archive_dir -> exit 4!
    let st_cross = Command::new(bin)
        .args([
            "restore",
            agy_uuid,
            "--config",
            cfg_path.to_str().unwrap(),
            "--out",
            cfg.archive_dir_path()
                .unwrap()
                .join("escape")
                .to_str()
                .unwrap(),
        ])
        .status()
        .unwrap();
    assert_eq!(st_cross.code(), Some(4));

    // 4. Non-existent mid-segment followed by `..` traversal -> exit 4!
    let st_trav = Command::new(bin)
        .current_dir(&user_cwd)
        .args([
            "restore",
            agy_uuid,
            "--config",
            cfg_path.to_str().unwrap(),
            "--out",
            "missing_mid/../escaped",
        ])
        .status()
        .unwrap();
    assert_eq!(st_trav.code(), Some(4));

    // 5. Single-segment relative `--out restored_single` in 0o755 cwd -> succeeds, cwd stays 0o755, new dir is 0o700!
    let st_ok = Command::new(bin)
        .current_dir(&user_cwd)
        .args([
            "restore",
            agy_uuid,
            "--config",
            cfg_path.to_str().unwrap(),
            "--out",
            "restored_single",
        ])
        .status()
        .unwrap();
    assert!(st_ok.success());
    assert_eq!(
        fs::metadata(&user_cwd).unwrap().permissions().mode() & 0o777,
        0o755,
        "existing cwd permissions must stay 0o755 after single-segment restore"
    );
    assert_eq!(
        fs::metadata(user_cwd.join("restored_single"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
}

#[test]
fn r3_init_passphrase_subcommand_and_stdin_zero_echo() {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    let td = common::TempTestDir::new("r3-passphrase-cli");
    let bin = env!("CARGO_BIN_EXE_session-archive");
    let pp_path = td.path.join("passphrase.local.txt");

    // Without --stdin: writes placeholder template (0600)
    let out_tpl = Command::new(bin)
        .args([
            "init-passphrase",
            "--passphrase-file",
            pp_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("run init-passphrase template");
    assert!(
        out_tpl.status.success(),
        "init-passphrase must succeed: {}",
        String::from_utf8_lossy(&out_tpl.stderr)
    );
    let tpl_raw = fs::read_to_string(&pp_path).unwrap();
    assert!(tpl_raw.contains("REPLACE_WITH_YOUR_PASSPHRASE"));

    // Plaintext --passphrase flag must be rejected (exit 2)
    let st_bad = Command::new(bin)
        .args([
            "init-passphrase",
            "--passphrase-file",
            pp_path.to_str().unwrap(),
            "--passphrase",
            "abc",
        ])
        .status()
        .unwrap();
    assert_eq!(st_bad.code(), Some(2));

    // With --stdin --force: accepts ultra-short passphrase ("a") and NEVER echoes plaintext on stdout/stderr
    let mut child = Command::new(bin)
        .args([
            "init-passphrase",
            "--passphrase-file",
            pp_path.to_str().unwrap(),
            "--stdin",
            "--force",
            "--json",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn init-passphrase --stdin");
    child.stdin.as_mut().unwrap().write_all(b"a\n").unwrap();
    let res = child.wait_with_output().unwrap();
    assert!(
        res.status.success(),
        "init-passphrase --stdin failed: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let stdout = String::from_utf8_lossy(&res.stdout);
    assert!(stdout.contains("pp_v1:"));
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(parsed["is_template"], false);
    assert_eq!(parsed["overwritten"], true);
    assert_eq!(fs::read_to_string(&pp_path).unwrap(), "a\n");
    assert!(!stdout.contains("\"a\""));
}

#[test]
fn r3_passphrase_validation_short_secret_wrong_passphrase_and_doctor_mode_warn() {
    let td = common::TempTestDir::new("r3-pp-valid");
    let mut cfg = common::make_test_config(&td.path, "local");
    fs::create_dir_all(td.path.join("cfg")).unwrap();

    // 1. Validation matrix: empty, comments-only, placeholder, multi-line, >64KiB, symlink
    let empty_p = td.path.join("cfg/empty.txt");
    fs::write(&empty_p, "\n   \n# comment only\n").unwrap();
    assert_eq!(load_passphrase(&empty_p).unwrap_err().exit_code(), 2);

    let placeholder_p = td.path.join("cfg/placeholder.txt");
    fs::write(
        &placeholder_p,
        format!("# header\n{PASSPHRASE_PLACEHOLDER}\n"),
    )
    .unwrap();
    assert_eq!(load_passphrase(&placeholder_p).unwrap_err().exit_code(), 2);

    let multi_p = td.path.join("cfg/multi.txt");
    fs::write(&multi_p, "line1\nline2\n").unwrap();
    assert_eq!(load_passphrase(&multi_p).unwrap_err().exit_code(), 2);

    let huge_p = td.path.join("cfg/huge.txt");
    fs::write(&huge_p, "a".repeat(65 * 1024)).unwrap();
    assert_eq!(load_passphrase(&huge_p).unwrap_err().exit_code(), 2);

    let good_short = td.path.join("cfg/short.txt");
    // Comments, blank lines, CRLF, and an ultra-short 4-char passphrase with no complexity requirement
    fs::write(&good_short, "\r\n# my note\r\n\r\n1234\r\n# trailing\r\n").unwrap();
    fs::set_permissions(&good_short, fs::Permissions::from_mode(0o644)).unwrap();

    let sym_p = td.path.join("cfg/sym.txt");
    symlink(&good_short, &sym_p).unwrap();
    assert_eq!(load_passphrase(&sym_p).unwrap_err().exit_code(), 4);

    // 2. Permissive mode (0644) still loads cleanly with mode_warn=true, Debug hides plaintext
    let cred_short = load_passphrase(&good_short).expect("short passphrase with 0644 loads");
    assert!(cred_short.mode_warn);
    assert!(cred_short.credential_id.starts_with("pp_v1:"));
    let dbg = format!("{cred_short:?}");
    assert!(!dbg.contains("1234"), "Debug must never leak passphrase");

    // Doctor reports ok=true with gentle 0600 warning
    cfg.passphrase_file = good_short.to_string_lossy().into_owned();
    let doc = session_archive::pipeline::run_doctor(&cfg).expect("run_doctor");
    let pp_check = doc
        .checks
        .iter()
        .find(|c| c.name == "passphrase_file")
        .expect("passphrase_file doctor check");
    assert!(pp_check.ok);
    assert!(pp_check.detail.contains("warn"));
    assert!(pp_check.detail.contains("0600"));

    // 3. Encrypt with ultra-short passphrase, verify with same, reject wrong passphrase (exit 4)
    let meta = SessionMeta {
        session_id: "orca:short-pp".to_string(),
        source: SourceKind::Orca,
        raw_id: "short-pp".to_string(),
        provider: "antigravity".to_string(),
        title: "Short PP".to_string(),
        workspace: "/tmp".to_string(),
        workspace_path_known: true,
        created_at_ms: 1_700_000_000_000,
        updated_at_ms: 1_700_000_000_000,
        is_open_or_active: false,
        content_fingerprint: "fp-short".to_string(),
        completeness: Completeness::Full,
        redaction_count: 0,
        local_source_bytes: 5,
        source_snapshot: SourceSnapshot::default(),
    };
    let artifact = pack_session(
        PackInput {
            meta: &meta,
            chunks: &[],
            prepared_files: &[],
            excluded_reasons: &[],
            policy_version: POLICY_VERSION,
            packaging: &PackagingConfig::default(),
        },
        &cred_short,
        &td.path.join("staging"),
    )
    .expect("pack with short passphrase");
    let exp = ExpectedArchive {
        session_id: &meta.session_id,
        content_fingerprint: &meta.content_fingerprint,
        expected_archive_sha256: &artifact.archive_sha256,
        expected_archive_bytes: artifact.archive_bytes,
    };
    verify_archive_file(
        &artifact.staged_path,
        exp,
        &cred_short,
        &PackagingConfig::default(),
    )
    .expect("decrypt with same short passphrase");

    let wrong_p = td.path.join("cfg/wrong.txt");
    init_passphrase(&wrong_p, Some("9999"), false).unwrap();
    let cred_wrong = load_passphrase(&wrong_p).unwrap();
    assert_ne!(cred_wrong.credential_id, cred_short.credential_id);
    let err_wrong = verify_archive_file(
        &artifact.staged_path,
        exp,
        &cred_wrong,
        &PackagingConfig::default(),
    )
    .unwrap_err();
    assert_eq!(err_wrong.exit_code(), 4);
}

#[test]
fn r3_f3b_passphrase_redaction_short_spaces_escapes_idempotent_and_safe_names() {
    // 1. JSON structured redaction: exact `passphrase` key redacted (even 1-char & spaces), `passphrase_file` preserved
    let mut val = json!({
        "passphrase": "a",
        "passphrase_file": "/Users/test/.config/session-archive/passphrase.local.txt",
        "nested": {
            "passphrase": "correct horse battery",
            "notpassphrase": "keep-this-value"
        }
    });
    let cnt1 = redact_json_value(&mut val);
    assert_eq!(cnt1, 2);
    assert_eq!(val["passphrase"], "[REDACTED]");
    assert_eq!(
        val["passphrase_file"],
        "/Users/test/.config/session-archive/passphrase.local.txt"
    );
    assert_eq!(val["nested"]["passphrase"], "[REDACTED]");
    assert_eq!(val["nested"]["notpassphrase"], "keep-this-value");
    assert_eq!(
        redact_json_value(&mut val),
        0,
        "second JSON pass must be idempotent"
    );

    // 2. Text redaction: 1-char bare, 3-char quoted, spaces, escaped quotes, CLI inline --passphrase=x
    let text_in = concat!(
        "passphrase=a\n",
        "export passphrase=123\n",
        "passphrase: correct horse battery\n",
        "passphrase=\"123\"\n",
        "\"passphrase\": \"my \\\"secret\\\" words\"\n",
        "passphrase='it\\'s ok'\n",
        "run --passphrase=x and passphrase=123, foo=1\n",
        "passphrase_file=/tmp/pp.txt --passphrase-file /tmp/pp.txt notpassphrase=keep123456\n"
    );
    let (red1, rcnt1) = redact_text(text_in);
    assert!(
        rcnt1 >= 8,
        "expected >=8 passphrase redactions, got {rcnt1}:\n{red1}"
    );
    for leaked in [
        "passphrase=a",
        "correct horse battery",
        "my \\\"secret\\\" words",
        "it\\'s ok",
        "--passphrase=x",
        "passphrase=123",
    ] {
        assert!(!red1.contains(leaked), "must redact '{leaked}':\n{red1}");
    }
    assert!(red1.contains("passphrase_file=/tmp/pp.txt"));
    assert!(red1.contains("--passphrase-file /tmp/pp.txt"));
    assert!(red1.contains("notpassphrase=keep123456"));
    assert!(red1.contains(", foo=1"));

    // Idempotence: second redact_text pass MUST be identical with 0 new hits
    let (red2, rcnt2) = redact_text(&red1);
    assert_eq!(
        red2, red1,
        "second redact_text must be byte-for-byte identical"
    );
    assert_eq!(rcnt2, 0, "second redact_text must report 0 new hits");
}

#[test]
fn r3_f4_passphrase_bom_bare_cr_placeholder_spaces_and_64kib_exact_limit() {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    let td = common::TempTestDir::new("r3-f4-parse");
    let bin = env!("CARGO_BIN_EXE_session-archive");
    fs::create_dir_all(td.path.join("cfg")).unwrap();

    // 1. Valid forms: CRLF, BOM + comment, BOM + passphrase, leading/trailing spaces preserved with identical credential_id
    let f_bom_comment = td.path.join("cfg/bom-comment.txt");
    fs::write(&f_bom_comment, "\u{FEFF}# comment\r\nmy-pass\r\n").unwrap();
    let c_bc = load_passphrase(&f_bom_comment).expect("BOM + comment loads");

    let f_bom_direct = td.path.join("cfg/bom-direct.txt");
    let r_bd = init_passphrase(&f_bom_direct, Some("\u{FEFF}my-pass\n"), false)
        .expect("init_passphrase single BOM");
    let c_bd = load_passphrase(&f_bom_direct).expect("reload after single BOM init");
    assert_eq!(
        r_bd.credential_id.as_deref(),
        Some(c_bd.credential_id.as_str())
    );
    assert_eq!(c_bd.credential_id, c_bc.credential_id);

    let f_spaces = td.path.join("cfg/spaces.txt");
    let r_sp = init_passphrase(&f_spaces, Some("  my spaced pass  \r\n"), false)
        .expect("init_passphrase preserves real leading/trailing spaces");
    let c_sp = load_passphrase(&f_spaces).expect("reload spaced passphrase");
    assert_eq!(
        r_sp.credential_id.as_deref(),
        Some(c_sp.credential_id.as_str())
    );
    assert_ne!(c_sp.credential_id, c_bc.credential_id);

    // 2. Existing passphrase file must NOT be overwritten when any invalid input fails with exit 2
    let guarded = td.path.join("cfg/guarded.txt");
    init_passphrase(&guarded, Some("keep-original"), false).unwrap();
    let orig_bytes = fs::read(&guarded).unwrap();

    for bad_input in [
        "secret\r",
        "secret\r\r\n",
        "a\rb",
        "\u{FEFF}\u{FEFF}pass",
        "REPLACE_WITH_YOUR_PASSPHRASE  ",
    ] {
        // load_passphrase rejects file form with exit 2
        let bad_file = td.path.join("cfg/bad-case.txt");
        fs::write(&bad_file, bad_input).unwrap();
        assert_eq!(
            load_passphrase(&bad_file).unwrap_err().exit_code(),
            2,
            "load_passphrase must reject {bad_input:?} with exit 2"
        );
        // init_passphrase --force rejects with exit 2 and leaves guarded untouched
        assert_eq!(
            init_passphrase(&guarded, Some(bad_input), true)
                .unwrap_err()
                .exit_code(),
            2,
            "init_passphrase must reject {bad_input:?} with exit 2"
        );
        assert_eq!(fs::read(&guarded).unwrap(), orig_bytes);
    }

    // Comment line containing bare CR before `#` skip must also exit 2
    let bad_comment_cr = td.path.join("cfg/bad-comment-cr.txt");
    fs::write(&bad_comment_cr, "# comment\rbad\nmy-pass\n").unwrap();
    assert_eq!(load_passphrase(&bad_comment_cr).unwrap_err().exit_code(), 2);

    // 3. Exact 65536-byte no-newline stdin input -> would produce 65537 bytes -> exit 2, guarded file untouched!
    let mut child = Command::new(bin)
        .args([
            "init-passphrase",
            "--passphrase-file",
            guarded.to_str().unwrap(),
            "--stdin",
            "--force",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn init-passphrase 65536");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(&vec![b'a'; 65_536])
        .unwrap();
    let out_64k = child.wait_with_output().unwrap();
    assert_eq!(
        out_64k.status.code(),
        Some(2),
        "65536-byte no-newline stdin must exit 2, stderr={}",
        String::from_utf8_lossy(&out_64k.stderr)
    );
    assert_eq!(
        fs::read(&guarded).unwrap(),
        orig_bytes,
        "existing passphrase file must remain untouched on 64KiB overflow"
    );
}

#[test]
fn chx225_r2_f1_escaped_quotes_cli_flags_placeholder_concat_and_negatives() {
    let sk = synth_sk();

    // 1. Escaped quoted values & CLI long flags
    let positive_cases: Vec<(String, Vec<&str>, Option<&str>)> = vec![
        (
            r#"password = "MySecret\"Pass123""#.to_string(),
            vec!["MySecret", "Pass123"],
            Some(r#"password = "[REDACTED]""#),
        ),
        (
            r#"api_key = "SecretWithNewline\n""#.to_string(),
            vec!["SecretWithNewline"],
            Some(r#"api_key = "[REDACTED]""#),
        ),
        (
            r#"client_secret = 'it\'s_secret'"#.to_string(),
            vec!["s_secret"],
            Some("client_secret = '[REDACTED]'"),
        ),
        (
            r#"--api-key="MySecretKey12345""#.to_string(),
            vec!["MySecretKey12345"],
            Some(r#"--api-key="[REDACTED]""#),
        ),
        (
            "--password=MySecretPassword123".to_string(),
            vec!["MySecretPassword123"],
            Some("--password=[REDACTED]"),
        ),
        (
            r#"["cmd", "--client-secret=SuperSecret999"]"#.to_string(),
            vec!["SuperSecret999"],
            Some(r#"["cmd", "--client-secret=[REDACTED]"]"#),
        ),
        (
            "--api-key=FirstKey12345\n--password=SecondPass12345\n".to_string(),
            vec!["FirstKey12345", "SecondPass12345"],
            Some("--api-key=[REDACTED]\n--password=[REDACTED]\n"),
        ),
        // Bare value placeholder concatenation boundaries
        (
            "api_key=[REDACTED]suffix".to_string(),
            vec!["suffix"],
            Some("api_key=[REDACTED]"),
        ),
        (
            "api_key=abc[REDACTED]".to_string(),
            vec!["abc"],
            Some("api_key=[REDACTED]"),
        ),
        (
            "api_key=pre_[REDACTED]_suf".to_string(),
            vec!["pre_", "_suf"],
            Some("api_key=[REDACTED]"),
        ),
        (
            "[--api-key=MySecret12345]".to_string(),
            vec!["MySecret12345"],
            Some("[--api-key=[REDACTED]]"),
        ),
        (
            "[--api-key=abc[REDACTED]]".to_string(),
            vec!["abc"],
            Some("[--api-key=[REDACTED]]"),
        ),
        (
            format!("api_key=prefix.{sk}"),
            vec!["prefix.", &sk],
            Some("api_key=[REDACTED]"),
        ),
    ];

    for (raw, forbidden, expected_exact) in &positive_cases {
        let (out1, cnt1) = redact_text(raw);
        assert!(cnt1 > 0, "expected redaction on {raw:?}, got {out1:?}");
        if let Some(exp) = expected_exact {
            assert_eq!(out1, *exp, "unexpected output for {raw:?}");
        }
        for tok in forbidden {
            assert!(
                !out1.contains(tok),
                "leaked {tok:?} in {out1:?} (input={raw:?})"
            );
        }
        let (out2, cnt2) = redact_text(&out1);
        assert_eq!(cnt2, 0, "must be idempotent on {out1:?} -> {out2:?}");
        assert_eq!(out2, out1);
    }

    // Pure already-redacted placeholder must yield count == 0 and stay unchanged
    let (already, already_cnt) = redact_text("api_key=[REDACTED]");
    assert_eq!(already_cnt, 0);
    assert_eq!(already, "api_key=[REDACTED]");

    // 2. Negative anti-false-positive boundary: each input tested individually
    for safe in [
        "my-password=SuperSecret12345",
        "--my-password=SuperSecret12345",
        "my--password=SuperSecret12345",
        "---password=SuperSecret12345",
        "--password-file=/tmp/pw.txt",
        "notsecret: 12345678",
        "pwd: abc",
    ] {
        let (out, cnt) = redact_text(safe);
        assert_eq!(
            cnt, 0,
            "safe input must NOT be redacted: {safe:?} -> {out:?}"
        );
        assert_eq!(out, safe);
    }
}

#[test]
fn chx225_r2_f3_pack_session_detects_same_len_in_place_media_tamper() {
    use std::fs::OpenOptions;
    use std::os::unix::fs::MetadataExt;

    let td = common::TempTestDir::new("chx225-f3-pack-media");
    let cfg = common::make_test_config(&td.path, "local");
    let cred = common::setup_passphrase(&cfg);

    let media_path = td.path.join("shot.png");
    let orig_bytes: Vec<u8> = vec![
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4, 5, 6, 7, 8,
    ];
    fs::write(&media_path, &orig_bytes).unwrap();
    let meta_before = fs::symlink_metadata(&media_path).unwrap();
    let orig_sha = sha256_hex(&orig_bytes);

    let files_stat = vec![SourceFileStat {
        rel_path: "brain/conv1/.user_uploaded/shot.png".to_string(),
        size: orig_bytes.len() as u64,
        mtime_ns: 1_700_000_000_000_000_000,
        raw_sha256: orig_sha.clone(),
    }];
    let fp =
        compute_content_fingerprint(POLICY_VERSION, 1_700_000_000_000, 1, 1, true, &files_stat);
    let meta = SessionMeta {
        session_id: "orca:f3-media-tamper".to_string(),
        source: SourceKind::Orca,
        raw_id: "f3-media-tamper".to_string(),
        provider: "antigravity".to_string(),
        title: "F3 Media Tamper".to_string(),
        workspace: "/tmp/ws".to_string(),
        workspace_path_known: true,
        created_at_ms: 1_700_000_000_000,
        updated_at_ms: 1_700_000_000_000,
        is_open_or_active: false,
        content_fingerprint: fp,
        completeness: Completeness::Full,
        redaction_count: 0,
        local_source_bytes: orig_bytes.len() as u64,
        source_snapshot: SourceSnapshot {
            source_dir_exists: true,
            tree_unprunable: false,
            max_tree_mtime_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_000_000,
            journal_row_count: 1,
            journal_max_seq: 1,
            agy_tail_settled: false,
            files: files_stat,
            excluded_entries: Vec::new(),
        },
    };
    let prepared = vec![PreparedFile {
        rel_path: "brain/conv1/.user_uploaded/shot.png".to_string(),
        bytes: orig_bytes.len() as u64,
        sha256: orig_sha,
        redacted: false,
        is_media: true,
        is_resume_state: false,
        content: PreparedContent::MediaFile {
            path: media_path.clone(),
            size: orig_bytes.len() as u64,
            dev: meta_before.dev(),
            ino: meta_before.ino(),
        },
    }];

    // In-place overwrite keeping EXACT same inode and byte length, different bytes!
    let mut tampered = orig_bytes.clone();
    tampered[15] ^= 0xFF;
    let mut fh = OpenOptions::new().write(true).open(&media_path).unwrap();
    fh.write_all(&tampered).unwrap();
    fh.sync_all().unwrap();
    drop(fh);
    let meta_after = fs::symlink_metadata(&media_path).unwrap();
    assert_eq!(meta_before.dev(), meta_after.dev());
    assert_eq!(meta_before.ino(), meta_after.ino());
    assert_eq!(meta_before.len(), meta_after.len());

    let staging_dir = cfg.staging_dir_path().unwrap();
    let err = pack_session(
        PackInput {
            meta: &meta,
            chunks: &[SessionChunk {
                seq: 0,
                kind: "message".to_string(),
                role: "assistant".to_string(),
                created_at_ms: 1_700_000_000_000,
                text: "ok".to_string(),
            }],
            prepared_files: &prepared,
            excluded_reasons: &[],
            policy_version: POLICY_VERSION,
            packaging: &PackagingConfig::default(),
        },
        &cred,
        &staging_dir,
    )
    .expect_err("same-len in-place media tamper must fail pack_session with IntegrityViolation");
    assert_eq!(err.exit_code(), 4);
    assert_eq!(err.kind_str(), "integrity_violation");
    let remaining: Vec<_> = fs::read_dir(&staging_dir)
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    assert!(
        remaining.is_empty(),
        "staging_dir must have zero leftover tmp files after pack failure: {remaining:?}"
    );
}
