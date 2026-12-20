//! Pure rendering for the AUREL TUI. `render` takes a `UiState` snapshot and a
//! Ratatui frame, which keeps layout, scrolling and snapshots testable without
//! a real terminal.

use crate::theme::Theme;
use aurel_protocol::{
    AgentState, ExecutionMode, PermissionClass, PermissionRequest, Plan, PlanStepStatus, TokenUsage,
};
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use ratatui::Frame;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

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
    pub input: Rect,
    pub hint: Rect,
    pub status: Rect,
}

/// Height of the input box, growing to three text rows for multiline input.
pub fn input_box_height(ui: &UiState) -> u16 {
    let lines = ui.input.split('\n').count().clamp(1, 3) as u16;
    lines + 2
}

pub fn layout_areas(ui: &UiState, width: u16, height: u16) -> LayoutAreas {
    let margin = if width >= 24 { 1u16 } else { 0 };
    let inner_x = margin;
    let inner_w = width.saturating_sub(margin * 2).max(1);
    let max_input = height.saturating_sub(5).max(3);
    let input_h = input_box_height(ui).min(max_input).min(height);
    let fixed = 2u16
        .saturating_add(input_h)
        .saturating_add(1)
        .saturating_add(1);
    let body_h = if fixed < height { height - fixed } else { 1 };
    let header = Rect::new(inner_x, 0, inner_w, 2.min(height));
    let body = Rect::new(inner_x, header.height, inner_w, body_h);
    let input_y = body.y.saturating_add(body.height);
    let input = Rect::new(inner_x, input_y, inner_w, input_h);
    let hint = Rect::new(inner_x, input_y.saturating_add(input_h), inner_w, 1);
    let status = Rect::new(
        inner_x,
        hint.y.saturating_add(1).min(height.saturating_sub(1)),
        inner_w,
        1,
    );

    let mut conversation = body;
    let mut region_panel = None;
    let mut prompt = None;

    if let Some(permission) = &ui.permission {
        let prompt_h = permission_panel_height(permission, body.width, body.height);
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(1), Constraint::Length(prompt_h)])
            .split(body);
        conversation = split[0];
        prompt = Some(split[1]);
    } else if let Some(plan) = &ui.plan {
        let prompt_h = plan_panel_height(plan, body.width, body.height);
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(1), Constraint::Length(prompt_h)])
            .split(body);
        conversation = split[0];
        prompt = Some(split[1]);
    } else if ui.panel.is_some() {
        if body.width >= 104 {
            let panel_w = ((body.width as f32 * 0.36) as u16)
                .clamp(36, 56)
                .min(body.width.saturating_sub(40))
                .max(28);
            let split = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Min(36), Constraint::Length(panel_w)])
                .split(body);
            conversation = split[0];
            region_panel = Some(split[1]);
        } else {
            let panel_h = ((body.height as f32 * 0.55) as u16)
                .clamp(8, 16)
                .min(body.height.saturating_sub(3))
                .max(3);
            let split = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Min(1), Constraint::Length(panel_h)])
                .split(body);
            conversation = split[0];
            region_panel = Some(split[1]);
        }
    }

    LayoutAreas {
        header,
        body,
        conversation,
        region_panel,
        prompt,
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

/// Render one frame.
pub fn render(frame: &mut Frame, ui: &UiState) {
    let area = frame.area();
    frame.render_widget(
        Block::default().style(Style::default().bg(ui.theme.bg).fg(ui.theme.text)),
        area,
    );
    if area.width < 20 || area.height < 8 {
        let lines = vec![
            Line::from(Span::styled(
                "AUREL",
                Style::default()
                    .fg(ui.theme.accent)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                "TOO SMALL",
                Style::default().fg(ui.theme.warning),
            )),
        ];
        frame.render_widget(Paragraph::new(Text::from(lines)), area);
        return;
    }

    let layout = layout_areas(ui, area.width, area.height);
    render_header(frame, layout.header, ui);
    render_conversation(frame, layout.conversation, ui);
    if let Some(prompt_area) = layout.prompt {
        if let Some(permission) = &ui.permission {
            render_permission(frame, prompt_area, permission, ui);
        } else if let Some(plan) = &ui.plan {
            render_plan(frame, prompt_area, plan, ui);
        }
    } else if let (Some(panel_area), Some(panel)) = (layout.region_panel, &ui.panel) {
        render_panel(frame, panel_area, panel, ui);
    }
    render_input(frame, layout.input, ui);
    render_hint(frame, layout.hint, ui);
    render_status(frame, layout.status, ui);
    if ui.picker.is_some() {
        render_picker(frame, layout.body, ui);
    } else {
        render_slash_menu(frame, layout, ui);
    }
}

fn render_header(frame: &mut Frame, area: Rect, ui: &UiState) {
    let theme = &ui.theme;
    let block = Block::default()
        .borders(Borders::BOTTOM)
        .border_style(Style::default().fg(theme.border))
        .style(Style::default().bg(theme.panel).fg(theme.text));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let content = shrink_rect(inner, 1, 0);
    let line = header_line(ui, content.width as usize);
    frame.render_widget(Paragraph::new(line), content);
}

fn header_line(ui: &UiState, width: usize) -> Line<'static> {
    let theme = &ui.theme;
    let mut spans: Vec<Span<'static>> = vec![
        Span::styled(
            "AUREL",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" v{VERSION}"), Style::default().fg(theme.muted)),
    ];
    let chip = |value: &str, accent: bool| -> Vec<Span<'static>> {
        vec![
            Span::raw("  "),
            Span::styled(
                format!(" {} ", middle_truncate(value, 26)),
                Style::default()
                    .fg(if accent { theme.text } else { theme.muted })
                    .bg(theme.bg)
                    .add_modifier(if accent {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
        ]
    };
    let remaining = width.saturating_sub(spans_width(&spans));
    if width >= 70 {
        spans.extend(chip(&ui.project_name, true));
        let used = spans_width(&spans);
        if width >= 70 && used + 8 < width && !ui.branch.is_empty() {
            spans.extend(chip(&ui.branch, false));
        }
        if width >= 90 {
            let used = spans_width(&spans);
            if used + 8 < width && !ui.model.is_empty() {
                spans.extend(chip(&ui.model, true));
            }
            let used = spans_width(&spans);
            if used + 8 < width && !ui.provider.is_empty() {
                spans.extend(chip(&ui.provider, false));
            }
        }
    } else if remaining > 10 && !ui.project_name.is_empty() {
        let allowed = width.saturating_sub(remaining + 2);
        spans.extend(chip(
            &middle_truncate(&ui.project_name, allowed.max(4)),
            true,
        ));
    }
    Line::from(clip_spans_with_ellipsis(spans, width))
}

fn render_status(frame: &mut Frame, area: Rect, ui: &UiState) {
    let theme = &ui.theme;
    let (word, color) = status_word(ui);
    let mut left = vec![
        Span::styled("● ", Style::default().fg(color)),
        Span::styled(
            word.to_string(),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
    ];
    if ui.turn_active {
        let glyph = match ui.spinner_tick % 4 {
            0 => "|",
            1 => "/",
            2 => "-",
            _ => "\\",
        };
        let elapsed = format!(" {} {:.1}s", glyph, ui.turn_elapsed_ms as f64 / 1000.0);
        left.push(Span::styled(elapsed, Style::default().fg(theme.muted)));
    }
    left.push(Span::raw("  "));
    let mode_color = match ui.mode {
        ExecutionMode::Plan => theme.plan,
        ExecutionMode::Approval => theme.accent,
        ExecutionMode::Auto => theme.warning,
    };
    left.push(Span::styled(
        format!(" {} ", ui.mode.label().to_ascii_uppercase()),
        Style::default()
            .fg(theme.bg)
            .bg(mode_color)
            .add_modifier(Modifier::BOLD),
    ));
    left.push(Span::styled(
        format!("  session {}", ui.session_short),
        Style::default().fg(theme.muted),
    ));
    if !ui.follow_tail {
        left.push(Span::styled(
            "  scrolled",
            Style::default().fg(theme.warning),
        ));
    }
    let right = if area.width >= 76 {
        vec![Span::styled(
            ui.usage_label(),
            Style::default().fg(theme.muted),
        )]
    } else {
        Vec::new()
    };
    let line = line_with_right(left, right, area.width as usize);
    frame.render_widget(
        Paragraph::new(line).style(Style::default().bg(theme.bg).fg(theme.text)),
        area,
    );
}

fn status_word(ui: &UiState) -> (&'static str, Color) {
    let theme = &ui.theme;
    if ui.permission.is_some() || ui.plan.is_some() {
        return ("waiting for you", theme.warning);
    }
    if ui.turn_active {
        match ui.state {
            AgentState::AwaitingApproval => ("waiting for you", theme.warning),
            AgentState::Failed => ("error", theme.danger),
            AgentState::Cancelled => ("cancelled", theme.muted),
            AgentState::WaitingForTool => ("running tool", theme.accent),
            _ => ("thinking", theme.accent),
        }
    } else if ui.state == AgentState::Failed {
        ("error", theme.danger)
    } else if ui.state == AgentState::Cancelled {
        ("cancelled", theme.muted)
    } else if ui.state == AgentState::Initializing && ui.items.is_empty() {
        ("starting", theme.muted)
    } else {
        ("idle", theme.success)
    }
}

fn render_hint(frame: &mut Frame, area: Rect, ui: &UiState) {
    let theme = &ui.theme;
    let width = area.width as usize;
    let text = if ui.permission.is_some() {
        if width >= 84 {
            "←/→ choose · 1/2/3 or y/a/n/d answer · Enter confirm · Esc deny"
        } else {
            "←→ 1-3 y/a/n · Enter · Esc deny"
        }
    } else if ui.plan.is_some() {
        if width >= 92 {
            "←/→ choose · 1 Approve · 2 Edit · 3 Reject · Enter confirm · Esc reject"
        } else {
            "←→ 1/2/3 · Enter · Esc reject"
        }
    } else if ui.panel.is_some() {
        if width >= 84 {
            "↑/↓ PgUp/PgDn scroll panel · Esc close · Ctrl+O expand last result · F1 help"
        } else {
            "↑↓ PgUp/PgDn panel · Esc close · F1 help"
        }
    } else if width >= 92 {
        "Enter send · Shift+Enter newline · ↑/↓ scroll · PgUp/PgDn page · Ctrl+O expand · F1 help · / commands"
    } else {
        "Enter send · Shift+Enter newline · PgUp/PgDn scroll · Ctrl+O expand · / help"
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            clip_with_ellipsis(text, width),
            Style::default().fg(theme.muted),
        ))),
        area,
    );
}

