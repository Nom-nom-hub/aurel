//! Tool boundary for AUREL.
//!
//! Every tool declares the permission classes it needs, describes itself with
//! JSON Schema and treats all file contents and tool output as untrusted data.
//! Phase 2 ships two real read-only tools: `read_file` and `list_dir`.

use async_trait::async_trait;
use aurel_protocol::{PermissionClass, PermissionRequest, ToolCall, ToolDefinition};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

/// Errors returned by tool execution. Messages are safe to show to the model.
#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum ToolError {
    #[error("invalid arguments: {0}")]
    InvalidArguments(String),
    #[error("path is outside the project root: {0}")]
    OutsideProject(String),
    #[error("path must be relative to the project root: {0}")]
    AbsolutePath(String),
    #[error("file or directory not found: {0}")]
    NotFound(String),
    #[error("path is not a directory: {0}")]
    NotADirectory(String),
    #[error("path is a directory, not a file: {0}")]
    IsADirectory(String),
    #[error("file is not valid UTF-8 text: {0}")]
    NotText(String),
    #[error("I/O error: {0}")]
    Io(String),
    #[error("tool execution was cancelled")]
    Cancelled,
}

/// Runtime context passed to tools. The project root is canonicalized when
/// the context is created so containment checks are reliable.
#[derive(Clone, Debug)]
pub struct ToolContext {
    project_root: PathBuf,
    max_output_bytes: usize,
    cancel: CancellationToken,
}

impl ToolContext {
    pub fn new(
        project_root: impl Into<PathBuf>,
        max_output_bytes: usize,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            project_root: project_root.into(),
            max_output_bytes,
            cancel,
        }
    }

    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    pub fn max_output_bytes(&self) -> usize {
        self.max_output_bytes
    }

    pub fn cancel(&self) -> &CancellationToken {
        &self.cancel
    }
}

/// Output of a successful tool call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolOutput {
    pub content: String,
    pub truncated: bool,
}

/// A tool the agent may call. Output is untrusted data and is never treated as
/// instructions by the harness.
#[async_trait]
pub trait Tool: Send + Sync {
    fn definition(&self) -> ToolDefinition;

    /// Permission classes required to run this tool with these arguments.
    fn required_permissions(&self, args: &Value) -> Vec<PermissionClass>;

    /// Short description of the activity, shown before execution.
    fn summarize(&self, args: &Value) -> String;

    /// Build the complete permission request for a call. Arguments are parsed
    /// best-effort; malformed arguments still require the tool's permission.
    fn permission_request(&self, call: &ToolCall) -> PermissionRequest {
        let args = call.parsed_arguments().unwrap_or(Value::Null);
        let detail: String = call.arguments.chars().take(600).collect();
        PermissionRequest {
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            permissions: self.required_permissions(&args),
            summary: self.summarize(&args),
            detail: if detail.trim().is_empty() {
                None
            } else {
                Some(detail)
            },
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError>;
}

/// Deterministically ordered registry of tools available to the agent.
#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registry with the Phase 2 built-in tools.
    pub fn with_builtin_tools() -> Self {
        let mut registry = Self::new();
        registry.register(Arc::new(ReadFileTool));
        registry.register(Arc::new(ListDirTool));
        registry
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.definition().name, tool);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    pub fn names(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }

    /// Tool definitions in stable name order.
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.tools.values().map(|tool| tool.definition()).collect()
    }

    /// Tool descriptions for `/tools` and tests.
    pub fn entries(&self) -> Vec<(ToolDefinition, Vec<PermissionClass>)> {
        self.tools
            .values()
            .map(|tool| {
                let definition = tool.definition();
                let permissions = tool.required_permissions(&json!({}));
                (definition, permissions)
            })
            .collect()
    }
}

/// Read a UTF-8 text file inside the project root.
#[derive(Debug, Default, Clone, Copy)]
pub struct ReadFileTool;

