//! `git commit` AI attribution PreToolUse gate.
//!
//! Uses pure ASCII POSIX ERE patterns identical across Rust, local macOS/BSD `grep -iEq`,
//! and GitHub Actions GNU `grep -iEq`, checking commit messages, heredocs, `-F` files,
//! `--trailer`, explicit identity overrides, and effective `git var` author/committer identity.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::{Regex, RegexBuilder};

use crate::commit_secrets::{
    GitTargetOverride, commit_args_have_dry_run_or_help, parse_git_global_opts_resolved,
};
use crate::shell::{
    self, AssignOp, BranchTracker, CdTarget, Connector, MAX_SUBST_DEPTH, NavMerge,
    ResolvedUnwrappedCommand, ResolvedWord, ShellStateEffect, VarEntry, VarMap, resolve_rel,
};

#[path = "commit_attribution_check.rs"]
mod check;
#[path = "commit_attribution_ident.rs"]
mod ident;
#[path = "commit_attribution_nav.rs"]
mod nav;
#[path = "commit_attribution_payload.rs"]
mod payload;

use check::check_single_commit_attribution;
use nav::{
    AttrNavState, PendingWrite, apply_attr_shell_effect, extend_unique,
    invalidate_pending_for_file_mutator, is_sensitive_attr_env, merge_fail_branch_pending,
    record_pending_outputs_for_state,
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

pub(super) struct CommitAttrCtx<'a> {
    pub commit_args: &'a [ResolvedWord],
    pub effective_cwd: &'a Path,
    pub explicit_gd: Option<&'a Path>,
    pub overrides: &'a GitTargetOverride,
    pub seg_env: &'a BTreeMap<String, String>,
    pub seg_dynamic_env: &'a BTreeSet<String>,
    pub clear_env: bool,
    pub unset_vars: &'a BTreeSet<String>,
    pub heredocs: &'a [String],
    pub here_strings: &'a [String],
    pub substitutions: &'a [String],
    pub prev_pipe: &'a [String],
    pub is_pipe_consumer: bool,
    pub had_file_input_redir: bool,
    pub stdin_unresolved: bool,
    pub pending_files: &'a BTreeMap<PathBuf, PendingWrite>,
    pub unknown_target_write: bool,
}

