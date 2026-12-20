# agy-guardrails

面向 **Antigravity CLI（`agy`）** 的超轻量原生 Rust `PreToolUse` 安全护栏插件（`plugin.json` + 根 `hooks.json` + `rules/AGENTS.md` + `bin/agy-guardrails`），与 `agy-worktree` 职责正交（方案 3A）：

1. **Linter / Formatter 配置防篡改（`config-protection`）**：阻止修改既有 ESLint / Oxlint / Oxfmt / Prettier / Biome / Ruff / Clippy / Rustfmt / Stylelint / Markdownlint 配置及忽略文件（支持 monorepo `*.config.<qual>.<ext>`、大小写不敏感、大写 `Edits`/`ReplacementChunks` 批量子路径与悬空符号链接 fail-closed；放行首次新建与 `vite.config`/`tsconfig`/`Cargo.toml` 等常规工程配置）。
2. **前端原生 `<select>` 棘轮门禁（`ui-guard`）**：拦截在 `.html/.jsx/.tsx/.vue/.svelte/.astro/.js/.ts` 生产文件中新增原生 HTML `<select>` 或 `.createElement('select')`（优先全文件上下文模拟，放行自定义 `<Select>`、纯文案提及、测试夹具与既有 `<select>` 属性微调）。
3. **提交前暂存区凭据与 `debugger` 门禁（`commit-secrets`）**：仅在 `run_command` 执行 `git commit` 时扫描暂存区新增行（日常命令零子进程开销），阻断硬编码 API Key / PAT / AWS Key / 私钥头及生产代码 `debugger`（保留窄占位符白名单避免误报）。
4. **提交 AI 署名拦截门禁（`commit-attribution`）**：拦截 `git commit` 消息、Heredoc、`-F` 消息文件、`--trailer` 与生效作者/提交者身份（含 `-c`/`--config-env` 与 `git var`）中的 AI `Co-Authored-By` / `Generated with` / AI 邮箱署名，与本机全局 Git 钩子及 GitHub Actions CI 共享纯 ASCII POSIX ERE 契约。

## 显式单次豁免环境变量

- `AGY_GUARDRAILS_DISABLED=1`：全局临时关闭本插件检查
- `AGY_ALLOW_CONFIG_EDIT=1`：单次放行修改既有 linter/formatter 配置
- `AGY_ALLOW_NATIVE_SELECT=1`：单次放行前端原生 `<select>` 棘轮门禁
- `AGY_ALLOW_COMMIT_SECRETS=1`：单次放行暂存区密钥/debugger 门禁
- `AGY_ALLOW_AI_ATTRIBUTION=1`：单次放行 `git commit` AI 署名门禁

## 构建与安装（主目录执行）

```bash
make install-guardrails
agy plugin validate "$(pwd)/agy-guardrails" --strict
agy plugin install "$(pwd)/agy-guardrails"
```