#[async_trait]
impl Tool for ReadFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "read_file".into(),
            description: "Read a UTF-8 text file inside the project. Use a path relative to the project root."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "File path relative to the project root, for example src/main.rs."
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        }
    }

    fn required_permissions(&self, _args: &Value) -> Vec<PermissionClass> {
        vec![PermissionClass::ReadProject]
    }

    fn summarize(&self, args: &Value) -> String {
        match args.get("path").and_then(Value::as_str) {
            Some(path) => format!("Read {path}"),
            None => "Read file".into(),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let path = required_path_arg(&args)?;
        let resolved = resolve_existing_in_project(&ctx.project_root, &path).await?;
        let metadata = tokio::fs::metadata(&resolved)
            .await
            .map_err(|e| map_io_error(&path, e))?;
        if metadata.is_dir() {
            return Err(ToolError::IsADirectory(path));
        }

        let limit = ctx.max_output_bytes;
        let file = tokio::fs::File::open(&resolved)
            .await
            .map_err(|e| map_io_error(&path, e))?;
        let mut bytes = Vec::new();
        file.take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|e| ToolError::Io(format!("could not read {path}: {e}")))?;
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let truncated = bytes.len() > limit;
        let slice = if truncated {
            &bytes[..limit]
        } else {
            &bytes[..]
        };
        let text = match std::str::from_utf8(slice) {
            Ok(text) => text,
            Err(err) if truncated && err.error_len().is_none() => {
                // The output limit cut a multi-byte character; keep valid text.
                std::str::from_utf8(&slice[..err.valid_up_to()]).unwrap_or("")
            }
            Err(_) => return Err(ToolError::NotText(path)),
        };
        let mut content = text.to_string();
        if truncated {
            content.push_str(&format!(
                "\n... [truncated: output limit of {limit} bytes reached]"
            ));
        }
        Ok(ToolOutput { content, truncated })
    }
}

/// List entries in a directory inside the project root.
#[derive(Debug, Default, Clone, Copy)]
pub struct ListDirTool;

const MAX_DIR_ENTRIES: usize = 5_000;

#[async_trait]
impl Tool for ListDirTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "list_dir".into(),
            description:
                "List files and directories inside a project directory. Directories end with '/'."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Directory path relative to the project root. Defaults to '.'."
                    }
                },
                "additionalProperties": false
            }),
        }
    }

    fn required_permissions(&self, _args: &Value) -> Vec<PermissionClass> {
        vec![PermissionClass::ReadProject]
    }

    fn summarize(&self, args: &Value) -> String {
        let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
        format!("List {path}")
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let path = match args.get("path") {
            None | Some(Value::Null) => ".".to_string(),
            Some(Value::String(s)) if s.trim().is_empty() => ".".to_string(),
            Some(Value::String(s)) => s.clone(),
            Some(_) => {
                return Err(ToolError::InvalidArguments(
                    "'path' must be a string".into(),
                ))
            }
        };
        let resolved = resolve_existing_in_project(&ctx.project_root, &path).await?;
        let metadata = tokio::fs::metadata(&resolved)
            .await
            .map_err(|e| map_io_error(&path, e))?;
        if !metadata.is_dir() {
            return Err(ToolError::NotADirectory(path));
        }

        let mut reader = tokio::fs::read_dir(&resolved)
            .await
            .map_err(|e| map_io_error(&path, e))?;
        let mut entries: Vec<String> = Vec::new();
        let mut hit_entry_limit = false;
        while let Some(entry) = reader
            .next_entry()
            .await
            .map_err(|e| ToolError::Io(format!("could not read directory {path}: {e}")))?
        {
            if ctx.cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            if entries.len() >= MAX_DIR_ENTRIES {
                hit_entry_limit = true;
                break;
            }
            let file_name = entry.file_name().to_string_lossy().to_string();
            let file_type = entry
                .file_type()
                .await
                .map_err(|e| ToolError::Io(format!("could not inspect entry {file_name}: {e}")))?;
            let is_dir = file_type.is_dir()
                || (file_type.is_symlink()
                    && tokio::fs::metadata(entry.path())
                        .await
                        .map(|m| m.is_dir())
                        .unwrap_or(false));
            entries.push(if is_dir {
                format!("{file_name}/")
            } else {
                file_name
            });
        }
        entries.sort();

        let limit = ctx.max_output_bytes;
        let mut output = String::new();
        let mut truncated = hit_entry_limit;
        for entry in entries {
            let extra = if output.is_empty() {
                entry.len()
            } else {
                entry.len() + 1
            };
            if output.len() + extra > limit {
                truncated = true;
                break;
            }
            if !output.is_empty() {
                output.push('\n');
            }
            output.push_str(&entry);
        }
        if truncated {
            output.push_str("\n... [truncated: output limit reached]");
        }
        if output.is_empty() && !truncated {
            output.push_str("(empty directory)");
        }
        Ok(ToolOutput {
            content: output,
            truncated,
        })
    }
}

