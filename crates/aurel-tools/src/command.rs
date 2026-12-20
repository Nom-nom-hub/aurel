//! Command execution and Git tools.
//!
//! On Windows the default shell is PowerShell; `cmd` is explicit. A Unix shell
//! is never assumed on Windows and `cmd` is never used on non-Windows hosts.

use crate::{
    check_keys, definition, is_external_candidate, optional_bool, optional_string, optional_u64,
    required_object, required_string, resolve_existing_in_project, resolve_mutation_target,
    risk_for_permissions, truncate_utf8, Tool, ToolContext, ToolError, ToolOutput,
};
use async_trait::async_trait;
use aurel_protocol::{PermissionClass, ToolDefinition};
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

#[cfg(unix)]
use std::os::unix::process::CommandExt;

/// Decide which program and arguments run a shell command. Pure so tests can
/// assert Windows behavior on any host.
pub fn shell_invocation(
    target_os: &str,
    shell: &str,
    command: &str,
) -> Result<(String, Vec<String>), ToolError> {
    let shell = shell.trim().to_ascii_lowercase();
    let shell = if shell.is_empty() || shell == "default" {
        if target_os.eq_ignore_ascii_case("windows") {
            "powershell"
        } else {
            "sh"
        }
    } else {
        shell.as_str()
    };
    if target_os.eq_ignore_ascii_case("windows") {
        match shell {
            "powershell" => Ok((
                "powershell.exe".into(),
                vec![
                    "-NoLogo".into(),
                    "-NoProfile".into(),
                    "-NonInteractive".into(),
                    "-Command".into(),
                    command.into(),
                ],
            )),
            "cmd" => Ok(("cmd.exe".into(), vec!["/C".into(), command.into()])),
            "sh" | "bash" => Err(ToolError::InvalidArguments(format!(
                "shell '{shell}' is not used on Windows; choose 'powershell' or 'cmd'"
            ))),
            other => Err(ToolError::InvalidArguments(format!(
                "unknown shell '{other}' (expected default, powershell or cmd on Windows)"
            ))),
        }
    } else {
        match shell {
            "sh" => Ok(("/bin/sh".into(), vec!["-c".into(), command.into()])),
            "bash" => Ok(("bash".into(), vec!["-c".into(), command.into()])),
            "powershell" | "cmd" => Err(ToolError::InvalidArguments(format!(
                "shell '{shell}' is only available on Windows; choose 'sh' or 'bash'"
            ))),
            other => Err(ToolError::InvalidArguments(format!(
                "unknown shell '{other}' (expected default, sh or bash on this platform)"
            ))),
        }
    }
}

/// Heuristic detection for commands that install or change dependencies.
/// Documented best-effort: `installs_dependencies: true` can be passed to be
/// explicit.
pub fn command_installs_dependencies(command: &str) -> bool {
    let lower = command.to_ascii_lowercase();
    for segment in lower.split(['\n', ';', '|', '&']) {
        let tokens: Vec<&str> = segment.split_whitespace().collect();
        let first = tokens.first().copied().unwrap_or("");
        let second = tokens.get(1).copied().unwrap_or("");
        let third = tokens.get(2).copied().unwrap_or("");
        let mut matched = matches!(
            (first, second),
            ("cargo", "add")
                | ("cargo", "install")
                | ("npm", "install")
                | ("npm", "i")
                | ("npm", "add")
                | ("npm", "ci")
                | ("yarn", "add")
                | ("yarn", "install")
                | ("pnpm", "add")
                | ("pnpm", "install")
                | ("pip", "install")
                | ("pip3", "install")
                | ("poetry", "add")
                | ("go", "get")
                | ("go", "install")
                | ("gem", "install")
                | ("composer", "require")
        );
        matched = matched
            || matches!((first, second, third), ("uv", "pip", "install"))
            || matches!((first, second, third), ("dotnet", "add", "package"))
            || (matches!(first, "python" | "python3" | "py")
                && second == "-m"
                && third == "pip"
                && tokens.get(3) == Some(&"install"));
        if matched {
            return true;
        }
    }
    false
}

#[derive(Debug)]
struct ProcessOutput {
    exit_code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    cancelled: bool,
}

async fn read_capped<R: AsyncRead + Unpin>(mut reader: R, cap: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                if out.len() < cap {
                    let take = (cap - out.len()).min(read);
                    out.extend_from_slice(&chunk[..take]);
                }
            }
        }
    }
    out
}

