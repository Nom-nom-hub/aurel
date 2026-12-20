//! Read-only workspace tools: read_file, list_dir, glob and grep.

use crate::walk::collect_project_files;
use crate::{
    cap_output, check_keys, definition, optional_bool, optional_string, optional_u64,
    required_object, required_string, resolve_existing_in_project, Tool, ToolContext, ToolError,
    ToolOutput,
};
use async_trait::async_trait;
use aurel_protocol::{PermissionClass, ToolDefinition};
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;

const MAX_DIR_ENTRIES: usize = 5_000;
const MAX_RANGE_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_SCAN_FILES: usize = 100_000;

/// Read a UTF-8 text file inside the project root, optionally by line range.
#[derive(Debug, Default, Clone, Copy)]
pub struct ReadFileTool;

#[async_trait]
impl Tool for ReadFileTool {
    fn definition(&self) -> ToolDefinition {
        definition(
            "read_file",
            "Read a UTF-8 text file inside the project. Use a path relative to the project root. Optionally pass 1-based inclusive start_line and end_line.",
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "File path relative to the project root, for example src/main.rs."
                    },
                    "start_line": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional first line to return (1-based, inclusive)."
                    },
                    "end_line": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional last line to return (1-based, inclusive)."
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        )
    }

    fn required_permissions(&self, _args: &Value) -> Vec<PermissionClass> {
        vec![PermissionClass::ReadProject]
    }

    fn summarize(&self, args: &Value) -> String {
        match args.get("path").and_then(Value::as_str) {
            Some(path) => {
                let start = args.get("start_line").and_then(Value::as_u64);
                let end = args.get("end_line").and_then(Value::as_u64);
                match (start, end) {
                    (Some(s), Some(e)) => format!("Read {path} lines {s}-{e}"),
                    (Some(s), None) => format!("Read {path} from line {s}"),
                    (None, Some(e)) => format!("Read {path} through line {e}"),
                    (None, None) => format!("Read {path}"),
                }
            }
            None => "Read file".into(),
        }
    }

    fn risk(&self, _args: &Value) -> String {
        "Read-only: reads a project file.".into()
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let obj = required_object(&args, "read_file")?;
        check_keys(obj, &["path", "start_line", "end_line"])?;
        let path = required_string(obj, "path")?;
        let start_line = optional_u64(obj, "start_line")?;
        let end_line = optional_u64(obj, "end_line")?;
        if matches!(start_line, Some(0)) || matches!(end_line, Some(0)) {
            return Err(ToolError::InvalidArguments(
                "line numbers are 1-based and must be at least 1".into(),
            ));
        }
        if let (Some(start), Some(end)) = (start_line, end_line) {
            if end < start {
                return Err(ToolError::InvalidArguments(
                    "'end_line' must be greater than or equal to 'start_line'".into(),
                ));
            }
        }
        let resolved = resolve_existing_in_project(&ctx.project_root, &path).await?;
        let metadata = tokio::fs::metadata(&resolved)
            .await
            .map_err(|e| map_io_error(&path, e))?;
        if metadata.is_dir() {
            return Err(ToolError::IsADirectory(path));
        }

        if start_line.is_some() || end_line.is_some() {
            let mut bytes = Vec::new();
            let file = tokio::fs::File::open(&resolved)
                .await
                .map_err(|e| map_io_error(&path, e))?;
            file.take(MAX_RANGE_FILE_BYTES + 1)
                .read_to_end(&mut bytes)
                .await
                .map_err(|e| ToolError::Io(format!("could not read {path}: {e}")))?;
            if bytes.len() as u64 > MAX_RANGE_FILE_BYTES {
                return Err(ToolError::Io(format!(
                    "{path} is too large to read by line range (limit {MAX_RANGE_FILE_BYTES} bytes)"
                )));
            }
            let text = std::str::from_utf8(&bytes).map_err(|_| ToolError::NotText(path.clone()))?;
            let lines: Vec<&str> = text.lines().collect();
            let start = start_line.unwrap_or(1) as usize;
            if start > lines.len() {
                return Err(ToolError::InvalidArguments(format!(
                    "start_line {start} is beyond the end of {path} ({} lines)",
                    lines.len()
                )));
            }
            let end = end_line
                .map(|v| v as usize)
                .unwrap_or(lines.len())
                .min(lines.len());
            let mut selected = lines[start - 1..end].join("\n");
            if end == lines.len() && text.ends_with('\n') {
                selected.push('\n');
            }
            let (content, truncated) = cap_output(&selected, ctx.max_output_bytes);
            return Ok(ToolOutput { content, truncated });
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
                std::str::from_utf8(&slice[..err.valid_up_to()]).unwrap_or("")
            }
            Err(_) => return Err(ToolError::NotText(path)),
        };
        let mut content = text.to_string();
        if truncated {
            content.push_str("\n... [truncated]");
        }
        Ok(ToolOutput { content, truncated })
    }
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

