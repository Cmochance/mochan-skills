# agy-worktree — Git Worktree 隔离硬红线

适用于已执行 `agy-wt enter` 或列入 `strict_main_repos` 的仓库；若项目根 `AGENTS.md` 有更具体约定，以其为准。

- **主目录只停默认主分支**：禁止在主目录建分支、改跟踪文件、新建源码文件或 commit；主目录只做读规则、`git pull --ff-only`、合并后全局安装与存放本地未跟踪文件。
- **用 `agy-wt` 进出 Worktree**：开工执行 `agy-wt enter <分支名>`（禁 `cp` 拷贝仓库），暂离执行 `agy-wt exit`，合并后收尾执行 `agy-wt close`（完整 6 步 SOP 见 `/agy-worktree` Skill）。
- **保持主目录为会话 `cwd`**：读写一律传 worktree 绝对路径，`git` / 构建 / 测试以 worktree 为执行目录（如 `git -C <wt_path>`、`make -C <wt_path>`）。
- **走项目构建封装、禁在 Worktree 内 `install`**：调用 `Makefile` / 封装脚本以复用共享缓存与并发锁；手测直接跑 worktree 产物，单实例桌面应用启动前先退出旧实例。
- **本地文件与忽略隔离**：未入库文件留在主目录按绝对路径读取；仅本机生效的忽略规则写主目录 `.git/info/exclude`，需入库的才在 worktree 改 `.gitignore`。
- **合并确认与清理边界**：合并 PR 必须先获用户当条明确确认，合并后立即加载 `/agy-worktree` Skill 走 `agy-wt close`（每次仅清刚合并的 PR）；严禁删除主目录共享构建缓存、全局软链目标或用户数据目录。
