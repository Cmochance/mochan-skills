<p align="center">
  <img src="assets/hero.png" alt="mochan-skills — Rust-First Agent Harness · Plugins · Hooks · Skills" width="100%" />
</p>

<p align="center">
  <strong>语言 / Language:</strong>
  <a href="README.md">English</a> |
  <a href="README.zh-CN.md"><strong>简体中文</strong></a>
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT*-blue.svg" alt="MIT 许可（MPL-2.0 边界见 NOTICE）" /></a>
  <img src="https://img.shields.io/badge/Rust-1.88%2B%20(2024)-DEA584?logo=rust&logoColor=white" alt="Rust 1.88+ Edition 2024" />
  <a href="https://github.com/Cmochance/mochan-skills/actions/workflows/ci.yml"><img src="https://github.com/Cmochance/mochan-skills/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="SECURITY.md"><img src="https://img.shields.io/badge/AgentShield-Offline%205--Surface-2ea44f" alt="AgentShield 离线五面审计" /></a>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Antigravity-Primary%20Native-BB9AF7" alt="Antigravity 原生主力" />
  <img src="https://img.shields.io/badge/Claude%20Code-Skills%20%2B%20MCP-7AA2F7" alt="Claude Code Skills + MCP" />
  <img src="https://img.shields.io/badge/Codex%20%26%20Cursor-MCP%20%2B%20Selected-7DCFFF" alt="Codex 与 Cursor" />
  <a href="https://github.com/Cmochance/mochan-skills/commits/main"><img src="https://img.shields.io/github/last-commit/Cmochance/mochan-skills?style=flat" alt="最近提交" /></a>
</p>

<p align="center">
  <a href="#快速开始">快速开始</a> ·
  <a href="#组件目录">组件目录</a> ·
  <a href="#架构与工程原则">架构原则</a> ·
  <a href="#平台与宿主兼容性">兼容性</a> ·
  <a href="#安全与质量门禁">安全门禁</a> ·
  <a href="#致谢与开源许可">许可声明</a>
</p>

---

# mochan-skills

**Rust 优先**的 AI 编程 Agent Harness 插件、生命周期护栏、跨 Agent 记忆库、终端可观测工具与工程技能集合 —— 原生面向 **Antigravity CLI（`agy`）** 深度构建，并通过可移植 Skill 与 `ecc.memory.v1` MCP 兼容 **Claude Code**、**Codex** 与 **Cursor**。

```text
search-first -> worktree -> tdd -> guardrails -> adaptive-review -> anti-stall -> memory & instincts
```

> **两层结构隔离**：每个组件将可复用的方法论与源码放在公开层（`SKILL.md`、`rules/`、`config.example.*`），实例 ID、本地路径与凭证一律留在已 `.gitignore` 的 `config.local.*` 中，**永不提交入库**。

## 资产总览

| 类别 | 数量 | 核心能力 |
| :--- | ---: | :--- |
| **原生插件（`agy`）** | 5 | `SessionStart` / `PreToolUse` / `Stop` 生命周期钩子 + 常驻 `AGENTS.md` 规则 |
| **独立 Skill 模块** | 14 | 6 个 Rust CLI · 3 个脚本 CLI · 5 个方法论与知识库 *（全仓共 16 份 `SKILL.md`）* |
| **独立 Rust 包** | 10 | 自包含 `edition = "2024"`（`MSRV 1.88`），支持 E2B 云端校验与本地自动回退 |
| **精选专用 Agent** | 2 | 只读 `security-reviewer` 与 `build-error-resolver`（1× 费率，并发 ≤ 2） |
| **安全与质量门禁** | 3 | `check-skills` · 离线五面 `audit-agentshield` · `audit-supply-chain` IOC 扫描 |
| **已归档模块** | 9 | 保留在 `archived/` 作历史参考（不参与自动加载） |

---

## 快速开始

### 环境要求

