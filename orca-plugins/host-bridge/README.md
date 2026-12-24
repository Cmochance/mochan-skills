# `host-bridge` — Orca Desktop Local Capability Bridge Plugin

Local Orca Desktop (`>= 1.4.305`) `trusted-worker` plugin (`0.1.1`) providing an authenticated `0600` local Unix Domain Socket bridge (`host-bridge-probe serve`) and a right-sidebar diagnostic panel — without modifying `Orca.app`, patching `app.asar`, or enabling CDP debugging ports.

## Architecture & Three Channels

- **Channel A · Allowlisted Runtime RPC (`52` methods = `32` read-only + `20` mutating)**: Connects to `$ORCA_USER_DATA_PATH/orca-runtime.json` only after `symlink_metadata` + `0600`/`0700` owner checks on the metadata file, parent directory, and Unix socket endpoint. Explicitly denies sensitive prefixes/keywords (`secrets.*`, `browser.*`, `files.*`, `*token*`, `*apikey*`, etc.), excludes all terminal screen/preview/log methods (`terminal.list`, `terminal.show`, `terminal.read`, `plugins.getLogs`), enforces strict parameter validation for `ui.set` (9-field schema), `agentSession.rename`, and `agentSession.close` (raw `8..=128`-char session IDs, no `term_` prefix, no control/bidi characters in titles), projects `status.get`/`ui.*`/`agentSession.rename`/`agentSession.close` responses to minimal allowlisted fields, recursively strips sensitive and screen-content keys (`preview`, `scrollback`, `rawOutput`, `*token*`, `*secret*`, etc.), and normalizes unknown upstream errors to `runtime_error`.
- **Channel B · Read-Only Session Topology (`profile-state.db`)**: Dynamically resolves `activeProfileId` from `orca-profile-index.json` on every check, opens `profile-state.db` with `SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;`, and reports workspace/group/layout/tab topology while enforcing dual-layer `executionHostId == "local"` and valid RFC 4122 leaf UUID equality for native chat targets.
- **Channel C · macOS Accessibility (`AXUIElement`) Inspection & Guarded Draft Append**: `ax.inspectComposer` is strictly read-only (zero `AXUIElementSetAttributeValue` calls) and returns structural metadata only (zero draft plaintext). `ax.appendToComposer` is serialized by an in-process mutex (`bridge_busy` on contention), enforces strict 3-way draft classification (rejecting unknown roles/truncation/read errors with `rich_draft_preserve_guard`), strips confirmed empty placeholders, and performs a two-stage focus + zero-length end-of-draft selection verification before sending keystrokes on rich drafts with pills.
- **Resident Status Bar (`D2 = 1`)**: Declares minimal `settings:own` capability and a hideable right-aligned icon-only `link` status bar item (`showStatusBar`, default `true`, no `"Bridge"` text label; maps runtime state to `neutral`/`warning`/`danger` tones and hover tooltips) that keeps the worker warm without declaring any `hooks`.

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

codesign --verify --verbose=2 orca-plugins/host-bridge/bin/host-bridge-probe
./orca-plugins/host-bridge/bin/host-bridge-probe doctor --json
/Applications/Orca.app/Contents/Resources/bin/orca plugin validate ./orca-plugins/host-bridge/plugin --json
node --test tests/orca-host-bridge-worker.test.mjs tests/orca-host-bridge-panel.test.mjs tests/orca-plugins-check.test.mjs
```

## Post-Merge Installation & Target Acceptance (Main Repository Only)

1. Build and symlink the probe binary from the main repository:
   ```bash
   git pull --ff-only
   make install-host-bridge
   # Or offline: make E2B_FLAGS=--force-local install-host-bridge
   ```
2. Inspect capabilities and approve the plugin fingerprint before enabling:
   ```bash
   orca plugin inspect "$(pwd)/orca-plugins/host-bridge/plugin" --json
   orca plugin install "$(pwd)/orca-plugins/host-bridge/plugin" --json
   orca plugin install "$(pwd)/orca-plugins/host-bridge/plugin" --approve <fingerprint>
   ```
3. Verify `host-bridge-probe doctor --json`, open the right-sidebar **Host Bridge** panel and click **Ping RPC**, toggle **Show status bar item** off to confirm background `call` stays live while the badge hides, test synthetic plain/pill composer append + focus-loss rejection in an empty test chat, and disable the plugin to verify child process and socket cleanup within 2 seconds.
