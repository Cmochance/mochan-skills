use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::Path;
use std::time::Duration;

use dot_bridge::config::BridgeConfig;
use dot_bridge::orca_computer::{TurnReplyPoll, read_turn_dot_reply_once};
use dot_bridge::prompt::has_status_marker;
use dot_bridge::{BridgeError, CmdOutput, ExternalRunner};
use serde_json::json;

struct QueueRunner(RefCell<VecDeque<String>>);

impl ExternalRunner for QueueRunner {
    fn run_cmd(
        &self,
        _program: &str,
        _args: &[String],
        _cwd: Option<&Path>,
        _stdin: Option<&[u8]>,
        _timeout: Duration,
    ) -> Result<CmdOutput, BridgeError> {
        Ok(CmdOutput::ok(self.0.borrow_mut().pop_front().unwrap()))
    }

    fn sleep(&self, _duration: Duration) {}

    fn now_epoch_secs(&self) -> u64 {
        1_760_000_000
    }
}

fn snap(tree: &str, truncated: bool) -> String {
    json!({
        "ok": true,
        "result": {
            "snapshot": {
                "treeText": tree,
                "disabledIndexes": [],
                "truncation": { "truncated": truncated }
            }
        }
    })
    .to_string()
}

#[test]
fn typing_indicator_exact_match_and_multi_bubble_truncation_and_bracket_isolation() {
    let cfg = BridgeConfig::default();
    let ind = "0 standard window dot\n\t20 container 你\n\t\t21 text [ORCA-DOT-TASK:t-1]\n\t\t22 text [END-ORCA-DOT-TASK:t-1]\n\t25 container dot\n\t90 text dot 正在输入…\n";
    let q_gen = QueueRunner(RefCell::new(VecDeque::from([snap(ind, false)])));
    assert_eq!(
        read_turn_dot_reply_once(&q_gen, &cfg, "w1", "t-1").unwrap(),
        TurnReplyPoll::Generating
    );

    let root = "0 standard window dot\n\t20 container 你\n\t\t21 text [ORCA-DOT-TASK:t-1]\n\t\t22 text [END-ORCA-DOT-TASK:t-1]\n\t25 container dot\n\t\t27 text 历史说明：识别 dot 正在输入… 状态\n\t26 container dot\n";
    let b1 = "25 container dot\n\t27 text 历史说明：识别 dot 正在输入… 区间 [0, 1) 并非\n";
    let b2 =
        "26 container dot\n\t28 text [task_id: t-1] [status: completed] [slugId: abcd1234ef56]\n";
    for trunc_first in [true, false] {
        let q = QueueRunner(RefCell::new(VecDeque::from([
            snap(root, false),
            snap(b1, trunc_first),
            snap(b2, false),
        ])));
        let TurnReplyPoll::Ready(txt) = read_turn_dot_reply_once(&q, &cfg, "w1", "t-1").unwrap()
        else {
            panic!("expected Ready for trunc_first={trunc_first}");
        };
        assert!(has_status_marker(&txt, "completed"), "txt={txt}");
    }
}
