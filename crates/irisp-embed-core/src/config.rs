//! Host-provided configuration. Everything the core needs arrives through this
//! struct (or JSON with the same shape). The single exception is MCP discovery:
//! when `mcp.discover` is true, `.agents/mcp.json` files are read from the
//! workspace ancestors and from `$HOME`/`%USERPROFILE%`. Set
//! `mcp.discover = false` to keep the core fully host-driven.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;

use crate::protocol::{AgentError, Result};

pub const DEFAULT_MAX_TURNS: u32 = 8;
pub const DEFAULT_TIMEOUT_MS: u64 = 180_000;
pub const DEFAULT_SHELL_TIMEOUT_MS: u64 = 30_000;
pub const DEFAULT_MAX_RESULT_CHARS: usize = 20_000;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    /// OpenAI-compatible base URL, e.g. `http://127.0.0.1:8080/v1`.
    #[serde(alias = "baseUrl")]
    pub base_url: String,
    pub model: String,
    /// Empty means "send no Authorization header" (local servers).
    #[serde(default, alias = "apiKey")]
    pub api_key: String,
    #[serde(default, alias = "maxTokens")]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default, alias = "timeoutMs")]
    pub timeout_ms: Option<u64>,
    #[serde(default, alias = "maxTurns")]
    pub max_turns: Option<u32>,
    #[serde(default, alias = "systemPrompt")]
    pub system_prompt: Option<String>,
    /// Send `stream_options: {"include_usage": true}`. Enabled by default; turn
    /// it off for OpenAI-compatible servers that reject the field with a 400.
    #[serde(default, alias = "sendStreamOptions")]
    pub send_stream_options: Option<bool>,
    /// Required for builtin file/shell tools; also used to look for `.agents/mcp.json`.
    #[serde(default, alias = "workspaceRoot")]
    pub workspace_root: Option<String>,
    #[serde(default)]
    pub tools: ToolSettings,
    #[serde(default)]
    pub mcp: McpSettings,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSettings {
    /// Register the builtin file/shell toolset.
    #[serde(default = "default_true")]
    pub builtin: bool,
    #[serde(default, alias = "shellTimeoutMs")]
    pub shell_timeout_ms: Option<u64>,
    #[serde(default, alias = "maxResultChars")]
    pub max_result_chars: Option<usize>,
    /// Extra folders the builtin tools may touch, in addition to the workspace.
    #[serde(default, alias = "allowedPaths")]
    pub allowed_paths: Vec<String>,
}

