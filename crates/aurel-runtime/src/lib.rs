//! Runtime composition for AUREL.
//!
//! The runtime owns configuration, the SQLite store, the provider registry and
//! per-session permission engines. Front ends (TUI and noninteractive CLI) use
//! the same `start_turn` path and consume the same agent events.

pub mod logging;

use aurel_agent::{AgentBuilder, AgentLimits, ApprovalHandler};
use aurel_config::{AppConfig, AurelPaths, ConfigError};
use aurel_context::{git_branch, project_name, ContextBuilder, ContextBundle};
use aurel_models::{ProviderRegistry, ProviderStatus};
use aurel_permissions::PermissionEngine;
use aurel_protocol::{
    AgentEvent, ChatMessage, ExecutionMode, ModelInfo, PermissionClass, Provider, RunOutcome,
};
use aurel_storage::{Session, Storage, StorageError, UsageTotals};
use aurel_tools::ToolRegistry;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, Mutex as AsyncMutex};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Errors surfaced by runtime setup and turn orchestration.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("session '{0}' was not found")]
    SessionNotFound(String),
    #[error("project root is not an existing directory: {0}")]
    InvalidProjectRoot(String),
    #[error("provider registry error: {0}")]
    Registry(#[from] aurel_models::registry::RegistryError),
    #[error("provider request failed: {0}")]
    Provider(String),
    #[error("input must not be empty")]
    EmptyInput,
    #[error("background turn failed: {0}")]
    Join(String),
}

/// Basic project facts for the welcome screen and headers.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProjectInfo {
    pub name: String,
    pub branch: String,
    pub root: String,
}

/// Request to start one agent turn.
#[derive(Clone, Debug)]
pub struct TurnRequest {
    pub session_id: String,
    pub input: String,
    /// Optional one-turn execution mode override. When set, it becomes the
    /// session's mode for subsequent turns in this process.
    pub mode: Option<ExecutionMode>,
}

/// Running turn: the event stream, cancel handle and completion task.
pub struct TurnHandle {
    pub session_id: String,
    pub events: mpsc::UnboundedReceiver<AgentEvent>,
    pub cancel: CancellationToken,
    pub task: JoinHandle<TurnResult>,
}

/// What the background turn task returns after persisting messages.
#[derive(Clone, Debug)]
pub struct TurnResult {
    pub session_id: String,
    pub outcome: RunOutcome,
    /// Set if writing messages or updating the session failed after the run.
    pub save_error: Option<String>,
}

/// Snapshot for `/permissions`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PermissionSummary {
    pub mode: ExecutionMode,
    pub default_policy: String,
    pub allow_network: bool,
    pub session_grants: Vec<PermissionClass>,
    pub project_grants: Vec<PermissionClass>,
}

/// Snapshot for `/memory`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemoryStatus {
    pub enabled: bool,
    pub path: String,
    pub exists: bool,
    pub bytes: u64,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticStatus {
    Pass,
    Warn,
    Fail,
}

