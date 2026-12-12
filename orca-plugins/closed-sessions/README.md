# 项目会话历史 · Project session history

这是 Orca Desktop 1.4.305 及以上版本的独立本地插件。它在「项目会话历史」面板中汇总当前本机 Git 项目各工作树的 Agent 会话。选中会话后，Orca 会在原工作树的终端中继续，或复用已经运行该会话的终端。**不会切换焦点、改写客户端或恢复原生聊天标签页。**

## 安装与使用

安装根是 [`plugin/`](plugin/)，不是父目录。插件 ID 为 `mochan-session-history`，本地标识为 `local.mochan-session-history`。不随 npm 包分发，不需要 npm 安装、Rust 编译、Orca 源码或客户端重打包。Orca 自己编译组件面板并载入 Node worker。

先在仓库根目录检查文件和权限：

```sh
P=./orca-plugins/closed-sessions/plugin
orca plugin validate "$P" --json
orca plugin inspect "$P" --json
```

仅在代码合并、确认来源与指纹后，从正式检出目录执行 `orca plugin install "$P"`，按 Orca 提示审核并批准。不要从开发 worktree 安装。可在 Orca 的插件管理界面停用或移除插件。

1. 在 Orca 中选择本机 Git 工作树，打开「项目会话历史」面板。默认列出所有可核实的会话，包括正在运行的会话。
2. 输入标题、Agent、工作树或分支的一部分；支持全半角归一化、忽略大小写的字面匹配。搜索先过滤已载入的记录，再按最近更新时间倒序分页，每页 50 条。时间为 0 或不可用时显示未知。
3. 可切换「仅显示未检测到运行终端的会话」。这不代表用户主动关闭过会话。没有足够数据推断模型、关联 issue 或最后对话时间。
4. 单击会话，或用 Tab 选中后按 Enter。搜索框的 Enter 只提交查询。若提示「已复用」，请在所属工作树查看已有终端。恢复超时请先检查终端，再手动刷新，插件不会自动重试启动。

## 数据范围与权限

- 仅声明 `workspace:read`、`history:read`、`agent:launch`。后者允许在工作树启动 Agent。执行方式是 `trusted-worker`，它能以你的本机用户身份执行代码，**不是权限沙箱**。请只批准已审核的副本。本插件不读写会话文件、不发网络请求、不执行 shell、不持久化搜索或标题，也不记录宿主的错误原文。
- [worker](plugin/src/worker.mjs) 按 `workspace.readContext` 的原始 ID 唯一匹配 `workspace.list`，再以本机 host 和 projectId 核对 `project.list`。无上下文、隐藏项目、文件夹、SSH、runtime、身份含混或缺失时不做全局回退。项目和工作区列表各最多 500 条，截断可能导致当前项目无法确认。
- 仅使用公开的 `agent.listSessions` 清单，不读取正文。标题可能含首条消息片段，请注意截屏隐私。当前工作树优先；每次最多处理 8 棵树，两棵并行，每棵只取最新 200 条，无游标。点「继续载入」才能扩大搜索范围。截断、读取失败、不支持的 Agent、无法验证归属或达到 10,000 条快照上限时提示部分结果。宿主可能缓存约 30 秒，刷新不保证立即更新。
- [面板](plugin/src/panel.tsx) 只接收显示摘要和短期随机键。快照与面板、刷新代次绑定，在内存中保留 2 分钟。切换工作区会清空查询并废弃旧结果；同一工作区内的终端更新不会触发反复重扫。恢复前重新核实工作区、项目和会话归属，然后调用 `agent.resume`。不会调用终端聚焦或工作区写入接口。

## 开发验证

从仓库根目录执行以下命令。需要 Orca CLI、Node.js 和 TypeScript。生成的 SDK 类型位于插件内已忽略的 `.orca/`。测试只使用合成数据，不安装插件、不读取真实会话、不启动 Agent。

```sh
P=./orca-plugins/closed-sessions/plugin
orca plugin types "$P" --json
tsc -p "$P" --noEmit
node --test orca-plugins/closed-sessions/history.test.mjs
orca plugin validate "$P" --json
orca plugin inspect "$P" --json
orca plugin test "$P" --json
orca plugin check "$P" --json
```

`check` 应实际渲染 `history` 组件面板的 `unavailable`、`blank`、`loaded` 三种场景；仅有命令成功且渲染数为零不是通过。插件测试通过 Orca 测试宿主串联面板和 worker，不等于已在真实工作区完成端到端验证。

### 安装后的手动验收

使用无敏感数据的临时 Git 项目及两个工作树，另建一个无关项目。确认只展示本项目、可跨树搜索、切项目后旧结果消失；分别检查未运行和已运行的会话会在原工作树新开或复用终端，快速重复选择不重复启动。检查撤销权限、无项目和刷新后旧行失效等状态。卸载时确认面板消失且会话不受影响。

参见 [NOTICE](NOTICE) 和 [插件目录约定](../README.md)。
