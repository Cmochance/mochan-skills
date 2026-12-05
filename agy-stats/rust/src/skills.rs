//! Asset stocktake telemetry (`--skills`): extracts 7d / 30d / total usage frequencies for
//! Skills (`SKILL.md` reads), MCP tools (`call_mcp_tool`), and Subagents (`invoke_subagent`)
//! directly from `transcript.jsonl`.
//!
//! Reference: affaan-m/ECC@4adeee6 (skills/skill-stocktake/SKILL.md, MIT)

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use serde_json::{Value, json};

use crate::ansi::{
    BOLD, C_GREEN, C_MUTED, C_TEXT, C_TITLE, RESET, pad_text, resolve_effective_width,
    truncate_text,
};
use crate::time_util::{CivilDate, parse_local_date, today_local};
use crate::usage::load_conversation_metadata;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssetCounts {
    pub calls_7d: u64,
    pub calls_30d: u64,
    pub calls_total: u64,
    pub last_used: String,
}

impl AssetCounts {
    fn record(&mut self, day: &str, cutoff_7d: &str, cutoff_30d: &str) {
        self.calls_total = self.calls_total.saturating_add(1);
        if day >= cutoff_7d {
            self.calls_7d = self.calls_7d.saturating_add(1);
        }
        if day >= cutoff_30d {
            self.calls_30d = self.calls_30d.saturating_add(1);
        }
        if day > self.last_used.as_str() {
            self.last_used = day.to_string();
        }
    }

    fn merge(&mut self, other: &Self) {
        self.calls_7d = self.calls_7d.saturating_add(other.calls_7d);
        self.calls_30d = self.calls_30d.saturating_add(other.calls_30d);
        self.calls_total = self.calls_total.saturating_add(other.calls_total);
        if other.last_used.as_str() > self.last_used.as_str() {
            self.last_used = other.last_used.clone();
        }
    }

