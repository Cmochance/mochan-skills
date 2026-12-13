# `quota-bar` — Orca Desktop Multi-Provider Quota Status Bar Plugin

Compact left-aligned status bar items for **Orca Desktop (`>= 1.4.300`)** displaying live quotas with monochrome AI provider brand vector icons (`U+E900`–`U+E902`, zero text prefixes):

- **Antigravity (4 pools)**: Gemini `5h` / `7d` and Claude/3P `5h` / `7d` (`\uE900 83/81 · 100/100`)
- **Codex (2 windows)**: Session `5h` and Weekly `7d` (`\uE901 84/94`)
- **Kiro Credits**: Plan / Trial / Grants percentage and remaining balance with independent `+N` extra bonus/add-on indicator (`\uE902 70% 70/100 +10`), avoiding cross-pool double counting

## Quota Bar 0.2.0

Hover for a single-line breakdown such as `5h: 97% (4h58m) · 7d: 91% (6d2h)`.
Only Used mode adds a prefix (`Used | `). Missing reset times are omitted;
`now` means a reset is due, not that new quota was confirmed.

On macOS, click an item to open its floating details. A second click closes it;
a neighboring item switches tabs. Click outside or press Esc to dismiss.
`Left / Used` changes only this view. Change the default in Orca Settings.
The green/yellow/red bars follow the configured **remaining** thresholds, even
when displaying usage. Refresh requests both current quotas and Orca's account
list. Inactive account rows are **host snapshots**, not live parallel probes.
The separate `quotaBar.refresh` command still forces collection. Other platforms
fall back to refresh instead of displaying the macOS panel.

- **Antigravity / Codex:** switching uses Orca's own `account select` and affects
  **new agent sessions only**. Existing terminals retain their original credentials.
  After a switch, the old reading is discarded immediately. A verified reading for
  the new account replaces it; `--` means no attributable data is available yet.
  If confirmation fails, refresh the list instead of repeating the switch.
- **Adding or changing sign-in:** only an explicit click opens and focuses a new
  interactive terminal in the current **local** Orca worktree. Codex runs
  `orca account add --agent codex`; Kiro runs `kiro-cli login`. Finish there and
  refresh. Kiro's database is never swapped or overwritten. Orca's CLI does not
  support Antigravity account addition; use Orca Settings → AI Provider Accounts.
- **CLI and privacy:** use the bundled absolute executable or set
  `ORCA_CLI_COMMAND` to an absolute executable file. A missing or invalid path
  disables account actions while local quota details remain available. Account
  labels and IDs are not written to the quota cache. Numeric attribution tags
  are for matching, not encryption. The panel uses only embedded content,
  no external navigation, and no macOS Accessibility permission. Hidden panels
  exit after ten minutes; deactivating the plugin asks the helper to exit.

## Architecture

- **`plugin/`**: Clean Orca plugin root (`orca-plugin.json`, Node ESM `src/worker.mjs` and `fonts/provider-icons.woff`).
- **`rust/`**: Self-contained Rust collector crate (`quota-bar-probe`, edition 2024, MSRV `1.88`) featuring 20-second 3-source parallel collection, bounded stdout/stderr draining, `curl -q --config -` without redirects, read-only Kiro SQLite (`SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only = ON` + `250ms` `busy_timeout`), local `< 90s` session snapshot fast paths (`quota_snapshot.json` & Codex `rollout-*.jsonl`), and string-free `0600` atomic cache persistence (`PersistedCacheV1`).
- **`bin/quota-bar-probe`**: Compiled native binary (gitignored; kept outside `plugin/` so Rust build artifacts never affect Orca's plugin hash or 50 MiB limit).

## Build & Install

### Local Build & Checks (Safe in Worktrees)

```bash
# Deterministic brand icon font check
python3 orca-plugins/quota-bar/scripts/build-font.py --check

# Local checks without submitting the source to a remote builder
(
  cd orca-plugins/quota-bar/rust
  cargo fmt --all -- --check
  cargo clippy --locked --all-targets -- -D warnings
  cargo test --locked
  cargo build --locked --release
)

# Validate Orca plugin package offline
/Applications/Orca.app/Contents/Resources/bin/orca plugin validate ./orca-plugins/quota-bar/plugin --json
```

> **Note**: Never run `make install-quota-bar` inside a linked Git worktree (enforced by `Makefile` `assert_main_repo`). Merge to `main` first, then install from the main repository checkout.

### Main-Repo Installation (After Merging to `main`)

```bash
# Run from the main mochan-skills repository on main branch:
make install-quota-bar
orca plugin install "$(pwd)/orca-plugins/quota-bar/plugin"
# Re-run with the printed `--approve ap1-...` token to activate
```

## Target Acceptance Checklist (Orca Desktop UI)

Because Orca Desktop does not automatically append plugin fonts to `--app-font-family`, verify the following in Orca Desktop after installing the plugin:

1. Open **Orca Settings → Appearance → IDE font** and set it to `Geist, QuotaBarIcons (local.quota-bar)` (or pick `QuotaBarIcons (local.quota-bar)`).
2. Confirm `U+E900` (Antigravity), `U+E901` (Codex), and `U+E902` (Kiro) render as crisp brand vector icons while regular UI text continues falling back to Geist.
3. Check single-line hover countdowns and click each of the three items. On macOS, verify a 440 pt card above the status bar, same-item toggle, adjacent selection, outside-click and Escape dismissal, and multi-display positioning.
4. With test accounts, check that switching and refreshing update the status bar without old quota flashes, and that Kiro sign-in opens only on request in the active local worktree.

## Plugin Settings

| Setting | Default | Description |
| :--- | :--- | :--- |
| `displayMode` | `remaining` | Show `remaining` (%) or `used` (%) |
| `refreshIntervalSec` | `120` | Background polling interval (`30`–`900` seconds) |
| `showAntigravity` | `true` | Show Antigravity 4-pool status item |
| `showCodex` | `true` | Show Codex 5h/7d status item |
| `showKiro` | `true` | Show Kiro credits status item |
| `warningRemainingPct` | `20` | Yellow (`warning`) threshold (`1`–`99`) |
| `dangerRemainingPct` | `5` | Red (`danger`) threshold (`0`–`99`) |

## Diagnostics & Troubleshooting

```bash
# Redacted environment diagnostics (never prints tokens, emails, or account IDs)
quota-bar-probe doctor
quota-bar-probe doctor --json

# Zero-network cache-only smoke test
quota-bar-probe collect --cached-only
```

## License & Upstream Attribution

Original code is licensed under MIT. See [`NOTICE`](NOTICE) for native panel design references and full upstream attribution (`lobehub/lobe-icons`, `steipete/CodexBar`, `can1357/oh-my-pi`, `cheaper-inference/OmniRoute`, `oroszgy/openchamber-kiro-usage`, and `affaan-m/ECC`).
