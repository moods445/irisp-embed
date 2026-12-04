//! Stable C ABI for the embeddable agent.
//!
//! These functions are intentionally safe `extern "C"` entry points (C callers
//! have no notion of `unsafe`); every raw pointer is null-checked inside.
//!
//! Design rules:
//! * every entry point is wrapped in `catch_unwind`; panics never cross the FFI
//! * `char*` results are Rust-allocated and released with `irisp_string_free`
//! * `event_json` passed to a callback is only valid for the duration of the call
//! * handles are opaque ids, so double `free` is a no-op instead of UB

#![allow(clippy::not_unsafe_ptr_arg_deref)]

mod strings;

use irisp_embed_core::{
    Agent, AgentError, ApprovalDecision, ApprovalRequest, ErrorCode, Event, RunOutcome,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::ffi::{c_char, c_void};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use strings::{read_str, take_string, write_out};

pub type IrEventCb =
    Option<unsafe extern "C" fn(user_data: *mut c_void, event_json: *const c_char)>;
pub type IrToolFn = Option<
    unsafe extern "C" fn(
        user_data: *mut c_void,
        args_json: *const c_char,
        out_result_json: *mut *mut c_char,
        out_error_json: *mut *mut c_char,
    ) -> i32,
>;
pub type IrApprovalFn = Option<
    unsafe extern "C" fn(
        user_data: *mut c_void,
        request_json: *const c_char,
        out_reason_json: *mut *mut c_char,
    ) -> i32,
>;

static NEXT_HANDLE: AtomicU64 = AtomicU64::new(1);

fn registry() -> &'static Mutex<HashMap<u64, Agent>> {
    static REGISTRY: OnceLock<Mutex<HashMap<u64, Agent>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lookup(handle: *mut c_void) -> Result<Agent, AgentError> {
    if handle.is_null() {
        return Err(AgentError::config("agent handle is null"));
    }
    let id = handle as usize as u64;
    registry()
        .lock()
        .map_err(|_| AgentError::internal("handle registry poisoned"))?
        .get(&id)
        .cloned()
        .ok_or_else(|| AgentError::config("agent handle is not valid (already freed?)"))
}

fn fail(out_error_json: *mut *mut c_char, error: &AgentError) {
    unsafe { write_out(out_error_json, error.to_json().to_string()) };
}

fn succeed(out_error_json: *mut *mut c_char) {
    if !out_error_json.is_null() {
        unsafe { *out_error_json = std::ptr::null_mut() };
    }
}

fn guard<F>(out_error_json: *mut *mut c_char, f: F) -> i32
where
    F: FnOnce() -> Result<(), AgentError>,
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => 0,
        Ok(Err(error)) => {
            fail(out_error_json, &error);
            -1
        }
        Err(_) => {
            fail(
                out_error_json,
                &AgentError::internal("panic caught at the C ABI boundary"),
            );
            -1
        }
    }
}

// ---------------------------------------------------------------- tool callback

struct HostToolCallback {
    func:
        unsafe extern "C" fn(*mut c_void, *const c_char, *mut *mut c_char, *mut *mut c_char) -> i32,
    user_data: usize,
}

unsafe impl Send for HostToolCallback {}
unsafe impl Sync for HostToolCallback {}

impl HostToolCallback {
    fn call(&self, args: Value) -> std::result::Result<Value, String> {
        let args_json = args.to_string();
        let Ok(c_args) = std::ffi::CString::new(args_json) else {
            return Err("arguments contain NUL".into());
        };
        let mut out_result: *mut c_char = std::ptr::null_mut();
        let mut out_error: *mut c_char = std::ptr::null_mut();
        let code = unsafe {
            (self.func)(
                self.user_data as *mut c_void,
                c_args.as_ptr(),
                &mut out_result,
                &mut out_error,
            )
        };
        let result = unsafe { take_string(out_result) };
        let error = unsafe { take_string(out_error) };
        if code == 0 {
            Ok(match result {
                Some(text) => serde_json::from_str(&text).unwrap_or(Value::String(text)),
                None => Value::Null,
            })
        } else {
            Err(error.unwrap_or_else(|| format!("host tool returned code {code}")))
        }
    }
}

struct ApprovalCallback {
    func: unsafe extern "C" fn(*mut c_void, *const c_char, *mut *mut c_char) -> i32,
    user_data: usize,
}

unsafe impl Send for ApprovalCallback {}
unsafe impl Sync for ApprovalCallback {}

impl ApprovalCallback {
    fn decide(&self, request: &ApprovalRequest) -> ApprovalDecision {
        let payload = serde_json::to_string(request).unwrap_or_else(|_| "{}".into());
        let Ok(c_payload) = std::ffi::CString::new(payload) else {
            return ApprovalDecision::Deny("request contains NUL".into());
        };
        let mut out_reason: *mut c_char = std::ptr::null_mut();
        let code = unsafe {
            (self.func)(
                self.user_data as *mut c_void,
                c_payload.as_ptr(),
                &mut out_reason,
            )
        };
        let reason = unsafe { take_string(out_reason) };
        if code > 0 {
            ApprovalDecision::Allow
        } else {
            ApprovalDecision::Deny(reason.unwrap_or_else(|| "宿主拒绝".to_string()))
        }
    }
}

