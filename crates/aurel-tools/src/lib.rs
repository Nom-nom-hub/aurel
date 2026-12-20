//! Tool boundary for AUREL.
//!
//! Every tool declares the permission classes it needs, describes itself with
//! JSON Schema, validates arguments strictly, bounds output and runtime, and
//! treats all file contents and tool output as untrusted data.

mod basic;
mod command;
mod control;
mod fs_tools;
pub mod walk;

pub use basic::{GlobTool, GrepTool, ListDirTool, ReadFileTool};
pub use command::{
    shell_invocation, GitAddTool, GitCheckoutBranchTool, GitCommitTool, GitDiffTool, GitLogTool,
    GitStatusTool, RunCommandTool,
};
pub use control::{SubmitPlanTool, UpdatePlanStepTool};
pub use fs_tools::{CreateDirTool, DeletePathTool, EditFileTool, WriteFileTool};
pub use walk::{collect_project_files, language_for_path, WalkedFile};

use async_trait::async_trait;
use aurel_protocol::{PermissionClass, PermissionRequest, ToolCall, ToolDefinition};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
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
    #[error("target text was not found in {0}")]
    TargetNotFound(String),
    #[error("target text is ambiguous in {path}: {occurrences} occurrences; provide more context")]
    AmbiguousTarget { path: String, occurrences: usize },
    #[error("command failed: {0}")]
    CommandFailed(String),
    #[error("unsafe path: {0}")]
    UnsafePath(String),
}

/// Runtime context passed to tools. The project root is canonicalized when
/// the context is created so containment checks are reliable.
#[derive(Clone, Debug)]
pub struct ToolContext {
    project_root: PathBuf,
    max_output_bytes: usize,
    cancel: CancellationToken,
    external_dirs_allowed: bool,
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
            external_dirs_allowed: false,
        }
    }

    /// Allow mutation tools to touch paths outside the project root. The
    /// agent sets this only after the external-directories permission passed.
    pub fn with_external_dirs(mut self, allowed: bool) -> Self {
        self.external_dirs_allowed = allowed;
        self
    }

    pub fn set_external_dirs_allowed(&mut self, allowed: bool) {
        self.external_dirs_allowed = allowed;
    }

    pub fn external_dirs_allowed(&self) -> bool {
        self.external_dirs_allowed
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

    /// Short risk line shown in the approval panel and stored in the request.
    fn risk(&self, args: &Value) -> String {
        risk_for_permissions(&self.required_permissions(args))
    }

    /// Raw path arguments touched by a mutating tool. The agent uses these to
    /// snapshot pre-images and post-images in the patch journal.
    fn affected_paths(&self, _args: &Value) -> Vec<String> {
        Vec::new()
    }

    /// Control tools are handled by the agent loop and never execute directly.
    fn is_control(&self) -> bool {
        false
    }

    /// Build the complete permission request for a call. Arguments are parsed
    /// best-effort; malformed arguments still require the tool's permission.
    fn permission_request(&self, call: &ToolCall) -> PermissionRequest {
        let args = call.parsed_arguments().unwrap_or(Value::Null);
        let detail: String = call.arguments.chars().take(1000).collect();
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
            risk: self.risk(&args),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError>;
}

pub(crate) fn risk_for_permissions(permissions: &[PermissionClass]) -> String {
    let mut parts = Vec::new();
    for permission in permissions {
        let text = match permission {
            PermissionClass::ReadProject => "reads project files",
            PermissionClass::WriteProject => {
                "changes project files (journaled and reversible with /undo)"
            }
            PermissionClass::Delete => {
                "deletes project files (journaled and reversible with /undo)"
            }
            PermissionClass::RunCommand => "runs a local command; it can change files or state",
            PermissionClass::InstallDeps => "changes installed dependencies",
            PermissionClass::ModifyGit => "changes Git state (index, commits, or branch)",
            PermissionClass::Network => "uses the network",
            PermissionClass::ExternalDir => "touches paths outside the project root",
            PermissionClass::McpTool => "calls an MCP tool",
        };
        parts.push(text);
    }
    if parts.is_empty() {
        "no permission declared; denied by default".into()
    } else {
        format!("This tool {}.", parts.join("; it "))
    }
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

    /// Registry with all built-in Phase 3 tools.
    pub fn with_builtin_tools() -> Self {
        let mut registry = Self::new();
        registry.register(Arc::new(ReadFileTool));
        registry.register(Arc::new(ListDirTool));
        registry.register(Arc::new(GlobTool));
        registry.register(Arc::new(GrepTool));
        registry.register(Arc::new(WriteFileTool));
        registry.register(Arc::new(EditFileTool));
        registry.register(Arc::new(CreateDirTool));
        registry.register(Arc::new(DeletePathTool));
        registry.register(Arc::new(RunCommandTool));
        registry.register(Arc::new(GitStatusTool));
        registry.register(Arc::new(GitDiffTool));
        registry.register(Arc::new(GitLogTool));
        registry.register(Arc::new(GitAddTool));
        registry.register(Arc::new(GitCommitTool));
        registry.register(Arc::new(GitCheckoutBranchTool));
        registry.register(Arc::new(SubmitPlanTool));
        registry.register(Arc::new(UpdatePlanStepTool));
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

// ---------------------------------------------------------------------------
// Shared argument, path and output helpers
// ---------------------------------------------------------------------------

pub(crate) fn required_object<'a>(
    args: &'a Value,
    tool: &str,
) -> Result<&'a Map<String, Value>, ToolError> {
    args.as_object().ok_or_else(|| {
        ToolError::InvalidArguments(format!("{tool} arguments must be a JSON object"))
    })
}

pub(crate) fn check_keys(obj: &Map<String, Value>, allowed: &[&str]) -> Result<(), ToolError> {
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(ToolError::InvalidArguments(format!(
                "unexpected argument '{key}'"
            )));
        }
    }
    Ok(())
}

