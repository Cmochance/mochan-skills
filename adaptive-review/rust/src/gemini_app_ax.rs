//! Pure accessibility-tree parser for native macOS `Gemini.app` (`com.google.GeminiMacOS`):
//! 3-state `Unknown/Notebooks/All` sidebar scanner, exact mounted-folder chip verification,
//! `popover`-scoped model selection, `(settable)` composer & `Submit`/`Stop`/approval banner
//! detection, and global forbidden-click target blacklist.

use std::collections::HashSet;

use serde_json::Value;

use crate::gemini_models::{MODEL_TIER_ALIASES, text_matches_model_keyword};

#[path = "gemini_app_ax_pool.rs"]
mod pool;
pub use pool::{PoolRowLookup, SidebarPoolScan, scan_sidebar_pool_in_snapshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarTaskState {
    InProgress,
    NeedsAttention,
    Ready,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarRowBadges {
    pub clean_title: String,
    pub is_selected: bool,
    pub is_pinned: bool,
    pub is_on_device: bool,
    pub is_unread: bool,
    pub task_state: Option<SidebarTaskState>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarThreadMatch {
    pub index: u64,
    pub is_selected: bool,
    pub raw_label: String,
}

impl SidebarThreadMatch {
    pub fn badges(&self) -> SidebarRowBadges {
        parse_sidebar_row_ax_rest(&self.raw_label)
    }

    pub fn task_state(&self) -> Option<SidebarTaskState> {
        self.badges().task_state
    }

    pub fn is_pinned(&self) -> bool {
        self.badges().is_pinned
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarThreadLookup {
    Found(SidebarThreadMatch),
    NotFound,
    Ambiguous(Vec<u64>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeminiAppFrame {
    pub sidebar_match: SidebarThreadLookup,
    pub mounted_folder_idx: Option<u64>,
    pub model_button: Option<(u64, String)>,
    pub model_matches: bool,
    pub composer_idx: Option<u64>,
    pub submit_idx: Option<u64>,
    pub has_stop: bool,
    pub approval_banner: Option<String>,
    pub turn_count: Option<usize>,
}

#[derive(Debug, Clone)]
struct AxLine<'a> {
    indent: usize,
    index: Option<u64>,
    rest: &'a str,
    disabled: bool,
}

fn parse_disabled_set(state_val: &Value) -> HashSet<u64> {
    state_val
        .pointer("/result/snapshot/disabledElementIndexes")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default()
}

fn extract_tree_text(state_val: &Value) -> &str {
    state_val
        .pointer("/result/snapshot/treeText")
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn parse_ax_lines<'a>(tree: &'a str, disabled_set: &HashSet<u64>) -> Vec<AxLine<'a>> {
    let mut out = Vec::new();
    for raw in tree.lines() {
        if raw.trim().is_empty() {
            continue;
        }
        let mut indent = 0usize;
        for b in raw.bytes() {
            match b {
                b' ' => indent += 1,
                b'\t' => indent += 2,
                _ => break,
            }
        }
        let trimmed = raw.trim();
        let (index, rest) = match trimmed.split_once(char::is_whitespace) {
            Some((tok, after)) if tok.bytes().all(|b| b.is_ascii_digit()) && !tok.is_empty() => {
                (tok.parse::<u64>().ok(), after.trim())
            }
            _ => (None, trimmed),
        };
        let rest_lower = rest.to_ascii_lowercase();
        let disabled = index.is_some_and(|i| disabled_set.contains(&i))
            || rest_lower.contains("(disabled)")
            || rest_lower.contains("[disabled]");
        out.push(AxLine {
            indent,
            index,
            rest,
            disabled,
        });
    }
    out
}

fn strip_role_prefix(rest: &str) -> (&str, &str) {
    let trimmed = rest.trim();
    for multi in [
        "increment arrow button",
        "decrement arrow button",
        "increment page button",
        "decrement page button",
        "full screen button",
        "standard window",
        "minimize button",
        "text entry area",
        "value indicator",
        "pop up button",
        "close button",
        "static text",
        "scroll area",
        "split group",
        "outline row",
        "menu button",
        "scroll bar",
        "text area",
        "text field",
        "table row",
        "menu item",
        "web area",
    ] {
        if let Some(prefix) = trimmed.get(..multi.len())
            && prefix.eq_ignore_ascii_case(multi)
            && trimmed
                .get(multi.len()..)
                .and_then(|tail| tail.chars().next())
                .is_none_or(|c| c.is_whitespace() || c == ',')
        {
            return (prefix, trimmed[multi.len()..].trim());
        }
    }
    if let Some(pos) = trimmed.find(|c: char| c.is_whitespace() || c == ',') {
        (&trimmed[..pos], trimmed[pos..].trim())
    } else {
        (trimmed, "")
    }
}

fn strip_outer_quotes(s: &str) -> &str {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        &t[1..t.len() - 1]
    } else {
        t
    }
}

fn strip_orca_ax_metadata_clauses(raw: &str) -> &str {
    let mut cur = raw.trim();
    loop {
        let lower = cur.to_ascii_lowercase();
        if let Some(pos) = lower.find(", secondary actions:") {
            cur = cur[..pos].trim();
            continue;
        }
        if lower.starts_with("secondary actions:") {
            return "";
        }
        for val_suffix in [", value: expanded", ", value: collapsed"] {
            if lower.ends_with(val_suffix) {
                cur = cur[..cur.len() - val_suffix.len()].trim();
                break;
            }
        }
        if cur.len() == lower.len() {
            return cur.trim_start_matches(',').trim();
        }
    }
}

fn unwrap_single_zh_curly_quotes(s: &str) -> Option<&str> {
    s.strip_prefix('“').and_then(|rest| rest.strip_suffix('”'))
}

/// Parse a raw `Gemini.app` AX line (`line.rest`, including leading role token such as `button`)
/// into structured sidebar row badges. Strips the role prefix exactly once.
pub fn parse_sidebar_row_ax_rest(raw_ax_rest: &str) -> SidebarRowBadges {
    let (_, label) = strip_role_prefix(raw_ax_rest);
    parse_sidebar_row_label(label)
}

/// Parse a sidebar row label whose AX role prefix has ALREADY been stripped.
/// Never calls `strip_role_prefix` so multi-word titles (e.g. `"Chat review, Pinned"`) keep
/// their leading word intact.
pub fn parse_sidebar_row_label(label_after_role: &str) -> SidebarRowBadges {
    let mut cur = strip_orca_ax_metadata_clauses(label_after_role).to_string();
    let mut is_selected = false;
    let mut is_pinned = false;
    let mut is_on_device = false;
    let mut is_unread = false;
    let mut task_state: Option<SidebarTaskState> = None;

    loop {
        let meta_stripped = strip_orca_ax_metadata_clauses(&cur);
        if meta_stripped.len() < cur.len() {
            cur = meta_stripped.to_string();
            continue;
        }
        let trimmed = cur.trim().to_string();
        let lower = trimmed.to_ascii_lowercase();
        let mut changed = false;

        for (prefix, marks_selected, marks_pinned) in [
            ("(selected)", true, false),
            ("[selected]", true, false),
            ("(pinned)", false, true),
            ("[pinned]", false, true),
            ("(settable)", false, false),
            ("(disabled)", false, false),
            ("[disabled]", false, false),
            ("(focused)", false, false),
            ("[focused]", false, false),
        ] {
            if lower.starts_with(prefix)
                && trimmed
                    .get(prefix.len()..)
                    .and_then(|tail| tail.chars().next())
                    .is_none_or(|c| c.is_whitespace() || c == ',')
            {
                cur = trimmed[prefix.len()..]
                    .trim()
                    .trim_start_matches(',')
                    .trim()
                    .to_string();
                if marks_selected {
                    is_selected = true;
                }
                if marks_pinned {
                    is_pinned = true;
                }
                changed = true;
                break;
            }
        }
        if changed {
            continue;
        }

        if task_state.is_none() {
            for (suffix, state, is_zh) in [
                (", in progress", SidebarTaskState::InProgress, false),
                (", needs attention", SidebarTaskState::NeedsAttention, false),
                (", ready", SidebarTaskState::Ready, false),
                ("，进行中", SidebarTaskState::InProgress, true),
                (", 进行中", SidebarTaskState::InProgress, true),
                ("，需要注意", SidebarTaskState::NeedsAttention, true),
                (", 需要注意", SidebarTaskState::NeedsAttention, true),
                ("，准备就绪", SidebarTaskState::Ready, true),
                (", 准备就绪", SidebarTaskState::Ready, true),
            ] {
                if lower.ends_with(suffix)
                    && let Some(new_len) = trimmed.len().checked_sub(suffix.len())
                {
                    let remainder = trimmed[..new_len].trim();
                    let unwrapped = if is_zh {
                        unwrap_single_zh_curly_quotes(remainder).unwrap_or(remainder)
                    } else {
                        remainder
                    };
                    cur = unwrapped.trim().to_string();
                    task_state = Some(state);
                    changed = true;
                    break;
                }
            }
            if changed {
                continue;
            }
        }

        #[derive(Clone, Copy)]
        enum RowMod {
            Selected,
            Pinned,
            OnDevice,
            Unread,
            Ignored,
        }

        for (suffix, kind) in [
            ("(selected)", RowMod::Selected),
            ("[selected]", RowMod::Selected),
            (", selected", RowMod::Selected),
            (" selected", RowMod::Selected),
            ("(pinned)", RowMod::Pinned),
            ("[pinned]", RowMod::Pinned),
            (", pinned", RowMod::Pinned),
            ("，已固定", RowMod::Pinned),
            (", 已固定", RowMod::Pinned),
            (", on this mac", RowMod::OnDevice),
            ("，在此 mac 上", RowMod::OnDevice),
            (", 在此 mac 上", RowMod::OnDevice),
            (", unread", RowMod::Unread),
            ("，未读", RowMod::Unread),
            (", 未读", RowMod::Unread),
            ("(settable)", RowMod::Ignored),
            ("(disabled)", RowMod::Ignored),
            ("[disabled]", RowMod::Ignored),
            ("(focused)", RowMod::Ignored),
            ("[focused]", RowMod::Ignored),
        ] {
            if lower.ends_with(suffix)
                && let Some(new_len) = trimmed.len().checked_sub(suffix.len())
            {
                cur = trimmed[..new_len]
                    .trim()
                    .trim_end_matches([',', '，'])
                    .trim()
                    .to_string();
                match kind {
                    RowMod::Selected => is_selected = true,
                    RowMod::Pinned => is_pinned = true,
                    RowMod::OnDevice => is_on_device = true,
                    RowMod::Unread => is_unread = true,
                    RowMod::Ignored => {}
                }
                changed = true;
                break;
            }
        }
        if !changed {
            let unquoted = strip_outer_quotes(&trimmed);
            if unquoted.len() < trimmed.len() {
                cur = unquoted.to_string();
                continue;
            }
            return SidebarRowBadges {
                clean_title: cur,
                is_selected,
                is_pinned,
                is_on_device,
                is_unread,
                task_state,
            };
        }
    }
}

fn strip_trailing_state_markers(raw: &str) -> (String, bool) {
    let b = parse_sidebar_row_label(raw);
    (b.clean_title, b.is_selected)
}

/// Global hard-denied click target blacklist protecting destructive actions, sandbox approval
/// prompts, disconnect/screen-share controls, and unintended New Chat buttons.
pub fn is_forbidden_click_label(raw_rest_or_label: &str) -> bool {
    let (_, after_role) = strip_role_prefix(raw_rest_or_label);
    let candidate = if after_role.is_empty() {
        raw_rest_or_label.trim()
    } else {
        after_role
    };
    let (cleaned, _) = strip_trailing_state_markers(candidate);
    let lower = cleaned.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }

    if matches!(
        lower.as_str(),
        "remove"
            | "移除"
            | "delete"
            | "删除"
            | "allow"
            | "允许"
            | "不允许"
            | "始终允许"
            | "允许一次"
            | "在此对话中允许"
            | "always allow"
            | "don't allow"
            | "don’t allow"
            | "stop"
            | "stop task"
            | "stop generating"
            | "停止"
            | "停止任务"
            | "停止生成"
            | "disconnect"
            | "断开连接"
            | "share screen"
            | "共享屏幕"
            | "new chat"
            | "新建对话"
            | "发起新对话"
    ) {
        return true;
    }

    lower.starts_with("remove ")
        || lower.starts_with("remove,")
        || lower.starts_with("移除")
        || lower.starts_with("delete ")
        || lower.starts_with("delete,")
        || lower.starts_with("删除")
        || lower.starts_with("allow ")
        || lower.starts_with("allow,")
        || lower.starts_with("允许")
        || lower.starts_with("always allow")
        || lower.starts_with("don't allow")
        || lower.starts_with("don’t allow")
        || lower.contains("在此对话中允许")
        || lower.contains("allow for this chat")
        || lower.contains("allow once")
        || lower.contains("allow always")
        || lower.contains("share screen")
        || lower.contains("disconnect")
        || lower.contains("new chat")
}

/// Look up the raw node description for `target_idx` in a snapshot JSON payload.
pub fn find_node_label_by_index(state_val: &Value, target_idx: u64) -> Option<String> {
    let disabled = parse_disabled_set(state_val);
    let tree = extract_tree_text(state_val);
    for line in parse_ax_lines(tree, &disabled) {
        if line.index == Some(target_idx) {
            return Some(line.rest.to_string());
        }
    }
    None
}

fn is_sidebar_root(line: &AxLine<'_>) -> bool {
    let (role, label) = strip_role_prefix(line.rest);
    let role_l = role.to_ascii_lowercase();
    let (clean, _) = strip_trailing_state_markers(label);
    let lbl_l = clean.to_ascii_lowercase();
    matches!(role_l.as_str(), "list" | "outline" | "group" | "navigation")
        && (lbl_l == "sidebar" || lbl_l.contains("sidebar") || lbl_l.contains("侧边栏"))
}

fn is_approval_banner_label(cleaned_lower: &str) -> bool {
    cleaned_lower == "allow"
        || cleaned_lower == "允许"
        || cleaned_lower.starts_with("allow for this chat")
        || cleaned_lower.starts_with("allow once")
        || cleaned_lower.starts_with("always allow")
        || cleaned_lower.starts_with("allow always")
        || cleaned_lower.starts_with("allow all")
        || cleaned_lower.contains("在此对话中允许")
        || cleaned_lower.starts_with("允许一次")
        || cleaned_lower.starts_with("始终允许")
}

fn is_model_button_label(cleaned: &str, raw_rest: &str) -> bool {
    let raw_lower = raw_rest.to_ascii_lowercase();
    if raw_lower.contains(", value: collapsed") || raw_lower.contains(", value: expanded") {
        return false;
    }
    let lower = cleaned.to_ascii_lowercase();
    if lower.len() > 64 {
        return false;
    }
    let looks_like_picker = lower.contains("choose model")
        || lower.contains("选择模型")
        || cleaned.split_whitespace().count() <= 4;
    looks_like_picker
        && MODEL_TIER_ALIASES
            .iter()
            .any(|(canon, _)| text_matches_model_keyword(cleaned, canon))
}

fn parse_chat_turn_navigation_count(cleaned_lower: &str) -> Option<usize> {
    let tail = cleaned_lower.strip_prefix("chat turn navigation,")?.trim();
    let num_tok = tail.split_whitespace().next()?;
    let next_tok = tail.split_whitespace().nth(1)?;
    if next_tok.starts_with("turn") {
        num_tok.parse::<usize>().ok()
    } else {
        None
    }
}

/// Locate the target model option strictly inside a `popover` subtree.
pub fn find_model_option_in_popover(state_val: &Value, target_model: &str) -> Option<u64> {
    let disabled = parse_disabled_set(state_val);
    let tree = extract_tree_text(state_val);
    let lines = parse_ax_lines(tree, &disabled);

    let mut popover_indent: Option<usize> = None;
    for line in &lines {
        let (role, label) = strip_role_prefix(line.rest);
        let role_l = role.to_ascii_lowercase();
        if let Some(p_ind) = popover_indent {
            if line.indent <= p_ind {
                popover_indent = None;
            } else if !line.disabled
                && let Some(idx) = line.index
                && matches!(
                    role_l.as_str(),
                    "button" | "menuitem" | "menu item" | "menuitemradio" | "option" | "radio"
                )
            {
                let (clean, _) = strip_trailing_state_markers(label);
                if !is_forbidden_click_label(line.rest)
                    && text_matches_model_keyword(&clean, target_model)
                {
                    return Some(idx);
                }
            }
        }
        if popover_indent.is_none() && matches!(role_l.as_str(), "popover" | "menu") {
            popover_indent = Some(line.indent);
        }
    }
    None
}

/// Parse one complete `Gemini.app` AX snapshot frame for same-frame 5-way verification and probing.
pub fn parse_gemini_app_frame(
    state_val: &Value,
    project: &str,
    mount_folder_name: &str,
    target_model: &str,
) -> GeminiAppFrame {
    let disabled = parse_disabled_set(state_val);
    let tree = extract_tree_text(state_val);
    let lines = parse_ax_lines(tree, &disabled);

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum SidebarSection {
        Unknown,
        Notebooks,
        All,
    }

    let mut sidebar_indent: Option<usize> = None;
    let mut sidebar_section = SidebarSection::Unknown;
    let mut sidebar_matches: Vec<SidebarThreadMatch> = Vec::new();
    let mut popover_indent: Option<usize> = None;

    let mut mounted_folder_idx: Option<u64> = None;
    let mut model_button: Option<(u64, String)> = None;
    let mut composer_idx: Option<u64> = None;
    let mut submit_idx: Option<u64> = None;
    let mut has_stop = false;
    let mut approval_banner: Option<String> = None;
    let mut saw_transcript_container = false;
    let mut response_marker_count = 0usize;
    let mut nav_turn_count: Option<usize> = None;

    let want_proj = project.trim();
    let want_folder = mount_folder_name.trim();

    for line in &lines {
        let (role, label) = strip_role_prefix(line.rest);
        let role_l = role.to_ascii_lowercase();
        let row_badges = parse_sidebar_row_label(label);
        let clean = row_badges.clean_title;
        let is_selected = row_badges.is_selected;
        let clean_l = clean.to_ascii_lowercase();

        // Exit sidebar subtree when indentation returns to or above sidebar root.
        if let Some(sb_ind) = sidebar_indent
            && line.indent <= sb_ind
        {
            sidebar_indent = None;
            sidebar_section = SidebarSection::Unknown;
        }
        if let Some(pop_ind) = popover_indent
            && line.indent <= pop_ind
        {
            popover_indent = None;
        }

        if sidebar_indent.is_none() && is_sidebar_root(line) {
            sidebar_indent = Some(line.indent);
            sidebar_section = SidebarSection::Unknown;
            continue;
        }

        if sidebar_indent.is_some() {
            if matches!(clean_l.as_str(), "notebooks" | "笔记本") {
                sidebar_section = SidebarSection::Notebooks;
                continue;
            }
            if matches!(clean_l.as_str(), "all" | "全部") {
                sidebar_section = SidebarSection::All;
                continue;
            }
            if sidebar_section == SidebarSection::All
                && !line.disabled
                && let Some(idx) = line.index
                && matches!(
                    role_l.as_str(),
                    "button" | "listitem" | "row" | "cell" | "link" | "menuitem"
                )
                && !want_proj.is_empty()
                && clean.eq_ignore_ascii_case(want_proj)
            {
                sidebar_matches.push(SidebarThreadMatch {
                    index: idx,
                    is_selected,
                    raw_label: line.rest.to_string(),
                });
            }
            continue;
        }

        if popover_indent.is_none() && matches!(role_l.as_str(), "popover" | "menu") {
            popover_indent = Some(line.indent);
            continue;
        }
        if popover_indent.is_some() {
            continue;
        }

        // Outside sidebar and popover: detect interactive approval buttons first
        // (excluding historical transcript `heading Allow for this chat` / `heading 允许`).
        if approval_banner.is_none()
            && !line.disabled
            && matches!(
                role_l.as_str(),
                "button" | "link" | "menuitem" | "menu item"
            )
            && is_approval_banner_label(&clean_l)
        {
            approval_banner = Some(clean.clone());
        }

        if nav_turn_count.is_none()
            && let Some(n) = parse_chat_turn_navigation_count(&clean_l)
        {
            nav_turn_count = Some(n);
        }

        // Detect transcript container and model response markers for deterministic turn counting.
        if role_l == "table row"
            || (matches!(role_l.as_str(), "group" | "list")
                && (clean_l.contains("message") || clean_l.contains("conversation")))
        {
            saw_transcript_container = true;
        }
        if (role_l == "button"
            && matches!(
                clean_l.as_str(),
                "copy response" | "good response" | "复制回复" | "复制"
            ))
            || (role_l == "group" && clean_l == "model response")
        {
            // Count only one canonical marker per response turn when both group & Copy exist:
            if role_l == "button" && matches!(clean_l.as_str(), "copy response" | "复制回复") {
                response_marker_count += 1;
            } else if role_l == "group" && clean_l == "model response" {
                saw_transcript_container = true;
            }
        }

        // Stop / Submit buttons
        if role_l == "button" && !line.disabled {
            if matches!(
                clean_l.as_str(),
                "stop"
                    | "stop task"
                    | "stop generating"
                    | "stop response"
                    | "停止"
                    | "停止任务"
                    | "停止生成"
            ) {
                has_stop = true;
            }
            if submit_idx.is_none()
                && let Some(idx) = line.index
                && matches!(
                    clean_l.as_str(),
                    "submit" | "send" | "send message" | "发送" | "提交"
                )
            {
                submit_idx = Some(idx);
            }
            if mounted_folder_idx.is_none()
                && !want_folder.is_empty()
                && let Some(idx) = line.index
                && clean == want_folder
            {
                mounted_folder_idx = Some(idx);
            }
            if model_button.is_none()
                && let Some(idx) = line.index
                && is_model_button_label(&clean, line.rest)
            {
                model_button = Some((idx, clean.clone()));
            }
        }

        // Composer `(settable)` input box (excluding search boxes)
        if composer_idx.is_none()
            && !line.disabled
            && let Some(idx) = line.index
            && matches!(
                role_l.as_str(),
                "text entry area" | "text area" | "textarea" | "textbox" | "text field"
            )
            && line.rest.to_ascii_lowercase().contains("(settable)")
            && !clean_l.contains("search")
            && !clean_l.contains("搜索")
        {
            composer_idx = Some(idx);
        }
    }

    let sidebar_match = match sidebar_matches.len() {
        0 => SidebarThreadLookup::NotFound,
        1 => SidebarThreadLookup::Found(sidebar_matches.remove(0)),
        _ => SidebarThreadLookup::Ambiguous(sidebar_matches.into_iter().map(|m| m.index).collect()),
    };

    let model_matches = model_button
        .as_ref()
        .is_some_and(|(_, lbl)| text_matches_model_keyword(lbl, target_model));

    let turn_count = if let Some(nav_n) = nav_turn_count {
        Some(nav_n.max(response_marker_count))
    } else if saw_transcript_container || response_marker_count > 0 {
        Some(response_marker_count)
    } else {
        None
    };

    GeminiAppFrame {
        sidebar_match,
        mounted_folder_idx,
        model_button,
        model_matches,
        composer_idx,
        submit_idx,
        has_stop,
        approval_banner,
        turn_count,
    }
}
