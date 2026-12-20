//! Runtime integration tests: sessions, persisted turns, mode and permission
//! handling, cancellation, diagnostics and restart behavior. A scripted mock
//! provider is registered through the public `register_provider` API.

use aurel_agent::{AutoApprove, ChannelApprovalHandler, FixedApproval, NonInteractiveApproval};
use aurel_config::{AppConfig, AurelPaths};
use aurel_models::{MockProvider, MockTurn};
use aurel_protocol::{
    AgentEvent, AgentState, ChatMessage, ExecutionMode, PermissionDecision, Role, TokenUsage,
    ToolCall,
};
use aurel_runtime::{DiagnosticStatus, Runtime, RuntimeError, TurnHandle, TurnRequest, TurnResult};
use aurel_storage::Storage;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;

struct Fixture {
    _dir: TempDir,
    paths: AurelPaths,
    project: PathBuf,
    _config_dir: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("acme");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("README.md"), "# Acme\nhello from readme\n").unwrap();
    let config_dir = dir.path().join("config");
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    Fixture {
        paths: AurelPaths::custom(&config_dir, &data_dir),
        project,
        _config_dir: config_dir,
        _dir: dir,
    }
}

fn config_for(provider: &str, model: &str) -> AppConfig {
    let mut config = AppConfig::defaults();
    config.general.default_provider = provider.into();
    config.general.default_model = model.into();
    config
}

fn mock_provider(id: &str) -> Arc<MockProvider> {
    if id == "mock" {
        Arc::new(MockProvider::single_model())
    } else {
        Arc::new(MockProvider::new(
            id,
            vec![aurel_protocol::ModelInfo::new(
                "other-model",
                id,
                aurel_protocol::ModelCapabilities {
                    streaming: true,
                    tool_calls: true,
                    usage_reporting: true,
                    context_window: Some(8192),
                    max_output_tokens: None,
                },
            )],
        ))
    }
}

fn runtime_with_memory(
    fx: &Fixture,
    provider: &str,
    model: &str,
) -> (Runtime, Arc<Storage>, Arc<MockProvider>) {
    let storage = Arc::new(Storage::open_in_memory().unwrap());
    let mut runtime = Runtime::with_storage(
        fx.paths.clone(),
        config_for(provider, model),
        &fx.project,
        storage.clone(),
    )
    .unwrap();
    let mock = mock_provider(provider);
    runtime.register_provider(mock.clone());
    (runtime, storage, mock)
}

fn stored_roles(storage: &Storage, session_id: &str) -> Vec<Role> {
    storage
        .list_messages(session_id)
        .unwrap()
        .into_iter()
        .map(|stored| stored.message.role)
        .collect()
}

fn stored_messages(storage: &Storage, session_id: &str) -> Vec<ChatMessage> {
    storage
        .list_messages(session_id)
        .unwrap()
        .into_iter()
        .map(|stored| stored.message)
        .collect()
}

