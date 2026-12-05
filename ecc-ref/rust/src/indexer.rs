//! Offline multi-source scanner, metadata extractor, and atomic index/llms.txt writer.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::config::{AppConfig, SourceConfig};

pub const MAX_LLMS_LINES: usize = 80;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexEntry {
    pub id: String,
    pub source: String,
    pub repo: String,
    pub commit: String,
    pub license: String,
    pub kind: String,
    pub name: String,
    pub summary: String,
    pub tags: Vec<String>,
    pub agy_compat: String,
    pub local_equivalent: Option<String>,
    pub rel_path: String,
    pub abs_path: String,
    pub line_count: usize,
}

impl IndexEntry {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "source": self.source,
            "repo": self.repo,
            "commit": self.commit,
            "license": self.license,
            "kind": self.kind,
            "name": self.name,
            "summary": self.summary,
            "tags": self.tags,
            "agy_compat": self.agy_compat,
            "local_equivalent": self.local_equivalent,
            "rel_path": self.rel_path,
            "abs_path": self.abs_path,
            "line_count": self.line_count,
        })
    }

    pub fn from_json(v: &Value) -> Result<Self, String> {
        let obj = v
            .as_object()
            .ok_or_else(|| "index entry must be a JSON object".to_string())?;
        let get_str = |k: &str| -> Result<String, String> {
            obj.get(k)
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| format!("missing string field '{k}'"))
        };
        let tags = obj
            .get("tags")
            .and_then(Value::as_array)
            .ok_or_else(|| "missing array field 'tags'".to_string())?
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        let local_equivalent = match obj.get("local_equivalent") {
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            _ => None,
        };
        let line_count = obj.get("line_count").and_then(Value::as_u64).unwrap_or(0) as usize;
        Ok(Self {
            id: get_str("id")?,
            source: get_str("source")?,
            repo: get_str("repo")?,
            commit: get_str("commit")?,
            license: get_str("license")?,
            kind: get_str("kind")?,
            name: get_str("name")?,
            summary: get_str("summary")?,
            tags,
            agy_compat: get_str("agy_compat")?,
            local_equivalent,
            rel_path: get_str("rel_path")?,
            abs_path: get_str("abs_path")?,
            line_count,
        })
    }
}

#[derive(Debug, Clone)]
pub struct SourceMeta {
    pub id: String,
    pub repo: String,
    pub branch: String,
    pub commit: String,
    pub path: String,
    pub entry_count: usize,
}

#[derive(Debug, Clone)]
pub struct BuildStats {
    pub built_at_epoch: u64,
    pub sources: Vec<SourceMeta>,
    pub total_entries: usize,
    pub by_kind: BTreeMap<String, usize>,
    pub by_compat: BTreeMap<String, usize>,
    pub llms_lines: usize,
}

