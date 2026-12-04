//! Tool registry: host-provided tools, builtin tools and MCP tools share one
//! dispatch path (schema validation -> approval -> execution -> truncation).

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

use crate::config::AgentConfig;
use crate::protocol::{AgentError, ErrorCode, Result};
use crate::provider::CancelToken;

pub mod builtin;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// JSON Schema object describing the arguments.
    #[serde(default = "default_parameters")]
    pub parameters: Value,
}

fn default_parameters() -> Value {
    serde_json::json!({"type": "object", "properties": {}})
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSource {
    Host,
    Builtin,
    Mcp,
}

impl ToolSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            ToolSource::Host => "host",
            ToolSource::Builtin => "builtin",
            ToolSource::Mcp => "mcp",
        }
    }
}

/// Risk classes that require explicit host approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Risk {
    Write,
    Shell,
}

impl Risk {
    pub fn as_str(&self) -> &'static str {
        match self {
            Risk::Write => "write",
            Risk::Shell => "shell",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ApprovalRequest {
    pub tool: String,
    pub risk: Risk,
    pub arguments: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalDecision {
    Allow,
    Deny(String),
}

/// Host approval callback. Called synchronously on the run thread.
pub type ApprovalFn = dyn Fn(&ApprovalRequest) -> ApprovalDecision + Send + Sync;

#[derive(Debug, Clone, Serialize)]
pub struct ToolOutcome {
    pub ok: bool,
    pub content: String,
}

impl ToolOutcome {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            ok: true,
            content: content.into(),
        }
    }

    pub fn error(content: impl Into<String>) -> Self {
        Self {
            ok: false,
            content: content.into(),
        }
    }
}

#[async_trait]
pub trait ToolHandler: Send + Sync {
    async fn call(&self, args: Value) -> ToolOutcome;
}

/// Host tool backed by a closure implemented in the embedding language.
pub struct HostTool<F>(pub F);

#[async_trait]
impl<F> ToolHandler for HostTool<F>
where
    F: Fn(Value) -> std::result::Result<Value, String> + Send + Sync,
{
    async fn call(&self, args: Value) -> ToolOutcome {
        match (self.0)(args) {
            Ok(value) => ToolOutcome::ok(match value {
                Value::String(text) => text,
                other => other.to_string(),
            }),
            Err(message) => ToolOutcome::error(message),
        }
    }
}

struct Entry {
    spec: ToolSpec,
    source: ToolSource,
    risk: Option<Risk>,
    validator: Option<jsonschema::Validator>,
    handler: Arc<dyn ToolHandler>,
}

pub struct ToolRegistry {
    entries: Vec<Entry>,
    approval: Option<Arc<ApprovalFn>>,
    max_chars: usize,
}

impl std::fmt::Debug for ToolRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolRegistry")
            .field("names", &self.names())
            .finish()
    }
}

impl ToolRegistry {
    pub fn new(max_chars: usize) -> Self {
        Self {
            entries: Vec::new(),
            approval: None,
            max_chars,
        }
    }

    pub fn set_approval(&mut self, approval: Option<Arc<ApprovalFn>>) {
        self.approval = approval;
    }

    pub fn names(&self) -> Vec<String> {
        self.entries.iter().map(|e| e.spec.name.clone()).collect()
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.entries.iter().map(|e| e.spec.clone()).collect()
    }

    pub fn register(
        &mut self,
        spec: ToolSpec,
        source: ToolSource,
        risk: Option<Risk>,
        handler: Arc<dyn ToolHandler>,
    ) -> Result<()> {
        validate_name(&spec.name)?;
        if self.entries.iter().any(|e| e.spec.name == spec.name) {
            return Err(AgentError::new(
                ErrorCode::InvalidToolSpec,
                format!("duplicate tool name: {}", spec.name),
            ));
        }
        let validator = jsonschema::validator_for(&spec.parameters).map_err(|e| {
            AgentError::new(
                ErrorCode::InvalidToolSpec,
                format!("invalid parameters schema for {}: {e}", spec.name),
            )
        })?;
        self.entries.push(Entry {
            spec,
            source,
            risk,
            validator: Some(validator),
            handler,
        });
        Ok(())
    }

    pub fn register_host<F>(&mut self, spec: ToolSpec, handler: F) -> Result<()>
    where
        F: Fn(Value) -> std::result::Result<Value, String> + Send + Sync + 'static,
    {
        self.register(spec, ToolSource::Host, None, Arc::new(HostTool(handler)))
    }

    pub fn register_builtin(
        &mut self,
        spec: ToolSpec,
        risk: Option<Risk>,
        handler: Arc<dyn ToolHandler>,
    ) -> Result<()> {
        self.register(spec, ToolSource::Builtin, risk, handler)
    }