#[tokio::test]
async fn turn_persists_messages_events_title_usage_and_history() {
    let fx = fixture();
    let (runtime, storage, mock) = runtime_with_memory(&fx, "mock", "mock-model");
    let session = runtime.create_session(None, None).unwrap();
    assert_eq!(session.provider, "mock");
    assert_eq!(session.model, "mock-model");
    assert_eq!(
        session.project_root,
        runtime.project_root().to_string_lossy()
    );

    mock.queue(
        MockTurn::tool_calls(vec![ToolCall::new(
            "read1",
            "read_file",
            r#"{"path":"README.md"}"#,
        )])
        .with_usage(TokenUsage::new(Some(10), Some(4))),
    );
    mock.queue(
        MockTurn::text("The README says hello.").with_usage(TokenUsage::new(Some(20), Some(6))),
    );

    let request = TurnRequest {
        session_id: session.id.clone(),
        input: "Inspect the README".into(),
        mode: None,
    };
    let (result, events) = runtime
        .run_turn_collect(request, Arc::new(AutoApprove))
        .await
        .unwrap();
    assert!(result.save_error.is_none(), "{:?}", result.save_error);
    assert_eq!(result.session_id, session.id);
    assert_eq!(
        result.outcome.state,
        AgentState::Completed,
        "{:?}",
        result.outcome.error
    );
    assert_eq!(result.outcome.final_text, "The README says hello.");

    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::StateChanged {
            to: AgentState::WaitingForTool,
            ..
        }
    )));
    assert!(events.iter().any(
        |e| matches!(e, AgentEvent::TextDelta { delta } if delta == "The README says hello.")
    ));
    assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolResult { result } if !result.is_error && result.content.contains("hello from readme"))));
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::Usage { usage, .. } if usage.input_tokens == Some(10))));
    assert!(matches!(
        events.last(),
        Some(AgentEvent::StateChanged {
            to: AgentState::Completed,
            ..
        })
    ));

    assert_eq!(
        stored_roles(&storage, &session.id),
        vec![Role::User, Role::Assistant, Role::Tool, Role::Assistant]
    );
    let stored = stored_messages(&storage, &session.id);
    assert_eq!(stored[0].content, "Inspect the README");
    assert_eq!(stored[1].tool_calls[0].id, "read1");
    assert_eq!(stored[2].tool_call_id.as_deref(), Some("read1"));
    assert!(stored[2].content.contains("hello from readme"));
    assert_eq!(stored[3].content, "The README says hello.");

    let updated = runtime.get_session(&session.id).unwrap();
    assert_eq!(updated.title, "Inspect the README");
    let totals = runtime.session_usage(&session.id).unwrap();
    assert_eq!(totals.calls, 2);
    assert_eq!(totals.input_tokens, 30);
    assert_eq!(totals.output_tokens, 10);
    assert_eq!(totals.total_tokens, 40);

    // Second turn: the runtime must send the persisted history back to the model.
    assert_eq!(
        mock.pending_turns(),
        0,
        "first turn consumed exactly its two scripted responses"
    );
    mock.queue(MockTurn::text("Follow-up answer.").with_usage(TokenUsage::new(Some(5), Some(3))));
    let (second, _events) = runtime
        .run_turn_collect(
            TurnRequest {
                session_id: session.id.clone(),
                input: "And now a follow-up".into(),
                mode: None,
            },
            Arc::new(AutoApprove),
        )
        .await
        .unwrap();
    assert_eq!(
        second.outcome.state,
        AgentState::Completed,
        "{:?}",
        second.outcome.error
    );
    assert_eq!(stored_roles(&storage, &session.id).len(), 6);
    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    let third = requests.last().unwrap();
    assert_eq!(
        third.messages.len(),
        5,
        "4 stored messages + new user message"
    );
    assert_eq!(third.messages[0].content, "Inspect the README");
    assert_eq!(third.messages[1].tool_calls[0].id, "read1");
    assert_eq!(third.messages[2].role, Role::Tool);
    assert_eq!(third.messages[3].content, "The README says hello.");
    assert_eq!(third.messages[4], ChatMessage::user("And now a follow-up"));
    let totals = runtime.session_usage(&session.id).unwrap();
    assert_eq!(totals.calls, 3);
    assert_eq!(totals.total_tokens, 48);
}

#[tokio::test]
async fn mode_override_applies_to_the_session_and_never_edits_config() {
    let fx = fixture();
    let (runtime, _storage, mock) = runtime_with_memory(&fx, "mock", "mock-model");
    let session = runtime.create_session(None, None).unwrap();
    assert_eq!(runtime.session_mode(&session.id), ExecutionMode::Approval);
    let summary = runtime.permission_summary(&session.id).await.unwrap();
    assert_eq!(summary.mode, ExecutionMode::Approval);
    assert!(summary.session_grants.is_empty());
    assert!(summary.allow_network == runtime.config().security.allow_network);

    mock.queue(MockTurn::tool_calls(vec![ToolCall::new(
        "c1",
        "read_file",
        r#"{"path":"README.md"}"#,
    )]));
    mock.queue(MockTurn::text("Auto-approved read."));
    // NonInteractiveApproval would deny any prompt; success proves Auto mode
    // never asks the user.
    let (result, events) = runtime
        .run_turn_collect(
            TurnRequest {
                session_id: session.id.clone(),
                input: "Read the README".into(),
                mode: Some(ExecutionMode::Auto),
            },
            Arc::new(NonInteractiveApproval),
        )
        .await
        .unwrap();
    assert_eq!(
        result.outcome.state,
        AgentState::Completed,
        "{:?}",
        result.outcome.error
    );
    assert!(!events
        .iter()
        .any(|e| matches!(e, AgentEvent::PermissionRequested { .. })));
    assert!(events.iter().any(|e| matches!(e, AgentEvent::PermissionDecided { source, decision, .. } if source == "auto" && *decision == PermissionDecision::AllowSession)));
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::ToolStarted { .. })));

    assert_eq!(runtime.session_mode(&session.id), ExecutionMode::Auto);
    assert_eq!(
        runtime.permission_summary(&session.id).await.unwrap().mode,
        ExecutionMode::Auto
    );
    // Config object and config file are untouched.
    assert_eq!(
        runtime.config().general.execution_mode,
        ExecutionMode::Approval
    );
    assert!(!runtime.config_file().exists());

    runtime
        .set_session_mode(&session.id, ExecutionMode::Plan)
        .await
        .unwrap();
    let summary = runtime.permission_summary(&session.id).await.unwrap();
    assert_eq!(summary.mode, ExecutionMode::Plan);
    assert_eq!(
        runtime.config().general.execution_mode,
        ExecutionMode::Approval
    );
}

