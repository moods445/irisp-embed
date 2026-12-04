//! Minimal MCP client (JSON-RPC 2.0) supporting the `stdio` and streamable
//! `http` transports. Only the subset the agent needs is implemented:
//! `initialize`, `tools/list`, `tools/call`.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};

use crate::config::McpServerConfig;
use crate::protocol::{AgentError, ErrorCode, Result};
use crate::sse::SseParser;

pub const PROTOCOL_VERSION: &str = "2025-06-18";

#[derive(Debug, Clone)]
pub struct McpTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

pub struct McpCallResult {
    pub ok: bool,
    pub content: String,
}

#[allow(clippy::large_enum_variant)]
enum Transport {
    Stdio {
        _child: Child,
        stdin: ChildStdin,
        stdout: BufReader<ChildStdout>,
    },
    Http {
        url: String,
        headers: BTreeMap<String, String>,
        client: reqwest::Client,
        /// Session id handed out by the server on `initialize` (MCP 2025-06-18).
        session_id: Option<String>,
    },
}

pub struct McpClient {
    name: String,
    transport: Transport,
    timeout: Duration,
    next_id: u64,
}

impl McpClient {
    pub async fn connect(config: &McpServerConfig) -> Result<Self> {
        match config {
            McpServerConfig::Stdio {
                name,
                command,
                args,
                env,
                cwd,
                timeout_ms,
            } => {
                let mut process = tokio::process::Command::new(command);
                process
                    .args(args)
                    .envs(env)
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::null())
                    .kill_on_drop(true);
                if let Some(dir) = cwd {
                    process.current_dir(dir);
                }
                let mut child = process.spawn().map_err(|e| {
                    AgentError::new(
                        ErrorCode::McpError,
                        format!("MCP server {name} 启动失败：{e}"),
                    )
                })?;
                let stdin = child.stdin.take().ok_or_else(|| {
                    AgentError::new(ErrorCode::McpError, format!("MCP server {name} 无 stdin"))
                })?;
                let stdout = child.stdout.take().ok_or_else(|| {
                    AgentError::new(ErrorCode::McpError, format!("MCP server {name} 无 stdout"))
                })?;
                Ok(Self {
                    name: name.clone(),
                    transport: Transport::Stdio {
                        _child: child,
                        stdin,
                        stdout: BufReader::new(stdout),
                    },
                    timeout: Duration::from_millis(timeout_ms.unwrap_or(30_000).max(1_000)),
                    next_id: 1,
                })
            }
            McpServerConfig::Http {
                name,
                url,
                headers,
                timeout_ms,
            } => {
                let client = reqwest::Client::builder()
                    .timeout(Duration::from_millis(
                        timeout_ms.unwrap_or(60_000).max(1_000),
                    ))
                    .build()
                    .map_err(|e| AgentError::new(ErrorCode::McpError, e.to_string()))?;
                Ok(Self {
                    name: name.clone(),
                    transport: Transport::Http {
                        url: url.clone(),
                        headers: headers.clone(),
                        client,
                        session_id: None,
                    },
                    timeout: Duration::from_millis(timeout_ms.unwrap_or(60_000).max(1_000)),
                    next_id: 1,
                })
            }
        }
    }

    pub async fn initialize(&mut self) -> Result<()> {
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "irisp-embed", "version": env!("CARGO_PKG_VERSION")}
        });
        self.request("initialize", params).await?;
        self.notify("notifications/initialized", json!({})).await
    }

    pub async fn list_tools(&mut self) -> Result<Vec<McpTool>> {
        let result = self.request("tools/list", json!({})).await?;
        let tools = result
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(tools
            .into_iter()
            .filter_map(|tool| {
                let name = tool.get("name").and_then(Value::as_str)?.to_string();
                Some(McpTool {
                    description: tool
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    input_schema: tool
                        .get("inputSchema")
                        .cloned()
                        .unwrap_or_else(|| json!({"type": "object"})),
                    name,
                })
            })
            .collect())
    }

    pub async fn call_tool(&mut self, tool: &str, arguments: Value) -> Result<McpCallResult> {
        let result = self
            .request("tools/call", json!({"name": tool, "arguments": arguments}))
            .await
            .map_err(|e| {
                AgentError::new(
                    ErrorCode::McpError,
                    format!("MCP 工具 {tool} 调用失败（{}）：{}", self.name, e.message),
                )
            })?;
        let is_error = result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut parts: Vec<String> = Vec::new();
        if let Some(content) = result.get("content").and_then(Value::as_array) {
            for item in content {
                match item.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = item.get("text").and_then(Value::as_str) {
                            parts.push(text.to_string());
                        }
                    }
                    other => parts.push(
                        item.get("type")
                            .and_then(Value::as_str)
                            .unwrap_or(other.unwrap_or("unknown"))
                            .to_string(),
                    ),
                }
            }
        }
        if parts.is_empty() {
            parts.push(result.to_string());
        }
        Ok(McpCallResult {
            ok: !is_error,
            content: parts.join("\n"),
        })
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        let message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        match &mut self.transport {
            Transport::Stdio { stdin, .. } => {
                let mut line = serde_json::to_string(&message)
                    .map_err(|e| AgentError::new(ErrorCode::McpError, e.to_string()))?;
                line.push('\n');
                stdin.write_all(line.as_bytes()).await.map_err(|e| {
                    AgentError::new(ErrorCode::McpError, format!("MCP 写入失败：{e}"))
                })?;
                stdin.flush().await.map_err(|e| {
                    AgentError::new(ErrorCode::McpError, format!("MCP 写入失败：{e}"))
                })?;
                Ok(())
            }
            Transport::Http {
                url,
                headers,
                client,
                session_id,
            } => {
                let request = apply_headers(
                    client.post(url.as_str()).json(&message),
                    headers,
                    session_id.as_deref(),
                );
                let response = request.send().await.map_err(|e| {
                    AgentError::new(ErrorCode::McpError, format!("MCP HTTP 失败：{e}"))
                })?;
                capture_session_id(&response, session_id);
                if !response.status().is_success() {
                    return Err(AgentError::new(
                        ErrorCode::McpError,
                        format!("MCP HTTP 返回 {}", response.status()),
                    ));
                }
                Ok(())
            }
        }
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let timeout = self.timeout;
        let name = self.name.clone();

        match &mut self.transport {
            Transport::Stdio { stdin, stdout, .. } => {
                let mut line = serde_json::to_string(&message)
                    .map_err(|e| AgentError::new(ErrorCode::McpError, e.to_string()))?;
                line.push('\n');
                stdin.write_all(line.as_bytes()).await.map_err(|e| {
                    AgentError::new(ErrorCode::McpError, format!("MCP 写入失败：{e}"))
                })?;
                stdin.flush().await.map_err(|e| {
                    AgentError::new(ErrorCode::McpError, format!("MCP 写入失败：{e}"))
                })?;

                loop {
                    let mut buf = String::new();
                    match tokio::time::timeout(timeout, stdout.read_line(&mut buf)).await {
                        Err(_) => {
                            return Err(AgentError::new(
                                ErrorCode::McpError,
                                format!("MCP server {name} 响应超时"),
                            ))
                        }
                        Ok(Ok(0)) => {
                            return Err(AgentError::new(
                                ErrorCode::McpError,
                                format!("MCP server {name} 已关闭连接"),
                            ))
                        }
                        Ok(Ok(_)) => {}
                        Ok(Err(e)) => {
                            return Err(AgentError::new(
                                ErrorCode::McpError,
                                format!("MCP server {name} 读取失败：{e}"),
                            ))
                        }
                    }
                    let trimmed = buf.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                        continue;
                    };
                    if value.get("id").and_then(Value::as_u64) != Some(id) {
                        continue;
                    }
                    return extract_result(value, &name);
                }
            }
            Transport::Http {
                url,
                headers,
                client,
                session_id,
            } => {
                let request = apply_headers(
                    client
                        .post(url.as_str())
                        .header("Accept", "application/json, text/event-stream")
                        .json(&message),
                    headers,
                    session_id.as_deref(),
                );
                let response = request.send().await.map_err(|e| {
                    AgentError::new(ErrorCode::McpError, format!("MCP HTTP 失败：{e}"))
                })?;
                capture_session_id(&response, session_id);
                let status = response.status();
                if !status.is_success() {
                    let body = response.text().await.unwrap_or_default();
                    return Err(AgentError::new(
                        ErrorCode::McpError,
                        format!(
                            "MCP HTTP {status}: {}",
                            body.chars().take(300).collect::<String>()
                        ),
                    ));
                }
                let content_type = response
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                if content_type.contains("event-stream") {
                    let body = response.text().await.unwrap_or_default();
                    let mut parser = SseParser::new();
                    let mut frames = parser.push(body.as_bytes()).map_err(|e| {
                        AgentError::new(ErrorCode::McpError, format!("MCP SSE：{e}"))
                    })?;
                    if let Some(frame) = parser.finish() {
                        frames.push(frame);
                    }
                    for frame in frames {
                        let Ok(value) = serde_json::from_str::<Value>(&frame.data) else {
                            continue;
                        };
                        if value.get("id").and_then(Value::as_u64) == Some(id) {
                            return extract_result(value, &name);
                        }
                    }
                    Err(AgentError::new(
                        ErrorCode::McpError,
                        format!("MCP server {name} 未返回匹配的响应"),
                    ))
                } else {
                    let value: Value = response.json().await.map_err(|e| {
                        AgentError::new(ErrorCode::McpError, format!("MCP 响应解析失败：{e}"))
                    })?;
                    extract_result(value, &name)
                }
            }
        }
    }
}

