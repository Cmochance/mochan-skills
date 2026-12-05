---
name: security-review
description: 日常编码防御性安全检查清单（密钥管理、输入校验、SQL/命令注入、认证鉴权与 RLS、XSS/CSRF/SSRF、路径穿越与符号链接、依赖供应链与错误脱敏）。用于开发鉴权、API、文件读写、外部输入解析、数据库查询或提交 PR 前的自查。
---

# Security Review — 日常开发防御性安全检查清单

面向日常功能开发与代码审查的轻量防御检查清单（与专注逆向/红队的 `reverse-engineering` 互补）。改动涉及鉴权、外部输入、Shell/文件操作、数据库或依赖变更时逐项核对，高风险改动叠加 `adaptive-review` 的只读 `security-reviewer` 子代理复核。

## 1. 密钥与凭证管理（零硬编码）

- 禁止在源码、测试夹具（真实格式）、配置文件或日志中硬编码 API Key、Token、私钥、数据库密码。
- 敏感配置一律通过环境变量、系统钥匙串或本地 gitignored 文件（如 `config.local.*`）注入，启动时校验必填项缺失即 fail-closed。
- 提交前确认 `agy-guardrails` 暂存区扫描与 `ar-route` 零硬编码密钥告警；日志与报错信息脱敏 `Authorization` / `Cookie` / `api_key`。

## 2. 输入校验与注入防护

- **边界白名单校验**：所有外部输入（HTTP body/query、CLI 参数、JSON stdin、Webhook、Markdown frontmatter）先做类型、长度、字符集与范围校验，拒绝控制字符与 BiDi 伪装字符。
- **SQL / NoSQL**：100% 参数化查询 / 预编译语句，禁止字符串拼接 SQL 或直接透传原始查询对象。
- **命令执行**：优先调用标准库 API 替代 Shell；确需子进程时使用参数数组（`Command::new` / `execFile` / `subprocess.run([...])`），禁止将不可信输入拼入 `sh -c` / `eval`。

## 3. 认证、授权与多租户隔离

- **每个受保护入口都校验鉴权与归属**：不仅验证“已登录（AuthN）”，更要验证“有权访问该资源 ID（AuthZ / 防 IDOR）”。
- **数据库 RLS / 租户过滤**：多租户表启用 Row Level Security 或强制查询带 `tenant_id` / `user_id` 约束，服务端永不信任客户端传入的 `role` / `is_admin` / `user_id`。
- **Cookie & Token**：Session Cookie 设 `HttpOnly; Secure; SameSite=Lax/Strict`；JWT 显式固定允许算法并校验 `exp`/`iss`/`aud`。

## 4. Web / 网络边界（XSS / CSRF / SSRF）

- **XSS**：模板/框架默认转义输出；禁止把未净化富文本塞进 `dangerouslySetInnerHTML` / `innerHTML`；配置合理 `CSP`。
- **CSRF**：状态变更请求校验 CSRF Token 或 `Origin`/`Referer` + `SameSite`。
- **SSRF**：凡由用户输入驱动的服务端 URL 抓取，仅允许 `https://`（或白名单协议），解析 DNS 后拦截内网/回环/链路本地/云元数据网段（`127.0.0.0/8`、`10.0.0.0/8`、`169.254.169.254`、`::1` 等），并禁止盲跟重定向。

## 5. 文件系统与路径安全

- **路径 Containment**：用户可控路径先规范化并解析最近存在祖先的 `realpath`，校验位于受信根目录之内，拒绝 `../` 穿越。
- **防符号链接与 TOCTOU**：敏感读写使用 `O_NOFOLLOW` + `lstat`/`fstat` inode 校验；原子写使用 `O_CREAT | O_EXCL`（`0600`）临时文件 + `fsync` + `rename`/`hard_link`。
- **体积上限**：所有文件、stdin、网络响应与 JSON 载荷均设显式字节上限。

## 6. 依赖供应链与错误处理

- 新增依赖检查维护活跃度、许可证与传递依赖规模；锁文件（`Cargo.lock` / `package-lock.json` / `uv.lock`）随仓库锁定版本。
- 生产环境对外错误响应仅返回通用错误码与安全提示，不泄露堆栈、内部路径或 SQL 语句；内部结构化日志留存排障上下文。
- 定期运行仓库 `make audit-supply-chain` 与 `make audit-agentshield` 核验依赖与本地 Agent 配置。
