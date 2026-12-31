# `orca-bot-watchdog` — Zero-Resident Native Rust Watchdog for Orca Bots

Standalone Rust CLI (`orca-bot-watchdog`) driven on demand by macOS `launchd` (`StartInterval = 60`, no `KeepAlive`, `0 MB` idle resident memory). Automatically discovers open and recently settled Orca specialized bot sessions without manual registration, stays completely silent with zero LLM token consumption during healthy work or idle periods, and escalates once per `(chat_id, turn_at_ms, incident_kind)` to the originating main session when a bot drops, waits for human input, deadlocks at 0% CPU, spins at high CPU with zero output, fails a turn (`turn_failed`), or finishes a turn without replying to an open handoff (`settled_without_reply`).

## Key Capabilities

- **3-Stage Throttling Funnel**:
  1. **Stage 1 (`stat`-only idle short-circuit)**: When warmed up with no tracked turns, no in-flight deliveries, no pending settled-turn checks, and unchanged Orca SQLite file stamps, exits immediately with zero `orca` CLI spawns and zero state writes.
  2. **Stage 2 (Read-only `open_bot_requests` correlation, chunked sweeps & unified `--all` reconciliation)**: Reads `orchestration.db` via isolated `-init /dev/null -readonly` `sqlite3` keyset pagination to suppress unrelated DB-change scan storms, detects `turn_failed` and `settled_without_reply` (after `settled_unanswered_secs`, default `120`) uniformly across default and `--all` bot chats with crash-safe replay and active-condition GC immunity, and paces periodic background sweeps in tail chunks (`max_bots_per_scheduled_sweep`, default `4`).
  3. **Stage 3 (Native OS process-tree & exclusive writable FD heartbeat)**: Uses `libproc` / `KERN_PROCARGS2` / `mach_timebase_info` / `FWRITE` vnode FDs on macOS (and `/proc` + octal `fdinfo` flags on Linux) for 1:1 `ORCA_AGENT_SESSION_ID` attribution, cross-session `(dev, ino)` exclusive writable log deduplication, dedicated `-worktree/` shallow `mtime`, and read-only build-lock detection.
- **Read-Only Alerting & Strict Masking**: Never sends signals to business processes. Unknown executables always mask to static `"unknown_bin"`. Frozen alert payloads persist before dispatch with deterministic `--retry-request` UUIDs for crash-safe single delivery.
- **Exit Codes**: `0` ok/skipped · `2` invalid CLI/config · `3` unsafe/corrupt state or persistence failure (fail-closed) · `4` blocking `doctor` / `launchd` failure.

## Configuration

Copy [`config.example.json`](config.example.json) to `~/.config/orca-bot-watchdog/config.local.json` (`chmod 600`) to override defaults.

## CLI Usage

```bash
# Single tick (read-only dry-run or live)
orca-bot-watchdog run --dry-run --json
orca-bot-watchdog run --json
orca-bot-watchdog run --force-poll --json

# Inspect watchdog state & environment health
orca-bot-watchdog status --json
orca-bot-watchdog doctor --json

# Manage macOS LaunchAgent (StartInterval = 60, zero idle memory)
orca-bot-watchdog launchd install --dry-run --json
orca-bot-watchdog launchd install
orca-bot-watchdog launchd status --json
orca-bot-watchdog launchd uninstall
```

## Build & Verification

Run from the repository root or linked worktree (pass `E2B_FLAGS=--force-local` for 100% local builds; **never** run `make install-*` inside a linked git worktree):

```bash
make check-orca-bot-watchdog
make test-orca-bot-watchdog
make build-orca-bot-watchdog
make e2b-cleanup

# Native macOS libproc verification
make check-orca-bot-watchdog E2B_FLAGS=--force-local
make test-orca-bot-watchdog E2B_FLAGS=--force-local
```
