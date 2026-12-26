//! Quote-aware external async handoff detection and clause-level trailing self-action analysis.

use std::sync::LazyLock;

use regex::Regex;

use crate::detector;

#[path = "async_bookkeeping.rs"]
mod async_bookkeeping;
#[path = "async_heredoc.rs"]
mod async_heredoc;
#[path = "async_shell.rs"]
mod async_shell;

#[cfg(test)]
pub(crate) use self::async_bookkeeping::is_verified_orca_async_send_segment;
pub(crate) use self::async_bookkeeping::turn_has_active_external_handoff;
#[cfg(test)]
pub(crate) use self::async_shell::{
    MAX_CMD_SUBST_DEPTH, is_blackhole_redir_target_for_os, split_shell_segments,
};

/// A single trimmed clause alongside the separator character that immediately preceded it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClauseSlice<'a> {
    pub text: &'a str,
    pub prev_sep: Option<char>,
}

pub(crate) static DECLARATIVE_HUMAN_WAIT_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:请(?:你|您|主人)?(?:先)?(?:拍板|裁决|定夺|批示)|请(?:你|您|主人)(?:先)?(?:确认|决定)|(?:请[^，,。！？!?；;\n]{0,20}(?:后|完|好|毕)?(?:再)?|[^，,。！？!?；;\n]{0,20}(?:后|完|好|毕)(?:请|再)?)(?:(?:回复|告诉|通知|知会|告知)(?:我(?:一声|一下|一句)?|(?:一声|一下|一句))|(?:跟我)?说(?:一声|一下|一句))|(?:如果|若|要是|如)(?:你|您|主人|用户)?(?:那边)?(?:确认|同意|批准|拍板|觉得(?:合适|可行|可以|没问题)|认为(?:合适|可行)|没(?:有)?问题|无异议|认可)|(?:你看|您看)[^。！？!?\n]{0,36}(?:是否|合适|可行|可以|行吗|好吗)[^。！？!?\n]{0,12}[?？]|(?:确认|同意|批准|拍板)前(?:我|暂|先)?不(?:动|改|执行|合并|推进)|(?:确认|同意|批准|拍板)后(?:我)?再(?:动|改|继续|推进|执行|合并)|(?:待|等)\s*(?:你|您|主人)(?:先)?(?:确认|拍板|决定|裁决|定夺|评估|回复|指示|同意|批准)|供(?:你|您|主人)(?:评估|拍板|选择|确认|裁决|定夺)|敲定(?:细节|方向|方案)?后(?:我)?再|\bawaiting your (?:confirmation|approval|input|decision)\b|\bbefore i proceed\b)",
    )
    .ok()
});

pub(crate) static EXTERNAL_ASYNC_WAIT_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:(?:正在|继续|静候|先|暂)?等待[^，,。！？!?；;\n]{0,48}(?:(?:bot:[A-Za-z0-9_-]+|architect|plan-verifier|developer|reviewer|shipper|curator|ops|子代理|专职\s*bot|协作\s*bot|(?:发起)?主会话|父会话|上游会话|后台(?:会话|任务|实验|构建)|远端\s*ci|远端检查|(?:helium|hydrogen|neon|carbon)[^，,。！？!?；;\n]{0,20}(?:会话|盲测|归档))[^，,。！？!?；;\n]{0,24}(?:回传|返回|回报|回执|回复|交回|唤醒|完成|收尾|归档|结果|报告|结论)?|(?:回传|回执|唤醒|回复后继续|审校意见|审校结论|审查结果|审查报告|复审结果|复审结论|调研报告|远端检查))|(?:待|等)\s*(?:其|它|对方|后台|远端|子代理|(?:发起)?主会话|父会话|上游会话|[A-Za-z0-9_:-]*bot[A-Za-z0-9_:-]*|architect|plan-verifier|developer|reviewer|shipper|curator|ops|审校|审查|复审|调研|编码|合并|核对|远端检查|回传)[^，,。！？!?；;\n]{0,36}(?:回传|返回|回报|回执|回复|交回|唤醒|完成|通过|全绿|审校回传|审查回传)|(?:收到|拿到|等拿到)[^，,。！？!?；;\n]{0,28}(?:回传|回报|回执|交回|审校意见|审校结论|审查结果|审查报告|复审结论|调研报告|编码报告)后(?:我|再|立即|即)|(?:审校|审查|复审|调研|编码|合并|核对|远端检查)(?:意见|结果|报告|结论)?(?:回来|返回|回传|完成|通过|全绿)后(?:我|再|立即|即)|\b(?:waiting for|awaiting)\b[^,.!?;\n]{0,56}\b(?:bot(?::[A-Za-z0-9_-]+)?|subagent|worker|architect|plan-verifier|developer|reviewer|shipper|curator|ops|callback|wakeup|handoff)\b|\b(?:once|after|when)\b[^,.!?;\n]{1,56}\b(?:bot(?::[A-Za-z0-9_-]+)?|subagent|worker|architect|plan-verifier|developer|reviewer|shipper|curator|ops)\b[^,.!?;\n]{0,24}\b(?:returns?|repl(?:y|ies)|responds?|completes?|finish(?:es)?)\b)",
    )
    .ok()
});

