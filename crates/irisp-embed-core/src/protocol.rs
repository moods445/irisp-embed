//! Wire protocol types shared by every language binding.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Token accounting for one model response (or an aggregate).
/// Every field is optional so that "unknown" is never confused with `0`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Usage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
}

impl Usage {
    fn add_slot(dst: &mut Option<u64>, src: Option<u64>) {
        if let Some(v) = src {
            *dst = Some(dst.unwrap_or(0).saturating_add(v));
        }
    }

    /// Additive merge; `None` never overwrites a known value.
    pub fn merge(&mut self, other: &Usage) {
        Self::add_slot(&mut self.input_tokens, other.input_tokens);
        Self::add_slot(&mut self.output_tokens, other.output_tokens);
        Self::add_slot(&mut self.total_tokens, other.total_tokens);
        Self::add_slot(&mut self.cached_input_tokens, other.cached_input_tokens);
        Self::add_slot(&mut self.reasoning_tokens, other.reasoning_tokens);
    }

    pub fn is_empty(&self) -> bool {
        self.input_tokens.is_none()
            && self.output_tokens.is_none()
            && self.total_tokens.is_none()
            && self.cached_input_tokens.is_none()
            && self.reasoning_tokens.is_none()
    }

    /// Parse the `usage` object of an OpenAI-compatible chunk.
    pub fn from_openai(value: &Value) -> Option<Usage> {
        let obj = value.as_object()?;
        let get = |key: &str| obj.get(key).and_then(Value::as_u64);
        let cached = obj
            .get("prompt_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .and_then(Value::as_u64);
        let reasoning = obj
            .get("completion_tokens_details")
            .and_then(|d| d.get("reasoning_tokens"))
            .and_then(Value::as_u64);
        let usage = Usage {
            input_tokens: get("prompt_tokens"),
            output_tokens: get("completion_tokens"),
            total_tokens: get("total_tokens"),
            cached_input_tokens: cached,
            reasoning_tokens: reasoning,
        };
        if usage.is_empty() {
            None
        } else {
            Some(usage)
        }
    }
}

/// A tool invocation requested by the model. `arguments` keeps the raw JSON
/// text produced by the model so that parsing errors can be reported back to it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "role", rename_all = "lowercase")]
pub enum Message {
    System {
        content: String,
    },
    User {
        content: String,
    },
    Assistant {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
        /// Kept for host visibility only: reasoning is never sent back to the
        /// provider because several vendors reject it in the history.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<String>,
    },
    Tool {
        tool_call_id: String,
        name: String,
        content: String,
        #[serde(default)]
        is_error: bool,
    },
}

impl Message {
    pub fn to_openai(&self) -> Value {
        match self {
            Message::System { content } => json!({"role": "system", "content": content}),
            Message::User { content } => json!({"role": "user", "content": content}),
            Message::Assistant {
                content,
                tool_calls,
                ..
            } => {
                let text = match content {
                    Some(text) if !text.is_empty() => Value::String(text.clone()),
                    _ if !tool_calls.is_empty() => Value::Null,
                    _ => Value::String(String::new()),
                };
                if tool_calls.is_empty() {
                    json!({"role": "assistant", "content": text})
                } else {
                    let calls: Vec<Value> = tool_calls
                        .iter()
                        .map(|call| {
                            json!({
                                "id": call.id,
                                "type": "function",
                                "function": {"name": call.name, "arguments": call.arguments}
                            })
                        })
                        .collect();
                    json!({"role": "assistant", "content": text, "tool_calls": calls})
                }
            }
            Message::Tool {
                tool_call_id,
                content,
                ..
            } => json!({"role": "tool", "tool_call_id": tool_call_id, "content": content}),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidConfig,
    InvalidToolSpec,
    InvalidArgs,
    Busy,
    Cancelled,
    Timeout,
    RateLimited,
    AuthError,
    ProviderError,
    ToolError,
    McpError,
    Denied,
    Internal,
}

impl ErrorCode {
    pub fn as_str(&self) -> &'static str {
        match self {
            ErrorCode::InvalidConfig => "invalid_config",
            ErrorCode::InvalidToolSpec => "invalid_tool_spec",
            ErrorCode::InvalidArgs => "invalid_args",
            ErrorCode::Busy => "busy",
            ErrorCode::Cancelled => "cancelled",
            ErrorCode::Timeout => "timeout",
            ErrorCode::RateLimited => "rate_limited",
            ErrorCode::AuthError => "auth_error",
            ErrorCode::ProviderError => "provider_error",
            ErrorCode::ToolError => "tool_error",
            ErrorCode::McpError => "mcp_error",
            ErrorCode::Denied => "denied",
            ErrorCode::Internal => "internal",
        }
    }

    pub fn retryable(&self) -> bool {
        // `busy` only means another run holds the instance, and `cancelled`
        // means the host may simply retry; both are retryable per the API doc.
        matches!(
            self,
            ErrorCode::Busy
                | ErrorCode::Cancelled
                | ErrorCode::RateLimited
                | ErrorCode::Timeout
                | ErrorCode::ProviderError
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentError {
    pub code: ErrorCode,
    pub message: String,
    pub retryable: bool,
}

impl AgentError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        let retryable = code.retryable();
        Self {
            code,
            message: message.into(),
            retryable,
        }
    }

    pub fn config(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidConfig, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }

    pub fn provider(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::ProviderError, message)
    }

    pub fn cancelled() -> Self {
        Self::new(ErrorCode::Cancelled, "run cancelled")
    }

    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({"code": "internal"}))
    }
}

impl std::fmt::Display for AgentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for AgentError {}

pub type Result<T> = std::result::Result<T, AgentError>;

/// Final result of one `run()`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunOutcome {
    pub text: String,
    pub reasoning: String,
    pub usage: Usage,
    pub turns: u32,
    pub tool_calls: u32,
    pub cancelled: bool,
    pub duration_ms: u64,
}

impl RunOutcome {
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}
