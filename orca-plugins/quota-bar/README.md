# `quota-bar` — Orca Desktop Multi-Provider Quota Status Bar Plugin

Compact left-aligned status bar items for **Orca Desktop (`>= 1.4.300`)** displaying live quotas with monochrome AI provider brand vector icons (`U+E900`–`U+E902`, zero text prefixes):

- **Antigravity (4 pools)**: Gemini `5h` / `7d` and Claude/3P `5h` / `7d` (`\uE900 83/81 · 100/100`)
- **Codex (2 windows)**: Session `5h` and Weekly `7d` (`\uE901 84/94`)
- **Kiro Credits**: Plan / Trial / Grants percentage and remaining balance with independent `+N` extra bonus/add-on indicator (`\uE902 70% 70/100 +10`), avoiding cross-pool double counting

## Architecture

- **`plugin/`**: Clean Orca plugin root (`orca-plugin.json`, pure Node ESM `src/worker.mjs`, and `fonts/provider-icons.woff`, `< 25 KB` total).
- **`rust/`**: Self-contained Rust collector crate (`quota-bar-probe`, edition 2024, MSRV `1.88`) featuring 20-second 3-source parallel collection, bounded stdout/stderr draining, `curl -q --config -` without redirects, read-only Kiro SQLite (`SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only = ON` + `250ms` `busy_timeout`), local `< 90s` session snapshot fast paths (`quota_snapshot.json` & Codex `rollout-*.jsonl`), and string-free `0600` atomic cache persistence (`PersistedCacheV1`).
- **`bin/quota-bar-probe`**: Compiled native binary (gitignored; kept outside `plugin/` so Rust build artifacts never affect Orca's plugin hash or 50 MiB limit).

## Build & Install

### Local Build & Checks (Safe in Worktrees)

```bash
# Deterministic brand icon font check
python3 orca-plugins/quota-bar/scripts/build-font.py --check

# Rust fmt + clippy + tests + native release build (pass E2B_FLAGS=--force-local for offline local build)
make check-quota-bar
make test-quota-bar
make build-quota-bar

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
3. Confirm the three items fit cleanly on a single line in the left status bar (`max-w-[35%]`), clicking any item triggers `quotaBar.refresh`, and hovering displays the single-line breakdown tooltip.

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

Licensed under MIT. See [`NOTICE`](NOTICE) for full upstream attribution (`lobehub/lobe-icons`, `steipete/CodexBar`, `can1357/oh-my-pi`, `cheaper-inference/OmniRoute`, `oroszgy/openchamber-kiro-usage`, and `affaan-m/ECC`).
