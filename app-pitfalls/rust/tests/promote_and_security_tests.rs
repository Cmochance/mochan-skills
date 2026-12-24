use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use app_pitfalls::cli;
use app_pitfalls::config::ResolvedPaths;
use app_pitfalls::model::{PitfallEntry, render_llms_txt, serialize_index_pretty};
use app_pitfalls::store::{
    LOCK_FILE_NAME, MAX_BUILTIN_INDEX_BYTES, MAX_OVERLAY_BYTES, PromoteOptions, RenameOps,
    StdRenameOps, append_local_entry_with_limits, load_index_file, promote_local_entry_with_ops,
};

static TMP_SEQ: AtomicUsize = AtomicUsize::new(0);

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "app-pitfalls-promote-{label}-{}-{nanos}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    }
    dir
}

fn sample_entry(id: &str) -> PitfallEntry {
    PitfallEntry {
        id: id.to_string(),
        title: format!("Sample pitfall {id}"),
        summary: format!("Concise summary for {id} background invocation issue"),
        apps: vec![
            "Gemini.app".to_string(),
            "com.google.GeminiMacOS".to_string(),
        ],
        tools: vec!["orca computer".to_string()],
        symptoms: vec!["window list returns empty".to_string()],
        error_signatures: vec![format!("ERR_{}", id.to_uppercase().replace('-', "_"))],
        keywords: vec!["background".to_string(), id.to_string()],
        root_cause: "Target app state machine hides window without restoring".to_string(),
        diagnosis: vec!["Run app-pitfalls doctor --json".to_string()],
        fix_sop: vec!["Use background-safe restore command".to_string()],
        avoid: vec!["Never call activate".to_string()],
        verified_on: "2026-12-24".to_string(),
        source_issue: Some("CHX-174".to_string()),
        in_l0: true,
    }
}

fn setup_fake_checkout(base: &Path, git_as_file: bool, entries: &[PitfallEntry]) -> PathBuf {
    let repo = base.join(if git_as_file {
        "worktree-checkout"
    } else {
        "main-checkout"
    });
    fs::create_dir_all(repo.join("manifests")).expect("manifests");
    fs::create_dir_all(repo.join("app-pitfalls/rust")).expect("rust");
    fs::create_dir_all(repo.join("app-pitfalls/resources")).expect("resources");
    if git_as_file {
        fs::write(repo.join(".git"), "gitdir: /tmp/fake-gitdir\n").expect(".git file");
    } else {
        fs::create_dir_all(repo.join(".git")).expect(".git dir");
    }
    fs::write(repo.join("manifests/modules.json"), "{}\n").expect("modules.json");
    fs::write(
        repo.join("app-pitfalls/SKILL.md"),
        "---\nname: app-pitfalls\ndescription: test\n---\n",
    )
    .expect("SKILL.md");
    fs::write(
        repo.join("app-pitfalls/rust/Cargo.toml"),
        "[package]\nname = \"app-pitfalls\"\nversion = \"0.1.0\"\n",
    )
    .expect("Cargo.toml");
    let idx = serialize_index_pretty(entries).expect("serialize builtin");
    let llms = render_llms_txt(entries).expect("render llms");
    fs::write(repo.join("app-pitfalls/resources/index.json"), idx).expect("index.json");
    fs::write(repo.join("app-pitfalls/resources/llms.txt"), llms).expect("llms.txt");
    repo
}

fn paths_for(builtin_root: PathBuf, local_dir: PathBuf) -> ResolvedPaths {
    ResolvedPaths {
        builtin_root,
        builtin_source: "--root".to_string(),
        local_dir,
        local_source: "--local-dir".to_string(),
        config_path: None,
        skill_dir: None,
        skill_dir_source: None,
    }
}

