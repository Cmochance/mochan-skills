---
name: adaptive-review
description: >-
  Antigravity 原生低并发闭环代码审查与质量收敛引擎（Gate → Route → Review → Fix & Re-Test →
  Incremental Re-Review → Record & Report）。内置原生 Rust 确定性路由与 0-Token 静态扫描工具
  `ar-route`（抗噪 Diff 统计、13 lens 信号路由、危险模式/密钥/linter 篡改/原生 `<select>` 净增/800行软上限扫描、R1/R2 收敛判定），
  配套精选只读 `security-reviewer` 与 `build-error-resolver` 专用 Agent（集约并发与按需选模，最多 2 轮熔断）。
  适用于中大型功能、跨文件重构、安全/护栏变更、PR 提交前自动闭环审查，以及用户显式触发 `/adaptive-review` 或「审查改动」。
---

# adaptive-review — 1× 费率闭环代码审查与收敛引擎

将代码审查升级为确定性前置、低并发 1× 费率、带修复复测与收敛熔断的 **6 阶段工程闭环**：

`Stage 0 Gate（0-Token 门禁） → Stage 1 Route（ar-route 抗噪路由） → Stage 2 Review（1× 内置子代理） → Stage 3 Fix & Re-Test → Stage 4 Incremental Re-Review（R2 门禁） → Stage 5 Record & Report`

## 适用边界与触发策略（半自动分级）

- **主动触发**：中大型功能实现、跨文件重构、安全/护栏/权限/持久化变更、提交 PR 前，以及用户显式调用 `/adaptive-review` 或要求审查改动。
- **免审快速通道（`exempt`）**：纯问答、只读调研、单文件 `≤ 10` 行非核心文案/注释微调（零安全/公共接口/高危静态告警信号）——只需完成 0-Token 校验，跳过多代理审查。
- **小改动（`quick`）**：局部小改动默认走完 0-Token 测试即可；仅在用户显式要求或命中风险信号时触发 `quick` 审查。
- **与 `tri-orchestrator` 协作边界**：非原生 Orchestrator 前台会话若已由 `tri-router` 的 `execute_with_review` 接管，则走其原生闭环；在原生 `Orchestrator (...)` 会话、独立审查请求或未挂载 `tri-orchestrator` 的仓库中，一律走本 Skill。

---

## 集约并发、按需选模与精选专用 Agent 纪律（Antigravity CLI）

> 注：`agy >= 1.5.17` 自定义 Agent 4× 扣费（`#1890`）已于 2026-11-30 服务端回滚恢复 1×；但 `#1886` 后台安全预检放大仍未关闭，且过多 Agent 定义会挤占上下文预算：
1. **精简专用 Agent**：默认使用主代理与内置 `research`/`self` 子代理；仅按需挂载随本 Skill 附带的 2 个精选专用 Agent（[`agents/security-reviewer.md`](agents/security-reviewer.md) 只读红队审计、[`agents/build-error-resolver.md`](agents/build-error-resolver.md) 隔离式构建排错），严禁批量堆砌大量自定义 Agent。
2. **集约并发与自主选模（轻提示、不设死上限或场景死绑）**：发起子代理前由执行模型结合改动体量与细节难度自行权衡并发度与模型——强关联视角合并同跑免重复读码，互不依赖的大体量视角按需并行展开；子代理模型可在 `Gemini Neon (High)`（默认 `inherit`）、`Gemini Neon (XHigh)`、`Gemini Carbon (Medium)`、`Gemini Carbon (High)` 四档间自主择优（避开不可靠的 `low` 及 `helium`/`neon` `medium`）。
3. **一次性批量对抗 Verifier（R2 零发现快收例外）**：R1 及任意有候选发现的轮次严禁按单条 finding 拆分起子代理，必须打包全部候选 findings 交给 **1 个独立 Verifier** 一次性回到源码逆向证伪；仅在 R2 轮由 `Gemini.app` 返回 `PASS` 零发现且 `static_gate` 全绿时，由主审直接核对修复块收口，免再串行拉起本地 Verifier 子代理。
4. **最多 2 轮熔断（`R1 + R2`）**：严禁围绕纯 `LOW` 风格建议无限循环；R2 结束后仍存未解决 `BLOCKER`/`HIGH` 必须立即停机回报 `ESCALATE_NEEDS_HUMAN`。

---

## Stage 0 — Gate（0-Token 确定性门禁）

