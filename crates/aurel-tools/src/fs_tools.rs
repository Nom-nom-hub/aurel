//! Mutating filesystem tools. Every mutation is behind the permission
//! boundary and is snapshotted by the agent's patch journal.

use crate::{
    check_keys, definition, is_external_candidate, required_object, required_string,
    required_string_allow_empty, resolve_mutation_target, risk_for_permissions, Tool, ToolContext,
    ToolError, ToolOutput,
};
use async_trait::async_trait;
use aurel_protocol::{PermissionClass, ToolDefinition};
use serde_json::{json, Value};

const MAX_WRITE_BYTES: usize = 2 * 1024 * 1024;

fn path_from_args(args: &Value) -> Option<String> {
    args.get("path").and_then(Value::as_str).map(str::to_string)
}

fn write_permissions(args: &Value) -> Vec<PermissionClass> {
    let mut permissions = vec![PermissionClass::WriteProject];
    if path_from_args(args)
        .as_deref()
        .map(is_external_candidate)
        .unwrap_or(false)
    {
        permissions.push(PermissionClass::ExternalDir);
    }
    permissions
}

/// Create or replace a UTF-8 text file.
#[derive(Debug, Default, Clone, Copy)]
pub struct WriteFileTool;

#[async_trait]
impl Tool for WriteFileTool {
    fn definition(&self) -> ToolDefinition {
        definition(
            "write_file",
            "Create or replace a UTF-8 text file inside the project. Creates parent directories. Refuses outside-project paths unless external directories are allowed.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path relative to the project root."},
                    "content": {"type": "string", "description": "Full file content to write."}
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
        )
    }

    fn required_permissions(&self, args: &Value) -> Vec<PermissionClass> {
        write_permissions(args)
    }

    fn summarize(&self, args: &Value) -> String {
        match path_from_args(args) {
            Some(path) => format!("Write {path}"),
            None => "Write file".into(),
        }
    }

    fn risk(&self, args: &Value) -> String {
        risk_for_permissions(&self.required_permissions(args))
    }

    fn affected_paths(&self, args: &Value) -> Vec<String> {
        path_from_args(args).into_iter().collect()
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let obj = required_object(&args, "write_file")?;
        check_keys(obj, &["path", "content"])?;
        let path = required_string(obj, "path")?;
        let content = required_string_allow_empty(obj, "content")?;
        if content.len() > MAX_WRITE_BYTES {
            return Err(ToolError::InvalidArguments(format!(
                "content is {} bytes; the limit is {MAX_WRITE_BYTES} bytes",
                content.len()
            )));
        }
        let root = tokio::fs::canonicalize(&ctx.project_root)
            .await
            .map_err(|e| ToolError::Io(format!("could not resolve project root: {e}")))?;
        let target =
            resolve_mutation_target(&ctx.project_root, &path, ctx.external_dirs_allowed()).await?;
        if target == root {
            return Err(ToolError::IsADirectory(".".into()));
        }
        if let Ok(metadata) = tokio::fs::metadata(&target).await {
            if metadata.is_dir() {
                return Err(ToolError::IsADirectory(path));
            }
        }
        if let Some(parent) = target.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| ToolError::Io(format!("could not create parent of {path}: {e}")))?;
        }
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        tokio::fs::write(&target, content.as_bytes())
            .await
            .map_err(|e| ToolError::Io(format!("could not write {path}: {e}")))?;
        Ok(ToolOutput {
            content: format!("Wrote {} bytes to {path}", content.len()),
            truncated: false,
        })
    }
}

/// Replace one exact string match in an existing UTF-8 file.
#[derive(Debug, Default, Clone, Copy)]
pub struct EditFileTool;

