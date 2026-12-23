use std::collections::BTreeSet;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use linear_issues_probe::chat_ax_safety::{
    K_CG_WINDOW_LIST_OPTS, PidIdentity, RichPillAxOps, execute_rich_pill_append,
    select_orca_pid_from_candidates,
};
use linear_issues_probe::subprocess::Clock;

struct FakeClock {
    now: Mutex<Instant>,
}

impl FakeClock {
    fn new() -> Self {
        Self {
            now: Mutex::new(Instant::now()),
        }
    }
    fn advance(&self, d: Duration) {
        *self.now.lock().unwrap() += d;
    }
}

impl Clock for FakeClock {
    fn now_instant(&self) -> Instant {
        *self.now.lock().unwrap()
    }
    fn now_epoch_ms(&self) -> i64 {
        1_700_000_000_000
    }
    fn sleep(&self, d: Duration) {
        self.advance(d);
    }
}

#[test]
fn f4_cg_window_list_opts_and_pid_selection_six_branches() {
    assert_eq!(K_CG_WINDOW_LIST_OPTS, (1 << 0) | (1 << 4));

    let vis = |xs: &[i32]| xs.iter().copied().collect::<BTreeSet<i32>>();

    // 1. expected_pid ConfirmedOrca & visible -> Ok(expected)
    assert_eq!(
        select_orca_pid_from_candidates(Some(10), &vis(&[10, 20]), |p| {
            if p == 10 || p == 20 {
                PidIdentity::ConfirmedOrca
            } else {
                PidIdentity::ConfirmedExitedOrOther
            }
        }),
        Ok(10)
    );

    // 2. expected_pid ConfirmedOrca & NOT visible -> orca_not_running (no fallback to 20)
    assert_eq!(
        select_orca_pid_from_candidates(Some(10), &vis(&[20]), |p| {
            if p == 10 || p == 20 {
                PidIdentity::ConfirmedOrca
            } else {
                PidIdentity::ConfirmedExitedOrOther
            }
        }),
        Err("orca_not_running")
    );

    // 3. expected_pid Unknown -> fail-closed orca_not_running (MUST NOT fall back to 20)
    assert_eq!(
        select_orca_pid_from_candidates(Some(10), &vis(&[20]), |p| {
            if p == 10 {
                PidIdentity::Unknown
            } else {
                PidIdentity::ConfirmedOrca
            }
        }),
        Err("orca_not_running")
    );

    // 4. expected_pid ConfirmedExitedOrOther -> falls back to sole visible ConfirmedOrca
    assert_eq!(
        select_orca_pid_from_candidates(Some(10), &vis(&[20, 30]), |p| match p {
            20 => PidIdentity::ConfirmedOrca,
            _ => PidIdentity::ConfirmedExitedOrOther,
        }),
        Ok(20)
    );

    // 5. No visible ConfirmedOrca -> orca_not_running
    assert_eq!(
        select_orca_pid_from_candidates(None, &vis(&[20]), |_| PidIdentity::ConfirmedExitedOrOther),
        Err("orca_not_running")
    );

    // 6. Multiple visible ConfirmedOrca without expected_pid -> ambiguous_orca_window
    assert_eq!(
        select_orca_pid_from_candidates(None, &vis(&[20, 30]), |_| PidIdentity::ConfirmedOrca),
        Err("ambiguous_orca_window")
    );
}

struct MockRichOps<'a> {
    clock: &'a FakeClock,
    focus_requests: usize,
    keystrokes_sent: Vec<String>,
    focus_checks: usize,
    ready_on_check: Option<usize>,
    stall_on_first_check: Option<Duration>,
    second_check_ready: bool,
    window_focused: bool,
    value: String,
}

impl<'a> MockRichOps<'a> {
    fn new(clock: &'a FakeClock, initial: &str) -> Self {
        Self {
            clock,
            focus_requests: 0,
            keystrokes_sent: Vec::new(),
            focus_checks: 0,
            ready_on_check: Some(1),
            stall_on_first_check: None,
            second_check_ready: true,
            window_focused: true,
            value: initial.to_string(),
        }
    }
}

