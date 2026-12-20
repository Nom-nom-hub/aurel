//! Rendered-buffer snapshot tests for the AUREL TUI.
//!
//! Run `UPDATE_SNAPSHOTS=1 cargo test -p aurel-tui --test snapshots` to
//! regenerate the text snapshots under `tests/snapshots/`.

use aurel_protocol::{
    AgentState, ExecutionMode, PermissionClass, PermissionRequest, Plan, PlanStatus, PlanStep,
    PlanStepStatus, TokenUsage,
};
use aurel_tui::ui::{
    render, ItemKind, PanelKind, PanelState, PermissionView, PlanView, TranscriptItem, UiState,
};
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use std::fs;
use std::path::{Path, PathBuf};

const SIZES: [(u16, u16); 3] = [(80, 24), (120, 40), (160, 50)];

fn base_ui() -> UiState {
    let mut ui = UiState::new(aurel_tui::Theme::obsidian());
    ui.project_name = "aurel".into();
    ui.branch = "main".into();
    ui.provider = "ollama".into();
    ui.model = "qwen2.5-coder".into();
    ui.mode = ExecutionMode::Approval;
    ui.session_short = "cfc7b031".into();
    ui.usage = TokenUsage::new(Some(9793), Some(76));
    ui.push(TranscriptItem::new(
        ItemKind::Welcome,
        None,
        "AUREL\nAI ENGINEERING RUNTIME\n\nWelcome.\nProject: aurel\nBranch: main\nModel: qwen2.5-coder\nProvider: ollama\n\nWhat are we building today?",
    ));
    ui
}

