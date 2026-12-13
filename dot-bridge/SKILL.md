---
name: dot-bridge
description: >-
  Native Rust CLI bridging Orca sessions to OpenAI Dot (ChatGPT.app) via locked <=1536-byte
  short prompts mandating 6.3Astra Ultra subagents, native macOS AX reverse/tail-slice delivery
  (with orca computer fallback), Linear comment watch, linear-idx Document/archive verification,
  and isolated worktree commit checks.
---

# dot-bridge

将 Orca 会话与 OpenAI Dot（`ChatGPT.app`）桥接为可验证闭环的原生 Rust CLI Skill：

- **短 Prompt 锁定（`<= 1536` 字节）**：锁定 Linear 目标评论 UUID/`#comment-<8hex>` 定位链接、`<plan_docs_root>/<project>/<ISSUE>/` 下的方案文档与隔离 Git worktree，硬性锁定 Dot 必须调用其自身子代理且模型精确为 `6.3Astra Ultra`。
- **原生 macOS AX 逆序与尾部切片引擎（解除 1200 节点截断；非 macOS 回退 `orca computer`）**：零第三方 crate 直连 `ApplicationServices` / `CoreFoundation`，跳过 `"对话"` 子树完整扫描非对话外壳并校验非可编辑模式控件（排斥 `Codex` 模式），锁定唯一 `ProseMirror` 输入框与同栏唯一发送按钮，拒绝覆写既有草稿；逐步状态复核写入与单次原子回退，按后一切不明态单次闭合入 `delivery_uncertain`（零自动重发）；`.message-list` 单子解包 + 24 条逆向分页尾部切片读取（上限 240 项）。
- **只读深层健康预检（`doctor --json`）**：macOS 下 100% 只读校验 `ax_trusted` 权限及 `"dot"` 窗口深层结构计数（`mode_verified`、`composer_found`、`send_button_found`、`message_list_found`、`message_list_count`、`tail_slice_sampled`），零属性修改、零点击。
- **多源核验闭环**：监听 Linear 新评论 → 核对同轮静止 Dot 回复（两拍全文一致、阻塞优先）→ 按 Issue UUID 校验 `linear-idx doc list/get` 挂载文档与云盘新增归档全文一致 → 校验隔离 worktree 基线后干净且无 AI 署名的本轮增量 commit。

## 运行与分发边界

- **构建与分发**：纯 Rust（`edition = "2024"`, `MSRV 1.88`, 仅依赖 `serde_json = "1"`），支持 macOS（`arm64` / `x64`）与 Linux（`x64` / `arm64`）离线编译与 npm 分平台预编译分发（Windows 暂待 POSIX 锁适配，`CHX-57`）。
- **真实运行前置条件**：真实投递与监听需 **macOS + Orca Desktop（`orca linear`；宿主 `Orca` / `Orca Agents` 已获辅助功能或系统与App保护覆盖授权以控制 `ChatGPT.app`；非 macOS 回退 `orca computer`）+ `ChatGPT.app`（已打开 Dot 窗口）+ `linear-idx`**；纯离线命令（`prompt`、`render-bot-soul`、`status`、`verify`）在任意支持平台均可运行。

## 本地配置（两层隔离）

复制 [config.example.json](config.example.json) 为 `~/.config/dot-bridge/config.local.json` 并填入本机 `plan_docs_root` 与 `linear_workspace_id`（严禁将真实路径或工作区 UUID 提交入库）：

```bash
mkdir -p ~/.config/dot-bridge
cp dot-bridge/config.example.json ~/.config/dot-bridge/config.local.json
dot-bridge doctor --json
```

## 常用命令

```bash
# 1. 离线渲染并核验短 Prompt（不调用任何 UI 或外部工具）
dot-bridge prompt \
  --task-id demo-r1 --issue DEMO-110 --project demo-proj \
  --comment-id <comment_uuid> --comment-url <comment_url> \
  --plan-doc <plan_docs_root>/demo-proj/DEMO-110/DEMO-110-plan.md \
  --worktree <worktree_path> --branch feat/demo-110

# 2. 派发任务到 Dot（需绑定非主分支隔离 worktree；可加 --wait）
dot-bridge dispatch \
  --issue DEMO-110 --project demo-proj \
  --plan-doc <plan_docs_root>/demo-proj/DEMO-110/DEMO-110-plan.md \
  -C <worktree_path> [--comment-id <uuid_or_anchor_url>]

# 3. 跨进程续等与核验（退出码 5 表示进行中，可安全重试；持久截止时间到期后续等需显式传 `--timeout <secs>` 指定新的等待窗口；0 完成；1 阻塞/核验失败；4 可恢复外部错误）
dot-bridge wait --task-id <task_id> [--timeout 1800]
dot-bridge status --task-id <task_id>
dot-bridge verify --task-id <task_id>
dot-bridge verify -C <worktree_path> --base main

# 4. 诊断依赖与生成 bot:Dot SOUL 模板（见 templates/orca-bot-dot-SOUL.md）
dot-bridge doctor --json
dot-bridge render-bot-soul
```

## 退出码契约

| 退出码 | 含义 |
| ---: | :--- |
| `0` | 任务完成且 D2/D3/D4 全量核验通过，或离线子命令成功 |
| `1` | 阻塞（`DOT_TASK_BLOCKED`）或确定性核验失败（身份漂移、文档/归档不一致、Git 脏树/AI 署名/无本轮提交等） |
| `2` | 参数/配置/前置基线非法（非法 `subagent_model`、`max_prompt_bytes > 1536`、缺 worktree、评论无效等） |
| `3` | 短 Prompt 超出字节预算（`PROMPT_TOO_LONG`）或命中敏感密钥（`PROMPT_SECRET_DETECTED`） |
| `4` | 可恢复运行时/UI 异常（草稿非空、校验未通过、`delivery_uncertain`、并发等待锁冲突、Linear 瞬时异常等） |
| `5` | 轮询超时（`WAIT_TIMEOUT`，任务保持 `in_progress`，可再次 `dot-bridge wait` 续等；持久截止时间已过时需加 `--timeout <secs>`） |

相关参考：[templates/orca-bot-dot-SOUL.md](templates/orca-bot-dot-SOUL.md) · [NOTICE](NOTICE)
