<p align="center">
  <img src="assets/hero.png" alt="mochan-skills — Rust-First Agent Harness · Plugins · Hooks · Skills" width="100%" />
</p>

<p align="center">
  <strong>Language:</strong>
  <a href="README.md"><strong>English</strong></a> |
  <a href="README.zh-CN.md">简体中文</a>
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT*-blue.svg" alt="MIT License (see NOTICE for MPL-2.0 files)" /></a>
  <img src="https://img.shields.io/badge/Rust-1.88%2B%20(2024)-DEA584?logo=rust&logoColor=white" alt="Rust 1.88+ Edition 2024" />
  <a href="https://github.com/Cmochance/mochan-skills/actions/workflows/ci.yml"><img src="https://github.com/Cmochance/mochan-skills/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="SECURITY.md"><img src="https://img.shields.io/badge/AgentShield-Offline%205--Surface-2ea44f" alt="AgentShield Offline 5-Surface Audit" /></a>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Antigravity-Primary%20Native-BB9AF7" alt="Antigravity Primary Native" />
  <img src="https://img.shields.io/badge/Claude%20Code-Skills%20%2B%20MCP-7AA2F7" alt="Claude Code Skills + MCP" />
  <img src="https://img.shields.io/badge/Codex%20%26%20Cursor-MCP%20%2B%20Selected-7DCFFF" alt="Codex and Cursor" />
  <a href="https://github.com/Cmochance/mochan-skills/commits/main"><img src="https://img.shields.io/github/last-commit/Cmochance/mochan-skills?style=flat" alt="Last commit" /></a>
</p>

<p align="center">
  <a href="#quick-start">Quick Start</a> ·
  <a href="#component-catalog">Catalog</a> ·
  <a href="#architecture--principles">Architecture</a> ·
  <a href="#platform--harness-support">Compatibility</a> ·
  <a href="#security--quality-gates">Security</a> ·
  <a href="#attribution--license">License</a>
</p>

---

# mochan-skills

A **Rust-first** collection of plugins, lifecycle hooks, safety guardrails, cross-agent memory, terminal observability tools, and engineering skills — built natively for **Antigravity CLI (`agy`)**, with portable skills and `ecc.memory.v1` MCP support for **Claude Code**, **Codex**, and **Cursor**.

```text
search-first -> worktree -> tdd -> guardrails -> adaptive-review -> anti-stall -> memory & instincts
```

> **Two-layer separation**: every component keeps reusable methods and source code public (`SKILL.md`, `rules/`, `config.example.*`), while instance IDs, paths, and credentials stay strictly in gitignored `config.local.*` files.

## At a Glance

| Layer | Count | What It Gives You |
| :--- | ---: | :--- |
| **Native Plugins (`agy`)** | 6 | `SessionStart` / `PreToolUse` / `Stop` lifecycle hooks + optional `AGENTS.md` rules |
| **Orca Desktop Plugins** | 2 | Local Orca Desktop plugins under [`orca-plugins/`](orca-plugins/README.md) (`mochan-bar` 0.2.0 unified plugin combining provider quotas, E2B cloud credits with display-sleep protection, OpenCode/Antigravity/session telemetry, `linear-issues` & `workflow-relay` right-sidebar panels, and headless `host-bridge` daemon · `update-advisor` recommendations; 4 Rust probe crates, excluded from npm tarball) |
| **Standalone Skills** | 20 | 11 Rust CLI skills · 3 script-backed CLIs · 6 workflow & domain knowledge packs *(23 `SKILL.md` total)* |
| **Rust Packages** | 22 | Self-contained `edition = "2024"` crates (`MSRV 1.88`), cloud-first E2B checks with local fallback |
| **Specialized Agents** | 2 | Curated read-only `security-reviewer` & `build-error-resolver` (1× rate, concurrency ≤ 2) |
| **npm Packages** | 1 + 5 | `@cmochance/mochan-skills` + 5 prebuilt platform `optionalDependencies` *(zero `postinstall`)* |
| **Security & Quality Gates** | 4 | `check-skills` · `check-npm` / `test-npm` · offline 5-surface `audit-agentshield` · `audit-supply-chain` |
| **Archived Modules** | 9 | Historical references kept under `archived/` (never auto-loaded) |

---

## Quick Start

### Prerequisites

