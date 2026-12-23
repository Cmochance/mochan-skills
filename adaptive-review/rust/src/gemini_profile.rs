//! Gemini Web mode normalization (`auto`/`Chat`/`Tasks`), per-round model & thinking resolution.

use std::path::Path;

use serde_json::{Map, Value};

use crate::bundle::validate_max_bundle_bytes;
use crate::config::{
    BrowserDriver, ReviewDelivery, SafariDriverConfig, TierModeConfig, WebConfig, WebConfigExtras,
    expand_home,
};
use crate::orca_snapshot::{normalize_model_keyword, normalize_thinking_level};
use crate::router::ReviewTier;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TierThinkingConfig {
    pub standard: Option<String>,
    pub thorough: Option<String>,
    pub r2: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedGeminiProfile {
    pub mode: &'static str,
    pub thinking: Option<&'static str>,
}

/// Return true when `model` refers to a Gemini Carbon tier (supports English `"Carbon"` & Chinese `"碳"`).
pub fn is_carbon_model(model: &str) -> bool {
    normalize_model_keyword(model) == "carbon"
}

/// Normalize a Gemini mode token into `"auto"`, `"Chat"`, or `"Tasks"`.
pub fn normalize_gemini_mode(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "auto" => Some("auto"),
        "chat" | "对话" => Some("Chat"),
        "task" | "tasks" | "任务" => Some("Tasks"),
        _ => None,
    }
}

pub(crate) fn invalid_gemini_mode_error(raw: &str, path: Option<&Path>) -> String {
    match path {
        Some(p) => format!(
            "WEB_MODE_UNAVAILABLE: invalid 'gemini_mode' value '{}' in '{}' (expected 'auto', 'Chat', or 'Tasks')",
            raw.trim(),
            p.display()
        ),
        None => format!(
            "WEB_MODE_UNAVAILABLE: invalid 'gemini_mode' value '{}' (expected 'auto', 'Chat', or 'Tasks')",
            raw.trim()
        ),
    }
}

fn parse_tier_thinking_override(raw: &str) -> Result<Option<&'static str>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("default")
    {
        return Ok(None);
    }
    normalize_thinking_level(trimmed).map(Some).ok_or_else(|| {
        format!(
            "WEB_THINKING_INVALID: invalid gemini_thinking_by_tier value '{trimmed}' (expected 'high', 'medium', 'low', or 'none')"
        )
    })
}

pub(crate) fn parse_profile_config_from_json(
    obj: &Map<String, Value>,
    path: &Path,
    gemini_model: &str,
    configured_safari: SafariDriverConfig,
) -> Result<
    (
        String,
        Option<String>,
        Option<TierThinkingConfig>,
        WebConfigExtras,
    ),
    String,
