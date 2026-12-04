//! MCP client integration: connect servers, expose their tools to the agent.

pub mod client;
pub mod discover;

use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::Mutex;

pub use client::{McpClient, McpTool};

use crate::config::McpServerConfig;
use crate::protocol::{AgentError, Result};
use crate::tools::{ToolHandler, ToolOutcome, ToolRegistry, ToolSpec};

pub struct McpConnection {
    pub server: String,
    pub client: Arc<Mutex<McpClient>>,
    pub tools: Vec<McpTool>,
}

pub struct McpManager {
    pub connections: Vec<McpConnection>,
    pub warnings: Vec<AgentError>,
}

impl McpManager {
    pub async fn connect(servers: &[McpServerConfig]) -> Self {
        let mut connections = Vec::new();
        let mut warnings = Vec::new();
        for config in servers {
            match Self::connect_one(config).await {
                Ok(connection) => connections.push(connection),
                Err(error) => warnings.push(error),
            }
        }
        Self {
            connections,
            warnings,
        }
    }

    async fn connect_one(config: &McpServerConfig) -> Result<McpConnection> {
        let name = config.name().to_string();
        let mut client = McpClient::connect(config).await?;
        client.initialize().await?;
        let tools = client.list_tools().await?;
        Ok(McpConnection {
            server: name,
            client: Arc::new(Mutex::new(client)),
            tools,
        })
    }

    /// Register every MCP tool as `mcp__<server>__<tool>`.
    ///
    /// Tools whose name or schema is invalid are skipped and surfaced as
    /// warnings instead of aborting startup or silently disabling validation.
    pub fn register_into(&mut self, registry: &mut ToolRegistry) -> Result<()> {
        for connection in &self.connections {
            for tool in &connection.tools {
                let name = format!(
                    "mcp__{}__{}",
                    sanitize(&connection.server),
                    sanitize(&tool.name)
                );
                let spec = ToolSpec {
                    name,
                    description: tool.description.clone(),
                    parameters: tool.input_schema.clone(),
                };
                let handler = Arc::new(McpToolHandler {
                    client: connection.client.clone(),
                    tool: tool.name.clone(),
                    server: connection.server.clone(),
                });
                if let Err(error) = registry.register_mcp(spec, handler) {
                    self.warnings.push(error);
                }
            }
        }
        Ok(())
    }
}

struct McpToolHandler {
    client: Arc<Mutex<McpClient>>,
    tool: String,
    server: String,
}

#[async_trait]
impl ToolHandler for McpToolHandler {
    async fn call(&self, args: Value) -> ToolOutcome {
        let mut client = self.client.lock().await;
        match client.call_tool(&self.tool, args).await {
            Ok(result) => ToolOutcome {
                ok: result.ok,
                content: result.content,
            },
            Err(error) => ToolOutcome::error(format!("[{0}] {1}", self.server, error.message)),
        }
    }
}

fn sanitize(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "server".to_string()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::sanitize;

    #[test]
    fn sanitizes_tool_names_for_the_model() {
        assert_eq!(sanitize("my.server/tool"), "my_server_tool");
        assert_eq!(sanitize("ok-name_1"), "ok-name_1");
    }
}
