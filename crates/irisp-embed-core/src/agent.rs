//! The bounded agent loop and the public `Agent` handle.

use serde_json::Value;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use crate::config::AgentConfig;
use crate::events::{now_ms, Event, EventKind};
use crate::mcp::McpManager;
use crate::protocol::{AgentError, ErrorCode, Message, Result, RunOutcome, ToolCall, Usage};
use crate::provider::{
    cancel_token, is_cancelled, CancelToken, ChatRequest, Delta, OpenAiProvider, Provider,
};
use crate::session::Session;
use crate::tools::{self, ApprovalFn, ToolRegistry, ToolSource};

static RUN_COUNTER: AtomicU64 = AtomicU64::new(1);

pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("irisp-embed")
            .build()
            .expect("failed to create tokio runtime")
    })
}

pub type Sink = Box<dyn for<'a> FnMut(&Event<'a>) + Send>;

struct AgentInner {
    config: AgentConfig,
    provider: Arc<dyn Provider>,
    registry: Mutex<ToolRegistry>,
    session: Mutex<Session>,
    running: AtomicBool,
    cancel: CancelToken,
    warnings: Vec<AgentError>,
    warnings_emitted: AtomicBool,
}

/// Cheap-clonable handle to one agent instance (its own session and tools).
#[derive(Clone)]
pub struct Agent {
    inner: Arc<AgentInner>,
}

impl Agent {
    pub fn new(config_json: &str) -> Result<Self> {
        let config = AgentConfig::from_json(config_json)?;
        Self::from_config(config)
    }

    pub fn new_from_value(value: Value) -> Result<Self> {
        let config = AgentConfig::from_value(value)?;
        Self::from_config(config)
    }

    pub fn from_config(config: AgentConfig) -> Result<Self> {
        let provider = Arc::new(OpenAiProvider::new(
            &config.base_url,
            &config.api_key,
            config.timeout(),
        )?) as Arc<dyn Provider>;
        Self::build(config, provider)
    }

    /// Test hook: swap in a fake provider.
    pub fn with_provider(config: AgentConfig, provider: Arc<dyn Provider>) -> Result<Self> {
        Self::build(config, provider)
    }

    fn build(config: AgentConfig, provider: Arc<dyn Provider>) -> Result<Self> {
        let cancel = cancel_token();
        let mut registry = ToolRegistry::new(config.max_result_chars());
        tools::register_builtin_tools(&mut registry, &config, cancel.clone())?;

        let servers = config.merged_servers();
        let mut mcp = block_on_owned(async move { McpManager::connect(&servers).await })?;
        mcp.register_into(&mut registry)?;

        Ok(Self {
            inner: Arc::new(AgentInner {
                config,
                provider,
                registry: Mutex::new(registry),
                session: Mutex::new(Session::new()),
                running: AtomicBool::new(false),
                cancel,
                warnings: mcp.warnings,
                warnings_emitted: AtomicBool::new(false),
            }),
        })
    }

    pub fn config(&self) -> &AgentConfig {
        &self.inner.config
    }

    pub fn tool_names(&self) -> Vec<String> {
        lock(&self.inner.registry).names()
    }

    /// Register a tool implemented by the host.
    pub fn register_tool<F>(&self, spec_json: &str, handler: F) -> Result<()>
    where
        F: Fn(Value) -> std::result::Result<Value, String> + Send + Sync + 'static,
    {
        let spec: crate::tools::ToolSpec = serde_json::from_str(spec_json).map_err(|e| {
            AgentError::new(
                ErrorCode::InvalidToolSpec,
                format!("invalid tool spec: {e}"),
            )
        })?;
        let mut registry = lock(&self.inner.registry);
        registry.register_host(spec, handler)
    }

    pub fn set_approval(&self, approval: Option<Arc<ApprovalFn>>) {
        lock(&self.inner.registry).set_approval(approval);
    }

    pub fn reset(&self) {
        lock(&self.inner.session).reset();
    }

