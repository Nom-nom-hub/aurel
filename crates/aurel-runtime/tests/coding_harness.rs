//! Phase 3 coding-harness integration tests with the scripted mock provider.
//! They run real tools in a temporary project, real permission decisions, the
//! real patch journal and real rollback; no network or paid API is used.

use aurel_agent::{AutoApprove, FixedApproval, FixedPlanApproval, NonInteractiveApproval};
use aurel_config::{AppConfig, AurelPaths};
use aurel_context::SectionKind;
use aurel_models::{MockProvider, MockTurn};
use aurel_protocol::{
    AgentEvent, AgentState, ExecutionMode, PermissionClass, PermissionDecision, PlanDecision,
    PlanStatus, PlanStepStatus, ToolCall,
};
use aurel_runtime::{Runtime, TurnRequest};
use aurel_storage::Storage;
use std::sync::Arc;

struct Fixture {
    _dir: tempfile::TempDir,
    paths: AurelPaths,
    project: std::path::PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("acme");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(
        project.join("README.md"),
        "# Acme\nhello from readme\nkeep this line\n",
    )
    .unwrap();
    std::fs::write(project.join("src/greeting.txt"), "hello, world\n").unwrap();
    let config_dir = dir.path().join("config");
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    Fixture {
        paths: AurelPaths::custom(&config_dir, &data_dir),
        project,
        _dir: dir,
    }
}

fn config() -> AppConfig {
    let mut config = AppConfig::defaults();
    config.general.default_provider = "mock".into();
    config.general.default_model = "mock-model".into();
    config
}

fn runtime_with_memory(fx: &Fixture) -> (Runtime, Arc<Storage>, Arc<MockProvider>) {
    let storage = Arc::new(Storage::open_in_memory().unwrap());
    let mut runtime =
        Runtime::with_storage(fx.paths.clone(), config(), &fx.project, storage.clone()).unwrap();
    let mock = Arc::new(MockProvider::single_model());
    runtime.register_provider(mock.clone());
    (runtime, storage, mock)
}