> {
    let mut gemini_mode_explicit_chat = false;
    let gemini_mode = match obj.get("gemini_mode") {
        None | Some(Value::Null) => "auto".to_string(),
        Some(v) => {
            let s = v.as_str().ok_or_else(|| {
                format!(
                    "'gemini_mode' in '{}' must be a string or null",
                    path.display()
                )
            })?;
            let norm =
                normalize_gemini_mode(s).ok_or_else(|| invalid_gemini_mode_error(s, Some(path)))?;
            if norm == "Chat" {
                gemini_mode_explicit_chat = true;
            }
            norm.to_string()
        }
    };

    let mut gemini_thinking_explicit_none = false;
    let gemini_thinking = match obj.get("gemini_thinking") {
        Some(Value::Null) => {
            gemini_thinking_explicit_none = true;
            None
        }
        Some(v) => match v.as_str() {
            Some(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty()
                    || trimmed.eq_ignore_ascii_case("none")
                    || trimmed.eq_ignore_ascii_case("default")
                {
                    gemini_thinking_explicit_none = true;
                    None
                } else {
                    Some(trimmed.to_string())
                }
            }
            None => {
                return Err(format!(
                    "'gemini_thinking' in '{}' must be a string or null",
                    path.display()
                ));
            }
        },
        None => {
            if is_carbon_model(gemini_model) {
                Some("auto".to_string())
            } else {
                None
            }
        }
    };

    let gemini_thinking_by_tier = match obj.get("gemini_thinking_by_tier") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let map_obj = v.as_object().ok_or_else(|| {
                format!(
                    "'gemini_thinking_by_tier' in '{}' must be a JSON object",
                    path.display()
                )
            })?;
            let parse_tier_entry = |key: &str| -> Result<Option<String>, String> {
                match map_obj.get(key) {
                    None | Some(Value::Null) => Ok(None),
                    Some(val) => {
                        let s = val.as_str().ok_or_else(|| {
                            format!(
                                "'gemini_thinking_by_tier.{key}' in '{}' must be a string or null",
                                path.display()
                            )
                        })?;
                        let t = s.trim();
                        if t.is_empty()
                            || t.eq_ignore_ascii_case("none")
                            || t.eq_ignore_ascii_case("default")
                        {
                            Ok(Some("none".to_string()))
                        } else if let Some(canon) = normalize_thinking_level(t) {
                            Ok(Some(canon.to_string()))
                        } else {
                            Err(format!(
                                "WEB_THINKING_INVALID: invalid 'gemini_thinking_by_tier.{key}' value '{t}' in '{}' (expected 'high', 'medium', 'low', or 'none')",
                                path.display()
                            ))
                        }
                    }
                }
            };
            Some(TierThinkingConfig {
                standard: parse_tier_entry("standard")?,
                thorough: parse_tier_entry("thorough")?,
                r2: parse_tier_entry("r2")?,
            })
        }
    };

    let gemini_r2_model = match obj.get("gemini_r2_model") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let s = v.as_str().ok_or_else(|| {
                format!(
                    "'gemini_r2_model' in '{}' must be a string or null",
                    path.display()
                )
            })?;
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_string())
        }
    };

    let gemini_mode_by_tier = match obj.get("gemini_mode_by_tier") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let m = v.as_object().ok_or_else(|| {
                format!(
                    "'gemini_mode_by_tier' in '{}' must be a JSON object",
                    path.display()
                )
            })?;
            let parse_mode_key = |key: &str| -> Result<Option<String>, String> {
                match m.get(key) {
                    None | Some(Value::Null) => Ok(None),
                    Some(val) => {
                        let s = val.as_str().ok_or_else(|| {
                            format!(
                                "'gemini_mode_by_tier.{key}' in '{}' must be a string or null",
                                path.display()
                            )
                        })?;
                        let norm = normalize_gemini_mode(s)
                            .ok_or_else(|| invalid_gemini_mode_error(s, Some(path)))?;
                        Ok(Some(norm.to_string()))
                    }
                }
            };
            Some(TierModeConfig {
                standard: parse_mode_key("standard")?,
                thorough: parse_mode_key("thorough")?,
            })
        }
    };

    let reuse_project_thread = match obj.get("reuse_project_thread") {
        None | Some(Value::Null) => false,
        Some(v) => v.as_bool().ok_or_else(|| {
            format!(
                "'reuse_project_thread' in '{}' must be a boolean",
                path.display()
            )
        })?,
    };

    let max_bundle_bytes = match obj.get("max_bundle_bytes") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let raw_u64 = v.as_u64().ok_or_else(|| {
                format!(
                    "'max_bundle_bytes' in '{}' must be an unsigned integer",
                    path.display()
                )
            })?;
            let raw_usize = usize::try_from(raw_u64).map_err(|_| {
                format!(
                    "'max_bundle_bytes' in '{}' exceeds platform usize",
                    path.display()
                )
            })?;
            Some(validate_max_bundle_bytes(raw_usize)?)
        }
    };

    let delivery = match obj.get("delivery") {
        None | Some(Value::Null) => ReviewDelivery::Auto,
        Some(v) => {
            let s = v.as_str().ok_or_else(|| {
                format!(
                    "WEB_DELIVERY_INVALID: 'delivery' in '{}' must be a string or null",
                    path.display()
                )
            })?;
            ReviewDelivery::parse(s)?
        }
    };

    let parse_opt_path = |key: &str| -> Result<Option<std::path::PathBuf>, String> {
        match obj.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => {
                let s = v.as_str().ok_or_else(|| {
                    format!("'{key}' in '{}' must be a string or null", path.display())
                })?;
                let t = s.trim();
                Ok((!t.is_empty()).then(|| expand_home(t)))
            }
        }
    };
    let mount_root = parse_opt_path("mount_root")?;
    let handoff_inbox_dir = parse_opt_path("handoff_inbox_dir")?;
    let gemini_app_log_dir = parse_opt_path("gemini_app_log_dir")?;

    let extras = WebConfigExtras {
        gemini_r2_model,
        gemini_mode_by_tier,
        reuse_project_thread,
        max_bundle_bytes,
        gemini_thinking_explicit_none,
        delivery,
        mount_root,
        handoff_inbox_dir,
        gemini_app_log_dir,
        configured_safari,
        gemini_mode_explicit_chat,
    };

    Ok((
        gemini_mode,
        gemini_thinking,
        gemini_thinking_by_tier,
        extras,
    ))
}