const SESSION_HEADER: &str = "mcp-session-id";

fn apply_headers(
    mut request: reqwest::RequestBuilder,
    headers: &BTreeMap<String, String>,
    session_id: Option<&str>,
) -> reqwest::RequestBuilder {
    for (key, value) in headers {
        request = request.header(key, value);
    }
    if let Some(session) = session_id {
        request = request.header(SESSION_HEADER, session);
    }
    request
}

/// Remember the session id a streamable-HTTP server returns (usually on the
/// `initialize` response) so every later request can carry it.
fn capture_session_id(response: &reqwest::Response, slot: &mut Option<String>) {
    if let Some(value) = response
        .headers()
        .get(SESSION_HEADER)
        .and_then(|value| value.to_str().ok())
    {
        if !value.is_empty() {
            *slot = Some(value.to_string());
        }
    }
}

fn extract_result(value: Value, server: &str) -> Result<Value> {
    if let Some(error) = value.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        return Err(AgentError::new(
            ErrorCode::McpError,
            format!("MCP server {server}: {message}"),
        ));
    }
    Ok(value.get("result").cloned().unwrap_or(Value::Null))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_mcp_error() {
        let err = extract_result(
            json!({"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"nope"}}),
            "srv",
        )
        .unwrap_err();
        assert!(err.message.contains("nope"));
    }

    #[test]
    fn extracts_result_payload() {
        let value =
            extract_result(json!({"jsonrpc":"2.0","id":1,"result":{"tools":[]}}), "srv").unwrap();
        assert!(value.get("tools").is_some());
    }

    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    fn read_http_request(socket: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            let read = socket.read(&mut chunk).unwrap();
            if read == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..read]);
            let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let headers = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
            let length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buf.len() >= pos + 4 + length {
                break;
            }
        }
        String::from_utf8_lossy(&buf).to_string()
    }

    #[tokio::test]
    async fn http_transport_reuses_the_negotiated_session_id() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for step in 0..3 {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let request = read_http_request(&mut socket).to_ascii_lowercase();
                seen.push(request.contains("mcp-session-id: session-1"));
                let (payload, session) = match step {
                    0 => (
                        json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":PROTOCOL_VERSION}})
                            .to_string(),
                        "Mcp-Session-Id: session-1\r\n",
                    ),
                    1 => (String::new(), ""),
                    _ => (
                        json!({"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"t","inputSchema":{"type":"object"}}]}})
                            .to_string(),
                        "",
                    ),
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{}Connection: close\r\n\r\n{}",
                    payload.len(),
                    session,
                    payload
                );
                socket.write_all(response.as_bytes()).unwrap();
            }
            seen
        });

        let config = McpServerConfig::Http {
            name: "remote".into(),
            url: format!("http://{address}/mcp"),
            headers: BTreeMap::new(),
            timeout_ms: Some(5_000),
        };
        let mut client = McpClient::connect(&config).await.unwrap();
        client.initialize().await.unwrap();
        let tools = client.list_tools().await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(server.join().unwrap(), vec![false, true, true]);
    }
}
