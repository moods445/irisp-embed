//! Builtin agent toolset: read_file / write_file / list_dir / glob / grep / shell.
//!
//! Every path is resolved inside the configured workspace (plus explicit
//! `tools.allowed_paths`). Writes and shell execution require an approval
//! callback; without one they are denied.

use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::{Risk, ToolHandler, ToolOutcome, ToolRegistry, ToolSpec};
use crate::config::AgentConfig;
use crate::protocol::Result;
use crate::provider::{is_cancelled, CancelToken};

const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    ".next",
    "__pycache__",
    ".venv",
    ".cache",
];

struct FsContext {
    root: PathBuf,
    allowed: Vec<PathBuf>,
    shell_timeout: Duration,
    /// Shared with the agent run; long scans poll it so cancel() is responsive.
    cancel: CancelToken,
}

pub fn register(
    registry: &mut ToolRegistry,
    root: PathBuf,
    config: &AgentConfig,
    cancel: CancelToken,
) -> Result<()> {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let allowed = config
        .tools
        .allowed_paths
        .iter()
        .map(|p| {
            let path = PathBuf::from(p);
            path.canonicalize().unwrap_or(path)
        })
        .collect();
    let ctx = Arc::new(FsContext {
        root,
        allowed,
        shell_timeout: config.shell_timeout(),
        cancel,
    });

    registry.register_builtin(read_spec(), None, Arc::new(ReadFile(ctx.clone())))?;
    registry.register_builtin(
        write_spec(),
        Some(Risk::Write),
        Arc::new(WriteFile(ctx.clone())),
    )?;
    registry.register_builtin(list_spec(), None, Arc::new(ListDir(ctx.clone())))?;
    registry.register_builtin(glob_spec(), None, Arc::new(GlobTool(ctx.clone())))?;
    registry.register_builtin(grep_spec(), None, Arc::new(GrepTool(ctx.clone())))?;
    registry.register_builtin(shell_spec(), Some(Risk::Shell), Arc::new(Shell(ctx)))?;
    Ok(())
}

fn read_spec() -> ToolSpec {
    raw_spec(
        "read_file",
        "读取工作区内的文本文件。默认从第 1 行开始读 2000 行。",
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "相对工作区的路径，或工作区内的绝对路径"},
                "offset": {"type": "integer", "minimum": 1, "description": "起始行号（从 1 开始）"},
                "limit": {"type": "integer", "minimum": 1, "description": "最多读取行数，默认 2000"}
            },
            "required": ["path"]
        }),
    )
}

fn write_spec() -> ToolSpec {
    raw_spec(
        "write_file",
        "写入（覆盖）工作区内的文本文件，自动创建父目录。需要宿主审批。",
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "content": {"type": "string"}
            },
            "required": ["path", "content"]
        }),
    )
}

fn list_spec() -> ToolSpec {
    raw_spec(
        "list_dir",
        "列出目录内容，目录名以 / 结尾。",
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "相对工作区的目录，默认工作区根目录"}
            }
        }),
    )
}

fn glob_spec() -> ToolSpec {
    raw_spec(
        "glob",
        "按 glob 模式（如 **/*.rs、src/**/*.ts）查找文件，返回相对工作区的路径。",
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string"},
                "limit": {"type": "integer", "minimum": 1}
            },
            "required": ["pattern"]
        }),
    )
}

fn grep_spec() -> ToolSpec {
    raw_spec(
        "grep",
        "按正则表达式搜索文件内容，返回 `路径:行号: 内容`。",
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Rust regex 语法"},
                "path": {"type": "string", "description": "搜索目录，默认工作区根目录"},
                "glob": {"type": "string", "description": "只搜索匹配该 glob 的文件，如 **/*.rs"},
                "case_sensitive": {"type": "boolean"},
                "max_matches": {"type": "integer", "minimum": 1}
            },
            "required": ["pattern"]
        }),
    )
}

