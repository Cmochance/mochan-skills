# README Blueprints & Style Guide

Select the lightest tier that fits the repository's actual scope. Keep long catalogs, directory trees, and command references inside `<details>` blocks or child documentation files.

## 1. Three-Tier Sizing Guide

| Tier | Typical Repo | Target Length | Recommended Sections |
| :--- | :--- | :---: | :--- |
| **Small** | Single CLI, library, script, small plugin | `80–160` lines | Title + 1-line pitch · Badges (1 row) · Key Features · Quick Start (Install + Minimal Example) · Configuration · License |
| **Medium** | Web app, API service, desktop app, single multi-module tool | `150–260` lines | Optional Hero / Screenshot · Title + Pitch · Badges (1–2 rows) · Quick Nav · Architecture Flow (ASCII) · Quick Start · Configuration Table · Development / Tests · Compatibility · Security · License |
| **Suite / Monorepo** | Multi-plugin harness, skill pack, SDK monorepo | `250–380` lines | Hero Banner (`1280×640`) · Language Switcher · Badges (≤ 2 rows) · Quick Nav · Pitch + ASCII Pipeline · At-a-Glance Counts Table · Quick Start (by path/role) · Categorized Component Tables + `<details>` Archived · Architecture Principles + `<details>` Tree · Platform/Compatibility Matrix · Security & Quality Gates + `<details>` Full Commands · Attribution & License |

> Hard smell test: if a single root README exceeds **400 lines**, move deep reference prose into `docs/`, `CONTRIBUTING.md`, `SECURITY.md`, or `<module>/README.md` / `SKILL.md`.

---

## 2. Standard Section Order (Suite / Medium Reference)

````markdown
<!-- 1. Hero Banner (optional; <picture> for light/dark variants if available) -->
<p align="center">
  <img src="assets/hero.png" alt="<repo> — <short tagline>" width="100%" />
</p>

<!-- 2. Language Switcher (only when bilingual) -->
<p align="center">
  <strong>Language:</strong>
  <a href="README.md"><strong>English</strong></a> |
  <a href="README.zh-CN.md">简体中文</a>
</p>

<!-- 3. Concise Badges (≤ 2 rows, ≤ 8 badges total) -->
<!-- Row 1: License · Primary Runtime/MSRV · CI Workflow · Security/Audit -->
<!-- Row 2: Platform / Host tags · Last commit (or Release version) -->

<!-- 4. One-line Quick Anchor Bar -->
<p align="center">
  <a href="#quick-start">Quick Start</a> ·
  <a href="#features">Features</a> ·
  <a href="#compatibility">Compatibility</a> ·
  <a href="#security">Security</a> ·
  <a href="#license">License</a>
</p>

---

# <repo-name>

<1–2 sentences: what it is, who/what it runs on, and why it exists.>

```text
step-1 -> step-2 -> step-3 -> step-4
```

## At a Glance (for Medium/Suite)
| Layer / Area | Count | What It Gives You |

## Quick Start
### Prerequisites (separate required vs. optional dependencies!)
### Installation (copy-pasteable; include `mkdir -p` & pure-local fallbacks)
### Configuration (`cp .env.example .env` or `config.example.*` -> `config.local.*`)
### Verify Installation

## Component Catalog / Features
- Group into 3–6 domain tables instead of single giant bullet walls.
- Keep each summary cell to 1 crisp sentence.
- Fold retired/archived items into `<details><summary><strong>...</strong></summary>...</details>`.

## Architecture & Principles
- 3–5 bullet points max; link to `AGENTS.md` or `docs/` instead of duplicating internal rules.
- Fold full directory tree into `<details>`.

## Platform & Compatibility Matrix
- Use factual labels (`Primary verified` / `Verified in CI` / `Partial` / `Unsupported natively`), never aspirational marketing claims.

## Security & Verification
- Concrete commands users can run locally; link to `SECURITY.md` and CI workflow.

## Attribution & License
- Primary license + explicit callout for any subdirectory copyleft/third-party exception -> link `NOTICE`.
- Link `CONTRIBUTING.md`.
````

---

## 3. Badge Discipline

- **Cap at 2 rows** (ideal: 4–8 badges total).
- **Only use verified Simple Icons slugs** for `?logo=<slug>` (e.g., `rust`, `typescript`, `python`, `go`, `swift`, `docker`, `github`). When unsure whether an icon exists (e.g., generic `shield`), omit `?logo=` so the badge stays crisp.
- **Double-hyphen escape**: in `img.shields.io/badge/<label>-<message>-<color>`, encode literal hyphens inside `<message>` as `--` (e.g., `Offline%205--Surface`), underscores as `__`, spaces as `%20`.
- **Use a real CI badge** (`https://github.com/<owner>/<repo>/actions/workflows/<file>/badge.svg`) only when that workflow actually exists in `.github/workflows/`.
- **Avoid**: Star History Trending cards, sponsor/partner walls (unless the project actually has sponsors), fake coverage/grade percentages written as static badges.

---

## 4. Bilingual Parity Rules (When Using `README.md` + `README.zh-CN.md`)

- Keep **English as `README.md`** (global GitHub discoverability) and **Simplified Chinese as `README.zh-CN.md`** unless the user explicitly prefers Chinese-primary (`README.md` + `README.en.md`).
- Maintain **1:1 structural parity**: identical section order, table column semantics, link targets, version numbers, counts, and command comments (target identical or near-identical line counts).
- Verify **GFM heading anchor slugs** separately per language:
  - English strips punctuation like `&` while preserving adjacent spaces → `## Security & Gates` becomes `#security--gates` (double hyphen).
  - Chinese preserves CJK characters → `## 安全与门禁` becomes `#安全与门禁`.
- Do **not** expand beyond 2 languages unless active maintainers exist to keep translations in sync.

---

## 5. Anti-Bloat Rules (Inspired by `affaan-m/ECC` Selective Adoption)

| Adopt | Skip by Default |
| :--- | :--- |
| Clean visual hero banner (`1280×640`) or real terminal screenshot | Multi-row sponsor logos / paid upsell cards |
| English + Simplified Chinese toggle | 10–18 language translation matrices |
| 1-line pipeline ASCII diagram + counts table | Marketing taglines & unverified benchmarks |
| Categorized tables + `<details>` folding | 400+ word single-line bullet walls or 1000+ line root READMEs |
| Honest compatibility & limitation tables | Claiming "full parity" on untested OSes or hosts |
| Unified `Attribution & License` table | Duplicating every child `SKILL.md` / module doc in root README |
