//! Native macOS Accessibility (`ApplicationServices` + `CoreFoundation` + `CoreGraphics`)
//! backend for Host Bridge channel C (read-only composer inspection & guarded draft append).

use std::collections::BTreeSet;
use std::ffi::{CStr, c_char, c_void};
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
use std::time::{Duration, Instant};

use crate::ax_safety::{
    ComposerAxBackend, DraftStructure, K_CG_WINDOW_LIST_OPTS, PidIdentity, RichPillAxOps,
    append_text_to_draft, classify_editor_children, encode_char_utf16_units,
    execute_rich_pill_append, extract_clean_plain_draft, poll_plain_readback,
    select_orca_pid_from_candidates, validate_composer_append_text,
};
use crate::protocol::{AxChannelStatusV1, Clock, ComposerInspectionV1};
use crate::session_db::{
    ComposerTarget, resolve_composer_target, verify_composer_target_unchanged,
};

const ORCA_BUNDLE_ID: &str = "com.stablyai.orca";
const K_CF_UTF8: u32 = 0x0800_0100;
const K_CF_SINT32: isize = 3;
const K_CF_SINT64: isize = 4;
const K_AX_OK: i32 = 0;
const K_AX_UNSUPPORTED: i32 = -25205;
const K_AX_DISABLED: i32 = -25211;
const K_AX_NO_VALUE: i32 = -25212;
const K_AX_CGSIZE: u32 = 2;
const K_AX_CFRANGE: u32 = 4;
const DFS_MAX_DEPTH: usize = 36;
const DFS_MAX_VISITED: usize = 1200;
const DFS_BUDGET: Duration = Duration::from_millis(1500);
const SUBTREE_MAX_DEPTH: usize = 5;
const SUBTREE_MAX_NODES: usize = 128;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct CFRange {
    location: isize,
    length: isize,
}

type CfRef = *const c_void;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanTrue: CfRef;
    fn CFRetain(cf: CfRef) -> CfRef;
    fn CFRelease(cf: CfRef);
    fn CFGetTypeID(cf: CfRef) -> usize;
    fn CFEqual(a: CfRef, b: CfRef) -> u8;
    fn CFStringGetTypeID() -> usize;
    fn CFStringCreateWithBytes(a: CfRef, b: *const u8, n: isize, e: u32, x: u8) -> CfRef;
    fn CFStringGetLength(s: CfRef) -> isize;
    fn CFStringGetCStringPtr(s: CfRef, enc: u32) -> *const c_char;
    fn CFStringGetMaximumSizeForEncoding(len: isize, enc: u32) -> isize;
    fn CFStringGetCString(s: CfRef, buf: *mut c_char, sz: isize, enc: u32) -> u8;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(b: CfRef) -> u8;
    fn CFArrayGetTypeID() -> usize;
    fn CFArrayGetCount(arr: CfRef) -> isize;
    fn CFArrayGetValueAtIndex(arr: CfRef, idx: isize) -> CfRef;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFDictionaryGetValue(dict: CfRef, key: CfRef) -> CfRef;
    fn CFNumberGetTypeID() -> usize;
    fn CFNumberGetValue(num: CfRef, kind: isize, out: *mut c_void) -> u8;
    fn CFURLCreateFromFileSystemRepresentation(a: CfRef, b: *const u8, n: isize, d: u8) -> CfRef;
    fn CFBundleCreate(alloc: CfRef, url: CfRef) -> CfRef;
    fn CFBundleGetIdentifier(bundle: CfRef) -> CfRef;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXUIElementGetTypeID() -> usize;
    fn AXValueGetTypeID() -> usize;
    fn AXUIElementCreateApplication(pid: i32) -> CfRef;
    fn AXUIElementCopyAttributeValue(el: CfRef, a: CfRef, v: *mut CfRef) -> i32;
    fn AXUIElementSetAttributeValue(el: CfRef, a: CfRef, v: CfRef) -> i32;
    fn AXUIElementIsAttributeSettable(el: CfRef, a: CfRef, out: *mut u8) -> i32;
    fn AXUIElementSetMessagingTimeout(el: CfRef, secs: f32) -> i32;
    fn AXValueCreate(kind: u32, ptr: CfRef) -> CfRef;
    fn AXValueGetType(val: CfRef) -> u32;
    fn AXValueGetValue(val: CfRef, kind: u32, out: *mut c_void) -> u8;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGWindowListCopyWindowInfo(opt: u32, rel: u32) -> CfRef;
    fn CGEventCreateKeyboardEvent(src: CfRef, vk: u16, down: bool) -> CfRef;
    fn CGEventSetFlags(ev: CfRef, flags: u64);
    fn CGEventKeyboardSetUnicodeString(ev: CfRef, len: usize, chars: *const u16);
    fn CGEventPostToPid(pid: i32, ev: CfRef);
}

