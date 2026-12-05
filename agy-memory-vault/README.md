# agy-memory-vault

原生 Rust 实现的 `ecc.memory.v1` 跨 Agent 共享记忆库 CLI 与本地 stdio MCP Server（零 Node 运行时依赖，直接与 ECC / Claude Code / Codex / Cursor 共享 `.ecc/memory/` 目录）。

## 构建与安装（合并后回主仓执行）

```bash
make install-memory-vault
ln -sfn "$(pwd)/agy-memory-vault" "$HOME/.gemini/config/skills/agy-memory-vault"
```

详细用法见 [SKILL.md](SKILL.md)。
