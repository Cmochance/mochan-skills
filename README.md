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
| **Native Plugins (`agy`)** | 5 | `SessionStart` / `PreToolUse` / `Stop` lifecycle hooks + always-on `AGENTS.md` rules |
| **Standalone Skills** | 14 | 6 Rust CLI skills · 3 script-backed CLIs · 5 workflow & domain knowledge packs *(16 `SKILL.md` total)* |
| **Rust Packages** | 10 | Self-contained `edition = "2024"` crates (`MSRV 1.88`), cloud-first E2B checks with local fallback |
| **Specialized Agents** | 2 | Curated read-only `security-reviewer` & `build-error-resolver` (1× rate, concurrency ≤ 2) |
| **Security & Quality Gates** | 3 | `check-skills` · offline 5-surface `audit-agentshield` · `audit-supply-chain` IOC scanner |
| **Archived Modules** | 9 | Historical references kept under `archived/` (never auto-loaded) |

---

## Quick Start

### Prerequisites

- **OS**: macOS `arm64` (primary daily driver) or Linux `x86_64`
- **Rust**: `1.88+` (`cargo`, edition 2024) for building native Rust CLIs & hooks
- **Node.js**: `18+` (used by `scripts/check-skills.mjs`, `scripts/audit-security.mjs`, and `scripts/e2b-build.mjs`)
- **Host CLI**: Antigravity CLI (`agy`) for native plugins, and/or Claude Code / Codex / Cursor for portable skills & MCP
- **Optional**: Python `3.10+` (`linear-index`, `x-post-reader`, `tri-orchestrator` MCP server); E2B CLI + `E2B_API_KEY` (`make e2b-templates`) only if offloading Linux `fmt`/`clippy`/`test` to the cloud (see [`AGENTS.md`](AGENTS.md))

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

# Other plugins: agy-guardrails, agy-worktree, tri-orchestrator
make install-guardrails && agy plugin install "$(pwd)/agy-guardrails"
make install-worktree   && agy plugin install "$(pwd)/agy-worktree"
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

1. Copy any `config.example.*` to `config.local.*` beside it and fill in your local workspace/project IDs or paths. `config.local.*` is gitignored.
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

### 1. Runtime Plugins & Guardrails *(5 Native `agy` Plugins)*

| Plugin | Version | Lifecycle Hook | Stack | Summary | Install |
| :--- | :---: | :---: | :---: | :--- | :--- |
| [**`agy-cli-modify`**](agy-cli-modify/README.md) | `1.2.0` | `SessionStart` | Shell · Rules | `<40ms` first-frame workspace snapshot, symbol-skeleton & asymmetric slicing rules, quiet-on-success builds, `zsh` safety. | `agy plugin install` |
| [**`agy-anti-stall`**](agy-anti-stall/README.md) | `0.1.0` | `Stop` | Rust · Rules | Progress narration rules + `<5ms` 0-token reverse tail-scan (`anti-stall-guard`) auto-continuing `NO_TOOL_CALL` stalls via 4 gates & 2 signals. | `make install-anti-stall` |
| [**`agy-guardrails`**](agy-guardrails/README.md) | `1.0.0` | `PreToolUse` | Rust · Rules | Blocks edits to existing linter/formatter/ignore configs (`config-protection`) and scans staged `git commit` diffs for secrets & `debugger`. | `make install-guardrails` |
| [**`agy-worktree`**](agy-worktree/README.md) | `1.0.0` | `PreToolUse` | Rust · Rules · Skill | Session-isolated `agy-wt` CLI, `worktree-guard` main-repo / `make install` / `--no-verify` protection, shared build cache recipes & 6-step closeout SOP. | `make install-worktree` |
| [**`tri-orchestrator`**](tri-orchestrator/README.md) | `1.3.0` | `PreToolUse` | Rust · Python MCP · Skill | Three-tier model routing (`tri-router`), `tri-readonly-guard` isolation, zero-pollution temp-index diffs, and `/swarm` parallel skill. | `make install-readonly-guard` |

### 2. Review, Testing & Security *(3 Modules)*