- **操作系统**：macOS `arm64`（主力日用）或 Linux `x86_64`
- **Rust**：`1.88+`（`cargo`，edition 2024），用于编译原生 Rust CLI 与 Hook
- **Node.js**：`18+`（用于 `scripts/check-skills.mjs`、`scripts/audit-security.mjs` 与 `scripts/e2b-build.mjs`）
- **宿主 CLI**：Antigravity CLI（`agy`，原生插件），以及可选的 Claude Code / Codex / Cursor
- **可选依赖**：Python `3.10+`（`linear-index`、`x-post-reader`、`tri-orchestrator` MCP 服务）；仅在需要将 Linux `fmt`/`clippy`/`test` 卸载到云端时需 E2B CLI + `E2B_API_KEY`（`make e2b-templates`，详见 [`AGENTS.md`](AGENTS.md)）

先将仓库克隆到固定路径（全局软链与插件构建均指向主仓库）：

```bash
git clone https://github.com/Cmochance/mochan-skills.git
cd mochan-skills
```

### 按需安装（只装你用得到的组件）

> [!TIP]
> **没有配置 E2B？** 默认 `make check-*` / `test-*` / `install-*` 会先调用 E2B 云端模板做 Linux 校验再本地链接。传入 `E2B_FLAGS=--force-local`（如 `make install-anti-stall E2B_FLAGS=--force-local` 或 `export E2B_FLAGS=--force-local`）即可**完全使用本机 Rust 工具链离线构建与测试**。

#### A. Antigravity 原生插件（Hooks + 常驻规则）

编译原生 Rust 钩子二进制（如该插件包含 `rust/`）、严格校验后安装至 `~/.gemini/config/plugins/`：

```bash
# 示例：组合安装 agy-anti-stall 与 agy-cli-modify（v1.2.0+ 已解除规则冲突）
make install-anti-stall
agy plugin validate "$(pwd)/agy-anti-stall" --strict
agy plugin install "$(pwd)/agy-anti-stall"
agy plugin install "$(pwd)/agy-cli-modify"

# 其他插件：agy-guardrails、agy-worktree、tri-orchestrator
make install-guardrails     && agy plugin install "$(pwd)/agy-guardrails"
make install-worktree       && agy plugin install "$(pwd)/agy-worktree"
make install-readonly-guard && agy plugin install "$(pwd)/tri-orchestrator"
```

#### B. Rust CLI + Skill 模块

每条 `make install-*` 会将 release 二进制原子写入 `<module>/bin/`（Apple Silicon 自动先删旧 inode 再执行 adhoc `codesign`，避免签名缓存触发 `SIGKILL`），并软链至 `~/.local/bin/`：

```bash
make install-statusline       # -> ~/.local/bin/agy-statusline
make install-stats            # -> ~/.local/bin/agy-stats
make install-adaptive-review  # -> ~/.local/bin/ar-route
make install-memory-vault     # -> ~/.local/bin/agy-memory-vault
make install-instincts        # -> ~/.local/bin/agy-instincts
make install-ecc-ref          # -> ~/.local/bin/ecc-ref

# 按需将 Skill 目录软链至 Antigravity CLI
mkdir -p ~/.gemini/config/skills
ln -sfn "$(pwd)/agy-statusline" ~/.gemini/config/skills/agy-statusline
ln -sfn "$(pwd)/agy-stats"      ~/.gemini/config/skills/stats
```

#### C. 纯知识库与脚本类 Skill

```bash
# Antigravity CLI
mkdir -p ~/.gemini/config/skills
ln -sfn "$(pwd)/tdd-workflow" ~/.gemini/config/skills/tdd-workflow

# Claude Code
mkdir -p ~/.claude/skills
ln -sfn "$(pwd)/tdd-workflow" ~/.claude/skills/tdd-workflow

# 脚本类 CLI（同时软链可执行入口）
mkdir -p ~/.local/bin
ln -sfn "$(pwd)/linear-index/scripts/linear-idx" ~/.local/bin/linear-idx
ln -sfn "$(pwd)/x-post-reader/scripts/x-read"    ~/.local/bin/x-read
ln -sfn "$(pwd)/agy-canvas/scripts/agy-canvas"   ~/.local/bin/agy-canvas
```

