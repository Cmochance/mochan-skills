//! Native macOS Accessibility (`ApplicationServices` + `CoreFoundation`) backend.
//!
//! Zero third-party crates: binds directly to system frameworks with strict CoreFoundation
//! ownership (`CfOwned`), runtime `CFGetTypeID` / `AXValueGetType` validation, hard
//! `ReadOnly` mutation rejection, per-IPC deadline clamping, and bijective window-ID fallback.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, c_char, c_void};
use std::path::Path;
use std::ptr::{self, NonNull};
use std::time::{Duration, Instant};

use crate::ax_tree::{
    AxAccessMode, AxBackend, AxNodeId, AxNodeMeta, AxSession, AxTrustStatus, AxWindowCandidate,
};
use crate::config::BridgeConfig;
use crate::{BridgeError, ExternalRunner};

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_NUMBER_SINT32_TYPE: isize = 3;
const K_CF_NUMBER_SINT64_TYPE: isize = 4;

const K_CG_WINDOW_LIST_OPTION_ALL: u32 = 0;
const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;
const K_CG_NULL_WINDOW_ID: u32 = 0;

const K_AX_ERROR_SUCCESS: i32 = 0;
const K_AX_ERROR_ATTRIBUTE_UNSUPPORTED: i32 = -25205;
const K_AX_ERROR_API_DISABLED: i32 = -25211;
const K_AX_ERROR_NO_VALUE: i32 = -25212;

const K_AX_VALUE_TYPE_CGPOINT: u32 = 1;
const K_AX_VALUE_TYPE_CGSIZE: u32 = 2;
const K_AX_VALUE_TYPE_CFRANGE: u32 = 4;

