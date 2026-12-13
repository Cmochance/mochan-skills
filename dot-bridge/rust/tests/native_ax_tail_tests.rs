use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use dot_bridge::ax_tree::{
    AxAccessMode, AxBackend, AxNodeId, AxNodeMeta, AxSession, AxTrustStatus, AxWindowCandidate,
    deliver_prompt_to_dot_ax, read_turn_dot_reply_once_ax, select_dot_window_ax,
};
use dot_bridge::cli::run_with_runner;
use dot_bridge::config::{BridgeConfig, LOCKED_SUBAGENT_MODEL};
use dot_bridge::orca_computer::{TurnReplyPoll, read_settled_turn_reply, read_turn_dot_reply_once};
use dot_bridge::prompt::{PromptInput, render_short_prompt};
use dot_bridge::scanner::fnv1a64_hex;
use dot_bridge::state::{TaskRecord, load_task_record, save_task_record};
use dot_bridge::{BridgeError, CmdOutput, ExternalRunner};
use serde_json::{Value, json};

static SEQ: AtomicU64 = AtomicU64::new(500);
const WS: &str = "ws-00000000-0000-0000-0000-000000000001";
const UUID: &str = "11111111-2222-3333-4444-555555555555";
const CID: &str = "77dbb9f3-8ee0-4487-88a8-7fb3b1be8dec";
const CURL: &str = "https://linear.app/acme/issue/DEMO-120/demo-task#comment-77dbb9f3";
const DOCS_EMPTY: &str = r#"{"ok":true,"issue":"DEMO-120","documents":[]}"#;

type SleepHook = Box<dyn FnMut(&mut FakeWorld, Duration)>;
type NodeHook = Box<dyn FnMut(&mut FakeWorld, AxNodeId) -> Result<(), BridgeError>>;
type OpenWinHook = Box<dyn FnMut(&mut FakeWorld, &str) -> Result<(), BridgeError>>;
type CmdHandler = Box<dyn Fn(&str, &[String]) -> Result<CmdOutput, BridgeError>>;

#[derive(Debug, Clone)]
struct FakeNode {
    meta: AxNodeMeta,
    children: Vec<AxNodeId>,
    meta_err: Option<BridgeError>,
}

struct FakeWorld {
    trust: AxTrustStatus,
    enhanced_ui: bool,
    windows: Vec<AxWindowCandidate>,
    nodes: Vec<FakeNode>,
    composer_id: AxNodeId,
    send_btn_id: AxNodeId,
    mode_btn_id: AxNodeId,
    message_list_id: AxNodeId,
    list_windows_err: Option<BridgeError>,
    set_value_mode: SetValueMode,
    press_behavior: PressBehavior,
    set_value_calls: Vec<(AxNodeId, String)>,
    set_focused_calls: Vec<AxNodeId>,
    replace_calls: Vec<(AxNodeId, usize, usize, String)>,
    press_calls: Vec<AxNodeId>,
    setter_call_count: usize,
    children_range_log: HashMap<AxNodeId, Vec<(usize, usize)>>,
    visited_message_indices: HashSet<usize>,
    open_window_count: usize,
    sleep_count: usize,
    on_sleep: Option<SleepHook>,
    on_set_focused: Option<NodeHook>,
    on_open_window: Option<OpenWinHook>,
    on_press: Option<NodeHook>,
}

#[derive(Debug, Clone, Copy)]
enum SetValueMode {
    NormalEnableSend,
    StaysPlaceholder,
    WritesTextButSendDisabled,
}

#[derive(Debug, Clone)]
enum PressBehavior {
    AppendUserTurn(String),
    ReturnError(BridgeError),
    NoAnchor,
    LoseWindowAfterPress,
    ExpireDeadlineAfterPress,
}

impl FakeWorld {
    fn new_empty() -> Self {
        Self {
            trust: AxTrustStatus {
                process_trusted: true,
                target_app_accessible: Some(true),
            },
            enhanced_ui: true,
            windows: Vec::new(),
            nodes: Vec::new(),
            composer_id: AxNodeId(0),
            send_btn_id: AxNodeId(0),
            mode_btn_id: AxNodeId(0),
            message_list_id: AxNodeId(0),
            list_windows_err: None,
            set_value_mode: SetValueMode::NormalEnableSend,
            press_behavior: PressBehavior::NoAnchor,
            set_value_calls: Vec::new(),
            set_focused_calls: Vec::new(),
            replace_calls: Vec::new(),
            press_calls: Vec::new(),
            setter_call_count: 0,
            children_range_log: HashMap::new(),
            visited_message_indices: HashSet::new(),
            open_window_count: 0,
            sleep_count: 0,
            on_sleep: None,
            on_set_focused: None,
            on_open_window: None,
            on_press: None,
        }
    }

    fn add_node(&mut self, meta: AxNodeMeta) -> AxNodeId {
        let id = AxNodeId(self.nodes.len());
        self.nodes.push(FakeNode {
            meta,
            children: Vec::new(),
            meta_err: None,
        });
        id
    }

    fn add_child(&mut self, parent: AxNodeId, child: AxNodeId) {
        self.nodes[parent.0].children.push(child);
    }

    fn group(&mut self) -> AxNodeId {
        self.add_node(AxNodeMeta {
            role: "AXGroup".into(),
            ..Default::default()
        })
    }

    fn static_text(&mut self, txt: &str) -> AxNodeId {
        self.add_node(AxNodeMeta {
            role: "AXStaticText".into(),
            value: Some(txt.into()),
            ..Default::default()
        })
    }

    fn add_turn_article(
        &mut self,
        speaker: &str,
        parts: &[&str],
        with_heading_time: bool,
    ) -> AxNodeId {
        let art = self.add_node(AxNodeMeta {
            role: "AXGroup".into(),
            subrole: "AXDocumentArticle".into(),
            title: speaker.into(),
            description: speaker.into(),
            ..Default::default()
        });
        let inner = self.group();
        self.add_child(art, inner);
        if with_heading_time {
            let hd = self.add_node(AxNodeMeta {
                role: "AXHeading".into(),
                title: speaker.into(),
                ..Default::default()
            });
            let hd_txt = self.static_text(speaker);
            self.add_child(hd, hd_txt);
            self.add_child(inner, hd);
        }
        let body_grp = self.group();
        self.add_child(inner, body_grp);
        for p in parts {
            let st = self.static_text(p);
            self.add_child(body_grp, st);
        }
        if with_heading_time {
            let tg = self.add_node(AxNodeMeta {
                role: "AXGroup".into(),
                subrole: "AXTimeGroup".into(),
                ..Default::default()
            });
            let tg_txt = self.static_text("22:30");
            self.add_child(tg, tg_txt);
            self.add_child(inner, tg);
        }
        art
    }

