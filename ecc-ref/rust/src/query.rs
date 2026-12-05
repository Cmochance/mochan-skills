//! Fail-closed index reader, bilingual weighted search, L2 inspection, and status reporting.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde_json::{Value, json};

use crate::config::AppConfig;
use crate::indexer::{IndexEntry, MAX_LLMS_LINES, git_short_head};

#[derive(Debug, Clone, Default)]
pub struct FindOptions {
    pub query: Vec<String>,
    pub kind: Option<String>,
    pub compat: Option<String>,
    pub source: Option<String>,
    pub unmapped_only: bool,
    pub limit: usize,
    pub json: bool,
}

#[derive(Debug, Clone)]
pub struct ScoredEntry {
    pub score: i32,
    pub entry: IndexEntry,
}

pub fn load_index_entries(index_dir: &Path) -> Result<Vec<IndexEntry>, String> {
    let path = index_dir.join("index.jsonl");
    let meta = fs::symlink_metadata(&path).map_err(|_| {
        format!(
            "index not initialized at '{}'; run `ecc-ref index` first",
            path.display()
        )
    })?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "refusing to read symlinked index file '{}'",
            path.display()
        ));
    }
    let raw = fs::read_to_string(&path)
        .map_err(|e| format!("failed reading '{}': {e}", path.display()))?;
    let mut entries = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: Value = serde_json::from_str(trimmed).map_err(|e| {
            format!(
                "corrupted index line {} in '{}': {e} (rebuild with `ecc-ref index`)",
                idx + 1,
                path.display()
            )
        })?;
        let entry = IndexEntry::from_json(&val).map_err(|e| {
            format!(
                "invalid index record at line {} in '{}': {e} (rebuild with `ecc-ref index`)",
                idx + 1,
                path.display()
            )
        })?;
        entries.push(entry);
    }
    Ok(entries)
}

pub fn search_entries(entries: &[IndexEntry], opts: &FindOptions) -> Vec<ScoredEntry> {
    let raw_terms: Vec<String> = opts
        .query
        .iter()
        .flat_map(|q| q.split(|c: char| c.is_whitespace() || c == ',' || c == '/'))
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let expanded = expand_query_terms(&raw_terms);
    let kind_filter = opts.kind.as_deref().map(str::to_ascii_lowercase);
    let compat_filter = opts.compat.as_deref().map(str::to_ascii_lowercase);
    let source_filter = opts.source.as_deref().map(str::to_ascii_lowercase);
    let limit = if opts.limit == 0 { 5 } else { opts.limit };

    let mut scored = Vec::new();
    for entry in entries {
        if let Some(ref k) = kind_filter
            && entry.kind != *k
        {
            continue;
        }
        if let Some(ref c) = compat_filter
            && entry.agy_compat != *c
        {
            continue;
        }
        if let Some(ref s) = source_filter
            && entry.source != *s
        {
            continue;
        }
        if opts.unmapped_only && entry.local_equivalent.is_some() {
            continue;
        }

        if raw_terms.is_empty() {
            let base = compat_priority_bonus(&entry.agy_compat)
                + if entry.local_equivalent.is_some() {
                    5
                } else {
                    0
                };
            scored.push(ScoredEntry {
                score: base,
                entry: entry.clone(),
            });
            continue;
        }

        let score = score_entry(entry, &raw_terms, &expanded);
        if score > 0 {
            scored.push(ScoredEntry {
                score,
                entry: entry.clone(),
            });
        }
    }

    scored.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.entry.id.cmp(&b.entry.id))
    });
    scored.truncate(limit);
    scored
}

