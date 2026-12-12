# `linear-issues` — Project-Scoped Open Linear Issues for Orca Desktop

An **Orca Desktop (`>= 1.4.300`)** local plugin that tracks the active Orca project's open Linear issues (`started`, `unstarted`, `backlog`, `triage`) in a right-sidebar panel and a right-aligned status bar summary, with inline Linear state updates and multi-workspace coding agent session launch.

## Architecture

Follows the three-part physical isolation convention in [`orca-plugins/README.md`](../README.md):

- `plugin/` — Pure Orca plugin root (`orca-plugin.json`, `src/worker.mjs`, `src/probe-runner.mjs`, `panel/index.html`, zero external runtime dependencies, CSP-compliant inline HTML/CSS/JS).
- `rust/` — Self-contained Rust 2024 crate (`linear-issues-probe`, MSRV `1.88`) handling Personal API Key discovery/validation, Linear GraphQL pagination, `orca linear` CLI fallback, workflow state fetching/updating with read-only recheck, branch↔issue matching, state grouping, and `0600` cross-process-locked partitioned disk caching.
- `bin/` — Compiled native binary (gitignored; never bundled inside `plugin/`).

## Key Features (`0.2.0`)

- **Light/Dark High-Contrast Theme**: Aligns with Orca's 22 injected `--orca-*` tokens while decoupling primary actions and progress bar fill to `--brand: #5e6ad2` + `#ffffff` for WCAG AA+ contrast in both themes.
- **Inline Linear Workflow State Updates**: Click the status dropdown on any issue card to switch its Linear workflow state (Mode B GraphQL `issueUpdate` / Mode A `orca linear status set`), with strict identity verification, exact UUID confirmation, immediate optimistic update, and asynchronous background resync.
- **Streamlined Overview & Auto Project Matching**: Automatically matches the focused Orca workspace's project (with optional `projectMappingsJson` override in plugin settings), displays inline `Total N` next to the project name, hides steady-state data source pills (`Offline Cache` shown when stale; active source shown in the monochrome key icon tooltip & API Key dialog), and embeds assignee/milestone filters inside the overview card.
- **3-Part Session Launcher & Aux Actions**: Each card provides `[Workspace Target: main / New Worktree / existing worktrees] + [12 Coding Agent Providers] + [Start]` on row 1, and `Linear ↗` / `Details` (left) + `Copy ID` / `Copy Branch` (right) on row 2.
- **Zero-Overlap Custom Dropdowns & Clamped Tooltips**: Replaces all native `<select>` controls with a single-instance accessible `#dd-portal` (`2px` flush gap, flip/clamp collision avoidance) and provides viewport-clamped hover tooltips across every button and dropdown trigger.

## Data Sources, API Key Discovery & Cache Isolation

1. **Mode B — Linear GraphQL API (preferred when a Personal API Key is available)**:
   - Supports up to 5 pages (`500+` issues) with `endCursor` pagination, milestones, parent/child subtask progress (`50+`), paginated team workflow states under a shared `21s` query budget, and `0600` flock-guarded disk cache partitioned by `{sourceKind}:{authFingerprint}:{orgId}:{projectId}`.
   - **Key resolution order**:
     1. Plugin-specific Personal API Key saved in Orca OS keyring via the top-right key icon button (`secrets.protection.status === "os-keyring"`).
     2. Local `linear-index` `config.local.json` (`api_key_path`), auto-discovered when `useLinearIdxKey` is enabled.
     3. `~/.config/linear/api_key`.
   - Any GraphQL HTTP 200 top-level `errors` or mid-pagination failure aborts the round without overwriting complete cached snapshots and automatically falls back to Mode A in the same cycle.
2. **Mode A — Host `orca linear` CLI (zero-config fallback)**:
   - Uses Orca's existing Linear connection when no Personal API Key is configured or when GraphQL fails.
   - **Zero cross-session disk cache**: CLI results live only in the worker's in-memory session cache (cleared on project switch, mapping/key change, state update, or TTL expiry) and are never written to or read from `PersistedCacheV1`.
   - **50-project catalog cap protection**: `orca linear project list` runs with `--limit 50` (never `--cursor`); when truncated, performs a targeted `--query` lookup.

## Build & Local Verification

Run from the repository (or worktree) root:

```bash
make check-linear-issues
make test-linear-issues
make build-linear-issues
codesign --verify --verbose=2 ./orca-plugins/linear-issues/bin/linear-issues-probe
./orca-plugins/linear-issues/bin/linear-issues-probe doctor --json
/Applications/Orca.app/Contents/Resources/bin/orca plugin validate ./orca-plugins/linear-issues/plugin --json
```

## Installation (Main Repository Only)

After merging to `main`, run from the main repository root:

```bash
make install-linear-issues
orca plugin install "$(pwd)/orca-plugins/linear-issues/plugin"
```

## Target Acceptance Checklist (Orca Desktop GUI)

1. Install `orca-plugins/linear-issues/plugin` and approve the 7 declared capabilities.
2. Focus a Git worktree whose repo matches a Linear project; confirm high-contrast Light/Dark primary buttons, semantic state dots (green/yellow/gray), inline `Total N`, and `Offline Cache`-only badge behavior.
3. Click the status dropdown on an issue card to change its Linear state and confirm immediate card update and background list sync.
4. Select `main`, `New Worktree`, or an existing worktree plus a coding agent provider and click **Start** to verify multi-workspace session launch.
5. Open the top-right key icon dialog to inspect the active data source, test, save, or clear a Personal API Key.