#[tokio::test]
async fn approval_channel_roundtrip_through_the_runtime() {
    let fx = fixture();
    let (runtime, storage, mock) = runtime_with_memory(&fx, "mock", "mock-model");
    let session = runtime.create_session(None, None).unwrap();
    mock.queue(MockTurn::tool_calls(vec![ToolCall::new(
        "c1",
        "read_file",
        r#"{"path":"README.md"}"#,
    )]));
    mock.queue(MockTurn::text("Thanks for approving."));
    let (handler, mut prompts) = ChannelApprovalHandler::channel();
    let handle = runtime
        .start_turn(
            TurnRequest {
                session_id: session.id.clone(),
                input: "Read the README".into(),
                mode: None,
            },
            Arc::new(handler),
        )
        .await
        .unwrap();
    let TurnHandle {
        mut events,
        cancel: _,
        task,
        session_id: _,
    } = handle;
    let prompt = tokio::time::timeout(Duration::from_secs(2), prompts.recv())
        .await
        .expect("prompt must reach the UI channel")
        .expect("prompt channel open");
    assert_eq!(prompt.request.tool_name, "read_file");
    assert!(prompt
        .request
        .permissions
        .contains(&aurel_protocol::PermissionClass::ReadProject));
    prompt
        .responder
        .send(PermissionDecision::AllowSession)
        .unwrap();

    let mut collected = Vec::new();
    while let Some(event) = events.recv().await {
        collected.push(event);
    }
    let result = task.await.unwrap();
    assert_eq!(
        result.outcome.state,
        AgentState::Completed,
        "{:?}",
        result.outcome.error
    );
    assert_eq!(result.outcome.final_text, "Thanks for approving.");
    assert!(collected
        .iter()
        .any(|e| matches!(e, AgentEvent::PermissionRequested { .. })));
    assert!(collected.iter().any(|e| matches!(e, AgentEvent::PermissionDecided { decision, source, .. } if *decision == PermissionDecision::AllowSession && source == "user")));
    assert!(collected.iter().any(|e| matches!(e, AgentEvent::ToolResult { result } if result.content.contains("hello from readme"))));
    let decisions = storage.list_permission_decisions(&session.id).unwrap();
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0].decision, PermissionDecision::AllowSession);
    assert!(storage
        .list_project_grants(runtime.project_root())
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn cancellation_through_the_turn_handle_persists_partial_output() {
    let fx = fixture();
    let (runtime, storage, mock) = runtime_with_memory(&fx, "mock", "mock-model");
    let session = runtime.create_session(None, None).unwrap();
    mock.queue(
        MockTurn::chunks(["Partial ", "answer"])
            .with_delay(Duration::from_millis(40))
            .hang_after_chunks(1),
    );
    let handle = runtime
        .start_turn(
            TurnRequest {
                session_id: session.id.clone(),
                input: "Stream slowly".into(),
                mode: None,
            },
            Arc::new(AutoApprove),
        )
        .await
        .unwrap();
    let TurnHandle {
        mut events,
        cancel,
        task,
        session_id: _,
    } = handle;
    let mut collected = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("first delta must arrive")
            .expect("event stream open");
        let is_delta = matches!(event, AgentEvent::TextDelta { .. });
        collected.push(event);
        if is_delta {
            break;
        }
    }
    let started = std::time::Instant::now();
    cancel.cancel();
    let result: TurnResult = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("cancelled turn must finish promptly")
        .unwrap();
    while let Ok(event) = events.try_recv() {
        collected.push(event);
    }
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(result.outcome.state, AgentState::Cancelled);
    assert!(result.save_error.is_none());
    assert_eq!(result.outcome.final_text, "Partial ");
    assert!(matches!(
        collected.last(),
        Some(AgentEvent::StateChanged {
            to: AgentState::Cancelled,
            ..
        })
    ));
    assert_eq!(
        stored_roles(&storage, &session.id),
        vec![Role::User, Role::Assistant]
    );
    assert_eq!(
        stored_messages(&storage, &session.id)[1].content,
        "Partial "
    );
    assert_eq!(mock.request_count(), 1);
    assert_eq!(
        storage
            .list_agent_states(&session.id)
            .unwrap()
            .last()
            .unwrap()
            .state,
        AgentState::Cancelled
    );
}

