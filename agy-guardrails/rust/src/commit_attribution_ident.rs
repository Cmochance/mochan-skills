//! Isolated Git identity resolution, simplified INI config scanning, and fail-closed `git var`
//! verification for `commit_attribution`.

use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::Path;
use std::process::Command;

use super::{
    CommitAttrCtx, MAX_MSG_FILE_BYTES, block_attribution, block_commit,
    detect_ai_attribution_in_identity,
};
use crate::shell::resolve_rel;

const MAX_GIT_CONFIG_COUNT: usize = 64;

pub(super) const IDENT_ENV_KEYS: &[&str] = &[
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
];

const SAFE_PASSTHROUGH_ENV: &[&str] = &[
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
    "EMAIL",
    "GIT_CONFIG_NOSYSTEM",
];

pub(super) fn is_identity_config_key(key: &str) -> bool {
    matches!(
        key,
        "user.name"
            | "user.email"
            | "author.name"
            | "author.email"
            | "committer.name"
            | "committer.email"
    )
}

pub(super) fn parse_ident_pair(raw: &str, allow_bare: bool) -> (Option<&str>, Option<&str>) {
    let t = raw.trim();
    if let Some((before, rest)) = t.rsplit_once('<')
        && let Some((email, _)) = rest.split_once('>')
    {
        let (n, e) = (before.trim(), email.trim());
        return ((!n.is_empty()).then_some(n), (!e.is_empty()).then_some(e));
    }
    if !allow_bare || t.is_empty() {
        (None, None)
    } else if t.contains('@') {
        (None, Some(t))
    } else {
        (Some(t), None)
    }
}

fn strip_ini_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_quote = false;
    let mut chars = raw.trim_start().chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' && in_quote {
            if let Some(next) = chars.next() {
                out.push(next);
            }
            continue;
        }
        if ch == '"' {
            in_quote = !in_quote;
            continue;
        }
        if !in_quote && matches!(ch, '#' | ';') {
            break;
        }
        out.push(ch);
    }
    out.trim().to_string()
}

fn parse_ini_identity_section(trimmed: &str) -> Option<&'static str> {
    let inner = trimmed.strip_prefix('[')?.strip_suffix(']')?.trim();
    if inner.contains('"') || inner.contains(char::is_whitespace) {
        return None;
    }
    match inner.to_ascii_lowercase().as_str() {
        "user" => Some("user"),
        "author" => Some("author"),
        "committer" => Some("committer"),
        _ => None,
    }
}

/// Pure Rust bounded scanner for `[user]` / `[author]` / `[committer]` identity fields inside an
/// external gitconfig file (`GIT_CONFIG_GLOBAL` / `GIT_CONFIG_SYSTEM`) without executing Git
/// includes or hooks.
pub(super) fn inspect_gitconfig_file_identities(path: &Path) -> (bool, String) {
    if path == Path::new("/dev/null") {
        return (true, String::new());
    }
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return (true, String::new()),
        Err(_) => return block_commit("unable to inspect external gitconfig path (fail-closed)"),
    };
    if meta.file_type().is_symlink()
        || !meta.file_type().is_file()
        || meta.len() > MAX_MSG_FILE_BYTES
    {
        return block_commit(
            "external gitconfig path is symlink, non-regular, or exceeds 256 KiB (fail-closed)",
        );
    }
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return (true, String::new()),
        Err(_) => return block_commit("failed to read external gitconfig (fail-closed)"),
    };
    let mut buf = Vec::new();
    let bad_meta = file
        .metadata()
        .is_ok_and(|m| !m.file_type().is_file() || m.len() > MAX_MSG_FILE_BYTES);
    if bad_meta
        || file
            .take(MAX_MSG_FILE_BYTES + 1)
            .read_to_end(&mut buf)
            .is_err()
        || buf.len() as u64 > MAX_MSG_FILE_BYTES
    {
        return block_commit("failed to read bounded external gitconfig (fail-closed)");
    }

    let content = String::from_utf8_lossy(&buf);
    let mut section: Option<&'static str> = None;
    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if trimmed.starts_with('[') {
            section = parse_ini_identity_section(trimmed);
            continue;
        }
        if section.is_some()
            && let Some((k_raw, v_raw)) = trimmed.split_once('=')
        {
            let key = k_raw.trim().to_ascii_lowercase();
            let val = strip_ini_value(v_raw);
            let hit = match key.as_str() {
                "name" => detect_ai_attribution_in_identity(Some(&val), None),
                "email" => detect_ai_attribution_in_identity(None, Some(&val)),
                _ => None,
            };
            if let Some(kind) = hit {
                return block_attribution(kind);
            }
        }
    }
    (true, String::new())
}