    pub fn cancel(&self) {
        self.inner.cancel.store(true, Ordering::SeqCst);
    }

    pub fn history_json(&self) -> Value {
        let session = lock(&self.inner.session);
        serde_json::to_value(session.messages()).unwrap_or(Value::Null)
    }

    /// Blocking run. Events are pushed to `sink` synchronously on this call.
    pub fn run(&self, prompt: &str, sink: Sink) -> Result<RunOutcome> {
        let inner = self.inner.clone();
        let prompt = prompt.to_string();
        if tokio::runtime::Handle::try_current().is_ok() {
            let joined = std::thread::Builder::new()
                .name("irisp-embed-run".into())
                .spawn(move || runtime().block_on(run_impl(inner, prompt, sink)))
                .map_err(|e| AgentError::internal(format!("failed to spawn run thread: {e}")))?;
            joined
                .join()
                .map_err(|_| AgentError::internal("run thread panicked"))?
        } else {
            runtime().block_on(run_impl(inner, prompt, sink))
        }
    }
}

/// Host callbacks (event sinks, tool handlers) run on the run thread, which is
/// inside the tokio runtime; a `blocking_lock` on a tokio mutex would panic
/// there. A plain std mutex is safe because no guard is held across `.await`.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn block_on_owned<F, T>(future: F) -> Result<T>
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        let joined = std::thread::Builder::new()
            .name("irisp-embed-init".into())
            .spawn(move || runtime().block_on(future))
            .map_err(|e| AgentError::internal(format!("failed to spawn init thread: {e}")))?;
        joined
            .join()
            .map_err(|_| AgentError::internal("init thread panicked"))
    } else {
        Ok(runtime().block_on(future))
    }
}

struct RunningGuard<'a>(&'a AtomicBool);

impl Drop for RunningGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

