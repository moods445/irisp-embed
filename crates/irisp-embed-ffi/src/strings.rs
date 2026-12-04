//! C string ownership helpers. Every `char*` handed to the host is allocated by
//! Rust and must be released with `irisp_string_free`.

use std::ffi::{c_char, CStr, CString};

pub fn to_c_string(value: &str) -> *mut c_char {
    match CString::new(value) {
        Ok(text) => text.into_raw(),
        Err(_) => {
            CString::new(value.replace('\0', " ")).map_or(std::ptr::null_mut(), CString::into_raw)
        }
    }
}

/// Swallow a `char*` previously produced by [`to_c_string`].
///
/// # Safety
/// `ptr` must be null or a pointer returned by this crate.
pub unsafe fn take_string(ptr: *mut c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let owned = CString::from_raw(ptr);
    Some(owned.to_string_lossy().into_owned())
}

/// # Safety
/// `ptr` must be null or a valid NUL-terminated string.
pub unsafe fn read_str<'a>(ptr: *const c_char) -> Option<&'a str> {
    if ptr.is_null() {
        return None;
    }
    CStr::from_ptr(ptr).to_str().ok()
}

/// # Safety
/// `out` must be null or point to writable storage for one pointer.
pub unsafe fn write_out(out: *mut *mut c_char, value: String) {
    if out.is_null() {
        return;
    }
    *out = to_c_string(&value);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_through_c_string() {
        let ptr = to_c_string("你好");
        assert!(!ptr.is_null());
        let text = unsafe { take_string(ptr) };
        assert_eq!(text.as_deref(), Some("你好"));
        assert!(unsafe { take_string(std::ptr::null_mut()) }.is_none());
    }

    #[test]
    fn replaces_interior_nul() {
        let ptr = to_c_string("a\0b");
        let text = unsafe { take_string(ptr) }.unwrap();
        assert!(text.starts_with('a'));
    }
}
