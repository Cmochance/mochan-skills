//! Transparent command wrapper unwrapping (`env`, `command`, `exec`, `sudo`, `nohup`, `nice`,
//! `builtin`, `time`, `noglob`, `nocorrect`, compound keywords, env assignments) and `cd` parsing.

use super::{
    COMPOUND_PREFIX_KEYWORDS, MAX_SUBST_DEPTH, basename, split_env_assignment, tokenize_words,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnwrappedCommand {
    pub words: Vec<String>,
    pub env_vars: Vec<(String, String)>,
    pub unset_vars: Vec<String>,
    pub clear_env: bool,
    pub chdirs: Vec<String>,
}

fn skip_wrapper_flags(words: &[String], i: &mut usize, value_flags: &[&str]) {
    while *i < words.len() {
        let tok = words[*i].as_str();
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

fn skip_sudo_flags(words: &[String], i: &mut usize, chdirs: &mut Vec<String>) {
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
    let mut local_chdir: Option<String> = None;
    while *i < words.len() {
        let tok = words[*i].as_str();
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
            local_chdir = Some(dir.to_string());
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
                        local_chdir = Some(tok[next_pos..].to_string());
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

fn splice_split_string(cur_words: &mut Vec<String>, resume_idx: usize, payload: &str) {
    let mut expanded = tokenize_words(payload);
    expanded.extend_from_slice(&cur_words[resume_idx..]);
    *cur_words = expanded;
}

/// Unwrap leading `NAME=VAL` env assignments, compound keywords, and transparent wrappers
/// (`env`, `command`, `time`, `sudo`, `nohup`, `nice`, `exec`, `builtin`, `noglob`, `nocorrect`).
pub(crate) fn unwrap_command_prefix(words: &[String]) -> UnwrappedCommand {
    let mut cur_words: Vec<String> = words.to_vec();
    let mut i = 0usize;
    let mut env_vars: Vec<(String, String)> = Vec::new();
    let mut unset_vars: Vec<String> = Vec::new();
    let mut clear_env = false;
    let mut chdirs: Vec<String> = Vec::new();
    let mut split_string_expansions = 0usize;

    loop {
        while i < cur_words.len() {
            if let Some((k, v)) = split_env_assignment(&cur_words[i]) {
                unset_vars.retain(|u| u != k);
                env_vars.push((k.to_string(), v.to_string()));
                i += 1;
            } else if COMPOUND_PREFIX_KEYWORDS.contains(&cur_words[i].as_str()) {
                i += 1;
            } else {
                break;
            }
        }
        if i >= cur_words.len() {
            break;
        }
        match basename(&cur_words[i]) {
            "env" => {
                i += 1;
                let mut local_chdir: Option<String> = None;
                while i < cur_words.len() {
                    let tok = cur_words[i].clone();
                    if tok == "--" {
                        i += 1;
                        break;
                    }
                    if matches!(tok.as_str(), "-" | "--ignore-environment") {
                        clear_env = true;
                        env_vars.clear();
                        unset_vars.clear();
                        i += 1;
                        continue;
                    }
                    if tok == "--chdir" {
                        if let Some(dir) = cur_words.get(i + 1) {
                            local_chdir = Some(dir.clone());
                            i += 2;
                        } else {
                            i += 1;
                        }
                        continue;
                    }
                    if let Some(dir) = tok.strip_prefix("--chdir=") {
                        local_chdir = Some(dir.to_string());
                        i += 1;
                        continue;
                    }
                    if tok == "--unset" {
                        if let Some(var) = cur_words.get(i + 1) {
                            env_vars.retain(|(k, _)| k != var);
                            unset_vars.push(var.clone());
                            i += 2;
                        } else {
                            i += 1;
                        }
                        continue;
                    }
                    if let Some(var) = tok.strip_prefix("--unset=") {
                        env_vars.retain(|(k, _)| k != var);
                        unset_vars.push(var.to_string());
                        i += 1;
                        continue;
                    }
                    if tok == "--split-string" {
                        if let Some(payload) = cur_words.get(i + 1).cloned() {
                            if split_string_expansions < MAX_SUBST_DEPTH {
                                split_string_expansions += 1;
                                splice_split_string(&mut cur_words, i + 2, &payload);
                                i = 0;
                                continue;
                            }
                            i += 2;
                        } else {
                            i += 1;
                        }
                        continue;
                    }
                    if let Some(payload) = tok.strip_prefix("--split-string=") {
                        if split_string_expansions < MAX_SUBST_DEPTH {
                            split_string_expansions += 1;
                            splice_split_string(&mut cur_words, i + 1, payload);
                            i = 0;
                            continue;
                        }
                        i += 1;
                        continue;
                    }
                    if tok.starts_with("--") {
                        i += 1;
                        continue;
                    }
                    if tok.starts_with('-') && tok.len() > 1 {
                        let mut consumed_next = false;
                        let mut spliced_payload: Option<(usize, String)> = None;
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
                                        local_chdir = Some(tok[next_pos..].to_string());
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
                                        env_vars.retain(|(k, _)| k != var);
                                        unset_vars.push(var.clone());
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
                                            Some((i + 1, tok[next_pos..].to_string()));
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
                            continue;
                        }
                        i += if consumed_next { 2 } else { 1 };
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
                    let tok = cur_words[i].as_str();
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
                    let tok = cur_words[i].as_str();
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

    UnwrappedCommand {
        words: cur_words.split_off(i.min(cur_words.len())),
        env_vars,
        unset_vars,
        clear_env,
        chdirs,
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
