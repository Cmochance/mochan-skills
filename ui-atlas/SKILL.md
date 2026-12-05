---
name: ui-atlas
description: 前端 UI 控件、交互动效、2D/3D Canvas 图形、数据可视化或设计资产选型与开发前的渐进式本地检索工具（L0 llms.txt → L1 ui-atlas find → L2 ui-atlas show）。在编写或选型任何按钮/表单/弹窗/动效/画布/3D 方案前触发，优先复用本地可运行控件与已验证开源栈，避免盲目从零手写或引入过期库。
---

# ui-atlas — 三层渐进式 UI 与动效资产检索

索引根目录：`/Users/alysechen/alysechen/github/mochan-ui-atlas`（含 `entries/` 本地可运行控件 + `catalog/` 外部开源资源库，配套全局命令 `~/.local/bin/ui-atlas`）。

## 触发时机

凡涉及以下任一任务，**动手写代码或引入新包前**先走本检索流程：
- 前端 UI 控件（button、input、modal、popover、tabs、combobox、slider、toast 等）
- 交互动效与过渡（layout transition、spring、timeline、stagger、数字滚动、粒子特效）
- 2D / 3D 图形渲染（交互画布、白板、矢量绘图、WebGL / WebGPU / 3D 场景）
- 数据可视化、Design Tokens / Icons 或前端媒体/3D 资产管线选型

## 三步渐进式检索 SOP（防上下文膨胀）

### Step 1（L0）：先读 `llms.txt`
先读取 `/Users/alysechen/alysechen/github/mochan-ui-atlas/llms.txt`（严格 ≤ 80 行）。若其中的「本地可运行控件」或「默认前端首选栈（`preferred`）」已明确覆盖当前需求，直接跳到 Step 3 核验详情即可，无需额外搜索。

### Step 2（L1）：单命令 `ui-atlas find` Top-5 检索
L0 未命中时，以**单条独立命令**直接调用 `ui-atlas`（**不要拼管道、`&&` 或环境变量前缀**，以保留 CLI 前缀自动审批）：

```bash
ui-atlas status
ui-atlas find "数字滚动"
ui-atlas find --domain motion --framework react
ui-atlas find --domain graphics --slot interactive-2d-canvas
ui-atlas find blender --include-pipeline
```

常用参数：`--domain`、`--kind`、`--slot`、`--framework`、`--status`、`--layer entries|catalog|all`、`--scope frontend-runtime|asset-pipeline|all`、`--include-pipeline`（默认隐藏离线 DCC/导出工具）、`--limit <n>`（默认 5）、`--json`。

### Step 3（L2）：采纳前必调 `ui-atlas show <id>`
命中候选后，**在安装或拷贝前**运行 `ui-atlas show <id>` 核对完整 L2 事实：
- 检查 `Avoid when` 是否命中当前场景；
- 检查风险标记：`[CANDIDATE]`（浏览器/可访问性未全验证）、`[STALE]` / `[DEPRECATED]`（已停止维护）、`[GPL]`（协议边界）、`[PIPELINE]`（非前端运行时依赖）；
- 本地 `entries/` 控件进一步读取对应 `entries/<id>/README.md` 与 `meta.json`。

## 选型优先级与兜底纪律

1. **严格分级优先**：`entries(core > approved)` → `catalog(preferred > verified)` → `entries(candidate)` → 索引确认无合适项时才手写。
2. **风险显式披露**：选用 `candidate` / `inbox` / `stale` 或带 `[GPL]` 标记项前，**必须向用户明示未验证/过期/协议风险**，不得静默采用。
3. **复杂交互控件纪律**：`modal`、`popover`、`combobox`、`menu`、`tabs`、`date-picker` 等涉及焦点陷阱与 ARIA 状态的控件，优先基于成熟 headless primitive（React Aria / Radix UI / Ark UI / Base UI）+ 项目 design tokens + 薄业务 wrapper 套皮，禁止从零手写键盘导航与焦点管理。
4. **确认无匹配再手写**：仅当 `llms.txt` + `ui-atlas find` 均确认无合适条目（或现有项的 `avoid_when` 明确排除当前场景）时再手写实现，并在回复中简述原因。

## 资产回填与晋升指引

- **轻量收录外部开源库（`catalog/`）**：发现高复用价值的开源库时，追加到 `mochan-ui-atlas/catalog/<domain>.json`（填齐 `scope`/`domain`/`slot`、至少 3 个中英双语 `triggers`、具体 `use_when`/`avoid_when` 与 `discovered_from`；非前端工具归入 `asset-pipeline`）。
- **晋升为本地可运行控件（`entries/`）**：当某个具体控件需要离线 demo、截图验收、定制补丁或跨项目直接 copy-in 时，在 `mochan-ui-atlas` 中执行 `npm run new -- <name> <kind> <framework>` 建档并保留 `LICENSE.upstream` 与上游 commit SHA。
- **变更后必须重建校验**：禁止手改 `index.json` / `registry.json` / `llms.txt`；修改 `catalog/` 或 `entries/` 后在 `mochan-ui-atlas` 执行 `npm run build && npm run check && npm test`。
