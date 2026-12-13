# `quota-bar` — Orca Desktop Multi-Provider Quota Status Bar Plugin

Compact status bar items for **Orca Desktop (`>= 1.4.300`)** displaying live quotas and local token telemetry with monochrome AI provider brand vector icons (`U+E900`–`U+E903`, zero text prefixes):

- **Antigravity (4 pools + merged actual model)**: Gemini `5h` / `7d` and Claude/3P `5h` / `7d`, with the latest observed response route appended inline (`\uE900 83/81 · 100/100 · neon-s`)
- **Codex (2 windows)**: Session `5h` and Weekly `7d` (`\uE901 84/94`)
- **Kiro Credits**: Plan / Trial / Grants percentage and remaining balance with independent `+N` extra bonus/add-on indicator (`\uE902 70% 70/100 +10`), avoiding cross-pool double counting
- **OpenCode (30d tokens)**: Local OpenCode cumulative tokens over the last 30 local calendar days (`\uE903 38.56M`), opening a dedicated **统计** analytics window on click
- **Current session (bottom-right, left of Linear)**: cache hit rate and average speed (`◎ 25.0% · 120.0t/s`), natively aligned on the right side of the status bar when supported by local evidence

## Quota Bar 0.5.0: four left badges + right-aligned session, five windows

The left status bar keeps four compact badges (**Antigravity**, **Codex**, **Kiro**, **OpenCode**) so Orca's `35%` left status bar container avoids horizontal clipping. The **Antigravity** badge merges quota pools and the actual model route into a single item (`\uE900 75/47 · 100/100 · carbon·base`) while preserving ephemeral stale (`*`) and diagnostic tooltips across fast local scans; clicking opens **额度 | 统计 | 模型** (and command `quotaBar.openModels` still jumps straight to **模型**). **OpenCode** (`\uE903`) displays the local 30-day cumulative token count (aligned to local midnight minus 29 days) and opens its **统计** window with period and upstream `providerID` channel filters. **Current Session** (`◎`) is right-aligned (`alignment: "right"`) directly to the left of the `Linear` badge (install updates directly via `orca plugin install` without `uninstall` to keep plugin key ordering). Token counts across analytics, context windows, session stats, and the OpenCode badge use compact `M / k` units (capped at `M`, never `B`), and analytics filter bars show normal-period standard rates inline on the right instead of a pricing-mode dropdown.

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

On macOS, click a provider and choose **统计** (or click the **OpenCode** badge directly). Filter by time and known account / upstream channel or **未归属** (unattributed). Non-Kiro analytics views display the normal-period standard rates (`$input/$cached/$output /M`) for all priced models in the current filter on the right side of the filter bar (hover for full tiered `>272K` details). The three trends and up to eight model timelines use 32 intervals. The 53 × 7 grid covers the chosen range, not necessarily one day per cell. Select Token, 请求, or 费用. Cells older than the 90-day retention horizon are marked outside the archive, not zero. If a weekly reset is unavailable, the weekly filter uses a rolling seven days. The archive retains up to 20,000 requests **per provider** independently so busy providers do not evict others.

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
Antigravity metadata/transcripts, Codex rollouts, Kiro session logs, and
OpenCode's read-only SQLite WAL (`$XDG_DATA_HOME/opencode/opencode.db`,
supporting V1 / early V2 / split V2 via SQLite scalar projection without loading
message content or tool payloads into Rust memory). It does not fetch remote
logs or submit prompts. The existing quota probes may still use their provider
network endpoints. Turning off `showSession` hides the right-aligned session
badge and disables its focus watcher; `showOpenCode` independently controls the
OpenCode 30-day badge and telemetry snapshot watcher.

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
# Update in place without running `orca plugin uninstall` first so right-side
# status bar ordering (quota-bar before linear-issues) is preserved:
orca plugin install "$(pwd)/orca-plugins/quota-bar/plugin"
# Re-run with the printed `--approve ap1-...` token to activate
```

## Target Acceptance Checklist (Orca Desktop UI)

Because Orca Desktop does not automatically append plugin fonts to `--app-font-family`, verify the following in Orca Desktop after installing the plugin:

1. Open **Orca Settings → Appearance → IDE font** and set it to `Geist, QuotaBarIcons (local.quota-bar)` (or pick `QuotaBarIcons (local.quota-bar)`).
2. Confirm `U+E900` (Antigravity), `U+E901` (Codex), `U+E902` (Kiro), and `U+E903` (OpenCode) render as crisp brand vector icons while regular UI text continues falling back to Geist.
3. Verify four left badges (`antigravity` with merged model suffix, `codex`, `kiro`, `opencode`) and the right-aligned `session` badge immediately to the left of `Linear`; check single-line hover countdowns and click all five items. On macOS, verify 440 pt quota and model views and 540 pt analytics/session views, same-item toggle, adjacent selection, outside-click and Escape dismissal, bottom-right anchoring for `session`, and multi-display positioning.
4. Confirm the rightmost sub-tab (`模型`, `统计`, `会话统计`) uses identical `12px / 550` typography, Token counts use `M / k` compact formatting (no `B`), USD amounts use 2 decimals (4 decimals `< $0.01`), and the analytics filter bar shows inline standard rates on the right.
5. With test accounts, check that switching and refreshing update the status bar without old quota flashes, and that Kiro sign-in opens only on request in the active local worktree.
6. With a disposable profile, change active agent tabs (including OpenCode sessions). Check that only the `session` badge follows the change, and that **总**, **主会话** and linked workers remain separate. Test the filters with arrows, Enter and Esc, including the right edge and a short display.
7. Open **模型统计**, compare scopes without changing the active account, and check the menu stays inside the card, flips upward near the bottom, and handles Esc before the panel does.

## Plugin Settings

| Setting | Default | Description |
| :--- | :--- | :--- |
| `displayMode` | `remaining` | Show `remaining` (%) or `used` (%) |
| `refreshIntervalSec` | `120` | Background polling interval (`30`–`900` seconds) |
| `showAntigravity` | `true` | Show Antigravity 4-pool status item |
| `showAntigravityModelTag` | `true` | Append the actual Antigravity model route to the Antigravity item and enable background model collection |
| `showCodex` | `true` | Show Codex 5h/7d status item |
| `showKiro` | `true` | Show Kiro credits status item |
| `showOpenCode` | `true` | Show OpenCode 30-day cumulative token badge and open OpenCode statistics on click |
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
and `--opencode-config`.

## License & Upstream Attribution

Original code is licensed under MIT. See [`NOTICE`](NOTICE) for native panel design references and full upstream attribution (`lobehub/lobe-icons`, `steipete/CodexBar`, `can1357/oh-my-pi`, `cheaper-inference/OmniRoute`, `oroszgy/openchamber-kiro-usage`, `xukp20/agy-lens`, `stablyai/orca`, `anomalyco/opencode`, `decant`, and `affaan-m/ECC`).