pub fn build_index(cfg: &AppConfig, only_source: Option<&str>) -> Result<BuildStats, String> {
    fs::create_dir_all(&cfg.index_dir)
        .map_err(|e| format!("cannot create index dir '{}': {e}", cfg.index_dir.display()))?;

    let filter_lower = only_source.map(str::to_ascii_lowercase);
    let mut entries = Vec::new();
    let mut sources_meta = Vec::new();

    // When re-indexing a single source, preserve previously indexed entries & metadata for other sources.
    if let Some(ref flt) = filter_lower {
        if let Ok(existing) = crate::query::load_index_entries(&cfg.index_dir) {
            for e in existing {
                if !e.source.eq_ignore_ascii_case(flt) {
                    entries.push(e);
                }
            }
        }
        if let Ok(meta_raw) = fs::read_to_string(cfg.index_dir.join("meta.json"))
            && let Ok(meta_val) = serde_json::from_str::<Value>(&meta_raw)
            && let Some(arr) = meta_val.get("sources").and_then(Value::as_array)
        {
            for item in arr {
                let Some(id) = item.get("id").and_then(Value::as_str) else {
                    continue;
                };
                if id.eq_ignore_ascii_case(flt) {
                    continue;
                }
                sources_meta.push(SourceMeta {
                    id: id.to_string(),
                    repo: item
                        .get("repo")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    branch: item
                        .get("branch")
                        .and_then(Value::as_str)
                        .unwrap_or("main")
                        .to_string(),
                    commit: item
                        .get("commit")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .to_string(),
                    path: item
                        .get("path")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    entry_count: item.get("entry_count").and_then(Value::as_u64).unwrap_or(0)
                        as usize,
                });
            }
        }
    }

    let mut matched_any = false;
    for src in &cfg.sources {
        if !src.enabled {
            continue;
        }
        if let Some(ref flt) = filter_lower
            && !src.id.eq_ignore_ascii_case(flt)
        {
            continue;
        }
        if !src.path.is_dir() {
            return Err(format!(
                "source '{}' directory not found: '{}' (clone upstream repo first)",
                src.id,
                src.path.display()
            ));
        }
        matched_any = true;
        let commit = git_short_head(&src.path);
        let before = entries.len();
        scan_source(src, &commit, &cfg.local_equivalents, &mut entries)?;
        let count = entries.len() - before;
        sources_meta.push(SourceMeta {
            id: src.id.clone(),
            repo: src.repo.clone(),
            branch: src.branch.clone(),
            commit,
            path: src.path.display().to_string(),
            entry_count: count,
        });
    }

    if !matched_any || sources_meta.is_empty() {
        return Err("no enabled matching sources found to index".to_string());
    }
    sources_meta.sort_by(|a, b| a.id.cmp(&b.id));

    entries.sort_by(|a, b| a.id.cmp(&b.id));
    entries.dedup_by(|a, b| a.id == b.id);

    let mut by_kind: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_compat: BTreeMap<String, usize> = BTreeMap::new();
    for e in &entries {
        *by_kind.entry(e.kind.clone()).or_insert(0) += 1;
        *by_compat.entry(e.agy_compat.clone()).or_insert(0) += 1;
    }

    let built_at_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let mut jsonl = String::with_capacity(entries.len() * 256);
    for e in &entries {
        let line = serde_json::to_string(&e.to_json())
            .map_err(|err| format!("failed to serialize index entry '{}': {err}", e.id))?;
        jsonl.push_str(&line);
        jsonl.push('\n');
    }
    atomic_write(&cfg.index_dir.join("index.jsonl"), jsonl.as_bytes())?;

    let llms_text = render_llms_txt(&sources_meta, &entries, &by_kind, &by_compat);
    let llms_lines = llms_text.lines().count();
    if llms_lines > MAX_LLMS_LINES {
        return Err(format!(
            "internal invariant failed: llms.txt has {llms_lines} lines (> {MAX_LLMS_LINES})"
        ));
    }
    atomic_write(&cfg.index_dir.join("llms.txt"), llms_text.as_bytes())?;

    let meta_json = json!({
        "schema": "ecc-ref.index.v1",
        "built_at_epoch": built_at_epoch,
        "total_entries": entries.len(),
        "llms_lines": llms_lines,
        "by_kind": by_kind,
        "by_compat": by_compat,
        "sources": sources_meta.iter().map(|s| json!({
            "id": s.id,
            "repo": s.repo,
            "branch": s.branch,
            "commit": s.commit,
            "path": s.path,
            "entry_count": s.entry_count,
        })).collect::<Vec<_>>(),
    });
    let meta_str = serde_json::to_string_pretty(&meta_json)
        .map_err(|e| format!("failed serializing meta.json: {e}"))?;
    atomic_write(&cfg.index_dir.join("meta.json"), meta_str.as_bytes())?;

    Ok(BuildStats {
        built_at_epoch,
        sources: sources_meta,
        total_entries: entries.len(),
        by_kind,
        by_compat,
        llms_lines,
    })
}