async fn run_process(
    program: &str,
    args: &[String],
    cwd: &Path,
    cancel: &CancellationToken,
    limit: usize,
) -> Result<ProcessOutput, ToolError> {
    if cancel.is_cancelled() {
        return Ok(ProcessOutput {
            exit_code: None,
            stdout: Vec::new(),
            stderr: Vec::new(),
            cancelled: true,
        });
    }
    let mut command_builder = Command::new(program);
    command_builder
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        // Put the shell in its own process group so cancellation can kill the
        // whole command tree, not only the shell process.
        command_builder.as_std_mut().process_group(0);
    }
    let mut child = command_builder
        .spawn()
        .map_err(|e| ToolError::Io(format!("could not start '{program}': {e}")))?;
    let child_pid = child.id();
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ToolError::Io("could not capture stdout".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| ToolError::Io("could not capture stderr".into()))?;
    let read_cap = limit.saturating_add(1);
    let mut out_task = tokio::spawn(read_capped(stdout, read_cap));
    let mut err_task = tokio::spawn(read_capped(stderr, read_cap));

    let wait_result = {
        let wait = child.wait();
        tokio::pin!(wait);
        tokio::select! {
            _ = cancel.cancelled() => None,
            status = &mut wait => Some(status),
        }
    };
    let status = match wait_result {
        None => {
            terminate_process_tree(child_pid, &mut child).await;
            let _ = child.wait().await;
            drain_or_abort(&mut out_task).await;
            drain_or_abort(&mut err_task).await;
            return Ok(ProcessOutput {
                exit_code: None,
                stdout: Vec::new(),
                stderr: Vec::new(),
                cancelled: true,
            });
        }
        Some(Ok(status)) => status,
        Some(Err(err)) => {
            terminate_process_tree(child_pid, &mut child).await;
            drain_or_abort(&mut out_task).await;
            drain_or_abort(&mut err_task).await;
            return Err(ToolError::Io(format!(
                "could not wait for '{program}': {err}"
            )));
        }
    };
    let stdout = out_task.await.unwrap_or_default();
    let stderr = err_task.await.unwrap_or_default();
    Ok(ProcessOutput {
        exit_code: status.code(),
        stdout,
        stderr,
        cancelled: false,
    })
}

