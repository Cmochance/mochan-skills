//! Cocoa objects stay on the main thread. Background jobs exchange plain Rust data
//! only. The HTML page may request predefined actions, never shell text or a URL.
use crate::agy_models::{PersistedModelStatsV1, collect_model_stats, load_cached_model_stats};
use crate::cache::{PersistedCacheV1, load_cache, update_cache_locked};
use crate::e2b::{
    E2B_CACHE_TTL_MS, E2bProbeResult, commit_e2b_snapshot, matching_cached_e2b, probe_e2b,
};
use crate::http_curl::{Clock, CurlHttpClient, OsSubprocessRunner, SystemClock};
use crate::model::{CollectConfig, E2bSnapshot, ProbeErrorCode, ProbePaths, ProviderTab};
use crate::orca_accounts::{
    AccountError, Accounts, Host, SwitchOutcome, list_accounts, open_provider_login_terminal,
    select_with_accounts,
};
use crate::popover_html::{
    PopoverStateJson, SubView, UiAction, e2b_diag_message, effective_entry, poll_snapshot,
    resolve_entry,
};
use crate::popover_ipc::{Daemon, IpcCommand, ToggleDecision, decide_entry_toggle};
use crate::popover_surface_macos::{
    Anchor, Surface, drain_ui_actions, set_outside_click, take_outside_click,
};
use block2::RcBlock;
use objc2::{MainThreadMarker, rc::autoreleasepool};
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSEvent, NSEventMask};
use objc2_foundation::{NSDate, NSDefaultRunLoopMode};
use std::{
    ptr::NonNull,
    sync::mpsc,
    time::{Duration, Instant},
};

