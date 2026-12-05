# mochan-skills — 仓库级工程（Rust 优先）、E2B 云端编译与 1x 代码审查规则

本文件仅对 `mochan-skills` 仓库生效（E2B 云端编译规则为本仓试点，不外溢至其他项目）。

## 1. Rust 优先、Skill 独立开发与目录隔离

- **默认优先使用 Rust**：本仓所有新建或重构的 Skill CLI、Hook、守护进程、文件/日志解析器、终端工具及热路径组件，**默认优先使用 Rust 实现**（遵循 `Rust-Skill` 惯用法并接入 `scripts/e2b-build.mjs` 云端编译流）。仅在以下明确豁免场景允许采用 Python / Shell / Node，且须在方案或 PR 中简述豁免理由：
  1. 纯文档 / 提示词型 Skill（无需可执行程序）；
  2. 强依赖 Python / Node 独占 SDK 或第三方包封装且非热路径（如 MCP SDK 胶水、`scripts/e2b-build.mjs`）；
  3. `< 50` 行的极简低频胶水脚本（如 `SessionStart` 快照），引入编译链路收益为负时。
- **每个 Skill 独立开发/重写、独立分支、独立 Worktree、独立 PR**：一次只推进一个 Skill，前一个合并稳定后再启动下一个，禁止跨 Skill 混改。
- **自包含 Rust 目录**：每个 Rust Skill 在自身目录维护独立 Rust 包（`<skill>/rust/`；仅 `agy-worktree/rust/` 内部建 `wt-core` + 双 bin 微 Workspace），不在仓库根强绑单一 `Cargo.lock`。
- **二进制不入 Git**：构建产物落到 `<skill>/bin/`（已 `.gitignore`）。
- **禁止在 Worktree 内执行 `make install-*`**：全局 `~/.local/bin/` 软链与插件二进制安装只能在 PR 合并后回主目录执行；`Makefile` 会自动拒绝在 linked worktree 内执行 `install-*`。
- **Apple Silicon 签名红线**：向 `<skill>/bin/` 写入 macOS `arm64` 二进制时，必须先 `rm -f <dst>` 删除旧 inode，再复制新文件并执行 `codesign --force --sign - <dst>`，严禁直接覆盖旧文件触发内核签名缓存 `SIGKILL`。

## 2. E2B 云端编译试行规则（仅限本仓库）

所有 Rust `fmt` / `check` / `clippy` / `test` 及可选交叉编译优先通过 `scripts/e2b-build.mjs`（或根 `Makefile`）在 E2B 云端执行，减轻本机 CPU/内存压力：

1. **按任务动态选配 CPU 与内存**：
   - **轻档（`s`：`2 vCPU / 2048 MB`）**：`fmt`、小 crate（`< 1500` 行）的 `check` / `clippy` / 增量单测。
   - **中档（`m`：`4 vCPU / 4096 MB`，主力默认）**：中型 crate 的完整 `cargo test` 与常规编译。
   - **高档（`l`：`8 vCPU / 8192 MB`）**：启用 `lto = "thin"` + `codegen-units = 1` 的 `--release` 或交叉链接防 OOM。
2. **10GB 磁盘硬约束（接近或超限自动转本地）**：
   - 单次云端编译仅同步当前单个 Skill 的 `rust/` 目录，不混编全仓。
   - 启动前先计算预估占用 `est_gb = template_base_gb + src_gb + task_target_gb`；只要 **`est_gb >= 8.0 GB`**（距离 10GB 上限剩余 `< 2.0 GB`），自动跳过 E2B 并转为本地 `cargo` 执行。
   - 若复用暂停恢复的 Sandbox，执行前先查远端 `df -Pm /workspace`；解析失败直接 fail-closed 回退本地，可用 `< 2560 MiB` 先清目标缓存，清理后仍 `< 2048 MiB`（或上传/解压/编译期间触发 `ENOSPC`）则立刻 `kill` 并自动回退本地执行。
   - 本地执行时统一走主目录共享缓存 `CARGO_TARGET_DIR=<main_dir>/.cargo-target` + `/usr/bin/lockf` 排队锁（构建期间剥离 `E2B_API_KEY`）。
3. **三道强制停机防线（严禁挂起烧费）**：
   - **一次性任务默认结束后立即 `kill`**；仅显式传 `--keep-warm` 且构建成功时结束后立即 `pause`（任何失败/中断/盘满均强制 `kill`），会话收尾前必须 `make e2b-cleanup` 彻底清理。
   - **创建即绑硬超时**：`60..=1800s` 强制校验；一次性任务默认 `timeout=600s, onTimeout=kill`；热缓存模式默认 `timeout=300s, onTimeout=pause`。
   - 脚本捕获异常及 `SIGINT`/`SIGTERM`/`SIGHUP`（含 `Sandbox.create` 在途创建中断保护）强制执行停机并在结尾打印 `sandbox_id / elapsed / final_state`，严禁遗留运行态实例。