#[async_trait]
impl Tool for EditFileTool {
    fn definition(&self) -> ToolDefinition {
        definition(
            "edit_file",
            "Replace exactly one exact string match in an existing UTF-8 file. Fails when old_string is missing or appears more than once.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path relative to the project root."},
                    "old_string": {"type": "string", "description": "Exact text to find; must occur exactly once."},
                    "new_string": {"type": "string", "description": "Replacement text; may be empty to delete the match."}
                },
                "required": ["path", "old_string", "new_string"],
                "additionalProperties": false
            }),
        )
    }

    fn required_permissions(&self, args: &Value) -> Vec<PermissionClass> {
        write_permissions(args)
    }

    fn summarize(&self, args: &Value) -> String {
        match path_from_args(args) {
            Some(path) => format!("Edit {path}"),
            None => "Edit file".into(),
        }
    }

    fn risk(&self, args: &Value) -> String {
        risk_for_permissions(&self.required_permissions(args))
    }

    fn affected_paths(&self, args: &Value) -> Vec<String> {
        path_from_args(args).into_iter().collect()
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let obj = required_object(&args, "edit_file")?;
        check_keys(obj, &["path", "old_string", "new_string"])?;
        let path = required_string(obj, "path")?;
        let old_string = required_string(obj, "old_string")?;
        let new_string = required_string_allow_empty(obj, "new_string")?;
        if old_string.len() > MAX_WRITE_BYTES || new_string.len() > MAX_WRITE_BYTES {
            return Err(ToolError::InvalidArguments(format!(
                "edit strings must each be at most {MAX_WRITE_BYTES} bytes"
            )));
        }
        let target =
            resolve_mutation_target(&ctx.project_root, &path, ctx.external_dirs_allowed()).await?;
        let metadata = tokio::fs::metadata(&target)
            .await
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => ToolError::NotFound(path.clone()),
                _ => ToolError::Io(format!("could not access {path}: {e}")),
            })?;
        if metadata.is_dir() {
            return Err(ToolError::IsADirectory(path));
        }
        let bytes = tokio::fs::read(&target)
            .await
            .map_err(|e| ToolError::Io(format!("could not read {path}: {e}")))?;
        if bytes.len() > MAX_WRITE_BYTES * 4 {
            return Err(ToolError::Io(format!(
                "{path} is too large for exact string edit"
            )));
        }
        let text = String::from_utf8(bytes).map_err(|_| ToolError::NotText(path.clone()))?;
        let occurrences = text.matches(&old_string).count();
        if occurrences == 0 {
            return Err(ToolError::TargetNotFound(path));
        }
        if occurrences > 1 {
            return Err(ToolError::AmbiguousTarget { path, occurrences });
        }
        let updated = text.replacen(&old_string, &new_string, 1);
        if updated.len() > MAX_WRITE_BYTES {
            return Err(ToolError::InvalidArguments(format!(
                "resulting file would be {} bytes; the limit is {MAX_WRITE_BYTES} bytes",
                updated.len()
            )));
        }
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        tokio::fs::write(&target, updated.as_bytes())
            .await
            .map_err(|e| ToolError::Io(format!("could not write {path}: {e}")))?;
        Ok(ToolOutput {
            content: format!("Edited {path}: replaced 1 exact match"),
            truncated: false,
        })
    }
}

/// Create a directory (including parents) inside the project.
#[derive(Debug, Default, Clone, Copy)]
pub struct CreateDirTool;

#[async_trait]
impl Tool for CreateDirTool {
    fn definition(&self) -> ToolDefinition {
        definition(
            "create_dir",
            "Create a directory inside the project, including missing parents.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Directory path relative to the project root."}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        )
    }

    fn required_permissions(&self, args: &Value) -> Vec<PermissionClass> {
        write_permissions(args)
    }

    fn summarize(&self, args: &Value) -> String {
        match path_from_args(args) {
            Some(path) => format!("Create directory {path}"),
            None => "Create directory".into(),
        }
    }

    fn risk(&self, args: &Value) -> String {
        risk_for_permissions(&self.required_permissions(args))
    }

    fn affected_paths(&self, args: &Value) -> Vec<String> {
        path_from_args(args).into_iter().collect()
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let obj = required_object(&args, "create_dir")?;
        check_keys(obj, &["path"])?;
        let path = required_string(obj, "path")?;
        let root = tokio::fs::canonicalize(&ctx.project_root)
            .await
            .map_err(|e| ToolError::Io(format!("could not resolve project root: {e}")))?;
        let target =
            resolve_mutation_target(&ctx.project_root, &path, ctx.external_dirs_allowed()).await?;
        if target == root && !is_external_candidate(&path) {
            // Creating the project root is a no-op, not an error.
            return Ok(ToolOutput {
                content: format!("Directory {path} already exists"),
                truncated: false,
            });
        }
        if let Ok(metadata) = tokio::fs::metadata(&target).await {
            if !metadata.is_dir() {
                return Err(ToolError::Io(format!(
                    "path exists and is not a directory: {path}"
                )));
            }
        }
        tokio::fs::create_dir_all(&target)
            .await
            .map_err(|e| ToolError::Io(format!("could not create directory {path}: {e}")))?;
        Ok(ToolOutput {
            content: format!("Created directory {path}"),
            truncated: false,
        })
    }
}