impl RichPillAxOps for MockRichOps<'_> {
    fn request_focus_and_end(&mut self, _end_utf16: isize) {
        self.focus_requests += 1;
    }
    fn is_editor_focused_at_end(&mut self, _end_utf16: isize) -> bool {
        self.focus_checks += 1;
        if self.focus_checks == 1
            && let Some(d) = self.stall_on_first_check
        {
            self.clock.advance(d);
        }
        if let Some(target_check) = self.ready_on_check {
            if self.focus_checks < target_check {
                return false;
            }
            if self.focus_checks == target_check {
                return true;
            }
            return self.second_check_ready;
        }
        false
    }
    fn verify_db_and_unchanged_value(&mut self) -> Result<(), &'static str> {
        Ok(())
    }
    fn is_target_window_focused(&mut self) -> bool {
        self.window_focused
    }
    fn send_keystrokes(&mut self, suffix: &str) -> Result<(), &'static str> {
        self.keystrokes_sent.push(suffix.to_string());
        self.value.push_str(suffix);
        Ok(())
    }
    fn read_current_value(&mut self) -> Result<String, &'static str> {
        Ok(self.value.clone())
    }
}

#[test]
fn f2_f3_rich_pill_append_five_timing_and_guard_branches() {
    // 1. Delayed focus ready on 3rd readback within 150ms -> single request_focus_and_end, succeeds
    let clk1 = FakeClock::new();
    let mut ops1 = MockRichOps::new(&clk1, "@bot fix");
    ops1.ready_on_check = Some(3);
    assert_eq!(
        execute_rich_pill_append("@bot fix", "CHX-132", &clk1, &mut ops1),
        Ok(())
    );
    assert_eq!(ops1.focus_requests, 1);
    assert_eq!(ops1.keystrokes_sent, vec![" CHX-132 "]);

    // 2. Single AX stall exceeds 150ms deadline even though ready=true -> rejected, 0 keystrokes
    let clk2 = FakeClock::new();
    let mut ops2 = MockRichOps::new(&clk2, "@bot fix");
    ops2.stall_on_first_check = Some(Duration::from_millis(151));
    assert_eq!(
        execute_rich_pill_append("@bot fix", "CHX-132", &clk2, &mut ops2),
        Err("rich_draft_preserve_guard")
    );
    assert_eq!(ops2.focus_requests, 1);
    assert!(ops2.keystrokes_sent.is_empty());

    // 3. Focus never settles within 150ms -> rejected, 0 keystrokes
    let clk3 = FakeClock::new();
    let mut ops3 = MockRichOps::new(&clk3, "@bot fix");
    ops3.ready_on_check = None;
    assert_eq!(
        execute_rich_pill_append("@bot fix", "CHX-132", &clk3, &mut ops3),
        Err("rich_draft_preserve_guard")
    );
    assert_eq!(ops3.focus_requests, 1);
    assert!(ops3.keystrokes_sent.is_empty());

    // 4. Editor loses focus or caret moves after DB verify -> rejected, 0 keystrokes
    let clk4 = FakeClock::new();
    let mut ops4 = MockRichOps::new(&clk4, "@bot fix");
    ops4.second_check_ready = false;
    assert_eq!(
        execute_rich_pill_append("@bot fix", "CHX-132", &clk4, &mut ops4),
        Err("rich_draft_preserve_guard")
    );
    assert!(ops4.keystrokes_sent.is_empty());

    // 5. Target window is not focused before first keystroke -> rejected, 0 keystrokes
    let clk5 = FakeClock::new();
    let mut ops5 = MockRichOps::new(&clk5, "@bot fix");
    ops5.window_focused = false;
    assert_eq!(
        execute_rich_pill_append("@bot fix", "CHX-132", &clk5, &mut ops5),
        Err("rich_draft_preserve_guard")
    );
    assert!(ops5.keystrokes_sent.is_empty());
}
