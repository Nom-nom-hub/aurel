//! End-to-end tests of the agent loop using a scripted mock provider, real
//! built-in tools, real SQLite storage and the real permission engine.

use async_trait::async_trait;
use aurel_agent::{
    AgentBuilder, AgentLimits, ApprovalHandler, AutoApprove, ChannelApprovalHandler, FixedApproval,
    NonInteractiveApproval,
};
use aurel_models::{MockProvider, MockTurn};
use aurel_permissions::PermissionEngine;
use aurel_protocol::{
    AgentEvent, AgentState, ChatMessage, DefaultPolicy, ExecutionMode, FinishReason,
    ModelCapabilities, ModelInfo, PermissionClass, PermissionDecision, ProviderError,
    ProviderErrorKind, Role, RunOutcome, TokenUsage, ToolCall, ToolDefinition,
};
use aurel_storage::Storage;
use aurel_tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::sync::{mpsc, Mutex as AsyncMutex};
use tokio_util::sync::CancellationToken;

struct Setup {
    _dir: TempDir,
    root: PathBuf,
    canonical_root: PathBuf,
    storage: Arc<Storage>,
    session_id: String,
}

impl Setup {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("acme");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("README.md"), "# Demo\nhello from readme\n").unwrap();
        std::fs::write(root.join("src").join("main.rs"), "fn main() {}\n").unwrap();
        let canonical_root = std::fs::canonicalize(&root).unwrap();
        let storage = Arc::new(Storage::open_in_memory().unwrap());
        let session = storage
            .create_session(&canonical_root, "mock", "mock-model")
            .unwrap();
        Self {
            _dir: dir,
            root,
            canonical_root,
            storage,
            session_id: session.id,
        }
    }
}

fn fast_limits() -> AgentLimits {
    AgentLimits {
        max_iterations: 6,
        max_output_bytes: 65_536,
        tool_timeout: Duration::from_secs(2),
        max_retries: 2,
        retry_backoff: Duration::from_millis(1),
        max_total_tokens: None,
        max_context_ratio: 0.75,
        verification_enabled: true,
    }
}

fn auto_engine() -> Arc<AsyncMutex<PermissionEngine>> {
    Arc::new(AsyncMutex::new(PermissionEngine::new(
        ExecutionMode::Auto,
        DefaultPolicy::Ask,
        false,
        [],
        [],
    )))
}

fn approval_engine() -> Arc<AsyncMutex<PermissionEngine>> {
    Arc::new(AsyncMutex::new(PermissionEngine::new(
        ExecutionMode::Approval,
        DefaultPolicy::Ask,
        false,
        [],
        [],
    )))
}

fn project_engine(grants: Vec<PermissionClass>) -> Arc<AsyncMutex<PermissionEngine>> {
    Arc::new(AsyncMutex::new(PermissionEngine::new(
        ExecutionMode::Approval,
        DefaultPolicy::Ask,
        false,
        grants,
        [],
    )))
}

fn user(text: &str) -> Vec<ChatMessage> {
    vec![ChatMessage::user(text)]
}

async fn run_agent(
    setup: &Setup,
    mock: Arc<MockProvider>,
    engine: Arc<AsyncMutex<PermissionEngine>>,
    approval: Arc<dyn ApprovalHandler>,
    limits: AgentLimits,
    tools: ToolRegistry,
    conversation: Vec<ChatMessage>,
) -> (RunOutcome, Vec<AgentEvent>) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let agent = AgentBuilder::new(
        mock,
        "mock-model",
        &setup.session_id,
        &setup.root,
        setup.storage.clone(),
        tx,
    )
    .system_prompt("You are AUREL in tests.")
    .tools(tools)
    .permissions(engine)
    .approval(approval)
    .limits(limits)
    .build();
    let outcome = agent.run(conversation).await;
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    (outcome, events)
}

async fn run_default(
    setup: &Setup,
    mock: &Arc<MockProvider>,
    engine: Arc<AsyncMutex<PermissionEngine>>,
    approval: Arc<dyn ApprovalHandler>,
) -> (RunOutcome, Vec<AgentEvent>) {
    run_agent(
        setup,
        mock.clone(),
        engine,
        approval,
        fast_limits(),
        ToolRegistry::with_builtin_tools(),
        user("Please help with this project."),
    )
    .await
}

fn states(setup: &Setup) -> Vec<AgentState> {
    setup
        .storage
        .list_agent_states(&setup.session_id)
        .unwrap()
        .into_iter()
        .map(|record| record.state)
        .collect()
}

fn last_turn_states(setup: &Setup, previous_count: usize) -> Vec<AgentState> {
    states(setup).into_iter().skip(previous_count).collect()
}

fn assert_transitions_valid(events: &[AgentEvent]) {
    for event in events {
        if let AgentEvent::StateChanged { from, to } = event {
            assert!(
                from.can_transition(*to),
                "illegal transition emitted: {from} -> {to}"
            );
        }
    }
}

