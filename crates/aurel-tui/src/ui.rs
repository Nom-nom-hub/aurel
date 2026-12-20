//! Pure rendering for the AUREL TUI. `render` takes a `UiState` snapshot and a
//! Ratatui frame, which keeps layout testable without a real terminal.

use crate::theme::Theme;
use aurel_protocol::{
    AgentState, ExecutionMode, PermissionClass, PermissionRequest, Plan, PlanStepStatus, TokenUsage,
};
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use ratatui::Frame;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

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
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptItem {
    pub kind: ItemKind,
    pub title: Option<String>,
    pub body: String,
    pub streaming: bool,
}

impl TranscriptItem {
    pub fn new(kind: ItemKind, title: Option<String>, body: impl Into<String>) -> Self {
        Self {
            kind,
            title,
            body: body.into(),
            streaming: false,
        }
    }

    pub fn streaming(mut self) -> Self {
        self.streaming = true;
        self
    }
}

/// View of a pending permission request rendered above the input box.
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

/// View of a pending plan approval request rendered above the input box.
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

/// Everything the renderer needs for one frame.
#[derive(Clone, Debug)]
pub struct UiState {
    pub theme: Theme,
    pub items: Vec<TranscriptItem>,
    pub input: String,
    /// Byte offset into `input`, always on a UTF-8 character boundary.
    pub cursor: usize,
    /// Lines scrolled up from the bottom. Zero follows streaming output.
    pub scroll_from_bottom: u16,
    pub state: AgentState,
    pub turn_active: bool,
    pub permission: Option<PermissionView>,
    pub plan: Option<PlanView>,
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
            scroll_from_bottom: 0,
            state: AgentState::Initializing,
            turn_active: false,
            permission: None,
            plan: None,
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

