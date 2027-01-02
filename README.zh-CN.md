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
| **原生插件（`agy`）** | 6 | `SessionStart` / `PreToolUse` / `Stop` 生命周期钩子 + 按需/常驻规则 |
| **Orca Desktop 插件** | 2 | [`orca-plugins/`](orca-plugins/README.md) 本地桌面插件（`mochan-bar` 0.2.0 统一插件，合并多端额度与息屏防刷断 E2B 赠金、含 OpenCode 的本地用量与当前会话徽章、`linear-issues` 与 `workflow-relay` 右侧栏面板及无头 `host-bridge` 本地鉴权 Unix Socket 守护进程 · `update-advisor` 更新建议；背后 4 个 Rust 探针包，不进入 npm 包） |
| **独立 Skill 模块** | 20 | 11 个 Rust CLI · 3 个脚本 CLI · 6 个方法论与知识库 *（全仓共 23 份 `SKILL.md`）* |
| **独立 Rust 包** | 22 | 自包含 `edition = "2024"`（`MSRV 1.88`），支持 E2B 云端校验与本地自动回退 |
| **精选专用 Agent** | 2 | 只读 `security-reviewer` 与 `build-error-resolver`（1× 费率，并发 ≤ 2） |
| **npm 分发包** | 1 + 5 | `@cmochance/mochan-skills` + 5 个预编译平台 `optionalDependencies` *（零 `postinstall`）* |
| **安全与质量门禁** | 4 | `check-skills` · `check-npm` / `test-npm` · 离线五面 `audit-agentshield` · `audit-supply-chain` |
| **已归档模块** | 9 | 保留在 `archived/` 作历史参考（不参与自动加载） |

---

## 快速开始

### 环境要求

