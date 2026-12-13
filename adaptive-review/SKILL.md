---
name: adaptive-review
description: >-
  Antigravity 原生低并发闭环代码审查与质量收敛引擎（Gate → Route → Review → Fix & Re-Test →
  Incremental Re-Review → Record & Report）。内置原生 Rust 确定性路由与 0-Token 静态扫描工具
  `ar-route`（抗噪 Diff 统计、13 lens 信号路由、危险模式/密钥/linter 篡改/800行软上限扫描、R1/R2 收敛判定），
  配套精选只读 `security-reviewer` 与 `build-error-resolver` 专用 Agent（并发 ≤2，最多 2 轮熔断）。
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

## 低并发与精选专用 Agent 纪律（Antigravity CLI）

> 注：`agy >= 1.5.17` 自定义 Agent 4× 扣费（`#1890`）已于 2026-11-30 服务端回滚恢复 1×；但 `#1886` 后台安全预检放大仍未关闭，且过多 Agent 定义会挤占上下文预算：
1. **精简专用 Agent**：默认使用主代理与内置 `research`/`self` 子代理；仅按需挂载随本 Skill 附带的 2 个精选专用 Agent（[`agents/security-reviewer.md`](agents/security-reviewer.md) 只读红队审计、[`agents/build-error-resolver.md`](agents/build-error-resolver.md) 隔离式构建排错），严禁批量堆砌大量自定义 Agent。
2. **并发封顶 `≤ 2`**：任何档位下同时运行的子代理不得超过 2 个。
3. **一次性批量对抗 Verifier**：严禁按每条 finding 单独起 1 个 verifier；必须把本轮全部候选 findings 打包交给 **1 个独立 Verifier** 一次性逐条回到源码逆向证伪。
4. **最多 2 轮熔断（`R1 + R2`）**：严禁围绕纯 `LOW` 风格建议无限循环；R2 结束后仍存未解决 `BLOCKER`/`HIGH` 必须立即停机回报 `ESCALATE_NEEDS_HUMAN`。

---

## Stage 0 — Gate（0-Token 确定性门禁）

进入任何 LLM 审查前，必须先全绿通过目标技术栈的确定性检查（静默通过模式）：
- **Rust**：`cargo fmt --all -- --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test -q`（本仓优先走 `scripts/e2b-build.mjs` / `Makefile`）。
- **TypeScript / JS**：typecheck + lint + unit tests。
- **Python / Go / Swift**：对应 formatter / linter / test 套件。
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
2. **0-Token 静态危险模式扫描**：精确标注新增生产代码中的 `.unwrap()` / `.expect(`、`unsafe`、`todo!(`、`Command::new` / `eval(`、`rm -rf` / `--force`、空 `except:` / `catch {}`、**硬编码密钥（含窄占位符白名单）**、**既有 linter/formatter 配置篡改**、JS/TS `debugger`/`console.log`，以及单文件 `> 800` 行可维护性软上限信号（自动区分测试文件与 `#[cfg(test)]` 块，忽略纯注释与行尾注释）。
3. **13-Lens 信号池按优先级路由与透明封顶**：
   `security-boundary` > `silent-failure` > `correctness-linescan`（恒跑）> `cross-file-impact` > `removed-behavior` > `concurrency` > `language-pitfall` > `type-design` > `test-coverage` > `wrapper-proxy` > `dependency` > `comment-accuracy` > `simplification`。超出档位封顶的维度显式列在 `dropped_lenses`，绝不静默丢弃。
4. **自动定档与 1× 子代理预算**：输出 `tier`（`exempt` / `quick` / `standard` / `thorough`）与精确子代理编排蓝图。

> 若目标环境尚未安装 `ar-route`，回退为手工 `git --no-pager diff --stat` + 针对上述危险模式执行单条 `rg`，并遵循完全一致的分档与子代理封顶预算。

---

## Stage 2 — Review（1× 费率低并发审查）

严格按 `ar-route` 输出的 `tier` 与 `selected_lenses` 派发内置子代理（禁止增加自定义子代理）：

