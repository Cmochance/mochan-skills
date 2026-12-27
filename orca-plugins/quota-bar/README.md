# `quota-bar` — Orca Desktop Multi-Provider Quota Status Bar Plugin

Compact status bar items for **Orca Desktop (`>= 1.4.300`)** displaying live quotas, E2B cloud credits, and local token telemetry with monochrome AI provider brand vector icons (`U+E900`–`U+E904`):

- **Antigravity (4 pools + optional model tag)**: Gemini `5h` / `7d` and Claude/3P `5h` / `7d` (`\uE900 83/81 · 100/100`), with the inline model route suffix hidden by default (`showAntigravityModelTag = false`) while background model statistics stay available in the **模型** tab
- **Codex (2 windows)**: Session `5h` and Weekly `7d` (`\uE901 84/94`)
- **Kiro Credits (dormant in `mochan-bar`)**: Plan / Trial / Grants percentage and remaining balance with independent `+N` extra bonus/add-on indicator (`\uE902 70% 70/100 +10`); status bar item, command, `showKiro` setting, and background I/O are disabled by default while the Rust probe and telemetry modules stay compiled and unit-tested
- **OpenCode (30d tokens)**: Local OpenCode cumulative tokens over the last 30 local calendar days (`\uE903 38.56M`), opening a dedicated **统计** analytics window on click
- **E2B Cloud Credits**: Live workspace remaining credits (`\uE904 $99.49`, or lifetime used in `used` mode) with a single-tier `< $0.50` red warning (no yellow warning tier) and a dedicated **额度** detail popover on click
- **Current session (bottom-right, left of Linear)**: cache hit rate and average speed (`25.0% · 120.0t/s`), natively aligned on the right side of the status bar when supported by local evidence

## Quota Bar 0.6.1: four active left badges + right-aligned session

The left status bar displays **Antigravity**, **Codex**, **OpenCode**, and **E2B** (`\uE904 $99.49`)—with **Kiro** dormant and unmounted by default in `mochan-bar`—while defaulting `showAntigravityModelTag` to `false` to preserve Orca's `35%` left status bar width budget (background model collection still populates the Antigravity **模型** tab whenever `showAntigravity` is enabled, and `quotaBar.openModels` opens **模型** directly). Clicking **E2B** (`quotaBar.openE2b`) opens a single-tab **额度** panel showing workspace remaining credits and nearest expiry, project running/paused sandboxes (`—` when unavailable or unbound), today/month/lifetime UTC spend and sandbox runs, CPU vs RAM compute cost breakdown, a 30-day UTC daily spend bar chart, 5-column invoice history (`日期` / `状态` / `赠金抵扣` / `折后总额` / `待缴金额`), and one-click `e2b auth login` in the active local Orca worktree. E2B uses a single-tier `< $0.50` (or abnormal credit state) red alert without global percentage thresholds or yellow warning tones, and shares `~/.e2b/config.json.lock` directory-lock OAuth refresh-token rotation with the official `e2b` CLI. **OpenCode** (`\uE903`) displays the local 30-day cumulative token count and opens its **统计** window. **Current Session** (`-- · --` when unknown) is right-aligned (`alignment: "right"`) directly to the left of the `Linear` badge.

### Actual Antigravity routes

When `showAntigravityModelTag` is enabled, the **antigravity** item appends the actual response model ID read from `gen_metadata.data`
(Protobuf `Generation.1 → chat.19`) to the quota summary (or renders standalone `\uE900 neon-s` if `showAntigravity` is turned off). It does not send a prompt or infer a route
from the requested alias, display name or model enum. A neutral `·base` indicates
no detected suffix. When shown standalone, a variant such as `neon-s` uses the success color to distinguish
the route, not to grade it. Unknown models use a heuristic label; the full ID
remains the counting key. `--` means no verified record, not zero usage.

Open the **模型** tab or run `quotaBar.openModels` to view **模型统计**. Each locally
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

On macOS, click a provider and choose **统计** (or click the **OpenCode** badge directly). Filter by time and known account / upstream channel or **未归属** (unattributed). **模型详情** lists every matching model, sorted by cumulative tokens. Each row shows requests, tokens, the input-weighted cache hit rate and the sum of priced requests (reference USD or Kiro credit cost). Free requests count as priced; a model with no priced requests shows `—`. For non-Kiro providers with matched rates, open **模型价格** for the corresponding rates, including wrapped `>272K` tiers. The three trend lines use 32 intervals. The 53 × 7 grid covers the chosen range, not necessarily one day per cell. Select Token, 请求, or 费用. Cells older than the 90-day retention horizon are marked outside the archive, not zero. If a weekly reset is unavailable, the weekly filter uses a rolling seven days. The archive retains up to 20,000 requests **per provider** independently so busy providers do not evict others.

The right-hand badge shows input-weighted cache hit rate and average generation
speed for the focused Bot or project group, **not** the most recent account event.
Click it (`quotaBar.openSession`) for **上下文窗口** or **会话统计**.
The local-default profile identifies the active worktree and agent tab. A terminal
or diff tab can fall back to the most recent agent tab in its group, then to other
focus evidence in the same worktree. Account selection does not identify a session.