fn count_state_changes(events: &[AgentEvent]) -> Vec<(AgentState, AgentState)> {
    events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::StateChanged { from, to } => Some((*from, *to)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn plain_turn_follows_the_state_machine_and_records_usage() {
    let setup = Setup::new();
    let mock = Arc::new(MockProvider::single_model());
    mock.queue(
        MockTurn::chunks(["Hello", ", world"]).with_usage(TokenUsage::new(Some(12), Some(4))),
    );
    let (outcome, events) = run_default(
        &setup,
        &mock,
        auto_engine(),
        Arc::new(NonInteractiveApproval),
    )
    .await;

    assert_eq!(outcome.state, AgentState::Completed);
    assert_eq!(outcome.final_text, "Hello, world");
    assert_eq!(outcome.messages.len(), 1);
    assert_eq!(outcome.messages[0].role, Role::Assistant);
    assert_eq!(outcome.messages[0].content, "Hello, world");
    assert_eq!(outcome.iterations, 1);
    assert!(outcome.error.is_none());
    assert_eq!(outcome.usage.total_tokens, Some(16));
    assert!(outcome.is_success());

    let expected_states = vec![
        AgentState::Initializing,
        AgentState::Discovering,
        AgentState::Analyzing,
        AgentState::Planning,
        AgentState::Executing,
        AgentState::Verifying,
        AgentState::Reviewing,
        AgentState::Completed,
    ];
    assert_eq!(states(&setup), expected_states);
    assert_transitions_valid(&events);
    assert_eq!(
        count_state_changes(&events),
        vec![
            (AgentState::Initializing, AgentState::Discovering),
            (AgentState::Discovering, AgentState::Analyzing),
            (AgentState::Analyzing, AgentState::Planning),
            (AgentState::Planning, AgentState::Executing),
            (AgentState::Executing, AgentState::Verifying),
            (AgentState::Verifying, AgentState::Reviewing),
            (AgentState::Reviewing, AgentState::Completed),
        ]
    );
    let deltas: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::TextDelta { delta } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, vec!["Hello", ", world"]);
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::Usage { usage, .. } if usage.total_tokens == Some(16))));

    assert_eq!(mock.discover_calls(), 1);
    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model, "mock-model");
    assert_eq!(
        requests[0].system.as_deref(),
        Some("You are AUREL in tests.")
    );
    assert_eq!(
        requests[0].messages,
        vec![ChatMessage::user("Please help with this project.")]
    );
    assert_eq!(
        requests[0].tools.len(),
        17,
        "capable model must receive all built-in tool definitions"
    );

    let totals = setup.storage.usage_totals(&setup.session_id).unwrap();
    assert_eq!(totals.calls, 1);
    assert_eq!(totals.input_tokens, 12);
    assert_eq!(totals.output_tokens, 4);
    assert_eq!(totals.total_tokens, 16);
    assert_eq!(totals.calls_without_usage, 0);
}

#[tokio::test]
async fn tool_call_flow_reads_a_real_file_and_feeds_the_result_back() {
    let setup = Setup::new();
    let mock = Arc::new(MockProvider::single_model());
    mock.queue(
        MockTurn::chunks(["Let me inspect the README."])
            .with_tool_calls(vec![ToolCall::new(
                "call_read_1",
                "read_file",
                r#"{"path":"README.md"}"#,
            )])
            .with_usage(TokenUsage::new(Some(10), Some(5))),
    );
    mock.queue(
        MockTurn::text("The README says hello.").with_usage(TokenUsage::new(Some(20), Some(8))),
    );

    let (outcome, events) = run_default(
        &setup,
        &mock,
        auto_engine(),
        Arc::new(NonInteractiveApproval),
    )
    .await;
    assert_eq!(
        outcome.state,
        AgentState::Completed,
        "error: {:?}",
        outcome.error
    );
    assert_eq!(outcome.final_text, "The README says hello.");
    assert_eq!(outcome.iterations, 2);
    assert_eq!(
        outcome.messages.len(),
        3,
        "assistant tool call + tool result + final assistant"
    );

    let call_message = &outcome.messages[0];
    assert_eq!(call_message.role, Role::Assistant);
    assert_eq!(call_message.content, "Let me inspect the README.");
    assert_eq!(call_message.tool_calls.len(), 1);
    assert_eq!(call_message.tool_calls[0].id, "call_read_1");

    let tool_message = &outcome.messages[1];
    assert_eq!(tool_message.role, Role::Tool);
    assert_eq!(tool_message.tool_call_id.as_deref(), Some("call_read_1"));
    assert_eq!(tool_message.name.as_deref(), Some("read_file"));
    assert!(tool_message.content.contains("# Demo"));
    assert!(tool_message.content.contains("hello from readme"));
    assert_eq!(outcome.messages[2].content, "The README says hello.");

    assert_transitions_valid(&events);
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::ToolCallRequested { call } if call.name == "read_file")));
    assert!(events.iter().any(|e| matches!(e, AgentEvent::PermissionDecided { source, decision, .. } if source == "auto" && *decision == PermissionDecision::AllowSession)));
    assert!(events.iter().any(
        |e| matches!(e, AgentEvent::ToolStarted { summary, .. } if summary == "Read README.md")
    ));
    let tool_event = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::ToolResult { result } => Some(result.clone()),
            _ => None,
        })
        .expect("tool result event");
    assert!(!tool_event.is_error);
    assert!(tool_event.content.contains("hello from readme"));

    let recorded_states = states(&setup);
    assert!(recorded_states.contains(&AgentState::WaitingForTool));
    assert!(recorded_states.contains(&AgentState::EvaluatingResult));
    assert!(!recorded_states.contains(&AgentState::AwaitingApproval));
    assert_eq!(recorded_states.last(), Some(&AgentState::Completed));

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let second = &requests[1];
    assert_eq!(
        second.messages.len(),
        3,
        "user + assistant tool call + tool result"
    );
    let sent_tool = second.messages.last().unwrap();
    assert_eq!(sent_tool.role, Role::Tool);
    assert_eq!(sent_tool.tool_call_id.as_deref(), Some("call_read_1"));
    assert!(
        sent_tool.content.contains("hello from readme"),
        "tool output must reach the model"
    );
    assert_eq!(second.messages[1].tool_calls[0].name, "read_file");

    let calls = setup.storage.list_tool_calls(&setup.session_id).unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].id, "call_read_1");
    assert_eq!(calls[0].status, "completed");
    let results = setup.storage.list_tool_results(&setup.session_id).unwrap();
    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error);
    assert!(results[0].content.contains("hello from readme"));
    let decisions = setup
        .storage
        .list_permission_decisions(&setup.session_id)
        .unwrap();
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0].decision, PermissionDecision::AllowSession);
    assert_eq!(decisions[0].source, "auto");
    let totals = setup.storage.usage_totals(&setup.session_id).unwrap();
    assert_eq!(totals.calls, 2);
    assert_eq!(totals.input_tokens, 30);
    assert_eq!(totals.output_tokens, 13);
    assert_eq!(totals.total_tokens, 43);
}