struct EventCallback {
    func: unsafe extern "C" fn(*mut c_void, *const c_char),
    user_data: usize,
}

unsafe impl Send for EventCallback {}

impl EventCallback {
    fn emit(&self, event: &Event<'_>) {
        let json = event.to_json_string();
        let Ok(c_json) = std::ffi::CString::new(json) else {
            return;
        };
        unsafe { (self.func)(self.user_data as *mut c_void, c_json.as_ptr()) };
    }
}

// ------------------------------------------------------------------- extern API

/// Create an agent from a JSON config. Returns NULL on failure.
#[no_mangle]
pub extern "C" fn irisp_agent_new(
    config_json: *const c_char,
    out_error_json: *mut *mut c_char,
) -> *mut c_void {
    let result = catch_unwind(AssertUnwindSafe(|| {
        let config = unsafe { read_str(config_json) }
            .ok_or_else(|| AgentError::config("config_json is null or not valid UTF-8"))?;
        let agent = Agent::new(config)?;
        let id = NEXT_HANDLE.fetch_add(1, Ordering::SeqCst);
        registry()
            .lock()
            .map_err(|_| AgentError::internal("handle registry poisoned"))?
            .insert(id, agent);
        Ok::<u64, AgentError>(id)
    }));

    match result {
        Ok(Ok(id)) => {
            succeed(out_error_json);
            id as usize as *mut c_void
        }
        Ok(Err(error)) => {
            fail(out_error_json, &error);
            std::ptr::null_mut()
        }
        Err(_) => {
            fail(
                out_error_json,
                &AgentError::internal("panic caught in irisp_agent_new"),
            );
            std::ptr::null_mut()
        }
    }
}

/// Register a host tool. `spec_json` is `{"name","description","parameters"}`.
#[no_mangle]
pub extern "C" fn irisp_agent_register_tool(
    handle: *mut c_void,
    spec_json: *const c_char,
    func: IrToolFn,
    user_data: *mut c_void,
    out_error_json: *mut *mut c_char,
) -> i32 {
    guard(out_error_json, || {
        let agent = lookup(handle)?;
        let spec = unsafe { read_str(spec_json) }
            .ok_or_else(|| AgentError::config("spec_json is null or not valid UTF-8"))?;
        let func = func.ok_or_else(|| AgentError::config("tool callback is null"))?;
        let callback = HostToolCallback {
            func,
            user_data: user_data as usize,
        };
        agent.register_tool(spec, move |args| callback.call(args))
    })
}

/// Register the approval callback used by builtin write/shell tools.
#[no_mangle]
pub extern "C" fn irisp_agent_set_approval(
    handle: *mut c_void,
    func: IrApprovalFn,
    user_data: *mut c_void,
    out_error_json: *mut *mut c_char,
) -> i32 {
    guard(out_error_json, || {
        let agent = lookup(handle)?;
        match func {
            Some(func) => {
                let callback = Arc::new(ApprovalCallback {
                    func,
                    user_data: user_data as usize,
                });
                agent.set_approval(Some(Arc::new(move |request| callback.decide(request))));
            }
            None => agent.set_approval(None),
        }
        Ok(())
    })
}

/// Run one prompt to completion. Blocking; call from a worker thread.
#[no_mangle]
pub extern "C" fn irisp_agent_run(
    handle: *mut c_void,
    prompt: *const c_char,
    event_cb: IrEventCb,
    user_data: *mut c_void,
    out_result_json: *mut *mut c_char,
    out_error_json: *mut *mut c_char,
) -> i32 {
    // Every non-null output slot gets a deterministic value on both paths:
    // NULL here, overwritten by `fail`/`succeed` as needed.
    unsafe {
        if !out_result_json.is_null() {
            *out_result_json = std::ptr::null_mut();
        }
    }
    guard(out_error_json, || {
        let agent = lookup(handle)?;
        let prompt = unsafe { read_str(prompt) }
            .ok_or_else(|| AgentError::config("prompt is null or not valid UTF-8"))?;
        let sink: irisp_embed_core::Sink = match event_cb {
            Some(func) => {
                let callback = EventCallback {
                    func,
                    user_data: user_data as usize,
                };
                Box::new(move |event: &Event<'_>| callback.emit(event))
            }
            None => irisp_embed_core::silent_sink(),
        };
        let outcome = agent.run(prompt, sink)?;
        if !out_result_json.is_null() {
            unsafe { write_out(out_result_json, outcome.to_json().to_string()) };
        }
        Ok(())
    })
}

#[no_mangle]
pub extern "C" fn irisp_agent_cancel(handle: *mut c_void) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Ok(agent) = lookup(handle) {
            agent.cancel();
        }
    }));
}

