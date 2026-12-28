//! Unix-only read-only resident rule sampler using `VerifiedDir` / `O_NOFOLLOW`,
//! bounded 8 KiB oversize head inspection, and completeness diagnostics. Zero state writes.

#![cfg(unix)]

#[path = "budget_collect_sources.rs"]
mod sources;

use crate::budget_model::{
    BudgetDiagnostic, BudgetInputs, BudgetReport, FrontmatterTriggerCheck,
    MAX_OVERSIZE_HEAD_PEEK_BYTES, RuleFileCategory, SampledRepoRule, SampledRuleFile,
    classify_rule_frontmatter, evaluate_budget, is_rule_frontmatter_always_on,
};
use crate::config::validate_clean_abs_path;
use crate::config_types::EffectiveConfig;
use crate::hash::sha256_hex;
use crate::path_guard::{
    LeafObservation, MAX_RULE_FILE_BYTES, OversizeFileHead, VerifiedDir,
    inspect_regular_owned_head_in_dir, observe_utf8_in_dir, try_list_verified_dir_names,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub(super) fn push_diag(diags: &mut Vec<BudgetDiagnostic>, path: &Path, code: &str) {
    let clean = path
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    diags.push(BudgetDiagnostic {
        path: clean,
        code: code.to_string(),
    });
}

pub(super) fn open_dir_or_diag(
    path: &Path,
    diags: &mut Vec<BudgetDiagnostic>,
) -> Option<VerifiedDir> {
    match VerifiedDir::open_existing(path) {
        Ok(d) => Some(d),
        Err("not_found") => None,
        Err(code) => {
            push_diag(diags, path, code);
            None
        }
    }
}

pub(super) fn open_child_dir_skip_regular_or_diag(
    parent: &VerifiedDir,
    name: &str,
    full_path: &Path,
    diags: &mut Vec<BudgetDiagnostic>,
) -> Option<VerifiedDir> {
    match parent.open_child_dir_skip_regular(name) {
        Ok(Some(dir)) => match full_path.to_str() {
            Some(s) => match validate_clean_abs_path(s) {
                Ok(_) => Some(dir),
                Err(code) => {
                    push_diag(diags, full_path, code);
                    None
                }
            },
            None => {
                push_diag(diags, full_path, "invalid_path");
                None
            }
        },
        Ok(None) => None,
        Err(code) => {
            push_diag(diags, full_path, code);
            None
        }
    }
}

pub(super) fn list_dir_or_diag(
    dir: &VerifiedDir,
    path: &Path,
    diags: &mut Vec<BudgetDiagnostic>,
) -> Option<Vec<String>> {
    try_list_verified_dir_names(dir)
        .map_err(|_| push_diag(diags, path, "readdir_failed"))
        .ok()
}

fn oversize_hash(head: &OversizeFileHead) -> String {
    let mut buf = Vec::with_capacity(24 + head.head_bytes.len());
    buf.extend_from_slice(&(head.size as u64).to_be_bytes());
    buf.extend_from_slice(&head.mtime_sec.to_be_bytes());
    buf.extend_from_slice(&head.mtime_nsec.to_be_bytes());
    buf.extend_from_slice(&head.head_bytes);
    format!("oversize-{}-{}", head.size, &sha256_hex(&buf)[..32])
}

pub(super) fn sampled(
    cat: RuleFileCategory,
    id: String,
    label: String,
    path: &Path,
    bytes: usize,
    sha256: String,
) -> SampledRuleFile {
    SampledRuleFile {
        category: cat,
        id,
        label,
        path: path.to_string_lossy().to_string(),
        bytes,
        sha256,
    }
}

pub(super) fn sample_rule_in_dir(
    dir: &VerifiedDir,
    leaf: &str,
    full_path: &Path,
    filter_fm: bool,
    diags: &mut Vec<BudgetDiagnostic>,
) -> Option<(usize, String)> {
    match observe_utf8_in_dir(dir, leaf.as_bytes(), MAX_RULE_FILE_BYTES) {
        LeafObservation::Valid(f) => (!filter_fm || is_rule_frontmatter_always_on(leaf, &f.text))
            .then_some((f.size, f.sha256)),
        LeafObservation::Missing { .. } => None,
        LeafObservation::Rejected("file_too_large") => {
            match inspect_regular_owned_head_in_dir(
                dir,
                leaf.as_bytes(),
                MAX_OVERSIZE_HEAD_PEEK_BYTES,
            ) {
                Ok(h) if !filter_fm => Some((h.size, oversize_hash(&h))),
                Ok(h) => match classify_rule_frontmatter(leaf, &h.head_bytes, true) {
                    FrontmatterTriggerCheck::AlwaysOn => Some((h.size, oversize_hash(&h))),
                    FrontmatterTriggerCheck::NotAlwaysOn => None,
                    FrontmatterTriggerCheck::Indeterminate(code) => {
                        push_diag(diags, full_path, code);
                        Some((h.size, oversize_hash(&h)))
                    }
                },
                Err("not_found") => None,
                Err(code) => {
                    push_diag(diags, full_path, code);
                    None
                }
            }
        }
        LeafObservation::Rejected(code) => {
            push_diag(diags, full_path, code);
            None
        }
    }
}

pub(super) fn scan_md_subdir(
    dir_path: &Path,
    filter_fm: bool,
    diags: &mut Vec<BudgetDiagnostic>,
    mut on_match: impl FnMut(&str, &Path, usize, String),
) {
    let Some(dir) = open_dir_or_diag(dir_path, diags) else {
        return;
    };
    let Some(names) = list_dir_or_diag(&dir, dir_path, diags) else {
        return;
    };
    for name in names {
        if name.starts_with('.') || !name.ends_with(".md") {
            continue;
        }
        let full = dir_path.join(&name);
        if let Some((bytes, sha)) = sample_rule_in_dir(&dir, &name, &full, filter_fm, diags) {
            on_match(&name, &full, bytes, sha);
        }
    }
}

fn sample_unconditional_path(
    abs_path: &Path,
    diags: &mut Vec<BudgetDiagnostic>,
) -> Option<(usize, String)> {
    let (Some(parent), Some(leaf)) = (
        abs_path.parent(),
        abs_path.file_name().and_then(|s| s.to_str()),
    ) else {
        push_diag(diags, abs_path, "invalid_path");
        return None;
    };
    let dir = match VerifiedDir::open_existing(parent) {
        Ok(d) => d,
        Err("not_found") => return None,
        Err(code) => {
            push_diag(diags, abs_path, code);
            return None;
        }
    };
    sample_rule_in_dir(&dir, leaf, abs_path, false, diags)
}

/// Read-only full-host resident rule byte-budget collector. Never modifies state or rule files.
pub fn collect_budget_report(home_dir: &Path, eff: &EffectiveConfig) -> BudgetReport {
    let (mut diags, mut single_files, mut agy_plugin_rules, mut active_repos) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let codex_path = home_dir.join(".codex/AGENTS.md");
    let gemini_path = home_dir.join(".gemini/config/AGENTS.md");
    let mut global_map: BTreeMap<PathBuf, (String, String)> = BTreeMap::new();
    if eff.global_enabled {
        for t in &eff.global_targets {
            global_map.insert(
                t.path.clone(),
                (t.unit_id.clone(), format!("global:{}", t.host_label)),
            );
        }
    }
    global_map
        .entry(codex_path.clone())
        .or_insert_with(|| ("global-codex".into(), "global:codex".into()));
    global_map
        .entry(gemini_path.clone())
        .or_insert_with(|| ("global-gemini".into(), "global:gemini".into()));

    let (mut codex_bytes, mut codex_sha) = (0usize, None);
    let (mut gemini_bytes, mut gemini_sha) = (0usize, None);
    for (path, (id, label)) in global_map {
        if let Some((bytes, sha)) = sample_unconditional_path(&path, &mut diags) {
            if path == codex_path {
                codex_bytes = bytes;
                codex_sha = Some(sha.clone());
            }
            if path == gemini_path {
                gemini_bytes = bytes;
                gemini_sha = Some(sha.clone());
            }
            single_files.push(sampled(
                RuleFileCategory::GlobalTarget,
                id,
                label,
                &path,
                bytes,
                sha,
            ));
        }
    }

    for repo in eff.repos.iter().filter(|r| r.enabled) {
        let apath = repo.repo_path.join("AGENTS.md");
        if let Some((bytes, sha)) = sample_unconditional_path(&apath, &mut diags) {
            single_files.push(sampled(
                RuleFileCategory::RepoAgents,
                repo.unit_id.clone(),
                format!("repo:{}", repo.repo_label),
                &apath,
                bytes,
                sha.clone(),
            ));
            active_repos.push(SampledRepoRule {
                repo_id: repo.id.clone(),
                repo_label: repo.repo_label.clone(),
                path: apath.to_string_lossy().to_string(),
                bytes,
                sha256: sha,
            });
        }
    }

    sources::collect_agy_plugins(
        home_dir,
        &mut single_files,
        &mut agy_plugin_rules,
        &mut diags,
    );
    sources::collect_orca_bots(home_dir, &mut single_files, &mut diags);

    evaluate_budget(&BudgetInputs {
        single_files,
        codex_global_path: codex_path.to_string_lossy().to_string(),
        codex_global_bytes: codex_bytes,
        codex_global_sha256: codex_sha,
        gemini_global_path: gemini_path.to_string_lossy().to_string(),
        gemini_global_bytes: gemini_bytes,
        gemini_global_sha256: gemini_sha,
        agy_plugin_rules,
        active_repos,
        diagnostics: diags,
    })
}
