//! Transparent command wrapper unwrapping (`env`, `command`, `exec`, `sudo`, `nohup`, `nice`,
//! `builtin`, `time`, `noglob`, `nocorrect`, compound keywords, env assignments) and `cd` parsing.

use super::{
    COMPOUND_PREFIX_KEYWORDS, MAX_SUBST_DEPTH, ResolvedWord, basename, split_env_assignment,
    tokenize_words,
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
    pub unset_vars: Vec<String>,
    pub clear_env: bool,
    pub chdirs: Vec<ResolvedWord>,
    pub negated: bool,
}

fn resolved_from_plain(text: String, has_unresolved: bool) -> ResolvedWord {
    let bare_prefix = !has_unresolved && COMPOUND_PREFIX_KEYWORDS.contains(&text.as_str());
    let bare_assignment_name = split_env_assignment(&text).map(|(k, _)| k.to_string());
    ResolvedWord {
        text,
        has_unresolved,
        bare_prefix,
        bare_assignment_name,
    }
}

fn resolved_slice(word: &ResolvedWord, slice: &str) -> ResolvedWord {
    ResolvedWord {
        text: slice.to_string(),
        has_unresolved: word.has_unresolved,
        bare_prefix: false,
        bare_assignment_name: None,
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
        if let Some(dir) = tok.strip_prefix("--chdir=") {
            local_chdir = Some(resolved_slice(word, dir));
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
                        local_chdir = Some(resolved_slice(word, &tok[next_pos..]));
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

fn splice_split_string(
    cur_words: &mut Vec<ResolvedWord>,
    resume_idx: usize,
    payload: &ResolvedWord,
) {
    let mut expanded: Vec<ResolvedWord> = tokenize_words(&payload.text)
        .into_iter()
        .map(|w| resolved_from_plain(w, payload.has_unresolved))
        .collect();
    expanded.extend_from_slice(&cur_words[resume_idx..]);
    *cur_words = expanded;
}

/// Unwrap leading bare `NAME=VAL` env assignments, bare compound keywords, and transparent
/// wrappers while preserving `has_unresolved` metadata on `chdirs`, `env_vars`, and `words`.
pub(crate) fn unwrap_command_prefix_resolved(words: &[ResolvedWord]) -> ResolvedUnwrappedCommand {
    let mut cur_words: Vec<ResolvedWord> = words.to_vec();
    let mut i = 0usize;
    let mut env_vars: Vec<(String, ResolvedWord)> = Vec::new();
    let mut unset_vars: Vec<String> = Vec::new();
    let mut clear_env = false;
    let mut chdirs: Vec<ResolvedWord> = Vec::new();
    let mut split_string_expansions = 0usize;
    let mut negated = false;

    loop {
        while i < cur_words.len() {
            if let Some(k) = cur_words[i].bare_assignment_name.clone() {
                let val_str = cur_words[i]
                    .text
                    .get(k.len() + 1..)
                    .unwrap_or_default()
                    .to_string();
                let val = ResolvedWord {
                    text: val_str,
                    has_unresolved: cur_words[i].has_unresolved,
                    bare_prefix: false,
                    bare_assignment_name: None,
                };
                unset_vars.retain(|u| u != &k);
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
                    if !after_dd && let Some(dir) = tok.strip_prefix("--chdir=") {
                        local_chdir = Some(resolved_slice(&word, dir));
                        i += 1;
                        continue;
                    }
                    if !after_dd && tok == "--unset" {
                        if let Some(var) = cur_words.get(i + 1) {
                            env_vars.retain(|(k, _)| k != &var.text);
                            unset_vars.push(var.text.clone());
                            i += 2;
                        } else {
                            i += 1;
                        }
                        continue;
                    }
                    if !after_dd && let Some(var) = tok.strip_prefix("--unset=") {
                        env_vars.retain(|(k, _)| k != var);
                        unset_vars.push(var.to_string());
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
                    if !after_dd && let Some(payload) = tok.strip_prefix("--split-string=") {
                        if split_string_expansions < MAX_SUBST_DEPTH {
                            split_string_expansions += 1;
                            let pword = resolved_slice(&word, payload);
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
                                        local_chdir = Some(resolved_slice(&word, &tok[next_pos..]));
                                    } else if let Some(dir) = cur_words.get(i + 1) {
                                        local_chdir = Some(dir.clone());
                                        consumed_next = true;
                                    }
                                    break;
                                }
                                'u' => {
                                    if next_pos < tok.len() {
                                        let var = &tok[next_pos..];
                                        env_vars.retain(|(k, _)| k != var);
                                        unset_vars.push(var.to_string());
                                    } else if let Some(var) = cur_words.get(i + 1) {
                                        env_vars.retain(|(k, _)| k != &var.text);
                                        unset_vars.push(var.text.clone());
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
                                            Some((i + 1, resolved_slice(&word, &tok[next_pos..])));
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
                    if let Some((k, v)) = split_env_assignment(tok) {
                        unset_vars.retain(|u| u != k);
                        env_vars.push((k.to_string(), resolved_slice(&word, v)));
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
            }
            "time" => {
                i += 1;
                skip_wrapper_flags(&cur_words, &mut i, &["-o", "--output", "-f", "--format"]);
            }
            "nohup" | "builtin" => {
                i += 1;
                skip_wrapper_flags(&cur_words, &mut i, &[]);
            }
            "nice" => {
                i += 1;
                skip_wrapper_flags(&cur_words, &mut i, &["-n", "--adjustment"]);
            }
            "sudo" => {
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
    }
}

/// Unwrap leading `NAME=VAL` env assignments, compound keywords, and transparent wrappers
/// (`env`, `command`, `time`, `sudo`, `nohup`, `nice`, `exec`, `builtin`, `noglob`, `nocorrect`).
pub(crate) fn unwrap_command_prefix(words: &[String]) -> UnwrappedCommand {
    let resolved_in: Vec<ResolvedWord> = words
        .iter()
        .map(|w| resolved_from_plain(w.clone(), false))
        .collect();
    let u = unwrap_command_prefix_resolved(&resolved_in);
    UnwrappedCommand {
        words: u.words.into_iter().map(|w| w.text).collect(),
        env_vars: u.env_vars.into_iter().map(|(k, v)| (k, v.text)).collect(),
        unset_vars: u.unset_vars,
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
