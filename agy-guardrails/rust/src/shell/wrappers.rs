//! Transparent command wrapper unwrapping (`env`, `command`, `exec`, `sudo`, `nohup`, `nice`,
//! `builtin`, `time`, `noglob`, `nocorrect`, compound keywords, env assignments) and `cd` parsing.

use std::collections::BTreeSet;

use super::{
    AssignOp, COMPOUND_PREFIX_KEYWORDS, MAX_SUBST_DEPTH, ResolvedWord, VarEntry, VarMap, basename,
    split_env_assignment, tokenize_raw_words,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnwrappedCommand {
    pub words: Vec<String>,
    pub env_vars: Vec<(String, String)>,
    pub unset_vars: Vec<String>,
    pub clear_env: bool,
    pub chdirs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedUnwrappedCommand {
    pub words: Vec<ResolvedWord>,
    pub env_vars: Vec<(String, ResolvedWord)>,
    pub unset_vars: Vec<ResolvedWord>,
    pub clear_env: bool,
    pub chdirs: Vec<ResolvedWord>,
    pub negated: bool,
    pub spawned_subprocess: bool,
}

fn resolved_from_plain(text: String, has_unresolved: bool) -> ResolvedWord {
    let bare_prefix = !has_unresolved && COMPOUND_PREFIX_KEYWORDS.contains(&text.as_str());
    let bare_assignment = split_env_assignment(&text).map(|(k, _)| (k.to_string(), AssignOp::Set));
    ResolvedWord {
        text,
        has_unresolved,
        first_unresolved_offset: has_unresolved.then_some(0),
        bare_prefix,
        bare_assignment: bare_assignment.clone(),
        static_lhs: bare_assignment,
    }
}

pub(crate) fn resolved_slice(word: &ResolvedWord, prefix_len: usize) -> ResolvedWord {
    let text = word.text.get(prefix_len..).unwrap_or_default().to_string();
    let first_unresolved_offset = word
        .first_unresolved_offset
        .map(|off| off.saturating_sub(prefix_len));
    ResolvedWord {
        text,
        has_unresolved: word.has_unresolved,
        first_unresolved_offset,
        bare_prefix: false,
        bare_assignment: None,
        static_lhs: None,
    }
}

fn skip_wrapper_flags(words: &[ResolvedWord], i: &mut usize, value_flags: &[&str]) {
    while *i < words.len() {
        let tok = words[*i].text.as_str();
        if tok == "--" {
            *i += 1;
            break;
        }
        if value_flags.contains(&tok) {
            *i += usize::from(*i + 1 < words.len()) + 1;
            continue;
        }
        if tok.starts_with('-') && tok.len() > 1 {
            *i += 1;
            continue;
        }
        break;
    }
}

fn skip_sudo_flags(words: &[ResolvedWord], i: &mut usize, chdirs: &mut Vec<ResolvedWord>) {
    const LONG_VAL: &[&str] = &[
        "--user",
        "--group",
        "--host",
        "--prompt",
        "--role",
        "--type",
        "--other-user",
        "--chroot",
        "--close-from",
        "--command-timeout",
    ];
    let mut local_chdir: Option<ResolvedWord> = None;
    while *i < words.len() {
        let word = &words[*i];
        let tok = word.text.as_str();
        if tok == "--" {
            *i += 1;
            break;
        }
        if tok == "-D" || tok == "--chdir" {
            if let Some(dir) = words.get(*i + 1) {
                local_chdir = Some(dir.clone());
                *i += 2;
            } else {
                *i += 1;
            }
            continue;
        }
        if tok.starts_with("--chdir=") {
            local_chdir = Some(resolved_slice(word, "--chdir=".len()));
            *i += 1;
            continue;
        }
        if LONG_VAL.contains(&tok) {
            *i += usize::from(*i + 1 < words.len()) + 1;
            continue;
        }
        if tok.starts_with("--") {
            *i += 1;
            continue;
        }
        if tok.starts_with('-') && tok.len() > 1 {
            let mut consumed_next = false;
            for (idx, ch) in tok[1..].char_indices() {
                let next_pos = 1 + idx + ch.len_utf8();
                if ch == 'D' {
                    if next_pos < tok.len() {
                        local_chdir = Some(resolved_slice(word, next_pos));
                    } else if let Some(dir) = words.get(*i + 1) {
                        local_chdir = Some(dir.clone());
                        consumed_next = true;
                    }
                    break;
                }
                if matches!(
                    ch,
                    'u' | 'g' | 'C' | 'h' | 'p' | 'r' | 't' | 'T' | 'U' | 'R'
                ) {
                    if next_pos == tok.len() && *i + 1 < words.len() {
                        consumed_next = true;
                    }
                    break;
                }
            }
            *i += if consumed_next { 2 } else { 1 };
            continue;
        }
        break;
    }
    if let Some(d) = local_chdir {
        chdirs.push(d);
    }
}

/// Split an `env -S` / `--split-string` payload preserving inner quote boundaries:
/// inner single quotes stay literal (`has_unresolved = false`), inner unquoted `${VAR}`/`$VAR`
/// stay unresolved (`has_unresolved = true`), and outer `payload.has_unresolved` forces
/// `has_unresolved = true; first_unresolved_offset = Some(0)` on every spliced word.
fn splice_split_string(
    cur_words: &mut Vec<ResolvedWord>,
    resume_idx: usize,
    payload: &ResolvedWord,
) {
    let empty_vars = VarMap::new();
    let mut expanded: Vec<ResolvedWord> = tokenize_raw_words(&payload.text)
        .into_iter()
        .map(|raw| {
            let mut w = raw.resolve(&empty_vars);
            if payload.has_unresolved {
                w.has_unresolved = true;
                w.first_unresolved_offset = Some(0);
            }
            w
        })
        .collect();
    expanded.extend_from_slice(&cur_words[resume_idx..]);
    *cur_words = expanded;
}

fn resolve_prefix_append(
    key: &str,
    rhs: ResolvedWord,
    env_vars: &[(String, ResolvedWord)],
    vars: &VarMap,
    explicitly_unset: &BTreeSet<String>,
) -> ResolvedWord {
    if rhs.has_unresolved {
        return ResolvedWord {
            text: rhs.text,
            has_unresolved: true,
            first_unresolved_offset: Some(0),
            bare_prefix: false,
            bare_assignment: None,
            static_lhs: None,
        };
    }
    if let Some((_, prev)) = env_vars.iter().rev().find(|(k, _)| k == key) {
        if !prev.has_unresolved {
            return ResolvedWord {
                text: format!("{}{}", prev.text, rhs.text),
                has_unresolved: false,
                first_unresolved_offset: None,
                bare_prefix: false,
                bare_assignment: None,
                static_lhs: None,
            };
        }
        return ResolvedWord {
            text: format!("{}{}", prev.text, rhs.text),
            has_unresolved: true,
            first_unresolved_offset: Some(0),
            bare_prefix: false,
            bare_assignment: None,
            static_lhs: None,
        };
    }
    if let Some(VarEntry::Static(base)) = vars.get(key) {
        return ResolvedWord {
            text: format!("{base}{}", rhs.text),
            has_unresolved: false,
            first_unresolved_offset: None,
            bare_prefix: false,
            bare_assignment: None,
            static_lhs: None,
        };
    }
    if explicitly_unset.contains(key) {
        return rhs;
    }
    ResolvedWord {
        text: rhs.text,
        has_unresolved: true,
        first_unresolved_offset: Some(0),
        bare_prefix: false,
        bare_assignment: None,
        static_lhs: None,
    }
}

/// Unwrap leading bare `NAME[+]=VAL` env assignments, bare compound keywords, and transparent
/// wrappers while preserving `has_unresolved`, `first_unresolved_offset`, and subprocess boundary.
pub(crate) fn unwrap_command_prefix_resolved(
    words: &[ResolvedWord],
    vars: &VarMap,
    explicitly_unset: &BTreeSet<String>,
) -> ResolvedUnwrappedCommand {
    let mut cur_words: Vec<ResolvedWord> = words.to_vec();
    let mut i = 0usize;
    let mut env_vars: Vec<(String, ResolvedWord)> = Vec::new();
    let mut unset_vars: Vec<ResolvedWord> = Vec::new();
    let mut clear_env = false;
    let mut chdirs: Vec<ResolvedWord> = Vec::new();
    let mut split_string_expansions = 0usize;
    let mut negated = false;
    let mut spawned_subprocess = false;

    loop {
        while i < cur_words.len() {
            if let Some((k, op)) = cur_words[i].bare_assignment.clone() {
                let prefix_len = k.len() + if op == AssignOp::Append { 2 } else { 1 };
                let rhs = resolved_slice(&cur_words[i], prefix_len);
                let val = match op {
                    AssignOp::Set => rhs,
                    AssignOp::Append => {
                        resolve_prefix_append(&k, rhs, &env_vars, vars, explicitly_unset)
                    }
                };
                unset_vars.retain(|u| u.has_unresolved || u.text != k);
                env_vars.push((k, val));
                i += 1;
            } else if cur_words[i].bare_prefix {
                if cur_words[i].text == "!" {
                    negated = !negated;
                }
                i += 1;
            } else {
                break;
            }
        }
        if i >= cur_words.len() {
            break;
        }
        match basename(&cur_words[i].text) {
            "env" => {
                spawned_subprocess = true;
                i += 1;
                let mut local_chdir: Option<ResolvedWord> = None;
                let mut after_dd = false;
                while i < cur_words.len() {
                    let word = cur_words[i].clone();
                    let tok = word.text.as_str();
                    if !after_dd && tok == "--" {
                        after_dd = true;
                        i += 1;
                        continue;
                    }
                    if !after_dd && matches!(tok, "-" | "--ignore-environment") {
                        clear_env = true;
                        env_vars.clear();
                        unset_vars.clear();
                        i += 1;
                        continue;
                    }
                    if !after_dd && tok == "--chdir" {
                        if let Some(dir) = cur_words.get(i + 1) {
                            local_chdir = Some(dir.clone());
                            i += 2;
                        } else {
                            i += 1;
                        }
                        continue;
                    }
                    if !after_dd && tok.starts_with("--chdir=") {
                        local_chdir = Some(resolved_slice(&word, "--chdir=".len()));
                        i += 1;
                        continue;
                    }
                    if !after_dd && tok == "--unset" {
                        if let Some(var) = cur_words.get(i + 1).cloned() {
                            if !var.has_unresolved {
                                env_vars.retain(|(k, _)| k != &var.text);
                            }
                            unset_vars.push(var);
                            i += 2;
                        } else {
                            i += 1;
                        }
                        continue;
                    }
                    if !after_dd && tok.starts_with("--unset=") {
                        let var = resolved_slice(&word, "--unset=".len());
                        if !var.has_unresolved {
                            env_vars.retain(|(k, _)| k != &var.text);
                        }
                        unset_vars.push(var);
                        i += 1;
                        continue;
                    }
                    if !after_dd && tok == "--split-string" {
                        if let Some(payload) = cur_words.get(i + 1).cloned() {
                            if split_string_expansions < MAX_SUBST_DEPTH {
                                split_string_expansions += 1;
                                splice_split_string(&mut cur_words, i + 2, &payload);
                                i = 0;
                                after_dd = false;
                                continue;
                            }
                            i += 2;
                        } else {
                            i += 1;
                        }
                        continue;
                    }
                    if !after_dd && tok.starts_with("--split-string=") {
                        if split_string_expansions < MAX_SUBST_DEPTH {
                            split_string_expansions += 1;
                            let pword = resolved_slice(&word, "--split-string=".len());
                            splice_split_string(&mut cur_words, i + 1, &pword);
                            i = 0;
                            after_dd = false;
                            continue;
                        }
                        i += 1;
                        continue;
                    }
                    if !after_dd && tok.starts_with("--") {
                        i += 1;
                        continue;
                    }
                    if !after_dd && tok.starts_with('-') && tok.len() > 1 {
                        let mut consumed_next = false;
                        let mut spliced_payload: Option<(usize, ResolvedWord)> = None;
                        for (idx, ch) in tok[1..].char_indices() {
                            let next_pos = 1 + idx + ch.len_utf8();
                            match ch {
                                'i' => {
                                    clear_env = true;
                                    env_vars.clear();
                                    unset_vars.clear();
                                }
                                'C' => {
                                    if next_pos < tok.len() {
                                        local_chdir = Some(resolved_slice(&word, next_pos));
                                    } else if let Some(dir) = cur_words.get(i + 1) {
                                        local_chdir = Some(dir.clone());
                                        consumed_next = true;
                                    }
                                    break;
                                }
                                'u' => {
                                    if next_pos < tok.len() {
                                        let var = resolved_slice(&word, next_pos);
                                        if !var.has_unresolved {
                                            env_vars.retain(|(k, _)| k != &var.text);
                                        }
                                        unset_vars.push(var);
                                    } else if let Some(var) = cur_words.get(i + 1).cloned() {
                                        if !var.has_unresolved {
                                            env_vars.retain(|(k, _)| k != &var.text);
                                        }
                                        unset_vars.push(var);
                                        consumed_next = true;
                                    }
                                    break;
                                }
                                'P' | 'a' => {
                                    if next_pos == tok.len() && i + 1 < cur_words.len() {
                                        consumed_next = true;
                                    }
                                    break;
                                }
                                'S' => {
                                    if next_pos < tok.len() {
                                        spliced_payload =
                                            Some((i + 1, resolved_slice(&word, next_pos)));
                                    } else if let Some(payload) = cur_words.get(i + 1).cloned() {
                                        spliced_payload = Some((i + 2, payload));
                                    }
                                    break;
                                }
                                _ => {}
                            }
                        }
                        if let Some((resume_idx, payload)) = spliced_payload
                            && split_string_expansions < MAX_SUBST_DEPTH
                        {
                            split_string_expansions += 1;
                            splice_split_string(&mut cur_words, resume_idx, &payload);
                            i = 0;
                            after_dd = false;
                            continue;
                        }
                        i += if consumed_next { 2 } else { 1 };
                        continue;
                    }
                    if let Some((k, _)) = split_env_assignment(tok) {
                        unset_vars.retain(|u| u.has_unresolved || u.text != k);
                        let val = resolved_slice(&word, k.len() + 1);
                        env_vars.push((k.to_string(), val));
                        i += 1;
                        continue;
                    }
                    break;
                }
                if let Some(d) = local_chdir {
                    chdirs.push(d);
                }
            }
            "command" => {
                i += 1;
                let mut query_only = false;
                while i < cur_words.len() {
                    let tok = cur_words[i].text.as_str();
                    if tok == "--" {
                        i += 1;
                        break;
                    }
                    if tok.starts_with('-') && tok.len() > 1 {
                        if tok.contains('v') || tok.contains('V') {
                            query_only = true;
                        }
                        i += 1;
                        continue;
                    }
                    break;
                }
                if query_only {
                    i = cur_words.len();
                    break;
                }
            }
            "exec" => {
                i += 1;
                while i < cur_words.len() {
                    let tok = cur_words[i].text.as_str();
                    if tok == "--" {
                        i += 1;
                        break;
                    }
                    if tok.starts_with('-') && tok.len() > 1 {
                        let mut consumed_next = false;
                        for (idx, ch) in tok[1..].char_indices() {
                            let next_pos = 1 + idx + ch.len_utf8();
                            if ch == 'c' {
                                clear_env = true;
                                env_vars.clear();
                                unset_vars.clear();
                            } else if ch == 'a' {
                                if next_pos == tok.len() && i + 1 < cur_words.len() {
                                    consumed_next = true;
                                }
                                break;
                            }
                        }
                        i += if consumed_next { 2 } else { 1 };
                        continue;
                    }
                    break;
                }
                if i < cur_words.len() {
                    spawned_subprocess = true;
                }
            }
            "time" => {
                i += 1;
                skip_wrapper_flags(&cur_words, &mut i, &["-o", "--output", "-f", "--format"]);
            }
            "builtin" => {
                i += 1;
                skip_wrapper_flags(&cur_words, &mut i, &[]);
            }
            "nohup" => {
                spawned_subprocess = true;
                i += 1;
                skip_wrapper_flags(&cur_words, &mut i, &[]);
            }
            "nice" => {
                spawned_subprocess = true;
                i += 1;
                skip_wrapper_flags(&cur_words, &mut i, &["-n", "--adjustment"]);
            }
            "sudo" => {
                spawned_subprocess = true;
                i += 1;
                skip_sudo_flags(&cur_words, &mut i, &mut chdirs);
            }
            _ => break,
        }
    }

    ResolvedUnwrappedCommand {
        words: cur_words.split_off(i.min(cur_words.len())),
        env_vars,
        unset_vars,
        clear_env,
        chdirs,
        negated,
        spawned_subprocess,
    }
}

/// Unwrap leading `NAME=VAL` env assignments, compound keywords, and transparent wrappers
/// (`env`, `command`, `time`, `sudo`, `nohup`, `nice`, `exec`, `builtin`, `noglob`, `nocorrect`).
pub(crate) fn unwrap_command_prefix(words: &[String]) -> UnwrappedCommand {
    let resolved_in: Vec<ResolvedWord> = words
        .iter()
        .map(|w| resolved_from_plain(w.clone(), false))
        .collect();
    let empty_vars = VarMap::new();
    let empty_unset = BTreeSet::new();
    let u = unwrap_command_prefix_resolved(&resolved_in, &empty_vars, &empty_unset);
    UnwrappedCommand {
        words: u.words.into_iter().map(|w| w.text).collect(),
        env_vars: u.env_vars.into_iter().map(|(k, v)| (k, v.text)).collect(),
        unset_vars: u.unset_vars.into_iter().map(|w| w.text).collect(),
        clear_env: u.clear_env,
        chdirs: u.chdirs.into_iter().map(|w| w.text).collect(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CdTarget<'a> {
    Static(&'a str),
    Home,
    Previous,
    Dynamic,
}

/// Classify `cd` operands (handling `-L`/`-P`/`--`, bare `cd`, `cd -`, and `$VAR`).
pub(crate) fn parse_cd_target(args: &[String]) -> CdTarget<'_> {
    let mut after_dd = false;
    for arg in args {
        if !after_dd {
            if arg == "--" {
                after_dd = true;
                continue;
            }
            if arg == "-" {
                return CdTarget::Previous;
            }
            if arg.starts_with('-') {
                continue;
            }
        }
        if arg.is_empty() || arg.starts_with('$') {
            return CdTarget::Dynamic;
        }
        return CdTarget::Static(arg.as_str());
    }
    CdTarget::Home
}

/// Classify `cd` operands on `ResolvedWord`s: any operand with `has_unresolved || text.is_empty()`
/// (including mid-path `/tmp/$UNK/repo`) is classified as `CdTarget::Dynamic`.
pub(crate) fn parse_cd_target_resolved(args: &[ResolvedWord]) -> CdTarget<'_> {
    let mut after_dd = false;
    for arg in args {
        if !after_dd {
            if arg.text == "--" {
                after_dd = true;
                continue;
            }
            if arg.text == "-" && !arg.has_unresolved {
                return CdTarget::Previous;
            }
            if arg.text.starts_with('-') && !arg.has_unresolved {
                continue;
            }
        }
        if arg.has_unresolved || arg.text.is_empty() {
            return CdTarget::Dynamic;
        }
        return CdTarget::Static(arg.text.as_str());
    }
    CdTarget::Home
}
