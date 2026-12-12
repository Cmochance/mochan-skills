//! Pure ARIA snapshot matcher, URL/auth classifier, and resilient review JSON extractor.

use serde_json::{Value, json};

pub const REVIEW_JSON_START: &str = "<<<REVIEW_JSON_START>>>";
pub const REVIEW_JSON_END: &str = "<<<REVIEW_JSON_END>>>";

fn is_outer_marker(text: &str, byte_idx: usize) -> bool {
    let line_start = text[..byte_idx].rfind('\n').map_or(0, |p| p + 1);
    let mut unescaped_quotes = 0usize;
    let mut escaped = false;
    for b in text[line_start..byte_idx].bytes() {
        if escaped {
            escaped = false;
        } else if b == b'\\' {
            escaped = true;
        } else if b == b'"' {
            unescaped_quotes += 1;
        }
    }
    unescaped_quotes.is_multiple_of(2)
}

/// Extract and parse the latest outer structured review JSON block between
/// `<<<REVIEW_JSON_START>>>` and `<<<REVIEW_JSON_END>>>`, repairing common LLM unescaped quotes.
pub fn extract_review_json(text: &str) -> Option<Value> {
    let last_start = text
        .rmatch_indices(REVIEW_JSON_START)
        .find(|(idx, _)| is_outer_marker(text, *idx))?
        .0;
    let after_start = last_start + REVIEW_JSON_START.len();
    let rel_end = text[after_start..]
        .match_indices(REVIEW_JSON_END)
        .find(|(rel, _)| is_outer_marker(text, after_start + *rel))?
        .0;
    let raw_block = text[after_start..after_start + rel_end].trim();
    let cleaned = strip_code_fences(raw_block);

    if let Ok(v) = serde_json::from_str::<Value>(cleaned) {
        return Some(v);
    }

    let repaired = repair_llm_json(cleaned);
    if let Ok(v) = serde_json::from_str::<Value>(&repaired) {
        return Some(v);
    }

    extract_decision_fallback(cleaned)
}

fn strip_code_fences(raw_block: &str) -> &str {
    let mut s = raw_block.trim();
    if let Some(after) = s.strip_prefix("```json") {
        s = after.trim_start();
    } else if let Some(after) = s.strip_prefix("```JSON") {
        s = after.trim_start();
    } else if let Some(after) = s.strip_prefix("```") {
        s = after.trim_start();
    }
    if let Some(before) = s.strip_suffix("```") {
        s = before.trim_end();
    }
    // Trim any leading/trailing text outside the outermost `{ ... }`
    if let (Some(l), Some(r)) = (s.find('{'), s.rfind('}'))
        && l < r
    {
        return &s[l..=r];
    }
    s
}

/// Repairs two frequent LLM JSON serialization glitches inside string values:
/// 1. Unescaped backslashes before non-JSON-escape characters (e.g. `~\ ` or `\s`).
/// 2. Unescaped inner double quotes (e.g. `Ok("deleted")` or `PathBuf::from("")`) where the
///    next non-whitespace character cannot terminate a JSON string token.
fn repair_llm_json(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len() + 64);
    let mut in_str = false;
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        if !in_str {
            if ch == '"' {
                in_str = true;
            }
            out.push(ch);
            i += 1;
            continue;
        }

        // Inside a JSON string literal
        if ch == '\\' {
            if let Some(&next_c) = chars.get(i + 1) {
                let valid_escape = match next_c {
                    '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't' => true,
                    'u' => chars.get(i + 2..i + 6).is_some_and(|slice| {
                        slice.len() == 4 && slice.iter().all(|c| c.is_ascii_hexdigit())
                    }),
                    _ => false,
                };
                if valid_escape {
                    out.push('\\');
                    out.push(next_c);
                    i += 2;
                } else {
                    out.push('\\');
                    out.push('\\');
                    i += 1;
                }
            } else {
                out.push('\\');
                out.push('\\');
                i += 1;
            }
            continue;
        }

        if ch == '\n' {
            out.push_str("\\n");
            i += 1;
            continue;
        }
        if ch == '\r' {
            out.push_str("\\r");
            i += 1;
            continue;
        }

        if ch == '"' {
            if looks_like_closing_json_quote(&chars, i + 1) {
                in_str = false;
                out.push('"');
            } else {
                out.push('\\');
                out.push('"');
            }
            i += 1;
            continue;
        }

        out.push(ch);
        i += 1;
    }

    out
}

