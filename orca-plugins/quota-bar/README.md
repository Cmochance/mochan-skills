# `quota-bar` — Orca Desktop Multi-Provider Quota Status Bar Plugin

Compact left-aligned status bar items for **Orca Desktop (`>= 1.4.300`)** displaying live quotas with monochrome AI provider brand vector icons (`U+E900`–`U+E902`, zero text prefixes):

- **Antigravity (4 pools)**: Gemini `5h` / `7d` and Claude/3P `5h` / `7d` (`\uE900 83/81 · 100/100`)
- **Antigravity model**: the latest observed response route for this account, e.g. `neon·base` or `neon-s`. Click to compare model suffixes on macOS.
- **Codex (2 windows)**: Session `5h` and Weekly `7d` (`\uE901 84/94`)
- **Kiro Credits**: Plan / Trial / Grants percentage and remaining balance with independent `+N` extra bonus/add-on indicator (`\uE902 70% 70/100 +10`), avoiding cross-pool double counting
- **Current session**: cache hit rate and average speed (`◎ 25.0% · ≈50.0t/s`), when supported by local evidence

## Quota Bar 0.4.0: five entry points, four windows

The Antigravity window has three tabs: **额度 | 统计 | 模型**. The model
badge opens **模型** directly. Click that badge again to close it, or click
the quota badge to return to the last quota or usage tab. The two entries
share a window, not a data scope: **模型** is the selected account's local
routing history. **◎** remains the focused agent session. Neither one
selects or identifies the other. Codex, Kiro and the current session each
have their own two-tab window.

### Actual Antigravity routes

The **agy-model** item reads the actual response model ID from `gen_metadata.data`
(Protobuf `Generation.1 → chat.19`). It does not send a prompt or infer a route
from the requested alias, display name or model enum. A neutral `·base` indicates
no detected suffix. A variant such as `neon-s` uses the success color to distinguish
the route, not to grade it. Unknown models use a heuristic label; the full ID
remains the counting key. `--` means no verified record, not zero usage.

Click the item or run `quotaBar.openModels` to view **模型统计**. Each locally
recorded generation with a valid ID contributes one request, not one user turn
or a billed unit. The list shows counts, shares of the selected scope and shares
within a family. The scope menu changes only the view; it never signs in or
switches accounts. Press Esc once to close the menu, again to dismiss the panel.
Refresh on this tab only rescans local model metadata.

- The default scope is the last known Orca Antigravity selection, **not the
  focused terminal**. Explicit deselection or no previous selection falls back
  to **Local CLI / IDE**. The latter includes global histories, unbound sessions
  and temporarily unmapped slots. When Orca's session index becomes readable,
  slots are reassigned without recounting. A failed index read retains prior mappings.
- On macOS, changes to `.db` or `.db-wal` are coalesced for 800 ms under Orca's
  `agy-sessions` and `$AGY_DATA_DIR/conversations` (default
  `~/.gemini/antigravity-cli/conversations`). A directory named `antigravity-cli`
  also includes its sibling `antigravity/conversations`. Normal polling is the fallback.
  Counts cover available SQLite history, not older encrypted files.
- “Latest” is approximate: when a new valid record is observed, the newer
  database/WAL modification time determines recency across databases. A historical
  WAL checkpoint can affect the first scan. There is no per-request timestamp.
- Read-only incremental scans resume after a time budget interruption. The
  private `agy-model-stats-v1.json` beside the quota cache stores hashes, numeric
  tags, scan metadata and model counts, not prompts, responses, account labels or
  local paths. The atomic file has mode `0600` and a 512 KiB limit. If nonempty
  statistics still exceed it after trimming, the scan result is used in memory only.

## Quota controls

Hover for a single-line breakdown such as `5h: 97% (4h58m) · 7d: 91% (6d2h)`.
Only Used mode adds a prefix (`Used | `). Missing reset times are omitted;
`now` means a reset is due, not that new quota was confirmed.

