use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use crate::protocol::{AxChannelStatusV1, Clock, ComposerInspectionV1, MAX_COMPOSER_APPEND_BYTES};

/// `kCGWindowListOptionOnScreenOnly (1 << 0) | kCGWindowListOptionExcludeDesktopElements (1 << 4)`
pub const K_CG_WINDOW_LIST_OPTS: u32 = (1 << 0) | (1 << 4);
pub const FOCUS_SETTLE_TIMEOUT: Duration = Duration::from_millis(150);
pub const READBACK_POLL_TIMEOUT: Duration = Duration::from_millis(300);
pub const POLL_STEP: Duration = Duration::from_millis(25);
pub const KNOWN_PILL_ROLES: &[&str] = &["AXButton", "AXMenuButton", "AXLink", "AXImage"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftStructure {
    PlainTextVerified,
    RichWithPills,
    UnverifiedOrComplex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PidIdentity {
    ConfirmedOrca,
    ConfirmedExitedOrOther,
    Unknown,
}

fn is_forbidden_unicode_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{0085}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
    )
}

pub fn validate_composer_append_text(raw: &str) -> Result<&str, &'static str> {
    if raw.is_empty() || raw.len() > MAX_COMPOSER_APPEND_BYTES {
        return Err("invalid_params");
    }
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) || raw.chars().any(is_forbidden_unicode_char) {
        return Err("invalid_params");
    }
    Ok(raw)
}

pub fn select_orca_pid_from_candidates(
    expected_pid: Option<i32>,
    visible_pids: &BTreeSet<i32>,
    mut classify: impl FnMut(i32) -> PidIdentity,
) -> Result<i32, &'static str> {
    if let Some(p) = expected_pid {
        match classify(p) {
            PidIdentity::ConfirmedOrca => {
                return if visible_pids.contains(&p) {
                    Ok(p)
                } else {
                    Err("orca_not_running")
                };
            }
            PidIdentity::Unknown => return Err("orca_not_running"),
            PidIdentity::ConfirmedExitedOrOther => {}
        }
    }
    let matched: Vec<i32> = visible_pids
        .iter()
        .copied()
        .filter(|&p| classify(p) == PidIdentity::ConfirmedOrca)
        .collect();
    match matched.as_slice() {
        [] => Err("orca_not_running"),
        [only] => Ok(*only),
        _ => Err("ambiguous_orca_window"),
    }
}

pub fn classify_editor_children(
    raw_value: &str,
    inline_child_roles: &[&str],
    truncated: bool,
    read_error: bool,
) -> DraftStructure {
    if truncated || read_error {
        return DraftStructure::UnverifiedOrComplex;
    }
    let mut has_pill = false;
    for &role in inline_child_roles {
        if role == "AXStaticText" {
            continue;
        }
        if KNOWN_PILL_ROLES.contains(&role) {
            has_pill = true;
            continue;
        }
        return DraftStructure::UnverifiedOrComplex;
    }
    if has_pill || raw_value.contains('\u{fffc}') {
        DraftStructure::RichWithPills
    } else {
        DraftStructure::PlainTextVerified
    }
}

pub fn normalize_ax_label(raw: &str) -> String {
    raw.trim().trim_end_matches(['.', '…']).trim().to_string()
}

pub fn extract_clean_plain_draft(
    raw_value: &str,
    num_chars: Option<isize>,
    placeholder: Option<&str>,
    static_texts: &[String],
) -> String {
    if raw_value.is_empty() || (raw_value == "\n" && static_texts.iter().all(|s| s.is_empty())) {
        return String::new();
    }
    if num_chars == Some(0) {
        if raw_value.trim().is_empty() {
            return String::new();
        }
        if let Some(ph) = placeholder
            && !ph.trim().is_empty()
            && normalize_ax_label(raw_value) == normalize_ax_label(ph)
        {
            return String::new();
        }
    }
    raw_value.to_string()
}

pub fn append_text_to_draft(
    existing: &str,
    text: &str,
    ensure_leading_space: bool,
) -> (String, String) {
    if existing.is_empty() {
        (text.to_string(), text.to_string())
    } else if ensure_leading_space
        && !existing.chars().last().is_some_and(char::is_whitespace)
        && !text.chars().next().is_some_and(char::is_whitespace)
    {
        (format!("{existing} {text}"), format!(" {text}"))
    } else {
        (format!("{existing}{text}"), text.to_string())
    }
}

pub fn encode_char_utf16_units(ch: char) -> ([u16; 2], usize) {
    let mut buf = [0u16; 2];
    let len = ch.encode_utf16(&mut buf).len();
    (buf, len)
}

pub fn verify_plain_readback(actual: &str, expected_full: &str) -> bool {
    actual == expected_full
}