    let panel_height = if let Some(permission) = &ui.permission {
        permission_panel_height(permission, area.width, area.height)
    } else if let Some(plan) = &ui.plan {
        plan_panel_height(plan, area.width, area.height)
    } else {
        0
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(vec![
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(panel_height),
            Constraint::Length(3),
            Constraint::Length(1),
        ])
        .split(area);

    render_header(frame, chunks[0], ui);
    render_transcript(frame, chunks[1], ui);
    if let Some(permission) = &ui.permission {
        render_permission(frame, chunks[2], permission, ui);
    } else if let Some(plan) = &ui.plan {
        render_plan(frame, chunks[2], plan, ui);
    }
    render_input(frame, chunks[3], ui);
    render_status(frame, chunks[4], ui);
}

fn render_header(frame: &mut Frame, area: Rect, ui: &UiState) {
    let theme = &ui.theme;
    let left = vec![
        Span::styled(
            "AUREL",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("  /  ", Style::default().fg(theme.muted)),
        Span::styled(ui.project_name.clone(), Style::default().fg(theme.text)),
        Span::styled("  /  ", Style::default().fg(theme.muted)),
        Span::styled(ui.branch.clone(), Style::default().fg(theme.muted)),
    ];
    let right = vec![Span::styled(
        format!("{} / {} / {}", ui.model, ui.provider, ui.mode.as_str()),
        Style::default().fg(theme.muted),
    )];
    let line = line_with_right(left, right, area.width as usize);
    frame.render_widget(Paragraph::new(line), area);
}

fn render_status(frame: &mut Frame, area: Rect, ui: &UiState) {
    let theme = &ui.theme;
    let state_color = if ui.turn_active {
        match ui.state {
            AgentState::AwaitingApproval => theme.warning,
            AgentState::Failed => theme.danger,
            AgentState::Cancelled => theme.muted,
            _ => theme.accent,
        }
    } else if ui.state == AgentState::Failed {
        theme.danger
    } else {
        theme.muted
    };
    let mut left = vec![
        Span::styled("state: ", Style::default().fg(theme.muted)),
        Span::styled(
            ui.state.label().to_string(),
            Style::default().fg(state_color),
        ),
        Span::styled("  /  mode: ", Style::default().fg(theme.muted)),
        Span::styled(
            ui.mode.as_str().to_string(),
            Style::default().fg(theme.text),
        ),
        Span::styled("  /  session: ", Style::default().fg(theme.muted)),
        Span::styled(ui.session_short.clone(), Style::default().fg(theme.muted)),
    ];
    if ui.scroll_from_bottom > 0 {
        left.push(Span::styled(
            format!("  /  scrolled up {} lines", ui.scroll_from_bottom),
            Style::default().fg(theme.warning),
        ));
    }
    let right = vec![Span::styled(
        ui.usage_label(),
        Style::default().fg(theme.muted),
    )];
    let line = line_with_right(left, right, area.width as usize);
    frame.render_widget(Paragraph::new(line), area);
}

fn render_input(frame: &mut Frame, area: Rect, ui: &UiState) {
    let theme = &ui.theme;
    let title = if ui.permission.is_some() {
        " Permission answer above "
    } else if ui.plan.is_some() {
        " Plan approval above "
    } else if ui.turn_active {
        " Streaming / Ctrl+C cancels "
    } else {
        " Message / Enter sends / /help "
    };
    let border_color = if ui.turn_active || ui.permission.is_some() || ui.plan.is_some() {
        theme.border
    } else {
        theme.accent
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_color).bg(theme.bg))
        .style(Style::default().bg(theme.bg))
        .title(Span::styled(
            title,
            Style::default().fg(theme.muted).bg(theme.bg),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let available = inner.width.saturating_sub(3) as usize;
    let cursor = clamp_boundary(&ui.input, ui.cursor);
    let mut start = 0usize;
    let mut before_width = str_width(&ui.input[..cursor]);
    while before_width > available && start < cursor {
        let ch = ui.input[start..].chars().next().unwrap_or(' ');
        start += ch.len_utf8();
        before_width = before_width.saturating_sub(char_width(ch));
    }
    let visible = &ui.input[start..];
    let shown = clip_to_width(visible, available);
    let input_style = if ui.turn_active || ui.permission.is_some() || ui.plan.is_some() {
        Style::default().fg(theme.muted)
    } else {
        Style::default().fg(theme.text)
    };
    let line = Line::from(vec![
        Span::styled(
            "> ",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(shown.to_string(), input_style),
    ]);
    frame.render_widget(Paragraph::new(line), inner);

    if ui.permission.is_none() && ui.plan.is_none() && !ui.turn_active {
        let max_x = inner.x + inner.width.saturating_sub(1);
        let x = (inner.x + 2 + before_width as u16).min(max_x);
        frame.set_cursor_position(Position::new(x, inner.y));
    }
}

fn permission_panel_height(permission: &PermissionView, width: u16, height: u16) -> u16 {
    let inner_width = width.saturating_sub(2).max(8) as usize;
    let text_width = inner_width.saturating_sub(2).max(4);
    let mut lines = 1usize; // tool and permissions
    lines += wrap_line(&permission.summary, text_width).len();
    lines += wrap_line(&format!("risk: {}", permission.risk), text_width).len();
    lines += 1; // options
    lines += 1; // hint
    let detail = format!("args: {}", permission.detail.as_deref().unwrap_or("(none)"));
    lines += wrap_line(&detail, text_width).len();
    let total = (lines + 2) as u16;
    total.min(height.saturating_sub(6).max(5))
}

fn render_permission(frame: &mut Frame, area: Rect, permission: &PermissionView, ui: &UiState) {
    let theme = &ui.theme;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme.warning).bg(theme.panel))
        .style(Style::default().bg(theme.panel))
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
            format!("  {piece}"),
            Style::default().fg(theme.text),
        )));
    }
    for piece in wrap_line(&format!("risk: {}", permission.risk), text_width) {
        lines.push(Line::from(Span::styled(
            format!("  {piece}"),
            Style::default().fg(theme.warning),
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
        option_spans.push(Span::raw("  "));
    }
    lines.push(Line::from(option_spans));
    lines.push(Line::from(Span::styled(
        "  Left/Right choose. Enter confirms. Esc denies.",
        Style::default().fg(theme.muted),
    )));
    let detail = format!("args: {}", permission.detail.as_deref().unwrap_or("(none)"));
    for piece in wrap_line(&detail, text_width) {
        lines.push(Line::from(Span::styled(
            format!("  {piece}"),
            Style::default().fg(theme.muted),
        )));
    }
    frame.render_widget(Paragraph::new(Text::from(lines)), inner);
}

fn plan_panel_height(plan: &PlanView, width: u16, height: u16) -> u16 {
    let inner_width = width.saturating_sub(2).max(8) as usize;
    let text_width = inner_width.saturating_sub(2).max(4);
    let mut lines = 1usize; // title
    if !plan.summary.trim().is_empty() {
        lines += wrap_line(plan.summary.trim(), text_width).len();
    }
    lines += plan.steps.len() * 2;
    if plan.more_steps > 0 {
        lines += 1;
    }
    lines += 1; // options
    lines += 1; // hint
    let total = (lines + 2) as u16;
    total.min(height.saturating_sub(6).max(7))
}

fn render_plan(frame: &mut Frame, area: Rect, plan: &PlanView, ui: &UiState) {
    let theme = &ui.theme;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme.plan).bg(theme.panel))
        .style(Style::default().bg(theme.panel))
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
    let width = inner.width as usize;
    let text_width = width.saturating_sub(2).max(4);
    let mut lines = vec![Line::from(vec![
        Span::styled(
            format!("  {}", plan.title),
            Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
        ),
        Span::styled("  [awaiting approval]", Style::default().fg(theme.plan)),
    ])];
    if !plan.summary.trim().is_empty() {
        for piece in wrap_line(plan.summary.trim(), text_width) {
            lines.push(Line::from(Span::styled(
                format!("  {piece}"),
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
                format!("  {}. [{status}] ", index + 1, status = step.status.label()),
                Style::default().fg(status_color),
            ),
            Span::styled(
                clip_str(&step.title, text_width.saturating_sub(16)),
                Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
            ),
        ]));
        let files = if step.files.trim().is_empty() {
            "(no files)"
        } else {
            step.files.trim()
        };
        let detail = format!(
            "files: {files} | why: {} | done: {}",
            step.rationale.trim(),
            step.done_check.trim()
        );
        lines.push(Line::from(Span::styled(
            clip_str(&format!("     {detail}"), width),
            Style::default().fg(theme.muted),
        )));
    }
    if plan.more_steps > 0 {
        lines.push(Line::from(Span::styled(
            format!(
                "  ... and {} more step(s) in the transcript",
                plan.more_steps
            ),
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
        option_spans.push(Span::raw("  "));
    }
    lines.push(Line::from(option_spans));
    lines.push(Line::from(Span::styled(
        "  Left/Right choose. Enter confirms. Esc rejects. Edit stops the turn so you can request changes.",
        Style::default().fg(theme.muted),
    )));
    frame.render_widget(Paragraph::new(Text::from(lines)), inner);
}

fn render_transcript(frame: &mut Frame, area: Rect, ui: &UiState) {
    let width = area.width as usize;
    let lines = build_transcript_lines(ui, width);
    let viewport = area.height as usize;
    let max_scroll = lines.len().saturating_sub(viewport);
    let from_bottom = (ui.scroll_from_bottom as usize).min(max_scroll);
    let start = max_scroll - from_bottom;
    let visible: Vec<Line<'static>> = lines.into_iter().skip(start).take(viewport).collect();
    frame.render_widget(Paragraph::new(Text::from(visible)), area);
}

/// Build wrapped, styled transcript lines for the given width.
pub fn build_transcript_lines(ui: &UiState, width: usize) -> Vec<Line<'static>> {
    let theme = &ui.theme;
    let width = width.max(8);
    let mut out: Vec<Line<'static>> = Vec::new();
    for (index, item) in ui.items.iter().enumerate() {
        if index > 0 {
            out.push(Line::from(""));
        }
        if item.kind == ItemKind::Welcome {
            push_welcome_lines(&mut out, &item.body, theme, width);
            continue;
        }
        let (label, label_color) = match item.kind {
            ItemKind::User => ("YOU", theme.user),
            ItemKind::Assistant => ("AUREL", theme.accent),
            ItemKind::Plan => ("PLAN", theme.plan),
            ItemKind::Diff => ("DIFF", theme.accent),
            ItemKind::Tool => ("TOOL", theme.tool),
            ItemKind::Permission => ("PERMISSION", theme.warning),
            ItemKind::Result { error } => {
                ("RESULT", if error { theme.danger } else { theme.success })
            }
            ItemKind::Error => ("ERROR", theme.danger),
            ItemKind::Warning => ("NOTICE", theme.warning),
            ItemKind::System => ("SYSTEM", theme.muted),
            ItemKind::Welcome => unreachable!(),
        };
        let mut header_spans = vec![Span::styled(
            label,
            Style::default()
                .fg(label_color)
                .add_modifier(Modifier::BOLD),
        )];
        if let Some(title) = item.title.as_deref().filter(|t| !t.is_empty()) {
            header_spans.push(Span::raw("  "));
            header_spans.push(Span::styled(
                title.to_string(),
                Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
            ));
        }
        if item.streaming {
            header_spans.push(Span::styled("  ...", Style::default().fg(theme.muted)));
        }
        out.push(Line::from(header_spans));

        let body_color = match item.kind {
            ItemKind::Error => theme.danger,
            ItemKind::System
            | ItemKind::Tool
            | ItemKind::Result { .. }
            | ItemKind::Permission
            | ItemKind::Diff => theme.muted,
            _ => theme.text,
        };
        let body_style = Style::default().fg(body_color);
        let indent = "  ";
        let indent_width = 2usize;
        let body_width = width.saturating_sub(indent_width).max(4);
        let body = if item.body.is_empty() && item.streaming {
            "..."
        } else {
            item.body.as_str()
        };
        for logical in body.split('\n') {
            let line_style = if item.kind == ItemKind::Diff {
                diff_line_style(logical, theme)
            } else {
                body_style
            };
            for piece in wrap_line(logical, body_width) {
                out.push(Line::from(Span::styled(
                    format!("{indent}{piece}"),
                    line_style,
                )));
            }
        }
    }
    if out.is_empty() {
        out.push(Line::from(Span::styled(
            "AUREL  /  ready",
            Style::default().fg(theme.accent),
        )));
    }
    out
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

fn push_welcome_lines(out: &mut Vec<Line<'static>>, body: &str, theme: &Theme, width: usize) {
    for (index, line) in body.split('\n').enumerate() {
        match index {
            0 => out.push(Line::from(Span::styled(
                line.to_string(),
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ))),
            1 => out.push(Line::from(Span::styled(
                line.to_string(),
                Style::default().fg(theme.muted),
            ))),
            _ => {
                let style = if line.starts_with("What are we building") {
                    Style::default().fg(theme.text).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.text)
                };
                for piece in wrap_line(line, width.max(8)) {
                    out.push(Line::from(Span::styled(piece, style)));
                }
            }
        }
    }
}

fn line_with_right(
    left: Vec<Span<'static>>,
    right: Vec<Span<'static>>,
    width: usize,
) -> Line<'static> {
    let left_width = spans_width(&left);
    let right_width = spans_width(&right);
    if left_width + right_width + 2 <= width {
        let mut spans = left;
        spans.push(Span::raw(" ".repeat(width - left_width - right_width)));
        spans.extend(right);
        Line::from(spans)
    } else if left_width <= width {
        Line::from(left)
    } else {
        Line::from(clip_spans(left, width))
    }
}

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans
        .iter()
        .map(|span| str_width(span.content.as_ref()))
        .sum()
}