- **OS**: macOS (`arm64` / `x64`), Linux (`x64` / `arm64`), or Windows (`x64` preview subset — see [Platform & Harness Support](#platform--harness-support))
- **Node.js**: `18+` (required for `@cmochance/mochan-skills` npm CLI, `scripts/check-skills.mjs`, `scripts/audit-security.mjs`, and `scripts/e2b-build.mjs`)
- **Rust** *(source build only)*: `1.88+` (`cargo`, edition 2024) — not required when installing prebuilt npm binaries
- **Host CLI**: Antigravity CLI (`agy`) for native plugins, and/or Claude Code / Codex / Cursor for portable skills & MCP
- **Optional**: Python `3.10+` (`linear-index`, `x-post-reader`, `tri-orchestrator` MCP server); `twitter-cli` for `x-search` primary channel and system `curl` for optional `xai` fallback (npm users configure `~/.config/x-search/config.local.json` or `--config`); `libsqlite3` on Linux for `agy-stats`; E2B CLI + `E2B_API_KEY` (`make e2b-templates`) only if offloading Linux `fmt`/`clippy`/`test` to the cloud (see [`docs/e2b-build.md`](docs/e2b-build.md))

### Option 1: Install via npm (Prebuilt Binaries, Zero `postinstall`)

[`@cmochance/mochan-skills`](package.json) distributes prebuilt native binaries through 5 per-platform `optionalDependencies` (`darwin-arm64`, `darwin-x64`, `linux-x64`/`linux-arm64` `glibc`, `win32-x64`) with **no `postinstall` scripts** (compatible with `--ignore-scripts`). Published on `v*` tags via [`.github/workflows/release.yml`](.github/workflows/release.yml) with npm OIDC Trusted Publishing (`--provenance`).

```bash
# Selective installer via npx (copies into persistent user dirs & preserves config.local.*)
npx @cmochance/mochan-skills list
npx @cmochance/mochan-skills install --profile core --dry-run
npx @cmochance/mochan-skills install --profile core
npx @cmochance/mochan-skills install adaptive-review ecc-ref tdd-workflow --target agy,claude
npx @cmochance/mochan-skills update
npx @cmochance/mochan-skills uninstall <module...>    # or --all (keeps config.local.*, passphrase.local.* & *.jsonl)
npx @cmochance/mochan-skills doctor                   # and `which <binary>`

# Or install globally to expose `mochan-skills` + 13 standalone Rust CLIs on PATH:
# agy-wt · agy-audit · agy-statusline · agy-stats · ar-route · agy-memory-vault · agy-instincts · session-archive · ecc-ref · ui-atlas · app-pitfalls · dot-bridge · x-search
npm install -g @cmochance/mochan-skills
```

Profiles: `core` · `portable` · `plugins` · `cli` · `docs` · `all` (defined in [`manifests/modules.json`](manifests/modules.json)). Binaries install inside each module's own `bin/` directory (`<plugin>/bin/` or `<skill>/bin/`) so tools resolve their own `config.local.*` without cross-module collisions. When invoked via `npm install -g` shims without running `mochan-skills install`, `ui-atlas` and `app-pitfalls` fall back to their bundled package resources via `UI_ATLAS_SKILL_ROOT` / `APP_PITFALLS_SKILL_ROOT` (while `mochan-skills install <module>` registers `SKILL.md` in your harness skills directory and preserves `config.local.json`). On macOS `arm64`, binary updates always unlink the old inode and re-apply `/usr/bin/codesign`; on Windows, staged plugin `hooks.json` paths rewrite to `.exe` and launchers generate `.cmd`/`.ps1` wrappers (no admin symlink permission needed).

### Option 2: Build from Source

Clone once into a permanent location (symlinks and plugin builds resolve against the main repository):

```bash
git clone https://github.com/Cmochance/mochan-skills.git
cd mochan-skills
```

### Choose Only What You Need

> [!TIP]
> **No E2B account?** By default, `make check-*` / `test-*` / `install-*` delegate Linux checks to E2B templates before linking locally. Pass `E2B_FLAGS=--force-local` (e.g., `make install-anti-stall E2B_FLAGS=--force-local` or `export E2B_FLAGS=--force-local`) to build and test **100% locally** with your installed Rust toolchain.

#### A. Native Antigravity Plugins (Hooks + Rules)

Build the native Rust hook binary (when applicable), validate strictly, and install into `~/.gemini/config/plugins/`:

```bash
# Example: install agy-anti-stall + agy-cli-modify together (v1.2.0+ resolves rule conflicts)
make install-anti-stall
agy plugin validate "$(pwd)/agy-anti-stall" --strict
agy plugin install "$(pwd)/agy-anti-stall"
agy plugin install "$(pwd)/agy-cli-modify"

# Other plugins: agy-context-audit, agy-guardrails, agy-worktree, tri-orchestrator
make install-context-audit  && agy plugin install "$(pwd)/agy-context-audit"
make install-guardrails     && agy plugin install "$(pwd)/agy-guardrails"
make install-worktree       && agy plugin install "$(pwd)/agy-worktree"
make install-readonly-guard && agy plugin install "$(pwd)/tri-orchestrator"
```

#### B. Rust CLI + Skill Modules

Each `make install-*` compiles the release binary into `<module>/bin/` (with atomic inode replacement + adhoc `codesign` on Apple Silicon) and symlinks it into `~/.local/bin/`:

```bash
make install-statusline       # -> ~/.local/bin/agy-statusline
make install-stats            # -> ~/.local/bin/agy-stats
make install-adaptive-review  # -> ~/.local/bin/ar-route
make install-memory-vault     # -> ~/.local/bin/agy-memory-vault
make install-instincts        # -> ~/.local/bin/agy-instincts
make install-ecc-ref          # -> ~/.local/bin/ecc-ref
make install-ui-atlas         # -> ~/.local/bin/ui-atlas
make install-app-pitfalls     # -> ~/.local/bin/app-pitfalls
make install-dot-bridge       # -> ~/.local/bin/dot-bridge
make install-x-search         # -> ~/.local/bin/x-search
make install-session-archive  # -> ~/.local/bin/session-archive

# Register skill directories in Antigravity CLI (repeat for the ones you use)
mkdir -p ~/.gemini/config/skills
ln -sfn "$(pwd)/agy-statusline" ~/.gemini/config/skills/agy-statusline
ln -sfn "$(pwd)/agy-stats"      ~/.gemini/config/skills/stats
```

#### C. Pure Knowledge & Script Skills

```bash
# Antigravity CLI
mkdir -p ~/.gemini/config/skills
ln -sfn "$(pwd)/tdd-workflow" ~/.gemini/config/skills/tdd-workflow

# Claude Code
mkdir -p ~/.claude/skills
ln -sfn "$(pwd)/tdd-workflow" ~/.claude/skills/tdd-workflow

# Script-backed CLIs (also symlink the executable)
mkdir -p ~/.local/bin
ln -sfn "$(pwd)/linear-index/scripts/linear-idx" ~/.local/bin/linear-idx
ln -sfn "$(pwd)/x-post-reader/scripts/x-read"    ~/.local/bin/x-read
ln -sfn "$(pwd)/agy-canvas/scripts/agy-canvas"   ~/.local/bin/agy-canvas
```

### Local Configuration Convention

1. Copy any `config.example.*` to `config.local.*` beside it (and `passphrase.example.txt` to `passphrase.local.txt` where applicable) and fill in your local workspace/project IDs or paths. Both `config.local.*` and `passphrase.local.*` are gitignored.
2. Generated index files (`*.jsonl`) and compiled binaries (`*/bin/`) are never committed.
3. Verify your checkout at any time:

```bash
node scripts/check-skills.mjs --strict
make audit-agentshield
```

> [!IMPORTANT]
> Run `make install-*` **only from the main repository checkout** (never inside a linked `git worktree`). `Makefile` guards against installing symlinks that point into temporary worktree directories.

---

## Component Catalog

### 1. Runtime Plugins & Guardrails *(6 Native `agy` Plugins)*

| Plugin | Version | Lifecycle Hook | Stack | Summary | Install |
| :--- | :---: | :---: | :---: | :--- | :--- |
| [**`agy-cli-modify`**](agy-cli-modify/README.md) | `1.2.2` | `SessionStart` | Shell · Rules | `<40ms` first-frame workspace snapshot, light-task depth hint, symbol-skeleton & slicing rules, host-aware research Bot / `research` subagent routing, cross-shell command & flag-discovery hygiene, quiet-on-success builds. | `agy plugin install` |
| [**`agy-anti-stall`**](agy-anti-stall/README.md) | `0.3.0` | `PreInvocation` · `Stop` | Rust · Rules | Silent thinking isolation & progress-reporting rules + `<5ms` 0-token reverse tail-scan (`anti-stall-guard`) with deterministic 4-step silent-streak `PreInvocation` reminders and 5-gate `Stop` protection (incl. verified Orca `send`/`reply` handoffs & declarative approval). | `make install-anti-stall` |
| [**`agy-context-audit`**](agy-context-audit/README.md) | `0.1.0` | `SessionStart` | Rust · Skill | Zero-bloat periodic context/docs/MCP checkup: independent project & global 7-day Markdown timeline (`agy-audit`), auto-registers new repos as `never`, skips fresh global scope across repos. | `make install-context-audit` |
| [**`agy-guardrails`**](agy-guardrails/README.md) | `1.1.0` | `PreToolUse` | Rust · Rules | Blocks edits to existing linter/formatter/ignore configs (incl. Oxlint/Oxfmt), enforces a native HTML `<select>` UI ratchet, scans staged `git commit` diffs for secrets/`debugger`, and blocks AI commit attribution. | `make install-guardrails` |
| [**`agy-worktree`**](agy-worktree/README.md) | `1.0.0` | `PreToolUse` | Rust · Rules · Skill | Session-isolated `agy-wt` CLI, `worktree-guard` main-repo / `make install` / `--no-verify` protection, shared build cache recipes & 6-step closeout SOP. | `make install-worktree` |
| [**`tri-orchestrator`**](tri-orchestrator/README.md) | `1.3.0` | `PreToolUse` | Rust · Python MCP · Skill | Three-tier model routing (`tri-router`), `tri-readonly-guard` isolation, zero-pollution temp-index diffs, and `/swarm` parallel skill. | `make install-readonly-guard` |

### 2. Review, Testing & Security *(4 Modules)*

| Module | Stack | Summary | Install |
| :--- | :---: | :--- | :--- |
| [**`adaptive-review`**](adaptive-review/SKILL.md) | Rust · Skill · 2 Agents | 6-stage closed-loop code review (`Gate → Route → Review → Fix & Re-Test → Incremental Re-Review → Record`). Ships `ar-route` (13-lens routing, 0-token static scanner, R1/R2 cap, optional Web Gemini & native `Gemini.app` `file-hook` 3-slot `-1/-2/-3` pool `web-review`/`web-wait`/`web-release`/`web-archive` bridge) + `security-reviewer` & `build-error-resolver`. | `make install-adaptive-review` + symlink |
| [**`tdd-workflow`**](tdd-workflow/SKILL.md) | Pure Skill | `RED → GREEN → REFACTOR` workflow, 80% coverage target, untrusted `*.plan.md` safety checklist, and strict Local Checks vs. Target Acceptance discipline. | Symlink skill |
| [**`security-review`**](security-review/SKILL.md) | Pure Skill | Everyday defensive coding checklist (secrets, validation, injection, AuthZ/RLS, XSS/CSRF/SSRF, symlink/TOCTOU, supply chain). Pairs with `agy-guardrails`. | Symlink skill |
| [**`swarm-eval`**](swarm-eval/SKILL.md) | Pure Skill | Standardized multi-model blind evaluation & multi-lens read-only parallel audit protocol over Antigravity native `/swarm` (real-time model lookup, isolated temp report dir, board anti-contamination, immediate dismissal, baseline source-code verification & 5-axis rubric). | Symlink skill (agy) |

### 3. Memory, Learning & Reference Atlas *(6 Rust CLIs)*

| Module | Stack | Summary | Install |
| :--- | :---: | :--- | :--- |
| [**`agy-memory-vault`**](agy-memory-vault/README.md) | Rust · MCP · Skill | Cross-agent Markdown memory vault CLI & stdio MCP server (100% `ecc.memory.v1` compatible): `project/team/user` isolation, append-only safety, backlinks & `doctor`. | `make install-memory-vault` + symlink |
| [**`agy-instincts`**](agy-instincts/SKILL.md) | Rust · Skill | Zero-hook continuous learning (adapted from ECC `continuous-learning-v2`): incremental redacted transcript scan, single-turn extraction, `0.3–0.9` confidence scoring & vault export. | `make install-instincts` + symlink |
| [**`session-archive`**](session-archive/SKILL.md) | Rust · Skill | Cold/warm multi-agent session archiver (`session-archive`): structured secret redaction, non-overwriting `tar + zstd + age` passphrase-encrypted backups (text, hidden-dir screenshots/PDFs & Orca SQLite resume state with `restore --in-place`), macOS File Provider 0-byte eviction, 6-gate safe local pruning & local SQLite FTS5 search. | `make install-session-archive` + symlink |
| [**`ecc-ref`**](ecc-ref/SKILL.md) | Rust · Skill | Multi-source offline agent-harness atlas (default source: `affaan-m/ECC`). Progressive `L0 llms.txt → L1 ecc-ref find → L2 ecc-ref show` research-before-coding lookup. | `make install-ecc-ref` + symlink |
| [**`ui-atlas`**](ui-atlas/SKILL.md) | Rust · Skill · Atlas | Progressive UI controls, motion & 2D/3D graphics asset atlas (`L0 llms.txt → L1 ui-atlas find → L2 ui-atlas show` + `doctor`), bundling runnable entries & curated OSS catalog. | `make install-ui-atlas` + symlink |
| [**`app-pitfalls`**](app-pitfalls/SKILL.md) | Rust · Skill · KB | External desktop/browser app background invocation pitfalls KB (`L0 llms.txt → L1 app-pitfalls find → L2 app-pitfalls show`, dual-layer local `add` + repo `promote`) & macOS in-memory `<1ms` fake-lock / hidden-app `doctor`. | `make install-app-pitfalls` + symlink |

### 4. Observability & Productivity CLIs *(7 Modules)*

| Module | Stack | Summary | Install |
| :--- | :---: | :--- | :--- |
| [**`agy-statusline`**](agy-statusline/SKILL.md) | Rust · Skill | Single-binary `agy` status bar renderer & CLI: smart path shortening, Git/worktree sync, context usage, prompt cache hit rate, quota snapshot & optional animated Gemini pixel pet. | `make install-statusline` + `agy-statusline install` |
| [**`agy-stats`**](agy-stats/SKILL.md) | Rust · Skill (`/stats`) | Claude Code `/stats`-style usage analytics: GitHub-like activity heatmap, per-model token distribution, streaks, `--skills` stocktake & interactive TUI. | `make install-stats` + symlink as `stats` |
| [**`dot-bridge`**](dot-bridge/SKILL.md) | Rust · Skill | Orca-to-OpenAI-Dot bridge CLI (`<=1536B` locked short prompts, `6.3Astra Ultra` subagent mandate, native macOS AX reverse/tail-slice delivery with `orca computer` fallback, Linear watch, `linear-idx` Document/archive & worktree verification). | `make install-dot-bridge` + symlink |
| [**`agy-canvas`**](agy-canvas/SKILL.md) | Script · Skill | Thin loopback browser launcher wrapping Plan Canvas (paragraph-level plan annotation) and UI Canvas (viewport drag-and-tweak export). | Symlink `scripts/agy-canvas` + skill |
| [**`linear-index`**](linear-index/SKILL.md) | Python · Skill | Workspace-wide multi-team local Linear issue index (`linear-idx`): millisecond keyword/ID/state/milestone search, incremental upsert, archive sync & native Issue Document attachment/lossless fetch (`linear-idx doc`). | Symlink `scripts/linear-idx` + skill |
| [**`x-search`**](x-search/SKILL.md) | Rust · Skill | Read-only X (Twitter) search CLI (`x-search`): reuses `x-post-reader` isolated burner cookies, cross-process `flock`, 900s circuit breaker & non-blocking session `lease` (`--lease-token`, exit `4`), with optional xAI Responses `x_search` fallback and untrusted-data boundaries. | `make install-x-search` + symlink |
| [**`x-post-reader`**](x-post-reader/SKILL.md) | Python · Skill | Three-tier X (Twitter) reader (`x-read`): FxEmbed (single/`note_tweet`) → Jina Reader (`X Article`) → `twitter-cli` fallback with keychain isolation. | Symlink `scripts/x-read` + skill |

### 5. Domain Knowledge & Docs *(3 Pure Skills)*

| Module | Stack | Summary | Install |
| :--- | :---: | :--- | :--- |
| [**`Rust-Skill`**](Rust-Skill/README.md) | Pure Skill | Router-first Rust knowledge base: 17 sub-domains, `error-codes.md`, 265 idiomatic rules, 28 recipes, 18 examples, 37 design-pattern chapters *(MPL-2.0)* & templates. | Symlink skill |
| [**`reverse-engineering`**](reverse-engineering/SKILL.md) | Pure Skill | Authorized security research, defensive reverse engineering & CTF methodology router (binaries, mobile, web, firmware, crypto, pwn/patch-diff, LLM security, malware). All guardrail-bypass text stripped. | Symlink skill |
| [**`github-showcase`**](github-showcase/SKILL.md) | Pure Skill | Portable README & GitHub presentation workflow (`init` / `upgrade` / `sync`): 3-tier blueprints, bilingual parity, canonical SPDX `LICENSE` + `NOTICE`, templates, minimal CI, `1280×640` banner & link checker. | Symlink skill |

<details>
<summary><strong>Archived Components (9 modules under <code>archived/</code> — retained for reference, not loaded)</strong></summary>

| Module | Former Purpose |
| :--- | :--- |
| `archived/bilibili-compact-mcp` | Bilibili video info / subtitles / ASR / danmaku / comments MCP server |
| `archived/bilibili2mp3` | Extract Bilibili audio to MP3 with embedded CC subtitle lyrics (USLT/SYLT + LRC) |
| `archived/codex-e2e-test` | CDP-driven E2E/smoke test helper for Codex Desktop |
| `archived/merge-closeout` | Legacy step 0–6 merge closeout SOP (superseded by `agy-worktree`) |
| `archived/multi-pr-sop` | Stacked-PR + dual-tool review A–H SOP |
| `archived/plane-index` | Local Plane issue index (migrated back to Linear in `linear-index`) |
| `archived/release-flow` | Legacy release workflow SOP |
| `archived/tiered-review` | Legacy tiered review offloading discovery to Grok CLI (superseded by `adaptive-review`) |
| `archived/transfer-bug-recorder` | Codex desktop UI error classifier and bug log |

</details>

---

## Architecture & Principles

- **Rust-first hot paths**: Hooks, statusline rendering, transcript scanners, and diff routers compile to single native binaries with minimal startup latency and zero runtime interpreter overhead.
- **Self-contained crates**: Every Rust module manages its own `<module>/rust/Cargo.toml` and `Cargo.lock` (`agy-worktree/rust/` uses a 3-crate micro-workspace) — no forced global workspace lock.
- **Two-layer public/local boundary**: Reusable rules and source live in Git; machine-local settings and passphrases live strictly in `config.local.*` / `passphrase.local.*`; prebuilt binaries (`*/bin/`) stay out of Git.
- **Optional cloud build offloading**: `scripts/e2b-build.mjs` (installable globally from the main repo as `~/.local/bin/e2b-rust` via `make install-e2b-rust`) offloads Linux `fmt`/`clippy`/`test` for single crates and multi-crate Rust workspaces to E2B sandboxes with adaptive shared-cache/lock local fallback (pass `E2B_FLAGS=--force-local` or `--force-local` to stay 100% local; see [`docs/e2b-build.md`](docs/e2b-build.md)).
- **Evidence-first review loop**: Changes flow through deterministic 0-token checks before review via [`adaptive-review`](adaptive-review/SKILL.md) (see [`docs/review-tiers.md`](docs/review-tiers.md) for repository review tiers and concurrency rules).

<details>
<summary><strong>Repository Structure</strong></summary>

```text
mochan-skills/
├── assets/               # Hero banner (1280×640, also used for GitHub Social Preview)
├── docs/                 # On-demand repo references (E2B build, review tiers, README conventions)
├── .github/              # CI & multi-platform npm release workflows, templates
├── cli/                  # Zero-dep npm installer CLI (`mochan-skills`) & 13 native shims
├── manifests/            # Declarative module, binary, platform & profile manifest
├── npm/                  # 5 platform optionalDependency subpackage templates
├── scripts/
│   ├── check-skills.mjs  # SKILL.md frontmatter, budget, link & `agy plugin validate` gate
│   ├── audit-security.mjs# Offline 5-surface AgentShield + ECC supply-chain IOC runner
│   ├── npm-pack.mjs      # Manifest validation, tarball whitelist check & platform staging
│   ├── lib/e2b-workspace.mjs # Cross-repo Rust workspace/cache/archive/cargo-step helper
│   └── e2b-build.mjs     # Sized E2B cloud Rust CLI (`e2b-rust`) with shared-cache local fallback
├── tests/                # Hermetic node:test suite for the npm installer CLI
├── orca-plugins/         # Local Orca Desktop plugins (`mochan-bar` 0.2.0 unified plugin backed by `quota-bar`/`linear-issues`/`host-bridge` Rust crates + `workflow-relay` panel, plus `update-advisor`; excluded from npm)
├── agents-sync/          # Zero-resident macOS launchd / CLI rules sync daemon (`agents-sync-probe`, per-host global & repo `AGENTS.md` diff dispatch to `bot:curator`; excluded from npm)
├── orca-bot-watchdog/    # Zero-resident macOS launchd / CLI Orca bot watchdog & lock-free cross-bot relay CLI (`orca-bot-watchdog`, `orca-bot-relay`, read-only escalation & relay monitoring; excluded from npm)
├── agy-cli-modify/       # Plugin: SessionStart workspace snapshot & speed rules
├── agy-anti-stall/       # Plugin: Thinking isolation & progress rules + Rust PreInvocation & 5-gate Stop hook guard
├── agy-context-audit/    # Plugin: Dual-scope 7-day context audit SessionStart hook, CLI & skill
├── agy-guardrails/       # Plugin: Rust PreToolUse config, UI <select>, commit-secret & AI-attribution guards
├── agy-worktree/         # Plugin: Rust worktree lifecycle CLI & PreToolUse guard
├── tri-orchestrator/     # Plugin: 3-tier model router MCP & readonly-guard
├── adaptive-review/      # Rust `ar-route` + 6-stage review skill + 2 agents
├── agy-memory-vault/     # Rust `ecc.memory.v1` Markdown memory CLI + MCP server
├── agy-instincts/        # Rust zero-hook transcript learning CLI + skill
├── session-archive/      # Rust cold/warm session archiver (`age+zstd`, File Provider eviction, SQLite FTS5) + skill
├── ecc-ref/              # Rust offline multi-source harness atlas CLI + skill
├── ui-atlas/             # Rust UI/motion/graphics progressive lookup CLI + bundled atlas resources + skill
├── app-pitfalls/         # Rust external-app pitfalls KB (`builtin` + `local` overlay) & macOS `doctor` CLI + skill
├── agy-statusline/       # Rust statusline renderer + pixel pet CLI + skill
├── agy-stats/            # Rust `/stats` usage heatmap & token analytics CLI + skill
├── dot-bridge/           # Rust Orca-to-Dot bridge CLI (`<=1536B` prompt, Linear watch & verify) + skill
├── agy-canvas/           # Loopback Plan Canvas & UI Canvas wrapper + skill
├── linear-index/         # Python multi-team local Linear index CLI + skill
├── x-search/             # Rust read-only X (Twitter) search CLI (isolated burner + optional xAI) + skill
├── x-post-reader/        # Python 3-tier X (Twitter) reader CLI + skill
├── Rust-Skill/           # Rust router-first knowledge base (includes MPL-2.0 deep/)
├── reverse-engineering/  # Authorized security research & CTF methodology router
├── tdd-workflow/         # TDD + untrusted-plan verification skill
├── security-review/      # Defensive coding security checklist skill
├── swarm-eval/           # Standardized /swarm blind evaluation & multi-lens read-only audit skill
├── github-showcase/      # Portable README & GitHub showcase skill (init/upgrade/sync)
├── archived/             # 9 retired historical modules (not auto-loaded)
├── AGENTS.md             # Concise repository engineering guardrails & doc pointers
├── CONTRIBUTING.md       # Contribution workflow & verification checklist
├── SECURITY.md           # Security posture, hook boundaries & reporting
├── Makefile              # Unified check / test / build / install / audit targets
├── package.json          # `@cmochance/mochan-skills` root manifest (`files` whitelist, zero postinstall)
├── LICENSE               # Verbatim MIT License (primary repository license)
└── NOTICE                # Multi-license boundary (MPL-2.0 files) & upstream notices
```

</details>

---

## Platform & Harness Support

Capability labels below describe actual verified support rather than assumed feature parity.

| Operating System | Status | Notes |
| :--- | :---: | :--- |
| **macOS `arm64` / `x64`** | Primary verified (`arm64`) · CI cross-built (`x64`) | All 26 modules & 17 Rust binaries. Native Mach-O `--release` with atomic `rm -f` + adhoc `codesign`; includes APFS `F_GETPATH`, File Provider eviction & `.app` LaunchServices cleanup. |
| **Linux `x64` / `arm64`** | Verified (`x64` checks & CI) · CI native (`arm64`) | All 26 modules & 17 Rust binaries (`ubuntu-22.04` / `ubuntu-22.04-arm`). `agy-stats` requires system `libsqlite3` until bundled `rusqlite` lands. |
| **Windows `x64`** | Preview subset (`13/26` modules) | Ships `6/17` native `.exe` binaries (`anti-stall-guard`, `agy-guardrails`, `ar-route`, `ecc-ref`, `ui-atlas`, `app-pitfalls`), `linear-index`, and all 6 pure docs skills. Remaining Unix-dependent crates/scripts are migrating in per-module PRs (WSL supports full suite). |

| Agent Harness | Status | Supported Components | Limitation |
| :--- | :---: | :--- | :--- |
| **Antigravity CLI (`agy`)** | Primary native | All 6 plugins, hooks, rules, 16 Rust packages & 23 `SKILL.md` | Full lifecycle tested on `agy 1.5.x`. |
| **Orca Desktop** | Native local plugins | Unified [`orca-plugins/mochan-bar`](orca-plugins/mochan-bar/README.md) (integrates [`quota-bar`](orca-plugins/quota-bar/README.md) `quota-bar-probe`, [`linear-issues`](orca-plugins/linear-issues/README.md) `linear-issues-probe` right-sidebar panel + status bar, [`workflow-relay`](orca-plugins/workflow-relay/README.md) `workflow-relay-probe` right-sidebar flowchart + status badge, and headless [`host-bridge`](orca-plugins/host-bridge/README.md) `host-bridge-probe`) · [`orca-plugins/update-advisor`](orca-plugins/update-advisor/README.md) (`update-advisor-probe`) | Requires Orca `>= 1.4.305`; install via `orca plugin install` (excluded from npm package). Standalone zero-resident [`agents-sync`](agents-sync/README.md) & [`orca-bot-watchdog`](orca-bot-watchdog/README.md) (shipping `orca-bot-watchdog` + lock-free cross-bot relay CLI `orca-bot-relay`) run via macOS `launchd` / CLI. |
| **Antigravity 2.0 / IDE** | Compatible (plugins & rules) | Plugins, hooks (`CHX-45` multi-`appDataDir` resolution), skills | Terminal-only statusline & TUI stats target CLI. |
| **Claude Code** | Partial (portable) | Pure skills, `linear-index`, `x-search`, `x-post-reader`, `session-archive`, `agy-memory-vault` MCP | `agy` native plugin `hooks.json` schema is not loaded directly. |
| **Codex / Cursor** | Partial (portable) | `agy-memory-vault` (`ecc.memory.v1` stdio MCP), `session-archive`, `x-search` & selected Markdown skills | Host-specific hooks and `agy` transcript scanners do not apply. |

---

## Security & Quality Gates

Every PR and push to `main` runs deterministic, zero-dependency checks (see [`.github/workflows/ci.yml`](.github/workflows/ci.yml) and [`SECURITY.md`](SECURITY.md)):

```bash
# 1. Validate SKILL.md YAML frontmatter, 500-char description budget, relative links & native agy plugins (when agy is on PATH)
node scripts/check-skills.mjs --strict

# 2. Offline 5-surface AgentShield static audit (secrets, wildcard perms, hook injection, unpinned MCP, prompt injection)
make audit-agentshield

# 3. Validate npm manifest, run installer CLI unit tests & verify tarball whitelist (dry-run)
npm test && make check-npm

# 4. Supply-chain IOC scan (local only — requires affaan-m/ECC mirror via `ecc-ref sync` or ECC_REF_ROOT)
make audit-supply-chain
```

<details>
<summary><strong>Full <code>Makefile</code> Target Reference</strong></summary>

- **Validation & Security**: `make check-skills` · `make check-npm` · `make test-npm` · `make audit-agentshield` · `make audit-supply-chain`
- **E2B Cloud Sandboxes**: `make e2b-templates` · `make e2b-status` · `make e2b-cleanup` · `make install-e2b-rust`
- **Per-Crate Lifecycle** (`check-*` / `test-*` / `build-*` / `install-*`):
  - `readonly-guard` (`tri-orchestrator`) · `statusline` (`agy-statusline`) · `worktree` (`agy-worktree`)
  - `stats` (`agy-stats`) · `adaptive-review` (`ar-route`) · `ecc-ref` (`ecc-ref`)
  - `guardrails` (`agy-guardrails`) · `memory-vault` (`agy-memory-vault`) · `instincts` (`agy-instincts`)
  - `anti-stall` (`agy-anti-stall`) · `context-audit` (`agy-context-audit`) · `ui-atlas` (`ui-atlas`) · `app-pitfalls` (`app-pitfalls`) · `dot-bridge` (`dot-bridge`) · `x-search` (`x-search`) · `session-archive` (`session-archive`)
  - `mochan-bar` (`orca-plugins/mochan-bar`) · `quota-bar` (`orca-plugins/quota-bar`) · `linear-issues` (`orca-plugins/linear-issues`) · `update-advisor` (`orca-plugins/update-advisor`, local build) · `agents-sync` (`agents-sync`) · `orca-bot-watchdog` (`orca-bot-watchdog`) · `host-bridge` (`orca-plugins/host-bridge`)

Run `make help` for one-line descriptions of every target.

</details>

---

## Attribution & License

Original code, plugins, rules, skills, and scripts in this repository are licensed under the **MIT License** ([`LICENSE`](LICENSE)), **except** where subdirectories declare distinct upstream licenses (summarized in root [`NOTICE`](NOTICE)):

> [!NOTE]
> **`Rust-Skill/references/deep/`** contains selected chapters adapted from [`rust-unofficial/patterns`](https://github.com/rust-unofficial/patterns) (*Rust Design Patterns*) under the **Mozilla Public License 2.0 (MPL-2.0)** — a file-level copyleft license scoped strictly to those files. See [`Rust-Skill/NOTICE`](Rust-Skill/NOTICE) and per-file headers. Accordingly, the root npm package [`package.json`](package.json) declares SPDX `"(MIT AND MPL-2.0)"`, while [`LICENSE`](LICENSE) stays verbatim MIT and all 5 prebuilt platform binary packages are strictly `MIT`.

| Upstream Project | Modules Referencing It | License | Notice File |
| :--- | :--- | :---: | :--- |
| [`affaan-m/ECC`](https://github.com/affaan-m/ECC) | `agents-sync`, `agy-canvas`, `agy-cli-modify`, `agy-context-audit`, `agy-guardrails`, `agy-instincts`, `agy-memory-vault`, `app-pitfalls`, `dot-bridge`, `ecc-ref`, `github-showcase`, `orca-bot-watchdog`, `orca-plugins/`, `security-review`, `session-archive`, `swarm-eval`, `tdd-workflow`, `ui-atlas`, `cli/`, `scripts/` | MIT | [`NOTICE`](NOTICE) *(22 module notices)* |
| [`hejingzhouai/geminidock`](https://github.com/hejingzhouai/geminidock), `KentoShimizu/zanei`, `e2e-inc/e2e`, `trycua/cua`, `openclaw/Peekaboo`, `mediar-ai/terminator` | `dot-bridge` *(async lifecycle & native macOS AX tail-slice design inspirations; rewritten from scratch)* | MIT / Apache-2.0 | [`dot-bridge/NOTICE`](dot-bridge/NOTICE) |
| [`conao3/rust-x-search`](https://github.com/conao3/rust-x-search), [`Tan35/xai-x-search-skill`](https://github.com/Tan35/xai-x-search-skill) | `x-search` *(CLI input validation, xAI `/v1/responses` citation extraction & `cost_in_usd_ticks` accounting references; rewritten from scratch)* | MIT / Apache-2.0 | [`x-search/NOTICE`](x-search/NOTICE) |
| [`leonardomso/rust-skills`](https://github.com/leonardomso/rust-skills) | `Rust-Skill/references/rules/` *(265 rules)* | MIT | [`Rust-Skill/NOTICE`](Rust-Skill/NOTICE) |
| [`rust-unofficial/patterns`](https://github.com/rust-unofficial/patterns) | `Rust-Skill/references/deep/` *(37 chapters)* | **MPL-2.0** | [`Rust-Skill/NOTICE`](Rust-Skill/NOTICE) |
| `obra/superpowers`, `alvinunreal/oh-my-opencode-slim`, `oil-oil/agy-fast-io`, `INK-Q/agy-fast`, `rtk-ai/rtk`, `JuliusBrussee/caveman`, `antigravity-token-optimizations` | `agy-cli-modify` *(design inspirations, rewritten from scratch)* | MIT / Apache-2.0 / Ref | [`agy-cli-modify/NOTICE`](agy-cli-modify/NOTICE) |
| [`finktheartist/sakuga-vfx`](https://github.com/finktheartist/sakuga-vfx) | `ui-atlas/resources/entries/sakuga-button/` *(`button/button.js`, with local patches)* | MIT | [`ui-atlas/NOTICE`](ui-atlas/NOTICE) |

For contribution guidelines, see [`CONTRIBUTING.md`](CONTRIBUTING.md).
