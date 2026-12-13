//! Cross-platform pure-Rust Accessibility tree engine for Dot window selection,
//! deep shell control discovery, stepwise verified delivery, and tail-sliced turn reading.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use crate::config::BridgeConfig;
use crate::orca_computer::{
    TurnReplyPoll, is_known_placeholder, is_typing_indicator_label, normalize_ws_tokens,
    rejoin_split_brackets,
};
use crate::prompt::{task_end_anchor, task_start_anchor};
use crate::{BridgeError, ExternalRunner, normalize_text};

const MAX_DEPTH: usize = 48;
const MAX_SHELL_VISITS: usize = 1_200;
const TAIL_BATCH_SIZE: usize = 24;
const MAX_TAIL_ITEMS: usize = 240;
const MAX_UNWRAP_LAYERS: usize = 3;
const MAX_TURN_SUBTREE_NODES: usize = 2_000;
const MAX_STATUS_SUBTREE_NODES: usize = 64;
const DOCTOR_TAIL_SAMPLE: usize = 10;

fn ax_err(code: &'static str, msg: impl Into<String>) -> BridgeError {
    BridgeError::new(code, 4, msg)
}

/// Opaque handle identifying an AX element within an active [`AxSession`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AxNodeId(pub usize);

/// Read/write capability mode for an [`AxSession`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AxAccessMode {
    ReadOnly,
    Interactive,
}

/// Read-only Accessibility permission probe status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AxTrustStatus {
    pub process_trusted: bool,
    pub target_app_accessible: Option<bool>,
}

impl AxTrustStatus {
    pub fn is_permitted(&self) -> bool {
        self.process_trusted || self.target_app_accessible == Some(true)
    }
}

/// Candidate window returned by an [`AxSession`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AxWindowCandidate {
    pub window_id: String,
    pub node: AxNodeId,
    pub title: String,
    pub role: String,
    pub subrole: String,
    pub minimized: bool,
}

/// Metadata for a single AX element.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AxNodeMeta {
    pub role: String,
    pub subrole: String,
    pub title: String,
    pub description: String,
    pub value: Option<String>,
    pub placeholder: Option<String>,
    pub dom_classes: Vec<String>,
    pub enabled: Option<bool>,
}

/// Redacted read-only structural health report for a Dot window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DotWindowHealth {
    pub window_id: String,
    pub mode_verified: bool,
    pub composer_found: bool,
    pub send_button_found: bool,
    pub message_list_found: bool,
    pub message_list_count: usize,
    pub tail_slice_sampled: usize,
    pub diagnostic_code: Option<&'static str>,
}

/// Platform Accessibility backend abstraction.
pub trait AxBackend {
    fn probe_trust(&self, cfg: &BridgeConfig) -> AxTrustStatus;

    fn open_session<'a>(
        &'a self,
        cfg: &BridgeConfig,
        mode: AxAccessMode,
    ) -> Result<Box<dyn AxSession + 'a>, BridgeError>;
}

/// Per-operation Accessibility session with explicit read/write isolation and deadline support.
pub trait AxSession {
    fn access_mode(&self) -> AxAccessMode;

    fn set_deadline(&mut self, deadline: Option<Instant>);

    fn list_windows(
        &mut self,
        runner: &dyn ExternalRunner,
    ) -> Result<Vec<AxWindowCandidate>, BridgeError>;

    fn open_window(
        &mut self,
        runner: &dyn ExternalRunner,
        window_id: &str,
    ) -> Result<AxWindowCandidate, BridgeError>;

    fn node_meta(&mut self, node: AxNodeId) -> Result<AxNodeMeta, BridgeError>;

    fn children_count(&mut self, node: AxNodeId) -> Result<usize, BridgeError>;

    fn children_range(
        &mut self,
        node: AxNodeId,
        start: usize,
        max_len: usize,
    ) -> Result<Vec<AxNodeId>, BridgeError>;

    fn set_value(&mut self, node: AxNodeId, text: &str) -> Result<(), BridgeError>;

    fn set_focused(&mut self, node: AxNodeId) -> Result<(), BridgeError>;

    fn replace_range_with_text(
        &mut self,
        node: AxNodeId,
        utf16_start: usize,
        utf16_len: usize,
        text: &str,
    ) -> Result<(), BridgeError>;