    /// Build a realistic depth-32 ChatGPT.app Dot window tree with `extra_shell_nodes` optional.
    fn build_standard_dot_window(msg_count: usize) -> Self {
        let mut w = Self::new_empty();
        let win = w.add_node(AxNodeMeta {
            role: "AXWindow".into(),
            subrole: "AXStandardWindow".into(),
            title: "dot".into(),
            ..Default::default()
        });
        // Depth 0 -> 13 chain
        let mut cur = win;
        for _ in 0..7 {
            let g = w.group();
            w.add_child(cur, g);
            cur = g;
        }
        let web = w.add_node(AxNodeMeta {
            role: "AXWebArea".into(),
            title: "dot".into(),
            ..Default::default()
        });
        w.add_child(cur, web);
        cur = web;
        for _ in 0..5 {
            let g = w.group();
            w.add_child(cur, g);
            cur = g;
        }
        // Depth 13 split: [0] sidebar with mode button (depth 19), [1] main landmark (depth 25)
        let mut side = w.add_node(AxNodeMeta {
            role: "AXGroup".into(),
            subrole: "AXLandmarkComplementary".into(),
            ..Default::default()
        });
        w.add_child(cur, side);
        for _ in 0..4 {
            let g = w.group();
            w.add_child(side, g);
            side = g;
        }
        let mode_btn = w.add_node(AxNodeMeta {
            role: "AXPopUpButton".into(),
            title: "切换模式，当前模式：ChatGPT".into(),
            description: "切换模式，当前模式：ChatGPT".into(),
            enabled: Some(true),
            ..Default::default()
        });
        w.add_child(side, mode_btn);
        w.mode_btn_id = mode_btn;

        let mut main = w.add_node(AxNodeMeta {
            role: "AXGroup".into(),
            subrole: "AXLandmarkMain".into(),
            ..Default::default()
        });
        w.add_child(cur, main);
        for _ in 0..10 {
            let g = w.group();
            w.add_child(main, g);
            main = g;
        }
        let inner_main = w.add_node(AxNodeMeta {
            role: "AXGroup".into(),
            subrole: "AXLandmarkMain".into(),
            ..Default::default()
        });
        w.add_child(main, inner_main);

        // [0/2] conversation branch (depth 26 -> 29 -> 30 .message-list)
        let mut conv_parent = inner_main;
        for _ in 0..3 {
            let g = w.group();
            w.add_child(conv_parent, g);
            conv_parent = g;
        }
        let conv = w.add_node(AxNodeMeta {
            role: "AXGroup".into(),
            subrole: "AXApplicationGroup".into(),
            title: "对话".into(),
            description: "对话".into(),
            dom_classes: vec!["messages-scroll".into(), "peer/transcript".into()],
            ..Default::default()
        });
        w.add_child(conv_parent, conv);
        let msg_list = w.add_node(AxNodeMeta {
            role: "AXGroup".into(),
            dom_classes: vec!["message-list".into()],
            ..Default::default()
        });
        w.add_child(conv, msg_list);
        w.message_list_id = msg_list;
        for i in 0..msg_count {
            let spk = if i % 2 == 0 { "你" } else { "dot" };
            let txt = format!("history-msg-{i}");
            let art = w.add_turn_article(
                spk,
                &[
                    &txt, "p1", "p2", "p3", "p4", "p5", "p6", "p7", "p8", "p9", "p10", "p11",
                    "p12", "p13", "p14", "p15",
                ],
                true,
            );
            w.add_child(msg_list, art);
        }

        // [1/2] composer bar branch (depth 26 -> 32)
        let mut comp_parent = inner_main;
        for _ in 0..6 {
            let g = w.group();
            w.add_child(comp_parent, g);
            comp_parent = g;
        }
        let attach_btn = w.add_node(AxNodeMeta {
            role: "AXButton".into(),
            title: "附件".into(),
            enabled: Some(true),
            ..Default::default()
        });
        let comp = w.add_node(AxNodeMeta {
            role: "AXTextArea".into(),
            subrole: String::new(),
            title: "消息".into(),
            description: "消息".into(),
            value: Some("发送消息\n".into()),
            placeholder: None,
            dom_classes: vec!["ProseMirror".into()],
            enabled: Some(true),
        });
        let mid_grp = w.group();
        let send_btn = w.add_node(AxNodeMeta {
            role: "AXButton".into(),
            title: "发送".into(),
            description: "发送".into(),
            enabled: Some(false),
            ..Default::default()
        });
        w.add_child(comp_parent, attach_btn);
        w.add_child(comp_parent, comp);
        w.add_child(comp_parent, mid_grp);
        w.add_child(comp_parent, send_btn);
        w.composer_id = comp;
        w.send_btn_id = send_btn;

        w.windows.push(AxWindowCandidate {
            window_id: "55942".into(),
            node: win,
            title: "dot".into(),
            role: "AXWindow".into(),
            subrole: "AXStandardWindow".into(),
            minimized: false,
        });
        w
    }
}

#[derive(Clone)]
struct FakeAxBackend {
    world: Rc<RefCell<FakeWorld>>,
}

impl FakeAxBackend {
    fn new(world: FakeWorld) -> Self {
        Self {
            world: Rc::new(RefCell::new(world)),
        }
    }
}

struct FakeAxSession {
    world: Rc<RefCell<FakeWorld>>,
    mode: AxAccessMode,
    deadline: Option<Instant>,
}

impl FakeAxSession {
    fn check_deadline(&self) -> Result<(), BridgeError> {
        if let Some(dl) = self.deadline
            && Instant::now() >= dl
        {
            return Err(BridgeError::new(
                "DOT_AX_ERROR",
                4,
                "AX session deadline exceeded",
            ));
        }
        Ok(())
    }

    fn require_interactive(&self) -> Result<(), BridgeError> {
        if self.mode != AxAccessMode::Interactive {
            return Err(BridgeError::new(
                "DOT_AX_ERROR",
                4,
                "mutation forbidden in ReadOnly AX session",
            ));
        }
        Ok(())
    }
}

impl AxBackend for FakeAxBackend {
    fn probe_trust(&self, _cfg: &BridgeConfig) -> AxTrustStatus {
        self.world.borrow().trust.clone()
    }

    fn open_session<'a>(
        &'a self,
        _cfg: &BridgeConfig,
        mode: AxAccessMode,
    ) -> Result<Box<dyn AxSession + 'a>, BridgeError> {
        {
            let mut w = self.world.borrow_mut();
            if !w.trust.is_permitted() {
                return Err(BridgeError::new(
                    "DOT_AX_PERMISSION_DENIED",
                    4,
                    "accessibility permission denied",
                ));
            }
            if mode == AxAccessMode::Interactive && !w.enhanced_ui {
                w.enhanced_ui = true;
                w.setter_call_count += 1;
            }
        }
        Ok(Box::new(FakeAxSession {
            world: self.world.clone(),
            mode,
            deadline: None,
        }))
    }
}

impl AxSession for FakeAxSession {
    fn access_mode(&self) -> AxAccessMode {
        self.mode
    }

    fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }

    fn list_windows(
        &mut self,
        _runner: &dyn ExternalRunner,
    ) -> Result<Vec<AxWindowCandidate>, BridgeError> {
        self.check_deadline()?;
        let w = self.world.borrow();
        if let Some(err) = &w.list_windows_err {
            return Err(err.clone());
        }
        Ok(w.windows.clone())
    }

    fn open_window(
        &mut self,
        _runner: &dyn ExternalRunner,
        window_id: &str,
    ) -> Result<AxWindowCandidate, BridgeError> {
        self.check_deadline()?;
        let mut hook = {
            let mut w = self.world.borrow_mut();
            w.open_window_count += 1;
            w.on_open_window.take()
        };
        if let Some(ref mut h) = hook {
            let res = {
                let mut w = self.world.borrow_mut();
                h(&mut w, window_id)
            };
            self.world.borrow_mut().on_open_window = hook;
            res?;
        }
        let w = self.world.borrow();
        if let Some(err) = &w.list_windows_err {
            return Err(err.clone());
        }
        w.windows
            .iter()
            .find(|c| c.window_id == window_id)
            .cloned()
            .ok_or_else(|| BridgeError::new("DOT_WINDOW_NOT_FOUND", 4, "window missing"))
    }

    fn node_meta(&mut self, node: AxNodeId) -> Result<AxNodeMeta, BridgeError> {
        self.check_deadline()?;
        let w = self.world.borrow();
        let n = w
            .nodes
            .get(node.0)
            .ok_or_else(|| BridgeError::new("DOT_AX_ERROR", 4, "bad node"))?;
        if let Some(err) = &n.meta_err {
            return Err(err.clone());
        }
        Ok(n.meta.clone())
    }

    fn children_count(&mut self, node: AxNodeId) -> Result<usize, BridgeError> {
        self.check_deadline()?;
        let w = self.world.borrow();
        w.nodes
            .get(node.0)
            .map(|n| n.children.len())
            .ok_or_else(|| BridgeError::new("DOT_AX_ERROR", 4, "bad node"))
    }

    fn children_range(
        &mut self,
        node: AxNodeId,
        start: usize,
        max_len: usize,
    ) -> Result<Vec<AxNodeId>, BridgeError> {
        self.check_deadline()?;
        let mut w = self.world.borrow_mut();
        w.children_range_log
            .entry(node)
            .or_default()
            .push((start, max_len));
        let is_msg_list = node == w.message_list_id;
        let len = w
            .nodes
            .get(node.0)
            .ok_or_else(|| BridgeError::new("DOT_AX_ERROR", 4, "bad node"))?
            .children
            .len();
        let end = start.saturating_add(max_len).min(len);
        let slice = if start >= len {
            Vec::new()
        } else {
            w.nodes[node.0].children[start..end].to_vec()
        };
        if is_msg_list {
            for idx in start..end {
                w.visited_message_indices.insert(idx);
            }
        }
        Ok(slice)
    }

    fn set_value(&mut self, node: AxNodeId, text: &str) -> Result<(), BridgeError> {
        self.require_interactive()?;
        self.check_deadline()?;
        let mut w = self.world.borrow_mut();
        w.setter_call_count += 1;
        w.set_value_calls.push((node, text.to_string()));
        let send_id = w.send_btn_id;
        if text.is_empty() {
            w.nodes[node.0].meta.value = Some("发送消息\n".into());
            w.nodes[send_id.0].meta.enabled = Some(false);
            return Ok(());
        }
        match w.set_value_mode {
            SetValueMode::NormalEnableSend => {
                w.nodes[node.0].meta.value = Some(text.to_string());
                w.nodes[send_id.0].meta.enabled = Some(true);
            }
            SetValueMode::StaysPlaceholder => {
                w.nodes[node.0].meta.value = Some("发送消息\n".into());
                w.nodes[send_id.0].meta.enabled = Some(false);
            }
            SetValueMode::WritesTextButSendDisabled => {
                w.nodes[node.0].meta.value = Some(text.to_string());
                w.nodes[send_id.0].meta.enabled = Some(false);
            }
        }
        Ok(())
    }

    fn set_focused(&mut self, node: AxNodeId) -> Result<(), BridgeError> {
        self.require_interactive()?;
        self.check_deadline()?;
        let mut hook = {
            let mut w = self.world.borrow_mut();
            w.setter_call_count += 1;
            w.set_focused_calls.push(node);
            w.on_set_focused.take()
        };
        if let Some(ref mut h) = hook {
            let res = {
                let mut w = self.world.borrow_mut();
                h(&mut w, node)
            };
            self.world.borrow_mut().on_set_focused = hook;
            res?;
        }
        Ok(())
    }

    fn replace_range_with_text(
        &mut self,
        node: AxNodeId,
        utf16_start: usize,
        utf16_len: usize,
        text: &str,
    ) -> Result<(), BridgeError> {
        self.require_interactive()?;
        self.check_deadline()?;
        let mut w = self.world.borrow_mut();
        w.setter_call_count += 1;
        w.replace_calls
            .push((node, utf16_start, utf16_len, text.to_string()));
        let cur = w.nodes[node.0].meta.value.clone().unwrap_or_default();
        let mut units: Vec<u16> = cur.encode_utf16().collect();
        let s = utf16_start.min(units.len());
        let e = utf16_start.saturating_add(utf16_len).min(units.len());
        let rep: Vec<u16> = text.encode_utf16().collect();
        units.splice(s..e, rep);
        let new_val = String::from_utf16_lossy(&units);
        w.nodes[node.0].meta.value = Some(new_val);
        let send_id = w.send_btn_id;
        w.nodes[send_id.0].meta.enabled = Some(!text.is_empty());
        Ok(())
    }

    fn press(&mut self, node: AxNodeId) -> Result<(), BridgeError> {
        self.require_interactive()?;
        self.check_deadline()?;
        let mut hook = {
            let mut w = self.world.borrow_mut();
            w.setter_call_count += 1;
            w.press_calls.push(node);
            w.on_press.take()
        };
        if let Some(ref mut h) = hook {
            let res = {
                let mut w = self.world.borrow_mut();
                h(&mut w, node)
            };
            self.world.borrow_mut().on_press = hook;
            res?;
        }
        let behavior = self.world.borrow().press_behavior.clone();
        match behavior {
            PressBehavior::AppendUserTurn(task_id) => {
                let mut w = self.world.borrow_mut();
                let comp_id = w.composer_id;
                let send_id = w.send_btn_id;
                let msg_list = w.message_list_id;
                let start_a = format!("[ORCA-DOT-TASK:{task_id}]");
                let end_a = format!("[END-ORCA-DOT-TASK:{task_id}]");
                let art = w.add_turn_article("你", &[&start_a, "body", &end_a], true);
                w.add_child(msg_list, art);
                w.nodes[comp_id.0].meta.value = Some("发送消息\n".into());
                w.nodes[send_id.0].meta.enabled = Some(false);
                Ok(())
            }
            PressBehavior::ReturnError(err) => Err(err),
            PressBehavior::NoAnchor => Ok(()),
            PressBehavior::LoseWindowAfterPress => {
                self.world.borrow_mut().windows.clear();
                Ok(())
            }
            PressBehavior::ExpireDeadlineAfterPress => {
                self.deadline = Some(Instant::now() - Duration::from_millis(1));
                Ok(())
            }
        }
    }
}

struct AxRunner {
    ax: FakeAxBackend,
    q: RefCell<VecDeque<Result<CmdOutput, BridgeError>>>,
    handler: Option<CmdHandler>,
    now: RefCell<u64>,
}

impl AxRunner {
    fn new(ax: FakeAxBackend, resp: Vec<Result<CmdOutput, BridgeError>>) -> Self {
        Self {
            ax,
            q: RefCell::new(resp.into()),
            handler: None,
            now: RefCell::new(1_760_000_000),
        }
    }

    fn with_handler(
        ax: FakeAxBackend,
        f: impl Fn(&str, &[String]) -> Result<CmdOutput, BridgeError> + 'static,
    ) -> Self {
        Self {
            ax,
            q: RefCell::new(VecDeque::new()),
            handler: Some(Box::new(f)),
            now: RefCell::new(1_760_000_000),
        }
    }
}

