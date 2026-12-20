use std::cell::{Cell, RefCell};

use block2::DynBlock;
use objc2::{
    MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, ProtocolObject},
};
use objc2_app_kit::{NSBackingStoreType, NSColor, NSEvent, NSPanel, NSScreen, NSWindowStyleMask};
use objc2_core_graphics::{CGWindowListCopyWindowInfo, CGWindowListOption};
use objc2_foundation::{
    NSArray, NSDictionary, NSNumber, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString,
    ns_string,
};
use objc2_web_kit::{
    WKNavigationAction, WKNavigationActionPolicy, WKNavigationDelegate, WKScriptMessage,
    WKScriptMessageHandler, WKUserContentController, WKWebView, WKWebViewConfiguration,
};

use crate::model::ProviderTab;
use crate::popover_geom::{Rect, Screen, cg_rect_to_appkit, compute_popover_frame};
use crate::popover_html::{
    NavigationGate, PopoverStateJson, SubView, UiAction, encode_js_state_call, popover_html,
};

thread_local! {
    static UI: RefCell<Vec<UiAction>> = const { RefCell::new(Vec::new()) };
    static OUTSIDE: Cell<bool> = const { Cell::new(false) };
    static NAV: RefCell<NavigationGate> = RefCell::default();
}

pub(crate) fn set_outside_click() {
    OUTSIDE.set(true);
}

pub(crate) fn take_outside_click() -> bool {
    OUTSIDE.replace(false)
}

pub(crate) fn drain_ui_actions() -> Vec<UiAction> {
    UI.with_borrow_mut(std::mem::take)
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
    pub(crate) struct QuotaPanel;
    impl QuotaPanel {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key(&self) -> bool {
            true
        }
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
pub(crate) struct Anchor {
    mouse: (f64, f64),
    window: Option<Rect>,
    screens: Vec<Screen>,
}

impl Anchor {
    pub(crate) fn capture(mtm: MainThreadMarker) -> Self {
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

    pub(crate) fn frame(&self, tab: ProviderTab, height: f64, width: f64) -> NSRect {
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

pub(crate) struct Surface {
    pub(crate) panel: Retained<QuotaPanel>,
    web: Retained<WKWebView>,
    _bridge: Retained<Bridge>,
    pub(crate) anchor: Anchor,
    pub(crate) height: f64,
    pub(crate) ready: bool,
}

impl Surface {
    pub(crate) fn new(mtm: MainThreadMarker) -> Self {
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
                let _: () = msg_send![&*layer, setCornerRadius: 15.0_f64];
                layer.setMasksToBounds(true);
            }
            let mask = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
            let panel: Retained<QuotaPanel> = msg_send![
                QuotaPanel::alloc(mtm),
                initWithContentRect: frame,
                styleMask: mask,
                backing: NSBackingStoreType::Buffered,
                defer: false
            ];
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

    pub(crate) fn paint(&self, state: &PopoverStateJson, reopen: bool) {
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

    pub(crate) fn resize(&self, tab: ProviderTab, view: SubView) {
        self.panel
            .setFrame_display(self.anchor.frame(tab, self.height, view.width()), true);
    }
}
