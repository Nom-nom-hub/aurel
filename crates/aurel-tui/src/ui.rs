//! Pure rendering for the AUREL TUI. `render` takes a `UiState` snapshot and a
//! Ratatui frame, which keeps layout, scrolling and snapshots testable without
//! a real terminal.

use crate::theme::Theme;
use aurel_protocol::{
    AgentState, ExecutionMode, PermissionClass, PermissionRequest, Plan, PlanStepStatus, TokenUsage,
};
use ratatui::layout::{Constraint, Direction, Layout, Rect};

pub use crate::render::{
    build_transcript_lines, clip_with_ellipsis, compose_frame, diff_line_style, header_line,
    input_geometry, layout_input_line, middle_truncate, panel_content_lines,
    panel_content_lines_themed, panel_inner_height, panel_inner_width, render, step_icon,
    welcome_hero_lines, wrap_line, InputCell, InputGeometry,
};
use crate::render::{permission_panel_height, plan_panel_height};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemKind {
    Welcome,
    User,
    Assistant,
    Plan,
    Diff,
    Tool,
    Permission,
    Result { error: bool },
    Error,
    Warning,
    System,
    Verification,
}

/// One transcript block. `body` is the bounded display text and `full` keeps
/// the complete payload for expansion (`Ctrl+O`) or the result panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptItem {
    pub kind: ItemKind,
    pub title: Option<String>,
    pub body: String,
    pub streaming: bool,
    pub full: Option<String>,
    pub expanded: bool,
}

impl TranscriptItem {
    pub fn new(kind: ItemKind, title: Option<String>, body: impl Into<String>) -> Self {
        Self {
            kind,
            title,
            body: body.into(),
            streaming: false,
            full: None,
            expanded: false,
        }
    }

    pub fn streaming(mut self) -> Self {
        self.streaming = true;
        self
    }

    pub fn with_full(mut self, full: impl Into<String>) -> Self {
        self.full = Some(full.into());
        self
    }
}

/// View of a pending permission request rendered in the prompt panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionView {
    pub tool_name: String,
    pub summary: String,
    pub permissions: Vec<PermissionClass>,
    pub detail: Option<String>,
    pub risk: String,
    /// 0 = allow for session, 1 = allow for project, 2 = deny.
    pub selected: usize,
}

impl PermissionView {
    pub fn from_request(request: &PermissionRequest, selected: usize) -> Self {
        Self {
            tool_name: request.tool_name.clone(),
            summary: request.summary.clone(),
            permissions: request.permissions.clone(),
            detail: request.detail.clone(),
            risk: request.risk.clone(),
            selected: selected.min(2),
        }
    }

    pub fn option_labels() -> [&'static str; 3] {
        ["1 Allow for session", "2 Allow for project", "3 Deny"]
    }
}

/// One step shown in the plan approval panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanStepView {
    pub title: String,
    pub files: String,
    pub rationale: String,
    pub done_check: String,
    pub status: PlanStepStatus,
}

/// View of a pending plan approval request rendered in the prompt panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanView {
    pub title: String,
    pub summary: String,
    pub steps: Vec<PlanStepView>,
    pub more_steps: usize,
    /// 0 = approve, 1 = edit (stop and request changes), 2 = reject.
    pub selected: usize,
}

impl PlanView {
    pub const MAX_PANEL_STEPS: usize = 4;

    pub fn from_plan(plan: &Plan, selected: usize) -> Self {
        let steps = plan
            .steps
            .iter()
            .take(Self::MAX_PANEL_STEPS)
            .map(|step| PlanStepView {
                title: step.title.clone(),
                files: step.target_files.join(", "),
                rationale: step.rationale.clone(),
                done_check: step.done_check.clone(),
                status: step.status,
            })
            .collect::<Vec<_>>();
        let more_steps = plan.steps.len().saturating_sub(steps.len());
        Self {
            title: plan.title.clone(),
            summary: plan.summary.clone(),
            steps,
            more_steps,
            selected: selected.min(2),
        }
    }

    pub fn option_labels() -> [&'static str; 3] {
        ["1 Approve", "2 Edit", "3 Reject"]
    }
}

/// Panels that open in the side or bottom region.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PanelKind {
    Plan,
    Permissions,
    Diff,
    Context,
    Memory,
    Git,
    Result,
    Help,
    Info,
}

impl PanelKind {
    pub const PICKER: [PanelKind; 8] = [
        PanelKind::Plan,
        PanelKind::Permissions,
        PanelKind::Diff,
        PanelKind::Context,
        PanelKind::Memory,
        PanelKind::Git,
        PanelKind::Help,
        PanelKind::Result,
    ];

    pub fn picker_label(self) -> &'static str {
        match self {
            PanelKind::Plan => "Plan",
            PanelKind::Permissions => "Permissions",
            PanelKind::Diff => "Diff",
            PanelKind::Context => "Context",
            PanelKind::Memory => "Memory",
            PanelKind::Git => "Git",
            PanelKind::Result => "Last result",
            PanelKind::Help => "Help",
            PanelKind::Info => "Info",
        }
    }

    pub fn picker_description(self) -> &'static str {
        match self {
            PanelKind::Plan => "Latest persisted plan and step status",
            PanelKind::Permissions => "Effective policy, grants and edit forms",
            PanelKind::Diff => "Unified diff of journaled session changes",
            PanelKind::Context => "Next request sections, token costs and truncation",
            PanelKind::Memory => "Persistent project memory status",
            PanelKind::Git => "Branch and working tree status",
            PanelKind::Result => "Complete output of the last tool result",
            PanelKind::Help => "Commands, keys and permissions",
            PanelKind::Info => "Provider, model, tool or session listing",
        }
    }
}

