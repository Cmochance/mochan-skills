# E2B 云端编译与跨仓 `e2b-rust` CLI 规则

本文件为 `scripts/e2b-build.mjs`（及跨仓全局入口 `e2b-rust`）分档策略、归档过滤边界、10 GB 磁盘硬约束、主目录共享缓存/排队锁与停机防线的唯一事实源。完整 CLI 参数另见 `e2b-rust --help` 或 `node scripts/e2b-build.mjs --help`。

## 1. 全局 `e2b-rust` 安装与跨仓用法

- **主仓库注册全局入口**：仅在 `mochan-skills` 主仓库根目录执行 `make install-e2b-rust`（linked worktree 内会被 `assert_main_repo` 拒绝），以原子软链方式注册 `~/.local/bin/e2b-rust -> scripts/e2b-build.mjs`（遇同名普通文件或目录拒绝覆盖）。
- **默认执行与子命令别名**：在任意独立 crate 或 Rust Workspace 根目录直接执行 `e2b-rust`（零参数默认 `build --mode test`），或使用 `fmt` / `check` / `clippy` / `check-all` / `test` 子命令别名；支持 `--manifest <Cargo.toml>`、`--cwd <dir>`、`-p / --package <pkg>`（可重复）、`--filter <expr>`、`--release-test`、`--bin <name>`、`--out-dir <dir>`、`--force-local`；同时 100% 保留 `mochan-skills` 仓内 `--skill <dir>` 用法。
- **工作区根 + `-p` 最小契约**：仅支持**独立包根**或**工作区根 `Cargo.toml`**。若在工作区子成员目录直接运行或通过 `--manifest` 指向隶属上层工作区的成员包，CLI 会在上传与构建前立即拒绝，并提示回到工作区根搭配 `-p <package>` 执行。
- **跨仓沙盒清理**：`e2b-rust cleanup` 默认按当前仓库 `metadata.repo` 过滤清理，支持 `--repo <name>` 指定目标仓库或 `--all-repos` 全量清理（两者互斥），`--all` 额外清理暂停态沙盒并清空本仓热缓存。在非 Git 独立 Rust 项目中，`metadata.repo` 取自所解析 `Cargo.toml` 所在目录名（例如 `<dir>/rust/Cargo.toml` 对应 `repo=rust`，同名非 Git 目录共享同一 `repo=<name>` 清理范围，非按绝对路径隔离）；在非 Git 且无 `Cargo.toml` 的目录运行 `cleanup` 会直接拒绝并要求显式传 `--repo <name>` 或 `--all-repos`。

## 2. 源码归档与按文件名过滤边界

- **单一非软链清单 + 跨平台 `tar` 兼容**：磁盘估算与打包统一消费 `collectRustArchiveFiles` 生成的同一份普通文件清单，使用 `tar -czf <archive> --no-recursion -C <rustDir> --null -T -`（兼容 macOS BSD `tar` 与 GNU `tar`），跳过全部符号链接与特殊设备节点。
- **目录与按名私密排除**：排除 `.git`、`target`、`.cargo-target`、`.build`、`build`、`dist`、`node_modules`、`.e2b-cache`、`data`、`logs`、`screenshots` 等重型/运行目录，并按文件名排除普通 `.git` 文件（linked worktree）、任意层级 `workflow.yaml`、`.env` / `.env.*`（保留 `.env.example`/`.sample`/`.template`）、`config.local.*`、`*.local.{yaml,yml,json,toml,env}`、`.cargo/credentials*`、`AGENTS.md`/`CLAUDE.md`/`GEMINI.md` 及 `*.pem`/`*.key`/`*.token`/`*.secret`/`*.sqlite*`/`*.db*`/`*.log`/`*.jsonl` 等后缀；单测所需的 `prompts/`、`tests/fixtures/`、`config/workflow.example.yaml` 原样保留。
- **重要边界声明**：上述排除**仅为文件名/路径级过滤**，不扫描源码或普通文本文件内容，**不承诺识别任意文件内嵌的明文密钥**。

## 3. 按任务动态选配 CPU / 内存与 10 GB 磁盘硬约束

1. **资源分档**：
   - **轻档（`s`：`2 vCPU / 2048 MB`）**：`fmt`、小 crate（`< 1500` 行）的 `check` / `clippy` / 增量单测。
   - **中档（`m`：`4 vCPU / 4096 MB`，主力默认）**：中型 crate / Workspace 常规单测与编译。
   - **高档（`l`：`8 vCPU / 8192 MB`）**：`release` / `all` / `--release-test` 或高内存链接防 OOM。
