//! Repository checkout verification, shared promote planning, and dual-file atomic promotion.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;

use crate::config::ResolvedPaths;
use crate::model::{PitfallEntry, render_llms_txt, serialize_index_pretty, validate_entry};
use crate::store::{
    MAX_LLMS_BYTES, RenameOps, WriteLockGuard, assert_target_not_symlink_or_dir,
    atomic_write_bytes_with_limit, load_index_file, stage_temp_file, verify_existing_local_dir,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromotePlan {
    pub candidate: PitfallEntry,
    pub index_bytes: Vec<u8>,
    pub llms_bytes: Vec<u8>,
    pub pruned_overlay_bytes: Option<Vec<u8>>,
    pub llms_line_count: usize,
    pub replaced_existing: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PromoteOutcome {
    pub id: String,
    pub dry_run: bool,
    pub in_l0: bool,
    pub prune_local: bool,
    pub pruned_local: bool,
    pub replaced_existing: bool,
    pub llms_lines: usize,
    pub index_path: String,
    pub llms_path: String,
}

pub struct PromoteOptions<'a> {
    pub repo_root: &'a Path,
    pub id: &'a str,
    pub in_l0_override: Option<bool>,
    pub prune_local: bool,
    pub dry_run: bool,
    pub max_builtin_bytes: usize,
    pub max_overlay_bytes: usize,
    pub lock_attempts: usize,
    pub lock_retry_delay: Duration,
}

fn require_real_dir(path: &Path, label: &str) -> Result<(), String> {
    let meta = fs::symlink_metadata(path).map_err(|_| {
        format!(
            "invalid_repo_checkout: missing required directory '{label}' at '{}'",
            path.display()
        )
    })?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "symlink_rejected: repo checkout directory '{label}' ('{}') must not be a symlink",
            path.display()
        ));
    }
    if !meta.file_type().is_dir() {
        return Err(format!(
            "invalid_repo_checkout: '{label}' ('{}') is not a directory",
            path.display()
        ));
    }
    Ok(())
}

fn require_real_file(path: &Path, label: &str) -> Result<(), String> {
    let meta = fs::symlink_metadata(path).map_err(|_| {
        format!(
            "invalid_repo_checkout: missing required file '{label}' at '{}'",
            path.display()
        )
    })?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "symlink_rejected: repo checkout file '{label}' ('{}') must not be a symlink",
            path.display()
        ));
    }
    if !meta.file_type().is_file() {
        return Err(format!(
            "invalid_repo_checkout: '{label}' ('{}') is not a regular file",
            path.display()
        ));
    }
    Ok(())
}

/// Validates that `repo_root` is a genuine `mochan-skills` git checkout (main repo or linked worktree).
pub fn verify_repo_checkout_root(repo_root: &Path) -> Result<(PathBuf, PathBuf, PathBuf), String> {
    require_real_dir(repo_root, "repo_root")?;
    require_real_dir(&repo_root.join("manifests"), "manifests")?;
    require_real_dir(&repo_root.join("app-pitfalls"), "app-pitfalls")?;
    require_real_dir(&repo_root.join("app-pitfalls/rust"), "app-pitfalls/rust")?;
    let resources_dir = repo_root.join("app-pitfalls/resources");
    require_real_dir(&resources_dir, "app-pitfalls/resources")?;

    let git_entry = repo_root.join(".git");
    let git_meta = fs::symlink_metadata(&git_entry).map_err(|_| {
        format!(
            "invalid_repo_checkout: missing '.git' at '{}' (refusing non-git / npm package dir)",
            repo_root.display()
        )
    })?;
    if git_meta.file_type().is_symlink() {
        return Err(format!(
            "symlink_rejected: '{}' must not be a symlink",
            git_entry.display()
        ));
    }
    if !(git_meta.file_type().is_dir() || git_meta.file_type().is_file()) {
        return Err(format!(
            "invalid_repo_checkout: '{}' must be a directory or linked-worktree file",
            git_entry.display()
        ));
    }

    require_real_file(
        &repo_root.join("manifests/modules.json"),
        "manifests/modules.json",
    )?;
    require_real_file(
        &repo_root.join("app-pitfalls/SKILL.md"),
        "app-pitfalls/SKILL.md",
    )?;
    require_real_file(
        &repo_root.join("app-pitfalls/rust/Cargo.toml"),
        "app-pitfalls/rust/Cargo.toml",
    )?;
    let index_path = resources_dir.join("index.json");
    require_real_file(&index_path, "app-pitfalls/resources/index.json")?;

    let llms_path = resources_dir.join("llms.txt");
    match fs::symlink_metadata(&llms_path) {
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!(
                "io_error: cannot stat '{}': {e}",
                llms_path.display()
            ));
        }
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "symlink_rejected: '{}' must not be a symlink",
                    llms_path.display()
                ));
            }
            if !meta.file_type().is_file() {
                return Err(format!(
                    "invalid_repo_checkout: '{}' is not a regular file",
                    llms_path.display()
                ));
            }
        }
    }

    Ok((resources_dir, index_path, llms_path))
}