    fn press(&mut self, node: AxNodeId) -> Result<(), BridgeError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModeVerdict {
    VerifiedDot,
    Codex,
    Unverified,
}

#[derive(Debug, Clone)]
struct BarControl {
    node: AxNodeId,
    meta: AxNodeMeta,
    bar_ancestors: Vec<AxNodeId>,
}

#[derive(Debug, Default)]
struct ShellScan {
    visits: usize,
    budget_exhausted: bool,
    saw_codex_mode: bool,
    saw_dot_mode: bool,
    has_generating_indicator: bool,
    conversation_roots: Vec<AxNodeId>,
    composers: Vec<BarControl>,
    send_buttons: Vec<BarControl>,
}

impl ShellScan {
    fn mode_verdict(&self) -> ModeVerdict {
        if self.saw_codex_mode {
            ModeVerdict::Codex
        } else if self.saw_dot_mode && !self.budget_exhausted {
            ModeVerdict::VerifiedDot
        } else {
            ModeVerdict::Unverified
        }
    }

    fn ambiguous_conversation(&self) -> bool {
        self.conversation_roots.len() >= 2
    }

    fn same_bar_send_buttons<'a>(&'a self, comp: &BarControl) -> Vec<&'a BarControl> {
        self.send_buttons
            .iter()
            .filter(|b| {
                b.bar_ancestors
                    .iter()
                    .any(|anc| comp.bar_ancestors.contains(anc))
            })
            .collect()
    }
}

