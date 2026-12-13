//! Cocoa objects stay on the main thread. Background jobs exchange plain Rust data
//! only. The HTML page may request predefined actions, never shell text or a URL.
use crate::agy_models::{PersistedModelStatsV1, collect_model_stats, load_cached_model_stats};
use crate::cache::{PersistedCacheV1, load_cache};
use crate::http_curl::{Clock, CurlHttpClient, OsSubprocessRunner, SystemClock};
use crate::model::{CollectConfig, ProbePaths, ProviderTab};
use crate::orca_accounts::{
    AccountError, Accounts, Host, SwitchOutcome, list_accounts, open_provider_login_terminal,
    select_with_accounts,
};
use crate::popover_geom::{Rect, Screen, cg_rect_to_appkit, compute_popover_frame};
use crate::popover_html::{
    NavigationGate, PopoverStateJson, SubView, UiAction, effective_entry, encode_js_state_call,
    poll_snapshot, popover_html, resolve_entry,
};
use crate::popover_ipc::{Daemon, IpcCommand, ToggleDecision, decide_entry_toggle};
use block2::{DynBlock, RcBlock};
use objc2::{
    MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::{Retained, autoreleasepool},
    runtime::{AnyObject, ProtocolObject},
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSColor, NSEvent,
    NSEventMask, NSPanel, NSScreen, NSWindowStyleMask,
};
use objc2_core_graphics::{CGWindowListCopyWindowInfo, CGWindowListOption};
use objc2_foundation::{
    NSArray, NSDate, NSDefaultRunLoopMode, NSDictionary, NSNumber, NSObject, NSObjectProtocol,
    NSPoint, NSRect, NSSize, NSString, ns_string,
};
use objc2_web_kit::{
    WKNavigationAction, WKNavigationActionPolicy, WKNavigationDelegate, WKScriptMessage,
    WKScriptMessageHandler, WKUserContentController, WKWebView, WKWebViewConfiguration,
};
use std::{
    cell::{Cell, RefCell},
    ptr::NonNull,
    sync::mpsc,
    time::{Duration, Instant},
};

thread_local! {
    static UI: RefCell<Vec<UiAction>> = const { RefCell::new(Vec::new()) };
    static OUTSIDE: Cell<bool> = const { Cell::new(false) };
    static NAV: RefCell<NavigationGate> = RefCell::default();
}
define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    struct Bridge;
    unsafe impl NSObjectProtocol for Bridge {}
    unsafe impl WKScriptMessageHandler for Bridge {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        fn post(&self, _: &WKUserContentController, message: &WKScriptMessage) {
            // SAFETY: WebKit invokes this delegate on the main thread.
            if unsafe { message.frameInfo().isMainFrame() }
                && let Ok(text) = unsafe { message.body() }.downcast::<NSString>()
                && text.length() <= 1024
                && let Ok(action) = serde_json::from_str(&text.to_string())
            {
                UI.with_borrow_mut(|q| q.push(action));
            }
        }
    }
    unsafe impl WKNavigationDelegate for Bridge {
        #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
        fn policy(
            &self,
            _: &WKWebView,
            action: &WKNavigationAction,
            handler: &DynBlock<dyn Fn(WKNavigationActionPolicy)>,
        ) {
            // SAFETY: only inspect the target and request for this navigation; complete once.
            let main = unsafe { action.targetFrame().is_some_and(|f| f.isMainFrame()) };
            let url = unsafe { action.request() }
                .URL()
                .and_then(|u| u.absoluteString())
                .map(|s| s.to_string())
                .unwrap_or_default();
            let allow = NAV.with_borrow_mut(|gate| gate.allow_navigation(main, &url));
            handler.call((if allow {
                WKNavigationActionPolicy::Allow
            } else {
                WKNavigationActionPolicy::Cancel
            },));
        }
    }
);
define_class!(
    #[unsafe(super(NSPanel))]
    #[thread_kind = MainThreadOnly]
    struct QuotaPanel;
    impl QuotaPanel {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key(&self)->bool {true}
    }
);

fn rect(r: NSRect) -> Rect {
    Rect {
        x: r.origin.x,
        y: r.origin.y,
        width: r.size.width,
        height: r.size.height,
    }
}
fn ns(r: Rect) -> NSRect {
    NSRect::new(NSPoint::new(r.x, r.y), NSSize::new(r.width, r.height))
}

