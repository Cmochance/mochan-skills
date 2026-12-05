# agy-worktree

Three-layer Git worktree workflow plugin and CLI for **Antigravity CLI (`agy`)** — combining session-scoped worktree tracking (`agy-wt`), a native Rust `PreToolUse` safety guardrail (`worktree-guard`), always-on workflow rules, and a 6-step post-merge closeout SOP.

> Full operational handbook: [`skills/agy-worktree/SKILL.md`](skills/agy-worktree/SKILL.md) · Always-on rules: [`rules/AGENTS.md`](rules/AGENTS.md)

## Architecture (3 Layers)

1. **Explicit Session Lifecycle (`agy-wt`)** — `enter`, `exit`, `close`, `status`, `list`, `strict`, `init-config`, and `doctor` manage sibling worktrees (`../{repo}-worktree/{repo}-{branch_slug}`) and persist session-private state in `<appDataDir>/brain/<cid>/scratch/worktree.json` for multi-window isolation with `agy-statusline`.
2. **Passive Fallback Awareness** — Even without `agy-wt enter`, `agy-statusline` incrementally tail-scans `transcript.jsonl` to surface linked worktrees (`~<branch>`).
3. **Hard `PreToolUse` Guardrail (`./bin/worktree-guard`)** — Blocks accidental writes/commits in the main repository once entered (or listed in `strict_main_repos`), protects `protected_paths`, stops `make install` inside temporary worktrees, and blocks Git hook bypass flags (`--no-verify`, `-n`/`-anm`, `-c core.hooksPath=`, `GIT_CONFIG_*`, shell pipe bypasses).

## Rust Micro-Workspace (`rust/`)

- `wt-core` — Shared Git/path discovery, symlink checks (`O_NOFOLLOW`), and session state persistence.
- `agy-wt` — User-facing CLI binary symlinked to `~/.local/bin/agy-wt`.
- `worktree-guard` — Low-latency `PreToolUse` hook binary declared in [`hooks.json`](hooks.json).

## Quick Commands

```bash
# Enter or create a sibling worktree bound to the current agy session
agy-wt enter feat/my-feature
agy-wt enter feat/my-feature --existing
agy-wt enter feat/my-feature --no-pull

# Detach session binding (keeps directory by default; use --remove to clean safely)
agy-wt exit

# Execute the full 6-step post-merge closeout SOP (no --force removal)
agy-wt close

# Inspect & manage strict main-repo protection
agy-wt status
agy-wt list
agy-wt strict add ~/path/to/repo
agy-wt doctor
```

## Configuration & Exemption

Copy [`config.example.json`](config.example.json) via `agy-wt init-config` (writes `~/.gemini/config/agy-worktree.json`) to configure `strict_main_repos`, `protected_paths`, `ignored_safe_dirs`, macOS `.app` LaunchServices cleanup, and `post_merge_commands`.

- `AGY_ALLOW_NO_VERIFY=1` *(host environment only)* — Explicit one-shot exemption for the `--no-verify` guard.

## Build & Install (Main Repository Only)

```bash
# 1. Build worktree-guard & agy-wt (atomic codesign on macOS arm64) and symlink ~/.local/bin/agy-wt
#    Without E2B templates configured, pass E2B_FLAGS=--force-local to build purely locally.
make install-worktree E2B_FLAGS=--force-local   # or `make install-worktree` with E2B

# 2. Validate & install/refresh the plugin
agy plugin validate "$(pwd)/agy-worktree" --strict
agy plugin install "$(pwd)/agy-worktree"
```
