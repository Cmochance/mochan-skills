# `host-bridge` — Orca Desktop Local Capability Bridge Backend

Rust backend crate shipping two sibling binaries inside the unified [`mochan-bar`](../mochan-bar/README.md) Orca Desktop (`>= 1.4.305`) `trusted-worker` plugin:
- `host-bridge-probe`: authenticated `0600` local Unix Domain Socket bridge (`host-bridge-probe serve`) without modifying `Orca.app`, patching `app.asar`, enabling CDP debugging ports, or adding sidebar/status-bar chrome.
- `workflow-relay-probe`: read-only Workflow Relay topology, session tail, and jump helper backing the [`workflow-relay`](../workflow-relay/README.md) right-sidebar panel (built & installed alongside `host-bridge-probe`; does not expand `host-bridge-probe`'s external 52-method `RPC_POLICY_TABLE` or default-off bridge settings).

## Architecture & Three Channels

- **Channel A · Allowlisted Runtime RPC (`52` methods = `32` read-only + `20` mutating)**: Connects to `$ORCA_USER_DATA_PATH/orca-runtime.json` only after `symlink_metadata` + `0600`/`0700` owner checks on the metadata file, parent directory, and Unix socket endpoint. Explicitly denies sensitive prefixes/keywords (`secrets.*`, `browser.*`, `files.*`, `*token*`, `*apikey*`, etc.), excludes all terminal screen/preview/log methods (`terminal.list`, `terminal.show`, `terminal.read`, `plugins.getLogs`), enforces strict parameter validation for `ui.set` (9-field schema), `agentSession.rename`, and `agentSession.close` (raw `8..=128`-char session IDs, no `term_` prefix, no control/bidi characters in titles), projects `status.get`/`ui.*`/`agentSession.rename`/`agentSession.close` responses to minimal allowlisted fields, recursively strips sensitive and screen-content keys (`preview`, `scrollback`, `rawOutput`, `*token*`, `*secret*`, etc.), and normalizes unknown upstream errors to `runtime_error`.
- **Channel B · Read-Only Session Topology (`profile-state.db`)**: Dynamically resolves `activeProfileId` from `orca-profile-index.json` on every check, opens `profile-state.db` with `SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;`, and reports workspace/group/layout/tab topology while enforcing dual-layer `executionHostId == "local"` and valid RFC 4122 leaf UUID equality for native chat targets.
- **Channel C · macOS Accessibility (`AXUIElement`) Inspection & Guarded Draft Append**: `ax.inspectComposer` is strictly read-only (zero `AXUIElementSetAttributeValue` calls) and returns structural metadata only (zero draft plaintext). `ax.appendToComposer` is serialized by an in-process mutex (`bridge_busy` on contention), enforces strict 3-way draft classification (rejecting unknown roles/truncation/read errors with `rich_draft_preserve_guard`), strips confirmed empty placeholders, and performs a two-stage focus + zero-length end-of-draft selection verification before sending keystrokes on rich drafts with pills.
- **Headless Lifecycle in `mochan-bar`**: Managed inside `orca-plugins/mochan-bar/plugin/src/bridge-worker.mjs` with no sidebar panel and no status bar item. Both `bridgeEnabled` and `bridgeAllowMutatingRpc` default to `false` on first launch (least privilege) until explicitly configured.

## Same-OS-UID Trust Model

The `0700` state directory, `0600` `bridge-runtime.json` and `bridge-v1.sock` (falling back to `/tmp/orca-hb-<euid>/hb-<hash>.sock` when `<state_dir>/bridge-v1.sock` is `>= 96` bytes), kernel `peer_uid == geteuid()` checks, and per-instance random 32-byte `authToken` enforce **cross-OS-user isolation** and block sandboxed frames or cross-protocol blind requests. Because any non-sandboxed process running under the same OS UID already has direct access to `$ORCA_USER_DATA_PATH`, `enabled` and `allowMutatingRpc` are centralized policy gates for bridge clients rather than a multi-tenant cryptographic sandbox against arbitrary same-UID processes.

## Build & Worktree Verification

Run from the repository root or linked worktree (never run `make install-*` inside a linked worktree; pass `E2B_FLAGS=--force-local` to run 100% locally without E2B):

```bash
make check-host-bridge
make test-host-bridge
make build-host-bridge
# Offline / local-only alternative:
# make E2B_FLAGS=--force-local build-host-bridge

codesign --verify --verbose=2 orca-plugins/host-bridge/bin/host-bridge-probe orca-plugins/host-bridge/bin/workflow-relay-probe
./orca-plugins/host-bridge/bin/host-bridge-probe doctor --json
./orca-plugins/host-bridge/bin/workflow-relay-probe snapshot --json
/Applications/Orca.app/Contents/Resources/bin/orca plugin validate ./orca-plugins/mochan-bar/plugin --json
node --test tests/orca-mochan-bar-worker.test.mjs tests/orca-host-bridge-worker.test.mjs tests/orca-workflow-relay-worker.test.mjs tests/orca-workflow-relay-panel.test.mjs tests/orca-plugins-check.test.mjs
```

## Post-Merge Installation & Target Acceptance (Main Repository Only)

1. Build and symlink the probe binaries from the main repository:
   ```bash
   git pull --ff-only
   make install-mochan-bar
   # Or offline: make E2B_FLAGS=--force-local install-mochan-bar
   ```
2. Inspect capabilities and approve the unified `mochan-bar` plugin fingerprint before enabling:
   ```bash
   orca plugin inspect "$(pwd)/orca-plugins/mochan-bar/plugin" --json
   orca plugin install "$(pwd)/orca-plugins/mochan-bar/plugin" --json
   orca plugin install "$(pwd)/orca-plugins/mochan-bar/plugin" --approve <fingerprint>
   ```
3. Restore `bridgeAllowMutatingRpc` first and `bridgeEnabled` second in Orca settings (both default to `false`), then verify `host-bridge-probe doctor --json` and confirm daemon + socket cleanup on disable.