fn looks_like_closing_json_quote(chars: &[char], after_idx: usize) -> bool {
    let mut j = after_idx;
    while let Some(&c) = chars.get(j) {
        if c.is_whitespace() {
            j += 1;
        } else {
            break;
        }
    }
    let Some(&delim) = chars.get(j) else {
        return true;
    };
    match delim {
        '}' | ']' | ':' => true,
        ',' => {
            // After `,` + whitespace in valid JSON, the next token starts with `"`, `{`, `[`, `}`, `]`,
            // `-`, `0..=9`, `t`, `f`, or `n` — never arbitrary CJK prose or identifier text.
            let mut k = j + 1;
            while let Some(&c) = chars.get(k) {
                if c.is_whitespace() {
                    k += 1;
                } else {
                    break;
                }
            }
            match chars.get(k).copied() {
                None => true,
                Some(nc) => matches!(
                    nc,
                    '"' | '{' | '[' | '}' | ']' | '-' | '0'..='9' | 't' | 'f' | 'n'
                ),
            }
        }
        _ => false,
    }
}

fn extract_decision_fallback(block: &str) -> Option<Value> {
    let needle = "\"decision\"";
    let pos = block.find(needle)? + needle.len();
    let rest = block[pos..].trim_start().strip_prefix(':')?.trim_start();
    let val_rest = rest.strip_prefix('"')?;
    let end_q = val_rest.find('"')?;
    let decision = val_rest[..end_q].trim();
    if decision.is_empty() {
        return None;
    }
    Some(json!({
        "decision": decision,
        "parse_fallback": true
    }))
}

pub fn is_gemini_origin(url: &str) -> bool {
    has_https_host(url, "gemini.google.com")
}

pub fn is_gemini_or_google_auth_origin(url: &str) -> bool {
    has_https_host(url, "gemini.google.com") || has_https_host(url, "accounts.google.com")
}

fn has_https_host(url: &str, host: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("https://") else {
        return false;
    };
    let Some(after_host) = rest.strip_prefix(host) else {
        return false;
    };
    after_host.is_empty()
        || after_host.starts_with('/')
        || after_host.starts_with('?')
        || after_host.starts_with('#')
}

pub fn is_auth_or_captcha_blocked(url: &str, snap_text: &str) -> bool {
    let url_l = url.to_ascii_lowercase();
    if has_https_host(&url_l, "accounts.google.com")
        || url_l.contains("/servicelogin")
        || url_l.contains("/signin")
        || url_l.contains("/challenge/")
    {
        return true;
    }
    let snap_l = snap_text.to_ascii_lowercase();
    if snap_l.contains("recaptcha")
        || snap_l.contains("unusual traffic")
        || snap_l.contains("verify it's you")
        || snap_l.contains("sign in to continue")
    {
        return true;
    }
    snap_text.lines().any(|line| {
        let l = line.to_ascii_lowercase();
        (l.contains("button") || l.contains("link"))
            && (l.contains("\"sign in\"") || l.contains("\"登录\""))
    })
}

fn extract_app_thread_slug_raw(url: &str) -> Option<String> {
    let without_frag = url.split('#').next().unwrap_or(url);
    let without_query = without_frag.split('?').next().unwrap_or(without_frag);
    let trimmed = without_query.trim().trim_end_matches('/');
    if !is_gemini_origin(trimmed) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let path = lower.strip_prefix("https://gemini.google.com")?;
    let slug = if let Some(rest) = path.strip_prefix("/app/") {
        rest
    } else {
        let after_u = path.strip_prefix("/u/")?;
        let (digits, rest) = after_u.split_once("/app/")?;
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        rest
    };
    if slug.is_empty()
        || !slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    Some(slug.to_string())
}