/// A scrollable side/bottom panel with its own title and scroll offset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanelState {
    pub kind: PanelKind,
    pub title: String,
    pub body: String,
    /// First visible wrapped content line (0 = top).
    pub scroll: usize,
}

impl PanelState {
    pub fn new(kind: PanelKind, title: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            kind,
            title: title.into(),
            body: body.into(),
            scroll: 0,
        }
    }
}

/// Small panel selector opened with `Ctrl+P`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickerState {
    pub selected: usize,
}

impl PickerState {
    pub fn new() -> Self {
        Self { selected: 0 }
    }
}

impl Default for PickerState {
    fn default() -> Self {
        Self::new()
    }
}

/// A slash command suggestion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlashCommand {
    pub name: &'static str,
    pub description: &'static str,
}

pub const SLASH_COMMANDS: &[SlashCommand] = &[
    SlashCommand {
        name: "/help",
        description: "Open the help panel",
    },
    SlashCommand {
        name: "/plan",
        description: "Plan mode: read-only plan, then approval",
    },
    SlashCommand {
        name: "/approve",
        description: "Approval mode: skip plan gate, keep permission prompts",
    },
    SlashCommand {
        name: "/auto",
        description: "Auto mode: skip plan gate, permission rules still apply",
    },
    SlashCommand {
        name: "/permissions",
        description: "Open permissions panel or edit grants",
    },
    SlashCommand {
        name: "/context",
        description: "Open next-request context panel",
    },
    SlashCommand {
        name: "/diff",
        description: "Open journaled session diff panel",
    },
    SlashCommand {
        name: "/undo",
        description: "Roll back journaled file changes",
    },
    SlashCommand {
        name: "/model",
        description: "Show or set the model for this session",
    },
    SlashCommand {
        name: "/models",
        description: "Discover models from the current provider",
    },
    SlashCommand {
        name: "/provider",
        description: "Show providers or switch provider",
    },
    SlashCommand {
        name: "/memory",
        description: "Show project memory status",
    },
    SlashCommand {
        name: "/tools",
        description: "List built-in tools and permissions",
    },
    SlashCommand {
        name: "/sessions",
        description: "List recent sessions",
    },
    SlashCommand {
        name: "/clear",
        description: "Start a new session and clear the view",
    },
    SlashCommand {
        name: "/theme",
        description: "Switch theme: obsidian, graphite, ivory",
    },
    SlashCommand {
        name: "/exit",
        description: "Quit AUREL",
    },
    SlashCommand {
        name: "/verify",
        description: "Planned: verification engine (not available)",
    },
    SlashCommand {
        name: "/benchmark",
        description: "Planned: benchmark suite (not available)",
    },
    SlashCommand {
        name: "/agents",
        description: "Planned: subagents (not available)",
    },
];

/// Slash commands matching the current input. The menu is only shown while
/// the input is a single `/command` prefix with no whitespace.
pub fn slash_matches(input: &str) -> Vec<SlashCommand> {
    let trimmed = input.trim_start();
    if !trimmed.starts_with('/') || trimmed.chars().any(char::is_whitespace) {
        return Vec::new();
    }
    let prefix = trimmed.to_ascii_lowercase();
    SLASH_COMMANDS
        .iter()
        .copied()
        .filter(|command| command.name.starts_with(&prefix))
        .collect()
}

/// Everything the renderer needs for one frame.
#[derive(Clone, Debug)]
pub struct UiState {
    pub theme: Theme,
    pub items: Vec<TranscriptItem>,
    pub input: String,
    /// Byte offset into `input`, always on a UTF-8 character boundary.
    pub cursor: usize,
    /// Follow the newest transcript lines. It becomes false when the user
    /// scrolls up and true again when they jump to the tail.
    pub follow_tail: bool,
    /// Top visible transcript line when `follow_tail` is false.
    pub scroll_top: usize,
    pub state: AgentState,
    pub turn_active: bool,
    /// Milliseconds elapsed in the active turn (drives the status spinner).
    pub turn_elapsed_ms: u64,
    /// Redraw tick used for the spinner glyph.
    pub spinner_tick: usize,
    pub permission: Option<PermissionView>,
    pub plan: Option<PlanView>,
    pub panel: Option<PanelState>,
    pub picker: Option<PickerState>,
    pub slash_index: usize,
    /// One short notice shown in the slot above the input, never in the transcript.
    pub notice: Option<String>,
    pub project_name: String,
    pub branch: String,
    pub provider: String,
    pub model: String,
    pub mode: ExecutionMode,
    pub session_short: String,
    pub usage: TokenUsage,
}

impl UiState {
    pub fn new(theme: Theme) -> Self {
        Self {
            theme,
            items: Vec::new(),
            input: String::new(),
            cursor: 0,
            follow_tail: true,
            scroll_top: 0,
            state: AgentState::Initializing,
            turn_active: false,
            turn_elapsed_ms: 0,
            spinner_tick: 0,
            permission: None,
            plan: None,
            panel: None,
            picker: None,
            slash_index: 0,
            notice: None,
            project_name: String::new(),
            branch: String::new(),
            provider: String::new(),
            model: String::new(),
            mode: ExecutionMode::Approval,
            session_short: String::new(),
            usage: TokenUsage::default(),
        }
    }

    pub fn push(&mut self, item: TranscriptItem) {
        self.items.push(item);
    }

    /// One-line preview of reported token usage. Never invents counts.
    pub fn usage_label(&self) -> String {
        if self.usage.is_empty() {
            return "tokens: not reported".into();
        }
        let input = self
            .usage
            .input_tokens
            .map(|v| v.to_string())
            .unwrap_or_else(|| "?".into());
        let output = self
            .usage
            .output_tokens
            .map(|v| v.to_string())
            .unwrap_or_else(|| "?".into());
        let total = self
            .usage
            .total_or_sum()
            .map(|v| v.to_string())
            .unwrap_or_else(|| "?".into());
        format!("tokens: {input} in / {output} out / {total} total")
    }
}