/// Inspect `GIT_CONFIG_GLOBAL`, `GIT_CONFIG_SYSTEM`, and `GIT_CONFIG_COUNT`/`KEY_i`/`VALUE_i`
/// purely in Rust (never forwarding execution-control env vars to the `git var` subprocess).
pub(super) fn check_env_git_configs(
    ctx: &CommitAttrCtx<'_>,
    lookup_env: &dyn Fn(&str) -> Option<String>,
    identity_configs: &mut Vec<(String, String)>,
) -> (bool, String) {
    for cfg_env in ["GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM"] {
        if let Some(raw_path) = ctx.seg_env.get(cfg_env)
            && !raw_path.trim().is_empty()
        {
            let resolved = resolve_rel(ctx.effective_cwd, raw_path.trim());
            let (ok, reason) = inspect_gitconfig_file_identities(&resolved);
            if !ok {
                return (false, reason);
            }
        }
    }

    if let Some(count_raw) = lookup_env("GIT_CONFIG_COUNT") {
        let trimmed = count_raw.trim();
        if !trimmed.is_empty() {
            let Ok(count) = trimmed.parse::<usize>() else {
                return block_commit("invalid GIT_CONFIG_COUNT value (fail-closed)");
            };
            if count > MAX_GIT_CONFIG_COUNT {
                return block_commit("GIT_CONFIG_COUNT exceeds 64-entry safety cap (fail-closed)");
            }
            for i in 0..count {
                let Some(raw_key) = lookup_env(&format!("GIT_CONFIG_KEY_{i}")) else {
                    continue;
                };
                let key = raw_key.trim().to_ascii_lowercase();
                if !is_identity_config_key(&key) {
                    continue;
                }
                let val = lookup_env(&format!("GIT_CONFIG_VALUE_{i}")).unwrap_or_default();
                if val.trim().is_empty() {
                    return block_commit(
                        "explicit empty Git identity override in GIT_CONFIG_COUNT is prohibited",
                    );
                }
                let hit = if key.ends_with(".name") {
                    detect_ai_attribution_in_identity(Some(&val), None)
                } else {
                    detect_ai_attribution_in_identity(None, Some(&val))
                };
                if let Some(kind) = hit {
                    return block_attribution(kind);
                }
                identity_configs.push((key, val));
            }
        }
    }

    (true, String::new())
}

/// Resolve effective author/committer identity via `git var` using strict env/config allowlists
/// and fail-closed handling for spawn failure, non-zero exit, and incomplete output.
pub(super) fn check_git_var_identities(
    ctx: &CommitAttrCtx<'_>,
    identity_configs: &[(String, String)],
    git_bin: &Path,
) -> (bool, String) {
    if !ctx.effective_cwd.is_dir() {
        return (true, String::new());
    }
    for var_name in ["GIT_AUTHOR_IDENT", "GIT_COMMITTER_IDENT"] {
        let mut cmd = Command::new(git_bin);
        cmd.arg("-C").arg(ctx.effective_cwd);
        if let Some(gd) = ctx.explicit_gd {
            cmd.arg("--git-dir").arg(gd);
        }
        for (k, v) in identity_configs {
            if is_identity_config_key(k) {
                cmd.arg("-c").arg(format!("{k}={v}"));
            }
        }
        // Never forward raw GIT_DIR/GIT_WORK_TREE or untrusted execution-control env vars.
        cmd.env_remove("GIT_DIR").env_remove("GIT_WORK_TREE");
        if ctx.clear_env {
            for k in SAFE_PASSTHROUGH_ENV {
                cmd.env_remove(k);
            }
        }
        for u in ctx.unset_vars {
            if SAFE_PASSTHROUGH_ENV.contains(&u.as_str()) {
                cmd.env_remove(u);
            }
        }
        for (k, v) in ctx.seg_env {
            if SAFE_PASSTHROUGH_ENV.contains(&k.as_str()) {
                cmd.env(k, v);
            }
        }
        cmd.args(["var", var_name]);

        let out = match cmd.output() {
            Ok(o) => o,
            Err(_) => {
                return block_commit(
                    "failed to spawn `git var` to verify commit identity (fail-closed)",
                );
            }
        };
        if !out.status.success() {
            return block_commit(
                "`git var` exited non-zero while verifying commit identity (fail-closed)",
            );
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let (name, email) = parse_ident_pair(&text, false);
        let (Some(n), Some(e)) = (name, email) else {
            return block_commit("`git var` returned incomplete commit identity (fail-closed)");
        };
        if let Some(kind) = detect_ai_attribution_in_identity(Some(n), Some(e)) {
            return block_attribution(kind);
        }
    }
    (true, String::new())
}
