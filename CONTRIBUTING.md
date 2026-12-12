# Contributing to `mochan-skills`

Thank you for your interest in improving `mochan-skills`! This repository follows a small set of engineering conventions to keep plugins fast, isolated, and safe for everyday agent workflows.

> For detailed repository-internal rules (E2B cloud build tiers, `adaptive-review` convergence gates, and README conventions), see [`docs/e2b-build.md`](docs/e2b-build.md), [`docs/review-tiers.md`](docs/review-tiers.md), and [`docs/readme-conventions.md`](docs/readme-conventions.md).

## Core Principles

1. **One module per branch / worktree / PR**: Develop or update a single plugin or skill per PR. Avoid mixing unrelated module edits in one change.
2. **Rust-first for runtime components**: New CLI tools, lifecycle hooks, parsers, and hot-path utilities default to self-contained **Rust** packages (`<module>/rust/`, edition 2024, MSRV `1.88`) rather than a single monolithic root `Cargo.lock`.
   - Exemptions (state briefly in the PR description): pure documentation skills, thin wrappers over Python/Node-only SDKs on non-hot paths, or minimal `< 50`-line glue scripts.
3. **Two-layer configuration hygiene**:
   - **Public layer** (`SKILL.md`, `README.md`, `rules/`, `config.example.*`): reusable, portable, **zero secrets or personal IDs**.
   - **Local layer** (`config.local.*`, generated `*.jsonl` indexes, `*/bin/` binaries): kept out of Git and never committed (`config.local.*` and `*/bin/` are gitignored).
4. **Upstream attribution**: Whenever adapting concepts, rules, or specs from third-party open-source projects, include a `NOTICE` file inside the module with source repository, reference commit, and license notice (and update root [`NOTICE`](NOTICE)). Do not paste unattributed or license-incompatible text.
5. **No weakening linter/formatter configs**: Fix source code rather than loosening `.eslintrc*`, `clippy.toml`, `rustfmt.toml`, or `.*ignore` rules.

## Development Workflow

```bash
# 1. Create an isolated worktree (recommended) or branch from main
git worktree add -b feat/<module-name> ../mochan-skills-worktree/mochan-skills-feat-<module-name> main
# (or with agy-wt installed: `agy-wt enter feat/<module-name>`)

# 2. Check & test the specific Rust crate you changed
#    (pass E2B_FLAGS=--force-local to run purely locally without E2B templates)
make check-<target>
make test-<target>

# 3. Run repository-wide validation & offline security gates
node scripts/check-skills.mjs --strict
make audit-agentshield

# Optional (when a local affaan-m/ECC mirror is present):
make audit-supply-chain
```

> [!IMPORTANT]
> **Never run `make install-*` inside a linked git worktree.** `Makefile` enforces `assert_main_repo` so global `~/.local/bin/` symlinks never point into temporary worktree folders. Test built artifacts directly from the worktree, then run `make install-*` from the main repository after merging.

### Apple Silicon (`arm64`) Signing Note

When copying a newly built Mach-O binary into `<module>/bin/`, always remove the old inode first (`rm -f <dst>`) before copying and running `codesign --force --sign - <dst>` to avoid macOS kernel code-signature cache `SIGKILL`. The `Makefile` build pipeline handles this automatically.

## Verification Checklist Before Opening a PR

- [ ] Scope is limited to a single module (or dedicated repo-level docs/CI task).
- [ ] Zero secrets, personal tokens, workspace IDs, `config.local.*`, or `*/bin/` binaries are staged.
- [ ] `SKILL.md` frontmatter includes `name` and `description` (`≤ 500` chars recommended), and all relative links resolve.
- [ ] `node scripts/check-skills.mjs --strict` and `make audit-agentshield` pass with zero errors/HIGH findings.
- [ ] Any modified Rust crate passes `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test`.
- [ ] PR summary separates **Local Checks** from **Target Acceptance** (live CLI / host verification).