/// Shared pure planner for both `promote --dry-run` and formal `promote`.
pub fn prepare_promote_plan(
    local_entries: &[PitfallEntry],
    builtin_entries: &[PitfallEntry],
    id: &str,
    in_l0_override: Option<bool>,
    prune_local: bool,
    max_builtin_bytes: usize,
    max_overlay_bytes: usize,
) -> Result<PromotePlan, String> {
    let mut candidate = local_entries
        .iter()
        .find(|e| e.id == id)
        .cloned()
        .ok_or_else(|| format!("not_found_in_local: '{id}' does not exist in local overlay"))?;

    if let Some(flag) = in_l0_override {
        candidate.in_l0 = flag;
    }

    validate_entry(&candidate, true)?;
    for entry in builtin_entries {
        validate_entry(entry, true)?;
    }

    let mut merged = builtin_entries.to_vec();
    let replaced_existing = if let Some(pos) = merged.iter().position(|e| e.id == candidate.id) {
        merged[pos] = candidate.clone();
        true
    } else {
        merged.push(candidate.clone());
        false
    };
    merged.sort_by(|a, b| a.id.cmp(&b.id));

    let index_json = serialize_index_pretty(&merged)?;
    if index_json.len() > max_builtin_bytes {
        return Err(format!(
            "builtin_index_size_limit_exceeded: merged index.json is {} bytes (limit {})",
            index_json.len(),
            max_builtin_bytes
        ));
    }

    let llms_txt = render_llms_txt(&merged)?;
    if llms_txt.len() > MAX_LLMS_BYTES {
        return Err(format!(
            "size_limit_exceeded: rendered llms.txt is {} bytes (limit {})",
            llms_txt.len(),
            MAX_LLMS_BYTES
        ));
    }
    let llms_line_count = llms_txt.lines().count();

    let pruned_overlay_bytes = if prune_local {
        let remaining: Vec<PitfallEntry> = local_entries
            .iter()
            .filter(|e| e.id != id)
            .cloned()
            .collect();
        let pruned_json = serialize_index_pretty(&remaining)?;
        if pruned_json.len() > max_overlay_bytes {
            return Err(format!(
                "size_limit_exceeded: pruned overlay.json is {} bytes (limit {})",
                pruned_json.len(),
                max_overlay_bytes
            ));
        }
        Some(pruned_json.into_bytes())
    } else {
        None
    };

    Ok(PromotePlan {
        candidate,
        index_bytes: index_json.into_bytes(),
        llms_bytes: llms_txt.into_bytes(),
        pruned_overlay_bytes,
        llms_line_count,
        replaced_existing,
    })
}

fn require_overlay_exists(overlay_path: &Path, id: &str) -> Result<(), String> {
    match fs::symlink_metadata(overlay_path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Err(format!(
            "not_found_in_local: '{id}' does not exist (overlay.json absent)"
        )),
        Err(e) => Err(format!(
            "io_error: cannot stat '{}': {e}",
            overlay_path.display()
        )),
        Ok(_) => Ok(()),
    }
}