#[tokio::test]
async fn list_dir_tool_runs_through_the_same_loop() {
    let setup = Setup::new();
    let mock = Arc::new(MockProvider::single_model());
    mock.queue(MockTurn::tool_calls(vec![ToolCall::new(
        "call_dir",
        "list_dir",
        r#"{"path":"."}"#,
    )]));
    mock.queue(MockTurn::text("The project has a README and src."));
    let (outcome, events) = run_default(
        &setup,
        &mock,
        auto_engine(),
        Arc::new(NonInteractiveApproval),
    )
    .await;
    assert_eq!(outcome.state, AgentState::Completed, "{:?}", outcome.error);
    let tool_message = outcome
        .messages
        .iter()
        .find(|m| m.role == Role::Tool)
        .expect("tool message");
    assert!(tool_message.content.contains("README.md"));
    assert!(tool_message.content.contains("src/"));
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::ToolStarted { summary, .. } if summary == "List .")));
    assert_eq!(
        setup.storage.list_tool_calls(&setup.session_id).unwrap()[0].status,
        "completed"
    );
}

#[tokio::test]
async fn capability_aware_loop_does_not_send_tools_to_a_model_without_tool_calling() {
    let setup = Setup::new();
    let mock = Arc::new(MockProvider::new(
        "mock",
        vec![ModelInfo::new(
            "mock-model",
            "mock",
            ModelCapabilities {
                streaming: true,
                tool_calls: false,
                usage_reporting: true,
                context_window: Some(8192),
                max_output_tokens: None,
            },
        )],
    ));
    mock.queue(MockTurn::text("Plain answer without tools."));
    let (outcome, events) = run_default(
        &setup,
        &mock,
        auto_engine(),
        Arc::new(NonInteractiveApproval),
    )
    .await;
    assert_eq!(outcome.state, AgentState::Completed);
    assert_eq!(
        mock.requests()[0].tools,
        Vec::new(),
        "tools must not be sent when capability is false"
    );
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Warning { message } if message.contains("no tool-calling capability"))));
}