// Only window metadata: CGWindow bounds and NSScreen coordinates are both points.
fn orca_window(primary_height: f64, mouse: (f64, f64)) -> Option<Rect> {
    let info = CGWindowListCopyWindowInfo(CGWindowListOption::OptionOnScreenOnly, 0)?;
    type Dict = NSDictionary<NSString, AnyObject>;
    // SAFETY: CGWindowListCopyWindowInfo returns an array of window dictionaries.
    // CFArray/CFDictionary are toll-free bridged; 'info' owns them through iteration.
    let windows: &NSArray<Dict> = unsafe { &*std::ptr::from_ref(&*info).cast() };
    let mut first = None;
    for window in windows.iter() {
        let Some(bounds) = (|| {
            if window
                .objectForKey(ns_string!("kCGWindowOwnerName"))?
                .downcast_ref::<NSString>()?
                .to_string()
                != "Orca"
                || window
                    .objectForKey(ns_string!("kCGWindowLayer"))?
                    .downcast_ref::<NSNumber>()?
                    .intValue()
                    != 0
            {
                return None;
            }
            let bounds = window.objectForKey(ns_string!("kCGWindowBounds"))?;
            let dict = bounds.downcast_ref::<NSDictionary>()?;
            let num = |key: &NSString| {
                Some(
                    dict.objectForKey(key)?
                        .downcast_ref::<NSNumber>()?
                        .doubleValue(),
                )
            };
            Some(Rect {
                x: num(ns_string!("X"))?,
                y: num(ns_string!("Y"))?,
                width: num(ns_string!("Width"))?,
                height: num(ns_string!("Height"))?,
            })
        })() else {
            continue;
        };
        if bounds.width < 100. || bounds.height < 64. {
            continue;
        }
        let w = cg_rect_to_appkit(bounds, primary_height);
        if (w.x..w.x + w.width).contains(&mouse.0) && (w.y..w.y + w.height).contains(&mouse.1) {
            return Some(w);
        }
        first.get_or_insert(w);
    }
    first
}
#[derive(Default)]
struct Anchor {
    mouse: (f64, f64),
    window: Option<Rect>,
    screens: Vec<Screen>,
}
impl Anchor {
    fn capture(mtm: MainThreadMarker) -> Self {
        let point = NSEvent::mouseLocation();
        let mouse = (point.x, point.y);
        let screens: Vec<_> = NSScreen::screens(mtm)
            .iter()
            .map(|s| Screen {
                frame: rect(s.frame()),
                visible: rect(s.visibleFrame()),
            })
            .collect();
        let window = screens
            .first()
            .and_then(|s| orca_window(s.frame.height, mouse));
        Self {
            mouse,
            window,
            screens,
        }
    }
    fn frame(&self, tab: ProviderTab, height: f64, width: f64) -> NSRect {
        ns(compute_popover_frame(
            self.window,
            self.mouse,
            tab,
            &self.screens,
            height,
            width,
        ))
    }
}

struct Surface {
    panel: Retained<QuotaPanel>,
    web: Retained<WKWebView>,
    _bridge: Retained<Bridge>,
    anchor: Anchor,
    height: f64,
    ready: bool,
}
impl Surface {
    fn new(mtm: MainThreadMarker) -> Self {
        let frame = ns(Rect {
            x: 0.,
            y: 0.,
            width: 440.,
            height: 340.,
        });
        // SAFETY: all views & delegates are created/retained and used on the main
        // thread; this panel is hidden rather than released on dismissal.
        unsafe {
            let bridge: Retained<Bridge> = msg_send![Bridge::alloc(mtm), init];
            let config = WKWebViewConfiguration::new(mtm);
            config.setWebsiteDataStore(&objc2_web_kit::WKWebsiteDataStore::nonPersistentDataStore(
                mtm,
            ));
            config.userContentController().addScriptMessageHandler_name(
                ProtocolObject::from_ref(&*bridge),
                ns_string!("quotaBar"),
            );
            let web = WKWebView::initWithFrame_configuration(WKWebView::alloc(mtm), frame, &config);
            web.setNavigationDelegate(Some(ProtocolObject::from_ref(&*bridge)));
            web.setWantsLayer(true);
            if let Some(layer) = web.layer() {
                let _: () = msg_send![&*layer,setCornerRadius:15.0_f64];
                layer.setMasksToBounds(true);
            }
            let mask = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
            let panel: Retained<QuotaPanel> = msg_send![QuotaPanel::alloc(mtm),initWithContentRect:frame, styleMask:mask, backing:NSBackingStoreType::Buffered, defer:false];
            panel.setReleasedWhenClosed(false);
            panel.setHidesOnDeactivate(false);
            panel.setFloatingPanel(true);
            panel.setOpaque(false);
            panel.setHasShadow(true);
            panel.setBackgroundColor(Some(&NSColor::clearColor()));
            panel.setContentView(Some(&web));
            web.loadHTMLString_baseURL(&NSString::from_str(&popover_html()), None);
            Self {
                panel,
                web,
                _bridge: bridge,
                anchor: Anchor::default(),
                height: 340.,
                ready: false,
            }
        }
    }
    fn paint(&self, state: &PopoverStateJson, reopen: bool) {
        if !self.ready {
            return;
        }
        let Ok(mut value) = serde_json::to_value(state) else {
            return;
        };
        value["reopen"] = reopen.into();
        let script = encode_js_state_call(&value);
        // SAFETY: a fixed function and JSON-encoded data only, no callback.
        unsafe {
            self.web
                .evaluateJavaScript_completionHandler(&NSString::from_str(&script), None)
        }
    }
    fn resize(&self, tab: ProviderTab, view: SubView) {
        self.panel
            .setFrame_display(self.anchor.frame(tab, self.height, view.width()), true);
    }
}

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

