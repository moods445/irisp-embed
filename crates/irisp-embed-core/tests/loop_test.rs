//! End-to-end loop tests driven by scripted providers (no network).

use async_trait::async_trait;
use irisp_embed_core::provider::{is_cancelled, CancelToken};
use irisp_embed_core::{
    Agent, AgentConfig, AgentError, ChatRequest, Delta, FakeProvider, Provider, ToolCall, Usage,
};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn base_config(extra: Value) -> AgentConfig {
    let mut value = json!({
        "base_url": "http://127.0.0.1:9/v1",
        "model": "test-model",
        "tools": {"builtin": false},
        "max_turns": 4
    });
    if let (Some(target), Some(source)) = (value.as_object_mut(), extra.as_object()) {
        for (key, item) in source {
            target.insert(key.clone(), item.clone());
        }
    }
    AgentConfig::from_value(value).expect("valid config")
}

fn capture() -> (
    Arc<Mutex<Vec<Value>>>,
    impl FnMut(&irisp_embed_core::Event<'_>) + Send,
) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink_events = events.clone();
    let sink = move |event: &irisp_embed_core::Event<'_>| {
        sink_events
            .lock()
            .unwrap()
            .push(serde_json::from_str(&event.to_json_string()).unwrap());
    };
    (events, sink)
}

fn types(events: &[Value]) -> Vec<String> {
    events
        .iter()
        .map(|e| e["type"].as_str().unwrap_or("").to_string())
        .collect()
}

#[test]
fn runs_tool_roundtrip_and_aggregates_usage() {
    let provider = Arc::new(FakeProvider::new(vec![
        vec![
            Delta::Reasoning("先查一下".into()),
            Delta::Text("我来调用工具".into()),
            Delta::ToolCall(ToolCall {
                id: "call_1".into(),
                name: "echo".into(),
                arguments: r#"{"text":"hello"}"#.into(),
            }),
            Delta::Usage(Usage {
                input_tokens: Some(10),
                output_tokens: Some(5),
                total_tokens: Some(15),
                ..Default::default()
            }),
            Delta::Finish(Some("tool_calls".into())),
        ],
        vec![
            Delta::Text("完成".into()),
            Delta::Usage(Usage {
                input_tokens: Some(20),
                output_tokens: Some(3),
                total_tokens: Some(23),
                ..Default::default()
            }),
            Delta::Finish(Some("stop".into())),
        ],
    ]));

    let agent = Agent::with_provider(base_config(json!({})), provider).unwrap();
    agent
        .register_tool(
            r#"{"name":"echo","description":"回显","parameters":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}}"#,
            |args: Value| Ok(json!(args["text"])),
        )
        .unwrap();

    let (events, sink) = capture();
    let outcome = agent.run("你好", Box::new(sink)).expect("run ok");

    assert_eq!(outcome.text, "我来调用工具完成");
    assert_eq!(outcome.tool_calls, 1);
    assert_eq!(outcome.turns, 2);
    assert_eq!(outcome.usage.input_tokens, Some(30));
    assert_eq!(outcome.usage.output_tokens, Some(8));
    assert!(!outcome.cancelled);
    assert!(outcome.reasoning.contains("先查一下"));

    let types = types(&events.lock().unwrap());
    assert!(types.contains(&"reasoning_delta".to_string()));
    assert!(types.contains(&"tool_call_start".to_string()));
    assert!(types.contains(&"tool_result".to_string()));
    assert!(types.contains(&"turn_end".to_string()));
    assert_eq!(types.last().map(String::as_str), Some("done"));
}

#[test]
fn tool_error_is_fed_back_to_the_model() {
    let provider = Arc::new(FakeProvider::new(vec![
        vec![
            Delta::ToolCall(ToolCall {
                id: "call_1".into(),
                name: "echo".into(),
                arguments: r#"{"text":123}"#.into(),
            }),
            Delta::Finish(Some("tool_calls".into())),
        ],
        vec![
            Delta::Text("改用字符串".into()),
            Delta::Finish(Some("stop".into())),
        ],
    ]));
    let agent = Agent::with_provider(base_config(json!({})), provider.clone()).unwrap();
    agent
        .register_tool(
            r#"{"name":"echo","parameters":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}}"#,
            |args: Value| Ok(json!(args["text"])),
        )
        .unwrap();

    let (events, sink) = capture();
    let outcome = agent.run("x", Box::new(sink)).unwrap();
    assert_eq!(outcome.text, "改用字符串");

    let events = events.lock().unwrap();
    let failed = events
        .iter()
        .find(|e| e["type"] == "tool_result")
        .expect("tool_result");
    assert_eq!(failed["data"]["ok"], json!(false));
    assert!(failed["data"]["content"]
        .as_str()
        .unwrap()
        .contains("参数校验失败"));
}