impl DiagnosticStatus {
    pub fn label(self) -> &'static str {
        match self {
            DiagnosticStatus::Pass => "PASS",
            DiagnosticStatus::Warn => "WARN",
            DiagnosticStatus::Fail => "FAIL",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Diagnostic {
    pub name: String,
    pub status: DiagnosticStatus,
    pub detail: String,
}

/// AUREL runtime shared by the TUI and noninteractive CLI.
pub struct Runtime {
    config: AppConfig,
    paths: AurelPaths,
    storage: Arc<Storage>,
    registry: ProviderRegistry,
    project_root: PathBuf,
    permission_engines: Mutex<HashMap<String, Arc<AsyncMutex<PermissionEngine>>>>,
    session_modes: Mutex<HashMap<String, ExecutionMode>>,
}

impl Runtime {
    /// Open the SQLite store at `paths.database_file()` and build providers.
    pub fn open(
        paths: AurelPaths,
        config: AppConfig,
        project_root: &Path,
    ) -> Result<Self, RuntimeError> {
        config.validate()?;
        let storage = Arc::new(Storage::open(&paths.database_file())?);
        Self::with_storage(paths, config, project_root, storage)
    }

    /// Build a runtime around an existing store (used by tests and embedders).
    pub fn with_storage(
        paths: AurelPaths,
        config: AppConfig,
        project_root: &Path,
        storage: Arc<Storage>,
    ) -> Result<Self, RuntimeError> {
        config.validate()?;
        let root = std::fs::canonicalize(project_root).map_err(|_| {
            RuntimeError::InvalidProjectRoot(project_root.to_string_lossy().to_string())
        })?;
        if !root.is_dir() {
            return Err(RuntimeError::InvalidProjectRoot(
                project_root.to_string_lossy().to_string(),
            ));
        }
        let registry = ProviderRegistry::from_config(&config);
        tracing::info!(
            project = %root.display(),
            providers = ?registry.available_ids(),
            default_provider = %config.general.default_provider,
            "runtime initialized"
        );
        Ok(Self {
            config,
            paths,
            storage,
            registry,
            project_root: root,
            permission_engines: Mutex::new(HashMap::new()),
            session_modes: Mutex::new(HashMap::new()),
        })
    }

    /// Register an extra provider before sharing the runtime. Used by tests
    /// and by embedders that bring their own adapter.
    pub fn register_provider(&mut self, provider: Arc<dyn Provider>) {
        self.registry.register(provider);
    }

    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    pub fn paths(&self) -> &AurelPaths {
        &self.paths
    }

    pub fn storage(&self) -> &Arc<Storage> {
        &self.storage
    }

    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    pub fn config_file(&self) -> PathBuf {
        self.paths.config_file()
    }

    pub fn project_info(&self) -> ProjectInfo {
        ProjectInfo {
            name: project_name(&self.project_root),
            branch: git_branch(&self.project_root),
            root: self.project_root.to_string_lossy().to_string(),
        }
    }

    pub fn providers(&self) -> Vec<ProviderStatus> {
        self.registry.statuses()
    }

    /// Resolve provider and model for a new session, validating that the
    /// provider is available. Unknown providers never fall back.
    pub fn resolve_selection(
        &self,
        provider_override: Option<&str>,
        model_override: Option<&str>,
    ) -> Result<(String, String), RuntimeError> {
        let provider = provider_override
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .unwrap_or(&self.config.general.default_provider)
            .to_string();
        let _ = self.registry.provider(&provider)?;
        let model = model_override
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.config.general.default_model.clone());
        Ok((provider, model))
    }

    /// Create and persist a new session.
    pub fn create_session(
        &self,
        provider_override: Option<&str>,
        model_override: Option<&str>,
    ) -> Result<Session, RuntimeError> {
        let (provider, model) = self.resolve_selection(provider_override, model_override)?;
        let session = self
            .storage
            .create_session(&self.project_root, &provider, &model)?;
        tracing::info!(session = %session.id, provider = %provider, model = %model, "session created");
        Ok(session)
    }

    pub fn get_session(&self, id: &str) -> Result<Session, RuntimeError> {
        self.storage
            .get_session(id)?
            .ok_or_else(|| RuntimeError::SessionNotFound(id.to_string()))
    }

    pub fn latest_session(&self) -> Result<Option<Session>, RuntimeError> {
        Ok(self.storage.latest_session(Some(&self.project_root))?)
    }

    pub fn list_sessions(&self, limit: u32) -> Result<Vec<Session>, RuntimeError> {
        Ok(self.storage.list_sessions(limit)?)
    }

    /// Switch provider and/or model for a session. Switching provider keeps the
    /// current model unless a new model is supplied; AUREL never picks one
    /// silently. Use `/models` and `/model <id>` after switching.
    pub fn update_session_selection(
        &self,
        session_id: &str,
        provider: Option<&str>,
        model: Option<&str>,
    ) -> Result<Session, RuntimeError> {
        let session = self.get_session(session_id)?;
        let new_provider = match provider.map(str::trim).filter(|p| !p.is_empty()) {
            Some(id) => {
                let _ = self.registry.provider(id)?;
                id.to_string()
            }
            None => session.provider.clone(),
        };
        let new_model = match model.map(str::trim).filter(|m| !m.is_empty()) {
            Some(id) => id.to_string(),
            None => session.model.clone(),
        };
        if new_provider != session.provider || new_model != session.model {
            self.storage
                .update_session_model(&session.id, &new_provider, &new_model)?;
        }
        self.get_session(session_id)
    }

    /// Discover models from the named provider (or the configured default).
    pub async fn discover_models(
        &self,
        provider_override: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Vec<ModelInfo>, RuntimeError> {
        let provider_id = provider_override
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .unwrap_or(&self.config.general.default_provider);
        let provider = self.registry.provider(provider_id)?;
        provider
            .discover_models(cancel)
            .await
            .map_err(|err| RuntimeError::Provider(err.to_string()))
    }

    /// Current mode for a session (defaults to config when not overridden).
    pub fn session_mode(&self, session_id: &str) -> ExecutionMode {
        self.session_modes
            .lock()
            .ok()
            .and_then(|modes| modes.get(session_id).copied())
            .unwrap_or(self.config.general.execution_mode)
    }

    /// Change the execution mode for this session in this process. It does not
    /// edit the user's config file.
    pub async fn set_session_mode(
        &self,
        session_id: &str,
        mode: ExecutionMode,
    ) -> Result<(), RuntimeError> {
        if let Ok(mut modes) = self.session_modes.lock() {
            modes.insert(session_id.to_string(), mode);
        }
        let engine = self
            .permission_engines
            .lock()
            .ok()
            .and_then(|engines| engines.get(session_id).cloned());
        if let Some(engine) = engine {
            engine.lock().await.set_mode(mode);
        }
        Ok(())
    }

    async fn engine_for_session(
        &self,
        session_id: &str,
    ) -> Result<Arc<AsyncMutex<PermissionEngine>>, RuntimeError> {
        if let Some(engine) = self
            .permission_engines
            .lock()
            .ok()
            .and_then(|engines| engines.get(session_id).cloned())
        {
            return Ok(engine);
        }
        let mode = self.session_mode(session_id);
        let grants = self
            .storage
            .list_project_grants(&self.project_root)
            .unwrap_or_else(|err| {
                tracing::warn!(%err, "could not load project permission grants");
                Vec::new()
            });
        let engine = PermissionEngine::new(
            mode,
            self.config.security.default_policy,
            self.config.security.allow_network,
            grants,
            [],
        );
        let shared = Arc::new(AsyncMutex::new(engine));
        if let Ok(mut engines) = self.permission_engines.lock() {
            engines.insert(session_id.to_string(), shared.clone());
        }
        Ok(shared)
    }

    /// Snapshot of permission state for `/permissions`.
    pub async fn permission_summary(
        &self,
        session_id: &str,
    ) -> Result<PermissionSummary, RuntimeError> {
        let engine = self.engine_for_session(session_id).await?;
        let engine = engine.lock().await;
        Ok(PermissionSummary {
            mode: engine.mode(),
            default_policy: engine.default_policy().to_string(),
            allow_network: engine.allow_network(),
            session_grants: engine.session_grants().iter().copied().collect(),
            project_grants: engine.project_grants().iter().copied().collect(),
        })
    }

    pub fn memory_status(&self) -> MemoryStatus {
        let path = self.project_root.join(".aurel").join("memory.md");
        let metadata = std::fs::metadata(&path).ok();
        MemoryStatus {
            enabled: self.config.context.persistent_memory,
            path: path.to_string_lossy().to_string(),
            exists: metadata.is_some(),
            bytes: metadata.map(|m| m.len()).unwrap_or(0),
        }
    }

    fn known_context_window(&self, provider: &str) -> Option<u64> {
        match provider {
            "openai" => self.config.providers.openai_context_window,
            "openai-compatible" => self.config.providers.openai_compatible_context_window,
            _ => None,
        }
    }

    /// Build the context that the next turn would use. Reads the filesystem
    /// and never contacts a provider.
    pub fn context_preview(&self, session_id: &str) -> Result<ContextBundle, RuntimeError> {
        let session = self.get_session(session_id)?;
        let window = self.known_context_window(&session.provider);
        let builder = ContextBuilder::new(&self.project_root, self.config.context.clone());
        Ok(builder.build(window))
    }

    /// Start one turn. The user message is persisted before the background
    /// agent task starts; assistant and tool messages are persisted on finish.
    pub async fn start_turn(
        &self,
        request: TurnRequest,
        approval: Arc<dyn ApprovalHandler>,
    ) -> Result<TurnHandle, RuntimeError> {
        let input = request.input.trim().to_string();
        if input.is_empty() {
            return Err(RuntimeError::EmptyInput);
        }
        let session = self.get_session(&request.session_id)?;
        if let Some(mode) = request.mode {
            self.set_session_mode(&session.id, mode).await?;
        }
        let project_root = PathBuf::from(&session.project_root);
        if !project_root.is_dir() {
            return Err(RuntimeError::InvalidProjectRoot(
                session.project_root.clone(),
            ));
        }
        // Validate the provider before writing anything.
        let provider = self.registry.provider(&session.provider)?;

        let context_window = self.known_context_window(&session.provider);
        let bundle =
            ContextBuilder::new(&project_root, self.config.context.clone()).build(context_window);

        let stored = self.storage.list_messages(&session.id)?;
        let mut conversation: Vec<ChatMessage> = stored.into_iter().map(|m| m.message).collect();
        conversation.push(ChatMessage::user(input.clone()));

        if session.title.trim().is_empty() {
            self.storage
                .update_session_title(&session.id, &derive_title(&input))?;
        }
        self.storage
            .add_message(&session.id, &ChatMessage::user(input))?;
        self.storage.touch_session(&session.id)?;

        let engine = self.engine_for_session(&session.id).await?;
        let limits = AgentLimits {
            max_iterations: self.config.execution.max_iterations,
            max_output_bytes: self.config.execution.max_output_bytes,
            tool_timeout: Duration::from_secs(self.config.execution.command_timeout_seconds),
            max_retries: 2,
            retry_backoff: Duration::from_millis(250),
            max_total_tokens: None,
            max_context_ratio: self.config.context.max_context_ratio,
            verification_enabled: self.config.verification.enabled,
        };

        let (tx, rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let agent = AgentBuilder::new(
            provider,
            session.model.clone(),
            session.id.clone(),
            project_root,
            self.storage.clone(),
            tx,
        )
        .system_prompt(bundle.system_prompt)
        .tools(ToolRegistry::with_builtin_tools())
        .permissions(engine)
        .approval(approval)
        .limits(limits)
        .cancel(cancel.clone())
        .build();

        let storage = self.storage.clone();
        let session_id = session.id.clone();
        tracing::info!(session = %session_id, provider = %session.provider, model = %session.model, "turn started");
        let task = tokio::spawn(async move {
            let outcome = agent.run(conversation).await;
            let mut save_error = None;
            for message in &outcome.messages {
                if let Err(err) = storage.add_message(&session_id, message) {
                    save_error = Some(format!("could not save assistant/tool message: {err}"));
                    break;
                }
            }
            if save_error.is_none() {
                if let Err(err) = storage.touch_session(&session_id) {
                    save_error = Some(format!("could not update session timestamp: {err}"));
                }
            }
            if let Some(err) = &save_error {
                tracing::error!(session = %session_id, error = %err, "turn persistence failed");
            }
            tracing::info!(
                session = %session_id,
                state = %outcome.state,
                iterations = outcome.iterations,
                "turn finished"
            );
            TurnResult {
                session_id,
                outcome,
                save_error,
            }
        });

        Ok(TurnHandle {
            session_id: session.id,
            events: rx,
            cancel,
            task,
        })
    }

    /// Start a turn with a mode override when provided, run it to completion,
    /// and collect events. Useful for scripts and integration tests.
    pub async fn run_turn_collect(
        &self,
        request: TurnRequest,
        approval: Arc<dyn ApprovalHandler>,
    ) -> Result<(TurnResult, Vec<AgentEvent>), RuntimeError> {
        let handle = self.start_turn(request, approval).await?;
        let mut events = Vec::new();
        let mut events_rx = handle.events;
        while let Some(event) = events_rx.recv().await {
            events.push(event);
        }
        let result = handle
            .task
            .await
            .map_err(|err| RuntimeError::Join(err.to_string()))?;
        Ok((result, events))
    }

    pub fn session_usage(&self, session_id: &str) -> Result<UsageTotals, RuntimeError> {
        Ok(self.storage.usage_totals(session_id)?)
    }

    /// Diagnostics for `aurel doctor`. Network checks use a bounded timeout
    /// and the selected provider only.
    pub async fn doctor(&self) -> Vec<Diagnostic> {
        let mut out = Vec::new();
        out.push(Diagnostic {
            name: "version".into(),
            status: DiagnosticStatus::Pass,
            detail: format!(
                "aurel {} (protocol v{})",
                env!("CARGO_PKG_VERSION"),
                aurel_protocol::PROTOCOL_VERSION
            ),
        });

        let config_path = self.paths.config_file();
        out.push(if config_path.exists() {
            Diagnostic {
                name: "config".into(),
                status: DiagnosticStatus::Pass,
                detail: format!("loaded {}", config_path.display()),
            }
        } else {
            Diagnostic {
                name: "config".into(),
                status: DiagnosticStatus::Warn,
                detail: format!(
                    "no config file at {}; documented defaults are active. Run `aurel config init` to create one.",
                    config_path.display()
                ),
            }
        });

        match self.storage.schema_version() {
            Ok(version) => out.push(Diagnostic {
                name: "storage".into(),
                status: DiagnosticStatus::Pass,
                detail: format!(
                    "SQLite schema v{version} at {}",
                    self.paths.database_file().display()
                ),
            }),
            Err(err) => out.push(Diagnostic {
                name: "storage".into(),
                status: DiagnosticStatus::Fail,
                detail: format!("cannot read schema version: {err}"),
            }),
        }

        let dir_check = std::fs::create_dir_all(&self.paths.data_dir);
        out.push(match dir_check {
            Ok(()) => Diagnostic {
                name: "data_dir".into(),
                status: DiagnosticStatus::Pass,
                detail: format!("{} is writable", self.paths.data_dir.display()),
            },
            Err(err) => Diagnostic {
                name: "data_dir".into(),
                status: DiagnosticStatus::Fail,
                detail: format!("cannot create {}: {err}", self.paths.data_dir.display()),
            },
        });

        let provider_id = self.config.general.default_provider.clone();
        let model_id = self.config.general.default_model.clone();
        match self.registry.provider(&provider_id) {
            Err(err) => out.push(Diagnostic {
                name: "provider".into(),
                status: DiagnosticStatus::Fail,
                detail: format!(
                    "configured default provider '{provider_id}' is unavailable: {err}"
                ),
            }),
            Ok(provider) => {
                let cancel = CancellationToken::new();
                let result = tokio::time::timeout(
                    Duration::from_secs(15),
                    provider.discover_models(&cancel),
                )
                .await;
                match result {
                    Err(_) => out.push(Diagnostic {
                        name: "provider".into(),
                        status: DiagnosticStatus::Fail,
                        detail: format!(
                            "provider '{provider_id}' ({}) did not respond within 15 seconds",
                            self.registry
                                .status(&provider_id)
                                .and_then(|s| s.endpoint.clone())
                                .unwrap_or_else(|| "no endpoint".into())
                        ),
                    }),
                    Ok(Err(err)) => out.push(Diagnostic {
                        name: "provider".into(),
                        status: DiagnosticStatus::Fail,
                        detail: format!("provider '{provider_id}' is not usable: {err}"),
                    }),
                    Ok(Ok(models)) => {
                        let reachable = self
                            .registry
                            .status(&provider_id)
                            .and_then(|s| s.endpoint.clone())
                            .unwrap_or_else(|| "configured endpoint".into());
                        if models.is_empty() {
                            out.push(Diagnostic {
                                name: "provider".into(),
                                status: DiagnosticStatus::Warn,
                                detail: format!(
                                    "provider '{provider_id}' at {reachable} is reachable but lists no models"
                                ),
                            });
                        } else if models.iter().any(|m| m.matches_id(&model_id)) {
                            out.push(Diagnostic {
                                name: "provider".into(),
                                status: DiagnosticStatus::Pass,
                                detail: format!(
                                    "provider '{provider_id}' at {reachable} is reachable; {} model(s), including '{}'",
                                    models.len(),
                                    model_id
                                ),
                            });
                        } else {
                            out.push(Diagnostic {
                                name: "provider".into(),
                                status: DiagnosticStatus::Warn,
                                detail: format!(
                                    "provider '{provider_id}' is reachable ({} model(s)) but default model '{}' is not listed. Run `aurel models` and choose one, or pull it.",
                                    models.len(),
                                    model_id
                                ),
                            });
                        }
                    }
                }
            }
        }

        let tools = ToolRegistry::with_builtin_tools();
        out.push(Diagnostic {
            name: "tools".into(),
            status: DiagnosticStatus::Pass,
            detail: format!(
                "built-in tools: {}; permissions default to '{}'",
                tools.names().join(", "),
                self.config.security.default_policy
            ),
        });

        let git_path = self.project_root.join(".git");
        out.push(if git_path.exists() {
            Diagnostic {
                name: "project".into(),
                status: DiagnosticStatus::Pass,
                detail: format!(
                    "repository {} on branch {}",
                    self.project_root.display(),
                    git_branch(&self.project_root)
                ),
            }
        } else {
            Diagnostic {
                name: "project".into(),
                status: DiagnosticStatus::Warn,
                detail: format!(
                    "{} is not a git repository; branch detection is unavailable",
                    self.project_root.display()
                ),
            }
        });

        match std::process::Command::new("git").arg("--version").output() {
            Ok(output) if output.status.success() => out.push(Diagnostic {
                name: "git".into(),
                status: DiagnosticStatus::Pass,
                detail: String::from_utf8_lossy(&output.stdout).trim().to_string(),
            }),
            _ => out.push(Diagnostic {
                name: "git".into(),
                status: DiagnosticStatus::Warn,
                detail: "git executable not found; future git tools will be unavailable".into(),
            }),
        }

        use std::io::IsTerminal;
        let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
        out.push(Diagnostic {
            name: "terminal".into(),
            status: if interactive {
                DiagnosticStatus::Pass
            } else {
                DiagnosticStatus::Warn
            },
            detail: if interactive {
                "interactive terminal detected".into()
            } else {
                "stdin/stdout is not a TTY; TUI is unavailable in this session".into()
            },
        });

        out
    }
}

fn derive_title(input: &str) -> String {
    let single_line = input.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut title: String = single_line.chars().take(64).collect();
    if single_line.chars().count() > 64 {
        title.push_str("...");
    }
    if title.is_empty() {
        title = format!("Session {}", Utc::now().format("%Y-%m-%d %H:%M"));
    }
    title
}