#[tokio::test]
async fn approval_denial_blocks_execution_and_returns_a_denial_result_to_the_model() {
    let setup = Setup::new();
    let mock = Arc::new(MockProvider::single_model());
    mock.queue(MockTurn::tool_calls(vec![ToolCall::new(
        "call_denied",
        "read_file",
        r#"{"path":"README.md"}"#,
    )]));
    mock.queue(MockTurn::text(
        "I could not read the file because permission was denied.",
    ));
    let (outcome, events) = run_default(
        &setup,
        &mock,
        approval_engine(),
        Arc::new(FixedApproval(PermissionDecision::Deny)),
    )
    .await;
    assert_eq!(outcome.state, AgentState::Completed, "{:?}", outcome.error);
    assert_eq!(
        outcome.final_text,
        "I could not read the file because permission was denied."
    );

    assert!(
        events.iter().any(|e| matches!(e, AgentEvent::PermissionRequested { request } if request.tool_name == "read_file")),
        "approval boundary must emit a permission request"
    );
    assert!(events.iter().any(|e| matches!(e, AgentEvent::PermissionDecided { decision, source, .. } if *decision == PermissionDecision::Deny && source == "user")));
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::ToolStarted { .. })),
        "denied tool must not run"
    );
    let result = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::ToolResult { result } => Some(result.clone()),
            _ => None,
        })
        .expect("denial result");
    assert!(result.is_error);
    assert!(result.content.contains("Permission denied"));
    assert!(
        !result.content.contains("hello from readme"),
        "denied tool must not leak file content"
    );

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let denial_message = requests[1].messages.last().unwrap();
    assert_eq!(denial_message.role, Role::Tool);
    assert!(denial_message.content.contains("Permission denied"));

    let recorded = states(&setup);
    assert!(recorded.contains(&AgentState::AwaitingApproval));
    assert!(recorded.contains(&AgentState::EvaluatingResult));
    let calls = setup.storage.list_tool_calls(&setup.session_id).unwrap();
    assert_eq!(calls[0].status, "denied");
    let decisions = setup
        .storage
        .list_permission_decisions(&setup.session_id)
        .unwrap();
    assert_eq!(decisions[0].decision, PermissionDecision::Deny);
    assert_eq!(decisions[0].source, "user");
    assert!(setup
        .storage
        .list_project_grants(&setup.canonical_root)
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn allow_for_session_is_reused_for_a_second_call_in_the_same_turn() {
    let setup = Setup::new();
    let mock = Arc::new(MockProvider::single_model());
    mock.queue(MockTurn::tool_calls(vec![
        ToolCall::new("c1", "read_file", r#"{"path":"README.md"}"#),
        ToolCall::new("c2", "list_dir", r#"{"path":"."}"#),
    ]));
    mock.queue(MockTurn::text("Read both."));
    let (outcome, events) = run_default(
        &setup,
        &mock,
        approval_engine(),
        Arc::new(FixedApproval(PermissionDecision::AllowSession)),
    )
    .await;
    assert_eq!(outcome.state, AgentState::Completed, "{:?}", outcome.error);
    let prompts = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::PermissionRequested { .. }))
        .count();
    assert_eq!(
        prompts, 1,
        "session grant must answer the second call without another prompt"
    );
    assert!(events.iter().any(
        |e| matches!(e, AgentEvent::PermissionDecided { source, .. } if source == "session_grant")
    ));
    let starts = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::ToolStarted { .. }))
        .count();
    assert_eq!(starts, 2);
    assert!(setup
        .storage
        .list_project_grants(&setup.canonical_root)
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn allow_for_project_persists_and_is_reused_by_a_new_engine() {
    let setup = Setup::new();
    let mock = Arc::new(MockProvider::single_model());
    mock.queue(MockTurn::tool_calls(vec![ToolCall::new(
        "c1",
        "read_file",
        r#"{"path":"README.md"}"#,
    )]));
    mock.queue(MockTurn::text("First answer."));
    let (first, _events) = run_default(
        &setup,
        &mock,
        approval_engine(),
        Arc::new(FixedApproval(PermissionDecision::AllowProject)),
    )
    .await;
    assert_eq!(first.state, AgentState::Completed, "{:?}", first.error);
    let grants = setup
        .storage
        .list_project_grants(&setup.canonical_root)
        .unwrap();
    assert_eq!(grants, vec![PermissionClass::ReadProject]);
    let decisions = setup
        .storage
        .list_permission_decisions(&setup.session_id)
        .unwrap();
    assert_eq!(decisions[0].decision, PermissionDecision::AllowProject);

    // A fresh engine with persisted grants and a handler that would deny must
    // allow the tool without asking.
    let before = states(&setup).len();
    let loaded = setup
        .storage
        .list_project_grants(&setup.canonical_root)
        .unwrap();
    mock.queue(MockTurn::tool_calls(vec![ToolCall::new(
        "c2",
        "read_file",
        r#"{"path":"README.md"}"#,
    )]));
    mock.queue(MockTurn::text("Second answer."));
    let (second, events) = run_default(
        &setup,
        &mock,
        project_engine(loaded),
        Arc::new(NonInteractiveApproval),
    )
    .await;
    assert_eq!(second.state, AgentState::Completed, "{:?}", second.error);
    assert!(!events
        .iter()
        .any(|e| matches!(e, AgentEvent::PermissionRequested { .. })));
    assert!(events.iter().any(
        |e| matches!(e, AgentEvent::PermissionDecided { source, .. } if source == "project_grant")
    ));
    assert!(events.iter().any(
        |e| matches!(e, AgentEvent::ToolStarted { tool_call_id, .. } if tool_call_id == "c2")
    ));
    let second_states = last_turn_states(&setup, before);
    assert!(!second_states.contains(&AgentState::AwaitingApproval));
}

#[tokio::test]
async fn unknown_tool_and_invalid_arguments_become_error_results_not_crashes() {
    let setup = Setup::new();
    let mock = Arc::new(MockProvider::single_model());
    mock.queue(MockTurn::tool_calls(vec![
        ToolCall::new("u1", "delete_everything", "{}"),
        ToolCall::new("u2", "read_file", "this is not json"),
    ]));
    mock.queue(MockTurn::text("Both calls failed; here is what I know."));
    let (outcome, events) = run_default(
        &setup,
        &mock,
        auto_engine(),
        Arc::new(NonInteractiveApproval),
    )
    .await;
    assert_eq!(outcome.state, AgentState::Completed, "{:?}", outcome.error);
    assert_eq!(
        outcome.final_text,
        "Both calls failed; here is what I know."
    );
    assert!(!events
        .iter()
        .any(|e| matches!(e, AgentEvent::ToolStarted { .. })));

    let results: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolResult { result } => Some(result.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 2);
    assert!(
        results[0].is_error
            && results[0]
                .content
                .contains("Unknown tool 'delete_everything'")
    );
    assert!(results[1].is_error && results[1].content.contains("not valid JSON"));
    let calls = setup.storage.list_tool_calls(&setup.session_id).unwrap();
    assert_eq!(calls[0].status, "unknown_tool");
    assert_eq!(calls[1].status, "invalid_arguments");
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let tool_messages: Vec<_> = requests[1]
        .messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .collect();
    assert_eq!(tool_messages.len(), 2);
}

#[tokio::test]
async fn cancellation_during_streaming_keeps_partial_text_and_ends_in_cancelled() {
    let setup = Setup::new();
    let mock = Arc::new(MockProvider::single_model());
    mock.queue(
        MockTurn::chunks(["Partial ", "never sent"])
            .with_delay(Duration::from_millis(40))
            .hang_after_chunks(1),
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let agent = AgentBuilder::new(
        mock.clone(),
        "mock-model",
        &setup.session_id,
        &setup.root,
        setup.storage.clone(),
        tx,
    )
    .system_prompt("You are AUREL in tests.")
    .tools(ToolRegistry::with_builtin_tools())
    .permissions(auto_engine())
    .approval(Arc::new(NonInteractiveApproval))
    .limits(fast_limits())
    .cancel(cancel.clone())
    .build();
    let task = tokio::spawn(agent.run(user("Stream slowly.")));

    // Wait until the first chunk has been rendered, then interrupt.
    let mut events_before_cancel = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("first text delta must arrive")
            .expect("event channel open");
        let is_delta = matches!(event, AgentEvent::TextDelta { .. });
        events_before_cancel.push(event);
        if is_delta {
            break;
        }
    }
    cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("agent must stop promptly after cancellation")
        .unwrap();
    assert_eq!(outcome.state, AgentState::Cancelled);
    assert!(outcome.error.is_none());
    assert_eq!(outcome.final_text, "Partial ");
    assert_eq!(outcome.messages.len(), 1);
    assert_eq!(outcome.messages[0].role, Role::Assistant);
    assert_eq!(outcome.messages[0].content, "Partial ");

    let mut events = events_before_cancel;
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    assert_transitions_valid(&events);
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::StateChanged {
            to: AgentState::Cancelled,
            ..
        }
    )));
    assert_eq!(states(&setup).last(), Some(&AgentState::Cancelled));
    assert_eq!(mock.request_count(), 1);
}

