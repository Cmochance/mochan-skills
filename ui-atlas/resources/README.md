# Mochan UI Atlas

个人 UI 控件与动效/图形开源资产双层索引库：把值得复用的**本地可运行单控件（`entries/`）**与**外部开源库清单（`catalog/`）**统一收成可检索、防膨胀、可被 AI agent 渐进式理解的资产目录。

## 双层资产架构与三层渐进式检索

为了避免上下文随收录数量膨胀，本仓采用 **L0 → L1 → L2** 三层渐进式检索：

- **L0 — `llms.txt`（严格 ≤ 80 行）**：固定体积的路由决策表，仅列本地可运行控件摘要（`core` / `approved` + 带风险提示的 `candidate`）与前端默认首选栈（`frontend-runtime` + `preferred`），以及 `ui-atlas` CLI 速查命令。
- **L1 — `ui-atlas find`**：零依赖确定性 Top-5 检索，默认仅搜 `frontend-runtime` 作用域（隐藏离线 DCC/导出管线工具 `asset-pipeline`），支持中英双语触发词与域/框架/状态筛选，并在结果行醒目标注 `[STALE]` / `[CANDIDATE]` / `[GPL]` / `[PIPELINE]` 等风险标记。
- **L2 — `ui-atlas show <id>`**：查看任意 `entries/` 或 `catalog/` 条目的完整详情（`use_when`、`avoid_when`、安装命令、维护状态与风险说明）。

## 快速开始

本目录位于 `mochan-skills/ui-atlas/resources/`。运行期检索由原生 Rust CLI `ui-atlas`（位于 `../rust/`）提供，数据生成与校验工具要求 Node.js 22+，**零 npm 依赖**，不需要 `npm install`。

```sh
# 常用 CLI 检索（源码安装须在 mochan-skills 主仓库执行 `make install-ui-atlas`，禁止在 linked worktree 内执行；或通过 `npx @cmochance/mochan-skills install ui-atlas` 安装）
ui-atlas status
ui-atlas doctor
ui-atlas find "数字滚动"
ui-atlas find --domain motion --framework react
ui-atlas find blender --include-pipeline
ui-atlas show motion
ui-atlas show sakuga-button

# 启动本地可视化 Gallery（http://127.0.0.1:8017/gallery/）
npm run gallery

# 构建与验证（在 ui-atlas/resources/ 目录执行）
npm run build         # 重新生成 index.json / registry.json / llms.txt
npm run check         # 校验生成物是否最新
npm run validate      # 校验 entries + catalog schema + 防膨胀门禁 + llms.txt <=80 行
npm test              # validate + test-negative + check + headless Chromium 冒烟测试
npm run shot          # 按 meta.screenshots 重新生成预览图
npm run new -- my-control button web-component
```

## 目录结构

```text
ui-atlas/resources/
  registry.json             # generated: shadcn-compatible registry catalog (entries)
  index.json                # generated: machine-readable index (entries + sources + stats)
  llms.txt                  # generated: <=80-line L0 routing table
  catalog/                  # L1 外部开源资源库（按域/作用域拆分，build-index 自动扫描）
    asset-pipeline.json
    controls.json
    graphics.json
    motion.json
  entries/                  # L2 本地可运行单控件
    sakuga-button/
      meta.json
      README.md
      src/button.js
      demo/index.html
      previews/
      LICENSE.upstream
  gallery/                  # 本地双层可视化目录（支持 entries/catalog 切换与 pipeline 开关）
  tokens/
    base.css
  tools/
    query.mjs               # Node parity 基准实现与 test-negative.mjs 依赖
    gen-parity-fixtures.mjs # 生成 Rust 集成测试期望输出（ui-atlas/rust/tests/fixtures/）
    build-index.mjs         # 生成 index.json / registry.json / llms.txt
    validate.mjs            # 元数据与防膨胀硬门禁校验
    test.mjs                # headless Chromium 冒烟测试（entries + gallery）
    test-negative.mjs       # 负向单测（schema / 门禁 / CLI / serve）
    screenshot.mjs
    new-entry.mjs
    serve.mjs
    lib/
      entries.mjs
      catalog.mjs
      cdp.mjs
```

> `index.json`、`registry.json`、`llms.txt` 均为生成文件，**禁止手改**；修改 `entries/*/meta.json` 或 `catalog/*.json` 后一律运行 `npm run build && npm run check`。

## 防膨胀硬门禁（由 `validate` 与 `build` 强制校验）

1. **全局唯一 `id`**：跨 `entries/` 与 `catalog/` 不允许重复 `id`。
2. **每槽位单一 `preferred`**：同一 `(scope, domain, slot)` 下最多只允许 **1 个** `status: "preferred"`。
3. **过期不入首选**：`maintenance: "stale" | "archived"` 严禁标记为 `status: "preferred"`。
4. **作用域隔离**：非前端运行时工具（如 Blender、Godot、gifenc）必须归入 `scope: "asset-pipeline"`，默认查询与 Gallery 中隐藏，需显式 `--include-pipeline` 或勾选开关才可见。
5. **L0 体积上限**：`llms.txt` 严格 `<= 80` 行，超出则 `build` 与 `validate` 直接报错失败。

## 质量分级与选型优先级

```text
entries(core > approved) > catalog(preferred > verified) > entries(candidate) > inbox > stale/deprecated
```

- **本地 `entries/` 状态**：`inbox` → `candidate` → `approved` → `core`（进入 `approved` 需满足键盘/焦点/ARIA/表单/移动端/无溢出/reduced-motion/preview/多浏览器结论要求）。
- **外部 `catalog/` 状态**：`preferred`（进入 L0 默认栈）| `verified` | `inbox` | `stale` | `deprecated`。
- **行为复杂控件**（modal / popover / combobox / menu / tabs / date-picker）：优先选用成熟 headless primitive + 项目 design tokens + 薄封装，不手搓焦点管理与 ARIA。
- **视觉表现型控件**：适合通过 `npm run new` 晋升为 `entries/` 本地可运行资产，保留 `LICENSE.upstream` 与上游 commit SHA。

## 收录与晋升流程

- **轻量收录外部开源库**：向对应 `catalog/<domain>.json` 追加条目（需填写 `scope`、`domain`、`slot`、至少 3 个中英双语 `triggers`、非空 `use_when`/`avoid_when` 与 `discovered_from`），然后运行 `npm run build && npm test`。
- **晋升为本地可运行控件**：运行 `npm run new -- <name> <kind> <framework>`，补齐 `src/`、`demo/index.html`、`meta.json`、`README.md` 与 `LICENSE.upstream`，执行 `npm run shot && npm run build && npm test`。

## AI Agent 接入

配套 Skill 位于 `mochan-skills/ui-atlas/SKILL.md`（软链至 `~/.gemini/config/skills/ui-atlas`），规定严格三步检索协议：先读 `llms.txt` → 不满足再单命令调 `ui-atlas find` → 命中后调 `ui-atlas show <id>` 核对 `avoid_when` 与风险标记。
