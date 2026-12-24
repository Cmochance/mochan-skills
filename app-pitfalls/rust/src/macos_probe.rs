//! Native macOS read-only probes for `notifyd` / `SACShieldWindowShowing`, `NSRunningApplication`,
//! `CGWindowListCopyWindowInfo`, and bounded `Gemini.app` Mini Chat diagnostic log tail scanning.

#![cfg(target_os = "macos")]

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::OnceLock;
use std::time::SystemTime;

use crate::config::home_dir;
use crate::doctor::{GeminiLogEvidence, HostProbe, RunningAppInfo, ScreenLockProbeResult};

const RTLD_LAZY: c_int = 0x1;
const RTLD_LOCAL: c_int = 0x4;
const K_CF_NUMBER_SINT32_TYPE: isize = 3;
const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;
const MIN_MAIN_WINDOW_DIM: f64 = 80.0;
const MAX_GEMINI_LOG_TAIL_BYTES: u64 = 65_536;

#[cfg(target_arch = "aarch64")]
type ObjCBool = bool;
#[cfg(not(target_arch = "aarch64"))]
type ObjCBool = i8;

#[cfg(target_arch = "aarch64")]
fn objc_bool_to_rust(v: ObjCBool) -> bool {
    v
}

#[cfg(not(target_arch = "aarch64"))]
fn objc_bool_to_rust(v: ObjCBool) -> bool {
    v != 0
}

#[repr(C)]
#[derive(Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Default)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Default)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

unsafe extern "C" {
    fn notify_register_check(name: *const c_char, out_token: *mut c_int) -> u32;
    fn notify_get_state(token: c_int, state64: *mut u64) -> u32;
    fn notify_cancel(token: c_int) -> u32;
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> *mut c_void;
    fn sel_registerName(name: *const c_char) -> *mut c_void;
    fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
    fn CFGetTypeID(cf: *const c_void) -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFArrayGetCount(the_array: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(the_array: *const c_void, idx: isize) -> *const c_void;
    fn CFDictionaryGetValue(the_dict: *const c_void, key: *const c_void) -> *const c_void;
    fn CFNumberGetValue(number: *const c_void, the_type: isize, value_ptr: *mut c_void) -> u8;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    static kCGWindowOwnerPID: *const c_void;
    static kCGWindowLayer: *const c_void;
    static kCGWindowBounds: *const c_void;
    fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> *const c_void;
    fn CGRectMakeWithDictionaryRepresentation(dict: *const c_void, rect: *mut CGRect) -> u8;
}

struct NotifyTokenGuard(c_int);

impl Drop for NotifyTokenGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a live notify token obtained from `notify_register_check`.
        unsafe {
            let _ = notify_cancel(self.0);
        }
    }
}

struct AutoreleasePool(*mut c_void);

impl AutoreleasePool {
    fn new() -> Self {
        // SAFETY: `objc_autoreleasePoolPush` takes no arguments and returns an opaque pool token.
        let pool = unsafe { objc_autoreleasePoolPush() };
        Self(pool)
    }
}

impl Drop for AutoreleasePool {
    fn drop(&mut self) {
        // SAFETY: `self.0` was returned by `objc_autoreleasePoolPush` on the same thread.
        unsafe {
            objc_autoreleasePoolPop(self.0);
        }
    }
}

struct CfOwned(NonNull<c_void>);

impl CfOwned {
    fn new(ptr: *const c_void) -> Option<Self> {
        NonNull::new(ptr.cast_mut()).map(Self)
    }

    fn as_ptr(&self) -> *const c_void {
        self.0.as_ptr().cast_const()
    }
}

impl Drop for CfOwned {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a non-null owned CoreFoundation object created via a Copy/Create rule.
        unsafe {
            CFRelease(self.as_ptr());
        }
    }
}

fn read_notify_state(name: &CStr) -> Result<u64, String> {
    let mut token: c_int = 0;
    // SAFETY: `name` is a valid NUL-terminated C string and `token` points to valid stack storage.
    let reg_rc = unsafe { notify_register_check(name.as_ptr(), &mut token) };
    if reg_rc != 0 {
        return Err(format!("notify_register_failed: rc={reg_rc}"));
    }
    let _guard = NotifyTokenGuard(token);
    let mut state: u64 = 0;
    // SAFETY: `token` is registered and `state` points to valid stack storage.
    let get_rc = unsafe { notify_get_state(token, &mut state) };
    if get_rc != 0 {
        return Err(format!("notify_get_state_failed: rc={get_rc}"));
    }
    Ok(state)
}

type SacFn = unsafe extern "C" fn() -> u8;