进入任何 LLM 审查前，必须先全绿通过目标技术栈的确定性检查（静默通过模式）：
- **Rust**：`cargo fmt --all -- --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test -q`（本仓优先走 `scripts/e2b-build.mjs` / `Makefile`）。
- **TypeScript / JS**：typecheck + lint（优先项目自带 `oxlint` / `eslint` / `biome` 脚本，无配置时可用本机 `oxlint -c ~/.config/oxlint/oxlintrc.json --deny-warnings .`）+ unit tests。
- **单文件复杂度红线**：本轮新增或触及的生产源码文件格式化后需满足 `< 800` 行上限（遗留历史大文件另行专项拆解，不顺手膨胀）。
- **Python / Go / Swift**：对应 formatter / linter / test 套件。
- **已提交干净快照凭证采信（免重复全量编译）**：仅当审查目标为已提交快照、上游 `developer` 已提供同一 `HEAD`（`git rev-parse HEAD` 一致）的全绿编译/Lint/单测门禁凭证、当前 worktree `git status --porcelain` 完全干净（索引、工作区及未跟踪文件相对该凭证快照零新增差异）且 `ar-route` 0-Token 静态门禁无告警时，才可直接采信该凭证免重跑全量编译与单测；任一条件不符（如存在未提交/未跟踪改动或审工作区 diff）必须重跑受影响的确定性编译/单测门禁（静态扫描不能替代编译证明）。
- 任何构建/测试/Lint 报错先原地修绿，绝不把编译或单测错误带进 LLM 审查浪费额度。

---

## Stage 1 — Route（`ar-route` 抗噪确定性路由 + 0-Token 静态扫描）

用单条命令调用原生 Rust 二进制 `ar-route`（备选路径 `~/.gemini/config/skills/adaptive-review/bin/ar-route`；在主仓根执行 `make install-adaptive-review` 构建安装）：

```bash
# 默认审查工作区相对 HEAD 的全部改动（支持传 -C <worktree_path>）
ar-route -C /path/to/repo

# 审查分支或 PR 范围 / 已暂存改动 / 指定 diff 文件，可选 --json 与 --tier 覆写
ar-route -C /path/to/repo --range main...HEAD
ar-route -C /path/to/repo --staged --json
ar-route -C /path/to/repo --diff-file /tmp/change.diff --tier thorough
```

`ar-route` 在 `< 5ms`、0 LLM Token 内完成四件事：
1. **抗噪 Diff 统计**：自动识别并隔离二进制文件与 lockfile/生成物（`Cargo.lock`、`pnpm-lock.yaml`、`*.min.js` 等不计入有效代码行数与 `simplification`，但仍正常触发 `dependency` 维度），同时列出未跟踪新文件防漏审。
2. **0-Token 静态危险模式扫描**：精确标注新增生产代码中的 `.unwrap()` / `.expect(`、`unsafe`、`todo!(`、`Command::new` / `eval(`、`rm -rf` / `--force`、空 `except:` / `catch {}`、**硬编码密钥（含窄占位符白名单）**、**既有 linter/formatter 配置篡改（含 `.oxlintrc*`/`.oxfmtrc*`）**、**前端新增原生 `<select>` 棘轮**、JS/TS `debugger`/`console.log`，以及单文件 `> 800` 行可维护性软上限信号（自动区分测试文件与 `#[cfg(test)]` 块，忽略纯注释与行尾注释；路由层另以 `≥ 800` 有效生产 diff 行触发 `thorough` 定档）。
3. **13-Lens 信号池按优先级路由与透明封顶**：
   `security-boundary` > `silent-failure` > `correctness-linescan`（恒跑）> `cross-file-impact` > `removed-behavior` > `concurrency` > `language-pitfall` > `type-design` > `test-coverage` > `wrapper-proxy` > `dependency` > `comment-accuracy` > `simplification`。超出档位封顶的维度显式列在 `dropped_lenses`，绝不静默丢弃。
4. **自动定档与 1× 子代理预算**：输出 `tier`（`exempt` / `quick` / `standard` / `thorough`）与精确子代理编排蓝图。

> 若目标环境尚未安装 `ar-route`，回退为手工 `git --no-pager diff --stat` + 针对上述危险模式执行单条 `rg`，并遵循完全一致的分档与子代理封顶预算。

---

## Stage 2 — Review（1× 费率集约并发审查）

按 `ar-route` 输出的 `tier` 与 `selected_lenses` 组织内置子代理（禁止堆砌额外自定义子代理，并发路数与子代理模型随改动体量弹性伸缩）：