async fn terminate_process_tree(pid: Option<u32>, child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        // kill(1) with a negative pid signals the process group created above.
        // The `--` separator is required by procps-ng so the negative group id
        // is treated as a pid, not as an option.
        let _ = std::process::Command::new("kill")
            .args(["-KILL", "--", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(windows)]
    if let Some(pid) = pid {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill().await;
}

async fn drain_or_abort(task: &mut tokio::task::JoinHandle<Vec<u8>>) {
    if tokio::time::timeout(std::time::Duration::from_millis(750), &mut *task)
        .await
        .is_err()
    {
        task.abort();
    }
}

fn compose_process_output(
    exit_code: Option<i32>,
    stdout: &[u8],
    stderr: &[u8],
    limit: usize,
) -> (String, bool) {
    let code = exit_code
        .map(|c| c.to_string())
        .unwrap_or_else(|| "none (terminated)".into());
    let header = format!("exit_code: {code}\nstdout:\n");
    let middle = "\nstderr:\n";
    let notice = "\n... [output truncated]";
    let stdout_text = String::from_utf8_lossy(stdout);
    let stderr_text = String::from_utf8_lossy(stderr);
    let mut stream_truncated = stdout.len() > limit || stderr.len() > limit;
    let body_budget = limit.saturating_sub(header.len() + middle.len() + notice.len() + 1);
    // Give stdout up to two thirds, then let stderr use whatever remains.
    let stdout_budget = body_budget.saturating_mul(2) / 3;
    let (stdout_show, out_cut) = truncate_utf8(&stdout_text, stdout_budget);
    let stderr_budget = body_budget.saturating_sub(stdout_show.len());
    let (stderr_show, err_cut) = truncate_utf8(&stderr_text, stderr_budget);
    stream_truncated |= out_cut || err_cut;
    let mut content = format!("{header}{stdout_show}{middle}{stderr_show}");
    if stream_truncated {
        content.push_str(notice);
    }
    (content, stream_truncated)
}

/// Execute a shell command inside the project (or an allowed directory).
#[derive(Debug, Default, Clone, Copy)]
pub struct RunCommandTool;

#[async_trait]
impl Tool for RunCommandTool {
    fn definition(&self) -> ToolDefinition {
        definition(
            "run_command",
            "Run a shell command. On Windows the default shell is PowerShell; use shell 'cmd' for cmd.exe. On other systems the default shell is /bin/sh. Returns exit code, stdout and stderr with output caps. Install commands require the install-dependencies permission.",
            json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "Command line text to run in the selected shell."},
                    "shell": {
                        "type": "string",
                        "enum": ["default", "sh", "bash", "powershell", "cmd"],
                        "description": "Shell to use. Defaults to PowerShell on Windows and /bin/sh elsewhere."
                    },
                    "cwd": {"type": "string", "description": "Optional working directory relative to the project root."},
                    "installs_dependencies": {"type": "boolean", "description": "Set true when the command installs or changes dependencies."}
                },
                "required": ["command"],
                "additionalProperties": false
            }),
        )
    }

    fn required_permissions(&self, args: &Value) -> Vec<PermissionClass> {
        let mut permissions = vec![PermissionClass::RunCommand];
        let command = args.get("command").and_then(Value::as_str).unwrap_or("");
        let explicit_install = args
            .get("installs_dependencies")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if explicit_install || command_installs_dependencies(command) {
            permissions.push(PermissionClass::InstallDeps);
        }
        if args
            .get("cwd")
            .and_then(Value::as_str)
            .map(is_external_candidate)
            .unwrap_or(false)
        {
            permissions.push(PermissionClass::ExternalDir);
        }
        permissions
    }

    fn summarize(&self, args: &Value) -> String {
        let command = args.get("command").and_then(Value::as_str).unwrap_or("");
        let clipped: String = command.chars().take(80).collect();
        if command.chars().count() > 80 {
            format!("Run `{clipped}...`")
        } else {
            format!("Run `{clipped}`")
        }
    }

    fn risk(&self, args: &Value) -> String {
        let perms = self.required_permissions(args);
        let mut line = risk_for_permissions(&perms);
        if perms.contains(&PermissionClass::InstallDeps) {
            line.push_str(" This command appears to install or change dependencies.");
        }
        line
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let obj = required_object(&args, "run_command")?;
        check_keys(obj, &["command", "shell", "cwd", "installs_dependencies"])?;
        let command = required_string(obj, "command")?;
        if command.len() > 65_536 {
            return Err(ToolError::InvalidArguments(
                "'command' must be at most 65536 bytes".into(),
            ));
        }
        let shell = optional_string(obj, "shell")?.unwrap_or_else(|| "default".into());
        let _ = optional_bool(obj, "installs_dependencies")?;
        let cwd_arg = optional_string(obj, "cwd")?.unwrap_or_else(|| ".".into());
        let cwd_arg = if cwd_arg.trim().is_empty() {
            ".".to_string()
        } else {
            cwd_arg
        };
        let cwd = resolve_cwd(ctx, &cwd_arg).await?;
        let target_os = if cfg!(windows) { "windows" } else { "unix" };
        let (program, shell_args) = shell_invocation(target_os, &shell, &command)?;
        let output = run_process(
            &program,
            &shell_args,
            &cwd,
            &ctx.cancel,
            ctx.max_output_bytes,
        )
        .await?;
        if output.cancelled {
            return Err(ToolError::Cancelled);
        }
        let (content, truncated) = compose_process_output(
            output.exit_code,
            &output.stdout,
            &output.stderr,
            ctx.max_output_bytes,
        );
        Ok(ToolOutput { content, truncated })
    }
}

async fn resolve_cwd(ctx: &ToolContext, cwd_arg: &str) -> Result<PathBuf, ToolError> {
    let resolved = if is_external_candidate(cwd_arg) {
        if !ctx.external_dirs_allowed() {
            return Err(ToolError::OutsideProject(cwd_arg.to_string()));
        }
        resolve_mutation_target(&ctx.project_root, cwd_arg, true).await?
    } else {
        resolve_existing_in_project(&ctx.project_root, cwd_arg).await?
    };
    let metadata = tokio::fs::metadata(&resolved)
        .await
        .map_err(|e| ToolError::Io(format!("could not access working directory {cwd_arg}: {e}")))?;
    if !metadata.is_dir() {
        return Err(ToolError::NotADirectory(cwd_arg.to_string()));
    }
    Ok(resolved)
}

fn validate_git_relative_path(path: &str) -> Result<String, ToolError> {
    if path.trim().is_empty() {
        return Err(ToolError::InvalidArguments("path must not be empty".into()));
    }
    if path.starts_with('-') {
        return Err(ToolError::InvalidArguments(format!(
            "path must not start with '-': {path}"
        )));
    }
    let candidate = Path::new(path);
    if candidate.is_absolute() || path.starts_with('/') || path.starts_with('\\') {
        return Err(ToolError::AbsolutePath(path.to_string()));
    }
    for component in candidate.components() {
        match component {
            Component::Normal(name) => {
                if name == ".git" {
                    return Err(ToolError::UnsafePath(format!(
                        "refusing to touch Git metadata path '{path}'"
                    )));
                }
            }
            Component::CurDir => {}
            Component::ParentDir => return Err(ToolError::OutsideProject(path.to_string())),
            Component::RootDir | Component::Prefix(_) => {
                return Err(ToolError::AbsolutePath(path.to_string()))
            }
        }
    }
    Ok(path.to_string())
}