impl Default for ToolSettings {
    fn default() -> Self {
        Self {
            builtin: true,
            shell_timeout_ms: None,
            max_result_chars: None,
            allowed_paths: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpSettings {
    /// Look for `.agents/mcp.json` in the workspace and its ancestors.
    #[serde(default = "default_true")]
    pub discover: bool,
    #[serde(default)]
    pub servers: Vec<McpServerConfig>,
}

impl Default for McpSettings {
    fn default() -> Self {
        Self {
            discover: true,
            servers: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "lowercase")]
pub enum McpServerConfig {
    Stdio {
        name: String,
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default, alias = "timeoutMs")]
        timeout_ms: Option<u64>,
    },
    Http {
        name: String,
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
        #[serde(default, alias = "timeoutMs")]
        timeout_ms: Option<u64>,
    },
}

impl McpServerConfig {
    pub fn name(&self) -> &str {
        match self {
            McpServerConfig::Stdio { name, .. } | McpServerConfig::Http { name, .. } => name,
        }
    }
}

impl AgentConfig {
    pub fn from_json(json: &str) -> Result<Self> {
        let config: AgentConfig = serde_json::from_str(json)
            .map_err(|e| AgentError::config(format!("invalid config json: {e}")))?;
        config.validate()?;
        Ok(config)
    }

    pub fn from_value(value: serde_json::Value) -> Result<Self> {
        let config: AgentConfig = serde_json::from_value(value)
            .map_err(|e| AgentError::config(format!("invalid config: {e}")))?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        if self.model.trim().is_empty() {
            return Err(AgentError::config("model must not be empty"));
        }
        let url = url::Url::parse(self.base_url.trim())
            .map_err(|e| AgentError::config(format!("base_url is not a valid URL: {e}")))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(AgentError::config("base_url must use http or https scheme"));
        }
        if let Some(t) = self.temperature {
            if !(0.0..=2.0).contains(&t) {
                return Err(AgentError::config("temperature must be within 0..=2"));
            }
        }
        if let Some(turns) = self.max_turns {
            if turns == 0 || turns > 100 {
                return Err(AgentError::config("max_turns must be within 1..=100"));
            }
        }
        for server in &self.mcp.servers {
            if server.name().trim().is_empty() {
                return Err(AgentError::config("mcp server name must not be empty"));
            }
        }
        Ok(())
    }

    pub fn max_turns(&self) -> u32 {
        self.max_turns.unwrap_or(DEFAULT_MAX_TURNS).max(1)
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS).max(1_000))
    }

    pub fn send_stream_options(&self) -> bool {
        self.send_stream_options.unwrap_or(true)
    }

    pub fn shell_timeout(&self) -> Duration {
        Duration::from_millis(
            self.tools
                .shell_timeout_ms
                .unwrap_or(DEFAULT_SHELL_TIMEOUT_MS)
                .max(100),
        )
    }

    pub fn max_result_chars(&self) -> usize {
        self.tools
            .max_result_chars
            .unwrap_or(DEFAULT_MAX_RESULT_CHARS)
            .max(200)
    }

    pub fn workspace(&self) -> Option<std::path::PathBuf> {
        self.workspace_root
            .as_ref()
            .filter(|p| !p.trim().is_empty())
            .map(std::path::PathBuf::from)
    }

    pub fn merged_servers(&self) -> Vec<McpServerConfig> {
        let mut servers = self.mcp.servers.clone();
        if self.mcp.discover {
            for discovered in crate::mcp::discover::load_discovered(self.workspace().as_deref()) {
                let duplicate = servers
                    .iter()
                    .any(|existing| existing.name() == discovered.name());
                if !duplicate {
                    servers.push(discovered);
                }
            }
        }
        servers
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> AgentConfig {
        AgentConfig {
            base_url: "http://127.0.0.1:9/v1".into(),
            model: "m".into(),
            api_key: String::new(),
            max_tokens: None,
            temperature: None,
            timeout_ms: None,
            max_turns: None,
            system_prompt: None,
            send_stream_options: None,
            workspace_root: None,
            tools: ToolSettings::default(),
            mcp: McpSettings::default(),
        }
    }

    #[test]
    fn accepts_camel_case_aliases() {
        let cfg = AgentConfig::from_json(
            r#"{"baseUrl":"http://x/v1","model":"m","apiKey":"k","maxTurns":3}"#,
        )
        .expect("valid");
        assert_eq!(cfg.base_url, "http://x/v1");
        assert_eq!(cfg.api_key, "k");
        assert_eq!(cfg.max_turns(), 3);
    }

    #[test]
    fn rejects_bad_base_url() {
        let mut cfg = base();
        cfg.base_url = "ftp://x".into();
        assert_eq!(
            cfg.validate().unwrap_err().code,
            crate::protocol::ErrorCode::InvalidConfig
        );
    }

    #[test]
    fn rejects_out_of_range_turn_limit() {
        let mut cfg = base();
        cfg.max_turns = Some(0);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn applies_defaults() {
        let cfg = base();
        assert_eq!(cfg.max_turns(), DEFAULT_MAX_TURNS);
        assert_eq!(cfg.timeout(), Duration::from_millis(DEFAULT_TIMEOUT_MS));
        assert!(cfg.tools.builtin);
        assert!(cfg.send_stream_options());
    }

    #[test]
    fn accepts_camel_case_stream_options_switch() {
        let cfg = AgentConfig::from_json(
            r#"{"base_url":"http://x/v1","model":"m","sendStreamOptions":false}"#,
        )
        .expect("valid");
        assert!(!cfg.send_stream_options());
    }

    #[test]
    fn discover_false_does_not_read_mcp_files() {
        let workspace =
            std::env::temp_dir().join(format!("irisp-embed-discover-off-{}", std::process::id()));
        std::fs::create_dir_all(workspace.join(".agents")).unwrap();
        std::fs::write(
            workspace.join(".agents/mcp.json"),
            r#"{"mcpServers":{"local":{"command":"python3"}}}"#,
        )
        .unwrap();
        let mut cfg = base();
        cfg.workspace_root = Some(workspace.to_string_lossy().to_string());
        cfg.mcp.discover = false;
        assert!(cfg.merged_servers().is_empty());
    }
}