unsafe extern "C" {
    fn proc_pidpath(pid: i32, buf: *mut c_void, sz: u32) -> i32;
}

struct CfOwned(NonNull<c_void>);

impl CfOwned {
    unsafe fn take(ptr: *const c_void) -> Option<Self> {
        NonNull::new(ptr as *mut c_void).map(Self)
    }
    unsafe fn retain_ax(ptr: *const c_void) -> Option<Self> {
        if ptr.is_null() || unsafe { CFGetTypeID(ptr) != AXUIElementGetTypeID() } {
            return None;
        }
        NonNull::new(unsafe { CFRetain(ptr) } as *mut c_void).map(Self)
    }
    fn ptr(&self) -> *const c_void {
        self.0.as_ptr()
    }
}

impl Drop for CfOwned {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0.as_ptr()) };
    }
}

fn cf_str(s: &str) -> Option<CfOwned> {
    let n = isize::try_from(s.len()).ok()?;
    unsafe {
        CfOwned::take(CFStringCreateWithBytes(
            ptr::null(),
            s.as_ptr(),
            n,
            K_CF_UTF8,
            0,
        ))
    }
}

fn cf_array_len(ptr: *const c_void) -> Option<isize> {
    unsafe { (CFGetTypeID(ptr) == CFArrayGetTypeID()).then(|| CFArrayGetCount(ptr).max(0)) }
}

fn is_ancestor(ancestors: &[*const c_void], ptr: *const c_void) -> bool {
    ancestors.iter().any(|&a| unsafe { CFEqual(a, ptr) } != 0)
}

unsafe fn cf_to_string(ptr: *const c_void) -> Option<String> {
    if ptr.is_null() || unsafe { CFGetTypeID(ptr) != CFStringGetTypeID() } {
        return None;
    }
    let fast = unsafe { CFStringGetCStringPtr(ptr, K_CF_UTF8) };
    if !fast.is_null() {
        return unsafe { CStr::from_ptr(fast) }
            .to_str()
            .ok()
            .map(str::to_owned);
    }
    let max = unsafe { CFStringGetMaximumSizeForEncoding(CFStringGetLength(ptr), K_CF_UTF8) };
    let cap = usize::try_from(max).ok()?.checked_add(1)?;
    let mut buf = vec![0u8; cap];
    let ok = unsafe {
        CFStringGetCString(
            ptr,
            buf.as_mut_ptr().cast::<c_char>(),
            isize::try_from(cap).ok()?,
            K_CF_UTF8,
        )
    };
    (ok != 0)
        .then(|| {
            CStr::from_bytes_until_nul(&buf)
                .ok()?
                .to_str()
                .ok()
                .map(str::to_owned)
        })
        .flatten()
}

fn copy_attr(el: CfRef, name: &str) -> Result<Option<CfOwned>, i32> {
    let attr = cf_str(name).ok_or(-1)?;
    let mut out: CfRef = ptr::null();
    match unsafe { AXUIElementCopyAttributeValue(el, attr.ptr(), &mut out) } {
        K_AX_OK => Ok(unsafe { CfOwned::take(out) }),
        K_AX_NO_VALUE | K_AX_UNSUPPORTED => Ok(None),
        err => Err(err),
    }
}

fn copy_str(el: CfRef, name: &str) -> Option<String> {
    unsafe { cf_to_string(copy_attr(el, name).ok()??.ptr()) }
}

fn copy_bool(el: CfRef, name: &str) -> Option<bool> {
    let o = copy_attr(el, name).ok()??;
    unsafe {
        (CFGetTypeID(o.ptr()) == CFBooleanGetTypeID()).then(|| CFBooleanGetValue(o.ptr()) != 0)
    }
}