fn render_input(frame: &mut Frame, area: Rect, ui: &UiState) {
    let theme = &ui.theme;
    let title = if ui.permission.is_some() {
        " Prompt "
    } else if ui.plan.is_some() {
        " Plan review "
    } else if ui.turn_active {
        " Streaming · Ctrl+C cancels "
    } else {
        " Message "
    };
    let focused = !ui.turn_active && ui.permission.is_none() && ui.plan.is_none();
    let border_color = if focused { theme.accent } else { theme.border };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_color).bg(theme.panel))
        .style(Style::default().bg(theme.panel).fg(theme.text))
        .title(Span::styled(
            title,
            Style::default()
                .fg(if focused { theme.accent } else { theme.muted })
                .bg(theme.panel)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let content = shrink_rect(inner, 1, 0);
    if content.width == 0 || content.height == 0 {
        return;
    }
    let prefix_width = 2usize;
    let text_width = (content.width as usize).saturating_sub(prefix_width).max(1);
    let cursor = clamp_boundary(&ui.input, ui.cursor);
    let before = &ui.input[..cursor];
    let cursor_row = before.matches('\n').count();
    let total_rows = ui.input.split('\n').count().max(1);
    let visible_rows = content.height as usize;
    let first_row = cursor_row.saturating_sub(visible_rows.saturating_sub(1));
    let line_style = if focused {
        Style::default().fg(theme.text)
    } else {
        Style::default().fg(theme.muted)
    };
    let placeholder = if ui.permission.is_some() {
        "Answer the permission prompt above to continue..."
    } else if ui.plan.is_some() {
        "Approve, edit, or reject the plan above..."
    } else {
        "Ask Aurel to inspect, explain, or change the code..."
    };

    let lines: Vec<&str> = ui.input.split('\n').collect();
    let mut rendered: Vec<Line<'static>> = Vec::new();
    let mut cursor_position: Option<(u16, u16)> = None;
    let row_count = visible_rows.min(total_rows.saturating_sub(first_row));
    for offset in 0..row_count {
        let row = first_row + offset;
        let logical = lines.get(row).copied().unwrap_or("");
        let (visible_text, col) = if row == cursor_row {
            let before_line = before.rsplit('\n').next().unwrap_or("");
            let col_width = str_width(before_line);
            // Horizontal scroll keeps the cursor visible for long input lines.
            let mut skip = 0usize;
            let mut skipped_width = 0usize;
            if col_width > text_width {
                let mut acc = 0usize;
                for (idx, ch) in logical.char_indices() {
                    let w = char_width(ch);
                    if acc + w > col_width.saturating_sub(text_width) {
                        break;
                    }
                    acc += w;
                    skip = idx + ch.len_utf8();
                    skipped_width = acc;
                }
            }
            let shown = clip_with_ellipsis(&logical[skip..], text_width);
            (shown, col_width.saturating_sub(skipped_width))
        } else {
            (clip_with_ellipsis(logical, text_width), 0)
        };
        if ui.input.is_empty() && row == 0 {
            rendered.push(Line::from(vec![
                Span::styled(
                    "› ",
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    placeholder,
                    Style::default()
                        .fg(theme.muted)
                        .add_modifier(Modifier::ITALIC),
                ),
            ]));
            cursor_position = Some((content.x + prefix_width as u16, content.y));
            continue;
        }
        let prefix = if row == 0 {
            Span::styled(
                "› ",
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled("  ", Style::default())
        };
        if row == cursor_row {
            cursor_position = Some((
                (content.x + prefix_width as u16 + col.min(text_width) as u16)
                    .min(content.x + content.width.saturating_sub(1)),
                content.y + offset as u16,
            ));
        }
        rendered.push(Line::from(vec![
            prefix,
            Span::styled(visible_text, line_style),
        ]));
    }
    frame.render_widget(Paragraph::new(Text::from(rendered)), content);
    if focused {
        if let Some((x, y)) = cursor_position {
            frame.set_cursor_position(Position::new(x, y));
        }
    }
}

fn permission_panel_height(permission: &PermissionView, width: u16, height: u16) -> u16 {
    let text_width = (width as usize).saturating_sub(6).max(8);
    let mut lines = 1usize; // tool and permissions
    lines += wrap_line(&permission.summary, text_width).len();
    lines += wrap_line(&format!("risk: {}", permission.risk), text_width).len();
    lines += wrap_line(
        &format!("args: {}", permission.detail.as_deref().unwrap_or("(none)")),
        text_width,
    )
    .len();
    lines += 2; // options + hint
    let total = (lines + 2) as u16;
    total.min(height.saturating_sub(4).max(5)).max(5)
}

fn render_permission(frame: &mut Frame, area: Rect, permission: &PermissionView, ui: &UiState) {
    let theme = &ui.theme;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme.warning).bg(theme.panel))
        .style(Style::default().bg(theme.panel).fg(theme.text))
        .title(Span::styled(
            " Permission required ",
            Style::default()
                .fg(theme.warning)
                .bg(theme.panel)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let width = inner.width as usize;
    let text_width = width.saturating_sub(2).max(4);
    let perms = permission
        .permissions
        .iter()
        .map(|p| p.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let mut lines = vec![Line::from(vec![
        Span::styled(
            permission.tool_name.clone(),
            Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("  requires [{perms}]"),
            Style::default().fg(theme.warning),
        ),
    ])];
    for piece in wrap_line(&permission.summary, text_width) {
        lines.push(Line::from(Span::styled(
            piece,
            Style::default().fg(theme.text),
        )));
    }
    for piece in wrap_line(&format!("risk: {}", permission.risk), text_width) {
        lines.push(Line::from(Span::styled(
            piece,
            Style::default().fg(theme.warning),
        )));
    }
    for piece in wrap_line(
        &format!("args: {}", permission.detail.as_deref().unwrap_or("(none)")),
        text_width,
    ) {
        lines.push(Line::from(Span::styled(
            piece,
            Style::default().fg(theme.muted),
        )));
    }
    let mut option_spans = Vec::new();
    for (index, label) in PermissionView::option_labels().iter().enumerate() {
        let style = if index == permission.selected {
            Style::default()
                .fg(theme.bg)
                .bg(theme.warning)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.muted)
        };
        option_spans.push(Span::styled(format!(" {label} "), style));
        option_spans.push(Span::raw(" "));
    }
    lines.push(Line::from(option_spans));
    lines.push(Line::from(Span::styled(
        clip_with_ellipsis(
            "←/→ choose · Enter confirms · Esc denies · y allow session · a allow project · n/d deny",
            text_width,
        ),
        Style::default().fg(theme.muted),
    )));
    let content = shrink_rect(inner, 1, 0);
    frame.render_widget(Paragraph::new(Text::from(lines)), content);
}

fn plan_panel_height(plan: &PlanView, width: u16, height: u16) -> u16 {
    let text_width = (width as usize).saturating_sub(8).max(8);
    let mut lines = 1usize;
    if !plan.summary.trim().is_empty() {
        lines += wrap_line(plan.summary.trim(), text_width).len();
    }
    for step in &plan.steps {
        lines += 1;
        let detail = format!(
            "files: {} | why: {} | done: {}",
            if step.files.trim().is_empty() {
                "(no files)"
            } else {
                step.files.trim()
            },
            step.rationale.trim(),
            step.done_check.trim()
        );
        lines += wrap_line(&detail, text_width).len();
    }
    if plan.more_steps > 0 {
        lines += 1;
    }
    lines += 2; // options + hint
    let total = (lines + 2) as u16;
    total.min(height.saturating_sub(4).max(6)).max(6)
}

pub fn step_icon(status: PlanStepStatus) -> &'static str {
    match status {
        PlanStepStatus::Pending => "[ ]",
        PlanStepStatus::InProgress => "[~]",
        PlanStepStatus::Done => "[x]",
        PlanStepStatus::Failed => "[!]",
        PlanStepStatus::Skipped => "[-]",
    }
}

fn render_plan(frame: &mut Frame, area: Rect, plan: &PlanView, ui: &UiState) {
    let theme = &ui.theme;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme.plan).bg(theme.panel))
        .style(Style::default().bg(theme.panel).fg(theme.text))
        .title(Span::styled(
            " Plan approval required ",
            Style::default()
                .fg(theme.plan)
                .bg(theme.panel)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let content = shrink_rect(inner, 1, 0);
    let text_width = (content.width as usize).saturating_sub(2).max(4);
    let mut lines = vec![Line::from(vec![
        Span::styled(
            plan.title.clone(),
            Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
        ),
        Span::styled("  awaiting approval", Style::default().fg(theme.plan)),
    ])];
    if !plan.summary.trim().is_empty() {
        for piece in wrap_line(plan.summary.trim(), text_width) {
            lines.push(Line::from(Span::styled(
                piece,
                Style::default().fg(theme.muted),
            )));
        }
    }
    for (index, step) in plan.steps.iter().enumerate() {
        let status_color = match step.status {
            PlanStepStatus::Done => theme.success,
            PlanStepStatus::Failed => theme.danger,
            PlanStepStatus::InProgress => theme.accent,
            _ => theme.muted,
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!("{} {} ", step_icon(step.status), index + 1),
                Style::default().fg(status_color),
            ),
            Span::styled(
                middle_truncate(&step.title, text_width.saturating_sub(8)),
                Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
            ),
        ]));
        let detail = format!(
            "files: {} | why: {} | done: {}",
            if step.files.trim().is_empty() {
                "(no files)"
            } else {
                step.files.trim()
            },
            step.rationale.trim(),
            step.done_check.trim()
        );
        for piece in wrap_line(&detail, text_width) {
            lines.push(Line::from(Span::styled(
                format!("  {piece}"),
                Style::default().fg(theme.muted),
            )));
        }
    }
    if plan.more_steps > 0 {
        lines.push(Line::from(Span::styled(
            format!("... and {} more step(s) in the transcript", plan.more_steps),
            Style::default().fg(theme.muted),
        )));
    }
    let mut option_spans = Vec::new();
    for (index, label) in PlanView::option_labels().iter().enumerate() {
        let style = if index == plan.selected {
            Style::default()
                .fg(theme.bg)
                .bg(theme.plan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.muted)
        };
        option_spans.push(Span::styled(format!(" {label} "), style));
        option_spans.push(Span::raw(" "));
    }
    lines.push(Line::from(option_spans));
    lines.push(Line::from(Span::styled(
        clip_with_ellipsis(
            "←/→ choose · Enter confirms · Esc rejects · 2 stops execution so you can request changes",
            (content.width as usize).max(1),
        ),
        Style::default().fg(theme.muted),
    )));
    frame.render_widget(Paragraph::new(Text::from(lines)), content);
}