Up to 128 related sessions are considered across two levels, with the first
17 distinct groups displayed. A Bot or repository keeps its own identity even
if another has the same name. Linked worktrees share the repository group;
internal subagents inherit the parent group. Context cards show the latest
available context and the number of merged sessions. Statistics show **总**
for the displayed groups, then a page per group. Counts use thousands separators
or `k` / `M`; durations scale from milliseconds through days. Stopped or unfocused
sessions can leave a **最后活跃会话快照** instead of an empty panel.
Switching accounts never relabels old CLI history: only launch evidence or a
uniquely matched managed home can attribute it.

- `≈` means estimated; `—` (or `--` in the bar) is unavailable. A real
  zero is distinct. Antigravity and OpenCode use native usage and streaming
  metadata when available (`estimated_tps = false`). Codex counts reasoning once
  and estimates turn throughput after removing first-token and overlapping tool
  time. Kiro estimates tokens from context percentages, text, tools and
  reasoning evidence, not from a residual credit balance. Its estimated cache
  overlap expires on compaction or after 300 seconds. Kiro has no CLI
  first-token latency.
- Speed requires at least 20 generated tokens and 500 ms of effective time.
  Aggregates use total generated tokens / timed seconds, not the arithmetic
  mean of rates. Cache hit rate is weighted by input token count.
- Kiro costs use reported credits × $0.04 after subtracting overlaps between
  delegated and local child usage. Other prices are normal-period **reference
  estimates** (or OpenCode direct provider-reported cost when positive), not
  invoices. The bundled table in `rust/src/pricing.rs` covers standard rates
  for Antigravity, Codex, Claude, Gemini, OpenCode (`gpt-6.3-astra`,
  `gpt-6.2-sol`, `subq-savant-1.4`, `*-free`), and `-fast` tiers. Unpriced
  requests are excluded from cost sums; check the priced sample count before
  comparing periods.

The Rust probe reads **local** Orca profile, session and orchestration databases,
Antigravity metadata/transcripts, Codex rollouts, and OpenCode's read-only
SQLite WAL (`$XDG_DATA_HOME/opencode/opencode.db`, supporting V1 / early V2 /
split V2 via SQLite scalar projection without loading message content or tool
payloads into Rust memory); Kiro SQLite and session logs are skipped while Kiro
is dormant unless `--enable-kiro true` is passed explicitly. It does not fetch
remote logs or submit prompts. The existing quota probes may still use their provider
network endpoints. Turning off `showSession` hides the right-aligned session
badge and disables its focus watcher; `showOpenCode` independently controls the
OpenCode 30-day badge and telemetry snapshot watcher.

Three private files sit beside `cache-v1.json` in the Quota Bar data
directory (`~/Library/Application Support/orca/plugins-data/quota-bar` on
macOS). `telemetry-archive-v1.json` stores compact usage events,
`telemetry-cursors-v1.json` stores offsets and carry state and
`telemetry-snapshot-v1.json` contains precomputed views. Display names are limited
to sanitized local repository or folder-workspace names and verified Orca Bot
names (up to 48 characters), with a `<provider> #<short>` pseudonym otherwise.
Only direct, non-symlink directories under the Orca Bot roots qualify for local
`bot.json` lookup; an ordinary repository's copy is ignored. Group keys stay in
memory. Account tags and session keys are pseudonyms, **not encryption**.
Prompts, conversation titles, tool arguments, replies, reasoning text, signatures,
full filesystem paths and email addresses do not belong in these files.
While `profile-state.db` exists, the last active snapshot can remain until a
new verified focus replaces it. If the profile is removed, the next telemetry
commit clears that snapshot and resets the focus revision. Treat display names,
timestamps and model names as private.
Incomplete turns may appear immediately, but cursors advance only after
a complete Codex `task_complete` or Kiro `turn_end` line. Rotation or
truncation starts a new generation; old scans cannot overwrite it.

## Architecture

