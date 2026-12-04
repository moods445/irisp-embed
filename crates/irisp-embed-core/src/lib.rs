//! irisp-embed-core: an embeddable AI agent kernel.
//!
//! * OpenAI-compatible streaming chat with tool calling and reasoning deltas.
//! * Host-provided tools (sync callbacks) plus builtin file/shell tools.
//! * MCP client (stdio + streamable HTTP) exposing server tools to the model.
//! * One in-memory session per `Agent`, one active run at a time.

pub mod agent;
pub mod config;
pub mod events;
pub mod mcp;
pub mod protocol;
pub mod provider;
pub mod session;
pub mod sse;
pub mod tools;

pub use agent::{runtime, silent_sink, sink_from, Agent, Sink};
pub use config::{AgentConfig, McpServerConfig, McpSettings, ToolSettings};
pub use events::{Event, EventKind};
pub use protocol::{AgentError, ErrorCode, Message, RunOutcome, ToolCall, Usage};
pub use provider::{CancelToken, ChatRequest, Delta, FakeProvider, Provider};
pub use tools::{
    ApprovalDecision, ApprovalRequest, Risk, ToolOutcome, ToolRegistry, ToolSource, ToolSpec,
};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