| 档位 | Lens 封顶 | 参考子代理编排（按独立性与吞吐弹性优化） | 典型触发场景 |
|---|---|---|---|
| **`exempt`** | 0 | **0 子代理**（仅 0-Token 门禁） | 单文件 `≤ 10` 行非核心微调，无风险信号 |
| **`quick`** | 3 | 主代理自审或 **`research` ×1**（单票，无独立 Verifier） | 纯文档、纯 lockfile、或 `≤ 40` 行局部小改 |
| **`standard`**（默认） | 6 | **`research` ×1**（打包 `selected_lenses` 多视角 Finder）→ **独立 `research`/`self` ×1**（R1 及有发现轮一次性批量对抗 Verifier；R2 经 `Gemini.app` 返回 `PASS` 零发现且 `static_gate` 全绿时免串行 Verifier） | 常规功能开发、Bug 修复、提交 PR 前审查 |
| **`thorough`** | 8 | 并行 **`research` 多路独立 Finder**（如安全红队 `security_lenses` + 正确性/契约 `correctness_lenses`，超大跨度可按独立子域拆分）→ **独立 `self`/`research` ×1**（R1 及有发现轮一次性批量对抗 Verifier + 按需最小 PoC；R2 经 `Gemini.app` 返回 `PASS` 零发现且 `static_gate` 全绿时免串行 Verifier） | 命中生产安全敏感路径、高危执行/越权原语、`unsafe`、删文件/`--force`、硬编码密钥、linter 篡改、`≥ 800` 有效生产 diff 变更行或 `≥ 10` 非测试生产文件 |

### Finder 提示词约束（只读 `research` 或 `security-reviewer`）
- 仅审本次 diff 涉及的文件及直接调用链，按 `ar-route` 选中的 lens 逐项检查，同时复核 `static_gate` 列出的每条 `prod_high` / `prod_medium` 告警。
- 发现缺陷时同步排查**共享函数的其他同源调用点**（在共享根因处加护栏优于在单一调用点打症状补丁）。
- 每条 finding 必须给出：`ID`、`severity`（`BLOCKER`/`HIGH`/`MEDIUM`/`LOW`）、`lens`、`file:line`、**具体触发输入→错误行为**、最小修复建议。不凑数、不提无关风格意见。
- **`Gemini.app` `file-hook` 零脚本直写硬约束（防「运行命令」安全确认弹窗）**：在 `Gemini.app` 目录挂载模式下，检索源码一律只调内置只读工具（`view_file` / `grep_search` / `list_dir` / `find_by_name`），写出报告**必须直接调用内置文件写入工具（`write_to_file`）将完整报告原文一次性直写至 `<turn_dir>/report.md.tmp`**；**全程严禁执行 `python3`、`node`、`bash`、`sh`、heredoc（`<<`）或任何内联脚本去检索源码、拼接文本、暂存 `/working_dir` 文件或自检报告格式**（格式与锚点校验由本地 `ar-route` 收割时自动完成，跑内联脚本会触发安全风控弹窗卡死无人值守流程）；整轮唯一允许执行的终端命令仅限最后一步单条原子重命名 `mv "<report.md.tmp>" "<report.md>"`。

### 独立批量 Verifier 与 UI 改动通用零抢焦实图视觉审查规范
- **源码逆向证伪**（不可与 Finder 同实例）：一次性接收全部候选 findings 逐条回到 `file:line` 逆向证伪，标定 `CONFIRMED`（坐实触发路径→错误结果）、`PARTIALLY CONFIRMED`（条件更窄或降级）、`PLAUSIBLE`（真实契约取舍留人裁决）、`REFUTED`（假阳性直接丢弃）。
- **UI 改动通用零抢焦实图视觉审查（触及任何网页/桌面/插件视图、样式、布局、图表或交互控件必跑，R2 触及 UI 同步复检）**：
  1. **独立取图与清晰度防伪**：在 `/tmp` 隔离环境纯后台零抢焦亲自出图并用读图工具逐张打开，严禁只读源码或复用开发侧现成截图（网页/插件走隔离端口 + `orca browser screenshot`；有离屏快照的客户端直接跑离屏快照出图；**仅无离屏快照的受测桌面界面**允许对隔离启动的受测临时进程按 `pid:<N>` + `--window-id <id>` 调只读 `orca computer get-app-state --screenshot-max-edge 1568` 取图，其余动作与外部应用一律禁图，全程严禁 `screencapture` 与抢焦点）。**严禁拼图**（亮/暗、不同尺寸分存独立 PNG），单图长边 `≤ 1568px` 防底层静默缩图（高分大图辅以关键区原比例局部切片），读图前先确认非空帧、非纯单色、无未渲染占位色块。
  2. **必测画面覆盖面**：覆盖**浅色/深色双外观**（若支持）、**标准视口与最小允许窄视口**，以及本次涉及的**浮层/下拉展开态、校验报错态、加载/禁用态或空数据态**，测完即刻退出临时进程并清理 `/tmp`。
  3. **跨技术栈五维逐项核查**：① **渲染完整性**（图标、图表、画布与内嵌编辑器无缺失方块、空白洞或半途动画残影；离屏无桌面壁纸透视等机制边界注明免误报）；② **字体层级与动态数字防抖**（字体统一、主次字阶分明、小字不发虚，金额/时间/计数/版本号/行号等动态数字等宽对齐不跳宽）；③ **几何对齐与留白节奏**（同行图标/标签/控件基线与表头数据列严格对齐，中英混排无上下漂移，内边距对称、标题亲近所属内容，无层层套盒或大块死白）；④ **同类元素多态一致与单焦点框**（默认/悬停/按下/聚焦/选中/禁用/失活/报错各态尺寸圆角与对比度一致，无内外双焦点框重叠）；⑤ **抗挤压、零遮挡与零跳动**（最小窗口与长文本无重叠、越界裁切或意外截断，浮层不被遮挡，即时提示显隐不撑跳布局）。
  4. **防糊弄报告账本**：严禁仅写一句“已截图目检通过”；必须在 Stage 5 报告列出实际打开核验的**图片清单（载体/外观/尺寸/状态）与上述五维逐项结论**，视觉瑕疵按 `HIGH`/`MEDIUM` 定级并附修复方案，`Target Acceptance` 如实标 `VERIFIED`/`FAILED`。