struct LiveTarget {
    comp: BarControl,
    send: BarControl,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ComposerBlankState {
    Blank { replace_utf16_len: usize },
    NonEmpty,
}

fn is_conversation_container(meta: &AxNodeMeta) -> bool {
    if !matches!(meta.role.as_str(), "AXGroup" | "AXScrollArea") {
        return false;
    }
    if meta.dom_classes.iter().any(|c| c == "messages-scroll") {
        return true;
    }
    for s in [meta.title.trim(), meta.description.trim()] {
        if s == "对话"
            || s.eq_ignore_ascii_case("conversation")
            || s.eq_ignore_ascii_case("messages")
        {
            return true;
        }
    }
    false
}

fn is_editable_control(meta: &AxNodeMeta) -> bool {
    matches!(
        meta.role.as_str(),
        "AXTextArea" | "AXTextField" | "AXSearchField" | "AXComboBox"
    ) || meta.dom_classes.iter().any(|c| c == "ProseMirror")
}

fn is_send_button_label(raw: &str) -> bool {
    let low = raw.trim().to_ascii_lowercase();
    matches!(
        low.as_str(),
        "send" | "send message" | "发送" | "发送消息" | "发送提示"
    )
}

fn is_stop_button_label(raw: &str) -> bool {
    let low = raw.trim().to_ascii_lowercase();
    matches!(
        low.as_str(),
        "stop" | "stop generating" | "stop streaming" | "停止" | "停止生成"
    )
}

fn collect_bar_ancestors(ancestors: &[(AxNodeId, String)]) -> Vec<AxNodeId> {
    ancestors
        .iter()
        .rev()
        .take(2)
        .filter(|(_, role)| role == "AXGroup")
        .map(|(id, _)| *id)
        .collect()
}

fn scan_shell_node(
    sess: &mut dyn AxSession,
    node: AxNodeId,
    depth: usize,
    ancestors: &mut Vec<(AxNodeId, String)>,
    visited: &mut HashSet<AxNodeId>,
    scan: &mut ShellScan,
) -> Result<(), BridgeError> {
    if !visited.insert(node) {
        return Ok(());
    }
    if scan.visits >= MAX_SHELL_VISITS {
        scan.budget_exhausted = true;
        return Ok(());
    }
    scan.visits += 1;
    let meta = sess.node_meta(node)?;

    if is_conversation_container(&meta) {
        scan.conversation_roots.push(node);
        return Ok(());
    }

    if is_editable_control(&meta) {
        if meta.enabled != Some(false)
            && meta.role == "AXTextArea"
            && meta.dom_classes.iter().any(|c| c == "ProseMirror")
        {
            scan.composers.push(BarControl {
                node,
                meta,
                bar_ancestors: collect_bar_ancestors(ancestors),
            });
        }
        return Ok(());
    }

    if matches!(
        meta.role.as_str(),
        "AXPopUpButton" | "AXMenuButton" | "AXButton"
    ) {
        for lbl in [meta.title.as_str(), meta.description.as_str()] {
            let low = lbl.to_ascii_lowercase();
            if lbl.contains("当前模式：Codex") || low.contains("current mode: codex") {
                scan.saw_codex_mode = true;
            } else if lbl.contains("当前模式：ChatGPT")
                || low.contains("current mode: chatgpt")
                || lbl.contains("当前模式：Dot")
                || low.contains("current mode: dot")
            {
                scan.saw_dot_mode = true;
            }
        }
    }

    if meta.role == "AXButton" {
        if is_send_button_label(&meta.title) || is_send_button_label(&meta.description) {
            scan.send_buttons.push(BarControl {
                node,
                meta: meta.clone(),
                bar_ancestors: collect_bar_ancestors(ancestors),
            });
        }
        if meta.enabled == Some(true)
            && (is_stop_button_label(&meta.title) || is_stop_button_label(&meta.description))
        {
            scan.has_generating_indicator = true;
        }
    }

    if meta.enabled != Some(false)
        && (is_typing_indicator_label(&meta.title)
            || is_typing_indicator_label(&meta.description)
            || meta.value.as_deref().is_some_and(is_typing_indicator_label))
    {
        scan.has_generating_indicator = true;
    }

    let count = sess.children_count(node)?;
    if count == 0 {
        return Ok(());
    }
    if depth >= MAX_DEPTH {
        scan.budget_exhausted = true;
        return Ok(());
    }
    let children = sess.children_range(node, 0, count)?;
    ancestors.push((node, meta.role));
    for child in children.into_iter().rev() {
        scan_shell_node(sess, child, depth + 1, ancestors, visited, scan)?;
    }
    ancestors.pop();
    Ok(())
}

fn inspect_window_controls(
    sess: &mut dyn AxSession,
    win_node: AxNodeId,
) -> Result<ShellScan, BridgeError> {
    let mut scan = ShellScan::default();
    let mut ancestors = Vec::with_capacity(MAX_DEPTH + 1);
    let mut visited = HashSet::new();
    scan_shell_node(sess, win_node, 0, &mut ancestors, &mut visited, &mut scan)?;
    Ok(scan)
}

fn classify_composer_blank(comp: &AxNodeMeta, send_enabled: Option<bool>) -> ComposerBlankState {
    let raw = comp.value.as_deref().unwrap_or("");
    if raw.is_empty() {
        return ComposerBlankState::Blank {
            replace_utf16_len: 0,
        };
    }
    if send_enabled == Some(false) {
        let trimmed = raw.trim();
        let matches_ph = is_known_placeholder(trimmed)
            || comp
                .placeholder
                .as_deref()
                .is_some_and(|p| !p.trim().is_empty() && trimmed == p.trim());
        if matches_ph {
            return ComposerBlankState::Blank {
                replace_utf16_len: raw.encode_utf16().count(),
            };
        }
    }
    ComposerBlankState::NonEmpty
}

fn resolve_unique_controls(scan: &ShellScan) -> Result<LiveTarget, BridgeError> {
    let comp = match scan.composers.len() {
        0 => {
            return Err(ax_err(
                "DOT_COMPOSER_NOT_FOUND",
                "Dot ProseMirror composer not found",
            ));
        }
        1 => scan.composers[0].clone(),
        n => {
            return Err(ax_err(
                "DOT_COMPOSER_AMBIGUOUS",
                format!("found {n} ProseMirror composers"),
            ));
        }
    };
    let same_bar = scan.same_bar_send_buttons(&comp);
    let send = match same_bar.len() {
        0 => {
            return Err(ax_err(
                "DOT_COMPOSER_NOT_FOUND",
                "same-bar Send button not found",
            ));
        }
        1 => same_bar[0].clone(),
        n => {
            return Err(ax_err(
                "DOT_COMPOSER_AMBIGUOUS",
                format!("found {n} Send buttons in composer bar"),
            ));
        }
    };
    Ok(LiveTarget { comp, send })
}

fn reverify_live_target(
    sess: &mut dyn AxSession,
    runner: &dyn ExternalRunner,
    wid: &str,
    expected_comp: AxNodeId,
    expected_send: AxNodeId,
) -> Result<LiveTarget, BridgeError> {
    let win = match sess.open_window(runner, wid) {
        Ok(w) => w,
        Err(e) if e.code == "DOT_WINDOW_NOT_FOUND" => {
            return Err(ax_err(
                "DOT_COMPOSER_VERIFY_FAILED",
                "target Dot window disappeared during delivery",
            ));
        }
        Err(e) => return Err(e),
    };
    if win.minimized {
        return Err(ax_err(
            "DOT_COMPOSER_VERIFY_FAILED",
            "target Dot window minimized during delivery",
        ));
    }
    let scan = inspect_window_controls(sess, win.node)?;
    if scan.mode_verdict() != ModeVerdict::VerifiedDot || scan.ambiguous_conversation() {
        return Err(ax_err(
            "DOT_COMPOSER_VERIFY_FAILED",
            "target window mode or shell changed during delivery",
        ));
    }
    let target = resolve_unique_controls(&scan).map_err(|_| {
        ax_err(
            "DOT_COMPOSER_VERIFY_FAILED",
            "composer or Send button changed during delivery",
        )
    })?;
    if target.comp.node != expected_comp || target.send.node != expected_send {
        return Err(ax_err(
            "DOT_COMPOSER_VERIFY_FAILED",
            "composer or Send button handle changed during delivery",
        ));
    }
    Ok(target)
}

fn is_speaker_label(s: &str) -> bool {
    let t = s.trim();
    t == "你" || t.eq_ignore_ascii_case("you") || t.eq_ignore_ascii_case("dot")
}

fn is_user_article(meta: &AxNodeMeta) -> bool {
    let t = meta.title.trim();
    let d = meta.description.trim();
    t == "你" || t.eq_ignore_ascii_case("you") || d == "你" || d.eq_ignore_ascii_case("you")
}

fn is_dot_article(meta: &AxNodeMeta) -> bool {
    let t = meta.title.trim();
    let d = meta.description.trim();
    t.eq_ignore_ascii_case("dot") || d.eq_ignore_ascii_case("dot")
}

fn is_turn_item_meta(meta: &AxNodeMeta) -> bool {
    matches!(
        meta.subrole.as_str(),
        "AXDocumentArticle" | "AXTimeGroup" | "AXApplicationStatus"
    ) || is_user_article(meta)
        || is_dot_article(meta)
}

fn unwrap_message_list(
    sess: &mut dyn AxSession,
    conv_root: AxNodeId,
) -> Result<(AxNodeId, usize), BridgeError> {
    let mut cur = conv_root;
    for _ in 0..MAX_UNWRAP_LAYERS {
        let count = sess.children_count(cur)?;
        if count != 1 {
            return Ok((cur, count));
        }
        let children = sess.children_range(cur, 0, 1)?;
        let Some(&child) = children.first() else {
            return Ok((cur, 0));
        };
        let meta = sess.node_meta(child)?;
        if is_turn_item_meta(&meta) {
            return Ok((cur, count));
        }
        let is_msg_list = meta.dom_classes.iter().any(|c| c == "message-list");
        cur = child;
        if is_msg_list {
            break;
        }
    }
    let final_count = sess.children_count(cur)?;
    Ok((cur, final_count))
}

struct SubtreeTextOut {
    text: String,
    truncated: bool,
    has_typing_indicator: bool,
}

struct SubtreeCollector {
    max_nodes: usize,
    strip_turn_chrome: bool,
    visits: usize,
    truncated: bool,
    has_typing: bool,
    visited: HashSet<AxNodeId>,
    parts: Vec<String>,
}

impl SubtreeCollector {
    fn new(max_nodes: usize, strip_turn_chrome: bool) -> Self {
        Self {
            max_nodes,
            strip_turn_chrome,
            visits: 0,
            truncated: false,
            has_typing: false,
            visited: HashSet::new(),
            parts: Vec::new(),
        }
    }

