# `linear-issues` — Project-Scoped Open Linear Issues for Orca Desktop

An **Orca Desktop (`>= 1.4.300`)** local plugin that tracks the active Orca project's open Linear issues (`started`, `unstarted`, `backlog`, `triage`) in a right-sidebar panel and a right-aligned status bar summary, with inline editing, quick issue creation and a multi-workspace session launcher.

![Redacted view of the Linear Issues sidebar](assets/panel-preview.png)

*Redacted preview of the earlier panel. The controls below describe version 0.3.2.*

## Architecture

Follows the three-part physical isolation convention in [`orca-plugins/README.md`](../README.md):

- `../mochan-bar/plugin/` — Unified Mochan Bar plugin root (`orca-plugin.json`, `src/linear-worker.mjs`, `src/linear-probe-runner.mjs`, `src/linear-mutations.mjs`, `panel/linear-issues/index.html`, zero external runtime dependencies, CSP-compliant inline HTML/CSS/JS).
- `rust/` — Self-contained Rust 2024 crate (`linear-issues-probe`, MSRV `1.88`) handling Personal API Key discovery/validation, Linear GraphQL pagination, `orca linear` CLI fallback, workflow state fetching/updating with read-only recheck, branch↔issue matching, state grouping, and `0600` cross-process-locked partitioned disk caching.
- `bin/` — Compiled native binary (gitignored; never bundled inside `../mochan-bar/plugin/`).

## Key Features (`0.3.2`)

- **Create Issue**: Select **+** on the right of the overview (or **+ Create Issue** on an unmapped project with a verified team). Choose a team and optional project, status, priority, assignee, milestone, labels, parent and due date. Enter a title, Markdown body (up to 32 KiB) and optional HTTP(S) links, one per line. Submit once with **⌘ Enter** or **Ctrl Enter**. Files (up to five, 20 MiB each) and links attach only after the issue is confirmed. If creation is unconfirmed, check Linear before starting a new draft. A failed attachment does not undo creation.
- **Edit in place & Add to Chat**: Click a card’s status, priority, assignee or milestone. Use **Unassigned** or **No milestone** to clear a field. **Description** expands escaped, locally cached text without fetching an issue; over 4 MiB, open the issue in Linear. **Add to Chat** inserts the authoritative issue identifier (`<ID> `) directly into the active local Orca Native Chat or local terminal input without pressing Enter or touching the clipboard (with strict target-identity verification and pill-preserving guards).
- **Light/Dark High-Contrast Theme**: Aligns with Orca's 22 injected `--orca-*` tokens while decoupling primary actions and progress bar fill to `--brand: #5e6ad2` + `#ffffff` for WCAG AA+ contrast in both themes.
- **Inline Linear Workflow State Updates**: Click the status dropdown on any issue card to switch its Linear workflow state (Mode B GraphQL `issueUpdate` / Mode A `orca linear status set`), with strict identity verification, exact UUID confirmation, immediate optimistic update, and asynchronous background resync.
- **Streamlined Overview & Auto Project Matching**: Automatically matches the focused Orca workspace's project (with optional `projectMappingsJson` override in plugin settings), displays inline `Total N` next to the project name, hides steady-state data source pills (`Offline Cache` shown when stale; active source shown in the monochrome key icon tooltip & API Key dialog), and embeds assignee/milestone filters inside the overview card.
- **3-Part Session Launcher & Equal-Width Aux Row**: Each card provides `[Workspace Target: main / New Worktree / existing worktrees] + [12 Coding Agent Providers] + [Start]` on row 1, and three strictly equal-width single-row actions (`Open in Linear` | `Description` | `Add to Chat`, automatically compacting via `@container (max-width: 300px)` to `Linear` | `Description` | `Chat`) on row 2.
- **Zero-Overlap Custom Dropdowns & Clamped Tooltips**: Replaces all native `<select>` controls with a single-instance accessible `#dd-portal` (`2px` flush gap, flip/clamp collision avoidance) and provides viewport-clamped hover tooltips across every button and dropdown trigger.