#[tokio::test]
async fn cancellation_while_awaiting_approval_pairs_pending_calls_with_error_results() {
    let setup = Setup::new();
    let mock = Arc::new(MockProvider::single_model());
    mock.queue(MockTurn::tool_calls(vec![
        ToolCall::new("c1", "read_file", r#"{"path":"README.md"}"#),
        ToolCall::new("c2", "list_dir", r#"{"path":"."}"#),
    ]));
    let (handler, mut prompts) = ChannelApprovalHandler::channel();
    let (tx, _rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let agent = AgentBuilder::new(
        mock,
        "mock-model",
        &setup.session_id,
        &setup.root,
        setup.storage.clone(),
        tx,
    )
    .system_prompt("You are AUREL in tests.")
    .tools(ToolRegistry::with_builtin_tools())
    .permissions(approval_engine())
    .approval(Arc::new(handler))
    .limits(fast_limits())
    .cancel(cancel.clone())
    .build();
    let task = tokio::spawn(agent.run(user("Read and list.")));

    let prompt = tokio::time::timeout(Duration::from_secs(2), prompts.recv())
        .await
        .expect("approval prompt must arrive")
        .expect("prompt channel open");
    assert_eq!(prompt.request.tool_name, "read_file");
    cancel.cancel();
    drop(prompt.responder);

    let outcome = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("agent must cancel promptly")
        .unwrap();
    assert_eq!(outcome.state, AgentState::Cancelled);
    // assistant tool_calls + one cancelled tool result for each pending call.
    assert_eq!(outcome.messages.len(), 3);
    assert_eq!(outcome.messages[1].role, Role::Tool);
    assert_eq!(outcome.messages[1].tool_call_id.as_deref(), Some("c1"));
    assert!(outcome.messages[1].content.contains("cancelled"));
    assert_eq!(outcome.messages[2].tool_call_id.as_deref(), Some("c2"));

    let calls = setup.storage.list_tool_calls(&setup.session_id).unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|c| c.status == "cancelled"));
    let results = setup.storage.list_tool_results(&setup.session_id).unwrap();
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|r| r.is_error));
    let decisions = setup
        .storage
        .list_permission_decisions(&setup.session_id)
        .unwrap();
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0].decision, PermissionDecision::Deny);
    assert_eq!(decisions[0].source, "cancelled");
    assert_eq!(states(&setup).last(), Some(&AgentState::Cancelled));
}

