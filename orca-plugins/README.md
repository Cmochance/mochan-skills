# `orca-plugins/` — Local Plugins for Orca Desktop

This directory houses local plugins built for **Orca Desktop** (`>= 1.4.305`) inside `mochan-skills`.

Orca Desktop plugins are installed through the Orca CLI (`orca plugin install <dir>`) rather than the `@cmochance/mochan-skills` npm skill package (`orca-plugins/` is explicitly excluded from the npm tarball).

## Directory Layout Convention

Orca Desktop hashes the entire plugin root directory during `orca plugin inspect` / `install` / `dev load` (skipping only `.git`, `.orca`, and `node_modules`) and enforces hard ceilings of `MAX_PLUGIN_FILES = 2000` and `MAX_PLUGIN_TOTAL_BYTES = 50 MiB`.

```text
orca-plugins/
├── mochan-bar/plugin/      # Unified Mochan Bar plugin root (orca-plugin.json, src/, fonts/, panel/{linear-issues,workflow-relay}/)
├── quota-bar/rust/         # Quota Bar Rust backend crate (`quota-bar-probe`, bin/ gitignored)
├── linear-issues/rust/     # Linear Issues Rust backend crate (`linear-issues-probe`, bin/ gitignored)
├── host-bridge/rust/       # Host Bridge & Workflow Relay Rust crate (`host-bridge-probe` + `workflow-relay-probe`, bin/ gitignored)
├── workflow-relay/         # Workflow Relay right-sidebar panel sources & build script
└── update-advisor/         # Standalone Update Advisor plugin + Rust backend crate
```

- Always pass `orca-plugins/<plugin-name>/plugin` (NOT the parent directory) to `orca plugin validate` and `orca plugin install`.
- Plugin IDs must **not** begin with the reserved `orca-` prefix (all `orca-*` IDs are reserved for official Orca catalog plugins and rejected by both `scripts/check-skills.mjs` and `orca plugin install`).

## Plugins

| Plugin | ID | Description |
| :--- | :--- | :--- |
| [`mochan-bar`](mochan-bar/README.md) | `mochan-bar` (`local.mochan-bar`) | 0.2.0: unified status bar, sidebar & runtime plugin combining [`quota-bar`](quota-bar/README.md) (4 left quota/E2B items + right focused-session badge + macOS popover + display-sleep E2B protection), [`linear-issues`](linear-issues/README.md) (right summary badge + `project-issues` sidebar panel), [`workflow-relay`](workflow-relay/README.md) (right relay stage badge + `workflow-relay` real-time flowchart sidebar panel backed by `workflow-relay-probe`), and headless [`host-bridge`](host-bridge/README.md) (`0600` local Unix socket daemon, defaults `bridgeEnabled: false` / `bridgeAllowMutatingRpc: false`) |
| [`update-advisor`](update-advisor/README.md) | `update-advisor` (`local.update-advisor`) | Local update signals, release summaries, weighted tag preferences and a rocket badge (Orca 1.4.305+) |

## Validation & Installation

```bash
# Offline & Orca CLI validation (run from repo root)
node scripts/check-skills.mjs --strict

# Native Orca plugin manifest validation
/Applications/Orca.app/Contents/Resources/bin/orca plugin validate ./orca-plugins/mochan-bar/plugin --json
/Applications/Orca.app/Contents/Resources/bin/orca plugin validate ./orca-plugins/update-advisor/plugin --json
```
