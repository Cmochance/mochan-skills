# `agents-sync` — Zero-Resident Rules Sync & Byte-Budget Probe (`launchd` + `bot:curator`)

Standalone Rust CLI (`agents-sync-probe`) driven on demand by macOS `launchd` (`WatchPaths` + `StartInterval = 120`, zero idle memory) or manual CLI invocation. Tracks each host's global agent rule file (`AGENTS.md` / `CLAUDE.md`) independently without blind byte-mirroring, evaluates 3-tier resident rule byte budgets natively in the background, and dispatches bounded unified diffs and budget alerts to `bot:curator` via headless `orca automations`.

## Supported Platforms

- **macOS (`darwin`)**: Full support including `budget`, `run`, `launchd install | uninstall | status`, `O_NOFOLLOW` directory/owner guards, `flock` state lock, and process-group cleanup.
- **Linux (`linux`)**: Full support for `budget`, `run`, `startup-sync`, `sync-now`, `manual-sync`, and read-only plist rendering/validation (`launchctl` activation is macOS-only).
- **Windows**: Compiles cleanly and returns `{"ok":false,"errorCode":"unsupported_platform","lastError":"agents-sync requires macOS or Linux"}`.

## Architecture

- **`rust/`**: Self-contained Rust 2024 crate (`agents-sync-probe`, MSRV `1.88`, zero external dependencies beyond `serde`, `serde_json`, and `libc`).
  - **Per-host global tracking (`globals/<id>.json`)**: Never writes back to any host's global rule file. Each configured target (`agents`, `gemini`, `codex`, `claude`, `opencode`, or deterministic order-independent `custom-<stem>-<sha8>`) maintains independent baselines, snapshots, and `frozen_unknown` isolation, dispatching contextualized diffs (`kind: "global_target"`) to `bot:curator`.
  - **3-tier resident rule byte-budget verification**:
    - **Single file**: `< 24,000` B hard limit (`>= 20,000` B warning, non-blocking) across configured global targets, enabled repo `AGENTS.md`, enabled Antigravity plugin always-on `rules/*.md`, and Orca bot resident rules (`SOUL.md`, `projects/*.md`, `.agents/rules/*.md` always-on).
    - **Codex merged**: `~/.codex/AGENTS.md + <repo>/AGENTS.md < 32,768` B per enabled repo.
    - **Antigravity resident**: `~/.gemini/config/AGENTS.md + all enabled plugin always-on rules/*.md + <repo>/AGENTS.md <= 48,000` B (or `global-baseline` when no repo is active).
    - **Read-only sampling & completeness (`complete`)**: Uses `VerifiedDir` / `O_NOFOLLOW` with `.antigravity-plugin/plugin.json` -> `plugin.json` manifest discovery, reads only `plugins.<dir>.enabled` from `~/.gemini/config/config.json`, inspects `> 4 MiB` rule files via bounded 8 KiB head peek to distinguish `trigger: manual` from resident rules, and marks `complete: false` (never clearing or mutating deduplication fingerprints) on any unreadable, symlinked, or malformed file.
    - **Bounded handoff snapshot & `budget-alert` state machine**: Atomically persists `<state_dir>/budgets/budget-<handoff_id>.json`, places a bounded `## Rule Byte-Budget Snapshot` (with `budget_artifact`) ahead of variable-length target lists and diffs so it stays well within the 26,200 B prompt truncation prefix, deduplicates standalone `budget-alert` dispatches by breach fingerprint with `frozen_unknown` calibration & dual-path cleanup protection, and prunes archived `diffs/`, `handoffs/`, and `budgets/` by true modification time (`mtime`, keeping the newest 20 while protecting active and just-committed artifacts).
  - **Lossless one-time legacy migration**: Safely recovers any legacy `global_state.json` / `pending/global.json` before splitting into per-host state.
  - **Standalone `run` loop & quiet-period debounce**: Resolves paths and `orca` CLI automatically, waits up to `600ms` for freshly written files (`mtime < 300ms`), applies `quiet_period_secs` (default `60`, range `0..=600`, bypassed by `--manual`, `--startup`, and legacy `"global"` migration) to defer burst edits into `quiet_period_deferred` without blocking standalone `budget-alert` or entering retry backoff, retries `state_lock_busy` out-of-lock, drains pending units with bounded backoff sleep (`<= 22s`, max 2 sleeps), coordinates manual batch breach coverage across steps, and returns exit code `75` (`EX_TEMPFAIL`) when deferred to `StartInterval = 120`.
  - **Atomic echo-free writeback (`record-writeback`)**: Allows external sync writers (such as `bot:curator`) to advance a tracked repo or per-host global baseline atomically under `StateLock` after verifying `--expected-sha256` against the on-disk regular UTF-8 leaf (zero business writes on mismatch/symlink/empty/untracked, `frozen_unknown` guard, two-phase `writebacks/<unit_id>.json` + `snapshots/<unit_id>.writeback.md` crash recovery, and `handoff_id`-bound pending cleanup).
  - **Hardened `launchd` management**: Renders `WatchPaths` (global targets & enabled repo `AGENTS.md` only; never `~/.orca/bots/*`) + `ThrottleInterval = 5` + `StartInterval = 120` + `RunAtLoad = true` + `AGENTS_SYNC_WATCH_HASH`.
