//! AUREL command-line entry point.
//!
//! Interactive mode is used when no prompt is supplied on an interactive
//! terminal. Supplying a prompt (or piping stdin) runs the same runtime and
//! agent loop without the full-screen TUI, streaming assistant text to stdout
//! and activity to stderr.

use aurel_agent::NonInteractiveApproval;
use aurel_config::{AppConfig, AurelPaths};
use aurel_models::{MockProvider, MockTurn};
use aurel_protocol::{
    AgentEvent, ExecutionMode, PermissionDecision, ProviderError, ProviderErrorKind, TokenUsage,
    ToolCall,
};
use aurel_runtime::logging::{init_logging, log_early_failure};
use aurel_runtime::{Diagnostic, DiagnosticStatus, Runtime, RuntimeError, TurnRequest, TurnResult};
use aurel_tui::{run_tui, TuiOptions};
use clap::{Parser, Subcommand};
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

const AFTER_HELP: &str = "\
Examples:
  aurel                                      Open the interactive TUI in the current directory
  aurel .                                    Open the interactive TUI for a project path
  aurel \"Explain this repository\"           Run one turn noninteractively and stream to stdout
  aurel . \"Find the auth bug\" --plan        Read-only plan turn; noninteractive plans are saved, not executed
  aurel --auto \"Add tests for parser\"       Skip the plan gate and auto-allow project tools (permission checks still apply)
  aurel --resume                             Reopen the latest session for this project
  aurel --session <id>                       Reopen a specific session
  aurel --rollback-session <id>              Roll back journaled file changes from a session
  aurel models --provider ollama --json      Discover models and capabilities
  aurel providers                            Show available and planned providers
  aurel config init                          Create the config file (never overwrites)
  aurel config validate                      Validate the config file
  aurel doctor                               Check config, storage, provider and project
  aurel benchmark                            Planned feature; reports that it is unavailable

Provider environment:
  Ollama              OLLAMA_HOST (default from config: http://localhost:11434)
  OpenAI              OPENAI_API_KEY (required), OPENAI_BASE_URL (optional override)
  OpenAI-compatible   AUREL_BASE_URL or providers.openai_compatible_base_url, AUREL_API_KEY (optional)

Secrets belong in environment variables, never in config.toml.";

#[derive(Parser, Debug)]
#[command(
    name = "aurel",
    version,
    about = "AUREL — a provider-independent AI engineering runtime and CLI harness",
    after_help = AFTER_HELP
)]
struct Cli {
    /// Project directory, or a prompt when the value is not an existing directory.
    #[arg(value_name = "PATH_OR_PROMPT")]
    target: Option<String>,

    /// Additional prompt words for a noninteractive one-shot run.
    #[arg(value_name = "PROMPT")]
    prompt: Vec<String>,

    /// Model id for a new session or override for a resumed session.
    #[arg(long, value_name = "MODEL")]
    model: Option<String>,

    /// Provider id: ollama, openai, or openai-compatible.
    #[arg(long, value_name = "PROVIDER")]
    provider: Option<String>,

    /// Run in read-only plan mode for this process. A noninteractive plan is
    /// saved and is not executed.
    #[arg(long, conflicts_with = "auto")]
    plan: bool,

    /// Skip the plan gate and opt into unattended project tool execution for
    /// this process. Hard-denied operations and permission checks still apply.
    #[arg(long, conflicts_with = "plan")]
    auto: bool,

    /// Roll back the journaled file changes of a session by id, then exit.
    #[arg(long, value_name = "ID")]
    rollback_session: Option<String>,

    /// Reopen the latest session for this project.
    #[arg(long, conflicts_with = "session")]
    resume: bool,