const PROC_PIDPATHINFO_MAXSIZE: usize = 4096;
const BOUNDS_TOLERANCE_PT: f64 = 2.0;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct CFRange {
    location: isize,
    length: isize,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanTrue: *const c_void;

    fn CFRetain(cf: *const c_void) -> *const c_void;
    fn CFRelease(cf: *const c_void);
    fn CFGetTypeID(cf: *const c_void) -> usize;
    fn CFEqual(cf1: *const c_void, cf2: *const c_void) -> u8;
    fn CFHash(cf: *const c_void) -> usize;

    fn CFStringGetTypeID() -> usize;
    fn CFStringCreateWithBytes(
        alloc: *const c_void,
        bytes: *const u8,
        num_bytes: isize,
        encoding: u32,
        is_external_representation: u8,
    ) -> *const c_void;
    fn CFStringGetLength(the_string: *const c_void) -> isize;
    fn CFStringGetCStringPtr(the_string: *const c_void, encoding: u32) -> *const c_char;
    fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
    fn CFStringGetCString(
        the_string: *const c_void,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> u8;

    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(boolean: *const c_void) -> u8;

    fn CFArrayGetTypeID() -> usize;
    fn CFArrayGetCount(the_array: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(the_array: *const c_void, idx: isize) -> *const c_void;

    fn CFDictionaryGetTypeID() -> usize;
    fn CFDictionaryGetValue(the_dict: *const c_void, key: *const c_void) -> *const c_void;

    fn CFNumberGetTypeID() -> usize;
    fn CFNumberGetValue(number: *const c_void, the_type: isize, value_ptr: *mut c_void) -> u8;

    fn CFURLCreateFromFileSystemRepresentation(
        alloc: *const c_void,
        buffer: *const u8,
        buf_len: isize,
        is_directory: u8,
    ) -> *const c_void;
    fn CFBundleCreate(alloc: *const c_void, bundle_url: *const c_void) -> *const c_void;
    fn CFBundleGetIdentifier(bundle: *const c_void) -> *const c_void;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXUIElementGetTypeID() -> usize;
    fn AXValueGetTypeID() -> usize;
    fn AXUIElementCreateApplication(pid: i32) -> *const c_void;
    fn AXUIElementCopyAttributeValue(
        element: *const c_void,
        attribute: *const c_void,
        value: *mut *const c_void,
    ) -> i32;
    fn AXUIElementGetAttributeValueCount(
        element: *const c_void,
        attribute: *const c_void,
        count: *mut isize,
    ) -> i32;
    fn AXUIElementCopyAttributeValues(
        element: *const c_void,
        attribute: *const c_void,
        index: isize,
        max_values: isize,
        values: *mut *const c_void,
    ) -> i32;
    fn AXUIElementSetAttributeValue(
        element: *const c_void,
        attribute: *const c_void,
        value: *const c_void,
    ) -> i32;
    fn AXUIElementPerformAction(element: *const c_void, action: *const c_void) -> i32;
    fn AXUIElementSetMessagingTimeout(element: *const c_void, timeout_in_seconds: f32) -> i32;

    fn AXValueCreate(the_type: u32, value_ptr: *const c_void) -> *const c_void;
    fn AXValueGetType(value: *const c_void) -> u32;
    fn AXValueGetValue(value: *const c_void, the_type: u32, value_ptr: *mut c_void) -> u8;

    fn _AXUIElementGetWindow(element: *const c_void, wid: *mut u32) -> i32;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> *const c_void;
    fn CGRectMakeWithDictionaryRepresentation(dict: *const c_void, rect: *mut CGRect) -> u8;
}

unsafe extern "C" {
    fn proc_pidpath(pid: i32, buffer: *mut c_void, buffersize: u32) -> i32;
}

fn ax_err(code: &'static str, msg: impl Into<String>) -> BridgeError {
    BridgeError::new(code, 4, msg)
}

/// Owned CoreFoundation object released via `CFRelease` on drop.
struct CfOwned(NonNull<c_void>);

impl CfOwned {
    /// Wrap a pointer returned under Apple's Create/Copy Rule (+1 retain count).
    ///
    /// # Safety
    /// `ptr` must be null or a valid CoreFoundation object whose +1 retain ownership
    /// is transferred to the returned `CfOwned`.
    unsafe fn from_create_rule(ptr: *const c_void) -> Option<Self> {
        NonNull::new(ptr as *mut c_void).map(Self)
    }

    /// Verify a borrowed CoreFoundation pointer is an `AXUIElement`, then `CFRetain` it.
    ///
    /// # Safety
    /// `borrowed_ptr` must be null or a valid live CoreFoundation object borrowed from a
    /// container that remains alive for the duration of this call.
    unsafe fn retain_verified_ax_element(borrowed_ptr: *const c_void) -> Result<Self, BridgeError> {
        if borrowed_ptr.is_null() {
            return Err(ax_err("DOT_AX_ERROR", "null borrowed AXUIElement pointer"));
        }
        // SAFETY: caller guarantees `borrowed_ptr` is a live CF object during this call.
        let type_id = unsafe { CFGetTypeID(borrowed_ptr) };
        let expected_id = unsafe { AXUIElementGetTypeID() };
        if type_id != expected_id {
            return Err(ax_err(
                "DOT_AX_ERROR",
                format!("expected AXUIElement CFTypeID {expected_id}, got {type_id}"),
            ));
        }
        // SAFETY: `borrowed_ptr` is verified non-null live CF object; CFRetain adds +1 ownership.
        let retained = unsafe { CFRetain(borrowed_ptr) };
        NonNull::new(retained as *mut c_void)
            .map(Self)
            .ok_or_else(|| ax_err("DOT_AX_ERROR", "CFRetain returned null"))
    }

    fn as_ptr(&self) -> *const c_void {
        self.0.as_ptr()
    }
}

impl Drop for CfOwned {
    fn drop(&mut self) {
        // SAFETY: `self.0` holds an owned +1 CoreFoundation reference.
        unsafe {
            CFRelease(self.0.as_ptr());
        }
    }
}

fn cf_string(s: &str) -> Result<CfOwned, BridgeError> {
    let len = isize::try_from(s.len())
        .map_err(|_| ax_err("DOT_AX_ERROR", "string length overflows CFIndex"))?;
    // SAFETY: `s.as_ptr()` is valid UTF-8 for `len` bytes; Create Rule returns +1 owned CFString.
    let ptr = unsafe {
        CFStringCreateWithBytes(ptr::null(), s.as_ptr(), len, K_CF_STRING_ENCODING_UTF8, 0)
    };
    // SAFETY: `ptr` follows Create Rule.
    unsafe { CfOwned::from_create_rule(ptr) }
        .ok_or_else(|| ax_err("DOT_AX_ERROR", "CFStringCreateWithBytes returned null"))
}

/// Extract a Rust `String` from a borrowed CF object, rejecting null or non-`CFString`.
///
/// # Safety
/// `ptr` must be null or a valid live CoreFoundation object for the duration of this call.
unsafe fn cfstring_to_rust(ptr: *const c_void) -> Result<String, BridgeError> {
    if ptr.is_null() {
        return Err(ax_err("DOT_AX_ERROR", "expected CFString, got null"));
    }
    // SAFETY: `ptr` is valid CF object per caller contract.
    let tid = unsafe { CFGetTypeID(ptr) };
    let str_tid = unsafe { CFStringGetTypeID() };
    if tid != str_tid {
        return Err(ax_err(
            "DOT_AX_ERROR",
            format!("expected CFString CFTypeID {str_tid}, got {tid}"),
        ));
    }
    // SAFETY: `ptr` is verified CFString.
    let fast = unsafe { CFStringGetCStringPtr(ptr, K_CF_STRING_ENCODING_UTF8) };
    if !fast.is_null() {
        // SAFETY: `fast` is a NUL-terminated UTF-8 string borrowed from `ptr`.
        let cstr = unsafe { CStr::from_ptr(fast) };
        return cstr
            .to_str()
            .map(str::to_owned)
            .map_err(|e| ax_err("DOT_AX_ERROR", format!("invalid UTF-8 from CFString: {e}")));
    }
    // SAFETY: `ptr` is verified CFString.
    let cf_len = unsafe { CFStringGetLength(ptr) };
    let max_bytes = unsafe { CFStringGetMaximumSizeForEncoding(cf_len, K_CF_STRING_ENCODING_UTF8) };
    let buf_len = usize::try_from(max_bytes)
        .ok()
        .and_then(|n| n.checked_add(1))
        .ok_or_else(|| ax_err("DOT_AX_ERROR", "invalid CFString UTF-8 buffer size"))?;
    let buf_len_cf = isize::try_from(buf_len)
        .map_err(|_| ax_err("DOT_AX_ERROR", "CFString buffer size overflows CFIndex"))?;
    let mut buf = vec![0u8; buf_len];
    // SAFETY: `buf` is writable for `buf_len_cf` bytes.
    let ok = unsafe {
        CFStringGetCString(
            ptr,
            buf.as_mut_ptr().cast::<c_char>(),
            buf_len_cf,
            K_CF_STRING_ENCODING_UTF8,
        )
    };
    if ok == 0 {
        return Err(ax_err("DOT_AX_ERROR", "CFStringGetCString failed"));
    }
    let cstr = CStr::from_bytes_until_nul(&buf)
        .map_err(|_| ax_err("DOT_AX_ERROR", "CFStringGetCString missing NUL terminator"))?;
    cstr.to_str().map(str::to_owned).map_err(|e| {
        ax_err(
            "DOT_AX_ERROR",
            format!("invalid UTF-8 from CFString buffer: {e}"),
        )
    })
}

/// Extract an `i32` from a borrowed `CFNumber`, validating `CFGetTypeID` and `CFNumberGetValue`.
///
/// # Safety
/// `ptr` must be null or a valid live CF object for the duration of this call.
unsafe fn cfnumber_to_i32(ptr: *const c_void) -> Result<i32, BridgeError> {
    if ptr.is_null() {
        return Err(ax_err("DOT_AX_ERROR", "expected CFNumber(i32), got null"));
    }
    // SAFETY: `ptr` is live CF object per caller contract.
    if unsafe { CFGetTypeID(ptr) } != unsafe { CFNumberGetTypeID() } {
        return Err(ax_err("DOT_AX_ERROR", "expected CFNumber for i32 field"));
    }
    let mut val: i32 = 0;
    // SAFETY: `val` is properly aligned `i32` matching `K_CF_NUMBER_SINT32_TYPE`.
    let ok = unsafe {
        CFNumberGetValue(
            ptr,
            K_CF_NUMBER_SINT32_TYPE,
            (&mut val as *mut i32).cast::<c_void>(),
        )
    };
    if ok == 0 {
        return Err(ax_err("DOT_AX_ERROR", "CFNumberGetValue(i32) failed"));
    }
    Ok(val)
}

/// Extract a `u32` from a borrowed `CFNumber` (via `i64` + `u32::try_from`).
///
/// # Safety
/// `ptr` must be null or a valid live CF object for the duration of this call.
unsafe fn cfnumber_to_u32(ptr: *const c_void) -> Result<u32, BridgeError> {
    if ptr.is_null() {
        return Err(ax_err("DOT_AX_ERROR", "expected CFNumber(u32), got null"));
    }
    // SAFETY: `ptr` is live CF object per caller contract.
    if unsafe { CFGetTypeID(ptr) } != unsafe { CFNumberGetTypeID() } {
        return Err(ax_err("DOT_AX_ERROR", "expected CFNumber for u32 field"));
    }
    let mut val: i64 = 0;
    // SAFETY: `val` is properly aligned `i64` matching `K_CF_NUMBER_SINT64_TYPE`.
    let ok = unsafe {
        CFNumberGetValue(
            ptr,
            K_CF_NUMBER_SINT64_TYPE,
            (&mut val as *mut i64).cast::<c_void>(),
        )
    };
    if ok == 0 {
        return Err(ax_err("DOT_AX_ERROR", "CFNumberGetValue(i64) failed"));
    }
    u32::try_from(val).map_err(|_| ax_err("DOT_AX_ERROR", "CGWindow number out of u32 range"))
}

fn map_ax_error(err: i32, context: &str) -> BridgeError {
    if err == K_AX_ERROR_API_DISABLED {
        ax_err(
            "DOT_AX_PERMISSION_DENIED",
            format!("{context}: Accessibility API disabled (-25211)"),
        )
    } else {
        ax_err("DOT_AX_ERROR", format!("{context}: AXError {err}"))
    }
}

fn copy_raw_attr(el: *const c_void, attr_name: &str) -> Result<Option<CfOwned>, BridgeError> {
    let attr = cf_string(attr_name)?;
    let mut out: *const c_void = ptr::null();
    // SAFETY: `el` and `attr` are valid CF objects; `out` receives a Copy-Rule +1 reference on 0.
    let err = unsafe { AXUIElementCopyAttributeValue(el, attr.as_ptr(), &mut out) };
    match err {
        K_AX_ERROR_SUCCESS => {
            // SAFETY: `out` follows Copy Rule when err == 0.
            let owned = unsafe { CfOwned::from_create_rule(out) }.ok_or_else(|| {
                ax_err(
                    "DOT_AX_ERROR",
                    format!("AXUIElementCopyAttributeValue({attr_name}) returned null on success"),
                )
            })?;
            Ok(Some(owned))
        }
        K_AX_ERROR_NO_VALUE | K_AX_ERROR_ATTRIBUTE_UNSUPPORTED => Ok(None),
        other => Err(map_ax_error(other, attr_name)),
    }
}

fn copy_string_attr(el: *const c_void, attr_name: &str) -> Result<Option<String>, BridgeError> {
    let Some(owned) = copy_raw_attr(el, attr_name)? else {
        return Ok(None);
    };
    // SAFETY: `owned` is alive for this call.
    let s = unsafe { cfstring_to_rust(owned.as_ptr()) }?;
    Ok(Some(s))
}

fn copy_bool_attr(el: *const c_void, attr_name: &str) -> Result<Option<bool>, BridgeError> {
    let Some(owned) = copy_raw_attr(el, attr_name)? else {
        return Ok(None);
    };
    // SAFETY: `owned` is alive and non-null.
    let tid = unsafe { CFGetTypeID(owned.as_ptr()) };
    let bool_tid = unsafe { CFBooleanGetTypeID() };
    if tid != bool_tid {
        return Err(ax_err(
            "DOT_AX_ERROR",
            format!("{attr_name}: expected CFBoolean CFTypeID {bool_tid}, got {tid}"),
        ));
    }
    // SAFETY: verified CFBoolean.
    Ok(Some(unsafe { CFBooleanGetValue(owned.as_ptr()) } != 0))
}

fn copy_string_array_attr(el: *const c_void, attr_name: &str) -> Result<Vec<String>, BridgeError> {
    let Some(owned) = copy_raw_attr(el, attr_name)? else {
        return Ok(Vec::new());
    };
    // SAFETY: `owned` is alive and non-null.
    let tid = unsafe { CFGetTypeID(owned.as_ptr()) };
    let arr_tid = unsafe { CFArrayGetTypeID() };
    if tid != arr_tid {
        return Err(ax_err(
            "DOT_AX_ERROR",
            format!("{attr_name}: expected CFArray CFTypeID {arr_tid}, got {tid}"),
        ));
    }
    // SAFETY: verified CFArray.
    let raw_count = unsafe { CFArrayGetCount(owned.as_ptr()) };
    let count = usize::try_from(raw_count).map_err(|_| {
        ax_err(
            "DOT_AX_ERROR",
            format!("{attr_name}: negative CFArray count"),
        )
    })?;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let idx = isize::try_from(i)
            .map_err(|_| ax_err("DOT_AX_ERROR", "CFArray index overflows CFIndex"))?;
        // SAFETY: `idx < count` and `owned` remains alive across `cfstring_to_rust`.
        let item = unsafe { CFArrayGetValueAtIndex(owned.as_ptr(), idx) };
        let s = unsafe { cfstring_to_rust(item) }?;
        out.push(s);
    }
    Ok(out)
}

fn copy_ax_point_attr(el: *const c_void, attr_name: &str) -> Result<Option<CGPoint>, BridgeError> {
    let Some(owned) = copy_raw_attr(el, attr_name)? else {
        return Ok(None);
    };
    // SAFETY: `owned` is alive and non-null.
    if unsafe { CFGetTypeID(owned.as_ptr()) } != unsafe { AXValueGetTypeID() } {
        return Err(ax_err(
            "DOT_AX_ERROR",
            format!("{attr_name}: expected AXValue"),
        ));
    }
    if unsafe { AXValueGetType(owned.as_ptr()) } != K_AX_VALUE_TYPE_CGPOINT {
        return Err(ax_err(
            "DOT_AX_ERROR",
            format!("{attr_name}: expected kAXValueTypeCGPoint"),
        ));
    }
    let mut pt = CGPoint::default();
    // SAFETY: `pt` matches `K_AX_VALUE_TYPE_CGPOINT`.
    let ok = unsafe {
        AXValueGetValue(
            owned.as_ptr(),
            K_AX_VALUE_TYPE_CGPOINT,
            (&mut pt as *mut CGPoint).cast::<c_void>(),
        )
    };
    if ok == 0 {
        return Err(ax_err(
            "DOT_AX_ERROR",
            format!("{attr_name}: AXValueGetValue failed"),
        ));
    }
    Ok(Some(pt))
}

fn copy_ax_size_attr(el: *const c_void, attr_name: &str) -> Result<Option<CGSize>, BridgeError> {
    let Some(owned) = copy_raw_attr(el, attr_name)? else {
        return Ok(None);
    };
    // SAFETY: `owned` is alive and non-null.
    if unsafe { CFGetTypeID(owned.as_ptr()) } != unsafe { AXValueGetTypeID() } {
        return Err(ax_err(
            "DOT_AX_ERROR",
            format!("{attr_name}: expected AXValue"),
        ));
    }
    if unsafe { AXValueGetType(owned.as_ptr()) } != K_AX_VALUE_TYPE_CGSIZE {
        return Err(ax_err(
            "DOT_AX_ERROR",
            format!("{attr_name}: expected kAXValueTypeCGSize"),
        ));
    }
    let mut sz = CGSize::default();
    // SAFETY: `sz` matches `K_AX_VALUE_TYPE_CGSIZE`.
    let ok = unsafe {
        AXValueGetValue(
            owned.as_ptr(),
            K_AX_VALUE_TYPE_CGSIZE,
            (&mut sz as *mut CGSize).cast::<c_void>(),
        )
    };
    if ok == 0 {
        return Err(ax_err(
            "DOT_AX_ERROR",
            format!("{attr_name}: AXValueGetValue failed"),
        ));
    }
    Ok(Some(sz))
}

#[derive(Debug, Clone)]
struct CgWindowEntry {
    window_id: u32,
    owner_pid: i32,
    owner_name: String,
    layer: i32,
    bounds: CGRect,
}

fn list_cg_windows() -> Result<Vec<CgWindowEntry>, BridgeError> {
    // SAFETY: CGWindowListCopyWindowInfo returns a Create-Rule CFArray (or null).
    let raw = unsafe {
        CGWindowListCopyWindowInfo(
            K_CG_WINDOW_LIST_OPTION_ALL | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
            K_CG_NULL_WINDOW_ID,
        )
    };
    let Some(arr) = (unsafe { CfOwned::from_create_rule(raw) }) else {
        return Ok(Vec::new());
    };
    // SAFETY: `arr` is alive.
    if unsafe { CFGetTypeID(arr.as_ptr()) } != unsafe { CFArrayGetTypeID() } {
        return Err(ax_err(
            "DOT_AX_ERROR",
            "CGWindowListCopyWindowInfo did not return CFArray",
        ));
    }
    let raw_count = unsafe { CFArrayGetCount(arr.as_ptr()) };
    let count = usize::try_from(raw_count)
        .map_err(|_| ax_err("DOT_AX_ERROR", "negative CGWindowList array count"))?;

    let k_num = cf_string("kCGWindowNumber")?;
    let k_pid = cf_string("kCGWindowOwnerPID")?;
    let k_layer = cf_string("kCGWindowLayer")?;
    let k_owner = cf_string("kCGWindowOwnerName")?;
    let k_bounds = cf_string("kCGWindowBounds")?;

    let dict_tid = unsafe { CFDictionaryGetTypeID() };
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let idx = isize::try_from(i)
            .map_err(|_| ax_err("DOT_AX_ERROR", "CGWindowList index overflow"))?;
        // SAFETY: `arr` outlives all dictionary lookups in this iteration.
        let dict = unsafe { CFArrayGetValueAtIndex(arr.as_ptr(), idx) };
        if dict.is_null() || unsafe { CFGetTypeID(dict) } != dict_tid {
            return Err(ax_err(
                "DOT_AX_ERROR",
                "CGWindowList entry is not CFDictionary",
            ));
        }
        let num_ptr = unsafe { CFDictionaryGetValue(dict, k_num.as_ptr()) };
        let pid_ptr = unsafe { CFDictionaryGetValue(dict, k_pid.as_ptr()) };
        let layer_ptr = unsafe { CFDictionaryGetValue(dict, k_layer.as_ptr()) };
        let owner_ptr = unsafe { CFDictionaryGetValue(dict, k_owner.as_ptr()) };
        let bounds_ptr = unsafe { CFDictionaryGetValue(dict, k_bounds.as_ptr()) };

        let window_id = unsafe { cfnumber_to_u32(num_ptr) }?;
        let owner_pid = unsafe { cfnumber_to_i32(pid_ptr) }?;
        let layer = unsafe { cfnumber_to_i32(layer_ptr) }?;
        let owner_name = if owner_ptr.is_null() {
            String::new()
        } else {
            unsafe { cfstring_to_rust(owner_ptr) }?
        };
        if bounds_ptr.is_null() || unsafe { CFGetTypeID(bounds_ptr) } != dict_tid {
            return Err(ax_err(
                "DOT_AX_ERROR",
                "kCGWindowBounds is not CFDictionary",
            ));
        }
        let mut bounds = CGRect::default();
        // SAFETY: `bounds_ptr` is verified CFDictionary; `bounds` is valid mutable CGRect.
        if unsafe { CGRectMakeWithDictionaryRepresentation(bounds_ptr, &mut bounds) } == 0 {
            return Err(ax_err(
                "DOT_AX_ERROR",
                "CGRectMakeWithDictionaryRepresentation failed",
            ));
        }
        out.push(CgWindowEntry {
            window_id,
            owner_pid,
            owner_name,
            layer,
            bounds,
        });
    }
    Ok(out)
}