async fn run_impl(inner: Arc<AgentInner>, prompt: String, mut sink: Sink) -> Result<RunOutcome> {
    if inner.running.swap(true, Ordering::SeqCst) {
        return Err(AgentError::new(
            ErrorCode::Busy,
            "该 agent 实例已有正在运行的请求",
        ));
    }
    let _guard = RunningGuard(&inner.running);
    inner.cancel.store(false, Ordering::SeqCst);

    let run_id = format!(
        "run_{}_{}",
        RUN_COUNTER.fetch_add(1, Ordering::SeqCst),
        now_ms()
    );
    let mut seq: u64 = 0;
    let started = Instant::now();
    let config = &inner.config;
    let timeout = config.timeout();
    let max_turns = config.max_turns();

    macro_rules! emit {
        ($kind:expr) => {{
            seq += 1;
            let kind = $kind;
            let event = Event {
                run_id: &run_id,
                seq,
                ts_ms: now_ms(),
                kind: &kind,
            };
            sink(&event);
        }};
    }

    if !inner.warnings_emitted.swap(true, Ordering::SeqCst) {
        for warning in &inner.warnings {
            emit!(EventKind::Error {
                code: warning.code,
                message: warning.message.clone(),
                retryable: false,
            });
        }
    }

    let mut history: Vec<Message> = {
        let session = lock(&inner.session);
        session.messages().to_vec()
    };
    if history.is_empty() {
        if let Some(system) = &config.system_prompt {
            if !system.trim().is_empty() {
                history.push(Message::System {
                    content: system.clone(),
                });
            }
        }
    }
    history.push(Message::User {
        content: prompt.clone(),
    });

    let specs = lock(&inner.registry).specs();
    let mut total_usage = Usage::default();
    let mut final_text = String::new();
    let mut total_reasoning = String::new();
    let mut tool_call_count = 0u32;
    let mut turns_used = 0u32;
    let mut completed = false;
    let mut outcome_cancelled = false;

    for turn in 1..=max_turns {
        turns_used = turn;
        if started.elapsed() > timeout {
            let error = AgentError::new(ErrorCode::Timeout, "整轮请求超时");
            emit!(EventKind::Error {
                code: error.code,
                message: error.message.clone(),
                retryable: error.retryable,
            });
            lock(&inner.session).replace(history);
            return Err(error);
        }
        if is_cancelled(&inner.cancel) {
            outcome_cancelled = true;
            break;
        }

        let request = ChatRequest {
            model: config.model.clone(),
            messages: history.clone(),
            tools: specs.clone(),
            temperature: config.temperature,
            max_tokens: config.max_tokens,
            send_stream_options: config.send_stream_options(),
        };

        let turn_started = Instant::now();
        let mut text = String::new();
        let mut reasoning = String::new();
        let mut calls: Vec<ToolCall> = Vec::new();
        let mut turn_usage = Usage::default();
        let mut finish_reason: Option<String> = None;

        let remaining = timeout.saturating_sub(started.elapsed());
        let mut on_delta = |delta: Delta| match delta {
            Delta::Text(chunk) => {
                text.push_str(&chunk);
                emit!(EventKind::TextDelta { text: chunk });
            }
            Delta::Reasoning(chunk) => {
                reasoning.push_str(&chunk);
                emit!(EventKind::ReasoningDelta { text: chunk });
            }
            Delta::ToolCall(call) => calls.push(call),
            Delta::Usage(usage) => turn_usage.merge(&usage),
            Delta::Finish(reason) => finish_reason = reason,
        };
        let provider_call = inner
            .provider
            .chat(request, inner.cancel.clone(), &mut on_delta);
        let provider_result = match tokio::time::timeout(remaining, provider_call).await {
            Err(_) => Err(AgentError::new(ErrorCode::Timeout, "整轮请求超时")),
            Ok(result) => result,
        };

        match provider_result {
            Ok(()) => {}
            Err(error) if error.code == ErrorCode::Cancelled => {
                outcome_cancelled = true;
                total_usage.merge(&turn_usage);
                total_reasoning.push_str(&reasoning);
                final_text.push_str(&text);
                // Keep the partial assistant turn so the session never ends on
                // a dangling user message (which would produce back-to-back
                // user turns on the next run).
                if !text.is_empty() || !reasoning.is_empty() {
                    history.push(Message::Assistant {
                        content: (!text.is_empty()).then(|| text.clone()),
                        tool_calls: Vec::new(),
                        reasoning: (!reasoning.is_empty()).then(|| reasoning.clone()),
                    });
                }
                break;
            }
            Err(error) => {
                emit!(EventKind::Error {
                    code: error.code,
                    message: error.message.clone(),
                    retryable: error.retryable,
                });
                history.push(Message::Assistant {
                    content: (!text.is_empty()).then(|| text.clone()),
                    tool_calls: Vec::new(),
                    reasoning: (!reasoning.is_empty()).then(|| reasoning.clone()),
                });
                lock(&inner.session).replace(history);
                return Err(error);
            }
        }

        total_usage.merge(&turn_usage);
        total_reasoning.push_str(&reasoning);
        history.push(Message::Assistant {
            content: (!text.is_empty()).then(|| text.clone()),
            tool_calls: calls.clone(),
            reasoning: (!reasoning.is_empty()).then(|| reasoning.clone()),
        });
        emit!(EventKind::TurnEnd {
            turn,
            finish_reason: finish_reason.clone(),
            usage: turn_usage,
            duration_ms: turn_started.elapsed().as_millis() as u64,
        });

        if calls.is_empty() {
            final_text.push_str(&text);
            completed = true;
            break;
        }
        final_text.push_str(&text);

        for call in calls {
            tool_call_count += 1;
            let parsed: std::result::Result<Value, String> = serde_json::from_str(&call.arguments)
                .map_err(|e| format!("arguments 不是合法 JSON：{e}"));
            let args_for_event = parsed
                .clone()
                .unwrap_or_else(|_| serde_json::json!({"__raw": call.arguments}));

            let (prepared, approval, max_chars, source) = {
                let registry = lock(&inner.registry);
                let approval = registry.approval();
                let max_chars = registry.max_chars();
                let source = registry.source_of(&call.name).unwrap_or(ToolSource::Host);
                let prepared = match &parsed {
                    Ok(args) => registry.prepare(&call.name, args),
                    Err(message) => crate::tools::Prepared::Failed(
                        crate::tools::ToolOutcome::error(format!("{message}（{}）", call.name)),
                        source,
                    ),
                };
                (prepared, approval, max_chars, source)
            };

            emit!(EventKind::ToolCallStart {
                call_id: call.id.clone(),
                name: call.name.clone(),
                arguments: args_for_event,
                source: source.as_str().to_string(),
            });

            let tool_started = Instant::now();
            // The documented timeout covers the whole run, including tool
            // execution; only the remaining budget may be spent here.
            let remaining = timeout.saturating_sub(started.elapsed());
            let (outcome, source) = match prepared {
                crate::tools::Prepared::Failed(outcome, source) => (outcome, source),
                crate::tools::Prepared::Ready(prepared) => {
                    let invocation = ToolRegistry::invoke(
                        prepared,
                        &call.name,
                        parsed.unwrap_or(Value::Null),
                        approval.as_ref(),
                        max_chars,
                    );
                    match tokio::time::timeout(remaining, invocation).await {
                        Ok(result) => result,
                        Err(_) => (
                            crate::tools::ToolOutcome::error(format!(
                                "工具执行超时：整轮剩余时间不足（{}）",
                                call.name
                            )),
                            source,
                        ),
                    }
                }
            };

            emit!(EventKind::ToolResult {
                call_id: call.id.clone(),
                name: call.name.clone(),
                ok: outcome.ok,
                content: outcome.content.clone(),
                duration_ms: tool_started.elapsed().as_millis() as u64,
                source: source.as_str().to_string(),
            });
            history.push(Message::Tool {
                tool_call_id: call.id.clone(),
                name: call.name.clone(),
                content: outcome.content,
                is_error: !outcome.ok,
            });
        }

        if started.elapsed() > timeout {
            let error = AgentError::new(ErrorCode::Timeout, "整轮请求超时");
            emit!(EventKind::Error {
                code: error.code,
                message: error.message.clone(),
                retryable: error.retryable,
            });
            lock(&inner.session).replace(history);
            return Err(error);
        }

        if turn == max_turns {
            let error = AgentError::new(
                ErrorCode::ProviderError,
                format!("达到最大轮数 {max_turns}，模型仍在请求工具调用"),
            );
            emit!(EventKind::Error {
                code: error.code,
                message: error.message.clone(),
                retryable: false,
            });
            lock(&inner.session).replace(history);
            return Err(error);
        }
    }

    let duration_ms = started.elapsed().as_millis() as u64;
    lock(&inner.session).replace(history);

    if !completed && !outcome_cancelled {
        outcome_cancelled = is_cancelled(&inner.cancel);
    }

    let outcome = RunOutcome {
        text: final_text,
        reasoning: total_reasoning,
        usage: total_usage.clone(),
        turns: turns_used,
        tool_calls: tool_call_count,
        cancelled: outcome_cancelled,
        duration_ms,
    };

    emit!(EventKind::Done {
        text: outcome.text.clone(),
        usage: total_usage,
        cancelled: outcome_cancelled,
        turns: outcome.turns,
        duration_ms,
    });
    Ok(outcome)
}

/// Helper so bindings can build a sink from a plain closure.
pub fn sink_from<F>(f: F) -> Sink
where
    F: for<'a> FnMut(&Event<'a>) + Send + 'static,
{
    Box::new(f)
}

/// Convenience for hosts that only need the final text.
pub fn silent_sink() -> Sink {
    Box::new(|_event: &Event<'_>| {})
}