fn load_sac_shield_fn() -> Option<SacFn> {
    static SAC_FN: OnceLock<Option<SacFn>> = OnceLock::new();
    *SAC_FN.get_or_init(|| {
        // SAFETY: Valid NUL-terminated framework path passed to `dlopen` with `RTLD_LAZY | RTLD_LOCAL`.
        let handle = unsafe {
            dlopen(
                c"/System/Library/PrivateFrameworks/login.framework/login".as_ptr(),
                RTLD_LAZY | RTLD_LOCAL,
            )
        };
        if handle.is_null() {
            return None;
        }
        // SAFETY: `handle` is non-null from `dlopen`; symbol name is NUL-terminated.
        let sym = unsafe { dlsym(handle, c"SACShieldWindowShowing".as_ptr()) };
        if sym.is_null() {
            return None;
        }
        // SAFETY: `SACShieldWindowShowing` has C ABI `Boolean SACShieldWindowShowing(void)` (`u8`).
        let f: SacFn = unsafe { std::mem::transmute(sym) };
        Some(f)
    })
}

fn ensure_appkit_loaded() -> bool {
    static LOADED: OnceLock<bool> = OnceLock::new();
    *LOADED.get_or_init(|| {
        // SAFETY: Valid NUL-terminated system framework path passed to `dlopen`.
        let handle = unsafe {
            dlopen(
                c"/System/Library/Frameworks/AppKit.framework/AppKit".as_ptr(),
                RTLD_LAZY | RTLD_LOCAL,
            )
        };
        !handle.is_null()
    })
}

fn count_onscreen_windows_for_pid(target_pid: i32) -> usize {
    let flags = K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS;
    // SAFETY: `CGWindowListCopyWindowInfo` returns a newly owned CFArrayRef or null.
    let Some(array) = CfOwned::new(unsafe { CGWindowListCopyWindowInfo(flags, 0) }) else {
        return 0;
    };

    // SAFETY: `array` is a non-null CF object; verify runtime CFArray type before querying count.
    let (array_tid, dict_tid, num_tid, arr_actual_tid) = unsafe {
        (
            CFArrayGetTypeID(),
            CFDictionaryGetTypeID(),
            CFNumberGetTypeID(),
            CFGetTypeID(array.as_ptr()),
        )
    };
    if arr_actual_tid != array_tid {
        return 0;
    }

    // SAFETY: `array` has been verified as a CFArrayRef.
    let count = unsafe { CFArrayGetCount(array.as_ptr()) };
    if count <= 0 {
        return 0;
    }

    let mut visible = 0usize;
    for i in 0..count {
        // SAFETY: `i` is in `0..count` for verified CFArrayRef `array`.
        let dict = unsafe { CFArrayGetValueAtIndex(array.as_ptr(), i) };
        // SAFETY: `dict` is non-null CF object before `CFGetTypeID`.
        if dict.is_null() || unsafe { CFGetTypeID(dict) } != dict_tid {
            continue;
        }

        // SAFETY: `dict` is verified CFDictionaryRef; `kCGWindowOwnerPID` is a CoreGraphics CFStringRef.
        let pid_num = unsafe { CFDictionaryGetValue(dict, kCGWindowOwnerPID) };
        // SAFETY: `pid_num` is non-null CF object before `CFGetTypeID`.
        if pid_num.is_null() || unsafe { CFGetTypeID(pid_num) } != num_tid {
            continue;
        }
        let mut pid: i32 = 0;
        // SAFETY: `pid_num` is a verified CFNumberRef, `K_CF_NUMBER_SINT32_TYPE` matches `isize` CFIndex ABI, and `pid` is writable i32 storage.
        let pid_ok = unsafe {
            CFNumberGetValue(
                pid_num,
                K_CF_NUMBER_SINT32_TYPE,
                (&mut pid as *mut i32).cast::<c_void>(),
            )
        };
        if pid_ok == 0 || pid != target_pid {
            continue;
        }

        // SAFETY: `dict` is verified CFDictionaryRef; `kCGWindowLayer` is a CoreGraphics CFStringRef.
        let layer_num = unsafe { CFDictionaryGetValue(dict, kCGWindowLayer) };
        // SAFETY: `layer_num` is non-null CF object before `CFGetTypeID`.
        if layer_num.is_null() || unsafe { CFGetTypeID(layer_num) } != num_tid {
            continue;
        }
        let mut layer: i32 = -1;
        // SAFETY: `layer_num` is a verified CFNumberRef and `layer` is writable i32 storage.
        let layer_ok = unsafe {
            CFNumberGetValue(
                layer_num,
                K_CF_NUMBER_SINT32_TYPE,
                (&mut layer as *mut i32).cast::<c_void>(),
            )
        };
        if layer_ok == 0 || layer != 0 {
            continue;
        }

        // SAFETY: `dict` is verified CFDictionaryRef; `kCGWindowBounds` is a CoreGraphics CFStringRef.
        let bounds_dict = unsafe { CFDictionaryGetValue(dict, kCGWindowBounds) };
        // SAFETY: `bounds_dict` is non-null CF object before `CFGetTypeID`.
        if bounds_dict.is_null() || unsafe { CFGetTypeID(bounds_dict) } != dict_tid {
            continue;
        }
        let mut rect = CGRect::default();
        // SAFETY: `bounds_dict` is a verified CFDictionaryRef and `rect` is writable CGRect storage.
        let rect_ok = unsafe { CGRectMakeWithDictionaryRepresentation(bounds_dict, &mut rect) };
        if rect_ok != 0
            && rect.size.width >= MIN_MAIN_WINDOW_DIM
            && rect.size.height >= MIN_MAIN_WINDOW_DIM
        {
            visible += 1;
        }
    }
    visible
}