fn score_entry(entry: &IndexEntry, primary: &[String], expanded: &[String]) -> i32 {
    let id_l = entry.id.to_ascii_lowercase();
    let name_l = entry.name.to_ascii_lowercase();
    let path_l = entry.rel_path.to_ascii_lowercase();
    let sum_l = entry.summary.to_ascii_lowercase();
    let eq_l = entry
        .local_equivalent
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let tags_l: Vec<String> = entry.tags.iter().map(|t| t.to_ascii_lowercase()).collect();

    let mut total = 0i32;
    let mut primary_hits = 0usize;

    for term in primary {
        let mut term_score = 0i32;
        if id_l == *term || name_l == *term {
            term_score += 120;
        } else if id_l.ends_with(&format!(":{term}")) {
            term_score += 95;
        } else if name_l.contains(term) {
            term_score += 45;
        }
        if tags_l.iter().any(|t| t == term) {
            term_score += 35;
        } else if tags_l.iter().any(|t| t.contains(term)) {
            term_score += 20;
        }
        if path_l.contains(term) {
            term_score += 18;
        }
        if sum_l.contains(term) {
            term_score += 14;
        }
        if !eq_l.is_empty() && eq_l.contains(term) {
            term_score += 12;
        }
        if term_score > 0 {
            primary_hits += 1;
            total += term_score;
        }
    }

    // Synonym matches count as secondary signals (also enable pure-Chinese queries to match English entries).
    for syn in expanded {
        if primary.contains(syn) {
            continue;
        }
        if name_l.contains(syn) || tags_l.iter().any(|t| t == syn) {
            total += 16;
        } else if path_l.contains(syn) || sum_l.contains(syn) {
            total += 8;
        }
    }

    if total == 0 {
        return 0;
    }

    // Multi-term bonus when every primary term matches directly.
    if primary.len() > 1 && primary_hits == primary.len() {
        total += 30;
    }

    total + compat_priority_bonus(&entry.agy_compat)
}

fn compat_priority_bonus(compat: &str) -> i32 {
    match compat {
        "direct" => 8,
        "adapt-rust" => 6,
        "checklist-only" => 2,
        _ => 0,
    }
}

fn expand_query_terms(terms: &[String]) -> Vec<String> {
    const MAP: &[(&str, &[&str])] = &[
        ("密钥", &["secret", "credential", "api_key", "token"]),
        ("凭据", &["secret", "credential", "token"]),
        (
            "护栏",
            &["guard", "protect", "hook", "no-verify", "gateguard"],
        ),
        ("钩子", &["hook", "pretooluse"]),
        ("记忆", &["memory", "vault", "handoff"]),
        ("持续学习", &["continuous-learning", "instinct", "observer"]),
        ("学习", &["continuous-learning", "instinct"]),
        ("审查", &["review", "audit", "code-review"]),
        ("审计", &["audit", "security", "agentshield", "stocktake"]),
        ("压缩", &["compact", "strategic-compact", "context"]),
        ("画布", &["canvas", "plan-canvas", "ui-canvas"]),
        ("测试", &["tdd", "test", "verify", "coverage"]),
        ("验收", &["verification-loop", "verify"]),
        ("安全", &["security", "shield", "supply-chain", "ioc"]),
        ("供应链", &["supply-chain", "ioc"]),
        ("提交", &["commit", "no-verify", "git"]),
        ("配置", &["config-protection", "config-health"]),
        ("健康", &["config-health", "skills-health", "doctor"]),
    ];

    let mut out: BTreeSet<String> = BTreeSet::new();
    for t in terms {
        out.insert(t.clone());
        for (zh, syns) in MAP {
            if t.contains(zh) {
                for s in *syns {
                    out.insert((*s).to_string());
                }
            }
        }
    }
    out.into_iter().collect()
}

