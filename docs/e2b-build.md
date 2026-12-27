# E2B 云端编译试行规则（仅限 `mochan-skills`）

本文件为 `mochan-skills` 仓库 E2B 云端编译分档、10 GB 磁盘硬约束与停机防线的唯一事实源（不外溢至其他项目）。CLI 参数与示例另见 `node scripts/e2b-build.mjs --help`。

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
5. **隔离凭证优先级与防刷断通知**：
   - 云端操作按顺序解析凭证：① 环境变量 `E2B_API_KEY`；② 本机 `0600` 隔离密钥文件 `~/.config/e2b/api_key`（不依赖且不触发 OAuth 刷新，子进程自动剥离 `E2B_ACCESS_TOKEN` 防止双凭证冲突；文件权限过宽、软链或内容非法时 fail-closed 拒执行）；③ 仅当上述两项均缺失（`ENOENT`）时才回退 `e2b auth login` OAuth 会话。纯本地构建与 `--dry-run` 不读取密钥文件；所有日志与错误出口均自动脱敏。
   - 真实创建/复用云端沙盒收尾或 `cleanup` 实际 `kill` 沙盒后，向 `~/Library/Application Support/orca/plugins-data/quota-bar/e2b-build-signal`（非 macOS 为 `${XDG_CACHE_HOME:-~/.cache}/orca-quota-bar/e2b-build-signal`）原子写入轻量信号文件（仅当缓存目录已存在且属主合法时生效），通知 `mochan-bar` 额度栏按需刷新 E2B 状态。
