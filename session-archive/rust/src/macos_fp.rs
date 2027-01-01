#![cfg(target_os = "macos")]

use std::ffi::{CStr, CString, c_char, c_void};
use std::fs;
use std::os::macos::fs::MetadataExt as MacOsMetadataExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::model::ArchiveError;

const SF_DATALESS: u32 = 0x4000_0000;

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

#[cfg(target_arch = "aarch64")]
fn rust_bool_to_objc(v: bool) -> ObjCBool {
    v
}

#[cfg(not(target_arch = "aarch64"))]
fn rust_bool_to_objc(v: bool) -> ObjCBool {
    i8::from(v)
}

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> *mut c_void;
    fn sel_registerName(name: *const c_char) -> *mut c_void;
    fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

#[link(name = "Foundation", kind = "framework")]
unsafe extern "C" {
    static NSURLIsUbiquitousItemKey: *mut c_void;
    static NSURLUbiquitousItemIsUploadedKey: *mut c_void;
    static NSURLUbiquitousItemIsUploadingKey: *mut c_void;
    static NSURLUbiquitousItemUploadingErrorKey: *mut c_void;
    static NSURLFileAllocatedSizeKey: *mut c_void;
}

struct AutoreleasePool(*mut c_void);

impl AutoreleasePool {
    fn new() -> Self {
        // SAFETY: `objc_autoreleasePoolPush` creates a thread-local autorelease pool frame.
        Self(unsafe { objc_autoreleasePoolPush() })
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

#[derive(Debug, Clone)]
pub struct UbiquitousProbe {
    pub is_ubiquitous: bool,
    pub is_uploaded: bool,
    pub is_uploading: bool,
    pub uploading_error: Option<String>,
    pub allocated_bytes: Option<u64>,
    pub is_dataless: bool,
}

fn make_file_url(path: &Path, is_dir: bool) -> Result<*mut c_void, ArchiveError> {
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| ArchiveError::RuntimeIo("path contains NUL byte".to_string()))?;
    // SAFETY: Valid Obj-C class/selector names and non-variadic `objc_msgSend` signature.
    unsafe {
        let nsurl_cls = objc_getClass(c"NSURL".as_ptr());
        if nsurl_cls.is_null() {
            return Err(ArchiveError::RuntimeIo(
                "Foundation NSURL class unavailable".to_string(),
            ));
        }
        let sel_url = sel_registerName(
            c"fileURLWithFileSystemRepresentation:isDirectory:relativeToURL:".as_ptr(),
        );
        let send_url: unsafe extern "C" fn(
            *mut c_void,
            *mut c_void,
            *const c_char,
            ObjCBool,
            *mut c_void,
        ) -> *mut c_void = std::mem::transmute(objc_msgSend as *const ());
        let url = send_url(
            nsurl_cls,
            sel_url,
            cpath.as_ptr(),
            rust_bool_to_objc(is_dir),
            std::ptr::null_mut(),
        );
        if url.is_null() {
            return Err(ArchiveError::RuntimeIo(format!(
                "failed constructing NSURL for '{}'",
                path.display()
            )));
        }
        Ok(url)
    }
}

unsafe fn get_resource_value(url: *mut c_void, key: *mut c_void) -> Result<*mut c_void, String> {
    let sel_get = unsafe { sel_registerName(c"getResourceValue:forKey:error:".as_ptr()) };
    let send_get: unsafe extern "C" fn(
        *mut c_void,
        *mut c_void,
        *mut *mut c_void,
        *mut c_void,
        *mut *mut c_void,
    ) -> ObjCBool = unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    let mut val: *mut c_void = std::ptr::null_mut();
    let mut err: *mut c_void = std::ptr::null_mut();
    let ok = unsafe { send_get(url, sel_get, &mut val, key, &mut err) };
    if objc_bool_to_rust(ok) {
        Ok(val)
    } else {
        Err(unsafe { nserror_to_string(err) })
    }
}

unsafe fn nsnumber_bool(obj: *mut c_void) -> bool {
    if obj.is_null() {
        return false;
    }
    let sel_bool = unsafe { sel_registerName(c"boolValue".as_ptr()) };
    let send_bool: unsafe extern "C" fn(*mut c_void, *mut c_void) -> ObjCBool =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    objc_bool_to_rust(unsafe { send_bool(obj, sel_bool) })
}

unsafe fn nsnumber_u64(obj: *mut c_void) -> Option<u64> {
    if obj.is_null() {
        return None;
    }
    let sel_u64 = unsafe { sel_registerName(c"unsignedLongLongValue".as_ptr()) };
    let send_u64: unsafe extern "C" fn(*mut c_void, *mut c_void) -> u64 =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    Some(unsafe { send_u64(obj, sel_u64) })
}

unsafe fn nserror_to_string(err: *mut c_void) -> String {
    if err.is_null() {
        return "unknown Foundation error".to_string();
    }
    let sel_desc = unsafe { sel_registerName(c"localizedDescription".as_ptr()) };
    let sel_utf8 = unsafe { sel_registerName(c"UTF8String".as_ptr()) };
    let send_obj: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    let send_cstr: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *const c_char =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    let ns_str = unsafe { send_obj(err, sel_desc) };
    if ns_str.is_null() {
        return "Foundation error (no description)".to_string();
    }
    let cptr = unsafe { send_cstr(ns_str, sel_utf8) };
    if cptr.is_null() {
        return "Foundation error (null UTF8)".to_string();
    }
    unsafe { CStr::from_ptr(cptr).to_string_lossy().into_owned() }
}

pub fn probe_ubiquitous_item(path: &Path) -> Result<UbiquitousProbe, ArchiveError> {
    let meta = fs::symlink_metadata(path)?;
    let is_dir = meta.file_type().is_dir();
    let is_dataless = (meta.st_flags() & SF_DATALESS) != 0 || (!is_dir && meta.blocks() == 0);

    let _pool = AutoreleasePool::new();
    let url = make_file_url(path, is_dir)?;

    // SAFETY: `url` is a live autoreleased NSURL; keys are Foundation extern statics.
    unsafe {
        let is_ubiq = get_resource_value(url, NSURLIsUbiquitousItemKey)
            .map(|v| nsnumber_bool(v))
            .unwrap_or(false);
        let is_uploaded = get_resource_value(url, NSURLUbiquitousItemIsUploadedKey)
            .map(|v| nsnumber_bool(v))
            .unwrap_or(false);
        let is_uploading = get_resource_value(url, NSURLUbiquitousItemIsUploadingKey)
            .map(|v| nsnumber_bool(v))
            .unwrap_or(false);
        let uploading_error = match get_resource_value(url, NSURLUbiquitousItemUploadingErrorKey) {
            Ok(v) if !v.is_null() => Some(nserror_to_string(v)),
            _ => None,
        };
        let allocated_bytes = get_resource_value(url, NSURLFileAllocatedSizeKey)
            .ok()
            .and_then(|v| nsnumber_u64(v));

        Ok(UbiquitousProbe {
            is_ubiquitous: is_ubiq,
            is_uploaded,
            is_uploading,
            uploading_error,
            allocated_bytes,
            is_dataless,
        })
    }
}

pub fn evict_ubiquitous_item(path: &Path) -> Result<bool, ArchiveError> {
    let _pool = AutoreleasePool::new();
    let url = make_file_url(path, false)?;
    // SAFETY: Invokes `[[NSFileManager defaultManager] evictUbiquitousItemAtURL:url error:&err]`.
    let ok = unsafe {
        let fm_cls = objc_getClass(c"NSFileManager".as_ptr());
        if fm_cls.is_null() {
            return Err(ArchiveError::RuntimeIo(
                "Foundation NSFileManager class unavailable".to_string(),
            ));
        }
        let sel_default = sel_registerName(c"defaultManager".as_ptr());
        let sel_evict = sel_registerName(c"evictUbiquitousItemAtURL:error:".as_ptr());
        let send_obj: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const ());
        let send_evict: unsafe extern "C" fn(
            *mut c_void,
            *mut c_void,
            *mut c_void,
            *mut *mut c_void,
        ) -> ObjCBool = std::mem::transmute(objc_msgSend as *const ());
        let fm = send_obj(fm_cls, sel_default);
        if fm.is_null() {
            return Err(ArchiveError::RuntimeIo(
                "NSFileManager.defaultManager returned null".to_string(),
            ));
        }
        let mut err: *mut c_void = std::ptr::null_mut();
        let res = send_evict(fm, sel_evict, url, &mut err);
        if !objc_bool_to_rust(res) {
            return Err(ArchiveError::RuntimeIo(format!(
                "evictUbiquitousItemAtURL failed: {}",
                nserror_to_string(err)
            )));
        }
        true
    };
    if !ok {
        return Ok(false);
    }
    let meta = fs::symlink_metadata(path)?;
    Ok((meta.st_flags() & SF_DATALESS) != 0 || meta.blocks() == 0)
}
