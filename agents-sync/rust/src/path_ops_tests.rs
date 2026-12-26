//! Deterministic race-window tests for `path_ops::swap_existing_mirror_with_hooks` (F5).

use super::{SwapHooks, SwapResult, swap_existing_mirror_with_hooks};
use crate::hash::sha256_hex;
use crate::path_guard::{MAX_RULE_FILE_BYTES, VerifiedDir};
use std::cell::RefCell;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(1);

struct SwapFixture {
    root: PathBuf,
    dir: PathBuf,
    target: PathBuf,
    state_dir: PathBuf,
    state_root: VerifiedDir,
}

impl SwapFixture {
    fn new(tag: &str) -> Self {
        let base = fs::canonicalize(std::env::temp_dir()).expect("canon");
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = base.join(format!("as-f5-{tag}-{}-{n}", std::process::id()));
        let dir = root.join("work");
        let state_dir = root.join("state");
        fs::create_dir_all(&dir).expect("mkdir");
        let state_root = VerifiedDir::ensure_private_dir(&state_dir).expect("state");
        let target = dir.join("AGENTS.md");
        Self {
            root,
            dir,
            target,
            state_dir,
            state_root,
        }
    }

    fn backup_contents(&self) -> Vec<Vec<u8>> {
        let bdir = self.state_dir.join("backups");
        let Ok(rd) = fs::read_dir(&bdir) else {
            return Vec::new();
        };
        rd.filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("md"))
            .filter_map(|p| fs::read(p).ok())
            .collect()
    }

    fn leftover_tmps(&self) -> Vec<PathBuf> {
        fs::read_dir(&self.dir)
            .expect("rd")
            .filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(".agents-sync-swap-"))
            })
            .collect()
    }
}

impl Drop for SwapFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn f5_1_same_inode_inplace_overwrite_d_kept_and_v1_backed_up() {
    let f = SwapFixture::new("inplace");
    fs::write(&f.target, "V1_USER\n").expect("w");
    let t_clone = f.target.clone();
    let hooks = SwapHooks {
        after_forward_swap: Some(&move || {
            // In-place truncate write D on the mirror inode at cleaf.
            fs::write(&t_clone, "D_INPLACE\n").expect("w D");
        }),
        ..Default::default()
    };
    let res = swap_existing_mirror_with_hooks(
        &f.target,
        &sha256_hex(b"OLD_EXPECTED\n"),
        0o644,
        b"MIRROR_B\n",
        &f.state_root,
        "global",
        &hooks,
    )
    .expect("swap");
    assert_eq!(res, SwapResult::RaceRestored);
    assert_eq!(fs::read_to_string(&f.target).expect("r"), "D_INPLACE\n");
    assert!(f.backup_contents().contains(&b"V1_USER\n".to_vec()));
    assert!(f.leftover_tmps().is_empty());
}

#[test]
fn f5_2_new_inode_replace_d_kept_and_v1_backed_up() {
    let f = SwapFixture::new("replace");
    fs::write(&f.target, "V1_ORIG\n").expect("w");
    let t_clone = f.target.clone();
    let alt = f.dir.join("new_d.tmp");
    let hooks = SwapHooks {
        after_forward_swap: Some(&move || {
            fs::write(&alt, "D_NEW_INODE\n").expect("w");
            fs::rename(&alt, &t_clone).expect("rename");
        }),
        ..Default::default()
    };
    let res = swap_existing_mirror_with_hooks(
        &f.target,
        &sha256_hex(b"OLD_EXPECTED\n"),
        0o644,
        b"MIRROR_B\n",
        &f.state_root,
        "global",
        &hooks,
    )
    .expect("swap");
    assert_eq!(res, SwapResult::RaceRestored);
    assert_eq!(fs::read_to_string(&f.target).expect("r"), "D_NEW_INODE\n");
    assert!(f.backup_contents().contains(&b"V1_ORIG\n".to_vec()));
    assert!(f.leftover_tmps().is_empty());
}

#[test]
fn f5_3_window_between_check_and_reverse_swap_preserves_d() {
    let f = SwapFixture::new("window");
    fs::write(&f.target, "V1_WIN\n").expect("w");
    let t_clone = f.target.clone();
    let alt = f.dir.join("late_d.tmp");
    let hooks = SwapHooks {
        after_check_cleaf_before_reverse: Some(&move || {
            fs::write(&alt, "D_LATE_WINDOW\n").expect("w");
            fs::rename(&alt, &t_clone).expect("rename");
        }),
        ..Default::default()
    };
    let res = swap_existing_mirror_with_hooks(
        &f.target,
        &sha256_hex(b"OLD_EXPECTED\n"),
        0o644,
        b"MIRROR_B\n",
        &f.state_root,
        "global",
        &hooks,
    )
    .expect("swap");
    assert_eq!(res, SwapResult::RaceRestored);
    assert_eq!(fs::read_to_string(&f.target).expect("r"), "D_LATE_WINDOW\n");
    assert!(f.backup_contents().contains(&b"V1_WIN\n".to_vec()));
    assert!(f.leftover_tmps().is_empty());
}