#[test]
fn cancel_returns_partial_text() {
    struct CancelMidStream;

    #[async_trait]
    impl Provider for CancelMidStream {
        async fn chat(
            &self,
            _request: ChatRequest,
            cancel: CancelToken,
            on_delta: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<(), AgentError> {
            on_delta(Delta::Text("部分".into()));
            cancel.store(true, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(20)).await;
            if is_cancelled(&cancel) {
                return Err(AgentError::cancelled());
            }
            Ok(())
        }
    }

    let agent = Agent::with_provider(base_config(json!({})), Arc::new(CancelMidStream)).unwrap();
    let (events, sink) = capture();
    let outcome = agent.run("hi", Box::new(sink)).unwrap();
    assert!(outcome.cancelled);
    assert_eq!(outcome.text, "部分");
    assert_eq!(
        types(&events.lock().unwrap()).last().map(String::as_str),
        Some("done")
    );

    // The session must not end on a dangling user message: the partial
    // assistant turn is kept so the next run continues from it.
    let history = agent.history_json();
    let messages = history.as_array().unwrap();
    assert_eq!(messages.len(), 2, "{history}");
    assert_eq!(messages[1]["role"], json!("assistant"));
    assert_eq!(messages[1]["content"], json!("部分"));
}

#[test]
fn host_callbacks_can_query_agent_state() {
    let provider = Arc::new(FakeProvider::new(vec![vec![
        Delta::Text("hi".into()),
        Delta::Finish(Some("stop".into())),
    ]]));
    let agent = Agent::with_provider(base_config(json!({})), provider).unwrap();
    let probe = agent.clone();
    let observed = Arc::new(Mutex::new(Vec::<usize>::new()));
    let seen = observed.clone();
    let sink = Box::new(move |_event: &irisp_embed_core::Event<'_>| {
        // Hosts often inspect state from an event callback; this used to panic
        // because the state mutex was a tokio mutex locked with blocking_lock.
        seen.lock().unwrap().push(probe.tool_names().len());
        let _ = probe.history_json();
    });
    let outcome = agent.run("hi", sink).unwrap();
    assert_eq!(outcome.text, "hi");
    assert!(!observed.lock().unwrap().is_empty());
}

#[test]
fn overall_timeout_covers_tool_execution() {
    struct CallsShell;

    #[async_trait]
    impl Provider for CallsShell {
        async fn chat(
            &self,
            _request: ChatRequest,
            _cancel: CancelToken,
            on_delta: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<(), AgentError> {
            on_delta(Delta::ToolCall(ToolCall {
                id: "call_shell".into(),
                name: "shell".into(),
                arguments: json!({"command": "sleep 5"}).to_string(),
            }));
            on_delta(Delta::Finish(Some("tool_calls".into())));
            Ok(())
        }
    }

    let workspace =
        std::env::temp_dir().join(format!("irisp-embed-timeout-{}", std::process::id()));
    std::fs::create_dir_all(&workspace).unwrap();
    let mut config = base_config(json!({
        "tools": {"builtin": true},
        "timeout_ms": 1000,
        "max_turns": 3
    }));
    config.workspace_root = Some(workspace.to_string_lossy().to_string());
    let agent = Agent::with_provider(config, Arc::new(CallsShell)).unwrap();
    agent.set_approval(Some(Arc::new(|_| {
        irisp_embed_core::ApprovalDecision::Allow
    })));
    let (events, sink) = capture();
    let started = std::time::Instant::now();
    let error = agent.run("hi", Box::new(sink)).unwrap_err();
    assert_eq!(error.code, irisp_embed_core::ErrorCode::Timeout);
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "tool execution must respect the overall timeout"
    );
    assert!(types(&events.lock().unwrap()).iter().any(|t| t == "error"));
}

