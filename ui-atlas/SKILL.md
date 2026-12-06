---
name: ui-atlas
description: >-
  前端 UI 控件、交互动效、2D/3D Canvas 图形、数据可视化或设计资产选型与开发前的渐进式本地检索工具（L0 llms.txt -> L1 ui-atlas find -> L2 ui-atlas show）。在编写或选型任何按钮/表单/弹窗/动效/画布/3D 方案前触发，优先复用本地可运行控件与已验证开源栈，避免盲目从零手写或引入过期库。
---

# ui-atlas — 三层渐进式 UI 与动效资产检索

索引数据随本技能内置于 `resources/`（含 `entries/` 本地可运行控件 + `catalog/` 外部开源资源库），由只读 Rust CLI `ui-atlas` 提供检索。可选通过 `config.local.json`（参考 [config.example.json](config.example.json)）、`UI_ATLAS_ROOT` 或 `--root <dir>` 覆盖数据目录。

## 触发时机

凡涉及以下任一任务，**动手写代码或引入新包前**先走本检索流程：
- 前端 UI 控件（button、input、modal、popover、tabs、combobox、slider、toast 等）
- 交互动效与过渡（layout transition、spring、timeline、stagger、数字滚动、粒子特效）
- 2D / 3D 图形渲染（交互画布、白板、矢量绘图、WebGL / WebGPU / 3D 场景）
- 数据可视化、Design Tokens / Icons 或前端媒体/3D 资产管线选型

## 三步渐进式检索 SOP（防上下文膨胀）

### Step 1（L0）：先读 `llms.txt`
先读取本技能目录下的 [resources/llms.txt](resources/llms.txt)（严格 `≤ 80` 行）。若其中的「本地可运行控件」或「默认前端首选栈（`preferred`）」已明确覆盖当前需求，直接跳到 Step 3 核验详情即可，无需额外搜索。

### Step 2（L1）：单命令 `ui-atlas find` Top-5 检索
L0 未命中时，以**单条独立命令**直接调用 `ui-atlas`（**不要拼管道、`&&` 或环境变量前缀**，以保留 CLI 前缀自动审批）：

```bash
ui-atlas status
ui-atlas doctor
ui-atlas find "数字滚动"
ui-atlas find --domain motion --framework react
ui-atlas find --domain graphics --slot interactive-2d-canvas
ui-atlas find blender --include-pipeline
```

常用参数：`--domain`、`--kind`、`--slot`、`--framework`、`--status`、`--layer entries|catalog|all`、`--scope frontend-runtime|asset-pipeline|all`、`--include-pipeline`（默认隐藏离线 DCC/导出工具）、`--limit <n>`（默认 5）、`--json`。环境或索引异常时运行 `ui-atlas doctor`（支持 `--json`）检查数据目录、`schemaVersion` 与 `llms.txt` 行数预算。

### Step 3（L2）：采纳前必调 `ui-atlas show <id>`
命中候选后，**在安装或拷贝前**运行 `ui-atlas show <id>` 核对完整 L2 事实：
- 检查 `Avoid when` 是否命中当前场景；
- 检查风险标记：`[CANDIDATE]`（浏览器/可访问性未全验证）、`[STALE]` / `[DEPRECATED]`（已停止维护）、`[GPL]`（协议边界）、`[PIPELINE]`（非前端运行时依赖）；
- 本地 `entries/` 控件进一步读取本技能目录下对应 `resources/entries/<id>/README.md` 与 `meta.json`。

## 选型优先级与兜底纪律

1. **严格分级优先**：`entries(core > approved)` → `catalog(preferred > verified)` → `entries(candidate)` → 索引确认无合适项时才手写。
2. **风险显式披露**：选用 `candidate` / `inbox` / `stale` 或带 `[GPL]` 标记项前，**必须向用户明示未验证/过期/协议风险**，不得静默采用。
3. **复杂交互控件纪律**：`modal`、`popover`、`combobox`、`menu`、`tabs`、`date-picker` 等涉及焦点陷阱与 ARIA 状态的控件，优先基于成熟 headless primitive（React Aria / Radix UI / Ark UI / Base UI）+ 项目 design tokens + 薄业务 wrapper 套皮，禁止从零手写键盘导航与焦点管理。
4. **确认无匹配再手写**：仅当 [resources/llms.txt](resources/llms.txt) + `ui-atlas find` 均确认无合适条目（或现有项的 `avoid_when` 明确排除当前场景）时再手写实现，并在回复中简述原因。

## 视觉参考与渲染自检

- **参考输入**：用户提供参考截图或短录屏时，直接用 `read_file` 查看视觉比例、配色与动效节奏，少用冗长文字复述 CSS。
- **原型手调**：布局与样式探索阶段可用 `agy-canvas` 在浏览器拖拽微调并导出 `.edited.html` / `.edits.json`。
- **交付前自查**：UI / 动效 / 图形实现完成后，优先用 `orca-cli`（内嵌浏览器）或 `/browser`（桌面原生窗口用 `orca-computer-use`）渲染截图，再用 `read_file` **实际打开 PNG 检查**文字截断、换行、对齐、对比度与暗色模式后再交付。

## 安装方式

- **npm 预编译分发（推荐）**：

```bash
# 注册 SKILL.md、拷贝内置数据与二进制到宿主技能目录及 ~/.local/bin/ui-atlas（保留 config.local.json）
npx @cmochance/mochan-skills install ui-atlas

# 或全局安装 CLI（在 PATH 暴露 ui-atlas shim，直接读取已安装技能目录或随包内置数据，不向宿主目录写入 SKILL.md）
npm install -g @cmochance/mochan-skills
```

- **源码构建安装（仅限 `mochan-skills` 主仓库检出目录，严禁在 linked worktree 内执行 `make install-*`）**：

```bash
make install-ui-atlas                  # 或传 E2B_FLAGS=--force-local 纯本地编译
mkdir -p ~/.gemini/config/skills
ln -sfn "$(pwd)/ui-atlas" ~/.gemini/config/skills/ui-atlas
```

## 资产回填与数据维护

数据目录位于 `mochan-skills` 源码检出的 `ui-atlas/resources/`，改动统一走独立 worktree + PR 流程（遵循仓库根 `AGENTS.md`）：
- **轻量收录外部开源库（`resources/catalog/`）**：追加到 `ui-atlas/resources/catalog/<domain>.json`（填齐 `scope`/`domain`/`slot`、至少 3 个中英双语 `triggers`、具体 `use_when`/`avoid_when` 与 `discovered_from`；非前端工具归入 `asset-pipeline`）。
- **晋升为本地可运行控件（`resources/entries/`）**：在 `ui-atlas/resources/` 中执行 `npm run new -- <name> <kind> <framework>` 建档并保留 `LICENSE.upstream` 与完整 40 位上游 commit SHA。
- **变更后必须重建校验**：禁止手改 `index.json` / `registry.json` / `llms.txt`；修改 `catalog/` 或 `entries/` 后在 `ui-atlas/resources/` 执行 `npm run build && npm test`。