pub(crate) fn required_string(obj: &Map<String, Value>, key: &str) -> Result<String, ToolError> {
    match obj.get(key) {
        Some(Value::String(value)) if !value.trim().is_empty() => Ok(value.clone()),
        Some(Value::String(_)) => Err(ToolError::InvalidArguments(format!(
            "'{key}' must not be empty"
        ))),
        Some(_) => Err(ToolError::InvalidArguments(format!(
            "'{key}' must be a string"
        ))),
        None => Err(ToolError::InvalidArguments(format!(
            "missing required argument '{key}'"
        ))),
    }
}

/// Like `required_string`, but allows an empty string (for example new_string
/// in edit_file or empty file content).
pub(crate) fn required_string_allow_empty(
    obj: &Map<String, Value>,
    key: &str,
) -> Result<String, ToolError> {
    match obj.get(key) {
        Some(Value::String(value)) => Ok(value.clone()),
        Some(_) => Err(ToolError::InvalidArguments(format!(
            "'{key}' must be a string"
        ))),
        None => Err(ToolError::InvalidArguments(format!(
            "missing required argument '{key}'"
        ))),
    }
}

pub(crate) fn optional_string(
    obj: &Map<String, Value>,
    key: &str,
) -> Result<Option<String>, ToolError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(ToolError::InvalidArguments(format!(
            "'{key}' must be a string"
        ))),
    }
}

pub(crate) fn optional_bool(
    obj: &Map<String, Value>,
    key: &str,
) -> Result<Option<bool>, ToolError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(ToolError::InvalidArguments(format!(
            "'{key}' must be a boolean"
        ))),
    }
}

pub(crate) fn optional_u64(obj: &Map<String, Value>, key: &str) -> Result<Option<u64>, ToolError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number.as_u64().map(Some).ok_or_else(|| {
            ToolError::InvalidArguments(format!("'{key}' must be a positive integer"))
        }),
        Some(_) => Err(ToolError::InvalidArguments(format!(
            "'{key}' must be a positive integer"
        ))),
    }
}

/// Returns true when a requested path is absolute or tries to leave the
/// project root through `..`. Mutation tools use this to decide whether the
/// external-directories permission is required.
pub fn is_external_candidate(requested: &str) -> bool {
    let candidate = Path::new(requested);
    if candidate.is_absolute() || requested.starts_with('/') || requested.starts_with('\\') {
        return true;
    }
    candidate
        .components()
        .any(|component| matches!(component, Component::ParentDir))
}