- **操作系统**：macOS（`arm64` / `x64`）、Linux（`x64` / `arm64`）或 Windows（`x64` 预览子集，详见[平台与宿主兼容性](#平台与宿主兼容性)）
- **Node.js**：`18+`（用于 `@cmochance/mochan-skills` npm CLI、`scripts/check-skills.mjs`、`scripts/audit-security.mjs` 与 `scripts/e2b-build.mjs`）
- **Rust** *（仅源码编译需要）*：`1.88+`（`cargo`，edition 2024）—— 使用 npm 预编译二进制时无需安装
- **宿主 CLI**：Antigravity CLI（`agy`，原生插件），以及可选的 Claude Code / Codex / Cursor
- **可选依赖**：Python `3.10+`（`linear-index`、`x-post-reader`、`tri-orchestrator` MCP 服务）；`x-search` 主通道需已装 `twitter-cli`、可选 `xai` 兜底需系统 `curl`（npm 安装用户通过 `~/.config/x-search/config.local.json` 或 `--config` 配置）；Linux 下 `agy-stats` 需系统 `libsqlite3`；仅在需要将 Linux `fmt`/`clippy`/`test` 卸载到云端时需 E2B CLI + `E2B_API_KEY`（`make e2b-templates`，详见 [`docs/e2b-build.md`](docs/e2b-build.md)）

### 方式一：通过 npm 安装（预编译二进制 · 零 `postinstall`）

[`@cmochance/mochan-skills`](package.json) 通过 5 个分平台 `optionalDependencies`（`darwin-arm64`、`darwin-x64`、`linux-x64`/`linux-arm64` `glibc`、`win32-x64`）分发预编译原生二进制，**不含任何 `postinstall` 脚本**（完整兼容 `--ignore-scripts`）。推送 `v*` tag 后由 [`.github/workflows/release.yml`](.github/workflows/release.yml) 通过 npm OIDC Trusted Publishing（`--provenance`）自动发布。

```bash
# 通过 npx 按需安装（复制至持久化目录，自动保留已有 config.local.*）
npx @cmochance/mochan-skills list
npx @cmochance/mochan-skills install --profile core --dry-run
npx @cmochance/mochan-skills install --profile core
npx @cmochance/mochan-skills install adaptive-review ecc-ref tdd-workflow --target agy,claude
npx @cmochance/mochan-skills update
npx @cmochance/mochan-skills uninstall <module...>    # 或 --all（保留 config.local.*、passphrase.local.* 与 *.jsonl）
npx @cmochance/mochan-skills doctor                   # 另有 `which <binary>`

# 或全局安装，在 PATH 暴露 `mochan-skills` 与 13 个独立 Rust CLI：
# agy-wt · agy-audit · agy-statusline · agy-stats · ar-route · agy-memory-vault · agy-instincts · session-archive · ecc-ref · ui-atlas · app-pitfalls · dot-bridge · x-search
npm install -g @cmochance/mochan-skills
```

内置 Profile：`core` · `portable` · `plugins` · `cli` · `docs` · `all`（定义见 [`manifests/modules.json`](manifests/modules.json)）。二进制按模块隔离安装在各自的 `bin/` 目录（`<plugin>/bin/` 或 `<skill>/bin/`），避免跨模块 `config.local.*` 冲突。通过 `npm install -g` 全局 shim 直接调用且尚未执行 `mochan-skills install` 时，`ui-atlas` 与 `app-pitfalls` 会通过 `UI_ATLAS_SKILL_ROOT` / `APP_PITFALLS_SKILL_ROOT` 自动定位随包内置资源（而执行 `mochan-skills install <module>` 才会把 `SKILL.md` 注册到宿主技能目录并保留本地 `config.local.json`）。macOS `arm64` 替换二进制时自动先删旧 inode 并调用 `/usr/bin/codesign`；Windows 暂存插件时自动将 `hooks.json` 改写为 `.exe`，并生成 `.cmd`/`.ps1` 启动器（无需管理员软链权限）。

### 方式二：从源码编译安装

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

# 其他插件：agy-context-audit、agy-guardrails、agy-worktree、tri-orchestrator
make install-context-audit  && agy plugin install "$(pwd)/agy-context-audit"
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
make install-ui-atlas         # -> ~/.local/bin/ui-atlas
make install-app-pitfalls     # -> ~/.local/bin/app-pitfalls
make install-dot-bridge       # -> ~/.local/bin/dot-bridge
make install-x-search         # -> ~/.local/bin/x-search
make install-session-archive  # -> ~/.local/bin/session-archive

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

1. 将对应目录下的 `config.example.*` 复制为 `config.local.*`（含密码模板的模块可将 `passphrase.example.txt` 复制为 `passphrase.local.txt`）并填入个人工作区 / 项目 ID 或本地路径（`config.local.*` 与 `passphrase.local.*` 均已忽略不入库）。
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

### 1. 运行时插件与护栏 *（6 个 `agy` 原生插件）*

| 插件 | 版本 | 生命周期 Hook | 技术栈 | 核心功能 | 安装入口 |
| :--- | :---: | :---: | :---: | :--- | :--- |
| [**`agy-cli-modify`**](agy-cli-modify/README.md) | `1.2.2` | `SessionStart` | Shell · Rules | `<40ms` 首帧工作区快照、轻量任务适度排查提示、先定位再切片规则、宿主专职调研 Bot / `research` 子代理分层路由、跨环境命令防错与输出限流、构建静默通过（Quiet-on-Success）。 | `agy plugin install` |
| [**`agy-anti-stall`**](agy-anti-stall/README.md) | `0.3.0` | `PreInvocation` · `Stop` | Rust · Rules | 静默思考隔离与阶段进展播报规则 + `<5ms` 0-Token 尾部倒序扫描（`anti-stall-guard`），含连续静默 4 步确定性 `PreInvocation` 提醒及五闸门双信号 `Stop` 护栏（支持已核实 Orca `send`/`reply` 异步派单与陈述句待拍板放行）。 | `make install-anti-stall` |
| [**`agy-context-audit`**](agy-context-audit/README.md) | `0.1.0` | `SessionStart` | Rust · Skill | 零常驻噪音周期体检：独立项目/全局 7 天 Markdown 双时间轴（`agy-audit`），首次进仓自动建 `never` 条目，跨项目跳过未到期全局体检。 | `make install-context-audit` |
| [**`agy-guardrails`**](agy-guardrails/README.md) | `1.1.0` | `PreToolUse` | Rust · Rules | 阻止篡改既有 linter/formatter/ignore 配置（含 Oxlint/Oxfmt），拦截前端新增原生 `<select>`，并在 `git commit` 前拦截硬编码密钥、`debugger` 与 AI 署名。 | `make install-guardrails` |
| [**`agy-worktree`**](agy-worktree/README.md) | `1.0.0` | `PreToolUse` | Rust · Rules · Skill | 会话隔离的 `agy-wt` CLI、`worktree-guard` 主仓 / `make install` / `--no-verify` 硬护栏、共享缓存配方与 6 步安全收尾 SOP。 | `make install-worktree` |
| [**`tri-orchestrator`**](tri-orchestrator/README.md) | `1.3.0` | `PreToolUse` | Rust · Python MCP · Skill | 三模型分级编排路由（`tri-router`）、`tri-readonly-guard` 只读隔离、临时索引零污染增量 Diff 与 `/swarm` 协作技能。 | `make install-readonly-guard` |

### 2. 代码审查、测试与安全 *（4 个模块）*

| 模块 | 技术栈 | 核心功能 | 安装入口 |
| :--- | :---: | :--- | :--- |
| [**`adaptive-review`**](adaptive-review/SKILL.md) | Rust · Skill · 2 Agents | 6 阶段低并发闭环审查（`Gate → Route → Review → Fix & Re-Test → Incremental Re-Review → Record`），内置 `ar-route`（13-lens 路由、0-Token 静态扫描、R1/R2 熔断、可选网页版 Gemini 与原生 `Gemini.app` `file-hook` `-1/-2/-3` 三会话池 `web-review`/`web-wait`/`web-release`/`web-archive` 桥接）及 `security-reviewer`、`build-error-resolver`。 | `make install-adaptive-review` + 软链 |
| [**`tdd-workflow`**](tdd-workflow/SKILL.md) | 纯 Skill | `RED → GREEN → REFACTOR` 流程、80% 覆盖率基准、外部 `*.plan.md` 不可信输入核验清单，以及 Local Checks / Target Acceptance 分离规范。 | 软链 Skill |
| [**`security-review`**](security-review/SKILL.md) | 纯 Skill | 日常编码防御性安全检查清单（密钥、输入校验、注入、AuthZ/RLS、XSS/CSRF/SSRF、符号链接/TOCTOU、供应链），与 `agy-guardrails` 协同。 | 软链 Skill |
| [**`swarm-eval`**](swarm-eval/SKILL.md) | 纯 Skill | 面向 Antigravity 原生 `/swarm` 的标准化多模型盲测横评与多视角只读并行审计协议（实时查模、独立临时报告目录隔离、看板禁贴正文防串台、收束即解散与基于启动基线的独立源码抽核 5 维评分）。 | 软链 Skill（agy） |

### 3. 记忆、持续学习与参考图谱 *（6 个 Rust CLI）*

| 模块 | 技术栈 | 核心功能 | 安装入口 |
| :--- | :---: | :--- | :--- |
| [**`agy-memory-vault`**](agy-memory-vault/README.md) | Rust · MCP · Skill | 跨 Agent 共享的 Markdown 记忆库 CLI 与 stdio MCP Server（100% 兼容 `ecc.memory.v1`）：`project/team/user` 三层隔离、只增不改、反向链接与 `doctor` 体检。 | `make install-memory-vault` + 软链 |
| [**`agy-instincts`**](agy-instincts/SKILL.md) | Rust · Skill | 零 Hook 持续学习（重构自 ECC `continuous-learning-v2`）：增量脱敏扫描 `transcript.jsonl`、单轮结构化提炼、`0.3–0.9` 置信度演进与记忆库导出。 | `make install-instincts` + 软链 |
| [**`session-archive`**](session-archive/SKILL.md) | Rust · Skill | 多 Agent 会话冷热分层归档与检索引擎（`session-archive`）：结构化脱敏、不可覆盖 `tar + zstd + age` 自定义密码加密上云（含隐藏子目录轨迹、截图/PDF 与 Orca 续聊状态库及 `restore --in-place` 原位恢复）、macOS File Provider 0 字节驱逐、六闸门安全清理与本地 SQLite FTS5 全文检索。 | `make install-session-archive` + 软链 |
| [**`ecc-ref`**](ecc-ref/SKILL.md) | Rust · Skill | 多源离线 Agent Harness 参考知识库（首源 `affaan-m/ECC`），渐进式 `L0 llms.txt → L1 ecc-ref find → L2 ecc-ref show` 先查后建检索。 | `make install-ecc-ref` + 软链 |
| [**`ui-atlas`**](ui-atlas/SKILL.md) | Rust · Skill · 图谱 | 前端 UI 控件、动效与 2D/3D 图形渐进式资产图谱（`L0 llms.txt → L1 ui-atlas find → L2 ui-atlas show` + `doctor`），内置本地可运行控件与精选开源栈目录。 | `make install-ui-atlas` + 软链 |
| [**`app-pitfalls`**](app-pitfalls/SKILL.md) | Rust · Skill · 问题库 | 外部桌面/浏览器应用纯后台调用问题库（`L0 llms.txt → L1 app-pitfalls find → L2 app-pitfalls show`，双层本机 `add` 叠加 + 源码仓 `promote` 回填）与 macOS 原生内存态 `<1ms` 假锁屏 / 隐藏态 `doctor` 体检。 | `make install-app-pitfalls` + 软链 |

### 4. 可观测性与效率 CLI *（7 个模块）*

| 模块 | 技术栈 | 核心功能 | 安装入口 |
| :--- | :---: | :--- | :--- |
| [**`agy-statusline`**](agy-statusline/SKILL.md) | Rust · Skill | 单二进制 `agy` 自定义状态栏与管理 CLI：路径智能缩写、Git/worktree 联动、Context 占用、缓存命中率、额度快照与可选 Gemini 像素小紫猫动画。 | `make install-statusline` + `agy-statusline install` |
| [**`agy-stats`**](agy-stats/SKILL.md) | Rust · Skill（`/stats`） | Claude Code `/stats` 风格用量统计：GitHub 风格热力图、分模型 Token 分布、连续活跃统计、`--skills` 盘点与交互式 TUI。 | `make install-stats` + 软链为 `stats` |
| [**`dot-bridge`**](dot-bridge/SKILL.md) | Rust · Skill | Orca 至 OpenAI Dot 桥接 CLI（`<=1536B` 锁定短 Prompt、锁定 `6.3Astra Ultra` 子代理、原生 macOS AX 逆序与尾部切片投递及 `orca computer` 回退、Linear 评论监听、`linear-idx` 文档/云盘归档与隔离 worktree 增量提交核验）。 | `make install-dot-bridge` + 软链 |
| [**`agy-canvas`**](agy-canvas/SKILL.md) | 脚本 · Skill | 本地回环浏览器画布薄封装，启动 Plan Canvas（方案逐段批注）与 UI Canvas（视口切换 / 拖拽微调导出）。 | 软链 `scripts/agy-canvas` + Skill |
| [**`linear-index`**](linear-index/SKILL.md) | Python · Skill | 全工作区多 Team 本地 Linear issue 索引（`linear-idx`）：毫秒级编号/关键词/状态/里程碑检索、增量 upsert、归档同步与 Issue 原生 Document 挂载/无损拉取（`linear-idx doc`）。 | 软链 `scripts/linear-idx` + Skill |
| [**`x-search`**](x-search/SKILL.md) | Rust · Skill | 只读 X（Twitter）搜索 CLI（`x-search`）：默认继承复用 `x-post-reader` 隔离小号、跨进程 `flock` 锁、900 秒限流熔断与会话级非阻塞独占租约（`lease` / `--lease-token`，退出码 `4`），支持可选 xAI Responses `x_search` 兜底与不可信数据边界。 | `make install-x-search` + 软链 |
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
- **两层公开/本地边界**：通用方法与源码入 Git；实例配置与本地密码严守 `config.local.*` / `passphrase.local.*`；预编译产物（`*/bin/`）不入库。
- **可选云端编译卸载**：`scripts/e2b-build.mjs`（在主仓库运行 `make install-e2b-rust` 可注册全局 `~/.local/bin/e2b-rust`）支持将任意独立 crate 与多包 Rust Workspace 的 Linux `fmt`/`clippy`/`test` 卸载至 E2B 沙盒，并在超限或开启云端异常回退时自适应复用主目录共享缓存与排队锁（传 `E2B_FLAGS=--force-local` 或 `--force-local` 可完全离线本地构建；详见 [`docs/e2b-build.md`](docs/e2b-build.md)）。
- **证据优先的闭环审查**：改动先过 0-Token 确定性门禁，再按 [`adaptive-review`](adaptive-review/SKILL.md) 执行低并发闭环审查（本仓档位与熔断细则详见 [`docs/review-tiers.md`](docs/review-tiers.md)）。

<details>
<summary><strong>仓库目录树</strong></summary>

```text
mochan-skills/
├── assets/               # Hero Banner（1280×640，兼作 GitHub Social Preview）
├── docs/                 # 按需参考文档（E2B 云端编译、审查档位、README 约定）
├── .github/              # CI 与多平台 npm 发版工作流、PR 模板与 YAML Issue 表单
├── cli/                  # 零依赖 npm 安装器 CLI（`mochan-skills`）与 13 个原生转发 shim
├── manifests/            # 声明式模块、二进制、平台与 Profile 清单
├── npm/                  # 5 个平台 optionalDependency 子包模板
├── scripts/
│   ├── check-skills.mjs  # SKILL.md frontmatter、字数预算、相对链接与 agy plugin validate 校验
│   ├── audit-security.mjs# 离线五面 AgentShield + ECC 供应链 IOC 扫描入口
│   ├── npm-pack.mjs      # 清单一致性、tarball 白名单校验与平台子包组装脚本
│   ├── lib/e2b-workspace.mjs # 跨仓 Rust Workspace 目标解析、共享缓存与归档过滤辅助模块
│   └── e2b-build.mjs     # 分档 E2B 云端 Rust CLI（`e2b-rust`，含共享缓存本地回退）
├── tests/                # npm 安装器 CLI 隔离单元测试（node:test）
├── orca-plugins/         # 本地 Orca Desktop 插件（`mochan-bar` 0.2.0 统一插件及其 `quota-bar`/`linear-issues`/`host-bridge` Rust 后端与 `workflow-relay` 面板，另含 `update-advisor`，不进入 npm 包）
├── agents-sync/          # 零常驻 macOS `launchd` / CLI 规则同步守护工具（`agents-sync-probe`，按宿主追踪全局规则与多仓库 `AGENTS.md` 差异并交 `bot:curator` 评估，不进入 npm 包）
├── orca-bot-watchdog/    # 零常驻 macOS `launchd` / CLI 专职 Bot 看门狗与无锁跨 Bot 中继 CLI（`orca-bot-watchdog`、`orca-bot-relay`，只读告警与接力状态联动，不进入 npm 包）
├── agy-cli-modify/       # 插件：SessionStart 工作区快照与提速规则
├── agy-anti-stall/       # 插件：静默思考隔离与进展播报规则 + Rust PreInvocation 与五闸门 Stop 钩子护栏
├── agy-context-audit/    # 插件：独立双时间轴 7 天上下文体检 SessionStart 钩子、CLI 与 Skill
├── agy-guardrails/       # 插件：Rust PreToolUse 配置防篡改、原生 <select>、提交密钥与 AI 署名门禁
├── agy-worktree/         # 插件：Rust worktree 生命周期 CLI 与 PreToolUse 护栏
├── tri-orchestrator/     # 插件：三模型分级路由 MCP 与只读隔离守卫
├── adaptive-review/      # Rust `ar-route` + 6 阶段审查 Skill + 2 专用 Agent
├── agy-memory-vault/     # Rust `ecc.memory.v1` Markdown 记忆库 CLI + MCP Server
├── agy-instincts/        # Rust 零 Hook 持续学习 CLI + Skill
├── session-archive/      # Rust 冷热分层会话归档（`age+zstd`、File Provider 驱逐、SQLite FTS5）CLI + Skill
├── ecc-ref/              # Rust 多源离线参考知识库 CLI + Skill
├── ui-atlas/             # Rust UI/动效/图形渐进式检索 CLI + 内置图谱资源 + Skill
├── app-pitfalls/         # Rust 外部应用后台调用问题库（双层叠加回填）与 macOS `doctor` CLI + Skill
├── agy-statusline/       # Rust 状态栏渲染器 + 像素小紫猫 CLI + Skill
├── agy-stats/            # Rust `/stats` 热力图与 Token 统计 CLI + Skill
├── dot-bridge/           # Rust Orca 至 Dot 桥接 CLI（短 Prompt、Linear 监听与核验）+ Skill
├── agy-canvas/           # 回环浏览器 Plan Canvas / UI Canvas 封装 + Skill
├── linear-index/         # Python 多 Team 本地 Linear 索引 CLI + Skill
├── x-search/             # Rust 只读 X（Twitter）搜索 CLI（隔离小号 + 可选 xAI 兜底）+ Skill
├── x-post-reader/        # Python 三层路由 X（Twitter）阅读器 CLI + Skill
├── Rust-Skill/           # Rust 三层知识库（含 MPL-2.0 deep/）
├── reverse-engineering/  # 授权安全研究与 CTF 方法论路由
├── tdd-workflow/         # TDD + 不可信 Plan 核验 Skill
├── security-review/      # 日常编码防御性安全检查清单 Skill
├── swarm-eval/           # 标准化 /swarm 多模型盲测横评与多视角只读并行审计 Skill
├── github-showcase/      # 通用 README 与 GitHub 展示页 Skill（init/upgrade/sync）
├── archived/             # 9 个已归档历史模块（不自动加载）
├── AGENTS.md             # 精简仓库级工程红线与按需文档指针
├── CONTRIBUTING.md       # 贡献指南与提交前核对清单
├── SECURITY.md           # 安全边界、护栏设计与漏洞反馈
├── Makefile              # 统一 check / test / build / install / audit 目标
├── package.json          # `@cmochance/mochan-skills` 主包清单（`files` 白名单，零 postinstall）
├── LICENSE               # 标准 MIT 许可原文（主仓库许可）
└── NOTICE                # 多许可边界说明（MPL-2.0 文件）与上游归属汇总
```

</details>

---

## 平台与宿主兼容性

以下状态仅代表已核实的真实能力边界，不虚标跨宿主完全对等。

| 操作系统 | 支持状态 | 说明 |
| :--- | :---: | :--- |
| **macOS `arm64` / `x64`** | 主力实测（`arm64`）· CI 交叉编译（`x64`） | 全量 26 个模块与 17 个 Rust 二进制。原生 Mach-O `--release`（原子 `rm -f` + adhoc `codesign`），支持 APFS `F_GETPATH`、File Provider 驱逐与 `.app` LaunchServices 清理。 |
| **Linux `x64` / `arm64`** | 已验证（`x64` 校验与 CI）· CI 原生（`arm64`） | 全量 26 个模块与 17 个 Rust 二进制（`ubuntu-22.04` / `ubuntu-22.04-arm`）。`agy-stats` 在切换 `bundled` `rusqlite` 前需系统 `libsqlite3`。 |
| **Windows `x64`** | 预览子集（`13/26` 模块） | 首期提供 `6/17` 原生 `.exe`（`anti-stall-guard`、`agy-guardrails`、`ar-route`、`ecc-ref`、`ui-atlas`、`app-pitfalls`）、`linear-index` 与全部 6 个纯文档 Skill；其余依赖 POSIX 的模块按单 Skill 独立 PR 推进（WSL 支持全量）。 |

| Agent 宿主 | 支持状态 | 可用组件 | 已知边界 |
| :--- | :---: | :--- | :--- |
| **Antigravity CLI（`agy`）** | 原生主力 | 全部 6 个插件、Hook、规则、16 个 Rust 包与 23 份 `SKILL.md` | 全生命周期基于 `agy 1.5.x` 验证。 |
| **Orca Desktop** | 本地桌面插件 | 统一插件 [`orca-plugins/mochan-bar`](orca-plugins/mochan-bar/README.md)（整合 [`quota-bar`](orca-plugins/quota-bar/README.md) `quota-bar-probe`、[`linear-issues`](orca-plugins/linear-issues/README.md) `linear-issues-probe` 右侧栏面板 + 状态栏、[`workflow-relay`](orca-plugins/workflow-relay/README.md) `workflow-relay-probe` 右侧栏流程图面板 + 状态徽章、无头 [`host-bridge`](orca-plugins/host-bridge/README.md) `host-bridge-probe`）· [`orca-plugins/update-advisor`](orca-plugins/update-advisor/README.md)（`update-advisor-probe`） | 需 Orca `>= 1.4.305`；通过 `orca plugin install` 安装（不进入 npm 分发包）。独立的零常驻 [`agents-sync`](agents-sync/README.md) 与 [`orca-bot-watchdog`](orca-bot-watchdog/README.md)（同包提供看门狗 `orca-bot-watchdog` 与无锁跨 Bot 中继 CLI `orca-bot-relay`）改由 macOS `launchd` / CLI 驱动。 |
| **Antigravity 2.0 / IDE** | 兼容（插件与规则） | 插件、Hook（`CHX-45` 多 `appDataDir` 探测）、Skills | 终端状态栏与 TUI 统计仅面向 CLI。 |
| **Claude Code** | 部分兼容（可移植） | 纯 Skill、`linear-index`、`x-search`、`x-post-reader`、`session-archive`、`agy-memory-vault` MCP | 不直接加载 `agy` 原生插件 `hooks.json`。 |
| **Codex / Cursor** | 部分兼容（可移植） | `agy-memory-vault`（`ecc.memory.v1` stdio MCP）、`session-archive`、`x-search` 及部分 Markdown Skill | 不适用 `agy` 专用 Hook 与 transcript 扫描器。 |

---

## 安全与质量门禁

每次 PR 与 `main` 推送均自动运行零依赖确定性检查（详见 [`.github/workflows/ci.yml`](.github/workflows/ci.yml) 与 [`SECURITY.md`](SECURITY.md)）：

```bash
# 1. 严格校验全部 SKILL.md YAML frontmatter、500 字符 description 预算、相对链接与原生 agy 插件（PATH 存在 agy 时）
node scripts/check-skills.mjs --strict

# 2. 离线五面 AgentShield 静态审计（密钥、通配符权限、Hook 注入、未锁版本 MCP、提示词注入特征）
make audit-agentshield

# 3. 校验 npm 清单、运行安装器 CLI 单元测试并核验 tarball 白名单（dry-run）
npm test && make check-npm

# 4. 供应链 IOC 扫描（仅本地执行 —— 需通过 `ecc-ref sync` 或 ECC_REF_ROOT 指向本地 affaan-m/ECC 镜像）
make audit-supply-chain
```

<details>
<summary><strong>完整 <code>Makefile</code> 目标速查</strong></summary>

- **校验与安全**：`make check-skills` · `make check-npm` · `make test-npm` · `make audit-agentshield` · `make audit-supply-chain`
- **E2B 云端沙盒**：`make e2b-templates` · `make e2b-status` · `make e2b-cleanup` · `make install-e2b-rust`
- **单 Crate 生命周期**（`check-*` / `test-*` / `build-*` / `install-*`）：
  - `readonly-guard`（`tri-orchestrator`）· `statusline`（`agy-statusline`）· `worktree`（`agy-worktree`）
  - `stats`（`agy-stats`）· `adaptive-review`（`ar-route`）· `ecc-ref`（`ecc-ref`）
  - `guardrails`（`agy-guardrails`）· `memory-vault`（`agy-memory-vault`）· `instincts`（`agy-instincts`）
  - `anti-stall`（`agy-anti-stall`）· `context-audit`（`agy-context-audit`）· `ui-atlas`（`ui-atlas`）· `app-pitfalls`（`app-pitfalls`）· `dot-bridge`（`dot-bridge`）· `x-search`（`x-search`）· `session-archive`（`session-archive`）
  - `mochan-bar`（`orca-plugins/mochan-bar`）· `quota-bar`（`orca-plugins/quota-bar`）· `linear-issues`（`orca-plugins/linear-issues`）· `update-advisor`（`orca-plugins/update-advisor`，本地构建）· `agents-sync`（`agents-sync`）· `orca-bot-watchdog`（`orca-bot-watchdog`）· `host-bridge`（`orca-plugins/host-bridge`）

执行 `make help` 查看全部目标的一行说明。

</details>

---

## 致谢与开源许可

本仓库原创代码、插件、规则、Skill 与脚本采用 **MIT License**（见根目录 [`LICENSE`](LICENSE)），各子目录中注明了独立上游许可的文件除外（完整汇总见根目录 [`NOTICE`](NOTICE)）：

> [!NOTE]
> **`Rust-Skill/references/deep/`** 收录的《Rust Design Patterns》章节移植自 [`rust-unofficial/patterns`](https://github.com/rust-unofficial/patterns)，遵循 **Mozilla Public License 2.0（MPL-2.0）** 文件级 copyleft 许可，仅作用于这些文件本身，不传染仓库其余部分。详见 [`Rust-Skill/NOTICE`](Rust-Skill/NOTICE) 与各文件头部声明。因此根 npm 包 [`package.json`](package.json) 标注 SPDX `"(MIT AND MPL-2.0)"`，根目录 [`LICENSE`](LICENSE) 保持标准 MIT 原文，5 个预编译平台二进制子包均为纯 `MIT`。

| 上游项目 | 涉及模块 | 许可 | 归属文件 |
| :--- | :--- | :---: | :--- |
| [`affaan-m/ECC`](https://github.com/affaan-m/ECC) | `agents-sync`、`agy-canvas`、`agy-cli-modify`、`agy-context-audit`、`agy-guardrails`、`agy-instincts`、`agy-memory-vault`、`app-pitfalls`、`dot-bridge`、`ecc-ref`、`github-showcase`、`orca-bot-watchdog`、`orca-plugins/`、`security-review`、`session-archive`、`swarm-eval`、`tdd-workflow`、`ui-atlas`、`cli/`、`scripts/` | MIT | [`NOTICE`](NOTICE) *（含 22 份模块 `NOTICE`）* |
| [`hejingzhouai/geminidock`](https://github.com/hejingzhouai/geminidock)、`KentoShimizu/zanei`、`e2e-inc/e2e`、`trycua/cua`、`openclaw/Peekaboo`、`mediar-ai/terminator` | `dot-bridge` *（异步编排与原生 macOS AX 尾部切片设计参考，零拷贝重写）* | MIT / Apache-2.0 | [`dot-bridge/NOTICE`](dot-bridge/NOTICE) |
| [`conao3/rust-x-search`](https://github.com/conao3/rust-x-search)、[`Tan35/xai-x-search-skill`](https://github.com/Tan35/xai-x-search-skill) | `x-search` *（CLI 输入校验、xAI `/v1/responses` 引用提取与 `cost_in_usd_ticks` 成本核算参考，零拷贝重写）* | MIT / Apache-2.0 | [`x-search/NOTICE`](x-search/NOTICE) |
| [`leonardomso/rust-skills`](https://github.com/leonardomso/rust-skills) | `Rust-Skill/references/rules/` *（265 条规则）* | MIT | [`Rust-Skill/NOTICE`](Rust-Skill/NOTICE) |
| [`rust-unofficial/patterns`](https://github.com/rust-unofficial/patterns) | `Rust-Skill/references/deep/` *（37 章）* | **MPL-2.0** | [`Rust-Skill/NOTICE`](Rust-Skill/NOTICE) |
| `obra/superpowers`、`alvinunreal/oh-my-opencode-slim`、`oil-oil/agy-fast-io`、`INK-Q/agy-fast`、`rtk-ai/rtk`、`JuliusBrussee/caveman`、`antigravity-token-optimizations` | `agy-cli-modify` *（设计思路借鉴，零拷贝重写）* | MIT / Apache-2.0 / 参考 | [`agy-cli-modify/NOTICE`](agy-cli-modify/NOTICE) |
| [`finktheartist/sakuga-vfx`](https://github.com/finktheartist/sakuga-vfx) | `ui-atlas/resources/entries/sakuga-button/` *（`button/button.js`，含本地补丁）* | MIT | [`ui-atlas/NOTICE`](ui-atlas/NOTICE) |

贡献流程与提交前校验规范请见 [`CONTRIBUTING.md`](CONTRIBUTING.md)。