    pub fn register_mcp(&mut self, spec: ToolSpec, handler: Arc<dyn ToolHandler>) -> Result<()> {
        // MCP server may expose a name that collides with a builtin tool; keep
        // the first one and skip the duplicate instead of failing startup.
        if self.entries.iter().any(|e| e.spec.name == spec.name) {
            return Ok(());
        }
        // MCP tools follow the same naming and schema rules as host/builtin
        // tools; callers turn these errors into warnings.
        validate_name(&spec.name)?;
        let validator = jsonschema::validator_for(&spec.parameters).map_err(|e| {
            AgentError::new(
                ErrorCode::InvalidToolSpec,
                format!("invalid parameters schema for {}: {e}", spec.name),
            )
        })?;
        self.entries.push(Entry {
            spec,
            source: ToolSource::Mcp,
            risk: None,
            validator: Some(validator),
            handler,
        });
        Ok(())
    }

    pub fn source_of(&self, name: &str) -> Option<ToolSource> {
        self.entries
            .iter()
            .find(|e| e.spec.name == name)
            .map(|e| e.source)
    }

    /// Validate arguments without executing (used by tests and diagnostics).
    pub fn validate_args(&self, name: &str, args: &Value) -> Result<()> {
        let entry = self
            .entries
            .iter()
            .find(|e| e.spec.name == name)
            .ok_or_else(|| {
                AgentError::new(ErrorCode::ToolError, format!("unknown tool: {name}"))
            })?;
        if let Some(validator) = &entry.validator {
            let errors: Vec<String> = validator
                .iter_errors(args)
                .map(|e| format!("{} {}", e.instance_path, e))
                .take(5)
                .collect();
            if !errors.is_empty() {
                return Err(AgentError::new(
                    ErrorCode::InvalidArgs,
                    format!("invalid arguments for {name}: {}", errors.join("; ")),
                ));
            }
        }
        Ok(())
    }

    pub fn approval(&self) -> Option<Arc<ApprovalFn>> {
        self.approval.clone()
    }

    pub fn max_chars(&self) -> usize {
        self.max_chars
    }

    /// Validate args and resolve the handler while holding the registry lock.
    /// No host callback is invoked here, so bindings may safely hold a lock
    /// around this call.
    pub fn prepare(&self, name: &str, args: &Value) -> Prepared {
        let Some(entry) = self.entries.iter().find(|e| e.spec.name == name) else {
            return Prepared::Failed(
                ToolOutcome::error(format!("unknown tool: {name}")),
                ToolSource::Host,
            );
        };
        if let Some(validator) = &entry.validator {
            let errors: Vec<String> = validator
                .iter_errors(args)
                .map(|e| format!("{} {}", e.instance_path, e))
                .take(5)
                .collect();
            if !errors.is_empty() {
                return Prepared::Failed(
                    ToolOutcome::error(format!("参数校验失败（{name}）：{}", errors.join("; "))),
                    entry.source,
                );
            }
        }
        Prepared::Ready(PreparedTool {
            handler: entry.handler.clone(),
            risk: entry.risk,
            source: entry.source,
        })
    }

    /// Approval + execution. Never call this while holding the registry lock.
    pub async fn invoke(
        prepared: PreparedTool,
        name: &str,
        args: Value,
        approval: Option<&Arc<ApprovalFn>>,
        max_chars: usize,
    ) -> (ToolOutcome, ToolSource) {
        if let Some(risk) = prepared.risk {
            let request = ApprovalRequest {
                tool: name.to_string(),
                risk,
                arguments: args.clone(),
            };
            match approval.map(|f| f(&request)) {
                Some(ApprovalDecision::Allow) => {}
                Some(ApprovalDecision::Deny(reason)) => {
                    return (
                        ToolOutcome::error(if reason.trim().is_empty() {
                            "工具调用被宿主拒绝：未提供理由".to_string()
                        } else {
                            format!("工具调用被宿主拒绝：{reason}")
                        }),
                        prepared.source,
                    );
                }
                None => {
                    return (
                        ToolOutcome::error(format!(
                            "工具调用被宿主拒绝：未注册审批回调，{} 默认禁止",
                            risk.as_str()
                        )),
                        prepared.source,
                    );
                }
            }
        }

        let mut outcome = prepared.handler.call(args).await;
        outcome.content = truncate(&outcome.content, max_chars);
        (outcome, prepared.source)
    }

    /// Full dispatch used by tests and simple callers. Tool failures are
    /// returned as `ok = false` outcomes so the model can see and correct them.
    pub async fn execute(&self, name: &str, args: Value) -> (ToolOutcome, ToolSource) {
        match self.prepare(name, &args) {
            Prepared::Failed(outcome, source) => (outcome, source),
            Prepared::Ready(prepared) => {
                Self::invoke(prepared, name, args, self.approval.as_ref(), self.max_chars).await
            }
        }
    }
}

pub struct PreparedTool {
    handler: Arc<dyn ToolHandler>,
    risk: Option<Risk>,
    source: ToolSource,
}

