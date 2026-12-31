//! Commit flag parsing, bounded `-F`/`--file` inspection, and single-commit AI attribution
//! verification private to `commit_attribution`.

use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::Path;

use super::{
    CommitAttrCtx, MAX_MSG_FILE_BYTES, block_attribution, block_commit,
    detect_ai_attribution_in_identity, detect_ai_attribution_in_message, ident, payload,
};
use crate::shell::{self, ResolvedWord, resolve_rel};

fn inspect_message_file(path: &Path) -> (bool, String) {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return (true, String::new()),
        Err(_) => return block_commit("unable to inspect `-F`/`--file` path (fail-closed)"),
    };
    if meta.file_type().is_symlink()
        || !meta.file_type().is_file()
        || meta.len() > MAX_MSG_FILE_BYTES
    {
        return block_commit(
            "`-F`/`--file` is symlink, non-regular, or exceeds 256 KiB (fail-closed)",
        );
    }
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return (true, String::new()),
        Err(_) => return block_commit("failed to read `-F`/`--file` (fail-closed)"),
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
        return block_commit("failed to read bounded `-F`/`--file` (fail-closed)");
    }
    detect_ai_attribution_in_message(&String::from_utf8_lossy(&buf))
        .map_or((true, String::new()), block_attribution)
}

#[derive(Default)]
struct ParsedCommitFlags {
    messages: Vec<String>,
    trailers: Vec<String>,
    authors: Vec<(String, bool)>,
    msg_files: Vec<(String, bool)>,
}

fn parse_commit_flags(args: &[ResolvedWord]) -> ParsedCommitFlags {
    let mut p = ParsedCommitFlags::default();
    let mut i = 0usize;
    while i < args.len() {
        let word = &args[i];
        let tok = word.text.as_str();
        if tok == "--" {
            break;
        }
        if let Some((flag, val)) = tok.split_once('=')
            && matches!(flag, "--message" | "--file" | "--trailer" | "--author")
        {
            match flag {
                "--message" => p.messages.push(val.to_string()),
                "--file" => p.msg_files.push((val.to_string(), word.has_unresolved)),
                "--trailer" => p.trailers.push(val.to_string()),
                "--author" => p.authors.push((val.to_string(), word.has_unresolved)),
                _ => {}
            }
            i += 1;
            continue;
        }
        if i + 1 < args.len()
            && matches!(
                tok,
                "-m" | "--message" | "-F" | "--file" | "--trailer" | "--author"
            )
        {
            let next_w = &args[i + 1];
            match tok {
                "-m" | "--message" => p.messages.push(next_w.text.clone()),
                "-F" | "--file" => p
                    .msg_files
                    .push((next_w.text.clone(), next_w.has_unresolved)),
                "--trailer" => p.trailers.push(next_w.text.clone()),
                "--author" => p.authors.push((next_w.text.clone(), next_w.has_unresolved)),
                _ => {}
            }
            i += 2;
            continue;
        }
        if tok.starts_with('-') && !tok.starts_with("--") && tok.len() > 1 {
            let mut next = false;
            for (idx, ch) in tok[1..].char_indices() {
                let end = 1 + idx + ch.len_utf8();
                match ch {
                    'm' => {
                        if end < tok.len() {
                            p.messages.push(tok[end..].to_string());
                        } else if i + 1 < args.len() {
                            p.messages.push(args[i + 1].text.clone());
                            next = true;
                        }
                        break;
                    }
                    'F' => {
                        if end < tok.len() {
                            p.msg_files
                                .push((tok[end..].to_string(), word.has_unresolved));
                        } else if i + 1 < args.len() {
                            p.msg_files
                                .push((args[i + 1].text.clone(), args[i + 1].has_unresolved));
                            next = true;
                        }
                        break;
                    }
                    'C' | 'c' | 't' => {
                        next = end == tok.len();
                        break;
                    }
                    'u' | 'S' => break,
                    _ => {}
                }
            }
            i += 1 + usize::from(next);
            continue;
        }
        i += 1;
    }
    p
}