| Module | Stack | Summary | Install |
| :--- | :---: | :--- | :--- |
| [**`adaptive-review`**](adaptive-review/SKILL.md) | Rust · Skill · 2 Agents | 6-stage closed-loop code review (`Gate → Route → Review → Fix & Re-Test → Incremental Re-Review → Record`). Ships `ar-route` (13-lens routing, 0-token static scanner, R1/R2 cap) + `security-reviewer` & `build-error-resolver`. | `make install-adaptive-review` + symlink |
| [**`tdd-workflow`**](tdd-workflow/SKILL.md) | Pure Skill | `RED → GREEN → REFACTOR` workflow, 80% coverage target, untrusted `*.plan.md` safety checklist, and strict Local Checks vs. Target Acceptance discipline. | Symlink skill |
| [**`security-review`**](security-review/SKILL.md) | Pure Skill | Everyday defensive coding checklist (secrets, validation, injection, AuthZ/RLS, XSS/CSRF/SSRF, symlink/TOCTOU, supply chain). Pairs with `agy-guardrails`. | Symlink skill |

### 3. Memory, Learning & Reference Atlas *(3 Rust CLIs)*

| Module | Stack | Summary | Install |
| :--- | :---: | :--- | :--- |
| [**`agy-memory-vault`**](agy-memory-vault/README.md) | Rust · MCP · Skill | Cross-agent Markdown memory vault CLI & stdio MCP server (100% `ecc.memory.v1` compatible): `project/team/user` isolation, append-only safety, backlinks & `doctor`. | `make install-memory-vault` + symlink |
| [**`agy-instincts`**](agy-instincts/SKILL.md) | Rust · Skill | Zero-hook continuous learning (adapted from ECC `continuous-learning-v2`): incremental redacted transcript scan, single-turn extraction, `0.3–0.9` confidence scoring & vault export. | `make install-instincts` + symlink |
| [**`ecc-ref`**](ecc-ref/SKILL.md) | Rust · Skill | Multi-source offline agent-harness atlas (default source: `affaan-m/ECC`). Progressive `L0 llms.txt → L1 ecc-ref find → L2 ecc-ref show` research-before-coding lookup. | `make install-ecc-ref` + symlink |

### 4. Observability & Productivity CLIs *(5 Modules)*

| Module | Stack | Summary | Install |
| :--- | :---: | :--- | :--- |
| [**`agy-statusline`**](agy-statusline/SKILL.md) | Rust · Skill | Single-binary `agy` status bar renderer & CLI: smart path shortening, Git/worktree sync, context usage, prompt cache hit rate, quota snapshot & optional animated Gemini pixel pet. | `make install-statusline` + `agy-statusline install` |
| [**`agy-stats`**](agy-stats/SKILL.md) | Rust · Skill (`/stats`) | Claude Code `/stats`-style usage analytics: GitHub-like activity heatmap, per-model token distribution, streaks, `--skills` stocktake & interactive TUI. | `make install-stats` + symlink as `stats` |
| [**`agy-canvas`**](agy-canvas/SKILL.md) | Script · Skill | Thin loopback browser launcher wrapping Plan Canvas (paragraph-level plan annotation) and UI Canvas (viewport drag-and-tweak export). | Symlink `scripts/agy-canvas` + skill |
| [**`linear-index`**](linear-index/SKILL.md) | Python · Skill | Workspace-wide multi-team local Linear issue index (`linear-idx`): millisecond keyword/ID/state/milestone search, incremental upsert & archive sync. | Symlink `scripts/linear-idx` + skill |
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
- **Two-layer public/local boundary**: Reusable rules and source live in Git; machine-local settings live strictly in `config.local.*`; prebuilt binaries (`*/bin/`) stay out of Git.
- **Cloud-first E2B builds with 10 GB fail-closed local fallback**: `scripts/e2b-build.mjs` offloads Linux `fmt`/`clippy`/`test` to sized E2B sandboxes (`s`/`m`/`l`), enforces automatic stop/kill guards, and falls back seamlessly to local `CARGO_TARGET_DIR=.cargo-target` + `lockf` serialization when estimated disk usage reaches `≥ 8.0 GB` (or on macOS native Mach-O `--release` linking).
- **Low-concurrency, evidence-first review**: `adaptive-review` runs deterministic 0-token checks first, keeps subagent concurrency `≤ 2`, uses a single batch adversarial verifier, caps auto-fix loops at 2 rounds (`R1 + R2`), and separates **Local Checks** from **Target Acceptance**.

