# `orca-plugins/` — Local Plugins for Orca Desktop

This directory houses local plugins built for **Orca Desktop** (`>= 1.4.300`) inside `mochan-skills`.

Orca Desktop plugins are installed through the Orca CLI (`orca plugin install <dir>`) rather than the `@cmochance/mochan-skills` npm skill package (`orca-plugins/` is explicitly excluded from the npm tarball).

## Directory Layout Convention

Orca Desktop hashes the entire plugin root directory during `orca plugin inspect` / `install` / `dev load` (skipping only `.git`, `.orca`, and `node_modules`) and enforces hard ceilings of `MAX_PLUGIN_FILES = 2000` and `MAX_PLUGIN_TOTAL_BYTES = 50 MiB`.

Every plugin under `orca-plugins/` therefore uses a strict three-part layout:

```text
orca-plugins/<plugin-name>/
├── plugin/                 # Pure Orca plugin root (orca-plugin.json, src/, fonts/, ...)
├── rust/                   # Optional self-contained Rust crate (edition 2024, MSRV 1.88)
├── bin/                    # Compiled native binary (gitignored, never inside plugin/)
├── scripts/                # Optional offline build/asset helper scripts
├── NOTICE                  # Upstream license & attribution notice
└── README.md               # Build, install & Target Acceptance verification guide
```

- Always pass `orca-plugins/<plugin-name>/plugin` (NOT the parent directory) to `orca plugin validate` and `orca plugin install`.
- Plugin IDs must **not** begin with the reserved `orca-` prefix (reserved for Orca's official catalog).

## Plugins

| Plugin | ID | Description |
| :--- | :--- | :--- |
| [`quota-bar`](quota-bar/README.md) | `quota-bar` (`local.quota-bar`) | Antigravity, Codex, Kiro and E2B cloud credits/quotas with per-provider statistics (incl. OpenCode), Antigravity model routes and a focused-session context and speed badge |
| [`linear-issues`](linear-issues/README.md) | `linear-issues` (`local.linear-issues`) | 0.3.2: cached open issues, inline editing, quick creation, equal-width Add to Chat direct composer/terminal insertion, descriptions and worktree/agent actions. Milestones and file uploads require GraphQL; see the redacted preview in the plugin README |
| [`update-advisor`](update-advisor/README.md) | `update-advisor` (`local.update-advisor`) | Local update signals, release summaries, weighted tag preferences and a rocket badge (Orca 1.4.305+) |
| [`agents-sync`](agents-sync/README.md) | `agents-sync` (`local.agents-sync`) | Mirror global `AGENTS.md`/`CLAUDE.md` as real files across local agent hosts and dispatch repository rule diffs to `bot:curator` (Orca 1.4.305+, macOS / Linux) |
| [`host-bridge`](host-bridge/README.md) | `host-bridge` (`local.host-bridge`) | 0.1.1: local authenticated Unix socket bridge exposing 52 allowlisted runtime RPC methods (incl. controlled session rename/close), read-only SQLite session topology, macOS AX composer inspection/append, and a hideable icon-only `link` status bar item (Orca 1.4.305+) |

## Validation & Installation

```bash
# Offline & Orca CLI validation (run from repo root)
node scripts/check-skills.mjs --strict

# Native Orca plugin manifest validation
/Applications/Orca.app/Contents/Resources/bin/orca plugin validate ./orca-plugins/<plugin-name>/plugin --json
```