#[tokio::test]
async fn full_plan_search_read_edit_command_diff_rollback() {
    let fx = fixture();
    let (runtime, storage, mock) = runtime_with_memory(&fx);
    let session = runtime.create_session(None, None).unwrap();
    let original_readme = std::fs::read_to_string(fx.project.join("README.md")).unwrap();
    let original_greeting = std::fs::read_to_string(fx.project.join("src/greeting.txt")).unwrap();

    // 1. Plan-mode exploration: search then read (read-only tools run without prompts).
    mock.queue(MockTurn::tool_calls(vec![
        ToolCall::new("search1", "grep", r#"{"query":"hello"}"#),
        ToolCall::new("read1", "read_file", r#"{"path":"README.md"}"#),
        ToolCall::new("read2", "read_file", r#"{"path":"src/greeting.txt"}"#),
    ]));
    // 2. Structured plan with target files, rationale and done-check.
    let plan_json = r#"{
        "title": "Update the greeting note",
        "summary": "Change the README greeting and verify it from a command.",
        "steps": [{
            "title": "Edit README greeting",
            "description": "Replace the greeting line in README.md.",
            "target_files": ["README.md"],
            "rationale": "The project README is the canonical greeting example.",
            "done_check": "README.md contains 'hello from AUREL' and a command prints hello-from-command."
        }]
    }"#;
    mock.queue(MockTurn::tool_calls(vec![ToolCall::new(
        "plan1",
        "submit_plan",
        plan_json,
    )]));
    // 3. Approved execution: edit, run a command, mark the step done.
    mock.queue(MockTurn::tool_calls(vec![ToolCall::new(
        "edit1",
        "edit_file",
        r#"{"path":"README.md","old_string":"hello from readme","new_string":"hello from AUREL"}"#,
    )]));
    mock.queue(MockTurn::tool_calls(vec![ToolCall::new(
        "cmd1",
        "run_command",
        r#"{"command":"echo hello-from-command"}"#,
    )]));
    mock.queue(MockTurn::tool_calls(vec![ToolCall::new(
        "step1",
        "update_plan_step",
        r#"{"step":1,"status":"done","note":"Updated README and verified with echo"}"#,
    )]));
    // 4. Final answer after the plan is complete.
    mock.queue(MockTurn::text(
        "Updated the README and verified the result.",
    ));

    let (result, events) = runtime
        .run_turn_collect_with_plan_approval(
            TurnRequest {
                session_id: session.id.clone(),
                input: "Update the greeting and verify it".into(),
                mode: Some(ExecutionMode::Plan),
            },
            Arc::new(FixedApproval(PermissionDecision::AllowSession)),
            Arc::new(FixedPlanApproval(PlanDecision::Approve)),
        )
        .await
        .unwrap();
    assert!(result.save_error.is_none(), "{:?}", result.save_error);
    assert_eq!(
        result.outcome.state,
        AgentState::Completed,
        "{:?}",
        result.outcome.error
    );
    assert_eq!(
        result.outcome.final_text,
        "Updated the README and verified the result."
    );

    // Tool outputs prove search, read, edit and command executed for real.
    let tool_result = |id: &str| {
        events
            .iter()
            .find_map(|event| match event {
                AgentEvent::ToolResult { result } if result.tool_call_id == id => {
                    Some(result.clone())
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing tool result {id}"))
    };
    let searched = tool_result("search1");
    assert!(!searched.is_error, "{:?}", searched.content);
    assert!(
        searched.content.contains("README.md"),
        "{}",
        searched.content
    );
    assert!(
        searched.content.contains("src/greeting.txt"),
        "{}",
        searched.content
    );
    let read_readme = tool_result("read1");
    assert!(!read_readme.is_error);
    assert!(read_readme.content.contains("hello from readme"));
    let read_greeting = tool_result("read2");
    assert!(!read_greeting.is_error);
    assert!(read_greeting.content.contains("hello, world"));
    let edited = tool_result("edit1");
    assert!(!edited.is_error, "{:?}", edited.content);
    assert!(edited.content.contains("Edited README.md"));
    let commanded = tool_result("cmd1");
    assert!(!commanded.is_error, "{:?}", commanded.content);
    assert!(
        commanded.content.contains("hello-from-command"),
        "{}",
        commanded.content
    );
    let stepped = tool_result("step1");
    assert!(!stepped.is_error, "{:?}", stepped.content);
    assert!(stepped.content.contains("Checkpoint recorded"));

    // Plan events: proposed, approved, and updated to completed with step done.
    assert!(events
        .iter()
        .any(|event| matches!(event, AgentEvent::PlanProposed { plan } if plan.title == "Update the greeting note")));
    assert!(events.iter().any(
        |event| matches!(event, AgentEvent::PlanDecided { decision: PlanDecision::Approve, source } if source == "user")
    ));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::PlanUpdated { plan }
            if plan.status == PlanStatus::Completed
                && plan.steps[0].status == PlanStepStatus::Done
    )));

    // Permission decisions at each step.
    let permission_events = |tool: &str| {
        events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::PermissionDecided {
                    tool_name,
                    decision,
                    source,
                    ..
                } if tool_name == tool => Some((*decision, source.clone())),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        permission_events("grep"),
        vec![(PermissionDecision::AllowSession, "plan".to_string())]
    );
    assert_eq!(
        permission_events("submit_plan"),
        vec![(PermissionDecision::AllowSession, "control".to_string())]
    );
    assert_eq!(
        permission_events("edit_file"),
        vec![(PermissionDecision::AllowSession, "user".to_string())]
    );
    assert_eq!(
        permission_events("run_command"),
        vec![(PermissionDecision::AllowSession, "user".to_string())]
    );

    let decisions = storage.list_permission_decisions(&session.id).unwrap();
    let decision_for = |tool: &str| {
        decisions
            .iter()
            .find(|record| record.tool_name == tool)
            .unwrap_or_else(|| panic!("missing permission decision for {tool}"))
    };
    assert_eq!(
        decision_for("grep").decision,
        PermissionDecision::AllowSession
    );
    assert_eq!(decision_for("grep").source, "plan");
    assert_eq!(
        decision_for("edit_file").decision,
        PermissionDecision::AllowSession
    );
    assert_eq!(decision_for("edit_file").source, "user");
    assert_eq!(decision_for("edit_file").tool_call_id, "edit1");
    assert_eq!(
        decision_for("run_command").decision,
        PermissionDecision::AllowSession
    );
    assert_eq!(decision_for("run_command").source, "user");
    assert_eq!(decision_for("run_command").tool_call_id, "cmd1");
    assert!(storage
        .list_session_grants(&session.id)
        .unwrap()
        .contains(&PermissionClass::WriteProject));
    assert!(storage
        .list_session_grants(&session.id)
        .unwrap()
        .contains(&PermissionClass::RunCommand));

    // File contents changed on disk as planned.
    let updated_readme = "# Acme\nhello from AUREL\nkeep this line\n";
    assert_eq!(
        std::fs::read_to_string(fx.project.join("README.md")).unwrap(),
        updated_readme
    );
    assert_eq!(
        std::fs::read_to_string(fx.project.join("src/greeting.txt")).unwrap(),
        original_greeting,
        "unread-only files are untouched"
    );

    // Plan state and checkpoint persisted.
    let stored_plan = storage.latest_plan(&session.id).unwrap().unwrap();
    assert_eq!(stored_plan.plan.status, PlanStatus::Completed);
    assert_eq!(stored_plan.plan.steps[0].status, PlanStepStatus::Done);
    let checkpoints = storage.list_checkpoints(&session.id).unwrap();
    assert_eq!(checkpoints.len(), 1);
    assert_eq!(checkpoints[0].step_index, 1);
    assert_eq!(checkpoints[0].plan_id, stored_plan.id);

    // Patch journal captured the pre-image, post-image and tool call id.
    let journal = storage.list_journal_entries(&session.id, true).unwrap();
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0].tool_call_id, "edit1");
    assert_eq!(journal[0].path, "README.md");
    assert_eq!(journal[0].change_type, "modified");
    assert_eq!(
        journal[0].before_image.as_deref(),
        Some(original_readme.as_bytes())
    );
    assert_eq!(
        journal[0].after_image.as_deref(),
        Some(updated_readme.as_bytes())
    );
    assert!(!journal[0].rolled_back);

    // /context input is assembled with quotas and includes plan + tool output.
    let context = runtime.context_overview(&session.id).await.unwrap();
    for kind in [
        SectionKind::Instructions,
        SectionKind::ProjectMap,
        SectionKind::Plan,
        SectionKind::Conversation,
        SectionKind::ToolOutput,
    ] {
        assert!(
            context.sections.iter().any(|section| section.kind == kind),
            "missing context section {:?}",
            kind
        );
    }
    let budget = context.budget_tokens.expect("mock reports a window");
    assert!(
        context.estimated_tokens <= budget,
        "estimate {} exceeds budget {budget}",
        context.estimated_tokens
    );

    // /diff shows the session's journaled change as unified diff lines.
    let diff = runtime.session_diff(&session.id).unwrap();
    assert_eq!(diff.files.len(), 1);
    assert_eq!(diff.files[0].path, "README.md");
    assert!(diff.unified.contains("--- a/README.md"), "{}", diff.unified);
    assert!(diff.unified.contains("+++ b/README.md"), "{}", diff.unified);
    assert!(diff.unified.contains("@@"), "{}", diff.unified);
    assert!(
        diff.unified.contains("-hello from readme"),
        "{}",
        diff.unified
    );
    assert!(
        diff.unified.contains("+hello from AUREL"),
        "{}",
        diff.unified
    );
    assert!(diff.unified.contains(" keep this line"), "{}", diff.unified);

    // Rollback restores the exact pre-image, removes the unrolled journal entry
    // and clears the session diff.
    let report = runtime.rollback_session(&session.id).unwrap();
    assert_eq!(report.restored, vec!["README.md".to_string()]);
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(
        std::fs::read_to_string(fx.project.join("README.md")).unwrap(),
        original_readme
    );
    assert!(storage
        .list_journal_entries(&session.id, true)
        .unwrap()
        .is_empty());
    assert!(runtime.session_diff(&session.id).unwrap().is_empty());
    let second = runtime.rollback_session(&session.id).unwrap();
    assert!(second.restored.is_empty());
    assert!(second.removed.is_empty());
}