fn read_verified_log_tail(
    path: &Path,
    name: String,
    pre_dev: u64,
    pre_ino: u64,
) -> GeminiLogEvidence {
    let Ok(mut file) = File::open(path) else {
        return GeminiLogEvidence {
            checked: false,
            log_file: Some(name),
            minichat_hide_signature: false,
            detail: Some("log_open_failed".to_string()),
        };
    };
    let Ok(fmeta) = file.metadata() else {
        return GeminiLogEvidence {
            checked: false,
            log_file: Some(name),
            minichat_hide_signature: false,
            detail: Some("log_fstat_failed".to_string()),
        };
    };
    if !fmeta.file_type().is_file() || fmeta.dev() != pre_dev || fmeta.ino() != pre_ino {
        return GeminiLogEvidence {
            checked: false,
            log_file: Some(name),
            minichat_hide_signature: false,
            detail: Some("log_identity_changed".to_string()),
        };
    }

    let start = fmeta.len().saturating_sub(MAX_GEMINI_LOG_TAIL_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return GeminiLogEvidence {
            checked: false,
            log_file: Some(name),
            minichat_hide_signature: false,
            detail: Some("log_seek_failed".to_string()),
        };
    }
    let mut buf = Vec::new();
    if file
        .take(MAX_GEMINI_LOG_TAIL_BYTES)
        .read_to_end(&mut buf)
        .is_err()
    {
        return GeminiLogEvidence {
            checked: false,
            log_file: Some(name),
            minichat_hide_signature: false,
            detail: Some("log_read_failed".to_string()),
        };
    }

    let text = String::from_utf8_lossy(&buf);
    let last_minichat = text
        .rfind("MinichatState -> VisualState")
        .max(text.rfind("Stopping screen sharing when the app is hidden."));
    let last_full = text.rfind("FullViewState");
    let signature = match (last_minichat, last_full) {
        (Some(m), Some(f)) => m > f,
        (Some(_), None) => true,
        _ => false,
    };
    let detail = if signature {
        Some(
            "tail shows MinichatState -> VisualState / hidden transition after last FullViewState"
                .to_string(),
        )
    } else {
        Some("no active Mini Chat hide signature in log tail".to_string())
    };
    GeminiLogEvidence {
        checked: true,
        log_file: Some(name),
        minichat_hide_signature: signature,
        detail,
    }
}

pub struct MacOsHostProbe;

impl HostProbe for MacOsHostProbe {
    fn is_macos(&self) -> bool {
        true
    }

    fn probe_screen_lock(&self) -> Result<ScreenLockProbeResult, String> {
        let sac_shield_showing = load_sac_shield_fn().map(|f| {
            // SAFETY: `f` was resolved from `login.framework` as `SACShieldWindowShowing(void) -> u8`.
            unsafe { f() != 0 }
        });
        let notify_shield_state =
            read_notify_state(c"com.apple.sessionagent.shieldWindowIsShowing")?;
        let notify_screen_lock_ui_state =
            read_notify_state(c"com.apple.sessionagent.screenLockUIIsShowing")?;

        Ok(ScreenLockProbeResult {
            sac_shield_showing,
            notify_shield_state,
            notify_screen_lock_ui_state,
        })
    }