pub enum Prepared {
    Ready(PreparedTool),
    Failed(ToolOutcome, ToolSource),
}

fn validate_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if valid {
        Ok(())
    } else {
        Err(AgentError::new(
            ErrorCode::InvalidToolSpec,
            format!("invalid tool name: {name:?} (expected [A-Za-z0-9_-]{{1,64}})"),
        ))
    }
}

/// Truncate on a UTF-8 boundary and tell the model how much was dropped.
pub fn truncate(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(64);
    let mut out: String = text.chars().take(keep).collect();
    out.push_str(&format!("\n…（输出已截断，原始长度 {total} 字符）"));
    out
}

/// Build the default toolset for a config (no-op when disabled).
pub fn register_builtin_tools(
    registry: &mut ToolRegistry,
    config: &AgentConfig,
    cancel: CancelToken,
) -> Result<()> {
    if !config.tools.builtin {
        return Ok(());
    }
    let Some(root) = config.workspace() else {
        return Ok(());
    };
    builtin::register(registry, root, config, cancel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spec(name: &str, schema: Value) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: "test".into(),
            parameters: schema,
        }
    }

    struct Stub;

    #[async_trait]
    impl ToolHandler for Stub {
        async fn call(&self, _args: Value) -> ToolOutcome {
            ToolOutcome::ok("ok")
        }
    }

    fn registry() -> ToolRegistry {
        let mut registry = ToolRegistry::new(10_000);
        registry
            .register_host(
                spec("echo", json!({"type":"object","required":["text"],"properties":{"text":{"type":"string"}}})),
                |args| Ok(json!(args["text"])),
            )
            .unwrap();
        registry
    }

    #[tokio::test]
    async fn executes_host_tool() {
        let registry = registry();
        let (outcome, source) = registry.execute("echo", json!({"text":"hi"})).await;
        assert!(outcome.ok);
        assert_eq!(outcome.content, "hi");
        assert_eq!(source, ToolSource::Host);
    }

    #[tokio::test]
    async fn invalid_arguments_are_reported_not_panicked() {
        let registry = registry();
        let (outcome, _) = registry.execute("echo", json!({"text": 1})).await;
        assert!(!outcome.ok);
        assert!(outcome.content.contains("参数校验失败"));
    }

    #[tokio::test]
    async fn unknown_tool_is_an_error_outcome() {
        let registry = registry();
        let (outcome, _) = registry.execute("nope", json!({})).await;
        assert!(!outcome.ok);
        assert!(outcome.content.contains("unknown tool"));
    }

    #[tokio::test]
    async fn rejects_duplicate_and_invalid_names() {
        let mut registry = registry();
        assert!(registry
            .register_host(spec("echo", json!({"type":"object"})), |_| Ok(json!(null)))
            .is_err());
        assert!(registry
            .register_host(spec("bad name!", json!({"type":"object"})), |_| Ok(json!(
                null
            )))
            .is_err());
    }

    #[test]
    fn truncates_multibyte_text_on_char_boundary() {
        let text = "中文".repeat(50);
        let out = truncate(&text, 40);
        assert!(out.chars().count() < 50);
        assert!(out.contains("已截断"));
    }

    #[tokio::test]
    async fn write_tool_requires_approval_and_denies_by_default() {
        let mut registry = ToolRegistry::new(1000);
        registry
            .register(
                spec("w", json!({"type":"object"})),
                ToolSource::Builtin,
                Some(Risk::Write),
                Arc::new(Stub),
            )
            .unwrap();
        let (outcome, _) = registry.execute("w", json!({})).await;
        assert!(!outcome.ok);
        assert!(outcome.content.contains("默认禁止"));
    }

    #[test]
    fn mcp_tool_name_over_limit_is_rejected() {
        let mut registry = ToolRegistry::new(1000);
        let long = "a".repeat(65);
        let error = registry
            .register_mcp(spec(&long, json!({"type": "object"})), Arc::new(Stub))
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidToolSpec);
    }

    #[test]
    fn mcp_tool_with_invalid_schema_is_rejected() {
        let mut registry = ToolRegistry::new(1000);
        let error = registry
            .register_mcp(
                spec(
                    "mcp__s__t",
                    json!({"type": "object", "required": "not-an-array"}),
                ),
                Arc::new(Stub),
            )
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidToolSpec);
    }

    #[tokio::test]
    async fn approval_can_grant_access() {
        let mut registry = ToolRegistry::new(1000);
        registry.set_approval(Some(Arc::new(|_req: &ApprovalRequest| {
            ApprovalDecision::Allow
        })));
        registry
            .register(
                spec("w", json!({"type":"object"})),
                ToolSource::Builtin,
                Some(Risk::Write),
                Arc::new(Stub),
            )
            .unwrap();
        let (outcome, _) = registry.execute("w", json!({})).await;
        assert!(outcome.ok);
    }
}
