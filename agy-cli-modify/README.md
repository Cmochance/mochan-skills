# agy-cli-modify

面向 **Antigravity CLI（`agy`）** 的轻量提速插件（`plugin.json` + `hooks.json` `SessionStart` + `rules/AGENTS.md`）。

## 架构与能力（v1.2.2）

- **1. 零阻塞首帧工作区快照（`hooks.json` + `scripts/session-start.sh`）**
  - 仅注册 `SessionStart` 钩子（`PreToolUse` / `PostToolUse` 保持零拦截、0ms 额外开销），以 POSIX `sh` + `jq` 在 `<40ms` 内完成注入，失败自动静默回退 `{}` 不阻塞会话启动。
  - **双模式自动感知**：
    - `mode=git-repo`：处于 Git 仓内时，注入根路径、当前分支、脏文件计数/样本、顶层源码目录及最近 3 条提交。
    - `mode=multi-dir`：处于多仓父目录时，自动识别各子目录工程标记（`git` / `Swift` / `Rust` / `Node` / `Py` / `Go`）及根目录关键构建/说明文件，过滤噪声产物目录与无关个人数据文件。
- **2. 常驻提速规则（`rules/AGENTS.md`）**
  - **先定位再切片读取**：利用 `[workspace snapshot]` 免去开局 `ls` 探路，并提醒留意任务轻重、轻量任务适度排查分析不过度深挖；在明确源码目录用 `rg -n` 先拿行号，小文件整读、大文件先抽符号骨架再定向切片；广域多文件摸底优先委派宿主专职只读调研代理/Bot（如 Orca `bot:architect`），纯 CLI 环境回退内置 `research` 子代理。
  - **跨环境命令防错与输出限流**：按宿主声明的当前终端方言书写命令（通配符参数加引号防展开报错）；多行或嵌套引号逻辑优先用原生文件工具或写临时脚本替代 `-c` 单行转义；未核实过用法的陌生 CLI 参数先看技能说明或查 `--help` 不盲猜；Git 查看命令统一 `--no-pager` 与条数上限，长输出限流防落盘。
  - **沙盒内静默构建（Quiet-on-Success）**：纯沙盒内编译/lint/单测尽量合并并带原生静默参数（`-q` / `--quiet` / `--silent`），通过零刷屏、失败保留完整报错栈。
  - **高信噪比回答**：结论先行、`file://` 行号链接代贴码，常规问答保持精炼，方案评审、架构分析或用户要求展开时完整说明；进度播报节奏遵循 `agy-anti-stall`。

## 安装与管理

```bash
# 1. 严格校验插件清单、规则与 hooks
agy plugin validate <mochan-skills>/agy-cli-modify --strict

# 2. 安装/更新到本地 agy 配置目录（~/.gemini/config/plugins/agy-cli-modify）
agy plugin install <mochan-skills>/agy-cli-modify

# 3. 查看已安装插件与启用状态
agy plugin list

# 4. 按需开关整套插件，或仅在 hooks.json 中置 "enabled": false 关闭首帧快照
agy plugin disable agy-cli-modify
agy plugin enable agy-cli-modify
```

## 来源与致谢

规则与脚本针对 macOS 下的 `agy` CLI 从零编写，工作流思路综合借鉴了 `affaan-m/ECC`（MIT）、`obra/superpowers`（MIT）、`alvinunreal/oh-my-opencode-slim`（MIT）、`oil-oil/agy-fast-io`（MIT）、`INK-Q/agy-fast`（MIT）、`rtk-ai/rtk`（Apache-2.0）、`JuliusBrussee/caveman` 等社区项目。详见 [`NOTICE`](NOTICE)。