fn pid_app_bundle_info(pid: i32) -> Option<(Option<String>, Option<String>)> {
    let mut buf = vec![0u8; PROC_PIDPATHINFO_MAXSIZE];
    // SAFETY: `buf` is writable for `PROC_PIDPATHINFO_MAXSIZE` bytes.
    let n = unsafe {
        proc_pidpath(
            pid,
            buf.as_mut_ptr().cast::<c_void>(),
            PROC_PIDPATHINFO_MAXSIZE as u32,
        )
    };
    if n <= 0 {
        return None;
    }
    let path_str = std::str::from_utf8(&buf[..n as usize]).ok()?;
    let mut app_bundle_path = None;
    let mut accum = std::path::PathBuf::new();
    for comp in Path::new(path_str).components() {
        accum.push(comp);
        if accum
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("app"))
        {
            app_bundle_path = Some(accum.clone());
            break;
        }
    }
    let app_dir = app_bundle_path?;
    let app_name = app_dir
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_owned);
    let app_bytes = app_dir.to_string_lossy().into_owned();
    let len = isize::try_from(app_bytes.len()).ok()?;
    // SAFETY: `app_bytes` is valid for `len` bytes; Create Rule returns +1 owned CFURL.
    let url_ptr =
        unsafe { CFURLCreateFromFileSystemRepresentation(ptr::null(), app_bytes.as_ptr(), len, 1) };
    let url = unsafe { CfOwned::from_create_rule(url_ptr) }?;
    // SAFETY: `url` is valid CFURL; Create Rule returns +1 owned CFBundle.
    let bundle_ptr = unsafe { CFBundleCreate(ptr::null(), url.as_ptr()) };
    let bundle = unsafe { CfOwned::from_create_rule(bundle_ptr) }?;
    // SAFETY: `bundle` stays alive until after `cfstring_to_rust` finishes.
    let ident_ptr = unsafe { CFBundleGetIdentifier(bundle.as_ptr()) };
    let bundle_id = if ident_ptr.is_null() {
        None
    } else {
        unsafe { cfstring_to_rust(ident_ptr) }.ok()
    };
    Some((bundle_id, app_name))
}