### 本地配置约定

1. 将对应目录下的 `config.example.*` 复制为 `config.local.*` 并填入个人工作区 / 项目 ID 或本地路径（`config.local.*` 已忽略不入库）。
2. 索引生成物（`*.jsonl`）与编译产物（`*/bin/`）不提交到 Git。
3. 随时运行仓库级校验与离线安全审计：

```bash
node scripts/check-skills.mjs --strict
make audit-agentshield
```

> [!IMPORTANT]
> `make install-*` **只能在主仓库目录执行**，严禁在 linked `git worktree` 内执行。`Makefile` 已内置 `assert_main_repo` 拦截，防止全局 `~/.local/bin/` 软链指向即将删除的临时目录。

---

## 组件目录

### 1. 运行时插件与护栏 *（5 个 `agy` 原生插件）*

| 插件 | 版本 | 生命周期 Hook | 技术栈 | 核心功能 | 安装入口 |
| :--- | :---: | :---: | :---: | :--- | :--- |
| [**`agy-cli-modify`**](agy-cli-modify/README.md) | `1.2.0` | `SessionStart` | Shell · Rules | `<40ms` 首帧工作区快照、符号骨架与非对称切片规则、构建静默通过（Quiet-on-Success）、`zsh` 防阻塞。 | `agy plugin install` |
| [**`agy-anti-stall`**](agy-anti-stall/README.md) | `0.1.0` | `Stop` | Rust · Rules | “边做边说”阶段播报规则 + `<5ms` 0-Token 尾部倒序扫描（`anti-stall-guard`），四闸门双信号拦截 `NO_TOOL_CALL` 断链并原会话续跑。 | `make install-anti-stall` |
| [**`agy-guardrails`**](agy-guardrails/README.md) | `1.0.0` | `PreToolUse` | Rust · Rules | 阻止篡改既有 linter / formatter / ignore 配置（`config-protection`），并在 `git commit` 前扫描暂存区拦截硬编码密钥与 `debugger`。 | `make install-guardrails` |
| [**`agy-worktree`**](agy-worktree/README.md) | `1.0.0` | `PreToolUse` | Rust · Rules · Skill | 会话隔离的 `agy-wt` CLI、`worktree-guard` 主仓 / `make install` / `--no-verify` 硬护栏、共享缓存配方与 6 步安全收尾 SOP。 | `make install-worktree` |
| [**`tri-orchestrator`**](tri-orchestrator/README.md) | `1.3.0` | `PreToolUse` | Rust · Python MCP · Skill | 三模型分级编排路由（`tri-router`）、`tri-readonly-guard` 只读隔离、临时索引零污染增量 Diff 与 `/swarm` 协作技能。 | `make install-readonly-guard` |

### 2. 代码审查、测试与安全 *（3 个模块）*

| 模块 | 技术栈 | 核心功能 | 安装入口 |
| :--- | :---: | :--- | :--- |
| [**`adaptive-review`**](adaptive-review/SKILL.md) | Rust · Skill · 2 Agents | 6 阶段低并发闭环审查（`Gate → Route → Review → Fix & Re-Test → Incremental Re-Review → Record`），内置 `ar-route`（13-lens 路由、0-Token 静态扫描、R1/R2 熔断）及 `security-reviewer`、`build-error-resolver`。 | `make install-adaptive-review` + 软链 |
| [**`tdd-workflow`**](tdd-workflow/SKILL.md) | 纯 Skill | `RED → GREEN → REFACTOR` 流程、80% 覆盖率基准、外部 `*.plan.md` 不可信输入核验清单，以及 Local Checks / Target Acceptance 分离规范。 | 软链 Skill |
| [**`security-review`**](security-review/SKILL.md) | 纯 Skill | 日常编码防御性安全检查清单（密钥、输入校验、注入、AuthZ/RLS、XSS/CSRF/SSRF、符号链接/TOCTOU、供应链），与 `agy-guardrails` 协同。 | 软链 Skill |

