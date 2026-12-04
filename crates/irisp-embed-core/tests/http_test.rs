//! Integration tests against the real HTTP/SSE path and a stdio MCP server.
//! Both mocks are Python scripts under `embed/scripts/`.

use irisp_embed_core::{Agent, AgentConfig, ErrorCode, Event};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct MockServer {
    child: Child,
    pub port: u16,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn scripts_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts")
        .canonicalize()
        .expect("scripts dir")
}

fn start_mock(script: &str) -> Option<MockServer> {
    let path = scripts_dir().join(script);
    let mut child = Command::new("python3")
        .arg(&path)
        .arg("0")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let mut line = String::new();
    BufReader::new(stdout).read_line(&mut line).ok()?;
    let port = serde_json::from_str::<Value>(line.trim()).ok()?["port"].as_u64()? as u16;
    Some(MockServer { child, port })
}

fn config_for(port: u16, extra: Value) -> AgentConfig {
    let mut value = json!({
        "base_url": format!("http://127.0.0.1:{port}/v1"),
        "model": "mock-model",
        "tools": {"builtin": false},
        "timeout_ms": 20000
    });
    if let (Some(target), Some(source)) = (value.as_object_mut(), extra.as_object()) {
        for (key, item) in source {
            target.insert(key.clone(), item.clone());
        }
    }
    AgentConfig::from_value(value).expect("config")
}

#[allow(clippy::type_complexity)]
fn collect() -> (Arc<Mutex<Vec<Value>>>, Box<dyn FnMut(&Event<'_>) + Send>) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink_events: Arc<Mutex<Vec<Value>>> = events.clone();
    let sink: Box<dyn FnMut(&Event<'_>) + Send> = Box::new(move |event: &Event<'_>| {
        sink_events
            .lock()
            .unwrap()
            .push(serde_json::from_str(&event.to_json_string()).unwrap());
    });
    (events, sink)
}

#[test]
fn streams_text_and_reasoning_over_sse() {
    let Some(server) = start_mock("mock_openai_server.py") else {
        eprintln!("python3 unavailable, skipping");
        return;
    };
    let agent = Agent::from_config(config_for(server.port, json!({}))).unwrap();
    let (events, sink) = collect();
    let outcome = agent.run("REASON 你好", sink).unwrap();

    assert_eq!(outcome.text, "echo: REASON 你好");
    assert!(outcome.reasoning.contains("先想"), "{}", outcome.reasoning);
    assert_eq!(
        outcome.usage.total_tokens,
        Some(5 + outcome.text.chars().count() as u64)
    );

    let types: Vec<String> = events
        .lock()
        .unwrap()
        .iter()
        .map(|e| e["type"].as_str().unwrap_or("").to_string())
        .collect();
    assert!(types.contains(&"reasoning_delta".to_string()));
    assert_eq!(types.last().map(String::as_str), Some("done"));
}

#[test]
fn executes_host_tool_end_to_end() {
    let Some(server) = start_mock("mock_openai_server.py") else {
        eprintln!("python3 unavailable, skipping");
        return;
    };
    let agent = Agent::from_config(config_for(server.port, json!({}))).unwrap();
    agent
        .register_tool(
            r#"{"name":"echo","description":"echo","parameters":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}}"#,
            |args: Value| Ok(json!(args["text"])),
        )
        .unwrap();

    let (events, sink) = collect();
    let outcome = agent.run(r#"USE_TOOL:echo:{"text":"ping"}"#, sink).unwrap();
    assert_eq!(outcome.text, "tool result: ping");
    assert_eq!(outcome.tool_calls, 1);
    let events = events.lock().unwrap();
    let start = events
        .iter()
        .find(|e| e["type"] == "tool_call_start")
        .expect("tool_call_start");
    assert_eq!(start["data"]["name"], json!("echo"));
    assert_eq!(start["data"]["arguments"], json!({"text": "ping"}));
}

#[test]
fn surfaces_rate_limit_from_error_frame() {
    let Some(server) = start_mock("mock_openai_server.py") else {
        eprintln!("python3 unavailable, skipping");
        return;
    };
    let agent = Agent::from_config(config_for(server.port, json!({}))).unwrap();
    let (events, sink) = collect();
    let error = agent.run("ERROR", sink).unwrap_err();
    assert_eq!(error.code, ErrorCode::RateLimited);
    assert!(error.retryable);
    assert!(events
        .lock()
        .unwrap()
        .iter()
        .any(|e| e["type"] == "error" && e["data"]["code"] == "rate_limited"));
}

#[test]
fn cancel_interrupts_a_slow_stream() {
    let Some(server) = start_mock("mock_openai_server.py") else {
        eprintln!("python3 unavailable, skipping");
        return;
    };
    let agent = Agent::from_config(config_for(server.port, json!({}))).unwrap();
    let canceller = agent.clone();
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        canceller.cancel();
    });
    let (_events, sink) = collect();
    let outcome = agent.run("CANCEL", sink).unwrap();
    handle.join().unwrap();
    assert!(outcome.cancelled);
    assert!(!outcome.text.is_empty(), "partial text should be kept");
}