### Web Gemini 混合审查模式（`ar-route web-review` / `web-wait` + 本地独立对抗 Verifier）
当本机配置了 `~/.config/adaptive-review/config.local.json`（不入库）并在 Orca 环境中由专职 `bot:reviewer` 执行时，`standard` / `thorough` 档可将 Finder 扫描卸载至网页版 Gemini（1M 上下文，0 本地子代理额度消耗）：
- **内置 `auto` 默认值与本机覆写分层**：
  - 代码内置默认：`driver` 可选 `"safari"`（Safari 原生后台驱动，走 `Bundle` 附件上传，可配 `gemini_app_url` `/app` 或 `/u/<N>/app` 与 `safari_account`）、`"gemini-app"`（macOS 原生 `Gemini.app` `com.google.GeminiMacOS` 后台无障碍驱动，专配 `delivery: "file-hook"` 目录挂载 + `.tmp/mv` `kqueue` 文件交接，自动启用 `Tasks` 模式，默认快照预算 `4 MiB`）、`"chrome"`（配 `chrome_profile`）或 `"orca-browser"`；`gemini_model: "Carbon"`（全链路支持无版本号 `Helium` 与中英五档双语识别：`Carbon`/`碳`、`Neon`/`氖`、`Helium`/`氦`、`Hydrogen`/`氢`、`Argon`/`氩`）；`gemini_mode: "auto"`（默认 `Chat`，亦支持 `"Tasks"` 或 `gemini_mode_by_tier`）；`gemini_thinking: "auto"`（内置默认路由：`standard`/`quick`/`exempt`/`empty` R1 → `Chat + Carbon (medium)`、`thorough` R1 → `Chat + Carbon (high)`、R2 → `Chat + Carbon (low)`；全模型 R1 硬禁 `low`、Carbon `Chat` 硬禁 `none`/`null`）；默认 `archive_fallback: "notebook"`、`fallback_on_web_error: false`、`task_timeout_secs: 3600`、`max_bundle_bytes: 614400`（`600 KiB`；`file-hook` 默认 `4 MiB`，上限均 `8 MiB`）。
  - 本机 `config.local.json` 常用生产覆写：可按需配置 `gemini_thinking_by_tier.thorough = "medium"`、`gemini_r2_model = "Neon"`（实现 R1 用 `Carbon` 深审、R2 同会话自动切 `Neon` 快速复审；单轮临时传 `--model` 后，下一轮未覆写时凭持久化的 `last_model` 自动切回默认模型）、`gemini_mode = "Tasks"` 或 `reuse_project_thread = true`（启用 Safari 项目级置顶 `Tasks` 连续复用），以及 `driver = "gemini-app"` 配套的 `delivery = "file-hook"`、`mount_root`、`handoff_inbox_dir` 与 `max_bundle_bytes`（上限 `8 MiB`）。
1. **同步规则至 Google Drive（安装或规则变更后执行）**：
   ```bash
   ar-route sync-skill --json
   ```
   将 `SKILL.md` 与 `agents/*.md` 合并输出至 `<drive_root>/GeminiSkills/adaptive-review/adaptive-review-full.md`，供网页版 `@adaptive-review` Skill 实时挂载读取。