### 3. 记忆、持续学习与参考图谱 *（3 个 Rust CLI）*

| 模块 | 技术栈 | 核心功能 | 安装入口 |
| :--- | :---: | :--- | :--- |
| [**`agy-memory-vault`**](agy-memory-vault/README.md) | Rust · MCP · Skill | 跨 Agent 共享的 Markdown 记忆库 CLI 与 stdio MCP Server（100% 兼容 `ecc.memory.v1`）：`project/team/user` 三层隔离、只增不改、反向链接与 `doctor` 体检。 | `make install-memory-vault` + 软链 |
| [**`agy-instincts`**](agy-instincts/SKILL.md) | Rust · Skill | 零 Hook 持续学习（重构自 ECC `continuous-learning-v2`）：增量脱敏扫描 `transcript.jsonl`、单轮结构化提炼、`0.3–0.9` 置信度演进与记忆库导出。 | `make install-instincts` + 软链 |
| [**`ecc-ref`**](ecc-ref/SKILL.md) | Rust · Skill | 多源离线 Agent Harness 参考知识库（首源 `affaan-m/ECC`），渐进式 `L0 llms.txt → L1 ecc-ref find → L2 ecc-ref show` 先查后建检索。 | `make install-ecc-ref` + 软链 |

### 4. 可观测性与效率 CLI *（5 个模块）*

| 模块 | 技术栈 | 核心功能 | 安装入口 |
| :--- | :---: | :--- | :--- |
| [**`agy-statusline`**](agy-statusline/SKILL.md) | Rust · Skill | 单二进制 `agy` 自定义状态栏与管理 CLI：路径智能缩写、Git/worktree 联动、Context 占用、缓存命中率、额度快照与可选 Gemini 像素小紫猫动画。 | `make install-statusline` + `agy-statusline install` |
| [**`agy-stats`**](agy-stats/SKILL.md) | Rust · Skill（`/stats`） | Claude Code `/stats` 风格用量统计：GitHub 风格热力图、分模型 Token 分布、连续活跃统计、`--skills` 盘点与交互式 TUI。 | `make install-stats` + 软链为 `stats` |
| [**`agy-canvas`**](agy-canvas/SKILL.md) | 脚本 · Skill | 本地回环浏览器画布薄封装，启动 Plan Canvas（方案逐段批注）与 UI Canvas（视口切换 / 拖拽微调导出）。 | 软链 `scripts/agy-canvas` + Skill |
| [**`linear-index`**](linear-index/SKILL.md) | Python · Skill | 全工作区多 Team 本地 Linear issue 索引（`linear-idx`）：毫秒级编号/关键词/状态/里程碑检索、增量 upsert 与归档同步。 | 软链 `scripts/linear-idx` + Skill |
| [**`x-post-reader`**](x-post-reader/SKILL.md) | Python · Skill | 三层路由 X（Twitter）阅读器（`x-read`）：FxEmbed（单帖/`note_tweet`）→ Jina Reader（`X Article`）→ `twitter-cli` 兜底（硬隔离本地钥匙串）。 | 软链 `scripts/x-read` + Skill |

### 5. 领域知识库与文档规范 *（3 个纯 Skill）*

| 模块 | 技术栈 | 核心功能 | 安装入口 |
| :--- | :---: | :--- | :--- |
| [**`Rust-Skill`**](Rust-Skill/README.md) | 纯 Skill | Router-first Rust 三层知识库：17 个子域、`error-codes.md`、265 条规则、28 篇配方、18 篇示例、37 章设计模式 *（MPL-2.0）* 与模板。 | 软链 Skill |
| [**`reverse-engineering`**](reverse-engineering/SKILL.md) | 纯 Skill | 授权安全研究、防御性逆向与 CTF 方法论路由（二进制 / 移动端 / Web / 固件 / 加密 / pwn / patch-diff / LLM 安全 / 恶意样本）；已剥离全部护栏绕过文本。 | 软链 Skill |
| [**`github-showcase`**](github-showcase/SKILL.md) | 纯 Skill | 通用 README 与 GitHub 展示页工作流（`init` / `upgrade` / `sync`）：三档蓝图、双语对齐、SPDX 原文 `LICENSE` + `NOTICE`、模板、最小 CI、`1280×640` Banner 与相对链接校验。 | 软链 Skill |

