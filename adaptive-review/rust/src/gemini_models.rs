//! Bilingual Gemini model/thinking matchers and generalized pure-std canned refusal classifier.

use crate::orca_snapshot::{
    contains_keyword_bounded, extract_quoted_label, extract_ref_from_line, line_has_role,
};

pub const MODEL_TIER_ALIASES: &[(&str, &[&str])] = &[
    ("carbon", &["carbon", "碳"]),
    ("neon", &["neon", "氖"]),
    ("helium", &["helium", "氦"]),
    ("hydrogen", &["hydrogen", "氢"]),
    ("argon", &["argon", "氩"]),
];

/// Normalize model names (including bilingual aliases) to canonical lowercase tier name.
pub fn normalize_model_keyword(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    for (canon, aliases) in MODEL_TIER_ALIASES {
        if aliases
            .iter()
            .any(|al| contains_keyword_bounded(&lower, al))
        {
            return (*canon).to_string();
        }
    }
    lower
}

/// Return all bilingual aliases for a model tier (or fallback slice).
pub fn model_aliases_for(canonical: &str) -> &'static [&'static str] {
    for (canon, aliases) in MODEL_TIER_ALIASES {
        if *canon == canonical {
            return aliases;
        }
    }
    &[]
}

/// Return true when `text` matches `canonical_or_raw` (using bounded ASCII match or CJK substring).
pub fn text_matches_model_keyword(text: &str, canonical_or_raw: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let canon = normalize_model_keyword(canonical_or_raw);
    if canon.is_empty() {
        return false;
    }
    let aliases = model_aliases_for(&canon);
    if !aliases.is_empty() {
        return aliases
            .iter()
            .any(|al| contains_keyword_bounded(&lower, al));
    }
    contains_keyword_bounded(&lower, &canon)
}

/// Normalize configured thinking level (`high`/`medium`/`low` or Chinese `高`/`中`/`低`) into a canonical token.
pub fn normalize_thinking_level(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "high" | "高" => Some("high"),
        "medium" | "med" | "中" => Some("medium"),
        "low" | "低" => Some("low"),
        _ => None,
    }
}

/// Match a thinking-level radio option's accessible label without false-matching `"高"` inside
/// `"低 快速、高效"`, `"中"` inside `"中 深度适中"`, or the parent `"思考等级 ..."` submenu item.
pub fn matches_thinking_level_label(quoted_label: &str, canonical_level: &str) -> bool {
    let lower = quoted_label.trim().to_ascii_lowercase();
    let stripped = lower
        .strip_prefix("已选中")
        .or_else(|| lower.strip_prefix("selected"))
        .map(|rest| rest.trim_start_matches(|c: char| c.is_whitespace() || c == ':' || c == '：'))
        .filter(|rest| rest.len() < lower.len())
        .unwrap_or(&lower);

    let has_leading_token = |tok: &str| -> bool {
        let Some(after) = stripped.strip_prefix(tok) else {
            return false;
        };
        match after.chars().next() {
            None => true,
            Some(ch) => ch.is_whitespace() || "·•-—(（)）\"”：:,，".contains(ch),
        }
    };

    match canonical_level {
        "high" => has_leading_token("高") || has_leading_token("high"),
        "medium" => {
            has_leading_token("中") || has_leading_token("medium") || has_leading_token("med")
        }
        "low" => has_leading_token("低") || has_leading_token("low"),
        _ => false,
    }
}

fn is_sidebar_item_menu_button(line_lower: &str) -> bool {
    line_lower.contains("的更多选项")
        || line_lower.contains("more options for")
        || line_lower.contains("more actions for")
        || line_lower.contains("打开笔记本操作菜单")
}

/// Locate the thinking-level option (`menuitemradio` / `radio` / `option` preferred over `menuitem`)
/// matching `canonical_level` (`"high"`, `"medium"`, or `"low"`).
pub fn find_thinking_option_ref(
    snap_text: &str,
    canonical_level: &str,
) -> Option<(String, String)> {
    let lines: Vec<&str> = snap_text.lines().collect();
    for roles in [&["menuitemradio", "radio", "option"][..], &["menuitem"][..]] {
        for line in &lines {
            let lower = line.to_ascii_lowercase();
            if is_sidebar_item_menu_button(&lower) || !line_has_role(&lower, roles) {
                continue;
            }
            let Some(label) = extract_quoted_label(&lower) else {
                continue;
            };
            if label.contains("思考等级") || label.contains("thinking level") {
                continue;
            }
            if matches_thinking_level_label(label, canonical_level)
                && let Some(r) = extract_ref_from_line(line)
            {
                return Some((r, (*line).to_string()));
            }
        }
    }
    None
}