/// Delete a file or directory tree inside the project.
#[derive(Debug, Default, Clone, Copy)]
pub struct DeletePathTool;

#[async_trait]
impl Tool for DeletePathTool {
    fn definition(&self) -> ToolDefinition {
        definition(
            "delete_path",
            "Delete a file or directory tree. Refuses the project root, '.git' metadata, and paths outside the project unless external directories are allowed.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File or directory path relative to the project root."}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        )
    }

    fn required_permissions(&self, args: &Value) -> Vec<PermissionClass> {
        let mut permissions = vec![PermissionClass::Delete];
        if path_from_args(args)
            .as_deref()
            .map(is_external_candidate)
            .unwrap_or(false)
        {
            permissions.push(PermissionClass::ExternalDir);
        }
        permissions
    }

    fn summarize(&self, args: &Value) -> String {
        match path_from_args(args) {
            Some(path) => format!("Delete {path}"),
            None => "Delete path".into(),
        }
    }

    fn risk(&self, args: &Value) -> String {
        risk_for_permissions(&self.required_permissions(args))
    }

    fn affected_paths(&self, args: &Value) -> Vec<String> {
        path_from_args(args).into_iter().collect()
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let obj = required_object(&args, "delete_path")?;
        check_keys(obj, &["path"])?;
        let path = required_string(obj, "path")?;
        let trimmed = path.trim();
        if trimmed == "." || trimmed == "./" || trimmed.is_empty() {
            return Err(ToolError::UnsafePath(
                "refusing to delete the project root".into(),
            ));
        }
        let root = tokio::fs::canonicalize(&ctx.project_root)
            .await
            .map_err(|e| ToolError::Io(format!("could not resolve project root: {e}")))?;
        let target =
            resolve_mutation_target(&ctx.project_root, &path, ctx.external_dirs_allowed()).await?;
        if target == root {
            return Err(ToolError::UnsafePath(
                "refusing to delete the project root".into(),
            ));
        }
        let metadata = tokio::fs::symlink_metadata(&target)
            .await
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => ToolError::NotFound(path.clone()),
                _ => ToolError::Io(format!("could not access {path}: {e}")),
            })?;
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let (kind, content) = if metadata.is_dir() {
            tokio::fs::remove_dir_all(&target)
                .await
                .map_err(|e| ToolError::Io(format!("could not delete directory {path}: {e}")))?;
            ("directory", format!("Deleted directory {path}"))
        } else {
            tokio::fs::remove_file(&target)
                .await
                .map_err(|e| ToolError::Io(format!("could not delete file {path}: {e}")))?;
            ("file", format!("Deleted file {path}"))
        };
        let _ = kind;
        Ok(ToolOutput {
            content,
            truncated: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;
    use tokio_util::sync::CancellationToken;

    fn ctx(root: &Path, limit: usize) -> ToolContext {
        ToolContext::new(root, limit, CancellationToken::new())
    }

    #[tokio::test]
    async fn write_file_creates_parents_and_replaces_content() {
        let dir = tempfile::tempdir().unwrap();
        let out = WriteFileTool
            .execute(
                json!({"path": "src/new/file.txt", "content": "hello"}),
                &ctx(dir.path(), 1024),
            )
            .await
            .unwrap();
        assert!(out.content.contains("Wrote 5 bytes"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("src/new/file.txt")).unwrap(),
            "hello"
        );
        WriteFileTool
            .execute(
                json!({"path": "src/new/file.txt", "content": ""}),
                &ctx(dir.path(), 1024),
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("src/new/file.txt")).unwrap(),
            ""
        );
        let err = WriteFileTool
            .execute(
                json!({"path": ".git/config", "content": "x"}),
                &ctx(dir.path(), 1024),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::UnsafePath(_)));
        let err = WriteFileTool
            .execute(
                json!({"path": "big.txt", "content": "x".repeat(MAX_WRITE_BYTES + 1)}),
                &ctx(dir.path(), 1024),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArguments(_)));
        for args in [
            json!({}),
            json!({"path": 1, "content": "x"}),
            json!({"path": "a.txt"}),
            json!({"path": "a.txt", "content": 5}),
            json!({"path": "a.txt", "content": "x", "extra": true}),
        ] {
            assert!(matches!(
                WriteFileTool
                    .execute(args, &ctx(dir.path(), 1024))
                    .await
                    .unwrap_err(),
                ToolError::InvalidArguments(_)
            ));
        }
    }

    #[tokio::test]
    async fn write_and_delete_refuse_escapes_and_allow_external_only_when_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let abs = outside.path().join("out.txt").to_string_lossy().to_string();

        for bad in ["../out.txt".to_string(), abs.clone()] {
            let err = WriteFileTool
                .execute(json!({"path": bad, "content": "x"}), &ctx(dir.path(), 1024))
                .await
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    ToolError::OutsideProject(_) | ToolError::AbsolutePath(_)
                ),
                "{err}"
            );
        }
        let abs_dir = outside.path().to_string_lossy().to_string();
        let err = DeletePathTool
            .execute(json!({"path": abs_dir}), &ctx(dir.path(), 1024))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::AbsolutePath(_)));

        let external_ctx = ctx(dir.path(), 1024).with_external_dirs(true);
        WriteFileTool
            .execute(
                json!({"path": abs.clone(), "content": "outside"}),
                &external_ctx,
            )
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&abs).unwrap(), "outside");
        // Symlink escapes through a plain relative path are still refused.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
            let err = WriteFileTool
                .execute(
                    json!({"path": "link/other.txt", "content": "x"}),
                    &external_ctx,
                )
                .await
                .unwrap_err();
            assert!(matches!(err, ToolError::OutsideProject(_)));
        }
    }

    #[tokio::test]
    async fn permissions_and_affected_paths_reflect_external_candidates() {
        let tool = WriteFileTool;
        assert_eq!(
            tool.required_permissions(&json!({"path": "a.txt", "content": ""})),
            vec![PermissionClass::WriteProject]
        );
        assert_eq!(
            tool.required_permissions(&json!({"path": "../a.txt", "content": ""})),
            vec![PermissionClass::WriteProject, PermissionClass::ExternalDir]
        );
        assert_eq!(
            DeletePathTool.required_permissions(&json!({"path": "/tmp/a"})),
            vec![PermissionClass::Delete, PermissionClass::ExternalDir]
        );
        assert_eq!(
            tool.affected_paths(&json!({"path": "src/a.rs"})),
            vec!["src/a.rs".to_string()]
        );
        let registry = crate::ToolRegistry::with_builtin_tools();
        assert_eq!(
            registry
                .get("write_file")
                .unwrap()
                .required_permissions(&json!({"path": "a", "content": ""})),
            vec![PermissionClass::WriteProject]
        );
    }

    #[tokio::test]
    async fn edit_file_replaces_exactly_one_match_and_fails_loudly() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("code.txt"), "alpha\nbeta\nalpha\n").unwrap();
        let err = EditFileTool
            .execute(
                json!({"path": "code.txt", "old_string": "alpha", "new_string": "x"}),
                &ctx(dir.path(), 1024),
            )
            .await
            .unwrap_err();
        assert_eq!(
            err,
            ToolError::AmbiguousTarget {
                path: "code.txt".into(),
                occurrences: 2
            }
        );
        let err = EditFileTool
            .execute(
                json!({"path": "code.txt", "old_string": "gamma", "new_string": "x"}),
                &ctx(dir.path(), 1024),
            )
            .await
            .unwrap_err();
        assert_eq!(err, ToolError::TargetNotFound("code.txt".into()));
        let out = EditFileTool
            .execute(
                json!({"path": "code.txt", "old_string": "beta", "new_string": "BETA"}),
                &ctx(dir.path(), 1024),
            )
            .await
            .unwrap();
        assert!(out.content.contains("replaced 1 exact match"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("code.txt")).unwrap(),
            "alpha\nBETA\nalpha\n"
        );
        assert!(matches!(
            EditFileTool
                .execute(
                    json!({"path": "missing.txt", "old_string": "a", "new_string": "b"}),
                    &ctx(dir.path(), 1024)
                )
                .await
                .unwrap_err(),
            ToolError::NotFound(_)
        ));
        assert!(matches!(
            EditFileTool
                .execute(
                    json!({"path": "code.txt", "old_string": "", "new_string": "b"}),
                    &ctx(dir.path(), 1024)
                )
                .await
                .unwrap_err(),
            ToolError::InvalidArguments(_)
        ));
    }

    #[tokio::test]
    async fn create_dir_and_delete_path_cover_files_dirs_and_protected_paths() {
        let dir = tempfile::tempdir().unwrap();
        CreateDirTool
            .execute(json!({"path": "a/b"}), &ctx(dir.path(), 1024))
            .await
            .unwrap();
        assert!(dir.path().join("a/b").is_dir());
        std::fs::write(dir.path().join("a/b/file.txt"), "x").unwrap();
        let err = CreateDirTool
            .execute(json!({"path": "a/b/file.txt"}), &ctx(dir.path(), 1024))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::Io(_)));

        let out = DeletePathTool
            .execute(json!({"path": "a/b/file.txt"}), &ctx(dir.path(), 1024))
            .await
            .unwrap();
        assert!(out.content.contains("Deleted file"));
        let out = DeletePathTool
            .execute(json!({"path": "a"}), &ctx(dir.path(), 1024))
            .await
            .unwrap();
        assert!(out.content.contains("Deleted directory"));
        assert!(!dir.path().join("a").exists());

        for bad in [".", "./", ".git", ".git/config", "../outside"] {
            let err = DeletePathTool
                .execute(json!({"path": bad}), &ctx(dir.path(), 1024))
                .await
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    ToolError::UnsafePath(_)
                        | ToolError::OutsideProject(_)
                        | ToolError::AbsolutePath(_)
                ),
                "{bad}: {err}"
            );
        }
        assert!(matches!(
            DeletePathTool
                .execute(json!({"path": "missing"}), &ctx(dir.path(), 1024))
                .await
                .unwrap_err(),
            ToolError::NotFound(_)
        ));
    }

    #[tokio::test]
    async fn cancelled_context_stops_mutation_tools() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "a").unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let context = ToolContext::new(dir.path(), 1024, cancel);
        assert_eq!(
            WriteFileTool
                .execute(json!({"path": "b.txt", "content": "x"}), &context)
                .await
                .unwrap_err(),
            ToolError::Cancelled
        );
        assert_eq!(
            EditFileTool
                .execute(
                    json!({"path": "a.txt", "old_string": "a", "new_string": "b"}),
                    &context
                )
                .await
                .unwrap_err(),
            ToolError::Cancelled
        );
        assert_eq!(
            CreateDirTool
                .execute(json!({"path": "newdir"}), &context)
                .await
                .unwrap_err(),
            ToolError::Cancelled
        );
        assert_eq!(
            DeletePathTool
                .execute(json!({"path": "a.txt"}), &context)
                .await
                .unwrap_err(),
            ToolError::Cancelled
        );
    }
}