/// Promotes a local overlay entry into a checked-out `mochan-skills` repo's `app-pitfalls/resources/`.
pub fn promote_local_entry_with_ops(
    paths: &ResolvedPaths,
    opts: &PromoteOptions<'_>,
    ops: &dyn RenameOps,
) -> Result<PromoteOutcome, String> {
    let (resources_dir, index_path, llms_path) = verify_repo_checkout_root(opts.repo_root)?;

    match fs::symlink_metadata(&paths.local_dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(format!(
                "not_found_in_local: '{}' does not exist (local overlay directory absent)",
                opts.id
            ));
        }
        Err(e) => {
            return Err(format!(
                "insecure_local_dir: cannot stat '{}': {e}",
                paths.local_dir.display()
            ));
        }
        Ok(_) => verify_existing_local_dir(&paths.local_dir)?,
    }

    let overlay_path = paths.local_dir.join("overlay.json");

    if opts.dry_run {
        require_overlay_exists(&overlay_path, opts.id)?;
        let local_entries = load_index_file(&overlay_path, opts.max_overlay_bytes, false)?;
        let builtin_entries = load_index_file(&index_path, opts.max_builtin_bytes, true)?;
        let plan = prepare_promote_plan(
            &local_entries,
            &builtin_entries,
            opts.id,
            opts.in_l0_override,
            opts.prune_local,
            opts.max_builtin_bytes,
            opts.max_overlay_bytes,
        )?;
        return Ok(PromoteOutcome {
            id: plan.candidate.id,
            dry_run: true,
            in_l0: plan.candidate.in_l0,
            prune_local: opts.prune_local,
            pruned_local: false,
            replaced_existing: plan.replaced_existing,
            llms_lines: plan.llms_line_count,
            index_path: index_path.display().to_string(),
            llms_path: llms_path.display().to_string(),
        });
    }

    // Acquire locks in deterministic order (local_dir -> resources_dir).
    let _local_lock =
        WriteLockGuard::acquire(&paths.local_dir, opts.lock_attempts, opts.lock_retry_delay)?;
    let _repo_lock =
        WriteLockGuard::acquire(&resources_dir, opts.lock_attempts, opts.lock_retry_delay)?;

    require_overlay_exists(&overlay_path, opts.id)?;
    let local_entries = load_index_file(&overlay_path, opts.max_overlay_bytes, false)?;
    let builtin_entries = load_index_file(&index_path, opts.max_builtin_bytes, true)?;
    assert_target_not_symlink_or_dir(&index_path)?;
    assert_target_not_symlink_or_dir(&llms_path)?;

    let plan = prepare_promote_plan(
        &local_entries,
        &builtin_entries,
        opts.id,
        opts.in_l0_override,
        opts.prune_local,
        opts.max_builtin_bytes,
        opts.max_overlay_bytes,
    )?;

    let index_tmp = stage_temp_file(&index_path, &plan.index_bytes, 0o644)?;
    let llms_tmp = match stage_temp_file(&llms_path, &plan.llms_bytes, 0o644) {
        Ok(p) => p,
        Err(e) => {
            let _ = fs::remove_file(&index_tmp);
            return Err(e);
        }
    };

    if let Err(e) = ops.rename(&index_tmp, &index_path) {
        let _ = fs::remove_file(&index_tmp);
        let _ = fs::remove_file(&llms_tmp);
        return Err(format!(
            "io_error: failed to rename index.json '{}': {e}",
            index_path.display()
        ));
    }

    if let Err(e) = ops.rename(&llms_tmp, &llms_path) {
        let _ = fs::remove_file(&llms_tmp);
        return Err(format!(
            "promote_partial_llms_sync_failed: index.json updated but llms.txt rename failed ({e}); local overlay preserved, rerun the same promote command to recover"
        ));
    }

    let mut pruned_local = false;
    if let Some(pruned_bytes) = plan.pruned_overlay_bytes.as_deref() {
        atomic_write_bytes_with_limit(
            &overlay_path,
            pruned_bytes,
            opts.max_overlay_bytes,
            0o600,
            ops,
        )?;
        pruned_local = true;
    }

    Ok(PromoteOutcome {
        id: plan.candidate.id,
        dry_run: false,
        in_l0: plan.candidate.in_l0,
        prune_local: opts.prune_local,
        pruned_local,
        replaced_existing: plan.replaced_existing,
        llms_lines: plan.llms_line_count,
        index_path: index_path.display().to_string(),
        llms_path: llms_path.display().to_string(),
    })
}