pub(crate) static SELF_PRECONDITION_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:(?:待|等|如果|若|要是|如)\s*(?:我|我们|自己|咱|本地|单测)|(?:^|[，,；;。:：—\s])(?:我|我们|自己)(?:先)?(?:确认|检查|排查|验证|测试|修改|读取|跑完|完成|处理|评估|核实|核对)[^，,。！？!?；;\n]{0,24}后|\b(?:once|after|when|if)\s+(?:i|we|my|our|local\s+tests?)\b)",
    )
    .ok()
});

pub(crate) static LIST_FIRST_PERSON_WE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)\bwe(?:'ll|\s+will|\s+are\s+going\s+to|'re\s+going\s+to)\b").ok()
});

pub(crate) static CONDITIONAL_CALLBACK_CLAUSE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:现已[^，,。！？!?；;\n]{1,36}，)?(?:(?:待|等)\s*(?:你|您|主人|用户|其|它|他|她|对方|后台|远端|子代理|(?:发起)?主会话|父会话|上游会话|专职\s*bot|协作\s*bot|[A-Za-z0-9_:-]*bot[A-Za-z0-9_:-]*|\b(?:architect|plan-verifier|developer|reviewer|shipper|curator|ops)\b|审校|审查|复审|调研|编码|合并|核对|远端检查|检查|回传|回报|回执|回复|交回|确认|同意|批准|拍板|定夺|裁决|批示|决定|选定|敲定)[^，,。！？!?；;\n]{0,36}后|(?:收到|拿到|等拿到)[^，,。！？!?；;\n]{0,32}(?:回传|回报|回执|回复|交回|意见|结果|报告|结论|确认|批准|拍板|批示|指示|通知)[^，,。！？!?；;\n]{0,8}后|(?:审校|审查|复审|调研|编码|合并|核对|远端检查|检查|远端\s*CI|\bCI\b)(?:意见|结果|报告|结论)?(?:回来|返回|回传|完成|出来|出炉|通过|全绿)后|(?:如果|若|要是|如)(?:你|您|主人|用户)?(?:那边)?(?:确认|同意|批准|拍板|觉得(?:合适|可行|可以|没问题)|认为(?:合适|可行)|没(?:有)?问题|无异议|认可)|(?:你|您|主人|用户)[^，,。！？!?；;\n]{0,16}(?:确认|同意|批准|拍板|定夺|裁决|批示|决定|选定|敲定[^，,。！？!?；;\n]{0,12})后|(?:确认|同意|批准|拍板|定夺|裁决|批示|选定|敲定[^，,。！？!?；;\n]{0,12})后|(?:请[^，,。！？!?；;\n]{0,20}(?:后|完|好|毕)?(?:再)?|[^，,。！？!?；;\n]{1,28}(?:后|完|好|毕)(?:请|再)?)(?:(?:回复|告诉|通知|知会|告知)(?:我(?:一声|一下|一句)?|(?:一声|一下|一句))|(?:跟我)?说(?:一声|一下|一句))后?|\b(?:once|after|when)\b[^,.!?;\n]{1,56}\b(?:bot(?::[A-Za-z0-9_-]+)?|subagent|worker|architect|plan-verifier|developer|reviewer|shipper|curator|ops|it|they)\b[^,.!?;\n]{0,24}\b(?:returns?|repl(?:y|ies)|responds?|completes?|finish(?:es)?)\b|\b(?:once|after|when)\s+(?:the\s+)?(?:review|verification|audit|research|handoff|callback)\s+(?:is\s+)?(?:complete[ds]?|finish(?:ed|es)?|back|done|ready)\b|\b(?:once|after|when|if)\s+(?:you(?:'ve|\s+have)?|the\s+(?:user|owner))\s+(?:[a-z]+\s+){0,3}(?:confirm(?:ed|s)?|approv(?:e|ed|es)|decid(?:e|ed|es)|choose|chosen|select(?:ed|s)?|repl(?:y|ied)|respond(?:ed)?|let\s+me\s+know)\b|\b(?:once|after|when|if)\s+(?:(?:it|that|this|the\s+[a-z0-9_-]+)\s+is\s+)?(?:confirmed|approved|decided|selected|agreed)\b)",
    )
    .ok()
});

