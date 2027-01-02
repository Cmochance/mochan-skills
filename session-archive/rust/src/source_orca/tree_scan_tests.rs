use std::ffi::CString;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn set_mtime_secs(path: &Path, secs: i64) {
    let c = CString::new(path.to_string_lossy().as_bytes()).expect("cstr path");
    let times = [
        libc::timespec {
            tv_sec: secs,
            tv_nsec: 0,
        },
        libc::timespec {
            tv_sec: secs,
            tv_nsec: 0,
        },
    ];
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), 0) };
    assert_eq!(rc, 0, "utimensat failed for {}", path.display());
}

#[test]
fn prepare_brain_files_rejects_full_when_original_mutates_after_scan() {
    let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sa-tree-scan-race-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let logs = dir.join("brain/c1/.system_generated/logs");
    let chunks = logs.join("chunks/transcript_full");
    fs::create_dir_all(&chunks).unwrap();
    let orig = b"{\"source\":\"MODEL\",\"status\":\"DONE\",\"content\":\"v1\"}\n";
    fs::write(logs.join("transcript_full.jsonl"), orig).unwrap();
    fs::write(chunks.join("00000000.jsonl"), orig).unwrap();

    let scan = scan_orca_deletion_tree(&dir).unwrap();
    assert_eq!(scan.redundant_chunk_count, 1);

    // Mutate original between scan and prepare_brain_files (both same-len & diff-len)
    fs::write(
        logs.join("transcript_full.jsonl"),
        b"{\"source\":\"MODEL\",\"status\":\"DONE\",\"content\":\"v2\"}\n",
    )
    .unwrap();
    let prep = prepare_brain_files(&dir, "brain", &PackagingConfig::default(), scan).unwrap();
    assert!(
        prep.incomplete,
        "mutation between scan and prepare must force incomplete=true"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn prepare_brain_files_rejects_full_when_media_mtime_changes_with_same_size() {
    let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sa-tree-media-race-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let uploaded = dir.join("brain/c1/.user_uploaded");
    fs::create_dir_all(&uploaded).unwrap();
    let media_path = uploaded.join("shot.png");
    let orig = vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4, 5, 6, 7, 8];
    fs::write(&media_path, &orig).unwrap();
    set_mtime_secs(&media_path, 1_700_000_000);

    let scan = scan_orca_deletion_tree(&dir).unwrap();
    assert_eq!(scan.files.len(), 1);

    // Overwrite with identical length but distinct content and distinct mtime_ns
    let mut updated = orig.clone();
    updated[11] ^= 0xFF;
    fs::write(&media_path, &updated).unwrap();
    set_mtime_secs(&media_path, 1_700_000_123);

    let prep = prepare_brain_files(&dir, "brain", &PackagingConfig::default(), scan).unwrap();
    assert!(
        prep.incomplete,
        "media mtime_ns change between scan and prepare must force incomplete=true"
    );
    assert!(
        !prep
            .prepared_files
            .iter()
            .any(|f| f.rel_path.ends_with("shot.png")),
        "mutated media file must not enter prepared_files"
    );
    let _ = fs::remove_dir_all(&dir);
}
