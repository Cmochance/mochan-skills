//! Configuration loading and strict validation for `dot-bridge`.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use crate::ax_tree::inspect_dot_window_health_ax;
use crate::orca_computer::select_dot_window;
use crate::{BridgeError, ExternalRunner};

pub const LOCKED_SUBAGENT_MODEL: &str = "6.3Astra Ultra";
pub const DEFAULT_MAX_PROMPT_BYTES: usize = 1536;
pub const MIN_PROMPT_BYTES: usize = 512;
pub const DEFAULT_CHAT_APP: &str = "com.openai.codex";
pub const DEFAULT_DOT_WINDOW_TITLE: &str = "dot";

#[derive(Debug, Clone)]
pub struct BridgeConfig {
    pub orca_bin: String,
    pub linear_idx_bin: String,
    pub chat_app: String,
    pub dot_window_title: String,
    pub subagent_model: String,
    pub max_prompt_bytes: usize,
    pub plan_docs_root: Option<PathBuf>,
    pub linear_workspace_id: Option<String>,
    pub state_dir: PathBuf,
    pub poll_interval_ms: u64,
    pub settled_gap_ms: u64,
    pub default_timeout_secs: u64,
    pub archive_grace_polls: u32,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        let orca_bin = std::env::var("ORCA_CLI_COMMAND")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| {
                if std::env::var("ORCA_DEV_REPO_ROOT")
                    .ok()
                    .is_some_and(|v| !v.trim().is_empty())
                {
                    "orca-dev".to_string()
                } else if cfg!(target_os = "linux") {
                    "orca-ide".to_string()
                } else {
                    "orca".to_string()
                }
            });
        let linear_idx_bin = std::env::var("LINEAR_IDX_BIN")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "linear-idx".to_string());
        let state_dir = std::env::var("DOT_BRIDGE_STATE_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(default_state_dir);
        Self {
            orca_bin,
            linear_idx_bin,
            chat_app: DEFAULT_CHAT_APP.to_string(),
            dot_window_title: DEFAULT_DOT_WINDOW_TITLE.to_string(),
            subagent_model: LOCKED_SUBAGENT_MODEL.to_string(),
            max_prompt_bytes: DEFAULT_MAX_PROMPT_BYTES,
            plan_docs_root: None,
            linear_workspace_id: None,
            state_dir,
            poll_interval_ms: 5_000,
            settled_gap_ms: 2_000,
            default_timeout_secs: 1_800,
            archive_grace_polls: 2,
        }
    }
}

fn default_config_path() -> PathBuf {
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home)
            .join(".config")
            .join("dot-bridge")
            .join("config.local.json");
    }
    PathBuf::from(".dot-bridge-config.local.json")
}

fn default_state_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home)
            .join(".config")
            .join("dot-bridge")
            .join("state");
    }
    PathBuf::from(".dot-bridge-state")
}

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

impl BridgeConfig {
    pub fn load(config_path: Option<&Path>) -> Result<Self, BridgeError> {
        let mut cfg = Self::default();
        let explicit = config_path.is_some();
        let path = config_path
            .map(PathBuf::from)
            .unwrap_or_else(default_config_path);
        if path.exists() {
            let raw = fs::read_to_string(&path).map_err(|e| {
                BridgeError::new(
                    "CONFIG_READ_ERROR",
                    2,
                    format!("failed reading config '{}': {e}", path.display()),
                )
            })?;
            let val: Value = serde_json::from_str(&raw).map_err(|e| {
                BridgeError::new(
                    "CONFIG_PARSE_ERROR",
                    2,
                    format!("invalid JSON in config '{}': {e}", path.display()),
                )
            })?;
            cfg.apply_json(&val)?;
        } else if explicit {
            return Err(BridgeError::new(
                "CONFIG_NOT_FOUND",
                2,
                format!("config file not found: {}", path.display()),
            ));
        }

        if let Ok(v) = std::env::var("DOT_BRIDGE_PLAN_DOCS_ROOT")
            && !v.trim().is_empty()
        {
            cfg.plan_docs_root = Some(expand_tilde(v.trim()));
        }
        if let Ok(v) = std::env::var("DOT_BRIDGE_LINEAR_WORKSPACE_ID")
            && !v.trim().is_empty()
        {
            cfg.linear_workspace_id = Some(v.trim().to_string());
        }
        if let Ok(v) = std::env::var("DOT_BRIDGE_STATE_DIR")
            && !v.trim().is_empty()
        {
            cfg.state_dir = expand_tilde(v.trim());
        }

        cfg.validate()?;
        Ok(cfg)
    }