<details>
<summary><strong>Repository Structure</strong></summary>

```text
mochan-skills/
├── assets/               # Hero banner (1280×640, also used for GitHub Social Preview)
├── .github/              # CI workflow, PR template & YAML issue forms
├── scripts/
│   ├── check-skills.mjs  # SKILL.md frontmatter, budget, link & `agy plugin validate` gate
│   ├── audit-security.mjs# Offline 5-surface AgentShield + ECC supply-chain IOC runner
│   └── e2b-build.mjs     # Sized E2B cloud Rust builder with 10 GB local fallback
├── agy-cli-modify/       # Plugin: SessionStart workspace snapshot & speed rules
├── agy-anti-stall/       # Plugin: Progress narration rules + Rust Stop hook guard
├── agy-guardrails/       # Plugin: Rust PreToolUse config & commit-secret guards
├── agy-worktree/         # Plugin: Rust worktree lifecycle CLI & PreToolUse guard
├── tri-orchestrator/     # Plugin: 3-tier model router MCP & readonly-guard
├── adaptive-review/      # Rust `ar-route` + 6-stage review skill + 2 agents
├── agy-memory-vault/     # Rust `ecc.memory.v1` Markdown memory CLI + MCP server
├── agy-instincts/        # Rust zero-hook transcript learning CLI + skill
├── ecc-ref/              # Rust offline multi-source harness atlas CLI + skill
├── agy-statusline/       # Rust statusline renderer + pixel pet CLI + skill
├── agy-stats/            # Rust `/stats` usage heatmap & token analytics CLI + skill
├── agy-canvas/           # Loopback Plan Canvas & UI Canvas wrapper + skill
├── linear-index/         # Python multi-team local Linear index CLI + skill
├── x-post-reader/        # Python 3-tier X (Twitter) reader CLI + skill
├── Rust-Skill/           # Rust router-first knowledge base (includes MPL-2.0 deep/)
├── reverse-engineering/  # Authorized security research & CTF methodology router
├── tdd-workflow/         # TDD + untrusted-plan verification skill
├── security-review/      # Defensive coding security checklist skill
├── github-showcase/      # Portable README & GitHub showcase skill (init/upgrade/sync)
├── archived/             # 9 retired historical modules (not auto-loaded)
├── AGENTS.md             # Repository engineering & cloud-build rules
├── CONTRIBUTING.md       # Contribution workflow & verification checklist
├── SECURITY.md           # Security posture, hook boundaries & reporting
├── Makefile              # Unified check / test / build / install / audit targets
├── LICENSE               # Verbatim MIT License (primary repository license)
└── NOTICE                # Multi-license boundary (MPL-2.0 files) & upstream notices
```

</details>

---

## Platform & Harness Support

Capability labels below describe actual verified support rather than assumed feature parity.

| Operating System | Status | Notes |
| :--- | :---: | :--- |
| **macOS `arm64`** | Primary verified | Native Mach-O `--release` with atomic `rm -f` + adhoc `codesign`; includes APFS `F_GETPATH` & `.app` LaunchServices cleanup. |
| **Linux `x86_64`** | Verified (checks & tests) | Validated via E2B cloud Rust builds and GitHub Actions CI (`check-skills`, `audit-agentshield`). |
| **Windows** | Unsupported natively | Not tested on native Windows; Unix primitives (`libc::flock`, `O_NOFOLLOW`, `lockf`) target macOS/Linux (WSL recommended). |

| Agent Harness | Status | Supported Components | Limitation |
| :--- | :---: | :--- | :--- |
| **Antigravity CLI (`agy`)** | Primary native | All 5 plugins, hooks, rules, 10 Rust packages & 16 `SKILL.md` | Full lifecycle tested on `agy 1.5.x`. |
| **Antigravity 2.0 / IDE** | Compatible (plugins & rules) | Plugins, hooks (`CHX-45` multi-`appDataDir` resolution), skills | Terminal-only statusline & TUI stats target CLI. |
| **Claude Code** | Partial (portable) | Pure skills, `linear-index`, `x-post-reader`, `agy-memory-vault` MCP | `agy` native plugin `hooks.json` schema is not loaded directly. |
| **Codex / Cursor** | Partial (portable) | `agy-memory-vault` (`ecc.memory.v1` stdio MCP) & selected Markdown skills | Host-specific hooks and `agy` transcript scanners do not apply. |