#[tokio::test]
async fn max_iterations_stops_the_loop_and_reports_failure() {
    let setup = Setup::new();
    let mock = Arc::new(MockProvider::single_model());
    for i in 0..3 {
        mock.queue(MockTurn::tool_calls(vec![ToolCall::new(
            format!("c{i}"),
            "list_dir",
            r#"{"path":"."}"#,
        )]));
    }
    let mut limits = fast_limits();
    limits.max_iterations = 2;
    let (outcome, events) = run_agent(
        &setup,
        mock.clone(),
        auto_engine(),
        Arc::new(NonInteractiveApproval),
        limits,
        ToolRegistry::with_builtin_tools(),
        user("Keep listing forever."),
    )
    .await;
    assert_eq!(outcome.state, AgentState::Failed);
    assert!(outcome
        .error
        .as_deref()
        .unwrap_or("")
        .contains("Reached max iterations (2)"));
    assert_eq!(outcome.iterations, 2);
    assert_eq!(
        mock.request_count(),
        2,
        "loop must stop making provider calls at the limit"
    );
    assert_eq!(
        mock.pending_turns(),
        1,
        "the third scripted turn must remain unused"
    );
    assert_eq!(states(&setup).last(), Some(&AgentState::Failed));
    assert_transitions_valid(&events);
    // Each assistant tool_calls message is paired with a tool result.
    assert_eq!(outcome.messages.len(), 4);
    assert_eq!(outcome.messages[0].role, Role::Assistant);
    assert_eq!(outcome.messages[1].role, Role::Tool);
    assert_eq!(outcome.messages[2].role, Role::Assistant);
    assert_eq!(outcome.messages[3].role, Role::Tool);
}

#[tokio::test]
async fn retryable_failure_before_any_content_recovers_once() {
    let setup = Setup::new();
    let mock = Arc::new(MockProvider::single_model());
    mock.queue(MockTurn::default().fail_before(ProviderError::new(
        ProviderErrorKind::Server,
        "temporary outage",
    )));
    mock.queue(MockTurn::text("Recovered."));
    let mut limits = fast_limits();
    limits.max_retries = 1;
    let (outcome, events) = run_agent(
        &setup,
        mock.clone(),
        auto_engine(),
        Arc::new(NonInteractiveApproval),
        limits,
        ToolRegistry::with_builtin_tools(),
        user("Hello."),
    )
    .await;
    assert_eq!(outcome.state, AgentState::Completed, "{:?}", outcome.error);
    assert_eq!(outcome.final_text, "Recovered.");
    assert_eq!(outcome.iterations, 2);
    assert_eq!(mock.request_count(), 2);
    assert_transitions_valid(&events);
    assert!(events.iter().any(
        |e| matches!(e, AgentEvent::Warning { message } if message.contains("Retrying (1/1)"))
    ));
    let recorded = states(&setup);
    let recovering_at = recorded
        .iter()
        .position(|s| *s == AgentState::Recovering)
        .expect("recovering state");
    assert_eq!(recorded[recovering_at - 1], AgentState::Executing);
    assert_eq!(recorded[recovering_at + 1], AgentState::Executing);
    assert_eq!(recorded.last(), Some(&AgentState::Completed));
}

#[tokio::test]
async fn non_retryable_failure_fails_without_retry() {
    let setup = Setup::new();
    let mock = Arc::new(MockProvider::single_model());
    mock.queue(MockTurn::default().fail_before(ProviderError::new(
        ProviderErrorKind::Authentication,
        "bad key",
    )));
    mock.queue(MockTurn::text("Must never be requested."));
    let (outcome, events) = run_agent(
        &setup,
        mock.clone(),
        auto_engine(),
        Arc::new(NonInteractiveApproval),
        fast_limits(),
        ToolRegistry::with_builtin_tools(),
        user("Hello."),
    )
    .await;
    assert_eq!(outcome.state, AgentState::Failed);
    assert!(outcome.error.unwrap_or_default().contains("bad key"));
    assert_eq!(mock.request_count(), 1);
    assert_eq!(mock.pending_turns(), 1);
    assert!(!states(&setup).contains(&AgentState::Recovering));
    assert_transitions_valid(&events);
}

#[tokio::test]
async fn stream_failure_after_content_is_not_retried_or_duplicated() {
    let setup = Setup::new();
    let mock = Arc::new(MockProvider::single_model());
    mock.queue(
        MockTurn::chunks(["partial ", "never"])
            .with_delay(Duration::from_millis(1))
            .fail_after_chunks(
                1,
                ProviderError::new(ProviderErrorKind::Server, "mid-stream reset"),
            ),
    );
    mock.queue(MockTurn::text("Must not be requested."));
    let (outcome, events) = run_agent(
        &setup,
        mock.clone(),
        auto_engine(),
        Arc::new(NonInteractiveApproval),
        fast_limits(),
        ToolRegistry::with_builtin_tools(),
        user("Hello."),
    )
    .await;
    assert_eq!(outcome.state, AgentState::Failed);
    assert!(outcome
        .error
        .as_deref()
        .unwrap_or("")
        .contains("mid-stream reset"));
    assert_eq!(
        mock.request_count(),
        1,
        "partial output must not be replayed"
    );
    assert_eq!(outcome.messages.len(), 1);
    assert_eq!(outcome.messages[0].content, "partial ");
    assert_eq!(states(&setup).last(), Some(&AgentState::Failed));
    assert_transitions_valid(&events);
    // The failed call is still recorded as a provider call with no usage.
    let totals = setup.storage.usage_totals(&setup.session_id).unwrap();
    assert_eq!(totals.calls, 1);
    assert_eq!(totals.calls_without_usage, 1);
}