fn render_conversation(frame: &mut Frame, area: Rect, ui: &UiState) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let width = area.width as usize;
    let lines = build_transcript_lines(ui, width);
    let metrics = scroll_metrics(
        lines.len(),
        area.height as usize,
        ui.follow_tail,
        ui.scroll_top,
    );
    let visible: Vec<Line<'static>> = lines
        .into_iter()
        .skip(metrics.top)
        .take(metrics.viewport)
        .collect();
    let content_area = Rect::new(area.x, area.y, area.width, metrics.viewport as u16);
    frame.render_widget(Paragraph::new(Text::from(visible)), content_area);
    if !ui.follow_tail {
        let hint = if metrics.lines_below == 0 {
            "↓ End: jump to the tail".to_string()
        } else if metrics.lines_below == 1 {
            "↓ 1 new line below · End: jump to the tail".to_string()
        } else {
            format!(
                "↓ {} new lines below · End: jump to the tail",
                metrics.lines_below
            )
        };
        let hint_area = Rect::new(
            area.x,
            area.y + area.height.saturating_sub(1),
            area.width,
            1,
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                hint,
                Style::default()
                    .fg(ui.theme.warning)
                    .bg(ui.theme.panel)
                    .add_modifier(Modifier::BOLD),
            ))),
            hint_area,
        );
    }
}

