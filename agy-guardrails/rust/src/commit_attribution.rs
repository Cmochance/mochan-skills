//! `git commit` AI attribution PreToolUse gate.
//!
//! Uses pure ASCII POSIX ERE patterns identical across Rust, local macOS/BSD `grep -iEq`,
//! and GitHub Actions GNU `grep -iEq`, checking commit messages, heredocs, `-F` files,
//! `--trailer`, explicit identity overrides, and effective `git var` author/committer identity.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use regex::{Regex, RegexBuilder};

use crate::commit_secrets::{
    GitTargetOverride, commit_args_have_dry_run_or_help, parse_git_global_opts,
};
use crate::shell::{self, CdTarget, Connector, MAX_SUBST_DEPTH, resolve_rel};

const MAX_MSG_FILE_BYTES: u64 = 256 * 1024;
const MAX_CANDIDATE_STATES: usize = 4;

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

fn block_commit(detail: &str) -> (bool, String) {
    (
        false,
        format!(
            "BLOCKED `git commit`: {detail} (set AGY_ALLOW_AI_ATTRIBUTION=1 only for explicit user-approved exceptions)."
        ),
    )
}

fn block_attribution(kind: &str) -> (bool, String) {
    block_commit(&format!(
        "detected {kind}; AI attribution (Co-Authored-By, Generated-with, or AI author/committer identity) is prohibited"
    ))
}

fn unescape(s: &str) -> String {
    let (mut out, mut chars) = (String::with_capacity(s.len()), s.chars());
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('\\') => out.push('\\'),
            Some(c) => {
                out.push('\\');
                out.push(c);
            }
            None => out.push('\\'),
        }
    }
    out
}

fn format_printf(args: &[String]) -> String {
    let Some((fmt, rest)) = args.split_first() else {
        return String::new();
    };
    let decoded = unescape(fmt);
    if rest.is_empty() {
        return decoded;
    }
    let (mut out, mut idx) = (String::new(), 0usize);
    loop {
        let (mut chars, start) = (decoded.chars().peekable(), idx);
        while let Some(ch) = chars.next() {
            if ch == '%' && matches!(chars.peek(), Some('%' | 's' | 'b')) {
                if let Some(spec) = chars.next() {
                    if spec == '%' {
                        out.push('%');
                    } else if let Some(v) = rest.get(idx) {
                        out.push_str(&if spec == 'b' { unescape(v) } else { v.clone() });
                        idx += 1;
                    }
                }
            } else {
                out.push(ch);
            }
        }
        if idx >= rest.len() || idx == start {
            break;
        }
    }
    out
}

fn extract_here_strings(raw: &str) -> Vec<String> {
    let (mut out, b, mut i, mut s, mut d) = (Vec::new(), raw.as_bytes(), 0, false, false);
    while i < b.len() {
        match b[i] {
            b'\\' if !s && i + 1 < b.len() => i += 2,
            b'\'' if !d => {
                s = !s;
                i += 1;
            }
            b'"' if !s => {
                d = !d;
                i += 1;
            }
            b'<' if !s && !d && raw[i..].starts_with("<<<") => {
                out.extend(shell::tokenize_words(&raw[i + 3..]).into_iter().next());
                i += 3;
            }
            _ => i += 1,
        }
    }
    out
}

fn extract_stdout_payloads(
    cmd0: &str,
    args: &[String],
    heredocs: &[String],
    here_strings: &[String],
    prev_pipe: &[String],
) -> Vec<String> {
    match cmd0 {
        "echo" => {
            let (mut idx, mut esc) = (0usize, false);
            while let Some(a) = args.get(idx) {
                if a.starts_with('-')
                    && a.len() > 1
                    && a[1..].chars().all(|c| matches!(c, 'n' | 'e' | 'E'))
                {
                    esc = (esc || a[1..].contains('e')) && !a[1..].contains('E');
                    idx += 1;
                } else {
                    break;
                }
            }
            let joined = args[idx..].join(" ");
            if joined.is_empty() {
                Vec::new()
            } else {
                vec![if esc { unescape(&joined) } else { joined }]
            }
        }
        "printf" => {
            let start = usize::from(args.first().map(String::as_str) == Some("--"));
            let s = format_printf(&args[start..]);
            if s.is_empty() { Vec::new() } else { vec![s] }
        }
        "cat" | "tee" => heredocs
            .iter()
            .chain(here_strings)
            .chain(prev_pipe)
            .cloned()
            .collect(),
        _ => heredocs.iter().chain(here_strings).cloned().collect(),
    }
}