fn shell_spec() -> ToolSpec {
    raw_spec(
        "shell",
        "在工作区内执行 shell 命令，返回退出码、stdout 与 stderr。需要宿主审批。",
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string"},
                "cwd": {"type": "string", "description": "相对工作区的执行目录"},
                "timeout_ms": {"type": "integer", "minimum": 100}
            },
            "required": ["command"]
        }),
    )
}

fn raw_spec(name: &str, description: &str, parameters: Value) -> ToolSpec {
    ToolSpec {
        name: name.to_string(),
        description: description.to_string(),
        parameters,
    }
}

/// Lexically normalise a path (resolves `.` and `..` without touching disk).
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn canonicalize_partial(path: &Path) -> PathBuf {
    if let Ok(real) = path.canonicalize() {
        return real;
    }
    let mut existing = path.to_path_buf();
    let mut tail = Vec::new();
    while let Some(parent) = existing.parent() {
        if let Some(name) = existing.file_name() {
            tail.push(name.to_os_string());
        }
        existing = parent.to_path_buf();
        if let Ok(real) = existing.canonicalize() {
            let mut result = real;
            for name in tail.iter().rev() {
                result.push(name);
            }
            return result;
        }
        if existing.parent().is_none() {
            break;
        }
    }
    path.to_path_buf()
}

fn is_inside(ctx: &FsContext, resolved: &Path) -> bool {
    resolved.starts_with(&ctx.root)
        || ctx
            .allowed
            .iter()
            .any(|allowed| resolved.starts_with(allowed))
}

fn resolve(ctx: &FsContext, requested: &str) -> std::result::Result<PathBuf, String> {
    let requested = requested.trim();
    if requested.is_empty() {
        return Err("path 不能为空".into());
    }
    let raw = Path::new(requested);
    let candidate = if raw.is_absolute() {
        normalize(raw)
    } else {
        normalize(&ctx.root.join(raw))
    };
    let resolved = canonicalize_partial(&candidate);
    if !is_inside(ctx, &resolved) {
        return Err(format!("路径超出工作区范围：{requested}"));
    }
    Ok(candidate)
}

/// Validate a glob pattern lexically so it cannot reach outside the workspace.
fn glob_pattern(pattern: &str) -> std::result::Result<PathBuf, String> {
    let raw = Path::new(pattern);
    if raw.is_absolute() {
        return Err("glob 模式必须是相对工作区的路径".into());
    }
    let normalized = normalize(raw);
    if normalized.as_os_str().is_empty() {
        return Err("pattern 不能为空".into());
    }
    let escapes = normalized.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    });
    if escapes {
        return Err("glob 模式超出工作区范围".into());
    }
    Ok(normalized)
}