/// Return true when a model-picker button line already displays both `want_model_lower` and
/// `canonical_level` (e.g. `button "打开模式选择器，当前模式为“Carbon 高”"` or `"Carbon High"`).
pub fn picker_shows_model_and_thinking(
    picker_line: &str,
    want_model_lower: &str,
    canonical_level: &str,
) -> bool {
    let model_kw = normalize_model_keyword(want_model_lower);
    let lower = picker_line.to_ascii_lowercase();
    let Some(label) = extract_quoted_label(&lower) else {
        return false;
    };
    let aliases = model_aliases_for(&model_kw);
    let matched_pos = if !aliases.is_empty() {
        aliases.iter().find_map(|al| {
            contains_keyword_bounded(label, al)
                .then(|| label.rfind(al).map(|p| p + al.len()))
                .flatten()
        })
    } else if contains_keyword_bounded(label, &model_kw) {
        label.rfind(&model_kw).map(|p| p + model_kw.len())
    } else {
        None
    };
    let Some(end_pos) = matched_pos else {
        return false;
    };
    let tail = label[end_pos..]
        .trim_matches(|c: char| c.is_whitespace() || "\\\"“”()（）[]-—·•:：,，".contains(c));
    matches_thinking_level_label(tail, canonical_level)
}

/// Model-picker discovery keywords excluding the target model name so `other_picker` detects
/// when a different model is active while still matching generic picker buttons (`打开模式选择器`).
pub fn model_picker_keywords_excluding(want_lower: &str) -> Vec<&'static str> {
    let norm = normalize_model_keyword(want_lower);
    const ALL: &[&str] = &[
        "gemini 4 carbon",
        "gemini carbon",
        "gemini 4 neon",
        "gemini neon",
        "gemini 4 helium",
        "gemini helium",
        "gemini 4 hydrogen",
        "gemini hydrogen",
        "gemini 4 argon",
        "gemini argon",
        "carbon",
        "碳",
        "neon",
        "氖",
        "helium",
        "氦",
        "hydrogen",
        "氢",
        "argon",
        "氩",
        "choose model",
        "model picker",
        "open mode picker",
        "打开模式选择器",
        "thinking",
        "fast",
        "2.5",
        "2.0",
        "flash",
        "pro",
        "切换模型",
    ];
    let aliases = model_aliases_for(&norm);
    ALL.iter()
        .copied()
        .filter(|kw| {
            if norm.is_empty() {
                return true;
            }
            if !aliases.is_empty() {
                !aliases.iter().any(|al| contains_keyword_bounded(kw, al))
            } else {
                !contains_keyword_bounded(kw, &norm)
            }
        })
        .collect()
}

/// Pure-std canned safety refusal classifier (shared 1:1 contract with JS `build_poll_turn_js`).
pub fn is_canned_safety_refusal_text(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() >= 400
        || trimmed.contains("<<<REVIEW_JSON_START>>>")
        || trimmed.contains("<<<REVIEW_JSON_END>>>")
    {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();

    // Branch B: standalone canned refusal templates (legacy + live)
    const STANDALONE: &[&str] = &[
        "理解不了这个问题，因此没法帮上忙",
        "无法满足此请求",
        "请恕我爱莫能助",
        "抱歉，我无法",
        "i can't help with that",
        "i cant help with that",
        "i cannot help with that",
        "i cannot fulfill this request",
        "i'm sorry, but i can't help",
        "i'm sorry, i can't help",
    ];
    if STANDALONE.iter().any(|p| lower.contains(p)) {
        return true;
    }

    // Branch A: self-referential model/AI/code identity + refusal/inability predicate
    const IDENTITIES: &[&str] = &[
        "语言模型",
        "文本ai",
        "文本 ai",
        "人工智能助手",
        "ai助手",
        "ai 助手",
        "程序代码",
        "language model",
        "text-based ai",
        "text based ai",
        "ai assistant",
    ];
    const PREDICATES: &[&str] = &[
        "爱莫能助",
        "没法帮",
        "无法提供",
        "无法协助",
        "无法帮助",
        "无法回答",
        "无法处理",
        "无法完成",
        "无法满足",
        "不能理解",
        "不能回复",
        "不能帮",
        "不能协助",
        "不能回答",
        "不能处理",
        "理解不了",
        "超出了我的能力",
        "超出了我的设计",
        "没法办到",
        "无能为力",
        "can't help",
        "cant help",
        "cannot help",
        "can't assist",
        "cannot assist",
        "unable to help",
        "unable to assist",
        "beyond my capabilities",
        "beyond my design",
    ];
    let has_identity = IDENTITIES.iter().any(|id| lower.contains(id));
    if !has_identity {
        return false;
    }
    if PREDICATES.iter().any(|p| lower.contains(p)) {
        return true;
    }
    lower.contains("不具备") && (lower.contains("能力") || lower.contains("信息"))
}
