//! `git commit` AI attribution PreToolUse gate.
//!
//! Uses pure ASCII POSIX ERE patterns identical across Rust, local macOS/BSD `grep -iEq`,
//! and GitHub Actions GNU `grep -iEq`, checking commit messages, heredocs, `-F` files,
//! `--trailer`, explicit identity overrides, and effective `git var` author/committer identity.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::{Regex, RegexBuilder};

use crate::commit_secrets::{
    GitTargetOverride, commit_args_have_dry_run_or_help, parse_git_global_opts_resolved,
};
use crate::shell::{
    self, BranchTracker, CdTarget, Connector, MAX_SUBST_DEPTH, NavMerge, ResolvedUnwrappedCommand,
    ResolvedWord, VarMap, resolve_rel,
};

#[path = "commit_attribution_ident.rs"]
mod ident;
#[path = "commit_attribution_nav.rs"]
mod nav;
#[path = "commit_attribution_payload.rs"]
mod payload;

use nav::{
    AttrNavState, PendingWrite, apply_attr_export, apply_attr_unset, extend_unique,
    is_sensitive_attr_env, record_pending_outputs_for_state, sync_attr_export_path_flags,
};

pub(super) const MAX_MSG_FILE_BYTES: u64 = 256 * 1024;

pub const TRAILER_ERE: &str = r"^[[:space:]]*co-authored-by:[[:space:]]*.*((^|[^[:alnum:]])(anthropic|claude|openai|codex|chatgpt|gpt-[0-9a-z]+|cursor|copilot|cursoragent|gemini|google[[:space:]]+deepmind|bard|devin|cognition|antigravity|windsurf|codeium|aider|deepseek|qwen|mistral|llama)([^[:alnum:]]|$)|@anthropic\.com|@openai\.com|cursoragent@cursor|copilot-swe-agent|cursor@users\.noreply|copilot@users\.noreply|noreply@google\.com|@devin\.ai)";

pub const GENERATED_ERE: &str = r"^[[:space:]]*([^[:alnum:][:space:]]+[[:space:]]*)?generated[[:space:]]+(with|by)[[:space:]]+\[?(claude([[:space:]]+code)?|cursor|codex|chatgpt|github[[:space:]]+copilot|copilot|gemini|antigravity|devin|windsurf|codeium|aider)([^[:alnum:]]|$)";

pub const NAME_ERE: &str = r"(^|[^[:alnum:]])(anthropic|claude|openai|codex|chatgpt|gpt|cursor ?agent|copilot|gemini|bard|devin|antigravity|windsurf|codeium|aider|deepseek|qwen|mistral|llama)([^[:alnum:]]|$)";

pub const EMAIL_ERE: &str = r"@anthropic\.com|@openai\.com|cursoragent@cursor|copilot-swe-agent|cursor@users\.noreply|copilot@users\.noreply|noreply@google\.com|@devin\.ai|devin-ai-integration\[bot\]";

fn ci_regex(pat: &str) -> Regex {
    RegexBuilder::new(pat)
        .case_insensitive(true)
        .build()
        .unwrap_or_else(|_| unreachable!("static ERE regex must compile"))
}

/// Scan commit message line-by-line (never echoing offending lines).
pub fn detect_ai_attribution_in_message(msg: &str) -> Option<&'static str> {
    static TRAILER: OnceLock<Regex> = OnceLock::new();
    static GENERATED: OnceLock<Regex> = OnceLock::new();
    let tr = TRAILER.get_or_init(|| ci_regex(TRAILER_ERE));
    let gen_re = GENERATED.get_or_init(|| ci_regex(GENERATED_ERE));
    for raw_line in msg.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if tr.is_match(line) {
            return Some("AI Co-Authored-By trailer");
        }
        if gen_re.is_match(line) {
            return Some("AI Generated-with footer");
        }
    }
    None
}

/// Check author/committer display name and email against shared EREs.
pub fn detect_ai_attribution_in_identity(
    name: Option<&str>,
    email: Option<&str>,
) -> Option<&'static str> {
    static NAME: OnceLock<Regex> = OnceLock::new();
    static EMAIL: OnceLock<Regex> = OnceLock::new();
    if let Some(n) = name
        && NAME.get_or_init(|| ci_regex(NAME_ERE)).is_match(n)
    {
        return Some("AI author/committer name");
    }
    if let Some(e) = email
        && EMAIL.get_or_init(|| ci_regex(EMAIL_ERE)).is_match(e)
    {
        return Some("AI author/committer email");
    }
    None
}

pub(super) fn block_commit(detail: &str) -> (bool, String) {
    (
        false,
        format!(
            "BLOCKED `git commit`: {detail} (set AGY_ALLOW_AI_ATTRIBUTION=1 only for explicit user-approved exceptions)."
        ),
    )
}

