# 本仓代码审查档位与门禁（`mochan-skills`）

本仓所有 Skill 开发与重构的代码审查统一遵循全局闭环与 [`adaptive-review`](../adaptive-review/SKILL.md)（`ar-route` 抗噪路由 + 6 阶段闭环、并发 `≤ 2`、一次性批量对抗 Verifier、最多 `R1 + R2` 两轮熔断；`#1890` / `#1886` 约束亦以该 Skill 为准），并叠加以下本仓基线：

- **0-Token 确定性门禁前置**：进入审查前先全绿通过 `cargo fmt --all -- --check`、`cargo clippy --all-targets -- -D warnings`、全量单测/等价回归、`ar-route` 静态危险模式扫描（含密钥/linter 篡改告警）及必要的性能 benchmark；文档/Skill 改动通过 `node scripts/check-skills.mjs --strict`、`node scripts/audit-security.mjs agentshield`、`npm test` 与 `node scripts/npm-pack.mjs verify-pack`。
- **本仓模块档位基准**：
  - **Standard 档（2 个子代理）**：`ecc-ref`、`ui-atlas`、`agy-statusline`、`agy-stats`、`adaptive-review` 及常规 CLI Skill；
  - **Thorough 档（封顶 3 个子代理）**：高危护栏与文件系统边界组件（`tri-readonly-guard`、`agy-worktree`、`agy-guardrails`、`agy-memory-vault` 及任何触及 Hook/安全边界/删文件的新组件）。
