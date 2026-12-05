# Mochan UI Atlas agent rules

## 项目性质

这是个人 UI 控件与动效/图形开源资源的**双层资产索引库**（`entries/` 本地可运行控件 + `catalog/` 外部开源资源库），配套 `ui-atlas` CLI 实现 L0 (`llms.txt`) → L1 (`ui-atlas find`) → L2 (`ui-atlas show`) 三层渐进式检索。

## 技术栈与硬性约束

- 工具链保持 **零 npm 依赖纯 Node.js >=22 ESM**；除非用户明确要求，不添加任何 npm dependencies。
- 本目录现位于 `mochan-skills/ui-atlas/resources/`，随 `mochan-skills` 仓库走独立 Git worktree + PR 流程（遵循仓库根 `AGENTS.md`）。
- `index.json`、`registry.json`、`llms.txt` 均为 `tools/build-index.mjs` 生成物，**严禁手改**；改动 `entries/*/meta.json` 或 `catalog/*.json` 后必须运行 `npm run build && npm run check`。
- 第三方源码入 `entries/` 必须保留 license（通常 `LICENSE.upstream`）并在 `meta.json` 记录完整 40 位 upstream commit SHA。
- 不收录 token、私有素材、无授权资产或来源不明代码。

## 防膨胀硬门禁

`tools/validate.mjs` 与 `tools/build-index.mjs` 强制校验以下规则：

1. 跨 `entries/` 与 `catalog/` 的 `id` 必须全局唯一（kebab-case）。
2. 同一 `(scope, domain, slot)` 下最多只能有 **1 个** `status: "preferred"`。
3. `maintenance: "stale" | "archived"` 禁止标为 `status: "preferred"`。
4. `catalog/*.json` 每条必须有合法 URL、至少 3 个中英双语 `triggers`、非空 `use_when` / `avoid_when`。
5. 非前端运行时工具（离线 DCC / 游戏引擎 / 导出编码管线）必须归入 `scope: "asset-pipeline"`，默认查询与 Gallery 隐藏。
6. `llms.txt` 严格 **≤ 80 行**，只列 `entries/` 的 `core`/`approved`/`candidate`（带风险提示）与 `catalog/` 的 `frontend-runtime` + `preferred`。

## `ui-atlas` CLI 检索用法（Rust CLI：`ui-atlas/rust/`）

安装后通过全局命令 `ui-atlas` 检索（源码安装于仓库主目录执行 `make install-ui-atlas`，或 `npx @cmochance/mochan-skills install ui-atlas`；在 worktree 内手测可直接运行 `ui-atlas/bin/ui-atlas`）：

```sh
ui-atlas status                                   # 查看双层库存统计与 llms.txt 行数预算
ui-atlas doctor                                   # 检查数据目录、schemaVersion 与 llms.txt 行数预算
ui-atlas find "数字滚动"                           # 中英双语 Top-5 检索（默认 frontend-runtime）
ui-atlas find --domain motion --framework react   # 按域 / 槽位 / 类型 / 框架 / 状态 / 层级筛选
ui-atlas find blender --include-pipeline          # 显式包含 asset-pipeline 离线工具
ui-atlas show motion                              # 查看 catalog 条目完整 L2 详情
ui-atlas show sakuga-button                       # 查看 entries 条目完整 L2 详情
```

## 工作流

### 新增外部资源（`catalog/`）
1. 编辑对应 `catalog/<domain>.json`（或新建 `catalog/<domain>.json`，`build-index.mjs` 自动扫描）。
2. 填齐必填字段、5–10 个中英双语 `triggers`、具体 `use_when` / `avoid_when` 与 `discovered_from`。
3. 运行 `npm run build && npm test`。

### 新增或修改本地控件（`entries/`）
1. `npm run new -- <name> <kind> <framework>`
2. 补齐 `src/`、`demo/index.html`、`meta.json`、`README.md`（第三方代码保留 `LICENSE.upstream`）。
3. 运行 `npm run build && npm test`；视觉变更后运行 `npm run shot && npm run build`。

## 质量状态与选型规则

- 选型优先级：`entries(core > approved)` → `catalog(preferred > verified)` → `entries(candidate)`（必须披露未验证风险）→ `inbox`（仅灵感参考）→ `stale/deprecated`（仅旧项目兼容）。
- 不要把验证不完整的 `entries/` 标成 `approved` 或 `core`（Firefox/Safari/真实手机/screen reader 未验证时最高标 `candidate`）。
- 行为复杂控件优先成熟 headless primitive + design tokens + 薄 wrapper，不从零手搓焦点管理与 ARIA。
