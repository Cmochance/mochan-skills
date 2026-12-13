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
| [`quota-bar`](quota-bar/README.md) | `quota-bar` (`local.quota-bar`) | Left status items for 4 Antigravity quota pools, the actual model route, 2 Codex windows and Kiro credits. Click the model badge on macOS for per-account suffix statistics. |
| [`linear-issues`](linear-issues/README.md) | `linear-issues` (`local.linear-issues`) | Right-sidebar panel and right status bar summary showing project-scoped open Linear issues with one-click worktree/agent actions and GraphQL/CLI fallback |
| [`update-advisor`](update-advisor/README.md) | `update-advisor` (`local.update-advisor`) | Local update signals, release summaries, weighted tag preferences and a rocket badge (Orca 1.4.305+) |

## Validation & Installation

```bash
# Offline & Orca CLI validation (run from repo root)
node scripts/check-skills.mjs --strict

# Native Orca plugin manifest validation
/Applications/Orca.app/Contents/Resources/bin/orca plugin validate ./orca-plugins/<plugin-name>/plugin --json
```