    fn probe_running_apps(&self, bundle_id: &str) -> Result<Vec<RunningAppInfo>, String> {
        if !ensure_appkit_loaded() {
            return Err("appkit_unavailable: failed to load AppKit.framework".to_string());
        }
        let bundle_c = CString::new(bundle_id)
            .map_err(|_| "invalid_bundle_id: bundle id contains NUL byte".to_string())?;
        let _pool = AutoreleasePool::new();

        // SAFETY: Class and selector names are valid static C strings; AppKit is loaded.
        let (ns_string_cls, ns_running_cls) = unsafe {
            (
                objc_getClass(c"NSString".as_ptr()),
                objc_getClass(c"NSRunningApplication".as_ptr()),
            )
        };
        if ns_string_cls.is_null() || ns_running_cls.is_null() {
            return Err("appkit_unavailable: NSRunningApplication class missing".to_string());
        }

        let msg_send_ptr = objc_msgSend as *const ();
        // SAFETY: Casting `objc_msgSend` to exact non-variadic Objective-C message signatures.
        unsafe {
            let send_cstr: unsafe extern "C" fn(
                *mut c_void,
                *mut c_void,
                *const c_char,
            ) -> *mut c_void = std::mem::transmute(msg_send_ptr);
            let send_obj: unsafe extern "C" fn(
                *mut c_void,
                *mut c_void,
                *mut c_void,
            ) -> *mut c_void = std::mem::transmute(msg_send_ptr);
            let send_usize: unsafe extern "C" fn(*mut c_void, *mut c_void) -> usize =
                std::mem::transmute(msg_send_ptr);
            let send_idx: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void =
                std::mem::transmute(msg_send_ptr);
            let send_i32: unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32 =
                std::mem::transmute(msg_send_ptr);
            let send_bool: unsafe extern "C" fn(*mut c_void, *mut c_void) -> ObjCBool =
                std::mem::transmute(msg_send_ptr);
            let send_ptr: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
                std::mem::transmute(msg_send_ptr);
            let send_utf8: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *const c_char =
                std::mem::transmute(msg_send_ptr);

            let sel_str = sel_registerName(c"stringWithUTF8String:".as_ptr());
            let sel_running =
                sel_registerName(c"runningApplicationsWithBundleIdentifier:".as_ptr());
            let sel_count = sel_registerName(c"count".as_ptr());
            let sel_obj_at = sel_registerName(c"objectAtIndex:".as_ptr());
            let sel_pid = sel_registerName(c"processIdentifier".as_ptr());
            let sel_terminated = sel_registerName(c"isTerminated".as_ptr());
            let sel_hidden = sel_registerName(c"isHidden".as_ptr());
            let sel_active = sel_registerName(c"isActive".as_ptr());
            let sel_loc_name = sel_registerName(c"localizedName".as_ptr());
            let sel_utf8 = sel_registerName(c"UTF8String".as_ptr());

            let ns_bundle = send_cstr(ns_string_cls, sel_str, bundle_c.as_ptr());
            if ns_bundle.is_null() {
                return Err("objc_error: failed to construct NSString".to_string());
            }
            let arr = send_obj(ns_running_cls, sel_running, ns_bundle);
            if arr.is_null() {
                return Ok(Vec::new());
            }

            let count = send_usize(arr, sel_count);
            let mut results = Vec::with_capacity(count);
            for idx in 0..count {
                let app = send_idx(arr, sel_obj_at, idx);
                if app.is_null() {
                    continue;
                }
                let pid = send_i32(app, sel_pid);
                let is_terminated = objc_bool_to_rust(send_bool(app, sel_terminated));
                if pid <= 0 || is_terminated {
                    continue;
                }
                let is_hidden = objc_bool_to_rust(send_bool(app, sel_hidden));
                let is_active = objc_bool_to_rust(send_bool(app, sel_active));
                let name_obj = send_ptr(app, sel_loc_name);
                let localized_name = if !name_obj.is_null() {
                    let utf8 = send_utf8(name_obj, sel_utf8);
                    if !utf8.is_null() {
                        Some(CStr::from_ptr(utf8).to_string_lossy().into_owned())
                    } else {
                        None
                    }
                } else {
                    None
                };
                let onscreen_window_count = count_onscreen_windows_for_pid(pid);
                results.push(RunningAppInfo {
                    pid,
                    bundle_id: bundle_id.to_string(),
                    localized_name,
                    is_hidden,
                    is_active,
                    onscreen_window_count,
                });
            }
            Ok(results)
        }
    }

