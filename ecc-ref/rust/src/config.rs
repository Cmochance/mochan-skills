//! Configuration loading and default multi-source reference atlas settings.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceConfig {
    pub id: String,
    pub repo: String,
    pub branch: String,
    pub license: String,
    pub path: PathBuf,
    pub enabled: bool,
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub index_dir: PathBuf,
    pub sources: Vec<SourceConfig>,
    pub local_equivalents: BTreeMap<String, String>,
    pub config_path: Option<PathBuf>,
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        return home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    PathBuf::from(raw)
}

pub fn home_dir() -> PathBuf {
    if let Ok(h) = env::var("HOME")
        && !h.trim().is_empty()
    {
        return PathBuf::from(h);
    }
    PathBuf::from("/tmp")
}

pub fn default_local_equivalents() -> BTreeMap<String, String> {
    let pairs = [
        ("code-review", "adaptive-review (ar-route + 1x closed-loop)"),
        ("code-reviewer", "adaptive-review"),
        (
            "security-reviewer",
            "adaptive-review (security-reviewer agent)",
        ),
        (
            "build-error-resolver",
            "adaptive-review (build-error-resolver agent)",
        ),
        ("verification-loop", "global AGENTS.md + adaptive-review"),
        (
            "strategic-compact",
            "agy-statusline (context_compact_hint_pct) + agy-cli-modify",
        ),
        ("skill-stocktake", "agy-stats --skills + make check-skills"),
        ("search-first", "ecc-ref + ui-atlas"),
        ("config-protection", "agy-guardrails (PreToolUse Rust hook)"),
        ("block-no-verify", "agy-worktree (worktree-guard Rust hook)"),
        (
            "pre-bash-commit-quality",
            "agy-guardrails + adaptive-review (ar-route)",
        ),
        ("config-health", "agy-cli-modify (SessionStart hook check)"),
        (
            "unified-memory",
            "agy-memory-vault (ecc.memory.v1 Rust CLI + MCP)",
        ),
        ("memory", "agy-memory-vault"),
        ("memory-mcp", "agy-memory-vault"),
        (
            "continuous-learning-v2",
            "agy-instincts (Rust transcript + hydrogen-low)",
        ),
        ("continuous-learning", "agy-instincts"),
        ("tdd-workflow", "tdd-workflow (mochan-skills)"),
        ("security-review", "security-review (mochan-skills)"),
        ("plan-canvas", "agy-canvas (mochan-skills)"),
        ("ui-canvas", "agy-canvas + ui-atlas"),
        ("rust-review", "Rust-Skill + adaptive-review"),
        ("rust-build", "Rust-Skill + build-error-resolver"),
        ("rust-test", "Rust-Skill + tdd-workflow"),
        ("validate-skills", "make check-skills (mochan-skills)"),
        (
            "scan-supply-chain-iocs",
            "make audit-supply-chain + reverse-engineering",
        ),
        (
            "agentshield",
            "make audit-agentshield + reverse-engineering",
        ),
    ];
    pairs
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

pub fn default_config() -> AppConfig {
    let base = home_dir().join("alysechen/github/references");
    AppConfig {
        index_dir: base.join(".index"),
        sources: vec![SourceConfig {
            id: "ecc".to_string(),
            repo: "affaan-m/ECC".to_string(),
            branch: "main".to_string(),
            license: "MIT".to_string(),
            path: base.join("ECC"),
            enabled: true,
        }],
        local_equivalents: default_local_equivalents(),
        config_path: None,
    }
}

pub fn skill_dir_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(exe) = env::current_exe()
        && let Ok(real) = fs::canonicalize(&exe)
        && let Some(bin_dir) = real.parent()
        && let Some(skill_root) = bin_dir.parent()
    {
        out.push(skill_root.to_path_buf());
    }
    out.push(home_dir().join(".gemini/config/skills/ecc-ref"));
    out.push(home_dir().join("alysechen/github/mochan-skills/ecc-ref"));
    out
}