    fn apply_json(&mut self, val: &Value) -> Result<(), BridgeError> {
        let Some(obj) = val.as_object() else {
            return Err(BridgeError::new(
                "CONFIG_PARSE_ERROR",
                2,
                "config root must be a JSON object",
            ));
        };
        if let Some(s) = obj.get("orca_bin").and_then(Value::as_str)
            && !s.trim().is_empty()
        {
            self.orca_bin = s.trim().to_string();
        }
        if let Some(s) = obj.get("linear_idx_bin").and_then(Value::as_str)
            && !s.trim().is_empty()
        {
            self.linear_idx_bin = s.trim().to_string();
        }
        if let Some(s) = obj
            .get("app_bundle_id")
            .or_else(|| obj.get("chat_app"))
            .and_then(Value::as_str)
            && !s.trim().is_empty()
        {
            self.chat_app = s.trim().to_string();
        }
        if let Some(s) = obj.get("dot_window_title").and_then(Value::as_str)
            && !s.trim().is_empty()
        {
            self.dot_window_title = s.trim().to_string();
        }
        if let Some(v) = obj.get("subagent_model") {
            let Some(s) = v.as_str() else {
                return Err(BridgeError::new(
                    "UNSUPPORTED_SUBAGENT_MODEL",
                    2,
                    "subagent_model must be the exact string \"6.3Astra Ultra\"",
                ));
            };
            self.subagent_model = s.to_string();
        }
        if let Some(v) = obj.get("max_prompt_bytes") {
            let Some(n) = v.as_u64() else {
                return Err(BridgeError::new(
                    "INVALID_CONFIG_MAX_PROMPT_BYTES",
                    2,
                    "max_prompt_bytes must be an integer in 512..=1536",
                ));
            };
            self.max_prompt_bytes = usize::try_from(n).unwrap_or(usize::MAX);
        }
        if let Some(s) = obj.get("plan_docs_root").and_then(Value::as_str)
            && !s.trim().is_empty()
        {
            self.plan_docs_root = Some(expand_tilde(s.trim()));
        }
        if let Some(s) = obj.get("linear_workspace_id").and_then(Value::as_str)
            && !s.trim().is_empty()
        {
            self.linear_workspace_id = Some(s.trim().to_string());
        }
        if let Some(s) = obj.get("state_dir").and_then(Value::as_str)
            && !s.trim().is_empty()
        {
            self.state_dir = expand_tilde(s.trim());
        }
        if let Some(n) = obj.get("poll_interval_ms").and_then(Value::as_u64)
            && n >= 100
        {
            self.poll_interval_ms = n;
        }
        if let Some(n) = obj.get("settled_gap_ms").and_then(Value::as_u64)
            && n >= 2_000
        {
            self.settled_gap_ms = n;
        }
        if let Some(n) = obj.get("default_timeout_secs").and_then(Value::as_u64)
            && n >= 10
        {
            self.default_timeout_secs = n;
        }
        if let Some(n) = obj.get("archive_grace_polls").and_then(Value::as_u64) {
            self.archive_grace_polls = u32::try_from(n.min(10)).unwrap_or(2);
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), BridgeError> {
        if self.subagent_model != LOCKED_SUBAGENT_MODEL {
            return Err(BridgeError::new(
                "UNSUPPORTED_SUBAGENT_MODEL",
                2,
                format!(
                    "subagent_model '{}' is rejected; only exact '{}' is permitted",
                    self.subagent_model, LOCKED_SUBAGENT_MODEL
                ),
            ));
        }
        if !(MIN_PROMPT_BYTES..=DEFAULT_MAX_PROMPT_BYTES).contains(&self.max_prompt_bytes) {
            return Err(BridgeError::new(
                "INVALID_CONFIG_MAX_PROMPT_BYTES",
                2,
                format!(
                    "max_prompt_bytes {} is out of range ({MIN_PROMPT_BYTES}..={DEFAULT_MAX_PROMPT_BYTES})",
                    self.max_prompt_bytes
                ),
            ));
        }
        Ok(())
    }
}

fn probe_bin(runner: &dyn ExternalRunner, bin: &str, args: &[&str]) -> Value {
    let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    match runner.run_cmd(bin, &owned, None, None, Duration::from_secs(10)) {
        Ok(o) if o.status == 0 => json!({"ok": true, "bin": bin}),
        Ok(o) => json!({"ok": false, "bin": bin, "exit": o.status, "stderr": o.stderr.trim()}),
        Err(e) => json!({"ok": false, "bin": bin, "code": e.code, "message": e.message}),
    }
}

pub fn collect_doctor_report(runner: &dyn ExternalRunner, cfg: &BridgeConfig) -> (bool, Value) {
    let orca = probe_bin(runner, &cfg.orca_bin, &["--version"]);
    let linear_idx = probe_bin(runner, &cfg.linear_idx_bin, &["--help"]);
    let plan_docs_ok = cfg.plan_docs_root.as_ref().is_some_and(|p| p.is_dir());

    if let Some(ax) = runner.ax_backend() {
        let trust = ax.probe_trust(cfg);
        let ax_ok = trust.is_permitted();
        let perms = if ax_ok {
            json!({
                "ok": true,
                "driver": "macos_native_ax",
                "ax_trusted": trust.process_trusted,
                "target_app_accessible": trust.target_app_accessible,
            })
        } else {
            json!({
                "ok": false,
                "driver": "macos_native_ax",
                "ax_trusted": trust.process_trusted,
                "target_app_accessible": trust.target_app_accessible,
                "code": "DOT_AX_PERMISSION_DENIED",
                "hint": "Grant Accessibility permission (macOS <=26: Privacy & Security -> Accessibility; macOS 27+: Privacy & Security -> System & App Protection Overrides) to Orca / Orca Agents to control ChatGPT.app.",
            })
        };
        let dot_window = match select_dot_window(runner, cfg) {
            Ok(wid) => match inspect_dot_window_health_ax(ax, runner, cfg, &wid) {
                Ok(h) => {
                    let health_ok = h.mode_verified
                        && h.composer_found
                        && h.send_button_found
                        && h.message_list_found
                        && h.diagnostic_code.is_none();
                    let mut obj = json!({
                        "ok": health_ok,
                        "driver": "macos_native_ax",
                        "window_id": h.window_id,
                        "mode_verified": h.mode_verified,
                        "composer_found": h.composer_found,
                        "send_button_found": h.send_button_found,
                        "message_list_found": h.message_list_found,
                        "message_list_count": h.message_list_count,
                        "tail_slice_sampled": h.tail_slice_sampled,
                    });
                    if let (Some(map), Some(code)) = (obj.as_object_mut(), h.diagnostic_code) {
                        map.insert("code".into(), json!(code));
                    }
                    obj
                }
                Err(e) => json!({
                    "ok": false,
                    "driver": "macos_native_ax",
                    "window_id": wid,
                    "code": e.code,
                    "message": e.message,
                }),
            },
            Err(e) => json!({
                "ok": false,
                "driver": "macos_native_ax",
                "code": e.code,
                "message": e.message,
            }),
        };
        let all_ok = orca["ok"] == true
            && linear_idx["ok"] == true
            && perms["ok"] == true
            && dot_window["ok"] == true
            && plan_docs_ok;
        let payload = json!({
            "ok": all_ok,
            "ax_trusted": ax_ok,
            "requested_subagent_model": LOCKED_SUBAGENT_MODEL,
            "self_reported_only": true,
            "checks": {
                "orca": orca,
                "linear_idx": linear_idx,
                "accessibility_permissions": perms,
                "dot_window": dot_window,
                "plan_docs_root": {
                    "ok": plan_docs_ok,
                    "configured": cfg.plan_docs_root.as_ref().map(|p| p.to_string_lossy().into_owned()),
                },
                "state_dir": {"ok": true, "path": cfg.state_dir.to_string_lossy()},
            }
        });
        return (all_ok, payload);
    }

    let perms = probe_bin(
        runner,
        &cfg.orca_bin,
        &["computer", "permissions", "--json"],
    );
    let dot_window = match select_dot_window(runner, cfg) {
        Ok(wid) => json!({"ok": true, "window_id": wid}),
        Err(e) => json!({"ok": false, "code": e.code, "message": e.message}),
    };
    let all_ok = orca["ok"] == true
        && linear_idx["ok"] == true
        && perms["ok"] == true
        && dot_window["ok"] == true
        && plan_docs_ok;
    let payload = json!({
        "ok": all_ok,
        "requested_subagent_model": LOCKED_SUBAGENT_MODEL,
        "self_reported_only": true,
        "checks": {
            "orca": orca,
            "linear_idx": linear_idx,
            "accessibility_permissions": perms,
            "dot_window": dot_window,
            "plan_docs_root": {
                "ok": plan_docs_ok,
                "configured": cfg.plan_docs_root.as_ref().map(|p| p.to_string_lossy().into_owned()),
            },
            "state_dir": {"ok": true, "path": cfg.state_dir.to_string_lossy()},
        }
    });
    (all_ok, payload)
}