fn required_path_arg(args: &Value) -> Result<String, ToolError> {
    let obj = args
        .as_object()
        .ok_or_else(|| ToolError::InvalidArguments("arguments must be a JSON object".into()))?;
    if let Some(extra) = obj.keys().find(|key| key.as_str() != "path") {
        return Err(ToolError::InvalidArguments(format!(
            "unexpected argument '{extra}'"
        )));
    }
    match obj.get("path") {
        Some(Value::String(path)) if !path.trim().is_empty() => Ok(path.clone()),
        Some(Value::String(_)) => Err(ToolError::InvalidArguments(
            "'path' must not be empty".into(),
        )),
        Some(_) => Err(ToolError::InvalidArguments(
            "'path' must be a string".into(),
        )),
        None => Err(ToolError::InvalidArguments(
            "missing required argument 'path'".into(),
        )),
    }
}

/// Resolve a user-supplied relative path inside `root`, rejecting absolute
/// paths, parent traversal and symlinks that escape the project.
pub async fn resolve_existing_in_project(
    root: &Path,
    requested: &str,
) -> Result<PathBuf, ToolError> {
    let candidate = Path::new(requested);
    if candidate.is_absolute() || requested.starts_with('/') || requested.starts_with('\\') {
        return Err(ToolError::AbsolutePath(requested.to_string()));
    }
    for component in candidate.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir => return Err(ToolError::OutsideProject(requested.to_string())),
            Component::RootDir | Component::Prefix(_) => {
                return Err(ToolError::AbsolutePath(requested.to_string()))
            }
        }
    }

    let canonical_root = tokio::fs::canonicalize(root).await.map_err(|e| {
        ToolError::Io(format!(
            "could not resolve project root {}: {e}",
            root.display()
        ))
    })?;
    let joined = canonical_root.join(candidate);
    let resolved = tokio::fs::canonicalize(&joined)
        .await
        .map_err(|e| map_io_error(requested, e))?;
    if !resolved.starts_with(&canonical_root) {
        return Err(ToolError::OutsideProject(requested.to_string()));
    }
    Ok(resolved)
}