fn strip_app_suffix(s: &str) -> &str {
    let trimmed = s.trim();
    if trimmed.len() > 4 && trimmed.as_bytes()[trimmed.len() - 4..].eq_ignore_ascii_case(b".app") {
        &trimmed[..trimmed.len() - 4]
    } else {
        trimmed
    }
}

fn process_matches_chat_app(
    chat_app: &str,
    owner_name: &str,
    bundle_id: Option<&str>,
    app_name: Option<&str>,
) -> bool {
    let target = chat_app.trim();
    if target.is_empty() {
        return false;
    }
    if let Some(bid) = bundle_id
        && bid.eq_ignore_ascii_case(target)
    {
        return true;
    }
    let target_stem = strip_app_suffix(target);
    if let Some(aname) = app_name
        && strip_app_suffix(aname).eq_ignore_ascii_case(target_stem)
    {
        return true;
    }
    !owner_name.is_empty() && strip_app_suffix(owner_name).eq_ignore_ascii_case(target_stem)
}

#[derive(Debug, Clone)]
struct MatchedPidWindows {
    pid: i32,
    layer0_windows: Vec<(u32, CGRect)>,
}

fn find_matching_pids(cfg: &BridgeConfig) -> Result<Vec<MatchedPidWindows>, BridgeError> {
    let all_cg = list_cg_windows()?;
    let mut by_pid: HashMap<i32, (String, Vec<(u32, CGRect)>)> = HashMap::new();
    for entry in all_cg {
        let slot = by_pid
            .entry(entry.owner_pid)
            .or_insert_with(|| (entry.owner_name.clone(), Vec::new()));
        if slot.0.is_empty() && !entry.owner_name.is_empty() {
            slot.0 = entry.owner_name.clone();
        }
        if entry.layer == 0 {
            slot.1.push((entry.window_id, entry.bounds));
        }
    }

    let mut pids: Vec<i32> = by_pid.keys().copied().collect();
    pids.sort_unstable();
    let mut matched = Vec::new();
    for pid in pids {
        let (owner_name, layer0_windows) = by_pid.remove(&pid).unwrap();
        let (bundle_id, app_name) = pid_app_bundle_info(pid).unwrap_or((None, None));
        if process_matches_chat_app(
            &cfg.chat_app,
            &owner_name,
            bundle_id.as_deref(),
            app_name.as_deref(),
        ) {
            matched.push(MatchedPidWindows {
                pid,
                layer0_windows,
            });
        }
    }
    Ok(matched)
}