fn validate_branch_name(branch: &str) -> Result<(), ToolError> {
    if branch.is_empty() || branch.len() > 200 {
        return Err(ToolError::InvalidArguments(
            "'branch' must be 1 to 200 characters".into(),
        ));
    }
    if branch.starts_with('-')
        || branch.contains("..")
        || branch.ends_with('/')
        || branch.ends_with(".lock")
        || branch
            .chars()
            .any(|ch| !(ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '/' | '-')))
    {
        return Err(ToolError::InvalidArguments(format!(
            "invalid branch name '{branch}'"
        )));
    }
    if branch
        .split('/')
        .any(|part| part.is_empty() || part.starts_with('.'))
    {
        return Err(ToolError::InvalidArguments(format!(
            "invalid branch name '{branch}'"
        )));
    }
    Ok(())
}

async fn run_git(args: &[String], ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
    let cwd = tokio::fs::canonicalize(&ctx.project_root)
        .await
        .map_err(|e| {
            ToolError::Io(format!(
                "could not resolve project root {}: {e}",
                ctx.project_root.display()
            ))
        })?;
    let output = run_process("git", args, &cwd, &ctx.cancel, ctx.max_output_bytes).await?;
    if output.cancelled {
        return Err(ToolError::Cancelled);
    }
    let (content, truncated) = compose_process_output(
        output.exit_code,
        &output.stdout,
        &output.stderr,
        ctx.max_output_bytes,
    );
    if output.exit_code != Some(0) {
        return Err(ToolError::CommandFailed(content));
    }
    Ok(ToolOutput { content, truncated })
}

/// `git status`
#[derive(Debug, Default, Clone, Copy)]
pub struct GitStatusTool;

#[async_trait]
impl Tool for GitStatusTool {
    fn definition(&self) -> ToolDefinition {
        definition(
            "git_status",
            "Show Git working tree status for the project.",
            json!({
                "type": "object",
                "properties": {
                    "short": {"type": "boolean", "description": "Use short format (default true)."}
                },
                "additionalProperties": false
            }),
        )
    }

    fn required_permissions(&self, _args: &Value) -> Vec<PermissionClass> {
        vec![PermissionClass::ReadProject]
    }

    fn summarize(&self, _args: &Value) -> String {
        "Git status".into()
    }

    fn risk(&self, _args: &Value) -> String {
        "Read-only: queries Git status.".into()
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let obj = required_object(&args, "git_status")?;
        check_keys(obj, &["short"])?;
        let short = optional_bool(obj, "short")?.unwrap_or(true);
        let mut argv = vec!["status".to_string()];
        if short {
            argv.push("--short".into());
        }
        run_git(&argv, ctx).await
    }
}

/// `git diff`
#[derive(Debug, Default, Clone, Copy)]
pub struct GitDiffTool;

#[async_trait]
impl Tool for GitDiffTool {
    fn definition(&self) -> ToolDefinition {
        definition(
            "git_diff",
            "Show Git diff for the working tree or staged changes, optionally limited to one path.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Optional project-relative path."},
                    "staged": {"type": "boolean", "description": "Show staged changes when true."}
                },
                "additionalProperties": false
            }),
        )
    }

    fn required_permissions(&self, _args: &Value) -> Vec<PermissionClass> {
        vec![PermissionClass::ReadProject]
    }

    fn summarize(&self, args: &Value) -> String {
        let staged = args.get("staged").and_then(Value::as_bool).unwrap_or(false);
        match args.get("path").and_then(Value::as_str) {
            Some(path) => format!("Git diff{} {path}", if staged { " --staged" } else { "" }),
            None => format!("Git diff{}", if staged { " --staged" } else { "" }),
        }
    }

    fn risk(&self, _args: &Value) -> String {
        "Read-only: queries Git diff.".into()
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let obj = required_object(&args, "git_diff")?;
        check_keys(obj, &["path", "staged"])?;
        let staged = optional_bool(obj, "staged")?.unwrap_or(false);
        let path = optional_string(obj, "path")?;
        let mut argv = vec!["diff".to_string()];
        if staged {
            argv.push("--staged".into());
        }
        if let Some(path) = path {
            let path = validate_git_relative_path(&path)?;
            argv.push("--".into());
            argv.push(path);
        }
        run_git(&argv, ctx).await
    }
}