<details>
<summary><strong>已归档组件（<code>archived/</code> 下 9 项 —— 保留历史参考，不参与加载）</strong></summary>

| 模块 | 原用途 |
| :--- | :--- |
| `archived/bilibili-compact-mcp` | B 站视频信息 / 字幕 / ASR / 弹幕 / 评论 MCP Server |
| `archived/bilibili2mp3` | B 站视频音频提取为 MP3，内嵌 CC 字幕歌词（USLT/SYLT + LRC） |
| `archived/codex-e2e-test` | 经 CDP 驱动 Codex Desktop 的 E2E / 冒烟脚本 |
| `archived/merge-closeout` | 旧版 step 0–6 合并收尾 SOP（已由 `agy-worktree` 替代） |
| `archived/multi-pr-sop` | Stacked PR + 双工具 review 的 A–H 流程 SOP |
| `archived/plane-index` | Plane 本地索引（PM 已切回 Linear，见 `linear-index`） |
| `archived/release-flow` | 旧版发版全流程 SOP |
| `archived/tiered-review` | 旧版分级审查（已由 `adaptive-review` 替代） |
| `archived/transfer-bug-recorder` | Codex 桌面 UI 报错分类与记录知识库 |

</details>

---

## 架构与工程原则

- **热路径 Rust 优先**：生命周期钩子、状态栏渲染、日志尾扫与 Diff 路由全部编译为原生单二进制，无解释器启动开销。
- **独立 Rust 包**：每个 Rust 模块在自身 `<module>/rust/` 维护独立 `Cargo.toml` 与 `Cargo.lock`（`agy-worktree/rust/` 为 3-crate 微 Workspace），不在仓库根强绑单一锁文件。
- **两层公开/本地边界**：通用方法与源码入 Git；实例配置严守 `config.local.*`；预编译产物（`*/bin/`）不入库。
- **E2B 云端编译 + 10 GB Fail-Closed 本地回退**：`scripts/e2b-build.mjs` 按档位（`s`/`m`/`l`）在 E2B 云端执行 Linux `fmt`/`clippy`/`test` 并绑定强制停机防线；预估占用 `≥ 8.0 GB` 时自动切回本地共享缓存（`CARGO_TARGET_DIR=.cargo-target` + `lockf` 排队锁）；macOS release 直接本机编译签名。
- **低并发、证据优先的闭环审查**：`adaptive-review` 坚持 0-Token 确定性门禁前置、子代理并发 `≤ 2`、一次性批量对抗 Verifier、最多 2 轮（`R1 + R2`）熔断，严格区分 **Local Checks** 与 **Target Acceptance**。

<details>
<summary><strong>仓库目录树</strong></summary>

