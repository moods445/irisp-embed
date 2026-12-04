//! Node.js binding (napi-rs).
//!
//! `run()` is an async task on the libuv pool; events are marshalled back to the
//! JS thread with a ThreadsafeFunction. Tool and approval callbacks are invoked
//! in blocking mode from the worker thread, so their JS implementations run
//! while the worker waits.

use napi::bindgen_prelude::*;
use napi::threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode};
use napi::{Env, ScopedTask, Status};
use napi_derive::napi;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

type CallTsfn = ThreadsafeFunction<String, String, String, Status, false, false, 0>;

fn napi_error(error: irisp_embed_core::AgentError) -> Error {
    Error::from_reason(error.to_json().to_string())
}

#[napi]
pub fn version() -> String {
    irisp_embed_core::VERSION.to_string()
}

#[napi]
pub struct Agent {
    inner: irisp_embed_core::Agent,
}

#[napi]
impl Agent {
    #[napi(constructor)]
    pub fn new(config_json: String) -> Result<Self> {
        let inner = irisp_embed_core::Agent::new(&config_json).map_err(napi_error)?;
        Ok(Self { inner })
    }

    /// spec_json: `{"name","description","parameters"}`
    #[napi]
    pub fn register_tool(
        &self,
        env: Env,
        spec_json: String,
        handler: Function<'_, (), String>,
    ) -> Result<()> {
        let mut tsfn: CallTsfn = handler
            .build_threadsafe_function::<String>()
            .build_callback(|ctx| Ok(ctx.value))?;
        // An unref'd TSFN does not keep the process alive on its own; without
        // this a script that registered tools never exits.
        #[allow(deprecated)]
        tsfn.unref(&env)?;

        let callback = move |args: Value| -> std::result::Result<Value, String> {
            let value = call_js_blocking(&tsfn, args.to_string())?;
            Ok(serde_json::from_str(&value).unwrap_or(Value::String(value)))
        };

        self.inner
            .register_tool(&spec_json, callback)
            .map_err(napi_error)
    }

    /// Approval handler returns "allow" or "deny:<reason>".
    #[napi]
    pub fn set_approval(&self, env: Env, handler: Option<Function<'_, (), String>>) -> Result<()> {
        match handler {
            None => {
                self.inner.set_approval(None);
                Ok(())
            }
            Some(handler) => {
                let mut tsfn: CallTsfn = handler
                    .build_threadsafe_function::<String>()
                    .build_callback(|ctx| Ok(ctx.value))?;
                #[allow(deprecated)]
                tsfn.unref(&env)?;
                let callback = move |request: &irisp_embed_core::ApprovalRequest| {
                    let payload = serde_json::to_string(request).unwrap_or_else(|_| "{}".into());
                    match call_js_blocking(&tsfn, payload) {
                        Ok(answer) if answer.trim() == "allow" => {
                            irisp_embed_core::ApprovalDecision::Allow
                        }
                        Ok(answer) => irisp_embed_core::ApprovalDecision::Deny(
                            answer
                                .trim()
                                .strip_prefix("deny:")
                                .unwrap_or("宿主拒绝")
                                .to_string(),
                        ),
                        Err(error) => irisp_embed_core::ApprovalDecision::Deny(error),
                    }
                };
                self.inner.set_approval(Some(Arc::new(callback)));
                Ok(())
            }
        }
    }

    #[napi(ts_return_type = "Promise<string>")]
    pub fn run(
        &self,
        env: Env,
        prompt: String,
        on_event: Option<Function<'_, (), String>>,
    ) -> Result<AsyncTask<RunTask>> {
        let events = match on_event {
            Some(handler) => {
                let mut tsfn: CallTsfn = handler
                    .build_threadsafe_function::<String>()
                    .build_callback(|ctx| Ok(ctx.value))?;
                #[allow(deprecated)]
                tsfn.unref(&env)?;
                Some(Arc::new(tsfn))
            }
            None => None,
        };
        Ok(AsyncTask::new(RunTask {
            agent: self.inner.clone(),
            prompt,
            events,
        }))
    }

    #[napi]
    pub fn cancel(&self) {
        self.inner.cancel();
    }

    #[napi]
    pub fn reset(&self) {
        self.inner.reset();
    }

    #[napi]
    pub fn tool_names(&self) -> Vec<String> {
        self.inner.tool_names()
    }

    #[napi]
    pub fn history_json(&self) -> String {
        self.inner.history_json().to_string()
    }
}

/// Blocking bridge: ask the JS thread to run the callback and hand back its
/// string result. Safe to call from the libuv worker running the agent.
fn call_js_blocking(tsfn: &CallTsfn, payload: String) -> std::result::Result<String, String> {
    let (sender, receiver) = std::sync::mpsc::channel();
    let status = tsfn.call_with_return_value(
        payload,
        ThreadsafeFunctionCallMode::Blocking,
        move |result, _env| {
            let _ = sender.send(result.map_err(|error| error.to_string()));
            Ok(())
        },
    );
    if status != Status::Ok {
        return Err(format!("JS callback unavailable: {status:?}"));
    }
    match receiver.recv_timeout(Duration::from_secs(300)) {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(error),
        Err(_) => Err("JS callback timed out".to_string()),
    }
}

pub struct RunTask {
    agent: irisp_embed_core::Agent,
    prompt: String,
    events: Option<Arc<CallTsfn>>,
}

impl<'task> ScopedTask<'task> for RunTask {
    type Output = String;
    type JsValue = String;

    fn compute(&mut self) -> Result<String> {
        let sink: irisp_embed_core::Sink = match self.events.clone() {
            Some(tsfn) => Box::new(move |event: &irisp_embed_core::Event<'_>| {
                let _ = tsfn.call(
                    event.to_json_string(),
                    ThreadsafeFunctionCallMode::NonBlocking,
                );
            }),
            None => irisp_embed_core::silent_sink(),
        };
        let result = self.agent.run(&self.prompt, sink);
        if let Some(tsfn) = &self.events {
            // Events are queued asynchronously; wait for a sentinel call so the
            // queue is drained before the JS promise settles. Otherwise
            // `await run()` can observe a partial event list (or miss the final
            // `error` on a failed run).
            let _ = call_js_blocking(tsfn, String::new());
        }
        let outcome = result.map_err(|error| Error::from_reason(error.to_json().to_string()))?;
        Ok(outcome.to_json().to_string())
    }

    fn resolve(&mut self, _env: &'task Env, output: String) -> Result<String> {
        Ok(output)
    }
}