---

## Security & Quality Gates

Every PR and push to `main` runs deterministic, zero-dependency checks (see [`.github/workflows/ci.yml`](.github/workflows/ci.yml) and [`SECURITY.md`](SECURITY.md)):

```bash
# 1. Validate SKILL.md YAML frontmatter, 500-char description budget, relative links & native agy plugins (when agy is on PATH)
node scripts/check-skills.mjs --strict

# 2. Offline 5-surface AgentShield static audit (secrets, wildcard perms, hook injection, unpinned MCP, prompt injection)
make audit-agentshield

# 3. Supply-chain IOC scan (local only — requires affaan-m/ECC mirror via `ecc-ref sync` or ECC_REF_ROOT)
make audit-supply-chain
```

<details>
<summary><strong>Full <code>Makefile</code> Target Reference</strong></summary>

- **Validation & Security**: `make check-skills` · `make audit-agentshield` · `make audit-supply-chain`
- **E2B Cloud Sandboxes**: `make e2b-templates` · `make e2b-status` · `make e2b-cleanup`
- **Per-Crate Lifecycle** (`check-*` / `test-*` / `build-*` / `install-*`):
  - `readonly-guard` (`tri-orchestrator`) · `statusline` (`agy-statusline`) · `worktree` (`agy-worktree`)
  - `stats` (`agy-stats`) · `adaptive-review` (`ar-route`) · `ecc-ref` (`ecc-ref`)
  - `guardrails` (`agy-guardrails`) · `memory-vault` (`agy-memory-vault`) · `instincts` (`agy-instincts`)
  - `anti-stall` (`agy-anti-stall`)

Run `make help` for one-line descriptions of every target.

</details>

---

## Attribution & License

Original code, plugins, rules, skills, and scripts in this repository are licensed under the **MIT License** ([`LICENSE`](LICENSE)), **except** where subdirectories declare distinct upstream licenses (summarized in root [`NOTICE`](NOTICE)):

> [!NOTE]
> **`Rust-Skill/references/deep/`** contains selected chapters adapted from [`rust-unofficial/patterns`](https://github.com/rust-unofficial/patterns) (*Rust Design Patterns*) under the **Mozilla Public License 2.0 (MPL-2.0)** — a file-level copyleft license scoped strictly to those files. See [`Rust-Skill/NOTICE`](Rust-Skill/NOTICE) and per-file headers.

| Upstream Project | Modules Referencing It | License | Notice File |
| :--- | :--- | :---: | :--- |
| [`affaan-m/ECC`](https://github.com/affaan-m/ECC) | `agy-canvas`, `agy-guardrails`, `agy-instincts`, `agy-memory-vault`, `ecc-ref`, `github-showcase`, `security-review`, `tdd-workflow`, `scripts/` | MIT | [`NOTICE`](NOTICE) *(8 module notices)* |
| [`leonardomso/rust-skills`](https://github.com/leonardomso/rust-skills) | `Rust-Skill/references/rules/` *(265 rules)* | MIT | [`Rust-Skill/NOTICE`](Rust-Skill/NOTICE) |
| [`rust-unofficial/patterns`](https://github.com/rust-unofficial/patterns) | `Rust-Skill/references/deep/` *(37 chapters)* | **MPL-2.0** | [`Rust-Skill/NOTICE`](Rust-Skill/NOTICE) |
| `oil-oil/agy-fast-io`, `INK-Q/agy-fast`, `rtk-ai/rtk`, `JuliusBrussee/caveman`, `antigravity-token-optimizations` | `agy-cli-modify` *(design inspirations, rewritten from scratch)* | MIT / Ref | [`agy-cli-modify/NOTICE`](agy-cli-modify/NOTICE) |

For contribution guidelines, see [`CONTRIBUTING.md`](CONTRIBUTING.md).