2. **Stage 2a（Web Gemini / `Gemini.app` 分级路由、项目级置顶 `Tasks` 连续复用与 `kqueue` 文件交接）**：
   - **前置体检、长时等待与未初始化快返**：调用 `ar-route web-review` 前先跑 `app-pitfalls doctor --app gemini --json` 核查桌面与无障碍健康态；执行 `web-review` / `web-wait` 时严禁设置 `< 1800s` 的短通知超时，且生成期间严禁调用 `orca computer` 轮询界面；若目标项目尚未在 `Gemini.app` 建立项目置顶 `Tasks` 会话，直接回传主会话请主人一次性手动初始化。
   ```bash
   ar-route web-review -C /path/to/worktree --range main...HEAD \
     --project <proj> --task <task-id> --round R1 \
     [--driver safari|gemini-app|chrome|orca-browser] \
     [--delivery auto|bundle|file-hook] [--mount-root DIR] [--inbox-dir DIR] \
     [--slot-wait-timeout-secs 1200] \
     [--model Carbon|Neon|Helium] [--gemini-mode Chat|Tasks|auto] \
     [--reuse-project-thread] [--max-bundle-bytes 1572864] --json
   ```
   - `exempt` / `quick` 档自动走 `local_fast_path` 本地秒级完成；
   - **大改动整包预算（严禁拆包分片）**：`bundle` 与 `web-review` 均支持 `--max-bundle-bytes <BYTES>`（校验范围 `32 KiB..=8 MiB`，优先级 CLI > `config.local.json` > 默认 `600 KiB`）；出云前强制执行密钥扫描与敏感路径/外部软链拦截（检出疑似硬编码密钥立即以退出码 `3` 中止，零字节写入 Drive）；
   - **双会话拓扑（单任务 `Chat` 与项目级固定 `Tasks` 连续复用）**：
     - **单任务 `Chat` 模式**：每个 `(project, task)` 在 R1 与 R2 共用同一 `Chat` 会话，按轮切换模型与思考等级；R1 失败重跑时自动隔离污染窗口（`excludeWin`）避免复用到旧残态；
     - **Safari 项目级固定 `Tasks` 会话复用（`gemini_mode: "Tasks"` 或 `--reuse-project-thread`）**：同一项目的多个工单连续复用同一个项目同名 `Tasks` 会话，由 `<state_dir>/<project>.project-thread.json` 确定性维护会话 URL 与锁内 `pending_turn` 租约（新建会话在点击发送时即便尚在裸 `/u/<N>/app` 无 `slug` 亦立即预占租约，拦截并发插队报 `WEB_PROJECT_THREAD_BUSY`）；侧栏发现强制唯一 `slug` 判重、正向核验 `Tasks` 模式且强制历史水合，收割前执行正向五要素归属证明（锁内租约 + `baseline_count` + `modelResponseCount == baseline + 1` + 末条 `user-query` 同时含 `[Review:<P>:<T>]` 与 `[Turn:<T>:<R>]` + 有效审查标记，失配报 `WEB_PROJECT_THREAD_OWNERSHIP_LOST` 且绝不释放他人租约）；首轮建会话收割后尽力（best-effort）重命名并置顶；`Tasks` 与项目固定会话自动豁免 NotebookLM 归档与后台过期清理（`--reuse-project-thread` 与 `Chat` 或非 Safari 驱动互斥）；
   - **`driver: "safari"`（推荐，macOS 原生后台零抢焦与无障碍提交）**：
     - 需在 Safari 菜单勾选一次 `开发 → 允许来自 Apple 事件的 JavaScript`（未开启固定退出码 `4`）；
     - **零抢焦建窗**：仅在 Safari 未运行时执行 `open -g -a Safari`，Safari 已运行时直接经 JXA `documents.push` 建窗并设置缩进非满屏 `bounds`，严禁抢占前台焦点；
     - **菜单准备与原生提交边界**：单标签/源/槽位/账号校验、附件 `DataTransfer` 挂载、草稿清理及读回核验走 JXA；提示词写入优先走后台 `orca computer set-value`（仅对 `verification_failed` 执行 `\ufeff` 剥离后的全文归一化相等校验与附件在位复核），最终点击「发送」**严格走锁定 `--window-id --no-screenshot` 的 `orca computer click`（已彻底移除合成 JS 点击回退）**；
     - **两阶段发送与待核验禁重发**：未点击报 `SAFARI_SEND_CLICK_FAILED`（`NotStarted`，退出码 `4`）；已点击但在确认窗口内未在 DOM 证实或发生点击后漂移时，先持久化 `in_progress = true` + `archive_action = "send_unconfirmed"`（及项目租约）再返回 `SAFARI_SEND_UNCONFIRMED`（`FailedVerified`，退出码 `4`），后续重复调 `web-review` 绝不二次点击发送，须先只读核查或 `web-wait` 收割；
   - **`driver: "gemini-app"` + `delivery: "file-hook"`（macOS 原生 `Gemini.app` 目录挂载 + `.tmp/mv` `kqueue` 文件 Hook 交接）**：
     - **专有边界**：`delivery: "file-hook"` 专供原生 `Gemini.app`（`com.google.GeminiMacOS`）执行（Safari / Chrome / OrcaBrowser 保持既有 `Bundle` 上传路径，传 `--delivery file-hook` 返回非降级 `WEB_PROJECT_THREAD_UNSUPPORTED_DRIVER` 退出码 `4`），`gemini-app` 仅支持 `Tasks` 模式且强制使用 `file-hook`。
     - **按项目一次性双授权初始化 SOP 与 `-1/-2/-3` 三会话并行池**：首次使用某项目前，在 `Gemini.app` 侧栏 `All` 分区准备 `<project>-1`、`<project>-2`、`<project>-3`（最多 3 个编号 `Tasks` 会话，或在未建编号会话时平滑回退单个同名 `<project>` 会话），并在输入区挂载包含该仓库的父目录 `mount_root`（如 `github`），确认输入区露出同名目录芯片；只要侧栏 `All` 存在任一 `-1/-2/-3` 编号会话（含禁用态）即固定启用编号池模式、不混用无后缀老会话，R1 按 `-1 -> -2 -> -3` 选空闲未占位槽并在本地原子锁内登记工单级跨轮独占占位（`reserved_task`，空档期绝不派给其他工单，保 R1→R2 纯净上下文；无后缀单会话回退模式不写跨轮占位），R2 强亲和回到同一编号槽并在 R2 收割完成时自动取消占位；三槽满载时若全卡授权则立即报 `WEB_INTERACTIVE_APPROVAL_REQUIRED`（退出码 `4`），否则释锁经单 `kqueue` 零功耗排队等事件唤醒（默认 `min(1200, task_timeout_secs)`，支持 `config.local.json` `slot_wait_timeout_secs` 与 `--slot-wait-timeout-secs <0..=7200>`，`0` 立即报 `WEB_PROJECT_THREAD_BUSY` 并列出各槽占据工单号）；每次发送前精确核验目录芯片名（缺失或错名即退出码 `4` 报 `GEMINI_APP_FOLDER_NOT_MOUNTED` 零点击）。
     - **挂载范围与隔离安全边界**：`mount_root` 须为真实非软链目录且严格包含目标仓库；`handoff_inbox_dir`（默认 `<mount_root>/.adaptive-review-handoff`）建前零副作用校验不得含 `..`、不得经过软链且必须位于 `mount_root` 内并与仓库目录双向不重叠；每轮独占创建 `0o700` `<inbox>/<P>-<T>-<R>-<nonce>/` 写入 `0o600` 经敏感过滤与全行密钥扫描的 `context-snapshot.md`（零写入 `drive_root`，零拼接原始 `git diff` 命令，并以 `<scheme>://...` 约束规避设备通道 `POLICY_DECISION_DENY`）；提示词强制模型仅调内置只读工具与 `write_to_file` 直写 `report.md.tmp`，严禁运行 `python3`/heredoc 等任何脚本命令（终端仅允许最终单条 `mv`），彻底杜绝脚本风控审批横幅。
     - **零抢焦后台提交、单 `kqueue` 三路主动唤醒与侧栏三态感知**：点击 `Submit` 前先在浏览器锁内完成同帧五要素核验（窗口/侧栏选中/目录芯片/模型/`Submit`）、侧栏三态徽标（`In progress`/`进行中`、`Needs attention`/`需要注意`、`Ready`/`准备就绪` 及中文弯引号模板）忙态/待授权前置拦截，以及 `PreClick` 双文件（状态 + 带令牌跨驱动项目租约）落盘；全局禁止点击 `Remove`/`Delete`/`Allow*`/`Disconnect`/`Share screen`/`New chat` 等高危按钮，遇沙盒授权横幅或目标侧栏 `Needs attention` 立即保留在途态与租约退出码 `4`（`WEB_INTERACTIVE_APPROVAL_REQUIRED`），人工点完授权后调 `web-wait` 原位收割。确认发出后即释放浏览器锁，由单 `kqueue`（Linux `inotify`）三路复用同时监听独占 `turn_dir` 的 `.tmp` → 原子 `mv report.md`（严格首行令牌、独立 JSON 标记行与末行 `<!-- REVIEW_EOF -->`）、`Gemini.app` 进程退出 `EVFILT_PROC(NOTE_EXIT)` 以及实时诊断日志 `diagnostic*.log`（支持 `config.local.json` 配 `gemini_app_log_dir` 覆写），彻底消除等待期每 `5s` 拉起 `orca computer` 子进程的后台轮询：常规流式日志追加仅在 Rust 进程内微秒级增量过滤、零外部子进程拉起，仅在捕获暂停授权/任务终态/进程退出信号时按需核对一次界面（生产保留 `300s` 低频安全网，无日志或日志监听失效时自动动态降级为 `30s`），支持切看其他对话时仍感知目标会话待授权或后台完结（严格隔离轮数防污染），并在锁内防止同轮双等待者或并发半写文件被误删覆盖。
   - **`driver: "chrome"` / `driver: "orca-browser"`（向后兼容）**：同样贯通按轮切模与 `last_model` 回切；跨驱动后台过期清理静默跳过旧驱动记录且保持 `archived: false`（零弹窗，同时保留手动 `web-archive` 能力）；
   - **活跃度验证、撤回/拒答/同文防误收割与主会话确认降级门禁（严禁擅自降级）**：
     - **会话仍在运行（退出码 `5`，`"mode": "web_still_running"`，`session_state == "still_running"`）**：存在真实生成信号时硬禁降级，立即执行 `ar-route web-wait --project <proj> --task <task-id> --round <R1|R2> --json` 无损续等；
     - **长流断连单次 `reload` 回捞与完整性守卫**：锁定 `/app/<slug>` 后仅允许 1 次零漂移 `reload`；轮询严格校验 `nodes.length > baseCount`（新增节点与上轮同文报 `WEB_STALE_ROUND_HARVESTED`，提示词退回输入框含本轮标签报 `WEB_TURN_WITHDRAWN`）；内置覆盖 11 类中英模板的泛化拒答分类器（生产 3 帧稳定确认，不自动点击重做）；
     - **不可降级退出码 `4` 门禁与真锁屏自动转本地特例**：`WEB_CHAT_SAFETY_REFUSAL`、撤回/同文/未证实发送/附件丢失/草稿校验失败/前置超时/账号失配/项目线程约束与 Apple Events 开关未开等全部 20 类错误码，即便双开 `fallback_on_web_error` 与 `--allow-local-fallback` 仍固定退出码 `4`；`Chat` 通道遇安全拒答时，可先在干净单标签窗整包重发或原地切换 `Tasks` 模式重发 + `web-wait` 收割；唯独当无在途生成且 `app-pitfalls doctor` 实测确认为 macOS 真锁屏（`screen_locked` / `sac_shield_showing: true`）时，`reviewer` 直接切入 Stage 2 本地内置子代理审查并在报告首行留痕，不卡主任务；其余非锁屏 Web 阻塞严禁擅自降级，须向主会话汇报并获主人明确确认。