/// Return true only when `url` is a canonical Gemini thread permalink (`/app/<slug>` or `/u/<n>/app/<slug>`).
pub fn is_reusable_app_thread_url(url: &str) -> bool {
    extract_app_thread_slug_raw(url).is_some()
}

pub fn extract_url_slug(session_url: &str) -> String {
    extract_app_thread_slug_raw(session_url).unwrap_or_default()
}

pub use crate::web_state::find_more_button_for_thread;

/// Exact accessible-label match filtered by ARIA role (no substring fallback).
pub fn find_exact_label_ref_with_roles(
    snap_text: &str,
    allowed_roles: &[&str],
    exact_labels: &[&str],
) -> Option<(String, String)> {
    let lines: Vec<&str> = snap_text.lines().collect();
    for kw in exact_labels {
        let kw_l = kw.trim().to_ascii_lowercase();
        if kw_l.is_empty() {
            continue;
        }
        for line in &lines {
            let lower = line.to_ascii_lowercase();
            if !is_sidebar_item_menu_button(&lower)
                && line_has_role(&lower, allowed_roles)
                && extract_quoted_label(&lower) == Some(kw_l.as_str())
                && let Some(r) = extract_ref_from_line(line)
            {
                return Some((r, (*line).to_string()));
            }
        }
    }
    None
}

/// Specificity-first, ARIA-role-filtered snapshot lookup (excluding sidebar thread/notebook action buttons).
pub fn find_ref_with_roles(
    snap_text: &str,
    allowed_roles: &[&str],
    keywords: &[&str],
) -> Option<(String, String)> {
    if let Some(hit) = find_exact_label_ref_with_roles(snap_text, allowed_roles, keywords) {
        return Some(hit);
    }

    let lines: Vec<&str> = snap_text.lines().collect();
    // Pass 2: bounded keyword match across non-sidebar controls.
    for kw in keywords {
        let kw_l = kw.to_ascii_lowercase();
        for line in &lines {
            let lower = line.to_ascii_lowercase();
            if !is_sidebar_item_menu_button(&lower)
                && line_has_role(&lower, allowed_roles)
                && contains_keyword_bounded(&lower, &kw_l)
                && let Some(r) = extract_ref_from_line(line)
            {
                return Some((r, (*line).to_string()));
            }
        }
    }
    None
}

fn is_sidebar_item_menu_button(line_lower: &str) -> bool {
    line_lower.contains("的更多选项")
        || line_lower.contains("more options for")
        || line_lower.contains("more actions for")
        || line_lower.contains("打开笔记本操作菜单")
}

fn is_non_mode_chat_action_label(label_lower: &str) -> bool {
    [
        "临时对话",
        "temporary chat",
        "新对话",
        "新建对话",
        "发起新对话",
        "new chat",
        "搜索对话",
        "search chat",
        "历史对话",
        "chat history",
    ]
    .iter()
    .any(|bad| label_lower.contains(bad))
}

/// Mode-switcher lookup excluding non-mode chat actions (`开启临时对话`, `Temporary chat`, `New chat`, `搜索对话`).
pub fn find_mode_ref(
    snap_text: &str,
    allowed_roles: &[&str],
    keywords: &[&str],
) -> Option<(String, String)> {
    let filtered: String = snap_text
        .lines()
        .filter(|line| {
            let lower = line.to_ascii_lowercase();
            extract_quoted_label(&lower).is_none_or(|lbl| !is_non_mode_chat_action_label(lbl))
        })
        .collect::<Vec<_>>()
        .join("\n");
    find_ref_with_roles(&filtered, allowed_roles, keywords)
}

