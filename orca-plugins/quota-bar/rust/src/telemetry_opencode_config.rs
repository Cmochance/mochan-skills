use std::{
    collections::BTreeMap, fs::OpenOptions, io::Read, os::unix::fs::OpenOptionsExt, path::Path,
};

use serde_json::Value;

use crate::{telemetry_model::model_id, telemetry_opencode::MAX_TOKEN_CLAMP};

const MAX_CONFIG_BYTES: u64 = 512 * 1024;

#[derive(Debug, Clone, Default)]
pub struct ConfigContextLimits {
    exact: BTreeMap<(String, String), u64>,
    unique_by_model: BTreeMap<String, Option<u64>>,
}

impl ConfigContextLimits {
    pub fn lookup(&self, provider: Option<&str>, model: &str) -> Option<u64> {
        let model_lower = model.to_ascii_lowercase();
        if let Some(p) = provider
            && let Some(&ctx) = self
                .exact
                .get(&(p.to_ascii_lowercase(), model_lower.clone()))
        {
            return Some(ctx);
        }
        self.unique_by_model.get(&model_lower).copied().flatten()
    }
}

pub fn sanitize_opencode_model(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let tail = trimmed.rsplit_once('/').map_or(trimmed, |(_, t)| t);
    model_id(tail)
}

pub fn sanitize_provider_slug(raw: &str) -> Option<String> {
    let s = raw.trim();
    (!s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)))
    .then(|| s.to_owned())
}

pub fn load_config_context_limits(config_path: &Path) -> ConfigContextLimits {
    let mut limits = ConfigContextLimits::default();
    let Ok(f) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(config_path)
    else {
        return limits;
    };
    let Ok(meta) = f.metadata() else {
        return limits;
    };
    if !meta.is_file() || meta.len() > MAX_CONFIG_BYTES {
        return limits;
    }
    let mut buf = Vec::new();
    if f.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut buf).is_err()
        || buf.len() as u64 > MAX_CONFIG_BYTES
    {
        return limits;
    }
    let Ok(root) = serde_json::from_slice::<Value>(&buf) else {
        return limits;
    };
    for key in ["provider", "providers"] {
        let Some(providers) = root.get(key).and_then(Value::as_object) else {
            continue;
        };
        for (prov_name, prov_val) in providers {
            let Some(prov_slug) = sanitize_provider_slug(prov_name) else {
                continue;
            };
            let prov_lower = prov_slug.to_ascii_lowercase();
            let Some(models) = prov_val.get("models").and_then(Value::as_object) else {
                continue;
            };
            for (model_key, model_val) in models {
                let Some(ctx) = model_val
                    .pointer("/limit/context")
                    .and_then(Value::as_u64)
                    .filter(|&n| n > 0 && n <= MAX_TOKEN_CLAMP)
                else {
                    continue;
                };
                let Some(clean_model) = sanitize_opencode_model(model_key) else {
                    continue;
                };
                let model_lower = clean_model.to_ascii_lowercase();
                limits
                    .exact
                    .insert((prov_lower.clone(), model_lower.clone()), ctx);
                limits
                    .unique_by_model
                    .entry(model_lower)
                    .and_modify(|slot| {
                        if *slot != Some(ctx) {
                            *slot = None;
                        }
                    })
                    .or_insert(Some(ctx));
            }
        }
    }
    limits
}

pub fn default_context_window(model: &str) -> Option<u64> {
    let m = model
        .trim()
        .rsplit_once('/')
        .map_or(model.trim(), |(_, t)| t)
        .to_ascii_lowercase();
    if m == "gemini-helium"
        || m.starts_with("gemini-helium-")
        || m.starts_with("gemini-4-")
        || m.starts_with("gemini-3.")
        || m.starts_with("gemini-3-")
    {
        Some(1_048_576)
    } else if m.starts_with("subq-savant-1.4") {
        Some(4_194_304)
    } else if m.starts_with("claude-opus-5-5")
        || m.starts_with("claude-opus-5.5")
        || m.starts_with("claude-sonnet-5-5")
        || m.starts_with("claude-sonnet-5.5")
    {
        Some(1_000_000)
    } else if m.starts_with("gpt-6.3-astra")
        || m.starts_with("gpt-6.2-sol")
        || m.starts_with("gpt-5")
    {
        Some(400_000)
    } else {
        None
    }
}