#[test]
fn timeout_is_reported_as_structured_error() {
    struct SlowProvider;

    #[async_trait]
    impl Provider for SlowProvider {
        async fn chat(
            &self,
            _request: ChatRequest,
            _cancel: CancelToken,
            _on_delta: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<(), AgentError> {
            tokio::time::sleep(Duration::from_millis(2_000)).await;
            Ok(())
        }
    }

    let agent = Agent::with_provider(
        base_config(json!({"timeout_ms": 1000})),
        Arc::new(SlowProvider),
    )
    .unwrap();
    let (events, sink) = capture();
    let error = agent.run("hi", Box::new(sink)).unwrap_err();
    assert_eq!(error.code, irisp_embed_core::ErrorCode::Timeout);
    let events = events.lock().unwrap();
    assert!(events
        .iter()
        .any(|e| e["type"] == "error" && e["data"]["code"] == "timeout"));
}

#[test]
fn stops_at_max_turns_instead_of_looping_forever() {
    struct AlwaysCallsTool;

    #[async_trait]
    impl Provider for AlwaysCallsTool {
        async fn chat(
            &self,
            _request: ChatRequest,
            _cancel: CancelToken,
            on_delta: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<(), AgentError> {
            on_delta(Delta::ToolCall(ToolCall {
                id: "call_x".into(),
                name: "echo".into(),
                arguments: "{}".into(),
            }));
            on_delta(Delta::Finish(Some("tool_calls".into())));
            Ok(())
        }
    }

    let agent = Agent::with_provider(
        base_config(json!({"max_turns": 2})),
        Arc::new(AlwaysCallsTool),
    )
    .unwrap();
    agent
        .register_tool(
            r#"{"name":"echo","parameters":{"type":"object"}}"#,
            |_args: Value| Ok(json!("ok")),
        )
        .unwrap();
    let (_events, sink) = capture();
    let error = agent.run("hi", Box::new(sink)).unwrap_err();
    assert!(error.message.contains("最大轮数"), "{}", error.message);
}

#[test]
fn builtin_write_requires_approval() {
    let workspace =
        std::env::temp_dir().join(format!("irisp-embed-approval-{}", std::process::id()));
    std::fs::create_dir_all(&workspace).unwrap();
    let provider = Arc::new(FakeProvider::new(vec![
        vec![
            Delta::ToolCall(ToolCall {
                id: "call_1".into(),
                name: "write_file".into(),
                arguments: json!({"path": "a.txt", "content": "x"}).to_string(),
            }),
            Delta::Finish(Some("tool_calls".into())),
        ],
        vec![Delta::Text("好".into()), Delta::Finish(Some("stop".into()))],
    ]));
    let mut config = base_config(json!({"tools": {"builtin": true}}));
    config.workspace_root = Some(workspace.to_string_lossy().to_string());
    let agent = Agent::with_provider(config, provider).unwrap();

    let (events, sink) = capture();
    agent.run("write", Box::new(sink)).unwrap();
    assert!(!workspace.join("a.txt").exists());
    let events = events.lock().unwrap();
    let result = events
        .iter()
        .find(|e| e["type"] == "tool_result")
        .expect("tool_result");
    assert_eq!(result["data"]["source"], json!("builtin"));
    assert!(result["data"]["content"]
        .as_str()
        .unwrap()
        .contains("默认禁止"));
}

#[test]
fn reset_clears_history_and_rejects_invalid_tool_specs() {
    let provider = Arc::new(FakeProvider::new(vec![
        vec![Delta::Text("一".into()), Delta::Finish(Some("stop".into()))],
        vec![Delta::Text("二".into()), Delta::Finish(Some("stop".into()))],
    ]));
    let agent = Agent::with_provider(base_config(json!({})), provider).unwrap();
    let (_, sink) = capture();
    agent.run("one", Box::new(sink)).unwrap();
    assert_eq!(agent.history_json().as_array().unwrap().len(), 2);
    agent.reset();
    assert!(agent.history_json().as_array().unwrap().is_empty());

    assert!(agent
        .register_tool(r#"{"name":"bad name"}"#, |_: Value| Ok(json!(1)))
        .is_err());
}