#[no_mangle]
pub extern "C" fn irisp_agent_reset(handle: *mut c_void) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Ok(agent) = lookup(handle) {
            agent.reset();
        }
    }));
}

/// JSON array of registered tool names, or NULL when the handle is invalid.
#[no_mangle]
pub extern "C" fn irisp_agent_tool_names(handle: *mut c_void) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| {
        lookup(handle).map(|agent| agent.tool_names())
    })) {
        Ok(Ok(names)) => strings::to_c_string(&serde_json::json!(names).to_string()),
        _ => std::ptr::null_mut(),
    }
}

/// JSON array of the current session messages, or NULL when the handle is invalid.
#[no_mangle]
pub extern "C" fn irisp_agent_history(handle: *mut c_void) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| {
        lookup(handle).map(|agent| agent.history_json())
    })) {
        Ok(Ok(history)) => strings::to_c_string(&history.to_string()),
        _ => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "C" fn irisp_agent_free(handle: *mut c_void) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if handle.is_null() {
            return;
        }
        let id = handle as usize as u64;
        if let Ok(mut registry) = registry().lock() {
            registry.remove(&id);
        }
    }));
}

/// Allocate a string owned by this library (used by host tool callbacks for
/// `out_result_json` / `out_error_json` / `out_reason_json`).
#[no_mangle]
pub extern "C" fn irisp_string_new(text: *const c_char) -> *mut c_char {
    let owned = catch_unwind(AssertUnwindSafe(|| unsafe { read_str(text) }))
        .ok()
        .flatten()
        .map(strings::to_c_string)
        .unwrap_or(std::ptr::null_mut());
    owned
}

/// Release a string returned by this library.
#[no_mangle]
pub extern "C" fn irisp_string_free(text: *mut c_char) {
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        if !text.is_null() {
            drop(std::ffi::CString::from_raw(text));
        }
    }));
}

#[no_mangle]
pub extern "C" fn irisp_version() -> *mut c_char {
    strings::to_c_string(env!("CARGO_PKG_VERSION"))
}

// ------------------------------------------------------------------- internals

#[allow(dead_code)]
fn error_json(code: ErrorCode, message: &str) -> Value {
    json!({"code": code, "message": message})
}

#[allow(dead_code)]
fn outcome_text(outcome: &RunOutcome) -> &str {
    &outcome.text
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;

    fn config_json(port: u16) -> CString {
        CString::new(
            json!({
                "base_url": format!("http://127.0.0.1:{port}/v1"),
                "model": "m",
                "tools": {"builtin": false},
                "timeout_ms": 5000
            })
            .to_string(),
        )
        .unwrap()
    }

    #[test]
    fn rejects_null_and_invalid_config() {
        let mut error: *mut c_char = std::ptr::null_mut();
        let handle = irisp_agent_new(std::ptr::null(), &mut error);
        assert!(handle.is_null());
        let message = unsafe { take_string(error) }.unwrap();
        assert!(message.contains("invalid_config") || message.contains("null"));
    }

    #[test]
    fn frees_handles_idempotently() {
        let config = config_json(9);
        let mut error: *mut c_char = std::ptr::null_mut();
        let handle = irisp_agent_new(config.as_ptr(), &mut error);
        assert!(!handle.is_null(), "{:?}", unsafe { take_string(error) });
        irisp_agent_free(handle);
        irisp_agent_free(handle);
        // a freed handle is rejected instead of dereferencing dangling memory
        let prompt = CString::new("hi").unwrap();
        let code = irisp_agent_run(
            handle,
            prompt.as_ptr(),
            None,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut error,
        );
        assert_eq!(code, -1);
        assert!(unsafe { take_string(error) }.unwrap().contains("not valid"));
    }

    #[test]
    fn run_error_initializes_result_out() {
        let config = config_json(9);
        let mut error: *mut c_char = std::ptr::null_mut();
        let handle = irisp_agent_new(config.as_ptr(), &mut error);
        assert!(!handle.is_null());
        irisp_agent_free(handle);

        let prompt = CString::new("hi").unwrap();
        let mut result = 0xDEAD_BEEFusize as *mut c_char;
        let code = irisp_agent_run(
            handle,
            prompt.as_ptr(),
            None,
            std::ptr::null_mut(),
            &mut result,
            &mut error,
        );
        assert_eq!(code, -1);
        assert!(
            result.is_null(),
            "failed runs must not leave result untouched"
        );
    }

    #[test]
    fn queries_return_null_for_invalid_handles() {
        let config = config_json(9);
        let mut error: *mut c_char = std::ptr::null_mut();
        let handle = irisp_agent_new(config.as_ptr(), &mut error);
        assert!(!handle.is_null());
        irisp_agent_free(handle);

        assert!(irisp_agent_tool_names(handle).is_null());
        assert!(irisp_agent_history(handle).is_null());
    }

    #[test]
    fn version_is_exported() {
        let version = irisp_version();
        assert!(!version.is_null());
        let text = unsafe { take_string(version) }.unwrap();
        assert_eq!(text, env!("CARGO_PKG_VERSION"));
    }
}