fn display(ctx: &FsContext, path: &Path) -> String {
    path.strip_prefix(&ctx.root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn arg_str(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(|s| s.to_string())
}

fn arg_u64(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(Value::as_u64)
}

struct ReadFile(Arc<FsContext>);

#[async_trait]
impl ToolHandler for ReadFile {
    async fn call(&self, args: Value) -> ToolOutcome {
        let Some(path) = arg_str(&args, "path") else {
            return ToolOutcome::error("缺少参数 path");
        };
        let path = match resolve(&self.0, &path) {
            Ok(p) => p,
            Err(e) => return ToolOutcome::error(e),
        };
        let bytes = match tokio::fs::read(&path).await {
            Ok(b) => b,
            Err(e) => return ToolOutcome::error(format!("读取失败：{e}")),
        };
        if bytes.len() > 4 * 1024 * 1024 {
            return ToolOutcome::error("文件超过 4MB，拒绝读取，请改用 grep 或缩小范围");
        }
        let text = String::from_utf8_lossy(&bytes);
        let offset = arg_u64(&args, "offset").unwrap_or(1).max(1) as usize;
        let limit = arg_u64(&args, "limit").unwrap_or(2000).max(1) as usize;
        let lines: Vec<&str> = text.lines().collect();
        let total = lines.len();
        let start = (offset - 1).min(total);
        // `limit` comes from the model and may be near usize::MAX; saturate so
        // the slice bounds cannot overflow.
        let end = start.saturating_add(limit).min(total);
        let body = lines[start..end].join("\n");
        let mut out = format!(
            "{}（第 {}..{} 行，共 {} 行）\n{}",
            display(&self.0, &path),
            if start < end { start + 1 } else { 0 },
            end,
            total,
            body
        );
        if end < total {
            out.push_str(&format!("\n…（还有 {} 行未显示）", total - end));
        }
        ToolOutcome::ok(out)
    }
}

struct WriteFile(Arc<FsContext>);

#[async_trait]
impl ToolHandler for WriteFile {
    async fn call(&self, args: Value) -> ToolOutcome {
        let (Some(path), Some(content)) = (arg_str(&args, "path"), arg_str(&args, "content"))
        else {
            return ToolOutcome::error("缺少参数 path 或 content");
        };
        let path = match resolve(&self.0, &path) {
            Ok(p) => p,
            Err(e) => return ToolOutcome::error(e),
        };
        if let Some(parent) = path.parent() {
            if let Err(e) = tokio::fs::create_dir_all(parent).await {
                return ToolOutcome::error(format!("创建目录失败：{e}"));
            }
        }
        match tokio::fs::write(&path, content.as_bytes()).await {
            Ok(()) => ToolOutcome::ok(format!(
                "已写入 {} 字节到 {}",
                content.len(),
                display(&self.0, &path)
            )),
            Err(e) => ToolOutcome::error(format!("写入失败：{e}")),
        }
    }
}

struct ListDir(Arc<FsContext>);

#[async_trait]
impl ToolHandler for ListDir {
    async fn call(&self, args: Value) -> ToolOutcome {
        let requested = arg_str(&args, "path").unwrap_or_else(|| ".".to_string());
        let dir = match resolve(&self.0, &requested) {
            Ok(p) => p,
            Err(e) => return ToolOutcome::error(e),
        };
        let mut entries = match tokio::fs::read_dir(&dir).await {
            Ok(entries) => entries,
            Err(e) => return ToolOutcome::error(format!("列目录失败：{e}")),
        };
        let mut names = Vec::new();
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name().to_string_lossy().to_string();
            let is_dir = entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false);
            names.push(if is_dir { format!("{name}/") } else { name });
            if names.len() >= 1000 {
                break;
            }
        }
        names.sort();
        if names.is_empty() {
            ToolOutcome::ok(format!("{}（空目录）", display(&self.0, &dir)))
        } else {
            ToolOutcome::ok(format!(
                "{}：\n{}",
                display(&self.0, &dir),
                names.join("\n")
            ))
        }
    }
}

struct GlobTool(Arc<FsContext>);

#[async_trait]
impl ToolHandler for GlobTool {
    async fn call(&self, args: Value) -> ToolOutcome {
        let Some(pattern) = arg_str(&args, "pattern") else {
            return ToolOutcome::error("缺少参数 pattern");
        };
        let limit = arg_u64(&args, "limit").unwrap_or(500).max(1) as usize;
        let pattern_path = match glob_pattern(&pattern) {
            Ok(path) => path,
            Err(message) => return ToolOutcome::error(format!("{message}：{pattern}")),
        };
        let absolute = self.0.root.join(&pattern_path);
        let absolute = absolute.to_string_lossy().to_string();
        let ctx = self.0.clone();
        // Directory walking is blocking; keep it off the tokio worker so other
        // runs (and cancellation) stay responsive.
        let scanned = tokio::task::spawn_blocking(move || glob_scan(&ctx, &absolute, limit)).await;
        let (found, truncated) = match scanned {
            Ok(Ok((_, _, true))) => return ToolOutcome::error("工具执行已取消"),
            Ok(Ok((found, truncated, false))) => (found, truncated),
            Ok(Err(message)) => return ToolOutcome::error(message),
            Err(error) => return ToolOutcome::error(format!("glob 任务失败：{error}")),
        };
        if found.is_empty() {
            return ToolOutcome::ok(format!("没有匹配 {pattern} 的文件"));
        }
        let mut out = found.join("\n");
        if truncated {
            out.push_str("\n…（结果已截断）");
        }
        ToolOutcome::ok(out)
    }
}