impl ExternalRunner for AxRunner {
    fn run_cmd(
        &self,
        program: &str,
        args: &[String],
        cwd: Option<&Path>,
        _stdin_bytes: Option<&[u8]>,
        _timeout: Duration,
    ) -> Result<CmdOutput, BridgeError> {
        if program == "git" {
            let mut cmd = Command::new("git");
            cmd.args(args);
            if let Some(d) = cwd {
                cmd.current_dir(d);
            }
            let o = cmd.output().unwrap();
            return Ok(CmdOutput {
                status: o.status.code().unwrap_or(1),
                stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
            });
        }
        if let Some(h) = &self.handler {
            return h(program, args);
        }
        self.q
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| Err(BridgeError::new("MOCK_EMPTY", 4, program)))
    }

    fn sleep(&self, duration: Duration) {
        *self.now.borrow_mut() += duration.as_secs().max(1);
        let mut hook = {
            let mut w = self.ax.world.borrow_mut();
            w.sleep_count += 1;
            w.on_sleep.take()
        };
        if let Some(ref mut h) = hook {
            {
                let mut w = self.ax.world.borrow_mut();
                h(&mut w, duration);
            }
            self.ax.world.borrow_mut().on_sleep = hook;
        }
    }

    fn now_epoch_secs(&self) -> u64 {
        *self.now.borrow()
    }

    fn ax_backend(&self) -> Option<&dyn AxBackend> {
        Some(&self.ax)
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let d = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("db-ax-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn git(dir: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(o.status.success(), "git {:?} failed", args);
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

fn setup_wt(base: &Path, branch: &str) -> PathBuf {
    let (repo, wt) = (base.join("repo"), base.join("wt"));
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("README.md"), "# test\n").unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.name", "T"],
        &["config", "user.email", "t@example.com"],
        &["add", "README.md"],
        &["commit", "-m", "chore: init"],
        &[
            "worktree",
            "add",
            "-b",
            branch,
            wt.to_str().unwrap(),
            "main",
        ],
    ] {
        git(&repo, args);
    }
    wt
}

fn base_cfg(tmp: &Path) -> (BridgeConfig, PathBuf) {
    let root = tmp.join("plan-docs");
    let dir = root.join("demo-proj").join("DEMO-120");
    fs::create_dir_all(&dir).unwrap();
    let doc = dir.join("DEMO-120-plan.md");
    fs::write(&doc, "# plan\n").unwrap();
    let cfg = BridgeConfig {
        orca_bin: "orca".into(),
        linear_idx_bin: "linear-idx".into(),
        plan_docs_root: Some(root),
        linear_workspace_id: Some(WS.into()),
        state_dir: tmp.join("state"),
        poll_interval_ms: 10,
        settled_gap_ms: 10,
        ..BridgeConfig::default()
    };
    (cfg, doc)
}

fn issue_json(comments: Value) -> String {
    json!({
        "ok": true,
        "result": {
            "issue": {"id": UUID, "identifier": "DEMO-120", "url": "https://linear.app/acme/issue/DEMO-120/demo-task"},
            "meta": {"resolved": {"id": UUID, "identifier": "DEMO-120", "workspaceId": WS}, "partial": false, "includeErrors": [], "sections": {"comments": {"hasMore": false}}},
            "comments": comments
        }
    })
    .to_string()
}