3. **Stage 2b（本地异构对抗 Verifier 与 R2 零发现快收）**：R1 及任意含候选发现的轮次由本地审查主代理读取 `raw_report_path` 产出的候选 findings，经 1 个独立批量对抗 Verifier 逐条回到真实源码 `file:line` 逆向证伪并定稿可执行修复方案；仅在 R2 轮由 `Gemini.app` 返回 `PASS` 零发现且 `static_gate` 全绿时，由主审直接核对修复块收口，免再串行拉起本地 Verifier 子代理。
4. **编号槽占位释放（`web-release`）与 PR 提交后归档（`web-archive`）**：
   ```bash
   # 当 R1 一轮直过 PASS（不跑 R2）、R2 走 MAIN_AGENT_CLOSE 本地收口，或收到 PR [已合并] 通知时释放编号槽占位（幂等）：
   ar-route web-release --project <proj> --task <task-id> [--driver gemini-app] [--force] --json

   # Chat 会话移入项目 Notebook（Tasks / 项目固定会话自动豁免）：
   ar-route web-archive --project <proj> --task <task-id> --json
   ```
   `R2` 经 `Gemini.app` 收割完成时 `ar-route` 会自动清空对应编号槽的跨轮占位；若审查在 R1 直接 `PASS`、R2 判 `MAIN_AGENT_CLOSE` 本地收口，或 PR 合并/废弃无需再进 `Gemini.app`，须执行 `ar-route web-release --project '<proj>' --task '<task-id>' --json` 立即释放占位（在途任务未加 `--force` 时返回退出码 `4` `WEB_INFLIGHT_UNCONFIRMED` 防误释放，已释放时幂等返回 `already_free: true`）。`web-archive` 对 `in_progress` 会话拒绝归档；对 `Tasks` 或已登记项目固定会话保持 `archived: false` 并返回 `skipped_pinned_or_tasks_thread`；对常规 `Chat` 会话（含跨驱动手动归档）按 `archive_fallback: "notebook"` 移入 `<project>` 同名 Notebook（缺省兜底 `other-reviews`），失败保持 `archived: false` 可重试。