pub fn panel_inner_width(rect: Rect) -> usize {
    (rect.width as usize).saturating_sub(4).max(4)
}

pub fn panel_inner_height(rect: Rect) -> usize {
    (rect.height as usize).saturating_sub(2).max(1)
}

/// Wrap and style panel content for the given inner width.
pub fn panel_content_lines(panel: &PanelState, width: usize) -> Vec<Line<'static>> {
    let theme = Theme::obsidian();
    panel_content_lines_themed(panel, width, &theme)
}

/// Wrap and style panel content using the active theme.
pub fn panel_content_lines_themed(
    panel: &PanelState,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    if panel.body.is_empty() {
        out.push(Line::from(Span::styled(
            "(empty)",
            Style::default().fg(theme.muted),
        )));
        return out;
    }
    for logical in panel.body.split('\n') {
        let style = match panel.kind {
            PanelKind::Diff => diff_line_style(logical, theme),
            PanelKind::Plan => plan_body_style(logical, theme),
            PanelKind::Context => {
                if logical.contains("[truncated]") {
                    Style::default().fg(theme.warning)
                } else if logical.trim_start().starts_with("sections:") {
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.text)
                }
            }
            PanelKind::Memory => {
                if logical.starts_with("no file yet") || logical.contains("persistent_memory: no") {
                    Style::default().fg(theme.warning)
                } else {
                    Style::default().fg(theme.text)
                }
            }
            PanelKind::Git => {
                if logical.starts_with("##") {
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD)
                } else if logical.starts_with('?') || logical.starts_with("??") {
                    Style::default().fg(theme.warning)
                } else {
                    Style::default().fg(theme.text)
                }
            }
            PanelKind::Help => {
                if logical.trim_start().starts_with('/') {
                    Style::default().fg(theme.accent)
                } else if logical.ends_with(':') {
                    Style::default().fg(theme.plan).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.text)
                }
            }
            _ => Style::default().fg(theme.text),
        };
        for piece in wrap_line(logical, width) {
            out.push(Line::from(Span::styled(piece, style)));
        }
    }
    out
}