pub(crate) fn is_git_path(requested: &str, resolved: &Path, root: &Path) -> bool {
    if Path::new(requested)
        .components()
        .any(|c| matches!(c, Component::Normal(name) if name == ".git"))
    {
        return true;
    }
    if let Ok(rel) = resolved.strip_prefix(root) {
        if rel
            .components()
            .any(|c| matches!(c, Component::Normal(name) if name == ".git"))
        {
            return true;
        }
    }
    false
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

/// Resolve a path for a mutating tool. Inside-project paths are canonicalized
/// through their nearest existing ancestor so symlink escapes are refused.
/// External paths are allowed only when `allow_external` is true.
pub(crate) async fn resolve_mutation_target(
    root: &Path,
    requested: &str,
    allow_external: bool,
) -> Result<PathBuf, ToolError> {
    let candidate = Path::new(requested);
    let external = is_external_candidate(requested);
    if external && !allow_external {
        if candidate.is_absolute() || requested.starts_with('/') || requested.starts_with('\\') {
            return Err(ToolError::AbsolutePath(requested.to_string()));
        }
        return Err(ToolError::OutsideProject(requested.to_string()));
    }
    if !external {
        for component in candidate.components() {
            match component {
                Component::Normal(_) | Component::CurDir => {}
                Component::ParentDir => {
                    return Err(ToolError::OutsideProject(requested.to_string()))
                }
                Component::RootDir | Component::Prefix(_) => {
                    return Err(ToolError::AbsolutePath(requested.to_string()))
                }
            }
        }
    }
    if is_git_path(requested, Path::new(""), root) {
        return Err(ToolError::UnsafePath(format!(
            "refusing to modify Git metadata path '{requested}'"
        )));
    }
    let canonical_root = tokio::fs::canonicalize(root).await.map_err(|e| {
        ToolError::Io(format!(
            "could not resolve project root {}: {e}",
            root.display()
        ))
    })?;
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        canonical_root.join(candidate)
    };

    // Find the nearest existing ancestor and canonicalize it. This catches a
    // symlinked parent that points outside the project.
    let mut existing = joined.as_path();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if tokio::fs::symlink_metadata(existing).await.is_ok() {
            break;
        }
        let Some(name) = existing.file_name() else {
            return Err(ToolError::InvalidArguments(format!(
                "invalid path '{requested}'"
            )));
        };
        suffix.push(name.to_os_string());
        match existing.parent() {
            Some(parent) => existing = parent,
            None => {
                return Err(ToolError::InvalidArguments(format!(
                    "invalid path '{requested}'"
                )))
            }
        }
    }
    let canonical_ancestor = tokio::fs::canonicalize(existing)
        .await
        .map_err(|e| map_io_error(requested, e))?;
    if !external && !canonical_ancestor.starts_with(&canonical_root) {
        return Err(ToolError::OutsideProject(requested.to_string()));
    }
    let mut target = canonical_ancestor;
    for part in suffix.iter().rev() {
        target.push(part);
    }
    // If the final target itself exists as a symlink, canonicalize it too.
    if tokio::fs::symlink_metadata(&target).await.is_ok() {
        let canonical_target = tokio::fs::canonicalize(&target)
            .await
            .map_err(|e| map_io_error(requested, e))?;
        if !external && !canonical_target.starts_with(&canonical_root) {
            return Err(ToolError::OutsideProject(requested.to_string()));
        }
        target = canonical_target;
    }
    if is_git_path(requested, &target, &canonical_root) {
        return Err(ToolError::UnsafePath(format!(
            "refusing to modify Git metadata path '{requested}'"
        )));
    }
    Ok(target)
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

/// Truncate text on a UTF-8 boundary and append a visible notice when cut.
pub(crate) fn cap_output(text: &str, limit: usize) -> (String, bool) {
    if text.len() <= limit {
        return (text.to_string(), false);
    }
    let mut cut = limit;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    (format!("{}\n... [truncated]", &text[..cut]), true)
}

/// Truncate text to a UTF-8 boundary without adding a notice.
pub(crate) fn truncate_utf8(text: &str, limit: usize) -> (&str, bool) {
    if text.len() <= limit {
        return (text, false);
    }
    let mut cut = limit;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    (&text[..cut], true)
}

