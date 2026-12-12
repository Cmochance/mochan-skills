# `linear-issues` — Project-Scoped Open Linear Issues for Orca Desktop

An **Orca Desktop (`>= 1.4.300`)** local plugin that tracks the active Orca project's open Linear issues (`started`, `unstarted`, `backlog`, `triage`) in a right-sidebar panel and a right-aligned status bar summary, with one-click worktree and coding-agent actions.

## Architecture

Follows the three-part physical isolation convention in [`orca-plugins/README.md`](../README.md):

- `plugin/` — Pure Orca plugin root (`orca-plugin.json`, `src/worker.mjs`, `panel/index.html`, zero external runtime dependencies, CSP-compliant inline HTML/CSS/JS).
- `rust/` — Self-contained Rust 2024 crate (`linear-issues-probe`, MSRV `1.88`) handling Personal API Key discovery/validation, Linear GraphQL pagination, `orca linear` CLI fallback, branch↔issue matching, state grouping, and `0600` partitioned disk caching.
- `bin/` — Compiled native binary (gitignored; never bundled inside `plugin/`).

## Data Sources, API Key Discovery & Cache Isolation

1. **Mode B — Linear GraphQL API (preferred when a Personal API Key is available)**:
   - Supports up to 5 pages (`500+` issues) with `endCursor` pagination, milestones, parent/child subtask progress (`50+`), and `0600` disk cache partitioned by `{sourceKind}:{authFingerprint}:{orgId}:{projectId}`.
   - **Key resolution order**:
     1. Plugin-specific Personal API Key saved in Orca OS keyring via the **🔑 API Key** button (`secrets.protection.status === "os-keyring"`).
     2. Local `linear-index` `config.local.json` (`api_key_path`), auto-discovered when `useLinearIdxKey` is enabled.
     3. `~/.config/linear/api_key`.
   - Any GraphQL HTTP 200 top-level `errors` or mid-pagination failure aborts the round without overwriting complete cached snapshots and automatically falls back to Mode A in the same cycle.
2. **Mode A — Host `orca linear` CLI (zero-config fallback)**:
   - Uses Orca's existing Linear connection when no Personal API Key is configured or when GraphQL fails.
   - **Zero cross-session disk cache**: CLI results live only in the worker's in-memory session cache (cleared on project switch, binding change, key save/clear, or TTL expiry) and are never written to or read from `PersistedCacheV1`.
   - **50-project catalog cap protection**: `orca linear project list` runs with `--limit 50` (never `--cursor`); when truncated, performs a targeted `--query` lookup and preserves existing explicit bindings as `catalog_truncated` rather than misreporting `binding_invalid`.

## Build & Local Verification

Run from the repository (or worktree) root:

```bash
make check-linear-issues
make test-linear-issues
make build-linear-issues
/Applications/Orca.app/Contents/Resources/bin/orca plugin validate ./orca-plugins/linear-issues/plugin --json
./orca-plugins/linear-issues/bin/linear-issues-probe doctor --json
```

## Installation (Main Repository Only)

After merging to `main`, run from the main repository root:

```bash
make install-linear-issues
orca plugin install "$(pwd)/orca-plugins/linear-issues/plugin"
```

## Target Acceptance Checklist (Orca Desktop GUI)

1. Install `orca-plugins/linear-issues/plugin` and approve the 7 declared capabilities.
2. Focus a Git worktree whose repo matches a Linear project; confirm the right status bar shows `Linear: <started>/<total>` and the right sidebar **Linear Issues** panel renders grouped open issues.
3. Verify switching between worktrees updates the current-workspace highlight; click **Launch Agent** on the current issue and **Open Worktree** / **New Worktree + Agent** on other issues.
4. Open **🔑 API Key**, test and save/clear a Personal API Key, and verify smooth fallback between GraphQL (`graphql_secret` / `graphql_linear_idx`) and `orca_cli`.