#[tokio::test]
async fn session_permission_grant_survives_resume_without_prompt() {
    let fx = fixture();
    let db_path = fx.paths.database_file();
    let storage = Arc::new(Storage::open(&db_path).unwrap());
    let mut runtime =
        Runtime::with_storage(fx.paths.clone(), config(), &fx.project, storage.clone()).unwrap();
    let mock = Arc::new(MockProvider::single_model());
    runtime.register_provider(mock.clone());
    let session = runtime.create_session(None, None).unwrap();
    let session_id = session.id.clone();

    mock.queue(MockTurn::tool_calls(vec![ToolCall::new(
        "read1",
        "read_file",
        r#"{"path":"README.md"}"#,
    )]));
    mock.queue(MockTurn::text("Read it."));
    let (first, _) = runtime
        .run_turn_collect(
            TurnRequest {
                session_id: session.id.clone(),
                input: "Read the README".into(),
                mode: None,
            },
            Arc::new(FixedApproval(PermissionDecision::AllowSession)),
        )
        .await
        .unwrap();
    assert_eq!(first.outcome.state, AgentState::Completed);
    assert!(storage
        .list_session_grants(&session_id)
        .unwrap()
        .contains(&PermissionClass::ReadProject));
    drop(runtime);
    drop(storage);

    // New process objects opening the same database. NonInteractiveApproval
    // denies any prompt, so success proves the persisted session grant is used.
    let storage2 = Arc::new(Storage::open(&db_path).unwrap());
    let mut runtime2 =
        Runtime::with_storage(fx.paths.clone(), config(), &fx.project, storage2).unwrap();
    let mock2 = Arc::new(MockProvider::single_model());
    runtime2.register_provider(mock2.clone());
    mock2.queue(MockTurn::tool_calls(vec![ToolCall::new(
        "read2",
        "read_file",
        r#"{"path":"README.md"}"#,
    )]));
    mock2.queue(MockTurn::text("Read it again."));
    let (second, events) = runtime2
        .run_turn_collect(
            TurnRequest {
                session_id: session_id.clone(),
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
    assert!(!events
        .iter()
        .any(|event| matches!(event, AgentEvent::PermissionRequested { .. })));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::PermissionDecided { source, decision, .. }
            if source == "session_grant" && *decision == PermissionDecision::AllowSession
    )));
}