#[allow(clippy::too_many_arguments)]
fn check_git_segment(
    st: &AttrNavState,
    u: &ResolvedUnwrappedCommand,
    seg: &shell::ShellSegment,
    heredocs: &[String],
    hs: &[String],
    prev_pipe: &[String],
    had_file_input_redir: bool,
    stdin_unresolved: bool,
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

    let (mut seg_env, mut seg_dynamic_env, mut unset_vars) = if u.clear_env {
        (BTreeMap::new(), BTreeSet::new(), BTreeSet::new())
    } else {
        (
            st.exported_env.clone(),
            st.dynamic_exported_env.clone(),
            st.unset_env.clone(),
        )
    };
    let mut has_unresolved_env_unset = false;
    for un in &u.unset_vars {
        if un.has_unresolved {
            has_unresolved_env_unset = true;
            overrides.gd_unresolved = true;
            overrides.wt_unresolved = true;
            continue;
        }
        seg_env.remove(&un.text);
        seg_dynamic_env.remove(&un.text);
        unset_vars.insert(un.text.clone());
        if un.text == "GIT_DIR" {
            overrides.gd_unresolved = false;
        } else if un.text == "GIT_WORK_TREE" {
            overrides.wt_unresolved = false;
        }
    }

    for (k, val) in &u.env_vars {
        if k == "GIT_DIR" {
            if val.has_unresolved {
                overrides.gd_unresolved = true;
                seg_env.remove(k);
                seg_dynamic_env.insert(k.clone());
            } else {
                overrides.gd_unresolved = false;
                seg_dynamic_env.remove(k);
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
                seg_dynamic_env.insert(k.clone());
            } else {
                overrides.wt_unresolved = false;
                seg_dynamic_env.remove(k);
                if !val.text.is_empty() && Path::new(&val.text).is_absolute() {
                    overrides.had_abs_work_tree = true;
                }
                seg_env.insert(k.clone(), val.text.clone());
            }
            unset_vars.remove(k);
        } else if val.has_unresolved {
            seg_env.remove(k);
            seg_dynamic_env.insert(k.clone());
            unset_vars.remove(k);
        } else {
            seg_dynamic_env.remove(k);
            seg_env.insert(k.clone(), val.text.clone());
            unset_vars.remove(k);
        }
    }

    let unresolved_ident_env =
        has_unresolved_env_unset || seg_dynamic_env.iter().any(|k| is_sensitive_attr_env(k));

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
            seg_dynamic_env: &seg_dynamic_env,
            clear_env: u.clear_env,
            unset_vars: &unset_vars,
            heredocs,
            here_strings: hs,
            substitutions: &seg.substitutions,
            prev_pipe,
            is_pipe_consumer: seg.connector == Connector::Pipe,
            had_file_input_redir,
            stdin_unresolved,
            pending_files: &st.pending_files,
            unknown_target_write: st.unknown_target_write,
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
    let mut prev_pipe_has_unknown = false;

    for seg in shell::split_segments(cmd) {
        if seg.connector != Connector::Pipe {
            prev_pipe.clear();
            prev_pipe_has_unknown = false;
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

        let (clean, redir_targets, had_any_redir, had_file_input_redir) =
            shell::extract_redirections_and_clean_raw_with_flag(&seg.text);
        let raw_words = shell::tokenize_raw_words(&clean);

        if let Some((negated, pairs)) = shell::extract_pure_assignments(&raw_words) {
            prev_pipe.clear();
            prev_pipe_has_unknown = false;
            if seg.in_pipe {
                let mut post = Vec::with_capacity(tracker.active.len());
                let mut fail = Vec::with_capacity(tracker.active.len());
                for st in &tracker.active {
                    let mut st_io = st.clone();
                    if !redir_targets.is_empty() {
                        let empty_ok = seg.heredocs.is_empty()
                            && !had_file_input_redir
                            && seg.connector != Connector::Pipe;
                        record_pending_outputs_for_state(
                            &mut st_io,
                            &[],
                            "",
                            &[],
                            &redir_targets,
                            &[],
                            empty_ok,
                        );
                    }
                    fail.push(merge_fail_branch_pending(st, &st_io));
                    post.push(st_io);
                }
                tracker.finish_segment(post, fail, negated);
            } else {
                let pre_active = tracker.active.clone();
                let mut all_static = true;
                let mut updated_states = Vec::with_capacity(pre_active.len());
                let mut fail_merged = Vec::with_capacity(pre_active.len());
                let empty_ok = seg.heredocs.is_empty()
                    && !had_file_input_redir
                    && seg.connector != Connector::Pipe;
                for st_pre in &pre_active {
                    let mut st = st_pre.clone();
                    for (name, op, rhs_word) in &pairs {
                        let full = rhs_word.resolve(&st.shell_vars);
                        let prefix_len = name.len() + if *op == AssignOp::Append { 2 } else { 1 };
                        let eff = match op {
                            AssignOp::Set => {
                                if !full.has_unresolved {
                                    let val =
                                        full.text.get(prefix_len..).unwrap_or_default().to_string();
                                    ShellStateEffect::SetStatic {
                                        name: name.clone(),
                                        val,
                                        set_export: None,
                                    }
                                } else {
                                    all_static = false;
                                    ShellStateEffect::MarkDynamic {
                                        name: name.clone(),
                                        set_export: None,
                                    }
                                }
                            }
                            AssignOp::Append => {
                                let suffix = if !full.has_unresolved {
                                    Some(
                                        full.text.get(prefix_len..).unwrap_or_default().to_string(),
                                    )
                                } else {
                                    all_static = false;
                                    None
                                };
                                ShellStateEffect::AppendVar {
                                    name: name.clone(),
                                    suffix,
                                    set_export: None,
                                }
                            }
                        };
                        apply_attr_shell_effect(&mut st, &eff);
                        if matches!(st.shell_vars.get(name), Some(VarEntry::Dynamic)) {
                            all_static = false;
                        }
                    }
                    if !redir_targets.is_empty() {
                        record_pending_outputs_for_state(
                            &mut st,
                            &[],
                            "",
                            &[],
                            &redir_targets,
                            &[],
                            empty_ok,
                        );
                    }
                    fail_merged.push(merge_fail_branch_pending(st_pre, &st));
                    updated_states.push(st);
                }
                let must_succeed = all_static && seg.substitutions.is_empty() && !had_any_redir;
                let fail_states = if must_succeed {
                    Vec::new()
                } else if all_static && seg.substitutions.is_empty() {
                    fail_merged
                } else {
                    updated_states
                        .iter()
                        .zip(&pre_active)
                        .map(|(post, pre)| {
                            let mut f = post.clone();
                            let merged = merge_fail_branch_pending(pre, post);
                            f.pending_files = merged.pending_files;
                            f.unknown_target_write = merged.unknown_target_write;
                            f
                        })
                        .collect()
                };
                tracker.finish_segment(updated_states, fail_states, negated);
            }
        } else {
            let mut next_succ = Vec::new();
            let mut next_fail = Vec::new();
            let mut next_pipe = Vec::new();
            let mut next_pipe_unknown = false;
            let mut seg_negated = false;

            for st in &tracker.active {
                let (hs, hs_unres) =
                    shell::extract_here_strings_resolved(&seg.text, st.shell_vars());
                let (heredocs, hd_unres) =
                    payload::resolve_heredocs(&seg.heredocs, &seg.heredoc_quoted, st.shell_vars());
                let stdin_unresolved = hs_unres
                    || hd_unres
                    || (seg.connector == Connector::Pipe && prev_pipe_has_unknown);

                let resolved_toks = shell::resolve_words(&raw_words, st.shell_vars());
                let u = shell::unwrap_command_prefix_resolved(
                    &resolved_toks,
                    st.shell_vars(),
                    &st.explicitly_unset,
                );
                seg_negated = u.negated;

                let Some((cmd0_raw, cmd_args)) = u.words.split_first() else {
                    let mut st_io = st.clone();
                    if !redir_targets.is_empty() {
                        let empty_ok = heredocs.is_empty()
                            && hs.is_empty()
                            && !had_file_input_redir
                            && seg.connector != Connector::Pipe;
                        record_pending_outputs_for_state(
                            &mut st_io,
                            &u.chdirs,
                            "",
                            &[],
                            &redir_targets,
                            &[],
                            empty_ok,
                        );
                    }
                    next_succ.push(st_io.clone());
                    next_fail.push(merge_fail_branch_pending(st, &st_io));
                    continue;
                };
                let cmd0 = shell::basename(&cmd0_raw.text);
                let (produced, payload_complete) = payload::extract_stdout_payloads_resolved(
                    cmd0,
                    cmd_args,
                    &heredocs,
                    &hs,
                    &prev_pipe,
                    seg.connector == Connector::Pipe,
                    had_file_input_redir,
                    stdin_unresolved,
                );
                extend_unique(&mut next_pipe, &produced);
                next_pipe_unknown |= !payload_complete;

                let mut st_after_io = st.clone();
                if !redir_targets.is_empty() || cmd0 == "tee" {
                    record_pending_outputs_for_state(
                        &mut st_after_io,
                        &u.chdirs,
                        cmd0,
                        cmd_args,
                        &redir_targets,
                        &produced,
                        payload_complete,
                    );
                }
                invalidate_pending_for_file_mutator(&mut st_after_io, &u.chdirs, cmd0, cmd_args);
                let st_fail_io = merge_fail_branch_pending(st, &st_after_io);
                let can_mutate_parent = !seg.in_pipe && !u.spawned_subprocess;

                if cmd0 == "cd" && can_mutate_parent {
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
                        next_fail.push(st_fail_io);
                    }
                } else if can_mutate_parent
                    && let effects = shell::classify_shell_builtin(cmd0, cmd_args)
                    && !effects.is_empty()
                {
                    let mut updated = st_after_io.clone();
                    for eff in &effects {
                        apply_attr_shell_effect(&mut updated, eff);
                    }
                    let apply_to_fail =
                        effects.iter().any(|e| {
                            matches!(
                                e,
                                ShellStateEffect::AmbiguousVarsAndExport
                                    | ShellStateEffect::InvalidateAllShellState
                            )
                        }) || matches!(cmd0, "unset" | "printf" | "read" | "getopts" | "let");
                    next_succ.push(updated.clone());
                    if apply_to_fail {
                        let mut fail_st = st_fail_io;
                        for eff in &effects {
                            apply_attr_shell_effect(&mut fail_st, eff);
                        }
                        next_fail.push(fail_st);
                    } else {
                        next_fail.push(st_fail_io);
                    }
                } else {
                    if cmd0 == "git" {
                        let (ok, reason) = check_git_segment(
                            &st_after_io,
                            &u,
                            &seg,
                            &heredocs,
                            &hs,
                            &prev_pipe,
                            had_file_input_redir,
                            stdin_unresolved,
                            git_bin,
                        );
                        if !ok {
                            return (false, reason);
                        }
                    }
                    next_succ.push(st_after_io);
                    next_fail.push(st_fail_io);
                }
            }

            prev_pipe = next_pipe;
            prev_pipe_has_unknown = next_pipe_unknown;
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
        exported_names: BTreeSet::new(),
        dynamic_exported_env: BTreeSet::new(),
        unset_env: BTreeSet::new(),
        env_ambiguous: false,
        exported_git_dir_unresolved: false,
        exported_work_tree_unresolved: false,
        shell_vars: VarMap::new(),
        explicitly_unset: BTreeSet::new(),
        pending_files: BTreeMap::new(),
        unknown_target_write: false,
    };
    check_git_commit_attribution_inner(cmd, &[initial], cwd, 0, git_bin)
}

/// Inspect a shell command for `git commit` invocations carrying AI attribution in messages,
/// heredocs, `-F` files, trailers, or author/committer identities.
pub fn check_git_commit_attribution(cmd: &str, cwd: &Path) -> (bool, String) {
    check_git_commit_attribution_with_git_bin(cmd, cwd, Path::new("git"))
}
