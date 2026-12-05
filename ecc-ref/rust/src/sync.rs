//! Upstream read-only mirror synchronization and delta reporting.

use std::collections::BTreeMap;
use std::process::Command;

use serde_json::{Value, json};

use crate::config::AppConfig;
use crate::indexer::{IndexEntry, build_index, git_short_head};
use crate::query::load_index_entries;

#[derive(Debug, Clone)]
pub struct SyncSourceDelta {
    pub id: String,
    pub before_head: String,
    pub after_head: String,
    pub dry_run: bool,
}

#[derive(Debug, Clone)]
pub struct SyncReport {
    pub sources: Vec<SyncSourceDelta>,
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub removed: Vec<String>,
    pub total_entries: usize,
}

pub fn sync_sources(
    cfg: &AppConfig,
    only_source: Option<&str>,
    dry_run: bool,
) -> Result<SyncReport, String> {
    let before_entries = load_index_entries(&cfg.index_dir).unwrap_or_default();
    let before_map: BTreeMap<String, (String, usize)> = before_entries
        .iter()
        .map(|e| (e.id.clone(), (e.summary.clone(), e.line_count)))
        .collect();

    let mut deltas = Vec::new();
    for src in &cfg.sources {
        if !src.enabled {
            continue;
        }
        if let Some(filter) = only_source
            && src.id != filter
        {
            continue;
        }
        if !src.path.is_dir() {
            return Err(format!(
                "source '{}' mirror does not exist at '{}'; clone it first",
                src.id,
                src.path.display()
            ));
        }

        // Fail-closed: never overwrite a dirty mirror.
        let status_out = Command::new("git")
            .args(["-C", &src.path.to_string_lossy(), "status", "--porcelain"])
            .output()
            .map_err(|e| format!("failed to run git status on '{}': {e}", src.id))?;
        if !status_out.status.success() {
            return Err(format!(
                "git status failed on '{}': {}",
                src.id,
                String::from_utf8_lossy(&status_out.stderr).trim()
            ));
        }
        if !String::from_utf8_lossy(&status_out.stdout)
            .trim()
            .is_empty()
        {
            return Err(format!(
                "refusing to sync dirty upstream mirror '{}' at '{}'",
                src.id,
                src.path.display()
            ));
        }

        let before_head = git_short_head(&src.path);
        if dry_run {
            deltas.push(SyncSourceDelta {
                id: src.id.clone(),
                before_head: before_head.clone(),
                after_head: before_head,
                dry_run: true,
            });
            continue;
        }

        let fetch = Command::new("git")
            .args([
                "-C",
                &src.path.to_string_lossy(),
                "fetch",
                "--depth",
                "1",
                "origin",
                &src.branch,
            ])
            .output()
            .map_err(|e| format!("failed to fetch '{}': {e}", src.id))?;
        if !fetch.status.success() {
            return Err(format!(
                "git fetch failed for '{}': {}",
                src.id,
                String::from_utf8_lossy(&fetch.stderr).trim()
            ));
        }

        let target_ref = format!("origin/{}", src.branch);
        let reset = Command::new("git")
            .args([
                "-C",
                &src.path.to_string_lossy(),
                "reset",
                "--hard",
                &target_ref,
            ])
            .output()
            .map_err(|e| format!("failed to reset '{}': {e}", src.id))?;
        if !reset.status.success() {
            return Err(format!(
                "git reset failed for '{}': {}",
                src.id,
                String::from_utf8_lossy(&reset.stderr).trim()
            ));
        }

        let after_head = git_short_head(&src.path);
        deltas.push(SyncSourceDelta {
            id: src.id.clone(),
            before_head,
            after_head,
            dry_run: false,
        });
    }

    if deltas.is_empty() {
        return Err("no enabled matching sources to sync".to_string());
    }

    if dry_run {
        return Ok(SyncReport {
            sources: deltas,
            added: Vec::new(),
            modified: Vec::new(),
            removed: Vec::new(),
            total_entries: before_entries.len(),
        });
    }

    let stats = build_index(cfg, None)?;
    let after_entries = load_index_entries(&cfg.index_dir)?;
    let (added, modified, removed) = compute_delta(&before_map, &after_entries);

    Ok(SyncReport {
        sources: deltas,
        added,
        modified,
        removed,
        total_entries: stats.total_entries,
    })
}

fn compute_delta(
    before: &BTreeMap<String, (String, usize)>,
    after: &[IndexEntry],
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut added = Vec::new();
    let mut modified = Vec::new();
    let mut after_map: BTreeMap<&str, (&str, usize)> = BTreeMap::new();
    for e in after {
        after_map.insert(e.id.as_str(), (e.summary.as_str(), e.line_count));
        match before.get(&e.id) {
            None => added.push(e.id.clone()),
            Some((old_sum, old_lines)) if old_sum != &e.summary || *old_lines != e.line_count => {
                modified.push(e.id.clone());
            }
            Some(_) => {}
        }
    }
    let removed: Vec<String> = before
        .keys()
        .filter(|id| !after_map.contains_key(id.as_str()))
        .cloned()
        .collect();
    (added, modified, removed)
}

pub fn format_sync_output(report: &SyncReport, as_json: bool) -> Result<String, String> {
    if as_json {
        let payload: Value = json!({
            "sources": report.sources.iter().map(|s| json!({
                "id": s.id,
                "before_head": s.before_head,
                "after_head": s.after_head,
                "dry_run": s.dry_run,
            })).collect::<Vec<_>>(),
            "total_entries": report.total_entries,
            "added": report.added,
            "modified": report.modified,
            "removed": report.removed,
        });
        return serde_json::to_string_pretty(&payload)
            .map_err(|e| format!("JSON serialize failed: {e}"));
    }

    let mut out = String::new();
    for s in &report.sources {
        let tag = if s.dry_run { " [dry-run]" } else { "" };
        out.push_str(&format!(
            "source {}: {} -> {}{}\n",
            s.id, s.before_head, s.after_head, tag
        ));
    }
    out.push_str(&format!(
        "indexed: {} entries (added={}, modified={}, removed={})\n",
        report.total_entries,
        report.added.len(),
        report.modified.len(),
        report.removed.len()
    ));
    if !report.added.is_empty() {
        out.push_str(&format!(
            "  + {}\n",
            report
                .added
                .iter()
                .take(15)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !report.modified.is_empty() {
        out.push_str(&format!(
            "  ~ {}\n",
            report
                .modified
                .iter()
                .take(15)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !report.removed.is_empty() {
        out.push_str(&format!(
            "  - {}\n",
            report
                .removed
                .iter()
                .take(15)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Ok(out)
}