4. **跨平台分工（E2B Linux x86_64 ↔ 本机 macOS arm64）**：
   - 云端模板保持精简（不预装体积较大的专有 macOS SDK），承担全部 `fmt` / `check` / `clippy` / 平台无关 `test`（Linux 主机同时在云端打 release 并回传）；
   - macOS 主机上 `--mode all` 在云端验证通过后，自动于本机执行极速单 crate `--release` + 原子暂存 `codesign` 安装（`--mode release` 直接走本机原生 Mach-O 编译），涉及 macOS 原生系统调用/系统库的验证（如 APFS `F_GETPATH`、`lsregister -u`、系统 `libsqlite3.dylib`、`termios` 真终端）亦在本机执行。

## 3. 低并发 · 精简专用 Agent 代码审查纪律

本仓所有 Skill 开发与重构的代码审查统一遵循全局闭环工作流与 `/adaptive-review`（`ar-route` 抗噪路由 + 6 阶段闭环），并叠加以下本仓约束（注：`#1890` 4× 费率已于 2026-11-30 服务端回滚恢复 1×，但 `#1886` 后台安全预检仍未关闭）：

- **精简专用 Agent、严禁批量堆砌**：默认使用主代理与内置 `research`/`self` 子代理；仅允许按需使用经过审核的极少数专用 Agent（如只读 `security-reviewer`、隔离排错 `build-error-resolver`），子代理并发保持 **`≤ 2`**、一次性批量对抗 Verifier、最多 2 轮熔断。
- **0-Token 确定性门禁前置**：进入审查前先全绿通过 `cargo fmt --all -- --check`、`cargo clippy --all-targets -- -D warnings`、全量单测/等价回归、`ar-route` 静态危险模式扫描（含密钥/linter 篡改告警）及性能 benchmark。
- **本仓模块档位基准**：
  - **Standard 档（2 个子代理）**：`ecc-ref`、`agy-statusline`、`agy-stats`、`adaptive-review` 及常规 CLI Skill；
  - **Thorough 档（封顶 3 个子代理）**：高危护栏与文件系统边界组件（`tri-readonly-guard`、`agy-worktree`、`agy-guardrails`、`agy-memory-vault` 及任何触及 Hook/安全边界/删文件的新组件）。

## 4. 方案、参考库基线与 Linear 留档规范

- **先查参考库再设计**：新增或升级任何 Skill/Plugin/Hook/Rule/MCP/CLI 前，先运行 `ecc-ref find` 检索本地上游参考库（首源 `affaan-m/ECC`），并在 Linear 方案评论写明 `参考基线：ecc-ref 检索命中 <id> / 无匹配`。
- 行为或架构变更前先在 Linear 对应 Issue 评论写入完整方案，待用户明确同意后动代码（开始编码置 `In Progress`，最后一个关联 PR 合并后置 `Done`）。
- 遵循 `linear-index` 规范：Issue `description` 严格 `< 450` 字符单段检索摘要；调研、方案、审查报告、验证结果（区分 Local Checks 与 Target Acceptance）与“明确不做的事”按轮次追加评论，不回头覆盖旧评论。

## 5. README 与 GitHub 展示页维护约定（本仓专属，供 `github-showcase` Skill 读取）

- **双语严格对齐**：维护 `README.md`（English 主页）与 `README.zh-CN.md`（简体中文），保持 1:1 章节结构、链接与计数同步；新增、重构或归档模块时须同步更新两份文件。
- **仅列已追踪模块**：以 `git ls-files` 为准，仅收录 `main` 已追踪的活跃模块，按「Runtime Plugins & Guardrails / Review, Testing & Security / Memory, Learning & Reference Atlas / Observability & Productivity CLIs / Domain Knowledge & Docs」5 域分表；**严禁写入未入库的本地目录（如未跟踪的 `ui-atlas/`）**；退役模块移入 `archived/` 折叠表。
- **子 README 边界**：每个原生 `agy` 插件（含 `plugin.json`）须维护独立 `<plugin>/README.md`；纯 Skill 与独立 CLI Skill 直接链向 `SKILL.md`（含独立 MCP 服务或复杂配置者除外）。
- **许可与归属红线**：根 `LICENSE` 始终保持标准 MIT 原文（保 GitHub Licensee `≥ 98%` 自动识别）；`Rust-Skill/references/deep/` 的 **MPL-2.0** 文件级许可及所有模块 `NOTICE` / `scripts/` 上游引用统一汇总在根 `NOTICE` 与双语 README 许可节。
- **安装说明必含项**：凡列出 `make check-*/test-*/install-*` 的公开文档须同时注明 `E2B_FLAGS=--force-local` 纯本地构建路径；独立 `ln -sfn` 前须配 `mkdir -p`；并注明禁止在 linked worktree 内执行 `make install-*`。
- **内部细节不重复展开**：E2B 档位 / 10 GB 阈值 / 停机防线、`adaptive-review` 并发与熔断细则以本文件 §2–§3 为唯一事实源，公开 README 仅保留 1 句对外摘要并链接至此。
- **视觉与仓库元信息**：`assets/hero.png` 保持 `1280×640`（`2:1` PNG，`< 1 MB`）Tokyo Night 暗色风格并兼作 GitHub Social Preview；空 `Wiki` 保持关闭；README 改动须通过 `node scripts/check-skills.mjs --strict`、`make audit-agentshield` 及 `.github/workflows/ci.yml` 相对链接校验。