    /// Reopen a specific session by id.
    #[arg(long, value_name = "ID")]
    session: Option<String>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Discover models and capabilities from a provider.
    Models {
        /// Provider id (defaults to --provider or general.default_provider).
        #[arg(long, value_name = "PROVIDER")]
        provider: Option<String>,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show available, unconfigured and planned providers.
    Providers {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show, initialize, locate or validate configuration.
    Config {
        #[command(subcommand)]
        action: Option<ConfigAction>,
    },
    /// Check config, storage, selected provider, project and terminal.
    Doctor {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Benchmark suite. Planned for a later phase; not available in this build.
    Benchmark,
}

#[derive(Subcommand, Debug, Clone)]
enum ConfigAction {
    /// Show the effective configuration and its path.
    Show,
    /// Print the config file path.
    Path,
    /// Write the default config file if none exists.
    Init {
        /// Explicitly replace an existing config file. This overwrites user settings.
        #[arg(long)]
        force: bool,
    },
    /// Validate the config file (missing file means documented defaults).
    Validate,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build();
    let code = match runtime {
        Ok(rt) => rt.block_on(async_main(cli)),
        Err(err) => {
            eprintln!("error: could not start async runtime: {err}");
            1
        }
    };
    ExitCode::from(code)
}

async fn async_main(cli: Cli) -> u8 {
    let paths = match AurelPaths::discover() {
        Ok(paths) => paths,
        Err(err) => {
            eprintln!("error: {err}");
            return 1;
        }
    };

    match &cli.command {
        Some(Commands::Config { action }) => {
            return handle_config(&paths, action.clone());
        }
        Some(Commands::Providers { json }) => {
            return handle_providers(&paths, *json);
        }
        Some(Commands::Benchmark) => {
            println!("AUREL benchmark");
            println!("Not available in this build. The benchmark suite is planned for a later phase; no benchmark was run.");
            return 2;
        }
        _ => {}
    }

    let config_path = paths.config_file();
    let config = match AppConfig::load(&config_path) {
        Ok(config) => config,
        Err(err) => {
            log_early_failure(&paths, &format!("config load failed: {err}"));
            if let Some(Commands::Doctor { json }) = &cli.command {
                let diagnostic = Diagnostic {
                    name: "config".into(),
                    status: DiagnosticStatus::Fail,
                    detail: err.to_string(),
                };
                print_diagnostics(&[diagnostic], *json);
            } else {
                eprintln!("error: {err}");
                eprintln!("hint: fix the file or run `aurel config validate`.");
            }
            return 1;
        }
    };

    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(err) => {
            eprintln!("error: could not read current directory: {err}");
            return 1;
        }
    };

    if let Some(session_id) = cli.rollback_session.as_deref() {
        let runtime = match Runtime::open(paths.clone(), config, &cwd) {
            Ok(runtime) => runtime,
            Err(err) => {
                eprintln!("error: {err}");
                return 1;
            }
        };
        return match runtime.rollback_session(session_id) {
            Ok(report) => {
                println!("{}", report.summary());
                if report.errors.is_empty() {
                    0
                } else {
                    1
                }
            }
            Err(err) => {
                eprintln!("error: rollback failed: {err}");
                1
            }
        };
    }

    // Subcommands that need a runtime use the current directory as project.
    match &cli.command {
        Some(Commands::Models { provider, json }) => {
            let _ = init_logging(&paths);
            let provider_id = provider
                .clone()
                .or_else(|| cli.provider.clone())
                .unwrap_or_else(|| config.general.default_provider.clone());
            let runtime = match Runtime::open(paths.clone(), config, &cwd) {
                Ok(runtime) => runtime,
                Err(err) => {
                    eprintln!("error: {err}");
                    return 1;
                }
            };
            return handle_models(&runtime, &provider_id, *json).await;
        }
        Some(Commands::Doctor { json }) => {
            let log_path = init_logging(&paths);
            let runtime = match Runtime::open(paths.clone(), config, &cwd) {
                Ok(runtime) => runtime,
                Err(err) => {
                    let diagnostics = vec![Diagnostic {
                        name: "runtime".into(),
                        status: DiagnosticStatus::Fail,
                        detail: err.to_string(),
                    }];
                    print_diagnostics(&diagnostics, *json);
                    return 1;
                }
            };
            let diagnostics = runtime.doctor().await;
            print_diagnostics(&diagnostics, *json);
            if let Some(path) = log_path {
                if !*json {
                    println!("log: {}", path.display());
                }
            }
            let failed = diagnostics
                .iter()
                .any(|d| d.status == DiagnosticStatus::Fail);
            return if failed { 1 } else { 0 };
        }
        _ => {}
    }

    // Interactive or one-shot path.
    let (project_root, mut prompt) =
        resolve_project_and_prompt(cli.target.as_deref(), &cli.prompt, &cwd);

    let stdin_tty = std::io::stdin().is_terminal();
    let stdout_tty = std::io::stdout().is_terminal();
    let interactive_terminal = stdin_tty && stdout_tty;

    if prompt.is_empty() && !interactive_terminal {
        if stdin_tty {
            eprintln!("error: no prompt was supplied and stdout is not a terminal.");
            eprintln!("hint: run `aurel \"your prompt\"` or pipe a prompt on stdin.");
            return 2;
        }
        let mut buffer = String::new();
        if let Err(err) = std::io::stdin().read_to_string(&mut buffer) {
            eprintln!("error: could not read prompt from stdin: {err}");
            return 1;
        }
        prompt = buffer.trim().to_string();
        if prompt.is_empty() {
            eprintln!("error: no prompt was supplied on stdin.");
            eprintln!("hint: run `aurel` in a terminal for the TUI, or pass a prompt.");
            return 2;
        }
    }

    let mode_override = if cli.plan {
        Some(ExecutionMode::Plan)
    } else if cli.auto {
        Some(ExecutionMode::Auto)
    } else {
        None
    };

    let log_path = init_logging(&paths);
    let mut runtime = match Runtime::open(paths.clone(), config, &project_root) {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("error: {err}");
            return 1;
        }
    };
    if let Err(err) = register_test_mock_script(&mut runtime) {
        eprintln!("error: {err}");
        return 1;
    }

    // Resolve session before choosing the front end.
    let mut resumed = false;
    let session = if let Some(id) = cli.session.as_deref() {
        resumed = true;
        match runtime.get_session(id) {
            Ok(session) => match runtime.update_session_selection(&session.id, None, None) {
                Ok(session) => session,
                Err(err) => {
                    eprintln!("error: {err}");
                    return 1;
                }
            },
            Err(err) => {
                eprintln!("error: {err}");
                return 1;
            }
        }
    } else if cli.resume {
        resumed = true;
        match runtime.latest_session() {
            Ok(Some(session)) => session,
            Ok(None) => {
                eprintln!(
                    "error: no previous session exists for {}.",
                    runtime.project_root().display()
                );
                return 1;
            }
            Err(err) => {
                eprintln!("error: {err}");
                return 1;
            }
        }
    } else {
        match runtime.create_session(cli.provider.as_deref(), cli.model.as_deref()) {
            Ok(session) => session,
            Err(err) => {
                eprintln!("error: {err}");
                return 1;
            }
        }
    };

    // Explicit --provider/--model on a resumed session update that session.
    let session = if resumed && (cli.provider.is_some() || cli.model.is_some()) {
        match runtime.update_session_selection(
            &session.id,
            cli.provider.as_deref(),
            cli.model.as_deref(),
        ) {
            Ok(session) => session,
            Err(err) => {
                eprintln!("error: {err}");
                return 1;
            }
        }
    } else {
        session
    };

    let tui_mode = prompt.is_empty();
    if tui_mode {
        if !interactive_terminal {
            eprintln!("error: the interactive interface requires a terminal.");
            return 2;
        }
        let runtime = Arc::new(runtime);
        match run_tui(
            runtime,
            TuiOptions {
                session_id: session.id.clone(),
                mode_override,
                resumed,
            },
        )
        .await
        {
            Ok(()) => return 0,
            Err(err) => {
                eprintln!("error: {err}");
                return 1;
            }
        }
    }

    match run_one_shot(&runtime, &session.id, &prompt, mode_override).await {
        Ok(result) => {
            if let Some(path) = log_path {
                tracing::debug!(log = %path.display(), "log file available");
            }
            if let Some(err) = result.save_error {
                eprintln!("error: {err}");
                return 1;
            }
            eprintln!("[session] {}", session.id);
            match result.outcome.state {
                aurel_protocol::AgentState::Completed => {
                    if let Some(err) = result.outcome.error {
                        eprintln!("error: {err}");
                        1
                    } else {
                        0
                    }
                }
                aurel_protocol::AgentState::Cancelled => 130,
                aurel_protocol::AgentState::Failed => {
                    eprintln!(
                        "error: {}",
                        result.outcome.error.unwrap_or_else(|| "turn failed".into())
                    );
                    1
                }
                other => {
                    eprintln!("error: turn ended in unexpected state {other}");
                    1
                }
            }
        }
        Err(err) => {
            eprintln!("error: {err}");
            1
        }
    }
}

/// Opt-in test hook: `AUREL_TEST_MOCK_SCRIPT` points at a JSON file (or holds
/// inline JSON) that queues scripted `MockProvider` turns and registers the
/// mock provider. Nothing is registered when the variable is absent.
fn register_test_mock_script(runtime: &mut Runtime) -> Result<(), String> {
    let raw = match std::env::var("AUREL_TEST_MOCK_SCRIPT") {
        Ok(value) if !value.trim().is_empty() => value,
        _ => return Ok(()),
    };
    let trimmed = raw.trim();
    let json_text = if trimmed.starts_with('{') {
        trimmed.to_string()
    } else {
        std::fs::read_to_string(trimmed)
            .map_err(|err| format!("could not read mock script '{trimmed}': {err}"))?
    };
    let script: serde_json::Value = serde_json::from_str(&json_text)
        .map_err(|err| format!("mock script is not valid JSON: {err}"))?;
    let mock = MockProvider::single_model();
    let turns = script
        .get("turns")
        .and_then(|value| value.as_array())
        .ok_or_else(|| "mock script needs a 'turns' array".to_string())?;
    for turn in turns {
        let mut mock_turn = MockTurn::default();
        if let Some(chunks) = turn.get("chunks").and_then(|value| value.as_array()) {
            mock_turn.chunks = chunks
                .iter()
                .filter_map(|value| value.as_str().map(str::to_string))
                .collect();
        }
        if let Some(calls) = turn.get("tool_calls").and_then(|value| value.as_array()) {
            mock_turn.tool_calls = calls
                .iter()
                .map(|call| {
                    ToolCall::new(
                        call.get("id")
                            .and_then(|value| value.as_str())
                            .unwrap_or("call"),
                        call.get("name")
                            .and_then(|value| value.as_str())
                            .unwrap_or("tool"),
                        call.get("arguments")
                            .and_then(|value| value.as_str())
                            .unwrap_or("{}"),
                    )
                })
                .collect();
        }
        if let Some(ms) = turn.get("delay_ms").and_then(|value| value.as_u64()) {
            mock_turn = mock_turn.with_delay(std::time::Duration::from_millis(ms));
        }
        if let Some(usage) = turn.get("usage") {
            mock_turn.usage = TokenUsage::new(
                usage.get("input").and_then(|value| value.as_u64()),
                usage.get("output").and_then(|value| value.as_u64()),
            );
        }
        if let Some(hang) = turn
            .get("hang_after_chunks")
            .and_then(|value| value.as_u64())
        {
            mock_turn = mock_turn.hang_after_chunks(hang as usize);
        }
        if let Some(message) = turn.get("error").and_then(|value| value.as_str()) {
            let kind = match turn.get("error_kind").and_then(|value| value.as_str()) {
                Some("network") => ProviderErrorKind::Network,
                Some("timeout") => ProviderErrorKind::Timeout,
                Some("authentication") => ProviderErrorKind::Authentication,
                Some("rate_limited") => ProviderErrorKind::RateLimited,
                Some("configuration") => ProviderErrorKind::Configuration,
                Some("protocol") => ProviderErrorKind::Protocol,
                _ => ProviderErrorKind::Server,
            };
            mock_turn = mock_turn.fail_before(ProviderError::new(kind, message.to_string()));
        }
        mock.queue(mock_turn);
    }
    runtime.register_provider(Arc::new(mock));
    Ok(())
}

/// Decide whether the first positional is a project path, a prompt, or both.
/// An existing directory is a path; anything else starts the prompt.
fn resolve_project_and_prompt(
    target: Option<&str>,
    extra: &[String],
    cwd: &Path,
) -> (PathBuf, String) {
    let mut prompt_parts: Vec<String> = Vec::new();
    let mut project_root = cwd.to_path_buf();
    if let Some(target) = target {
        let candidate = cwd.join(target);
        if candidate.is_dir() {
            project_root = candidate;
            prompt_parts.extend(extra.iter().cloned());
        } else {
            prompt_parts.push(target.to_string());
            prompt_parts.extend(extra.iter().cloned());
        }
    } else {
        prompt_parts.extend(extra.iter().cloned());
    }
    (project_root, prompt_parts.join(" ").trim().to_string())
}

fn handle_config(paths: &AurelPaths, action: Option<ConfigAction>) -> u8 {
    let path = paths.config_file();
    match action.unwrap_or(ConfigAction::Show) {
        ConfigAction::Show => match AppConfig::load(&path) {
            Ok(config) => {
                println!("# path: {}", path.display());
                println!(
                    "# source: {}",
                    if path.exists() {
                        "config file"
                    } else {
                        "defaults (file does not exist yet; run `aurel config init`)"
                    }
                );
                match config.to_toml() {
                    Ok(text) => {
                        println!();
                        print!("{text}");
                        0
                    }
                    Err(err) => {
                        eprintln!("error: {err}");
                        1
                    }
                }
            }
            Err(err) => {
                eprintln!("error: {err}");
                1
            }
        },
        ConfigAction::Path => {
            println!("{}", path.display());
            0
        }
        ConfigAction::Init { force } => {
            if path.exists() && !force {
                eprintln!(
                    "config already exists at {}; it was not changed.",
                    path.display()
                );
                eprintln!("Use `aurel config init --force` only if you want to replace your settings with defaults.");
                return 1;
            }
            match AppConfig::default().save(&path) {
                Ok(()) => {
                    println!("wrote default configuration to {}", path.display());
                    0
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    1
                }
            }
        }
        ConfigAction::Validate => match AppConfig::load(&path) {
            Ok(_) => {
                if path.exists() {
                    println!("configuration is valid: {}", path.display());
                } else {
                    println!(
                        "no config file at {}; documented defaults are valid.",
                        path.display()
                    );
                }
                0
            }
            Err(err) => {
                eprintln!("configuration is invalid: {err}");
                1
            }
        },
    }
}

fn handle_providers(paths: &AurelPaths, json: bool) -> u8 {
    let config = match AppConfig::load(&paths.config_file()) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("error: {err}");
            return 1;
        }
    };
    let registry = aurel_models::ProviderRegistry::from_config(&config);
    let statuses = registry.statuses();
    if json {
        let values: Vec<_> = statuses
            .iter()
            .map(|status| {
                serde_json::json!({
                    "id": status.id,
                    "display_name": status.display_name,
                    "availability": status.availability.label(),
                    "endpoint": status.endpoint,
                    "auth": status.auth,
                    "note": status.note,
                })
            })
            .collect();
        match serde_json::to_string_pretty(&values) {
            Ok(text) => println!("{text}"),
            Err(err) => {
                eprintln!("error: {err}");
                return 1;
            }
        }
        return 0;
    }
    println!(
        "{:<18} {:<14} {:<34} DETAIL",
        "PROVIDER", "STATUS", "ENDPOINT"
    );
    for status in statuses {
        let endpoint = status.endpoint.as_deref().unwrap_or("-");
        println!(
            "{:<18} {:<14} {:<34} {}; {}",
            status.id,
            status.availability.label(),
            endpoint,
            status.auth,
            status.note
        );
    }
    0
}