fn copy_isize(el: CfRef, name: &str) -> Option<isize> {
    let o = copy_attr(el, name).ok()??;
    if unsafe { CFGetTypeID(o.ptr()) != CFNumberGetTypeID() } {
        return None;
    }
    let mut val = 0i64;
    let ok = unsafe { CFNumberGetValue(o.ptr(), K_CF_SINT64, (&mut val as *mut i64).cast()) };
    (ok != 0).then(|| isize::try_from(val).ok()).flatten()
}

fn copy_ax_struct<T: Default>(el: CfRef, attr: &str, kind: u32) -> Option<T> {
    let o = copy_attr(el, attr).ok()??;
    if unsafe { CFGetTypeID(o.ptr()) != AXValueGetTypeID() || AXValueGetType(o.ptr()) != kind } {
        return None;
    }
    let mut out = T::default();
    let ok = unsafe { AXValueGetValue(o.ptr(), kind, (&mut out as *mut T).cast()) };
    (ok != 0).then_some(out)
}

fn copy_children(el: CfRef) -> Result<Vec<CfOwned>, i32> {
    let Some(arr) = copy_attr(el, "AXChildren")? else {
        return Ok(Vec::new());
    };
    let Some(n) = cf_array_len(arr.ptr()) else {
        return Ok(Vec::new());
    };
    Ok((0..n)
        .filter_map(|i| unsafe { CfOwned::retain_ax(CFArrayGetValueAtIndex(arr.ptr(), i)) })
        .collect())
}

fn has_prosemirror_class(el: CfRef) -> bool {
    let Ok(Some(arr)) = copy_attr(el, "AXDOMClassList") else {
        return false;
    };
    cf_array_len(arr.ptr()).is_some_and(|n| {
        (0..n).any(|i| {
            unsafe { cf_to_string(CFArrayGetValueAtIndex(arr.ptr(), i)) }.as_deref()
                == Some("ProseMirror")
        })
    })
}

fn is_settable(el: CfRef, name: &str) -> bool {
    cf_str(name).is_some_and(|a| {
        let mut flag = 0u8;
        unsafe { AXUIElementIsAttributeSettable(el, a.ptr(), &mut flag) == K_AX_OK && flag != 0 }
    })
}

fn read_strict_value(el: CfRef) -> Result<String, &'static str> {
    let attr = cf_str("AXValue").ok_or("ax_read_failed")?;
    let mut out: CfRef = ptr::null();
    match unsafe { AXUIElementCopyAttributeValue(el, attr.ptr(), &mut out) } {
        K_AX_OK => {
            let owned = unsafe { CfOwned::take(out) }.ok_or("ax_read_failed")?;
            unsafe { cf_to_string(owned.ptr()) }.ok_or("ax_read_failed")
        }
        K_AX_NO_VALUE => Ok(String::new()),
        K_AX_DISABLED => Err("ax_permission_denied"),
        _ => Err("ax_read_failed"),
    }
}

fn classify_pid_identity(pid: i32) -> PidIdentity {
    if pid <= 0 {
        return PidIdentity::ConfirmedExitedOrOther;
    }
    let mut buf = vec![0u8; 4096];
    let n = unsafe { proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if n <= 0 {
        let esrch = unsafe { libc::kill(pid, 0) } != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        return if esrch {
            PidIdentity::ConfirmedExitedOrOther
        } else {
            PidIdentity::Unknown
        };
    }
    let Ok(exec_path) = std::str::from_utf8(&buf[..n as usize]) else {
        return PidIdentity::Unknown;
    };
    let mut acc = PathBuf::new();
    let Some(app_dir) = Path::new(exec_path).components().find_map(|c| {
        acc.push(c);
        acc.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("app"))
            .then(|| acc.to_string_lossy().into_owned())
    }) else {
        return PidIdentity::ConfirmedExitedOrOther;
    };
    let Some(url) = isize::try_from(app_dir.len()).ok().and_then(|l| unsafe {
        CfOwned::take(CFURLCreateFromFileSystemRepresentation(
            ptr::null(),
            app_dir.as_ptr(),
            l,
            1,
        ))
    }) else {
        return PidIdentity::Unknown;
    };
    let Some(bundle) = (unsafe { CfOwned::take(CFBundleCreate(ptr::null(), url.ptr())) }) else {
        return PidIdentity::Unknown;
    };
    match unsafe { cf_to_string(CFBundleGetIdentifier(bundle.ptr())) } {
        Some(b) if b.eq_ignore_ascii_case(ORCA_BUNDLE_ID) => PidIdentity::ConfirmedOrca,
        Some(_) => PidIdentity::ConfirmedExitedOrOther,
        None => PidIdentity::Unknown,
    }
}