## Data Sources, API Key Discovery & Cache Isolation

1. **Mode B — Linear GraphQL API (preferred when a Personal API Key is available)**:
   - A matching key fingerprint unlocks the local snapshot (8 MiB disk budget). Open issues use the configured refresh interval; team metadata has a separate 10-minute clock. Expired snapshots are read-only while revalidating. Relevant team options are sent inline; larger replies are paged or fetched in UTF-8 chunks.
   - Selected local files are copied into a private temporary directory. Upload uses the verified bytes, a signed HTTPS destination and no redirects. No local attachment path or key is sent to the panel.
   - Supports up to 5 pages (`500+` issues) with `endCursor` pagination, milestones, parent/child subtask progress (`50+`), paginated team workflow states under a shared `21s` query budget, and `0600` flock-guarded disk cache partitioned by `{sourceKind}:{authFingerprint}:{orgId}:{projectId}`.
   - **Key resolution order**:
     1. Plugin-specific Personal API Key saved in Orca OS keyring via the top-right key icon button (`secrets.protection.status === "os-keyring"`).
     2. Local `linear-index` `config.local.json` (`api_key_path`), auto-discovered when `useLinearIdxKey` is enabled.
     3. `~/.config/linear/api_key`.
   - Any GraphQL HTTP 200 top-level `errors` or mid-pagination failure aborts the round without overwriting complete cached snapshots and automatically falls back to Mode A in the same cycle.
2. **Mode A — Host `orca linear` CLI (zero-config fallback)**:
   - Uses Orca's existing Linear connection when no Personal API Key is configured or when GraphQL fails.
   - **Zero cross-session disk cache**: CLI results live only in the worker's in-memory session cache (cleared on project switch or mapping/key change, refreshed on expiry) and are never written to or read from `PersistedCacheV1`.
   - **Mode A limits**: Status, priority, assignee, creation and external links use the selected workspace. Milestones and local file upload require a Personal API Key. Unverifiable team or project ownership blocks creation.
   - **50-project catalog cap protection**: `orca linear project list` runs with `--limit 50` (never `--cursor`); when truncated, performs a targeted `--query` lookup.

## Build & Local Verification

Run from the repository (or worktree) root:

```bash
# Edit panel-src/, not the generated mochan-bar/plugin/panel/linear-issues/index.html.
node orca-plugins/linear-issues/scripts/build-panel.mjs --write
node orca-plugins/linear-issues/scripts/build-panel.mjs --check
make check-linear-issues test-linear-issues build-linear-issues E2B_FLAGS=--force-local
node --test tests/orca-linear-issues-{worker,panel}.test.mjs
codesign --verify --verbose=2 ./orca-plugins/linear-issues/bin/linear-issues-probe
./orca-plugins/linear-issues/bin/linear-issues-probe doctor --json
/Applications/Orca.app/Contents/Resources/bin/orca plugin validate ./orca-plugins/mochan-bar/plugin --json
```

## Installation (Main Repository Only)

Never install from a linked worktree. After merging to `main`, run from the main repository root and review the unified `mochan-bar` plugin approval fingerprint:

```bash
make install-mochan-bar E2B_FLAGS=--force-local
orca plugin inspect "$(pwd)/orca-plugins/mochan-bar/plugin" --json
orca plugin install "$(pwd)/orca-plugins/mochan-bar/plugin"
```

## Target Acceptance Checklist (Orca Desktop GUI)

1. Install `orca-plugins/mochan-bar/plugin` and approve the 7 declared capabilities.
2. Focus a Git worktree whose repo matches a Linear project; confirm high-contrast Light/Dark primary buttons, semantic state dots (green/yellow/gray), inline `Total N`, and `Offline Cache`-only badge behavior.
3. Click the status dropdown on an issue card to change its Linear state and confirm immediate card update and background list sync.
4. Select `main`, `New Worktree`, or an existing worktree plus a coding agent provider and click **Start** to verify multi-workspace session launch.
5. Open the top-right key icon dialog to inspect the active data source, test, save, or clear a Personal API Key.