#[test]
fn connects_stdio_mcp_server_and_calls_its_tool() {
    let Some(server) = start_mock("mock_openai_server.py") else {
        eprintln!("python3 unavailable, skipping");
        return;
    };
    let mcp_path = scripts_dir().join("mock_mcp_server.py");
    let config = config_for(
        server.port,
        json!({"mcp": {"discover": false, "servers": [{
            "transport": "stdio",
            "name": "mock",
            "command": "python3",
            "args": [mcp_path.to_string_lossy()]
        }]}}),
    );
    let agent = Agent::from_config(config).unwrap();
    assert!(agent.tool_names().contains(&"mcp__mock__mcp_echo".into()));

    let (events, sink) = collect();
    let outcome = agent
        .run(r#"USE_TOOL:mcp__mock__mcp_echo:{"text":"hi"}"#, sink)
        .unwrap();
    assert!(outcome.text.contains("mcp said: hi"), "{}", outcome.text);
    assert!(events
        .lock()
        .unwrap()
        .iter()
        .any(|e| e["type"] == "tool_result" && e["data"]["source"] == "mcp"));
}

#[test]
fn discovers_mcp_config_from_agents_directory() {
    let Some(server) = start_mock("mock_openai_server.py") else {
        eprintln!("python3 unavailable, skipping");
        return;
    };
    let workspace = std::env::temp_dir().join(format!("irisp-embed-agents-{}", std::process::id()));
    std::fs::create_dir_all(workspace.join(".agents")).unwrap();
    let mcp_path = scripts_dir().join("mock_mcp_server.py");
    std::fs::write(
        workspace.join(".agents/mcp.json"),
        json!({"mcpServers": {"local": {"command": "python3", "args": [mcp_path.to_string_lossy()]}}})
            .to_string(),
    )
    .unwrap();

    let mut config = config_for(server.port, json!({}));
    config.workspace_root = Some(workspace.to_string_lossy().to_string());
    let agent = Agent::from_config(config).unwrap();
    assert!(
        agent.tool_names().contains(&"mcp__local__mcp_echo".into()),
        "{:?}",
        agent.tool_names()
    );
}

#[test]
fn rejects_busy_instance() {
    let Some(server) = start_mock("mock_openai_server.py") else {
        eprintln!("python3 unavailable, skipping");
        return;
    };
    let agent = Agent::from_config(config_for(server.port, json!({}))).unwrap();
    let running = Arc::new(AtomicBool::new(true));
    let a = agent.clone();
    let flag = running.clone();
    let handle = std::thread::spawn(move || {
        let sink: Box<dyn FnMut(&Event<'_>) + Send> = Box::new(|_| {});
        flag.store(
            a.run("CANCEL", sink).is_err(),
            std::sync::atomic::Ordering::SeqCst,
        );
    });
    std::thread::sleep(Duration::from_millis(120));
    let (_events, sink) = collect();
    let second = agent.run("hi", sink);
    let error = second.unwrap_err();
    assert_eq!(error.code, ErrorCode::Busy);
    assert!(error.retryable, "busy is retryable per the API contract");
    agent.cancel();
    handle.join().unwrap();
}