fn find_orca_pid(expected_pid: Option<i32>) -> Result<i32, &'static str> {
    let arr = unsafe { CfOwned::take(CGWindowListCopyWindowInfo(K_CG_WINDOW_LIST_OPTS, 0)) }
        .ok_or("orca_not_running")?;
    let count = cf_array_len(arr.ptr()).ok_or("orca_not_running")?;
    let k_pid = cf_str("kCGWindowOwnerPID").ok_or("orca_not_running")?;
    let k_layer = cf_str("kCGWindowLayer").ok_or("orca_not_running")?;
    let (dict_tid, num_tid) = unsafe { (CFDictionaryGetTypeID(), CFNumberGetTypeID()) };
    let mut pids = BTreeSet::new();
    for i in 0..count {
        let dict = unsafe { CFArrayGetValueAtIndex(arr.ptr(), i) };
        if dict.is_null() || unsafe { CFGetTypeID(dict) != dict_tid } {
            continue;
        }
        let p_ptr = unsafe { CFDictionaryGetValue(dict, k_pid.ptr()) };
        let l_ptr = unsafe { CFDictionaryGetValue(dict, k_layer.ptr()) };
        if p_ptr.is_null()
            || l_ptr.is_null()
            || unsafe { CFGetTypeID(p_ptr) != num_tid || CFGetTypeID(l_ptr) != num_tid }
        {
            continue;
        }
        let (mut pid, mut layer) = (0i32, -1i32);
        let ok = unsafe {
            CFNumberGetValue(p_ptr, K_CF_SINT32, (&mut pid as *mut i32).cast()) != 0
                && CFNumberGetValue(l_ptr, K_CF_SINT32, (&mut layer as *mut i32).cast()) != 0
        };
        if ok && pid > 0 && layer == 0 {
            pids.insert(pid);
        }
    }
    select_orca_pid_from_candidates(expected_pid, &pids, classify_pid_identity)
}

fn select_active_window(app: &CfOwned) -> Result<CfOwned, &'static str> {
    for attr in ["AXFocusedWindow", "AXMainWindow"] {
        if let Ok(Some(win)) = copy_attr(app.ptr(), attr)
            && unsafe { CFGetTypeID(win.ptr()) == AXUIElementGetTypeID() }
            && copy_bool(win.ptr(), "AXMinimized") != Some(true)
        {
            return Ok(win);
        }
    }
    let arr = copy_attr(app.ptr(), "AXWindows")
        .ok()
        .flatten()
        .ok_or("orca_not_running")?;
    let count = cf_array_len(arr.ptr()).ok_or("orca_not_running")?;
    let mut visible: Vec<CfOwned> = (0..count)
        .filter_map(|i| unsafe { CfOwned::retain_ax(CFArrayGetValueAtIndex(arr.ptr(), i)) })
        .filter(|w| copy_bool(w.ptr(), "AXMinimized") != Some(true))
        .collect();
    match visible.len() {
        0 => Err("orca_not_running"),
        1 => Ok(visible.remove(0)),
        _ => Err("ambiguous_orca_window"),
    }
}

struct DfsState<'a> {
    deadline: Instant,
    clock: &'a dyn Clock,
    visited: usize,
    ancestors: Vec<*const c_void>,
    candidates: Vec<CfOwned>,
}

impl DfsState<'_> {
    fn visit(&mut self, node: CfOwned, depth: usize, in_web_area: bool) {
        if depth > DFS_MAX_DEPTH
            || self.visited >= DFS_MAX_VISITED
            || self.clock.now_instant() >= self.deadline
            || is_ancestor(&self.ancestors, node.ptr())
        {
            return;
        }
        self.visited += 1;
        let role = copy_str(node.ptr(), "AXRole").unwrap_or_default();
        if role == "AXMenuBar" || role == "AXMenu" || (in_web_area && role == "AXWebArea") {
            return;
        }
        if role == "AXTextArea"
            && copy_bool(node.ptr(), "AXEnabled") == Some(true)
            && has_prosemirror_class(node.ptr())
            && is_settable(node.ptr(), "AXValue")
            && copy_ax_struct::<CGSize>(node.ptr(), "AXSize", K_AX_CGSIZE)
                .is_some_and(|s| s.width > 20.0 && s.height > 10.0)
        {
            self.candidates.push(node);
            return;
        }
        let Ok(children) = copy_children(node.ptr()) else {
            return;
        };
        self.ancestors.push(node.ptr());
        for child in children.into_iter().rev() {
            self.visit(child, depth + 1, in_web_area || role == "AXWebArea");
            if self.visited >= DFS_MAX_VISITED || self.clock.now_instant() >= self.deadline {
                break;
            }
        }
        self.ancestors.pop();
    }
}