/// List entries in a directory inside the project root.
#[derive(Debug, Default, Clone, Copy)]
pub struct ListDirTool;

#[async_trait]
impl Tool for ListDirTool {
    fn definition(&self) -> ToolDefinition {
        definition(
            "list_dir",
            "List files and directories inside a project directory. Directories end with '/'.",
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Directory path relative to the project root. Defaults to '.'."
                    }
                },
                "additionalProperties": false
            }),
        )
    }

    fn required_permissions(&self, _args: &Value) -> Vec<PermissionClass> {
        vec![PermissionClass::ReadProject]
    }

    fn summarize(&self, args: &Value) -> String {
        let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
        format!("List {path}")
    }

    fn risk(&self, _args: &Value) -> String {
        "Read-only: lists a project directory.".into()
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let obj = required_object(&args, "list_dir")?;
        check_keys(obj, &["path"])?;
        let path = match optional_string(obj, "path")? {
            Some(value) if !value.trim().is_empty() => value,
            _ => ".".to_string(),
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
            output.push_str("\n... [truncated]");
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

/// Find project files matching a glob pattern.
#[derive(Debug, Default, Clone, Copy)]
pub struct GlobTool;

#[async_trait]
impl Tool for GlobTool {
    fn definition(&self) -> ToolDefinition {
        definition(
            "glob",
            "Find files in the project by glob pattern. Supports *, ** and ?. Respects .gitignore, skips symlinks and binary files.",
            json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Glob pattern relative to the base path, for example **/*.rs or src/*.txt."
                    },
                    "path": {
                        "type": "string",
                        "description": "Optional base directory relative to the project root. Defaults to '.'."
                    }
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
        )
    }

    fn required_permissions(&self, _args: &Value) -> Vec<PermissionClass> {
        vec![PermissionClass::ReadProject]
    }

    fn summarize(&self, args: &Value) -> String {
        let pattern = args.get("pattern").and_then(Value::as_str).unwrap_or("");
        let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
        format!("Find {pattern} in {path}")
    }

    fn risk(&self, _args: &Value) -> String {
        "Read-only: searches project file names.".into()
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let obj = required_object(&args, "glob")?;
        check_keys(obj, &["pattern", "path"])?;
        let pattern = required_string(obj, "pattern")?;
        if pattern.starts_with('/') || pattern.starts_with('\\') || pattern.contains("..") {
            return Err(ToolError::InvalidArguments(
                "glob pattern must be relative and must not contain '..'".into(),
            ));
        }
        let base = optional_string(obj, "path")?.unwrap_or_else(|| ".".into());
        let base = if base.trim().is_empty() {
            ".".into()
        } else {
            base
        };
        let resolved = resolve_existing_in_project(&ctx.project_root, &base).await?;
        if !resolved.is_dir() {
            return Err(ToolError::NotADirectory(base));
        }
        let canonical_root = tokio::fs::canonicalize(&ctx.project_root)
            .await
            .map_err(|e| {
                ToolError::Io(format!(
                    "could not resolve project root {}: {e}",
                    ctx.project_root.display()
                ))
            })?;
        let base_rel = resolved
            .strip_prefix(&canonical_root)
            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();

        let mut matches = Vec::new();
        for file in collect_project_files(&canonical_root, MAX_SCAN_FILES) {
            if ctx.cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let candidate = if base_rel.is_empty() {
                file.rel_path.as_str()
            } else {
                match file.rel_path.strip_prefix(&format!("{base_rel}/")) {
                    Some(rest) => rest,
                    None => continue,
                }
            };
            if crate::walk::glob_match(&pattern, candidate) {
                matches.push(file.rel_path);
            }
        }
        matches.sort();
        let content = if matches.is_empty() {
            "(no matches)".to_string()
        } else {
            matches.join("\n")
        };
        let (content, truncated) = cap_output(&content, ctx.max_output_bytes);
        Ok(ToolOutput { content, truncated })
    }
}

/// Literal text search across project files.
#[derive(Debug, Default, Clone, Copy)]
pub struct GrepTool;

#[async_trait]
impl Tool for GrepTool {
    fn definition(&self) -> ToolDefinition {
        definition(
            "grep",
            "Search project files for literal text. Respects .gitignore, skips symlinks and binary files, and returns path:line: text.",
            json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Literal text to search for."
                    },
                    "path": {
                        "type": "string",
                        "description": "Optional base directory relative to the project root. Defaults to '.'."
                    },
                    "case_sensitive": {
                        "type": "boolean",
                        "description": "Match case when true (default true)."
                    }
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        )
    }

    fn required_permissions(&self, _args: &Value) -> Vec<PermissionClass> {
        vec![PermissionClass::ReadProject]
    }

    fn summarize(&self, args: &Value) -> String {
        let query = args.get("query").and_then(Value::as_str).unwrap_or("");
        let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
        format!("Search '{query}' in {path}")
    }

    fn risk(&self, _args: &Value) -> String {
        "Read-only: searches project file contents.".into()
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let obj = required_object(&args, "grep")?;
        check_keys(obj, &["query", "path", "case_sensitive"])?;
        let query = required_string(obj, "query")?;
        if query.chars().count() > 1_000 {
            return Err(ToolError::InvalidArguments(
                "'query' must be at most 1000 characters".into(),
            ));
        }
        let base = optional_string(obj, "path")?.unwrap_or_else(|| ".".into());
        let base = if base.trim().is_empty() {
            ".".into()
        } else {
            base
        };
        let case_sensitive = optional_bool(obj, "case_sensitive")?.unwrap_or(true);
        let resolved = resolve_existing_in_project(&ctx.project_root, &base).await?;
        if !resolved.is_dir() {
            return Err(ToolError::NotADirectory(base));
        }
        let canonical_root = tokio::fs::canonicalize(&ctx.project_root)
            .await
            .map_err(|e| {
                ToolError::Io(format!(
                    "could not resolve project root {}: {e}",
                    ctx.project_root.display()
                ))
            })?;
        let base_rel = resolved
            .strip_prefix(&canonical_root)
            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        let needle = if case_sensitive {
            query
        } else {
            query.to_lowercase()
        };

        let limit = ctx.max_output_bytes;
        let mut output = String::new();
        let mut truncated = false;
        'files: for file in collect_project_files(&canonical_root, MAX_SCAN_FILES) {
            if ctx.cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            if !base_rel.is_empty() && !file.rel_path.starts_with(&format!("{base_rel}/")) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(canonical_root.join(&file.rel_path)) else {
                continue;
            };
            for (line_index, line) in text.lines().enumerate() {
                let matched = if case_sensitive {
                    line.contains(&needle)
                } else {
                    line.to_lowercase().contains(&needle)
                };
                if !matched {
                    continue;
                }
                let entry = format!("{}:{}: {}", file.rel_path, line_index + 1, line);
                let extra = entry.len() + if output.is_empty() { 0 } else { 1 };
                if output.len() + extra > limit {
                    truncated = true;
                    break 'files;
                }
                if !output.is_empty() {
                    output.push('\n');
                }
                output.push_str(&entry);
            }
        }
        if output.is_empty() && !truncated {
            output.push_str("(no matches)");
        }
        if truncated {
            output.push_str("\n... [truncated]");
        }
        Ok(ToolOutput {
            content: output,
            truncated,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use tokio_util::sync::CancellationToken;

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
    async fn read_file_truncates_at_limit_and_keeps_utf8_boundary() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "big.txt", b"abcdefghij");
        let out = ReadFileTool
            .execute(json!({"path": "big.txt"}), &ctx(dir.path(), 4))
            .await
            .unwrap();
        assert!(out.truncated);
        assert!(out.content.starts_with("abcd\n"));
        assert!(out.content.contains("truncated"));

        write(dir.path(), "utf8.txt", "héllo".as_bytes());
        let out = ReadFileTool
            .execute(json!({"path": "utf8.txt"}), &ctx(dir.path(), 2))
            .await
            .unwrap();
        assert!(out.truncated);
        assert!(out.content.starts_with("h\n"));
    }

    #[tokio::test]
    async fn read_file_line_range_is_inclusive_and_strict() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "lines.txt", b"one\ntwo\nthree\nfour\n");
        let out = ReadFileTool
            .execute(
                json!({"path": "lines.txt", "start_line": 2, "end_line": 3}),
                &ctx(dir.path(), 1024),
            )
            .await
            .unwrap();
        assert_eq!(out.content, "two\nthree");
        let out = ReadFileTool
            .execute(
                json!({"path": "lines.txt", "start_line": 3}),
                &ctx(dir.path(), 1024),
            )
            .await
            .unwrap();
        assert_eq!(out.content, "three\nfour\n");
        let err = ReadFileTool
            .execute(
                json!({"path": "lines.txt", "start_line": 0}),
                &ctx(dir.path(), 1024),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArguments(_)));
        let err = ReadFileTool
            .execute(
                json!({"path": "lines.txt", "start_line": 3, "end_line": 2}),
                &ctx(dir.path(), 1024),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArguments(_)));
        let err = ReadFileTool
            .execute(
                json!({"path": "lines.txt", "start_line": 99}),
                &ctx(dir.path(), 1024),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArguments(_)));
        let err = ReadFileTool
            .execute(
                json!({"path": "lines.txt", "end_line": "3"}),
                &ctx(dir.path(), 1024),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArguments(_)));
    }

    #[tokio::test]
    async fn read_file_rejects_parent_traversal_absolute_paths_and_symlink_escape() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        write(outside.path(), "secret.txt", b"top secret");
        let abs = outside
            .path()
            .join("secret.txt")
            .to_string_lossy()
            .to_string();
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

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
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
    }

    #[tokio::test]
    async fn read_file_reports_missing_directory_binary_and_validates_args() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        write(dir.path(), "binary.bin", &[0xff, 0xfe, 0xfd]);
        assert!(matches!(
            ReadFileTool
                .execute(json!({"path": "missing.txt"}), &ctx(dir.path(), 1024))
                .await
                .unwrap_err(),
            ToolError::NotFound(_)
        ));
        assert!(matches!(
            ReadFileTool
                .execute(json!({"path": "sub"}), &ctx(dir.path(), 1024))
                .await
                .unwrap_err(),
            ToolError::IsADirectory(_)
        ));
        assert!(matches!(
            ReadFileTool
                .execute(json!({"path": "binary.bin"}), &ctx(dir.path(), 1024))
                .await
                .unwrap_err(),
            ToolError::NotText(_)
        ));
        for args in [
            json!({}),
            json!({"path": 5}),
            json!({"path": ""}),
            json!({"path": "a", "x": 1}),
        ] {
            assert!(matches!(
                ReadFileTool
                    .execute(args, &ctx(dir.path(), 1024))
                    .await
                    .unwrap_err(),
                ToolError::InvalidArguments(_)
            ));
        }
    }

    #[tokio::test]
    async fn list_dir_sorts_and_handles_empty_truncation_and_non_dirs() {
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

        let empty = tempfile::tempdir().unwrap();
        let out = ListDirTool
            .execute(json!({}), &ctx(empty.path(), 1024))
            .await
            .unwrap();
        assert_eq!(out.content, "(empty directory)");
        assert!(matches!(
            ListDirTool
                .execute(json!({"path": ".."}), &ctx(empty.path(), 1024))
                .await
                .unwrap_err(),
            ToolError::OutsideProject(_)
        ));

        let many = tempfile::tempdir().unwrap();
        for i in 0..20 {
            write(many.path(), &format!("file_{i:02}.txt"), b"x");
        }
        let out = ListDirTool
            .execute(json!({"path": "."}), &ctx(many.path(), 16))
            .await
            .unwrap();
        assert!(out.truncated);
        assert!(out.content.contains("truncated"));
        assert!(out.content.len() <= 16 + 40);
        assert!(!out.content.contains("file_19"));

        let err = ListDirTool
            .execute(json!({"path": "a.txt"}), &ctx(dir.path(), 1024))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::NotADirectory(_)));
    }

    #[tokio::test]
    async fn glob_respects_gitignore_binary_and_patterns() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), ".gitignore", b"ignored/\n*.log\n");
        write(dir.path(), "src/main.rs", b"fn main() {}\n");
        write(dir.path(), "src/lib.rs", b"pub fn x() {}\n");
        write(dir.path(), "src/readme.txt", b"hello\n");
        write(dir.path(), "ignored/a.rs", b"x");
        write(dir.path(), "build.log", b"x");
        write(dir.path(), "src/bin.dat", &[0, 1, 2]);
        let out = GlobTool
            .execute(json!({"pattern": "**/*.rs"}), &ctx(dir.path(), 4096))
            .await
            .unwrap();
        assert_eq!(out.content, "src/lib.rs\nsrc/main.rs");
        let out = GlobTool
            .execute(
                json!({"pattern": "*.txt", "path": "src"}),
                &ctx(dir.path(), 4096),
            )
            .await
            .unwrap();
        assert_eq!(out.content, "src/readme.txt");
        let out = GlobTool
            .execute(json!({"pattern": "*.rs"}), &ctx(dir.path(), 4096))
            .await
            .unwrap();
        assert_eq!(out.content, "(no matches)");
        let err = GlobTool
            .execute(json!({"pattern": "../*.rs"}), &ctx(dir.path(), 4096))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArguments(_)));
    }

    #[tokio::test]
    async fn grep_searches_literal_text_skips_binary_and_respects_case() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), ".gitignore", b"skip.txt\n");
        write(
            dir.path(),
            "src/main.rs",
            b"fn main() {\n    let Needle = 1;\n}\n",
        );
        write(
            dir.path(),
            "src/other.rs",
            b"needle here\nand needle again\n",
        );
        write(dir.path(), "skip.txt", b"needle hidden\n");
        write(
            dir.path(),
            "blob.bin",
            &[0, b'n', b'e', b'e', b'd', b'l', b'e'],
        );
        let out = GrepTool
            .execute(json!({"query": "Needle"}), &ctx(dir.path(), 4096))
            .await
            .unwrap();
        assert_eq!(out.content, "src/main.rs:2:     let Needle = 1;");
        let out = GrepTool
            .execute(
                json!({"query": "needle", "case_sensitive": false, "path": "src"}),
                &ctx(dir.path(), 4096),
            )
            .await
            .unwrap();
        assert!(out.content.contains("src/main.rs:2:"));
        assert!(out.content.contains("src/other.rs:2:"));
        assert!(!out.content.contains("skip.txt"));
        let out = GrepTool
            .execute(json!({"query": "absent"}), &ctx(dir.path(), 4096))
            .await
            .unwrap();
        assert_eq!(out.content, "(no matches)");
    }

    #[tokio::test]
    async fn cancelled_context_stops_read_only_tools() {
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
        assert_eq!(
            GlobTool
                .execute(json!({"pattern": "*"}), &context)
                .await
                .unwrap_err(),
            ToolError::Cancelled
        );
        assert_eq!(
            GrepTool
                .execute(json!({"query": "a"}), &context)
                .await
                .unwrap_err(),
            ToolError::Cancelled
        );
    }
}