---

## Stage 3 — Fix & Re-Test（分级修复与回归验证）

1. **必须修复**：全部 `BLOCKER`、`HIGH` 及已坐实的 `CONFIRMED` / `PARTIALLY CONFIRMED` 有效缺陷（顺手清掉低风险 `MEDIUM`）。
2. **禁止擅自拍板**：`PLAUSIBLE` 项、破坏持久化/对外契约的改动保留至终态报告向用户说明。
3. **强制补齐回归测试**：每条修复的 `CONFIRMED` / `PARTIALLY CONFIRMED` 缺陷须新增或强化对应回归单测（`thorough` 档验证 PoC 复现→修复转绿）。
4. **全量复测**：重跑 Stage 0 全套 0-Token 门禁（`fmt`/`lint`/`test`/等价校验/基准），确保全部绿色通过。

---

## Stage 4 — Incremental Re-Review（R2 收敛门禁与熔断）

完成 Stage 3 修复与复测后，使用 `ar-route --mode r2-check` 对**本轮修复增量 diff**做确定性收敛判定：

```bash
# 对本轮修复增量做 R2 判定（若有上一轮 commit 可用 --range <pre_fix>..HEAD；未提交直接扫工作区）
ar-route -C /path/to/repo --mode r2-check --round 1 --prev-had-high
```