#[derive(Default)]
struct SubtreeScan {
    visited: usize,
    truncated: bool,
    read_error: bool,
    ancestors: Vec<*const c_void>,
    inline_roles: Vec<String>,
    static_texts: Vec<String>,
}

impl SubtreeScan {
    fn walk(&mut self, el: *const c_void, depth: usize, in_block: bool) {
        let Ok(children) = copy_children(el) else {
            self.read_error = true;
            return;
        };
        for child in children {
            if self.visited >= SUBTREE_MAX_NODES || depth > SUBTREE_MAX_DEPTH {
                self.truncated = true;
                return;
            }
            if is_ancestor(&self.ancestors, child.ptr()) {
                continue;
            }
            self.visited += 1;
            let role = copy_str(child.ptr(), "AXRole").unwrap_or_default();
            if role == "AXStaticText" {
                self.inline_roles.push(role);
                self.static_texts
                    .push(copy_str(child.ptr(), "AXValue").unwrap_or_default());
            } else if !in_block && (role == "AXGroup" || role == "AXGenericElement") {
                self.ancestors.push(child.ptr());
                self.walk(child.ptr(), depth + 1, true);
                self.ancestors.pop();
            } else {
                self.inline_roles.push(role);
            }
        }
    }
}

fn locate_composer(
    app: &CfOwned,
    target: &ComposerTarget,
    clock: &dyn Clock,
) -> Result<(CfOwned, CfOwned), &'static str> {
    let window = select_active_window(app)?;
    let root = unsafe { CfOwned::retain_ax(window.ptr()) }.ok_or("orca_not_running")?;
    let mut dfs = DfsState {
        deadline: clock.now_instant() + DFS_BUDGET,
        clock,
        visited: 0,
        ancestors: Vec::new(),
        candidates: Vec::new(),
    };
    dfs.visit(root, 0, false);
    if dfs.candidates.is_empty() {
        return Err("chat_composer_not_found");
    }
    let editor = if dfs.candidates.len() == 1 && target.is_single_native_chat_group {
        dfs.candidates.remove(0)
    } else {
        let mut foc: Vec<CfOwned> = dfs
            .candidates
            .into_iter()
            .filter(|c| copy_bool(c.ptr(), "AXFocused") == Some(true))
            .collect();
        if foc.len() != 1 {
            return Err("ambiguous_chat_composer");
        }
        foc.remove(0)
    };
    Ok((window, editor))
}

fn scan_editor(editor: &CfOwned) -> Result<(String, DraftStructure, SubtreeScan), &'static str> {
    let raw_before = read_strict_value(editor.ptr())?;
    let mut scan = SubtreeScan {
        ancestors: vec![editor.ptr()],
        ..SubtreeScan::default()
    };
    scan.walk(editor.ptr(), 1, false);
    let roles: Vec<&str> = scan.inline_roles.iter().map(String::as_str).collect();
    let structure = classify_editor_children(&raw_before, &roles, scan.truncated, scan.read_error);
    Ok((raw_before, structure, scan))
}

fn ax_set(el: CfRef, name: &str, val: CfRef) -> i32 {
    cf_str(name).map_or(-1, |a| unsafe {
        AXUIElementSetAttributeValue(el, a.ptr(), val)
    })
}

fn set_selected_range_end(el: CfRef, location: isize) -> bool {
    let r = CFRange {
        location,
        length: 0,
    };
    let val = unsafe { CfOwned::take(AXValueCreate(K_AX_CFRANGE, (&r as *const CFRange).cast())) };
    val.is_some_and(|v| ax_set(el, "AXSelectedTextRange", v.ptr()) == K_AX_OK)
}

