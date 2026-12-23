use std::collections::BTreeSet;
use std::time::Duration;

use crate::chat_target::{append_identifier_to_draft, verify_rich_readback};
use crate::subprocess::Clock;

/// `kCGWindowListOptionOnScreenOnly (1 << 0) | kCGWindowListOptionExcludeDesktopElements (1 << 4)`
pub const K_CG_WINDOW_LIST_OPTS: u32 = (1 << 0) | (1 << 4);
pub const FOCUS_SETTLE_TIMEOUT: Duration = Duration::from_millis(150);
pub const RICH_POLL_STEP: Duration = Duration::from_millis(25);
pub const RICH_POLL_TIMEOUT: Duration = Duration::from_millis(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PidIdentity {
    ConfirmedOrca,
    ConfirmedExitedOrOther,
    Unknown,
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

pub trait RichPillAxOps {
    fn request_focus_and_end(&mut self, end_utf16: isize);
    fn is_editor_focused_at_end(&mut self, end_utf16: isize) -> bool;
    fn verify_db_and_unchanged_value(&mut self) -> Result<(), &'static str>;
    fn is_target_window_focused(&mut self) -> bool;
    fn send_keystrokes(&mut self, suffix: &str) -> Result<(), &'static str>;
    fn read_current_value(&mut self) -> Result<String, &'static str>;
}

pub fn execute_rich_pill_append(
    raw_before: &str,
    identifier: &str,
    clock: &dyn Clock,
    ops: &mut dyn RichPillAxOps,
) -> Result<(), &'static str> {
    let (_, suffix) = append_identifier_to_draft(raw_before, identifier);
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
        clock.sleep(RICH_POLL_STEP);
    }
    ops.verify_db_and_unchanged_value()?;
    if !ops.is_target_window_focused() || !ops.is_editor_focused_at_end(end) {
        return Err("rich_draft_preserve_guard");
    }
    ops.send_keystrokes(&suffix)?;
    let poll_end = clock.now_instant() + RICH_POLL_TIMEOUT;
    loop {
        if let Ok(after) = ops.read_current_value()
            && verify_rich_readback(raw_before, &after, &suffix)
        {
            return Ok(());
        }
        if clock.now_instant() >= poll_end {
            return Err("write_unconfirmed");
        }
        clock.sleep(RICH_POLL_STEP);
    }
}