/// `git log`
#[derive(Debug, Default, Clone, Copy)]
pub struct GitLogTool;

#[async_trait]
impl Tool for GitLogTool {
    fn definition(&self) -> ToolDefinition {
        definition(
            "git_log",
            "Show recent Git commits in oneline form.",
            json!({
                "type": "object",
                "properties": {
                    "limit": {"type": "integer", "minimum": 1, "maximum": 50, "description": "Number of commits (default 10)."}
                },
                "additionalProperties": false
            }),
        )
    }

    fn required_permissions(&self, _args: &Value) -> Vec<PermissionClass> {
        vec![PermissionClass::ReadProject]
    }

    fn summarize(&self, args: &Value) -> String {
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(10);
        format!("Git log ({limit})")
    }

    fn risk(&self, _args: &Value) -> String {
        "Read-only: queries Git history.".into()
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let obj = required_object(&args, "git_log")?;
        check_keys(obj, &["limit"])?;
        let limit = optional_u64(obj, "limit")?.unwrap_or(10);
        if !(1..=50).contains(&limit) {
            return Err(ToolError::InvalidArguments(
                "'limit' must be between 1 and 50".into(),
            ));
        }
        let argv = vec![
            "log".to_string(),
            "-n".into(),
            limit.to_string(),
            "--oneline".into(),
        ];
        run_git(&argv, ctx).await
    }
}

/// `git add`
#[derive(Debug, Default, Clone, Copy)]
pub struct GitAddTool;

#[async_trait]
impl Tool for GitAddTool {
    fn definition(&self) -> ToolDefinition {
        definition(
            "git_add",
            "Stage one or more project-relative paths in Git.",
            json!({
                "type": "object",
                "properties": {
                    "paths": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 100,
                        "items": {"type": "string"},
                        "description": "Project-relative paths to stage."
                    }
                },
                "required": ["paths"],
                "additionalProperties": false
            }),
        )
    }

    fn required_permissions(&self, _args: &Value) -> Vec<PermissionClass> {
        vec![PermissionClass::ModifyGit]
    }

    fn summarize(&self, args: &Value) -> String {
        let count = args
            .get("paths")
            .and_then(Value::as_array)
            .map(|a| a.len())
            .unwrap_or(0);
        format!("Git add ({count} path(s))")
    }

    fn risk(&self, _args: &Value) -> String {
        "Changes the Git index; does not create a commit.".into()
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let obj = required_object(&args, "git_add")?;
        check_keys(obj, &["paths"])?;
        let values = match obj.get("paths") {
            Some(Value::Array(values)) => values,
            Some(_) => {
                return Err(ToolError::InvalidArguments(
                    "'paths' must be an array of strings".into(),
                ))
            }
            None => {
                return Err(ToolError::InvalidArguments(
                    "missing required argument 'paths'".into(),
                ))
            }
        };
        if values.is_empty() || values.len() > 100 {
            return Err(ToolError::InvalidArguments(
                "'paths' must contain between 1 and 100 entries".into(),
            ));
        }
        let mut argv = vec!["add".to_string(), "--".to_string()];
        for value in values {
            let path = match value {
                Value::String(path) => path,
                _ => {
                    return Err(ToolError::InvalidArguments(
                        "every entry in 'paths' must be a string".into(),
                    ))
                }
            };
            argv.push(validate_git_relative_path(path)?);
        }
        run_git(&argv, ctx).await
    }
}

/// `git commit`
#[derive(Debug, Default, Clone, Copy)]
pub struct GitCommitTool;

#[async_trait]
impl Tool for GitCommitTool {
    fn definition(&self) -> ToolDefinition {
        definition(
            "git_commit",
            "Create a Git commit from staged changes with the given message.",
            json!({
                "type": "object",
                "properties": {
                    "message": {"type": "string", "description": "Commit message."}
                },
                "required": ["message"],
                "additionalProperties": false
            }),
        )
    }

    fn required_permissions(&self, _args: &Value) -> Vec<PermissionClass> {
        vec![PermissionClass::ModifyGit]
    }

    fn summarize(&self, _args: &Value) -> String {
        "Git commit".into()
    }

    fn risk(&self, _args: &Value) -> String {
        "Creates a Git commit from staged changes.".into()
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let obj = required_object(&args, "git_commit")?;
        check_keys(obj, &["message"])?;
        let message = required_string(obj, "message")?;
        if message.chars().count() > 4_000 {
            return Err(ToolError::InvalidArguments(
                "'message' must be at most 4000 characters".into(),
            ));
        }
        let argv = vec!["commit".to_string(), "-m".into(), message];
        run_git(&argv, ctx).await
    }
}