| 档位 | Lens 封顶 | 1× 子代理编排（并发上限 `≤ 2`） | 典型触发场景 |
|---|---|---|---|
| **`exempt`** | 0 | **0 子代理**（仅 0-Token 门禁） | 单文件 `≤ 10` 行非核心微调，无风险信号 |
| **`quick`** | 3 | 主代理自审或 **`research` ×1**（单票，无独立 Verifier） | 纯文档、纯 lockfile、或 `≤ 40` 行局部小改 |
| **`standard`**（默认） | 6 | **`research` ×1**（打包 `selected_lenses` 多视角 Finder）→ **独立 `research`/`self` ×1**（一次性批量对抗 Verifier），共 **2 子代理** | 常规功能开发、Bug 修复、提交 PR 前审查 |
| **`thorough`** | 8 | 并发 **`research` #1**（安全红队：`security_lenses`）+ **`research` #2**（正确性与语言卫生：`correctness_lenses`）→ **独立 `self` ×1**（批量对抗 Verifier + 为 `CONFIRMED` 项补 PoC 回归单测），封顶 **3 子代理** | 命中生产安全敏感路径、高危执行/越权原语、`unsafe`、删文件/`--force`、硬编码密钥、linter 篡改、`≥ 800` 纯生产有效变更行或 `≥ 10` 非测试生产文件 |

### Finder 提示词约束（只读 `research` 或 `security-reviewer`）
- 仅审本次 diff 涉及的文件及直接调用链，按 `ar-route` 选中的 lens 逐项检查，同时复核 `static_gate` 列出的每条 `prod_high` / `prod_medium` 告警。
- 发现缺陷时同步排查**共享函数的其他同源调用点**（在共享根因处加护栏优于在单一调用点打症状补丁）。
- 每条 finding 必须给出：`ID`、`severity`（`BLOCKER`/`HIGH`/`MEDIUM`/`LOW`）、`lens`、`file:line`、**具体触发输入→错误行为**、最小修复建议。不凑数、不提无关风格意见。

### 独立批量 Verifier 提示词约束（`research` 或 `self`，不可与 Finder 同实例）
- 一次性接收全部候选 findings，逐条回到 `file:line` 真实代码尝试**逆向证伪**：
  - **`CONFIRMED`**：能复现或逻辑坐实触发路径→错误结果（`thorough` 档 `self` 可顺手验证/补写最小 PoC 单测）；
  - **`PARTIALLY CONFIRMED`**：边界条件成立但严重度需下调或触发前提更窄；
  - **`PLAUSIBLE`**：合理疑点但无法坐实，或涉及业务/契约取舍，留人裁决；
  - **`REFUTED`**：假阳性 / 读错代码 / 既有无关问题 / 不适用——直接丢弃。

### Web Gemini 混合审查模式（`ar-route web-review` / `web-wait` + 本地独立对抗 Verifier）
当本机配置了 `~/.config/adaptive-review/config.local.json`（不入库，指定 `drive_root`、`state_dir`、`driver: "safari"`［推荐 macOS 原生 Safari 混合驱动，可选配 `gemini_app_url: "https://gemini.google.com/app"` 或 `"https://gemini.google.com/u/<N>/app"` 指定多账号槽位与 `safari_account` 绑定账号（缺省回退 `chrome_profile`）］、`"chrome"`［配 `chrome_profile: "<your-profile>"`］或 `"orca-browser"`、`gemini_model: "Carbon"`、默认 `gemini_mode: "auto"`（锁定纯 `Chat`，禁用无法移入 NotebookLM 的 `Tasks`）与 `gemini_thinking: "auto"`［按档位/轮次动态路由：`standard`/`quick`/`exempt`/`empty` R1 → `Chat + Carbon (medium)`、`thorough` R1 → `Chat + Carbon (high)`、R2 → `Chat + Carbon (low)`；全模型 R1 硬禁 `low`、Carbon 硬禁 `none`/`null`；亦支持 `gemini_thinking_by_tier` 合法覆写］、默认 `archive_fallback: "notebook"`、`fallback_on_web_error: false`、`task_timeout_secs: 3600`）并在 Orca 环境中由专职 `bot:reviewer` 执行时，`standard` / `thorough` 档可将 Finder 扫描卸载至网页版 Gemini（1M 上下文，0 本地子代理额度消耗）：
1. **同步规则至 Google Drive（安装或规则变更后自动触发）**：
   ```bash
   ar-route sync-skill --json
   ```
   将 `SKILL.md` 与 `agents/*.md` 合并输出至 `<drive_root>/GeminiSkills/adaptive-review/adaptive-review-full.md`，供网页版 `@adaptive-review` Skill 实时挂载读取。
