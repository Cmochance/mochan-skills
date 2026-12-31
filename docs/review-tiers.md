# 本仓代码审查档位与门禁（`mochan-skills`）

本仓所有 Skill 开发与重构的代码审查统一遵循全局闭环与 [`adaptive-review`](../adaptive-review/SKILL.md)（`ar-route` 抗噪路由 + 6 阶段闭环、集约并发、一次性批量对抗 Verifier、最多 `R1 + R2` 两轮熔断；`#1890` / `#1886` 约束亦以该 Skill 为准），并叠加以下本仓基线：

- **0-Token 确定性门禁前置**：进入审查前先全绿通过 `cargo fmt --all -- --check`、`cargo clippy --all-targets -- -D warnings`、全量单测/等价回归、`ar-route` 静态危险模式扫描（含密钥/linter 篡改告警）及必要的性能 benchmark；文档/Skill 改动通过 `make verify-repo`（`npm run lint:js`、`node scripts/check-skills.mjs --strict --require-git`、`node scripts/audit-security.mjs agentshield`、`npm test` 与 `node scripts/npm-pack.mjs verify-pack`）。
- **本仓模块档位基准（对应 Web Gemini 混合审查与按轮切模路由，细则见 `adaptive-review/SKILL.md`）**：
  - **Standard 档（集约子代理；代码内置默认 `Chat + Carbon (medium)`，R2 切 `low`；本机生产配原生 `Gemini.app` 项目级置顶 `Tasks` + `file-hook` 目录挂载 `-1/-2/-3` 三会话并行池、`kqueue` 交接与 `gemini_r2_model: "Neon"`）**：`ecc-ref`、`ui-atlas`、`agy-statusline`、`agy-stats`、`adaptive-review` 及常规 CLI Skill（常规 `Command::new` / `canonicalize` 等留 `Standard` 并挂 `security-boundary` lens，纯测试改动不抬升档位）；
  - **Thorough 档（多路并行 Finder + 批量 Verifier；代码内置默认 `Chat + Carbon (high)`，R2 切 `low`；本机生产配 `gemini_thinking_by_tier.thorough: "medium"`、`gemini_r2_model: "Neon"` 与原生 `Gemini.app` 项目级置顶 `Tasks` + `file-hook` 目录挂载 `-1/-2/-3` 三会话并行池与 `kqueue` 交接）**：高危护栏与文件系统边界组件（`tri-readonly-guard`、`agy-worktree`、`agy-guardrails`、`agy-memory-vault` 及触及生产安全敏感路径、高危执行/越权原语、`unsafe`、删文件/`--force`、硬编码密钥、linter 篡改、`≥ 800` 纯生产有效变更行或 `≥ 10` 非测试生产文件的变更）；全模型 `Chat` R1 硬禁 `low`、Carbon `Chat` 硬禁 `none`，`Tasks` 与项目固定会话自动豁免 NotebookLM 归档（编号槽经 R2 自动释放，R1 直过/本地收口/合并用 `ar-route web-release` 释放）。