On macOS, click an item to open its floating details. A second click closes it;
a neighboring item opens its own view. There is no provider switcher inside
the card. Click outside or press Esc to dismiss (Esc first closes any open
list box). The **额度** tab keeps the quota and account controls.
`Left / Used` changes only this view. Change the default in Orca Settings.
The green/yellow/red bars follow the configured **remaining** thresholds, even
when displaying usage. On quota tabs, Refresh requests both current quotas and Orca's account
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

### Local statistics and the current session

On macOS, click a provider and choose **统计**. Filter by time, known account
or **未归属** (unattributed), and, when available, pricing mode. The three
trends and up to eight model timelines use 32 intervals. The 53 × 7 grid
covers the chosen range, not necessarily one day per cell. Select Token,
请求, or 费用. Cells older than the 90-day retention horizon are marked
outside the archive, not zero. If a weekly reset is unavailable, the weekly
filter uses a rolling seven days. The archive retains at most 20,000 requests
across all providers, so busy periods can shorten history further.

The **◎** item shows cache hit rate and average generation speed of the
focused **main session**, not the latest provider observation. Click it
(`quotaBar.openSession`) for **上下文窗口** or **会话统计**. The latter separates
the weighted total, main session and linked workers. There is no session
selector. The local-default Orca profile supplies the active worktree and
agent tab; when a non-agent tab is active, only the last-focused agent tab
in that same worktree is eligible. A missing native session link cannot be
replaced with a selected account. Linked sessions are bounded to two levels,
at most 16 children. Switching accounts never relabels old CLI history:
only launch evidence or a uniquely matched managed home can attribute it.

- `≈` means estimated; `—` (or `--` in the bar) is unavailable. A real
  zero is distinct. Antigravity uses native usage and streaming metadata
  when available. Codex counts reasoning once and estimates turn throughput
  after removing first-token and overlapping tool time. Kiro estimates
  tokens from context percentages, text, tools and reasoning evidence,
  not from a residual credit balance. Its estimated cache overlap expires
  on compaction or after 300 seconds. Kiro has no CLI first-token latency.
- Speed requires at least 20 generated tokens and 500 ms of effective time.
  Aggregates use total generated tokens / timed seconds, not the arithmetic
  mean of rates. Cache hit rate is weighted by input token count.
- Kiro costs use reported credits × $0.04 after subtracting overlaps between
  delegated and local child usage. Other prices are **reference estimates**,
  not invoices. The bundled table in `rust/src/pricing.rs` is static and
  partial. Unpriced requests are excluded from cost sums; check the priced
  sample count before comparing periods.

The Rust probe reads **local** Orca profile, session and orchestration databases,
Antigravity metadata/transcripts, Codex rollouts and Kiro session logs.
It does not fetch remote logs or submit prompts. The existing quota probes
may still use their provider network endpoints. Turning off `showSession`
hides the fifth item and disables its focus watcher; provider analytics can
still collect local usage during a normal refresh.

Three private files sit beside `cache-v1.json` in the Quota Bar data
directory (`~/Library/Application Support/orca/plugins-data/quota-bar` on
macOS). `telemetry-archive-v1.json` stores compact usage events,
`telemetry-cursors-v1.json` stores offsets and carry state and
`telemetry-snapshot-v1.json` contains precomputed views. Titles are generic;
account tags and session keys are pseudonyms, **not encryption**. No raw
prompts, tool arguments, responses, reasoning strings, signatures or email
addresses belong in these files. Treat timestamps and model names as private.
Incomplete turns may appear immediately, but cursors advance only after
a complete Codex `task_complete` or Kiro `turn_end` line. Rotation or
truncation starts a new generation; old scans cannot overwrite it.

## Architecture