enum Job {
    List,
    Telemetry(bool),
    Models,
    Refresh,
    Select(ProviderTab, String),
    Login(ProviderTab),
}
struct Snapshot {
    accounts: Accounts,
    cache: PersistedCacheV1,
    model_stats: PersistedModelStatsV1,
    message: &'static str,
}
impl Snapshot {
    fn read(paths: &ProbePaths) -> Self {
        Self {
            accounts: Accounts::default(),
            cache: load_cache(&paths.cache_file).unwrap_or_default(),
            model_stats: load_cached_model_stats(paths).unwrap_or_default(),
            message: "",
        }
    }
    // A second collector can observe an external account switch while this
    // panel is hidden or while our list request fails. Never pair an old
    // "active" label with the new account's snapshots.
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
        let host = Host {
            paths,
            cfg: &cfg,
            runner: &runner,
            http: &CurlHttpClient::new(&runner),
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
            Job::Refresh => std::thread::scope(|threads| {
                let collect = threads
                    .spawn(|| crate::collect_all(&cfg, paths, &SystemClock, &runner, host.http));
                let rows = list();
                if collect.join().is_err() {
                    self.message = "采集失败，请稍后再试。";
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
            if matches!(job, Job::List | Job::Models | Job::Telemetry(_)) {
                self.next_open = Some(job);
            }
            return;
        }
        if matches!(job, Job::List) {
            self.snapshot.reload_cache(&self.paths);
        }
        let (tx, rx) = mpsc::channel();
        let mut next = Snapshot {
            cache: self.snapshot.cache.clone(),
            model_stats: self.snapshot.model_stats.clone(),
            accounts: self.snapshot.accounts.clone(),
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
    fn paint(&mut self, surface: &Surface, reopen: bool) {
        if self.hidden_since.is_some() {
            return;
        }
        let mut state = PopoverStateJson::new(
            self.tab,
            &self.cfg,
            &self.snapshot.cache,
            &self.snapshot.accounts,
            SystemClock.now_epoch_ms(),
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
impl Snapshot {
    fn hide_previous(&mut self, provider: ProviderTab) {
        self.accounts.rows.retain(|r| r.provider != provider);
        match provider {
            ProviderTab::Antigravity => self.cache.antigravity = None,
            ProviderTab::Codex => self.cache.codex = None,
            ProviderTab::Kiro
            | ProviderTab::Models
            | ProviderTab::OpenCode
            | ProviderTab::Session => {}
        }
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
        &RcBlock::new(|_: NonNull<NSEvent>| OUTSIDE.set(true)),
    );
    // Keep the Cocoa run loop servicing WebKit even when no IPC or mouse input
    // arrives. Only mouse clicks outside the process are monitored globally.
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
                // WebKit must consume Escape in the local listbox before closing the window.
                app.sendEvent(&event)
            }
            let ms = start.elapsed().as_millis() as i64;
            if OUTSIDE.replace(false) && state.hidden_since.is_none() {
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
                                state.start(match incoming {
                                    ProviderTab::Models => Job::Models,
                                    ProviderTab::Session => Job::Telemetry(true),
                                    ProviderTab::OpenCode => Job::Telemetry(false),
                                    _ => Job::List,
                                });
                                state.paint(&surface, true);
                                surface.panel.makeKeyAndOrderFront(None);
                            }
                        }
                    }
                }
            }
            for action in UI.with_borrow_mut(std::mem::take) {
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
                            UiAction::Login { provider }
                                if provider == state.tab
                                    && matches!(
                                        provider,
                                        ProviderTab::Codex | ProviderTab::Kiro
                                    ) =>
                            {
                                state.start(Job::Login(provider))
                            }
                            _ => continue,
                        }
                        state.paint(&surface, false);
                    }
                    _ => {}
                }
            }
            // Do not consume a job, a periodic refresh, or a new file identity
            // while the listbox owns focus. Resume with the latest data on close.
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
