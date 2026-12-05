# GitHub Repository Files & Metadata Templates

## 1. GitHub About Metadata (`gh repo edit`)

- **Description length**: GitHub allows up to 350 chars; target **110–160 chars** (fits cleanly in search results and link unfurls without mid-word truncation). Lead with stack/differentiator + core value + target users/platforms.
- **Topics**: GitHub allows up to 20; select **8–12 lowercase hyphenated** high-signal topics (domain + language + ecosystem + category).
- **Tab hygiene**: Disable unused empty tabs (`--enable-wiki=false`); keep `--enable-issues=true` for public repos; only enable Discussions when community Q&A warrants it.

```bash
# Run as a standalone command (avoid chaining unrelated steps)
gh repo edit <owner>/<repo> \
  --description '<110-160 char description>' \
  --add-topic topic-1,topic-2,topic-3 \
  --enable-wiki=false

# Read back immediately to verify Target Acceptance
gh repo view <owner>/<repo> --json description,repositoryTopics,hasWikiEnabled,licenseInfo,url
```

- **Social Preview**: GitHub REST/CLI API does **not** expose Social Preview upload. After merging `assets/hero.png` (`1280×640`, `< 1 MB`), remind the user to upload it manually under **Settings → General → Social preview**.

---

## 2. `LICENSE` + `NOTICE` (GitHub Licensee ≥ 98% Rule)

GitHub detects repository licenses with **Licensee**, which requires **≥ 98% Sørensen–Dice similarity** against canonical SPDX text. Appending even a single short custom disclaimer sentence inside `LICENSE` can drop similarity below 98% and degrade the sidebar to `Other / View license` (`licenseInfo: null`).

- **`LICENSE`**: Paste the **verbatim canonical SPDX text** (e.g., standard 21-line MIT License with `Copyright (c) <YYYY> <Holder>`). Do not append extra footers inside `LICENSE`.
- **`NOTICE`** *(required whenever any file/subdir comes from third parties or carries a distinct license)*:
  1. State that original repository code uses the primary root `LICENSE` (and briefly note `LICENSE` is kept verbatim for SPDX/Licensee detection).
  2. Call out any **file-level or copyleft exceptions** prominently (e.g., MPL-2.0, LGPL, GPL, CC-BY) with exact directory paths and upstream URLs.
  3. Include a concise table indexing every third-party module/script attribution (`Path | Upstream / Reference | License`).
- **Verification**: After merging into the default branch, run `gh repo view <owner>/<repo> --json licenseInfo` and confirm `licenseInfo.key` matches the intended SPDX key (e.g., `"mit"`).

---

## 3. `SECURITY.md` Skeleton

Keep short (`30–60` lines) and accurate to actual source code:

1. **Scope & Defensive Posture** (especially if the repo touches security tooling, hooks, or automation).
2. **Reporting a Vulnerability**: instruct reporters **not** to file public issues with exploit details; point to GitHub Private Vulnerability Reporting or maintainer contact; warn against pasting real tokens/logs.
3. **Built-In Safety Boundaries**: document *verified* mechanisms per module (do **not** generalize one module's syscall like `O_NOFOLLOW` across unrelated modules).
4. **Local Security Checks**: exact copy-pasteable audit/test commands.

---

## 4. `CONTRIBUTING.md` Skeleton

Keep short (`40–70` lines) and link to `AGENTS.md` / `docs/` for deep internal rules:

1. **Core Principles** (branch/PR scope, primary language convention, public vs. local config separation, upstream `NOTICE` rule, no weakening linter configs).
2. **Development Workflow** (clone/branch/worktree, build, test, lint — include local/offline flags if optional cloud tools exist).
3. **Pre-PR Verification Checklist** (scoping, zero secrets/binaries, tests/lint, Local Checks vs. Target Acceptance).

> Always check `.gitignore` (`git check-ignore <sample>`) before claiming a pattern is "gitignored". If a generated artifact lives outside the repo or isn't in `.gitignore`, write "kept out of Git / never committed" instead.

---

## 5. `.github/` Templates

- **`.github/PULL_REQUEST_TEMPLATE.md`**:
  - Do **not** wrap `<!-- HTML comments -->` inside backticks (GitHub would render them literally as inline code if unedited).
  - Avoid trailing whitespace (`- ` on empty list lines fails `git diff --check`; use `- <!-- ... -->`).
  - Include separate checkboxes for **Local Checks** and **Target Acceptance**.
- **`.github/ISSUE_TEMPLATE/`** (prefer structured GitHub YAML Issue Forms over plain `.md`):
  - `bug_report.yml` — use **full `https://github.com/<owner>/<repo>/blob/main/SECURITY.md` URLs** inside `markdown` blocks (relative `../../blob/...` breaks on `/issues/new`).
  - `feature_request.yml` — problem statement, minimal proposal, target platforms, prior art/license.
  - `config.yml` — `blank_issues_enabled: false` + `contact_links` pointing to `SECURITY.md`.

---

## 6. Minimal Safe `.github/workflows/ci.yml` Template

```yaml
name: CI

on:
  push:
    branches: [main]
  pull_request:
    branches: [main]
  workflow_dispatch:

concurrency:
  group: ${{ github.workflow }}-${{ github.ref }}
  cancel-in-progress: ${{ github.event_name == 'pull_request' }}

permissions:
  contents: read

jobs:
  docs-and-checks:
    name: Docs & Repository Checks
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - name: Checkout repository
        uses: actions/checkout@v4

      - name: Set up Node.js
        uses: actions/setup-node@v4
        with:
          node-version: "22"

      # Add repo-native validators here (zero unpinned remote scripts!)
      - name: Check relative Markdown & image links
        run: |
          # Paste the link-checker snippet from references/checklist.md
          echo "Replace with repo link check"
```

Security rules for CI workflows:
- Always set explicit `permissions: contents: read` at workflow level.
- Never use `cancel-in-progress: true` on `push` to `main`; use `${{ github.event_name == 'pull_request' }}`.
- Always set `timeout-minutes` on every job.
- Never use `pull_request_target` with untrusted PR checkout, and never interpolate `${{ github.event.* }}` strings directly inside `run:`.
- Do **not** guess 40-char action commit SHAs; either fetch/verify real SHAs from the action repo or stick to official GitHub-owned major tags (`@v4`).
- Never silently curl/clone unpinned external scripts inside CI; keep checks that depend on local mirrors explicitly documented as local-only.