async fn handle_models(runtime: &Runtime, provider_id: &str, json: bool) -> u8 {
    let cancel = tokio_util::sync::CancellationToken::new();
    let models = match runtime.discover_models(Some(provider_id), &cancel).await {
        Ok(models) => models,
        Err(err) => {
            eprintln!("error: {err}");
            return 1;
        }
    };
    if json {
        match serde_json::to_string_pretty(&models) {
            Ok(text) => println!("{text}"),
            Err(err) => {
                eprintln!("error: {err}");
                return 1;
            }
        }
        return 0;
    }
    println!("Provider: {provider_id}");
    if models.is_empty() {
        println!("No models returned.");
        return 0;
    }
    println!(
        "{:<36} {:<10} {:<6} {:<6} {:<9}",
        "MODEL", "CONTEXT", "TOOLS", "USAGE", "STREAMING"
    );
    for model in models {
        let context = model
            .capabilities
            .context_window
            .map(|v| v.to_string())
            .unwrap_or_else(|| "unknown".into());
        println!(
            "{:<36} {:<10} {:<6} {:<6} {:<9}",
            model.label(),
            context,
            yes_no(model.capabilities.tool_calls),
            yes_no(model.capabilities.usage_reporting),
            yes_no(model.capabilities.streaming)
        );
    }
    0
}