- **`bin/`**: Compiled native binary output (gitignored).

## Configuration

Copy [`config.example.json`](config.example.json) to `~/.config/agents-sync/config.local.json` (`chmod 600`) and fill in your local repository paths.

- Before a local config file is adopted, missing `~/.config/agents-sync/config.local.json` defaults to the 5 standard global targets (`~/.agents/AGENTS.md`, `~/.gemini/config/AGENTS.md`, `~/.codex/AGENTS.md`, `~/.claude/CLAUDE.md`, `~/.config/opencode/AGENTS.md`).
- Once a local config file has been loaded during a real sync run, `<state_dir>/config_mode.json` records `adoptedLocalConfig: true`. Read-only `budget`, `launchd install --dry-run`, and `launchd status` never create `state_dir` or write `config_mode.json`.

## CLI Usage

```bash
# Pure read-only rule byte-budget check (never creates state_dir or mutates state)
agents-sync-probe budget
agents-sync-probe budget --json
agents-sync-probe budget --json --check   # exit 0 only when complete && 0 breaches (Warn stays 0)

# Run sync directly (one-shot drain with bounded lock/backoff retry)
agents-sync-probe run --startup --json
agents-sync-probe run --json
agents-sync-probe run --manual --json

# Record an authorized external writeback baseline atomically to suppress echo dispatches
agents-sync-probe record-writeback --target ~/.gemini/config/AGENTS.md --expected-sha256 <sha256> --json

# Manage macOS launchd LaunchAgent (zero idle resident memory)
agents-sync-probe launchd install --dry-run --json
agents-sync-probe launchd install
agents-sync-probe launchd status --json
agents-sync-probe launchd uninstall
```

## Build & Worktree Verification

Run from the repository root (or linked worktree; never run `make install-*` inside a worktree):

```bash
make check-agents-sync
make test-agents-sync
make build-agents-sync
```

## Post-Merge Cutover Order (Main Repo)

1. From the main repository, run `git pull --ff-only` and `make install-agents-sync` (followed by `make e2b-cleanup` if E2B cloud build was used).
2. Verify live host rule budgets with `agents-sync-probe budget --json --check` (`complete: true` and `ok: true`).
3. Update Curator project guidance (`~/.orca/bots/curator/projects/agents-sync.md` and `SOUL.md`) to trust inbound `## Rule Byte-Budget Snapshot` / `budget_artifact` and accept `kind: "budget_alert"`, then remove manual `wc -c` self-checks from global rules.
4. Refresh `launchd` if needed with `agents-sync-probe launchd install` and confirm `agents-sync-probe launchd status --json`.
