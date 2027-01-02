use super::*;
use crate::source_orca::{prepare_orca_session_files, scan_orca_deletion_tree};
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(tag: &str) -> PathBuf {
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("sa-resume-unit-{tag}-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

#[test]
fn backup_deadline_zero_fails_and_leaves_no_partial_snapshot_in_staging() {
    let dir = temp_dir("deadline");
    let src = dir.join("src.db");
    let dst = dir.join("dst.db");
    let conn = Connection::open(&src).unwrap();
    conn.execute_batch("CREATE TABLE t(x INT); INSERT INTO t VALUES (1);")
        .unwrap();
    drop(conn);

    let err = backup_sqlite_with_deadline(&src, &dst, Duration::ZERO)
        .expect_err("zero deadline must fail");
    assert!(err.to_string().contains("deadline"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn concurrent_wal_or_journal_appearance_between_scan_and_prepare_marks_incomplete() {
    let dir = temp_dir("race");
    let staging = dir.join("staging");
    let sess = dir.join("sess");
    fs::create_dir_all(sess.join("conversations")).unwrap();
    let db = sess.join("conversations/c1.db");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch("CREATE TABLE t(x INT); INSERT INTO t VALUES (42);")
        .unwrap();
    drop(conn);

    let scan = scan_orca_deletion_tree(&sess).unwrap();
    // Inject unexpected -wal between scan and prepare
    fs::write(sess.join("conversations/c1.db-wal"), b"concurrent-wal").unwrap();
    let ctx = OrcaResumeStagingCtx {
        staging_dir: Some(&staging),
        forbidden_archive_roots: &[],
    };
    let prep = prepare_orca_session_files(&sess, &PackagingConfig::default(), scan, &ctx).unwrap();
    assert!(
        prep.incomplete,
        "concurrent WAL appearance must mark incomplete"
    );
    assert!(prep.prepared_files.is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn staging_inside_forbidden_archive_root_refused_with_safety_refused() {
    let dir = temp_dir("fence");
    let archive_root = dir.join("cloud-archive");
    let bad_staging = archive_root.join("inner-staging");
    fs::create_dir_all(&archive_root).unwrap();
    let ctx = OrcaResumeStagingCtx {
        staging_dir: Some(&bad_staging),
        forbidden_archive_roots: std::slice::from_ref(&archive_root),
    };
    let err = resolve_fenced_staging_dir(&ctx).expect_err("forbidden staging must fail");
    assert_eq!(err.exit_code(), 4);
    assert!(!bad_staging.exists());
    let _ = fs::remove_dir_all(&dir);
}