/// `git checkout <branch>`
#[derive(Debug, Default, Clone, Copy)]
pub struct GitCheckoutBranchTool;

#[async_trait]
impl Tool for GitCheckoutBranchTool {
    fn definition(&self) -> ToolDefinition {
        definition(
            "git_checkout_branch",
            "Check out an existing local Git branch.",
            json!({
                "type": "object",
                "properties": {
                    "branch": {"type": "string", "description": "Existing branch name."}
                },
                "required": ["branch"],
                "additionalProperties": false
            }),
        )
    }

    fn required_permissions(&self, _args: &Value) -> Vec<PermissionClass> {
        vec![PermissionClass::ModifyGit]
    }

    fn summarize(&self, args: &Value) -> String {
        let branch = args.get("branch").and_then(Value::as_str).unwrap_or("?");
        format!("Git checkout {branch}")
    }

    fn risk(&self, _args: &Value) -> String {
        "Switches the working tree to another branch.".into()
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let obj = required_object(&args, "git_checkout_branch")?;
        check_keys(obj, &["branch"])?;
        let branch = required_string(obj, "branch")?;
        validate_branch_name(&branch)?;
        let argv = vec!["checkout".to_string(), branch];
        run_git(&argv, ctx).await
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
    fn windows_shell_selection_never_assumes_a_unix_shell() {
        let (program, args) = shell_invocation("windows", "default", "echo hi").unwrap();
        assert_eq!(program, "powershell.exe");
        assert_eq!(
            args,
            vec![
                "-NoLogo".to_string(),
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-Command".to_string(),
                "echo hi".to_string()
            ]
        );
        let (program, args) = shell_invocation("windows", "powershell", "Get-ChildItem").unwrap();
        assert_eq!(program, "powershell.exe");
        assert!(args.contains(&"Get-ChildItem".to_string()));
        let (program, args) = shell_invocation("windows", "cmd", "dir").unwrap();
        assert_eq!(program, "cmd.exe");
        assert_eq!(args, vec!["/C".to_string(), "dir".to_string()]);
        for shell in ["sh", "bash"] {
            let err = shell_invocation("windows", shell, "echo hi").unwrap_err();
            assert!(matches!(err, ToolError::InvalidArguments(_)));
            assert!(err.to_string().contains("not used on Windows"));
        }
        let err = shell_invocation("windows", "fish", "echo hi").unwrap_err();
        assert!(matches!(err, ToolError::InvalidArguments(_)));

        let (program, args) = shell_invocation("linux", "default", "echo hi").unwrap();
        assert_eq!(program, "/bin/sh");
        assert_eq!(args, vec!["-c".to_string(), "echo hi".to_string()]);
        let (program, _) = shell_invocation("macos", "bash", "echo hi").unwrap();
        assert_eq!(program, "bash");
        for shell in ["cmd", "powershell"] {
            assert!(matches!(
                shell_invocation("linux", shell, "echo hi").unwrap_err(),
                ToolError::InvalidArguments(_)
            ));
        }
    }

    #[test]
    fn install_command_detection_and_permissions() {
        for command in [
            "cargo add serde",
            "cargo install ripgrep",
            "npm install",
            "npm i left-pad",
            "npm ci",
            "yarn add react",
            "pnpm add vite",
            "pip install requests",
            "pip3 install flask",
            "python3 -m pip install rich",
            "uv pip install polars",
            "poetry add requests",
            "go get example.com/x",
            "gem install rails",
            "composer require foo/bar",
            "dotnet add package Newtonsoft.Json",
            "echo ok && npm install",
        ] {
            assert!(command_installs_dependencies(command), "{command}");
        }
        for command in [
            "echo cargo add",
            "ls",
            "cargo test",
            "npm run build",
            "git add x",
        ] {
            assert!(!command_installs_dependencies(command), "{command}");
        }
        let tool = RunCommandTool;
        assert_eq!(
            tool.required_permissions(&json!({"command": "echo hi"})),
            vec![PermissionClass::RunCommand]
        );
        assert_eq!(
            tool.required_permissions(&json!({"command": "npm install"})),
            vec![PermissionClass::RunCommand, PermissionClass::InstallDeps]
        );
        assert_eq!(
            tool.required_permissions(
                &json!({"command": "echo hi", "installs_dependencies": true})
            ),
            vec![PermissionClass::RunCommand, PermissionClass::InstallDeps]
        );
        assert_eq!(
            tool.required_permissions(&json!({"command": "echo hi", "cwd": "../other"})),
            vec![PermissionClass::RunCommand, PermissionClass::ExternalDir]
        );
        assert!(tool
            .risk(&json!({"command": "npm install"}))
            .contains("dependencies"));
    }

    #[tokio::test]
    async fn run_command_returns_exit_code_stdout_stderr_and_caps_output() {
        let dir = tempfile::tempdir().unwrap();
        let (success, nonzero, noisy) = if cfg!(windows) {
            (
                "Write-Output 'hello'",
                "Write-Output 'bad'; exit 7",
                "1..400 | ForEach-Object { Write-Output 'x' }",
            )
        } else {
            (
                "printf hello",
                "printf bad; exit 7",
                "i=0; while [ $i -lt 400 ]; do printf x; i=$((i+1)); done",
            )
        };
        let out = RunCommandTool
            .execute(json!({"command": success}), &ctx(dir.path(), 4096))
            .await
            .unwrap();
        assert!(out.content.contains("exit_code: 0"), "{}", out.content);
        assert!(out.content.contains("hello"), "{}", out.content);
        assert!(!out.truncated);

        let out = RunCommandTool
            .execute(json!({"command": nonzero}), &ctx(dir.path(), 4096))
            .await
            .unwrap();
        assert!(out.content.contains("exit_code: 7"), "{}", out.content);
        assert!(out.content.contains("bad"), "{}", out.content);

        let out = RunCommandTool
            .execute(json!({"command": noisy}), &ctx(dir.path(), 64))
            .await
            .unwrap();
        assert!(out.truncated);
        assert!(
            out.content.contains("[output truncated]"),
            "{}",
            out.content
        );
        assert!(out.content.len() <= 200, "{}", out.content.len());
    }

    #[tokio::test]
    async fn run_command_validates_arguments_cwd_and_rejects_escapes() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let tool = RunCommandTool;
        for args in [
            json!({}),
            json!({"command": 5}),
            json!({"command": ""}),
            json!({"command": "echo hi", "shell": "fish"}),
            json!({"command": "echo hi", "extra": 1}),
            json!({"command": "echo hi", "installs_dependencies": "yes"}),
        ] {
            let err = tool
                .execute(args, &ctx(dir.path(), 1024))
                .await
                .unwrap_err();
            assert!(matches!(err, ToolError::InvalidArguments(_)), "{err}");
        }
        let err = tool
            .execute(
                json!({"command": "echo hi", "cwd": "../"}),
                &ctx(dir.path(), 1024),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::OutsideProject(_)));
        let err = tool
            .execute(
                json!({"command": "echo hi", "cwd": outside.path().to_string_lossy()}),
                &ctx(dir.path(), 1024),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::OutsideProject(_)));
        let err = tool
            .execute(
                json!({"command": "echo hi", "cwd": "missing"}),
                &ctx(dir.path(), 1024),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::NotFound(_)));
        // A shell that does not exist on the host is rejected before spawning.
        let bad_shell = if cfg!(windows) {
            json!({"command": "echo hi", "shell": "sh"})
        } else {
            json!({"command": "echo hi", "shell": "cmd"})
        };
        assert!(matches!(
            tool.execute(bad_shell, &ctx(dir.path(), 1024))
                .await
                .unwrap_err(),
            ToolError::InvalidArguments(_)
        ));
    }

    #[tokio::test]
    async fn run_command_cancellation_kills_the_process() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let context = ToolContext::new(dir.path(), 4096, cancel.clone());
        let command = if cfg!(windows) {
            "Start-Sleep -Seconds 20"
        } else {
            "sleep 20"
        };
        let task = tokio::spawn(async move {
            RunCommandTool
                .execute(json!({"command": command}), &context)
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        cancel.cancel();
        let result = tokio::time::timeout(std::time::Duration::from_secs(10), task)
            .await
            .expect("cancellation should stop the command promptly")
            .unwrap();
        assert_eq!(result.unwrap_err(), ToolError::Cancelled);
    }

    fn has_git() -> bool {
        std::process::Command::new("git")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    fn git(dir: &Path, args: &[&str]) -> bool {
        std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    fn init_repo(dir: &Path) {
        assert!(git(dir, &["init"]));
        assert!(git(dir, &["config", "user.name", "Aurel Test"]));
        assert!(git(dir, &["config", "user.email", "aurel@example.invalid"]));
    }

    #[tokio::test]
    async fn git_tools_cover_status_add_commit_log_diff_and_checkout() {
        if !has_git() {
            eprintln!("git not available; skipping git tool test");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        let c = ctx(dir.path(), 8192);

        let status = GitStatusTool.execute(json!({}), &c).await.unwrap();
        assert!(status.content.contains("?? a.txt"), "{}", status.content);
        let staged_err = GitCommitTool
            .execute(json!({"message": "nothing staged"}), &c)
            .await
            .unwrap_err();
        assert!(
            matches!(staged_err, ToolError::CommandFailed(_)),
            "{staged_err}"
        );

        GitAddTool
            .execute(json!({"paths": ["a.txt"]}), &c)
            .await
            .unwrap();
        let diff = GitDiffTool
            .execute(json!({"staged": true, "path": "a.txt"}), &c)
            .await
            .unwrap();
        assert!(diff.content.contains("+one"), "{}", diff.content);
        let commit = GitCommitTool
            .execute(json!({"message": "add a"}), &c)
            .await
            .unwrap();
        assert!(
            commit.content.contains("exit_code: 0"),
            "{}",
            commit.content
        );
        let log = GitLogTool.execute(json!({"limit": 5}), &c).await.unwrap();
        assert!(log.content.contains("add a"), "{}", log.content);

        std::fs::write(dir.path().join("a.txt"), "two\n").unwrap();
        let diff = GitDiffTool
            .execute(json!({"path": "a.txt"}), &c)
            .await
            .unwrap();
        assert!(diff.content.contains("-one"), "{}", diff.content);
        assert!(diff.content.contains("+two"), "{}", diff.content);

        assert!(git(dir.path(), &["branch", "feature"]));
        GitCheckoutBranchTool
            .execute(json!({"branch": "feature"}), &c)
            .await
            .unwrap();
        let branch = std::process::Command::new("git")
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&branch.stdout).trim(), "feature");
    }

    #[tokio::test]
    async fn git_tools_validate_arguments_and_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path(), 4096);
        assert_eq!(
            GitStatusTool.required_permissions(&json!({})),
            vec![PermissionClass::ReadProject]
        );
        assert_eq!(
            GitAddTool.required_permissions(&json!({})),
            vec![PermissionClass::ModifyGit]
        );
        assert_eq!(
            GitCommitTool.required_permissions(&json!({})),
            vec![PermissionClass::ModifyGit]
        );
        assert_eq!(
            GitCheckoutBranchTool.required_permissions(&json!({})),
            vec![PermissionClass::ModifyGit]
        );
        for args in [
            json!({}),
            json!({"paths": []}),
            json!({"paths": ["-f"]}),
            json!({"paths": ["../x"]}),
            json!({"paths": [".git/config"]}),
            json!({"paths": [5]}),
        ] {
            assert!(matches!(
                GitAddTool.execute(args, &c).await.unwrap_err(),
                ToolError::InvalidArguments(_)
                    | ToolError::OutsideProject(_)
                    | ToolError::UnsafePath(_)
            ));
        }
        for args in [
            json!({}),
            json!({"branch": "-b"}),
            json!({"branch": "bad name"}),
            json!({"branch": "a..b"}),
            json!({"branch": "feat;rm"}),
        ] {
            assert!(matches!(
                GitCheckoutBranchTool.execute(args, &c).await.unwrap_err(),
                ToolError::InvalidArguments(_)
            ));
        }
        assert!(matches!(
            GitLogTool
                .execute(json!({"limit": 0}), &c)
                .await
                .unwrap_err(),
            ToolError::InvalidArguments(_)
        ));
        assert!(matches!(
            GitLogTool
                .execute(json!({"limit": 51}), &c)
                .await
                .unwrap_err(),
            ToolError::InvalidArguments(_)
        ));
        for args in [json!({}), json!({"message": "   "}), json!({"message": 3})] {
            assert!(matches!(
                GitCommitTool.execute(args, &c).await.unwrap_err(),
                ToolError::InvalidArguments(_)
            ));
        }
        assert!(matches!(
            GitDiffTool
                .execute(json!({"path": "../x"}), &c)
                .await
                .unwrap_err(),
            ToolError::OutsideProject(_)
        ));
    }

    #[tokio::test]
    async fn git_non_repository_fails_with_command_failed() {
        if !has_git() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let err = GitStatusTool
            .execute(json!({}), &ctx(dir.path(), 4096))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::CommandFailed(_)), "{err}");
    }

    #[tokio::test]
    async fn cancelled_context_stops_command_and_git_tools() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let context = ToolContext::new(dir.path(), 4096, cancel);
        assert_eq!(
            RunCommandTool
                .execute(json!({"command": "echo hi"}), &context)
                .await
                .unwrap_err(),
            ToolError::Cancelled
        );
        assert_eq!(
            GitStatusTool
                .execute(json!({}), &context)
                .await
                .unwrap_err(),
            ToolError::Cancelled
        );
    }
}
