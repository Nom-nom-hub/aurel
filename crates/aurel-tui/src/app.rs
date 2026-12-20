//! Stateful TUI application and event loop.

use crate::theme::Theme;
use crate::ui::{
    build_transcript_lines, layout_areas, panel_content_lines_themed, panel_inner_height,
    panel_inner_width, render, scroll_metrics, slash_matches, ItemKind, PanelKind, PanelState,
    PermissionView, PickerState, PlanView, TranscriptItem, UiState,
};
use aurel_agent::{
    ApprovalHandler, ApprovalPrompt, ChannelApprovalHandler, ChannelPlanApprovalHandler,
    PlanApprovalHandler, PlanApprovalPrompt,
};
use aurel_context::AssembledContext;
use aurel_protocol::{
    AgentEvent, AgentState, DefaultPolicy, ExecutionMode, PermissionClass, PermissionDecision,
    PermissionRequest, Plan, PlanDecision, Role, TokenUsage,
};
use aurel_runtime::{
    PermissionEdit, PermissionSummary, ProjectInfo, Runtime, RuntimeError, TurnRequest, TurnResult,
};
use aurel_storage::StoredMessage;
use aurel_tools::ToolRegistry;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use crossterm::execute;
use futures_util::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use std::io::{self, Stdout, Write};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

type TuiTerminal = Terminal<CrosstermBackend<Stdout>>;

/// Errors that stop the interactive interface.
#[derive(Debug, thiserror::Error)]
pub enum TuiError {
    #[error("terminal I/O error: {0}")]
    Io(#[from] io::Error),
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
    #[error("unknown theme '{0}'")]
    UnknownTheme(String),
}

/// Inputs for launching the TUI.
#[derive(Clone, Debug)]
pub struct TuiOptions {
    pub session_id: String,
    pub mode_override: Option<ExecutionMode>,
    /// True when the user resumed an existing session with --resume/--session.
    pub resumed: bool,
}

struct ActiveTurn {
    events: mpsc::UnboundedReceiver<AgentEvent>,
    cancel: CancellationToken,
    task: JoinHandle<TurnResult>,
    assistant_index: Option<usize>,
    summary_index: Option<usize>,
    last_tool_index: Option<usize>,
    plan_index: Option<usize>,
    cancel_requested: bool,
}

struct PendingPermission {
    request: PermissionRequest,
    selected: usize,
    responder: oneshot::Sender<PermissionDecision>,
}

struct PendingPlan {
    plan: Plan,
    selected: usize,
    responder: oneshot::Sender<PlanDecision>,
}

enum Wake {
    Input(Option<Result<Event, io::Error>>),
    Agent(Option<AgentEvent>),
    Approval(Option<ApprovalPrompt>),
    Plan(Option<PlanApprovalPrompt>),
    Tick,
}

enum PermissionAction {
    Move(usize),
    Confirm(Option<usize>),
}

/// Launch the full-screen TUI and restore the terminal when it exits.
///
/// The resumed transcript is printed as a clean plain-text log before the
/// alternate screen starts, and new messages are printed after the terminal
/// is restored. Earlier conversation is never overwritten.
pub async fn run_tui(runtime: Arc<Runtime>, options: TuiOptions) -> Result<(), TuiError> {
    let mut app = App::new(runtime, options).await?;
    let initial_count = app.ui.items.len();
    let initial_log = plain_transcript(&app.ui.items);
    if !initial_log.is_empty() {
        println!("{initial_log}");
        let _ = io::stdout().flush();
    }
    let mut terminal = ratatui::init();
    let _ = execute!(io::stdout(), EnableBracketedPaste, EnableMouseCapture);
    let result = app.run_loop(&mut terminal).await;
    let _ = execute!(io::stdout(), DisableMouseCapture, DisableBracketedPaste);
    ratatui::restore();
    let new_items = &app.ui.items[initial_count.min(app.ui.items.len())..];
    let new_log = plain_transcript(new_items);
    if !new_log.is_empty() {
        println!("{new_log}");
        let _ = io::stdout().flush();
    }
    result
}

/// Resolve the starting theme from the environment. `AUREL_THEME` wins, and
/// a light terminal reported through `COLORFGBG` upgrades the default
/// obsidian theme to ivory.
fn resolve_theme(config_theme: &str) -> Option<Theme> {
    if let Ok(name) = std::env::var("AUREL_THEME") {
        if let Some(theme) = Theme::from_name(name.trim()) {
            return Some(theme);
        }
    }
    let mut theme = Theme::from_name(config_theme)?;
    if config_theme == "obsidian" {
        if let Ok(fgbg) = std::env::var("COLORFGBG") {
            if let Some(bg) = fgbg
                .split(';')
                .next_back()
                .and_then(|value| value.trim().parse::<u8>().ok())
            {
                if bg >= 7 {
                    theme = Theme::ivory();
                }
            }
        }
    }
    Some(theme)
}

/// Convert transcript items into a clean plain-text log.
fn plain_transcript(items: &[TranscriptItem]) -> String {
    let mut out = String::new();
    for item in items {
        let text = match item.kind {
            ItemKind::Welcome => continue,
            ItemKind::User => format!("You: {}", item.body),
            ItemKind::Assistant => format!("Aurel: {}", item.body),
            ItemKind::Plan => format!(
                "Plan{}:\n{}",
                item.title
                    .as_deref()
                    .map(|t| format!(" · {t}"))
                    .unwrap_or_default(),
                item.body
            ),
            ItemKind::Diff => format!("Diff: {}", item.body),
            ItemKind::Tool => format!(
                "Tool {}: {}",
                item.title.as_deref().unwrap_or("tool"),
                item.body
            ),
            ItemKind::Permission => format!(
                "Permission {}: {}",
                item.title.as_deref().unwrap_or("tool"),
                item.body
            ),
            ItemKind::Result { error } => format!(
                "{} {}:\n{}",
                if error { "Result (error)" } else { "Result" },
                item.title.as_deref().unwrap_or("tool"),
                item.full.as_deref().unwrap_or(&item.body)
            ),
            ItemKind::Error => format!("Error: {}", item.body),
            ItemKind::Warning => format!("Notice: {}", item.body),
            ItemKind::Verification => format!("Verification: {}", item.body),
            ItemKind::System => {
                let title = item.title.as_deref().unwrap_or("");
                if title.is_empty() {
                    item.body.clone()
                } else {
                    format!("{}: {}", title.to_ascii_lowercase(), item.body)
                }
            }
        };
        out.push_str(text.trim_end());
        out.push('\n');
    }
    out
}

/// Stateful TUI application. Public so tests and embedders can drive pieces of
/// it without initializing a terminal.
pub struct App {
    runtime: Arc<Runtime>,
    ui: UiState,
    should_quit: bool,
    session_id: String,
    provider: String,
    model: String,
    project: ProjectInfo,
    approval_handler: Arc<dyn ApprovalHandler>,
    approval_rx: mpsc::UnboundedReceiver<ApprovalPrompt>,
    plan_approval_handler: Arc<dyn PlanApprovalHandler>,
    plan_rx: mpsc::UnboundedReceiver<PlanApprovalPrompt>,
    active: Option<ActiveTurn>,
    pending_permission: Option<PendingPermission>,
    pending_plan: Option<PendingPlan>,
    input_history: Vec<String>,
    history_pos: Option<usize>,
    viewport: (u16, u16),
    turn_started: Option<Instant>,
}

impl App {
    pub async fn new(runtime: Arc<Runtime>, options: TuiOptions) -> Result<Self, TuiError> {
        let theme_name = runtime.config().general.theme.clone();
        let theme = resolve_theme(&theme_name).ok_or(TuiError::UnknownTheme(theme_name))?;
        let session = runtime.get_session(&options.session_id)?;
        if let Some(mode) = options.mode_override {
            runtime.set_session_mode(&session.id, mode).await?;
        }
        let mode = runtime.session_mode(&session.id);
        let project = runtime.project_info();
        let stored = runtime
            .storage()
            .list_messages(&session.id)
            .map_err(RuntimeError::from)?;
        let welcome_back = options.resumed || !stored.is_empty();

        let mut ui = UiState::new(theme);
        ui.project_name = project.name.clone();
        ui.branch = project.branch.clone();
        ui.provider = session.provider.clone();
        ui.model = session.model.clone();
        ui.mode = mode;
        ui.session_short = short_id(&session.id);

        ui.push(TranscriptItem::new(
            ItemKind::Welcome,
            None,
            welcome_text(&project, &session.provider, &session.model, welcome_back),
        ));
        if !stored.is_empty() {
            ui.notice = Some(format!(
                "Session {} · resumed with {} saved message(s)",
                short_id(&session.id),
                stored.len()
            ));
            for item in history_items(&stored) {
                ui.push(item);
            }
        }

        let (approval_handler, approval_rx) = ChannelApprovalHandler::channel();
        let (plan_approval_handler, plan_rx) = ChannelPlanApprovalHandler::channel();
        Ok(Self {
            runtime,
            ui,
            should_quit: false,
            session_id: session.id,
            provider: session.provider,
            model: session.model,
            project,
            approval_handler: Arc::new(approval_handler),
            approval_rx,
            plan_approval_handler: Arc::new(plan_approval_handler),
            plan_rx,
            active: None,
            pending_permission: None,
            pending_plan: None,
            input_history: Vec::new(),
            history_pos: None,
            viewport: (120, 40),
            turn_started: None,
        })
    }

    /// Terminal size used for scroll calculations. Updated on every draw.
    pub fn set_viewport(&mut self, width: u16, height: u16) {
        self.viewport = (width.max(20), height.max(8));
    }

    pub fn viewport(&self) -> (u16, u16) {
        self.viewport
    }

    pub fn ui(&self) -> &UiState {
        &self.ui
    }

    async fn run_loop(&mut self, terminal: &mut TuiTerminal) -> Result<(), TuiError> {
        let mut events = EventStream::new();
        let mut ticker = tokio::time::interval(std::time::Duration::from_millis(120));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let size = terminal.size()?;
            self.set_viewport(size.width, size.height);
            terminal.draw(|frame| render(frame, &self.ui))?;
            if self.should_quit {
                break;
            }
            let wake = if let Some(active) = self.active.as_mut() {
                tokio::select! {
                    event = events.next() => Wake::Input(event),
                    event = active.events.recv() => Wake::Agent(event),
                    prompt = self.approval_rx.recv() => Wake::Approval(prompt),
                    plan_prompt = self.plan_rx.recv() => Wake::Plan(plan_prompt),
                    _ = ticker.tick() => Wake::Tick,
                }
            } else {
                tokio::select! {
                    event = events.next() => Wake::Input(event),
                    prompt = self.approval_rx.recv() => Wake::Approval(prompt),
                    plan_prompt = self.plan_rx.recv() => Wake::Plan(plan_prompt),
                }
            };
            match wake {
                Wake::Input(Some(Ok(Event::Key(key)))) => self.handle_key(key).await,
                Wake::Input(Some(Ok(Event::Paste(text)))) => self.handle_paste(&text),
                Wake::Input(Some(Ok(Event::Mouse(mouse)))) => self.handle_mouse(mouse.kind),
                Wake::Input(Some(Ok(_))) => {}
                Wake::Input(Some(Err(err))) => return Err(TuiError::Io(err)),
                Wake::Input(None) => self.should_quit = true,
                Wake::Agent(Some(event)) => self.handle_agent_event(event),
                Wake::Agent(None) => self.finish_active_turn().await,
                Wake::Approval(Some(prompt)) => self.receive_approval_prompt(prompt),
                Wake::Approval(None) => {}
                Wake::Plan(Some(prompt)) => self.receive_plan_prompt(prompt),
                Wake::Plan(None) => {}
                Wake::Tick => self.tick_progress(),
            }
        }
        Ok(())
    }

    fn tick_progress(&mut self) {
        self.ui.spinner_tick = self.ui.spinner_tick.wrapping_add(1);
        if let Some(started) = self.turn_started {
            self.ui.turn_elapsed_ms = started.elapsed().as_millis() as u64;
        }
    }

