# `orca-bot-watchdog` — Zero-Resident Orca Bot Watchdog & Lock-Free Relay CLI

Dual-binary Rust crate under `orca-bot-watchdog/rust/` shipping:

1. **`orca-bot-watchdog`** — Zero-resident macOS `launchd` watchdog (`StartInterval = 60`, no `KeepAlive`, `0 MB` idle resident memory) that monitors both standard Orca bot sessions and active `orca-bot-relay` chains without consuming LLM tokens during healthy work or idle ticks.
2. **`orca-bot-relay`** — Lock-free cross-bot relay CLI that passes handoffs between specialized Orca bots via `orca automations` (for new side chats) and `orca agent send` (for existing open non-Home side chats), avoiding Orca `open_bot_requests` lock contention while recording durable, hop-fenced chain state for read-only watchdog correlation.

## `orca-bot-watchdog` Capabilities

- **3-Stage Throttling Funnel**:
  1. **Stage 1 (`stat`-only idle short-circuit)**: When warmed up with no tracked turns, no in-flight deliveries, no pending settled-turn checks, no live relays, and unchanged Orca SQLite + relay file stamps, exits immediately with zero `orca` CLI spawns and zero state writes.
  2. **Stage 2 (Read-only `open_bot_requests` + relay correlation, chunked sweeps & unified `--all` reconciliation)**: Reads `orchestration.db` via isolated `-init /dev/null -readonly` `sqlite3` keyset pagination and reads `~/.local/state/orca-bot-relay` (`--relay-state-dir`) strictly read-only (`0700` dir / `0600` file checks, zero lock creation, zero `fchmod`). Suppresses false alerts after a relay hands off to the next bot, tracks queued vs. actually picked-up relay hops (`relay_pickup_unconfirmed` after `relay_pickup_idle_secs` / `relay_pickup_max_secs`), detects `turn_failed` and `settled_without_reply` (after `settled_unanswered_secs`, default `120`), and isolates corrupt relay state so unrelated standard bot sessions continue normally.
  3. **Stage 3 (Native OS process-tree & exclusive writable FD heartbeat)**: Uses `libproc` / `KERN_PROCARGS2` / `mach_timebase_info` / `FWRITE` vnode FDs on macOS (and `/proc` + octal `fdinfo` flags on Linux) for 1:1 `ORCA_AGENT_SESSION_ID` attribution, cross-session `(dev, ino)` exclusive writable log deduplication, dedicated `-worktree/` shallow `mtime`, and read-only build-lock detection.
- **Read-Only Alerting & Strict Masking**: Never sends signals to business processes. Unknown executables always mask to static `"unknown_bin"`. Frozen alert payloads persist before dispatch with deterministic `--retry-request` UUIDs for crash-safe single delivery.
- **Watchdog Exit Codes**: `0` ok/skipped · `2` invalid CLI/config · `3` unsafe/corrupt state or persistence failure (fail-closed) · `4` blocking `doctor` / `launchd` failure (including unhealthy `relay_state` or active multi-relay chat conflicts).

## `orca-bot-relay` Architecture & Subcommands

- **Dual-Channel Lock-Free Dispatch**:
  - **New side chat (`--chat new` or `--chat auto` first hop)**: Creates a one-shot Orca automation (`--bot <to_bot> --prompt` + compact `[orca-bot-relay relay_id=... inst=... hop=...]` header), triggers it, polls `automations runs` for `chatSessionId` (handling both `dispatched` and direct `completed`), and removes the temporary automation (with crash-safe `automation_cleanup/` marker reconciliation).
  - **Existing side chat (`--chat <UUID>` or `--chat auto` reuse)**: Verifies the target chat is neither closed, Home (`home == true`), nor occupied by another active relay (serialized via `target_locks/<uuid>.lock`), captures the pre-send `(baseline_turn_at_ms, baseline_turn_state)`, and delivers via `orca agent send` with server-issued `--retry-request` receipt replay on ambiguous retries. Never downgrades to locked `orchestration send`.
- **Crash-Safe WAL, Hop Fencing & Privacy**:
  - Pre-writes `PendingRelayOp` before external send; retries replay safely via server-issued `--retry-request` without double-sending, and `complete` / `pause` refuse to overwrite an unresolved pending op.
  - Downstream bots must pass `--expected-hop` and `--expected-inst` (plus ambient or explicit `--from-chat`) so stale late hops are rejected (`stale_hop_conflict`).
  - State directory must live strictly under `$HOME` (`~/.local/state/orca-bot-relay`, override via `--state-dir` or `ORCA_BOT_RELAY_STATE_DIR`) with `0700` dirs, `0600` JSON files, and stable per-relay/per-target `.lock` files. Message `--body` text (up to `256 KiB`; note Linux 4 KiB-page kernels cap a single argv string `MAX_ARG_STRLEN` at ~`128 KiB` including the relay envelope header and trailing NUL byte, rolling back WAL cleanly on `SpawnFailed`) is never persisted to state files or echoed in CLI errors.
- **Relay Exit Codes**: `0` ok · `2` invalid arguments / target guard violation (`target_chat_is_home`, `target_chat_closed`, `root_session_is_bot`, etc.) · `3` unsafe/corrupt state or persistence failure · `4` unresolved pending op, stale hop conflict, or delivery failure · `75` lock contention / temporary retryable error.

## Configuration

Copy [`config.example.json`](config.example.json) to `~/.config/orca-bot-watchdog/config.local.json` (`chmod 600`) to override watchdog defaults (including optional `relay_pickup_idle_secs`, default `180`, and `relay_pickup_max_secs`, default `900`).

## CLI Usage

```bash
# Watchdog single tick (read-only dry-run or live)
orca-bot-watchdog run --dry-run --json
orca-bot-watchdog run --json
orca-bot-watchdog run --force-poll --json

# Inspect watchdog + relay state health
orca-bot-watchdog status --json
orca-bot-watchdog doctor --json

# Manage macOS LaunchAgent (StartInterval = 60, zero idle memory)
orca-bot-watchdog launchd install --dry-run --json
orca-bot-watchdog launchd install
orca-bot-watchdog launchd status --json
orca-bot-watchdog launchd uninstall

# Lock-free cross-bot relay lifecycle
orca-bot-relay dispatch --dry-run --relay-id issue-1 --issue CHX-217 \
  --root-session <root-uuid> --to-bot developer --subject 'Handoff r1' --body-file ./handoff.md --json
orca-bot-relay status --json
orca-bot-relay pause --relay-id issue-1 --expected-hop 1 --expected-inst <inst> --reason 'Needs input' --body 'Waiting for confirmation' --json
orca-bot-relay complete --relay-id issue-1 --expected-hop 2 --expected-inst <inst> --body 'Done' --json
orca-bot-relay resolve-pending --relay-id issue-1 --outcome not-delivered --json
orca-bot-relay clear --relay-id issue-1 --purge --json
orca-bot-relay gc --json
```

## Build & Verification

Run from the repository root or linked worktree (pass `E2B_FLAGS=--force-local` for 100% local builds; **never** run `make install-*` inside a linked git worktree; isolate test state dirs under `$HOME/.cache/` rather than `/tmp`):

```bash
make check-orca-bot-watchdog
make test-orca-bot-watchdog
make build-orca-bot-watchdog
make e2b-cleanup

# Native macOS libproc & flock/O_NOFOLLOW verification
make check-orca-bot-watchdog E2B_FLAGS=--force-local
make test-orca-bot-watchdog E2B_FLAGS=--force-local
```
