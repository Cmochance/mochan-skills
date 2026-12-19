---
name: agy-instincts
description: 面向 Antigravity CLI 的零 Hook 持续学习与 Instinct 管理工具（ECC continuous-learning-v2 的 agy 重构版）：纯 Rust 增量扫描 transcript.jsonl 提取纠错/排错/重复工作流信号并脱敏，按需单轮无工具调用 gemini-helium-medium 提炼项目隔离 Instinct，支持人工确认晋升全局与导出至 agy-memory-vault。
---

# agy-instincts — 零 Hook 持续学习（`gemini-helium-medium` 版）

将 ECC `continuous-learning-v2` 的「项目隔离 + 置信度演进（0.3–0.9）+ 跨项目晋升」架构无损迁移至 Antigravity CLI，彻底消除每轮工具调用的 Hook 延迟与后台常驻消耗：

- **0-Hook / 0-Token 增量扫描**：直接按字节水位线（`watermarks.json`）增量读取 `agy` 原生 `~/.gemini/antigravity-cli/brain/*/.system_generated/logs/transcript.jsonl`，仅抽取「用户纠错」「报错→修复闭环」「高频工具序列」三类高信噪比信号并自动脱敏密钥（载荷上限 12KB）。
- **低成本单轮提炼**：仅在显式运行 `--analyze` 时调用单轮无工具 `agy -p --model gemini-helium-medium --disable-slash-commands --output-format json --json-schema ...`（选用 `medium` 档避开低档无检索幻觉门禁并提升噪声会话信号提取质量；支持通过 `config.local.json` 或 `--model` 覆写，不触发 `#1886` 工具安全预检放大，单次典型成本约 `$0.01–0.03`）。
- **人工确认晋升**：项目级 Instinct 默认按规范化 `git remote` SHA-256 隔离存储于 `${XDG_DATA_HOME:-~/.local/share}/agy-instincts/projects/<hash>/instincts/`；跨 `>= 2` 个项目且平均置信度 `>= 0.80` 后，通过 `promote` 人工审批晋升全局，并可 `--to-memory-vault` 写入 `agy-memory-vault` 跨工具共享。

## 常用命令

```bash
# 1. 0-Token 预演扫描（不更新水位线、不调模型，先看信号与字节量）
agy-instincts scan --dry-run

# 2. 增量扫描并用 gemini-helium-medium 提炼 Instinct
agy-instincts scan --analyze

# 3. 离线回放提炼结果（零联网单测/复现）
agy-instincts scan --from-json /path/to/extracted.json

# 4. 手动沉淀一条经验（配合 /learn 使用）
agy-instincts add \
  --trigger "在沙盒内执行 cargo 构建" \
  --action "设置 RUSTC_WRAPPER=\"\" 并传入 --offline 复用预缓存 crate" \
  --domain tooling --confidence 0.75

# 5. 查看当前项目与全局 Instinct 状态
agy-instincts status

# 6. 跨项目晋升至全局，并同步写入 agy-memory-vault（unreviewed lesson）
agy-instincts promote <id> --to-memory-vault

# 7. 导出 / 导入
agy-instincts export --scope all --output /tmp/instincts.json
agy-instincts import /tmp/instincts.json
```

## 安全与治理约定

- 所有提取信号与导入文件均按不可信数据处理，先脱敏再入 prompt；不自动修改 `~/.gemini/config/AGENTS.md` 或任何已安装 Skill。
- 若需定期提炼，可由用户显式通过 `/schedule` 触发 `agy-instincts scan --analyze`，避免在后台无感知消耗额度。