pub fn git_short_head(repo_path: &Path) -> String {
    Command::new("git")
        .args([
            "-C",
            &repo_path.to_string_lossy(),
            "rev-parse",
            "--short",
            "HEAD",
        ])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

fn scan_source(
    src: &SourceConfig,
    commit: &str,
    local_eq: &BTreeMap<String, String>,
    out: &mut Vec<IndexEntry>,
) -> Result<(), String> {
    let root = fs::canonicalize(&src.path).unwrap_or_else(|_| src.path.clone());

    // 1. skills/*/SKILL.md
    let skills_dir = root.join("skills");
    if skills_dir.is_dir() {
        for entry in read_dir_sorted(&skills_dir)? {
            if !entry.is_dir() {
                continue;
            }
            let skill_md = entry.join("SKILL.md");
            if skill_md.is_file() {
                let slug = file_name_str(&entry);
                push_markdown_entry(src, &root, commit, "skill", &slug, &skill_md, local_eq, out);
            }
        }
    }

    // 2. agents/*.md
    let agents_dir = root.join("agents");
    if agents_dir.is_dir() {
        for entry in read_dir_sorted(&agents_dir)? {
            if is_md_file(&entry) {
                let slug = stem_str(&entry);
                push_markdown_entry(
                    src,
                    &root,
                    commit,
                    "agent-checklist",
                    &slug,
                    &entry,
                    local_eq,
                    out,
                );
            }
        }
    }

    // 3. rules/<lang>/*.md
    let rules_dir = root.join("rules");
    if rules_dir.is_dir() {
        for group in read_dir_sorted(&rules_dir)? {
            if !group.is_dir() {
                continue;
            }
            let lang = file_name_str(&group);
            for f in read_dir_sorted(&group)? {
                if is_md_file(&f) {
                    let slug = format!("{lang}/{}", stem_str(&f));
                    push_markdown_entry(src, &root, commit, "rule", &slug, &f, local_eq, out);
                }
            }
        }
    }

    // 4. commands/*.md
    let commands_dir = root.join("commands");
    if commands_dir.is_dir() {
        for f in read_dir_sorted(&commands_dir)? {
            if is_md_file(&f) {
                let slug = stem_str(&f);
                push_markdown_entry(src, &root, commit, "command", &slug, &f, local_eq, out);
            }
        }
    }

    // 5. hooks: scripts/hooks/*, .antigravity-plugin/*, hooks/hooks.json
    let hooks_scripts = root.join("scripts/hooks");
    if hooks_scripts.is_dir() {
        for f in read_dir_sorted(&hooks_scripts)? {
            if is_script_file(&f) {
                let slug = stem_str(&f);
                push_script_entry(src, &root, commit, "hook", &slug, &f, local_eq, out);
            }
        }
    }
    let agy_plugin = root.join(".antigravity-plugin");
    if agy_plugin.is_dir() {
        for f in read_dir_sorted(&agy_plugin)? {
            if f.is_file() {
                let slug = format!("antigravity-plugin/{}", stem_str(&f));
                push_script_entry(src, &root, commit, "hook", &slug, &f, local_eq, out);
            }
        }
    }
    let root_hooks = root.join("hooks/hooks.json");
    if root_hooks.is_file() {
        push_script_entry(
            src,
            &root,
            commit,
            "hook",
            "hooks-manifest",
            &root_hooks,
            local_eq,
            out,
        );
    }

    // 6. scripts/*.{js,mjs,py,sh} and scripts/ci/* and scripts/antigravity/*
    for sub in ["scripts", "scripts/ci", "scripts/antigravity"] {
        let dir = root.join(sub);
        if !dir.is_dir() {
            continue;
        }
        for f in read_dir_sorted(&dir)? {
            if is_script_file(&f) {
                let base_slug = stem_str(&f);
                let slug = if sub == "scripts" {
                    base_slug
                } else {
                    let prefix = sub.strip_prefix("scripts/").unwrap_or(sub);
                    format!("{prefix}/{base_slug}")
                };
                push_script_entry(src, &root, commit, "script", &slug, &f, local_eq, out);
            }
        }
    }

    // 7. docs/design/*.md and docs/architecture/*.md
    for sub in ["docs/design", "docs/architecture"] {
        let dir = root.join(sub);
        if !dir.is_dir() {
            continue;
        }
        for f in read_dir_sorted(&dir)? {
            if is_md_file(&f) {
                let slug = stem_str(&f);
                push_markdown_entry(src, &root, commit, "design-doc", &slug, &f, local_eq, out);
            }
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn push_markdown_entry(
    src: &SourceConfig,
    root: &Path,
    commit: &str,
    kind: &str,
    slug: &str,
    path: &Path,
    local_eq: &BTreeMap<String, String>,
    out: &mut Vec<IndexEntry>,
) {
    let Ok(content) = fs::read_to_string(path) else {
        return;
    };
    let line_count = content.lines().count();
    let (fm_name, fm_desc, heading, first_para) = parse_markdown_meta(&content);
    let name = fm_name
        .filter(|s| !s.is_empty())
        .or(heading)
        .unwrap_or_else(|| slug.to_string());
    let summary = fm_desc
        .filter(|s| !s.is_empty())
        .or(first_para)
        .unwrap_or_else(|| name.clone());
    let summary = truncate_single_line(&summary, 220);

    let rel_path = path
        .strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    let id = format!("{}:{kind}:{slug}", src.id);
    let agy_compat = classify_agy_compat(kind, slug, &rel_path, &summary);
    let local_equivalent = resolve_local_equivalent(slug, &name, local_eq);
    let tags = build_tags(kind, slug, &name, &summary, &rel_path);

    out.push(IndexEntry {
        id,
        source: src.id.clone(),
        repo: src.repo.clone(),
        commit: commit.to_string(),
        license: src.license.clone(),
        kind: kind.to_string(),
        name,
        summary,
        tags,
        agy_compat,
        local_equivalent,
        rel_path,
        abs_path: path.display().to_string(),
        line_count,
    });
}

#[allow(clippy::too_many_arguments)]
fn push_script_entry(
    src: &SourceConfig,
    root: &Path,
    commit: &str,
    kind: &str,
    slug: &str,
    path: &Path,
    local_eq: &BTreeMap<String, String>,
    out: &mut Vec<IndexEntry>,
) {
    let Ok(content) = fs::read_to_string(path) else {
        return;
    };
    let line_count = content.lines().count();
    let summary = extract_script_summary(&content, slug);
    let summary = truncate_single_line(&summary, 220);
    let rel_path = path
        .strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    let id = format!("{}:{kind}:{slug}", src.id);
    let agy_compat = classify_agy_compat(kind, slug, &rel_path, &summary);
    let local_equivalent = resolve_local_equivalent(slug, slug, local_eq);
    let tags = build_tags(kind, slug, slug, &summary, &rel_path);

    out.push(IndexEntry {
        id,
        source: src.id.clone(),
        repo: src.repo.clone(),
        commit: commit.to_string(),
        license: src.license.clone(),
        kind: kind.to_string(),
        name: slug.to_string(),
        summary,
        tags,
        agy_compat,
        local_equivalent,
        rel_path,
        abs_path: path.display().to_string(),
        line_count,
    });
}

/// Parse leading YAML frontmatter (`name`, `description`) plus fallback H1 heading and first paragraph.
pub fn parse_markdown_meta(
    content: &str,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    let clean = content.strip_prefix('\u{FEFF}').unwrap_or(content);
    let mut lines: Vec<&str> = clean.lines().collect();
    let mut fm_name = None;
    let mut fm_desc = None;

    if lines.first().map(|l| l.trim()) == Some("---")
        && let Some(end_idx) = lines.iter().skip(1).position(|l| l.trim() == "---")
    {
        let fm_lines = &lines[1..=end_idx];
        let parsed = parse_frontmatter_kv(fm_lines);
        fm_name = parsed.get("name").cloned();
        fm_desc = parsed.get("description").cloned();
        lines = lines[(end_idx + 2)..].to_vec();
    }

    let mut heading = None;
    let mut para_lines = Vec::new();
    let mut in_code_fence = false;

    for raw in lines {
        let t = raw.trim();
        if t.starts_with("```") {
            in_code_fence = !in_code_fence;
            continue;
        }
        if in_code_fence {
            continue;
        }
        if t.is_empty() {
            if !para_lines.is_empty() {
                break;
            }
            continue;
        }
        if heading.is_none()
            && let Some(h) = t.strip_prefix("# ")
        {
            heading = Some(h.trim().to_string());
            continue;
        }
        if t.starts_with('#') || t.starts_with("<!--") || t.starts_with('<') || t.starts_with('|') {
            continue;
        }
        let cleaned = t.trim_start_matches('>').trim();
        if !cleaned.is_empty() {
            para_lines.push(cleaned);
            if para_lines.len() >= 3 {
                break;
            }
        }
    }

    let first_para = if para_lines.is_empty() {
        None
    } else {
        Some(para_lines.join(" "))
    };
    (fm_name, fm_desc, heading, first_para)
}

fn parse_frontmatter_kv(fm_lines: &[&str]) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let mut i = 0;
    while i < fm_lines.len() {
        let line = fm_lines[i];
        if line.starts_with(' ') || line.starts_with('\t') || line.trim().is_empty() {
            i += 1;
            continue;
        }
        let Some((k, v_raw)) = line.split_once(':') else {
            i += 1;
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v_raw.trim();
        if matches!(val, ">" | ">-" | ">+" | "|" | "|-" | "|+") {
            let mut block = Vec::new();
            i += 1;
            while i < fm_lines.len() {
                let next = fm_lines[i];
                if next.starts_with(' ') || next.starts_with('\t') {
                    block.push(next.trim());
                    i += 1;
                } else if next.trim().is_empty() {
                    i += 1;
                } else {
                    break;
                }
            }
            map.insert(key, block.join(" "));
            continue;
        }
        let unquoted = strip_quotes(val);
        map.insert(key, unquoted.to_string());
        i += 1;
    }
    map
}

fn strip_quotes(s: &str) -> &str {
    let t = s.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
    {
        &t[1..t.len() - 1]
    } else {
        t
    }
}

pub fn extract_script_summary(content: &str, fallback_slug: &str) -> String {
    let clean = content.strip_prefix('\u{FEFF}').unwrap_or(content);
    let mut picked = Vec::new();
    let mut in_js_block = false;
    let mut in_py_doc = false;

    for raw in clean.lines().take(50) {
        let t = raw.trim();
        if t.is_empty() || t.starts_with("#!") || t == "'use strict';" || t == "\"use strict\";" {
            if !picked.is_empty() {
                break;
            }
            continue;
        }
        if t.starts_with("/**") || t.starts_with("/*") {
            in_js_block = true;
            let body = t
                .trim_start_matches("/**")
                .trim_start_matches("/*")
                .trim_end_matches("*/")
                .trim();
            if !body.is_empty() {
                picked.push(body.to_string());
            }
            if t.ends_with("*/") {
                in_js_block = false;
                if !picked.is_empty() {
                    break;
                }
            }
            continue;
        }
        if in_js_block {
            if t.ends_with("*/") {
                let body = t.trim_end_matches("*/").trim_start_matches('*').trim();
                if !body.is_empty() {
                    picked.push(body.to_string());
                }
                break;
            }
            let body = t.trim_start_matches('*').trim();
            if body.starts_with("Usage:")
                || body.starts_with("Exit codes:")
                || body.starts_with('@')
            {
                if !picked.is_empty() {
                    break;
                }
                continue;
            }
            if !body.is_empty() {
                picked.push(body.to_string());
                if picked.len() >= 3 {
                    break;
                }
            }
            continue;
        }
        if t.starts_with("\"\"\"") || t.starts_with("'''") {
            let delim = if t.starts_with("\"\"\"") {
                "\"\"\""
            } else {
                "'''"
            };
            let rest = &t[3..];
            if let Some(end) = rest.find(delim) {
                let inner = rest[..end].trim();
                if !inner.is_empty() {
                    picked.push(inner.to_string());
                }
                break;
            }
            in_py_doc = true;
            if !rest.trim().is_empty() {
                picked.push(rest.trim().to_string());
            }
            continue;
        }
        if in_py_doc {
            if t.contains("\"\"\"") || t.contains("'''") {
                break;
            }
            if !t.is_empty() {
                picked.push(t.to_string());
                if picked.len() >= 3 {
                    break;
                }
            }
            continue;
        }
        if let Some(c) = t.strip_prefix("//").or_else(|| t.strip_prefix('#')) {
            let body = c.trim();
            if !body.is_empty() && !body.starts_with("eslint") {
                picked.push(body.to_string());
                if picked.len() >= 3 {
                    break;
                }
            }
            continue;
        }
        // JSON manifest description field
        if t.contains("\"description\"")
            && let Some((_, rhs)) = t.split_once(':')
        {
            let cleaned = rhs.trim().trim_end_matches(',');
            let unq = strip_quotes(cleaned);
            if !unq.is_empty() {
                return unq.to_string();
            }
        }
        if !picked.is_empty() {
            break;
        }
    }

    if picked.is_empty() {
        format!("Upstream script/config: {fallback_slug}")
    } else {
        picked.join(" — ")
    }
}

pub fn classify_agy_compat(kind: &str, slug: &str, rel_path: &str, summary: &str) -> String {
    let lower_slug = slug.to_ascii_lowercase();
    let lower_sum = summary.to_ascii_lowercase();
    match kind {
        "agent-checklist" => "checklist-only".to_string(),
        "hook" => "adapt-rust".to_string(),
        "command" => {
            if lower_slug.contains("plan-canvas") || lower_slug.contains("ui-canvas") {
                "direct".to_string()
            } else {
                "claude-only".to_string()
            }
        }
        "design-doc" | "rule" => "direct".to_string(),
        "script" => {
            if lower_slug.contains("plan-canvas")
                || lower_slug.contains("ui-canvas")
                || lower_slug.contains("scan-supply-chain")
                || lower_slug.contains("validate-skills")
                || lower_slug.contains("skills-health")
                || lower_slug.contains("harness-audit")
            {
                "direct".to_string()
            } else if lower_slug.contains("memory")
                || lower_slug.contains("config-health")
                || lower_slug.contains("gateguard")
                || lower_slug.contains("antigravity")
                || lower_slug.contains("eval-harness")
            {
                "adapt-rust".to_string()
            } else if lower_slug.contains("codex")
                || lower_slug.contains("grok")
                || lower_slug.contains("qwen")
                || lower_slug.contains("gemini-adapt")
            {
                "claude-only".to_string()
            } else {
                "adapt-rust".to_string()
            }
        }
        "skill" => {
            if lower_slug.contains("continuous-learning") {
                "adapt-rust".to_string()
            } else if lower_sum.contains("claude code only") || rel_path.contains("claude-only") {
                "claude-only".to_string()
            } else {
                "direct".to_string()
            }
        }
        _ => "direct".to_string(),
    }
}

fn resolve_local_equivalent(
    slug: &str,
    name: &str,
    local_eq: &BTreeMap<String, String>,
) -> Option<String> {
    let leaf = slug.rsplit('/').next().unwrap_or(slug).to_ascii_lowercase();
    let full = slug.to_ascii_lowercase();
    let lname = name.to_ascii_lowercase();
    for key in [&full, &leaf, &lname] {
        if let Some(v) = local_eq.get(key) {
            return Some(v.clone());
        }
    }
    None
}

fn build_tags(kind: &str, slug: &str, name: &str, summary: &str, rel_path: &str) -> Vec<String> {
    let mut tags: BTreeSet<String> = BTreeSet::new();
    tags.insert(kind.to_string());
    let hay = format!("{slug} {name} {summary} {rel_path}").to_ascii_lowercase();

    for tok in slug
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| s.len() >= 2)
    {
        tags.insert(tok.to_ascii_lowercase());
    }

    // Bilingual domain tag enrichment for Chinese + English recall.
    const SYNONYMS: &[(&[&str], &[&str])] = &[
        (
            &["secret", "credential", "api_key", "token", "private key"],
            &["密钥", "凭据", "防泄漏", "secret"],
        ),
        (
            &[
                "guard",
                "protect",
                "no-verify",
                "hook",
                "gateguard",
                "shield",
            ],
            &["护栏", "拦截", "钩子", "guardrail", "hook"],
        ),
        (
            &["memory", "vault", "handoff", "persist"],
            &["记忆", "持久化", "交接", "memory", "vault"],
        ),
        (
            &["instinct", "continuous-learning", "homunculus", "observer"],
            &["持续学习", "本能", "经验沉淀", "instinct", "learning"],
        ),
        (
            &["review", "audit", "stocktake", "lint", "quality"],
            &["审查", "审计", "代码质量", "review", "audit"],
        ),
        (
            &["compact", "context", "budget", "window"],
            &["压缩", "上下文", "预算", "compact", "context"],
        ),
        (
            &["canvas", "mockup", "preview", "viewport"],
            &["画布", "预览", "原型", "canvas"],
        ),
        (
            &["tdd", "test", "coverage", "verify", "verification"],
            &["测试", "覆盖率", "验收", "tdd", "verify"],
        ),
        (
            &["security", "owasp", "xss", "sql", "supply-chain", "ioc"],
            &["安全", "供应链", "漏洞", "security"],
        ),
        (
            &["search-first", "research", "retrieval"],
            &["先查后用", "检索", "调研", "search"],
        ),
        (&["rust", "cargo", "clippy"], &["rust", "cargo"]),
        (
            &["worktree", "git", "commit", "branch"],
            &["git", "提交", "分支"],
        ),
        (&["antigravity", "agy"], &["antigravity", "agy"]),
    ];

    for (triggers, add_tags) in SYNONYMS {
        if triggers.iter().any(|t| hay.contains(t)) {
            for t in *add_tags {
                tags.insert((*t).to_string());
            }
        }
    }

    tags.into_iter().take(24).collect()
}

fn render_llms_txt(
    sources: &[SourceMeta],
    entries: &[IndexEntry],
    by_kind: &BTreeMap<String, usize>,
    by_compat: &BTreeMap<String, usize>,
) -> String {
    let mut lines: Vec<String> = vec![
        "# ECC-Ref — Local Upstream Reference Atlas (L0 Routing Table)".to_string(),
        String::new(),
        "Three-tier offline lookup (L0 this file <=80 lines -> L1 `ecc-ref find` -> L2 `ecc-ref show <id>`).".to_string(),
        "Decision order: Absorb (enhance local_equivalent) -> Port-to-Rust (hot paths/hooks) -> Adopt (clean docs/CLIs) -> Build-Clean.".to_string(),
        String::new(),
        "## Lookup Protocol".to_string(),
        "1. Run `ecc-ref find \"<keywords>\"` before building/upgrading any Skill, Plugin, Hook, Rule, MCP, or workflow.".to_string(),
        "2. Check `agy_compat` (`direct` / `adapt-rust` / `checklist-only` / `claude-only`) and `local_equivalent`.".to_string(),
        "3. Run `ecc-ref show <id>` for exact file path, adaptation notes, and `Reference: <repo>@<sha>` attribution.".to_string(),
        String::new(),
        "## Upstream Sources".to_string(),
    ];
    for s in sources {
        lines.push(format!(
            "- `{}` ({}@{}, {} entries) -> `{}`",
            s.id, s.repo, s.commit, s.entry_count, s.path
        ));
    }
    lines.push(String::new());
    lines.push("## High-Value Anchors (Mapped to Local agy Ecosystem)".to_string());

    let anchors = [
        (
            "ecc:script:memory-mcp",
            "Cross-harness ecc.memory.v1 MCP -> agy-memory-vault",
        ),
        (
            "ecc:hook:config-protection",
            "Block linter/formatter weakening -> agy-guardrails",
        ),
        (
            "ecc:hook:block-no-verify",
            "Block git --no-verify/hooksPath bypass -> agy-worktree",
        ),
        (
            "ecc:hook:pre-bash-commit-quality",
            "Staged secret/debugger gate -> agy-guardrails + ar-route",
        ),
        (
            "ecc:script:config-health",
            "Read-only hook/config drift check -> agy-cli-modify",
        ),
        (
            "ecc:skill:continuous-learning-v2",
            "Project-scoped instincts -> agy-instincts (hydrogen-low)",
        ),
        (
            "ecc:skill:tdd-workflow",
            "RED/GREEN + untrusted plan handoff -> tdd-workflow",
        ),
        (
            "ecc:skill:verification-loop",
            "Local vs Target Acceptance -> global AGENTS.md + adaptive-review",
        ),
        (
            "ecc:skill:security-review",
            "Web/API defensive security checklist -> security-review",
        ),
        (
            "ecc:skill:search-first",
            "Preflight + Adopt/Extend/Build matrix -> ecc-ref",
        ),
        (
            "ecc:skill:skill-stocktake",
            "7d/30d skill usage audit -> agy-stats --skills + check-skills",
        ),
        (
            "ecc:script:plan-canvas",
            "Browser plan annotation canvas -> agy-canvas",
        ),
        (
            "ecc:script:ui-canvas",
            "Browser HTML mockup live-edit canvas -> agy-canvas + ui-atlas",
        ),
        (
            "ecc:script:ci/scan-supply-chain-iocs",
            "Offline dependency/AI-config IOC scan -> reverse-engineering",
        ),
        (
            "ecc:agent-checklist:security-reviewer",
            "Read-only security audit specialist -> adaptive-review",
        ),
        (
            "ecc:agent-checklist:build-error-resolver",
            "Isolated build/type error fixer -> adaptive-review",
        ),
    ];

    let existing_ids: BTreeSet<&str> = entries.iter().map(|e| e.id.as_str()).collect();
    for (anchor_id, desc) in anchors {
        if existing_ids.contains(anchor_id) {
            lines.push(format!("- `{anchor_id}` — {desc}"));
        }
    }

    lines.push(String::new());
    lines.push("## CLI Quick Reference (`ecc-ref`)".to_string());
    lines.push(
        "- `ecc-ref status` — Upstream HEADs, counts by kind/compat, llms.txt line budget."
            .to_string(),
    );
    lines.push("- `ecc-ref find \"密钥 护栏\"` — Bilingual Top-5 search (flags: `--kind`, `--compat`, `--source`, `--unmapped`, `--limit`, `--json`).".to_string());
    lines.push("- `ecc-ref show <id>` — Full L2 metadata, abs path, `Reference:` string, and agy guidance.".to_string());
    lines.push(
        "- `ecc-ref index` / `ecc-ref sync` — Rebuild local index or pull upstream & show delta."
            .to_string(),
    );
    lines.push(String::new());

    let kind_summary: Vec<String> = by_kind.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let compat_summary: Vec<String> = by_compat.iter().map(|(k, v)| format!("{k}={v}")).collect();
    lines.push("## Inventory".to_string());
    lines.push(format!(
        "- Total: {} entries | Kinds: {}",
        entries.len(),
        kind_summary.join(", ")
    ));
    lines.push(format!("- agy_compat: {}", compat_summary.join(", ")));

    if lines.len() > MAX_LLMS_LINES {
        lines.truncate(MAX_LLMS_LINES);
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

fn atomic_write(dst: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = dst
        .parent()
        .ok_or_else(|| format!("invalid output path '{}'", dst.display()))?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("cannot create dir '{}': {e}", parent.display()))?;
    let pid = std::process::id();
    let name = dst
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tmpfile");
    let tmp = parent.join(format!(".{name}.{pid}.tmp"));
    let mut f = fs::File::create(&tmp)
        .map_err(|e| format!("cannot create temp file '{}': {e}", tmp.display()))?;
    if let Err(e) = f.write_all(bytes).and_then(|()| f.sync_all()) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("failed writing '{}': {e}", tmp.display()));
    }
    drop(f);
    if let Err(e) = fs::rename(&tmp, dst) {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "failed renaming '{}' to '{}': {e}",
            tmp.display(),
            dst.display()
        ));
    }
    Ok(())
}

fn read_dir_sorted(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut paths = Vec::new();
    let rd =
        fs::read_dir(dir).map_err(|e| format!("cannot read directory '{}': {e}", dir.display()))?;
    for entry in rd {
        let Ok(entry) = entry else {
            continue;
        };
        let p = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&p)
            && meta.file_type().is_symlink()
        {
            continue;
        }
        paths.push(p);
    }
    paths.sort();
    Ok(paths)
}

fn is_md_file(p: &Path) -> bool {
    p.is_file()
        && p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("md"))
}

fn is_script_file(p: &Path) -> bool {
    p.is_file()
        && p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "js" | "mjs" | "cjs" | "ts" | "py" | "sh" | "json"
            )
        })
}

fn file_name_str(p: &Path) -> String {
    p.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string()
}

fn stem_str(p: &Path) -> String {
    p.file_stem()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string()
}

fn truncate_single_line(s: &str, max_chars: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for (i, ch) in flat.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}