```text
mochan-skills/
├── assets/               # Hero Banner（1280×640，兼作 GitHub Social Preview）
├── .github/              # CI 工作流、PR 模板与 YAML Issue 表单
├── scripts/
│   ├── check-skills.mjs  # SKILL.md frontmatter、字数预算、相对链接与 agy plugin validate 校验
│   ├── audit-security.mjs# 离线五面 AgentShield + ECC 供应链 IOC 扫描入口
│   └── e2b-build.mjs     # 分档 E2B 云端 Rust 构建器（含 10 GB 本地回退）
├── agy-cli-modify/       # 插件：SessionStart 工作区快照与提速规则
├── agy-anti-stall/       # 插件：阶段进度播报规则 + Rust Stop 防断链钩子
├── agy-guardrails/       # 插件：Rust PreToolUse 配置防篡改与提交密钥门禁
├── agy-worktree/         # 插件：Rust worktree 生命周期 CLI 与 PreToolUse 护栏
├── tri-orchestrator/     # 插件：三模型分级路由 MCP 与只读隔离守卫
├── adaptive-review/      # Rust `ar-route` + 6 阶段审查 Skill + 2 专用 Agent
├── agy-memory-vault/     # Rust `ecc.memory.v1` Markdown 记忆库 CLI + MCP Server
├── agy-instincts/        # Rust 零 Hook 持续学习 CLI + Skill
├── ecc-ref/              # Rust 多源离线参考知识库 CLI + Skill
├── agy-statusline/       # Rust 状态栏渲染器 + 像素小紫猫 CLI + Skill
├── agy-stats/            # Rust `/stats` 热力图与 Token 统计 CLI + Skill
├── agy-canvas/           # 回环浏览器 Plan Canvas / UI Canvas 封装 + Skill
├── linear-index/         # Python 多 Team 本地 Linear 索引 CLI + Skill
├── x-post-reader/        # Python 三层路由 X（Twitter）阅读器 CLI + Skill
├── Rust-Skill/           # Rust 三层知识库（含 MPL-2.0 deep/）
├── reverse-engineering/  # 授权安全研究与 CTF 方法论路由
├── tdd-workflow/         # TDD + 不可信 Plan 核验 Skill
├── security-review/      # 日常编码防御性安全检查清单 Skill
├── github-showcase/      # 通用 README 与 GitHub 展示页 Skill（init/upgrade/sync）
├── archived/             # 9 个已归档历史模块（不自动加载）
├── AGENTS.md             # 仓库级工程、E2B 编译与审查规范
├── CONTRIBUTING.md       # 贡献指南与提交前核对清单
├── SECURITY.md           # 安全边界、护栏设计与漏洞反馈
├── Makefile              # 统一 check / test / build / install / audit 目标
├── LICENSE               # 标准 MIT 许可原文（主仓库许可）
└── NOTICE                # 多许可边界说明（MPL-2.0 文件）与上游归属汇总
```

</details>

---

## 平台与宿主兼容性

以下状态仅代表已核实的真实能力边界，不虚标跨宿主完全对等。

| 操作系统 | 支持状态 | 说明 |
| :--- | :---: | :--- |
| **macOS `arm64`** | 主力实测 | 原生 Mach-O `--release`（原子 `rm -f` + adhoc `codesign`），支持 APFS `F_GETPATH` 与 `.app` LaunchServices 清理。 |
| **Linux `x86_64`** | 已验证（校验与单测） | 通过 E2B 云端 Rust 编译及 GitHub Actions CI（`check-skills`、`audit-agentshield`）持续验证。 |
| **Windows** | 暂不支持原生 | 未在原生 Windows 验证；Unix 系统调用（`libc::flock`、`O_NOFOLLOW`、`lockf`）面向 macOS/Linux，建议使用 WSL。 |

| Agent 宿主 | 支持状态 | 可用组件 | 已知边界 |
| :--- | :---: | :--- | :--- |
| **Antigravity CLI（`agy`）** | 原生主力 | 全部 5 个插件、Hook、规则、10 个 Rust 包与 16 份 `SKILL.md` | 全生命周期基于 `agy 1.5.x` 验证。 |
| **Antigravity 2.0 / IDE** | 兼容（插件与规则） | 插件、Hook（`CHX-45` 多 `appDataDir` 探测）、Skills | 终端状态栏与 TUI 统计仅面向 CLI。 |
| **Claude Code** | 部分兼容（可移植） | 纯 Skill、`linear-index`、`x-post-reader`、`agy-memory-vault` MCP | 不直接加载 `agy` 原生插件 `hooks.json`。 |
| **Codex / Cursor** | 部分兼容（可移植） | `agy-memory-vault`（`ecc.memory.v1` stdio MCP）及部分 Markdown Skill | 不适用 `agy` 专用 Hook 与 transcript 扫描器。 |

---

## 安全与质量门禁

