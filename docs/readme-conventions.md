# README 与 GitHub 展示页维护约定（`mochan-skills` 专属）

供 `github-showcase` Skill 在本仓执行 `init` / `upgrade` / `sync` 时按需读取：

- **双语严格对齐**：维护 [`README.md`](../README.md)（English 主页）与 [`README.zh-CN.md`](../README.zh-CN.md)（简体中文），保持 1:1 章节结构、链接与计数同步；新增、重构或归档模块时须同步更新两份文件。
- **仅列已追踪模块**：以 `git ls-files` 为准，仅收录 `main` 已追踪的活跃模块，按「Runtime Plugins & Guardrails / Review, Testing & Security / Memory, Learning & Reference Atlas / Observability & Productivity CLIs / Domain Knowledge & Docs」5 域分表；**严禁写入未入库的本地目录**；退役模块移入 `archived/` 折叠表。
- **子 README 边界**：每个原生 `agy` 插件（含 `plugin.json`）须维护独立 `<plugin>/README.md`；纯 Skill 与独立 CLI Skill 直接链向 `SKILL.md`（含独立 MCP 服务或复杂配置者除外）。
- **许可与归属红线**：根 [`LICENSE`](../LICENSE) 始终保持标准 MIT 原文（保 GitHub Licensee `≥ 98%` 自动识别）；`Rust-Skill/references/deep/` 的 **MPL-2.0** 文件级许可及所有模块 `NOTICE` / `scripts/` 上游引用统一汇总在根 [`NOTICE`](../NOTICE) 与双语 README 许可节。
- **安装说明必含项**：凡列出 `make check-*/test-*/install-*` 的公开文档须同时注明 `E2B_FLAGS=--force-local` 纯本地构建路径；独立 `ln -sfn` 前须配 `mkdir -p`；并注明禁止在 linked worktree 内执行 `make install-*`。
- **内部细节不重复展开**：E2B 档位 / 10 GB 阈值 / 停机防线、`adaptive-review` 并发与熔断细则分别以 [`docs/e2b-build.md`](e2b-build.md) 与 [`docs/review-tiers.md`](review-tiers.md) 为唯一事实源，公开 README 仅保留 1 句对外摘要并链接至此。
- **视觉与仓库元信息**：`assets/hero.png` 保持 `1280×640`（`2:1` PNG，`< 1 MB`）Tokyo Night 暗色风格并兼作 GitHub Social Preview；空 `Wiki` 保持关闭；README 改动须通过 `node scripts/check-skills.mjs --strict`、`make audit-agentshield` 及 [`.github/workflows/ci.yml`](../.github/workflows/ci.yml) 相对链接校验。