fn plan_body_style(line: &str, theme: &Theme) -> Style {
    if line.contains("[done]") || line.contains("[x]") {
        Style::default().fg(theme.success)
    } else if line.contains("[in_progress]") || line.contains("[~]") {
        Style::default().fg(theme.accent)
    } else if line.contains("[failed]") || line.contains("[!]") {
        Style::default().fg(theme.danger)
    } else if line.starts_with("Plan:") {
        Style::default().fg(theme.plan).add_modifier(Modifier::BOLD)
    } else if line.trim_start().starts_with("files:") {
        Style::default().fg(theme.muted)
    } else {
        Style::default().fg(theme.text)
    }
}

fn render_panel(frame: &mut Frame, area: Rect, panel: &PanelState, ui: &UiState) {
    let theme = &ui.theme;
    let border = match panel.kind {
        PanelKind::Plan => theme.plan,
        PanelKind::Diff => theme.accent,
        _ => theme.border,
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border).bg(theme.panel))
        .style(Style::default().bg(theme.panel).fg(theme.text))
        .title(Span::styled(
            format!(
                " {} ",
                middle_truncate(&panel.title, area.width.saturating_sub(4) as usize)
            ),
            Style::default()
                .fg(theme.accent)
                .bg(theme.panel)
                .add_modifier(Modifier::BOLD),
        ))
        .title_bottom(Line::from(Span::styled(
            " Esc close · ↑↓ PgUp/PgDn scroll ",
            Style::default().fg(theme.muted).bg(theme.panel),
        )));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let content = shrink_rect(inner, 1, 0);
    if content.width == 0 || content.height == 0 {
        return;
    }
    let lines = panel_content_lines_themed(panel, content.width as usize, theme);
    let max_scroll = lines.len().saturating_sub(content.height as usize);
    let scroll = panel.scroll.min(max_scroll);
    let visible: Vec<Line<'static>> = lines
        .into_iter()
        .skip(scroll)
        .take(content.height as usize)
        .collect();
    frame.render_widget(Paragraph::new(Text::from(visible)), content);
}

fn render_picker(frame: &mut Frame, body: Rect, ui: &UiState) {
    let theme = &ui.theme;
    let picker = match &ui.picker {
        Some(picker) => picker,
        None => return,
    };
    let width = body.width.clamp(20, 64);
    let height = (PanelKind::PICKER.len() as u16 + 4).min(body.height.max(6));
    let x = body.x + body.width.saturating_sub(width) / 2;
    let y = body.y + body.height.saturating_sub(height) / 2;
    let area = Rect::new(x, y, width, height);
    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme.accent).bg(theme.panel))
        .style(Style::default().bg(theme.panel).fg(theme.text))
        .title(Span::styled(
            " Panels ",
            Style::default()
                .fg(theme.accent)
                .bg(theme.panel)
                .add_modifier(Modifier::BOLD),
        ))
        .title_bottom(Line::from(Span::styled(
            " ↑↓ choose · Enter open · Esc close ",
            Style::default().fg(theme.muted).bg(theme.panel),
        )));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let content = shrink_rect(inner, 1, 0);
    let mut lines = Vec::new();
    let text_width = (content.width as usize).saturating_sub(2).max(8);
    for (index, kind) in PanelKind::PICKER.iter().enumerate() {
        let selected = index == picker.selected.min(PanelKind::PICKER.len() - 1);
        let style = if selected {
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.text)
        };
        let label = format!(
            "{} {}  {}",
            if selected { "›" } else { " " },
            kind.picker_label(),
            kind.picker_description()
        );
        lines.push(Line::from(Span::styled(
            clip_with_ellipsis(&label, text_width),
            style,
        )));
    }
    frame.render_widget(Paragraph::new(Text::from(lines)), content);
}

fn render_slash_menu(frame: &mut Frame, layout: LayoutAreas, ui: &UiState) {
    let matches = slash_matches(&ui.input);
    if matches.is_empty() || ui.permission.is_some() || ui.plan.is_some() || ui.picker.is_some() {
        return;
    }
    let theme = &ui.theme;
    let max_rows = 6usize;
    let visible_count = matches.len().min(max_rows);
    let selected = ui.slash_index.min(matches.len() - 1);
    let start = selected
        .saturating_sub(visible_count.saturating_sub(1))
        .min(matches.len().saturating_sub(visible_count));
    let area_width = layout.input.width.clamp(24, 64);
    let height = (visible_count as u16 + 2).min(layout.body.height.max(4));
    let x = layout.input.x;
    let y = layout.input.y.saturating_sub(height).max(layout.body.y);
    let area = Rect::new(x, y, area_width, height);
    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme.border).bg(theme.panel))
        .style(Style::default().bg(theme.panel).fg(theme.text))
        .title(Span::styled(
            " Commands ",
            Style::default()
                .fg(theme.accent)
                .bg(theme.panel)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let content = shrink_rect(inner, 1, 0);
    let text_width = (content.width as usize).saturating_sub(2).max(8);
    let mut lines = Vec::new();
    for (offset, command) in matches.iter().skip(start).take(visible_count).enumerate() {
        let index = start + offset;
        let is_selected = index == selected;
        let style = if is_selected {
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.text)
        };
        let desc_style = if is_selected {
            Style::default().fg(theme.text)
        } else {
            Style::default().fg(theme.muted)
        };
        let name = format!(
            "{} {:<13}",
            if is_selected { "›" } else { " " },
            command.name
        );
        let remaining = text_width.saturating_sub(str_width(&name) + 1);
        lines.push(Line::from(vec![
            Span::styled(name, style),
            Span::styled(
                clip_with_ellipsis(command.description, remaining),
                desc_style,
            ),
        ]));
    }
    frame.render_widget(Paragraph::new(Text::from(lines)), content);
}

fn diff_line_style(line: &str, theme: &Theme) -> Style {
    if line.starts_with("+++") || line.starts_with("---") {
        Style::default()
            .fg(theme.muted)
            .add_modifier(Modifier::BOLD)
    } else if line.starts_with('+') {
        Style::default().fg(theme.success)
    } else if line.starts_with('-') {
        Style::default().fg(theme.danger)
    } else if line.starts_with("@@") {
        Style::default().fg(theme.accent)
    } else if line.starts_with('[') {
        Style::default().fg(theme.warning)
    } else {
        Style::default().fg(theme.text)
    }
}