fn open_orca_app(expected_pid: Option<i32>) -> Result<(i32, CfOwned), &'static str> {
    if unsafe { AXIsProcessTrusted() } == 0 {
        return Err("ax_permission_denied");
    }
    let pid = find_orca_pid(expected_pid)?;
    let app =
        unsafe { CfOwned::take(AXUIElementCreateApplication(pid)) }.ok_or("orca_not_running")?;
    let _ = unsafe { AXUIElementSetMessagingTimeout(app.ptr(), 1.5) };
    Ok((pid, app))
}

fn read_clean_plain(editor: &CfOwned, raw: &str, texts: &[String]) -> String {
    let ph = copy_str(editor.ptr(), "AXPlaceholderValue")
        .or_else(|| copy_str(editor.ptr(), "AXDescription"))
        .or_else(|| copy_str(editor.ptr(), "AXTitle"));
    extract_clean_plain_draft(
        raw,
        copy_isize(editor.ptr(), "AXNumberOfCharacters"),
        ph.as_deref(),
        texts,
    )
}

fn make_inspection(
    t: &ComposerTarget,
    kind: &str,
    utf16_len: usize,
    has_pills: bool,
    ed: &CfOwned,
) -> ComposerInspectionV1 {
    ComposerInspectionV1 {
        profile_id: t.profile_id.clone(),
        target_worktree_id: t.worktree_id.clone(),
        target_tab_id: t.tab_id.clone(),
        draft_kind: kind.to_string(),
        utf16_len,
        has_pills,
        focused: copy_bool(ed.ptr(), "AXFocused") == Some(true),
    }
}

struct LiveRichOps<'a> {
    pid: i32,
    app: &'a CfOwned,
    window: &'a CfOwned,
    editor: &'a CfOwned,
    user_data_dir: &'a Path,
    target: &'a ComposerTarget,
    raw_before: &'a str,
}

impl RichPillAxOps for LiveRichOps<'_> {
    fn request_focus_and_end(&mut self, end_utf16: isize) {
        let _ = ax_set(self.editor.ptr(), "AXFocused", unsafe { kCFBooleanTrue });
        let _ = set_selected_range_end(self.editor.ptr(), end_utf16);
    }
    fn is_editor_focused_at_end(&mut self, end_utf16: isize) -> bool {
        self.is_editor_focused()
            && copy_ax_struct::<CFRange>(self.editor.ptr(), "AXSelectedTextRange", K_AX_CFRANGE)
                == Some(CFRange {
                    location: end_utf16,
                    length: 0,
                })
    }
    fn verify_db_and_unchanged_value(&mut self) -> Result<(), &'static str> {
        verify_composer_target_unchanged(self.user_data_dir, self.target)?;
        (read_strict_value(self.editor.ptr())? == self.raw_before)
            .then_some(())
            .ok_or("target_changed")
    }
    fn is_target_window_focused(&mut self) -> bool {
        matches!(
            copy_attr(self.app.ptr(), "AXFocusedWindow"),
            Ok(Some(foc)) if unsafe { CFEqual(foc.ptr(), self.window.ptr()) != 0 }
        )
    }
    fn is_editor_focused(&mut self) -> bool {
        copy_bool(self.editor.ptr(), "AXFocused") == Some(true)
    }
    fn send_char_keystroke(&mut self, ch: char) -> Result<(), &'static str> {
        let (units, len) = encode_char_utf16_units(ch);
        for down in [true, false] {
            let ev = unsafe { CfOwned::take(CGEventCreateKeyboardEvent(ptr::null(), 0, down)) }
                .ok_or("write_unconfirmed")?;
            unsafe {
                CGEventSetFlags(ev.ptr(), 0);
                CGEventKeyboardSetUnicodeString(ev.ptr(), len, units.as_ptr());
                CGEventPostToPid(self.pid, ev.ptr());
            }
        }
        Ok(())
    }
    fn read_current_value(&mut self) -> Result<String, &'static str> {
        read_strict_value(self.editor.ptr())
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct MacosAxBackend;

impl ComposerAxBackend for MacosAxBackend {
    fn status(&self, expected_pid: Option<i32>) -> AxChannelStatusV1 {
        let trusted = unsafe { AXIsProcessTrusted() } != 0;
        let pid_res = find_orca_pid(expected_pid);
        let error_code = if !trusted {
            Some("ax_permission_denied".to_string())
        } else {
            pid_res.err().map(str::to_string)
        };
        AxChannelStatusV1 {
            supported: true,
            trusted,
            orca_running: pid_res.is_ok(),
            error_code,
        }
    }