fn explain(error: AccountError) -> &'static str {
    use AccountError::*;
    match error {
        HostCliMissing => "未找到可执行的 Orca CLI，仅显示本地额度。",
        RuntimeUnavailable => "Orca 运行环境不可用，请确认客户端已启动。",
        InvalidSelection => "账号不可用，请刷新后重试。",
        SwitchFailed => "切换失败，请检查 Orca 账号设置。",
        SelectSucceededRefreshFailed => "已切换，但额度尚未确认。请刷新，不要重复切换。",
        NoActiveWorkspace => "请先在 Orca 打开本机工作树。",
        TerminalCreateFailed => "无法确认本机工作树或创建终端，请检查 Orca。",
        Timeout => "Orca 响应超时，请先刷新核对结果。",
        Unavailable => "账号列表暂不可用，显示上次可用额度。",
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Job {
    List,
    Telemetry(bool),
    Models,
    E2b,
    Refresh,
    Select(ProviderTab, String),
    Login(ProviderTab),
}

fn dispatch_login_job(tab: ProviderTab, provider: ProviderTab) -> Option<Job> {
    if provider == tab
        && matches!(
            provider,
            ProviderTab::Codex | ProviderTab::Kiro | ProviderTab::E2b
        )
    {
        Some(Job::Login(provider))
    } else {
        None
    }
}

struct Snapshot {
    accounts: Accounts,
    cache: PersistedCacheV1,
    model_stats: PersistedModelStatsV1,
    e2b_health: Option<(Option<u64>, bool, ProbeErrorCode)>,
    e2b_ephemeral: Option<E2bSnapshot>,
    message: &'static str,
}

impl Snapshot {
    fn read(paths: &ProbePaths) -> Self {
        Self {
            accounts: Accounts::default(),
            cache: load_cache(&paths.cache_file).unwrap_or_default(),
            model_stats: load_cached_model_stats(paths).unwrap_or_default(),
            e2b_health: None,
            e2b_ephemeral: None,
            message: "",
        }
    }

    fn apply_e2b_probe_result(&mut self, paths: &ProbePaths, res: &E2bProbeResult) {
        if !res.snapshot.stale && res.snapshot.diag.is_none() && res.snapshot.has_data() {
            if res.should_persist {
                let mut committed = false;
                let _ = update_cache_locked(&paths.cache_file, |latest| {
                    committed = commit_e2b_snapshot(latest, paths, res);
                });
                if committed {
                    self.e2b_health = None;
                    self.e2b_ephemeral = None;
                    self.message = "";
                }
            } else {
                self.e2b_ephemeral = Some(res.snapshot.clone());
                self.e2b_health = None;
                self.message = "";
            }
        } else if let Some(code) = res.snapshot.diag {
            self.e2b_ephemeral = None;
            self.e2b_health = Some((res.snapshot.scope_tag, res.snapshot.stale, code));
            self.message = e2b_diag_message(res.snapshot.stale, code);
        }
        self.reload_cache(paths);
    }

    fn reload_cache(&mut self, paths: &ProbePaths) {
        self.model_stats = load_cached_model_stats(paths).unwrap_or_default();
        if let Some(cache) = load_cache(&paths.cache_file) {
            if (cache.ag_switch_epoch, cache.ag_account_tag)
                != (self.cache.ag_switch_epoch, self.cache.ag_account_tag)
            {
                self.hide_previous(ProviderTab::Antigravity);
            }
            if (cache.codex_switch_epoch, cache.codex_account_tag)
                != (self.cache.codex_switch_epoch, self.cache.codex_account_tag)
            {
                self.hide_previous(ProviderTab::Codex);
            }
            self.cache = cache;
        }
    }

    fn update(&mut self, paths: &ProbePaths, mut cfg: CollectConfig, job: Job) {
        cfg.force_refresh = true;
        cfg.cached_only = false;
        let runner = OsSubprocessRunner;
        let http = CurlHttpClient::new(&runner);
        let host = Host {
            paths,
            cfg: &cfg,
            runner: &runner,
            http: &http,
            clock: &SystemClock,
        };
        let list = || list_accounts(paths, &runner);
        self.message = "";
        let result = match job {
            Job::List => list(),
            Job::Telemetry(focused) => {
                let _ = crate::telemetry_cache::refresh(
                    paths,
                    Some(&self.accounts),
                    focused,
                    SystemClock.now_epoch_ms(),
                    Instant::now() + Duration::from_secs(if focused { 3 } else { 6 }),
                );
                self.reload_cache(paths);
                return;
            }
            Job::Models => {
                self.reload_cache(paths);
                self.model_stats = collect_model_stats(
                    paths,
                    &SystemClock,
                    Instant::now() + crate::cli::GLOBAL_BUDGET,
                );
                return;
            }
            Job::E2b => {
                self.reload_cache(paths);
                let res = probe_e2b(
                    paths,
                    &self.cache,
                    true,
                    Instant::now() + crate::cli::GLOBAL_BUDGET,
                    &SystemClock,
                    &http,
                );
                self.apply_e2b_probe_result(paths, &res);
                return;
            }
            Job::Refresh => std::thread::scope(|threads| {
                let collect = threads
                    .spawn(|| crate::collect_all(&cfg, paths, &SystemClock, &runner, host.http));
                let rows = list();
                match collect.join() {
                    Ok(out) => {
                        if cfg.enable_e2b
                            && !out.items.e2b.text.contains("--")
                            && !out.items.e2b.text.ends_with('*')
                        {
                            self.e2b_health = None;
                        }
                    }
                    Err(_) => self.message = "采集失败，请稍后再试。",
                }
                rows
            }),
            Job::Select(provider, id) => {
                let result = select_with_accounts(&host, &self.accounts, provider, &id);
                match result {
                    Ok((SwitchOutcome::Switched, Some(accounts))) => {
                        self.message = "已切换，新会话将使用该账号。";
                        Ok(accounts)
                    }
                    Ok(_) => {
                        self.hide_previous(provider);
                        Err(AccountError::SelectSucceededRefreshFailed)
                    }
                    Err(
                        error
                        @ (AccountError::SelectSucceededRefreshFailed | AccountError::Timeout),
                    ) => {
                        self.hide_previous(provider);
                        self.message = explain(error);
                        return;
                    }
                    Err(error) => Err(error),
                }
            }
            Job::Login(provider) => match open_provider_login_terminal(&host, provider) {
                Ok(()) => {
                    self.message = "请在新终端完成登录，再返回刷新。";
                    Ok(std::mem::take(&mut self.accounts))
                }
                Err(e) => Err(e),
            },
        };
        self.reload_cache(paths);
        match result {
            Ok(accounts) => self.accounts = accounts,
            Err(error) => self.message = explain(error),
        }
    }

    fn hide_previous(&mut self, provider: ProviderTab) {
        self.accounts.rows.retain(|r| r.provider != provider);
        match provider {
            ProviderTab::Antigravity => self.cache.antigravity = None,
            ProviderTab::Codex => self.cache.codex = None,
            ProviderTab::Kiro
            | ProviderTab::Models
            | ProviderTab::OpenCode
            | ProviderTab::E2b
            | ProviderTab::Session => {}
        }
    }
}

struct State {
    paths: ProbePaths,
    cfg: CollectConfig,
    tab: ProviderTab,
    view: SubView,
    views: std::collections::HashMap<ProviderTab, SubView>,
    snapshot: Snapshot,
    busy: Option<mpsc::Receiver<Snapshot>>,
    next_open: Option<Job>,
    hidden_since: Option<Instant>,
    auto_hide: Option<(i64, ProviderTab)>,
    painted: Instant,
    dropdown_open: bool,
}

impl State {
    fn new(paths: ProbePaths) -> Self {
        Self {
            snapshot: Snapshot::read(&paths),
            paths,
            cfg: CollectConfig::default(),
            tab: ProviderTab::Codex,
            view: SubView::Quota,
            views: Default::default(),
            busy: None,
            next_open: None,
            hidden_since: Some(Instant::now()),
            auto_hide: None,
            painted: Instant::now(),
            dropdown_open: false,
        }
    }

    fn start(&mut self, job: Job) {
        if self.busy.is_some() {
            // A new status-bar click must not get lost behind another pane's scan.
            if matches!(job, Job::List | Job::Models | Job::Telemetry(_) | Job::E2b) {
                self.next_open = Some(job);
            }
            return;
        }
        if matches!(job, Job::List | Job::E2b) {
            self.snapshot.reload_cache(&self.paths);
        }
        let (tx, rx) = mpsc::channel();
        let mut next = Snapshot {
            cache: self.snapshot.cache.clone(),
            model_stats: self.snapshot.model_stats.clone(),
            accounts: self.snapshot.accounts.clone(),
            e2b_health: self.snapshot.e2b_health,
            e2b_ephemeral: self.snapshot.e2b_ephemeral.clone(),
            message: "",
        };
        self.snapshot.message = "";
        if let Job::Select(provider, _) = job {
            self.snapshot.hide_previous(provider);
            self.snapshot.message = "正在切换并核实新账号额度…";
        }
        let paths = self.paths.clone();
        let cfg = self.cfg.clone();
        std::thread::spawn(move || {
            next.update(&paths, cfg, job);
            let _ = tx.send(next);
        });
        self.busy = Some(rx);
    }

    fn finish(&mut self) -> bool {
        let Some(rx) = &self.busy else { return false };
        match rx.try_recv() {
            Ok(snapshot) => self.snapshot = snapshot,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.snapshot.message = "读取失败，请刷新重试。"
            }
            Err(mpsc::TryRecvError::Empty) => return false,
        }
        self.busy = None;
        if let Some(next) = self.next_open.take() {
            self.start(next)
        }
        true
    }

    fn build_popover_state(&self, now_ms: i64) -> PopoverStateJson {
        let mut state = PopoverStateJson::new(
            self.tab,
            &self.cfg,
            &self.snapshot.cache,
            &self.snapshot.accounts,
            now_ms,
            self.paths.orca_bin.is_some(),
        )
        .with_model_stats(
            &self.snapshot.model_stats,
            &self.snapshot.cache,
            &self.snapshot.accounts,
        );
        state.view = self.view;
        state.telemetry =
            crate::telemetry_cache::view(&self.paths, self.view == SubView::Analytics);
        state.loading = self.busy.is_some();
        state.message = self.snapshot.message.into();
        state.with_e2b_ephemeral(
            &self.snapshot.cache,
            &self.paths,
            self.snapshot.e2b_health,
            self.snapshot.e2b_ephemeral.as_ref(),
        )
    }

    fn paint(&mut self, surface: &Surface, reopen: bool) {
        if self.hidden_since.is_some() {
            return;
        }
        let state = self.build_popover_state(SystemClock.now_epoch_ms());
        surface.paint(&state, reopen);
        self.painted = Instant::now();
    }

    fn hide(&mut self, surface: &Surface) {
        self.dropdown_open = false;
        self.next_open = None;
        surface.panel.orderOut(None);
        self.hidden_since = Some(Instant::now());
    }
}