严格按返回 `decision` 执行：
- **`MAIN_AGENT_CLOSE`**（0 额外子代理）：修复为局部低风险改动（`≤ 80` **纯生产有效代码行**，按路径排除测试文件且 Rust 排除 `#[cfg(test)]`，无安全/并发/公共接口/高危静态告警且无残留 `BLOCKER`/`HIGH`），或到达 `--round 2` 且已无残留高危问题——主代理直接核对修复 diff 与回归单测后收口进入 Stage 5（若本次 R1 占用了 `Gemini.app` `-1/-2/-3` 编号槽且不再进 `Gemini.app` 跑 R2，同步执行 `ar-route web-release --project '<project>' --task '<task_id>' --json` 释放占位）。
- **`RUN_R2_INCREMENTAL`**（1 个内置 `research` 子代理）：自动执行 R2 增量复审——**只审本轮修复 diff + 核验 R1 全部问题是否关闭 + 排查是否引入新回归**。
  - 若 R2 无新增 `CONFIRMED` `BLOCKER`/`HIGH` → 局部收尾复测后由主代理收口进入 Stage 5；
  - 若 R2 仍检出 `BLOCKER`/`HIGH` 或高危回归 → 再做一轮定点修复与全量复测后，执行 `--round 2 --prev-had-high` 检查。
- **`ESCALATE_OR_STOP`**（`--round >= 2` 且仍存在未解决 `BLOCKER`/`HIGH` 或高危信号）：到达 2 轮硬熔断立即终止自动循环，将终态标为 `ESCALATE_NEEDS_HUMAN` 并向用户呈报未收敛项，严禁继续烧额度。

---

## Stage 5 — Record & Report（结果留档与终态报告）

1. **结果留档与槽位收口**：
   - 若本次使用 `Gemini.app` `-1/-2/-3` 编号会话池：经 `Gemini.app` 完成 R2 收割时 `ar-route` 会自动清空槽位占位；当 R1 一轮直过 `PASS`、R2 走 `MAIN_AGENT_CLOSE` 本地收口，或收到 PR `[已合并]` 通知时，执行 `ar-route web-release --project '<project>' --task '<task_id>' --json` 显式/幂等释放槽位。
   - 若任务关联 Linear Issue：遵循 `linear-index` 规范追加单轮评论（绝不覆写旧评），记录审查档位、1× 子代理数量、命中/被砍 lens、各 finding 核验态与修复回归单测、0-Token 门禁与实测基准。
   - 若处于 PR 分支：将精简摘要同步写入 PR 描述或评论。
2. **结构化终态报告**（精炼高信噪比，代码位置用 `file://` 链接；专职 `bot:reviewer` 在多 Bot 工作流中每条缺陷只输出 `file:line` 与符号 + 具体触发反例 + 不变量要点，免写大段替换代码体；单会话直调 `/adaptive-review` 自修场景仍按需直接修复）：
   ```markdown
   ## adaptive-review 终态报告 — <PASS | PASS_WITH_PLAUSIBLE | ESCALATE_NEEDS_HUMAN>
   - **档位与成本**：`<tier>` | 轮次 `R1`（或 `R1+R2`）| 子代理 `<N>× 内置（1× 费率）`
   - **0-Token 门禁（Local Checks）**：`fmt` / `lint` / `test`（通过数）/ 静态告警（含密钥/linter 篡改）清零状态
   - **Target Acceptance**：`<VERIFIED | FAILED | NOT PERFORMED | NOT APPLICABLE>`（环境/版本/证据；触及 UI 时附《实图目检账本》列明独立核验 PNG 清单与五维结论，严禁与 Local Checks 混淆）
   - **覆盖维度**：已审 `<selected_lenses>`；封顶跳过 `<dropped_lenses 或 无>`；`REFUTED` 假阳性 `<N>` 条（已剔除）
   - **已修缺陷与回归测试**（多 Bot 仅审场景列待修缺陷：`file:line` 与符号 + 触发反例 + 不变量要点）：
     - `F1` `[HIGH|lens]` [file.rs](file:///abs/path#L10-L20) 符号 · 触发反例 → 不变量要点/修法（回归测试：`test_xxx`）
   - **⚠️ 待人工确认（PLAUSIBLE / 契约取舍）**：`<无 或 逐条列出>`
   ```
   若零存活问题，明确报告「`N` 个 lens + 0-Token 门禁全绿，verify 后无存活缺陷」，不硬凑建议。
