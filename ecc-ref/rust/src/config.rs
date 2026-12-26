//! Configuration loading and default multi-source reference atlas settings.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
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
        ("code-review", "adaptive-review (ar-route + closed-loop)"),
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
            "agy-statusline (context_compact_hint_pct)",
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
            "agy-instincts (Rust transcript + helium-medium)",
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
        (
            "opensource-packager",
            "github-showcase (init/upgrade checklist)",
        ),
        ("doc-updater", "github-showcase (sync checklist)"),
    ];
    pairs
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

pub fn default_base_dir() -> PathBuf {
    let xdg = env::var("XDG_DATA_HOME").ok();
    resolve_default_base_dir(xdg.as_deref(), &home_dir())
}

fn resolve_default_base_dir(xdg_data_home: Option<&str>, home: &Path) -> PathBuf {
    if let Some(raw) = xdg_data_home
        && !raw.is_empty()
        && Path::new(raw).is_absolute()
    {
        return PathBuf::from(raw).join("ecc-ref");
    }
    home.join(".local/share/ecc-ref")
}

pub fn default_config() -> AppConfig {
    let base = default_base_dir();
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
    load_config_from_candidates(&skill_dir_candidates())
}

fn load_config_from_candidates(candidates: &[PathBuf]) -> Result<AppConfig, String> {
    for dir in candidates {
        let local = dir.join("config.local.json");
        if local.is_file() || local.is_symlink() {
            return parse_config_file(&local);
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
            .find(|d| {
                fs::symlink_metadata(d.join("config.example.json"))
                    .is_ok_and(|m| m.file_type().is_file() || m.file_type().is_symlink())
            })
            .ok_or_else(|| {
                "cannot locate ecc-ref directory containing config.example.json".to_string()
            })?,
    };
    let dst = dir.join("config.local.json");
    let src = dir.join("config.example.json");
    let content = match fs::symlink_metadata(&src) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(format!(
                "refusing to read symlinked config template '{}'",
                src.display()
            ));
        }
        Ok(meta) if meta.file_type().is_file() => fs::read_to_string(&src)
            .map_err(|e| format!("failed reading '{}': {e}", src.display()))?,
        Ok(_) => {
            return Err(format!(
                "config template '{}' is not a regular file",
                src.display()
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            serde_json::to_string_pretty(&serde_json::json!({
                "index_dir": "~/.local/share/ecc-ref/.index",
                "sources": [{
                    "id": "ecc",
                    "repo": "affaan-m/ECC",
                    "branch": "main",
                    "license": "MIT",
                    "path": "~/.local/share/ecc-ref/ECC",
                    "enabled": true
                }],
                "local_equivalents": default_local_equivalents()
            }))
            .map_err(|e| format!("serialize default config failed: {e}"))?
        }
        Err(e) => {
            return Err(format!("cannot stat template '{}': {e}", src.display()));
        }
    };
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&dst)
        .map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                format!("config already exists at '{}'", dst.display())
            } else {
                format!("failed creating '{}': {e}", dst.display())
            }
        })?;
    if let Err(e) = file.write_all(content.as_bytes()) {
        let _ = fs::remove_file(&dst);
        return Err(format!("failed writing '{}': {e}", dst.display()));
    }
    Ok(dst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = env::temp_dir().join(format!("ecc-ref-cfg-{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn resolve_default_base_dir_follows_xdg_spec_and_rejects_relative() {
        let home = PathBuf::from("/tmp/fake-home");
        assert_eq!(
            resolve_default_base_dir(None, &home),
            home.join(".local/share/ecc-ref")
        );
        assert_eq!(
            resolve_default_base_dir(Some(""), &home),
            home.join(".local/share/ecc-ref")
        );
        assert_eq!(
            resolve_default_base_dir(Some("   "), &home),
            home.join(".local/share/ecc-ref")
        );
        assert_eq!(
            resolve_default_base_dir(Some("relative/xdg"), &home),
            home.join(".local/share/ecc-ref")
        );
        let abs_xdg = if cfg!(windows) {
            r"C:\var\data\xdg"
        } else {
            "/var/data/xdg"
        };
        assert_eq!(
            resolve_default_base_dir(Some(abs_xdg), &home),
            PathBuf::from(abs_xdg).join("ecc-ref")
        );
    }

    #[test]
    fn default_config_and_candidates_contain_no_personal_paths() {
        let cfg = default_config();
        assert!(cfg.index_dir.ends_with("ecc-ref/.index"));
        assert!(cfg.sources[0].path.ends_with("ecc-ref/ECC"));
        assert!(
            !cfg.index_dir
                .to_string_lossy()
                .contains("github/references")
        );
        assert!(
            !cfg.sources[0]
                .path
                .to_string_lossy()
                .contains("github/references")
        );
        for dir in skill_dir_candidates() {
            assert!(
                !dir.ends_with("github/mochan-skills/ecc-ref")
                    || dir
                        == env::current_exe()
                            .ok()
                            .and_then(|p| fs::canonicalize(p).ok())
                            .and_then(|p| {
                                p.parent().and_then(|b| b.parent()).map(Path::to_path_buf)
                            })
                            .unwrap_or_default()
            );
        }
    }

    #[test]
    fn load_config_prefers_local_over_earlier_example_and_rejects_symlinks() {
        let root = make_temp_dir("priority");
        let wt_dir = root.join("worktree-skill");
        let user_dir = root.join("user-skill");
        fs::create_dir_all(&wt_dir).expect("mkdir wt");
        fs::create_dir_all(&user_dir).expect("mkdir user");

        fs::write(
            wt_dir.join("config.example.json"),
            r#"{"index_dir":"/tmp/from-example/.index","sources":[{"id":"ecc","path":"/tmp/from-example/ECC"}]}"#,
        )
        .expect("write example");
        fs::write(
            user_dir.join("config.local.json"),
            r#"{"index_dir":"/tmp/from-local/.index","sources":[{"id":"ecc","path":"/tmp/from-local/ECC"}]}"#,
        )
        .expect("write local");

        let cfg =
            load_config_from_candidates(&[wt_dir.clone(), user_dir.clone()]).expect("load config");
        assert_eq!(cfg.index_dir, PathBuf::from("/tmp/from-local/.index"));
        assert_eq!(cfg.sources[0].path, PathBuf::from("/tmp/from-local/ECC"));

        // F1: config.example.json alone must NOT shadow default_config() (preserving XDG_DATA_HOME)
        let fallback_cfg =
            load_config_from_candidates(std::slice::from_ref(&wt_dir)).expect("fallback default");
        assert!(fallback_cfg.config_path.is_none());
        assert_eq!(fallback_cfg.index_dir, default_config().index_dir);
        assert_eq!(
            fallback_cfg.sources[0].path,
            default_config().sources[0].path
        );

        #[cfg(unix)]
        {
            let symlink_dir = root.join("symlink-skill");
            fs::create_dir_all(&symlink_dir).expect("mkdir symlink");
            std::os::unix::fs::symlink(
                root.join("nonexistent-target.json"),
                symlink_dir.join("config.local.json"),
            )
            .expect("create dangling symlink");
            let err = load_config_from_candidates(&[symlink_dir, wt_dir])
                .expect_err("dangling symlink must fail closed");
            assert!(err.contains("refusing to load symlinked config file"));
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn init_local_config_writes_universal_defaults_and_blocks_overwrite_and_symlinks() {
        let root = make_temp_dir("init");
        let created = init_local_config(Some(&root)).expect("init config");
        let content = fs::read_to_string(&created).expect("read created");
        assert!(content.contains("~/.local/share/ecc-ref/.index"));
        assert!(content.contains("~/.local/share/ecc-ref/ECC"));
        assert!(!content.contains("alysechen"));

        let err = init_local_config(Some(&root)).expect_err("refuse overwrite");
        assert!(err.contains("already exists"));

        // Copies regular config.example.json template when present
        let with_example = root.join("with-example");
        fs::create_dir_all(&with_example).expect("mkdir with-example");
        let tmpl = r#"{"index_dir":"~/.local/share/ecc-ref/.index","sources":[]}"#;
        fs::write(with_example.join("config.example.json"), tmpl).expect("write example");
        let copied = init_local_config(Some(&with_example)).expect("copy example");
        assert_eq!(fs::read_to_string(&copied).expect("read copied"), tmpl);

        #[cfg(unix)]
        {
            // F2/F4: dangling symlink at dst fails atomically with "already exists"
            let dst_sym = root.join("dst-sym");
            fs::create_dir_all(&dst_sym).expect("mkdir dst-sym");
            std::os::unix::fs::symlink(
                root.join("missing-dst.json"),
                dst_sym.join("config.local.json"),
            )
            .expect("symlink dst");
            let dst_err =
                init_local_config(Some(&dst_sym)).expect_err("must reject dangling dst symlink");
            assert!(dst_err.contains("already exists"));

            // F2/F4: live and dangling symlinked config.example.json fail closed
            let live_src_sym = root.join("live-src-sym");
            fs::create_dir_all(&live_src_sym).expect("mkdir live-src-sym");
            std::os::unix::fs::symlink(
                with_example.join("config.example.json"),
                live_src_sym.join("config.example.json"),
            )
            .expect("live symlink src");
            let live_err =
                init_local_config(Some(&live_src_sym)).expect_err("must reject live src symlink");
            assert!(live_err.contains("refusing to read symlinked config template"));

            let dangling_src_sym = root.join("dangling-src-sym");
            fs::create_dir_all(&dangling_src_sym).expect("mkdir dangling-src-sym");
            std::os::unix::fs::symlink(
                root.join("missing-src.json"),
                dangling_src_sym.join("config.example.json"),
            )
            .expect("dangling symlink src");
            let dangling_err = init_local_config(Some(&dangling_src_sym))
                .expect_err("must reject dangling src symlink");
            assert!(dangling_err.contains("refusing to read symlinked config template"));
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn strategic_compact_equivalent_excludes_agy_cli_modify_and_matches_example() {
        let defaults = default_local_equivalents();
        let expected = "agy-statusline (context_compact_hint_pct)";
        assert_eq!(
            defaults.get("strategic-compact").map(String::as_str),
            Some(expected)
        );
        assert_eq!(
            defaults.get("config-health").map(String::as_str),
            Some("agy-cli-modify (SessionStart hook check)")
        );

        let example_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../config.example.json");
        let raw = fs::read_to_string(&example_path).expect("read config.example.json");
        let parsed: Value = serde_json::from_str(&raw).expect("parse config.example.json");
        let example_map = parsed
            .get("local_equivalents")
            .and_then(Value::as_object)
            .expect("config.example.json must contain local_equivalents object");
        let example_val = example_map
            .get("strategic-compact")
            .and_then(Value::as_str)
            .expect("config.example.json must define strategic-compact");
        assert_eq!(example_val, expected);
        assert!(!example_val.contains("agy-cli-modify"));
        assert_eq!(
            example_map.get("config-health").and_then(Value::as_str),
            Some("agy-cli-modify (SessionStart hook check)")
        );
    }
}