    fn to_json(&self, name: &str) -> Value {
        json!({
            "name": name,
            "calls_7d": self.calls_7d,
            "calls_30d": self.calls_30d,
            "calls_total": self.calls_total,
            "last_used": self.last_used,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssetUsageStats {
    pub sessions_scanned: u64,
    pub skills: BTreeMap<String, AssetCounts>,
    pub mcp_tools: BTreeMap<String, AssetCounts>,
    pub subagents: BTreeMap<String, AssetCounts>,
}

impl AssetUsageStats {
    fn merge(&mut self, other: Self) {
        self.sessions_scanned = self.sessions_scanned.saturating_add(other.sessions_scanned);
        for (k, v) in other.skills {
            self.skills.entry(k).or_default().merge(&v);
        }
        for (k, v) in other.mcp_tools {
            self.mcp_tools.entry(k).or_default().merge(&v);
        }
        for (k, v) in other.subagents {
            self.subagents.entry(k).or_default().merge(&v);
        }
    }

    pub fn to_json(&self) -> Value {
        let sorted_vec = |map: &BTreeMap<String, AssetCounts>| -> Vec<Value> {
            let mut rows: Vec<(&String, &AssetCounts)> = map.iter().collect();
            rows.sort_by(|a, b| {
                b.1.calls_30d
                    .cmp(&a.1.calls_30d)
                    .then_with(|| b.1.calls_total.cmp(&a.1.calls_total))
                    .then_with(|| a.0.cmp(b.0))
            });
            rows.into_iter().map(|(k, v)| v.to_json(k)).collect()
        };
        json!({
            "sessions_scanned": self.sessions_scanned,
            "skills": sorted_vec(&self.skills),
            "mcp_tools": sorted_vec(&self.mcp_tools),
            "subagents": sorted_vec(&self.subagents),
        })
    }
}

/// Unquote a `transcript.jsonl` tool argument string which may be double-encoded as JSON
/// (e.g. `"\"/Users/.../SKILL.md\""` -> `/Users/.../SKILL.md`).
fn unquote_arg(val: &Value) -> Option<String> {
    let raw = val.as_str()?;
    let trimmed = raw.trim();
    if trimmed.starts_with('"')
        && trimmed.ends_with('"')
        && let Ok(Value::String(inner)) = serde_json::from_str::<Value>(trimmed)
    {
        return Some(inner);
    }
    Some(trimmed.to_string())
}

fn extract_skill_name(path_str: &str) -> Option<String> {
    let normalized = path_str.replace('\\', "/");
    if !normalized.ends_with("/SKILL.md") && normalized != "SKILL.md" {
        return None;
    }
    let parent = Path::new(&normalized).parent()?;
    let name = parent.file_name()?.to_string_lossy().trim().to_string();
    if name.is_empty() || name == "." || name == "/" {
        None
    } else {
        Some(name)
    }
}

fn parse_transcript_assets(
    path: &Path,
    cutoff_7d: &str,
    cutoff_30d: &str,
    days_cutoff: Option<&str>,
) -> AssetUsageStats {
    let Ok(file) = File::open(path) else {
        return AssetUsageStats::default();
    };
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut raw_buf = Vec::with_capacity(4096);
    let mut stats = AssetUsageStats::default();
    let mut matched_any = false;

    loop {
        raw_buf.clear();
        let Ok(n) = reader.read_until(b'\n', &mut raw_buf) else {
            break;
        };
        if n == 0 {
            break;
        }
        let line_cow = String::from_utf8_lossy(&raw_buf);
        let line = line_cow.trim();
        if line.is_empty() || !line.contains("PLANNER_RESPONSE") || !line.contains("tool_calls") {
            continue;
        }
        let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if entry.get("type").and_then(Value::as_str) != Some("PLANNER_RESPONSE") {
            continue;
        }
        let Some(created_at) = entry.get("created_at").and_then(Value::as_str) else {
            continue;
        };
        let Some(day) = parse_local_date(created_at) else {
            continue;
        };
        if let Some(min_day) = days_cutoff
            && day.as_str() < min_day
        {
            continue;
        }
        matched_any = true;
        let Some(tcs) = entry.get("tool_calls").and_then(Value::as_array) else {
            continue;
        };
        for tc in tcs {
            let Some(tname) = tc.get("name").and_then(Value::as_str) else {
                continue;
            };
            let Some(args) = tc.get("args").and_then(Value::as_object) else {
                continue;
            };
            match tname {
                "read_file" | "view_file" => {
                    let path_val = args
                        .get("Path")
                        .or_else(|| args.get("path"))
                        .or_else(|| args.get("AbsolutePath"));
                    if let Some(pv) = path_val
                        && let Some(p_str) = unquote_arg(pv)
                        && let Some(skill) = extract_skill_name(&p_str)
                    {
                        stats
                            .skills
                            .entry(skill)
                            .or_default()
                            .record(&day, cutoff_7d, cutoff_30d);
                    }
                }
                "call_mcp_tool" => {
                    let server = args
                        .get("ServerName")
                        .and_then(unquote_arg)
                        .unwrap_or_default();
                    let tool = args
                        .get("ToolName")
                        .and_then(unquote_arg)
                        .unwrap_or_default();
                    if !server.is_empty() && !tool.is_empty() {
                        let key = format!("{server}/{tool}");
                        stats
                            .mcp_tools
                            .entry(key)
                            .or_default()
                            .record(&day, cutoff_7d, cutoff_30d);
                    }
                }
                "invoke_subagent" => {
                    if let Some(t) = args.get("TypeName").and_then(unquote_arg)
                        && !t.is_empty()
                    {
                        stats
                            .subagents
                            .entry(t)
                            .or_default()
                            .record(&day, cutoff_7d, cutoff_30d);
                    }
                }
                _ => {}
            }
        }
    }

    if matched_any {
        stats.sessions_scanned = 1;
    }
    stats
}

pub fn collect_asset_usage(
    data_dir: &Path,
    exclude_subagents: bool,
    project_filter: &str,
    days_limit: Option<i64>,
) -> AssetUsageStats {
    collect_asset_usage_at(
        data_dir,
        exclude_subagents,
        project_filter,
        days_limit,
        today_local(),
    )
}

pub fn collect_asset_usage_at(
    data_dir: &Path,
    exclude_subagents: bool,
    project_filter: &str,
    days_limit: Option<i64>,
    today: CivilDate,
) -> AssetUsageStats {
    let brain_dir = data_dir.join("brain");
    let conv_meta = load_conversation_metadata(data_dir);
    let proj_q = project_filter.trim().to_lowercase();

    let cutoff_7d = today.add_days(-6).to_iso();
    let cutoff_30d = today.add_days(-29).to_iso();
    let days_cutoff: Option<String> = days_limit
        .filter(|&d| d > 0)
        .map(|d| today.add_days(-(d.saturating_sub(1))).to_iso());

    let mut paths: Vec<PathBuf> = Vec::new();
    if brain_dir.is_dir()
        && let Ok(rd) = fs::read_dir(&brain_dir)
    {
        for entry in rd.flatten() {
            let p = entry.path();
            if !p.is_dir() {
                continue;
            }
            let cid = entry.file_name().to_string_lossy().into_owned();
            let meta = conv_meta.get(&cid);
            if exclude_subagents && meta.is_some_and(|m| m.is_subagent) {
                continue;
            }
            if !proj_q.is_empty()
                && !meta.is_some_and(|m| m.workspace_uris.to_lowercase().contains(&proj_q))
            {
                continue;
            }
            let t = p
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            if t.is_file() {
                paths.push(t);
            }
        }
    }

    let partials: Vec<AssetUsageStats> = if paths.len() <= 1 {
        paths
            .iter()
            .map(|p| parse_transcript_assets(p, &cutoff_7d, &cutoff_30d, days_cutoff.as_deref()))
            .collect()
    } else {
        paths
            .par_iter()
            .map(|p| parse_transcript_assets(p, &cutoff_7d, &cutoff_30d, days_cutoff.as_deref()))
            .collect()
    };

    let mut agg = AssetUsageStats::default();
    for part in partials {
        agg.merge(part);
    }
    agg
}

fn render_section(
    title: &str,
    map: &BTreeMap<String, AssetCounts>,
    name_w: usize,
    limit: usize,
) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(format!(
        "  {BOLD}{C_TEXT}{title}{RESET} {C_MUTED}({} unique){RESET}",
        map.len()
    ));
    if map.is_empty() {
        lines.push(format!("    {C_MUTED}(none recorded){RESET}"));
        return lines;
    }
    lines.push(format!(
        "  {C_MUTED}{}   {:>5}  {:>5}  {:>6}  {:>10}{RESET}",
        pad_text("Name", name_w),
        "7d",
        "30d",
        "Total",
        "Last Used"
    ));
    let mut rows: Vec<(&String, &AssetCounts)> = map.iter().collect();
    rows.sort_by(|a, b| {
        b.1.calls_30d
            .cmp(&a.1.calls_30d)
            .then_with(|| b.1.calls_total.cmp(&a.1.calls_total))
            .then_with(|| a.0.cmp(b.0))
    });
    for (name, c) in rows.into_iter().take(limit) {
        let label = pad_text(&truncate_text(name, name_w), name_w);
        lines.push(format!(
            "  {C_TEXT}{label}{RESET}   {C_GREEN}{:>5}{RESET}  {C_TEXT}{:>5}{RESET}  {C_MUTED}{:>6}  {:>10}{RESET}",
            c.calls_7d, c.calls_30d, c.calls_total, c.last_used
        ));
    }
    lines
}

pub fn render_skills_report(stats: &AssetUsageStats, width: Option<usize>) -> String {
    let effective_w = resolve_effective_width(width);
    let name_w = effective_w.saturating_sub(36).clamp(16, 38);
    let mut lines = Vec::new();
    lines.push(format!(
        "{BOLD}{C_TITLE}ANTIGRAVITY SKILL / MCP / SUBAGENT STOCKTAKE{RESET} {C_MUTED}({} sessions){RESET}",
        stats.sessions_scanned
    ));
    lines.push(String::new());
    lines.extend(render_section(
        "Skills (SKILL.md reads)",
        &stats.skills,
        name_w,
        20,
    ));
    lines.push(String::new());
    lines.extend(render_section(
        "MCP Tools (call_mcp_tool)",
        &stats.mcp_tools,
        name_w,
        20,
    ));
    lines.push(String::new());
    lines.extend(render_section(
        "Subagents (invoke_subagent)",
        &stats.subagents,
        name_w,
        15,
    ));
    lines.join("\n")
}