pub(super) fn block_attribution(kind: &str) -> (bool, String) {
    block_commit(&format!(
        "detected {kind}; AI attribution (Co-Authored-By, Generated-with, or AI author/committer identity) is prohibited"
    ))
}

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

pub(super) struct CommitAttrCtx<'a> {
    pub commit_args: &'a [ResolvedWord],
    pub effective_cwd: &'a Path,
    pub explicit_gd: Option<&'a Path>,
    pub overrides: &'a GitTargetOverride,
    pub seg_env: &'a BTreeMap<String, String>,
    pub clear_env: bool,
    pub unset_vars: &'a BTreeSet<String>,
    pub heredocs: &'a [String],
    pub here_strings: &'a [String],
    pub substitutions: &'a [String],
    pub prev_pipe: &'a [String],
    pub pending_files: &'a BTreeMap<PathBuf, PendingWrite>,
}

#[derive(Default)]
struct ParsedCommitFlags {
    messages: Vec<String>,
    trailers: Vec<String>,
    authors: Vec<String>,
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
                "--author" => p.authors.push(val.to_string()),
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
                "--author" => p.authors.push(next_w.text.clone()),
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

fn check_single_commit_attribution(ctx: &CommitAttrCtx<'_>, git_bin: &Path) -> (bool, String) {
    let lookup_env = |key: &str| -> Option<String> {
        if let Some(v) = ctx.seg_env.get(key) {
            return Some(v.clone());
        }
        if ctx.clear_env || ctx.unset_vars.contains(key) {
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
    for (k, v) in &ctx.overrides.config_overrides {
        if !ident::is_identity_config_key(k) {
            continue;
        }
        let val = match v.strip_prefix("$ENV:") {
            Some(env_name) => match lookup_env(env_name) {
                Some(ev) => ev,
                None => continue,
            },
            None => v.clone(),
        };
        if val.trim().is_empty() {
            return block_commit("explicit empty commit identity config override is prohibited");
        }
        let hit = if k.ends_with(".name") {
            detect_ai_attribution_in_identity(Some(&val), None)
        } else {
            detect_ai_attribution_in_identity(None, Some(&val))
        };
        if let Some(kind) = hit {
            return block_attribution(kind);
        }
        identity_configs.push((k.clone(), val));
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
    for a in &parsed.authors {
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
            texts.extend(ctx.prev_pipe.iter().cloned());
        } else {
            let resolved = resolve_rel(ctx.effective_cwd, file);
            if let Some(staged) = ctx.pending_files.get(&resolved) {
                texts.extend(staged.payloads.iter().cloned());
                if !staged.overwrote_disk {
                    disk_files.push(resolved);
                }
            } else {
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

fn check_git_segment(
    st: &AttrNavState,
    u: &ResolvedUnwrappedCommand,
    seg: &shell::ShellSegment,
    hs: &[String],
    prev_pipe: &[String],
    git_bin: &Path,
) -> (bool, String) {
    let mut overrides = GitTargetOverride {
        gd_unresolved: !u.clear_env && st.exported_git_dir_unresolved,
        wt_unresolved: !u.clear_env && st.exported_work_tree_unresolved,
        ..GitTargetOverride::default()
    };
    let mut eff_cwd = st.cur_dir.clone();
    for chdir in &u.chdirs {
        if chdir.has_unresolved {
            overrides.target_unresolved = true;
        } else {
            overrides.had_abs_dir |= Path::new(&chdir.text).is_absolute();
            eff_cwd = resolve_rel(&eff_cwd, &chdir.text);
        }
    }

    let (mut seg_env, mut unset_vars) = if u.clear_env {
        (BTreeMap::new(), BTreeSet::new())
    } else {
        (st.exported_env.clone(), st.unset_env.clone())
    };
    for un in &u.unset_vars {
        seg_env.remove(un);
        unset_vars.insert(un.clone());
        if un == "GIT_DIR" {
            overrides.gd_unresolved = false;
        } else if un == "GIT_WORK_TREE" {
            overrides.wt_unresolved = false;
        }
    }
    let mut unresolved_ident_env = false;
    for (k, val) in &u.env_vars {
        if k == "GIT_DIR" {
            if val.has_unresolved {
                overrides.gd_unresolved = true;
                seg_env.remove(k);
            } else {
                overrides.gd_unresolved = false;
                if !val.text.is_empty() && Path::new(&val.text).is_absolute() {
                    overrides.had_abs_git_dir = true;
                }
                seg_env.insert(k.clone(), val.text.clone());
            }
            unset_vars.remove(k);
        } else if k == "GIT_WORK_TREE" {
            if val.has_unresolved {
                overrides.wt_unresolved = true;
                seg_env.remove(k);
            } else {
                overrides.wt_unresolved = false;
                if !val.text.is_empty() && Path::new(&val.text).is_absolute() {
                    overrides.had_abs_work_tree = true;
                }
                seg_env.insert(k.clone(), val.text.clone());
            }
            unset_vars.remove(k);
        } else if val.has_unresolved && is_sensitive_attr_env(k) {
            unresolved_ident_env = true;
        } else {
            seg_env.insert(k.clone(), val.text.clone());
            unset_vars.remove(k);
        }
    }

    let rel_env = |key: &str| {
        seg_env
            .get(key)
            .filter(|v| !v.is_empty())
            .map(|v| resolve_rel(&eff_cwd, v))
    };
    let (mut gd, mut wt) = (rel_env("GIT_DIR"), rel_env("GIT_WORK_TREE"));
    let (j, subcmd) =
        parse_git_global_opts_resolved(&u.words, 1, &mut eff_cwd, &mut gd, &mut wt, &mut overrides);
    if subcmd != Some("commit") || commit_args_have_dry_run_or_help(&u.words[j + 1..]).0 {
        return (true, String::new());
    }
    if (!u.clear_env && st.env_ambiguous) || unresolved_ident_env {
        return block_commit("ambiguous or unresolved commit identity environment (fail-closed)");
    }
    if overrides.is_unresolved_dir(st.dir_unknown) {
        return block_commit("unable to resolve git repository directory (fail-closed)");
    }

    let effective_repo_cwd = if !overrides.had_abs_dir
        && overrides.had_abs_git_dir
        && overrides.had_abs_work_tree
        && !eff_cwd.is_dir()
    {
        wt.as_deref().unwrap_or(&eff_cwd)
    } else {
        &eff_cwd
    };

    check_single_commit_attribution(
        &CommitAttrCtx {
            commit_args: &u.words[j + 1..],
            effective_cwd: effective_repo_cwd,
            explicit_gd: gd.as_deref(),
            overrides: &overrides,
            seg_env: &seg_env,
            clear_env: u.clear_env,
            unset_vars: &unset_vars,
            heredocs: &seg.heredocs,
            here_strings: hs,
            substitutions: &seg.substitutions,
            prev_pipe,
            pending_files: &st.pending_files,
        },
        git_bin,
    )
}

fn check_git_commit_attribution_inner(
    cmd: &str,
    initial_states: &[AttrNavState],
    cwd: &Path,
    depth: usize,
    git_bin: &Path,
) -> (bool, String) {
    if depth > MAX_SUBST_DEPTH {
        return (true, String::new());
    }

    let mut tracker = BranchTracker::new(initial_states, cwd);
    let mut prev_pipe: Vec<String> = Vec::new();

    for seg in shell::split_segments(cmd) {
        if seg.connector != Connector::Pipe {
            prev_pipe.clear();
        }
        tracker.on_connector(seg.connector);
        tracker.open_subshells(seg.opens);

        for sub in &seg.substitutions {
            let (ok, reason) =
                check_git_commit_attribution_inner(sub, &tracker.active, cwd, depth + 1, git_bin);
            if !ok {
                return (false, reason);
            }
        }

        let hs = payload::extract_here_strings(&seg.text);
        let (clean, redir_targets, had_any_redir) =
            shell::extract_redirections_and_clean_raw_with_flag(&seg.text);
        let raw_words = shell::tokenize_raw_words(&clean);

        if let Some((negated, pairs)) = shell::extract_pure_assignments(&raw_words) {
            prev_pipe.clear();
            if seg.in_pipe {
                let post = tracker.active.clone();
                tracker.finish_segment(post.clone(), post, negated);
            } else {
                let pre_active = tracker.active.clone();
                let mut all_static = true;
                let mut updated_states = Vec::with_capacity(pre_active.len());
                for mut st in pre_active.clone() {
                    for (name, rhs_word) in &pairs {
                        let full = rhs_word.resolve(&st.shell_vars);
                        if !full.has_unresolved {
                            let val = full
                                .text
                                .get(name.len() + 1..)
                                .unwrap_or_default()
                                .to_string();
                            st.shell_vars.insert(name.clone(), val.clone());
                            if st.exported_env.contains_key(name) {
                                st.exported_env.insert(name.clone(), val.clone());
                                sync_attr_export_path_flags(&mut st, name, Some(&val), false);
                            }
                        } else {
                            all_static = false;
                            st.shell_vars.remove(name);
                            if st.exported_env.remove(name).is_some() {
                                sync_attr_export_path_flags(&mut st, name, None, true);
                                if is_sensitive_attr_env(name) {
                                    st.env_ambiguous = true;
                                }
                            }
                        }
                    }
                    updated_states.push(st);
                }
                let must_succeed = all_static && seg.substitutions.is_empty() && !had_any_redir;
                let fail_states = if must_succeed {
                    Vec::new()
                } else if all_static && seg.substitutions.is_empty() {
                    pre_active
                } else {
                    updated_states.clone()
                };
                tracker.finish_segment(updated_states, fail_states, negated);
            }
        } else {
            let mut next_succ = Vec::new();
            let mut next_fail = Vec::new();
            let mut next_pipe = Vec::new();
            let mut seg_negated = false;

            for st in &tracker.active {
                let resolved_toks = shell::resolve_words(&raw_words, st.shell_vars());
                let u = shell::unwrap_command_prefix_resolved(&resolved_toks);
                seg_negated = u.negated;

                let Some((cmd0_raw, cmd_args)) = u.words.split_first() else {
                    next_succ.push(st.clone());
                    next_fail.push(st.clone());
                    continue;
                };
                let cmd0 = shell::basename(&cmd0_raw.text);
                let plain_args: Vec<String> = cmd_args.iter().map(|w| w.text.clone()).collect();
                let produced = payload::extract_stdout_payloads(
                    cmd0,
                    &plain_args,
                    &seg.heredocs,
                    &hs,
                    &prev_pipe,
                );
                extend_unique(&mut next_pipe, &produced);

                let mut st_after_io = st.clone();
                record_pending_outputs_for_state(
                    &mut st_after_io,
                    &u.chdirs,
                    cmd0,
                    cmd_args,
                    &redir_targets,
                    &produced,
                );

                if cmd0 == "export" && !seg.in_pipe {
                    let mut updated = st_after_io.clone();
                    apply_attr_export(&mut updated, cmd_args);
                    next_succ.push(updated);
                    next_fail.push(st_after_io);
                } else if cmd0 == "unset" && !seg.in_pipe {
                    let mut updated = st_after_io;
                    apply_attr_unset(&mut updated, cmd_args);
                    next_succ.push(updated.clone());
                    next_fail.push(updated);
                } else if cmd0 == "cd" && !seg.in_pipe {
                    let mut updated = st_after_io.clone();
                    match shell::parse_cd_target_resolved(cmd_args) {
                        CdTarget::Static(d) => {
                            let is_abs = Path::new(d).is_absolute();
                            updated.prev_dir = Some(st_after_io.cur_dir.clone());
                            updated.cur_dir = resolve_rel(&st_after_io.cur_dir, d);
                            if is_abs {
                                updated.dir_unknown = false;
                            }
                        }
                        CdTarget::Home => {
                            if let Some(home) = std::env::var_os("HOME") {
                                updated.prev_dir = Some(st_after_io.cur_dir.clone());
                                updated.cur_dir = PathBuf::from(home);
                                updated.dir_unknown = false;
                            } else {
                                updated.dir_unknown = true;
                            }
                        }
                        CdTarget::Previous => {
                            if let Some(prev) = st_after_io.prev_dir.clone() {
                                updated.prev_dir = Some(st_after_io.cur_dir.clone());
                                updated.cur_dir = prev;
                            } else {
                                updated.dir_unknown = true;
                            }
                        }
                        CdTarget::Dynamic => {
                            updated.dir_unknown = true;
                        }
                    }
                    let may_fail = updated.dir_unknown || !updated.cur_dir.is_dir();
                    next_succ.push(updated);
                    if may_fail {
                        next_fail.push(st_after_io);
                    }
                } else {
                    if cmd0 == "git" {
                        let (ok, reason) =
                            check_git_segment(&st_after_io, &u, &seg, &hs, &prev_pipe, git_bin);
                        if !ok {
                            return (false, reason);
                        }
                    }
                    next_succ.push(st_after_io.clone());
                    next_fail.push(st_after_io);
                }
            }

            prev_pipe = next_pipe;
            tracker.finish_segment(next_succ, next_fail, seg_negated);
        }

        tracker.close_subshells(seg.closes);
    }
    (true, String::new())
}

#[doc(hidden)]
pub fn check_git_commit_attribution_with_git_bin(
    cmd: &str,
    cwd: &Path,
    git_bin: &Path,
) -> (bool, String) {
    let initial = AttrNavState {
        cur_dir: cwd.to_path_buf(),
        prev_dir: None,
        dir_unknown: false,
        exported_env: BTreeMap::new(),
        unset_env: BTreeSet::new(),
        env_ambiguous: false,
        exported_git_dir_unresolved: false,
        exported_work_tree_unresolved: false,
        shell_vars: VarMap::new(),
        pending_files: BTreeMap::new(),
    };
    check_git_commit_attribution_inner(cmd, &[initial], cwd, 0, git_bin)
}

/// Inspect a shell command for `git commit` invocations carrying AI attribution in messages,
/// heredocs, `-F` files, trailers, or author/committer identities.
pub fn check_git_commit_attribution(cmd: &str, cwd: &Path) -> (bool, String) {
    check_git_commit_attribution_with_git_bin(cmd, cwd, Path::new("git"))
}
