# agy-context-audit

Lightweight periodic context, docs, and MCP/CLI hygiene plugin for **Antigravity CLI (`agy`)** — pairing a `< 5ms` Rust `SessionStart` hook (`./bin/agy-audit`, auto-entering hook mode on piped stdin), an independent dual-scope Markdown timeline file (`.context-audit-timeline.md`), and an on-demand audit skill (`skills/agy-context-audit/SKILL.md`).

> **Zero always-on rule bloat**: this plugin ships **no** `rules/AGENTS.md`. When the current project is within its audit window (`< 7 days`), the hook emits `{}` (**0 tokens injected**).

## How Dual-Scope Timelines Work

Shared non-project assets (global `AGENTS.md`, installed plugins, skills, MCP configs, orphan processes/caches) are visible to **every** repository. Storing their audit date in a separate `Global Scope` row stops project B from re-auditing global assets that project A already cleaned earlier in the same week:

- **First visit to a tracked Git repo**: automatically appends a row with `last_audited = never` and prompts once on session start.
- **Linked worktrees**: normalized to the main repository via `git rev-parse --git-common-dir` (with back-pointer verification under `<common-dir>/worktrees/`) so worktrees never spawn duplicate rows.
- **Project fresh (`< interval_days`)**: hook outputs `{}` immediately (even if `global` is overdue).
- **Project due (`never` or `>= interval_days`)**:
  - `global` also due → asks whether to audit **project + global**.
  - `global` fresh (`< interval_days`) → asks whether to audit **project only** and explicitly instructs the agent to **skip** non-project/global assets.
- **Deferred / declined**: timeline file is untouched, so you are gently prompted again next time.
- **Completed**: run `agy-audit mark --scope project|global|all --note "..."` to atomically update only the audited scope(s) and prepend a `History` row (guarded by POSIX `flock` + `O_NOFOLLOW` + atomic rename).

## CLI Commands

```bash
# Initialize ~/.gemini/config/agy-context-audit.json and the timeline file
agy-audit init --timeline ~/github/.context-audit-timeline.md --workspace-root ~/github

# Optional: seed global (and current repo if inside one) as audited today
agy-audit init --timeline ~/github/.context-audit-timeline.md --workspace-root ~/github --seed-today

# Read-only status check (never auto-creates rows)
agy-audit status
agy-audit status --all --json

# Record completed audit for project, global, or both
agy-audit mark --scope project --note "slim AGENTS.md to 22 lines"
agy-audit mark --scope global --note "remove dangling MCPs"
agy-audit mark --scope all --note "full hygiene pass"

# Self-check config, timeline integrity, permissions, and hook executable
agy-audit doctor --json
```

## Configuration

Copy [`config.example.json`](config.example.json) or run `agy-audit init` to write `~/.gemini/config/agy-context-audit.json` (mode `0600`, overridable via `AGY_AUDIT_CONFIG` or `--config`):

- `timeline_path`: path to your Markdown timeline file (override with `AGY_AUDIT_TIMELINE`).
- `timeline_filename`: fallback filename when `timeline_path` is empty (default `.context-audit-timeline.md`).
- `interval_days`: audit cycle in days (`1..=365`, default `7`).
- `workspace_roots`: list of root directories whose Git repos are tracked (if empty, tracks any Git repo and places the timeline in its parent directory).
- `ignore_dirs`: relative path components excluded from tracking (e.g. `references`, `archived`).
- `max_history`: maximum rows retained under `## History` (`10..=2000`, default `200`).

## Build & Install (Main Repository Only)

> **Never run `make install-*` inside a linked Git worktree**; install only from the main repository checkout after merging. Add `E2B_FLAGS=--force-local` for 100% local offline builds.

```bash
make check-context-audit        # fmt + clippy (add E2B_FLAGS=--force-local for local)
make test-context-audit         # cargo test   (add E2B_FLAGS=--force-local for local)
make install-context-audit      # build release, symlink ~/.local/bin/agy-audit

agy plugin validate "$(pwd)/agy-context-audit" --strict
agy plugin install "$(pwd)/agy-context-audit"
agy-audit doctor
```

Manual symlink (when needed):

```bash
mkdir -p ~/.local/bin
ln -sfn "$(pwd)/agy-context-audit/bin/agy-audit" ~/.local/bin/agy-audit
```

## License & Attribution

MIT License. See [`NOTICE`](NOTICE) for upstream reference attribution (`affaan-m/ECC@4adeee6`, MIT).
