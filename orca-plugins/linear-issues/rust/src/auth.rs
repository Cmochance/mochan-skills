use std::fs;
use std::path::{Path, PathBuf};

use crate::model::{FallbackReason, KeyActiveSource, KeyStatusV1, ProbeErrorCode};

const MAX_KEY_FILE_BYTES: u64 = 16 * 1024;
const MIN_KEY_LEN: usize = 12;
const MAX_KEY_LEN: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinearIdxDiscovery {
    pub api_key: Option<String>,
    pub source_hint: Option<String>,
    pub invalid_format: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveApiKey {
    pub source_kind: &'static str,
    pub key: String,
    pub fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAuth {
    pub active_key: Option<ActiveApiKey>,
    pub key_status: KeyStatusV1,
    pub fallback_reason: Option<FallbackReason>,
}

/// Four-step Personal API Key validator (consistent with worker.mjs).
pub fn normalize_personal_api_key(raw: &str) -> Result<String, ProbeErrorCode> {
    if raw.bytes().any(|b| (b <= 0x1F && b != b'\t') || b == 0x7F) {
        return Err(ProbeErrorCode::InvalidApiKey);
    }

    let trimmed = raw.trim_matches([' ', '\t']);
    let stripped = if trimmed.len() >= 7
        && trimmed.as_bytes()[..6].eq_ignore_ascii_case(b"bearer")
        && matches!(trimmed.as_bytes()[6], b' ' | b'\t')
    {
        trimmed[7..].trim_matches([' ', '\t'])
    } else {
        trimmed
    };

    if !(MIN_KEY_LEN..=MAX_KEY_LEN).contains(&stripped.len()) {
        return Err(ProbeErrorCode::InvalidApiKey);
    }

    if stripped
        .bytes()
        .any(|b| !(0x21..=0x7E).contains(&b) || b == b'"' || b == b'\\')
    {
        return Err(ProbeErrorCode::InvalidApiKey);
    }

    Ok(stripped.to_string())
}

pub fn read_api_key_file(path: &Path) -> Result<String, ProbeErrorCode> {
    let meta = fs::metadata(path).map_err(|_| ProbeErrorCode::NotFound)?;
    if !meta.is_file() || meta.len() > MAX_KEY_FILE_BYTES {
        return Err(ProbeErrorCode::InvalidApiKey);
    }
    let content = fs::read_to_string(path).map_err(|_| ProbeErrorCode::InvalidApiKey)?;
    let first_non_empty = content
        .split(['\r', '\n'])
        .find(|line| !line.trim_matches([' ', '\t']).is_empty())
        .ok_or(ProbeErrorCode::InvalidApiKey)?;
    normalize_personal_api_key(first_non_empty)
}

/// Pure-Rust FIPS 180-4 SHA-256 returning lowercase 64-char hex.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9 + 63) & !63);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, slot) in w.iter_mut().enumerate().take(16) {
            let off = i * 4;
            *slot =
                u32::from_be_bytes([chunk[off], chunk[off + 1], chunk[off + 2], chunk[off + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(&mut out, "{word:08x}");
    }
    out
}

/// 64-bit SHA-256 hex digest prefix (16 hex chars) scoped to `source_kind`.
pub fn auth_fingerprint(source_kind: &str, normalized_key: &str) -> String {
    let payload = format!("{source_kind}:{normalized_key}");
    let full = sha256_hex(payload.as_bytes());
    full[..16].to_string()
}

pub fn expand_tilde(path_str: &str, home: &Path) -> PathBuf {
    if path_str == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = path_str.strip_prefix("~/") {
        return home.join(rest);
    }
    PathBuf::from(path_str)
}

fn try_read_key_from_idx_config(
    cfg_path: &Path,
    hint: &str,
    home: &Path,
) -> Option<LinearIdxDiscovery> {
    let meta = fs::metadata(cfg_path).ok()?;
    if !meta.is_file() || meta.len() > 64 * 1024 {
        return None;
    }
    let raw = fs::read_to_string(cfg_path).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let key_path_str = parsed.get("api_key_path")?.as_str()?.trim();
    if key_path_str.is_empty() {
        return None;
    }
    let resolved_key_path = expand_tilde(key_path_str, home);
    match read_api_key_file(&resolved_key_path) {
        Ok(key) => Some(LinearIdxDiscovery {
            api_key: Some(key),
            source_hint: Some(hint.to_string()),
            invalid_format: false,
        }),
        Err(ProbeErrorCode::InvalidApiKey) => Some(LinearIdxDiscovery {
            api_key: None,
            source_hint: Some(hint.to_string()),
            invalid_format: true,
        }),
        Err(_) => None,
    }
}

pub fn resolve_linear_idx_key_with_paths(
    override_cfg: Option<&Path>,
    probe_exe: Option<&Path>,
    home: &Path,
) -> LinearIdxDiscovery {
    if let Some(cfg) = override_cfg {
        return try_read_key_from_idx_config(cfg, "LINEAR_ISSUES_IDX_CONFIG", home).unwrap_or(
            LinearIdxDiscovery {
                api_key: None,
                source_hint: None,
                invalid_format: false,
            },
        );
    }

    let mut candidates: Vec<(PathBuf, &'static str)> = Vec::new();

    // 1. canonicalize(current_exe) -> ancestors().nth(4) -> <repo_root>/linear-index/config.local.json
    let exe_path = probe_exe
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_exe().ok());
    if let Some(exe) = exe_path
        && let Ok(exe_real) = fs::canonicalize(exe)
        && let Some(repo_root) = exe_real.ancestors().nth(4)
    {
        candidates.push((
            repo_root.join("linear-index").join("config.local.json"),
            "repo/linear-index/config.local.json",
        ));
    }

    // 2. canonicalize(~/.local/bin/linear-idx) -> ancestors().nth(2) -> <skill_root>/config.local.json
    let idx_bin = home.join(".local").join("bin").join("linear-idx");
    if let Ok(idx_real) = fs::canonicalize(idx_bin)
        && let Some(skill_root) = idx_real.ancestors().nth(2)
    {
        candidates.push((
            skill_root.join("config.local.json"),
            "linear-idx/config.local.json",
        ));
    }

    // 3..5. Standard harness skill config paths
    candidates.push((
        home.join(".gemini/config/skills/linear-index/config.local.json"),
        "~/.gemini/config/skills/linear-index/config.local.json",
    ));
    candidates.push((
        home.join(".claude/skills/linear-index/config.local.json"),
        "~/.claude/skills/linear-index/config.local.json",
    ));
    candidates.push((
        home.join(".agents/skills/linear-index/config.local.json"),
        "~/.agents/skills/linear-index/config.local.json",
    ));

    let mut saw_invalid = false;
    let mut invalid_hint = None;

    for (cfg_path, hint) in candidates {
        if let Some(found) = try_read_key_from_idx_config(&cfg_path, hint, home) {
            if found.api_key.is_some() {
                return found;
            }
            if found.invalid_format && !saw_invalid {
                saw_invalid = true;
                invalid_hint = found.source_hint;
            }
        }
    }

    // 6. Final fallback: ~/.config/linear/api_key
    let default_key_file = home.join(".config").join("linear").join("api_key");
    match read_api_key_file(&default_key_file) {
        Ok(key) => LinearIdxDiscovery {
            api_key: Some(key),
            source_hint: Some("~/.config/linear/api_key".to_string()),
            invalid_format: false,
        },
        Err(ProbeErrorCode::InvalidApiKey) => LinearIdxDiscovery {
            api_key: None,
            source_hint: Some("~/.config/linear/api_key".to_string()),
            invalid_format: true,
        },
        Err(_) => LinearIdxDiscovery {
            api_key: None,
            source_hint: invalid_hint,
            invalid_format: saw_invalid,
        },
    }
}

pub fn resolve_auth(
    secret_api_key: Option<&str>,
    use_linear_idx_key: bool,
    override_cfg: Option<&Path>,
    probe_exe: Option<&Path>,
    home: &Path,
) -> ResolvedAuth {
    let idx_disc = if use_linear_idx_key {
        resolve_linear_idx_key_with_paths(override_cfg, probe_exe, home)
    } else {
        LinearIdxDiscovery {
            api_key: None,
            source_hint: None,
            invalid_format: false,
        }
    };

    let has_linear_idx_key = idx_disc.api_key.is_some();
    let linear_idx_source_hint = idx_disc.source_hint.clone();

    if let Some(raw_secret) = secret_api_key
        && !raw_secret.is_empty()
    {
        return match normalize_personal_api_key(raw_secret) {
            Ok(normalized) => {
                let fp = auth_fingerprint("graphql_secret", &normalized);
                ResolvedAuth {
                    active_key: Some(ActiveApiKey {
                        source_kind: "graphql_secret",
                        key: normalized,
                        fingerprint: fp,
                    }),
                    key_status: KeyStatusV1 {
                        active_source: KeyActiveSource::PluginSecret,
                        has_plugin_secret: true,
                        has_linear_idx_key,
                        linear_idx_source_hint,
                    },
                    fallback_reason: None,
                }
            }
            Err(_) => ResolvedAuth {
                active_key: None,
                key_status: KeyStatusV1 {
                    active_source: KeyActiveSource::None,
                    has_plugin_secret: true,
                    has_linear_idx_key,
                    linear_idx_source_hint,
                },
                fallback_reason: Some(FallbackReason::InvalidApiKeyFormat),
            },
        };
    }

    if let Some(idx_key) = idx_disc.api_key {
        let fp = auth_fingerprint("graphql_linear_idx", &idx_key);
        return ResolvedAuth {
            active_key: Some(ActiveApiKey {
                source_kind: "graphql_linear_idx",
                key: idx_key,
                fingerprint: fp,
            }),
            key_status: KeyStatusV1 {
                active_source: KeyActiveSource::LinearIdx,
                has_plugin_secret: false,
                has_linear_idx_key: true,
                linear_idx_source_hint,
            },
            fallback_reason: None,
        };
    }

    ResolvedAuth {
        active_key: None,
        key_status: KeyStatusV1 {
            active_source: KeyActiveSource::None,
            has_plugin_secret: false,
            has_linear_idx_key: false,
            linear_idx_source_hint,
        },
        fallback_reason: Some(if idx_disc.invalid_format {
            FallbackReason::InvalidApiKeyFormat
        } else {
            FallbackReason::NoApiKey
        }),
    }
}