impl WebConfig {
    /// Resolve `Chat`-mode thinking level for `(tier, round, effective_model)`, distinguishing
    /// omitted `gemini_thinking` from explicit `"none"`/`null` when overriding models per round.
    pub fn resolve_chat_thinking_for_model_and_turn(
        &self,
        tier: ReviewTier,
        round: &str,
        effective_model: &str,
        explicit_none: bool,
    ) -> Result<Option<&'static str>, String> {
        let mut tier_standard = None;
        let mut tier_thorough = None;
        let mut tier_r2 = None;
        if let Some(by_tier) = &self.gemini_thinking_by_tier {
            if let Some(raw) = by_tier.standard.as_deref() {
                tier_standard = Some(parse_tier_thinking_override(raw)?);
            }
            if let Some(raw) = by_tier.thorough.as_deref() {
                tier_thorough = Some(parse_tier_thinking_override(raw)?);
            }
            if let Some(raw) = by_tier.r2.as_deref() {
                tier_r2 = Some(parse_tier_thinking_override(raw)?);
            }
        }

        enum TopThinking {
            None,
            Auto,
            Fixed(&'static str),
        }
        let target_is_carbon = is_carbon_model(effective_model);
        let model_changed =
            normalize_model_keyword(effective_model) != normalize_model_keyword(&self.gemini_model);
        let top = match self.gemini_thinking.as_deref() {
            None => {
                if target_is_carbon && !explicit_none && model_changed {
                    TopThinking::Auto
                } else {
                    TopThinking::None
                }
            }
            Some(raw_level) => {
                let trimmed = raw_level.trim();
                if trimmed.is_empty()
                    || trimmed.eq_ignore_ascii_case("none")
                    || trimmed.eq_ignore_ascii_case("default")
                {
                    TopThinking::None
                } else if trimmed.eq_ignore_ascii_case("auto") {
                    TopThinking::Auto
                } else {
                    let canon = normalize_thinking_level(trimmed).ok_or_else(|| {
                        format!(
                            "WEB_THINKING_INVALID: invalid gemini_thinking '{raw_level}' (expected 'high', 'medium', 'low', 'auto', or 'none')"
                        )
                    })?;
                    TopThinking::Fixed(canon)
                }
            }
        };

        let is_r1 = round.trim().is_empty() || round.trim().eq_ignore_ascii_case("R1");
        let override_val = if !is_r1 {
            tier_r2
        } else {
            match tier {
                ReviewTier::Thorough => tier_thorough,
                _ => tier_standard,
            }
        };

        let candidate = match override_val {
            Some(explicit) => explicit,
            None => match top {
                TopThinking::None => None,
                TopThinking::Fixed(lvl) => {
                    if !target_is_carbon && !is_r1 && model_changed {
                        None
                    } else {
                        Some(lvl)
                    }
                }
                TopThinking::Auto => {
                    if !target_is_carbon {
                        None
                    } else if !is_r1 {
                        Some("low")
                    } else {
                        Some(match tier {
                            ReviewTier::Thorough => "high",
                            ReviewTier::Standard
                            | ReviewTier::Quick
                            | ReviewTier::Exempt
                            | ReviewTier::Empty => "medium",
                        })
                    }
                }
            },
        };

        if is_r1 && candidate == Some("low") {
            return Err(
                "WEB_THINKING_INVALID: R1 strictly forbids 'low' thinking level; 'low' is reserved for R2 incremental re-review (expected 'medium' or 'high')"
                    .to_string(),
            );
        }
        if target_is_carbon && candidate.is_none() {
            return Err(format!(
                "WEB_THINKING_INVALID: Carbon {} requires an explicit thinking level; 'none' (web UI default/auto) is forbidden",
                if is_r1 {
                    "R1 ('medium' or 'high')"
                } else {
                    "R2 ('low', 'medium', or 'high')"
                }
            ));
        }