pub(crate) static TRAILING_CALLBACK_CONDITION_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:(?:(?:待|等)\s*(?:你|您|主人|用户|其|它|他|她|对方|后台|远端|子代理|(?:发起)?主会话|父会话|上游会话|专职\s*bot|协作\s*bot|[A-Za-z0-9_:-]*bot[A-Za-z0-9_:-]*|\b(?:architect|plan-verifier|developer|reviewer|shipper|curator|ops)\b|审校|审查|复审|调研|编码|合并|核对|远端检查|检查|回传|回报|回执|回复|交回|确认|同意|批准|拍板|定夺|裁决|批示|决定|选定|敲定)[^，,。！？!?；;\n]{0,36}后|(?:收到|拿到|等拿到)[^，,。！？!?；;\n]{0,32}(?:回传|回报|回执|回复|交回|意见|结果|报告|结论|确认|批准|拍板|批示|指示|通知)[^，,。！？!?；;\n]{0,8}后|(?:审校|审查|复审|调研|编码|合并|核对|远端检查|检查|远端\s*CI|\bCI\b)(?:意见|结果|报告|结论)?(?:回来|返回|回传|完成|出来|出炉|通过|全绿)后|(?:如果|若|要是|如)(?:你|您|主人|用户)?(?:那边)?(?:确认|同意|批准|拍板|觉得(?:合适|可行|可以|没问题)|认为(?:合适|可行)|没(?:有)?问题|无异议|认可)|(?:你|您|主人|用户)[^，,。！？!?；;\n]{0,16}(?:确认|同意|批准|拍板|定夺|裁决|批示|决定|选定|敲定[^，,。！？!?；;\n]{0,12})后|^(?:确认|同意|批准|拍板|定夺|裁决|批示|选定|敲定[^，,。！？!?；;\n]{0,12})后|(?:请[^，,。！？!?；;\n]{0,20}(?:后|完|好|毕)?(?:再)?|(?:后|完|好|毕)(?:请|再)?)(?:(?:回复|告诉|通知|知会|告知)(?:我(?:一声|一下|一句)?|(?:一声|一下|一句))|(?:跟我)?说(?:一声|一下|一句))后?)|\b(?:once|after|when)\b[^,.!?;\n]{1,56}\b(?:bot(?::[A-Za-z0-9_-]+)?|subagent|worker|architect|plan-verifier|developer|reviewer|shipper|curator|ops|it|they)\b[^,.!?;\n]{0,24}\b(?:returns?|repl(?:y|ies)|responds?|completes?|finish(?:es)?)\b|\b(?:once|after|when)\s+(?:the\s+)?(?:review|verification|audit|research|handoff|callback|ci)\s+(?:is\s+)?(?:complete[ds]?|finish(?:ed|es)?|back|done|ready)\b|\b(?:once|after|when|if)\s+(?:you(?:'ve|\s+have)?|the\s+(?:user|owner))\s+(?:[a-z]+\s+){0,3}(?:confirm(?:ed|s)?|approv(?:e|ed|es)|decid(?:e|ed|es)|choose|chosen|select(?:ed|s)?|repl(?:y|ied)|respond(?:ed)?|let\s+me\s+know)\b(?:[^,.!?;\n]{0,24})?|\b(?:once|after|when|if)\s+(?:(?:it|that|this|the\s+[a-z0-9_-]+)\s+is\s+)?(?:confirmed|approved|decided|selected|agreed)\b)$",
    )
    .ok()
});

