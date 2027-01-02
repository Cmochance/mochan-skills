//! Deterministic, zero-I/O workflow stage title resolver (`<Bot/主会话> · <具体流程名>`).

use crate::relay_redact::sanitize_single_line;
use crate::relay_summary::extract_phase_round;

const BRANCH_PREFIXES: &[&str] = &[
    "feat/",
    "fix/",
    "bugfix/",
    "hotfix/",
    "chore/",
    "refactor/",
    "docs/",
];

#[derive(Debug, Clone)]
pub struct StageNodeInput<'a> {
    pub node_id: &'a str,
    pub kind: &'a str,
    pub role: &'a str,
    pub subject: &'a str,
    pub reason: Option<&'a str>,
}

/// Strips whitespace-delimited branch suffix tokens (e.g. `feat/...`, `fix/...`) so branch
/// naming never interferes with phase/round classification or custom role titles.
pub fn strip_branch_tokens(subject: &str) -> String {
    subject
        .split_whitespace()
        .filter(|tok| {
            let trimmed = tok
                .trim_matches(|c: char| {
                    matches!(
                        c,
                        '(' | ')' | '（' | '）' | '[' | ']' | '`' | ',' | ';' | '"' | '\''
                    )
                })
                .to_ascii_lowercase();
            !BRANCH_PREFIXES.iter().any(|pfx| trimmed.starts_with(pfx))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn clean_custom_subject(subject: &str) -> String {
    let mut s = strip_branch_tokens(subject);
    loop {
        let trimmed = s.trim();
        let next = if let Some(rest) = trimmed
            .strip_prefix("Re:")
            .or_else(|| trimmed.strip_prefix("RE:"))
            .or_else(|| trimmed.strip_prefix("re:"))
        {
            rest.trim()
        } else if trimmed.starts_with('[')
            && let Some(end) = trimmed.find(']')
            && end > 1
            && trimmed[1..end].contains('-')
        {
            trimmed[end + 1..].trim()
        } else {
            break;
        };
        s = next.to_string();
    }
    sanitize_single_line(&s, 36)
}

pub fn resolve_workflow_stage_titles(inputs: &[StageNodeInput<'_>]) -> Vec<String> {
    let mut arch_count = 0u32;
    let mut plan_verify_count = 0u32;
    let mut dev_count = 0u32;
    let mut review_count = 0u32;
    let mut shipper_count = 0u32;
    let mut saw_dev = false;
    let mut last_bot_phase: Option<(&'static str, u32)> = None;
    let mut saw_pending_acceptance = false;

    let mut titles = Vec::with_capacity(inputs.len());
    for input in inputs {
        if input.kind == "main_session" {
            let title = match input.node_id {
                "main:kickoff" => "主会话 · 需求讨论与立项".to_string(),
                "main:post_research" => "主会话 · 方向对齐与路线拍板".to_string(),
                "main:post_review" => "主会话 · 审查通过待派发版".to_string(),
                _ => match input.reason.unwrap_or("other") {
                    "plan_finalized" => "主会话 · 方案确认与派发编码".to_string(),
                    "r2_cap_reached" => "主会话 · 达审查上限兜底收口".to_string(),
                    "pr_ready_for_merge" => "主会话 · 确认合并 PR".to_string(),
                    "installed_pending_acceptance" => {
                        saw_pending_acceptance = true;
                        "主会话 · 线上真机验收".to_string()
                    }
                    "blocked" => "主会话 · 阻塞排查与恢复".to_string(),
                    _ => "主会话 · 人工拍板与确认".to_string(),
                },
            };
            titles.push(title);
            continue;
        }

        let subj_no_branch = strip_branch_tokens(input.subject);
        let phase_round = extract_phase_round(&subj_no_branch);

        let title = match input.role {
            "architect" => {
                arch_count += 1;
                if arch_count == 1 {
                    "architect · 前置技术调研".to_string()
                } else {
                    "architect · 补充技术调研".to_string()
                }
            }
            "plan-verifier" => {
                let is_fix = !matches!(phase_round, Some(("plan", _)))
                    && (matches!(phase_round, Some(("fix", _)))
                        || saw_dev
                        || subj_no_branch.contains("返修")
                        || subj_no_branch.contains("修复审校"));
                if is_fix {
                    last_bot_phase = Some(("fix", 1));
                    "plan-verifier · 返修方案审校".to_string()
                } else {
                    plan_verify_count += 1;
                    let r = match phase_round {
                        Some(("plan", n)) => n,
                        _ => plan_verify_count,
                    };
                    last_bot_phase = Some(("plan", r));
                    match r {
                        1 => "plan-verifier · 初版方案审校".to_string(),
                        2 => "plan-verifier · 修改后二轮方案审校".to_string(),
                        _ => format!("plan-verifier · 第 {r} 轮方案审校"),
                    }
                }
            }
            "alyse" => {
                if matches!(phase_round, Some(("fix", _)))
                    || matches!(last_bot_phase, Some(("fix", _)))
                {
                    "alyse · 返修方案核实定稿".to_string()
                } else if matches!(phase_round, Some(("review", _)))
                    || matches!(last_bot_phase, Some(("review", _)))
                    || saw_dev
                {
                    let r = match phase_round {
                        Some(("review", n)) => n,
                        _ => match last_bot_phase {
                            Some(("review", n)) => n,
                            _ => review_count.max(1),
                        },
                    };
                    match r {
                        1 => "alyse · 首轮审查三方核验".to_string(),
                        2 => "alyse · 二轮复审终核收口".to_string(),
                        _ => format!("alyse · 第 {r} 轮复审收口"),
                    }
                } else {
                    let r = match phase_round {
                        Some(("plan", n)) => n,
                        _ => match last_bot_phase {
                            Some(("plan", n)) => n,
                            _ => 1,
                        },
                    };
                    if r == 1 && input.reason == Some("plan_finalized") {
                        "alyse · 首轮审校核实定稿".to_string()
                    } else if r == 1 {
                        "alyse · 首轮审校核实与修补".to_string()
                    } else if r == 2 {
                        "alyse · 二轮审校核实定稿".to_string()
                    } else {
                        format!("alyse · 第 {r} 轮审校核实")
                    }
                }
            }
            "developer" | "mochan-atlas-developer" => {
                saw_dev = true;
                dev_count += 1;
                last_bot_phase = None;
                let r = match phase_round {
                    Some(("dev", n)) => n.max(dev_count),
                    _ => dev_count,
                };
                match r {
                    1 => format!("{} · 初版编码实现", input.role),
                    2 => format!("{} · 审查问题返修", input.role),
                    _ => format!("{} · 第 {r} 轮问题返修", input.role),
                }
            }
            "reviewer" => {
                review_count += 1;
                let r = match phase_round {
                    Some(("review", n)) => n,
                    _ => review_count,
                };
                last_bot_phase = Some(("review", r));
                match r {
                    1 => "reviewer · 初版代码审查".to_string(),
                    2 => "reviewer · 修改后二轮审查".to_string(),
                    _ => format!("reviewer · 第 {r} 轮代码审查"),
                }
            }
            "shipper" => {
                if input.kind == "single_bot" {
                    "shipper · 发版合并与归档收尾".to_string()
                } else {
                    shipper_count += 1;
                    if input.reason == Some("pr_ready_for_merge")
                        || (shipper_count == 1
                            && !subj_no_branch.contains("合并")
                            && !subj_no_branch.contains("归档"))
                    {
                        "shipper · 推送分支与 CI 体检".to_string()
                    } else if input.reason == Some("installed_pending_acceptance")
                        || (subj_no_branch.contains("重装")
                            && !subj_no_branch.contains("验收通过")
                            && !subj_no_branch.contains("7.4"))
                    {
                        saw_pending_acceptance = true;
                        "shipper · 合并代码与本机重装".to_string()
                    } else if saw_pending_acceptance
                        || subj_no_branch.contains("验收通过")
                        || subj_no_branch.contains("7.4")
                    {
                        "shipper · 环境清理与工单归档".to_string()
                    } else {
                        "shipper · 合并清理与工单归档".to_string()
                    }
                }
            }
            "curator" => "curator · 跨仓与专职规则同步".to_string(),
            other => {
                let cleaned = clean_custom_subject(input.subject);
                if cleaned.is_empty() {
                    format!("{other} · 专项任务执行")
                } else {
                    format!("{other} · {cleaned}")
                }
            }
        };
        titles.push(title);
    }
    titles
}
