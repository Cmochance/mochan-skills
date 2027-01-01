//! Mounted Tasks directory file-hook prompt builder (zero raw `git diff` commands, literal
//! snapshot/report paths, `<scheme>://...` URL escaping, and `.tmp -> mv` delivery contract).

use std::path::Path;

use crate::orca_snapshot::{REVIEW_JSON_END, REVIEW_JSON_START};
use crate::project_thread::format_turn_marker;
use crate::router::ReviewTier;

pub const REVIEW_EOF_MARKER: &str = "<!-- REVIEW_EOF -->";

#[derive(Debug, Clone)]
pub struct MountedPromptInput<'a> {
    pub project: &'a str,
    pub task: &'a str,
    pub round: &'a str,
    pub tier: ReviewTier,
    pub selected_lenses: &'a [String],
    pub turn_token: &'a str,
    pub repo_canon: &'a Path,
    pub snapshot_path: &'a Path,
    pub report_tmp_path: &'a Path,
    pub report_final_path: &'a Path,
    pub snapshot_truncated: bool,
    pub skill_handle: &'a str,
}

/// Build the mounted Tasks prompt referencing only literal snapshot/output paths (zero raw
/// `git diff` shell instructions) and enforcing strict `.tmp` -> atomic `mv` report delivery.
pub fn build_mounted_file_hook_prompt(input: &MountedPromptInput<'_>) -> String {
    let thread_tag = format!("[Review:{}:{}]", input.project, input.task);
    let turn_marker = format_turn_marker(input.task, input.round);
    let handle = input.skill_handle.trim();
    let header = if handle.is_empty() {
        format!("{thread_tag} {turn_marker}")
    } else {
        format!("{thread_tag} {turn_marker} {handle}")
    };
    let lenses = if input.selected_lenses.is_empty() {
        "correctness-linescan".to_string()
    } else {
        input.selected_lenses.join(", ")
    };

    let trunc_notice = if input.snapshot_truncated {
        "注意：快照元数据标注 `Snapshot Truncated: true`，表示本次快照存在截断或跳过路径；严禁在报告中宣称已全量覆盖所有 diff 或仓库文件，仅对实际审阅到的变更下结论。\n"
    } else {
        ""
    };

    let round_scope = if input.round.trim().eq_ignore_ascii_case("R1") {
        format!(
            "请以本地脱敏只读快照 `{}` 为本次审查基准（定档 `{}`，命中维度：{}），对照已挂载仓库 `{}` 中直接相关的源码调用链执行 R1 深度代码审查。",
            input.snapshot_path.display(),
            input.tier.as_str(),
            lenses,
            input.repo_canon.display(),
        )
    } else {
        let r1_anchor = format!("{thread_tag} {}", format_turn_marker(input.task, "R1"));
        format!(
            "本会话为项目级共享 Tasks 线程。请仅回溯带有 `{r1_anchor}` 标记的前序轮次，并以本地脱敏只读快照 `{}` 为基准（对照已挂载仓库 `{}` 的直接调用链）执行 `{}` 增量复审：仅核验 `{r1_anchor}` 的阻断项是否关闭及本轮改动是否引入新的 `BLOCKER`/`HIGH` 回归，严禁混入其他工单问题或对未改旧代码发散。",
            input.snapshot_path.display(),
            input.repo_canon.display(),
            input.round,
        )
    };

    format!(
        "{header}\n\
         {round_scope}\n\
         {trunc_notice}\
         安全与输出硬约束：\n\
         1. 必须先读取 `{snapshot}` 作为审查基准，禁止在仓库内执行原始 diff 命令；检索调用链仅允许使用内置只读文件与搜索工具，禁止执行 python3、node、shell 或内联脚本命令；追溯调用链时严禁读取 `.env`、`config.local.*`、`passphrase.local.*`、`mcp_config.local.*`、`*.pem`、`*.key`、凭证/密钥文件或 `.git` 内部文件。\n\
         2. 为避免触发设备通道 `POLICY_DECISION_DENY`，报告正文与 JSON 字符串内严禁出现明文 `http` / `https` / `file` 协议链接字面量，凡引用 URL 一律改写为 `<scheme>://...` 占位格式。\n\
         3. 每条缺陷须提供精确 `file:line`、`severity`（BLOCKER/HIGH/MEDIUM/LOW）、`lens`、具体触发输入→错误行为及最小代码级修复建议。\n\
         4. 最终报告必须严格按以下文件交接契约写入本地磁盘：必须直接调用内置文件写入工具（`write_to_file`）将完整报告原文一次性直写至 `{tmp}`，严禁通过 `python3`、`node`、`bash`、`sh` 或 heredoc（`<<`）等任何脚本命令拼接、暂存或自检报告（格式校验由本地收割器自动完成）；确认写入完毕后，执行整轮唯一允许的单条终端命令原子重命名（`mv`）移至 `{final_path}`：\n\
            - 首行（第一个非空行）必须独占且精确等于：`<!-- {token} -->`\n\
            - 正文之后必须以独立行输出 `{json_start}` 与 `{json_end}`，中间包裹合法 JSON 对象（必须包含 `\"decision\"` 字段，取值为 `PASS` / `PASS_WITH_PLAUSIBLE` / `REQUEST_CHANGES` / `ESCALATE_NEEDS_HUMAN` / `BLOCK`；字符串内双引号与反斜杠须合法转义）。\n\
            - 末行（最后一个非空行）必须独占且精确等于：`{eof}`\n\
         5. 完成原子 `mv` 至 `{final_path}` 后，在聊天回复中仅回复一行简短确认（例如 `Done`）。",
        snapshot = input.snapshot_path.display(),
        tmp = input.report_tmp_path.display(),
        final_path = input.report_final_path.display(),
        token = input.turn_token,
        json_start = REVIEW_JSON_START,
        json_end = REVIEW_JSON_END,
        eof = REVIEW_EOF_MARKER,
    )
}