fn rects_close(a: CGRect, b: CGRect, tol: f64) -> bool {
    (a.origin.x - b.origin.x).abs() <= tol
        && (a.origin.y - b.origin.y).abs() <= tol
        && (a.size.width - b.size.width).abs() <= tol
        && (a.size.height - b.size.height).abs() <= tol
}

/// Resolve window IDs for AX windows that lacked `_AXUIElementGetWindow` using strict
/// unique 1-to-1 bijective bounds matching against同 PID `layer == 0` CGWindows.
fn match_bounds_bijective(
    ax_rects: &[Option<CGRect>],
    cg_layer0: &[(u32, CGRect)],
    tol: f64,
) -> Result<Vec<Option<u32>>, BridgeError> {
    let mut assigned: Vec<Option<u32>> = vec![None; ax_rects.len()];
    let mut claimed_cg: HashSet<u32> = HashSet::new();
    for (i, rect_opt) in ax_rects.iter().enumerate() {
        let Some(rect) = *rect_opt else {
            continue;
        };
        let hits: Vec<u32> = cg_layer0
            .iter()
            .filter(|(_, cg_rect)| rects_close(rect, *cg_rect, tol))
            .map(|(wid, _)| *wid)
            .collect();
        match hits.len() {
            0 => {}
            1 => {
                let wid = hits[0];
                if !claimed_cg.insert(wid) {
                    return Err(ax_err(
                        "DOT_WINDOW_AMBIGUOUS",
                        format!("multiple AX windows matched same CGWindow {wid} bounds"),
                    ));
                }
                assigned[i] = Some(wid);
            }
            n => {
                return Err(ax_err(
                    "DOT_WINDOW_AMBIGUOUS",
                    format!("AX window bounds matched {n} CGWindows ambiguously"),
                ));
            }
        }
    }
    Ok(assigned)
}

/// Singleton native macOS Accessibility backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct MacosAxBackend;

pub static MACOS_AX_BACKEND: MacosAxBackend = MacosAxBackend;

impl AxBackend for MacosAxBackend {
    fn probe_trust(&self, cfg: &BridgeConfig) -> AxTrustStatus {
        // SAFETY: pure read-only check; zero setters or actions.
        let process_trusted = unsafe { AXIsProcessTrusted() } != 0;
        let target_app_accessible = find_matching_pids(cfg).ok().and_then(|pids| {
            let first = pids.first()?;
            // SAFETY: Create Rule returns +1 owned AXUIElement.
            let app_ptr = unsafe { AXUIElementCreateApplication(first.pid) };
            let app = unsafe { CfOwned::from_create_rule(app_ptr) }?;
            let role_attr = cf_string("AXRole").ok()?;
            let mut out: *const c_void = ptr::null();
            let err = unsafe {
                AXUIElementCopyAttributeValue(app.as_ptr(), role_attr.as_ptr(), &mut out)
            };
            if err == K_AX_ERROR_SUCCESS {
                let _ = unsafe { CfOwned::from_create_rule(out) };
                Some(true)
            } else if err == K_AX_ERROR_API_DISABLED {
                Some(false)
            } else {
                None
            }
        });
        AxTrustStatus {
            process_trusted,
            target_app_accessible,
        }
    }

    fn open_session<'a>(
        &'a self,
        cfg: &BridgeConfig,
        mode: AxAccessMode,
    ) -> Result<Box<dyn AxSession + 'a>, BridgeError> {
        let trust = self.probe_trust(cfg);
        if !trust.is_permitted() {
            return Err(ax_err(
                "DOT_AX_PERMISSION_DENIED",
                "macOS Accessibility permission denied; grant Orca / Orca Agents permission to control ChatGPT.app",
            ));
        }

        // Only Interactive mode may enable AXEnhancedUserInterface when explicitly false.
        if mode == AxAccessMode::Interactive {
            let matched = find_matching_pids(cfg)?;
            for mp in &matched {
                // SAFETY: Create Rule returns +1 owned AXUIElement.
                let app_ptr = unsafe { AXUIElementCreateApplication(mp.pid) };
                if let Some(app) = unsafe { CfOwned::from_create_rule(app_ptr) } {
                    let _ = unsafe { AXUIElementSetMessagingTimeout(app.as_ptr(), 2.5) };
                    if let Ok(Some(false)) = copy_bool_attr(app.as_ptr(), "AXEnhancedUserInterface")
                        && let Ok(attr) = cf_string("AXEnhancedUserInterface")
                    {
                        // SAFETY: `kCFBooleanTrue` is a valid CFBoolean constant.
                        let _ = unsafe {
                            AXUIElementSetAttributeValue(
                                app.as_ptr(),
                                attr.as_ptr(),
                                kCFBooleanTrue,
                            )
                        };
                    }
                }
            }
        }

        Ok(Box::new(MacosAxSession {
            cfg: cfg.clone(),
            mode,
            deadline: None,
            handles: Vec::new(),
            by_hash: HashMap::new(),
        }))
    }
}

struct MacosAxSession {
    cfg: BridgeConfig,
    mode: AxAccessMode,
    deadline: Option<Instant>,
    handles: Vec<CfOwned>,
    by_hash: HashMap<usize, Vec<AxNodeId>>,
}

impl MacosAxSession {
    fn check_deadline(&self) -> Result<(), BridgeError> {
        if let Some(dl) = self.deadline
            && Instant::now() >= dl
        {
            return Err(ax_err("DOT_AX_ERROR", "AX session deadline exceeded"));
        }
        Ok(())
    }

    fn prepare_element(&self, el: *const c_void) -> Result<(), BridgeError> {
        self.check_deadline()?;
        let timeout_secs = if let Some(dl) = self.deadline {
            let rem = dl.saturating_duration_since(Instant::now());
            rem.as_secs_f32().clamp(0.1, 1.5)
        } else {
            2.5
        };
        // SAFETY: `el` is a valid owned AXUIElement.
        let _ = unsafe { AXUIElementSetMessagingTimeout(el, timeout_secs) };
        Ok(())
    }

    fn element_ptr(&self, node: AxNodeId) -> Result<*const c_void, BridgeError> {
        self.handles
            .get(node.0)
            .map(CfOwned::as_ptr)
            .ok_or_else(|| ax_err("DOT_AX_ERROR", format!("unknown AXNodeId({})", node.0)))
    }

    fn intern_owned(&mut self, owned: CfOwned) -> AxNodeId {
        // SAFETY: `owned` is a valid CF object.
        let h = unsafe { CFHash(owned.as_ptr()) };
        if let Some(bucket) = self.by_hash.get(&h) {
            for &id in bucket {
                let existing = self.handles[id.0].as_ptr();
                // SAFETY: both pointers are valid owned CF objects.
                if unsafe { CFEqual(existing, owned.as_ptr()) } != 0 {
                    return id;
                }
            }
        }
        let id = AxNodeId(self.handles.len());
        self.handles.push(owned);
        self.by_hash.entry(h).or_default().push(id);
        id
    }