#[cfg(unix)]
#[test]
fn symlinks_and_insecure_unix_local_dir_rejected_without_lock_side_effects() {
    use app_pitfalls::config::parse_config_file;
    use app_pitfalls::store::load_store_snapshot;
    use std::os::unix::fs::{PermissionsExt, symlink};

    let tmp = make_temp_dir("symlink-perms");
    let target = tmp.join("real-file.json");
    fs::write(&target, "{\"builtin_root\": null, \"local_dir\": null}\n").expect("write target");

    // 1. Symlink config.local.json rejected
    let cfg_link = tmp.join("config.local.json");
    symlink(&target, &cfg_link).expect("symlink config");
    assert!(
        parse_config_file(&cfg_link)
            .expect_err("symlink config")
            .contains("symlink_rejected")
    );

    // 2. Symlink overlay.json rejected on read, add, and promote
    let repo = setup_fake_checkout(&tmp, false, &[sample_entry("seed-a")]);
    let local_dir = tmp.join("local-sym");
    fs::create_dir_all(&local_dir).expect("local_dir");
    fs::set_permissions(&local_dir, fs::Permissions::from_mode(0o700)).expect("0700");
    let real_ov = tmp.join("real-overlay.json");
    fs::write(
        &real_ov,
        serialize_index_pretty(&[sample_entry("sym-id")]).expect("ser"),
    )
    .expect("write real ov");
    symlink(&real_ov, local_dir.join("overlay.json")).expect("symlink overlay");

    let paths = paths_for(repo.join("app-pitfalls/resources"), local_dir);
    assert!(
        load_store_snapshot(&paths)
            .expect_err("symlink overlay read")
            .contains("symlink_rejected")
    );
    assert!(
        append_local_entry_with_limits(
            &paths,
            sample_entry("new-id"),
            false,
            MAX_OVERLAY_BYTES,
            5,
            Duration::from_millis(10),
        )
        .expect_err("symlink overlay add")
        .contains("symlink_rejected")
    );
    assert!(
        promote_local_entry_with_ops(
            &paths,
            &PromoteOptions {
                repo_root: &repo,
                id: "sym-id",
                in_l0_override: None,
                prune_local: false,
                dry_run: true,
                max_builtin_bytes: MAX_BUILTIN_INDEX_BYTES,
                max_overlay_bytes: MAX_OVERLAY_BYTES,
                lock_attempts: 5,
                lock_retry_delay: Duration::from_millis(10),
            },
            &StdRenameOps,
        )
        .expect_err("symlink overlay dry-run promote")
        .contains("symlink_rejected")
    );

    // 3. Symlink resources/index.json and resources/llms.txt in target repo rejected
    let good_local = tmp.join("good-local");
    let good_paths = paths_for(repo.join("app-pitfalls/resources"), good_local.clone());
    append_local_entry_with_limits(
        &good_paths,
        sample_entry("clean-a"),
        false,
        MAX_OVERLAY_BYTES,
        5,
        Duration::from_millis(10),
    )
    .expect("add clean-a");

    let repo_sym_idx = setup_fake_checkout(&tmp.join("r1"), false, &[sample_entry("seed-a")]);
    let orig_idx = tmp.join("orig-idx.json");
    fs::rename(
        repo_sym_idx.join("app-pitfalls/resources/index.json"),
        &orig_idx,
    )
    .expect("mv");
    symlink(
        &orig_idx,
        repo_sym_idx.join("app-pitfalls/resources/index.json"),
    )
    .expect("sym idx");
    assert!(
        promote_local_entry_with_ops(
            &good_paths,
            &PromoteOptions {
                repo_root: &repo_sym_idx,
                id: "clean-a",
                in_l0_override: None,
                prune_local: false,
                dry_run: false,
                max_builtin_bytes: MAX_BUILTIN_INDEX_BYTES,
                max_overlay_bytes: MAX_OVERLAY_BYTES,
                lock_attempts: 5,
                lock_retry_delay: Duration::from_millis(10),
            },
            &StdRenameOps,
        )
        .expect_err("symlink index.json")
        .contains("symlink_rejected")
    );

    let repo_sym_llms = setup_fake_checkout(&tmp.join("r2"), false, &[sample_entry("seed-a")]);
    let orig_llms = tmp.join("orig-llms.txt");
    fs::rename(
        repo_sym_llms.join("app-pitfalls/resources/llms.txt"),
        &orig_llms,
    )
    .expect("mv");
    symlink(
        &orig_llms,
        repo_sym_llms.join("app-pitfalls/resources/llms.txt"),
    )
    .expect("sym llms");
    assert!(
        promote_local_entry_with_ops(
            &good_paths,
            &PromoteOptions {
                repo_root: &repo_sym_llms,
                id: "clean-a",
                in_l0_override: None,
                prune_local: false,
                dry_run: false,
                max_builtin_bytes: MAX_BUILTIN_INDEX_BYTES,
                max_overlay_bytes: MAX_OVERLAY_BYTES,
                lock_attempts: 5,
                lock_retry_delay: Duration::from_millis(10),
            },
            &StdRenameOps,
        )
        .expect_err("symlink llms.txt")
        .contains("symlink_rejected")
    );

    // 4. Group-writable local_dir (0o775) rejected across all ops with zero lock files created
    let repo_clean = setup_fake_checkout(&tmp.join("r3"), false, &[sample_entry("seed-a")]);
    let before_repo_idx =
        fs::read(repo_clean.join("app-pitfalls/resources/index.json")).expect("r");
    let before_ov = fs::read(good_local.join("overlay.json")).expect("ov");
    fs::set_permissions(&good_local, fs::Permissions::from_mode(0o775)).expect("chmod 0775");

    assert!(
        load_store_snapshot(&good_paths)
            .expect_err("0775 readonly")
            .contains("insecure_local_dir")
    );
    assert!(
        append_local_entry_with_limits(
            &good_paths,
            sample_entry("other-id"),
            false,
            MAX_OVERLAY_BYTES,
            5,
            Duration::from_millis(10),
        )
        .expect_err("0775 add")
        .contains("insecure_local_dir")
    );
    for dry_run in [true, false] {
        let err = promote_local_entry_with_ops(
            &good_paths,
            &PromoteOptions {
                repo_root: &repo_clean,
                id: "clean-a",
                in_l0_override: None,
                prune_local: true,
                dry_run,
                max_builtin_bytes: MAX_BUILTIN_INDEX_BYTES,
                max_overlay_bytes: MAX_OVERLAY_BYTES,
                lock_attempts: 5,
                lock_retry_delay: Duration::from_millis(10),
            },
            &StdRenameOps,
        )
        .expect_err("0775 promote must fail");
        assert!(err.contains("insecure_local_dir"), "got: {err}");
    }
    assert_eq!(
        fs::read(repo_clean.join("app-pitfalls/resources/index.json")).expect("r after"),
        before_repo_idx
    );
    assert_eq!(
        fs::read(good_local.join("overlay.json")).expect("ov after"),
        before_ov
    );
    assert!(!good_local.join(LOCK_FILE_NAME).exists());
    assert!(
        !repo_clean
            .join("app-pitfalls/resources")
            .join(LOCK_FILE_NAME)
            .exists()
    );

    fs::set_permissions(&good_local, fs::Permissions::from_mode(0o700)).expect("restore 0700");
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn private_local_record_does_not_block_clean_promote_and_in_l0_override_applies() {
    let tmp = make_temp_dir("private-isolation");
    let repo = setup_fake_checkout(&tmp, false, &[sample_entry("seed-one")]);
    let local_dir = tmp.join("local");
    let paths = paths_for(repo.join("app-pitfalls/resources"), local_dir.clone());

    let mut private_mac = sample_entry("private-note");
    private_mac.diagnosis = vec![format!("Inspect {}Users/alice/demo/debug.log locally", "/")];
    let mut private_win = sample_entry("private-win");
    private_win.diagnosis = vec![format!("Inspect {}USERS/bob/demo/debug.log locally", "d:/")];
    let clean = sample_entry("clean-tip");

    for e in [private_mac, private_win, clean] {
        append_local_entry_with_limits(
            &paths,
            e,
            false,
            MAX_OVERLAY_BYTES,
            5,
            Duration::from_millis(10),
        )
        .expect("add local entry");
    }

    let before_idx = fs::read(repo.join("app-pitfalls/resources/index.json")).expect("idx");
    for pid in ["private-note", "private-win"] {
        for dry_run in [true, false] {
            let err = promote_local_entry_with_ops(
                &paths,
                &PromoteOptions {
                    repo_root: &repo,
                    id: pid,
                    in_l0_override: None,
                    prune_local: false,
                    dry_run,
                    max_builtin_bytes: MAX_BUILTIN_INDEX_BYTES,
                    max_overlay_bytes: MAX_OVERLAY_BYTES,
                    lock_attempts: 5,
                    lock_retry_delay: Duration::from_millis(10),
                },
                &StdRenameOps,
            )
            .expect_err("private record must not promote");
            assert!(err.contains("personal_path_detected"), "got: {err}");
        }
    }
    assert_eq!(
        fs::read(repo.join("app-pitfalls/resources/index.json")).expect("idx unchanged"),
        before_idx
    );

    let preview = promote_local_entry_with_ops(
        &paths,
        &PromoteOptions {
            repo_root: &repo,
            id: "clean-tip",
            in_l0_override: Some(false),
            prune_local: true,
            dry_run: true,
            max_builtin_bytes: MAX_BUILTIN_INDEX_BYTES,
            max_overlay_bytes: MAX_OVERLAY_BYTES,
            lock_attempts: 5,
            lock_retry_delay: Duration::from_millis(10),
        },
        &StdRenameOps,
    )
    .expect("dry-run clean-tip");
    assert!(preview.dry_run);
    assert!(!preview.in_l0);
    assert!(!local_dir.join(LOCK_FILE_NAME).exists());

    let done = promote_local_entry_with_ops(
        &paths,
        &PromoteOptions {
            repo_root: &repo,
            id: "clean-tip",
            in_l0_override: Some(false),
            prune_local: true,
            dry_run: false,
            max_builtin_bytes: MAX_BUILTIN_INDEX_BYTES,
            max_overlay_bytes: MAX_OVERLAY_BYTES,
            lock_attempts: 5,
            lock_retry_delay: Duration::from_millis(10),
        },
        &StdRenameOps,
    )
    .expect("formal promote clean-tip");
    assert!(!done.dry_run);
    assert!(!done.in_l0);
    assert!(done.pruned_local);

    let updated_builtin = load_index_file(
        &repo.join("app-pitfalls/resources/index.json"),
        MAX_BUILTIN_INDEX_BYTES,
        true,
    )
    .expect("reload builtin");
    let promoted = updated_builtin
        .iter()
        .find(|e| e.id == "clean-tip")
        .expect("clean-tip in builtin");
    assert!(!promoted.in_l0);

    let llms = fs::read_to_string(repo.join("app-pitfalls/resources/llms.txt")).expect("llms");
    assert!(!llms.contains("clean-tip"));

    let remaining_local =
        load_index_file(&local_dir.join("overlay.json"), MAX_OVERLAY_BYTES, false)
            .expect("reload local");
    assert!(remaining_local.iter().any(|e| e.id == "private-note"));
    assert!(remaining_local.iter().any(|e| e.id == "private-win"));
    assert!(!remaining_local.iter().any(|e| e.id == "clean-tip"));

    let _ = fs::remove_dir_all(&tmp);
}

struct FailSecondRename {
    calls: AtomicUsize,
}

impl RenameOps for FailSecondRename {
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        if n == 1 {
            return Err(std::io::Error::other("injected llms rename failure"));
        }
        fs::rename(from, to)
    }
}