#[derive(Clone, Copy)]
struct SlowTool;

#[async_trait]
impl Tool for SlowTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "slow_tool".into(),
            description: "Sleeps longer than the test timeout".into(),
            parameters: json!({"type": "object", "properties": {}}),
        }
    }

    fn required_permissions(&self, _args: &Value) -> Vec<PermissionClass> {
        vec![PermissionClass::ReadProject]
    }

    fn summarize(&self, _args: &Value) -> String {
        "Run the slow tool".into()
    }

    async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        tokio::time::sleep(Duration::from_secs(5)).await;
        Ok(ToolOutput {
            content: "too late".into(),
            truncated: false,
        })
    }
}

#[tokio::test]
async fn tool_timeout_is_reported_and_the_loop_continues() {
    let setup = Setup::new();
    let mock = Arc::new(MockProvider::single_model());
    mock.queue(MockTurn::tool_calls(vec![ToolCall::new(
        "slow1",
        "slow_tool",
        "{}",
    )]));
    mock.queue(MockTurn::text(
        "The tool timed out, so I will answer without it.",
    ));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(SlowTool));
    let mut limits = fast_limits();
    limits.tool_timeout = Duration::from_millis(60);
    let started = std::time::Instant::now();
    let (outcome, events) = run_agent(
        &setup,
        mock.clone(),
        auto_engine(),
        Arc::new(NonInteractiveApproval),
        limits,
        tools,
        user("Run the slow tool."),
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "timeout must bound the tool call"
    );
    assert_eq!(outcome.state, AgentState::Completed, "{:?}", outcome.error);
    assert_eq!(
        outcome.final_text,
        "The tool timed out, so I will answer without it."
    );
    let result = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::ToolResult { result } => Some(result.clone()),
            _ => None,
        })
        .expect("timed out tool result");
    assert!(result.is_error);
    assert!(result.content.contains("timed out"));
    assert!(!result.content.contains("too late"));
    let calls = setup.storage.list_tool_calls(&setup.session_id).unwrap();
    assert_eq!(calls[0].status, "timed_out");
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[1]
        .messages
        .last()
        .unwrap()
        .content
        .contains("timed out"));
}

#[tokio::test]
async fn context_budget_exceeded_fails_before_any_provider_request() {
    let setup = Setup::new();
    let mock = Arc::new(MockProvider::single_model());
    mock.queue(MockTurn::text("must not be requested"));
    let (tx, _rx) = mpsc::unbounded_channel();
    let agent = AgentBuilder::new(
        mock.clone(),
        "mock-model",
        &setup.session_id,
        &setup.root,
        setup.storage.clone(),
        tx,
    )
    .system_prompt("x".repeat(30_000))
    .tools(ToolRegistry::with_builtin_tools())
    .permissions(auto_engine())
    .approval(Arc::new(NonInteractiveApproval))
    .limits(fast_limits())
    .build();
    let outcome = agent.run(user("Hello.")).await;
    assert_eq!(outcome.state, AgentState::Failed);
    assert!(outcome
        .error
        .as_deref()
        .unwrap_or("")
        .contains("Context budget exceeded"));
    assert_eq!(outcome.iterations, 0);
    assert_eq!(mock.request_count(), 0);
    assert_eq!(
        states(&setup),
        vec![
            AgentState::Initializing,
            AgentState::Discovering,
            AgentState::Analyzing,
            AgentState::Failed
        ]
    );
}

#[tokio::test]
async fn token_limit_stops_follow_up_model_calls() {
    let setup = Setup::new();
    let mock = Arc::new(MockProvider::single_model());
    mock.queue(
        MockTurn::tool_calls(vec![ToolCall::new(
            "c1",
            "read_file",
            r#"{"path":"README.md"}"#,
        )])
        .with_usage(TokenUsage::new(Some(10), Some(5))),
    );
    mock.queue(MockTurn::text("Must not be requested after token limit."));
    let mut limits = fast_limits();
    limits.max_total_tokens = Some(15);
    let (outcome, events) = run_agent(
        &setup,
        mock.clone(),
        auto_engine(),
        Arc::new(NonInteractiveApproval),
        limits,
        ToolRegistry::with_builtin_tools(),
        user("Read the readme."),
    )
    .await;
    assert_eq!(outcome.state, AgentState::Failed);
    assert!(outcome
        .error
        .as_deref()
        .unwrap_or("")
        .contains("Token limit reached"));
    assert_eq!(mock.request_count(), 1);
    assert_eq!(outcome.usage.total_tokens, Some(15));
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::StateChanged {
            to: AgentState::Planning,
            ..
        }
    )));
    assert_eq!(states(&setup).last(), Some(&AgentState::Failed));
}