#[tokio::test]
async fn empty_input_and_unknown_session_are_rejected_before_anything_is_written() {
    let fx = fixture();
    let (runtime, storage, _mock) = runtime_with_memory(&fx, "mock", "mock-model");
    let session = runtime.create_session(None, None).unwrap();
    let err = match runtime
        .start_turn(
            TurnRequest {
                session_id: session.id.clone(),
                input: "   \n ".into(),
                mode: None,
            },
            Arc::new(NonInteractiveApproval),
        )
        .await
    {
        Ok(_) => panic!("empty input must fail"),
        Err(err) => err,
    };
    assert!(matches!(err, RuntimeError::EmptyInput));
    assert!(storage.list_messages(&session.id).unwrap().is_empty());

    let err = match runtime
        .start_turn(
            TurnRequest {
                session_id: "does-not-exist".into(),
                input: "Hello".into(),
                mode: None,
            },
            Arc::new(NonInteractiveApproval),
        )
        .await
    {
        Ok(_) => panic!("unknown session must fail"),
        Err(err) => err,
    };
    assert!(matches!(err, RuntimeError::SessionNotFound(id) if id == "does-not-exist"));
    assert!(runtime.get_session("does-not-exist").is_err());
}

#[tokio::test]
async fn provider_grants_survive_a_runtime_restart() {
    let fx = fixture();
    let db_path = fx.paths.database_file();
    let config = config_for("mock", "mock-model");

    // First process: the user allows ReadProject for the project.
    let storage1 = Arc::new(Storage::open(&db_path).unwrap());
    let mut runtime1 = Runtime::with_storage(
        fx.paths.clone(),
        config.clone(),
        &fx.project,
        storage1.clone(),
    )
    .unwrap();
    let mock1 = mock_provider("mock");
    runtime1.register_provider(mock1.clone());
    let session = runtime1.create_session(None, None).unwrap();
    mock1.queue(MockTurn::tool_calls(vec![ToolCall::new(
        "first",
        "read_file",
        r#"{"path":"README.md"}"#,
    )]));
    mock1.queue(MockTurn::text("First answer."));
    let (first, _) = runtime1
        .run_turn_collect(
            TurnRequest {
                session_id: session.id.clone(),
                input: "Read the README".into(),
                mode: None,
            },
            Arc::new(FixedApproval(PermissionDecision::AllowProject)),
        )
        .await
        .unwrap();
    assert_eq!(
        first.outcome.state,
        AgentState::Completed,
        "{:?}",
        first.outcome.error
    );
    assert_eq!(
        storage1
            .list_project_grants(runtime1.project_root())
            .unwrap(),
        vec![aurel_protocol::PermissionClass::ReadProject]
    );
    drop(runtime1);
    drop(storage1);

    // Second process: a brand-new runtime, storage handle and permission
    // engine loaded from the same database. The handler denies all prompts,
    // so success proves the persisted grant was used.
    let storage2 = Arc::new(Storage::open(&db_path).unwrap());
    let mut runtime2 =
        Runtime::with_storage(fx.paths.clone(), config, &fx.project, storage2.clone()).unwrap();
    let mock2 = mock_provider("mock");
    runtime2.register_provider(mock2.clone());
    mock2.queue(MockTurn::tool_calls(vec![ToolCall::new(
        "second",
        "read_file",
        r#"{"path":"README.md"}"#,
    )]));
    mock2.queue(MockTurn::text("Second answer."));
    let (second, events) = runtime2
        .run_turn_collect(
            TurnRequest {
                session_id: session.id.clone(),
                input: "Read it again".into(),
                mode: None,
            },
            Arc::new(NonInteractiveApproval),
        )
        .await
        .unwrap();
    assert_eq!(
        second.outcome.state,
        AgentState::Completed,
        "{:?}",
        second.outcome.error
    );
    assert_eq!(second.outcome.final_text, "Second answer.");
    assert!(!events
        .iter()
        .any(|e| matches!(e, AgentEvent::PermissionRequested { .. })));
    assert!(events.iter().any(
        |e| matches!(e, AgentEvent::PermissionDecided { source, .. } if source == "project_grant")
    ));
    assert!(events.iter().any(
        |e| matches!(e, AgentEvent::ToolStarted { tool_call_id, .. } if tool_call_id == "second")
    ));
    let summary = runtime2.permission_summary(&session.id).await.unwrap();
    assert_eq!(
        summary.project_grants,
        vec![aurel_protocol::PermissionClass::ReadProject]
    );
}