#[tokio::test]
async fn repair_path_is_bounded_then_fails_clearly() {
    let fx = fixture();
    let (runtime, _storage, mock) = runtime_with_memory(&fx);
    let session = runtime.create_session(None, None).unwrap();
    let original = std::fs::read_to_string(fx.project.join("README.md")).unwrap();

    let failing_edit =
        r#"{"path":"README.md","old_string":"text that is not there","new_string":"replacement"}"#;
    for index in 0..3 {
        mock.queue(MockTurn::tool_calls(vec![ToolCall::new(
            format!("edit{index}"),
            "edit_file",
            failing_edit,
        )]));
    }

    let (result, events) = runtime
        .run_turn_collect(
            TurnRequest {
                session_id: session.id.clone(),
                input: "Try the edit".into(),
                mode: None,
            },
            Arc::new(AutoApprove),
        )
        .await
        .unwrap();
    assert_eq!(result.outcome.state, AgentState::Failed);
    let error = result.outcome.error.unwrap_or_default();
    assert!(
        error.contains("Stopping after 3 consecutive tool failures (repair limit 3)"),
        "{error}"
    );
    assert_eq!(
        mock.request_count(),
        3,
        "the model is called once per bounded repair attempt"
    );
    assert!(events
        .iter()
        .any(|event| matches!(event, AgentEvent::Warning { message } if message.contains("repair attempts used"))));
    assert_eq!(
        std::fs::read_to_string(fx.project.join("README.md")).unwrap(),
        original,
        "failed edits never change the file"
    );
    assert!(_storage
        .list_journal_entries(&session.id, true)
        .unwrap()
        .is_empty());
}