    fn unhide_app(&self, target_pid: i32) -> Result<bool, String> {
        if target_pid <= 0 {
            return Ok(false);
        }
        if !ensure_appkit_loaded() {
            return Err("appkit_unavailable: failed to load AppKit.framework".to_string());
        }
        let _pool = AutoreleasePool::new();
        // SAFETY: Valid class name after AppKit is loaded.
        let ns_running_cls = unsafe { objc_getClass(c"NSRunningApplication".as_ptr()) };
        if ns_running_cls.is_null() {
            return Err("appkit_unavailable: NSRunningApplication class missing".to_string());
        }

        let msg_send_ptr = objc_msgSend as *const ();
        // SAFETY: Casting `objc_msgSend` to exact non-variadic Objective-C signatures; calls `[app unhide]` only.
        unsafe {
            let send_with_pid: unsafe extern "C" fn(*mut c_void, *mut c_void, i32) -> *mut c_void =
                std::mem::transmute(msg_send_ptr);
            let send_i32: unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32 =
                std::mem::transmute(msg_send_ptr);
            let send_bool: unsafe extern "C" fn(*mut c_void, *mut c_void) -> ObjCBool =
                std::mem::transmute(msg_send_ptr);

            let sel_by_pid = sel_registerName(c"runningApplicationWithProcessIdentifier:".as_ptr());
            let sel_pid = sel_registerName(c"processIdentifier".as_ptr());
            let sel_terminated = sel_registerName(c"isTerminated".as_ptr());
            let sel_unhide = sel_registerName(c"unhide".as_ptr());

            let app = send_with_pid(ns_running_cls, sel_by_pid, target_pid);
            if app.is_null() {
                return Ok(false);
            }
            if send_i32(app, sel_pid) != target_pid {
                return Ok(false);
            }
            if objc_bool_to_rust(send_bool(app, sel_terminated)) {
                return Ok(false);
            }
            Ok(objc_bool_to_rust(send_bool(app, sel_unhide)))
        }
    }

    fn check_gemini_minichat_log(&self) -> GeminiLogEvidence {
        let Ok(home) = home_dir() else {
            return GeminiLogEvidence {
                checked: false,
                log_file: None,
                minichat_hide_signature: false,
                detail: Some("home_dir_unavailable".to_string()),
            };
        };
        let log_dir = home.join("Library/Caches/com.google.GeminiMacOS/Logs");
        let Ok(dir_meta) = fs::symlink_metadata(&log_dir) else {
            return GeminiLogEvidence {
                checked: false,
                log_file: None,
                minichat_hide_signature: false,
                detail: Some("log_dir_not_found".to_string()),
            };
        };
        if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
            return GeminiLogEvidence {
                checked: false,
                log_file: None,
                minichat_hide_signature: false,
                detail: Some("log_dir_symlink_or_not_dir".to_string()),
            };
        }

        let Ok(entries) = fs::read_dir(&log_dir) else {
            return GeminiLogEvidence {
                checked: false,
                log_file: None,
                minichat_hide_signature: false,
                detail: Some("log_dir_unreadable".to_string()),
            };
        };

        let mut latest: Option<(SystemTime, String, PathBuf, u64, u64)> = None;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !(name.starts_with("diagnostic") && name.ends_with(".log")) {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                continue;
            }
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let replace = match &latest {
                None => true,
                Some((prev_m, prev_n, ..)) => (modified, &name) > (*prev_m, prev_n),
            };
            if replace {
                latest = Some((modified, name, path, meta.dev(), meta.ino()));
            }
        }

        let Some((_, name, path, pre_dev, pre_ino)) = latest else {
            return GeminiLogEvidence {
                checked: true,
                log_file: None,
                minichat_hide_signature: false,
                detail: Some("no_diagnostic_log_found".to_string()),
            };
        };

        read_verified_log_tail(&path, name, pre_dev, pre_ino)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::UNIX_EPOCH;

    #[test]
    fn log_tail_reads_appended_signature_beyond_64kib_initial_length() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "app-pitfalls-log-growth-{}-{nanos}.log",
            std::process::id()
        ));

        let mut initial = "FullViewState\n".to_string();
        initial.push_str(&"x".repeat(70_000));
        initial.push('\n');
        fs::write(&path, &initial).expect("write >64KiB initial log");

        let pre_meta = fs::symlink_metadata(&path).expect("pre meta");
        let (pre_dev, pre_ino) = (pre_meta.dev(), pre_meta.ino());

        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open append");
        writeln!(f, "MinichatState -> VisualState").expect("append transition");
        drop(f);

        let ev =
            read_verified_log_tail(&path, "diagnostic-growth.log".to_string(), pre_dev, pre_ino);
        let _ = fs::remove_file(&path);

        assert!(ev.checked, "expected checked=true, got {:?}", ev);
        assert!(
            ev.minichat_hide_signature,
            "expected tail after >64KiB growth to detect appended signature, got {:?}",
            ev
        );
    }
}