/// Locate the SPA "New chat" / "发起新对话" button or link, excluding temporary-chat toggles.
pub fn find_new_chat_ref(snap_text: &str) -> Option<(String, String)> {
    let filtered: String = snap_text
        .lines()
        .filter(|line| {
            let lower = line.to_ascii_lowercase();
            extract_quoted_label(&lower)
                .is_none_or(|lbl| !lbl.contains("临时对话") && !lbl.contains("temporary chat"))
        })
        .collect::<Vec<_>>()
        .join("\n");
    find_ref_with_roles(
        &filtered,
        &["button", "link", "menuitem"],
        &["发起新对话", "新建对话", "新对话", "new chat"],
    )
}

/// Detect whether the ARIA snapshot currently exposes an active (non-disabled) Stop response button.
pub fn snapshot_has_active_stop_button(snap_text: &str) -> bool {
    let stop_kws = &[
        "停止回答",
        "停止生成",
        "停止",
        "stop response",
        "stop generating",
        "stop",
    ];
    if let Some((_, line)) = find_ref_with_roles(snap_text, &["button"], stop_kws) {
        let lower = line.to_ascii_lowercase();
        let (_, attrs) = split_snapshot_label_and_attrs(&lower);
        return !attrs.contains("disabled");
    }
    false
}

/// Find the main Gemini prompt composer textbox, excluding sidebar search inputs (`Search chats` / `搜索对话`).
pub fn find_prompt_textbox_ref(snap_text: &str) -> Option<(String, String)> {
    let filtered: String = snap_text
        .lines()
        .filter(|line| {
            let lower = line.to_ascii_lowercase();
            extract_quoted_label(&lower)
                .is_none_or(|lbl| !lbl.contains("search chat") && !lbl.contains("搜索对话"))
        })
        .collect::<Vec<_>>()
        .join("\n");
    find_ref_with_roles(
        &filtered,
        &["textbox", "searchbox"],
        &[
            "ask gemini",
            "describe a task",
            "enter a prompt",
            "问问 gemini",
            "描述任务",
            "输入提示",
            "textbox",
        ],
    )
}

/// Return true when Gemini Web renders the pure Chat composer without any separate Chat/Task mode bar.
pub fn snapshot_is_pure_chat_without_mode_switcher(snap_text: &str) -> bool {
    let mode_roles = &["tab", "radio", "button", "combobox", "menuitem", "option"];
    let any_mode_ctrl = find_mode_ref(
        snap_text,
        mode_roles,
        &["chat", "对话", "task", "tasks", "任务"],
    );
    if any_mode_ctrl.is_some() {
        return false;
    }
    let filtered: String = snap_text
        .lines()
        .filter(|line| {
            let lower = line.to_ascii_lowercase();
            extract_quoted_label(&lower).is_none_or(|lbl| {
                !lbl.contains("search chat")
                    && !lbl.contains("搜索对话")
                    && !lbl.contains("describe a task")
                    && !lbl.contains("描述任务")
            })
        })
        .collect::<Vec<_>>()
        .join("\n");
    find_ref_with_roles(
        &filtered,
        &["textbox", "searchbox"],
        &["ask gemini", "enter a prompt", "问问 gemini", "输入提示"],
    )
    .is_some()
}

/// Split a lowercased ARIA snapshot line into `(Some(label), attr_region)` where `label` preserves
/// any inner/escaped quotes (e.g. `"open mode picker, current mode is \"carbon high\""`) and
/// `attr_region` contains only the trailing attribute section (`[pressed, ref=e57]`, `aria-*`).
pub fn split_snapshot_label_and_attrs(line_lower: &str) -> (Option<&str>, &str) {
    let bracket_before_quote = line_lower.find('[');
    let Some(first_q) = line_lower.find('"') else {
        return (None, line_lower);
    };
    if bracket_before_quote.is_some_and(|b| b < first_q) {
        return (None, line_lower);
    }
    let after_open = &line_lower[first_q + 1..];
    let mut close_rel: Option<usize> = None;
    for (idx, ch) in after_open.char_indices() {
        if ch != '"' || after_open[..idx].ends_with('\\') {
            continue;
        }
        let tail = after_open[idx + 1..].trim_start();
        if tail.is_empty()
            || tail.starts_with('[')
            || tail.starts_with(':')
            || tail.starts_with("aria-")
            || tail.starts_with("ref=")
            || tail.starts_with("@e")
        {
            close_rel = Some(idx);
            break;
        }
    }
    let Some(end_rel) = close_rel.or_else(|| after_open.rfind('"')) else {
        return (None, line_lower);
    };
    (
        Some(after_open[..end_rel].trim()),
        &after_open[end_rel + 1..],
    )
}