/// Build wrapped, styled transcript lines for the given width.
pub fn build_transcript_lines(ui: &UiState, width: usize) -> Vec<Line<'static>> {
    let theme = &ui.theme;
    let width = width.max(8);
    let compact = width < 70;
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut previous: Option<ItemKind> = None;
    for (index, item) in ui.items.iter().enumerate() {
        let next_kind = ui.items.get(index + 1).map(|next| next.kind);
        let current = item.kind;
        let compact_line = matches!(
            current,
            ItemKind::System | ItemKind::Warning | ItemKind::Permission
        );
        if let Some(prev) = previous {
            let suppress = compact_line
                || prev == ItemKind::System
                || prev == ItemKind::Warning
                || prev == ItemKind::Permission
                || (prev == ItemKind::Tool
                    && matches!(current, ItemKind::Result { .. } | ItemKind::Tool))
                || (matches!(prev, ItemKind::Result { .. }) && current == ItemKind::Tool);
            if !suppress {
                out.push(Line::from(""));
            }
        }
        if item.kind == ItemKind::Welcome {
            push_welcome_lines(&mut out, &item.body, theme, width, compact);
            previous = Some(current);
            continue;
        }
        match item.kind {
            ItemKind::User => push_user(&mut out, item, theme, width, compact),
            ItemKind::Assistant => push_assistant(&mut out, item, theme, width, compact),
            ItemKind::Plan => push_plan_box(&mut out, item, theme, width),
            ItemKind::Diff => push_diff(&mut out, item, theme, width, compact),
            ItemKind::Tool => push_tool(&mut out, item, next_kind, theme, width, compact),
            ItemKind::Result { error } => push_result(&mut out, item, error, theme, width),
            ItemKind::Permission => {
                let label = if compact { "P" } else { "Permission" };
                let title = item.title.as_deref().unwrap_or("");
                let body = one_line(&item.body);
                let text = format!("· {label}  {title}  {body}");
                out.push(Line::from(Span::styled(
                    clip_with_ellipsis(&text, width),
                    Style::default().fg(theme.warning),
                )));
            }
            ItemKind::Error => {
                let label = if compact { "!" } else { "Error" };
                out.push(Line::from(vec![
                    Span::styled("▌ ", Style::default().fg(theme.danger)),
                    Span::styled(
                        label,
                        Style::default()
                            .fg(theme.danger)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]));
                for logical in item.body.split('\n') {
                    for piece in wrap_line(logical, width.saturating_sub(2)) {
                        out.push(Line::from(Span::styled(
                            format!("▌ {piece}"),
                            Style::default().fg(theme.danger),
                        )));
                    }
                }
            }
            ItemKind::Warning => {
                let label = if compact { "N" } else { "Notice" };
                let mut body_lines = item.body.split('\n');
                let first = body_lines.next().unwrap_or("");
                let text = format!("· {label}  {first}");
                let style = Style::default().fg(theme.warning);
                for piece in wrap_line(&text, width) {
                    out.push(Line::from(Span::styled(piece, style)));
                }
                for logical in body_lines {
                    for piece in wrap_line(logical, width.saturating_sub(4)) {
                        out.push(Line::from(Span::styled(
                            format!("    {piece}"),
                            Style::default().fg(theme.muted),
                        )));
                    }
                }
            }
            ItemKind::Verification => {
                let label = if compact { "V" } else { "Verification" };
                out.push(Line::from(vec![
                    Span::styled("[ok] ", Style::default().fg(theme.success)),
                    Span::styled(
                        label,
                        Style::default()
                            .fg(theme.success)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        item.title
                            .as_deref()
                            .filter(|t| !t.is_empty())
                            .map(|t| format!("  {t}"))
                            .unwrap_or_default(),
                        Style::default().fg(theme.muted),
                    ),
                ]));
                for logical in item.body.split('\n') {
                    for piece in wrap_line(logical, width.saturating_sub(2)) {
                        out.push(Line::from(Span::styled(
                            format!("  {piece}"),
                            Style::default().fg(theme.text),
                        )));
                    }
                }
            }
            ItemKind::System => {
                let title = item.title.as_deref().unwrap_or("").to_ascii_lowercase();
                let mut body_lines = item.body.split('\n');
                let first = body_lines.next().unwrap_or("");
                let text = if title.is_empty() {
                    format!("· {first}")
                } else {
                    format!("· {title}  {first}")
                };
                for piece in wrap_line(&text, width) {
                    out.push(Line::from(Span::styled(
                        piece,
                        Style::default().fg(theme.muted),
                    )));
                }
                for logical in body_lines {
                    for piece in wrap_line(logical, width.saturating_sub(4)) {
                        out.push(Line::from(Span::styled(
                            format!("    {piece}"),
                            Style::default().fg(theme.muted),
                        )));
                    }
                }
            }
            ItemKind::Welcome => unreachable!(),
        }
        previous = Some(current);
    }
    if out.is_empty() {
        out.push(Line::from(Span::styled(
            "AUREL  ready",
            Style::default().fg(theme.accent),
        )));
    }
    out
}

fn push_user(
    out: &mut Vec<Line<'static>>,
    item: &TranscriptItem,
    theme: &Theme,
    width: usize,
    compact: bool,
) {
    let label = if compact { "Y" } else { "You" };
    out.push(Line::from(vec![
        Span::styled("▌ ", Style::default().fg(theme.user)),
        Span::styled(
            label,
            Style::default().fg(theme.user).add_modifier(Modifier::BOLD),
        ),
    ]));
    for logical in item.body.split('\n') {
        for piece in wrap_line(logical, width.saturating_sub(2)) {
            out.push(Line::from(Span::styled(
                format!("  {piece}"),
                Style::default().fg(theme.text),
            )));
        }
    }
}