fn glob_scan(
    ctx: &FsContext,
    absolute: &str,
    limit: usize,
) -> std::result::Result<(Vec<String>, bool, bool), String> {
    let paths = glob::glob(absolute).map_err(|e| format!("glob 模式无效：{e}"))?;
    let mut found = Vec::new();
    let mut cancelled = false;
    for path in paths.filter_map(|p| p.ok()) {
        if is_cancelled(&ctx.cancel) {
            cancelled = true;
            break;
        }
        if !path.is_file() {
            continue;
        }
        // `**` never escapes the workspace, but symlinked directories can;
        // re-check the resolved location before listing anything.
        if !is_inside(ctx, &canonicalize_partial(&path)) {
            continue;
        }
        if path.components().any(|c| {
            SKIP_DIRS
                .iter()
                .any(|skip| c.as_os_str().to_string_lossy() == *skip)
        }) {
            continue;
        }
        found.push(display(ctx, &path));
        if found.len() > limit {
            break;
        }
    }
    found.sort();
    found.dedup();
    let truncated = found.len() > limit;
    found.truncate(limit);
    Ok((found, truncated, cancelled))
}

struct GrepTool(Arc<FsContext>);

#[async_trait]
impl ToolHandler for GrepTool {
    async fn call(&self, args: Value) -> ToolOutcome {
        let Some(pattern) = arg_str(&args, "pattern") else {
            return ToolOutcome::error("缺少参数 pattern");
        };
        let case_sensitive = args
            .get("case_sensitive")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let mut builder = regex::RegexBuilder::new(&pattern);
        builder.case_insensitive(!case_sensitive);
        let regex = match builder.build() {
            Ok(r) => r,
            Err(e) => return ToolOutcome::error(format!("正则无效：{e}")),
        };
        let search_root = match arg_str(&args, "path") {
            Some(path) => match resolve(&self.0, &path) {
                Ok(p) => p,
                Err(e) => return ToolOutcome::error(e),
            },
            None => self.0.root.clone(),
        };
        let file_glob = arg_str(&args, "glob").and_then(|g| glob::Pattern::new(&g).ok());
        let max_matches = arg_u64(&args, "max_matches").unwrap_or(200).max(1) as usize;

        let ctx = self.0.clone();
        // Blocking filesystem scan; run it on the blocking pool instead of a
        // tokio worker thread.
        let scanned = tokio::task::spawn_blocking(move || {
            grep_scan(&ctx, &regex, &search_root, file_glob.as_ref(), max_matches)
        })
        .await;
        let matches = match scanned {
            Ok((_, true)) => return ToolOutcome::error("工具执行已取消"),
            Ok((matches, false)) => matches,
            Err(error) => return ToolOutcome::error(format!("grep 任务失败：{error}")),
        };
        if matches.is_empty() {
            return ToolOutcome::ok(format!("没有匹配 {pattern} 的内容"));
        }
        let truncated = matches.len() >= max_matches;
        let mut out = matches.join("\n");
        if truncated {
            out.push_str("\n…（结果已截断）");
        }
        ToolOutcome::ok(out)
    }
}

