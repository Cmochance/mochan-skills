# `agents-sync` — Orca Desktop Resident Rules Sync Plugin

Local Orca Desktop (`>= 1.4.305`) `trusted-worker` plugin that mirrors global agent rule files (`AGENTS.md` / `CLAUDE.md`) as real files via atomic filesystem swaps and dispatches bounded unified diffs for global and repository `AGENTS.md` files to `bot:curator` — completely decoupled from any specific Agent CLI.

## Supported Platforms

- **macOS (`darwin`)** and **Linux (`linux`)**: Full support (real-file `linkat` / `RENAME_SWAP` / `RENAME_EXCHANGE` mirroring, `O_NOFOLLOW` verification, `flock` state lock, and process-group cleanup).
- **Windows**: Compiles cleanly and returns `{"ok":false,"errorCode":"unsupported_platform","lastError":"agents-sync requires macOS or Linux"}`.

## Architecture

- **`plugin/`**: Pure Node ESM Orca `trusted-worker` (`orca-plugin.json`, `src/probe-runner.mjs`, `src/worker.mjs`) — requests only `settings:own` capability, hides the status bar item while healthy, and wakes `agents-sync-probe` via debounced parent-directory watchers.
- **`rust/`**: Self-contained Rust 2024 crate (`agents-sync-probe`, MSRV `1.88`, zero external dependencies beyond `serde`, `serde_json`, and `libc`) implementing `O_NOFOLLOW` directory traversal, crash-resumable `MirrorIntent` mirroring, three-version snapshot tracking, decoupled `frozen_unknown` / `local_desired` state, bounded Myers unified diff (`<= 2.25 MiB`), advisory `flock`, and fair round-robin headless `orca automations` one-shot delivery (temporary disabled automation create -> write-ahead `<state_dir>/automation_cleanup/` protection marker -> `automations run` -> exact `runId` `dispatched + chatSessionId` confirmation -> `automations remove`, preserving forensic run history on any ambiguous/interrupted outcome).
- **`bin/`**: Compiled native binary output (gitignored; never placed inside `plugin/`).

## Configuration

Copy [`config.example.json`](config.example.json) to `~/.config/agents-sync/config.local.json` (`chmod 600`) and fill in your local repository paths.

- Before a local config file is adopted, missing `~/.config/agents-sync/config.local.json` defaults to mirroring the 5 global targets (`~/.agents/AGENTS.md`, `~/.gemini/config/AGENTS.md`, `~/.codex/AGENTS.md`, `~/.claude/CLAUDE.md`, `~/.config/opencode/AGENTS.md`).
- Once a local config file has been loaded, `<state_dir>/config_mode.json` records `adoptedLocalConfig: true`. If the local config file is later deleted or corrupted, the plugin enters `config_invalid` (stops all writes/dispatches) and watches only the config parent directory for recovery.

## Restoring Backed-Up Originals

Before any heterogeneous non-empty file is overwritten or on a concurrent swap race, the original bytes and mode metadata are written (`0o600`) under:

```text
<state_dir>/backups/<timestamp>-<seq>-<unit>-<sha12>.md
<state_dir>/backups/<timestamp>-<seq>-<unit>-<sha12>.meta.json
```

Restore an original file with permissions preserved:

```bash
cp -p "<state_dir>/backups/<stem>.md" "/path/to/target/AGENTS.md"
```

## Build & Worktree Verification

Run from the repository root (or linked worktree; never run `make install-*` inside a worktree):

```bash
make E2B_FLAGS=--force-local check-agents-sync
make E2B_FLAGS=--force-local test-agents-sync
make E2B_FLAGS=--force-local build-agents-sync
/Applications/Orca.app/Contents/Resources/bin/orca plugin validate ./orca-plugins/agents-sync/plugin --json
node --test tests/orca-agents-sync-worker.test.mjs tests/orca-plugins-check.test.mjs
```

## Controlled Cutover & Rollback (Post-Merge Main Repo)

1. **Install** from the main repository: `make E2B_FLAGS=--force-local install-agents-sync`.
2. **Backup** all existing global rules, repository `AGENTS.md`, `.devin/` snapshots, and legacy hook plugins into a `0o700` backup directory.
3. **Prepare** `~/.config/agents-sync/config.local.json` (`0o600`) and disable legacy triggers (`.devin/hooks.v1.json` -> `.devin/hooks.v1.json.disabled`).
4. **Zero-dispatch baseline import**: run `~/.local/bin/agents-sync-probe startup-sync` with `"maxDispatchesPerRun": 0`, verify `ok == true`, `failedCount == 0`, `dispatchedCount == 0`, every enrolled repository returns `migratedFromLegacy == true`, and each imported `snapshots/repo-<id>.delivered.md` matches `.devin/agents-sync/state/AGENTS.last.md` byte-for-byte.
5. **Inspect & install** the Orca plugin (`orca plugin inspect ./orca-plugins/agents-sync/plugin --json` -> approve fingerprint -> enable `local.agents-sync`).
6. **Rollback (if needed)**: disable `local.agents-sync`, wait for zero running probes, run `sync-now` with `"maxDispatchesPerRun": 0` to commit any `SentReceipt`, check `repos/<id>.json` for `frozen_unknown` before restoring each `delivered.md` back to `.devin/agents-sync/state/AGENTS.last.md`, and re-enable legacy hooks only for verified repositories.
7. **Decommission**: after cutover verification succeeds, remove legacy `.devin` hook files by exact filenames and clean empty directories with `rmdir`.
