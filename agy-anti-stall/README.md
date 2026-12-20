# agy-anti-stall

面向 **Antigravity（App 2.0 / CLI / IDE）** 的静默思考隔离、关键结论播报与防断链护栏插件（`plugin.json` + `hooks.json` `Stop` 钩子 + `rules/AGENTS.md` + 原生 Rust 二进制 `./bin/anti-stall-guard`）。

## 核心能力（v0.2.0）

- **1. 静默思考隔离与结论驱动播报规则（`rules/AGENTS.md`）**
  - 分析推导、排查权衡与草稿一律留在隐藏 `thinking` 通道，开局探路与常规连续工具调用保持零可见正文；
  - 仅在产出**已核实的关键发现/根因、方案或路径转向，或连续静默调工具 ≥5 轮跨阶段**时，随下一次工具调用附 **1 句（≤80 字）已确认结论**（不与 `update_steps` 或异步任务收尾提示重复）；
  - 过程结论**必须与下一次工具调用同轮发出**，仅在任务完成、派发后台/外部异步任务（含 Orca `bot:*`）等待回传或需用户拍板确认时结束本轮。
- **2. 0-Token 原生 Rust `Stop` Hook 防断链护栏（`./bin/anti-stall-guard`）**
  - 仅挂载低频 `Stop` 生命周期（正常多步工具调用期间 **0ms 额外开销**），拦截因漏发 tool call 导致的 `NO_TOOL_CALL` 断链，通过 `{"decision":"continue","reason":"..."}` 在原会话内无缝续跑（保留全部上下文与 KV Cache）。
  - **五道硬放行闸门**：
    1. `fullyIdle == false`（后台命令 / 子代理 / 定时器运行中）强制放行，保护异步唤醒；
    2. `executionNum` + 原子 `0600` 本地 `state.json` 双重熔断（默认每回合最多自动续跑 `2` 次，硬上限 `10` 次）；
    3. 仅处理 `NO_TOOL_CALL`（可选开启 `resume_max_invocations` 有上限续跑 `MAX_INVOCATIONS`），`USER_CANCELED` / `ERROR` / `MAX_TOKEN_BUDGET_EXCEEDED` 等一律放行；
    4. 末尾问号、人工确认关键词，或尾部无独立即时动作的陈述式待拍板表达（如 `请主人拍板。`、`确认前不动代码。`、`...后回复我一声`）直接放行；
    5. 外部异步交接与等待回传精准放行：引号感知校验本轮末尾有效 `orca orchestration send`（支持带引号 Windows 路径、三维坐标防旧派单过期、显式失败一票否决）与受外部主体约束的跨轮等待/逗号回调条件（如 `待其回传后，我再…`、`Once bot:reviewer replies, I will…`），同时对尾部无条件转向自执行动作（如 `等待 reviewer 回传，我先读取配置。`）精准拦截续跑。
  - **双信号断链识别 + `<5ms` 大日志尾扫**：
    - 复用 `CHX-45` 多 `appDataDir` 探测（`transcriptPath` 同目录 `transcript_full.jsonl` → `transcriptPath` → `artifactDirectoryPath` → `AGY_DATA_DIR` / `antigravity-cli` / `antigravity` / `antigravity-ide`）；
    - 从文件末尾按 `64 KiB` 分块倒序扫描到最近一条 `USER_INPUT` 即停，20MB+ 日志仍保持毫秒级解析；
    - 结合本回合未关闭 `update_steps`（兼容 protojson 字符串化 JSON）与短前瞻播报句式双重判定，同时识别二视角建议句与长篇完工总结以压低误杀。
  - **零重编热调参**：支持 `$PLUGIN_DATA/config.json`（回退 `~/.gemini/config/agy-anti-stall.json`，模板见 `config.example.json`）及环境变量覆盖。

## 配置项参考

复制 `config.example.json` 至 `$PLUGIN_DATA/config.json` 或 `~/.gemini/config/agy-anti-stall.json`：

```json
{
  "enabled": true,
  "max_continues": 2,
  "resume_max_invocations": false,
  "max_progress_chars": 360,
  "completion_summary_min_chars": 350,
  "extra_forward_patterns": [],
  "extra_human_wait_patterns": [],
  "audit_log": true
}
```

支持环境变量即时覆盖：`AGY_ANTI_STALL_ENABLED`、`AGY_ANTI_STALL_MAX_CONTINUES`、`AGY_ANTI_STALL_RESUME_MAX_INV`、`AGY_ANTI_STALL_AUDIT_LOG`、`AGY_ANTI_STALL_CONFIG`、`AGY_ANTI_STALL_STATE_DIR`。

审计日志默认写入 `$PLUGIN_DATA/audit.jsonl`（回退 `~/.cache/agy-anti-stall/audit.jsonl`，`0600` 权限、2 MiB 自动轮转，**不记录原始用户输入或回复正文**）。

## 构建与安装（合并回主仓库后执行）

```bash
# 1. 在主仓库构建并原子签名 ./agy-anti-stall/bin/anti-stall-guard
make install-anti-stall

# 2. 严格校验插件清单、规则与 hooks
agy plugin validate "$(pwd)/agy-anti-stall" --strict

# 3. 安装/更新到本地 ~/.gemini/config/plugins/agy-anti-stall
agy plugin install "$(pwd)/agy-anti-stall"

# 4. 如本机同时安装了 agy-cli-modify，一并刷新至 v1.2.0+ 以解除第 4 节规则冲突
agy plugin install "$(pwd)/agy-cli-modify"

# 5. 在 agy CLI 中验证 Hook 已加载
# /hooks
```