#[test]
fn f5_4_open_write_handle_appends_c2_captured_via_same_fs_hardlink_and_exdev_fallback_preserves_ctmp()
 {
    // 4a. Same-FS live hardlink captures C + C2 written through an open handle opened before forward swap!
    let f1 = SwapFixture::new("openfd-hl");
    fs::write(&f1.target, "C_PART1\n").expect("w");
    let fd1 = RefCell::new(
        OpenOptions::new()
            .append(true)
            .open(&f1.target)
            .expect("open append"),
    );
    let t1 = f1.target.clone();
    let hooks1 = SwapHooks {
        after_forward_swap: Some(&move || {
            fs::write(&t1, "D_REPLACED\n").expect("w D");
        }),
        after_backup_before_unlink: Some(&move || {
            let mut fh = fd1.borrow_mut();
            fh.write_all(b"C2_LATE_APPEND\n").expect("append C2");
            fh.sync_all().expect("sync");
        }),
        ..Default::default()
    };
    let res1 = swap_existing_mirror_with_hooks(
        &f1.target,
        &sha256_hex(b"OLD_EXPECTED\n"),
        0o644,
        b"MIRROR_B\n",
        &f1.state_root,
        "global",
        &hooks1,
    )
    .expect("hardlink swap");
    assert_eq!(res1, SwapResult::RaceRestored);
    assert_eq!(fs::read_to_string(&f1.target).expect("r"), "D_REPLACED\n");
    assert!(
        f1.backup_contents()
            .contains(&b"C_PART1\nC2_LATE_APPEND\n".to_vec()),
        "same-fs live hardlink backup must contain C+C2"
    );
    assert!(f1.leftover_tmps().is_empty());

    // 4b. Simulated EXDEV fallback: C2 appended after copy backup -> recheck detects mutation and preserves ctmp!
    let f2 = SwapFixture::new("openfd-exdev");
    fs::write(&f2.target, "C_PART1\n").expect("w");
    let fd2 = RefCell::new(
        OpenOptions::new()
            .append(true)
            .open(&f2.target)
            .expect("open append"),
    );
    let t2 = f2.target.clone();
    let hooks2 = SwapHooks {
        after_forward_swap: Some(&move || {
            fs::write(&t2, "D_REPLACED\n").expect("w D");
        }),
        after_backup_before_unlink: Some(&move || {
            let mut fh = fd2.borrow_mut();
            fh.write_all(b"C2_EXDEV_APPEND\n").expect("append C2");
            fh.sync_all().expect("sync");
        }),
        force_hardlink_exdev: true,
        ..Default::default()
    };
    let err2 = swap_existing_mirror_with_hooks(
        &f2.target,
        &sha256_hex(b"OLD_EXPECTED\n"),
        0o644,
        b"MIRROR_B\n",
        &f2.state_root,
        "global",
        &hooks2,
    )
    .expect_err("exdev mutation must preserve ctmp and return error");
    assert!(err2.contains("preserved="), "{err2}");
    assert_eq!(fs::read_to_string(&f2.target).expect("r"), "D_REPLACED\n");
    let tmps = f2.leftover_tmps();
    assert_eq!(tmps.len(), 1, "ctmp must be preserved");
    assert_eq!(
        fs::read_to_string(&tmps[0]).expect("r tmp"),
        "C_PART1\nC2_EXDEV_APPEND\n"
    );
}

#[test]
fn f5_5_external_unlink_restored_via_linkat_and_f5_6_non_utf8_restored() {
    // 5. External unlink of cleaf after forward swap -> restored via linkat.
    let f1 = SwapFixture::new("unlink");
    fs::write(&f1.target, "V1_UNLINK\n").expect("w");
    let t1 = f1.target.clone();
    let hooks1 = SwapHooks {
        after_forward_swap: Some(&move || {
            fs::remove_file(&t1).expect("unlink");
        }),
        ..Default::default()
    };
    let res1 = swap_existing_mirror_with_hooks(
        &f1.target,
        &sha256_hex(b"OLD_EXPECTED\n"),
        0o644,
        b"MIRROR_B\n",
        &f1.state_root,
        "global",
        &hooks1,
    )
    .expect("unlink restore");
    assert_eq!(res1, SwapResult::RaceRestored);
    assert_eq!(fs::read_to_string(&f1.target).expect("r"), "V1_UNLINK\n");
    assert!(f1.leftover_tmps().is_empty());

    // 6. Non-UTF-8 raw bytes restored cleanly without losing bytes.
    let f2 = SwapFixture::new("nonutf8");
    let raw_bytes: Vec<u8> = vec![0xff, 0xfe, 0x00, 0x80, b'A', b'\n'];
    fs::write(&f2.target, &raw_bytes).expect("w raw");
    let res2 = swap_existing_mirror_with_hooks(
        &f2.target,
        &sha256_hex(b"OLD_EXPECTED\n"),
        0o644,
        b"MIRROR_B\n",
        &f2.state_root,
        "global",
        &SwapHooks::default(),
    )
    .expect("non-utf8 restore");
    assert_eq!(res2, SwapResult::RaceRestored);
    assert_eq!(fs::read(&f2.target).expect("r raw"), raw_bytes);
    assert!(f2.leftover_tmps().is_empty());
}