pub fn load_config(explicit_path: Option<&Path>) -> Result<AppConfig, String> {
    if let Some(p) = explicit_path {
        return parse_config_file(p);
    }
    if let Ok(env_path) = env::var("ECC_REF_CONFIG")
        && !env_path.trim().is_empty()
    {
        return parse_config_file(&expand_tilde(env_path.trim()));
    }
    for dir in skill_dir_candidates() {
        let local = dir.join("config.local.json");
        if local.is_file() {
            return parse_config_file(&local);
        }
        let example = dir.join("config.example.json");
        if example.is_file() {
            return parse_config_file(&example);
        }
    }
    Ok(default_config())
}

pub fn parse_config_file(path: &Path) -> Result<AppConfig, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("cannot stat config '{}': {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "refusing to load symlinked config file '{}'",
            path.display()
        ));
    }
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("cannot read config '{}': {e}", path.display()))?;
    let val: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("invalid JSON in config '{}': {e}", path.display()))?;
    let obj = val
        .as_object()
        .ok_or_else(|| format!("config '{}' must be a JSON object", path.display()))?;

    let mut cfg = default_config();
    cfg.config_path = Some(path.to_path_buf());

    if let Some(idx) = obj.get("index_dir").and_then(Value::as_str)
        && !idx.trim().is_empty()
    {
        cfg.index_dir = expand_tilde(idx.trim());
    }

    if let Some(arr) = obj.get("sources").and_then(Value::as_array) {
        let mut parsed_sources = Vec::new();
        for (i, item) in arr.iter().enumerate() {
            let Some(m) = item.as_object() else {
                return Err(format!("sources[{i}] must be a JSON object"));
            };
            parsed_sources.push(parse_source_entry(m, i)?);
        }
        if !parsed_sources.is_empty() {
            cfg.sources = parsed_sources;
        }
    }

    if let Some(eq_map) = obj.get("local_equivalents").and_then(Value::as_object) {
        for (k, v) in eq_map {
            if let Some(s) = v.as_str() {
                cfg.local_equivalents
                    .insert(k.to_ascii_lowercase(), s.to_string());
            }
        }
    }

    Ok(cfg)
}

fn parse_source_entry(m: &Map<String, Value>, idx: usize) -> Result<SourceConfig, String> {
    let id = m
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("sources[{idx}].id is required"))?
        .to_ascii_lowercase();
    let repo = m
        .get("repo")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&id)
        .to_string();
    let branch = m
        .get("branch")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("main")
        .to_string();
    let license = m
        .get("license")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("UNKNOWN")
        .to_string();
    let raw_path = m
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("sources[{idx}].path is required"))?;
    let enabled = m.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    Ok(SourceConfig {
        id,
        repo,
        branch,
        license,
        path: expand_tilde(raw_path),
        enabled,
    })
}

pub fn init_local_config(target_dir: Option<&Path>) -> Result<PathBuf, String> {
    let dir = match target_dir {
        Some(d) => d.to_path_buf(),
        None => skill_dir_candidates()
            .into_iter()
            .find(|d| d.join("config.example.json").is_file())
            .ok_or_else(|| {
                "cannot locate ecc-ref directory containing config.example.json".to_string()
            })?,
    };
    let dst = dir.join("config.local.json");
    if dst.exists() {
        return Err(format!("config already exists at '{}'", dst.display()));
    }
    let src = dir.join("config.example.json");
    let content = if src.is_file() {
        fs::read_to_string(&src).map_err(|e| format!("failed reading '{}': {e}", src.display()))?
    } else {
        serde_json::to_string_pretty(&serde_json::json!({
            "index_dir": "~/alysechen/github/references/.index",
            "sources": [{
                "id": "ecc",
                "repo": "affaan-m/ECC",
                "branch": "main",
                "license": "MIT",
                "path": "~/alysechen/github/references/ECC",
                "enabled": true
            }],
            "local_equivalents": default_local_equivalents()
        }))
        .map_err(|e| format!("serialize default config failed: {e}"))?
    };
    fs::write(&dst, content).map_err(|e| format!("failed writing '{}': {e}", dst.display()))?;
    Ok(dst)
}
