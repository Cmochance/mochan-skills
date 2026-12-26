# `agents-sync` — Zero-Resident Rules Sync (`launchd` + `bot:curator`)

Standalone Rust CLI (`agents-sync-probe`) driven on demand by macOS `launchd` (`WatchPaths` + `StartInterval = 120`, zero idle memory) or manual CLI invocation. Tracks each host's global agent rule file (`AGENTS.md` / `CLAUDE.md`) independently without blind byte-mirroring, and dispatches bounded unified diffs for both per-host global rule files and repository `AGENTS.md` files to `bot:curator` via headless `orca automations`.

## Supported Platforms

- **macOS (`darwin`)**: Full support including `launchd install | uninstall | status`, `O_NOFOLLOW` directory/owner guards, `flock` state lock, and process-group cleanup.
- **Linux (`linux`)**: Full support for `run`, `startup-sync`, `sync-now`, `manual-sync`, and read-only plist rendering/validation (`launchctl` activation is macOS-only).
- **Windows**: Compiles cleanly and returns `{"ok":false,"errorCode":"unsupported_platform","lastError":"agents-sync requires macOS or Linux"}`.

## Architecture

- **`rust/`**: Self-contained Rust 2024 crate (`agents-sync-probe`, MSRV `1.88`, zero external dependencies beyond `serde`, `serde_json`, and `libc`).
  - **Per-host global tracking (`globals/<id>.json`)**: Never writes back to any host's global rule file. Each configured target (`agents`, `gemini`, `codex`, `claude`, `opencode`, or deterministic order-independent `custom-<stem>-<sha8>`) maintains independent baselines, snapshots, and `frozen_unknown` isolation, dispatching contextualized diffs (`kind: "global_target"`) to `bot:curator`.
  - **Lossless one-time legacy migration**: Safely recovers any legacy `global_state.json` / `pending/global.json` (`SentReceipt`, `InFlight`, `Prepared`/`DefiniteFailed` drained as single `"global"` unit under original backoff before splitting, `frozen_unknown`/`intent` fail-closed block, snapshot SHA-256 verification).
  - **Standalone `run` loop**: Resolves paths and `orca` CLI automatically, waits up to `600ms` for freshly written files (`mtime < 300ms`), retries `state_lock_busy` out-of-lock, drains pending units with bounded backoff sleep (`<= 22s`, max 2 sleeps) and `45s` new-step cap without killing in-flight 15s `orca` calls, returning exit code `75` (`EX_TEMPFAIL`) when deferred to `StartInterval = 120`.
  - **Hardened `launchd` management**: Renders `WatchPaths` + `ThrottleInterval = 5` + `StartInterval = 120` + `RunAtLoad = true` + `AGENTS_SYNC_WATCH_HASH` with strict XML escaping, layered ancestor ownership checks (root/system ancestors `uid 0 || euid`, `$HOME` through target parent `euid`, zero `fchmod` on `~/Library`), unmanaged plist refusal, and symlink log refusal.
- **`bin/`**: Compiled native binary output (gitignored).

## Configuration

Copy [`config.example.json`](config.example.json) to `~/.config/agents-sync/config.local.json` (`chmod 600`) and fill in your local repository paths.

- Before a local config file is adopted, missing `~/.config/agents-sync/config.local.json` defaults to the 5 standard global targets (`~/.agents/AGENTS.md`, `~/.gemini/config/AGENTS.md`, `~/.codex/AGENTS.md`, `~/.claude/CLAUDE.md`, `~/.config/opencode/AGENTS.md`).
- Once a local config file has been loaded during a real sync run, `<state_dir>/config_mode.json` records `adoptedLocalConfig: true`. Read-only `launchd install --dry-run` and `launchd status` never create `state_dir` or write `config_mode.json`.

## CLI Usage

```bash
# Run sync directly (one-shot drain with bounded lock/backoff retry)
agents-sync-probe run --startup --json
agents-sync-probe run --json
agents-sync-probe run --manual --json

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

1. Disable the legacy Orca plugin (`orca plugin disable local.agents-sync`) and confirm no `agents-sync-probe` process is running.
2. From the main repository, run `git pull --ff-only` and `make install-agents-sync`.
3. Update `~/.orca/bots/curator/projects/agents-sync.md` for `kind: global_target` per-host evaluation before enabling automated dispatch.
4. Preview with `agents-sync-probe launchd install --dry-run --json`, then run a controlled `agents-sync-probe run --startup --json` to verify lossless migration of `global_state.json` to `globals/*.json`.
5. Install and enable with `agents-sync-probe launchd install`, verify `agents-sync-probe launchd status --json`, and finally uninstall the legacy plugin (`orca plugin uninstall local.agents-sync`).