每次 PR 与 `main` 推送均自动运行零依赖确定性检查（详见 [`.github/workflows/ci.yml`](.github/workflows/ci.yml) 与 [`SECURITY.md`](SECURITY.md)）：

```bash
# 1. 严格校验全部 SKILL.md YAML frontmatter、500 字符 description 预算、相对链接与原生 agy 插件（PATH 存在 agy 时）
node scripts/check-skills.mjs --strict

# 2. 离线五面 AgentShield 静态审计（密钥、通配符权限、Hook 注入、未锁版本 MCP、提示词注入特征）
make audit-agentshield

# 3. 供应链 IOC 扫描（仅本地执行 —— 需通过 `ecc-ref sync` 或 ECC_REF_ROOT 指向本地 affaan-m/ECC 镜像）
make audit-supply-chain
```

<details>
<summary><strong>完整 <code>Makefile</code> 目标速查</strong></summary>

- **校验与安全**：`make check-skills` · `make audit-agentshield` · `make audit-supply-chain`
- **E2B 云端沙盒**：`make e2b-templates` · `make e2b-status` · `make e2b-cleanup`
- **单 Crate 生命周期**（`check-*` / `test-*` / `build-*` / `install-*`）：
  - `readonly-guard`（`tri-orchestrator`）· `statusline`（`agy-statusline`）· `worktree`（`agy-worktree`）
  - `stats`（`agy-stats`）· `adaptive-review`（`ar-route`）· `ecc-ref`（`ecc-ref`）
  - `guardrails`（`agy-guardrails`）· `memory-vault`（`agy-memory-vault`）· `instincts`（`agy-instincts`）
  - `anti-stall`（`agy-anti-stall`）

执行 `make help` 查看全部目标的一行说明。

</details>

---

## 致谢与开源许可

本仓库原创代码、插件、规则、Skill 与脚本采用 **MIT License**（见根目录 [`LICENSE`](LICENSE)），各子目录中注明了独立上游许可的文件除外（完整汇总见根目录 [`NOTICE`](NOTICE)）：

> [!NOTE]
> **`Rust-Skill/references/deep/`** 收录的《Rust Design Patterns》章节移植自 [`rust-unofficial/patterns`](https://github.com/rust-unofficial/patterns)，遵循 **Mozilla Public License 2.0（MPL-2.0）** 文件级 copyleft 许可，仅作用于这些文件本身，不传染仓库其余部分。详见 [`Rust-Skill/NOTICE`](Rust-Skill/NOTICE) 与各文件头部声明。

| 上游项目 | 涉及模块 | 许可 | 归属文件 |
| :--- | :--- | :---: | :--- |
| [`affaan-m/ECC`](https://github.com/affaan-m/ECC) | `agy-canvas`、`agy-guardrails`、`agy-instincts`、`agy-memory-vault`、`ecc-ref`、`github-showcase`、`security-review`、`tdd-workflow`、`scripts/` | MIT | [`NOTICE`](NOTICE) *（含 8 份模块 `NOTICE`）* |
| [`leonardomso/rust-skills`](https://github.com/leonardomso/rust-skills) | `Rust-Skill/references/rules/` *（265 条规则）* | MIT | [`Rust-Skill/NOTICE`](Rust-Skill/NOTICE) |
| [`rust-unofficial/patterns`](https://github.com/rust-unofficial/patterns) | `Rust-Skill/references/deep/` *（37 章）* | **MPL-2.0** | [`Rust-Skill/NOTICE`](Rust-Skill/NOTICE) |
| `oil-oil/agy-fast-io`、`INK-Q/agy-fast`、`rtk-ai/rtk`、`JuliusBrussee/caveman`、`antigravity-token-optimizations` | `agy-cli-modify` *（设计思路借鉴，零拷贝重写）* | MIT / 参考 | [`agy-cli-modify/NOTICE`](agy-cli-modify/NOTICE) |

贡献流程与提交前校验规范请见 [`CONTRIBUTING.md`](CONTRIBUTING.md)。