#[test]
fn f5_7_reverse_swap_failure_and_backup_failure_preserve_ctmp() {
    // 7a. Reverse swap failure preserves ctmp.
    let f1 = SwapFixture::new("revfail");
    fs::write(&f1.target, "V1_REVFAIL\n").expect("w");
    let hooks1 = SwapHooks {
        force_reverse_swap_err: true,
        ..Default::default()
    };
    let err1 = swap_existing_mirror_with_hooks(
        &f1.target,
        &sha256_hex(b"OLD_EXPECTED\n"),
        0o644,
        b"MIRROR_B\n",
        &f1.state_root,
        "global",
        &hooks1,
    )
    .expect_err("reverse fail must err");
    assert!(err1.contains("preserved="), "{err1}");
    let tmps1 = f1.leftover_tmps();
    assert_eq!(tmps1.len(), 1);
    assert_eq!(fs::read_to_string(&tmps1[0]).expect("r"), "V1_REVFAIL\n");

    // 7b. Branch 3 backup failure (backups blocked + EXDEV) preserves ctmp.
    let f2 = SwapFixture::new("bakfail");
    fs::write(&f2.target, "V1_BAKFAIL\n").expect("w");
    fs::write(f2.state_dir.join("backups"), "blocker").expect("block backups");
    let t2 = f2.target.clone();
    let hooks2 = SwapHooks {
        after_forward_swap: Some(&move || {
            fs::write(&t2, "D_SAFE\n").expect("w D");
        }),
        force_hardlink_exdev: true,
        ..Default::default()
    };
    let err2 = swap_existing_mirror_with_hooks(
        &f2.target,
        &sha256_hex(b"OLD_EXPECTED\n"),
        0o644,
        b"MIRROR_B\n",
        &f2.state_root,
        "global",
        &hooks2,
    )
    .expect_err("backup fail must preserve ctmp");
    assert!(err2.contains("preserved="), "{err2}");
    assert_eq!(fs::read_to_string(&f2.target).expect("r"), "D_SAFE\n");
    let tmps2 = f2.leftover_tmps();
    assert_eq!(tmps2.len(), 1);
    assert_eq!(fs::read_to_string(&tmps2[0]).expect("r"), "V1_BAKFAIL\n");
}

#[test]
fn f5_8_oversize_over_4mib_restored_in_branch2_and_preserved_in_branch3_exdev() {
    let huge = vec![b'Z'; MAX_RULE_FILE_BYTES + 4096];

    // 8a. Branch 2 (cleaf is still our mirror B): reverse swap restores >4 MiB original cleanly to cleaf!
    let f1 = SwapFixture::new("huge-b2");
    fs::write(&f1.target, &huge).expect("w huge");
    let res1 = swap_existing_mirror_with_hooks(
        &f1.target,
        &sha256_hex(b"OLD_EXPECTED\n"),
        0o644,
        b"MIRROR_B\n",
        &f1.state_root,
        "global",
        &SwapHooks::default(),
    )
    .expect("branch2 oversize restore");
    assert_eq!(res1, SwapResult::RaceRestored);
    assert_eq!(fs::read(&f1.target).expect("r huge").len(), huge.len());
    assert!(f1.leftover_tmps().is_empty());

    // 8b. Branch 3 (cleaf replaced by D, EXDEV disables hardlink): >4 MiB ctmp cannot be byte-copied -> preserved in dir!
    let f2 = SwapFixture::new("huge-b3");
    fs::write(&f2.target, &huge).expect("w huge");
    let t2 = f2.target.clone();
    let hooks2 = SwapHooks {
        after_forward_swap: Some(&move || {
            fs::write(&t2, "D_NEW\n").expect("w D");
        }),
        force_hardlink_exdev: true,
        ..Default::default()
    };
    let err2 = swap_existing_mirror_with_hooks(
        &f2.target,
        &sha256_hex(b"OLD_EXPECTED\n"),
        0o644,
        b"MIRROR_B\n",
        &f2.state_root,
        "global",
        &hooks2,
    )
    .expect_err("branch3 exdev huge must preserve ctmp");
    assert!(err2.contains("race_unbacked_preserved"), "{err2}");
    assert_eq!(fs::read_to_string(&f2.target).expect("r D"), "D_NEW\n");
    let tmps = f2.leftover_tmps();
    assert_eq!(tmps.len(), 1);
    assert_eq!(fs::read(&tmps[0]).expect("r tmp").len(), huge.len());
}