pub fn verify_rich_readback(raw_before: &str, actual_after: &str, suffix: &str) -> bool {
    actual_after.len() == raw_before.len() + suffix.len()
        && actual_after.starts_with(raw_before)
        && actual_after.ends_with(suffix)
}

pub trait RichPillAxOps {
    fn request_focus_and_end(&mut self, end_utf16: isize);
    fn is_editor_focused_at_end(&mut self, end_utf16: isize) -> bool;
    fn verify_db_and_unchanged_value(&mut self) -> Result<(), &'static str>;
    fn is_target_window_focused(&mut self) -> bool;
    fn is_editor_focused(&mut self) -> bool;
    fn send_char_keystroke(&mut self, ch: char) -> Result<(), &'static str>;
    fn read_current_value(&mut self) -> Result<String, &'static str>;
}

pub fn execute_rich_pill_append(
    raw_before: &str,
    suffix: &str,
    clock: &dyn Clock,
    ops: &mut dyn RichPillAxOps,
) -> Result<(), &'static str> {
    let end = isize::try_from(raw_before.encode_utf16().count())
        .map_err(|_| "rich_draft_preserve_guard")?;
    let settle_deadline = clock.now_instant() + FOCUS_SETTLE_TIMEOUT;
    ops.request_focus_and_end(end);
    loop {
        let ready = ops.is_editor_focused_at_end(end);
        let now = clock.now_instant();
        if ready {
            if now > settle_deadline {
                return Err("rich_draft_preserve_guard");
            }
            break;
        }
        if now >= settle_deadline {
            return Err("rich_draft_preserve_guard");
        }
        clock.sleep(POLL_STEP);
    }

    ops.verify_db_and_unchanged_value()?;

    // Second read-only check before the very first keystroke: both window focus and
    // zero-length end-of-draft selection must still hold.
    if !ops.is_target_window_focused() || !ops.is_editor_focused_at_end(end) {
        return Err("rich_draft_preserve_guard");
    }

    for (idx, ch) in suffix.chars().enumerate() {
        if idx >= 1 && (!ops.is_target_window_focused() || !ops.is_editor_focused()) {
            return Err("write_unconfirmed");
        }
        ops.send_char_keystroke(ch)?;
    }

    let poll_deadline = clock.now_instant() + READBACK_POLL_TIMEOUT;
    loop {
        let current = ops.read_current_value();
        let now = clock.now_instant();
        if let Ok(after) = current
            && verify_rich_readback(raw_before, &after, suffix)
        {
            return if now <= poll_deadline {
                Ok(())
            } else {
                Err("write_unconfirmed")
            };
        }
        if now >= poll_deadline {
            return Err("write_unconfirmed");
        }
        clock.sleep(POLL_STEP);
    }
}

pub fn poll_plain_readback(
    clock: &dyn Clock,
    expected_full: &str,
    mut read_value: impl FnMut() -> Result<String, &'static str>,
) -> Result<(), &'static str> {
    let poll_deadline = clock.now_instant() + READBACK_POLL_TIMEOUT;
    loop {
        let current = read_value();
        let now = clock.now_instant();
        if let Ok(after) = current
            && verify_plain_readback(&after, expected_full)
        {
            return if now <= poll_deadline {
                Ok(())
            } else {
                Err("write_unconfirmed")
            };
        }
        if now >= poll_deadline {
            return Err("write_unconfirmed");
        }
        clock.sleep(POLL_STEP);
    }
}

pub trait ComposerAxBackend: Send + Sync {
    fn status(&self, expected_pid: Option<i32>) -> AxChannelStatusV1;
    fn inspect_composer(
        &self,
        user_data_dir: &Path,
        expected_pid: Option<i32>,
        clock: &dyn Clock,
    ) -> Result<ComposerInspectionV1, &'static str>;
    fn append_to_composer(
        &self,
        user_data_dir: &Path,
        expected_pid: Option<i32>,
        text: &str,
        ensure_leading_space: bool,
        clock: &dyn Clock,
    ) -> Result<ComposerInspectionV1, &'static str>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct UnsupportedAxBackend;

impl ComposerAxBackend for UnsupportedAxBackend {
    fn status(&self, _expected_pid: Option<i32>) -> AxChannelStatusV1 {
        AxChannelStatusV1 {
            supported: false,
            trusted: false,
            orca_running: false,
            error_code: Some("unsupported_platform".to_string()),
        }
    }

    fn inspect_composer(
        &self,
        _user_data_dir: &Path,
        _expected_pid: Option<i32>,
        _clock: &dyn Clock,
    ) -> Result<ComposerInspectionV1, &'static str> {
        Err("unsupported_platform")
    }

    fn append_to_composer(
        &self,
        _user_data_dir: &Path,
        _expected_pid: Option<i32>,
        _text: &str,
        _ensure_leading_space: bool,
        _clock: &dyn Clock,
    ) -> Result<ComposerInspectionV1, &'static str> {
        Err("unsupported_platform")
    }
}