fn extract_subst_payloads(subst: &str, depth: usize, out: &mut Vec<String>) {
    if depth > MAX_SUBST_DEPTH {
        return;
    }
    let mut prev_pipe: Vec<String> = Vec::new();
    for seg in shell::split_segments(subst) {
        if seg.connector != Connector::Pipe {
            prev_pipe.clear();
        }
        let hs = extract_here_strings(&seg.text);
        out.extend(seg.heredocs.iter().chain(&hs).cloned());
        for sub in &seg.substitutions {
            extract_subst_payloads(sub, depth + 1, out);
        }
        let (clean, _) = shell::extract_redirections_and_clean(&seg.text);
        let toks = shell::tokenize_words(&clean);
        let u = shell::unwrap_command_prefix(&toks);
        prev_pipe = u.words.split_first().map_or_else(Vec::new, |(c, a)| {
            extract_stdout_payloads(shell::basename(c), a, &seg.heredocs, &hs, &prev_pipe)
        });
        out.extend(prev_pipe.iter().cloned());
    }
}

fn parse_ident_pair(raw: &str, allow_bare: bool) -> (Option<&str>, Option<&str>) {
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct AttrNavState {
    cur_dir: PathBuf,
    prev_dir: Option<PathBuf>,
    exported_env: HashMap<String, String>,
    unset_env: Vec<String>,
}

fn push_unique_state(states: &mut Vec<AttrNavState>, st: AttrNavState) {
    if states.len() < MAX_CANDIDATE_STATES && !states.contains(&st) {
        states.push(st);
    }
}

struct CommitAttrCtx<'a> {
    commit_args: &'a [String],
    effective_cwd: &'a Path,
    explicit_gd: Option<&'a Path>,
    overrides: &'a GitTargetOverride,
    seg_env: &'a HashMap<String, String>,
    clear_env: bool,
    unset_vars: &'a [String],
    heredocs: &'a [String],
    here_strings: &'a [String],
    substitutions: &'a [String],
    prev_pipe: &'a [String],
    pending_files: &'a HashMap<PathBuf, Vec<String>>,
}

const IDENT_ENV_KEYS: &[&str] = &[
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
];

fn check_git_var_identities(
    ctx: &CommitAttrCtx<'_>,
    resolved_configs: &[(String, String)],
) -> (bool, String) {
    if !ctx.effective_cwd.is_dir() {
        return (true, String::new());
    }
    for var_name in ["GIT_AUTHOR_IDENT", "GIT_COMMITTER_IDENT"] {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(ctx.effective_cwd);
        if let Some(gd) = ctx.explicit_gd {
            cmd.arg("--git-dir").arg(gd);
        }
        resolved_configs.iter().for_each(|(k, v)| {
            cmd.arg("-c").arg(format!("{k}={v}"));
        });
        if ctx.clear_env {
            IDENT_ENV_KEYS
                .iter()
                .chain(&["GIT_DIR", "GIT_WORK_TREE", "EMAIL"])
                .for_each(|k| {
                    cmd.env_remove(k);
                });
        }
        ctx.unset_vars.iter().for_each(|u| {
            cmd.env_remove(u);
        });
        if let Ok(out) = cmd.envs(ctx.seg_env).args(["var", var_name]).output()
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            let (name, email) = parse_ident_pair(&text, false);
            if let Some(kind) = detect_ai_attribution_in_identity(name, email) {
                return block_attribution(kind);
            }
        }
    }
    (true, String::new())
}

#[derive(Default)]
struct ParsedCommitFlags {
    messages: Vec<String>,
    trailers: Vec<String>,
    authors: Vec<String>,
    msg_files: Vec<String>,
}