fn dispatch_args(tid: &str, doc: &Path, wt: &Path) -> Vec<String> {
    [
        "dispatch",
        "--issue",
        "DEMO-120",
        "--project",
        "demo-proj",
        "--plan-doc",
        &doc.to_string_lossy(),
        "-C",
        &wt.to_string_lossy(),
        "--task-id",
        tid,
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

fn rendered_prompt_for(cfg: &BridgeConfig, tid: &str, doc: &Path, wt: &Path, br: &str) -> String {
    render_short_prompt(
        cfg,
        &PromptInput {
            task_id: tid.into(),
            issue_identifier: "DEMO-120".into(),
            project: "demo-proj".into(),
            target_comment_id: CID.into(),
            target_comment_url: CURL.into(),
            plan_doc_path: doc.canonicalize().unwrap().to_string_lossy().into_owned(),
            plan_docs_root: cfg
                .plan_docs_root
                .as_ref()
                .unwrap()
                .canonicalize()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            worktree_path: wt.canonicalize().unwrap().to_string_lossy().into_owned(),
            expected_branch: br.into(),
        },
    )
    .unwrap()
    .text
}

#[test]
fn window_and_control_uniqueness_and_shell_mode_evidence() {
    let cfg = BridgeConfig::default();

    // 1a. Zero matching windows -> DOT_WINDOW_NOT_FOUND
    let ax_none = FakeAxBackend::new(FakeWorld::new_empty());
    let r_none = AxRunner::new(ax_none.clone(), vec![]);
    let e_none = select_dot_window_ax(&ax_none, &r_none, &cfg).unwrap_err();
    assert_eq!((e_none.code, e_none.exit_code), ("DOT_WINDOW_NOT_FOUND", 4));

    // 1b. Two visible "dot" windows (or ambiguous bounds error) -> DOT_WINDOW_AMBIGUOUS
    let mut w_amb = FakeWorld::build_standard_dot_window(2);
    let win2 = w_amb.windows[0].clone();
    w_amb.windows.push(AxWindowCandidate {
        window_id: "55943".into(),
        ..win2
    });
    let ax_amb = FakeAxBackend::new(w_amb);
    let r_amb = AxRunner::new(ax_amb.clone(), vec![]);
    let e_amb = select_dot_window_ax(&ax_amb, &r_amb, &cfg).unwrap_err();
    assert_eq!((e_amb.code, e_amb.exit_code), ("DOT_WINDOW_AMBIGUOUS", 4));
    assert_eq!(ax_amb.world.borrow().setter_call_count, 0);

    // 2a. Sidebar AXSearchField / plain AXTextField appearing AFTER ProseMirror (so visited FIRST in reverse)
    let mut w_skip = FakeWorld::build_standard_dot_window(2);
    let win_root = w_skip.windows[0].node;
    let search = w_skip.add_node(AxNodeMeta {
        role: "AXSearchField".into(),
        title: "Search".into(),
        value: Some("non-empty-search".into()),
        enabled: Some(true),
        ..Default::default()
    });
    let plain_tf = w_skip.add_node(AxNodeMeta {
        role: "AXTextField".into(),
        title: "Filter".into(),
        value: Some("filter-text".into()),
        enabled: Some(true),
        ..Default::default()
    });
    w_skip.add_child(win_root, search);
    w_skip.add_child(win_root, plain_tf);
    w_skip.press_behavior = PressBehavior::AppendUserTurn("t-skip".into());
    let ax_skip = FakeAxBackend::new(w_skip);
    let r_skip = AxRunner::new(ax_skip.clone(), vec![]);
    deliver_prompt_to_dot_ax(&ax_skip, &r_skip, &cfg, "55942", "t-skip", "hello dot").unwrap();
    assert_eq!(ax_skip.world.borrow().press_calls.len(), 1);
    assert_eq!(
        ax_skip.world.borrow().set_value_calls[0].0,
        ax_skip.world.borrow().composer_id
    );

    // 2b. Two ProseMirror composers -> DOT_COMPOSER_AMBIGUOUS (0 writes, 0 clicks)
    let mut w_two_comp = FakeWorld::build_standard_dot_window(2);
    let second_pm = w_two_comp.add_node(AxNodeMeta {
        role: "AXTextArea".into(),
        dom_classes: vec!["ProseMirror".into()],
        value: Some(String::new()),
        enabled: Some(true),
        ..Default::default()
    });
    let root_id = w_two_comp.windows[0].node;
    w_two_comp.add_child(root_id, second_pm);
    let ax_tc = FakeAxBackend::new(w_two_comp);
    let r_tc = AxRunner::new(ax_tc.clone(), vec![]);
    let e_tc = deliver_prompt_to_dot_ax(&ax_tc, &r_tc, &cfg, "55942", "t-2c", "hi").unwrap_err();
    assert_eq!((e_tc.code, e_tc.exit_code), ("DOT_COMPOSER_AMBIGUOUS", 4));
    assert_eq!(ax_tc.world.borrow().set_value_calls.len(), 0);
    assert_eq!(ax_tc.world.borrow().press_calls.len(), 0);

    // 2c. Two Send buttons in same composer bar -> DOT_COMPOSER_AMBIGUOUS (0 writes, 0 clicks)
    let mut w_two_send = FakeWorld::build_standard_dot_window(2);
    let send_id = w_two_send.send_btn_id;
    let bar_id = w_two_send
        .nodes
        .iter()
        .enumerate()
        .find(|(_, n)| n.children.contains(&send_id))
        .map(|(i, _)| AxNodeId(i))
        .unwrap();
    let send2 = w_two_send.add_node(AxNodeMeta {
        role: "AXButton".into(),
        title: "发送".into(),
        enabled: Some(false),
        ..Default::default()
    });
    w_two_send.add_child(bar_id, send2);
    let ax_ts = FakeAxBackend::new(w_two_send);
    let r_ts = AxRunner::new(ax_ts.clone(), vec![]);
    let e_ts = deliver_prompt_to_dot_ax(&ax_ts, &r_ts, &cfg, "55942", "t-2s", "hi").unwrap_err();
    assert_eq!((e_ts.code, e_ts.exit_code), ("DOT_COMPOSER_AMBIGUOUS", 4));
    assert_eq!(ax_ts.world.borrow().set_value_calls.len(), 0);
    assert_eq!(ax_ts.world.borrow().press_calls.len(), 0);

    // 3. send_btn.enabled == None or Some(true) with "发送消息\n" -> DOT_DRAFT_NOT_EMPTY
    for en in [None, Some(true)] {
        let mut w_dr = FakeWorld::build_standard_dot_window(2);
        let sid = w_dr.send_btn_id;
        w_dr.nodes[sid.0].meta.enabled = en;
        let ax_dr = FakeAxBackend::new(w_dr);
        let r_dr = AxRunner::new(ax_dr.clone(), vec![]);
        let e_dr =
            deliver_prompt_to_dot_ax(&ax_dr, &r_dr, &cfg, "55942", "t-dr", "hi").unwrap_err();
        assert_eq!(
            (e_dr.code, e_dr.exit_code),
            ("DOT_DRAFT_NOT_EMPTY", 4),
            "enabled={en:?}"
        );
        assert_eq!(ax_dr.world.borrow().set_value_calls.len(), 0);
        assert_eq!(ax_dr.world.borrow().press_calls.len(), 0);
    }

    // 4a. Composer contains "当前模式：ChatGPT" but AXPopUpButton is Codex -> DOT_WINDOW_MISMATCH
    let mut w_codex = FakeWorld::build_standard_dot_window(2);
    let mid = w_codex.mode_btn_id;
    let cid = w_codex.composer_id;
    w_codex.nodes[mid.0].meta.title = "切换模式，当前模式：Codex".into();
    w_codex.nodes[mid.0].meta.description = "切换模式，当前模式：Codex".into();
    w_codex.nodes[cid.0].meta.value = Some("当前模式：ChatGPT".into());
    let ax_cx = FakeAxBackend::new(w_codex);
    let r_cx = AxRunner::new(ax_cx.clone(), vec![]);
    let e_cx = deliver_prompt_to_dot_ax(&ax_cx, &r_cx, &cfg, "55942", "t-cx", "hi").unwrap_err();
    assert_eq!((e_cx.code, e_cx.exit_code), ("DOT_WINDOW_MISMATCH", 4));
    assert_eq!(ax_cx.world.borrow().set_value_calls.len(), 0);

    // 4b. Missing mode control -> DOT_WINDOW_MISMATCH
    let mut w_nomode = FakeWorld::build_standard_dot_window(2);
    let mid2 = w_nomode.mode_btn_id;
    w_nomode.nodes[mid2.0].meta.title = "Other Menu".into();
    w_nomode.nodes[mid2.0].meta.description = "Other Menu".into();
    let ax_nm = FakeAxBackend::new(w_nomode);
    let r_nm = AxRunner::new(ax_nm.clone(), vec![]);
    let e_nm = deliver_prompt_to_dot_ax(&ax_nm, &r_nm, &cfg, "55942", "t-nm", "hi").unwrap_err();
    assert_eq!((e_nm.code, e_nm.exit_code), ("DOT_WINDOW_MISMATCH", 4));
    assert_eq!(ax_nm.world.borrow().press_calls.len(), 0);

    // 4c. Shell visit budget exhausted (> 1200 non-conversation shell nodes) -> DOT_WINDOW_MISMATCH
    let mut w_bud = FakeWorld::build_standard_dot_window(2);
    let root_b = w_bud.windows[0].node;
    let bloat = w_bud.group();
    for _ in 0..1_250 {
        let leaf = w_bud.group();
        w_bud.add_child(bloat, leaf);
    }
    // Insert bloat at beginning so reverse scan visits composer/mode first or at end so it exhausts budget
    w_bud.nodes[root_b.0].children.insert(0, bloat);
    let ax_bud = FakeAxBackend::new(w_bud);
    let r_bud = AxRunner::new(ax_bud.clone(), vec![]);
    let e_bud =
        deliver_prompt_to_dot_ax(&ax_bud, &r_bud, &cfg, "55942", "t-bud", "hi").unwrap_err();
    assert_eq!((e_bud.code, e_bud.exit_code), ("DOT_WINDOW_MISMATCH", 4));
    assert_eq!(ax_bud.world.borrow().set_value_calls.len(), 0);
}

#[test]
fn stepwise_reverify_prevents_overwriting_observed_concurrent_edits() {
    let cfg = BridgeConfig::default();

    // 1a. Branch 3A happy fallback (set_value stays placeholder -> focus -> replace_range_with_text -> press)
    let mut w_3a = FakeWorld::build_standard_dot_window(2);
    w_3a.set_value_mode = SetValueMode::StaysPlaceholder;
    w_3a.press_behavior = PressBehavior::AppendUserTurn("t-3a".into());
    let ax_3a = FakeAxBackend::new(w_3a);
    let r_3a = AxRunner::new(ax_3a.clone(), vec![]);
    deliver_prompt_to_dot_ax(&ax_3a, &r_3a, &cfg, "55942", "t-3a", "prompt 3a").unwrap();
    {
        let w = ax_3a.world.borrow();
        assert_eq!(w.set_focused_calls.len(), 1);
        assert_eq!(w.replace_calls.len(), 1);
        assert_eq!(w.replace_calls[0].1, 0);
        assert_eq!(w.replace_calls[0].2, "发送消息\n".encode_utf16().count());
        assert_eq!(w.press_calls.len(), 1);
    }

    // 1b. Branch 3B happy fallback (set_value writes text but Send stays disabled -> clear -> focus -> replace -> press)
    let mut w_3b = FakeWorld::build_standard_dot_window(2);
    w_3b.set_value_mode = SetValueMode::WritesTextButSendDisabled;
    w_3b.press_behavior = PressBehavior::AppendUserTurn("t-3b".into());
    let ax_3b = FakeAxBackend::new(w_3b);
    let r_3b = AxRunner::new(ax_3b.clone(), vec![]);
    deliver_prompt_to_dot_ax(&ax_3b, &r_3b, &cfg, "55942", "t-3b", "prompt 3b").unwrap();
    {
        let w = ax_3b.world.borrow();
        assert_eq!(w.set_value_calls.len(), 2);
        assert_eq!(w.set_value_calls[1].1, "");
        assert_eq!(w.set_focused_calls.len(), 1);
        assert_eq!(w.replace_calls.len(), 1);
        assert_eq!(w.press_calls.len(), 1);
    }

    // 2. User edits composer during 120ms wait -> 3B pre-clear reverify catches it, NO set_value(""), NO press, NO plaintext leak
    let secret_draft = "USER_PRIVATE_CONCURRENT_DRAFT_99182";
    let mut w_edit = FakeWorld::build_standard_dot_window(2);
    w_edit.set_value_mode = SetValueMode::WritesTextButSendDisabled;
    w_edit.on_sleep = Some(Box::new(move |w, _d| {
        if w.sleep_count == 2 {
            let cid = w.composer_id;
            w.nodes[cid.0].meta.value = Some(secret_draft.into());
        }
    }));
    let ax_edit = FakeAxBackend::new(w_edit);
    let r_edit = AxRunner::new(ax_edit.clone(), vec![]);
    let e_edit = deliver_prompt_to_dot_ax(&ax_edit, &r_edit, &cfg, "55942", "t-ed", "prompt ed")
        .unwrap_err();
    assert_eq!(
        (e_edit.code, e_edit.exit_code),
        ("DOT_COMPOSER_VERIFY_FAILED", 4)
    );
    assert!(!e_edit.message.contains(secret_draft));
    {
        let w = ax_edit.world.borrow();
        assert!(
            w.set_value_calls.iter().all(|(_, t)| !t.is_empty()),
            "must not clear user edit with set_value(\"\")"
        );
        assert_eq!(w.press_calls.len(), 0);
    }

    // 3. User types during set_focused -> post-focus reverify returns DOT_PARTIAL_WRITE (0 replace, 0 press)
    let mut w_foc = FakeWorld::build_standard_dot_window(2);
    w_foc.set_value_mode = SetValueMode::StaysPlaceholder;
    w_foc.on_set_focused = Some(Box::new(|w, _node| {
        let cid = w.composer_id;
        let sid = w.send_btn_id;
        w.nodes[cid.0].meta.value = Some("user typed during focus".into());
        w.nodes[sid.0].meta.enabled = Some(true);
        Ok(())
    }));
    let ax_foc = FakeAxBackend::new(w_foc);
    let r_foc = AxRunner::new(ax_foc.clone(), vec![]);
    let e_foc = deliver_prompt_to_dot_ax(&ax_foc, &r_foc, &cfg, "55942", "t-foc", "prompt foc")
        .unwrap_err();
    assert_eq!((e_foc.code, e_foc.exit_code), ("DOT_PARTIAL_WRITE", 4));
    assert_eq!(ax_foc.world.borrow().replace_calls.len(), 0);
    assert_eq!(ax_foc.world.borrow().press_calls.len(), 0);

    // 4. Text mutated OR mode flipped to Codex right before press (in final open_window hook) -> DOT_COMPOSER_VERIFY_FAILED (0 press)
    for flip_codex in [false, true] {
        let mut w_pre = FakeWorld::build_standard_dot_window(2);
        w_pre.set_value_mode = SetValueMode::StaysPlaceholder;
        w_pre.on_open_window = Some(Box::new(move |w, _wid| {
            // After replace_range_with_text has run, mutate state right before Step 4 press check.
            if !w.replace_calls.is_empty() {
                if flip_codex {
                    let mid = w.mode_btn_id;
                    w.nodes[mid.0].meta.title = "切换模式，当前模式：Codex".into();
                    w.nodes[mid.0].meta.description = "切换模式，当前模式：Codex".into();
                } else {
                    let cid = w.composer_id;
                    w.nodes[cid.0].meta.value = Some("tampered right before press".into());
                }
            }
            Ok(())
        }));
        let ax_pre = FakeAxBackend::new(w_pre);
        let r_pre = AxRunner::new(ax_pre.clone(), vec![]);
        let e_pre = deliver_prompt_to_dot_ax(&ax_pre, &r_pre, &cfg, "55942", "t-pre", "prompt pre")
            .unwrap_err();
        assert_eq!(
            (e_pre.code, e_pre.exit_code),
            ("DOT_COMPOSER_VERIFY_FAILED", 4),
            "flip_codex={flip_codex}"
        );
        assert_eq!(ax_pre.world.borrow().press_calls.len(), 0);
    }
}

#[test]
fn post_press_failures_always_close_into_delivery_uncertain_and_check_disk_save() {
    let tmp = temp_dir("uncertain");
    let (cfg, doc) = base_cfg(&tmp);
    let wt = setup_wt(&tmp, "feat/demo-uncertain");
    let iss = issue_json(json!([
        {"id": CID, "body": "plan", "bodyTruncated": false, "createdAt": "2026-12-13T10:00:00Z"}
    ]));

    let cases: [(&str, PressBehavior); 3] = [
        (
            "t-press-err",
            PressBehavior::ReturnError(BridgeError::new("DOT_AX_ERROR", 4, "AXError -25204")),
        ),
        ("t-win-lost", PressBehavior::LoseWindowAfterPress),
        ("t-no-anchor", PressBehavior::NoAnchor),
    ];

    for (tid, behavior) in cases {
        let mut w = FakeWorld::build_standard_dot_window(4);
        w.press_behavior = behavior;
        let ax = FakeAxBackend::new(w);
        let runner = AxRunner::new(
            ax.clone(),
            vec![
                Ok(CmdOutput::ok(iss.clone())),
                Ok(CmdOutput::ok(DOCS_EMPTY)),
            ],
        );
        let out = run_with_runner(&dispatch_args(tid, &doc, &wt), &runner, Some(cfg.clone()));
        assert_eq!(out.exit_code, 4, "tid={tid} stdout={}", out.stdout);
        let v: Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(v["code"], "DOT_DELIVERY_UNCERTAIN", "tid={tid}");
        assert_eq!(v["details"]["state_persisted"], true, "tid={tid}");
        assert_eq!(
            ax.world.borrow().press_calls.len(),
            1,
            "zero auto-resend for {tid}"
        );
        assert_eq!(
            load_task_record(&cfg.state_dir, tid).unwrap().status,
            "delivery_uncertain"
        );
    }

    // Also test deadline exceeded during post-press probe -> DOT_DELIVERY_UNCERTAIN
    {
        let mut w = FakeWorld::build_standard_dot_window(4);
        w.press_behavior = PressBehavior::ExpireDeadlineAfterPress;
        let ax = FakeAxBackend::new(w);
        let runner = AxRunner::new(
            ax.clone(),
            vec![
                Ok(CmdOutput::ok(iss.clone())),
                Ok(CmdOutput::ok(DOCS_EMPTY)),
            ],
        );
        let out = run_with_runner(
            &dispatch_args("t-dl-exp", &doc, &wt),
            &runner,
            Some(cfg.clone()),
        );
        assert_eq!(out.exit_code, 4, "stdout={}", out.stdout);
        assert!(out.stdout.contains("DOT_DELIVERY_UNCERTAIN"));
        assert_eq!(ax.world.borrow().press_calls.len(), 1);
    }

    // State disk save failure after DOT_DELIVERY_UNCERTAIN -> preserves exit 4 + state_save_failed + state_persisted: false
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let tasks_dir = cfg.state_dir.join("tasks");
        let tasks_dir_hook = tasks_dir.clone();
        let mut w = FakeWorld::build_standard_dot_window(4);
        w.press_behavior = PressBehavior::NoAnchor;
        w.on_press = Some(Box::new(move |_, _| {
            let mut perms = fs::metadata(&tasks_dir_hook).unwrap().permissions();
            perms.set_mode(0o555);
            fs::set_permissions(&tasks_dir_hook, perms).unwrap();
            Ok(())
        }));
        let ax = FakeAxBackend::new(w);
        let runner = AxRunner::new(
            ax.clone(),
            vec![Ok(CmdOutput::ok(iss)), Ok(CmdOutput::ok(DOCS_EMPTY))],
        );
        let out = run_with_runner(
            &dispatch_args("t-save-fail", &doc, &wt),
            &runner,
            Some(cfg.clone()),
        );
        // Restore permissions before assertions so cleanup succeeds even on failure.
        let mut perms = fs::metadata(&tasks_dir).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&tasks_dir, perms).unwrap();

        assert_eq!(out.exit_code, 4, "stdout={}", out.stdout);
        let v: Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(v["code"], "DOT_DELIVERY_UNCERTAIN");
        assert!(
            v["message"]
                .as_str()
                .unwrap_or_default()
                .contains("state_save_failed"),
            "msg={}",
            v["message"]
        );
        assert_eq!(v["details"]["state_persisted"], false);
        assert!(v["details"]["save_error_code"].is_string());
    }

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn tail_pagination_240_cap_turn_isolation_two_beat_and_full_wait_e2e() {
    let tmp = temp_dir("tail-e2e");
    let (cfg, doc) = base_cfg(&tmp);
    let wt = setup_wt(&tmp, "feat/demo-tail");

    // 1. Depth-32 + 180 items in .message-list (> 3,500 total nodes).
    // Target user turn at 35th from end (index 145 of 180), followed by 2 dot bubbles
    // (with split brackets + AXHeading("dot") + AXTimeGroup) and a subsequent user + dot turn.
    let mut w = FakeWorld::build_standard_dot_window(145);
    let msg_list = w.message_list_id;
    let target_u = w.add_turn_article(
        "你",
        &[
            "[ORCA-DOT-TASK",
            ":t-tail-1",
            "]",
            "payload",
            "[END-ORCA-DOT-TASK",
            ":t-tail-1",
            "]",
        ],
        true,
    );
    let dot_b1 = w.add_turn_article("dot", &["收到，由子代理按方案执行。"], true);
    let dot_b2 = w.add_turn_article(
        "dot",
        &[
            "完成：",
            "[task_id: ",
            "t-tail-1",
            "] ",
            "[status: ",
            "completed",
            "] ",
            "[slugId: ",
            "tailslug1234",
            "]",
        ],
        true,
    );
    let next_u = w.add_turn_article(
        "你",
        &[
            "[ORCA-DOT-TASK:t-other]",
            "other",
            "[END-ORCA-DOT-TASK:t-other]",
        ],
        true,
    );
    let next_dot = w.add_turn_article(
        "dot",
        &["SHOULD_NOT_LEAK [task_id: t-tail-1] [status: blocked] [slugId: badslug99999]"],
        true,
    );
    w.add_child(msg_list, target_u); // 145 (35th from end when total=180)
    w.add_child(msg_list, dot_b1); // 146
    w.add_child(msg_list, dot_b2); // 147
    w.add_child(msg_list, next_u); // 148
    w.add_child(msg_list, next_dot); // 149
    for i in 150..180 {
        let spk = if i % 2 == 0 { "你" } else { "dot" };
        let art = w.add_turn_article(
            spk,
            &[&format!("later-turn-{i}"), "extra-1", "extra-2"],
            true,
        );
        w.add_child(msg_list, art);
    }
    assert!(w.nodes.len() > 3_500, "nodes={}", w.nodes.len());
    assert_eq!(w.nodes[msg_list.0].children.len(), 180);

    let ax = FakeAxBackend::new(w);
    let r_once = AxRunner::new(ax.clone(), vec![]);
    let poll = read_turn_dot_reply_once_ax(&ax, &r_once, &cfg, "55942", "t-tail-1").unwrap();
    let TurnReplyPoll::Ready(reply) = poll else {
        panic!("expected Ready, got {poll:?}");
    };
    assert!(
        reply.contains("收到，由子代理按方案执行。"),
        "reply={reply}"
    );
    assert!(reply.contains("[task_id: t-tail-1]"), "reply={reply}");
    assert!(reply.contains("[status: completed]"), "reply={reply}");
    assert!(reply.contains("[slugId: tailslug1234]"), "reply={reply}");
    assert!(
        !reply.contains("SHOULD_NOT_LEAK"),
        "leaked next turn: {reply}"
    );
    assert!(
        !reply.contains("22:30"),
        "AXTimeGroup should be stripped: {reply}"
    );
    {
        let wb = ax.world.borrow();
        assert!(
            wb.visited_message_indices.len() <= 48,
            "visited {} items (>48)",
            wb.visited_message_indices.len()
        );
        assert!(
            wb.visited_message_indices.iter().all(|&i| i >= 132),
            "first 132 items must never be accessed: {:?}",
            wb.visited_message_indices
        );
    }

    // 2. Target turn at 260th from end (beyond MAX_TAIL_ITEMS = 240) -> TurnReplyPoll::NotFound
    let mut w_260 = FakeWorld::build_standard_dot_window(0);
    let ml_260 = w_260.message_list_id;
    let old_u = w_260.add_turn_article(
        "你",
        &["[ORCA-DOT-TASK:t-old]", "[END-ORCA-DOT-TASK:t-old]"],
        false,
    );
    w_260.add_child(ml_260, old_u);
    let old_d = w_260.add_turn_article("dot", &["[task_id: t-old] [status: completed]"], false);
    w_260.add_child(ml_260, old_d);
    for i in 0..259 {
        let art = w_260.add_turn_article("dot", &[&format!("pad-{i}")], false);
        w_260.add_child(ml_260, art);
    }
    let ax_260 = FakeAxBackend::new(w_260);
    let r_260 = AxRunner::new(ax_260.clone(), vec![]);
    assert_eq!(
        read_turn_dot_reply_once_ax(&ax_260, &r_260, &cfg, "55942", "t-old").unwrap(),
        TurnReplyPoll::NotFound
    );
    assert!(ax_260.world.borrow().visited_message_indices.len() <= 240);

    // 3. Two-beat settled check: mutating reply between beat 1 and beat 2 returns None;
    //    stable two beats + 4-source fixture passes `wait` with exit 0.
    let mut w_set = FakeWorld::build_standard_dot_window(4);
    let ml_s = w_set.message_list_id;
    let u_s = w_set.add_turn_article(
        "你",
        &["[ORCA-DOT-TASK:t-tail-1]", "[END-ORCA-DOT-TASK:t-tail-1]"],
        true,
    );
    let d_s = w_set.add_turn_article(
        "dot",
        &["[task_id: t-tail-1] [status: completed] [slugId: tailslug1234]"],
        true,
    );
    w_set.add_child(ml_s, u_s);
    w_set.add_child(ml_s, d_s);
    let d_s_leaf =
        w_set.nodes[w_set.nodes[w_set.nodes[d_s.0].children[0].0].children[1].0].children[0];
    w_set.on_sleep = Some(Box::new(move |w, _| {
        if w.sleep_count == 1 {
            w.nodes[d_s_leaf.0].meta.value =
                Some("[task_id: t-tail-1] [status: completed] [slugId: tailslug9999]".into());
        }
    }));
    let ax_set = FakeAxBackend::new(w_set);
    let r_set = AxRunner::new(ax_set.clone(), vec![]);
    assert_eq!(
        read_settled_turn_reply(&r_set, &cfg, "55942", "t-tail-1").unwrap(),
        None
    );

    // Restore stable text for full 4-source wait E2E
    ax_set.world.borrow_mut().on_sleep = None;
    ax_set.world.borrow_mut().nodes[d_s_leaf.0].meta.value =
        Some("[task_id: t-tail-1] [status: completed] [slugId: tailslug1234]".into());
    let sha = git(&wt, &["rev-parse", "HEAD"]);
    let arch = cfg
        .plan_docs_root
        .as_ref()
        .unwrap()
        .join("demo-proj")
        .join("DEMO-120");
    let rec_val = json!({
        "task_id": "t-tail-1", "status": "in_progress",
        "created_at_epoch": 1760000000, "deadline_epoch": 1760000600, "updated_at_epoch": 1760000000,
        "requested_subagent_model": LOCKED_SUBAGENT_MODEL, "self_reported_only": true,
        "workspace_id": WS, "issue_uuid": UUID, "issue_identifier": "DEMO-120",
        "issue_url": "https://linear.app/acme/issue/DEMO-120/demo-task",
        "target_comment_id": CID, "target_comment_url": CURL,
        "project": "demo-proj",
        "plan_docs_root": cfg.plan_docs_root.as_ref().unwrap().to_string_lossy(),
        "plan_doc_path": doc.to_string_lossy(), "plan_doc_filename": "DEMO-120-plan.md",
        "worktree_path": wt.to_string_lossy(), "expected_branch": "feat/demo-tail",
        "baseline_head_sha": sha, "base_ref": "main", "resolved_base_sha": sha,
        "baseline_comment_ids": [CID], "baseline_doc_slug_ids": [], "baseline_doc_uuids": [],
        "baseline_archive_files": {"DEMO-120-plan.md": {"len": 7, "fnv1a64": fnv1a64_hex(b"# plan\n")}},
        "window_id": "55942"
    });
    save_task_record(&cfg.state_dir, &TaskRecord::from_json(&rec_val).unwrap()).unwrap();

    // Clean commit without AI attribution + matching archive + mounted doc + Linear comment
    fs::write(wt.join("feature.rs"), "pub fn tail_ok() {}\n").unwrap();
    git(&wt, &["add", "feature.rs"]);
    git(&wt, &["commit", "-m", "feat: add tail slice (DEMO-120)"]);
    let rep_body = "# Tail Report\nAll 4 sources verified.\n";
    fs::write(arch.join("DEMO-120-dev-r1.md"), rep_body).unwrap();

    let wait_comments = json!([
        {"id": "c-done-1", "body": "Done [task_id: t-tail-1] [status: completed] https://linear.app/acme/document/rep-tailslug1234", "bodyTruncated": false, "createdAt": "2026-12-13T10:05:00Z"},
        {"id": CID, "body": "plan", "bodyTruncated": false, "createdAt": "2026-12-13T10:00:00Z"}
    ]);
    let r_wait = AxRunner::with_handler(ax_set, move |prog, args| {
        match (prog, args[0].as_str()) {
        ("orca", "linear") => Ok(CmdOutput::ok(issue_json(wait_comments.clone()))),
        ("linear-idx", _) if args[1] == "list" => Ok(CmdOutput::ok(
            json!({"ok":true,"issue":"DEMO-120","documents":[{"id":"doc-tail-1","slugId":"tailslug1234","title":"R1","url":"https://linear.app/acme/document/rep-tailslug1234"}]}).to_string(),
        )),
        ("linear-idx", _) if args[1] == "get" => {
            let out_p = PathBuf::from(&args[args.iter().position(|a| a == "--out").unwrap() + 1]);
            fs::write(&out_p, rep_body).unwrap();
            Ok(CmdOutput::ok(
                json!({"ok":true,"document":{"id":"doc-tail-1","slugId":"tailslug1234","issue":{"identifier":"DEMO-120"}},"outPath":out_p.to_string_lossy(),"bytes":rep_body.len()}).to_string(),
            ))
        }
        _ => Err(BridgeError::new("UNEXPECTED_CMD", 4, format!("{prog} {args:?}"))),
    }
    });

    let wait_out = run_with_runner(
        &["wait", "--task-id", "t-tail-1"]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>(),
        &r_wait,
        Some(cfg.clone()),
    );
    assert_eq!(wait_out.exit_code, 0, "stdout={}", wait_out.stdout);
    assert_eq!(
        load_task_record(&cfg.state_dir, "t-tail-1").unwrap().status,
        "completed"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn readonly_doctor_deep_health_zero_setters_and_type_error_rejects_write() {
    let tmp = temp_dir("doctor-ro");
    let (cfg, doc) = base_cfg(&tmp);
    let wt = setup_wt(&tmp, "feat/demo-ro");

    // 1. ReadOnly doctor --json + read_turn_dot_reply_once with enhanced_ui = false -> 0 setters!
    let mut w = FakeWorld::build_standard_dot_window(132);
    w.enhanced_ui = false;
    let ax = FakeAxBackend::new(w);
    let r_doc = AxRunner::new(
        ax.clone(),
        vec![
            Ok(CmdOutput::ok("orca 1.4.305")),
            Ok(CmdOutput::ok("usage: linear-idx")),
        ],
    );
    let out = run_with_runner(
        &["doctor", "--json"]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>(),
        &r_doc,
        Some(cfg.clone()),
    );
    assert_eq!(out.exit_code, 0, "stdout={}", out.stdout);
    let val: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(val["ok"], true);
    assert_eq!(val["ax_trusted"], true);
    assert_eq!(
        val["checks"]["accessibility_permissions"]["driver"],
        "macos_native_ax"
    );
    let dw = &val["checks"]["dot_window"];
    assert_eq!(dw["ok"], true);
    assert_eq!(dw["driver"], "macos_native_ax");
    assert_eq!(dw["window_id"], "55942");
    assert_eq!(dw["mode_verified"], true);
    assert_eq!(dw["composer_found"], true);
    assert_eq!(dw["send_button_found"], true);
    assert_eq!(dw["message_list_found"], true);
    assert_eq!(dw["message_list_count"], 132);
    assert_eq!(dw["tail_slice_sampled"], 10);

    // Also run read_turn_dot_reply_once in ReadOnly
    let _ = read_turn_dot_reply_once(&r_doc, &cfg, "55942", "t-none").unwrap();
    assert_eq!(
        ax.world.borrow().setter_call_count,
        0,
        "ReadOnly doctor/read must perform zero setters even when enhanced_ui=false"
    );
    assert!(!ax.world.borrow().enhanced_ui);

    // 2. AXTextArea.AXValue type error -> dispatch fails with DOT_AX_ERROR (0 writes, 0 clicks)
    let mut w_type = FakeWorld::build_standard_dot_window(4);
    let cid = w_type.composer_id;
    w_type.nodes[cid.0].meta_err = Some(BridgeError::new(
        "DOT_AX_ERROR",
        4,
        "unexpected CFTypeID for AXValue on AXTextArea",
    ));
    let ax_type = FakeAxBackend::new(w_type);
    let iss = issue_json(json!([
        {"id": CID, "body": "plan", "bodyTruncated": false, "createdAt": "2026-12-13T10:00:00Z"}
    ]));
    let r_type = AxRunner::new(
        ax_type.clone(),
        vec![Ok(CmdOutput::ok(iss)), Ok(CmdOutput::ok(DOCS_EMPTY))],
    );
    let _rp = rendered_prompt_for(&cfg, "t-type-err", &doc, &wt, "feat/demo-ro");
    let o_type = run_with_runner(
        &dispatch_args("t-type-err", &doc, &wt),
        &r_type,
        Some(cfg.clone()),
    );
    assert_eq!(o_type.exit_code, 4, "stdout={}", o_type.stdout);
    assert!(
        o_type.stdout.contains("DOT_AX_ERROR"),
        "stdout={}",
        o_type.stdout
    );
    assert_eq!(ax_type.world.borrow().set_value_calls.len(), 0);
    assert_eq!(ax_type.world.borrow().press_calls.len(), 0);

    let _ = fs::remove_dir_all(&tmp);
}