    fn inspect_composer(
        &self,
        user_data_dir: &Path,
        expected_pid: Option<i32>,
        clock: &dyn Clock,
    ) -> Result<ComposerInspectionV1, &'static str> {
        let target = resolve_composer_target(user_data_dir)?;
        // Strictly read-only: ZERO AXUIElementSetAttributeValue calls!
        let (_pid, app) = open_orca_app(expected_pid)?;
        let (_window, editor) = locate_composer(&app, &target, clock)?;
        let (raw_before, structure, scan) = scan_editor(&editor)?;
        let (kind, len, pills) = match structure {
            DraftStructure::PlainTextVerified => {
                let clean = read_clean_plain(&editor, &raw_before, &scan.static_texts);
                if clean.is_empty() {
                    ("empty", 0, false)
                } else {
                    ("plain_text", clean.encode_utf16().count(), false)
                }
            }
            DraftStructure::RichWithPills => {
                ("rich_with_pills", raw_before.encode_utf16().count(), true)
            }
            DraftStructure::UnverifiedOrComplex => (
                "unverified_complex",
                raw_before.encode_utf16().count(),
                raw_before.contains('\u{fffc}'),
            ),
        };
        Ok(make_inspection(&target, kind, len, pills, &editor))
    }

    fn append_to_composer(
        &self,
        user_data_dir: &Path,
        expected_pid: Option<i32>,
        text: &str,
        ensure_leading_space: bool,
        clock: &dyn Clock,
    ) -> Result<ComposerInspectionV1, &'static str> {
        let valid_text = validate_composer_append_text(text)?;
        let target = resolve_composer_target(user_data_dir)?;
        let (pid, app) = open_orca_app(expected_pid)?;
        if ax_set(app.ptr(), "AXManualAccessibility", unsafe {
            kCFBooleanTrue
        }) == K_AX_UNSUPPORTED
        {
            let _ = ax_set(app.ptr(), "AXEnhancedUserInterface", unsafe {
                kCFBooleanTrue
            });
        }
        let (window, editor) = locate_composer(&app, &target, clock)?;
        let (raw_before, structure, scan) = scan_editor(&editor)?;
        match structure {
            DraftStructure::PlainTextVerified => {
                let clean = read_clean_plain(&editor, &raw_before, &scan.static_texts);
                let (expected_full, _) =
                    append_text_to_draft(&clean, valid_text, ensure_leading_space);
                verify_composer_target_unchanged(user_data_dir, &target)?;
                if read_strict_value(editor.ptr())? != raw_before {
                    return Err("target_changed");
                }
                let new_val = cf_str(&expected_full).ok_or("write_unconfirmed")?;
                if ax_set(editor.ptr(), "AXValue", new_val.ptr()) != K_AX_OK {
                    return Err("write_unconfirmed");
                }
                poll_plain_readback(clock, &expected_full, || read_strict_value(editor.ptr()))?;
                let _ = ax_set(editor.ptr(), "AXFocused", unsafe { kCFBooleanTrue });
                let utf16_len = expected_full.encode_utf16().count();
                let _ = set_selected_range_end(editor.ptr(), utf16_len as isize);
                Ok(make_inspection(
                    &target,
                    "plain_text",
                    utf16_len,
                    false,
                    &editor,
                ))
            }
            DraftStructure::RichWithPills => {
                let (_, suffix) =
                    append_text_to_draft(&raw_before, valid_text, ensure_leading_space);
                let mut ops = LiveRichOps {
                    pid,
                    app: &app,
                    window: &window,
                    editor: &editor,
                    user_data_dir,
                    target: &target,
                    raw_before: &raw_before,
                };
                execute_rich_pill_append(&raw_before, &suffix, clock, &mut ops)?;
                let utf16_len = raw_before.encode_utf16().count() + suffix.encode_utf16().count();
                Ok(make_inspection(
                    &target,
                    "rich_with_pills",
                    utf16_len,
                    true,
                    &editor,
                ))
            }
            DraftStructure::UnverifiedOrComplex => Err("rich_draft_preserve_guard"),
        }
    }
}