/// Rectangles for every visible region. App scrolling and rendering use this
/// same layout function so keys scroll exactly what is on screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayoutAreas {
    pub header: Rect,
    pub body: Rect,
    pub conversation: Rect,
    pub region_panel: Option<Rect>,
    pub prompt: Option<Rect>,
    /// One-row notice slot above the input. Height is zero when no notice is set.
    pub notice: Rect,
    pub input: Rect,
    pub hint: Rect,
    pub status: Rect,
}

/// Height of the input box, growing to three text rows for multiline input.
pub fn input_box_height(ui: &UiState) -> u16 {
    let lines = ui.input.split('\n').count().clamp(1, 3) as u16;
    lines + 2
}

/// Maximum width of the conversation column, input box and prompts.
pub const MAX_CONTENT_WIDTH: u16 = 110;
/// Maximum width of the centred welcome hero.
pub const MAX_HERO_WIDTH: u16 = 78;

fn centered_rect(region: Rect, max_width: u16) -> Rect {
    let width = region.width.min(max_width).max(1);
    let x = region.x + region.width.saturating_sub(width) / 2;
    Rect::new(x, region.y, width, region.height)
}

pub fn layout_areas(ui: &UiState, width: u16, height: u16) -> LayoutAreas {
    let width = width.max(1);
    let height = height.max(1);
    let header_h = 2u16.min(height);
    let status_h = 1u16.min(height.saturating_sub(header_h));
    let notice_h = u16::from(ui.notice.is_some());
    let remaining_after_bars = height
        .saturating_sub(header_h)
        .saturating_sub(status_h)
        .saturating_sub(notice_h)
        .saturating_sub(1);
    let input_h = input_box_height(ui)
        .min(remaining_after_bars.saturating_sub(1).max(1))
        .max(1);
    let hint_h = 1u16.min(
        height
            .saturating_sub(header_h)
            .saturating_sub(status_h)
            .saturating_sub(notice_h)
            .saturating_sub(input_h),
    );
    let body_h = height
        .saturating_sub(header_h)
        .saturating_sub(status_h)
        .saturating_sub(notice_h)
        .saturating_sub(input_h)
        .saturating_sub(hint_h)
        .max(1);

    let margin = if width >= 24 { 1u16 } else { 0 };
    let body_x = margin;
    let body_w = width.saturating_sub(margin * 2).max(1);
    let header = Rect::new(0, 0, width, header_h);
    let body = Rect::new(body_x, header_h, body_w, body_h);
    let main = centered_rect(body, MAX_CONTENT_WIDTH);

    let notice_y = header_h.saturating_add(body_h);
    let notice = Rect::new(main.x, notice_y, main.width, notice_h);
    let input_y = notice_y.saturating_add(notice_h);
    let input = Rect::new(main.x, input_y, main.width, input_h);
    let hint = Rect::new(main.x, input_y.saturating_add(input_h), main.width, hint_h);
    let status = Rect::new(
        0,
        hint.y
            .saturating_add(hint_h)
            .min(height.saturating_sub(status_h)),
        width,
        status_h,
    );

    let mut conversation = main;
    let mut region_panel = None;
    let mut prompt = None;

    if let Some(permission) = &ui.permission {
        let prompt_w = body_w.min(MAX_CONTENT_WIDTH);
        let prompt_h = permission_panel_height(permission, prompt_w, body_h);
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(1), Constraint::Length(prompt_h)])
            .split(body);
        conversation = centered_rect(split[0], MAX_CONTENT_WIDTH);
        let prompt_region = split[1];
        let px = prompt_region.x + prompt_region.width.saturating_sub(prompt_w) / 2;
        prompt = Some(Rect::new(
            px,
            prompt_region.y,
            prompt_w,
            prompt_region.height,
        ));
    } else if let Some(plan) = &ui.plan {
        let prompt_w = body_w.min(MAX_CONTENT_WIDTH);
        let prompt_h = plan_panel_height(plan, prompt_w, body_h);
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(1), Constraint::Length(prompt_h)])
            .split(body);
        conversation = centered_rect(split[0], MAX_CONTENT_WIDTH);
        let prompt_region = split[1];
        let px = prompt_region.x + prompt_region.width.saturating_sub(prompt_w) / 2;
        prompt = Some(Rect::new(
            px,
            prompt_region.y,
            prompt_w,
            prompt_region.height,
        ));
    } else if ui.panel.is_some() {
        if body_w >= 118 {
            let panel_w = ((body_w as f32 * 0.34) as u16).clamp(36, 50);
            let gap = 2u16;
            let conv_w = body_w
                .saturating_sub(panel_w + gap)
                .clamp(30, MAX_CONTENT_WIDTH);
            let group_w = conv_w + gap + panel_w;
            let group_x = body_x + body_w.saturating_sub(group_w) / 2;
            conversation = Rect::new(group_x, body.y, conv_w, body_h);
            region_panel = Some(Rect::new(group_x + conv_w + gap, body.y, panel_w, body_h));
        } else {
            let panel_h = ((body_h as f32 * 0.55) as u16)
                .clamp(8, 16)
                .min(body_h.saturating_sub(4))
                .max(4);
            let split = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Min(3), Constraint::Length(panel_h)])
                .split(body);
            conversation = centered_rect(split[0], MAX_CONTENT_WIDTH);
            let panel_region = split[1];
            let pw = panel_region.width.clamp(1, MAX_CONTENT_WIDTH);
            let px = panel_region.x + panel_region.width.saturating_sub(pw) / 2;
            region_panel = Some(Rect::new(px, panel_region.y, pw, panel_region.height));
        }
    }

    LayoutAreas {
        header,
        body,
        conversation,
        region_panel,
        prompt,
        notice,
        input,
        hint,
        status,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollMetrics {
    pub viewport: usize,
    pub top: usize,
    pub max_scroll: usize,
    pub lines_below: usize,
}

/// Compute the visible transcript window. When the user is scrolled up and
/// there is scrollback, one row is reserved for the new-lines hint.
pub fn scroll_metrics(
    total_lines: usize,
    area_height: usize,
    follow_tail: bool,
    scroll_top: usize,
) -> ScrollMetrics {
    let height = area_height.max(1);
    let reserve_hint = !follow_tail && total_lines > height;
    let viewport = height.saturating_sub(usize::from(reserve_hint)).max(1);
    let max_scroll = total_lines.saturating_sub(viewport);
    let top = if follow_tail {
        max_scroll
    } else {
        scroll_top.min(max_scroll)
    };
    let lines_below = total_lines.saturating_sub(top + viewport);
    ScrollMetrics {
        viewport,
        top,
        max_scroll,
        lines_below,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::style::Modifier;
    use ratatui::text::Span;
    use ratatui::Terminal;

    fn welcome_state() -> UiState {
        let mut ui = UiState::new(Theme::obsidian());
        ui.project_name = "acme".into();
        ui.branch = "feature/auth".into();
        ui.provider = "ollama".into();
        ui.model = "qwen2.5-coder".into();
        ui.mode = ExecutionMode::Approval;
        ui.session_short = "1a2b3c4d".into();
        ui.push(TranscriptItem::new(
            ItemKind::Welcome,
            None,
            "AUREL\nAI ENGINEERING RUNTIME\n\nWelcome back.\nProject: acme\nBranch: feature/auth\nModel: qwen2.5-coder\n\nWhat are we building today?",
        ));
        ui
    }

    fn render_to_text(ui: &UiState, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| render(frame, ui)).unwrap();
        let buffer = terminal.backend().buffer();
        let mut text = String::new();
        for y in 0..height {
            for x in 0..width {
                text.push_str(buffer[(x, y)].symbol());
            }
            text.push('\n');
        }
        text
    }

    #[test]
    fn welcome_screen_shows_product_identity_and_regions() {
        let ui = welcome_state();
        let text = render_to_text(&ui, 100, 26);
        for expected in [
            "AUREL",
            "v0.1.0",
            "AI ENGINEERING RUNTIME",
            "Welcome back.",
            "Project: acme",
            "Branch: feature/auth",
            "Model: qwen2.5-coder",
            "What are we building today?",
            "idle",
            "APPROVAL",
            "tokens: not reported",
            "Message",
            "Enter send",
            "acme",
            "feature/auth",
            "qwen2.5-coder",
            "ollama",
        ] {
            assert!(text.contains(expected), "missing '{expected}' in:\n{text}");
        }
        // Distinct bordered input box and header hairline exist.
        assert!(text.contains("╭"));
        assert!(text.contains("›"));
    }

    #[test]
    fn all_message_kinds_are_visually_distinct() {
        let mut ui = welcome_state();
        ui.push(TranscriptItem::new(ItemKind::User, None, "List the files"));
        ui.push(TranscriptItem::new(
            ItemKind::Assistant,
            None,
            "I will inspect the workspace.",
        ));
        ui.push(TranscriptItem::new(
            ItemKind::Plan,
            Some("Read README".into()),
            "Plan: Read README [in_progress]\n1. [pending] Read README\n   files: README.md",
        ));
        ui.push(TranscriptItem::new(
            ItemKind::Tool,
            Some("list_dir".into()),
            "List .",
        ));
        ui.push(TranscriptItem::new(
            ItemKind::Result { error: false },
            Some("list_dir".into()),
            "README.md\nsrc/",
        ));
        ui.push(TranscriptItem::new(
            ItemKind::Verification,
            Some("checks".into()),
            "No failing checks recorded.",
        ));
        ui.push(TranscriptItem::new(
            ItemKind::Permission,
            Some("read_file".into()),
            "allow for session (source: user)",
        ));
        ui.push(TranscriptItem::new(
            ItemKind::Warning,
            None,
            "Model reports no tool calling.",
        ));
        ui.push(TranscriptItem::new(
            ItemKind::Error,
            None,
            "Provider request failed.",
        ));
        let text = render_to_text(&ui, 110, 56);
        for label in [
            "You",
            "Aurel",
            "Plan",
            "Diff",
            "Tool",
            "Result",
            "Verification",
            "Permission",
            "Notice",
            "Error",
        ] {
            if label == "Diff" {
                continue;
            }
            assert!(text.contains(label), "missing label {label} in:\n{text}");
        }
        assert!(text.contains("list_dir"));
        assert!(text.contains("README.md"));
        assert!(text.contains("No failing checks recorded."));
    }

    #[test]
    fn permission_panel_lists_answers_and_defaults_to_deny() {
        let mut ui = welcome_state();
        let request = PermissionRequest {
            tool_call_id: "c1".into(),
            tool_name: "read_file".into(),
            permissions: vec![PermissionClass::ReadProject],
            summary: "Read README.md".into(),
            detail: Some("{\"path\":\"README.md\"}".into()),
            risk: "reads project files".into(),
        };
        ui.permission = Some(PermissionView::from_request(&request, 2));
        let text = render_to_text(&ui, 110, 32);
        assert!(text.contains("Permission required"));
        assert!(text.contains("read_file"));
        assert!(text.contains("read_project"));
        assert!(text.contains("Read README.md"));
        assert!(text.contains("risk: reads project files"));
        assert!(text.contains("args: {\"path\":\"README.md\"}"));
        assert!(text.contains("1 Allow for session"));
        assert!(text.contains("2 Allow for project"));
        assert!(text.contains("3 Deny"));
        assert!(text.contains("Enter confirms"));
        assert!(text.contains("Esc denies"));
        assert!(text.contains("y allow session"));
        assert_eq!(ui.permission.as_ref().unwrap().selected, 2);
    }

    #[test]
    fn plan_panel_shows_steps_options_and_defaults_to_reject() {
        use aurel_protocol::{Plan, PlanStep};
        let mut ui = welcome_state();
        let plan = Plan {
            title: "Fix parser".into(),
            summary: "Repair tokenizer and add a test.".into(),
            status: aurel_protocol::PlanStatus::Proposed,
            steps: vec![PlanStep {
                title: "Inspect parser".into(),
                description: String::new(),
                target_files: vec!["src/parser.rs".into()],
                rationale: "Find the failing token path.".into(),
                done_check: "Cause is recorded.".into(),
                status: PlanStepStatus::Pending,
            }],
        };
        ui.plan = Some(PlanView::from_plan(&plan, 2));
        let text = render_to_text(&ui, 110, 32);
        assert!(text.contains("Plan approval required"));
        assert!(text.contains("Fix parser"));
        assert!(text.contains("Inspect parser"));
        assert!(text.contains("src/parser.rs"), "{text}");
        assert!(text.contains("Find the failing token path."));
        assert!(text.contains("1 Approve"));
        assert!(text.contains("2 Edit"));
        assert!(text.contains("3 Reject"));
        assert_eq!(ui.plan.as_ref().unwrap().selected, 2);
    }

    #[test]
    fn diff_items_color_additions_and_removals_without_emoji() {
        let mut ui = welcome_state();
        ui.push(TranscriptItem::new(
            ItemKind::Diff,
            Some("1 file(s)".into()),
            "--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-old\n+new",
        ));
        let text = render_to_text(&ui, 90, 28);
        assert!(text.contains("Diff"));
        assert!(text.contains("-old"));
        assert!(text.contains("+new"));
        let lines = build_transcript_lines(&ui, 90);
        let added = lines
            .iter()
            .find(|line| line.spans.iter().any(|s| s.content.contains("+new")))
            .unwrap();
        assert_eq!(added.spans[0].style.fg, Some(ui.theme.success));
        let removed = lines
            .iter()
            .find(|line| line.spans.iter().any(|s| s.content.contains("-old")))
            .unwrap();
        assert_eq!(removed.spans[0].style.fg, Some(ui.theme.danger));
        for line in &lines {
            let joined: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(!joined.contains("🟢") && !joined.contains("🔴"));
        }
    }

    #[test]
    fn streaming_assistant_text_keeps_spinner_in_status_bar() {
        let mut ui = welcome_state();
        ui.turn_active = true;
        ui.state = AgentState::Executing;
        ui.turn_elapsed_ms = 1500;
        ui.spinner_tick = 1;
        ui.push(TranscriptItem::new(ItemKind::Assistant, None, "Working").streaming());
        let text = render_to_text(&ui, 90, 24);
        assert!(text.contains("Working"));
        assert!(text.contains("thinking"));
        assert!(text.contains("1.5s"));
        assert!(text.contains("Streaming · Ctrl+C cancels"));
        // Progress lives on the status/input lines, not the conversation.
        let lines = build_transcript_lines(&ui, 86);
        let all: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert!(!all.contains("1.5s"));
    }

    #[test]
    fn usage_label_never_invents_counts() {
        let mut ui = UiState::new(Theme::obsidian());
        assert_eq!(ui.usage_label(), "tokens: not reported");
        ui.usage = TokenUsage::new(Some(12), Some(4));
        assert_eq!(ui.usage_label(), "tokens: 12 in / 4 out / 16 total");
        ui.usage = TokenUsage {
            input_tokens: Some(12),
            output_tokens: None,
            total_tokens: None,
        };
        assert_eq!(ui.usage_label(), "tokens: 12 in / ? out / ? total");
    }

    #[test]
    fn wrap_line_preserves_text_and_handles_wide_characters() {
        assert_eq!(wrap_line("abcdef", 4), vec!["abcd", "ef"]);
        assert_eq!(wrap_line("", 10), vec![""]);
        assert_eq!(wrap_line("  indented line", 8), vec!["  indent", "ed line"]);
        let wide = wrap_line("你好世界", 4);
        assert_eq!(wide, vec!["你好", "世界"]);
        assert_eq!(wrap_line("a b c", 3), vec!["a b", "c"]);
        let words = wrap_line("files: src/parser.rs | done: Cause is recorded.", 24);
        assert!(words.iter().all(|line| line.chars().count() <= 24));
        assert!(words
            .iter()
            .all(|line| !line.starts_with("ecorded") && !line.starts_with("s recorded")));
    }

    #[test]
    fn truncation_helpers_add_ellipsis_and_middle_truncate_paths() {
        assert_eq!(clip_with_ellipsis("abcdef", 4), "a...");
        assert_eq!(clip_with_ellipsis("abc", 4), "abc");
        let short = middle_truncate("crates/aurel-tui/src/app.rs", 16);
        assert_eq!(short, "crates/...app.rs");
        assert!(short.chars().count() <= 16);
        assert!(short.starts_with("crates/") && short.ends_with("app.rs"));
        assert!(middle_truncate("short", 10) == "short");
    }

    #[test]
    fn scrolling_metrics_pause_follow_and_count_new_lines() {
        let m = scroll_metrics(100, 10, true, 0);
        assert_eq!(m.top, 90);
        assert_eq!(m.lines_below, 0);
        let m = scroll_metrics(100, 10, false, 30);
        assert_eq!(m.viewport, 9);
        assert_eq!(m.top, 30);
        assert_eq!(m.lines_below, 61);
        // New lines do not move an anchored viewport.
        let m = scroll_metrics(104, 10, false, 30);
        assert_eq!(m.top, 30);
        assert_eq!(m.lines_below, 65);
    }

    #[test]
    fn scrolled_up_state_renders_new_lines_hint() {
        let mut ui = UiState::new(Theme::obsidian());
        for i in 0..40 {
            ui.push(TranscriptItem::new(
                ItemKind::System,
                None,
                format!("line {i}"),
            ));
        }
        ui.follow_tail = false;
        ui.scroll_top = 0;
        let text = render_to_text(&ui, 70, 18);
        assert!(text.contains("line 0"), "{text}");
        assert!(text.contains("new lines below"));
        assert!(text.contains("End: jump to the tail"));
        assert!(text.contains("scrolled"));
        ui.follow_tail = true;
        let text = render_to_text(&ui, 70, 18);
        assert!(text.contains("line 39"));
        assert!(!text.contains("new lines below"));
    }

    #[test]
    fn small_terminal_gets_a_clear_message() {
        let ui = welcome_state();
        let text = render_to_text(&ui, 12, 4);
        assert!(text.contains("TOO SMALL"));
        assert!(text.contains("AUREL"));
    }

    #[test]
    fn slash_menu_filters_commands_and_renders_descriptions() {
        let matches = slash_matches("/d");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].name, "/diff");
        let p_matches = slash_matches("/p");
        assert_eq!(p_matches.len(), 3);
        assert_eq!(p_matches[0].name, "/plan");
        assert_eq!(p_matches[2].name, "/provider");
        assert!(slash_matches("/diff").iter().any(|c| c.name == "/diff"));
        assert!(slash_matches("/diff now").is_empty());
        let mut ui = welcome_state();
        ui.input = "/c".into();
        ui.cursor = 2;
        let text = render_to_text(&ui, 100, 30);
        assert!(text.contains("Commands"));
        assert!(text.contains("/context"));
        assert!(text.contains("/clear"));
        assert!(text.contains("Open next-request context panel"));
    }

    #[test]
    fn result_preview_is_bounded_and_expandable() {
        let full = (0..30)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let preview = "... 22 more lines, press Ctrl+O or open the panel to see all";
        let mut ui = welcome_state();
        ui.push(TranscriptItem::new(
            ItemKind::Tool,
            Some("read_file".into()),
            "Read LICENSE",
        ));
        ui.push(
            TranscriptItem::new(
                ItemKind::Result { error: false },
                Some("read_file".into()),
                preview,
            )
            .with_full(full),
        );
        let collapsed = render_to_text(&ui, 100, 30);
        assert!(collapsed.contains("Result"));
        assert!(collapsed.contains("30 lines"));
        assert!(collapsed.contains("press Ctrl+O"));
        assert!(!collapsed.contains("line 29"));
        ui.items[2].expanded = true;
        let expanded = render_to_text(&ui, 100, 40);
        assert!(expanded.contains("expanded"));
        assert!(expanded.contains("line 29"));
    }

    #[test]
    fn panel_renders_beside_conversation_on_wide_screens_and_below_on_narrow() {
        let mut ui = welcome_state();
        ui.push(TranscriptItem::new(ItemKind::User, None, "Hello"));
        if let Some(item) = ui.items.last_mut() {
            item.body.push_str(&" more".repeat(20));
        }
        ui.panel = Some(PanelState::new(
            PanelKind::Help,
            "Help",
            "Keys:\n  /help  Show help\n  /diff  Show diff",
        ));
        let layout = layout_areas(&ui, 120, 40);
        assert!(layout.region_panel.is_some());
        assert!(layout.conversation.width > 40);
        let wide = render_to_text(&ui, 120, 40);
        assert!(wide.contains("Help"));
        assert!(wide.contains("/diff  Show diff"));
        let narrow_layout = layout_areas(&ui, 80, 24);
        assert!(narrow_layout.region_panel.unwrap().y > narrow_layout.conversation.y);
        let narrow = render_to_text(&ui, 80, 24);
        assert!(narrow.contains("Esc close"));
    }

    #[test]
    fn narrow_header_drops_chips_and_uses_short_markers() {
        let mut ui = welcome_state();
        ui.push(TranscriptItem::new(ItemKind::User, None, "Hello there"));
        ui.push(TranscriptItem::new(ItemKind::Assistant, None, "Hi"));
        let text = render_to_text(&ui, 64, 24);
        assert!(text.contains("AUREL"));
        assert!(!text.contains("ollama"));
        assert!(text.contains("Y"));
        assert!(text.contains("A"));
    }

    fn model_row_text(
        model: &crate::frame_model::FrameModel,
        y: u16,
        x: u16,
        width: u16,
    ) -> String {
        let mut out = String::new();
        for cx in x..x.saturating_add(width) {
            out.push_str(&model.cell(cx, y).symbol);
        }
        out
    }

    fn reversed_cells(model: &crate::frame_model::FrameModel, rect: Rect) -> Vec<(u16, u16)> {
        use ratatui::style::Modifier;
        let mut out = Vec::new();
        for y in rect.y..rect.y.saturating_add(rect.height) {
            for x in rect.x..rect.x.saturating_add(rect.width) {
                if model.cell(x, y).modifier.contains(Modifier::REVERSED) {
                    out.push((x, y));
                }
            }
        }
        out
    }

    #[test]
    fn input_box_draws_placeholder_cursor_and_typed_text_in_separate_cells() {
        for (width, height) in [(80, 24), (190, 50)] {
            let mut ui = UiState::new(Theme::obsidian());
            ui.project_name = "acme".into();
            ui.branch = "main".into();
            ui.model = "qwen2.5-coder".into();
            ui.provider = "ollama".into();
            ui.session_short = "6ed52547".into();
            ui.push(TranscriptItem::new(ItemKind::Welcome, None, "welcome"));
            let layout = layout_areas(&ui, width, height);
            let geom = input_geometry(layout.input).unwrap();

            let model = compose_frame(&ui, width, height);
            assert_eq!(model.overlaps(), 0, "empty input at {width}x{height}");
            let cursor = reversed_cells(&model, layout.input);
            assert_eq!(cursor.len(), 1, "empty input needs one cursor cell");
            assert_eq!(cursor[0], (geom.text_x, geom.first_row_y));
            assert_eq!(model.cell(cursor[0].0, cursor[0].1).symbol, " ");
            let row = model_row_text(
                &model,
                geom.first_row_y,
                geom.text_x,
                layout.input.width.saturating_sub(6),
            );
            assert!(
                row.starts_with(" Ask Aurel to inspect"),
                "placeholder starts after the cursor: {row:?}"
            );
            assert_eq!(model.text_write_count(geom.text_x, geom.first_row_y), 1);
            assert_eq!(model.text_write_count(geom.text_x + 1, geom.first_row_y), 1);

            for (text, cursor, expected_symbol, offset) in [
                ("hello", 5usize, " ", 5u16),
                ("hello", 0, "h", 0),
                ("hello", 2, "l", 2),
            ] {
                ui.input = text.into();
                ui.cursor = cursor;
                let model = compose_frame(&ui, width, height);
                assert_eq!(model.overlaps(), 0, "typed input {text:?} cursor {cursor}");
                let reversed = reversed_cells(&model, layout.input);
                assert_eq!(reversed.len(), 1, "one cursor cell for {text:?}@{cursor}");
                assert_eq!(reversed[0], (geom.text_x + offset, geom.first_row_y));
                assert_eq!(
                    model.cell(reversed[0].0, reversed[0].1).symbol,
                    expected_symbol
                );
                assert_eq!(model.text_write_count(reversed[0].0, reversed[0].1), 1);
                let row = model_row_text(&model, geom.first_row_y, geom.text_x, 12);
                assert!(
                    row.starts_with("hello"),
                    "typed text stays intact at cursor {cursor}: {row:?}"
                );
                assert!(
                    !row.contains("Ask Aurel"),
                    "placeholder must disappear when typing"
                );
            }

            ui.input = "x".repeat(240);
            ui.cursor = ui.input.len();
            let model = compose_frame(&ui, width, height);
            assert_eq!(model.overlaps(), 0);
            let reversed = reversed_cells(&model, layout.input);
            assert_eq!(reversed.len(), 1, "long input keeps one visible cursor");
            let (cx, cy) = reversed[0];
            assert!(cx >= geom.text_x && cx < geom.text_x + geom.text_width as u16);
            assert!(cy >= geom.first_row_y && cy < geom.first_row_y + geom.rows);
            assert_eq!(model.text_write_count(cx, cy), 1);
            let row = model_row_text(
                &model,
                geom.first_row_y,
                geom.text_x,
                geom.text_width as u16,
            );
            assert!(row.contains('x'));
            assert!(row.contains('…'));

            ui.input = "x".repeat(240);
            ui.cursor = 120;
            let model = compose_frame(&ui, width, height);
            assert_eq!(model.overlaps(), 0);
            let reversed = reversed_cells(&model, layout.input);
            assert_eq!(
                reversed.len(),
                1,
                "long input cursor in the middle stays visible"
            );
            assert_eq!(model.cell(reversed[0].0, reversed[0].1).symbol, "x");

            ui.input = "line one\nline two".into();
            ui.cursor = ui.input.len();
            let layout = layout_areas(&ui, width, height);
            let geom = input_geometry(layout.input).unwrap();
            let model = compose_frame(&ui, width, height);
            assert_eq!(model.overlaps(), 0);
            let reversed = reversed_cells(&model, layout.input);
            assert_eq!(reversed.len(), 1);
            assert_eq!(reversed[0], (geom.text_x + 8, geom.first_row_y + 1));
            let first = model_row_text(&model, geom.first_row_y, geom.text_x, 8);
            let second = model_row_text(&model, geom.first_row_y + 1, geom.text_x, 8);
            assert!(first.starts_with("line one"));
            assert!(second.starts_with("line two"));
        }
    }

    #[test]
    fn input_line_layout_keeps_cursor_visible_and_never_duplicates_cells() {
        let cells = layout_input_line("hello", Some(2), 20);
        assert_eq!(cells.len(), 5);
        assert_eq!(cells.iter().filter(|c| c.cursor).count(), 1);
        assert_eq!(cells[2].symbol, "l");
        let empty = layout_input_line("", Some(0), 20);
        assert_eq!(empty.len(), 1);
        assert!(empty[0].cursor);
        assert_eq!(empty[0].symbol, " ");
        let end = layout_input_line("abc", Some(3), 20);
        assert_eq!(end.len(), 4);
        assert!(end[3].cursor);
        let long = layout_input_line(&"x".repeat(200), Some(100), 40);
        assert!(long.iter().any(|c| c.cursor));
        assert!(long.iter().filter(|c| c.cursor).all(|c| c.symbol == "x"));
        assert!(long.len() <= 40);
    }

    #[test]
    fn welcome_hero_is_centred_and_fits_at_every_size() {
        for (width, height) in [(80, 24), (120, 40), (160, 50), (190, 50)] {
            let ui = welcome_state();
            let layout = layout_areas(&ui, width, height);
            let model = compose_frame(&ui, width, height);
            assert_eq!(model.overlaps(), 0, "welcome overlaps at {width}x{height}");
            let conv = layout.conversation;
            let theme = &ui.theme;
            let mut min_x = u16::MAX;
            let mut max_x = 0u16;
            let mut min_y = u16::MAX;
            let mut max_y = 0u16;
            for y in conv.y..conv.y + conv.height {
                for x in conv.x..conv.x + conv.width {
                    let cell = model.cell(x, y);
                    let painted = !cell.symbol.trim().is_empty() || cell.bg != Some(theme.bg);
                    if painted {
                        min_x = min_x.min(x);
                        max_x = max_x.max(x);
                        min_y = min_y.min(y);
                        max_y = max_y.max(y);
                    }
                }
            }
            assert!(
                min_x <= max_x && min_y <= max_y,
                "hero must draw at {width}x{height}"
            );
            assert!(min_x >= conv.x && max_x < conv.x + conv.width);
            assert!(min_y >= conv.y && max_y < conv.y + conv.height);
            let bbox_center_x2 = min_x as i32 + max_x as i32;
            let conv_center_x2 = 2 * conv.x as i32 + conv.width as i32 - 1;
            let bbox_center_y2 = min_y as i32 + max_y as i32;
            let conv_center_y2 = 2 * conv.y as i32 + conv.height as i32 - 1;
            assert!(
                (bbox_center_x2 - conv_center_x2).abs() <= 2,
                "hero horizontal centre at {width}x{height}: {min_x}..{max_x} in {conv:?}"
            );
            assert!(
                (bbox_center_y2 - conv_center_y2).abs() <= 2,
                "hero vertical centre at {width}x{height}: {min_y}..{max_y} in {conv:?}"
            );
            assert!(max_x - min_x < 78);
            let text = render_to_text(&ui, width, height);
            for needle in [
                "AI ENGINEERING RUNTIME",
                "Welcome back.",
                "What are we building today?",
                "Project: acme",
                "Branch: feature/auth",
                "Model: qwen2.5-coder",
                "Provider: ollama",
                "explain this codebase",
                "find and fix a bug",
                "/plan add tests",
            ] {
                assert!(
                    text.contains(needle),
                    "missing {needle:?} at {width}x{height}"
                );
            }
            for line in text.lines() {
                let trimmed = line.trim_start();
                assert!(
                    !trimmed.starts_with('·') && !trimmed.starts_with('.'),
                    "lone dot at line start: {line:?}"
                );
            }
        }
    }

    #[test]
    fn header_chips_have_their_own_chip_surface_and_padding() {
        let ui = welcome_state();
        let theme = &ui.theme;
        let line = header_line(&ui, 170);
        let chips: Vec<&Span<'static>> = line
            .spans
            .iter()
            .filter(|span| span.style.bg == Some(theme.chip_bg))
            .collect();
        assert_eq!(chips.len(), 4, "project, branch, model and provider chips");
        let contents: Vec<&str> = chips.iter().map(|span| span.content.as_ref()).collect();
        for (needle, index) in [
            ("acme", 0usize),
            ("feature/auth", 1),
            ("qwen2.5-coder", 2),
            ("ollama", 3),
        ] {
            let text = contents[index];
            assert!(
                text.starts_with(' ') && text.ends_with(' '),
                "chip lacks padding: {text:?}"
            );
            assert!(text.contains(needle));
        }
        let colors: std::collections::HashSet<String> = chips
            .iter()
            .map(|span| format!("{:?}", span.style.fg))
            .collect();
        assert!(colors.len() >= 3, "chips should not all share one style");
        let narrow = header_line(&ui, 80);
        let narrow_chips = narrow
            .spans
            .iter()
            .filter(|span| span.style.bg == Some(theme.chip_bg))
            .count();
        assert_eq!(narrow_chips, 2);
        let line = header_line(&ui, 170);
        assert!(line.spans[0].style.fg == Some(theme.accent));
        assert!(line.spans[0].style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn roles_have_distinct_surfaces_and_notice_lives_above_the_input() {
        let mut ui = welcome_state();
        ui.notice = Some("Session 6ed52547 · previous session saved".into());
        let (width, height) = (120, 40);
        let layout = layout_areas(&ui, width, height);
        let theme = &ui.theme;
        let model = compose_frame(&ui, width, height);
        assert_eq!(model.overlaps(), 0);
        assert_eq!(layout.notice.height, 1);
        assert_eq!(layout.input.y, layout.notice.y + 1);
        assert!(layout.notice.y < layout.input.y);
        let notice_row = model_row_text(
            &model,
            layout.notice.y,
            layout.notice.x,
            layout.notice.width,
        );
        assert!(notice_row.contains("Session 6ed52547 · previous session saved"));
        let conversation_text: String = (layout.conversation.y
            ..layout.conversation.y + layout.conversation.height)
            .map(|y| model_row_text(&model, y, layout.conversation.x, layout.conversation.width))
            .collect();
        assert!(!conversation_text.contains("previous session saved"));
        assert_eq!(model.cell(0, 0).bg, Some(theme.header_bg));
        assert_eq!(model.cell(0, layout.status.y).bg, Some(theme.status_bg));
        let geom = input_geometry(layout.input).unwrap();
        assert_eq!(
            model.cell(layout.input.x, layout.input.y).fg,
            Some(theme.accent)
        );
        assert_eq!(
            model.cell(geom.text_x, geom.first_row_y).bg,
            Some(theme.panel)
        );
        assert_eq!(
            model.cell(layout.conversation.x, layout.conversation.y).bg,
            Some(theme.bg)
        );
        let surfaces = [theme.header_bg, theme.status_bg, theme.panel, theme.bg];
        for (i, a) in surfaces.iter().enumerate() {
            for b in surfaces.iter().skip(i + 1) {
                assert_ne!(a, b, "role surfaces must be distinct");
            }
        }
    }
}
