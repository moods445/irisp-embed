//! Streaming events delivered to the host through a callback.

use serde::Serialize;
use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::protocol::{ErrorCode, Usage};

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum EventKind {
    ReasoningDelta {
        text: String,
    },
    TextDelta {
        text: String,
    },
    ToolCallStart {
        call_id: String,
        name: String,
        arguments: Value,
        source: String,
    },
    ToolResult {
        call_id: String,
        name: String,
        ok: bool,
        content: String,
        duration_ms: u64,
        source: String,
    },
    TurnEnd {
        turn: u32,
        finish_reason: Option<String>,
        usage: Usage,
        duration_ms: u64,
    },
    Error {
        code: ErrorCode,
        message: String,
        retryable: bool,
    },
    Done {
        text: String,
        usage: Usage,
        cancelled: bool,
        turns: u32,
        duration_ms: u64,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct Event<'a> {
    pub run_id: &'a str,
    pub seq: u64,
    pub ts_ms: u64,
    #[serde(flatten)]
    pub kind: &'a EventKind,
}

impl Event<'_> {
    pub fn to_json_string(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{\"type\":\"error\"}".to_string())
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Sink supplied by a binding. Called synchronously from the run thread.
pub type EventSink<'a> = &'a mut dyn FnMut(&Event<'_>);
