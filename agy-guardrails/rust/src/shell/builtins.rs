//! Unified parent-shell builtin state effect classifier (`export`, `unset`, `declare`, `typeset`,
//! `local`, `readonly`, `printf -v`, `read`, `getopts`, `let`, `.`, `source`, `eval`).

use super::{AssignOp, ResolvedWord, is_valid_env_name};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ShellStateEffect {
    SetStatic {
        name: String,
        val: String,
        set_export: Option<bool>,
    },
    AppendVar {
        name: String,
        suffix: Option<String>,
        set_export: Option<bool>,
    },
    MarkDynamic {
        name: String,
        set_export: Option<bool>,
    },
    ChangeExportAttr {
        name: String,
        export: bool,
    },
    UnsetVar(String),
    AmbiguousVarsAndExport,
    InvalidateAllShellState,
}

fn classify_unset(args: &[ResolvedWord]) -> Vec<ShellStateEffect> {
    let mut after_dd = false;
    let mut saw_f = false;
    let mut saw_v = false;
    let mut operands = Vec::new();

    for arg in args {
        if !after_dd && arg.text == "--" {
            after_dd = true;
            continue;
        }
        if !after_dd && arg.text.starts_with('-') && arg.text.len() > 1 {
            if arg.has_unresolved {
                return vec![ShellStateEffect::AmbiguousVarsAndExport];
            }
            for ch in arg.text[1..].chars() {
                match ch {
                    'f' => saw_f = true,
                    'v' => saw_v = true,
                    _ => {}
                }
            }
            continue;
        }
        operands.push(arg);
    }

    if saw_f && !saw_v {
        return Vec::new();
    }

    let mut out = Vec::new();
    for arg in operands {
        if arg.has_unresolved {
            return vec![ShellStateEffect::AmbiguousVarsAndExport];
        }
        if is_valid_env_name(&arg.text) {
            out.push(ShellStateEffect::UnsetVar(arg.text.clone()));
        }
    }
    out
}

fn classify_declare_like(cmd0: &str, args: &[ResolvedWord]) -> Vec<ShellStateEffect> {
    let is_export = cmd0 == "export";
    let is_readonly = cmd0 == "readonly";
    let mut set_export: Option<bool> = if is_export { Some(true) } else { None };
    let mut func_only = false;
    let mut print_only = false;
    let mut special_transform = false;
    let mut after_dd = false;
    let mut operands = Vec::new();

    for arg in args {
        if !after_dd && arg.text == "--" {
            after_dd = true;
            continue;
        }
        let is_opt = !after_dd
            && arg.text.len() > 1
            && (arg.text.starts_with('-')
                || (!is_export && !is_readonly && arg.text.starts_with('+')));
        if is_opt {
            if arg.has_unresolved {
                return vec![ShellStateEffect::AmbiguousVarsAndExport];
            }
            let plus = arg.text.starts_with('+');
            for ch in arg.text[1..].chars() {
                if is_export {
                    match ch {
                        'n' => set_export = Some(false),
                        'f' => func_only = true,
                        'p' => print_only = true,
                        _ => {}
                    }
                } else if is_readonly {
                    match ch {
                        'f' => func_only = true,
                        'p' => print_only = true,
                        'a' | 'A' => special_transform = true,
                        _ => {}
                    }
                } else {
                    match ch {
                        'x' => set_export = Some(!plus),
                        'f' | 'F' if !plus => func_only = true,
                        'p' if !plus => print_only = true,
                        'n' if !plus => return vec![ShellStateEffect::AmbiguousVarsAndExport],
                        'a' | 'A' | 'i' | 'l' | 'u' if !plus => special_transform = true,
                        _ => {}
                    }
                }
            }
            continue;
        }
        operands.push(arg);
    }

    if func_only || print_only {
        return Vec::new();
    }

    let mut out = Vec::new();
    for arg in operands {
        if let Some((name, op)) = &arg.static_lhs {
            if special_transform {
                out.push(ShellStateEffect::MarkDynamic {
                    name: name.clone(),
                    set_export,
                });
                continue;
            }
            let prefix_len = name.len() + if *op == AssignOp::Append { 2 } else { 1 };
            match op {
                AssignOp::Set => {
                    if !arg.has_unresolved {
                        let val = arg.text.get(prefix_len..).unwrap_or_default().to_string();
                        out.push(ShellStateEffect::SetStatic {
                            name: name.clone(),
                            val,
                            set_export,
                        });
                    } else {
                        out.push(ShellStateEffect::MarkDynamic {
                            name: name.clone(),
                            set_export,
                        });
                    }
                }
                AssignOp::Append => {
                    let suffix = (!arg.has_unresolved)
                        .then(|| arg.text.get(prefix_len..).unwrap_or_default().to_string());
                    out.push(ShellStateEffect::AppendVar {
                        name: name.clone(),
                        suffix,
                        set_export,
                    });
                }
            }
        } else if !arg.has_unresolved && is_valid_env_name(&arg.text) {
            if special_transform {
                out.push(ShellStateEffect::MarkDynamic {
                    name: arg.text.clone(),
                    set_export,
                });
            } else if let Some(export) = set_export {
                out.push(ShellStateEffect::ChangeExportAttr {
                    name: arg.text.clone(),
                    export,
                });
            }
        } else {
            return vec![ShellStateEffect::AmbiguousVarsAndExport];
        }
    }
    out
}