    async fn handle_key(&mut self, key: KeyEvent) {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if ctrl && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C')) {
            self.handle_ctrl_c();
            return;
        }
        if self.pending_permission.is_some() {
            self.handle_permission_key(key);
            return;
        }
        if self.pending_plan.is_some() {
            self.handle_plan_key(key);
            return;
        }
        if ctrl
            && matches!(key.code, KeyCode::Char('d') | KeyCode::Char('D'))
            && self.ui.input.is_empty()
        {
            self.should_quit = true;
            return;
        }
        if ctrl && matches!(key.code, KeyCode::Char('o') | KeyCode::Char('O')) {
            self.toggle_last_result();
            return;
        }
        if ctrl && matches!(key.code, KeyCode::Char('p') | KeyCode::Char('P')) {
            self.toggle_picker();
            return;
        }
        if ctrl && matches!(key.code, KeyCode::Char('j') | KeyCode::Char('J')) {
            self.insert_text("\n");
            return;
        }
        if ctrl && matches!(key.code, KeyCode::Up) {
            self.history_up();
            return;
        }
        if ctrl && matches!(key.code, KeyCode::Down) {
            self.history_down();
            return;
        }
        if matches!(key.code, KeyCode::F(1)) {
            self.open_panel(PanelKind::Help).await;
            return;
        }
        if self.ui.picker.is_some() {
            self.handle_picker_key(key).await;
            return;
        }
        if self.ui.panel.is_some() {
            self.handle_panel_key(key);
            return;
        }
        if ctrl {
            return;
        }
        let matches = slash_matches(&self.ui.input);
        if !matches.is_empty() {
            match key.code {
                KeyCode::Down => {
                    self.ui.slash_index = (self.ui.slash_index + 1) % matches.len();
                    return;
                }
                KeyCode::Up => {
                    self.ui.slash_index = if self.ui.slash_index == 0 {
                        matches.len() - 1
                    } else {
                        self.ui.slash_index - 1
                    };
                    return;
                }
                KeyCode::Tab => {
                    let selected = self
                        .ui
                        .slash_index
                        .min(matches.len() - 1)
                        .min(matches.len() - 1);
                    self.set_input(matches[selected].name.to_string());
                    return;
                }
                KeyCode::Esc => {
                    self.clear_input();
                    return;
                }
                KeyCode::Enter if !shift => {
                    let selected = self.ui.slash_index.min(matches.len() - 1);
                    self.set_input(matches[selected].name.to_string());
                    self.submit_input().await;
                    return;
                }
                _ => {}
            }
        }
        match key.code {
            KeyCode::Char('?') if self.ui.input.is_empty() => {
                self.open_panel(PanelKind::Help).await;
            }
            KeyCode::Char(ch) => self.insert_text(&ch.to_string()),
            KeyCode::Backspace => self.backspace(),
            KeyCode::Delete => self.delete_forward(),
            KeyCode::Left => self.move_cursor_left(),
            KeyCode::Right => self.move_cursor_right(),
            KeyCode::Home => {
                if self.ui.input.is_empty() {
                    self.jump_transcript_top();
                } else {
                    self.set_cursor(0);
                }
            }
            KeyCode::End => {
                if self.ui.input.is_empty() {
                    self.jump_to_tail();
                } else {
                    self.set_cursor(self.ui.input.len());
                }
            }
            KeyCode::Up => {
                if self.ui.input.is_empty() && self.transcript_scrollable() {
                    self.scroll_transcript(-1);
                } else {
                    self.history_up();
                }
            }
            KeyCode::Down => {
                if self.ui.input.is_empty() && self.transcript_scrollable() {
                    self.scroll_transcript(1);
                } else {
                    self.history_down();
                }
            }
            KeyCode::PageUp => self.scroll_transcript_page(-1),
            KeyCode::PageDown => self.scroll_transcript_page(1),
            KeyCode::Esc => {
                if self.ui.input.starts_with('/') {
                    self.clear_input();
                }
            }
            KeyCode::Enter => {
                if shift {
                    self.insert_text("\n");
                } else {
                    self.submit_input().await;
                }
            }
            _ => {}
        }
    }

    fn handle_paste(&mut self, text: &str) {
        if self.pending_permission.is_some() || self.pending_plan.is_some() {
            return;
        }
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        self.insert_text(&normalized);
    }

    fn handle_mouse(&mut self, kind: MouseEventKind) {
        if self.pending_permission.is_some()
            || self.pending_plan.is_some()
            || self.ui.picker.is_some()
        {
            return;
        }
        let delta = match kind {
            MouseEventKind::ScrollUp => -3isize,
            MouseEventKind::ScrollDown => 3isize,
            _ => return,
        };
        if self.ui.panel.is_some() {
            self.scroll_panel(delta);
        } else {
            self.scroll_transcript(delta);
        }
    }

    fn conversation_metrics(&self) -> crate::ui::ScrollMetrics {
        let (width, height) = self.viewport;
        let layout = layout_areas(&self.ui, width, height);
        let lines = build_transcript_lines(&self.ui, layout.conversation.width.max(1) as usize);
        scroll_metrics(
            lines.len(),
            layout.conversation.height.max(1) as usize,
            self.ui.follow_tail,
            self.ui.scroll_top,
        )
    }

    fn transcript_scrollable(&self) -> bool {
        let metrics = self.conversation_metrics();
        metrics.max_scroll > 0 || !self.ui.follow_tail
    }

    fn scroll_transcript(&mut self, delta: isize) {
        let metrics = self.conversation_metrics();
        let current_top = if self.ui.follow_tail {
            metrics.max_scroll
        } else {
            self.ui.scroll_top.min(metrics.max_scroll)
        };
        let new_top = if delta < 0 {
            current_top.saturating_sub(delta.unsigned_abs())
        } else {
            current_top
                .saturating_add(delta as usize)
                .min(metrics.max_scroll)
        };
        if new_top >= metrics.max_scroll {
            self.ui.follow_tail = true;
            self.ui.scroll_top = 0;
        } else {
            self.ui.follow_tail = false;
            self.ui.scroll_top = new_top;
        }
    }

    fn scroll_transcript_page(&mut self, direction: isize) {
        let (width, height) = self.viewport;
        let layout = layout_areas(&self.ui, width, height);
        let step = layout.conversation.height.saturating_sub(1).max(1) as isize;
        self.scroll_transcript(direction * step);
    }

    fn jump_transcript_top(&mut self) {
        let metrics = self.conversation_metrics();
        if metrics.max_scroll == 0 {
            return;
        }
        self.ui.follow_tail = false;
        self.ui.scroll_top = 0;
    }

    fn jump_to_tail(&mut self) {
        self.ui.follow_tail = true;
        self.ui.scroll_top = 0;
    }

    fn panel_metrics(&self) -> (usize, usize) {
        let (width, height) = self.viewport;
        let layout = layout_areas(&self.ui, width, height);
        match (layout.region_panel, self.ui.panel.as_ref()) {
            (Some(rect), Some(panel)) => {
                let lines =
                    panel_content_lines_themed(panel, panel_inner_width(rect), &self.ui.theme)
                        .len();
                (lines, panel_inner_height(rect))
            }
            _ => (0, 1),
        }
    }

    fn scroll_panel(&mut self, delta: isize) {
        let (lines, height) = self.panel_metrics();
        let max_scroll = lines.saturating_sub(height);
        let Some(panel) = self.ui.panel.as_mut() else {
            return;
        };
        let current = panel.scroll.min(max_scroll);
        panel.scroll = if delta < 0 {
            current.saturating_sub(delta.unsigned_abs())
        } else {
            current.saturating_add(delta as usize).min(max_scroll)
        };
    }

    fn scroll_panel_page(&mut self, direction: isize) {
        let (_, height) = self.panel_metrics();
        let step = height.saturating_sub(1).max(1) as isize;
        self.scroll_panel(direction * step);
    }

    fn handle_panel_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.ui.panel = None,
            KeyCode::Up | KeyCode::Char('k') => self.scroll_panel(-1),
            KeyCode::Down | KeyCode::Char('j') => self.scroll_panel(1),
            KeyCode::PageUp => self.scroll_panel_page(-1),
            KeyCode::PageDown => self.scroll_panel_page(1),
            KeyCode::Home => {
                if let Some(panel) = self.ui.panel.as_mut() {
                    panel.scroll = 0;
                }
            }
            KeyCode::End => {
                let (lines, height) = self.panel_metrics();
                if let Some(panel) = self.ui.panel.as_mut() {
                    panel.scroll = lines.saturating_sub(height);
                }
            }
            _ => {}
        }
    }

    fn toggle_picker(&mut self) {
        if self.ui.panel.is_some() {
            self.ui.panel = None;
        }
        self.ui.picker = if self.ui.picker.is_some() {
            None
        } else {
            Some(PickerState::new())
        };
    }

    async fn handle_picker_key(&mut self, key: KeyEvent) {
        let count = PanelKind::PICKER.len();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.ui.picker = None,
            KeyCode::Up | KeyCode::Char('k') => {
                if let Some(picker) = self.ui.picker.as_mut() {
                    picker.selected = if picker.selected == 0 {
                        count - 1
                    } else {
                        picker.selected - 1
                    };
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(picker) = self.ui.picker.as_mut() {
                    picker.selected = (picker.selected + 1) % count;
                }
            }
            KeyCode::Home => {
                if let Some(picker) = self.ui.picker.as_mut() {
                    picker.selected = 0;
                }
            }
            KeyCode::End => {
                if let Some(picker) = self.ui.picker.as_mut() {
                    picker.selected = count - 1;
                }
            }
            KeyCode::Enter => {
                let selected = self.ui.picker.as_ref().map(|p| p.selected).unwrap_or(0);
                let kind = PanelKind::PICKER[selected.min(count - 1)];
                self.open_panel(kind).await;
            }
            _ => {}
        }
    }

    fn toggle_last_result(&mut self) {
        if let Some(index) = self
            .ui
            .items
            .iter()
            .rposition(|item| matches!(item.kind, ItemKind::Result { .. }))
        {
            self.ui.items[index].expanded = !self.ui.items[index].expanded;
        } else {
            self.add_system("RESULT", "No tool result is available to expand yet.");
        }
    }

    fn handle_ctrl_c(&mut self) {
        if let Some(active) = self.active.as_mut() {
            if active.cancel_requested {
                active.task.abort();
            } else {
                active.cancel.cancel();
                active.cancel_requested = true;
                self.pending_permission = None;
                self.ui.permission = None;
                self.pending_plan = None;
                self.ui.plan = None;
                self.add_system(
                    "CANCEL",
                    "Cancellation requested. Waiting for the provider or tool to stop...",
                );
            }
            return;
        }
        if self.ui.input.is_empty() {
            self.should_quit = true;
        } else {
            self.clear_input();
        }
    }

    fn handle_permission_key(&mut self, key: KeyEvent) {
        let action = {
            let Some(pending) = self.pending_permission.as_ref() else {
                return;
            };
            match key.code {
                KeyCode::Left | KeyCode::Up => PermissionAction::Move(if pending.selected == 0 {
                    2
                } else {
                    pending.selected - 1
                }),
                KeyCode::Right | KeyCode::Down | KeyCode::Tab => {
                    PermissionAction::Move((pending.selected + 1) % 3)
                }
                KeyCode::Char('1') | KeyCode::Char('y') | KeyCode::Char('Y') => {
                    PermissionAction::Confirm(Some(0))
                }
                KeyCode::Char('2') | KeyCode::Char('a') | KeyCode::Char('A') => {
                    PermissionAction::Confirm(Some(1))
                }
                KeyCode::Char('3')
                | KeyCode::Char('n')
                | KeyCode::Char('N')
                | KeyCode::Char('d')
                | KeyCode::Char('D') => PermissionAction::Confirm(Some(2)),
                KeyCode::Enter => PermissionAction::Confirm(None),
                KeyCode::Esc => PermissionAction::Confirm(Some(2)),
                _ => return,
            }
        };
        match action {
            PermissionAction::Move(index) => {
                if let Some(pending) = self.pending_permission.as_mut() {
                    pending.selected = index;
                }
                self.sync_permission_view();
            }
            PermissionAction::Confirm(index) => {
                if let (Some(pending), Some(index)) = (self.pending_permission.as_mut(), index) {
                    pending.selected = index;
                }
                self.confirm_permission();
            }
        }
    }

    fn confirm_permission(&mut self) {
        let Some(pending) = self.pending_permission.take() else {
            return;
        };
        let decision = match pending.selected {
            0 => PermissionDecision::AllowSession,
            1 => PermissionDecision::AllowProject,
            _ => PermissionDecision::Deny,
        };
        let _ = pending.responder.send(decision);
        self.ui.permission = None;
    }

    fn sync_permission_view(&mut self) {
        self.ui.permission = self
            .pending_permission
            .as_ref()
            .map(|pending| PermissionView::from_request(&pending.request, pending.selected));
    }

    fn receive_approval_prompt(&mut self, prompt: ApprovalPrompt) {
        if self.active.is_none() || self.pending_permission.is_some() {
            // No active turn or an earlier prompt is still open: fail closed.
            let _ = prompt.responder.send(PermissionDecision::Deny);
            return;
        }
        self.pending_permission = Some(PendingPermission {
            request: prompt.request,
            selected: 2,
            responder: prompt.responder,
        });
        self.sync_permission_view();
    }

    fn handle_plan_key(&mut self, key: KeyEvent) {
        let action = {
            let Some(pending) = self.pending_plan.as_ref() else {
                return;
            };
            match key.code {
                KeyCode::Left | KeyCode::Up => PermissionAction::Move(if pending.selected == 0 {
                    2
                } else {
                    pending.selected - 1
                }),
                KeyCode::Right | KeyCode::Down | KeyCode::Tab => {
                    PermissionAction::Move((pending.selected + 1) % 3)
                }
                KeyCode::Char('1') | KeyCode::Char('y') | KeyCode::Char('Y') => {
                    PermissionAction::Confirm(Some(0))
                }
                KeyCode::Char('2') | KeyCode::Char('e') | KeyCode::Char('E') => {
                    PermissionAction::Confirm(Some(1))
                }
                KeyCode::Char('3')
                | KeyCode::Char('n')
                | KeyCode::Char('N')
                | KeyCode::Char('d')
                | KeyCode::Char('D') => PermissionAction::Confirm(Some(2)),
                KeyCode::Enter => PermissionAction::Confirm(None),
                KeyCode::Esc => PermissionAction::Confirm(Some(2)),
                _ => return,
            }
        };
        match action {
            PermissionAction::Move(index) => {
                if let Some(pending) = self.pending_plan.as_mut() {
                    pending.selected = index;
                }
                self.sync_plan_view();
            }
            PermissionAction::Confirm(index) => {
                if let (Some(pending), Some(index)) = (self.pending_plan.as_mut(), index) {
                    pending.selected = index;
                }
                self.confirm_plan();
            }
        }
    }

    fn confirm_plan(&mut self) {
        let Some(pending) = self.pending_plan.take() else {
            return;
        };
        let decision = match pending.selected {
            0 => PlanDecision::Approve,
            1 => PlanDecision::Edit,
            _ => PlanDecision::Reject,
        };
        let _ = pending.responder.send(decision);
        self.ui.plan = None;
    }

    fn sync_plan_view(&mut self) {
        self.ui.plan = self
            .pending_plan
            .as_ref()
            .map(|pending| PlanView::from_plan(&pending.plan, pending.selected));
    }

    fn receive_plan_prompt(&mut self, prompt: PlanApprovalPrompt) {
        if self.active.is_none() || self.pending_permission.is_some() || self.pending_plan.is_some()
        {
            // No active turn or another prompt is open: fail closed.
            let _ = prompt.responder.send(PlanDecision::Reject);
            return;
        }
        self.pending_plan = Some(PendingPlan {
            plan: prompt.plan,
            selected: 2,
            responder: prompt.responder,
        });
        self.sync_plan_view();
    }

    fn handle_agent_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::StateChanged { to, .. } => {
                self.ui.state = to;
            }
            AgentEvent::TextDelta { delta } => {
                let Some(active) = self.active.as_mut() else {
                    return;
                };
                let existing = active.assistant_index.filter(|index| {
                    self.ui
                        .items
                        .get(*index)
                        .map(|item| item.kind == ItemKind::Assistant)
                        .unwrap_or(false)
                });
                match existing {
                    Some(index) => self.ui.items[index].body.push_str(&delta),
                    None => {
                        let index = self.ui.items.len();
                        self.ui.items.push(
                            TranscriptItem::new(ItemKind::Assistant, None, delta).streaming(),
                        );
                        active.assistant_index = Some(index);
                    }
                }
            }
            AgentEvent::ReasoningDelta { delta } => {
                // Only short provider-supplied summaries reach this event. Raw
                // private chain-of-thought is never requested or rendered.
                let Some(active) = self.active.as_mut() else {
                    return;
                };
                let existing = active.summary_index.filter(|index| {
                    self.ui
                        .items
                        .get(*index)
                        .map(|item| item.kind == ItemKind::System && item.streaming)
                        .unwrap_or(false)
                });
                match existing {
                    Some(index) => self.ui.items[index].body.push_str(&delta),
                    None => {
                        let index = self.ui.items.len();
                        self.ui.items.push(
                            TranscriptItem::new(ItemKind::System, Some("SUMMARY".into()), delta)
                                .streaming(),
                        );
                        active.summary_index = Some(index);
                    }
                }
            }
            AgentEvent::ToolCallRequested { call } => {
                if let Some(active) = self.active.as_mut() {
                    if let Some(index) = active.assistant_index.take() {
                        if let Some(item) = self.ui.items.get_mut(index) {
                            item.streaming = false;
                        }
                    }
                    active.summary_index = None;
                }
                let body = clip_inline(&call.arguments, 240);
                let index = self.ui.items.len();
                self.ui.items.push(TranscriptItem::new(
                    ItemKind::Tool,
                    Some(call.name),
                    if body.is_empty() {
                        "(no arguments)".into()
                    } else {
                        body
                    },
                ));
                if let Some(active) = self.active.as_mut() {
                    active.last_tool_index = Some(index);
                }
            }
            AgentEvent::PermissionRequested { .. } => {
                // The interactive prompt arrives through the approval channel.
            }
            AgentEvent::PermissionDecided {
                tool_name,
                decision,
                source,
                ..
            } => {
                if matches!(source.as_str(), "user" | "policy" | "cancelled") {
                    let label = match decision {
                        PermissionDecision::AllowSession => "allow for session",
                        PermissionDecision::AllowProject => "allow for project",
                        PermissionDecision::Deny => "deny",
                        PermissionDecision::Ask => "ask",
                    };
                    self.ui.items.push(TranscriptItem::new(
                        ItemKind::Permission,
                        Some(tool_name),
                        format!("{label} (source: {source})"),
                    ));
                }
            }
            AgentEvent::ToolStarted {
                tool_name, summary, ..
            } => {
                let updated = self
                    .active
                    .as_ref()
                    .and_then(|active| active.last_tool_index)
                    .and_then(|index| self.ui.items.get_mut(index))
                    .map(|item| {
                        if item.kind == ItemKind::Tool
                            && item.title.as_deref() == Some(tool_name.as_str())
                        {
                            item.body = summary.clone();
                            true
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                if !updated {
                    let index = self.ui.items.len();
                    self.ui.items.push(TranscriptItem::new(
                        ItemKind::Tool,
                        Some(tool_name),
                        summary,
                    ));
                    if let Some(active) = self.active.as_mut() {
                        active.last_tool_index = Some(index);
                    }
                }
            }
            AgentEvent::ToolResult { result } => {
                let title = if result.is_error {
                    format!("{} (error)", result.tool_name)
                } else {
                    result.tool_name.clone()
                };
                self.ui.items.push(
                    TranscriptItem::new(
                        ItemKind::Result {
                            error: result.is_error,
                        },
                        Some(title),
                        preview_result(&result.content, result.truncated),
                    )
                    .with_full(result.content.clone()),
                );
            }
            AgentEvent::Usage { usage, .. } => {
                self.ui.usage.add(usage);
            }
            AgentEvent::Warning { message } => {
                self.ui
                    .items
                    .push(TranscriptItem::new(ItemKind::Warning, None, message));
            }
            AgentEvent::PlanProposed { plan } => {
                if let Some(active) = self.active.as_mut() {
                    if let Some(index) = active.assistant_index.take() {
                        if let Some(item) = self.ui.items.get_mut(index) {
                            item.streaming = false;
                        }
                    }
                    active.summary_index = None;
                }
                let index = self.ui.items.len();
                self.ui.items.push(TranscriptItem::new(
                    ItemKind::Plan,
                    Some(plan.title.clone()),
                    plan.render_text(),
                ));
                if let Some(active) = self.active.as_mut() {
                    active.plan_index = Some(index);
                }
            }
            AgentEvent::PlanUpdated { plan } => {
                let updated = self
                    .active
                    .as_ref()
                    .and_then(|active| active.plan_index)
                    .and_then(|index| self.ui.items.get_mut(index))
                    .filter(|item| item.kind == ItemKind::Plan)
                    .map(|item| {
                        item.title = Some(plan.title.clone());
                        item.body = plan.render_text();
                    })
                    .is_some();
                if !updated {
                    let index = self.ui.items.len();
                    self.ui.items.push(TranscriptItem::new(
                        ItemKind::Plan,
                        Some(plan.title.clone()),
                        plan.render_text(),
                    ));
                    if let Some(active) = self.active.as_mut() {
                        active.plan_index = Some(index);
                    }
                }
            }
            AgentEvent::PlanDecided { decision, source } => {
                if decision == PlanDecision::Approve {
                    // Approving a plan switches the session's engine from Plan
                    // to Approval mode so execution still passes the permission gate.
                    self.ui.mode = ExecutionMode::Approval;
                }
                let label = match decision {
                    PlanDecision::Approve => {
                        "approved; execution continues through the permission gate"
                    }
                    PlanDecision::Edit => {
                        "edit requested; execution stopped so you can describe changes"
                    }
                    PlanDecision::Reject => "rejected; no changes were made",
                };
                self.ui.items.push(TranscriptItem::new(
                    ItemKind::System,
                    Some("PLAN".into()),
                    format!("{label} (source: {source})"),
                ));
            }
        }
    }

    async fn finish_active_turn(&mut self) {
        let Some(active) = self.active.take() else {
            return;
        };
        for item in &mut self.ui.items {
            item.streaming = false;
        }
        self.pending_permission = None;
        self.ui.permission = None;
        self.pending_plan = None;
        self.ui.plan = None;
        self.ui.turn_active = false;
        self.turn_started = None;
        match active.task.await {
            Ok(result) => {
                if let Some(err) = result.save_error {
                    self.add_error(format!("Turn output could not be saved: {err}"));
                }
                self.ui.usage = result.outcome.usage;
                self.ui.state = result.outcome.state;
                match result.outcome.state {
                    AgentState::Completed => {
                        if let Some(error) = result.outcome.error {
                            self.add_error(error);
                        }
                    }
                    AgentState::Cancelled => {
                        self.add_system(
                            "CANCELLED",
                            "Turn cancelled. Partial output was kept in the session.",
                        );
                    }
                    AgentState::Failed => {
                        let message = result
                            .outcome
                            .error
                            .unwrap_or_else(|| "Turn failed without an error message.".into());
                        self.add_error(message);
                    }
                    other => {
                        if let Some(error) = result.outcome.error {
                            self.add_error(format!("{other}: {error}"));
                        }
                    }
                }
            }
            Err(err) if err.is_cancelled() => {
                self.ui.state = AgentState::Cancelled;
                self.add_system("CANCELLED", "Turn aborted by a second interrupt.");
            }
            Err(err) => {
                self.ui.state = AgentState::Failed;
                self.add_error(format!("Turn task failed: {err}"));
            }
        }
    }

    fn add_system(&mut self, title: &str, body: impl Into<String>) {
        self.ui.items.push(TranscriptItem::new(
            ItemKind::System,
            Some(title.to_string()),
            body,
        ));
    }

    fn add_error(&mut self, body: impl Into<String>) {
        self.ui
            .items
            .push(TranscriptItem::new(ItemKind::Error, None, body));
    }

    fn clear_input(&mut self) {
        self.ui.input.clear();
        self.ui.cursor = 0;
        self.history_pos = None;
        self.ui.slash_index = 0;
    }

    fn set_input(&mut self, text: String) {
        self.ui.input = text;
        self.ui.cursor = self.ui.input.len();
        self.ui.slash_index = 0;
    }

    fn insert_text(&mut self, text: &str) {
        let cursor = clamp_boundary(&self.ui.input, self.ui.cursor);
        self.ui.input.insert_str(cursor, text);
        self.ui.cursor = cursor + text.len();
        self.history_pos = None;
        self.ui.slash_index = 0;
    }

    fn backspace(&mut self) {
        let cursor = clamp_boundary(&self.ui.input, self.ui.cursor);
        if cursor == 0 {
            return;
        }
        let previous = self.ui.input[..cursor]
            .char_indices()
            .next_back()
            .map(|(index, _)| index)
            .unwrap_or(0);
        self.ui.input.replace_range(previous..cursor, "");
        self.ui.cursor = previous;
        self.history_pos = None;
        self.ui.slash_index = 0;
    }

    fn delete_forward(&mut self) {
        let cursor = clamp_boundary(&self.ui.input, self.ui.cursor);
        if cursor >= self.ui.input.len() {
            return;
        }
        let len = self.ui.input[cursor..]
            .chars()
            .next()
            .map(|ch| ch.len_utf8())
            .unwrap_or(0);
        self.ui.input.replace_range(cursor..cursor + len, "");
        self.history_pos = None;
        self.ui.slash_index = 0;
    }

    fn move_cursor_left(&mut self) {
        let cursor = clamp_boundary(&self.ui.input, self.ui.cursor);
        let previous = self.ui.input[..cursor]
            .char_indices()
            .next_back()
            .map(|(index, _)| index)
            .unwrap_or(0);
        self.ui.cursor = previous;
    }

    fn move_cursor_right(&mut self) {
        let cursor = clamp_boundary(&self.ui.input, self.ui.cursor);
        if cursor >= self.ui.input.len() {
            return;
        }
        let len = self.ui.input[cursor..]
            .chars()
            .next()
            .map(|ch| ch.len_utf8())
            .unwrap_or(0);
        self.ui.cursor = cursor + len;
    }

    fn set_cursor(&mut self, cursor: usize) {
        self.ui.cursor = clamp_boundary(&self.ui.input, cursor);
    }

    fn history_up(&mut self) {
        if self.input_history.is_empty() {
            return;
        }
        let next = match self.history_pos {
            None => self.input_history.len() - 1,
            Some(0) => 0,
            Some(index) => index - 1,
        };
        self.history_pos = Some(next);
        let text = self.input_history[next].clone();
        self.set_input(text);
    }

    fn history_down(&mut self) {
        let Some(index) = self.history_pos else {
            return;
        };
        if index + 1 < self.input_history.len() {
            self.history_pos = Some(index + 1);
            let text = self.input_history[index + 1].clone();
            self.set_input(text);
        } else {
            self.history_pos = None;
            self.set_input(String::new());
        }
    }

    fn last_result_full(&self) -> Option<(String, String)> {
        self.ui.items.iter().rev().find_map(|item| {
            if matches!(item.kind, ItemKind::Result { .. }) {
                let title = item.title.clone().unwrap_or_else(|| "tool result".into());
                let body = item.full.clone().unwrap_or_else(|| item.body.clone());
                Some((title, body))
            } else {
                None
            }
        })
    }

    /// Open one of the scrollable panels with live data from the runtime.
    async fn open_panel(&mut self, kind: PanelKind) {
        self.ui.picker = None;
        let panel = match kind {
            PanelKind::Help => PanelState::new(
                kind,
                "Help",
                format!(
                    "{}\n\nCurrent session: {}\nUse /sessions to list recent sessions with full ids.",
                    help_text(),
                    self.session_id
                ),
            ),
            PanelKind::Result => match self.last_result_full() {
                Some((title, body)) => {
                    PanelState::new(kind, format!("Result · {title}"), body)
                }
                None => PanelState::new(
                    kind,
                    "Result",
                    "No tool result is available in this session yet.",
                ),
            },
            PanelKind::Plan => match self.runtime.storage().latest_plan(&self.session_id) {
                Ok(Some(stored)) => {
                    let plan = stored.plan;
                    PanelState::new(
                        kind,
                        format!("Plan · {}", plan.title),
                        format!("status: {}\n\n{}", plan.status.as_str(), plan.render_text()),
                    )
                }
                Ok(None) => PanelState::new(
                    kind,
                    "Plan",
                    "No plan has been submitted in this session yet. Use /plan mode and ask Aurel to propose a plan.",
                ),
                Err(err) => PanelState::new(kind, "Plan", format!("Could not load plan: {err}")),
            },
            PanelKind::Permissions => match self.runtime.permission_summary(&self.session_id).await {
                Ok(summary) => PanelState::new(
                    kind,
                    "Permissions",
                    format!("{}\n\n{}", permission_summary_text(&summary), permissions_edit_text()),
                ),
                Err(err) => PanelState::new(
                    kind,
                    "Permissions",
                    format!("Could not load permissions: {err}"),
                ),
            },
            PanelKind::Diff => match self.runtime.session_diff(&self.session_id) {
                Ok(diff) if diff.files.is_empty() => PanelState::new(
                    kind,
                    "Diff",
                    "No journaled session changes to show. File mutations made through tools are tracked here until rolled back with /undo.",
                ),
                Ok(diff) => PanelState::new(
                    kind,
                    format!("Diff · {} file(s)", diff.files.len()),
                    diff.unified,
                ),
                Err(err) => PanelState::new(kind, "Diff", format!("Could not load diff: {err}")),
            },
            PanelKind::Context => match self.runtime.context_overview(&self.session_id).await {
                Ok(assembled) => PanelState::new(
                    kind,
                    "Context · next request",
                    context_panel_body(&assembled, &self.project),
                ),
                Err(err) => PanelState::new(kind, "Context", format!("Could not load context: {err}")),
            },
            PanelKind::Memory => {
                let status = self.runtime.memory_status();
                let state = if status.exists {
                    format!("present ({} bytes)", status.bytes)
                } else {
                    "no file yet".into()
                };
                PanelState::new(
                    kind,
                    "Memory",
                    format!(
                        "persistent_memory: {}\npath: {}\nfile: {}\n\nProject memory is included as untrusted project data when enabled. Memory writing from tools arrives in a later phase.",
                        yes_no(status.enabled),
                        status.path,
                        state
                    ),
                )
            }
            PanelKind::Git => PanelState::new(kind, "Git", self.git_panel_body()),
            PanelKind::Info => return,
        };
        self.ui.panel = Some(panel);
    }

    fn open_info_panel(&mut self, title: &str, body: impl Into<String>) {
        self.ui.picker = None;
        self.ui.panel = Some(PanelState::new(PanelKind::Info, title, body));
    }

    fn git_panel_body(&self) -> String {
        let mut body = format!(
            "root: {}\nbranch: {}\n\n",
            self.project.root, self.project.branch
        );
        match std::process::Command::new("git")
            .args(["status", "--short", "--branch"])
            .current_dir(&self.project.root)
            .output()
        {
            Ok(output) if output.status.success() => {
                body.push_str("git status --short --branch:\n");
                let status = String::from_utf8_lossy(&output.stdout);
                if status.trim().is_empty() {
                    body.push_str("(clean)\n");
                } else {
                    body.push_str(status.trim_end());
                    body.push('\n');
                }
            }
            Ok(output) => {
                body.push_str(&format!(
                    "git status exited with {}: {}\n",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            Err(err) => body.push_str(&format!("git status unavailable: {err}\n")),
        }
        body.push_str("\nAUREL never runs git commit, push or reset automatically. Use tools or scripts explicitly.");
        body
    }

    async fn submit_input(&mut self) {
        let raw = self.ui.input.trim().to_string();
        if raw.is_empty() {
            return;
        }
        if self.active.is_some() {
            self.add_system(
                "BUSY",
                "A turn is running. Press Ctrl+C to cancel it before sending another message.",
            );
            return;
        }
        self.clear_input();
        self.ui.notice = None;
        self.input_history.push(raw.clone());
        if self.input_history.len() > 100 {
            self.input_history.remove(0);
        }
        if raw.starts_with('/') {
            self.handle_slash(&raw).await;
            return;
        }
        self.ui
            .items
            .push(TranscriptItem::new(ItemKind::User, None, raw.clone()));
        self.jump_to_tail();
        self.begin_turn(raw).await;
    }

    async fn begin_turn(&mut self, input: String) {
        self.ui.turn_active = true;
        self.ui.state = AgentState::Initializing;
        self.ui.usage = TokenUsage::default();
        self.ui.turn_elapsed_ms = 0;
        self.ui.spinner_tick = 0;
        self.turn_started = Some(Instant::now());
        let request = TurnRequest {
            session_id: self.session_id.clone(),
            input,
            mode: None,
        };
        match self
            .runtime
            .start_turn_with_plan_approval(
                request,
                self.approval_handler.clone(),
                self.plan_approval_handler.clone(),
            )
            .await
        {
            Ok(handle) => {
                self.active = Some(ActiveTurn {
                    events: handle.events,
                    cancel: handle.cancel,
                    task: handle.task,
                    assistant_index: None,
                    summary_index: None,
                    last_tool_index: None,
                    plan_index: None,
                    cancel_requested: false,
                });
            }
            Err(err) => {
                self.ui.turn_active = false;
                self.ui.state = AgentState::Failed;
                self.add_error(format!("Could not start turn: {err}"));
            }
        }
    }

    async fn handle_slash(&mut self, input: &str) {
        let trimmed = input.trim();
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let command = parts.next().unwrap_or("").to_ascii_lowercase();
        let arg = parts.next().unwrap_or("").trim();
        match command.as_str() {
            "/help" => self.open_panel(PanelKind::Help).await,
            "/exit" | "/quit" => self.should_quit = true,
            "/theme" => {
                if arg.is_empty() {
                    let current = self.ui.theme.name;
                    self.add_system(
                        "THEME",
                        format!(
                            "Current theme: {current}. Use /theme obsidian, /theme graphite or /theme ivory."
                        ),
                    );
                } else {
                    match Theme::from_name(&arg.to_ascii_lowercase()) {
                        Some(theme) => {
                            self.ui.theme = theme;
                            self.add_system("THEME", format!("Theme set to {}. Use /theme to see options; AUREL_THEME sets it at startup.", theme.name));
                        }
                        None => self.add_error(format!(
                            "Unknown theme '{arg}'. Available: obsidian, graphite, ivory."
                        )),
                    }
                }
            }
            "/git" => self.open_panel(PanelKind::Git).await,
            "/model" => {
                if arg.is_empty() {
                    let current = self.model.clone();
                    let provider = self.provider.clone();
                    self.add_system("MODEL", format!("current: {current} (provider: {provider})"));
                } else {
                    match self.runtime.update_session_selection(&self.session_id, None, Some(arg)) {
                        Ok(session) => {
                            self.model = session.model.clone();
                            self.ui.model = session.model;
                            self.add_system(
                                "MODEL",
                                format!(
                                    "Model set to {}. It is validated when the next turn starts; use /models to see available models.",
                                    self.model
                                ),
                            );
                        }
                        Err(err) => self.add_error(format!("/model failed: {err}")),
                    }
                }
            }
            "/models" => {
                let cancel = CancellationToken::new();
                match self.runtime.discover_models(Some(&self.provider), &cancel).await {
                    Ok(models) => {
                        let body = if models.is_empty() {
                            format!(
                                "Provider '{}' returned no models. Pull or configure a model and retry.",
                                self.provider
                            )
                        } else {
                            models
                                .iter()
                                .map(|model| {
                                    let marker = if model.matches_id(&self.model) { "*" } else { " " };
                                    let caps = &model.capabilities;
                                    let context = caps
                                        .context_window
                                        .map(|v| v.to_string())
                                        .unwrap_or_else(|| "unknown".into());
                                    format!(
                                        "{marker} {}  [context: {}, tools: {}, usage: {}]",
                                        model.id,
                                        context,
                                        yes_no(caps.tool_calls),
                                        yes_no(caps.usage_reporting)
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join("\n")
                        };
                        self.open_info_panel(
                            "Models",
                            format!("Provider: {}\n{body}", self.provider),
                        );
                    }
                    Err(err) => self.add_error(format!("/models failed: {err}")),
                }
            }
            "/provider" => {
                if arg.is_empty() {
                    let current = self.provider.clone();
                    let list = self
                        .runtime
                        .providers()
                        .into_iter()
                        .map(|status| {
                            let endpoint = status.endpoint.unwrap_or_else(|| "-".into());
                            format!(
                                "  {}  [{}]  {}  ({})",
                                status.id,
                                status.availability.label(),
                                endpoint,
                                status.auth
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    self.open_info_panel(
                        "Providers",
                        format!("current: {current}\navailable and planned:\n{list}"),
                    );
                } else {
                    match self
                        .runtime
                        .update_session_selection(&self.session_id, Some(arg), None)
                    {
                        Ok(session) => {
                            self.provider = session.provider.clone();
                            self.ui.provider = session.provider;
                            self.add_system(
                                "PROVIDER",
                                format!(
                                    "Provider set to {}. Current model: {}. Switching providers never changes the model automatically; use /models and /model <id>.",
                                    self.provider, self.model
                                ),
                            );
                        }
                        Err(err) => self.add_error(format!("/provider failed: {err}")),
                    }
                }
            }
            "/plan" => self.switch_mode(ExecutionMode::Plan).await,
            "/auto" => self.switch_mode(ExecutionMode::Auto).await,
            "/approve" => self.switch_mode(ExecutionMode::Approval).await,
            "/context" => self.open_panel(PanelKind::Context).await,
            "/memory" => self.open_panel(PanelKind::Memory).await,
            "/tools" => {
                let registry = ToolRegistry::with_builtin_tools();
                let body = registry
                    .entries()
                    .into_iter()
                    .map(|(definition, permissions)| {
                        let perms = permissions
                            .iter()
                            .map(|p| p.as_str())
                            .collect::<Vec<_>>()
                            .join(", ");
                        format!("{}  [{}]\n  {}", definition.name, perms, definition.description)
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                self.open_info_panel(
                    "Tools",
                    format!("Built-in tools in this build:\n{body}\n\nAll tool output is treated as untrusted data."),
                );
            }
            "/permissions" => {
                let edit = match parse_permission_edit(arg) {
                    Ok(edit) => edit,
                    Err(err) => {
                        self.add_error(format!("/permissions: {err}"));
                        return;
                    }
                };
                match edit {
                    None => self.open_panel(PanelKind::Permissions).await,
                    Some(edit) => {
                        match self
                            .runtime
                            .apply_permission_edit(&self.session_id, edit)
                            .await
                        {
                            Ok(summary) => {
                                self.add_system("PERMISSIONS", "Permission policy updated.");
                                self.ui.panel = Some(PanelState::new(
                                    PanelKind::Permissions,
                                    "Permissions",
                                    format!(
                                        "{}\n\n{}",
                                        permission_summary_text(&summary),
                                        permissions_edit_text()
                                    ),
                                ));
                            }
                            Err(err) => self.add_error(format!("/permissions failed: {err}")),
                        }
                    }
                }
            }
            "/sessions" => match self.runtime.list_sessions(10) {
                Ok(sessions) => {
                    let mut lines = vec!["Reopen a session with `aurel --session <id>` or `aurel --resume`.".to_string()];
                    for session in sessions {
                        let marker = if session.id == self.session_id { "*" } else { " " };
                        let title = if session.title.trim().is_empty() { "(untitled)" } else { session.title.as_str() };
                        lines.push(format!(
                            "{marker} {}  {} / {}  {}  {}\n    {}",
                            session.id, session.provider, session.model, session.updated_at, title, session.project_root
                        ));
                    }
                    self.open_info_panel("Sessions", lines.join("\n"));
                }
                Err(err) => self.add_error(format!("/sessions failed: {err}")),
            },
            "/clear" => {
                match self
                    .runtime
                    .create_session(Some(&self.provider), Some(&self.model))
                {
                    Ok(session) => {
                        self.session_id = session.id.clone();
                        self.provider = session.provider.clone();
                        self.model = session.model.clone();
                        self.ui.items.clear();
                        self.ui.input.clear();
                        self.ui.cursor = 0;
                        self.ui.usage = TokenUsage::default();
                        self.ui.state = AgentState::Initializing;
                        self.ui.turn_active = false;
                        self.ui.permission = None;
                        self.ui.plan = None;
                        self.ui.panel = None;
                        self.ui.picker = None;
                        self.jump_to_tail();
                        self.ui.provider = session.provider.clone();
                        self.ui.model = session.model.clone();
                        self.ui.session_short = short_id(&session.id);
                        let mode = self.ui.mode;
                        if let Err(err) = self.runtime.set_session_mode(&session.id, mode).await {
                            self.add_error(format!("Could not apply session mode: {err}"));
                        }
                        self.ui.push(TranscriptItem::new(
                            ItemKind::Welcome,
                            None,
                            welcome_text(&self.project, &session.provider, &session.model, false),
                        ));
                        self.ui.notice = Some(format!(
                            "Session {} · previous session saved",
                            short_id(&session.id)
                        ));
                    }
                    Err(err) => self.add_error(format!("/clear failed: {err}")),
                }
            }
            "/diff" => self.open_panel(PanelKind::Diff).await,
            "/undo" => match self.runtime.rollback_session(&self.session_id) {
                Ok(report) => self.add_system("ROLLBACK", report.summary()),
                Err(err) => self.add_error(format!("/undo failed: {err}")),
            },
            "/verify" => self.add_system(
                "NOT AVAILABLE",
                "/verify is planned for a later phase. The verification engine is not implemented in this build; Phase 2 only checks the response shape.",
            ),
            "/benchmark" => self.add_system(
                "NOT AVAILABLE",
                "/benchmark is planned for a later phase. No benchmark was run.",
            ),
            "/agents" => self.add_system(
                "NOT AVAILABLE",
                "/agents is planned for a later phase. Subagents do not exist in this build.",
            ),
            other => self.add_system(
                "SLASH",
                format!("Unknown command '{other}'. Type /help to see available commands."),
            ),
        }
    }

    async fn switch_mode(&mut self, mode: ExecutionMode) {
        match self.runtime.set_session_mode(&self.session_id, mode).await {
            Ok(()) => {
                self.ui.mode = mode;
                let explanation = match mode {
                    ExecutionMode::Plan => {
                        "Execution mode set to plan for this session. Only read-only tools can run; mutating tools are denied. submit_plan asks for approval in a panel before any write or command."
                    }
                    ExecutionMode::Auto => {
                        "Execution mode set to auto for this session. The plan gate is skipped. Permission checks still apply: project tools run without prompts, but hard-denied operations are refused, network stays denied unless security.allow_network is true, and external directories, MCP tools, and delete require grants or stay denied."
                    }
                    ExecutionMode::Approval => {
                        "Execution mode set to approval for this session. The plan gate is skipped; tools still ask at the permission boundary."
                    }
                };
                self.add_system("MODE", explanation);
            }
            Err(err) => self.add_error(format!("Could not change mode: {err}")),
        }
    }
}

fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

fn yes_no(value: bool) -> &'static str {
    if value {
        "yes"
    } else {
        "no"
    }
}

fn welcome_text(project: &ProjectInfo, provider: &str, model: &str, welcome_back: bool) -> String {
    format!(
        "AUREL\nAI ENGINEERING RUNTIME\n\n{}\nProject: {}\nBranch: {}\nModel: {}\nProvider: {}\n\nWhat are we building today?",
        if welcome_back { "Welcome back." } else { "Welcome." },
        project.name,
        project.branch,
        model,
        provider
    )
}

fn history_items(messages: &[StoredMessage]) -> Vec<TranscriptItem> {
    let mut items = Vec::new();
    for record in messages {
        let message = &record.message;
        match message.role {
            Role::User => {
                items.push(TranscriptItem::new(
                    ItemKind::User,
                    None,
                    message.content.clone(),
                ));
            }
            Role::Assistant => {
                if !message.content.trim().is_empty() {
                    items.push(TranscriptItem::new(
                        ItemKind::Assistant,
                        None,
                        message.content.clone(),
                    ));
                }
                for call in &message.tool_calls {
                    items.push(TranscriptItem::new(
                        ItemKind::Tool,
                        Some(call.name.clone()),
                        clip_inline(&call.arguments, 240),
                    ));
                }
            }
            Role::Tool => {
                let error = looks_like_tool_error(&message.content);
                let name = message.name.clone().unwrap_or_else(|| "tool".into());
                let title = if error {
                    format!("{name} (error)")
                } else {
                    name
                };
                items.push(
                    TranscriptItem::new(
                        ItemKind::Result { error },
                        Some(title),
                        preview_result(&message.content, false),
                    )
                    .with_full(message.content.clone()),
                );
            }
            Role::System => {}
        }
    }
    items
}

fn looks_like_tool_error(content: &str) -> bool {
    content.starts_with("Permission denied")
        || content.starts_with("Unknown tool")
        || content.starts_with("Tool '")
            && (content.contains(" failed")
                || content.contains(" timed out")
                || content.contains(" cancelled"))
        || content.starts_with("Tool call")
}

/// Show a bounded preview in the transcript. The full tool result is still
/// stored in SQLite and sent to the model.
fn preview_result(content: &str, truncated: bool) -> String {
    const MAX_LINES: usize = 8;
    const MAX_LINE_CHARS: usize = 240;
    const MAX_CHARS: usize = 900;
    if content.is_empty() {
        return "(empty result)".into();
    }
    let total_lines = content.lines().count();
    let mut clipped = truncated || total_lines > MAX_LINES;
    let mut out = content
        .lines()
        .take(MAX_LINES)
        .map(|line| {
            if line.chars().count() > MAX_LINE_CHARS {
                clipped = true;
                format!(
                    "{}...",
                    line.chars().take(MAX_LINE_CHARS).collect::<String>()
                )
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    if out.chars().count() > MAX_CHARS {
        out = out.chars().take(MAX_CHARS).collect();
        clipped = true;
    }
    if clipped {
        let shown_lines = out.lines().count();
        let more_lines = total_lines.saturating_sub(shown_lines);
        if more_lines > 0 {
            out.push_str(&format!(
                "\n… {more_lines} more lines, press Ctrl+O or open the panel to see all"
            ));
        } else {
            out.push_str("\n… preview clipped, press Ctrl+O or open the panel to see all");
        }
    }
    out
}

fn permissions_edit_text() -> &'static str {
    "Edit forms:\n  /permissions policy ask|deny\n  /permissions allow session <permission>\n  /permissions allow project <permission>\n  /permissions revoke session <permission>\n  /permissions revoke project <permission>\n  /permissions clear session\n\nPermissions: read_project, write_project, delete, run_commands, install_dependencies, modify_git, network, external_directories, mcp_tools. Edits affect this session and durable grants in storage, never config.toml."
}

fn context_panel_body(assembled: &AssembledContext, project: &ProjectInfo) -> String {
    let budget = assembled
        .budget_tokens
        .map(|b| format!("{b} tokens"))
        .unwrap_or_else(|| "unknown until the provider reports a context window".into());
    let window = assembled
        .context_window
        .map(|w| format!("{w} tokens"))
        .unwrap_or_else(|| "not reported yet for this provider".into());
    let mut body = format!(
        "project: {} ({})\nbranch: {}\nmodel context window: {}\nactive budget: {}\nnext request estimate: ~{} tokens (sections below)\nsections:\n",
        project.name,
        project.root,
        project.branch,
        window,
        budget,
        assembled.estimated_tokens
    );
    for section in &assembled.sections {
        let quota = section
            .quota_tokens
            .map(|q| format!("{q} tokens"))
            .unwrap_or_else(|| "fixed cap".into());
        body.push_str(&format!(
            "  {:<12} ~{} tokens  bytes {}/{}  quota: {}{}\n",
            section.kind.as_str(),
            section.estimated_tokens,
            section.included_bytes,
            section.original_bytes,
            quota,
            if section.truncated {
                "  [truncated]"
            } else {
                ""
            }
        ));
    }
    if !assembled.truncations.is_empty() {
        body.push_str("truncations:\n");
        for line in &assembled.truncations {
            body.push_str(&format!("  - {line}\n"));
        }
    }
    if !assembled.warnings.is_empty() {
        body.push_str("warnings:\n");
        for warning in &assembled.warnings {
            body.push_str(&format!("  - {warning}\n"));
        }
    }
    body.trim_end().to_string()
}

fn clip_inline(text: &str, max_chars: usize) -> String {
    let single = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if single.chars().count() > max_chars {
        format!("{}...", single.chars().take(max_chars).collect::<String>())
    } else {
        single
    }
}

fn clamp_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn help_text() -> String {
    [
        "Commands available in this build:",
        "  /help            Open this help panel",
        "  /plan            Planning mode: read-only exploration, then a plan approval panel",
        "  /auto            Auto mode: skips the plan gate, permission checks still apply",
        "  /approve         Approval mode: skips the plan gate, tools still ask for permission",
        "  /model [id]      Show or set the model for this session",
        "  /models          Open models discovered from the current provider",
        "  /provider [id]   Open providers or switch provider",
        "  /context         Open the next request context panel with token and byte sizes",
        "  /memory          Open project memory status",
        "  /git             Open branch and working tree status",
        "  /tools           Open built-in tools and required permissions",
        "  /permissions     Open or edit the effective permission policy (see below)",
        "  /diff            Open the unified diff panel of journaled session changes",
        "  /undo            Roll back journaled file changes from this session in reverse order",
        "  /sessions        Open recent sessions (reopen with --session <id> or --resume)",
        "  /theme [name]    Switch theme: obsidian, graphite, ivory",
        "  /clear           Start a new session and clear the view",
        "  /exit            Quit AUREL",
        "",
        "Scrolling:",
        "  Up / Down        Scroll the transcript one line (or panel when open)",
        "  PgUp / PgDn      Scroll by a page; Shift+PgUp/PgDn works too",
        "  Home / End       Jump to top / tail when the input is empty",
        "  Mouse wheel      Scroll the transcript or the open panel",
        "  End              Jump back to the tail and resume auto-follow",
        "  Scrolling up pauses auto-follow and shows 'N new lines below'.",
        "  Plain-text log   Printed to stdout before/after the full-screen view.",
        "",
        "Keys and panels:",
        "  Enter            Send; Shift+Enter or Ctrl+J inserts a newline",
        "  Ctrl+O           Expand or collapse the last tool result",
        "  Ctrl+P           Open the panel list (Plan, Permissions, Diff, Context, Memory, Git, Help, Result)",
        "  F1 or ?         Open this help panel (when the input is empty)",
        "  Esc              Close the panel/picker, or dismiss the slash menu",
        "  Tab              Complete the selected slash command; Up/Down navigate slash matches",
        "  Up / Down        Input history when the input is non-empty or the transcript fits; Ctrl+Up/Down always",
        "  Ctrl+C           Cancel a running turn, clear typed input, or exit when input is empty",
        "  Permission and plan prompts: Left/Right/Tab choose; 1/2/3 select; y/a/n/d answer permission; Enter confirms; Esc denies or rejects.",
        "  Copy text: the plain-text log keeps the whole session, or hold Shift while selecting.",
        "",
        "Permission edits:",
        "  /permissions policy ask|deny",
        "  /permissions allow session <permission>",
        "  /permissions allow project <permission>",
        "  /permissions revoke session <permission>",
        "  /permissions revoke project <permission>",
        "  /permissions clear session",
        "  Permissions: read_project write_project delete run_commands install_dependencies modify_git network external_directories mcp_tools",
        "",
        "Planned for later phases and NOT available yet: /verify /benchmark /agents",
    ]
    .join("\n")
}

fn permission_summary_text(summary: &PermissionSummary) -> String {
    let list = |items: &[PermissionClass]| {
        if items.is_empty() {
            "(none)".to_string()
        } else {
            items
                .iter()
                .map(|p| p.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        }
    };
    format!(
        "mode: {}\ndefault_policy: {}\nallow_network: {}\nsession grants: {}\nproject grants: {}\n\nTools are denied by default. Answers at a prompt are: allow for session, allow for project, or deny.",
        summary.mode.as_str(),
        summary.default_policy,
        summary.allow_network,
        list(&summary.session_grants),
        list(&summary.project_grants)
    )
}

fn parse_permission_edit(arg: &str) -> Result<Option<PermissionEdit>, String> {
    let tokens = arg.split_whitespace().collect::<Vec<_>>();
    if tokens.is_empty() {
        return Ok(None);
    }
    let permission = |raw: &str| {
        raw.parse::<PermissionClass>()
            .map_err(|_| format!("unknown permission '{raw}'"))
    };
    match tokens.as_slice() {
        ["policy", value] => Ok(Some(PermissionEdit::SetDefaultPolicy(
            value.parse::<DefaultPolicy>()?,
        ))),
        ["allow", "session", name] => Ok(Some(PermissionEdit::AllowSession(permission(name)?))),
        ["allow", "project", name] => Ok(Some(PermissionEdit::AllowProject(permission(name)?))),
        ["revoke", "session", name] => Ok(Some(PermissionEdit::RevokeSession(permission(name)?))),
        ["revoke", "project", name] => Ok(Some(PermissionEdit::RevokeProject(permission(name)?))),
        ["clear", "session"] => Ok(Some(PermissionEdit::ClearSession)),
        _ => Err(
            "expected 'policy ask|deny', 'allow|revoke session|project <permission>', or 'clear session'"
                .into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aurel_config::{AppConfig, AurelPaths};
    use aurel_models::{MockProvider, MockTurn};
    use aurel_protocol::ToolCall;
    use aurel_storage::Storage;
    use std::time::Duration;

    struct AppFixture {
        app: App,
        mock: Arc<MockProvider>,
        storage: Arc<Storage>,
        _dir: tempfile::TempDir,
    }

    async fn fixture() -> AppFixture {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("acme");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(project.join("README.md"), "# Acme\nhello from readme\n").unwrap();
        let paths = AurelPaths::custom(dir.path().join("config"), dir.path().join("data"));
        let mut config = AppConfig::defaults();
        config.general.default_provider = "mock".into();
        config.general.default_model = "mock-model".into();
        let storage = Arc::new(Storage::open_in_memory().unwrap());
        let mut runtime = Runtime::with_storage(paths, config, &project, storage.clone()).unwrap();
        let mock = Arc::new(MockProvider::single_model());
        runtime.register_provider(mock.clone());
        let session = runtime.create_session(None, None).unwrap();
        let app = App::new(
            Arc::new(runtime),
            TuiOptions {
                session_id: session.id,
                mode_override: None,
                resumed: false,
            },
        )
        .await
        .unwrap();
        AppFixture {
            app,
            mock,
            storage,
            _dir: dir,
        }
    }

    enum TestWake {
        Event(Option<AgentEvent>),
        Prompt(Option<ApprovalPrompt>),
        PlanPrompt(Option<PlanApprovalPrompt>),
    }

    /// Wait for the next agent event or approval prompt without a terminal.
    async fn next_wake(app: &mut App) -> TestWake {
        let active = app.active.as_mut().expect("an active turn");
        tokio::select! {
            event = active.events.recv() => TestWake::Event(event),
            prompt = app.approval_rx.recv() => TestWake::Prompt(prompt),
            plan_prompt = app.plan_rx.recv() => TestWake::PlanPrompt(plan_prompt),
        }
    }

    /// Drain the active turn to completion, denying any unexpected prompt.
    async fn drain_turn(app: &mut App) {
        while app.active.is_some() {
            match next_wake(app).await {
                TestWake::Event(Some(event)) => app.handle_agent_event(event),
                TestWake::Prompt(Some(prompt)) => {
                    let _ = prompt.responder.send(PermissionDecision::Deny);
                }
                TestWake::PlanPrompt(Some(prompt)) => {
                    let _ = prompt.responder.send(PlanDecision::Reject);
                }
                TestWake::Event(None) | TestWake::Prompt(None) | TestWake::PlanPrompt(None) => {
                    break
                }
            }
        }
        app.finish_active_turn().await;
    }

    fn last_item(app: &App) -> &TranscriptItem {
        app.ui().items.last().expect("a transcript item")
    }

    fn last_panel(app: &App) -> &PanelState {
        app.ui().panel.as_ref().expect("an open panel")
    }

    #[tokio::test]
    async fn ctrl_c_gracefully_cancels_streaming_and_keeps_partial_output() {
        let mut fx = fixture().await;
        fx.mock.queue(
            MockTurn::chunks(["Partial ", "never sent"])
                .with_delay(Duration::from_millis(40))
                .hang_after_chunks(1),
        );
        fx.app.set_input("Stream please".into());
        fx.app.submit_input().await;
        assert!(fx.app.ui.turn_active);
        assert!(fx.app.ui.input.is_empty(), "Enter clears the input");
        assert_eq!(fx.app.ui.items[1].kind, ItemKind::User);

        // Process agent events until the first streamed text appears.
        loop {
            match next_wake(&mut fx.app).await {
                TestWake::Event(Some(event)) => {
                    let is_delta = matches!(event, AgentEvent::TextDelta { .. });
                    fx.app.handle_agent_event(event);
                    if is_delta {
                        break;
                    }
                }
                _ => panic!("expected the first streamed text delta"),
            }
        }
        assert!(fx
            .app
            .ui
            .items
            .iter()
            .any(|item| item.kind == ItemKind::Assistant
                && item.body == "Partial "
                && item.streaming));

        // First Ctrl+C requests a graceful cancel.
        fx.app
            .handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
            .await;
        assert!(fx.app.active.as_ref().unwrap().cancel_requested);
        assert_eq!(last_item(&fx.app).title.as_deref(), Some("CANCEL"));

        drain_turn(&mut fx.app).await;
        assert_eq!(fx.app.ui.state, AgentState::Cancelled);
        assert!(!fx.app.ui.turn_active);
        assert!(
            !fx.app.should_quit,
            "cancelling a turn must not quit the app"
        );
        let assistant = fx
            .app
            .ui
            .items
            .iter()
            .find(|item| item.kind == ItemKind::Assistant)
            .expect("partial assistant item");
        assert_eq!(assistant.body, "Partial ");
        assert!(!assistant.streaming);
        assert!(fx
            .app
            .ui
            .items
            .iter()
            .any(|item| item.title.as_deref() == Some("CANCELLED")
                && item.body.contains("Partial output was kept")));
        let stored = fx.storage.list_messages(&fx.app.session_id).unwrap();
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[0].message.role, Role::User);
        assert_eq!(stored[1].message.content, "Partial ");
        assert_eq!(fx.mock.request_count(), 1);

        // With no active turn and empty input, Ctrl+C exits.
        fx.app
            .handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
            .await;
        assert!(fx.app.should_quit);
    }

    #[tokio::test]
    async fn second_ctrl_c_aborts_a_hung_turn() {
        let mut fx = fixture().await;
        fx.mock.queue_hang();
        fx.app.set_input("Hang forever".into());
        fx.app.submit_input().await;
        assert!(fx.app.active.is_some());

        fx.app.handle_ctrl_c();
        assert!(fx.app.active.as_ref().unwrap().cancel_requested);
        fx.app.handle_ctrl_c();
        while let Ok(event) = fx.app.active.as_mut().unwrap().events.try_recv() {
            fx.app.handle_agent_event(event);
        }
        fx.app.finish_active_turn().await;
        assert_eq!(fx.app.ui.state, AgentState::Cancelled);
        assert!(!fx.app.ui.turn_active);
        assert!(fx
            .app
            .ui
            .items
            .iter()
            .any(|item| item.title.as_deref() == Some("CANCELLED")
                && item.body.contains("second interrupt")));
    }

    #[tokio::test]
    async fn permission_prompt_approves_a_real_tool_and_renders_the_stream() {
        let mut fx = fixture().await;
        fx.mock.queue(MockTurn::tool_calls(vec![ToolCall::new(
            "read1",
            "read_file",
            r#"{"path":"README.md"}"#,
        )]));
        fx.mock.queue(MockTurn::text("The README says hello."));
        fx.app.set_input("Inspect the README".into());
        fx.app.submit_input().await;

        let mut saw_prompt = false;
        loop {
            match next_wake(&mut fx.app).await {
                TestWake::Event(Some(event)) => fx.app.handle_agent_event(event),
                TestWake::Event(None) | TestWake::PlanPrompt(None) => break,
                TestWake::Prompt(None) => break,
                TestWake::PlanPrompt(Some(prompt)) => {
                    let _ = prompt.responder.send(PlanDecision::Reject);
                }
                TestWake::Prompt(Some(prompt)) => {
                    saw_prompt = true;
                    assert_eq!(prompt.request.tool_name, "read_file");
                    fx.app.receive_approval_prompt(prompt);
                    let view = fx.app.ui.permission.clone().expect("permission panel");
                    assert_eq!(view.selected, 2, "the safe default is deny");
                    // Tab moves deny -> allow for session; Enter confirms it.
                    fx.app
                        .handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
                        .await;
                    assert_eq!(fx.app.ui.permission.as_ref().unwrap().selected, 0);
                    fx.app
                        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
                        .await;
                    assert!(fx.app.pending_permission.is_none());
                    assert!(fx.app.ui.permission.is_none());
                }
            }
        }
        fx.app.finish_active_turn().await;

        assert!(saw_prompt, "approval mode must ask before read_file");
        assert_eq!(fx.app.ui.state, AgentState::Completed);
        assert!(!fx.app.ui.turn_active);
        let items = &fx.app.ui.items;
        assert!(items
            .iter()
            .any(|item| item.kind == ItemKind::User && item.body == "Inspect the README"));
        assert!(items.iter().any(|item| item.kind == ItemKind::Permission
            && item.title.as_deref() == Some("read_file")
            && item.body.contains("allow for session (source: user)")));
        assert!(items.iter().any(|item| item.kind == ItemKind::Tool
            && item.title.as_deref() == Some("read_file")
            && item.body == "Read README.md"));
        assert!(items.iter().any(
            |item| matches!(item.kind, ItemKind::Result { error: false })
                && item.body.contains("hello from readme")
        ));
        let assistant = items
            .iter()
            .find(|item| item.kind == ItemKind::Assistant)
            .expect("assistant reply item");
        assert_eq!(assistant.body, "The README says hello.");
        assert!(!assistant.streaming);
        assert!(!items.iter().any(|item| item.kind == ItemKind::Error));

        let stored = fx.storage.list_messages(&fx.app.session_id).unwrap();
        assert_eq!(stored.len(), 4);
        let decisions = fx
            .storage
            .list_permission_decisions(&fx.app.session_id)
            .unwrap();
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].decision, PermissionDecision::AllowSession);
        assert_eq!(decisions[0].source, "user");
        assert_eq!(
            fx.mock.requests().len(),
            2,
            "tool loop makes two provider calls"
        );
    }

    #[tokio::test]
    async fn plan_panel_approves_and_streams_step_status() {
        let mut fx = fixture().await;
        fx.app
            .runtime
            .set_session_mode(&fx.app.session_id, ExecutionMode::Plan)
            .await
            .unwrap();
        fx.app.ui.mode = ExecutionMode::Plan;
        let plan_json = r#"{"title":"Add greeting","summary":"Update the README safely.","steps":[{"title":"Read README","description":"","target_files":["README.md"],"rationale":"Confirm current text.","done_check":"Text is known."}]}"#;
        fx.mock.queue(MockTurn::tool_calls(vec![ToolCall::new(
            "plan1",
            "submit_plan",
            plan_json,
        )]));
        fx.mock.queue(MockTurn::tool_calls(vec![ToolCall::new(
            "step1",
            "update_plan_step",
            r#"{"step":1,"status":"done","note":"Read the README"}"#,
        )]));
        fx.mock.queue(MockTurn::text("Plan completed."));
        fx.app.set_input("Plan a README update".into());
        fx.app.submit_input().await;

        let mut saw_panel = false;
        loop {
            match next_wake(&mut fx.app).await {
                TestWake::Event(Some(event)) => fx.app.handle_agent_event(event),
                TestWake::Event(None) | TestWake::PlanPrompt(None) => break,
                TestWake::Prompt(None) => break,
                TestWake::Prompt(Some(prompt)) => {
                    let _ = prompt.responder.send(PermissionDecision::Deny);
                }
                TestWake::PlanPrompt(Some(prompt)) => {
                    saw_panel = true;
                    fx.app.receive_plan_prompt(prompt);
                    let view = fx.app.ui.plan.clone().expect("plan panel");
                    assert_eq!(view.selected, 2, "the safe default is reject");
                    assert_eq!(view.title, "Add greeting");
                    assert_eq!(view.steps.len(), 1);
                    // "1" selects Approve and confirms.
                    fx.app
                        .handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE))
                        .await;
                    assert!(fx.app.pending_plan.is_none());
                    assert!(fx.app.ui.plan.is_none());
                }
            }
        }
        fx.app.finish_active_turn().await;
        assert!(saw_panel, "plan mode must ask for approval");
        assert_eq!(fx.app.ui.state, AgentState::Completed);
        assert_eq!(
            fx.app.ui.mode,
            ExecutionMode::Approval,
            "approved plans switch the session engine to Approval mode"
        );
        let items = &fx.app.ui.items;
        assert!(items.iter().any(|item| item.kind == ItemKind::Plan
            && item.body.contains("Read README")
            && item.body.contains("done")));
        assert!(items.iter().any(|item| item.kind == ItemKind::System
            && item.title.as_deref() == Some("PLAN")
            && item.body.contains("approved")));
        let stored_plan = fx
            .storage
            .latest_plan(&fx.app.session_id)
            .unwrap()
            .expect("plan persisted");
        assert_eq!(
            stored_plan.plan.status,
            aurel_protocol::PlanStatus::Completed
        );
        assert_eq!(
            fx.storage
                .list_checkpoints(&fx.app.session_id)
                .unwrap()
                .len(),
            1,
            "each completed step records a checkpoint"
        );
    }

    #[tokio::test]
    async fn slash_commands_use_real_state_and_planned_commands_are_honest() {
        let mut fx = fixture().await;
        let original_id = fx.app.session_id.clone();

        fx.app.handle_slash("/tools").await;
        let tools = last_panel(&fx.app);
        assert_eq!(tools.title, "Tools");
        assert!(tools.body.contains("read_file") && tools.body.contains("list_dir"));
        assert!(tools.body.contains("untrusted"));

        fx.app.handle_slash("/permissions").await;
        let permissions = last_panel(&fx.app);
        assert_eq!(permissions.title, "Permissions");
        assert!(permissions.body.contains("mode: approval"));
        assert!(permissions.body.contains("default_policy:"));
        assert!(permissions.body.contains("Tools are denied by default"));

        fx.app.handle_slash("/provider").await;
        let providers = last_panel(&fx.app);
        assert_eq!(providers.title, "Providers");
        assert!(providers.body.contains("current: mock"));
        assert!(providers.body.contains("available and planned:"));
        assert!(providers.body.contains("planned"));

        fx.app.handle_slash("/models").await;
        let models = last_panel(&fx.app);
        assert_eq!(models.title, "Models");
        assert!(models.body.contains("* mock-model"));
        assert!(models.body.contains("tools: yes"));
        assert!(models.body.contains("context: 8192"));

        fx.app.handle_slash("/plan").await;
        assert_eq!(fx.app.ui.mode, ExecutionMode::Plan);
        assert_eq!(
            fx.app.runtime.session_mode(&original_id),
            ExecutionMode::Plan
        );
        assert_eq!(last_item(&fx.app).title.as_deref(), Some("MODE"));
        fx.app.handle_slash("/auto").await;
        assert_eq!(fx.app.ui.mode, ExecutionMode::Auto);
        assert_eq!(
            fx.app.runtime.session_mode(&original_id),
            ExecutionMode::Auto
        );
        fx.app.handle_slash("/approve").await;
        assert_eq!(fx.app.ui.mode, ExecutionMode::Approval);
        assert_eq!(
            fx.app.runtime.session_mode(&original_id),
            ExecutionMode::Approval
        );

        fx.app.handle_slash("/context").await;
        let context = last_panel(&fx.app);
        assert_eq!(context.title, "Context · next request");
        assert!(context.body.contains("project: acme"));
        assert!(context.body.contains("active budget:"));
        assert!(context.body.contains("sections:"));
        assert!(context.body.contains("conversation"));
        assert!(context.body.contains("system"));

        fx.app.handle_slash("/memory").await;
        let memory = last_panel(&fx.app);
        assert_eq!(memory.title, "Memory");
        assert!(memory.body.contains("persistent_memory:"));
        assert!(memory.body.contains("no file yet"));

        fx.app.handle_slash("/sessions").await;
        let sessions = last_panel(&fx.app);
        assert_eq!(sessions.title, "Sessions");
        assert!(sessions.body.contains(&original_id));

        for (command, expected) in [
            (
                "/verify",
                "verification engine is not implemented in this build",
            ),
            ("/benchmark", "No benchmark was run"),
            ("/agents", "Subagents do not exist in this build"),
        ] {
            fx.app.handle_slash(command).await;
            let item = last_item(&fx.app);
            assert_eq!(item.title.as_deref(), Some("NOT AVAILABLE"), "{command}");
            assert!(item.body.contains(expected), "{command}: {}", item.body);
        }

        // /diff and /undo act on real journal state, even when it is empty.
        fx.app.handle_slash("/diff").await;
        let diff = last_panel(&fx.app);
        assert_eq!(diff.title, "Diff");
        assert!(diff.body.contains("No journaled session changes"));
        fx.app.handle_slash("/undo").await;
        let undo = last_item(&fx.app);
        assert_eq!(undo.title.as_deref(), Some("ROLLBACK"));
        assert!(undo.body.contains("0 restored"));

        // /permissions edits the effective policy and persisted grants.
        fx.app
            .handle_slash("/permissions allow session read_project")
            .await;
        assert_eq!(last_item(&fx.app).title.as_deref(), Some("PERMISSIONS"));
        let allow = last_panel(&fx.app);
        assert_eq!(allow.title, "Permissions");
        assert!(allow.body.contains("session grants: read_project"));
        let summary = fx
            .app
            .runtime
            .permission_summary(&original_id)
            .await
            .unwrap();
        assert!(summary
            .session_grants
            .contains(&PermissionClass::ReadProject));
        fx.app.handle_slash("/permissions policy deny").await;
        let policy = last_panel(&fx.app);
        assert!(policy.body.contains("default_policy: deny"));
        fx.app.handle_slash("/permissions clear session").await;
        let cleared = last_panel(&fx.app);
        assert!(cleared.body.contains("session grants: (none)"));
        fx.app.handle_slash("/permissions bogus").await;
        assert_eq!(last_item(&fx.app).kind, ItemKind::Error);
        fx.app.handle_slash("/permissions policy ask").await;
        fx.app.handle_slash("/does-not-exist").await;
        assert_eq!(last_item(&fx.app).title.as_deref(), Some("SLASH"));

        fx.app.handle_slash("/model other-model").await;
        assert_eq!(fx.app.model, "other-model");
        assert_eq!(fx.app.ui.model, "other-model");
        assert_eq!(
            fx.app.runtime.get_session(&original_id).unwrap().model,
            "other-model"
        );

        fx.app.handle_slash("/clear").await;
        assert_ne!(
            fx.app.session_id, original_id,
            "/clear creates a new session"
        );
        assert_eq!(fx.app.runtime.list_sessions(10).unwrap().len(), 2);
        assert_eq!(
            fx.app.runtime.get_session(&original_id).unwrap().model,
            "other-model"
        );
        assert_eq!(
            fx.app.ui.items.len(),
            1,
            "welcome only; notice is not a transcript item"
        );
        assert_eq!(fx.app.ui.items[0].kind, ItemKind::Welcome);
        let notice = fx.app.ui.notice.as_deref().unwrap_or_default();
        assert!(notice.starts_with("Session "));
        assert!(notice.contains("previous session saved"));
        assert!(
            !notice.contains(&original_id),
            "full id belongs in /sessions"
        );
        let node = fx.app.ui.items[0].body.as_str();
        assert!(!node.contains(&original_id));
        assert_eq!(
            fx.app.runtime.session_mode(&fx.app.session_id),
            ExecutionMode::Approval
        );

        fx.app.handle_slash("/exit").await;
        assert!(fx.app.should_quit);
    }

    #[test]
    fn preview_clips_long_output_but_keeps_start_and_notice() {
        let lines = (0..20)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let preview = preview_result(&lines, false);
        assert!(preview.starts_with("line 0\nline 1"));
        assert!(preview.contains("line 7"));
        assert!(!preview.contains("line 8\n"));
        assert!(preview.contains("12 more lines, press Ctrl+O"));
        let long_line = preview_result(&"x".repeat(1200), false);
        assert!(long_line.contains("preview clipped, press Ctrl+O"));
        assert_eq!(preview_result("", false), "(empty result)");
        let one = preview_result("short", false);
        assert_eq!(one, "short");
    }

    #[test]
    fn welcome_text_contains_required_facts() {
        let project = ProjectInfo {
            name: "acme".into(),
            branch: "feature/auth".into(),
            root: "/tmp/acme".into(),
        };
        let text = welcome_text(&project, "ollama", "qwen2.5-coder", true);
        assert!(text.starts_with("AUREL\nAI ENGINEERING RUNTIME\n\nWelcome back."));
        assert!(text.contains("Project: acme"));
        assert!(text.contains("Branch: feature/auth"));
        assert!(text.contains("Model: qwen2.5-coder"));
        assert!(text.ends_with("What are we building today?"));
        let new_text = welcome_text(&project, "ollama", "qwen2.5-coder", false);
        assert!(new_text.contains("\nWelcome.\n"));
    }

    #[test]
    fn help_lists_phase_three_commands_and_marks_planned_ones() {
        let help = help_text();
        for command in [
            "/help",
            "/plan",
            "/auto",
            "/approve",
            "/model",
            "/models",
            "/provider",
            "/context",
            "/memory",
            "/tools",
            "/permissions",
            "/diff",
            "/undo",
            "/sessions",
            "/clear",
            "/exit",
        ] {
            assert!(help.contains(command), "help missing {command}");
        }
        assert!(help.contains("allow session <permission>"));
        assert!(help.contains("NOT available yet: /verify /benchmark /agents"));
    }

    #[test]
    fn tool_error_detection_is_conservative() {
        assert!(looks_like_tool_error("Permission denied: nope"));
        assert!(looks_like_tool_error("Unknown tool 'x'."));
        assert!(looks_like_tool_error("Tool 'read_file' failed: missing"));
        assert!(!looks_like_tool_error("# README\nhello"));
    }

    async fn overflowed_fixture() -> AppFixture {
        let mut fx = fixture().await;
        fx.app.set_viewport(100, 24);
        for index in 0..80 {
            fx.app.ui.items.push(TranscriptItem::new(
                ItemKind::System,
                None,
                format!("entry {index}"),
            ));
        }
        fx
    }

    #[tokio::test]
    async fn scrolling_pauses_follow_and_end_resumes_at_tail() {
        let mut fx = overflowed_fixture().await;
        assert!(fx.app.conversation_metrics().max_scroll > 0);
        assert!(fx.app.ui.follow_tail);

        fx.app
            .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE))
            .await;
        assert!(!fx.app.ui.follow_tail, "scrolling up pauses auto-follow");
        let paused = fx.app.conversation_metrics();
        assert_eq!(paused.top, fx.app.ui.scroll_top);
        assert!(paused.lines_below > 0, "new lines below hint applies");

        let before = fx.app.ui.scroll_top;
        fx.app
            .handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE))
            .await;
        assert!(fx.app.ui.scroll_top < before, "PageUp scrolls a page");

        fx.app
            .handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE))
            .await;
        assert!(fx.app.ui.follow_tail);
        assert_eq!(fx.app.ui.scroll_top, 0);
        assert_eq!(fx.app.conversation_metrics().lines_below, 0);

        fx.app.handle_mouse(MouseEventKind::ScrollUp);
        assert!(!fx.app.ui.follow_tail, "mouse wheel pauses follow");
        fx.app.handle_mouse(MouseEventKind::ScrollDown);
        fx.app.handle_mouse(MouseEventKind::ScrollDown);
        fx.app.handle_mouse(MouseEventKind::ScrollDown);
        assert!(
            fx.app.ui.follow_tail,
            "scrolling back to the tail resumes follow"
        );

        fx.app
            .handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE))
            .await;
        assert!(!fx.app.ui.follow_tail);
        assert_eq!(fx.app.ui.scroll_top, 0, "Home jumps to the top");
        fx.app.jump_to_tail();
    }

    #[tokio::test]
    async fn new_lines_while_paused_do_not_move_the_viewport() {
        let mut fx = overflowed_fixture().await;
        fx.app
            .handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE))
            .await;
        let top = fx.app.ui.scroll_top;
        let before = fx.app.conversation_metrics().lines_below;
        fx.app.ui.items.push(TranscriptItem::new(
            ItemKind::Assistant,
            None,
            "streaming line one\nstreaming line two",
        ));
        let after = fx.app.conversation_metrics();
        assert_eq!(after.top, top);
        assert!(after.lines_below > before);
    }

    #[tokio::test]
    async fn ctrl_o_toggles_expansion_of_last_result() {
        let mut fx = fixture().await;
        let full = (0..30)
            .map(|i| format!("output {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        fx.app.ui.items.push(
            TranscriptItem::new(
                ItemKind::Result { error: false },
                Some("read_file".into()),
                preview_result(&full, false),
            )
            .with_full(full.clone()),
        );
        fx.app
            .handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL))
            .await;
        assert!(fx.app.ui.items.last().unwrap().expanded);
        assert!(plain_transcript(&fx.app.ui.items).contains("output 29"));
        fx.app
            .handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL))
            .await;
        assert!(!fx.app.ui.items.last().unwrap().expanded);
    }

    #[tokio::test]
    async fn resize_recomputes_layout_and_clamps_scroll() {
        let mut fx = overflowed_fixture().await;
        fx.app
            .handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE))
            .await;
        fx.app.set_viewport(160, 50);
        let wide = layout_areas(fx.app.ui(), 160, 50);
        let narrow = layout_areas(fx.app.ui(), 80, 24);
        assert!(wide.conversation.height > narrow.conversation.height);
        let wide_metrics = fx.app.conversation_metrics();
        assert!(wide_metrics.top <= wide_metrics.max_scroll);
        fx.app.set_viewport(80, 24);
        let narrow_metrics = fx.app.conversation_metrics();
        assert!(narrow_metrics.top <= narrow_metrics.max_scroll);
        assert!(narrow_metrics.max_scroll >= wide_metrics.max_scroll);
        assert_eq!(fx.app.viewport(), (80, 24));
    }

    #[tokio::test]
    async fn panels_scroll_independently_and_escape_closes_them() {
        let mut fx = fixture().await;
        fx.app.set_viewport(80, 24);
        fx.app.open_panel(PanelKind::Help).await;
        let (lines, height) = fx.app.panel_metrics();
        assert!(lines > height, "help panel is scrollable on a small screen");
        fx.app
            .handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE))
            .await;
        assert!(fx.app.ui.panel.as_ref().unwrap().scroll > 0);
        assert!(
            fx.app.ui.follow_tail,
            "panel scroll does not scroll transcript"
        );
        fx.app
            .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await;
        assert!(fx.app.ui.panel.is_none());
    }

    #[tokio::test]
    async fn picker_opens_panels_and_escape_closes_it() {
        let mut fx = fixture().await;
        fx.app
            .handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL))
            .await;
        assert!(fx.app.ui.picker.is_some());
        fx.app
            .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
            .await;
        fx.app
            .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await;
        assert!(fx.app.ui.picker.is_none());
        assert_eq!(last_panel(&fx.app).title, "Permissions");
        fx.app
            .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await;
        assert!(fx.app.ui.panel.is_none());
        fx.app
            .handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL))
            .await;
        fx.app
            .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await;
        assert!(fx.app.ui.picker.is_none());
    }

    #[tokio::test]
    async fn multiline_input_history_and_slash_completion_keys() {
        let mut fx = fixture().await;
        fx.app.handle_paste("first line\r\nsecond line");
        assert_eq!(fx.app.ui.input, "first line\nsecond line");
        fx.app
            .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT))
            .await;
        assert!(fx.app.ui.input.ends_with("second line\n"));
        fx.app
            .handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL))
            .await;
        assert_eq!(fx.app.ui.input.matches('\n').count(), 3);

        fx.app.clear_input();
        fx.app.input_history.push("previous prompt".into());
        fx.app
            .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::CONTROL))
            .await;
        assert_eq!(fx.app.ui.input, "previous prompt");
        fx.app.clear_input();
        fx.app
            .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE))
            .await;
        assert_eq!(
            fx.app.ui.input, "previous prompt",
            "Up/Down history when transcript fits"
        );
        fx.app
            .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
            .await;
        assert!(fx.app.ui.input.is_empty());

        fx.app.clear_input();
        fx.app.handle_paste("/di");
        assert_eq!(slash_matches(&fx.app.ui.input).len(), 1);
        fx.app
            .handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
            .await;
        assert_eq!(fx.app.ui.input, "/diff");
    }

    #[tokio::test]
    async fn theme_git_and_picker_panels_report_real_state() {
        let mut fx = fixture().await;
        fx.app.handle_slash("/theme ivory").await;
        assert_eq!(fx.app.ui.theme.name, "ivory");
        fx.app.handle_slash("/theme neon").await;
        assert_eq!(last_item(&fx.app).kind, ItemKind::Error);
        fx.app.handle_slash("/git").await;
        let git = last_panel(&fx.app);
        assert_eq!(git.title, "Git");
        assert!(git.body.contains("root:"));
        assert!(git.body.contains("branch:"));
        assert!(git.body.contains("never runs git commit"));
        fx.app.handle_slash("/plan").await;
        fx.app.open_panel(PanelKind::Plan).await;
        assert_eq!(last_panel(&fx.app).title, "Plan");
    }
}
