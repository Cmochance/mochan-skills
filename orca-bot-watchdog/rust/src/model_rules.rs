//! Static tool classification rules and strict `"unknown_bin"` command masking.

use std::path::Path;

pub const UNKNOWN_BIN_MASK: &str = "unknown_bin";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolRole {
    HostOrDaemonExcluded,
    ExternalWaitGrace,
    BusinessTool,
}

#[derive(Debug, Clone, Copy)]
pub struct ToolRule {
    pub bin_name: &'static str,
    pub role: ToolRole,
    pub allowed_subcommands: &'static [&'static str],
    pub grace_subcommands: &'static [&'static str],
}

macro_rules! tool_rule {
    ($name:expr, $role:expr, $sub:expr, $grace:expr) => {
        ToolRule {
            bin_name: $name,
            role: $role,
            allowed_subcommands: $sub,
            grace_subcommands: $grace,
        }
    };
}

use ToolRole::{BusinessTool as Biz, ExternalWaitGrace as Grace, HostOrDaemonExcluded as Host};

pub const KNOWN_TOOL_RULES: &[ToolRule] = &[
    tool_rule!("orcad", Host, &[], &[]),
    tool_rule!("orca-provider-exec", Host, &[], &[]),
    tool_rule!("agy", Host, &[], &[]),
    tool_rule!("antigravity", Host, &[], &[]),
    tool_rule!("codex", Host, &[], &[]),
    tool_rule!("codex-code-mode-host", Host, &[], &[]),
    tool_rule!("claude", Host, &[], &[]),
    tool_rule!("opencode", Host, &[], &[]),
    tool_rule!("kiro", Host, &[], &[]),
    tool_rule!("language_server_macos_arm", Host, &[], &[]),
    tool_rule!("language_server_linux_x64", Host, &[], &[]),
    tool_rule!("rust-analyzer", Host, &[], &[]),
    tool_rule!("tsserver", Host, &[], &[]),
    tool_rule!("oxc_language_server", Host, &[], &[]),
    tool_rule!(
        "orca-bot-relay",
        Biz,
        &[
            "dispatch",
            "complete",
            "pause",
            "resolve-pending",
            "clear",
            "status",
            "gc"
        ],
        &[]
    ),
    tool_rule!(
        "orca",
        Biz,
        &[
            "orchestration",
            "agent",
            "bot",
            "linear",
            "computer",
            "browser",
            "worktree",
            "terminal"
        ],
        &[]
    ),
    tool_rule!(
        "e2b-rust",
        Grace,
        &[
            "fmt",
            "check",
            "clippy",
            "check-all",
            "test",
            "build",
            "templates",
            "status",
            "cleanup"
        ],
        &[
            "fmt",
            "check",
            "clippy",
            "check-all",
            "test",
            "build",
            "templates"
        ]
    ),
    tool_rule!(
        "ar-route",
        Biz,
        &[
            "route",
            "web-review",
            "web-wait",
            "web-release",
            "web-archive"
        ],
        &["web-review", "web-wait"]
    ),
    tool_rule!(
        "node",
        Biz,
        &[
            "e2b-build.mjs",
            "test",
            "check-skills.mjs",
            "audit-security.mjs",
            "npm-pack.mjs"
        ],
        &["e2b-build.mjs"]
    ),
    tool_rule!(
        "cargo",
        Biz,
        &[
            "build", "test", "check", "clippy", "fmt", "nextest", "run", "doc"
        ],
        &[]
    ),
    tool_rule!("rustc", Biz, &[], &[]),
    tool_rule!("rustdoc", Biz, &[], &[]),
    tool_rule!("cc", Biz, &[], &[]),
    tool_rule!("clang", Biz, &[], &[]),
    tool_rule!("gcc", Biz, &[], &[]),
    tool_rule!("ld", Biz, &[], &[]),
    tool_rule!("lld", Biz, &[], &[]),
    tool_rule!("make", Biz, &[], &[]),
    tool_rule!("npm", Biz, &["test", "run", "install", "ci", "pack"], &[]),
    tool_rule!("pnpm", Biz, &["test", "run", "install", "build"], &[]),
    tool_rule!("bun", Biz, &["test", "run", "install", "build"], &[]),
    tool_rule!("python", Biz, &["-m"], &[]),
    tool_rule!("python3", Biz, &["-m"], &[]),
    tool_rule!("pytest", Biz, &[], &[]),
    tool_rule!(
        "git",
        Biz,
        &[
            "status", "diff", "fetch", "pull", "clone", "commit", "worktree"
        ],
        &[]
    ),
    tool_rule!("swift", Biz, &["build", "test"], &[]),
    tool_rule!("xcodebuild", Biz, &["build", "test"], &[]),
    tool_rule!("lockf", Biz, &[], &[]),
    tool_rule!("sh", Biz, &[], &[]),
    tool_rule!("bash", Biz, &[], &[]),
    tool_rule!("zsh", Biz, &[], &[]),
    tool_rule!("sleep", Biz, &[], &[]),
    tool_rule!("curl", Biz, &[], &[]),
    tool_rule!("gh", Biz, &["pr", "issue", "api"], &[]),
];

/// Classifies an executable into a strictly sanitized static command summary,
/// role, and external-wait grace flag. Unknown binaries ALWAYS return `"unknown_bin"`.
pub fn classify_leaf_command(exe_path: &str, argv: &[String]) -> (String, ToolRole, bool) {
    let base = Path::new(exe_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let Some(r) = KNOWN_TOOL_RULES.iter().find(|r| r.bin_name == base) else {
        return (UNKNOWN_BIN_MASK.to_string(), ToolRole::BusinessTool, false);
    };
    let a1 = argv.get(1).map(String::as_str).unwrap_or("");
    let a1_base = Path::new(a1)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(a1);
    let sub = r
        .allowed_subcommands
        .iter()
        .copied()
        .find(|&s| s == a1 || s == a1_base);
    let summary = sub.map_or_else(|| r.bin_name.to_string(), |s| format!("{} {s}", r.bin_name));
    let is_grace = match r.role {
        Grace | Biz => r.grace_subcommands.iter().any(|&g| g == a1 || g == a1_base),
        Host => false,
    };
    (summary, r.role, is_grace)
}

pub fn summarize_leaf_command(exe_path: &str, argv: &[String]) -> String {
    classify_leaf_command(exe_path, argv).0
}