    fn walk(&mut self, sess: &mut dyn AxSession, node: AxNodeId) -> Result<(), BridgeError> {
        if !self.visited.insert(node) {
            return Ok(());
        }
        if self.visits >= self.max_nodes {
            self.truncated = true;
            return Ok(());
        }
        self.visits += 1;
        let meta = sess.node_meta(node)?;

        if self.strip_turn_chrome {
            if meta.subrole == "AXTimeGroup" {
                return Ok(());
            }
            if meta.role == "AXHeading"
                && (is_speaker_label(&meta.title) || is_speaker_label(&meta.description))
            {
                return Ok(());
            }
            if meta.role == "AXButton" {
                return Ok(());
            }
        } else if is_typing_indicator_label(&meta.title)
            || is_typing_indicator_label(&meta.description)
            || meta.value.as_deref().is_some_and(is_typing_indicator_label)
        {
            self.has_typing = true;
        }

        if meta.role == "AXStaticText" {
            if let Some(v) = meta.value
                && !v.is_empty()
            {
                self.parts.push(v);
            }
            return Ok(());
        }

        let count = sess.children_count(node)?;
        if count == 0 {
            return Ok(());
        }
        let children = sess.children_range(node, 0, count)?;
        for child in children {
            self.walk(sess, child)?;
            if self.truncated {
                break;
            }
        }
        Ok(())
    }
}

fn extract_article_text(
    sess: &mut dyn AxSession,
    article: AxNodeId,
    max_nodes: usize,
    strip_turn_chrome: bool,
) -> Result<SubtreeTextOut, BridgeError> {
    let mut collector = SubtreeCollector::new(max_nodes, strip_turn_chrome);
    collector.walk(sess, article)?;
    Ok(SubtreeTextOut {
        text: rejoin_split_brackets(&collector.parts),
        truncated: collector.truncated,
        has_typing_indicator: collector.has_typing,
    })
}

fn user_turn_matches_task(text: &str, task_id: &str) -> bool {
    let start_a = task_start_anchor(task_id);
    let end_a = task_end_anchor(task_id);
    text.contains(&start_a) && (text.contains(&end_a) || text.trim_end().ends_with("..."))
}

fn probe_user_turn_anchored(
    sess: &mut dyn AxSession,
    runner: &dyn ExternalRunner,
    wid: &str,
    task_id: &str,
) -> Result<bool, BridgeError> {
    let win = sess.open_window(runner, wid)?;
    let scan = inspect_window_controls(sess, win.node)?;
    let [conv_root] = scan.conversation_roots.as_slice() else {
        return Ok(false);
    };
    let (list_node, total_count) = unwrap_message_list(sess, *conv_root)?;
    let mut cursor_end = total_count;
    let mut scanned = 0usize;
    while cursor_end > 0 && scanned < MAX_TAIL_ITEMS {
        let batch_len = TAIL_BATCH_SIZE
            .min(cursor_end)
            .min(MAX_TAIL_ITEMS - scanned);
        let start = cursor_end - batch_len;
        let items = sess.children_range(list_node, start, batch_len)?;
        cursor_end = start;
        scanned += items.len();
        for item in items.into_iter().rev() {
            let meta = sess.node_meta(item)?;
            if is_user_article(&meta) {
                let out = extract_article_text(sess, item, MAX_TURN_SUBTREE_NODES, true)?;
                if user_turn_matches_task(&out.text, task_id) {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

/// Select the unique visible Dot window using the native Accessibility backend.
pub fn select_dot_window_ax(
    ax: &dyn AxBackend,
    runner: &dyn ExternalRunner,
    cfg: &BridgeConfig,
) -> Result<String, BridgeError> {
    let mut sess = ax.open_session(cfg, AxAccessMode::ReadOnly)?;
    let windows = sess.list_windows(runner)?;
    let needle = cfg.dot_window_title.to_ascii_lowercase();
    let mut matches: Vec<String> = windows
        .into_iter()
        .filter(|w| {
            !w.minimized
                && !w.window_id.is_empty()
                && !w.window_id.eq_ignore_ascii_case("none")
                && w.title.to_ascii_lowercase().contains(&needle)
        })
        .map(|w| w.window_id)
        .collect();
    match matches.len() {
        0 => Err(ax_err(
            "DOT_WINDOW_NOT_FOUND",
            "no visible Dot window found",
        )),
        1 => Ok(matches.remove(0)),
        n => Err(ax_err(
            "DOT_WINDOW_AMBIGUOUS",
            format!("found {n} matching windows"),
        )),
    }
}

/// Perform a 100% read-only deep structural health inspection of a Dot window.
pub fn inspect_dot_window_health_ax(
    ax: &dyn AxBackend,
    runner: &dyn ExternalRunner,
    cfg: &BridgeConfig,
    wid: &str,
) -> Result<DotWindowHealth, BridgeError> {
    let mut sess = ax.open_session(cfg, AxAccessMode::ReadOnly)?;
    let win = sess.open_window(runner, wid)?;
    let scan = inspect_window_controls(&mut *sess, win.node)?;

    let mode_verified = !win.minimized
        && scan.mode_verdict() == ModeVerdict::VerifiedDot
        && !scan.ambiguous_conversation();
    let composer_found = scan.composers.len() == 1;
    let same_bar_sends = if composer_found {
        scan.same_bar_send_buttons(&scan.composers[0]).len()
    } else {
        0
    };
    let send_button_found = composer_found && same_bar_sends == 1;

    let (message_list_found, message_list_count, tail_slice_sampled) =
        if scan.conversation_roots.len() == 1 {
            let (list_node, count) = unwrap_message_list(&mut *sess, scan.conversation_roots[0])?;
            let sample_len = count.min(DOCTOR_TAIL_SAMPLE);
            let start = count.saturating_sub(sample_len);
            let sampled = if sample_len > 0 {
                sess.children_range(list_node, start, sample_len)?.len()
            } else {
                0
            };
            (true, count, sampled)
        } else {
            (false, 0, 0)
        };

    let diagnostic_code = if !mode_verified {
        Some("DOT_WINDOW_MISMATCH")
    } else if scan.composers.len() >= 2 || same_bar_sends >= 2 {
        Some("DOT_COMPOSER_AMBIGUOUS")
    } else if !composer_found || !send_button_found {
        Some("DOT_COMPOSER_NOT_FOUND")
    } else if !message_list_found {
        Some("DOT_CONVERSATION_NOT_FOUND")
    } else {
        None
    };

    Ok(DotWindowHealth {
        window_id: wid.to_string(),
        mode_verified,
        composer_found,
        send_button_found,
        message_list_found,
        message_list_count,
        tail_slice_sampled,
        diagnostic_code,
    })
}

/// Deliver a rendered prompt to Dot with stepwise verification, safe fallback, and
/// post-press `DOT_DELIVERY_UNCERTAIN` closure.
pub fn deliver_prompt_to_dot_ax(
    ax: &dyn AxBackend,
    runner: &dyn ExternalRunner,
    cfg: &BridgeConfig,
    wid: &str,
    task_id: &str,
    rendered_prompt: &str,
) -> Result<(), BridgeError> {
    let mut sess = ax.open_session(cfg, AxAccessMode::Interactive)?;

    // Step 1: initial check (with up to 2 x 80ms wait if cold AXWebArea has neither composer nor mode control)
    let mut win = sess.open_window(runner, wid)?;
    let mut scan = inspect_window_controls(&mut *sess, win.node)?;
    for _ in 0..2 {
        if !scan.composers.is_empty() || scan.saw_dot_mode || scan.saw_codex_mode {
            break;
        }
        runner.sleep(Duration::from_millis(80));
        win = sess.open_window(runner, wid)?;
        scan = inspect_window_controls(&mut *sess, win.node)?;
    }

    if win.minimized
        || scan.mode_verdict() != ModeVerdict::VerifiedDot
        || scan.ambiguous_conversation()
    {
        return Err(ax_err(
            "DOT_WINDOW_MISMATCH",
            "window is not a verified active Dot chat",
        ));
    }
    let init = resolve_unique_controls(&scan)?;
    if matches!(
        classify_composer_blank(&init.comp.meta, init.send.meta.enabled),
        ComposerBlankState::NonEmpty
    ) {
        return Err(ax_err(
            "DOT_DRAFT_NOT_EMPTY",
            "refusing to overwrite existing draft",
        ));
    }
    let comp_id = init.comp.node;
    let send_id = init.send.node;
    let expected = normalize_ws_tokens(rendered_prompt);

    // Step 2: primary set_value + bounded Send-enable polling
    sess.set_value(comp_id, rendered_prompt)?;
    runner.sleep(Duration::from_millis(30));
    let mut live = reverify_live_target(&mut *sess, runner, wid, comp_id, send_id)?;
    let actual_norm = normalize_ws_tokens(live.comp.meta.value.as_deref().unwrap_or(""));

    let mut need_branch_3a = false;
    let mut need_branch_3b = false;

    if actual_norm == expected {
        if live.send.meta.enabled != Some(true) {
            for _ in 0..3 {
                runner.sleep(Duration::from_millis(40));
                live = reverify_live_target(&mut *sess, runner, wid, comp_id, send_id)?;
                let latest = normalize_ws_tokens(live.comp.meta.value.as_deref().unwrap_or(""));
                if latest != expected {
                    return Err(ax_err(
                        "DOT_COMPOSER_VERIFY_FAILED",
                        "composer text drifted while awaiting Send enablement; zero clicks",
                    ));
                }
                if live.send.meta.enabled == Some(true) {
                    break;
                }
            }
            if live.send.meta.enabled != Some(true) {
                need_branch_3b = true;
            }
        }
    } else if matches!(
        classify_composer_blank(&live.comp.meta, live.send.meta.enabled),
        ComposerBlankState::Blank { .. }
    ) {
        need_branch_3a = true;
    } else {
        return Err(ax_err(
            "DOT_COMPOSER_VERIFY_FAILED",
            format!(
                "composer text mismatch ({} vs {} normalized bytes); zero clicks",
                actual_norm.len(),
                expected.len()
            ),
        ));
    }

    // Step 3A: set_value readback stayed empty/placeholder -> single verified focus + replace fallback
    if need_branch_3a {
        runner.sleep(Duration::from_millis(20));
        let pre_focus = reverify_live_target(&mut *sess, runner, wid, comp_id, send_id)?;
        if !matches!(
            classify_composer_blank(&pre_focus.comp.meta, pre_focus.send.meta.enabled),
            ComposerBlankState::Blank { .. }
        ) {
            return Err(ax_err(
                "DOT_PARTIAL_WRITE",
                "composer unexpectedly non-empty before focus fallback",
            ));
        }
        sess.set_focused(comp_id)?;
        let post_focus = reverify_live_target(&mut *sess, runner, wid, comp_id, send_id)?;
        let ComposerBlankState::Blank { replace_utf16_len } =
            classify_composer_blank(&post_focus.comp.meta, post_focus.send.meta.enabled)
        else {
            return Err(ax_err(
                "DOT_PARTIAL_WRITE",
                "composer unexpectedly non-empty after focus",
            ));
        };
        sess.replace_range_with_text(comp_id, 0, replace_utf16_len, rendered_prompt)?;
        runner.sleep(Duration::from_millis(40));
    }

    // Step 3B: text matched expected but Send remained disabled -> verified clear + focus + replace
    if need_branch_3b {
        let pre_clear = reverify_live_target(&mut *sess, runner, wid, comp_id, send_id)?;
        let latest = normalize_ws_tokens(pre_clear.comp.meta.value.as_deref().unwrap_or(""));
        if latest != expected {
            return Err(ax_err(
                "DOT_COMPOSER_VERIFY_FAILED",
                "composer text drifted before clear fallback; zero clears and zero clicks",
            ));
        }
        if pre_clear.send.meta.enabled != Some(true) {
            sess.set_value(comp_id, "")?;
            let post_clear = reverify_live_target(&mut *sess, runner, wid, comp_id, send_id)?;
            if !matches!(
                classify_composer_blank(&post_clear.comp.meta, post_clear.send.meta.enabled),
                ComposerBlankState::Blank { .. }
            ) {
                return Err(ax_err(
                    "DOT_PARTIAL_WRITE",
                    "composer not blank after clear fallback",
                ));
            }
            sess.set_focused(comp_id)?;
            let post_focus = reverify_live_target(&mut *sess, runner, wid, comp_id, send_id)?;
            let ComposerBlankState::Blank { replace_utf16_len } =
                classify_composer_blank(&post_focus.comp.meta, post_focus.send.meta.enabled)
            else {
                return Err(ax_err(
                    "DOT_PARTIAL_WRITE",
                    "composer unexpectedly non-empty after focus in clear fallback",
                ));
            };
            sess.replace_range_with_text(comp_id, 0, replace_utf16_len, rendered_prompt)?;
            runner.sleep(Duration::from_millis(40));
        }
    }

    // Step 4: final pre-press atomic full-text + enabled Send reverify
    let pre_press = reverify_live_target(&mut *sess, runner, wid, comp_id, send_id)?;
    let final_norm = normalize_ws_tokens(pre_press.comp.meta.value.as_deref().unwrap_or(""));
    if final_norm != expected {
        return Err(ax_err(
            "DOT_COMPOSER_VERIFY_FAILED",
            format!(
                "pre-press text mismatch ({} vs {} normalized bytes); zero clicks",
                final_norm.len(),
                expected.len()
            ),
        ));
    }
    if pre_press.send.meta.enabled != Some(true) {
        return Err(ax_err(
            "DOT_COMPOSER_VERIFY_FAILED",
            "Send button not enabled before press; zero clicks",
        ));
    }

    // Step 5: single press with 3s deadline + post-press DOT_DELIVERY_UNCERTAIN closure
    sess.set_deadline(Some(Instant::now() + Duration::from_millis(3_000)));
    if let Err(pe) = sess.press(send_id) {
        sess.set_deadline(None);
        return Err(ax_err(
            "DOT_DELIVERY_UNCERTAIN",
            format!(
                "press IPC failed ({}); delivery uncertain; zero auto-resend",
                pe.code
            ),
        ));
    }

    for attempt in 0..10 {
        runner.sleep(Duration::from_millis(if attempt == 0 { 50 } else { 100 }));
        match probe_user_turn_anchored(&mut *sess, runner, wid, task_id) {
            Ok(true) => {
                sess.set_deadline(None);
                return Ok(());
            }
            Ok(false) => {}
            Err(pe) => {
                sess.set_deadline(None);
                return Err(ax_err(
                    "DOT_DELIVERY_UNCERTAIN",
                    format!(
                        "post-press anchor probe failed ({}); delivery uncertain; zero auto-resend",
                        pe.code
                    ),
                ));
            }
        }
    }

    sess.set_deadline(None);
    Err(ax_err(
        "DOT_DELIVERY_UNCERTAIN",
        "anchors missing after Send; zero auto-resend",
    ))
}

/// Read the Dot reply for a specific task turn using 100% ReadOnly reverse tail pagination.
pub fn read_turn_dot_reply_once_ax(
    ax: &dyn AxBackend,
    runner: &dyn ExternalRunner,
    cfg: &BridgeConfig,
    wid: &str,
    task_id: &str,
) -> Result<TurnReplyPoll, BridgeError> {
    let mut sess = ax.open_session(cfg, AxAccessMode::ReadOnly)?;
    let win = sess.open_window(runner, wid)?;
    let scan = inspect_window_controls(&mut *sess, win.node)?;
    if scan.has_generating_indicator {
        return Ok(TurnReplyPoll::Generating);
    }
    let [conv_root] = scan.conversation_roots.as_slice() else {
        return Ok(TurnReplyPoll::NotFound);
    };
    let (list_node, total_count) = unwrap_message_list(&mut *sess, *conv_root)?;
    if total_count == 0 {
        return Ok(TurnReplyPoll::NotFound);
    }

    let mut cursor_end = total_count;
    let mut scanned = 0usize;
    let mut checked_tail_status = false;
    let mut dot_bubbles_rev: Vec<AxNodeId> = Vec::new();
    let mut found_target = false;

    while cursor_end > 0 && scanned < MAX_TAIL_ITEMS && !found_target {
        let batch_len = TAIL_BATCH_SIZE
            .min(cursor_end)
            .min(MAX_TAIL_ITEMS - scanned);
        let start = cursor_end - batch_len;
        let items = sess.children_range(list_node, start, batch_len)?;
        cursor_end = start;
        scanned += items.len();

        for item in items.into_iter().rev() {
            let meta = sess.node_meta(item)?;
            if !checked_tail_status {
                checked_tail_status = true;
                if meta.subrole == "AXApplicationStatus" {
                    let st =
                        extract_article_text(&mut *sess, item, MAX_STATUS_SUBTREE_NODES, false)?;
                    if st.has_typing_indicator || is_typing_indicator_label(&st.text) {
                        return Ok(TurnReplyPoll::Generating);
                    }
                    continue;
                }
            }
            if is_dot_article(&meta) {
                dot_bubbles_rev.push(item);
            } else if is_user_article(&meta) {
                let out = extract_article_text(&mut *sess, item, MAX_TURN_SUBTREE_NODES, true)?;
                if user_turn_matches_task(&out.text, task_id) {
                    found_target = true;
                    break;
                }
                // A newer user turn sits after our target turn; discard dots belonging to that newer turn.
                dot_bubbles_rev.clear();
            }
        }
    }

    if !found_target || dot_bubbles_rev.is_empty() {
        return Ok(TurnReplyPoll::NotFound);
    }

    dot_bubbles_rev.reverse();
    let last_pos = dot_bubbles_rev.len() - 1;
    let mut bubble_texts = Vec::new();
    for (pos, dot_id) in dot_bubbles_rev.into_iter().enumerate() {
        let out = extract_article_text(&mut *sess, dot_id, MAX_TURN_SUBTREE_NODES, true)?;
        if out.truncated {
            if pos == last_pos {
                return Ok(TurnReplyPoll::Truncated);
            }
            continue;
        }
        if !out.text.trim().is_empty() {
            bubble_texts.push(out.text);
        }
    }

    let norm = normalize_text(&bubble_texts.join("\n"));
    Ok(if norm.is_empty() {
        TurnReplyPoll::NotFound
    } else {
        TurnReplyPoll::Ready(norm)
    })
}
