# mochan-skills — 仓库级工程、E2B 云端编译与 1x 代码审查规则

本文件仅对 `mochan-skills` 仓库生效（E2B 云端编译规则为本仓试点，不外溢至其他项目）。

## 1. Skill 独立重写与目录隔离

- **每个 Skill 独立重写、独立分支、独立 Worktree、独立 PR**：一次只推进一个 Skill，前一个合并稳定后再启动下一个，禁止跨 Skill 混改。
- **自包含 Rust 目录**：每个 Rust 化的 Skill 在自身目录维护独立 Rust 包（`<skill>/rust/`；仅 `agy-worktree/rust/` 内部建 `wt-core` + 双 bin 微 Workspace），不在仓库根强绑单一 `Cargo.lock`。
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

## 3. Zero-Custom-Agent · 1x 费率代码审查纪律

鉴于 Antigravity CLI（`agy >= 1.5.17`，见 `google-antigravity/antigravity-cli#1890`）对自定义 Agent（`--agent`、`.agents/agents/*`、插件 Agent、动态 `define_subagent` 及其派生的子代理）收取 **4× 额度费率**，而默认主 Agent 与原生内置子代理（`research`、`self`）维持 **1× 标准费率**：

- **严禁在本仓新增 `.agents/agents/*.md`**；
- **严禁在代码审查中调用 `define_subagent` 或 `agy --agent`**；
- **0-Token 确定性门禁前置**：进入 LLM 审查前必须先全绿通过 `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`、全量单测与等价回归、静态危险模式 grep（`.unwrap()` / `.expect(` / `unsafe` / `Command::new` / `--force`）及性能 benchmark；
- **低并发内置子代理审查（防 `#1886` 429 放大，并发上限 `≤ 2`）**：
  - **Standard 档（`agy-statusline`、`agy-stats`）**：`research`（打包双视角 Finder）×1 → 独立 `research`/`self`（一次性批量逆向 Verifier）×1，总计 **2 个内置子代理**；
  - **Thorough 档（高危护栏 `readonly-guard`、`agy-worktree`）**：`research` #1（安全对抗红队）+ `research` #2（正确性与 Rust 卫生）→ 独立 `self`（批量逆向 Verifier + 补写 `CONFIRMED` PoC 单测）×1，总计 **封顶 3 个内置子代理**。

## 4. 方案与 Linear 留档规范

- 行为或架构变更前先在 Linear 对应 Issue 评论写入完整方案，待用户明确同意后动代码（开始编码置 `In Progress`，最后一个关联 PR 合并后置 `Done`）。
- 遵循 `linear-index` 规范：Issue `description` 严格 `< 450` 字符单段检索摘要；调研、方案、审查报告、验证结果与“明确不做的事”按轮次追加评论，不回头覆盖旧评论。