fn push_assistant(
    out: &mut Vec<Line<'static>>,
    item: &TranscriptItem,
    theme: &Theme,
    width: usize,
    compact: bool,
) {
    let label = if compact { "A" } else { "Aurel" };
    let mut header = vec![
        Span::styled("▎ ", Style::default().fg(theme.accent)),
        Span::styled(
            label,
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    if let Some(title) = item.title.as_deref().filter(|t| !t.is_empty()) {
        header.push(Span::styled(
            format!("  {title}"),
            Style::default().fg(theme.muted),
        ));
    }
    out.push(Line::from(header));
    let body = if item.body.is_empty() && item.streaming {
        "..."
    } else {
        item.body.as_str()
    };
    for logical in body.split('\n') {
        for piece in wrap_line(logical, width.saturating_sub(2)) {
            out.push(Line::from(vec![
                Span::styled("▎ ", Style::default().fg(theme.accent)),
                Span::styled(piece, Style::default().fg(theme.text)),
            ]));
        }
    }
}

fn push_plan_box(out: &mut Vec<Line<'static>>, item: &TranscriptItem, theme: &Theme, width: usize) {
    let width = width.max(12);
    let inner_width = width.saturating_sub(4).max(4);
    let title = item
        .title
        .as_deref()
        .filter(|t| !t.is_empty())
        .unwrap_or("Plan");
    let title = middle_truncate(title, inner_width.saturating_sub(6));
    let top_text = format!(" Plan · {title} ");
    let top_len = str_width(&top_text);
    let fill = width.saturating_sub(top_len + 3);
    out.push(Line::from(Span::styled(
        format!("╭─{top_text}{}╮", "─".repeat(fill)),
        Style::default().fg(theme.plan).add_modifier(Modifier::BOLD),
    )));
    for logical in item.body.split('\n') {
        let style = plan_body_style(logical, theme);
        for piece in wrap_line(logical, inner_width) {
            let used = str_width(&piece);
            let pad = inner_width.saturating_sub(used);
            out.push(Line::from(Span::styled(
                format!("│ {piece}{} │", " ".repeat(pad)),
                style,
            )));
        }
    }
    out.push(Line::from(Span::styled(
        format!("╰{}╯", "─".repeat(width.saturating_sub(2))),
        Style::default().fg(theme.plan),
    )));
}

fn push_diff(
    out: &mut Vec<Line<'static>>,
    item: &TranscriptItem,
    theme: &Theme,
    width: usize,
    compact: bool,
) {
    let label = if compact { "D" } else { "Diff" };
    let mut header = vec![
        Span::styled("▎ ", Style::default().fg(theme.accent)),
        Span::styled(
            label,
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    if let Some(title) = item.title.as_deref().filter(|t| !t.is_empty()) {
        header.push(Span::styled(
            format!("  {title}"),
            Style::default().fg(theme.muted),
        ));
    }
    out.push(Line::from(header));
    for logical in item.body.split('\n') {
        let style = diff_line_style(logical, theme);
        for piece in wrap_line(logical, width.saturating_sub(2)) {
            out.push(Line::from(Span::styled(format!("  {piece}"), style)));
        }
    }
}

fn push_tool(
    out: &mut Vec<Line<'static>>,
    item: &TranscriptItem,
    next: Option<ItemKind>,
    theme: &Theme,
    width: usize,
    compact: bool,
) {
    let marker = if compact { "T" } else { "Tool" };
    let status = match next {
        Some(ItemKind::Result { error: true }) => ("error", theme.danger),
        Some(ItemKind::Result { error: false }) => ("done", theme.success),
        _ if item.streaming => ("running", theme.accent),
        _ => ("", theme.muted),
    };
    let name = item.title.as_deref().unwrap_or("tool");
    let summary = one_line(&item.body);
    let mut spans = vec![
        Span::styled("● ", Style::default().fg(theme.tool)),
        Span::styled(
            marker.to_string(),
            Style::default().fg(theme.tool).add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(
            name.to_string(),
            Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
        ),
    ];
    let prefix_width = spans_width(&spans);
    let status_width = if status.0.is_empty() {
        0
    } else {
        str_width(status.0) + 2
    };
    let summary = if summary.is_empty() {
        String::new()
    } else {
        let available = width
            .saturating_sub(prefix_width + 2)
            .saturating_sub(status_width);
        if available >= 4 {
            if !summary.contains('{') && (summary.contains('/') || summary.contains('\\')) {
                middle_truncate(&summary, available)
            } else {
                clip_with_ellipsis(&summary, available)
            }
        } else {
            String::new()
        }
    };
    if !summary.is_empty() {
        spans.push(Span::raw("  "));
        spans.push(Span::styled(summary, Style::default().fg(theme.muted)));
    }
    if !status.0.is_empty() {
        spans.push(Span::raw("  "));
        spans.push(Span::styled(
            status.0.to_string(),
            Style::default().fg(status.1),
        ));
    }
    let line = clip_spans_with_ellipsis(spans, width);
    out.push(Line::from(line));
}

fn push_result(
    out: &mut Vec<Line<'static>>,
    item: &TranscriptItem,
    error: bool,
    theme: &Theme,
    width: usize,
) {
    let color = if error { theme.danger } else { theme.success };
    let label = if error { "Result · error" } else { "Result" };
    let mut header = vec![
        Span::styled("  ", Style::default()),
        Span::styled(
            label,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
    ];
    if let Some(title) = item.title.as_deref().filter(|t| !t.is_empty()) {
        header.push(Span::raw("  "));
        header.push(Span::styled(
            title.to_string(),
            Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
        ));
    }
    if let Some(full) = &item.full {
        let count = full.lines().count();
        let line_word = if count == 1 { "line" } else { "lines" };
        header.push(Span::styled(
            format!(
                "  · {count} {line_word}{}",
                if item.expanded { " · expanded" } else { "" }
            ),
            Style::default().fg(theme.muted),
        ));
    }
    out.push(Line::from(clip_spans_with_ellipsis(header, width)));
    let body = if item.expanded {
        item.full.as_deref().unwrap_or(item.body.as_str())
    } else {
        item.body.as_str()
    };
    let body_style = if error {
        Style::default().fg(theme.danger)
    } else {
        Style::default().fg(theme.text)
    };
    for logical in body.split('\n') {
        let style = if logical.contains("more lines, press Ctrl+O")
            || logical.contains("preview clipped")
        {
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::ITALIC)
        } else {
            body_style
        };
        for piece in wrap_line(logical, width.saturating_sub(2)) {
            out.push(Line::from(Span::styled(format!("  {piece}"), style)));
        }
    }
}

fn push_welcome_lines(
    out: &mut Vec<Line<'static>>,
    body: &str,
    theme: &Theme,
    width: usize,
    compact: bool,
) {
    let inner = width.max(8);
    let mut lines = body.split('\n');
    let _first = lines.next();
    out.push(Line::from(""));
    out.push(Line::from(Span::styled(
        "AUREL",
        Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD),
    )));
    if let Some(subtitle) = lines.next() {
        out.push(Line::from(Span::styled(
            subtitle.to_string(),
            Style::default().fg(theme.muted),
        )));
    }
    out.push(Line::from(""));
    for line in lines {
        if line.is_empty() {
            if !out.last().map(|l| l.width() == 0).unwrap_or(false) {
                out.push(Line::from(""));
            }
            continue;
        }
        let style = if line.starts_with("What are we building") {
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD)
        } else if line.contains(": ") {
            Style::default().fg(theme.muted)
        } else if line.starts_with("Welcome") {
            Style::default().fg(theme.text).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.text)
        };
        for piece in wrap_line(line, inner) {
            out.push(Line::from(Span::styled(piece, style)));
        }
    }
    if !compact {
        out.push(Line::from(""));
        out.push(Line::from(Span::styled(
            "Try: explain this codebase · find and fix a bug · /plan add tests · /help",
            Style::default().fg(theme.muted),
        )));
    }
}

fn line_with_right(
    left: Vec<Span<'static>>,
    right: Vec<Span<'static>>,
    width: usize,
) -> Line<'static> {
    let left_width = spans_width(&left);
    let right_width = spans_width(&right);
    if right_width > 0 && left_width + right_width + 2 <= width {
        let mut spans = left;
        spans.push(Span::raw(" ".repeat(width - left_width - right_width)));
        spans.extend(right);
        return Line::from(spans);
    }
    Line::from(clip_spans_with_ellipsis(left, width))
}

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans
        .iter()
        .map(|span| str_width(span.content.as_ref()))
        .sum()
}