- **`plugin/`**: Clean Orca plugin root (`orca-plugin.json`, Node ESM `src/worker.mjs` and `fonts/provider-icons.woff`).
- **`rust/`**: Self-contained Rust collector crate (`quota-bar-probe`, edition 2024, MSRV `1.88`) featuring concurrent quota and model collection with a 20-second budget, bounded stdout/stderr draining, `curl -q --config -` without redirects, read-only Kiro SQLite (`SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only = ON` + `250ms` `busy_timeout`), local `< 90s` session snapshot fast paths (`quota_snapshot.json` & Codex `rollout-*.jsonl`), and string-free `0600` atomic cache persistence (`PersistedCacheV1`).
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
3. Check single-line hover countdowns and click all five items. On macOS, verify 440 pt quota and model views and 540 pt analytics/session views, same-item toggle, adjacent selection, outside-click and Escape dismissal, and multi-display positioning.
4. With test accounts, check that switching and refreshing update the status bar without old quota flashes, and that Kiro sign-in opens only on request in the active local worktree.
5. With a disposable profile, change active agent tabs. Check that only the fifth badge follows the change, and that **总**, **主会话** and linked workers remain separate. Test the filters with arrows, Enter and Esc, including the right edge and a short display.
6. Open **模型统计**, compare scopes without changing the active account, and check the menu stays inside the card, flips upward near the bottom, and handles Esc before the panel does.

## Plugin Settings

| Setting | Default | Description |
| :--- | :--- | :--- |
| `displayMode` | `remaining` | Show `remaining` (%) or `used` (%) |
| `refreshIntervalSec` | `120` | Background polling interval (`30`–`900` seconds) |
| `showAntigravity` | `true` | Show Antigravity 4-pool status item |
| `showAntigravityModelTag` | `true` | Show the actual model badge and enable background model collection independently of quota pools |
| `showCodex` | `true` | Show Codex 5h/7d status item |
| `showKiro` | `true` | Show Kiro credits status item |
| `showSession` | `true` | Show the focused-session badge and observe local profile changes |
| `warningRemainingPct` | `20` | Yellow (`warning`) threshold (`1`–`99`) |
| `dangerRemainingPct` | `5` | Red (`danger`) threshold (`0`–`99`) |

## Diagnostics & Troubleshooting

```bash
# Redacted environment diagnostics (never prints tokens, emails, or account IDs)
quota-bar-probe doctor
quota-bar-probe doctor --json

# Zero-network cache-only smoke test
quota-bar-probe collect --cached-only

# Read local data for the active session without a quota refresh
quota-bar-probe refresh-session

# Request the cached five-item envelope explicitly
quota-bar-probe collect --cached-only --enable-session true
# Read-only incremental model scan; quotas come from cache or Orca readings.
# Both fast paths skip HTTP and subprocesses; cached-only also skips SQLite.
quota-bar-probe collect --models-only --enable-agy-model true
```

Use only one of `--cached-only`, `--models-only` or `--force-refresh` with
`collect`. None is valid with `refresh-session`. External telemetry snapshots
resync all five items from cache. A standalone model file event updates
only the model item. The worker debounces local profile DB/WAL changes for 400 ms and applies only
the session item from a focus refresh. Cache-only reads do not scan logs or
start account commands. For isolated fixtures, point `HOME`, `CODEX_HOME`
and `AGY_DATA_DIR` at test data; probe overrides include `--orca-profile-db`,
`--orca-session-db`, `--orca-orchestration-db`, `--orca-agy-sessions-dir`,
`--agy-cli-dir`, `--codex-sessions-dir` and `--kiro-sessions-dir`.

## License & Upstream Attribution

Original code is licensed under MIT. See [`NOTICE`](NOTICE) for native panel design references and full upstream attribution (`lobehub/lobe-icons`, `steipete/CodexBar`, `can1357/oh-my-pi`, `cheaper-inference/OmniRoute`, `oroszgy/openchamber-kiro-usage`, `xukp20/agy-lens`, `stablyai/orca`, and `affaan-m/ECC`).