fn grep_scan(
    ctx: &FsContext,
    regex: &regex::Regex,
    search_root: &Path,
    file_glob: Option<&glob::Pattern>,
    max_matches: usize,
) -> (Vec<String>, bool) {
    let mut matches: Vec<String> = Vec::new();
    for entry in walkdir::WalkDir::new(search_root)
        .max_depth(12)
        .into_iter()
        .filter_entry(|e| {
            !e.file_name().to_string_lossy().eq_ignore_ascii_case(".git")
                && !SKIP_DIRS
                    .iter()
                    .any(|s| e.file_name().to_string_lossy() == *s)
        })
        .filter_map(|e| e.ok())
    {
        if is_cancelled(&ctx.cancel) {
            return (matches, true);
        }
        if !entry.file_type().is_file() {
            continue;
        }
        if let Some(pattern) = file_glob {
            if !pattern.matches_path(entry.path()) {
                continue;
            }
        }
        let metadata = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        if metadata.len() > 1024 * 1024 {
            continue;
        }
        let Ok(bytes) = std::fs::read(entry.path()) else {
            continue;
        };
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        for (idx, line) in text.lines().enumerate() {
            if regex.is_match(line) {
                let line = super::truncate(line.trim_end(), 300);
                matches.push(format!(
                    "{}:{}: {}",
                    display(ctx, entry.path()),
                    idx + 1,
                    line
                ));
                if matches.len() >= max_matches {
                    break;
                }
            }
        }
        if matches.len() >= max_matches {
            break;
        }
    }
    (matches, false)
}

struct Shell(Arc<FsContext>);

#[async_trait]
impl ToolHandler for Shell {
    async fn call(&self, args: Value) -> ToolOutcome {
        let Some(command) = arg_str(&args, "command") else {
            return ToolOutcome::error("缺少参数 command");
        };
        let cwd = match arg_str(&args, "cwd") {
            Some(dir) => match resolve(&self.0, &dir) {
                Ok(p) => p,
                Err(e) => return ToolOutcome::error(e),
            },
            None => self.0.root.clone(),
        };
        let timeout = Duration::from_millis(
            arg_u64(&args, "timeout_ms").unwrap_or(self.0.shell_timeout.as_millis() as u64),
        );

        #[cfg(windows)]
        let mut cmd = {
            let mut c = tokio::process::Command::new("cmd");
            c.arg("/C").arg(&command);
            c
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let mut c = tokio::process::Command::new("sh");
            c.arg("-c").arg(&command);
            c
        };

        cmd.current_dir(&cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);

        let output = match tokio::time::timeout(timeout, cmd.output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(e)) => return ToolOutcome::error(format!("命令启动失败：{e}")),
            Err(_) => {
                return ToolOutcome::error(format!("命令执行超时（{} ms）", timeout.as_millis()))
            }
        };

        let code = output.status.code().unwrap_or(-1);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let mut out = format!("exit_code: {code}\n");
        if !stdout.trim().is_empty() {
            out.push_str(&format!("stdout:\n{stdout}\n"));
        }
        if !stderr.trim().is_empty() {
            out.push_str(&format!("stderr:\n{stderr}\n"));
        }
        ToolOutcome {
            ok: output.status.success(),
            content: out,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ToolRegistry;

    fn temp_workspace(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "irisp-embed-test-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn config_for(root: &Path) -> AgentConfig {
        let mut cfg = AgentConfig::from_json(
            r#"{"base_url":"http://127.0.0.1:9/v1","model":"m","tools":{"builtin":true}}"#,
        )
        .unwrap();
        cfg.workspace_root = Some(root.to_string_lossy().to_string());
        cfg
    }

    fn registry_for(root: &Path) -> ToolRegistry {
        let cfg = config_for(root);
        let mut registry = ToolRegistry::new(cfg.max_result_chars());
        registry.set_approval(Some(Arc::new(|_| crate::tools::ApprovalDecision::Allow)));
        register(
            &mut registry,
            root.to_path_buf(),
            &cfg,
            crate::provider::cancel_token(),
        )
        .unwrap();
        registry
    }

    #[test]
    fn rejects_path_escape() {
        let root = temp_workspace("escape");
        let ctx = FsContext {
            root: root.canonicalize().unwrap(),
            allowed: vec![],
            shell_timeout: Duration::from_secs(5),
            cancel: crate::provider::cancel_token(),
        };
        assert!(resolve(&ctx, "../etc/passwd").is_err());
        assert!(resolve(&ctx, "/etc/passwd").is_err());
        assert!(resolve(&ctx, "sub/../../x").is_err());
    }

    #[tokio::test]
    async fn write_then_read_roundtrip() {
        let root = temp_workspace("rw");
        let registry = registry_for(&root);
        let (outcome, _) = registry
            .execute(
                "write_file",
                json!({"path": "a/b.txt", "content": "hello\nworld"}),
            )
            .await;
        assert!(outcome.ok, "{}", outcome.content);
        let (outcome, _) = registry
            .execute("read_file", json!({"path": "a/b.txt"}))
            .await;
        assert!(outcome.ok, "{}", outcome.content);
        assert!(outcome.content.contains("world"));
    }

    #[tokio::test]
    async fn glob_and_grep_find_files() {
        let root = temp_workspace("glob");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "fn main() {}\n// needle\n").unwrap();
        let registry = registry_for(&root);
        let (outcome, _) = registry
            .execute("glob", json!({"pattern": "**/*.rs"}))
            .await;
        assert!(outcome.content.contains("src/lib.rs"));
        let (outcome, _) = registry.execute("grep", json!({"pattern": "needle"})).await;
        assert!(outcome.content.contains("src/lib.rs:2"));
    }