fn map_io_error(path: &str, err: std::io::Error) -> ToolError {
    match err.kind() {
        std::io::ErrorKind::NotFound => ToolError::NotFound(path.to_string()),
        std::io::ErrorKind::PermissionDenied => {
            ToolError::Io(format!("permission denied while accessing {path}"))
        }
        _ => ToolError::Io(format!("could not access {path}: {err}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(root: &Path, limit: usize) -> ToolContext {
        ToolContext::new(root, limit, CancellationToken::new())
    }

    fn write(root: &Path, rel: &str, content: &[u8]) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn builtin_registry_exposes_stable_tools() {
        let registry = ToolRegistry::with_builtin_tools();
        assert_eq!(registry.len(), 2);
        assert_eq!(
            registry.names(),
            vec!["list_dir".to_string(), "read_file".to_string()]
        );
        assert!(registry.get("read_file").is_some());
        assert!(registry.get("list_dir").is_some());
        assert!(registry.get("run_command").is_none());
        let defs = registry.definitions();
        assert_eq!(defs[0].name, "list_dir");
        assert_eq!(defs[1].parameters["required"][0], "path");
        assert_eq!(defs[1].parameters["additionalProperties"], false);
    }

    #[test]
    fn tool_permission_requests_are_read_only() {
        let tool = ReadFileTool;
        let call = ToolCall::new("c1", "read_file", r#"{"path":"README.md"}"#);
        let req = tool.permission_request(&call);
        assert_eq!(req.permissions, vec![PermissionClass::ReadProject]);
        assert_eq!(req.summary, "Read README.md");
        let bad = ToolCall::new("c2", "read_file", "not json");
        let req = tool.permission_request(&bad);
        assert_eq!(req.permissions, vec![PermissionClass::ReadProject]);
    }

    #[tokio::test]
    async fn read_file_reads_project_text() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "README.md", b"# Demo\nhello\n");
        let out = ReadFileTool
            .execute(json!({"path": "README.md"}), &ctx(dir.path(), 1024))
            .await
            .unwrap();
        assert_eq!(out.content, "# Demo\nhello\n");
        assert!(!out.truncated);
    }

    #[tokio::test]
    async fn read_file_truncates_at_limit() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "big.txt", b"abcdefghij");
        let out = ReadFileTool
            .execute(json!({"path": "big.txt"}), &ctx(dir.path(), 4))
            .await
            .unwrap();
        assert!(out.truncated);
        assert!(out.content.starts_with("abcd\n"));
        assert!(out.content.contains("truncated"));
    }

    #[tokio::test]
    async fn read_file_truncation_keeps_utf8_boundary() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "utf8.txt", "héllo".as_bytes());
        // 'h' is 1 byte, 'é' is 2 bytes. A 2-byte limit cuts 'é'.
        let out = ReadFileTool
            .execute(json!({"path": "utf8.txt"}), &ctx(dir.path(), 2))
            .await
            .unwrap();
        assert!(out.truncated);
        assert!(out.content.starts_with("h\n"));
    }

    #[tokio::test]
    async fn read_file_rejects_parent_traversal_and_absolute_paths() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        write(outside.path(), "secret.txt", b"top secret");
        let outside_path = outside.path().join("secret.txt");
        let abs = outside_path.to_string_lossy().to_string();

        let err = ReadFileTool
            .execute(json!({"path": "../secret.txt"}), &ctx(dir.path(), 1024))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::OutsideProject(_)));

        let err = ReadFileTool
            .execute(json!({"path": abs}), &ctx(dir.path(), 1024))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::AbsolutePath(_)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_file_rejects_symlink_escape() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        write(outside.path(), "secret.txt", b"top secret");
        symlink(
            outside.path().join("secret.txt"),
            dir.path().join("link.txt"),
        )
        .unwrap();
        let err = ReadFileTool
            .execute(json!({"path": "link.txt"}), &ctx(dir.path(), 1024))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::OutsideProject(_)));
    }

    #[tokio::test]
    async fn read_file_reports_missing_directory_and_binary() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        write(dir.path(), "binary.bin", &[0xff, 0xfe, 0xfd]);

        let err = ReadFileTool
            .execute(json!({"path": "missing.txt"}), &ctx(dir.path(), 1024))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::NotFound(_)));

        let err = ReadFileTool
            .execute(json!({"path": "sub"}), &ctx(dir.path(), 1024))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::IsADirectory(_)));

        let err = ReadFileTool
            .execute(json!({"path": "binary.bin"}), &ctx(dir.path(), 1024))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::NotText(_)));
    }

    #[tokio::test]
    async fn read_file_validates_arguments() {
        let dir = tempfile::tempdir().unwrap();
        for args in [
            json!({}),
            json!({"path": 5}),
            json!({"path": ""}),
            json!({"path": "a", "x": 1}),
        ] {
            let err = ReadFileTool
                .execute(args, &ctx(dir.path(), 1024))
                .await
                .unwrap_err();
            assert!(matches!(err, ToolError::InvalidArguments(_)));
        }
    }

    #[tokio::test]
    async fn list_dir_sorts_directories_with_slash_and_files() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "z.txt", b"z");
        write(dir.path(), "a.txt", b"a");
        std::fs::create_dir(dir.path().join("src")).unwrap();
        let out = ListDirTool
            .execute(json!({"path": "."}), &ctx(dir.path(), 1024))
            .await
            .unwrap();
        assert_eq!(out.content, "a.txt\nsrc/\nz.txt");
        assert!(!out.truncated);
    }

    #[tokio::test]
    async fn list_dir_defaults_to_root_and_handles_empty() {
        let dir = tempfile::tempdir().unwrap();
        let out = ListDirTool
            .execute(json!({}), &ctx(dir.path(), 1024))
            .await
            .unwrap();
        assert_eq!(out.content, "(empty directory)");
    }

    #[tokio::test]
    async fn list_dir_truncates_and_denies_escape() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..20 {
            write(dir.path(), &format!("file_{i:02}.txt"), b"x");
        }
        let out = ListDirTool
            .execute(json!({"path": "."}), &ctx(dir.path(), 16))
            .await
            .unwrap();
        assert!(out.truncated);
        assert!(out.content.contains("truncated"));
        assert!(out.content.len() <= 16 + 40);
        assert!(!out.content.contains("file_19"));

        let err = ListDirTool
            .execute(json!({"path": ".."}), &ctx(dir.path(), 1024))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::OutsideProject(_)));
    }

    #[tokio::test]
    async fn list_dir_rejects_file() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.txt", b"a");
        let err = ListDirTool
            .execute(json!({"path": "a.txt"}), &ctx(dir.path(), 1024))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::NotADirectory(_)));
    }

    #[tokio::test]
    async fn cancelled_context_stops_tools() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.txt", b"a");
        let cancel = CancellationToken::new();
        cancel.cancel();
        let context = ToolContext::new(dir.path(), 1024, cancel);
        assert_eq!(
            ReadFileTool
                .execute(json!({"path": "a.txt"}), &context)
                .await
                .unwrap_err(),
            ToolError::Cancelled
        );
        assert_eq!(
            ListDirTool.execute(json!({}), &context).await.unwrap_err(),
            ToolError::Cancelled
        );
    }
}