pub(crate) fn extract_quoted_label(line_lower: &str) -> Option<&str> {
    split_snapshot_label_and_attrs(line_lower).0
}

pub fn line_has_role(line_lower: &str, allowed_roles: &[&str]) -> bool {
    if allowed_roles.is_empty() {
        return true;
    }
    for tok in line_lower.split_whitespace() {
        let clean = tok.trim_matches(|c: char| matches!(c, '-' | ':' | '[' | ']' | '(' | ')'));
        if clean.starts_with("@e") || clean.starts_with("ref=") {
            continue;
        }
        if clean.starts_with('"') {
            break;
        }
        if allowed_roles.contains(&clean) {
            return true;
        }
    }
    false
}

pub fn contains_keyword_bounded(haystack_lower: &str, kw_lower: &str) -> bool {
    if kw_lower.is_empty() {
        return false;
    }
    if !kw_lower.is_ascii() || kw_lower.contains(' ') {
        return haystack_lower.contains(kw_lower);
    }
    let bytes = haystack_lower.as_bytes();
    let kbytes = kw_lower.as_bytes();
    let mut start = 0;
    while let Some(pos) = haystack_lower[start..].find(kw_lower) {
        let abs = start + pos;
        let end = abs + kbytes.len();
        let left_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
        let right_ok = end >= bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

pub fn line_indicates_already_active(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let (_, attr_region) = split_snapshot_label_and_attrs(&lower);
    if attr_region.contains("aria-pressed=\"true\"")
        || attr_region.contains("aria-selected=\"true\"")
        || attr_region.contains("aria-checked=\"true\"")
    {
        return true;
    }
    attr_region
        .split(['[', ']', ',', '(', ')', ' ', '\t'])
        .any(|tok| {
            matches!(
                tok,
                "pressed"
                    | "pressed=true"
                    | "pressed=\"true\""
                    | "selected"
                    | "selected=true"
                    | "selected=\"true\""
                    | "checked"
                    | "checked=true"
                    | "checked=\"true\""
            )
        })
}

/// Normalize model names like `"Gemini 4 Carbon"`, `"Gemini Carbon"`, or `"4 Carbon"` to `"carbon"`.
pub fn normalize_model_keyword(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    for tier in ["carbon", "neon", "hydrogen", "argon"] {
        if contains_keyword_bounded(&lower, tier) {
            return tier.to_string();
        }
    }
    lower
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
    if !contains_keyword_bounded(label, &model_kw) {
        return false;
    }
    let Some(pos) = label.rfind(&model_kw) else {
        return false;
    };
    let tail = label[pos + model_kw.len()..]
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
        "gemini 4 hydrogen",
        "gemini hydrogen",
        "gemini 4 argon",
        "gemini argon",
        "carbon",
        "neon",
        "hydrogen",
        "argon",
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
    ALL.iter()
        .copied()
        .filter(|kw| norm.is_empty() || !contains_keyword_bounded(kw, &norm))
        .collect()
}

pub fn extract_ref_from_line(line: &str) -> Option<String> {
    for tok in line.split_whitespace() {
        let trimmed = tok.trim_matches(|c: char| matches!(c, '[' | ']' | ',' | ':' | '(' | ')'));
        if let Some(rest) = trimmed.strip_prefix("@e")
            && !rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_digit())
        {
            return Some(format!("@e{rest}"));
        }
        if let Some(rest) = trimmed.strip_prefix("ref=@e")
            && !rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_digit())
        {
            return Some(format!("@e{rest}"));
        }
        if let Some(rest) = trimmed.strip_prefix("ref=e")
            && !rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_digit())
        {
            return Some(format!("@e{rest}"));
        }
    }
    None
}
