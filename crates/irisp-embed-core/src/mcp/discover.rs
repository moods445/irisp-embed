//! `.agents/mcp.json` discovery.
//!
//! Shape (Claude/opencode compatible):
//! ```json
//! {"mcpServers": {
//!   "local": {"command": "npx", "args": ["-y", "pkg"], "env": {"K": "V"}},
//!   "remote": {"url": "https://host/mcp", "headers": {"Authorization": "Bearer ..."}}
//! }}
//! ```
//!
//! Both `timeout_ms` and `timeoutMs` are accepted, matching `AgentConfig`.

use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::config::McpServerConfig;

const MAX_ANCESTORS: usize = 4;

pub fn load_discovered(workspace: Option<&Path>) -> Vec<McpServerConfig> {
    let mut files: Vec<PathBuf> = Vec::new();
    if let Some(root) = workspace {
        let mut dir = Some(root.canonicalize().unwrap_or_else(|_| root.to_path_buf()));
        let mut depth = 0;
        while let Some(current) = dir {
            files.push(current.join(".agents").join("mcp.json"));
            if depth >= MAX_ANCESTORS {
                break;
            }
            depth += 1;
            dir = current.parent().map(Path::to_path_buf);
        }
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        files.push(PathBuf::from(home).join(".agents").join("mcp.json"));
    }

    let mut servers: Vec<McpServerConfig> = Vec::new();
    for file in files {
        for server in read_file(&file) {
            if !servers.iter().any(|s| s.name() == server.name()) {
                servers.push(server);
            }
        }
    }
    servers
}

fn read_file(path: &Path) -> Vec<McpServerConfig> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let Some(map) = value
        .get("mcpServers")
        .or_else(|| value.get("mcp_servers"))
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    map.iter()
        .filter_map(|(name, spec)| parse_server(name, spec))
        .collect()
}

fn parse_server(name: &str, spec: &Value) -> Option<McpServerConfig> {
    if let Some(url) = spec.get("url").and_then(Value::as_str) {
        let mut headers = BTreeMap::new();
        if let Some(map) = spec.get("headers").and_then(Value::as_object) {
            for (key, value) in map {
                if let Some(text) = value.as_str() {
                    headers.insert(key.clone(), text.to_string());
                }
            }
        }
        return Some(McpServerConfig::Http {
            name: name.to_string(),
            url: url.to_string(),
            headers,
            timeout_ms: timeout_ms(spec),
        });
    }
    let command = spec.get("command").and_then(Value::as_str)?;
    let args = spec
        .get("args")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let mut env = BTreeMap::new();
    if let Some(map) = spec.get("env").and_then(Value::as_object) {
        for (key, value) in map {
            let text = match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            env.insert(key.clone(), text);
        }
    }
    Some(McpServerConfig::Stdio {
        name: name.to_string(),
        command: command.to_string(),
        args,
        env,
        cwd: spec.get("cwd").and_then(Value::as_str).map(str::to_string),
        timeout_ms: timeout_ms(spec),
    })
}

/// Discovered files follow the same key style as `AgentConfig`, which accepts
/// both `timeout_ms` and camelCase `timeoutMs`.
fn timeout_ms(spec: &Value) -> Option<u64> {
    spec.get("timeout_ms")
        .or_else(|| spec.get("timeoutMs"))
        .and_then(Value::as_u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_stdio_and_http_entries() {
        let stdio = parse_server(
            "local",
            &json!({"command":"npx","args":["-y","x"],"env":{"A":1}}),
        )
        .unwrap();
        match stdio {
            McpServerConfig::Stdio { args, env, .. } => {
                assert_eq!(args, vec!["-y".to_string(), "x".to_string()]);
                assert_eq!(env.get("A").map(String::as_str), Some("1"));
            }
            _ => panic!("expected stdio"),
        }

        let http = parse_server(
            "remote",
            &json!({"url":"https://x/mcp","headers":{"A":"b"}}),
        )
        .unwrap();
        match http {
            McpServerConfig::Http { headers, .. } => {
                assert_eq!(headers.get("A").map(String::as_str), Some("b"));
            }
            _ => panic!("expected http"),
        }
    }

    #[test]
    fn ignores_entries_without_command_or_url() {
        assert!(parse_server("bad", &json!({"foo": 1})).is_none());
    }

    #[test]
    fn parses_camel_case_timeout() {
        let snake = parse_server("local", &json!({"command": "x", "timeout_ms": 1000})).unwrap();
        let camel = parse_server("local", &json!({"command": "x", "timeoutMs": 1000})).unwrap();
        let timeout = |config: &McpServerConfig| match config {
            McpServerConfig::Stdio { timeout_ms, .. }
            | McpServerConfig::Http { timeout_ms, .. } => *timeout_ms,
        };
        assert_eq!(timeout(&snake), Some(1000));
        assert_eq!(timeout(&camel), Some(1000));
    }
}