#[tokio::test]
async fn session_creation_resume_and_selection_switching_are_explicit() {
    let fx = fixture();
    let (mut runtime, _storage, _mock) = runtime_with_memory(&fx, "mock", "mock-model");
    let other = mock_provider("mock2");
    runtime.register_provider(other.clone());

    let first = runtime.create_session(None, None).unwrap();
    assert_eq!(
        runtime.latest_session().unwrap().map(|s| s.id),
        Some(first.id.clone())
    );
    let second = runtime
        .create_session(Some("mock2"), Some("other-model"))
        .unwrap();
    assert_eq!(second.provider, "mock2");
    assert_eq!(second.model, "other-model");
    assert_eq!(runtime.list_sessions(10).unwrap().len(), 2);

    // Unknown providers fail and never fall back.
    let err = runtime
        .create_session(Some("does-not-exist"), None)
        .unwrap_err();
    assert!(matches!(err, RuntimeError::Registry(_)));
    assert_eq!(runtime.list_sessions(10).unwrap().len(), 2);

    // Explicit switching updates the session only.
    let updated = runtime
        .update_session_selection(&first.id, Some("mock2"), Some("other-model"))
        .unwrap();
    assert_eq!(updated.provider, "mock2");
    assert_eq!(updated.model, "other-model");
    assert_eq!(runtime.get_session(&second.id).unwrap().provider, "mock2");
    let err = runtime
        .update_session_selection(&first.id, Some("nope"), None)
        .unwrap_err();
    assert!(matches!(err, RuntimeError::Registry(_)));
    assert_eq!(runtime.get_session(&first.id).unwrap().provider, "mock2");

    let preview = runtime.context_preview(&first.id).unwrap();
    assert!(!preview.system_prompt.is_empty());
    assert!(preview.system_prompt.contains("Acme") || preview.system_prompt.contains("README.md"));

    let memory = runtime.memory_status();
    assert!(!memory.exists);
    assert!(
        memory.path.ends_with(".aurel/memory.md") || memory.path.ends_with(".aurel\\memory.md")
    );
    std::fs::create_dir_all(fx.project.join(".aurel")).unwrap();
    std::fs::write(
        fx.project.join(".aurel").join("memory.md"),
        "Project fact: uses Rust.\n",
    )
    .unwrap();
    let memory = runtime.memory_status();
    assert!(memory.exists);
    assert!(memory.bytes > 0);
}

#[tokio::test]
async fn doctor_reports_honest_diagnostics_for_a_registered_mock_provider() {
    let fx = fixture();
    let (runtime, _storage, _mock) = runtime_with_memory(&fx, "mock", "mock-model");
    // First create a session so the schema exists; doctor must work regardless.
    let _ = runtime.create_session(None, None).unwrap();
    let diagnostics = runtime.doctor().await;
    let names: Vec<&str> = diagnostics.iter().map(|d| d.name.as_str()).collect();
    for expected in [
        "version", "config", "storage", "data_dir", "provider", "tools", "project", "git",
        "terminal",
    ] {
        assert!(
            names.contains(&expected),
            "missing diagnostic {expected}: {names:?}"
        );
    }
    let by_name = |name: &str| diagnostics.iter().find(|d| d.name == name).unwrap();

    assert_eq!(by_name("version").status, DiagnosticStatus::Pass);
    assert!(by_name("version").detail.contains("aurel"));
    assert_eq!(
        by_name("config").status,
        DiagnosticStatus::Warn,
        "no config file exists yet"
    );
    assert!(by_name("config").detail.contains("defaults"));
    assert_eq!(by_name("storage").status, DiagnosticStatus::Pass);
    assert!(by_name("storage").detail.contains("schema v"));
    assert_eq!(by_name("data_dir").status, DiagnosticStatus::Pass);
    let provider = by_name("provider");
    assert_eq!(
        provider.status,
        DiagnosticStatus::Pass,
        "{}",
        provider.detail
    );
    assert!(provider.detail.contains("mock"));
    assert!(provider.detail.contains("mock-model"));
    let tools = by_name("tools");
    assert_eq!(tools.status, DiagnosticStatus::Pass);
    assert!(tools.detail.contains("read_file"));
    assert!(tools.detail.contains("list_dir"));
    // The temporary project is not a git repository; the diagnostic must say so.
    assert_eq!(by_name("project").status, DiagnosticStatus::Warn);
    assert!(by_name("project").detail.contains("not a git repository"));
}