pub(crate) static HANDOFF_FAILURE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:(?:派发|派单|交接|转交|投递|发送|下发)(?:\s*(?:给|至|到)\s*(?:bot:[A-Za-z0-9_-]+|\b(?:architect|plan-verifier|developer|reviewer|shipper|curator|ops)\b|子代理|专职\s*bot|协作\s*bot|消息|任务))?\s*(?:时|后|过程)?(?:出现|发生|触发|遇到)?\s*(?:失败|报错|退回|未成功|被拒|超时)|无法接单|(?:orca(?:\s+orchestration)?\b|\b(?:architect|plan-verifier|developer|reviewer|shipper|curator|ops)\b|子代理|专职\s*bot|协作\s*bot|bot:[A-Za-z0-9_-]+)\s*(?:消息|命令|任务|会话|派发|派单|交接|投递|发送|调用|启动)?\s*(?:失败|报错|退回|未成功|被拒|超时)|(?:调用|启动)\s*(?:orca\b|bot:[A-Za-z0-9_-]+|\b(?:architect|plan-verifier|developer|reviewer|shipper|curator|ops)\b|子代理|会话)\s*(?:失败|报错|退回|未成功|被拒|超时)|\b(?:handoff|dispatch)\s+failed\b|\borca(?:\s+orchestration)?\s+(?:send|turn)\s+failed\b|\b(?:bot:[A-Za-z0-9_-]+|architect|plan-verifier|developer|reviewer|shipper|curator|ops)(?:'s)?\s+(?:turn|send|handoff|dispatch)\s+failed\b|\bhit its weekly limit\b)",
    )
    .ok()
});

pub(crate) static DEFECT_OBJECT_PREFIX_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:(?:修复|修补|排查|解决|处理|覆盖|复现|验证|回归|消除|避免|防止|针对|关于)[^，,。！？!?；;\n但却然而不过可是后]{0,12}|(?:将|把)\s*[“"‘'「『（(])$"#,
    )
    .ok()
});

pub(crate) static DEFECT_OBJECT_SUFFIX_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)^[”"’'」』）)]*\s*(?:的)?\s*(?:问题|缺陷|漏洞|误报|误拦|分支|场景|情况|用例|测试|逻辑|回归|标题|(?:交给|交由|派给|派发给|发给|送审|转交))"#,
    )
    .ok()
});