/// Build a ToolDefinition helper for the built-in tools.
pub(crate) fn definition(name: &str, description: &str, parameters: Value) -> ToolDefinition {
    ToolDefinition {
        name: name.into(),
        description: description.into(),
        parameters,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ctx(root: &Path, limit: usize) -> ToolContext {
        ToolContext::new(root, limit, CancellationToken::new())
    }

    #[test]
    fn builtin_registry_exposes_phase_three_tools_in_stable_order() {
        let registry = ToolRegistry::with_builtin_tools();
        assert_eq!(registry.len(), 17);
        assert_eq!(
            registry.names(),
            vec![
                "create_dir",
                "delete_path",
                "edit_file",
                "git_add",
                "git_checkout_branch",
                "git_commit",
                "git_diff",
                "git_log",
                "git_status",
                "glob",
                "grep",
                "list_dir",
                "read_file",
                "run_command",
                "submit_plan",
                "update_plan_step",
                "write_file",
            ]
        );
        let defs = registry.definitions();
        let read = defs.iter().find(|d| d.name == "read_file").unwrap();
        assert_eq!(read.parameters["additionalProperties"], false);
        let submit = defs.iter().find(|d| d.name == "submit_plan").unwrap();
        assert!(submit.description.contains("plan"));
    }

    #[test]
    fn control_tools_are_flagged_and_have_no_direct_execution() {
        let registry = ToolRegistry::with_builtin_tools();
        assert!(registry.get("submit_plan").unwrap().is_control());
        assert!(registry.get("update_plan_step").unwrap().is_control());
        assert!(!registry.get("read_file").unwrap().is_control());
    }

    #[test]
    fn permission_request_includes_risk_and_bounded_detail() {
        let tool = WriteFileTool;
        let long = "x".repeat(2000);
        let call = ToolCall::new(
            "c1",
            "write_file",
            json!({"path": "notes.txt", "content": long}).to_string(),
        );
        let req = tool.permission_request(&call);
        assert_eq!(req.permissions, vec![PermissionClass::WriteProject]);
        assert!(req.risk.contains("journaled"));
        assert!(req.detail.as_ref().unwrap().chars().count() <= 1000);
        assert_eq!(req.summary, "Write notes.txt");
    }

    #[test]
    fn external_candidate_detection_handles_absolute_and_parent_paths() {
        assert!(is_external_candidate("/tmp/x"));
        assert!(is_external_candidate("\\tmp\\x"));
        assert!(is_external_candidate("../x"));
        assert!(is_external_candidate("a/../../x"));
        assert!(!is_external_candidate("src/main.rs"));
        assert!(!is_external_candidate("./src/main.rs"));
    }

    #[test]
    fn cap_output_respects_utf8_and_adds_notice() {
        let (text, truncated) = cap_output("héllo", 2);
        assert!(truncated);
        assert!(text.starts_with('h'));
        assert!(text.contains("truncated"));
        let (text, truncated) = cap_output("abc", 10);
        assert!(!truncated);
        assert_eq!(text, "abc");
    }

    #[tokio::test]
    async fn existing_path_resolution_rejects_escapes() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "secret").unwrap();
        let abs = outside
            .path()
            .join("secret.txt")
            .to_string_lossy()
            .to_string();
        assert!(matches!(
            resolve_existing_in_project(dir.path(), "../secret.txt").await,
            Err(ToolError::OutsideProject(_))
        ));
        assert!(matches!(
            resolve_existing_in_project(dir.path(), &abs).await,
            Err(ToolError::AbsolutePath(_))
        ));
        assert!(matches!(
            resolve_existing_in_project(dir.path(), "missing.txt").await,
            Err(ToolError::NotFound(_))
        ));
        let _ = ctx(dir.path(), 1024);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mutation_resolution_refuses_symlink_escape_unless_external_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        let err = resolve_mutation_target(dir.path(), "link/new.txt", false)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::OutsideProject(_)));
        // A plain relative path is never treated as external, even when the
        // external flag is set.
        assert!(resolve_mutation_target(dir.path(), "link/new.txt", true)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn mutation_resolution_handles_existing_and_new_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let new_file = resolve_mutation_target(dir.path(), "src/new/file.txt", false)
            .await
            .unwrap();
        assert_eq!(new_file, root.join("src/new/file.txt"));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/old.txt"), "old").unwrap();
        let old = resolve_mutation_target(dir.path(), "src/old.txt", false)
            .await
            .unwrap();
        assert_eq!(old, root.join("src/old.txt"));
        let git = resolve_mutation_target(dir.path(), ".git/config", false)
            .await
            .unwrap_err();
        assert!(matches!(git, ToolError::UnsafePath(_)));
    }
}
