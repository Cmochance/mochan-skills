# mochan-skills — 仓库级工程红线

本仓库收录 Antigravity CLI 原生插件与跨工具便携 Skill，仅保留代码无法推断的硬约束；低频细则按需查阅 `docs/`。

## 工程与构建红线

- **Rust 优先**：新建或重构的 Skill CLI、Hook、守护进程、解析器与热路径组件默认用 Rust（遵循 `Rust-Skill`）。仅以下场景可豁免用 Python / Shell / Node（须在方案或 PR 中简述理由）：纯文档型 Skill；强依赖 Python/Node 独占 SDK 且非热路径（如 MCP 胶水、`scripts/e2b-build.mjs`）；`< 50` 行低频胶水脚本。
- **单 Skill 独立推进**：每个 Skill 独立分支、独立 Worktree、独立 PR，前一个合并稳定后再启动下一个（跨 Skill 纯文档豁免须经用户明确确认）。
- **目录与产物边界**：每个 Rust Skill 维护独立 `<skill>/rust/` 包（仅 `agy-worktree/rust/` 含 `wt-core` + 双 bin 微 Workspace），不在仓库根绑单一 `Cargo.lock`；构建产物落 `<skill>/bin/`（已 `.gitignore`，不入 Git）。
- **Apple Silicon 签名红线**：向 `<skill>/bin/` 写入 macOS `arm64` 二进制前，必须先 `rm -f <dst>` 删除旧 inode，再复制并执行 `codesign --force --sign - <dst>`，严禁直接覆盖触发内核签名缓存 `SIGKILL`。
- **禁止在 linked worktree 内执行 `make install-*`**：`Makefile` 会自动拒绝；全局软链与插件安装仅在 PR 合并后回主目录执行。

## 方案与 Linear 留档

- 行为或架构变更前，先在 Linear 对应 Issue 评论写入完整方案与 `参考基线：ecc-ref 检索命中 <id> / 无匹配`，待用户确认后动代码（开始置 `In Progress`，最后一个关联 PR 合并后置 `Done`）。
- 遵循 `linear-index` 规范：Issue `description` 严格 `< 450` 字符单段摘要；调研、方案、审查报告、验证结果与“明确不做的事”按轮次追加评论，不覆盖旧评论。

## 按需参考文档（需要时再读）

- **E2B 云端编译分档、10 GB 磁盘回退与停机防线**：[docs/e2b-build.md](docs/e2b-build.md)（Rust `fmt`/`check`/`clippy`/`test` 优先走 `Makefile` / `scripts/e2b-build.mjs`，本机离线加 `E2B_FLAGS=--force-local`）
- **本仓代码审查档位（Standard / Thorough）与门禁**：[docs/review-tiers.md](docs/review-tiers.md)
- **README 与 GitHub 展示页专属约定（`github-showcase` 读取）**：[docs/readme-conventions.md](docs/readme-conventions.md)
