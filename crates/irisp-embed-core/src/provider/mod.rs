//! Provider abstraction. v1 ships one OpenAI-compatible implementation; tests
//! inject a fake provider through the same trait.

use async_trait::async_trait;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::protocol::{Message, Result, ToolCall, Usage};
use crate::tools::ToolSpec;

pub mod openai;

pub use openai::OpenAiProvider;

/// Cancellation flag shared between the run thread and the caller.
pub type CancelToken = Arc<AtomicBool>;

pub fn cancel_token() -> CancelToken {
    Arc::new(AtomicBool::new(false))
}

pub fn is_cancelled(token: &CancelToken) -> bool {
    token.load(Ordering::SeqCst)
}

#[derive(Debug, Clone)]
pub enum Delta {
    Reasoning(String),
    Text(String),
    ToolCall(ToolCall),
    Usage(Usage),
    Finish(Option<String>),
}

#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    pub send_stream_options: bool,
}

#[async_trait]
pub trait Provider: Send + Sync {
    /// Stream one assistant response. `on_delta` is invoked synchronously as
    /// chunks arrive; cancellation must abort with `ErrorCode::Cancelled`.
    async fn chat(
        &self,
        request: ChatRequest,
        cancel: CancelToken,
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<()>;
}

/// Fake provider used by core tests and by `Agent::with_provider`.
pub struct FakeProvider {
    script: std::sync::Mutex<std::collections::VecDeque<Vec<Delta>>>,
    pub seen: std::sync::Mutex<Vec<ChatRequest>>,
}

impl FakeProvider {
    pub fn new(script: Vec<Vec<Delta>>) -> Self {
        Self {
            script: std::sync::Mutex::new(script.into()),
            seen: std::sync::Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl Provider for FakeProvider {
    async fn chat(
        &self,
        request: ChatRequest,
        cancel: CancelToken,
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<()> {
        self.seen.lock().unwrap().push(request);
        let batch = self.script.lock().unwrap().pop_front().ok_or_else(|| {
            crate::protocol::AgentError::provider("fake provider script exhausted")
        })?;
        for delta in batch {
            if is_cancelled(&cancel) {
                return Err(crate::protocol::AgentError::cancelled());
            }
            on_delta(delta);
        }
        Ok(())
    }
}