    #[tokio::test]
    async fn glob_rejects_patterns_outside_the_workspace() {
        let root = temp_workspace("glob-escape");
        let outside = temp_workspace("glob-outside");
        std::fs::write(outside.join("secret.txt"), "x").unwrap();
        let registry = registry_for(&root);

        for pattern in ["../*", "src/../../*", "/etc/*"] {
            let (outcome, _) = registry
                .execute("glob", json!({ "pattern": pattern }))
                .await;
            assert!(!outcome.ok, "pattern {pattern} should be rejected");
            assert!(outcome.content.contains("工作区"), "{}", outcome.content);
        }
        let absolute = format!("{}/*", outside.to_string_lossy());
        let (outcome, _) = registry
            .execute("glob", json!({ "pattern": absolute }))
            .await;
        assert!(!outcome.ok);
        assert!(
            !outcome.content.contains("secret.txt"),
            "{}",
            outcome.content
        );
    }

    #[tokio::test]
    async fn read_file_handles_huge_limit_without_overflow() {
        let root = temp_workspace("huge-limit");
        std::fs::write(root.join("a.txt"), "one\ntwo\n").unwrap();
        let registry = registry_for(&root);
        let (outcome, _) = registry
            .execute("read_file", json!({ "path": "a.txt", "limit": u64::MAX }))
            .await;
        assert!(outcome.ok, "{}", outcome.content);
        assert!(outcome.content.contains("two"));
    }

    #[test]
    fn grep_scan_stops_when_cancelled() {
        let root = temp_workspace("grep-cancel");
        std::fs::write(root.join("a.txt"), "needle\n").unwrap();
        let cancel = crate::provider::cancel_token();
        cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        let ctx = FsContext {
            root: root.canonicalize().unwrap(),
            allowed: vec![],
            shell_timeout: Duration::from_secs(1),
            cancel,
        };
        let regex = regex::Regex::new("needle").unwrap();
        let (matches, cancelled) = grep_scan(&ctx, &regex, &ctx.root, None, 10);
        assert!(cancelled);
        assert!(matches.is_empty());
    }

    #[tokio::test]
    async fn shell_requires_approval_and_runs() {
        let root = temp_workspace("shell");
        let mut cfg = config_for(&root);
        cfg.tools.shell_timeout_ms = Some(5_000);
        let mut registry = ToolRegistry::new(10_000);
        register(
            &mut registry,
            root.clone(),
            &cfg,
            crate::provider::cancel_token(),
        )
        .unwrap();
        let (outcome, _) = registry
            .execute("shell", json!({"command": "echo hi"}))
            .await;
        assert!(!outcome.ok);
        assert!(outcome.content.contains("默认禁止"));

        registry.set_approval(Some(Arc::new(|_| crate::tools::ApprovalDecision::Allow)));
        let (outcome, _) = registry
            .execute("shell", json!({"command": "echo hi"}))
            .await;
        assert!(outcome.ok, "{}", outcome.content);
        assert!(outcome.content.contains("hi"));
    }
}