#[tokio::test]
async fn verification_disabled_skips_the_verifying_state() {
    let setup = Setup::new();
    let mock = Arc::new(MockProvider::single_model());
    mock.queue(MockTurn::text("Direct answer."));
    let mut limits = fast_limits();
    limits.verification_enabled = false;
    let (outcome, events) = run_agent(
        &setup,
        mock,
        auto_engine(),
        Arc::new(NonInteractiveApproval),
        limits,
        ToolRegistry::with_builtin_tools(),
        user("Hello."),
    )
    .await;
    assert_eq!(outcome.state, AgentState::Completed);
    let recorded = states(&setup);
    assert!(!recorded.contains(&AgentState::Verifying));
    assert_eq!(
        recorded,
        vec![
            AgentState::Initializing,
            AgentState::Discovering,
            AgentState::Analyzing,
            AgentState::Planning,
            AgentState::Executing,
            AgentState::Reviewing,
            AgentState::Completed
        ]
    );
    assert_transitions_valid(&events);
}

#[tokio::test]
async fn untagged_model_name_matches_provider_latest_tag() {
    let setup = Setup::new();
    let mock = Arc::new(MockProvider::new(
        "mock",
        vec![ModelInfo::new(
            "qwen2.5-coder:latest",
            "mock",
            ModelCapabilities {
                streaming: true,
                tool_calls: true,
                usage_reporting: true,
                context_window: Some(8192),
                max_output_tokens: None,
            },
        )],
    ));
    mock.queue(MockTurn::text("Tagged model answered."));
    let (tx, _rx) = mpsc::unbounded_channel();
    let agent = AgentBuilder::new(
        mock.clone(),
        "qwen2.5-coder",
        &setup.session_id,
        &setup.root,
        setup.storage.clone(),
        tx,
    )
    .system_prompt("You are AUREL in tests.")
    .tools(ToolRegistry::with_builtin_tools())
    .permissions(auto_engine())
    .approval(Arc::new(NonInteractiveApproval))
    .limits(fast_limits())
    .build();
    let outcome = agent.run(user("Hello.")).await;
    assert_eq!(outcome.state, AgentState::Completed, "{:?}", outcome.error);
    assert_eq!(outcome.final_text, "Tagged model answered.");
    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].model, "qwen2.5-coder:latest",
        "request uses the discovered id"
    );
    assert_eq!(requests[0].tools.len(), 17);
}

#[tokio::test]
async fn discovery_failure_and_unknown_model_fail_with_clear_errors() {
    let setup = Setup::new();
    let mock = Arc::new(MockProvider::single_model());
    mock.set_discover_error(Some(ProviderError::new(
        ProviderErrorKind::Network,
        "connection refused",
    )));
    let (outcome, _events) = run_default(
        &setup,
        &mock,
        auto_engine(),
        Arc::new(NonInteractiveApproval),
    )
    .await;
    assert_eq!(outcome.state, AgentState::Failed);
    assert!(outcome
        .error
        .as_deref()
        .unwrap_or("")
        .contains("Could not discover models"));
    assert_eq!(mock.request_count(), 0);
    assert_eq!(mock.discover_calls(), 1);

    mock.set_discover_error(None);
    let (tx, _rx) = mpsc::unbounded_channel();
    let agent = AgentBuilder::new(
        mock.clone(),
        "not-a-real-model",
        &setup.session_id,
        &setup.root,
        setup.storage.clone(),
        tx,
    )
    .system_prompt("test")
    .permissions(auto_engine())
    .approval(Arc::new(AutoApprove))
    .limits(fast_limits())
    .build();
    let outcome = agent.run(user("Hello.")).await;
    assert_eq!(outcome.state, AgentState::Failed);
    assert!(outcome
        .error
        .as_deref()
        .unwrap_or("")
        .contains("was not found"));
    assert_eq!(mock.request_count(), 0);
}

#[tokio::test]
async fn length_finish_with_truncated_tool_calls_never_executes_or_dangles() {
    let setup = Setup::new();
    let mock = Arc::new(MockProvider::single_model());
    mock.queue(
        MockTurn::chunks(["I will read it. "])
            .with_tool_calls(vec![ToolCall::new("cut", "read_file", r#"{"path":"READ"#)])
            .with_finish(FinishReason::Length),
    );
    let (outcome, events) = run_default(
        &setup,
        &mock,
        auto_engine(),
        Arc::new(NonInteractiveApproval),
    )
    .await;
    assert_eq!(outcome.state, AgentState::Failed);
    assert!(outcome
        .error
        .as_deref()
        .unwrap_or("")
        .contains("output token limit"));
    assert_eq!(
        outcome.messages.len(),
        1,
        "only plain preamble text, no dangling tool_calls"
    );
    assert!(outcome.messages[0].tool_calls.is_empty());
    assert!(!events
        .iter()
        .any(|e| matches!(e, AgentEvent::ToolStarted { .. })));
    assert!(setup
        .storage
        .list_tool_calls(&setup.session_id)
        .unwrap()
        .is_empty());
}
