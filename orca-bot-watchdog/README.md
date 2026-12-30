# `orca-bot-watchdog` — Zero-Resident Native Rust Watchdog for Orca Bots

Standalone Rust CLI (`orca-bot-watchdog`) driven on demand by macOS `launchd` (`StartInterval = 60`, no `KeepAlive`, `0 MB` idle resident memory). Automatically discovers open Orca specialized bot sessions without manual registration, stays completely silent with zero LLM token consumption during healthy work or idle periods, and escalates once per `(chat_id, turn_at_ms, incident_kind)` to the originating main session when a bot drops, waits for human input, deadlocks at 0% CPU, or spins at high CPU with zero output.

## Key Capabilities

- **3-Stage Throttling Funnel**:
  1. **Stage 1 (`stat`-only idle short-circuit)**: When warmed up with no tracked turns, no in-flight deliveries, and unchanged Orca SQLite file stamps, exits immediately with zero `orca` CLI spawns and zero state writes.
  2. **Stage 2 (Incremental discovery + `--all` close reconciliation)**: Queries only active/updated bots via `orca agent list` and `orca bot chats`, reconciles disappeared sessions via `orca bot chats --all` so closed sessions cleanly return to Stage 1 idle, and falls back to full reconciliation on cold start, unknown DB mutation, or every `10` ticks.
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