pub fn agy_guidance_for(entry: &IndexEntry) -> &'static str {
    match entry.agy_compat.as_str() {
        "direct" => {
            "可直接参考或清洗适配：剥离 Claude 专属路径/命令与操纵性注入后收录，保留上游 Reference 归属。"
        }
        "adapt-rust" => {
            "热路径/护栏/脚本优先 Rust 重写（遵循 mochan-skills Rust 优先规范），完整移植其安全边界与回归测试用例。"
        }
        "checklist-only" => {
            "#1890 4x 扣费已回滚，但因 #1886 及上下文预算约束，默认仅提炼 checklist 融入 Skill/规则；仅在需要固定只读工具集或强上下文隔离时精选极少数专用 Agent。"
        }
        _ => "含宿主耦合（Claude/Codex 等专属机制），仅作流程与架构思想参考，勿直接照搬脚本。",
    }
}

pub fn find_by_id<'a>(entries: &'a [IndexEntry], query_id: &str) -> Result<&'a IndexEntry, String> {
    if let Some(exact) = entries.iter().find(|e| e.id == query_id) {
        return Ok(exact);
    }
    let lower = query_id.to_ascii_lowercase();
    let suffix = format!(":{lower}");
    let matches: Vec<&IndexEntry> = entries
        .iter()
        .filter(|e| {
            e.id.to_ascii_lowercase() == lower || e.id.to_ascii_lowercase().ends_with(&suffix)
        })
        .collect();
    match matches.len() {
        0 => Err(format!(
            "entry '{query_id}' not found (try `ecc-ref find \"{query_id}\"`)"
        )),
        1 => Ok(matches[0]),
        _ => {
            let list: Vec<&str> = matches.iter().map(|e| e.id.as_str()).collect();
            Err(format!(
                "ambiguous id '{query_id}'; specify full id: {}",
                list.join(", ")
            ))
        }
    }
}

pub fn format_find_output(
    results: &[ScoredEntry],
    total_indexed: usize,
    as_json: bool,
) -> Result<String, String> {
    if as_json {
        let payload = json!({
            "total_indexed": total_indexed,
            "returned": results.len(),
            "results": results.iter().map(|r| json!({
                "score": r.score,
                "entry": r.entry.to_json(),
            })).collect::<Vec<_>>(),
        });
        return serde_json::to_string_pretty(&payload)
            .map_err(|e| format!("JSON serialize failed: {e}"));
    }

    if results.is_empty() {
        return Ok(format!(
            "No matches across {total_indexed} indexed entries. Try broader keywords or run `ecc-ref status`.\n"
        ));
    }

    let mut out = format!(
        "Top {} match(es) across {total_indexed} entries:\n",
        results.len()
    );
    for (i, item) in results.iter().enumerate() {
        let e = &item.entry;
        let eq_tag = match &e.local_equivalent {
            Some(eq) => format!(" | local: {eq}"),
            None => " | local: [NONE]".to_string(),
        };
        out.push_str(&format!(
            "{}. {} [{} | {}]{}\n   {}\n   path: {} ({} lines)\n",
            i + 1,
            e.id,
            e.kind,
            e.agy_compat,
            eq_tag,
            e.summary,
            e.rel_path,
            e.line_count
        ));
    }
    Ok(out)
}

pub fn format_show_output(entry: &IndexEntry, as_json: bool) -> Result<String, String> {
    let reference = format!(
        "Reference: {}@{} ({}, {})",
        entry.repo, entry.commit, entry.rel_path, entry.license
    );
    let guidance = agy_guidance_for(entry);
    if as_json {
        let payload = json!({
            "entry": entry.to_json(),
            "reference": reference,
            "agy_guidance": guidance,
        });
        return serde_json::to_string_pretty(&payload)
            .map_err(|e| format!("JSON serialize failed: {e}"));
    }
    let eq = entry
        .local_equivalent
        .as_deref()
        .unwrap_or("none (candidate for new adoption/port)");
    Ok(format!(
        "ID:               {}\nName:             {}\nKind / Compat:    {} | {}\nLocal Equivalent: {}\nSource / License: {}@{} ({})\nAbs Path:         {} ({} lines)\nTags:             {}\nSummary:          {}\nGuidance:         {}\nAttribution:      {}\n",
        entry.id,
        entry.name,
        entry.kind,
        entry.agy_compat,
        eq,
        entry.repo,
        entry.commit,
        entry.license,
        entry.abs_path,
        entry.line_count,
        entry.tags.join(", "),
        entry.summary,
        guidance,
        reference
    ))
}