pub(super) fn check_single_commit_attribution(
    ctx: &CommitAttrCtx<'_>,
    git_bin: &Path,
) -> (bool, String) {
    let lookup_env = |key: &str| -> Option<String> {
        if let Some(v) = ctx.seg_env.get(key) {
            return Some(v.clone());
        }
        if ctx.clear_env || ctx.unset_vars.contains(key) || ctx.seg_dynamic_env.contains(key) {
            return None;
        }
        std::env::var(key).ok()
    };

    for key in ident::IDENT_ENV_KEYS.iter().chain(&["EMAIL"]) {
        if let Some(val) = ctx.seg_env.get(*key)
            && val.trim().is_empty()
        {
            return block_commit(
                "explicit empty commit identity environment variable is prohibited",
            );
        }
    }

    let mut identity_configs = Vec::new();
    for cfg in &ctx.overrides.config_overrides {
        if cfg.key_unresolved
            || ((cfg.key.starts_with("include.") || cfg.key.starts_with("includeif."))
                && (cfg.val_unresolved || cfg.is_env))
        {
            return block_commit(
                "unresolved git `-c`/`--config-env` configuration key or include path (fail-closed)",
            );
        }
        if !ident::is_identity_config_key(&cfg.key) {
            continue;
        }
        let val = if !cfg.is_env {
            if cfg.val_unresolved {
                return block_commit("unresolved git `-c` commit identity override (fail-closed)");
            }
            cfg.val.clone()
        } else {
            if cfg.val_unresolved
                || cfg.val.is_empty()
                || !shell::is_valid_env_name(&cfg.val)
                || ctx.seg_dynamic_env.contains(&cfg.val)
            {
                return block_commit(
                    "unresolved or missing `--config-env` commit identity variable (fail-closed)",
                );
            }
            match lookup_env(&cfg.val) {
                Some(ev) => ev,
                None => {
                    return block_commit(
                        "unresolved or missing `--config-env` commit identity variable (fail-closed)",
                    );
                }
            }
        };
        if val.trim().is_empty() {
            return block_commit("explicit empty commit identity config override is prohibited");
        }
        let hit = if cfg.key.ends_with(".name") {
            detect_ai_attribution_in_identity(Some(&val), None)
        } else {
            detect_ai_attribution_in_identity(None, Some(&val))
        };
        if let Some(kind) = hit {
            return block_attribution(kind);
        }
        identity_configs.push((cfg.key.clone(), val));
    }

    let (ok_env_cfg, reason_env_cfg) =
        ident::check_env_git_configs(ctx, &lookup_env, &mut identity_configs);
    if !ok_env_cfg {
        return (false, reason_env_cfg);
    }

    for key in ident::IDENT_ENV_KEYS {
        let Some(val) = lookup_env(key) else {
            continue;
        };
        let hit = if key.ends_with("_NAME") {
            detect_ai_attribution_in_identity(Some(&val), None)
        } else {
            detect_ai_attribution_in_identity(None, Some(&val))
        };
        if let Some(kind) = hit {
            return block_attribution(kind);
        }
    }

    let parsed = parse_commit_flags(ctx.commit_args);
    for (a, has_unresolved) in &parsed.authors {
        if *has_unresolved {
            return block_commit("unresolved `--author` commit identity (fail-closed)");
        }
        if a.trim().is_empty() {
            return block_commit("explicit empty `--author` is prohibited");
        }
        let (n, e) = ident::parse_ident_pair(a, true);
        if n.is_none() && e.is_none() {
            return block_commit("unparseable empty `--author` is prohibited");
        }
        if let Some(kind) = detect_ai_attribution_in_identity(n, e) {
            return block_attribution(kind);
        }
    }

    let all_four_explicit = ident::IDENT_ENV_KEYS
        .iter()
        .all(|k| ctx.seg_env.get(*k).is_some_and(|v| !v.trim().is_empty()));
    if !all_four_explicit {
        let (ok, reason) = ident::check_git_var_identities(ctx, &identity_configs, git_bin);
        if !ok {
            return (false, reason);
        }
    }

    let mut texts: Vec<String> = parsed.messages;
    texts.extend(parsed.trailers.into_iter().map(|t| {
        if let Some(sep) = t.find([':', '='])
            && t.as_bytes()[sep] == b'='
        {
            format!("{}: {}", t[..sep].trim(), t[sep + 1..].trim())
        } else {
            t
        }
    }));
    texts.extend(ctx.heredocs.iter().chain(ctx.here_strings).cloned());
    ctx.substitutions
        .iter()
        .for_each(|s| payload::extract_subst_payloads(s, 0, &mut texts));

    let mut disk_files = Vec::new();
    for (file, has_unresolved) in &parsed.msg_files {
        if *has_unresolved {
            return block_commit("unable to inspect unresolved `-F`/`--file` path (fail-closed)");
        }
        if file == "-" {
            let has_modeled_stdin =
                !ctx.heredocs.is_empty() || !ctx.here_strings.is_empty() || ctx.is_pipe_consumer;
            if ctx.had_file_input_redir || !has_modeled_stdin || ctx.stdin_unresolved {
                return block_commit(
                    "unable to verify stdin content for `git commit -F -` (fail-closed)",
                );
            }
            texts.extend(ctx.prev_pipe.iter().cloned());
        } else {
            let resolved = resolve_rel(ctx.effective_cwd, file);
            if let Some(staged) = ctx.pending_files.get(&resolved) {
                if staged.has_unknown_content {
                    return block_commit(
                        "unable to verify `-F`/`--file` after incomplete or dynamic write (fail-closed)",
                    );
                }
                texts.extend(staged.payloads.iter().cloned());
                if !staged.overwrote_disk {
                    if ctx.unknown_target_write {
                        return block_commit(
                            "unable to verify `-F`/`--file` after write to unresolved path (fail-closed)",
                        );
                    }
                    disk_files.push(resolved);
                }
            } else {
                if ctx.unknown_target_write {
                    return block_commit(
                        "unable to verify `-F`/`--file` after write to unresolved path (fail-closed)",
                    );
                }
                disk_files.push(resolved);
            }
        }
    }
    if let Some(kind) = texts
        .iter()
        .find_map(|t| detect_ai_attribution_in_message(t))
    {
        return block_attribution(kind);
    }
    for path in disk_files {
        let (ok, reason) = inspect_message_file(&path);
        if !ok {
            return (false, reason);
        }
    }
    (true, String::new())
}