fn classify_printf_v(args: &[ResolvedWord]) -> Vec<ShellStateEffect> {
    let mut i = 0usize;
    let mut target: Option<&ResolvedWord> = None;
    let mut attached_target: Option<(String, bool)> = None;

    while i < args.len() {
        let arg = &args[i];
        if arg.text == "--" {
            break;
        }
        if arg.text == "-v" {
            if arg.has_unresolved {
                return vec![ShellStateEffect::AmbiguousVarsAndExport];
            }
            if let Some(next) = args.get(i + 1) {
                target = Some(next);
                i += 2;
                continue;
            }
            return vec![ShellStateEffect::AmbiguousVarsAndExport];
        }
        if let Some(rest) = arg.text.strip_prefix("-v").filter(|r| !r.is_empty()) {
            attached_target = Some((rest.to_string(), arg.has_unresolved));
            i += 1;
            continue;
        }
        if arg.text.starts_with('-') && arg.text.len() > 1 {
            if arg.has_unresolved {
                return vec![ShellStateEffect::AmbiguousVarsAndExport];
            }
            i += 1;
            continue;
        }
        break;
    }

    if let Some(w) = target {
        if w.has_unresolved {
            return vec![ShellStateEffect::AmbiguousVarsAndExport];
        }
        let base = w.text.split('[').next().unwrap_or(w.text.as_str());
        if is_valid_env_name(base) {
            return vec![ShellStateEffect::MarkDynamic {
                name: base.to_string(),
                set_export: None,
            }];
        }
        return vec![ShellStateEffect::AmbiguousVarsAndExport];
    }
    if let Some((raw, unresolved)) = attached_target {
        if unresolved {
            return vec![ShellStateEffect::AmbiguousVarsAndExport];
        }
        let base = raw.split('[').next().unwrap_or(raw.as_str());
        if is_valid_env_name(base) {
            return vec![ShellStateEffect::MarkDynamic {
                name: base.to_string(),
                set_export: None,
            }];
        }
        return vec![ShellStateEffect::AmbiguousVarsAndExport];
    }
    Vec::new()
}