fn clip_spans(spans: Vec<Span<'static>>, width: usize) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let mut budget = width;
    for span in spans {
        if budget == 0 {
            break;
        }
        let shown = clip_to_width(span.content.as_ref(), budget);
        let used = str_width(shown);
        budget = budget.saturating_sub(used);
        out.push(Span::styled(shown.to_string(), span.style));
    }
    out
}

/// Wrap one logical line to `width` columns, preserving leading spaces and
/// cutting overlong tokens without losing characters. Wide characters count
/// as two columns.
pub fn wrap_line(line: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    if line.is_empty() {
        return vec![String::new()];
    }
    let mut out = Vec::new();
    let mut current = String::new();
    let mut current_width = 0usize;
    for ch in line.chars() {
        let ch_width = char_width(ch);
        if current_width + ch_width > width && !current.is_empty() {
            out.push(std::mem::take(&mut current));
            current_width = 0;
            if ch == ' ' {
                continue;
            }
        }
        current.push(ch);
        current_width += ch_width;
    }
    if !current.is_empty() || out.is_empty() {
        out.push(current);
    }
    out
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

fn clip_str(text: &str, width: usize) -> String {
    clip_to_width(text, width).to_string()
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
    fn welcome_screen_shows_product_identity_and_example_facts() {
        let ui = welcome_state();
        let text = render_to_text(&ui, 100, 26);
        for expected in [
            "AUREL",
            "AI ENGINEERING RUNTIME",
            "Welcome back.",
            "Project: acme",
            "Branch: feature/auth",
            "Model: qwen2.5-coder",
            "What are we building today?",
            "state: initializing",
            "mode: approval",
            "tokens: not reported",
        ] {
            assert!(text.contains(expected), "missing '{expected}' in:\n{text}");
        }
        assert!(text.contains("qwen2.5-coder / ollama / approval"));
        assert!(text.contains("> "));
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
            None,
            "1. Read README\n2. Summarize",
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
        let text = render_to_text(&ui, 100, 48);
        for label in [
            "YOU",
            "AUREL",
            "PLAN",
            "TOOL",
            "RESULT",
            "PERMISSION",
            "NOTICE",
            "ERROR",
        ] {
            assert!(text.contains(label), "missing label {label} in:\n{text}");
        }
        assert!(text.contains("list_dir"));
        assert!(text.contains("README.md"));
    }

    #[test]
    fn permission_panel_lists_all_three_answers_and_defaults_to_deny() {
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
        let text = render_to_text(&ui, 100, 28);
        assert!(text.contains("Permission required"));
        assert!(text.contains("read_file"));
        assert!(text.contains("read_project"));
        assert!(text.contains("Read README.md"));
        assert!(text.contains("risk: reads project files"));
        assert!(text.contains("args: {\"path\":\"README.md\"}"));
        assert!(text.contains("1 Allow for session"));
        assert!(text.contains("2 Allow for project"));
        assert!(text.contains("3 Deny"));
        assert!(text.contains("Enter confirms. Esc denies."));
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
        let text = render_to_text(&ui, 110, 30);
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
        assert!(text.contains("DIFF"));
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
    }

    #[test]
    fn streaming_assistant_text_is_marked_in_header() {
        let mut ui = welcome_state();
        ui.turn_active = true;
        ui.state = AgentState::Executing;
        ui.push(TranscriptItem::new(ItemKind::Assistant, None, "Working").streaming());
        let text = render_to_text(&ui, 90, 24);
        assert!(text.contains("Working"));
        assert!(text.contains("state: executing"));
        assert!(text.contains("Streaming / Ctrl+C cancels"));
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
    }

    #[test]
    fn scrolling_clamps_to_available_history() {
        let mut ui = UiState::new(Theme::obsidian());
        for i in 0..40 {
            ui.push(TranscriptItem::new(
                ItemKind::System,
                None,
                format!("line {i}"),
            ));
        }
        ui.scroll_from_bottom = u16::MAX;
        let text = render_to_text(&ui, 70, 12);
        assert!(text.contains("line 0") || text.contains("line 1"));
        ui.scroll_from_bottom = 0;
        let text = render_to_text(&ui, 70, 12);
        assert!(text.contains("line 39"));
    }

    #[test]
    fn small_terminal_gets_a_clear_message() {
        let ui = welcome_state();
        let text = render_to_text(&ui, 12, 4);
        assert!(text.contains("TOO SMALL"));
        assert!(text.contains("AUREL"));
    }
}