fn preview_body(lines: usize, notice_lines: usize) -> String {
    let mut body = (0..lines.min(8))
        .map(|index| {
            format!(
                "MIT License line {}: permission is hereby granted",
                index + 1
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    body.push_str(&format!(
        "\n… {notice_lines} more lines, press Ctrl+O or open the panel to see all"
    ));
    body
}

fn welcome_screen() -> UiState {
    base_ui()
}

fn running_turn_screen() -> UiState {
    let mut ui = base_ui();
    ui.turn_active = true;
    ui.state = AgentState::Executing;
    ui.turn_elapsed_ms = 2300;
    ui.spinner_tick = 1;
    ui.push(TranscriptItem::new(
        ItemKind::User,
        None,
        "Inspect the LICENSE file and explain what it allows.",
    ));
    ui.push(
        TranscriptItem::new(
            ItemKind::Assistant,
            None,
            "I will read the LICENSE file first,\nthen summarize the key permissions for you.",
        )
        .streaming(),
    );
    ui.push(TranscriptItem::new(
        ItemKind::Tool,
        Some("read_file".into()),
        "Read LICENSE",
    ));
    let full = (1..=40)
        .map(|index| format!("MIT License line {index}: permission is hereby granted"))
        .collect::<Vec<_>>()
        .join("\n");
    ui.push(
        TranscriptItem::new(
            ItemKind::Result { error: false },
            Some("read_file".into()),
            preview_body(8, 32),
        )
        .with_full(full),
    );
    ui
}

fn permission_prompt_screen() -> UiState {
    let mut ui = base_ui();
    ui.turn_active = true;
    ui.state = AgentState::AwaitingApproval;
    ui.turn_elapsed_ms = 900;
    ui.push(TranscriptItem::new(
        ItemKind::User,
        None,
        "Create NOTES.md with the release checklist.",
    ));
    let request = PermissionRequest {
        tool_call_id: "call-1".into(),
        tool_name: "write_file".into(),
        permissions: vec![PermissionClass::WriteProject],
        summary: "Write NOTES.md".into(),
        detail: Some(
            r##"{"path":"NOTES.md","content":"# Release checklist\n- Run tests"}"##.into(),
        ),
        risk: "writes 1 project file".into(),
    };
    ui.permission = Some(PermissionView::from_request(&request, 2));
    ui
}

fn sample_plan() -> Plan {
    Plan {
        title: "Fix parser".into(),
        summary: "Repair the tokenizer and add a regression test.".into(),
        status: PlanStatus::Proposed,
        steps: vec![
            PlanStep {
                title: "Inspect parser".into(),
                description: String::new(),
                target_files: vec!["src/parser.rs".into()],
                rationale: "Find the failing token path.".into(),
                done_check: "Cause is recorded.".into(),
                status: PlanStepStatus::Done,
            },
            PlanStep {
                title: "Add regression test".into(),
                description: String::new(),
                target_files: vec!["tests/parser.rs".into()],
                rationale: "Prevent the bug from returning.".into(),
                done_check: "The test fails before and passes after the fix.".into(),
                status: PlanStepStatus::InProgress,
            },
        ],
    }
}

fn plan_panel_screen() -> UiState {
    let mut ui = base_ui();
    let plan = sample_plan();
    ui.turn_active = true;
    ui.state = AgentState::AwaitingApproval;
    ui.turn_elapsed_ms = 1400;
    ui.push(TranscriptItem::new(
        ItemKind::User,
        None,
        "Find and fix the parser bug.",
    ));
    ui.push(TranscriptItem::new(
        ItemKind::Plan,
        Some(plan.title.clone()),
        plan.render_text(),
    ));
    ui.plan = Some(PlanView::from_plan(&plan, 2));
    ui
}

fn diff_panel_screen() -> UiState {
    let mut ui = base_ui();
    ui.push(TranscriptItem::new(
        ItemKind::User,
        None,
        "Update the greeting in README.md.",
    ));
    ui.push(TranscriptItem::new(
        ItemKind::Tool,
        Some("edit_file".into()),
        "Edit README.md",
    ));
    ui.push(TranscriptItem::new(
        ItemKind::Result { error: false },
        Some("edit_file".into()),
        "Updated README.md (1 replacement)",
    ));
    ui.panel = Some(PanelState::new(
        PanelKind::Diff,
        "Diff · 1 file(s)",
        "diff --git a/README.md b/README.md\n--- a/README.md\n+++ b/README.md\n@@ -1,3 +1,3 @@\n # Acme\n-hello world\n+hello from AUREL\n Run `aurel` to start.",
    ));
    ui
}

fn error_screen() -> UiState {
    let mut ui = base_ui();
    ui.state = AgentState::Failed;
    ui.push(TranscriptItem::new(
        ItemKind::User,
        None,
        "Summarize the repository.",
    ));
    ui.push(TranscriptItem::new(
        ItemKind::Tool,
        Some("read_file".into()),
        "Read README.md",
    ));
    ui.push(TranscriptItem::new(
        ItemKind::Error,
        None,
        "Provider request failed: server returned 503 Service Unavailable. Check the provider and retry.",
    ));
    ui
}

fn cancelled_screen() -> UiState {
    let mut ui = base_ui();
    ui.state = AgentState::Cancelled;
    ui.usage = TokenUsage::new(Some(312), Some(18));
    ui.push(TranscriptItem::new(
        ItemKind::User,
        None,
        "Write a long migration guide.",
    ));
    ui.push(TranscriptItem::new(
        ItemKind::Assistant,
        None,
        "Starting the guide with the upgrade steps so far...",
    ));
    ui.push(TranscriptItem::new(
        ItemKind::System,
        Some("CANCEL".into()),
        "Cancellation requested. Waiting for the provider or tool to stop...",
    ));
    ui.push(TranscriptItem::new(
        ItemKind::System,
        Some("CANCELLED".into()),
        "Turn cancelled. Partial output was kept in the session.",
    ));
    ui
}

fn scrolled_up_screen() -> UiState {
    let mut ui = base_ui();
    ui.push(TranscriptItem::new(
        ItemKind::User,
        None,
        "Walk me through every module in this repository.",
    ));
    for turn in 0..4 {
        let body = (0..12)
            .map(|line| {
                format!(
                    "Turn {turn} detail {line}: the runtime keeps events, storage keeps messages."
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        ui.push(TranscriptItem::new(ItemKind::Assistant, None, body));
        ui.push(TranscriptItem::new(
            ItemKind::Tool,
            Some("read_file".into()),
            format!("Read crates/module_{turn}.rs"),
        ));
        ui.push(TranscriptItem::new(
            ItemKind::Result { error: false },
            Some("read_file".into()),
            format!("module {turn}: summary line\nsecond line\nthird line"),
        ));
    }
    ui.push(TranscriptItem::new(
        ItemKind::Assistant,
        None,
        "The final module summary is ready at the tail.",
    ));
    ui.follow_tail = false;
    ui.scroll_top = 6;
    ui
}

fn render_to_text(ui: &UiState, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|frame| render(frame, ui)).unwrap();
    let buffer = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..height {
        let mut line = String::new();
        for x in 0..width {
            let symbol = buffer[(x, y)].symbol();
            if symbol.is_empty() {
                continue;
            }
            line.push_str(symbol);
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

fn snapshot_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("snapshots")
}

fn assert_snapshot(name: &str, ui: &UiState, width: u16, height: u16) {
    let text = render_to_text(ui, width, height);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines.len(),
        height as usize,
        "{name} {width}x{height} line count"
    );
    assert!(
        lines
            .iter()
            .all(|line| line.chars().count() <= width as usize),
        "{name} {width}x{height} has a line wider than the terminal"
    );

    let dir = snapshot_dir();
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{name}-{width}x{height}.txt"));
    if std::env::var("UPDATE_SNAPSHOTS").as_deref() == Ok("1") {
        fs::write(&path, &text).unwrap();
    } else {
        let expected = fs::read_to_string(&path)
            .unwrap_or_else(|err| {
                panic!(
                    "missing snapshot {}: {err}. Run UPDATE_SNAPSHOTS=1 cargo test -p aurel-tui --test snapshots",
                    path.display()
                )
            })
            .replace("\r\n", "\n");
        assert_eq!(
            text, expected,
            "snapshot mismatch for {}. Regenerate with UPDATE_SNAPSHOTS=1 if the change is intended.",
            path.display()
        );
    }

    // Every screen keeps the same region contract.
    assert!(
        lines[0].contains("AUREL"),
        "{name} {width}x{height}: header"
    );
    let all = text.as_str();
    assert!(
        all.contains("Message")
            || all.contains("Prompt")
            || all.contains("Plan review")
            || all.contains("Streaming"),
        "{name}: input box"
    );
    assert!(
        all.contains("APPROVAL") || all.contains("PLAN") || all.contains("AUTO"),
        "{name}: mode badge"
    );
    assert!(
        lines[height as usize - 1].contains("session"),
        "{name} {width}x{height}: status bar"
    );
}

fn snapshot_all(name: &str, ui: &UiState) {
    for (width, height) in SIZES {
        assert_snapshot(name, ui, width, height);
    }
}

#[test]
fn snapshot_welcome_screen() {
    snapshot_all("welcome", &welcome_screen());
}

#[test]
fn snapshot_running_turn_streaming_tool_and_bounded_result() {
    let ui = running_turn_screen();
    snapshot_all("running-turn", &ui);
    for (width, height) in SIZES {
        let text = render_to_text(&ui, width, height);
        assert!(text.contains("thinking"), "status word");
        assert!(text.contains("2.3s"), "elapsed time in status bar");
        assert!(text.contains("press Ctrl+O"), "bounded result notice");
        assert!(text.contains("Streaming"), "input title streams");
        assert!(
            !text.lines().any(|line| line.contains("1.0s")),
            "progress does not leak into the conversation"
        );
    }
}

#[test]
fn snapshot_permission_prompt() {
    let ui = permission_prompt_screen();
    snapshot_all("permission-prompt", &ui);
    for (width, height) in SIZES {
        let text = render_to_text(&ui, width, height);
        assert!(text.contains("Permission required"));
        assert!(text.contains("write_file"));
        assert!(text.contains("1 Allow for session"));
        assert!(text.contains("3 Deny"));
    }
}

#[test]
fn snapshot_plan_panel() {
    let ui = plan_panel_screen();
    snapshot_all("plan-panel", &ui);
    for (width, height) in SIZES {
        let text = render_to_text(&ui, width, height);
        assert!(text.contains("Plan approval required"));
        assert!(text.contains("Fix parser"));
        assert!(text.contains("1 Approve"));
    }
}

#[test]
fn snapshot_diff_panel() {
    let ui = diff_panel_screen();
    snapshot_all("diff-panel", &ui);
    for (width, height) in SIZES {
        let text = render_to_text(&ui, width, height);
        assert!(text.contains("Diff · 1 file(s)"));
        assert!(text.contains("+hello from AUREL"));
        assert!(text.contains("-hello world"));
        assert!(text.contains("Esc close"));
    }
}

#[test]
fn snapshot_error_state() {
    let ui = error_screen();
    snapshot_all("error", &ui);
    for (width, height) in SIZES {
        let text = render_to_text(&ui, width, height);
        assert!(text.contains("error"));
        assert!(text.contains("Error"));
        assert!(text.contains("503 Service Unavailable"));
    }
}

#[test]
fn snapshot_cancelled_state() {
    let ui = cancelled_screen();
    snapshot_all("cancelled", &ui);
    for (width, height) in SIZES {
        let text = render_to_text(&ui, width, height);
        assert!(text.contains("cancelled"));
        assert!(text.contains("Turn cancelled"));
    }
}

#[test]
fn snapshot_scrolled_up_with_new_lines_hint() {
    let ui = scrolled_up_screen();
    snapshot_all("scrolled-up", &ui);
    for (width, height) in SIZES {
        let text = render_to_text(&ui, width, height);
        assert!(
            text.contains("new lines below"),
            "{width}x{height}:\n{text}"
        );
        assert!(text.contains("End: jump to the tail"));
        assert!(text.contains("scrolled"));
    }
}