#[test]
fn checkout_validation_concurrent_locks_and_partial_promote_recovery() {
    let tmp = make_temp_dir("locks-and-recovery");
    let local_dir = tmp.join("local");

    let (code, _out, err) = cli::execute(&[
        "promote".to_string(),
        "some-id".to_string(),
        "--local-dir".to_string(),
        local_dir.display().to_string(),
    ]);
    assert_eq!(code, 2);
    assert!(err.contains("repo_root_required"), "stderr: {err}");

    let npm_pkg = tmp.join("mock-npm-pkg");
    fs::create_dir_all(npm_pkg.join("manifests")).expect("m");
    fs::create_dir_all(npm_pkg.join("app-pitfalls/resources")).expect("r");
    fs::write(npm_pkg.join("manifests/modules.json"), "{}\n").expect("m");
    fs::write(
        npm_pkg.join("app-pitfalls/SKILL.md"),
        "---\nname: app-pitfalls\ndescription: x\n---\n",
    )
    .expect("s");
    fs::write(
        npm_pkg.join("app-pitfalls/resources/index.json"),
        serialize_index_pretty(&[sample_entry("seed-one")]).expect("ser"),
    )
    .expect("i");
    let before_npm_idx = fs::read(npm_pkg.join("app-pitfalls/resources/index.json")).expect("r");

    let wt_repo = setup_fake_checkout(&tmp, true, &[sample_entry("seed-one")]);
    let paths = paths_for(wt_repo.join("app-pitfalls/resources"), local_dir.clone());
    append_local_entry_with_limits(
        &paths,
        sample_entry("wt-entry"),
        false,
        MAX_OVERLAY_BYTES,
        5,
        Duration::from_millis(10),
    )
    .expect("add wt-entry");

    let npm_err = promote_local_entry_with_ops(
        &paths,
        &PromoteOptions {
            repo_root: &npm_pkg,
            id: "wt-entry",
            in_l0_override: None,
            prune_local: false,
            dry_run: false,
            max_builtin_bytes: MAX_BUILTIN_INDEX_BYTES,
            max_overlay_bytes: MAX_OVERLAY_BYTES,
            lock_attempts: 5,
            lock_retry_delay: Duration::from_millis(10),
        },
        &StdRenameOps,
    )
    .expect_err("mock npm pkg must be rejected");
    assert!(npm_err.contains("invalid_repo_checkout"), "got: {npm_err}");
    assert_eq!(
        fs::read(npm_pkg.join("app-pitfalls/resources/index.json")).expect("after"),
        before_npm_idx
    );

    let shared_paths = Arc::new(paths.clone());
    let p1 = Arc::clone(&shared_paths);
    let p2 = Arc::clone(&shared_paths);
    let t1 = thread::spawn(move || {
        append_local_entry_with_limits(
            &p1,
            sample_entry("concurrent-one"),
            false,
            MAX_OVERLAY_BYTES,
            40,
            Duration::from_millis(15),
        )
    });
    let t2 = thread::spawn(move || {
        append_local_entry_with_limits(
            &p2,
            sample_entry("concurrent-two"),
            false,
            MAX_OVERLAY_BYTES,
            40,
            Duration::from_millis(15),
        )
    });
    t1.join().expect("t1").expect("add 1");
    t2.join().expect("t2").expect("add 2");
    let local_after =
        load_index_file(&local_dir.join("overlay.json"), MAX_OVERLAY_BYTES, false).expect("ov");
    assert!(local_after.iter().any(|e| e.id == "concurrent-one"));
    assert!(local_after.iter().any(|e| e.id == "concurrent-two"));

    fs::write(local_dir.join(LOCK_FILE_NAME), "999999\n").expect("place lock");
    let busy = append_local_entry_with_limits(
        &paths,
        sample_entry("blocked-entry"),
        false,
        MAX_OVERLAY_BYTES,
        2,
        Duration::from_millis(5),
    )
    .expect_err("held lock must fail");
    assert!(busy.contains("store_busy"), "got: {busy}");
    fs::remove_file(local_dir.join(LOCK_FILE_NAME)).expect("clear lock");

    let faulty = FailSecondRename {
        calls: AtomicUsize::new(0),
    };
    let partial_err = promote_local_entry_with_ops(
        &paths,
        &PromoteOptions {
            repo_root: &wt_repo,
            id: "wt-entry",
            in_l0_override: None,
            prune_local: true,
            dry_run: false,
            max_builtin_bytes: MAX_BUILTIN_INDEX_BYTES,
            max_overlay_bytes: MAX_OVERLAY_BYTES,
            lock_attempts: 5,
            lock_retry_delay: Duration::from_millis(10),
        },
        &faulty,
    )
    .expect_err("2nd rename failure must report partial error");
    assert!(
        partial_err.contains("promote_partial_llms_sync_failed"),
        "got: {partial_err}"
    );
    let still_local =
        load_index_file(&local_dir.join("overlay.json"), MAX_OVERLAY_BYTES, false).expect("ov");
    assert!(still_local.iter().any(|e| e.id == "wt-entry"));

    let recovered = promote_local_entry_with_ops(
        &paths,
        &PromoteOptions {
            repo_root: &wt_repo,
            id: "wt-entry",
            in_l0_override: None,
            prune_local: true,
            dry_run: false,
            max_builtin_bytes: MAX_BUILTIN_INDEX_BYTES,
            max_overlay_bytes: MAX_OVERLAY_BYTES,
            lock_attempts: 5,
            lock_retry_delay: Duration::from_millis(10),
        },
        &StdRenameOps,
    )
    .expect("idempotent retry succeeds");
    assert!(recovered.pruned_local);
    let final_llms =
        fs::read_to_string(wt_repo.join("app-pitfalls/resources/llms.txt")).expect("llms");
    assert!(final_llms.contains("wt-entry"));
    let final_local =
        load_index_file(&local_dir.join("overlay.json"), MAX_OVERLAY_BYTES, false).expect("ov");
    assert!(!final_local.iter().any(|e| e.id == "wt-entry"));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn status_strictly_validates_llms_txt_missing_symlink_and_line_budget() {
    let tmp = make_temp_dir("status-llms");
    let local_dir = tmp.join("local");

    // 1. Missing llms.txt -> exit 1
    let res_missing = tmp.join("res-missing");
    fs::create_dir_all(&res_missing).expect("dir");
    fs::write(
        res_missing.join("index.json"),
        serialize_index_pretty(&[sample_entry("seed-one")]).expect("ser"),
    )
    .expect("index");
    let (code, _out, err) = cli::execute(&[
        "status".to_string(),
        "--root".to_string(),
        res_missing.display().to_string(),
        "--local-dir".to_string(),
        local_dir.display().to_string(),
    ]);
    assert_eq!(code, 1, "missing llms.txt must fail status, err={err}");

    // 2. Over-budget 81-line llms.txt -> exit 1 with llms_line_budget_violation
    let res_long = tmp.join("res-long");
    fs::create_dir_all(&res_long).expect("dir");
    fs::write(
        res_long.join("index.json"),
        serialize_index_pretty(&[sample_entry("seed-one")]).expect("ser"),
    )
    .expect("index");
    let long_llms = (0..81)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(res_long.join("llms.txt"), format!("{long_llms}\n")).expect("long llms");
    let (code, _out, err) = cli::execute(&[
        "status".to_string(),
        "--root".to_string(),
        res_long.display().to_string(),
        "--local-dir".to_string(),
        local_dir.display().to_string(),
    ]);
    assert_eq!(code, 1, "81-line llms.txt must fail status");
    assert!(err.contains("llms_line_budget_violation"), "stderr={err}");

    // 3. Symlink llms.txt -> exit 1 with symlink_rejected
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let res_sym = tmp.join("res-sym");
        fs::create_dir_all(&res_sym).expect("dir");
        fs::write(
            res_sym.join("index.json"),
            serialize_index_pretty(&[sample_entry("seed-one")]).expect("ser"),
        )
        .expect("index");
        let real_llms = tmp.join("real-llms.txt");
        fs::write(&real_llms, "# valid\n").expect("real llms");
        symlink(&real_llms, res_sym.join("llms.txt")).expect("symlink");
        let (code, _out, err) = cli::execute(&[
            "status".to_string(),
            "--root".to_string(),
            res_sym.display().to_string(),
            "--local-dir".to_string(),
            local_dir.display().to_string(),
        ]);
        assert_eq!(code, 1, "symlink llms.txt must fail status");
        assert!(err.contains("symlink_rejected"), "stderr={err}");
    }

    let _ = fs::remove_dir_all(&tmp);
}