fn yes_no(value: bool) -> &'static str {
    if value {
        "yes"
    } else {
        "no"
    }
}

fn print_diagnostics(diagnostics: &[Diagnostic], json: bool) {
    if json {
        match serde_json::to_string_pretty(diagnostics) {
            Ok(text) => println!("{text}"),
            Err(err) => eprintln!("error: {err}"),
        }
        return;
    }
    for diagnostic in diagnostics {
        println!(
            "[{}] {:<10} {}",
            diagnostic.status.label(),
            diagnostic.name,
            diagnostic.detail
        );
    }
    if diagnostics
        .iter()
        .any(|d| d.status == DiagnosticStatus::Fail)
    {
        println!("Result: FAIL — fix the failed checks above.");
    } else {
        println!("Result: OK");
    }
}

async fn run_one_shot(
    runtime: &Runtime,
    session_id: &str,
    prompt: &str,
    mode: Option<ExecutionMode>,
) -> Result<TurnResult, RuntimeError> {
    let handle = runtime
        .start_turn(
            TurnRequest {
                session_id: session_id.to_string(),
                input: prompt.to_string(),
                mode,
            },
            Arc::new(NonInteractiveApproval),
        )
        .await?;

    let cancel_for_signal = handle.cancel.clone();
    let signal_task = tokio::spawn(async move {
        let mut count = 0u8;
        loop {
            if tokio::signal::ctrl_c().await.is_err() {
                break;
            }
            count = count.saturating_add(1);
            if count == 1 {
                eprintln!("\n[aurel] cancellation requested...");
                cancel_for_signal.cancel();
            } else {
                std::process::exit(130);
            }
        }
    });

    let mut stdout = tokio::io::stdout();
    let mut at_line_start = true;
    let mut events = handle.events;
    while let Some(event) = events.recv().await {
        match event {
            AgentEvent::StateChanged { .. } => {}
            AgentEvent::TextDelta { delta } => {
                if stdout.write_all(delta.as_bytes()).await.is_err() {
                    handle.cancel.cancel();
                    break;
                }
                let _ = stdout.flush().await;
                at_line_start = delta.ends_with('\n');
            }
            AgentEvent::ReasoningDelta { .. } => {
                // Noninteractive mode does not print reasoning summaries.
            }
            AgentEvent::ToolCallRequested { call } => {
                if !at_line_start {
                    let _ = stdout.write_all(b"\n").await;
                    let _ = stdout.flush().await;
                    at_line_start = true;
                }
                let args: String = call.arguments.chars().take(240).collect();
                eprintln!("[tool] {} {}", call.name, args);
            }
            AgentEvent::PermissionRequested { .. } => {}
            AgentEvent::PermissionDecided {
                tool_name,
                decision,
                source,
                ..
            } => {
                if decision == PermissionDecision::Deny && source == "user" {
                    eprintln!(
                        "[permission] {tool_name}: denied (interactive approval is unavailable in noninteractive mode; use --auto or grant in the TUI)"
                    );
                } else {
                    eprintln!("[permission] {tool_name}: {decision} ({source})");
                }
            }
            AgentEvent::ToolStarted { summary, .. } => {
                eprintln!("[tool] {summary}");
            }
            AgentEvent::ToolResult { result } => {
                if result.is_error {
                    let text: String = result.content.chars().take(500).collect();
                    eprintln!(
                        "[result] {}: error: {}",
                        result.tool_name,
                        text.replace('\n', " ")
                    );
                } else {
                    eprintln!(
                        "[result] {}: {} bytes{}",
                        result.tool_name,
                        result.content.len(),
                        if result.truncated { " (truncated)" } else { "" }
                    );
                }
            }
            AgentEvent::Usage { usage, model, .. } => {
                eprintln!("[usage] {model}: {}", usage_line(&usage));
            }
            AgentEvent::Warning { message } => {
                eprintln!("[warning] {message}");
            }
            AgentEvent::PlanProposed { plan } => {
                eprintln!("\n[plan]\n{}", plan.render_text());
            }
            AgentEvent::PlanUpdated { plan } => {
                eprintln!("[plan] {}: {}", plan.title, plan.status.label());
            }
            AgentEvent::PlanDecided { decision, source } => {
                eprintln!("[plan] {} ({source})", decision.as_str());
            }
        }
    }
    let result = handle
        .task
        .await
        .map_err(|err| RuntimeError::Join(err.to_string()))?;
    signal_task.abort();
    if !at_line_start {
        let _ = stdout.write_all(b"\n").await;
        let _ = stdout.flush().await;
    }
    if result.outcome.state != aurel_protocol::AgentState::Completed {
        if result.outcome.usage.is_empty() {
            eprintln!("[usage] not reported by provider");
        } else {
            eprintln!("[usage] turn total: {}", usage_line(&result.outcome.usage));
        }
    }
    Ok(result)
}