pub fn format_status_output(cfg: &AppConfig, as_json: bool) -> Result<String, String> {
    let meta_path = cfg.index_dir.join("meta.json");
    let llms_path = cfg.index_dir.join("llms.txt");
    let index_exists = cfg.index_dir.join("index.jsonl").is_file() && meta_path.is_file();

    let meta_val: Option<Value> = if meta_path.is_file() {
        fs::read_to_string(&meta_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
    } else {
        None
    };

    let mut source_rows = Vec::new();
    for s in &cfg.sources {
        let exists = s.path.is_dir();
        let live_head = if exists {
            git_short_head(&s.path)
        } else {
            "missing".to_string()
        };
        let indexed_head = meta_val
            .as_ref()
            .and_then(|m| m.get("sources"))
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|x| x.get("id").and_then(Value::as_str) == Some(s.id.as_str()))
            })
            .and_then(|x| x.get("commit"))
            .and_then(Value::as_str)
            .unwrap_or("-");
        let state = if !exists {
            "MISSING_REPO"
        } else if !index_exists {
            "UNINITIALIZED"
        } else if live_head != indexed_head {
            "STALE"
        } else {
            "FRESH"
        };
        source_rows.push(json!({
            "id": s.id,
            "repo": s.repo,
            "path": s.path.display().to_string(),
            "enabled": s.enabled,
            "live_head": live_head,
            "indexed_head": indexed_head,
            "state": state,
        }));
    }

    let llms_lines = fs::read_to_string(&llms_path)
        .map(|s| s.lines().count())
        .unwrap_or(0);

    if as_json {
        let payload = json!({
            "index_dir": cfg.index_dir.display().to_string(),
            "llms_path": llms_path.display().to_string(),
            "llms_lines": llms_lines,
            "llms_budget": MAX_LLMS_LINES,
            "initialized": index_exists,
            "meta": meta_val,
            "sources": source_rows,
        });
        return serde_json::to_string_pretty(&payload)
            .map_err(|e| format!("JSON serialize failed: {e}"));
    }

    let mut out = format!(
        "index_dir: {}\nllms.txt:  {} ({}/{} lines)\n",
        cfg.index_dir.display(),
        llms_path.display(),
        llms_lines,
        MAX_LLMS_LINES
    );
    if let Some(m) = &meta_val {
        let total = m.get("total_entries").and_then(Value::as_u64).unwrap_or(0);
        let kinds = map_to_inline(m.get("by_kind"));
        let compats = map_to_inline(m.get("by_compat"));
        out.push_str(&format!("total:     {total} entries\n"));
        out.push_str(&format!("by_kind:   {kinds}\n"));
        out.push_str(&format!("by_compat: {compats}\n"));
    } else {
        out.push_str("status:    UNINITIALIZED (run `ecc-ref index`)\n");
    }
    out.push_str("sources:\n");
    for row in &source_rows {
        out.push_str(&format!(
            "  - {} [{}] live={} indexed={} ({})\n",
            row["id"].as_str().unwrap_or(""),
            row["state"].as_str().unwrap_or(""),
            row["live_head"].as_str().unwrap_or("-"),
            row["indexed_head"].as_str().unwrap_or("-"),
            row["path"].as_str().unwrap_or(""),
        ));
    }
    Ok(out)
}

fn map_to_inline(val: Option<&Value>) -> String {
    let Some(obj) = val.and_then(Value::as_object) else {
        return "-".to_string();
    };
    let ordered: BTreeMap<&String, u64> = obj
        .iter()
        .map(|(k, v)| (k, v.as_u64().unwrap_or(0)))
        .collect();
    ordered
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(", ")
}