2. **Stage 2a（Web Gemini 分级动态路由、一任务一会话复用与长流断连单次 `reload` 回捞）**：
   ```bash
   ar-route web-review -C /path/to/worktree --range main...HEAD --project <proj> --task <task-id> --round R1 --json
   ```
   - `exempt` / `quick` 档自动走 `local_fast_path` 本地秒级完成；
   - 出云前强制执行密钥扫描与敏感路径/外部软链拦截（检出疑似硬编码密钥立即以退出码 `3` 中止，零字节写入 Drive）；
   - **严格「一任务一会话」（1-Task-1-Session，纯 `Chat` 三档与旧 `Tasks` 只读兼容）**：每个 `(project, task)` 在 R1 与 R2 全生命周期共用同一个 Gemini `Chat` 会话——`standard` R1 建立 `Chat + Carbon (medium)`、`thorough` R1 建立 `Chat + Carbon (high)`，R2 同页/异页复用该会话并在上传前将页内思考等级切至 `low`（新建会话统一按「先切 `Chat` → 再选模型 → 必选思考等级」顺序执行并强关 `.cdk-overlay-backdrop` 遮罩；若磁盘存有历史未归档 `last_mode == "Tasks"` 会话，R2 保留只读复用且跳过思考切换；若同任务重开新 R1 且旧会话未归档，先最佳努力归入项目 Notebook）；
   - **`driver: "safari"`（推荐，macOS 原生单屏后台抗遮挡且零断流）**：需在 Safari 菜单勾选一次 `开发 → 允许来自 Apple 事件的 JavaScript`（未开启时固定退出码 `4`，禁止静默降级）；可选配置 `gemini_app_url`（仅允许 `/app` 或 `/u/<N>/app`）与 `safari_account`（缺省回退 `chrome_profile`），全链路校验单标签、源、槽位与账号一致性（跨域/登录页零 `doJavaScript`），由 JXA `doJavaScript` + `DataTransfer` 挂载审查包并经 `orca computer` 对 `com.apple.Safari` 1:1 `--window-id` 执行后台原生无障碍点击提交；
   - **`driver: "chrome"` / `driver: "orca-browser"`（向后兼容）**：Chrome 需勾选 `查看 → 开发者 → 允许 Apple 事件中的 JavaScript`，自动解析 `Local State` 匹配 `chrome_profile` 并在后台维护独立单标签 Gemini 窗口；`orca-browser` 走对称的 Orca 内建浏览器驱动；跨驱动同轮在途任务仅锁内只读续等收割，严禁回落新浏览器重复发单；
   - **严格活跃度验证、长流断连单次 `reload` 回捞与主会话确认降级门禁（严禁擅自降级）**：
     - **会话仍在运行（退出码 `5`，`"mode": "web_still_running"`，`session_state == "still_running"`）**：只要浏览器内 Gemini 仍存真实活跃信号（`"停止回答"`/`"Stop"`、`"立即回答"`/`"Answer now"`，或文本/思考字节仍在增长），**硬性禁止降级本地审查**；单次命令窗口或宿主 shell 超时后，必须立即执行无损续等命令附着原页面继续等待：
       ```bash
       ar-route web-wait --project <proj> --task <task-id> --round R1 --json
       ```
     - **长流断连单次 `reload` 回捞与零漂移校验**：轮询锁定本轮 `/app/<slug>` 永久链接；当僵尸 `aria-busy` 到期、连续 3 次停止无标记或空闲到达超时窗口且无 UI 报错时，刷新前先核对标签仍停留于同一 `/app/<slug>`（若中途被切走则零导航直报 `WEB_TAB_URL_DRIFTED`），核对通过后仅执行 **1 次** `reload` 尝试回捞服务端已落库的完整审查报告；
     - **已验证网页会话异常停止/安全拒答/未登录/前置开关或配置门禁拦截（退出码 `4`，`"mode": "web_failed_pending_confirmation"`，`session_state == "failed_verified" | "auth_blocked" | "not_started"`）**：命中 Chat 模板安全拒答（`WEB_CHAT_SAFETY_REFUSAL`）、配置门禁拦截（`WEB_MODE_UNAVAILABLE` / `WEB_THINKING_INVALID`）、前置开关未开或验证码时，严禁自动重试或静默降级，**且 `reviewer` 严禁自行降级为本地审查**！降级前必须先向发起审查的主会话发问/汇报（Worker 调 `orca orchestration ask`，Bot 调 `orca orchestration send --type question` 或 `reply`），附上返回的 `session_url`、`browser_page_id`、`error_code` 与 `session_state`；**由主会话亲自检查浏览器中 Gemini 的真实状态并自行裁决**——若浏览器仍在跑或已出结果则指示 `reviewer` 调 `ar-route web-wait` 收割；仅当主会话确认网页会话确已失败并明确批准降级后，方可传 `--allow-local-fallback`（或由本地直接接管）完成审查并在报告首部注明经主会话确认降级。
