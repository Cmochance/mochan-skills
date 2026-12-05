## Summary

<!-- Describe what this PR changes and why. One module or repo-level concern per PR. -->

- **Scope / Module**: <!-- e.g., agy-anti-stall | repo-docs | ci -->
- **Tracking Issue**: <!-- e.g., Closes #12 / Linear CHX-XX -->
- **Reference Baseline** *(if applicable)*: <!-- e.g., ecc-ref <id> / N/A -->

## Changes

- <!-- Summarize key changes -->

## Verification

### Local Checks
- [ ] `node scripts/check-skills.mjs --strict`
- [ ] `make audit-agentshield`
- [ ] `make audit-supply-chain` *(if local ECC mirror is available)*
- [ ] Rust crate checks (`fmt` / `clippy -D warnings` / `test`) *(if Rust files changed)*

### Target Acceptance
- Status: `VERIFIED` / `NOT PERFORMED` / `NOT APPLICABLE`
- Evidence / notes: <!-- e.g., live agy session, macOS arm64 binary smoke test, CI run link -->

## Hygiene Checklist

- [ ] No secrets, tokens, `config.local.*`, generated `*.jsonl`, or compiled `*/bin/` binaries committed.
- [ ] Upstream references and license attributions documented in `NOTICE` *(if applicable)*.
- [ ] Linter/formatter configs were not weakened to bypass warnings.
- [ ] Root `README.md` / `README.zh-CN.md` updated *(if public module list or install path changed)*.