pub fn run(paths: ProbePaths) -> i32 {
    let Some(mtm) = MainThreadMarker::new() else {
        return 1;
    };
    let daemon = match Daemon::bind(&paths.runtime_dir) {
        Ok(Some(d)) => d,
        Ok(None) => return 0,
        Err(_) => return 1,
    };
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    app.finishLaunching();
    let mut surface = Surface::new(mtm);
    let mut state = State::new(paths);
    let start = Instant::now();
    let mut checked = start;
    let mut painted_telemetry = None;
    let monitor = NSEvent::addGlobalMonitorForEventsMatchingMask_handler(
        NSEventMask::LeftMouseDown | NSEventMask::RightMouseDown | NSEventMask::OtherMouseDown,
        &RcBlock::new(|_: NonNull<NSEvent>| set_outside_click()),
    );
    loop {
        let stop = autoreleasepool(|_| {
            let timeout = if state.hidden_since.is_some() {
                0.075
            } else {
                0.020
            };
            if let Some(event) = app.nextEventMatchingMask_untilDate_inMode_dequeue(
                NSEventMask::Any,
                Some(&NSDate::dateWithTimeIntervalSinceNow(timeout)),
                unsafe { NSDefaultRunLoopMode },
                true,
            ) {
                app.sendEvent(&event)
            }
            let ms = start.elapsed().as_millis() as i64;
            if take_outside_click() && state.hidden_since.is_none() {
                state.auto_hide = Some((ms, effective_entry(state.tab, state.view)));
                state.hide(&surface);
            }
            if let Ok(Some(cmd)) = daemon.receive() {
                match cmd {
                    IpcCommand::Close => return true,
                    IpcCommand::Toggle { provider, config } => {
                        state.dropdown_open = false;
                        match decide_entry_toggle(
                            state.hidden_since.is_none(),
                            effective_entry(state.tab, state.view),
                            state.auto_hide.take(),
                            provider,
                            &config,
                            ms,
                        ) {
                            ToggleDecision::Hide => state.hide(&surface),
                            ToggleDecision::SuppressSameItemReopen => {}
                            ToggleDecision::Show(incoming) => {
                                (state.tab, state.view) = resolve_entry(incoming, &state.views);
                                state.cfg = config;
                                state.hidden_since = None;
                                surface.anchor = Anchor::capture(mtm);
                                surface.resize(effective_entry(state.tab, state.view), state.view);
                                let now_ms = SystemClock.now_epoch_ms();
                                match incoming {
                                    ProviderTab::Models => state.start(Job::Models),
                                    ProviderTab::Session => state.start(Job::Telemetry(true)),
                                    ProviderTab::OpenCode => state.start(Job::Telemetry(false)),
                                    ProviderTab::E2b => {
                                        state.snapshot.reload_cache(&state.paths);
                                        let needs_fetch = state.snapshot.e2b_health.is_some()
                                            || !matches!(
                                                matching_cached_e2b(
                                                    &state.snapshot.cache,
                                                    &state.paths
                                                ),
                                                Ok(Some(c))
                                                    if now_ms.saturating_sub(c.updated_at_ms)
                                                        < E2B_CACHE_TTL_MS
                                            );
                                        if needs_fetch {
                                            state.start(Job::E2b);
                                        }
                                    }
                                    _ => state.start(Job::List),
                                }
                                state.paint(&surface, true);
                                surface.panel.makeKeyAndOrderFront(None);
                            }
                        }
                    }
                }
            }
            for action in drain_ui_actions() {
                match action {
                    UiAction::Ready => {
                        surface.ready = true;
                        state.paint(&surface, true);
                    }
                    _ if state.hidden_since.is_some() => continue,
                    UiAction::Close => state.hide(&surface),
                    _ if !action.allowed(state.tab, state.view) => continue,
                    UiAction::Dropdown { open } => state.dropdown_open = open,
                    UiAction::SetSubView { view } => {
                        state.dropdown_open = false;
                        state.view = view;
                        if view != SubView::Models {
                            state.views.insert(state.tab, view);
                        } else {
                            state.start(Job::Models);
                        }
                        surface.resize(effective_entry(state.tab, state.view), state.view);
                        if matches!(view, SubView::Analytics | SubView::Models) {
                            state.paint(&surface, false);
                        }
                    }
                    UiAction::ResizeHeight { height } => {
                        surface.height = f64::from(height.clamp(160, 1200));
                        surface.resize(effective_entry(state.tab, state.view), state.view);
                    }
                    action if state.busy.is_none() => {
                        match action {
                            UiAction::Refresh if state.tab == ProviderTab::E2b => {
                                state.start(Job::E2b)
                            }
                            UiAction::Refresh if state.view == SubView::Models => {
                                state.start(Job::Models)
                            }
                            UiAction::Refresh => state.start(Job::Refresh),
                            UiAction::RefreshTelemetry => {
                                state.start(Job::Telemetry(state.tab == ProviderTab::Session))
                            }
                            UiAction::Select { provider, id } if provider == state.tab => {
                                state.start(Job::Select(provider, id))
                            }
                            UiAction::Login { provider } => {
                                if let Some(job) = dispatch_login_job(state.tab, provider) {
                                    state.start(job);
                                } else {
                                    continue;
                                }
                            }
                            _ => continue,
                        }
                        state.paint(&surface, false);
                    }
                    _ => {}
                }
            }
            if !state.dropdown_open {
                let visible = state.hidden_since.is_none();
                let changed = visible
                    && matches!(
                        state.view,
                        SubView::Analytics | SubView::ContextWindow | SubView::SessionStats
                    )
                    && checked.elapsed() >= Duration::from_millis(500)
                    && {
                        checked = Instant::now();
                        poll_snapshot(state.dropdown_open, &mut painted_telemetry, || {
                            crate::cache::cache_file_identity(&state.paths.telemetry_snapshot_file)
                        })
                    };
                let finished = state.finish();
                if finished
                    || changed
                    || visible && state.painted.elapsed() >= Duration::from_secs(30)
                {
                    if !finished && state.view == SubView::Models && state.busy.is_none() {
                        state.snapshot.reload_cache(&state.paths);
                    }
                    state.paint(&surface, false)
                }
            }
            state
                .hidden_since
                .is_some_and(|t| t.elapsed() >= Duration::from_secs(600))
        });
        if stop {
            break;
        }
    }
    if let Some(token) = monitor {
        // SAFETY: this token was returned by the monitor registration above.
        unsafe { NSEvent::removeMonitor(&token) }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_paths() -> (std::path::PathBuf, ProbePaths) {
        let dir = std::env::temp_dir().join(format!(
            "qb-macos-state-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut p = ProbePaths::default_from_env();
        p.runtime_dir = dir.join("runtime");
        p.cache_file = dir.join("cache/cache-v1.json");
        p.e2b_config_path = dir.join("e2b/config.json");
        p.telemetry_snapshot_file = dir.join("runtime/telemetry.json");
        (dir, p)
    }

    #[test]
    fn t5_busy_queues_e2b_in_next_open_and_preserves_500_error_until_committed_success() {
        let (dir, paths) = temp_paths();
        fs::create_dir_all(paths.e2b_config_path.parent().unwrap()).unwrap();
        fs::write(
            &paths.e2b_config_path,
            serde_json::json!({
                "version": 2,
                "identity": {"email": "tester@example.invalid"},
                "tokens": {"access_token": "tok_ok", "refresh_token": "rt_ok"},
                "projectId": "proj_1"
            })
            .to_string(),
        )
        .unwrap();
        let cfg = crate::e2b::read_and_validate_e2b_config(&paths.e2b_config_path).unwrap();
        let mut state = State::new(paths.clone());
        state.tab = ProviderTab::E2b;
        state.view = SubView::Quota;

        // 1. Busy (simulating Models scan in flight) -> start(Job::E2b) queues in next_open and launches on finish()
        let (tx, rx) = mpsc::channel();
        state.busy = Some(rx);
        state.start(Job::E2b);
        assert_eq!(state.next_open, Some(Job::E2b));
        tx.send(Snapshot::read(&paths)).unwrap();
        assert!(state.finish());
        assert!(state.next_open.is_none());
        assert!(state.busy.is_some());
        state.busy = None;

        // 2. HTTP 500 failure sets e2b_health; reopen retains diagnostic until a valid committed snapshot succeeds
        let fail_res = E2bProbeResult {
            snapshot: E2bSnapshot {
                scope_tag: cfg.scope_tag,
                workspace_tag: 0,
                has_project: true,
                credit_state_ok: true,
                remaining_usd: None,
                ledger_balance_usd: None,
                total_granted_usd: None,
                month_to_date_usd: 0.0,
                today_utc_used_usd: 0.0,
                lifetime_used_usd: 0.0,
                lifetime_vcpu_usd: 0.0,
                lifetime_ram_usd: 0.0,
                lifetime_vcpu_secs: 0.0,
                lifetime_ram_gib_secs: 0.0,
                today_sandboxes: 0,
                month_sandboxes: 0,
                lifetime_sandboxes: 0,
                running_sandboxes: None,
                paused_sandboxes: None,
                nearest_expires_at_ms: None,
                daily_30d: vec![],
                invoices: vec![],
                updated_at_ms: 1_766_200_000_000,
                stale: false,
                diag: Some(ProbeErrorCode::HttpStatusFailure),
            },
            expected_epoch: 0,
            should_persist: false,
        };
        state.snapshot.apply_e2b_probe_result(&paths, &fail_res);
        assert_eq!(
            state.snapshot.e2b_health,
            Some((cfg.scope_tag, false, ProbeErrorCode::HttpStatusFailure))
        );
        // Simulate hide + reopen (clears transient message, keeps e2b_health)
        state.snapshot.message = "";
        let reopened = state.build_popover_state(1_766_200_000_000);
        assert_eq!(reopened.e2b["diag"], "http_error");
        assert!(!reopened.message.is_empty());

        // Successful committed snapshot clears e2b_health and message
        let ok_res = E2bProbeResult {
            snapshot: E2bSnapshot {
                workspace_tag: 99,
                remaining_usd: Some(99.49),
                ledger_balance_usd: Some(99.93),
                total_granted_usd: Some(100.0),
                diag: None,
                ..fail_res.snapshot
            },
            expected_epoch: 0,
            should_persist: true,
        };
        state.snapshot.apply_e2b_probe_result(&paths, &ok_res);
        assert!(state.snapshot.e2b_health.is_none());
        let recovered = state.build_popover_state(1_766_200_000_000);
        assert!(recovered.e2b["diag"].is_null());
        assert!(recovered.message.is_empty());

        // 3. Login dispatch allows same-tab E2B and blocks cross-tab
        assert_eq!(
            dispatch_login_job(ProviderTab::E2b, ProviderTab::E2b),
            Some(Job::Login(ProviderTab::E2b))
        );
        assert_eq!(
            dispatch_login_job(ProviderTab::Codex, ProviderTab::E2b),
            None
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