fn clip_spans_with_ellipsis(spans: Vec<Span<'static>>, width: usize) -> Vec<Span<'static>> {
    if spans_width(&spans) <= width {
        return spans;
    }
    if width == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut budget = width;
    let total = spans.len();
    for (index, span) in spans.into_iter().enumerate() {
        if budget == 0 {
            break;
        }
        let content = span.content.as_ref();
        let w = str_width(content);
        let remaining_spans = total.saturating_sub(index + 1);
        if w < budget || (w == budget && remaining_spans == 0) {
            budget = budget.saturating_sub(w);
            out.push(Span::styled(content.to_string(), span.style));
        } else {
            let allowed = budget.saturating_sub(remaining_spans.min(1));
            let shown = clip_with_ellipsis(content, allowed.max(1));
            out.push(Span::styled(shown, span.style));
            break;
        }
    }
    out
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn shrink_rect(rect: Rect, horizontal: u16, vertical: u16) -> Rect {
    let dx = horizontal.min(rect.width / 2);
    let dy = vertical.min(rect.height / 2);
    Rect::new(
        rect.x + dx,
        rect.y + dy,
        rect.width.saturating_sub(dx * 2),
        rect.height.saturating_sub(dy * 2),
    )
}

/// Wrap one logical line to `width` columns. Breaks prefer spaces so words
/// stay whole; overlong tokens are split by display width. Wide characters
/// count as two columns.
pub fn wrap_line(line: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    if line.is_empty() {
        return vec![String::new()];
    }
    let mut out = Vec::new();
    let mut rest = line;
    while str_width(rest) > width {
        let cut = prefix_byte_index(rest, width);
        if cut == 0 {
            // A single wide character does not fit in one column; emit it.
            let one = rest
                .chars()
                .next()
                .map(char::len_utf8)
                .unwrap_or(rest.len());
            out.push(rest[..one].to_string());
            rest = &rest[one..];
            continue;
        }
        if rest[cut..].starts_with(' ') {
            let piece = rest[..cut].trim_end();
            if !piece.is_empty() {
                out.push(piece.to_string());
                rest = &rest[cut + 1..];
                continue;
            }
        }
        let prefix = &rest[..cut];
        if let Some(space) = prefix.rfind(' ') {
            if !prefix[..space].trim().is_empty() {
                out.push(prefix[..space].trim_end().to_string());
                rest = &rest[space + 1..];
                continue;
            }
        }
        out.push(prefix.to_string());
        rest = &rest[cut..];
    }
    if !rest.is_empty() || out.is_empty() {
        out.push(rest.to_string());
    }
    out
}

fn prefix_byte_index(text: &str, width: usize) -> usize {
    let mut used = 0usize;
    let mut end = 0usize;
    for (idx, ch) in text.char_indices() {
        let w = char_width(ch);
        if used + w > width {
            break;
        }
        used += w;
        end = idx + ch.len_utf8();
    }
    end
}

fn str_width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

fn char_width(ch: char) -> usize {
    UnicodeWidthChar::width(ch).unwrap_or(0)
}

fn clip_to_width(text: &str, width: usize) -> &str {
    let mut used = 0usize;
    let mut end = 0usize;
    for (idx, ch) in text.char_indices() {
        let w = char_width(ch);
        if used + w > width {
            break;
        }
        used += w;
        end = idx + ch.len_utf8();
    }
    &text[..end]
}

/// Clip text and add an ellipsis when anything is removed.
pub fn clip_with_ellipsis(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if str_width(text) <= width {
        return text.to_string();
    }
    if width <= 3 {
        return clip_to_width(text, width).to_string();
    }
    let prefix = clip_to_width(text, width - 3);
    format!("{prefix}...")
}

/// Shorten in the middle, useful for long paths and chips.
pub fn middle_truncate(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if str_width(text) <= width {
        return text.to_string();
    }
    if width <= 3 {
        return clip_to_width(text, width).to_string();
    }
    let available = width - 3;
    let left_budget = available / 2 + available % 2;
    let right_budget = available / 2;
    let left = clip_to_width(text, left_budget);
    let mut right_rev = String::new();
    let mut used = 0usize;
    for ch in text.chars().rev() {
        let w = char_width(ch);
        if used + w > right_budget {
            break;
        }
        used += w;
        right_rev.push(ch);
    }
    let right: String = right_rev.chars().rev().collect();
    format!("{left}...{right}")
}

fn clamp_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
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
}