fn classify_read(args: &[ResolvedWord]) -> Vec<ShellStateEffect> {
    let mut i = 0usize;
    let mut after_dd = false;
    let mut saw_array_flag = false;
    let mut targets: Vec<String> = Vec::new();

    while i < args.len() {
        let arg = &args[i];
        if !after_dd && arg.text == "--" {
            after_dd = true;
            i += 1;
            continue;
        }
        if !after_dd && arg.text.starts_with('-') && arg.text.len() > 1 {
            if arg.has_unresolved {
                return vec![ShellStateEffect::AmbiguousVarsAndExport];
            }
            let mut consumed_next = false;
            for (idx, ch) in arg.text[1..].char_indices() {
                let next_pos = 1 + idx + ch.len_utf8();
                if matches!(ch, 'a' | 'A') {
                    saw_array_flag = true;
                    if next_pos < arg.text.len() {
                        let name = &arg.text[next_pos..];
                        if !is_valid_env_name(name) {
                            return vec![ShellStateEffect::AmbiguousVarsAndExport];
                        }
                        targets.push(name.to_string());
                    } else if let Some(next) = args.get(i + 1) {
                        if next.has_unresolved || !is_valid_env_name(&next.text) {
                            return vec![ShellStateEffect::AmbiguousVarsAndExport];
                        }
                        targets.push(next.text.clone());
                        consumed_next = true;
                    } else {
                        return vec![ShellStateEffect::AmbiguousVarsAndExport];
                    }
                    break;
                }
                if matches!(ch, 'd' | 'i' | 'n' | 'N' | 'p' | 't' | 'u') {
                    if next_pos == arg.text.len() && i + 1 < args.len() {
                        consumed_next = true;
                    }
                    break;
                }
            }
            i += if consumed_next { 2 } else { 1 };
            continue;
        }
        if arg.has_unresolved || !is_valid_env_name(&arg.text) {
            return vec![ShellStateEffect::AmbiguousVarsAndExport];
        }
        targets.push(arg.text.clone());
        i += 1;
    }

    if targets.is_empty() && !saw_array_flag {
        targets.push("REPLY".to_string());
    }
    targets
        .into_iter()
        .map(|name| ShellStateEffect::MarkDynamic {
            name,
            set_export: None,
        })
        .collect()
}

fn classify_getopts(args: &[ResolvedWord]) -> Vec<ShellStateEffect> {
    let start = usize::from(args.first().is_some_and(|w| w.text == "--"));
    let rest = &args[start..];
    let Some(name_arg) = rest.get(1) else {
        return vec![ShellStateEffect::AmbiguousVarsAndExport];
    };
    if name_arg.has_unresolved || !is_valid_env_name(&name_arg.text) {
        return vec![ShellStateEffect::AmbiguousVarsAndExport];
    }
    vec![
        ShellStateEffect::MarkDynamic {
            name: name_arg.text.clone(),
            set_export: None,
        },
        ShellStateEffect::MarkDynamic {
            name: "OPTARG".to_string(),
            set_export: None,
        },
        ShellStateEffect::MarkDynamic {
            name: "OPTIND".to_string(),
            set_export: None,
        },
    ]
}

fn classify_let(args: &[ResolvedWord]) -> Vec<ShellStateEffect> {
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for arg in args {
        if arg.has_unresolved {
            return vec![ShellStateEffect::AmbiguousVarsAndExport];
        }
        let bytes = arg.text.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            if b.is_ascii_alphabetic() || b == b'_' {
                let start = i;
                i += 1;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let ident = &arg.text[start..i];
                if seen.insert(ident.to_string()) {
                    out.push(ShellStateEffect::MarkDynamic {
                        name: ident.to_string(),
                        set_export: None,
                    });
                }
            } else {
                i += 1;
            }
        }
    }
    out
}

/// Classify a parent-shell builtin command (caller must ensure `!seg.in_pipe && !u.spawned_subprocess`)
/// into structured `ShellStateEffect`s.
pub(crate) fn classify_shell_builtin(
    cmd0: &str,
    cmd_args: &[ResolvedWord],
) -> Vec<ShellStateEffect> {
    match cmd0 {
        "unset" => classify_unset(cmd_args),
        "export" | "readonly" | "declare" | "typeset" | "local" => {
            classify_declare_like(cmd0, cmd_args)
        }
        "printf" => classify_printf_v(cmd_args),
        "read" => classify_read(cmd_args),
        "getopts" => classify_getopts(cmd_args),
        "let" => classify_let(cmd_args),
        "." | "source" | "eval" => vec![ShellStateEffect::InvalidateAllShellState],
        _ => Vec::new(),
    }
}