        Ok(candidate)
    }

    /// Resolve the canonical `Chat`-mode thinking level (`"high"`, `"medium"`, `"low"`, or `None`)
    /// for `(tier, round)`, enforcing the R1 non-`low` gate and Carbon explicit-thinking gate.
    pub fn resolve_chat_thinking_for_turn(
        &self,
        tier: ReviewTier,
        round: &str,
    ) -> Result<Option<&'static str>, String> {
        self.resolve_chat_thinking_for_model_and_turn(tier, round, &self.gemini_model, false)
    }

    /// Resolve the concrete Gemini `(mode, thinking)` profile for `(tier, round)`.
    pub fn resolve_profile_for_turn(
        &self,
        tier: ReviewTier,
        round: &str,
    ) -> Result<ResolvedGeminiProfile, String> {
        let norm_mode = normalize_gemini_mode(&self.gemini_mode)
            .ok_or_else(|| invalid_gemini_mode_error(&self.gemini_mode, None))?;
        if norm_mode == "Tasks" {
            return Ok(ResolvedGeminiProfile {
                mode: "Tasks",
                thinking: None,
            });
        }
        let thinking = self.resolve_chat_thinking_for_turn(tier, round)?;
        Ok(ResolvedGeminiProfile {
            mode: "Chat",
            thinking,
        })
    }

    /// Resolve the canonical thinking level (`"high"`, `"medium"`, `"low"`, or `None`) for `tier` on R1.
    pub fn resolve_thinking_for_tier(
        &self,
        tier: ReviewTier,
    ) -> Result<Option<&'static str>, String> {
        self.resolve_profile_for_turn(tier, "R1")
            .map(|p| p.thinking)
    }

    /// Validate that all canonical `(tier, round)` combinations satisfy Chat/Tasks/thinking invariants
    /// at load time, respecting `WebConfigExtras` (`gemini_mode_by_tier`, `gemini_r2_model`,
    /// `reuse_project_thread`, and explicit `gemini_thinking: "none"`).
    pub(crate) fn validate_profile_invariants_with_extras(
        &self,
        extras: &WebConfigExtras,
    ) -> Result<(), String> {
        let cfg_mode_norm = normalize_gemini_mode(&self.gemini_mode)
            .ok_or_else(|| invalid_gemini_mode_error(&self.gemini_mode, None))?;
        if let Some(ref m) = extras.gemini_mode_by_tier {
            for raw_opt in [m.standard.as_deref(), m.thorough.as_deref()] {
                if let Some(raw) = raw_opt.map(str::trim).filter(|s| !s.is_empty())
                    && normalize_gemini_mode(raw).is_none()
                {
                    return Err(invalid_gemini_mode_error(raw, None));
                }
            }
        }

        for (tier, round) in [
            (ReviewTier::Standard, "R1"),
            (ReviewTier::Thorough, "R1"),
            (ReviewTier::Quick, "R1"),
            (ReviewTier::Standard, "R2"),
            (ReviewTier::Thorough, "R2"),
        ] {
            let tier_mode_non_auto = extras.gemini_mode_by_tier.as_ref().and_then(|m| {
                let raw = match tier {
                    ReviewTier::Thorough => m.thorough.as_deref(),
                    _ => m.standard.as_deref(),
                }?;
                normalize_gemini_mode(raw).filter(|v| *v != "auto")
            });
            let effective_mode =
                if self.driver == BrowserDriver::GeminiApp || extras.reuse_project_thread {
                    "Tasks"
                } else if let Some(tm) = tier_mode_non_auto {
                    tm
                } else if cfg_mode_norm == "Tasks" {
                    "Tasks"
                } else {
                    "Chat"
                };
            if effective_mode == "Tasks" {
                continue;
            }
            let eff_model = if round == "R1" {
                self.gemini_model.as_str()
            } else {
                extras
                    .gemini_r2_model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(self.gemini_model.as_str())
            };
            let _ = self.resolve_chat_thinking_for_model_and_turn(
                tier,
                round,
                eff_model,
                extras.gemini_thinking_explicit_none,
            )?;
        }
        Ok(())
    }
}
