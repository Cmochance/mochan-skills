//! Merges `adaptive-review/SKILL.md` and reference `*.md` files into Google Drive's live-synced file.

use std::fs;
use std::path::{Path, PathBuf};

use crate::config::atomic_write_shared_md;

#[derive(Debug, Clone)]
pub struct SyncSkillOutcome {
    pub output_path: PathBuf,
    pub included_files: Vec<String>,
    pub bytes_written: usize,
}

/// Merge `SKILL.md` and all nested `*.md` reference files in `skill_src_dir` into
/// `<drive_root>/GeminiSkills/adaptive-review/adaptive-review-full.md`.
pub fn sync_skill_to_drive(
    skill_src_dir: &Path,
    drive_root: &Path,
) -> Result<SyncSkillOutcome, String> {
    let root_canon = fs::canonicalize(skill_src_dir).map_err(|e| {
        format!(
            "failed to canonicalize skill directory '{}': {e}",
            skill_src_dir.display()
        )
    })?;

    let main_skill_path = root_canon.join("SKILL.md");
    let main_meta = fs::symlink_metadata(&main_skill_path).map_err(|e| {
        format!(
            "failed to stat main skill file '{}': {e}",
            main_skill_path.display()
        )
    })?;
    if main_meta.file_type().is_symlink() {
        return Err(format!(
            "refusing symlinked SKILL.md at '{}'",
            main_skill_path.display()
        ));
    }
    let main_canon = fs::canonicalize(&main_skill_path).map_err(|e| {
        format!(
            "failed to resolve main skill file '{}': {e}",
            main_skill_path.display()
        )
    })?;
    if !main_canon.starts_with(&root_canon) {
        return Err(format!(
            "SKILL.md '{}' escapes skill directory '{}'",
            main_canon.display(),
            root_canon.display()
        ));
    }

    let main_body = fs::read_to_string(&main_canon).map_err(|e| {
        format!(
            "failed to read main skill file '{}': {e}",
            main_canon.display()
        )
    })?;

    let mut refs: Vec<(String, PathBuf)> = Vec::new();
    collect_reference_markdown_files(&root_canon, &root_canon, &mut refs)?;
    refs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut merged = String::with_capacity(main_body.len() + 8192);
    merged.push_str(main_body.trim_end());
    merged.push('\n');

    let mut included_files = Vec::with_capacity(1 + refs.len());
    included_files.push("SKILL.md".to_string());

    for (rel, full_path) in refs {
        let content = fs::read_to_string(&full_path)
            .map_err(|e| format!("failed to read reference '{}': {e}", full_path.display()))?;
        merged.push_str("\n---\n# Reference: ");
        merged.push_str(&rel);
        merged.push_str("\n\n");
        merged.push_str(content.trim_end());
        merged.push('\n');
        included_files.push(rel);
    }

    let output_path = drive_root
        .join("GeminiSkills")
        .join("adaptive-review")
        .join("adaptive-review-full.md");
    atomic_write_shared_md(&output_path, merged.as_bytes())?;

    Ok(SyncSkillOutcome {
        output_path,
        included_files,
        bytes_written: merged.len(),
    })
}

fn collect_reference_markdown_files(
    root: &Path,
    current: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), String> {
    let entries = fs::read_dir(current)
        .map_err(|e| format!("failed to read directory '{}': {e}", current.display()))?;
    for entry_res in entries {
        let entry = entry_res
            .map_err(|e| format!("failed reading entry in '{}': {e}", current.display()))?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.')
            || matches!(
                name_str.as_ref(),
                "target" | "bin" | "node_modules" | "rust"
            )
        {
            continue;
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("failed stating '{}': {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_reference_markdown_files(root, &path, out)?;
        } else if meta.is_file() && name_str.ends_with(".md") {
            let rel_path = path
                .strip_prefix(root)
                .map_err(|e| format!("strip_prefix failed: {e}"))?;
            let rel_norm = rel_path
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            if rel_norm != "SKILL.md" {
                out.push((rel_norm, path));
            }
        }
    }
    Ok(())
}
