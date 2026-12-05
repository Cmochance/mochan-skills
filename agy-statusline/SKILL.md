---
name: agy-statusline
description: >-
  Manage, customize, preview, and troubleshoot the custom Antigravity CLI (agy)
  statusline renderer. Use when the user asks to install, enable, disable,
  migrate, customize colors/themes/segments/thresholds, preview narrow-screen
  layout, debug missing fields, or extend the agy-cli status bar.
---

# agy-statusline — Custom Antigravity CLI Statusline

Single-binary Rust statusline renderer and management CLI for `agy` (`bin/agy-statusline`, built from `rust/` via `make install-statusline` and symlinked to `~/.local/bin/agy-statusline`), including an optional animated Gemini pixel pet (`rust/src/pet.rs`).

> **Config precedence**: `AGY_STATUSLINE_CONFIG` env var → `config.local.json` alongside this `SKILL.md` (template: [config.example.json](./config.example.json), gitignored) → `<AGY_DATA_DIR>/statusline.json` → built-in `tokyo-night` defaults.

## 1. CLI Quick Reference

Invoke `agy-statusline` directly as a standalone command (avoid chaining `&&`, pipes, or env prefixes on commands that require `BypassSandbox: true`, so prefix auto-approval stays intact):

```bash
# Pure sandbox (BypassSandbox: false)
agy-statusline preview
agy-statusline preview --scenario working
agy-statusline preview --scenario narrow --width 64 --no-pet
agy-statusline preview --from-debug
agy-statusline pet status
agy-statusline pet demo --species all --static

# Toggle or customize Gemini pixel mascot (writes config.local.json / active config)
agy-statusline pet off             # Disable pet (back to clean 1-line bar)
agy-statusline pet on              # Re-enable pet
agy-statusline pet toggle          # Flip pet on/off
agy-statusline pet species prism   # gemini (purple pixel cat) | prism (rainbow aurora)
agy-statusline pet style inline    # pixel (5-row TrueColor) | inline (1-line) | ascii (5-row)
agy-statusline pet align right     # right (default, flush with bar right edge) | left
agy-statusline pet position below  # above (default) | below
agy-statusline pet name Gemini     # custom bubble name (pass --clear to reset)

# Writes outside active workspace or touches ~/.gemini/antigravity-cli/ (BypassSandbox: true)
agy-statusline init-config
agy-statusline status
agy-statusline doctor
agy-statusline install
agy-statusline uninstall          # sets enabled=false; pass --remove to delete block
```

(Fallback if `~/.local/bin` is not on `PATH`: `~/.gemini/config/skills/agy-statusline/bin/agy-statusline <subcmd>`)

## 2. Standard Workflows

### Build, Install, or Migrate
1. In the main repository root, run `make install-statusline` (runs E2B `fmt + clippy + test`, builds and ad-hoc codesigns native `agy-statusline/bin/agy-statusline`, and atomically symlinks `~/.local/bin/agy-statusline`).
2. Run `agy-statusline install` (automatically backs up `settings.json` preserving mode `0600` and existing `statusLine` keys like `padding`/`stack_with_default`, writes `statusLine.command`, and archives any legacy standalone `~/.gemini/antigravity-cli/statusline.py` to `.legacy.bak`; pass `--link-legacy` to symlink `<data-dir>/statusline.py` instead).
3. Run `agy-statusline doctor` to verify JSON validity, shell command resolution (`sh -c`), cold-start latency, and `quota_snapshot.json` health.

### Customize Style, Segments, or Thresholds
1. If `config.local.json` does not exist yet, run `agy-statusline init-config`.
2. Edit `config.local.json`:
   - Supported top-level keys: `theme` (`tokyo-night` | `minimal` | `plain`), `no_color`, `separator`, `left_segments` (`path`, `worktree`), `right_segments` (`permission`, `model`, `context`, `cache`, `quota`), `path`, `worktree` (`icon`, `show_dirty`, `label` = `branch` | `name`, `auto_detect_from_transcript`, `auto_prefix`), `cache` (`icon`, `style` = `percent` | `tokens` | `both`, `hide_when_empty`), `permission`, `thresholds` (incl. optional `context_compact_hint_pct`, e.g. `75` to show `✂` when context exceeds threshold; `0` disables), `quota`, `layout`, `pet` (`enabled`, `species` = `gemini` | `prism`, `style` = `pixel` | `inline` | `ascii`, `position` = `above` | `below`, `align` = `right` | `left`, `name`, `show_bubble`, `animate`), `colors`.
   - Valid `colors` slot keys (256-color int `0..255` or SGR ANSI string): `path`, `wt_linked`, `wt_main`, `sep`, `model`, `muted`, `green`, `amber`, `red`, `sky`, `teal`, `yellow`.
   - One-shot session toggle: set `AGY_STATUSLINE_PET=0` (or `off`) to temporarily hide the pet without modifying config, or `AGY_STATUSLINE_PET=1` to force it on.
3. Verify visually with `agy-statusline preview --scenario all` (and test `--width 60` for narrow terminals).

### Troubleshoot Missing Fields (`--`) or Layout Overflow
1. Run `agy-statusline doctor` first to rule out broken paths, permissions, or malformed config.
2. If an `agy` payload field changed or shows `--`, ask the user to run `agy` briefly with `AGY_STATUSLINE_DEBUG=1` (dumps raw stdin JSON to `/tmp/agy-statusline-debug.json` with `0600` permissions), then run `agy-statusline preview --from-debug`.
3. Read [references/payload-schema.md](./references/payload-schema.md) to compare incoming JSON keys against current extractors before patching `rust/src/render.rs` or `rust/src/worktree.rs`.

### Extend with New Segments
1. Read [references/payload-schema.md](./references/payload-schema.md) and `rust/src/render.rs`.
2. Add the new segment builder, register it in `build_left` / `build_right` and `config.example.json`, and add Rust tests in `rust/tests/`.
3. Run `make build-statusline` (or `make test-statusline`) and `agy-statusline doctor` to verify correctness and latency.

## 3. Hard Rules

1. **Hot-path performance**: Hot-path modules (`rust/src/{text,fs_util,config,worktree,pet,render}.rs`) MUST maintain **zero subprocess calls** (never spawn `git`) and **zero network requests**; cold-start render time must stay well under 10ms (target `≤ 3ms`).
2. **Clean stdout**: Never print warnings or debug text to `stdout`; all failures degrade silently to `--` or empty segments, and every emitted line (single-line bar or optional multi-line pet block) must fit strictly within `terminal_width`.
3. **Safe `settings.json` writes**: Always mutate `~/.gemini/antigravity-cli/settings.json` through `agy-statusline install` / `uninstall` (strict JSON parse + `.bak` backup + atomic `os.replace`), never hand-overwrite.
4. **Preserve `agy-stats` contract**: Keep `<data_dir>/cache/quota_snapshot.json` format (`{"updated_at": ..., "quota": ...}`) backward-compatible unless explicitly updating `agy-stats` together.