fn parse_commit_flags(args: &[String]) -> ParsedCommitFlags {
    let mut p = ParsedCommitFlags::default();
    let mut i = 0usize;
    while i < args.len() {
        let tok = args[i].as_str();
        if tok == "--" {
            break;
        }
        if let Some((flag, val)) = tok.split_once('=')
            && matches!(flag, "--message" | "--file" | "--trailer" | "--author")
        {
            match flag {
                "--message" => p.messages.push(val.to_string()),
                "--file" => p.msg_files.push(val.to_string()),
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
            let v = args[i + 1].clone();
            match tok {
                "-m" | "--message" => p.messages.push(v),
                "-F" | "--file" => p.msg_files.push(v),
                "--trailer" => p.trailers.push(v),
                "--author" => p.authors.push(v),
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
                    'm' | 'F' => {
                        let dst = if ch == 'm' {
                            &mut p.messages
                        } else {
                            &mut p.msg_files
                        };
                        if end < tok.len() {
                            dst.push(tok[end..].to_string());
                        } else if i + 1 < args.len() {
                            dst.push(args[i + 1].clone());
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

fn check_single_commit_attribution(ctx: &CommitAttrCtx<'_>) -> (bool, String) {
    let lookup_env = |key: &str| -> Option<String> {
        if let Some(v) = ctx.seg_env.get(key) {
            return Some(v.clone());
        }
        if ctx.clear_env || ctx.unset_vars.iter().any(|u| u == key) {
            return None;
        }
        std::env::var(key).ok()
    };

    let mut resolved_configs = Vec::new();
    for (k, v) in &ctx.overrides.config_overrides {
        let val = match v.strip_prefix("$ENV:") {
            Some(env_name) => match lookup_env(env_name) {
                Some(ev) => ev,
                None => continue,
            },
            None => v.clone(),
        };
        let hit = match k.as_str() {
            "user.name" | "author.name" | "committer.name" => {
                detect_ai_attribution_in_identity(Some(&val), None)
            }
            "user.email" | "author.email" | "committer.email" => {
                detect_ai_attribution_in_identity(None, Some(&val))
            }
            _ => None,
        };
        if let Some(kind) = hit {
            return block_attribution(kind);
        }
        resolved_configs.push((k.clone(), val));
    }

    for key in IDENT_ENV_KEYS {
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
    if let Some(kind) = parsed.authors.iter().find_map(|a| {
        let (n, e) = parse_ident_pair(a, true);
        detect_ai_attribution_in_identity(n, e)
    }) {
        return block_attribution(kind);
    }

    if !IDENT_ENV_KEYS.iter().all(|k| ctx.seg_env.contains_key(*k)) {
        let (ok, reason) = check_git_var_identities(ctx, &resolved_configs);
        if !ok {
            return (false, reason);
        }
    }

    let mut texts: Vec<String> = parsed.messages;
    texts.extend(parsed.trailers.into_iter().map(|t| {
        if !t.contains(':')
            && let Some((k, v)) = t.split_once('=')
        {
            format!("{}: {}", k.trim(), v.trim())
        } else {
            t
        }
    }));
    texts.extend(ctx.heredocs.iter().chain(ctx.here_strings).cloned());
    ctx.substitutions
        .iter()
        .for_each(|s| extract_subst_payloads(s, 0, &mut texts));
    let mut disk_files = Vec::new();
    for file in &parsed.msg_files {
        if file == "-" {
            texts.extend(ctx.prev_pipe.iter().cloned());
        } else {
            let resolved = resolve_rel(ctx.effective_cwd, file);
            if let Some(staged) = ctx.pending_files.get(&resolved) {
                texts.extend(staged.iter().cloned());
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

fn record_pending_outputs(
    states: &[AttrNavState],
    chdirs: &[String],
    cmd0: &str,
    cmd_args: &[String],
    redir_targets: &[String],
    produced: &[String],
    pending_files: &mut HashMap<PathBuf, Vec<String>>,
) {
    if produced.is_empty() {
        return;
    }
    let mut targets: Vec<&str> = redir_targets
        .iter()
        .map(String::as_str)
        .filter(|t| !t.is_empty() && *t != "/dev/null" && !t.starts_with('$'))
        .collect();
    if cmd0 == "tee" {
        let mut after_dd = false;
        for arg in cmd_args {
            if !after_dd && arg == "--" {
                after_dd = true;
            } else if (!after_dd && arg.starts_with('-') && arg.len() > 1)
                || arg.is_empty()
                || arg == "-"
            {
                continue;
            } else {
                targets.push(arg.as_str());
            }
        }
    }
    for st in states {
        let seg_dir = chdirs
            .iter()
            .fold(st.cur_dir.clone(), |acc, d| resolve_rel(&acc, d));
        for raw_t in &targets {
            pending_files
                .entry(resolve_rel(&seg_dir, raw_t))
                .or_default()
                .extend(produced.iter().cloned());
        }
    }
}

fn apply_nav_cmd(
    cmd0: &str,
    cmd_args: &[String],
    is_cond: bool,
    states: &mut Vec<AttrNavState>,
    pre_cd: &mut Option<Vec<AttrNavState>>,
) {
    if cmd0 == "unset" {
        for st in states.iter_mut() {
            for arg in cmd_args.iter().filter(|a| !a.starts_with('-')) {
                st.exported_env.remove(arg);
                if !st.unset_env.contains(arg) {
                    st.unset_env.push(arg.clone());
                }
            }
        }
        return;
    }
    let before = states.clone();
    if cmd0 == "cd" {
        *pre_cd = Some(before.clone());
    }
    let mut next = if is_cond { before.clone() } else { Vec::new() };
    for mut st in before {
        if cmd0 == "export" {
            for arg in cmd_args.iter().filter(|a| !a.starts_with('-')) {
                if let Some((k, v)) = shell::split_env_assignment(arg) {
                    st.exported_env.insert(k.to_string(), v.to_string());
                    st.unset_env.retain(|u| u != k);
                }
            }
        } else if cmd0 == "cd" {
            let target = match shell::parse_cd_target(cmd_args) {
                CdTarget::Static(d) => Some(resolve_rel(&st.cur_dir, d)),
                CdTarget::Home => std::env::var_os("HOME").map(PathBuf::from),
                CdTarget::Previous => st.prev_dir.clone(),
                CdTarget::Dynamic => None,
            };
            if let Some(dir) = target {
                st.prev_dir = Some(std::mem::replace(&mut st.cur_dir, dir));
            }
        }
        push_unique_state(&mut next, st);
    }
    *states = next;
}

fn check_git_segment(
    st: &AttrNavState,
    u: &shell::UnwrappedCommand,
    seg: &shell::ShellSegment,
    hs: &[String],
    prev_pipe: &[String],
    pending_files: &HashMap<PathBuf, Vec<String>>,
) -> (bool, String) {
    let (mut overrides, mut eff_cwd) = (GitTargetOverride::default(), st.cur_dir.clone());
    for chdir in &u.chdirs {
        overrides.had_abs_dir |= Path::new(chdir).is_absolute();
        eff_cwd = resolve_rel(&eff_cwd, chdir);
    }
    let (mut seg_env, mut unset_vars) = if u.clear_env {
        (HashMap::new(), Vec::new())
    } else {
        (st.exported_env.clone(), st.unset_env.clone())
    };
    for un in &u.unset_vars {
        seg_env.remove(un);
        if !unset_vars.contains(un) {
            unset_vars.push(un.clone());
        }
    }
    for (k, v) in &u.env_vars {
        seg_env.insert(k.clone(), v.clone());
        unset_vars.retain(|x| x != k);
    }
    let rel_env = |key: &str| {
        seg_env
            .get(key)
            .filter(|v| !v.is_empty())
            .map(|v| resolve_rel(&eff_cwd, v))
    };
    let (mut gd, mut wt) = (rel_env("GIT_DIR"), rel_env("GIT_WORK_TREE"));
    let (j, subcmd) =
        parse_git_global_opts(&u.words, 1, &mut eff_cwd, &mut gd, &mut wt, &mut overrides);
    if subcmd != Some("commit") || commit_args_have_dry_run_or_help(&u.words[j + 1..]).0 {
        return (true, String::new());
    }
    check_single_commit_attribution(&CommitAttrCtx {
        commit_args: &u.words[j + 1..],
        effective_cwd: &eff_cwd,
        explicit_gd: gd.as_deref(),
        overrides: &overrides,
        seg_env: &seg_env,
        clear_env: u.clear_env,
        unset_vars: &unset_vars,
        heredocs: &seg.heredocs,
        here_strings: hs,
        substitutions: &seg.substitutions,
        prev_pipe,
        pending_files,
    })
}

fn check_git_commit_attribution_inner(
    cmd: &str,
    initial_states: &[AttrNavState],
    pending_files: &mut HashMap<PathBuf, Vec<String>>,
    depth: usize,
) -> (bool, String) {
    if depth > MAX_SUBST_DEPTH {
        return (true, String::new());
    }
    let mut states = initial_states.to_vec();
    let mut state_stack: Vec<(Vec<AttrNavState>, Option<Vec<AttrNavState>>)> = Vec::new();
    let mut pre_cd_states: Option<Vec<AttrNavState>> = None;
    let mut prev_pipe: Vec<String> = Vec::new();

    for seg in shell::split_segments(cmd) {
        if seg.connector != Connector::Pipe {
            prev_pipe.clear();
        }
        if seg.connector == Connector::Or
            && let Some(prev) = pre_cd_states.clone()
        {
            prev.into_iter()
                .for_each(|s| push_unique_state(&mut states, s));
        } else if seg.connector == Connector::Seq
            && let Some(prev) = pre_cd_states.take()
            && states.iter().any(|s| !s.cur_dir.is_dir())
        {
            prev.into_iter()
                .for_each(|s| push_unique_state(&mut states, s));
        }
        for _ in 0..seg.opens {
            state_stack.push((states.clone(), pre_cd_states.clone()));
        }
        for sub in &seg.substitutions {
            let mut sub_files = pending_files.clone();
            let (ok, reason) =
                check_git_commit_attribution_inner(sub, &states, &mut sub_files, depth + 1);
            if !ok {
                return (false, reason);
            }
        }
        let hs = extract_here_strings(&seg.text);
        let (clean, redir_targets) = shell::extract_redirections_and_clean(&seg.text);
        let toks = shell::tokenize_words(&clean);
        let u = shell::unwrap_command_prefix(&toks);
        let produced = match u.words.split_first() {
            None => Vec::new(),
            Some((cmd0_raw, cmd_args)) => {
                let cmd0 = shell::basename(cmd0_raw);
                let is_cond = matches!(seg.connector, Connector::And | Connector::Or);
                let out = extract_stdout_payloads(cmd0, cmd_args, &seg.heredocs, &hs, &prev_pipe);
                record_pending_outputs(
                    &states,
                    &u.chdirs,
                    cmd0,
                    cmd_args,
                    &redir_targets,
                    &out,
                    pending_files,
                );
                if matches!(cmd0, "export" | "unset" | "cd") && !seg.in_pipe {
                    apply_nav_cmd(cmd0, cmd_args, is_cond, &mut states, &mut pre_cd_states);
                } else if cmd0 == "git" {
                    for st in &states {
                        let (ok, reason) =
                            check_git_segment(st, &u, &seg, &hs, &prev_pipe, pending_files);
                        if !ok {
                            return (false, reason);
                        }
                    }
                }
                out
            }
        };
        prev_pipe = produced;
        for _ in 0..seg.closes {
            if let Some((s, p)) = state_stack.pop() {
                states = s;
                pre_cd_states = p;
            }
        }
    }
    (true, String::new())
}

/// Inspect a shell command for `git commit` invocations carrying AI attribution in messages,
/// heredocs, `-F` files, trailers, or author/committer identities.
pub fn check_git_commit_attribution(cmd: &str, cwd: &Path) -> (bool, String) {
    let initial = AttrNavState {
        cur_dir: cwd.to_path_buf(),
        prev_dir: None,
        exported_env: HashMap::new(),
        unset_env: Vec::new(),
    };
    let mut pending_files = HashMap::new();
    check_git_commit_attribution_inner(cmd, &[initial], &mut pending_files, 0)
}
