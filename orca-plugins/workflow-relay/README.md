# Workflow Relay (`orca-plugins/workflow-relay`)

Right-sidebar flowchart panel source and single-file HTML generator bundled into
the unified [`mochan-bar`](../mochan-bar/README.md) Orca Desktop plugin (`0.2.0+`).

## Architecture

- **Panel source (`panel-src/`)**: zero-dependency HTML/CSS/JS compiled by
  `scripts/build-panel.mjs` into
  `../mochan-bar/plugin/panel/workflow-relay/index.html` (`< 700` lines, strict CSP,
  zero `<select>` / `<a href>`).
- **Read-only Rust probe**: `workflow-relay-probe`, compiled alongside
  `host-bridge-probe` inside [`../host-bridge/rust/`](../host-bridge/rust/) and
  symlinked into `~/.local/bin/workflow-relay-probe` by `make install-mochan-bar`.
- **Zero main-session token overhead & zero `subscriberCount` interference**:
  combines `orca-bot-relay` segmented persistent history (`~/.local/state/orca-bot-relay/history/`),
  `orchestration.db`, `watchdog_state.json`, and `agent-session-domain.db-wal`
  event-driven tail streaming via `agentSession.history` (with single-transaction
  read-only SQLite fallback and same-epoch reverse backfill). Displays `<Bot/主会话> · <流程名>`
  compact headers, four-color checkpoint dots with an active spinning ring, bounded
  `Code / Docs / Tmp · +x · -x` diff stats, and a unified `max-height: 240px`
  bottom-pinned chronological conclusion scroll box. Hidden panels revoke all tail
  watchers and abort in-flight tail probes immediately.

## Build & Verify

```bash
node orca-plugins/workflow-relay/scripts/build-panel.mjs --write
node orca-plugins/workflow-relay/scripts/build-panel.mjs --check
```