2. **10 GB 磁盘硬约束（超限自动转本地）**：
   - 启动前计算 `est_gb = template_base_gb + src_gb + task_target_gb + 0.5`；`est_gb >= 8.0 GB` 时自动跳过云端并回退本地执行。
   - 远端构建前执行 fail-closed `df -Pm /workspace` 检查：解析失败直接回退；可用 `< 2560 MiB` 先清理远端增量缓存；清理后仍 `< 2048 MiB` 或上传/解压/编译期间触发 `ENOSPC` 时立刻 `kill` 沙盒并回退本地。

## 4. 主目录共享缓存、Git 忽略校验与跨平台排队锁

- **零脏文件硬校验**：Git 仓库内所有候选缓存目录、最终锁文件与 `warm-sandboxes.json` 均强制校验**已忽略且未被 Git 追踪**（`git ls-files` 为空且 `git check-ignore --no-index` 命中），未配置忽略的仓库自动隔离至 `${XDG_CACHE_HOME:-~/.cache}/e2b-rust/<repo>-<hash12>`；显式 `--shared-target` / `--lock-file` 指向未忽略仓内路径时直接拒绝。
- **自适应缓存与锁推断优先级**：
  1. 主目录 `.build/cargo-target`（当 `.build` 存在、`Makefile` 使用 `alyse-make.lock` 或 `.gitignore` 显式忽略 `.build` 且通过忽略校验时优先命中）：若 `Makefile` 引用 `alyse-make.lock`，固定复用 `.build/alyse-make.lock`（禁止 `--lock-file` 绕开），否则用 `.build/e2b-cargo.lock`；
  2. 主目录 `.cargo-target`（锁 `.cargo-target/cargo.lock`，适配 `mochan-skills` 与非 Git 临时目录）；
  3. 已忽略的主目录 `target/`（锁 `target/.e2b-cargo.lock`）；
  4. 外部 XDG 缓存目录。
- **跨平台内核互斥锁**：
  - **macOS**：预打开无软链锁文件为 `fd=3`，通过 `/usr/bin/lockf -s /dev/fd/3 /bin/sh -c ...` 串行执行 `cargo` 及锁内原子签名安装；
  - **Linux**：预打开锁文件为 `fd=3`，通过 `/bin/sh -c '"$1" 3 && ...' sh <flock>` 使用 `flock(1)` 描述符模式跨 worktree 互斥直至安装结束（不依赖 `--fd`、不在工作目录产生文件 `3`）；
  - **无内核锁平台**：禁止显式共享缓存/锁覆写，默认改用进程独占临时 `CARGO_TARGET_DIR` 并在结束后清理。

## 5. 三道停机防线、隔离凭证与精确云端回退

- **三道强制停机防线**：一次性任务默认结束后立即 `kill`（超时 `600s`、`onTimeout=kill`）；仅显式传 `--keep-warm` 且成功时 `pause`（超时 `300s`、`onTimeout=pause`），任何失败、中断或盘满均强制 `kill`；捕获 `SIGINT`/`SIGTERM`/`SIGHUP`（含 `Sandbox.create` 在途保护）并在收尾打印 `sandbox_id / elapsed / final_state`，会话结束前执行 `e2b-rust cleanup`（或 `make e2b-cleanup`）。
- **跨平台分工**：E2B Linux 沙盒承担 `fmt`/`check`/`clippy`/`test`（Linux 主机可同步打 `release` 并下载安装）；macOS 主机 `--mode release` 直接本地编原生 Mach-O，`--mode all` 在云端通过后本地仅补跑单步 `cargo build -q --release`（自动清空 `--filter`）并在需要安装时显式绑定 `--bin` + 原子 `codesign`。
- **隔离凭证与零原文泄漏**：按 `E2B_API_KEY` → `~/.config/e2b/api_key`（`0600`/`0400` 合法，组/其他权限或软链 fail-closed 拒执行，子进程剥离 `E2B_ACCESS_TOKEN`）→ 缺失时回退 `~/.e2b/config.json` OAuth 会话（配置文件 JSON 损坏时仅输出固定常量提示，严禁回显原文或 token 片段）。
- **可选 `--fallback-on-cloud-error` 边界**：仅对 OAuth 未就绪/配置损坏、模板列表查询失败、无可用模板、未设 `E2B_SDK_PATH` 时找不到全局 SDK、`Sandbox.create` 异常这 5 类云端前置失败单次回退本地；本地密钥权限错误、显式损坏 `E2B_SDK_PATH`、信号中断或远端 `cargo` 非零退出（非 `ENOSPC`）绝不回退。
- **额度栏轻信号**：真实创建/复用云端沙盒收尾或 `cleanup` 实际 `kill` 沙盒后，原子写入 `e2b-build-signal` 通知 `mochan-bar` 按需刷新。
