# Closed sessions · Orca 桌面端原生补丁

**这不是能用 `orca plugin install` 安装的插件。** 本目录为 [Orca](https://github.com/stablyai/orca) 桌面端源码提供补丁，基于 1.4.305 的 `c1c66ee407c13a69910d0f3fc3efe187cc6c08f9`。仅修改一份独立的上游源码检出，不覆盖系统里的 Orca。

### 能做什么

在应用了补丁的桌面构建里，打开 **Agents → Agent Session History → 已关闭会话 · 本项目**。窗口能搜索同一项目内其他 worktree 的标题、模型、工作区或 issue（例如 `CHX-106`、`#106`），支持上下键、回车、点击和分页。关闭按钮和批量关闭通过原有确认流程后，只有最后一个已绑定的本机原生聊天视图会入列。复用原生历史打开动作，不执行 shell 恢复命令。

- **只从启用时起记录。** 不对旧记录、无会话身份的临时标签、自动清理、任务停止、后台会话、CLI 或远端会话猜测关闭原因。它们仍使用原生历史入口。
- **字段有来源才展示。** journal 的消息观察时间用于时间排序，未知置末；显示本轮记录到的会话模型，不保证能识别服务端实际路由的模型。工作区与关联编号从本机的项目目录读取。没有日期或模型时不拿文件时间或 agent 名填充。
- **范围有限。** 桌面端所有者、本地宿主、可识别项目。不是 Web、移动端、远端同步或 CLI 的实现。新 UI 文案目前为中文。若宿主不可用或恢复未确认，显示提示，不以空白聊天作为替代。

### 应用与回退

在 **mochan-skills** 工作树根目录执行，`ORCA_SOURCE` 必须是另一份独立、干净的上游源码工作树，不是应用程序包、不是 mochan-skills 本身。先确认上游提交和本地状态。

```sh
P=orca-plugins/closed-sessions
export ORCA_SOURCE=/absolute/path/to/isolated/orca
git -C "$ORCA_SOURCE" rev-parse HEAD
git -C "$ORCA_SOURCE" status --short
node "$P/prepare.mjs" check "$ORCA_SOURCE"
node "$P/prepare.mjs" apply "$ORCA_SOURCE"
git -C "$ORCA_SOURCE" diff --check
```

`prepare.mjs` 在写入前校验 35 个目标文件的 SHA-256，将 `overlay/` 的 3 个新模块与 `orca-1.4.305.patch` 合为一次 Git 补丁，用 `git apply --check` 预检。原文件不匹配或新增文件已存在时停止。它不安装依赖、不启动 Orca、不修改用户数据库。应用后按[上游构建说明](https://github.com/stablyai/orca)构建独立测试版。请勿在生产配置上试验。

在修改过的上游代码仍与补丁一致时，可从 mochan-skills 目录回退上述源码改动：

```sh
node "$P/prepare.mjs" reverse-check "$ORCA_SOURCE"
node "$P/prepare.mjs" reverse "$ORCA_SOURCE"
```

回退不清理既有聊天数据。若检查失败，先审查本地修改，不要强制覆盖。

### 验证

本目录的纯逻辑测试使用 Node 22.18+ 的原生 TypeScript 支持。集成测试要求已应用补丁的 `ORCA_SOURCE`、Node 22.18+ 和隔离测试依赖。下面的命令不安装全局包：

```sh
node --test "$P/closed-session.test.mjs"
T="$(mktemp -d)"
npm install --prefix "$T" --ignore-scripts --no-audit --no-fund \
  esbuild@0.28.2 jsdom@26.1.0 react@19.3.1 react-dom@19.3.1 \
  radix-ui@1.8.4 @testing-library/react@16.3.3 zod@4.6.7
NODE_PATH="$T/node_modules" node --test "$P/integration.test.cjs"
```

集成测试从实际补丁后的 TypeScript 加载关闭确认函数、journal 写命令、项目分页读取函数和 React 弹窗。用合成记录、内存 store、Radix 对话框和模拟恢复动作验证跨工作区搜索、翻页、失败重试与已打开状态；不读真实会话，不启动完整 Electron。它不能代替上游全量编译或真机验收。

**真机验收尚待完成：** 独立测试配置中在 worktree A 创建聊天并发送两轮消息，取消一次关闭，确认没有记录；然后确实关闭并重启，进入同项目 B 搜索，确认恢复 A 的同一聊天且不会覆盖 B。再验证双窗同时重开、隐藏或移除项目、关联 issue 更新、离线失败、无历史时的空态，以及无第三方会话数据混入。对安装包未进行修改、重签或安装。

### 接入方式

- `recordClose: 'user'` 从用户确认入口传到本机宿主；`session.tabs.close` 和本机 `agentSession.close` 回退均需明确证据。宿主核实标签身份并在既有 `tab-visibility` 写事务内更新同一会话记录的 `closeMark`。旧记录缺少该字段，不做推断。不建立第二份聊天库。
- 新的只读本机 IPC `aiVault:listClosedSessions` 解析活动工作区和项目映射，限制为本机可见项目，先筛选、再按实际消息时间和唯一 ID 排序，每页 50 条。查询快照变化时返回首屏。查询按当前项目的会话摘要过滤，未新增全文索引，性能仍需实测。
- 恢复前重新核对工作区、agent、会话和关闭代次；已由另一窗口打开同一代次时复用原生聚焦操作。沿用宿主标签提交点，界面不会因单击自行删除记录。删除会话时同一条宿主记录随之移除。
- **为何使用 TypeScript 而非独立 Rust 工具：** 扩展点是 Orca 自身的 TypeScript 写事务、IPC 和 React 组件。另起进程既拿不到可靠的关闭意图，也不能参与原有提交；这里没有新增独立 CLI、守护进程或聊天解析器。Node 准备脚本仅负责低频校验和 Git 应用。