3. **Stage 2b（本地异构对抗 Verifier）**：由本地审查主代理（如 `claude-opus-5.5`）读取 `raw_report_path` 产出的候选 findings，逐条回到真实源码 `file:line` 逆向证伪并定稿可执行修复方案。
4. **PR 提交后归档至项目 Notebook 留档（防侧栏膨胀且不丢审查记录）**：
   ```bash
   ar-route web-archive --project <proj> --task <task-id> --json
   ```
   默认（`archive_fallback: "notebook"`）**最高优先级**点击「添加至笔记本」并按精确整词标题移入与 `<project>` 同名的 Gemini Notebook（无同名本时精确兜底 `other-reviews`），即便菜单同时出现原生 `归档/Archive` 亦强制走 Notebook 留档；若侧栏未找到目标会话（`sidebar_thread_not_found_for_notebook`）、缺少笔记本菜单项（`add_to_notebook_menuitem_not_found`）、找不到目标笔记本或弹窗未关闭，自动关闭遮罩返回可重试错误并保持 `archived: false`，**绝不回退原生归档或删除**（显式配置 `"delete"` / `"skip"` 仍保持既有优先原生归档及侧栏缺席直接完成的向后兼容语义）。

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
- **`MAIN_AGENT_CLOSE`**（0 额外子代理）：修复为局部低风险改动（`≤ 80` 有效代码行、无安全/并发/公共接口/高危静态告警且无残留 `BLOCKER`/`HIGH`），或到达 `--round 2` 且已无残留高危问题——主代理直接核对修复 diff 与回归单测后收口进入 Stage 5。
- **`RUN_R2_INCREMENTAL`**（1 个内置 `research` 子代理）：自动执行 R2 增量复审——**只审本轮修复 diff + 核验 R1 全部问题是否关闭 + 排查是否引入新回归**。
  - 若 R2 无新增 `CONFIRMED` `BLOCKER`/`HIGH` → 局部收尾复测后由主代理收口进入 Stage 5；
  - 若 R2 仍检出 `BLOCKER`/`HIGH` 或高危回归 → 再做一轮定点修复与全量复测后，执行 `--round 2 --prev-had-high` 检查。
- **`ESCALATE_OR_STOP`**（`--round >= 2` 且仍存在未解决 `BLOCKER`/`HIGH` 或高危信号）：到达 2 轮硬熔断立即终止自动循环，将终态标为 `ESCALATE_NEEDS_HUMAN` 并向用户呈报未收敛项，严禁继续烧额度。

---

## Stage 5 — Record & Report（结果留档与终态报告）

1. **结果留档**：
   - 若任务关联 Linear Issue：遵循 `linear-index` 规范追加单轮评论（绝不覆写旧评），记录审查档位、1× 子代理数量、命中/被砍 lens、各 finding 核验态与修复回归单测、0-Token 门禁与实测基准。
   - 若处于 PR 分支：将精简摘要同步写入 PR 描述或评论。
2. **结构化终态报告**（精炼高信噪比，代码位置用 `file://` 链接）：
   ```markdown
   ## adaptive-review 终态报告 — <PASS | PASS_WITH_PLAUSIBLE | ESCALATE_NEEDS_HUMAN>
   - **档位与成本**：`<tier>` | 轮次 `R1`（或 `R1+R2`）| 子代理 `<N>× 内置（1× 费率）`
   - **0-Token 门禁（Local Checks）**：`fmt` / `lint` / `test`（通过数）/ 静态告警（含密钥/linter 篡改）清零状态
   - **Target Acceptance**：`<VERIFIED | FAILED | NOT PERFORMED | NOT APPLICABLE>`（环境/版本/证据或前置依赖，严禁与 Local Checks 混淆）
   - **覆盖维度**：已审 `<selected_lenses>`；封顶跳过 `<dropped_lenses 或 无>`；`REFUTED` 假阳性 `<N>` 条（已剔除）
   - **已修缺陷与回归测试**：
     - `F1` `[HIGH|lens]` [file.rs](file:///abs/path#L10-L20) 根因 → 修法（回归测试：`test_xxx`）
   - **⚠️ 待人工确认（PLAUSIBLE / 契约取舍）**：`<无 或 逐条列出>`
   ```
   若零存活问题，明确报告「`N` 个 lens + 0-Token 门禁全绿，verify 后无存活缺陷」，不硬凑建议。
