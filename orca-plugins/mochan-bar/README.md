# Mochan Bar (`orca-plugins/mochan-bar`)

Unified Orca Desktop trusted-worker plugin (`local.mochan-bar`, v0.2.0) combining
four status-bar, right-sidebar & runtime capabilities into a single Node worker process:

1. **Quota Bar** (`orca-plugins/quota-bar/rust/` → `quota-bar-probe`):
   - Left status bar (4 items): Antigravity, Codex, OpenCode (30d), E2B credits (Kiro collector remains dormant and unmounted in `quota-bar-probe`).
   - Right status bar (1 item): focused local session telemetry.
   - Native macOS details popover (`NSPanel`), display-sleep E2B protection, adaptive E2B TTL (`30m` idle / `2m` active), and `e2b-build-signal` refresh coalescing.
2. **Linear Issues** (`orca-plugins/linear-issues/rust/` → `linear-issues-probe`):
   - Right status bar (1 item): active project open issue count (`project-summary`).
   - Right sidebar panel (`project-issues`): project-scoped open issues, inline state/field mutations, issue creation, Add to Chat, and worktree/agent launch.
3. **Workflow Relay** (`orca-plugins/workflow-relay/` + `orca-plugins/host-bridge/rust/` → `workflow-relay-probe`):
   - Right status bar (1 item): active workflow relay stage badge (`workflow-relay`).
   - Right sidebar panel (`workflow-relay`, `whenHidden: "close"`): vertical real-time flowchart of multi-bot relay hops & main-session decision gates with `<Bot/主会话> · <流程名>` headers, four-color dots with active spinning ring, bounded `Code / Docs / Tmp · +x · -x` diff stats, unified bottom-pinned full-round conclusion scroll boxes, live tool pills & tail stream with `3s` visibility lease renewal (zero WAL watchers when hidden), segmented history recovery, and one-click session jump.
4. **Headless Host Bridge** (`orca-plugins/host-bridge/rust/` → `host-bridge-probe`):
   - Authenticated `0600` local Unix socket daemon with no sidebar panel and no status bar badge.
   - Least-privilege defaults (`bridgeEnabled: false`, `bridgeAllowMutatingRpc: false`) until explicitly configured.

## Build & Install (from repository main checkout)

```bash
make install-mochan-bar
orca plugin inspect "$(pwd)/orca-plugins/mochan-bar/plugin" --json
orca plugin install "$(pwd)/orca-plugins/mochan-bar/plugin" --json
```

> **Font hint (macOS / Orca Desktop)**: Set `Settings -> Appearance -> IDE font` to `Geist, QuotaBarIcons (local.mochan-bar)`.

## Backend Crate & Panel Source Locations

- [`../quota-bar/`](../quota-bar/) (`quota-bar-probe`)
- [`../linear-issues/`](../linear-issues/) (`linear-issues-probe`)
- [`../host-bridge/`](../host-bridge/) (`host-bridge-probe`, `workflow-relay-probe`)
- [`../workflow-relay/`](../workflow-relay/) (`workflow-relay` right-sidebar panel sources & build script)
