---
name: app-pitfalls
description: >-
  外部桌面与浏览器应用（Gemini.app、Safari、ChatGPT.app、Orca、osascript 等）纯后台调用排障问题库与 macOS 原生体检 CLI（L0 llms.txt -> L1 find -> L2 show）。在调用 orca computer、遇到无障碍空窗或 list-windows 返回空数组、防止焦点误抢、侧栏截断或草稿弹窗，以及沉淀回填新踩坑时触发。
---

# app-pitfalls — 外部应用后台调用问题库与 macOS 原生体检

内置公开基线位于 [resources/index.json](resources/index.json) 与 [resources/llms.txt](resources/llms.txt)，并支持在本机独立用户数据目录叠加沉淀新坑点而不污染当前业务工作区。可选通过 `config.local.json`（参考 [config.example.json](config.example.json)）、`APP_PITFALLS_ROOT` / `APP_PITFALLS_LOCAL_DIR` 或 `--root` / `--local-dir` 覆写路径。

## 触发时机

凡涉及以下任一场景，先查本问题库或先跑只读体检：
- 调用或排查 `orca computer`、`Gemini.app`（`com.google.GeminiMacOS`）、`Safari`（`com.apple.Safari`）、`ChatGPT.app` / Dot（`com.openai.chat`）、`Orca`（`com.stablyai.orca`）、`osascript`（AppleScript / JXA）
- 遇到 `list-windows` 返回空数组（`windows: []` / `GEMINI_APP_WINDOW_NOT_FOUND`）或 `exposes no accessibility window` 报错
- 需要避免 `activate` 抢占前台焦点、`Gemini.app` 侧栏 1200 节点截断与分区误点，或 `Safari` 未提交草稿 `beforeunload` 弹窗锁死

## 三步渐进式排障 SOP

### Step 1（L0 & 原生体检）
1. 先读取本技能目录下的 [resources/llms.txt](resources/llms.txt)（严格 `<= 80` 行）确认是否已有对应标准做法。
2. 遇到无障碍空窗或 `list-windows` 空数组时，**严禁猜权限、严禁拉前台、严禁调 `screencapture`**；先以**单条独立命令**运行只读体检（macOS 原生内存态锁屏标记比对 `< 1ms`）：

```bash
app-pitfalls doctor --json
app-pitfalls doctor --app gemini --json
```

仅在 `doctor --app gemini --json` 确认为唯一隐藏实例（`app_hidden_no_windows`）时，再显式执行零抢焦还原：

```bash
app-pitfalls doctor --app gemini --unhide --json
```

### Step 2（L1）：单命令 `app-pitfalls find` Top-5 检索
L0 未直接定位时，以**单条独立命令**直接调用 `app-pitfalls`（**不要拼管道、`&&` 或前缀环境变量**，以保留 CLI 前缀自动审批）：

```bash
app-pitfalls status
app-pitfalls find "exposes no accessibility window"
app-pitfalls find --app gemini "MinichatState"
app-pitfalls find --tool "orca computer" --layer all --limit 5
```

支持参数：`--app`、`--tool`、`--layer builtin|local|all`、`--limit <1..=50>`、`--json`。

### Step 3（L2）：动手操作前必查 `app-pitfalls show <id>`
命中候选后运行 `app-pitfalls show <id>`（支持 `--layer builtin|local|all`、`--json`），逐项核对已证实 `root_cause`、`diagnosis`、`fix_sop` 与 `avoid` 禁忌项再执行外部应用操作。

## 持续沉淀与回填 SOP

- **本机无污染叠加（`add`）**：任意项目实测坐实新坑后，通过 `--from-json <file>` 或 `--stdin` 写入本机独立用户目录 `overlay.json`（自动加跨进程写锁与原子落盘，立即可被 `find`/`show` 检出，不修改任何仓库文件）：

```bash
app-pitfalls add --from-json /tmp/new-pitfall.json
```

- **回填公开仓库（`promote`）**：沉淀成熟且脱敏（路径统一用 `~/`，零个人主目录用户名与密钥）后，在 `mochan-skills` 独立 worktree 内**必传 `--repo-root`** 执行导出，自动校验公开层零私密数据并原子重生成 [resources/index.json](resources/index.json) 与 [resources/llms.txt](resources/llms.txt)：

```bash
app-pitfalls promote <id> --repo-root <worktree_path> --dry-run
app-pitfalls promote <id> --repo-root <worktree_path> --prune-local
```

## 安装方式

- **npm 预编译分发（推荐）**：

```bash
# 注册 SKILL.md、拷贝内置数据与二进制到宿主技能目录及 ~/.local/bin/app-pitfalls（保留 config.local.json）
npx @cmochance/mochan-skills install app-pitfalls

# 或全局安装 CLI（在 PATH 暴露 app-pitfalls shim，直接读取已安装技能目录或随包内置数据）
npm install -g @cmochance/mochan-skills
```

- **源码构建安装（仅限 `mochan-skills` 主仓库检出目录，严禁在 linked worktree 内执行 `make install-*`）**：

```bash
make install-app-pitfalls              # 或传 E2B_FLAGS=--force-local 纯本地编译
mkdir -p ~/.gemini/config/skills
ln -sfn "$(pwd)/app-pitfalls" ~/.gemini/config/skills/app-pitfalls
```
