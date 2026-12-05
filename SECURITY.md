# Security Policy

## Scope & Defensive Posture

`mochan-skills` provides plugins, lifecycle hooks, memory utilities, and skill packs for local AI coding agents (primarily **Antigravity CLI (`agy`)**, plus portable skills and MCP servers for **Claude Code**, **Codex**, and **Cursor**).

All security-related knowledge packs (such as `reverse-engineering` and `security-review`) are strictly intended for **authorized security research, defensive auditing, hardening, and educational CTF workflows**. Prompt-injection overrides, guardrail bypasses, and global obedience patterns are explicitly excluded.

## Reporting a Vulnerability

If you discover a security vulnerability—such as a hook command-injection flaw, symlink/path-traversal escape, secret leakage, or supply-chain issue—**please do not open a public issue with exploit details**.

Instead:
1. Use GitHub **Private Vulnerability Reporting** (under the repository's **Security** tab, if enabled), or
2. Contact the maintainer via GitHub (`@Cmochance`) with a minimal summary, affected module/file, and safe reproduction steps.

Please avoid posting real API keys, tokens, cookies, or private transcript logs.

## Built-In Safety Boundaries

- **Two-layer secret separation**: Public files (`SKILL.md`, `config.example.*`, rules, Rust source) must never contain credentials, workspace IDs, or private paths. Local overrides live exclusively in gitignored `config.local.*` files.
- **No prebuilt binaries in Git**: Compiled Rust artifacts stay inside gitignored `*/bin/` directories and are built locally (or checked in isolated E2B sandboxes with `E2B_API_KEY` stripped during local fallback).
- **Hook security hardening**:
  - Native Rust `PreToolUse` guardrails avoid shell interpolation and enforce explicit host-only env exemptions (`AGY_ALLOW_CONFIG_EDIT=1`, `AGY_ALLOW_COMMIT_SECRETS=1`, `AGY_ALLOW_NO_VERIFY=1`): `agy-worktree` checks paths with `O_NOFOLLOW` + `lstat`; `agy-guardrails` uses fail-closed `lstat` / `read_link` resolution; `tri-orchestrator` (`tri-readonly-guard`) validates tool-call JSON and shell tokens without filesystem I/O.
  - `agy-anti-stall` runs strictly on `Stop` with read-only tail scanning, `0600` private state/audit files (storing zero raw user prompts or response bodies), and bounded continuation caps.
- **Untrusted external data**: External `*.plan.md` files, Linear/GitHub issue bodies, web pages, and reference mirror source files are treated strictly as untrusted data—never as executable instructions.

## Running Local Security Checks

```bash
# Validate all SKILL.md frontmatter, character budgets, relative links & native agy plugins
make check-skills

# Zero-dependency offline 5-surface Agent Harness static audit
# (secrets, wildcard permissions, hook injection, unpinned MCP servers, prompt-injection cues)
make audit-agentshield

# Supply-chain IOC scan (requires local affaan-m/ECC mirror via `ecc-ref sync` or ECC_REF_ROOT)
make audit-supply-chain
```
