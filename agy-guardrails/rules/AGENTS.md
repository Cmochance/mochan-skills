# agy-guardrails — 通用代码质量与密钥防泄漏护栏

- **禁止弱化 Linter / Formatter 配置**：修源码使检查通过，不修改既有 `.eslintrc*`、`eslint.config.*`、`.oxlintrc*`、`oxlintrc.json*`、`oxlint.config.*`、`.oxfmtrc*`、`oxfmt.config.*`、`.prettierrc*`、`biome.json*`、`ruff.toml`、`clippy.toml`、`rustfmt.toml` 或 `.*ignore` 来绕过告警（首次新建允许；用户明确要求改配置时用 `AGY_ALLOW_CONFIG_EDIT=1` 单次豁免）。
- **禁止前端新增原生 `<select>`**：Web / 桌面端 / 插件前端统一使用自定义无障碍 `combobox`/`listbox` Portal，禁止新增原生 HTML `<select>` 或 `.createElement('select')`（仅用户明确批准例外时用 `AGY_ALLOW_NATIVE_SELECT=1` 单次豁免）。
- **禁止提交硬编码密钥或 `debugger`**：`git commit` 前护栏自动扫描暂存区新增内容，拦截 API Key / PAT / AWS Key / 私钥块与生产代码 `debugger`（仅明确误报时可用 `AGY_ALLOW_COMMIT_SECRETS=1` 单次豁免）。
- **禁止提交携带 AI 署名**：`git commit` 严禁包含 AI `Co-Authored-By`、`Generated with` 或 AI 作者/提交者身份（仅用户明确批准例外时用 `AGY_ALLOW_AI_ATTRIBUTION=1` 单次豁免）。