fn usage_line(usage: &aurel_protocol::TokenUsage) -> String {
    let input = usage
        .input_tokens
        .map(|v| v.to_string())
        .unwrap_or_else(|| "not reported".into());
    let output = usage
        .output_tokens
        .map(|v| v.to_string())
        .unwrap_or_else(|| "not reported".into());
    let total = usage
        .total_or_sum()
        .map(|v| v.to_string())
        .unwrap_or_else(|| "not reported".into());
    format!("input={input} output={output} total={total}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).unwrap()
    }

    #[test]
    fn parses_bare_invocation() {
        let cli = parse(&["aurel"]);
        assert!(cli.target.is_none());
        assert!(cli.command.is_none());
        assert!(!cli.plan && !cli.auto && !cli.resume);
    }

    #[test]
    fn parses_project_path_and_prompt_forms() {
        let cli = parse(&["aurel", "."]);
        assert_eq!(cli.target.as_deref(), Some("."));
        assert!(cli.prompt.is_empty());

        let cli = parse(&["aurel", "Explain this repository"]);
        assert_eq!(cli.target.as_deref(), Some("Explain this repository"));
        assert!(cli.prompt.is_empty());

        let cli = parse(&[
            "aurel",
            ".",
            "Explain this repository",
            "--auto",
            "--model",
            "qwen2.5-coder",
        ]);
        assert_eq!(cli.target.as_deref(), Some("."));
        assert_eq!(cli.prompt, vec!["Explain this repository"]);
        assert!(cli.auto);
        assert_eq!(cli.model.as_deref(), Some("qwen2.5-coder"));
    }

    #[test]
    fn plan_and_auto_conflict() {
        assert!(Cli::try_parse_from(["aurel", "--plan", "--auto"]).is_err());
        assert!(Cli::try_parse_from(["aurel", "--resume", "--session", "abc"]).is_err());
    }

    #[test]
    fn parses_rollback_session_flag() {
        let cli = parse(&["aurel", "--rollback-session", "session-123"]);
        assert_eq!(cli.rollback_session.as_deref(), Some("session-123"));
        assert!(!cli.plan && !cli.auto && !cli.resume);
    }

    #[test]
    fn parses_subcommands() {
        let cli = parse(&["aurel", "models", "--provider", "ollama", "--json"]);
        match cli.command {
            Some(Commands::Models { provider, json }) => {
                assert_eq!(provider.as_deref(), Some("ollama"));
                assert!(json);
            }
            other => panic!("expected models, got {other:?}"),
        }
        assert!(cli.target.is_none());

        let cli = parse(&["aurel", "providers"]);
        assert!(matches!(
            cli.command,
            Some(Commands::Providers { json: false })
        ));

        let cli = parse(&["aurel", "doctor", "--json"]);
        assert!(matches!(cli.command, Some(Commands::Doctor { json: true })));

        let cli = parse(&["aurel", "benchmark"]);
        assert!(matches!(cli.command, Some(Commands::Benchmark)));

        let cli = parse(&["aurel", "config"]);
        assert!(matches!(
            cli.command,
            Some(Commands::Config { action: None })
        ));

        let cli = parse(&["aurel", "config", "init", "--force"]);
        assert!(matches!(
            cli.command,
            Some(Commands::Config {
                action: Some(ConfigAction::Init { force: true })
            })
        ));
        let cli = parse(&["aurel", "config", "path"]);
        assert!(matches!(
            cli.command,
            Some(Commands::Config {
                action: Some(ConfigAction::Path)
            })
        ));
    }

    #[test]
    fn resolves_existing_directory_as_project_and_other_text_as_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let project = cwd.join("acme");
        std::fs::create_dir(&project).unwrap();

        let (root, prompt) =
            resolve_project_and_prompt(Some("acme"), &["Explain this".into()], cwd);
        assert_eq!(root, project);
        assert_eq!(prompt, "Explain this");

        let (root, prompt) = resolve_project_and_prompt(Some("Explain this repository"), &[], cwd);
        assert_eq!(root, cwd);
        assert_eq!(prompt, "Explain this repository");

        let (root, prompt) =
            resolve_project_and_prompt(None, &["hello".into(), "world".into()], cwd);
        assert_eq!(root, cwd);
        assert_eq!(prompt, "hello world");

        let (root, prompt) = resolve_project_and_prompt(Some("."), &[], cwd);
        assert_eq!(root, cwd);
        assert!(prompt.is_empty());
    }

    #[test]
    fn usage_line_keeps_missing_values_explicit() {
        let empty = aurel_protocol::TokenUsage::default();
        assert_eq!(
            usage_line(&empty),
            "input=not reported output=not reported total=not reported"
        );
        let some = aurel_protocol::TokenUsage::new(Some(10), Some(5));
        assert_eq!(usage_line(&some), "input=10 output=5 total=15");
    }
}
