# Update Advisor 0.2.0

A local Orca Desktop plugin for macOS (Orca 1.4.305+). It never downloads or
installs an Orca update. A rocket badge appears only for a newer version:
`1.4.308 · 有效更新` or `1.4.308 · 建议跳过`. Click it to toggle the right
sidebar and open **更新建议** there. Orca does not expose direct panel focus.

## Compare and switch versions

- **已发布版本** picks a target for this panel only. The comparison starts at
  the newer of the installed build and the cached baseline. Releases without
  notes may still be the latest target. The badge always follows the latest
  version, even while you compare a different one.
- For a shorter range, the panel uses the highest per-release score, applies
  matching preferences once per topic, and checks for critical fixes within
  that range. Old caches without per-release scores show no partial verdict:
  click **↻** to recompute. The original full-range recommendation still works.
- **更新至 …** copies only the selected version number on macOS and shows
  instructions. Press **⌘, → 关于 (About) → Build**, select that version and
  click **Switch** in Orca. If copying fails, read the version from the guide.
  Clicking the button again hides the guide. This plugin never switches the
  running application or opens a browser.
- Reassign or undo decisions under **已处理更新项**. The **偏好标签池** button
  next to the key opens a separate view for removing saved rules.

## What triggers a review?

The worker watches the parent directories of the local build record, updater
pending metadata and active profile database/WAL. It has no interval timer.
A check timestamp is an **inferred** signal, not proof of a download. On first
use a timestamp alone seeds the cursor without fetching. A higher pending or
dismissed version is actionable immediately. An unchanged failed signal is
not retried until a newer signal or an explicit retry. Existing advice survives
failures and restarts. Upgrading through its version archives it.

The read-only SQLite projection targets an internal Orca schema. The newest
regular profile DB is selected unless an absolute `profileDbPath` is specified.
If SQLite or that schema is unavailable, local build and pending signals still
work. The probe caches public release notes, version cursors, preferences and
the last result under `plugins-data/update-advisor/private/state-v1.json`
(0700 directory, 0600 files). The panel never receives the raw cache.

## Network and preferences

- Online modes use the public stablyai/orca release feed. Two independently
  cached pages of 20 releases and at most 25 matched releases are considered.
  Incomplete coverage is labeled. No usable release body preserves old advice.
- `auto` uses the custom provider only when an HTTPS endpoint has been approved
  and a key saved. Otherwise it runs `opencode` with
  `google-ai-plan/gemini-4-hydrogen#low` from a private, disposable directory
  using a tool-denying agent configuration. This is not OS virtualization.
  Configure OpenCode separately. The CLI may retain its archived run.
  Executable lookup tries absolute PATH entries first, then `~/.opencode/bin`,
  `~/.local/bin`, `/opt/homebrew/bin` and `/usr/local/bin`. OpenCode has 55 seconds;
  the worker allows 125 seconds per probe including feed and matching requests.
- `opencode` never switches to the custom API. Automatic or OpenCode generation
  failures use deterministic local analysis. Explicit `custom_api` failures
  preserve the old snapshot without trying OpenCode.
- `offline_only` makes **no** HTTP or model calls, including key tests. It needs
  cached matching releases for new analysis; an empty cache cannot create advice.
- The generation prompt contains release text, only allowlisted boolean usage
  signals, and saved topic slugs/labels. The optional Gemini Decisions key sends
  only candidate topics and saved preferences to Google's fixed Decisions endpoint.
  API requests can incur provider charges. No project paths, plugin IDs, database
  documents or key values are included in the prompt.
- Open the key dialog to test, save or clear either key separately. The custom
  API is OpenAI-compatible: set its HTTPS base (including /v1) and model in
  plugin settings, verify the origin, then explicitly approve before saving.
  Changing origin disables that key. No OS keyring means no plaintext fallback.
- Select **+ 有效** or **× 跳过** to score a suggested topic, or remove a saved
  rule. Exact matches take priority; remaining tags can use Gemini Decisions
  (choice probability ≥ 0.65), then local domain and Jaccard matching.
  Exact/similar boosts are +35/+20 (cap 60); skips −25/−15 (cap 50).
  Scores ≥50 indicate an effective update; critical fixes have a floor of 65.
  Preference edits do not count as pushes. Changing or removing a label clears
  its matching rules in both lists even if an older topic used another slug.
  The panel distinguishes local fallback from an API failure that preserves
  previous advice. Per-release model results are optional: missing scores and
  missing topics are filled from the local rules for that release.

## Local checks (worktree safe)

From the repository root, with Rust 1.88+, Node.js and the system curl/sqlite3:

```sh
make check-update-advisor E2B_FLAGS=--force-local
make test-update-advisor E2B_FLAGS=--force-local
make build-update-advisor E2B_FLAGS=--force-local
node --test tests/orca-update-advisor-*.test.mjs tests/orca-plugins-check.test.mjs
orca plugin validate ./orca-plugins/update-advisor/plugin --json
```

These targets build locally. Only `plugin/` is the installable plugin root.
A trusted worker runs with your local user permissions. Its three declared
capabilities cover only the plugin's settings, storage and secrets.

## Installation and target acceptance (main checkout only)

**Never run install targets inside a linked worktree.** After merge, from main:

```sh
make install-update-advisor E2B_FLAGS=--force-local
orca plugin install "$PWD/orca-plugins/update-advisor/plugin" --json
```

If the CLI reports `approval_required`, stop and review the path, capabilities
and exact fingerprint. Only after approval repeat the same install with
`--approve <printed-fingerprint>`. Verify running status with
`orca plugin list --json`. Confirm badge dismissal after upgrade, restoration
on restart, partial coverage display, keyring and origin confirmation, and
immediate tag rescoring in the real sidebar. Use test accounts and explicitly
approved providers for any live network validation.