    fn collect_pid_ax_windows(
        &mut self,
        app_ptr: *const c_void,
    ) -> Result<Vec<AxNodeId>, BridgeError> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let mut push_unique = |sess: &mut Self, owned: CfOwned| {
            let id = sess.intern_owned(owned);
            if seen.insert(id) {
                out.push(id);
            }
        };

        // 1. AXWindows array
        if let Some(arr) = copy_raw_attr(app_ptr, "AXWindows")? {
            if unsafe { CFGetTypeID(arr.as_ptr()) } != unsafe { CFArrayGetTypeID() } {
                return Err(ax_err("DOT_AX_ERROR", "AXWindows is not CFArray"));
            }
            let cnt = usize::try_from(unsafe { CFArrayGetCount(arr.as_ptr()) })
                .map_err(|_| ax_err("DOT_AX_ERROR", "negative AXWindows count"))?;
            for i in 0..cnt {
                let idx = isize::try_from(i)
                    .map_err(|_| ax_err("DOT_AX_ERROR", "AXWindows index overflow"))?;
                // SAFETY: `arr` stays alive through `retain_verified_ax_element`.
                let item = unsafe { CFArrayGetValueAtIndex(arr.as_ptr(), idx) };
                let el = unsafe { CfOwned::retain_verified_ax_element(item) }?;
                push_unique(self, el);
            }
        }

        // 2. AXMainWindow & AXFocusedWindow
        for attr in ["AXMainWindow", "AXFocusedWindow"] {
            if let Some(raw) = copy_raw_attr(app_ptr, attr)? {
                let el = unsafe { CfOwned::retain_verified_ax_element(raw.as_ptr()) }?;
                push_unique(self, el);
            }
        }

        // 3. App.AXChildren filtered to AXWindow
        let children_attr = cf_string("AXChildren")?;
        let mut raw_count: isize = 0;
        let cerr = unsafe {
            AXUIElementGetAttributeValueCount(app_ptr, children_attr.as_ptr(), &mut raw_count)
        };
        if cerr == K_AX_ERROR_SUCCESS && raw_count > 0 {
            let mut arr_ptr: *const c_void = ptr::null();
            let verr = unsafe {
                AXUIElementCopyAttributeValues(
                    app_ptr,
                    children_attr.as_ptr(),
                    0,
                    raw_count,
                    &mut arr_ptr,
                )
            };
            if verr == K_AX_ERROR_SUCCESS
                && let Some(arr) = unsafe { CfOwned::from_create_rule(arr_ptr) }
                && unsafe { CFGetTypeID(arr.as_ptr()) } == unsafe { CFArrayGetTypeID() }
            {
                let cnt = usize::try_from(unsafe { CFArrayGetCount(arr.as_ptr()) }).unwrap_or(0);
                for i in 0..cnt {
                    if let Ok(idx) = isize::try_from(i) {
                        let item = unsafe { CFArrayGetValueAtIndex(arr.as_ptr(), idx) };
                        if let Ok(el) = unsafe { CfOwned::retain_verified_ax_element(item) }
                            && copy_string_attr(el.as_ptr(), "AXRole")
                                .ok()
                                .flatten()
                                .as_deref()
                                == Some("AXWindow")
                        {
                            push_unique(self, el);
                        }
                    }
                }
            }
        }

        Ok(out)
    }

    fn require_interactive(&self) -> Result<(), BridgeError> {
        if self.mode != AxAccessMode::Interactive {
            return Err(ax_err(
                "DOT_AX_ERROR",
                "mutation forbidden in ReadOnly AX session",
            ));
        }
        Ok(())
    }
}

impl AxSession for MacosAxSession {
    fn access_mode(&self) -> AxAccessMode {
        self.mode
    }

    fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }

    fn list_windows(
        &mut self,
        runner: &dyn ExternalRunner,
    ) -> Result<Vec<AxWindowCandidate>, BridgeError> {
        self.check_deadline()?;
        let matched = find_matching_pids(&self.cfg)?;
        let mut results = Vec::new();

        for mp in matched {
            self.check_deadline()?;
            // SAFETY: Create Rule returns +1 owned AXUIElement.
            let app_ptr = unsafe { AXUIElementCreateApplication(mp.pid) };
            let Some(app) = (unsafe { CfOwned::from_create_rule(app_ptr) }) else {
                continue;
            };
            self.prepare_element(app.as_ptr())?;

            let mut win_nodes = self.collect_pid_ax_windows(app.as_ptr())?;
            if win_nodes.is_empty() && !mp.layer0_windows.is_empty() {
                runner.sleep(Duration::from_millis(50));
                self.check_deadline()?;
                win_nodes = self.collect_pid_ax_windows(app.as_ptr())?;
            }

            let mut direct_ids: Vec<Option<u32>> = Vec::with_capacity(win_nodes.len());
            let mut fallback_rects: Vec<Option<CGRect>> = Vec::with_capacity(win_nodes.len());
            for &wnode in &win_nodes {
                let ptr = self.element_ptr(wnode)?;
                self.prepare_element(ptr)?;
                let mut cg_wid: u32 = 0;
                // SAFETY: `ptr` is verified AXUIElement.
                let err = unsafe { _AXUIElementGetWindow(ptr, &mut cg_wid) };
                if err == K_AX_ERROR_SUCCESS && cg_wid != 0 {
                    direct_ids.push(Some(cg_wid));
                    fallback_rects.push(None);
                } else {
                    direct_ids.push(None);
                    let pos = copy_ax_point_attr(ptr, "AXPosition")?;
                    let sz = copy_ax_size_attr(ptr, "AXSize")?;
                    let rect = pos.zip(sz).map(|(origin, size)| CGRect { origin, size });
                    fallback_rects.push(rect);
                }
            }

            let fallback_ids = if fallback_rects.iter().any(Option::is_some) {
                match_bounds_bijective(&fallback_rects, &mp.layer0_windows, BOUNDS_TOLERANCE_PT)?
            } else {
                vec![None; win_nodes.len()]
            };

            for (idx, wnode) in win_nodes.into_iter().enumerate() {
                let Some(cg_wid) = direct_ids[idx].or(fallback_ids[idx]) else {
                    continue;
                };
                let ptr = self.element_ptr(wnode)?;
                let title = copy_string_attr(ptr, "AXTitle")?.unwrap_or_default();
                let role = copy_string_attr(ptr, "AXRole")?.unwrap_or_default();
                let subrole = copy_string_attr(ptr, "AXSubrole")?.unwrap_or_default();
                let minimized = copy_bool_attr(ptr, "AXMinimized")?.unwrap_or(false);
                results.push(AxWindowCandidate {
                    window_id: cg_wid.to_string(),
                    node: wnode,
                    title,
                    role,
                    subrole,
                    minimized,
                });
            }
        }

        self.check_deadline()?;
        Ok(results)
    }

    fn open_window(
        &mut self,
        runner: &dyn ExternalRunner,
        window_id: &str,
    ) -> Result<AxWindowCandidate, BridgeError> {
        let windows = self.list_windows(runner)?;
        windows
            .into_iter()
            .find(|w| w.window_id == window_id)
            .ok_or_else(|| {
                ax_err(
                    "DOT_WINDOW_NOT_FOUND",
                    format!("Dot window {window_id} not found"),
                )
            })
    }

    fn node_meta(&mut self, node: AxNodeId) -> Result<AxNodeMeta, BridgeError> {
        let ptr = self.element_ptr(node)?;
        self.prepare_element(ptr)?;

        let role = copy_string_attr(ptr, "AXRole")?.unwrap_or_default();
        let subrole = copy_string_attr(ptr, "AXSubrole")?.unwrap_or_default();
        let title = copy_string_attr(ptr, "AXTitle")?.unwrap_or_default();
        let description = copy_string_attr(ptr, "AXDescription")?.unwrap_or_default();
        let dom_classes = copy_string_array_attr(ptr, "AXDOMClassList")?;
        let enabled = copy_bool_attr(ptr, "AXEnabled")?;

        let is_editable = matches!(
            role.as_str(),
            "AXTextArea" | "AXTextField" | "AXSearchField" | "AXComboBox"
        ) || dom_classes.iter().any(|c| c == "ProseMirror");
        let is_text_bearing =
            is_editable || role == "AXStaticText" || subrole == "AXApplicationStatus";

        let value = if is_text_bearing {
            copy_string_attr(ptr, "AXValue")?
        } else {
            None
        };
        let placeholder = if is_editable {
            copy_string_attr(ptr, "AXPlaceholderValue")?
        } else {
            None
        };

        self.check_deadline()?;
        Ok(AxNodeMeta {
            role,
            subrole,
            title,
            description,
            value,
            placeholder,
            dom_classes,
            enabled,
        })
    }

    fn children_count(&mut self, node: AxNodeId) -> Result<usize, BridgeError> {
        let ptr = self.element_ptr(node)?;
        self.prepare_element(ptr)?;
        let attr = cf_string("AXChildren")?;
        let mut count: isize = 0;
        // SAFETY: `ptr` and `attr` are valid CF objects.
        let err = unsafe { AXUIElementGetAttributeValueCount(ptr, attr.as_ptr(), &mut count) };
        self.check_deadline()?;
        match err {
            K_AX_ERROR_SUCCESS => usize::try_from(count)
                .map_err(|_| ax_err("DOT_AX_ERROR", "negative AXChildren count")),
            K_AX_ERROR_NO_VALUE | K_AX_ERROR_ATTRIBUTE_UNSUPPORTED => Ok(0),
            other => Err(map_ax_error(other, "AXChildren count")),
        }
    }

    fn children_range(
        &mut self,
        node: AxNodeId,
        start: usize,
        max_len: usize,
    ) -> Result<Vec<AxNodeId>, BridgeError> {
        if max_len == 0 {
            self.check_deadline()?;
            return Ok(Vec::new());
        }
        let ptr = self.element_ptr(node)?;
        self.prepare_element(ptr)?;
        let attr = cf_string("AXChildren")?;
        let start_cf = isize::try_from(start)
            .map_err(|_| ax_err("DOT_AX_ERROR", "children_range start overflows CFIndex"))?;
        let max_cf = isize::try_from(max_len)
            .map_err(|_| ax_err("DOT_AX_ERROR", "children_range max_len overflows CFIndex"))?;
        let mut arr_ptr: *const c_void = ptr::null();
        // SAFETY: `ptr` and `attr` are valid; `arr_ptr` receives Copy-Rule CFArray on success.
        let err = unsafe {
            AXUIElementCopyAttributeValues(ptr, attr.as_ptr(), start_cf, max_cf, &mut arr_ptr)
        };
        self.check_deadline()?;
        match err {
            K_AX_ERROR_SUCCESS => {
                let Some(arr) = (unsafe { CfOwned::from_create_rule(arr_ptr) }) else {
                    return Ok(Vec::new());
                };
                if unsafe { CFGetTypeID(arr.as_ptr()) } != unsafe { CFArrayGetTypeID() } {
                    return Err(ax_err("DOT_AX_ERROR", "AXChildren slice is not CFArray"));
                }
                let cnt = usize::try_from(unsafe { CFArrayGetCount(arr.as_ptr()) })
                    .map_err(|_| ax_err("DOT_AX_ERROR", "negative AXChildren slice count"))?;
                let mut out = Vec::with_capacity(cnt);
                for i in 0..cnt {
                    let idx = isize::try_from(i)
                        .map_err(|_| ax_err("DOT_AX_ERROR", "AXChildren slice index overflow"))?;
                    // SAFETY: `arr` remains alive across `retain_verified_ax_element`.
                    let item = unsafe { CFArrayGetValueAtIndex(arr.as_ptr(), idx) };
                    let el = unsafe { CfOwned::retain_verified_ax_element(item) }?;
                    out.push(self.intern_owned(el));
                }
                Ok(out)
            }
            K_AX_ERROR_NO_VALUE | K_AX_ERROR_ATTRIBUTE_UNSUPPORTED => Ok(Vec::new()),
            other => Err(map_ax_error(other, "AXChildren values")),
        }
    }

    fn set_value(&mut self, node: AxNodeId, text: &str) -> Result<(), BridgeError> {
        self.require_interactive()?;
        let ptr = self.element_ptr(node)?;
        self.prepare_element(ptr)?;
        let attr = cf_string("AXValue")?;
        let val = cf_string(text)?;
        // SAFETY: valid AXUIElement and CFString arguments.
        let err = unsafe { AXUIElementSetAttributeValue(ptr, attr.as_ptr(), val.as_ptr()) };
        self.check_deadline()?;
        if err == K_AX_ERROR_SUCCESS {
            Ok(())
        } else {
            Err(map_ax_error(err, "AXSetValue"))
        }
    }

    fn set_focused(&mut self, node: AxNodeId) -> Result<(), BridgeError> {
        self.require_interactive()?;
        let ptr = self.element_ptr(node)?;
        self.prepare_element(ptr)?;
        let attr = cf_string("AXFocused")?;
        // SAFETY: `kCFBooleanTrue` is a valid CFBoolean constant.
        let err = unsafe { AXUIElementSetAttributeValue(ptr, attr.as_ptr(), kCFBooleanTrue) };
        self.check_deadline()?;
        if err == K_AX_ERROR_SUCCESS {
            Ok(())
        } else {
            Err(map_ax_error(err, "AXSetFocused"))
        }
    }

    fn replace_range_with_text(
        &mut self,
        node: AxNodeId,
        utf16_start: usize,
        utf16_len: usize,
        text: &str,
    ) -> Result<(), BridgeError> {
        self.require_interactive()?;
        let ptr = self.element_ptr(node)?;
        self.prepare_element(ptr)?;
        let location = isize::try_from(utf16_start)
            .map_err(|_| ax_err("DOT_AX_ERROR", "utf16_start overflows CFIndex"))?;
        let length = isize::try_from(utf16_len)
            .map_err(|_| ax_err("DOT_AX_ERROR", "utf16_len overflows CFIndex"))?;
        let range = CFRange { location, length };
        // SAFETY: `range` matches `K_AX_VALUE_TYPE_CFRANGE`; Create Rule returns +1 owned AXValue.
        let ax_range_ptr = unsafe {
            AXValueCreate(
                K_AX_VALUE_TYPE_CFRANGE,
                (&range as *const CFRange).cast::<c_void>(),
            )
        };
        let ax_range = unsafe { CfOwned::from_create_rule(ax_range_ptr) }
            .ok_or_else(|| ax_err("DOT_AX_ERROR", "AXValueCreate(CFRange) returned null"))?;

        let range_attr = cf_string("AXSelectedTextRange")?;
        let err_r =
            unsafe { AXUIElementSetAttributeValue(ptr, range_attr.as_ptr(), ax_range.as_ptr()) };
        if err_r != K_AX_ERROR_SUCCESS {
            return Err(map_ax_error(err_r, "AXSelectedTextRange"));
        }

        let sel_attr = cf_string("AXSelectedText")?;
        let sel_val = cf_string(text)?;
        let err_t =
            unsafe { AXUIElementSetAttributeValue(ptr, sel_attr.as_ptr(), sel_val.as_ptr()) };
        self.check_deadline()?;
        if err_t == K_AX_ERROR_SUCCESS {
            Ok(())
        } else {
            Err(map_ax_error(err_t, "AXSelectedText"))
        }
    }

    fn press(&mut self, node: AxNodeId) -> Result<(), BridgeError> {
        self.require_interactive()?;
        let ptr = self.element_ptr(node)?;
        self.prepare_element(ptr)?;
        let action = cf_string("AXPress")?;
        // SAFETY: valid AXUIElement and CFString action name.
        let err = unsafe { AXUIElementPerformAction(ptr, action.as_ptr()) };
        self.check_deadline()?;
        if err == K_AX_ERROR_SUCCESS {
            Ok(())
        } else {
            Err(map_ax_error(err, "AXPress"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFNumberCreate(
            allocator: *const c_void,
            the_type: isize,
            value_ptr: *const c_void,
        ) -> *const c_void;
    }

    #[test]
    fn cf_owned_null_type_rejection_and_unicode_utf16_roundtrip() {
        // 1. Null pointer returns None
        assert!(unsafe { CfOwned::from_create_rule(ptr::null()) }.is_none());
        assert_eq!(
            unsafe { CfOwned::retain_verified_ax_element(ptr::null()) }
                .err()
                .unwrap()
                .code,
            "DOT_AX_ERROR"
        );

        // 2. CFNumber masquerading as CFString or AXUIElement is rejected with DOT_AX_ERROR
        let num_val: i32 = 42;
        let num_ptr = unsafe {
            CFNumberCreate(
                ptr::null(),
                K_CF_NUMBER_SINT32_TYPE,
                (&num_val as *const i32).cast::<c_void>(),
            )
        };
        let num_owned = unsafe { CfOwned::from_create_rule(num_ptr) }.unwrap();
        assert_eq!(
            unsafe { cfstring_to_rust(num_owned.as_ptr()) }
                .unwrap_err()
                .code,
            "DOT_AX_ERROR"
        );
        assert_eq!(
            unsafe { CfOwned::retain_verified_ax_element(num_owned.as_ptr()) }
                .err()
                .unwrap()
                .code,
            "DOT_AX_ERROR"
        );

        // 3. CFString masquerading as AXUIElement is rejected with DOT_AX_ERROR
        let sample = "发送消息 🦀 𝐀 [task_id: t-1]\n";
        let cfs = cf_string(sample).unwrap();
        assert_eq!(
            unsafe { CfOwned::retain_verified_ax_element(cfs.as_ptr()) }
                .err()
                .unwrap()
                .code,
            "DOT_AX_ERROR"
        );

        // 4. UTF-8 roundtrip + UTF-16 length (including CJK + non-BMP surrogate pairs 🦀 and 𝐀)
        let decoded = unsafe { cfstring_to_rust(cfs.as_ptr()) }.unwrap();
        assert_eq!(decoded, sample);
        let cf_utf16_len = unsafe { CFStringGetLength(cfs.as_ptr()) } as usize;
        assert_eq!(cf_utf16_len, sample.encode_utf16().count());

        // 5. CFRange AXValue roundtrip
        let expected_range = CFRange {
            location: 0,
            length: cf_utf16_len as isize,
        };
        let rv_ptr = unsafe {
            AXValueCreate(
                K_AX_VALUE_TYPE_CFRANGE,
                (&expected_range as *const CFRange).cast::<c_void>(),
            )
        };
        let rv = unsafe { CfOwned::from_create_rule(rv_ptr) }.unwrap();
        assert_eq!(unsafe { CFGetTypeID(rv.as_ptr()) }, unsafe {
            AXValueGetTypeID()
        });
        assert_eq!(
            unsafe { AXValueGetType(rv.as_ptr()) },
            K_AX_VALUE_TYPE_CFRANGE
        );
        let mut out_range = CFRange::default();
        assert_ne!(
            unsafe {
                AXValueGetValue(
                    rv.as_ptr(),
                    K_AX_VALUE_TYPE_CFRANGE,
                    (&mut out_range as *mut CFRange).cast::<c_void>(),
                )
            },
            0
        );
        assert_eq!(out_range, expected_range);
    }

    #[test]
    fn bijective_bounds_matcher_accepts_unique_and_rejects_ambiguous() {
        let r1 = CGRect {
            origin: CGPoint { x: 100.0, y: 100.0 },
            size: CGSize {
                width: 1200.0,
                height: 800.0,
            },
        };
        let r2 = CGRect {
            origin: CGPoint { x: 101.0, y: 100.5 },
            size: CGSize {
                width: 1200.0,
                height: 800.0,
            },
        };
        let ok = match_bounds_bijective(&[Some(r1)], &[(55942, r2)], BOUNDS_TOLERANCE_PT).unwrap();
        assert_eq!(ok, vec![Some(55942)]);

        // Two CGWindows with same bounds -> DOT_WINDOW_AMBIGUOUS
        let e1 = match_bounds_bijective(
            &[Some(r1)],
            &[(55942, r2), (55943, r1)],
            BOUNDS_TOLERANCE_PT,
        )
        .unwrap_err();
        assert_eq!((e1.code, e1.exit_code), ("DOT_WINDOW_AMBIGUOUS", 4));

        // Two AXWindows matching same single CGWindow -> DOT_WINDOW_AMBIGUOUS
        let e2 = match_bounds_bijective(&[Some(r1), Some(r2)], &[(55942, r1)], BOUNDS_TOLERANCE_PT)
            .unwrap_err();
        assert_eq!((e2.code, e2.exit_code), ("DOT_WINDOW_AMBIGUOUS", 4));
    }

    #[test]
    fn strip_app_suffix_handles_multibyte_unicode_owner_names_without_panic() {
        assert_eq!(strip_app_suffix("通用控制服务"), "通用控制服务");
        assert_eq!(strip_app_suffix("微信服务"), "微信服务");
        assert_eq!(strip_app_suffix("ChatGPT.app"), "ChatGPT");
        assert_eq!(strip_app_suffix("聊天助手.APP"), "聊天助手");
        assert_eq!(strip_app_suffix(".app"), ".app");
    }
}