/// Unwrap single-backtick identifier tokens (e.g. `` `shipper` ``, `` `bot:reviewer` ``)
/// while replacing multi-word or fenced code spans with spaces so code literals do not
/// accidentally trigger natural-language wait expressions.
pub(crate) fn unwrap_inline_ident_ticks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let mut ticks = 0usize;
            while i + ticks < bytes.len() && bytes[i + ticks] == b'`' {
                ticks += 1;
            }
            let rest = &text[i + ticks..];
            if let Some(rel_end) = find_exact_backtick_run(rest, ticks) {
                let inner = &rest[..rel_end];
                if ticks == 1
                    && !inner.is_empty()
                    && inner.len() <= 64
                    && inner.chars().all(|ch| {
                        ch.is_ascii_alphanumeric()
                            || matches!(ch, '_' | '-' | ':' | '.' | '/' | '@')
                    })
                {
                    out.push_str(inner);
                } else {
                    out.push(' ');
                }
                i += ticks + rel_end + ticks;
                continue;
            }
            for _ in 0..ticks {
                out.push('`');
            }
            i += ticks;
            continue;
        }
        let Some(ch) = text[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub(crate) fn matches_declarative_human_wait(text: &str) -> bool {
    let unwrapped = unwrap_inline_ident_ticks(text);
    !detector::re_is_match(&SELF_PRECONDITION_RE, &unwrapped)
        && detector::re_is_match(&DECLARATIVE_HUMAN_WAIT_RE, &unwrapped)
}

pub(crate) fn matches_external_async_wait(text: &str) -> bool {
    let unwrapped = unwrap_inline_ident_ticks(text);
    detector::re_is_match(&EXTERNAL_ASYNC_WAIT_RE, &unwrapped)
}

fn is_conditional_callback_clause(clause: &str) -> bool {
    let unwrapped = unwrap_inline_ident_ticks(clause);
    !detector::re_is_match(&SELF_PRECONDITION_RE, &unwrapped)
        && detector::re_is_match(&CONDITIONAL_CALLBACK_CLAUSE_RE, &unwrapped)
}

fn is_trailing_callback_condition(clause: &str) -> bool {
    let unwrapped = unwrap_inline_ident_ticks(clause);
    !detector::re_is_match(&SELF_PRECONDITION_RE, &unwrapped)
        && detector::re_is_match(&TRAILING_CALLBACK_CONDITION_RE, &unwrapped)
}

fn find_exact_backtick_run(s: &str, ticks: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let mut run = 0usize;
            while i + run < bytes.len() && bytes[i + run] == b'`' {
                run += 1;
            }
            if run == ticks {
                return Some(i);
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
}

fn strip_markdown_code(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let mut ticks = 0usize;
            while i + ticks < bytes.len() && bytes[i + ticks] == b'`' {
                ticks += 1;
            }
            let rest = &text[i + ticks..];
            if let Some(rel_end) = find_exact_backtick_run(rest, ticks) {
                out.push(' ');
                i += ticks + rel_end + ticks;
                continue;
            }
            for _ in 0..ticks {
                out.push('`');
            }
            i += ticks;
            continue;
        }
        let Some(ch) = text[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_defect_topic_mention(clause: &str, start: usize, end: usize) -> bool {
    detector::re_is_match(&DEFECT_OBJECT_PREFIX_RE, &clause[..start])
        || detector::re_is_match(&DEFECT_OBJECT_SUFFIX_RE, &clause[end..])
}

/// Return `true` when `text` reports a real handoff/delivery failure outside paired Markdown code
/// spans and local defect-topic mentions.
pub(crate) fn has_handoff_failure_signal(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let cleaned = strip_markdown_code(text);
    let Some(re) = HANDOFF_FAILURE_RE.as_ref() else {
        return false;
    };
    for clause in split_clauses_with_sep(&cleaned) {
        for m in re.find_iter(clause.text) {
            if !is_defect_topic_mention(clause.text, m.start(), m.end()) {
                return true;
            }
        }
    }
    false
}

fn is_ascii_punct_clause_boundary(rest_after_ch: &str) -> bool {
    let trimmed_closers =
        rest_after_ch.trim_start_matches(['!', '?', '"', '\'', '”', '’', ')', '）', ']']);
    trimmed_closers.is_empty()
        || trimmed_closers
            .chars()
            .next()
            .is_some_and(char::is_whitespace)
}

/// Strip paired Markdown code spans and intra-token ASCII `!`/`?` (e.g. `!flag`, `println!(...)`)
/// while preserving genuine sentence-final or whitespace-followed `?`/`!` punctuation.
pub(crate) fn sanitize_inline_code_for_intent(clause: &str) -> String {
    let stripped = strip_markdown_code(clause);
    let mut out = String::with_capacity(stripped.len());
    let mut chars = stripped.chars().peekable();
    while let Some(ch) = chars.next() {
        if matches!(ch, '!' | '?')
            && chars.peek().is_some_and(|&next| {
                next.is_ascii_alphanumeric() || matches!(next, '_' | '(' | '[')
            })
        {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

/// Split `text` into trimmed non-empty clauses while recording each clause's preceding separator,
/// preserving paired inline code spans, intra-token punctuation (e.g. `config.rs`, `!flag`,
/// `println!("ok")`), and trailing ellipses (`...`).
pub(crate) fn split_clauses_with_sep(text: &str) -> Vec<ClauseSlice<'_>> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut prev_sep: Option<char> = None;
    let mut prev_ch: Option<char> = None;

    let mut chars = text.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if ch == '`' {
            let bytes = text.as_bytes();
            let mut ticks = 1usize;
            while idx + ticks < bytes.len() && bytes[idx + ticks] == b'`' {
                ticks += 1;
            }
            let rest = &text[idx + ticks..];
            let line_rest = rest.split('\n').next().unwrap_or(rest);
            let end_byte = if let Some(rel_end) = find_exact_backtick_run(line_rest, ticks) {
                idx + ticks + rel_end + ticks
            } else {
                idx + ticks
            };
            while chars.peek().is_some_and(|&(n_idx, _)| n_idx < end_byte) {
                chars.next();
            }
            prev_ch = Some('`');
            continue;
        }

        let is_sep = match ch {
            '\n' | '。' | '！' | '？' | '；' | '，' => true,
            '!' | '?' | ';' => is_ascii_punct_clause_boundary(&text[idx + ch.len_utf8()..]),
            ',' => chars
                .peek()
                .is_none_or(|&(_, next)| next.is_ascii_whitespace()),
            '.' => {
                prev_ch != Some('.')
                    && chars.peek().is_none_or(|&(_, next)| {
                        next != '.' && (next.is_ascii_whitespace() || next == '\r' || next == '\n')
                    })
            }
            _ => false,
        };

        if is_sep {
            let piece = text[start..idx].trim();
            if !piece.is_empty() {
                out.push(ClauseSlice {
                    text: piece,
                    prev_sep,
                });
            }
            prev_sep = Some(ch);
            start = idx + ch.len_utf8();
        }
        prev_ch = Some(ch);
    }

    let tail = text[start..].trim();
    if !tail.is_empty() {
        out.push(ClauseSlice {
            text: tail,
            prev_sep,
        });
    }
    out
}

fn tail_line_has_unconditioned_explicit_self_action(
    tail_line: &str,
    clauses: &[ClauseSlice<'_>],
    extra_forward: &[Regex],
) -> bool {
    if tail_line.ends_with([':', '：']) {
        return true;
    }

    let mut under_external_condition = false;
    for clause in clauses {
        if !matches!(clause.prev_sep, Some('，' | ',')) {
            under_external_condition = false;
        }
        let unwrapped = unwrap_inline_ident_ticks(clause.text);
        if detector::re_is_match(&SELF_PRECONDITION_RE, &unwrapped) {
            under_external_condition = false;
            if detector::clause_has_forward_intent(clause.text, extra_forward) {
                return true;
            }
            continue;
        }
        if is_conditional_callback_clause(clause.text)
            || is_trailing_callback_condition(clause.text)
        {
            under_external_condition = true;
            continue;
        }
        if under_external_condition {
            continue;
        }
        let has_explicit_subject = detector::matches_first_person_switch(clause.text)
            || detector::re_is_match(&LIST_FIRST_PERSON_WE_RE, clause.text)
            || extra_forward.iter().any(|re| re.is_match(clause.text));
        if has_explicit_subject
            && (detector::clause_has_forward_intent(clause.text, extra_forward)
                || ((clause.text.ends_with('…') || clause.text.ends_with("..."))
                    && detector::matches_in_progress_ellipsis(clause.text)
                    && !matches_external_async_wait(clause.text)))
        {
            return true;
        }
    }
    false
}

fn last_clause_under_external_condition(clauses: &[ClauseSlice<'_>]) -> bool {
    let mut under_external_condition = false;
    for (idx, clause) in clauses.iter().enumerate() {
        if !matches!(clause.prev_sep, Some('，' | ',')) {
            under_external_condition = false;
        }
        let unwrapped = unwrap_inline_ident_ticks(clause.text);
        let is_self_pre = detector::re_is_match(&SELF_PRECONDITION_RE, &unwrapped);
        if is_self_pre {
            under_external_condition = false;
        }
        let is_cond = !is_self_pre
            && (is_conditional_callback_clause(clause.text)
                || is_trailing_callback_condition(clause.text));
        if idx + 1 == clauses.len() {
            return under_external_condition || is_cond;
        }
        if is_cond {
            under_external_condition = true;
        }
    }
    false
}

/// Return `true` when `text` ends with an unconditioned explicit first-person local action
/// (or trailing colon lead-in) after a verified external async handoff/reply.
pub(crate) fn has_trailing_explicit_self_action_after_handoff(
    text: &str,
    extra_forward: &[Regex],
) -> bool {
    let Some(tail_line) = text
        .trim()
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
    else {
        return false;
    };
    let clauses = split_clauses_with_sep(tail_line);
    tail_line_has_unconditioned_explicit_self_action(tail_line, &clauses, extra_forward)
}

/// Return `true` when the tail of `text` ends with an unconditioned immediate self-action clause.
pub(crate) fn has_trailing_immediate_self_action(text: &str, extra_forward: &[Regex]) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }

    let mut non_empty_lines = trimmed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let Some(first_line) = non_empty_lines.next() else {
        return false;
    };
    let mut has_multiple_lines = false;
    let mut tail_line = first_line;
    for line in non_empty_lines {
        has_multiple_lines = true;
        tail_line = line;
    }

    if tail_line.ends_with([':', '：']) {
        return true;
    }

    let clauses = split_clauses_with_sep(tail_line);
    let Some(last) = clauses.last() else {
        return false;
    };

    if tail_line_has_unconditioned_explicit_self_action(tail_line, &clauses, extra_forward) {
        return true;
    }

    if has_multiple_lines
        && detector::is_list_item_line(tail_line)
        && !detector::matches_first_person_switch(tail_line)
        && !detector::re_is_match(&LIST_FIRST_PERSON_WE_RE, tail_line)
        && !extra_forward
            .iter()
            .any(|re| re.is_match(tail_line) || re.is_match(last.text))
    {
        return false;
    }

    if (last.text.ends_with('…') || last.text.ends_with("..."))
        && detector::matches_in_progress_ellipsis(last.text)
        && !matches_external_async_wait(last.text)
    {
        return true;
    }

    if last_clause_under_external_condition(&clauses) {
        return false;
    }

    if matches_external_async_wait(last.text) && !detector::matches_first_person_switch(last.text) {
        return false;
    }

    detector::clause_has_forward_intent(last.text, extra_forward)
}