- **`../mochan-bar/plugin/`**: Unified Mochan Bar plugin root (`orca-plugin.json`, Node ESM `src/worker.mjs`, `src/quota-worker.mjs`, and `fonts/provider-icons.woff`).
- **`rust/`**: Self-contained Rust collector crate (`quota-bar-probe`, edition 2024, MSRV `1.88`) featuring concurrent quota and model collection with a 20-second budget, bounded stdout/stderr draining, `curl -q --config -` without redirects, read-only Kiro SQLite (`SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only = ON` + `250ms` `busy_timeout`), local `< 90s` session snapshot fast paths (`quota_snapshot.json` & Codex `rollout-*.jsonl`), and string-free `0600` atomic cache persistence (`PersistedCacheV1`).
- **`bin/quota-bar-probe`**: Compiled native binary (gitignored; kept outside `../mochan-bar/plugin/` so Rust build artifacts never affect Orca's plugin hash or 50 MiB limit).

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

# Validate unified Mochan Bar plugin package offline
/Applications/Orca.app/Contents/Resources/bin/orca plugin validate ./orca-plugins/mochan-bar/plugin --json
```

> **Note**: Never run `make install-mochan-bar` or `make install-quota-bar` inside a linked Git worktree (enforced by `Makefile` `assert_main_repo`). Merge to `main` first, then install from the main repository checkout.

### Main-Repo Installation (After Merging to `main`)

```bash
# Run from the main mochan-skills repository on main branch:
make install-mochan-bar
orca plugin inspect "$(pwd)/orca-plugins/mochan-bar/plugin" --json
orca plugin install "$(pwd)/orca-plugins/mochan-bar/plugin"
# Re-run with the printed `--approve ap1-...` token to activate
```

## Target Acceptance Checklist (Orca Desktop UI)

Because Orca Desktop does not automatically append plugin fonts to `--app-font-family`, verify the following in Orca Desktop after installing the plugin:

1. Open **Orca Settings → Appearance → IDE font** and set it to `Geist, QuotaBarIcons (local.mochan-bar)` (or pick `QuotaBarIcons (local.mochan-bar)`).
2. Confirm `U+E900` (Antigravity), `U+E901` (Codex), `U+E903` (OpenCode), and `U+E904` (E2B) render as crisp brand vector icons while regular UI text continues falling back to Geist (`U+E902` stays in the font while Kiro is dormant).
3. Verify four active left badges (`antigravity`, `codex`, `opencode`, `e2b`) and the right-aligned `session` badge immediately to the left of `Linear` (no `kiro` badge); check single-line hover countdowns and click all five active items. On macOS, verify 440 pt quota and model views and 540 pt analytics/session views, same-item toggle, adjacent selection, outside-click and Escape dismissal, bottom-right anchoring for `session`, and multi-display positioning.
4. Confirm the rightmost sub-tab (`模型`, `统计`, `会话统计`) uses identical `12px / 550` typography, Token counts use `M / k` compact formatting (no `B`), USD amounts use 2 decimals (4 decimals `< $0.01`), and the **模型价格** menu fits the card and wraps long tiers. Verify all rows of **模型详情**, including free and unpriced models.
5. With test accounts, check that switching and refreshing update the status bar without old quota flashes (Kiro sign-in stays dormant while Kiro is disabled in `mochan-bar`).
6. With a disposable profile, change active agent tabs (including OpenCode sessions). Check that only the `session` badge follows the change, without a leading icon. Verify **总** and each Bot/project page, merged counts, and the retained snapshot on loss of focus. Test the filters with arrows, Enter and Esc, including the right edge and a short display.
7. Open **模型统计**, compare scopes without changing the active account, and check the menu stays inside the card, flips upward near the bottom, and handles Esc before the panel does.

## Plugin Settings

| Setting | Default | Description |
| :--- | :--- | :--- |
| `displayMode` | `remaining` | Show `remaining` (%) or `used` (%) |
| `refreshIntervalSec` | `120` | Background polling interval (`30`–`900` seconds) |
| `showAntigravity` | `true` | Show Antigravity 4-pool status item |
| `showAntigravityModelTag` | `false` | Append the actual Antigravity model route to the Antigravity item (background model stats remain available in the Models tab when `showAntigravity` is enabled) |
| `showCodex` | `true` | Show Codex 5h/7d status item |
| `showKiro` | *(dormant)* | Disabled and omitted from `mochan-bar` settings by default (legacy saved values are ignored; Rust probe/telemetry modules remain unit-tested) |
| `showOpenCode` | `true` | Show OpenCode 30-day cumulative token badge and open OpenCode statistics on click |
| `showE2b` | `true` | Show E2B workspace remaining credits (or used spend) badge with `< $0.50` single-tier red alert and click-to-open detail popover |
| `showSession` | `true` | Show the right-aligned focused-session badge and observe local profile changes |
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
only the `antigravity` item while preserving any active quota diagnostic/stale
state for the same account scope. The worker debounces local profile DB/WAL
changes for 400 ms and applies only the `session` item from a focus refresh.
Cache-only reads do not scan logs or start account commands. For isolated
fixtures, point `HOME`, `CODEX_HOME`, `AGY_DATA_DIR`, `XDG_DATA_HOME`, and
`XDG_CONFIG_HOME` at test data; probe overrides include `--orca-profile-db`,
`--orca-session-db`, `--orca-orchestration-db`, `--orca-agy-sessions-dir`,
`--agy-cli-dir`, `--codex-sessions-dir`, `--kiro-sessions-dir`, `--opencode-db`,
`--opencode-config`, and `--e2b-config`.

## License & Upstream Attribution

Original code is licensed under MIT. See [`NOTICE`](NOTICE) and [`../mochan-bar/plugin/LICENSE-APACHE-2.0`](../mochan-bar/plugin/LICENSE-APACHE-2.0) for native panel design references and full upstream attribution (`lobehub/lobe-icons`, `e2b-dev/dashboard`, `e2b-dev/E2B`, `steipete/CodexBar`, `can1357/oh-my-pi`, `cheaper-inference/OmniRoute`, `oroszgy/openchamber-kiro-usage`, `xukp20/agy-lens`, `stablyai/orca`, `anomalyco/opencode`, `decant`, and `affaan-m/ECC`).
