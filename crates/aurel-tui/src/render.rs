//! Frame renderer. Draws every region into a cell-level `FrameModel` so layout
//! tests can detect overlapping text writes as well as check colour and style.

use crate::frame_model::FrameModel;
use crate::theme::Theme;
use crate::ui::{
    layout_areas, ItemKind, LayoutAreas, PanelKind, PanelState, PermissionView, PlanView,
    TranscriptItem, UiState, MAX_HERO_WIDTH,
};
use aurel_protocol::PlanStepStatus;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::Frame;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(crate) const PERMISSION_HINT: &str = "1 / y allow session · 2 / a allow project · 3 / n deny · ←/→ choose · Enter confirms · Esc denies";
pub(crate) const PLAN_HINT: &str =
    "←/→ choose · Enter confirms · Esc rejects · 2 stops execution so you can request changes";

/// Render one frame through the cell model.
pub fn render(frame: &mut Frame, ui: &UiState) {
    let area = frame.area();
    let model = compose_frame(ui, area.width, area.height);
    model.blit(frame.buffer_mut());
}

/// Compose a complete frame without touching a terminal backend.
pub fn compose_frame(ui: &UiState, width: u16, height: u16) -> FrameModel {
    let theme = &ui.theme;
    let mut model = FrameModel::new(width, height, Style::default().bg(theme.bg).fg(theme.text));
    if width < 20 || height < 8 {
        render_too_small(&mut model, width, height, ui);
        return model;
    }
    let layout = layout_areas(ui, width, height);
    render_header(&mut model, layout.header, ui);
    if let (Some(area), Some(permission)) = (layout.prompt, &ui.permission) {
        render_permission(&mut model, area, permission, ui);
    } else if let (Some(area), Some(plan)) = (layout.prompt, &ui.plan) {
        render_plan(&mut model, area, plan, ui);
    } else if let (Some(area), Some(panel)) = (layout.region_panel, &ui.panel) {
        render_panel(&mut model, area, panel, ui);
    }
    render_conversation(&mut model, layout.conversation, ui);
    render_notice(&mut model, &layout, ui);
    render_input(&mut model, layout.input, ui);
    render_hint(&mut model, layout.hint, ui);
    render_status(&mut model, layout.status, ui);
    if ui.picker.is_some() {
        render_picker(&mut model, layout.body, ui);
    } else {
        render_slash_menu(&mut model, layout, ui);
    }
    model
}

fn render_too_small(model: &mut FrameModel, width: u16, height: u16, ui: &UiState) {
    let theme = &ui.theme;
    model.fill_rect(
        Rect::new(0, 0, width, height),
        Style::default().bg(theme.bg).fg(theme.text),
    );
    model.draw_str(
        0,
        0,
        "AUREL",
        Style::default()
            .fg(theme.accent)
            .bg(theme.bg)
            .add_modifier(Modifier::BOLD),
        width as usize,
    );
    if height > 1 {
        model.draw_str(
            0,
            1,
            "TOO SMALL",
            Style::default()
                .fg(theme.warning)
                .bg(theme.bg)
                .add_modifier(Modifier::BOLD),
            width as usize,
        );
    }
}

pub(crate) fn one_line(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
}

pub(crate) fn str_width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

pub(crate) fn char_width(ch: char) -> usize {
    ch.width().unwrap_or(0)
}

pub(crate) fn clip_to_width(text: &str, width: usize) -> &str {
    if width == 0 {
        return "";
    }
    let mut used = 0usize;
    for (index, ch) in text.char_indices() {
        let w = char_width(ch);
        if used + w > width {
            return &text[..index];
        }
        used += w;
    }
    text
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

pub(crate) fn clamp_boundary(text: &str, mut index: usize) -> usize {
    if index > text.len() {
        index = text.len();
    }
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn prefix_byte_index(text: &str, width: usize) -> usize {
    if width == 0 {
        return 0;
    }
    let mut used = 0usize;
    for (index, ch) in text.char_indices() {
        let w = char_width(ch);
        if used + w > width {
            return index;
        }
        used += w;
    }
    text.len()
}

/// Wrap one logical line to `width` columns. Breaks prefer spaces so words
/// stay whole; overlong tokens are split by display width. Wide characters
/// count as two columns.
pub fn wrap_line(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for raw_line in text.split('\n') {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut rest = line;
        while str_width(rest) > width {
            let cut = prefix_byte_index(rest, width);
            if cut == 0 {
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
    }
    out
}

pub(crate) fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|span| str_width(&span.content)).sum()
}

pub(crate) fn line_with_right(
    left: Vec<Span<'static>>,
    right: Option<Span<'static>>,
    width: usize,
) -> Line<'static> {
    let Some(right) = right else {
        return Line::from(clip_spans_with_ellipsis(left, width));
    };
    let right_width = str_width(&right.content);
    let left_width = spans_width(&left);
    if left_width + right_width + 1 > width {
        return Line::from(clip_spans_with_ellipsis(left, width));
    }
    let gap = width - left_width - right_width;
    let mut spans = clip_spans_with_ellipsis(left, width);
    spans.push(Span::raw(" ".repeat(gap)));
    spans.push(right);
    Line::from(spans)
}

pub(crate) fn clip_spans_with_ellipsis(
    spans: Vec<Span<'static>>,
    width: usize,
) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let mut used = 0usize;
    for span in spans {
        if used >= width {
            break;
        }
        let span_width = str_width(&span.content);
        if used + span_width <= width {
            used += span_width;
            out.push(span);
        } else {
            let remaining = width.saturating_sub(used);
            let text = clip_with_ellipsis(&span.content, remaining);
            out.push(Span::styled(text, span.style));
            break;
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputGeometry {
    pub text_x: u16,
    pub first_row_y: u16,
    pub rows: u16,
    pub text_width: usize,
}

/// Interior text geometry of the input box. There is one border column, one
/// padding cell, one prompt-mark cell, and one padding cell on each side.
pub fn input_geometry(area: Rect) -> Option<InputGeometry> {
    if area.width < 10 || area.height < 3 {
        return None;
    }
    Some(InputGeometry {
        text_x: area.x + 4,
        first_row_y: area.y + 1,
        rows: area.height - 2,
        text_width: area.width.saturating_sub(6) as usize,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputCell {
    pub symbol: String,
    pub cursor: bool,
    pub continuation: bool,
}

struct InputPiece {
    symbol: String,
    width: usize,
    cursor: bool,
}

fn piece_cells(pieces: &[InputPiece]) -> Vec<InputCell> {
    let mut cells = Vec::new();
    for piece in pieces {
        cells.push(InputCell {
            symbol: piece.symbol.clone(),
            cursor: piece.cursor,
            continuation: false,
        });
        if piece.width == 2 {
            cells.push(InputCell {
                symbol: String::new(),
                cursor: piece.cursor,
                continuation: true,
            });
        }
    }
    cells
}

/// Lay out one logical input line for a text area of `max_width` cells. Returns
/// display cells, including cursor marking and ellipses when clipped.
pub fn layout_input_line(
    line: &str,
    cursor_byte: Option<usize>,
    max_width: usize,
) -> Vec<InputCell> {
    let max_width = max_width.max(1);
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let cursor_char = cursor_byte.map(|byte| {
        let byte = clamp_boundary(line, byte);
        line[..byte].chars().count()
    });
    let mut pieces: Vec<InputPiece> = Vec::new();
    let mut cursor_piece: Option<usize> = None;
    for (index, (_, ch)) in chars.iter().enumerate() {
        let is_cursor = cursor_char == Some(index);
        if is_cursor {
            cursor_piece = Some(pieces.len());
        }
        let w = char_width(*ch).max(1);
        pieces.push(InputPiece {
            symbol: ch.to_string(),
            width: w,
            cursor: is_cursor,
        });
    }
    if let Some(ci) = cursor_char {
        if ci >= chars.len() {
            cursor_piece = Some(pieces.len());
            pieces.push(InputPiece {
                symbol: " ".into(),
                width: 1,
                cursor: true,
            });
        }
    }
    let widths: Vec<usize> = pieces.iter().map(|p| p.width).collect();
    let total: usize = widths.iter().sum();
    let mut prefix = vec![0usize; pieces.len() + 1];
    for (i, w) in widths.iter().enumerate() {
        prefix[i + 1] = prefix[i] + *w;
    }

    if cursor_piece.is_none() {
        if total <= max_width {
            return piece_cells(&pieces);
        }
        let mut cells = Vec::new();
        let mut used = 0usize;
        for piece in &pieces {
            if used + piece.width + 1 > max_width {
                break;
            }
            cells.extend(piece_cells(std::slice::from_ref(piece)));
            used += piece.width;
        }
        if used < max_width {
            cells.push(InputCell {
                symbol: "…".into(),
                cursor: false,
                continuation: false,
            });
        }
        return cells;
    }

    let ci = cursor_piece.unwrap_or(0);
    let cursor_start = prefix[ci];
    let cursor_end = prefix[ci + 1];
    let (start, left_ellipsis) =
        if total <= max_width || cursor_end <= max_width.saturating_sub(1).max(1) {
            (0usize, false)
        } else {
            let mut start = 0usize;
            while start < ci {
                let width_to_cursor_end = cursor_end - prefix[start];
                if width_to_cursor_end <= max_width.saturating_sub(2).max(widths[ci]) {
                    break;
                }
                start += 1;
            }
            (start, start > 0)
        };
    let avail = max_width.saturating_sub(usize::from(left_ellipsis));
    let mut cells = Vec::new();
    let mut used = 0usize;
    if left_ellipsis {
        cells.push(InputCell {
            symbol: "…".into(),
            cursor: false,
            continuation: false,
        });
        used += 1;
    }
    let mut index = start;
    while index < pieces.len() {
        let piece = &pieces[index];
        let remaining_after = index + 1 < pieces.len();
        let limit = if remaining_after {
            avail.saturating_sub(1)
        } else {
            avail
        };
        if used + piece.width > limit && !piece.cursor {
            break;
        }
        if used + piece.width > avail {
            break;
        }
        cells.extend(piece_cells(std::slice::from_ref(piece)));
        used += piece.width;
        index += 1;
    }
    if index < pieces.len() && used < max_width && !pieces[index].cursor {
        cells.push(InputCell {
            symbol: "…".into(),
            cursor: false,
            continuation: false,
        });
    }
    let _ = cursor_start;
    cells
}

/// Header line spans. Each chip has its own lighter `chip_bg` surface and one
/// blank cell of padding on both sides.
pub fn header_line(ui: &UiState, width: usize) -> Line<'static> {
    let theme = &ui.theme;
    let base = Style::default().bg(theme.header_bg);
    let mut spans: Vec<Span<'static>> = vec![
        Span::styled("AUREL", base.fg(theme.accent).add_modifier(Modifier::BOLD)),
        Span::styled(
            format!(" v{}", env!("CARGO_PKG_VERSION")),
            base.fg(theme.muted),
        ),
    ];
    let mut used = 5 + 1 + format!(" v{}", env!("CARGO_PKG_VERSION")).chars().count();
    let chip_style = |fg: Color| {
        Style::default()
            .bg(theme.chip_bg)
            .fg(fg)
            .add_modifier(Modifier::BOLD)
    };
    let push_chip = |spans: &mut Vec<Span<'static>>, value: &str, fg: Color, used: &mut usize| {
        let text = format!(" {} ", one_line(value));
        let w = str_width(&text);
        if *used + 1 + w <= width {
            spans.push(Span::styled(" ", base));
            spans.push(Span::styled(text, chip_style(fg)));
            *used += 1 + w;
        }
    };
    if width >= 58 {
        push_chip(&mut spans, &ui.project_name, theme.user, &mut used);
    }
    if width >= 70 {
        push_chip(&mut spans, &ui.branch, theme.success, &mut used);
    }
    if width >= 90 {
        push_chip(&mut spans, &ui.model, theme.accent, &mut used);
        push_chip(&mut spans, &ui.provider, theme.tool, &mut used);
    }
    let right_text = format!(
        "theme {}  ·  provider {} ",
        ui.theme.name,
        one_line(&ui.provider)
    );
    let right_w = str_width(&right_text);
    if width >= 118 && used + right_w + 2 <= width {
        let gap = width - used - right_w;
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(
            right_text,
            base.fg(theme.muted).add_modifier(Modifier::BOLD),
        ));
    }
    Line::from(spans)
}

fn render_header(model: &mut FrameModel, area: Rect, ui: &UiState) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = &ui.theme;
    let base = Style::default().bg(theme.header_bg).fg(theme.text);
    model.fill_rect(area, base);
    let content_width = area.width.saturating_sub(2) as usize;
    if content_width > 0 {
        let line = header_line(ui, content_width);
        model.draw_line(area.x + 1, area.y, &line, content_width);
    }
    if area.height >= 2 {
        let rule = "─".repeat(area.width as usize);
        model.draw_str(
            area.x,
            area.y + 1,
            &rule,
            Style::default().bg(theme.header_bg).fg(theme.border),
            area.width as usize,
        );
    }
}

pub(crate) fn status_word(ui: &UiState) -> (&'static str, Color) {
    let theme = &ui.theme;
    if ui.permission.is_some() || ui.plan.is_some() {
        return ("waiting for you", theme.warning);
    }
    if ui.turn_active {
        match ui.state {
            aurel_protocol::AgentState::AwaitingApproval => ("waiting for you", theme.warning),
            aurel_protocol::AgentState::Failed => ("error", theme.danger),
            aurel_protocol::AgentState::Cancelled => ("cancelled", theme.warning),
            aurel_protocol::AgentState::WaitingForTool => ("running tool", theme.accent),
            _ => ("thinking", theme.accent),
        }
    } else if ui.state == aurel_protocol::AgentState::Failed {
        ("error", theme.danger)
    } else if ui.state == aurel_protocol::AgentState::Cancelled {
        ("cancelled", theme.warning)
    } else if ui.state == aurel_protocol::AgentState::Initializing && ui.items.is_empty() {
        ("starting", theme.muted)
    } else {
        ("idle", theme.success)
    }
}

fn render_status(model: &mut FrameModel, area: Rect, ui: &UiState) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = &ui.theme;
    let base = Style::default().bg(theme.status_bg).fg(theme.text);
    model.fill_rect(area, base);
    let width = area.width.saturating_sub(2) as usize;
    if width == 0 {
        return;
    }
    let (word, color) = status_word(ui);
    let mut left = vec![
        Span::styled("●", base.fg(color).add_modifier(Modifier::BOLD)),
        Span::raw(" "),
        Span::styled(word, base.fg(color).add_modifier(Modifier::BOLD)),
    ];
    if ui.turn_active {
        left.push(Span::styled(
            format!(" {:.1}s", ui.turn_elapsed_ms as f64 / 1000.0),
            base.fg(theme.muted),
        ));
    }
    left.push(Span::raw("  "));
    let mode_color = match ui.mode {
        aurel_protocol::ExecutionMode::Auto => theme.success,
        aurel_protocol::ExecutionMode::Approval => theme.accent,
        aurel_protocol::ExecutionMode::Plan => theme.plan,
    };
    let mode_text = format!(" {} ", ui.mode.label().to_ascii_uppercase());
    left.push(Span::styled(
        mode_text,
        Style::default()
            .bg(mode_color)
            .fg(theme.bg)
            .add_modifier(Modifier::BOLD),
    ));
    if !ui.session_short.is_empty() {
        left.push(Span::styled(
            format!("  session {}", ui.session_short),
            base.fg(theme.muted),
        ));
    }
    if !ui.follow_tail {
        left.push(Span::styled(
            "  scrolled · End jump",
            base.fg(theme.warning),
        ));
    }
    let usage = ui.usage_label();
    let usage_span = Span::styled(format!("{usage} "), base.fg(theme.muted));
    let line = line_with_right(left, Some(usage_span), width);
    model.draw_line(area.x + 1, area.y, &line, width);
}

fn render_hint(model: &mut FrameModel, area: Rect, ui: &UiState) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = &ui.theme;
    let width = area.width as usize;
    let text = "Enter send · Shift+Enter newline · ↑/↓ scroll · PgUp/PgDn page · Ctrl+O expand · F1 help · / commands";
    let style = Style::default().bg(theme.bg).fg(theme.muted);
    let hint = if ui.follow_tail {
        None
    } else {
        Some("new lines below · End: jump to the tail")
    };
    if let Some(hint) = hint {
        let hint_w = str_width(hint).min(width);
        if hint_w >= width {
            model.draw_str(
                area.x,
                area.y,
                hint,
                Style::default()
                    .bg(theme.bg)
                    .fg(theme.warning)
                    .add_modifier(Modifier::BOLD),
                width,
            );
            return;
        }
        let left_width = width.saturating_sub(hint_w + 1);
        if left_width > 0 {
            model.draw_str(area.x, area.y, text, style, left_width);
        }
        let hint_x = area.x + (width - hint_w) as u16;
        model.draw_str(
            hint_x,
            area.y,
            hint,
            Style::default()
                .bg(theme.bg)
                .fg(theme.warning)
                .add_modifier(Modifier::BOLD),
            hint_w,
        );
    } else {
        model.draw_str(area.x, area.y, text, style, width);
    }
}

fn render_notice(model: &mut FrameModel, layout: &LayoutAreas, ui: &UiState) {
    let area = layout.notice;
    if area.height == 0 || area.width == 0 {
        return;
    }
    let theme = &ui.theme;
    let style = Style::default().bg(theme.bg).fg(theme.muted);
    model.fill_rect(area, style);
    if let Some(notice) = &ui.notice {
        let text = clip_with_ellipsis(&format!("  {}", one_line(notice)), area.width as usize);
        model.draw_str(area.x, area.y, &text, style, area.width as usize);
    }
}

fn input_title(ui: &UiState) -> &'static str {
    if ui.permission.is_some() {
        "Prompt"
    } else if ui.plan.is_some() {
        "Plan review"
    } else if ui.turn_active {
        "Streaming · Ctrl+C cancels"
    } else {
        "Message"
    }
}

fn render_input(model: &mut FrameModel, area: Rect, ui: &UiState) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = &ui.theme;
    let surface = theme.panel;
    model.fill_rect(area, Style::default().bg(surface).fg(theme.text));
    if area.width < 8 || area.height < 3 {
        return;
    }
    let focused = !ui.turn_active && ui.permission.is_none() && ui.plan.is_none();
    let border_color = if focused { theme.accent } else { theme.border };
    let border_style = Style::default().bg(surface).fg(border_color);
    let x = area.x;
    let y = area.y;
    let w = area.width as usize;
    let h = area.height as usize;

    // Top border with the title inserted into a real gap.
    let title = format!(" {} ", input_title(ui));
    let title_style = Style::default()
        .bg(surface)
        .fg(if focused { theme.accent } else { theme.muted })
        .add_modifier(Modifier::BOLD);
    let title_w = str_width(&title);
    if w >= title_w + 6 {
        model.draw_str(x, y, "╭─", border_style, 2);
        model.draw_str(x + 2, y, &title, title_style, w - 3);
        let fill = w.saturating_sub(3 + title_w);
        if fill > 0 {
            model.draw_str(
                x + 2 + title_w as u16,
                y,
                &"─".repeat(fill),
                border_style,
                fill,
            );
        }
        model.draw_str(x + area.width - 1, y, "╮", border_style, 1);
    } else {
        let top = format!("╭{}╮", "─".repeat(w.saturating_sub(2)));
        model.draw_str(x, y, &top, border_style, w);
    }
    for row in 1..h.saturating_sub(1) {
        model.draw_str(x, y + row as u16, "│", border_style, 1);
        model.draw_str(x + area.width - 1, y + row as u16, "│", border_style, 1);
    }
    let bottom = format!("╰{}╯", "─".repeat(w.saturating_sub(2)));
    model.draw_str(x, y + area.height - 1, &bottom, border_style, w);

    let Some(geom) = input_geometry(area) else {
        return;
    };
    let cursor = clamp_boundary(&ui.input, ui.cursor);
    let before = &ui.input[..cursor];
    let cursor_row = before.matches('\n').count();
    let lines: Vec<&str> = ui.input.split('\n').collect();
    let visible_rows = geom.rows as usize;
    let first_row = cursor_row.saturating_sub(visible_rows.saturating_sub(1));
    let cursor_line_byte = cursor - before.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let prompt_style = Style::default()
        .bg(surface)
        .fg(if focused { theme.accent } else { theme.muted })
        .add_modifier(Modifier::BOLD);
    let text_style = Style::default().bg(surface).fg(theme.text);
    let cursor_style = Style::default()
        .bg(surface)
        .fg(theme.text)
        .add_modifier(Modifier::REVERSED);
    let lines_to_draw = visible_rows.min(lines.len().saturating_sub(first_row));
    for offset in 0..lines_to_draw {
        let row = first_row + offset;
        let row_y = geom.first_row_y + offset as u16;
        if row == 0 {
            model.draw_str(area.x + 2, row_y, "›", prompt_style, 1);
        } else if offset == 0 {
            model.draw_str(
                area.x + 2,
                row_y,
                "…",
                Style::default().bg(surface).fg(theme.muted),
                1,
            );
        }
        let cells = if row == cursor_row {
            layout_input_line(lines[row], Some(cursor_line_byte), geom.text_width)
        } else {
            layout_input_line(lines[row], None, geom.text_width)
        };
        for (cell_index, cell) in cells.iter().enumerate() {
            if cell_index >= geom.text_width || cell.continuation {
                continue;
            }
            let cell_x = geom.text_x + cell_index as u16;
            let style = if cell.cursor {
                cursor_style
            } else if focused {
                text_style
            } else {
                Style::default().bg(surface).fg(theme.muted)
            };
            if cell.symbol.is_empty() {
                continue;
            }
            model.draw_str(cell_x, row_y, &cell.symbol, style, 1);
        }
        if ui.input.is_empty() && row == 0 {
            let placeholder = "Ask Aurel to inspect, explain, or change the code...";
            let place_width = geom.text_width.saturating_sub(1);
            let text = clip_with_ellipsis(placeholder, place_width);
            let style = Style::default().bg(surface).fg(theme.muted);
            model.draw_str(geom.text_x + 1, row_y, &text, style, place_width);
        }
    }
}

fn centered_line(mut spans: Vec<Span<'static>>, width: usize, base: Style) -> Line<'static> {
    spans = clip_spans_with_ellipsis(spans, width);
    let total = spans_width(&spans);
    let left = width.saturating_sub(total) / 2;
    let right = width.saturating_sub(total + left);
    let mut out = Vec::new();
    if left > 0 {
        out.push(Span::styled(" ".repeat(left), base));
    }
    out.extend(spans);
    if right > 0 {
        out.push(Span::styled(" ".repeat(right), base));
    }
    Line::from(out)
}

fn fact_parts(ui: &UiState) -> Vec<(&'static str, String)> {
    let value = |text: &str| {
        if text.trim().is_empty() {
            "-".to_string()
        } else {
            one_line(text)
        }
    };
    vec![
        ("Project", value(&ui.project_name)),
        ("Branch", value(&ui.branch)),
        ("Model", value(&ui.model)),
        ("Provider", value(&ui.provider)),
    ]
}

fn fact_spans(parts: &[(&'static str, String)], theme: &Theme, base: Style) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for (index, (label, value)) in parts.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled(" · ", base.fg(theme.muted)));
        }
        spans.push(Span::styled(
            format!("{label}: "),
            base.fg(theme.muted).add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(value.clone(), base.fg(theme.text)));
    }
    spans
}

/// Centred welcome hero lines. Width is capped to `MAX_HERO_WIDTH`; the
/// renderer centres this block vertically inside the conversation area.
pub fn welcome_hero_lines(ui: &UiState, max_width: usize) -> Vec<Line<'static>> {
    let theme = &ui.theme;
    let width = max_width.max(24).min(MAX_HERO_WIDTH as usize);
    let outer = Style::default().bg(theme.bg).fg(theme.text);
    let frame = Style::default().bg(theme.panel).fg(theme.text);
    let border = frame.fg(theme.accent).add_modifier(Modifier::BOLD);
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(Span::styled(
        format!("╭{}╮", "─".repeat(width - 2)),
        border,
    )));
    lines.push(Line::from(Span::styled(
        format!("│{}│", " ".repeat(width - 2)),
        frame,
    )));
    let framed = |spans: Vec<Span<'static>>| -> Line<'static> {
        let inner_w = width.saturating_sub(2);
        let spans = clip_spans_with_ellipsis(spans, inner_w);
        let total = spans_width(&spans);
        let left = inner_w.saturating_sub(total) / 2;
        let right = inner_w.saturating_sub(total + left);
        let mut out = vec![Span::styled("│", border)];
        if left > 0 {
            out.push(Span::styled(" ".repeat(left), frame));
        }
        out.extend(spans);
        if right > 0 {
            out.push(Span::styled(" ".repeat(right), frame));
        }
        out.push(Span::styled("│", border));
        Line::from(out)
    };
    lines.push(framed(vec![Span::styled(
        "A U R E L",
        frame.fg(theme.accent).add_modifier(Modifier::BOLD),
    )]));
    lines.push(framed(vec![Span::styled(
        "AI ENGINEERING RUNTIME",
        frame.fg(theme.muted).add_modifier(Modifier::BOLD),
    )]));
    lines.push(Line::from(Span::styled(
        format!("│{}│", " ".repeat(width - 2)),
        frame,
    )));
    lines.push(Line::from(Span::styled(
        format!("╰{}╯", "─".repeat(width - 2)),
        border,
    )));
    lines.push(Line::from(Span::styled(" ".repeat(width), outer)));
    let parts = fact_parts(ui);
    let full = fact_spans(&parts, theme, outer);
    let max_fact_width = width.saturating_sub(2);
    if spans_width(&full) <= max_fact_width {
        lines.push(centered_line(full, width, outer));
    } else {
        let first = fact_spans(&parts[..2], theme, outer);
        let second = fact_spans(&parts[2..], theme, outer);
        lines.push(centered_line(first, width, outer));
        lines.push(centered_line(second, width, outer));
    }
    lines.push(Line::from(Span::styled(" ".repeat(width), outer)));
    lines.push(centered_line(
        vec![
            Span::styled(
                "Welcome back.",
                outer.fg(theme.text).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "  What are we building today?",
                outer.fg(theme.accent).add_modifier(Modifier::BOLD),
            ),
        ],
        width,
        outer,
    ));
    lines.push(Line::from(Span::styled(" ".repeat(width), outer)));
    lines.push(centered_line(
        vec![Span::styled(
            "Try one of these",
            outer.fg(theme.muted).add_modifier(Modifier::BOLD),
        )],
        width,
        outer,
    ));
    let examples = [
        ("explain this codebase", ""),
        ("find and fix a bug", ""),
        ("/plan add tests", ""),
    ];
    for (text, _) in examples {
        let chip_text = format!("› {text} ");
        let chip_style = Style::default().bg(theme.raised);
        let chip = vec![
            Span::styled(
                " › ",
                chip_style.fg(theme.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                chip_text.trim_start_matches('›').trim_start().to_string() + " ",
                chip_style.fg(theme.muted),
            ),
        ];
        lines.push(centered_line(chip, width, outer));
    }
    lines
}

pub(crate) fn welcome_hero_for_height(
    ui: &UiState,
    max_width: usize,
    max_height: usize,
) -> Vec<Line<'static>> {
    let mut lines = welcome_hero_lines(ui, max_width);
    while lines.len() > max_height && lines.len() > 9 {
        if let Some(index) = lines.iter().position(|line| {
            line.spans
                .iter()
                .any(|span| span.content.contains("Try one of these"))
        }) {
            lines.remove(index);
            continue;
        }
        let blank = lines
            .iter()
            .skip(6)
            .position(|line| line.spans.iter().all(|span| span.content.trim().is_empty()));
        if let Some(offset) = blank {
            lines.remove(offset + 6);
            continue;
        }
        if lines.len() > max_height {
            lines.pop();
        }
    }
    lines
}

pub fn panel_inner_width(rect: Rect) -> usize {
    rect.width.saturating_sub(4).max(1) as usize
}

pub fn panel_inner_height(rect: Rect) -> usize {
    rect.height.saturating_sub(2).max(1) as usize
}

pub fn panel_content_lines(panel: &PanelState, width: usize) -> Vec<Line<'static>> {
    panel_content_lines_themed(panel, width, &Theme::default())
}

pub fn panel_content_lines_themed(
    panel: &PanelState,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let width = width.max(8);
    let mut out = Vec::new();
    let body = panel.body.replace("\r\n", "\n").replace('\r', "");
    for logical in body.split('\n') {
        let style = panel_line_style(panel.kind, logical, theme);
        let wrapped = if logical.is_empty() {
            vec![String::new()]
        } else {
            wrap_line(logical, width)
        };
        for piece in wrapped {
            out.push(Line::from(Span::styled(piece, style)));
        }
    }
    out
}

fn panel_line_style(kind: PanelKind, line: &str, theme: &Theme) -> Style {
    let trimmed = line.trim_start();
    match kind {
        PanelKind::Plan => plan_body_style(line, theme),
        PanelKind::Diff => diff_line_style(line, theme),
        PanelKind::Context => {
            if trimmed.contains("warning")
                || trimmed.contains("truncat")
                || trimmed.contains("dropped")
            {
                Style::default().fg(theme.warning)
            } else if line.trim_end().ends_with(':') {
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD)
            } else if trimmed.contains("included") || trimmed.contains("kept") {
                Style::default().fg(theme.success)
            } else {
                Style::default().fg(theme.text)
            }
        }
        PanelKind::Memory => {
            if trimmed.starts_with("No ")
                || trimmed.contains("missing")
                || trimmed.contains("disabled")
            {
                Style::default().fg(theme.warning)
            } else if line.trim_end().ends_with(':') {
                Style::default().fg(theme.plan).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.text)
            }
        }
        PanelKind::Git => {
            if trimmed.starts_with('+') {
                Style::default().fg(theme.success)
            } else if trimmed.starts_with('-') {
                Style::default().fg(theme.danger)
            } else if trimmed.starts_with("??")
                || trimmed.starts_with(" M")
                || trimmed.contains("ahead")
            {
                Style::default().fg(theme.warning)
            } else if line.trim_end().ends_with(':') {
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.text)
            }
        }
        PanelKind::Help => {
            if trimmed.starts_with('/') {
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD)
            } else if line.trim_end().ends_with(':') {
                Style::default().fg(theme.plan).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.text)
            }
        }
        PanelKind::Permissions => {
            if trimmed.contains("deny") || trimmed.contains("Deny") {
                Style::default().fg(theme.danger)
            } else if line.trim_end().ends_with(':') {
                Style::default()
                    .fg(theme.warning)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.text)
            }
        }
        _ => {
            if line.trim_end().ends_with(':') {
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.text)
            }
        }
    }
}

pub(crate) fn plan_body_style(line: &str, theme: &Theme) -> Style {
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

pub fn diff_line_style(line: &str, theme: &Theme) -> Style {
    let trimmed = line.trim_start();
    if trimmed.starts_with('+') && !trimmed.starts_with("+++") {
        Style::default().fg(theme.success)
    } else if trimmed.starts_with('-') && !trimmed.starts_with("---") {
        Style::default().fg(theme.danger)
    } else if trimmed.starts_with("@@")
        || trimmed.starts_with("diff ")
        || trimmed.starts_with("+++")
        || trimmed.starts_with("---")
    {
        Style::default().fg(theme.muted)
    } else {
        Style::default().fg(theme.text)
    }
}

pub fn step_icon(status: PlanStepStatus) -> &'static str {
    match status {
        PlanStepStatus::Pending => "○",
        PlanStepStatus::InProgress => "◐",
        PlanStepStatus::Done => "✓",
        PlanStepStatus::Failed => "✗",
        PlanStepStatus::Skipped => "–",
    }
}

fn gutter_line(
    bar: &str,
    bar_style: Style,
    mut spans: Vec<Span<'static>>,
    content_base: Style,
    width: usize,
) -> Line<'static> {
    let content_width = width.saturating_sub(2).max(1);
    spans = clip_spans_with_ellipsis(spans, content_width);
    let used = spans_width(&spans);
    let mut out = vec![Span::styled(bar.to_string(), bar_style)];
    out.append(&mut spans);
    if used < content_width {
        out.push(Span::styled(" ".repeat(content_width - used), content_base));
    }
    Line::from(out)
}

fn push_user(out: &mut Vec<Line<'static>>, item: &TranscriptItem, theme: &Theme, width: usize) {
    let compact = width < 40;
    let label = if compact { "Y" } else { "You" };
    let base = Style::default().bg(theme.bg);
    let bar = Style::default()
        .bg(theme.bg)
        .fg(theme.user)
        .add_modifier(Modifier::BOLD);
    let pill = Style::default()
        .bg(theme.user)
        .fg(theme.bg)
        .add_modifier(Modifier::BOLD);
    let mut head = vec![Span::styled(format!(" {label} "), pill)];
    if let Some(title) = &item.title {
        if !title.is_empty() {
            head.push(Span::styled(
                format!(" {title}"),
                base.fg(theme.text).add_modifier(Modifier::BOLD),
            ));
        }
    }
    out.push(gutter_line("▌ ", bar, head, base, width));
    let lifted = Style::default().bg(theme.raised).fg(theme.text);
    let lift_bar = Style::default()
        .bg(theme.raised)
        .fg(theme.user)
        .add_modifier(Modifier::BOLD);
    let content_width = width.saturating_sub(2).max(1);
    for piece in wrap_line(&item.body, content_width) {
        out.push(gutter_line(
            "▌ ",
            lift_bar,
            vec![Span::styled(piece, lifted)],
            lifted,
            width,
        ));
    }
}

fn push_assistant(
    out: &mut Vec<Line<'static>>,
    item: &TranscriptItem,
    theme: &Theme,
    width: usize,
) {
    let compact = width < 40;
    let label = if compact { "A" } else { "Aurel" };
    let base = Style::default().bg(theme.raised);
    let bar = Style::default()
        .bg(theme.raised)
        .fg(theme.accent)
        .add_modifier(Modifier::BOLD);
    let accent = Style::default()
        .bg(theme.raised)
        .fg(theme.accent)
        .add_modifier(Modifier::BOLD);
    let mut head = vec![Span::styled(format!(" {label} "), accent)];
    if let Some(title) = &item.title {
        if !title.is_empty() {
            head.push(Span::styled(
                format!(" {title}"),
                base.fg(theme.muted).add_modifier(Modifier::BOLD),
            ));
        }
    }
    out.push(gutter_line("▎ ", bar, head, base, width));
    let content_width = width.saturating_sub(2).max(1);
    let body = if item.body.is_empty() {
        "…"
    } else {
        item.body.as_str()
    };
    for piece in wrap_line(body, content_width) {
        out.push(gutter_line(
            "▎ ",
            bar,
            vec![Span::styled(piece, base.fg(theme.text))],
            base.fg(theme.text),
            width,
        ));
    }
}

fn push_diff(out: &mut Vec<Line<'static>>, item: &TranscriptItem, theme: &Theme, width: usize) {
    let bar = Style::default()
        .bg(theme.bg)
        .fg(theme.accent)
        .add_modifier(Modifier::BOLD);
    let mut head = vec![Span::styled(
        " Diff ",
        Style::default()
            .bg(theme.accent)
            .fg(theme.bg)
            .add_modifier(Modifier::BOLD),
    )];
    if let Some(title) = &item.title {
        if !title.is_empty() {
            head.push(Span::styled(
                format!(" {title}"),
                Style::default()
                    .bg(theme.bg)
                    .fg(theme.text)
                    .add_modifier(Modifier::BOLD),
            ));
        }
    }
    out.push(gutter_line(
        "▌ ",
        bar,
        head,
        Style::default().bg(theme.bg),
        width,
    ));
    let content_width = width.saturating_sub(2).max(1);
    let lifted = Style::default().bg(theme.raised);
    for logical in item.body.split('\n') {
        if logical.is_empty() {
            out.push(gutter_line(
                "▌ ",
                Style::default().bg(theme.raised).fg(theme.accent),
                vec![Span::styled(String::new(), lifted)],
                lifted,
                width,
            ));
            continue;
        }
        let style = diff_line_style(logical, theme).bg(theme.raised);
        let line_color = style.fg.unwrap_or(theme.accent);
        let bar_lift = Style::default()
            .bg(theme.raised)
            .fg(line_color)
            .add_modifier(Modifier::BOLD);
        for piece in wrap_line(logical, content_width) {
            out.push(gutter_line(
                "▌ ",
                bar_lift,
                vec![Span::styled(format!("  {piece}"), style)],
                lifted,
                width,
            ));
        }
    }
}

fn push_plan_box(out: &mut Vec<Line<'static>>, item: &TranscriptItem, theme: &Theme, width: usize) {
    let title = item.title.clone().unwrap_or_else(|| "Proposed plan".into());
    let label = format!("Plan · {title}");
    let body_width = width.saturating_sub(4).max(4);
    let mut body: Vec<Line<'static>> = Vec::new();
    for logical in item.body.split('\n') {
        let style = plan_body_style(logical, theme);
        for piece in wrap_line(logical, body_width) {
            body.push(Line::from(Span::styled(piece, style)));
        }
    }
    push_boxed_block(out, width, &label, None, theme.plan, theme.raised, body);
}

fn push_tool(
    out: &mut Vec<Line<'static>>,
    item: &TranscriptItem,
    result_error: Option<bool>,
    running: bool,
    theme: &Theme,
) {
    let status = match result_error {
        Some(true) => ("✗", "failed", theme.danger),
        Some(false) => ("✓", "ok", theme.success),
        None if running => ("●", "running", theme.tool),
        None => ("○", "done", theme.tool),
    };
    let mut spans = vec![
        Span::styled(
            status.0,
            Style::default().fg(status.2).add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(
            "Tool",
            Style::default().fg(theme.tool).add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(
            item.title.clone().unwrap_or_else(|| "tool".into()),
            Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
        ),
    ];
    if !item.body.is_empty() {
        spans.push(Span::raw("  "));
        spans.push(Span::styled(
            clip_with_ellipsis(&one_line(&item.body), 60),
            Style::default().fg(theme.muted),
        ));
    }
    spans.push(Span::raw("  "));
    spans.push(Span::styled(
        status.1,
        Style::default().fg(status.2).add_modifier(Modifier::BOLD),
    ));
    out.push(Line::from(spans));
}

fn push_boxed_block(
    out: &mut Vec<Line<'static>>,
    width: usize,
    label: &str,
    right_meta: Option<String>,
    border: Color,
    bg: Color,
    body: Vec<Line<'static>>,
) {
    let box_width = width.max(12);
    let inner_w = box_width.saturating_sub(4);
    let border_style = Style::default().bg(bg).fg(border);
    let label_style = Style::default()
        .bg(bg)
        .fg(border)
        .add_modifier(Modifier::BOLD);
    let right = right_meta.unwrap_or_default();
    let mut label_text = clip_with_ellipsis(label, box_width.saturating_sub(8));
    let mut right_text = clip_with_ellipsis(&right, box_width.saturating_sub(12));
    let fits = box_width >= 8 + str_width(&label_text) + str_width(&right_text);
    if !fits && !right_text.is_empty() {
        right_text.clear();
    }
    let lw = str_width(&label_text);
    let rw = str_width(&right_text);
    let fill = if right_text.is_empty() {
        box_width.saturating_sub(7 + lw)
    } else {
        box_width.saturating_sub(8 + lw + rw)
    };
    let mut top = vec![
        Span::styled("╭─ ", border_style),
        Span::styled(std::mem::take(&mut label_text), label_style),
        Span::styled(format!(" {} ", "─".repeat(fill)), border_style),
    ];
    if !right_text.is_empty() {
        top.push(Span::styled(right_text, Style::default().bg(bg).fg(border)));
        top.push(Span::styled(" ─╮", border_style));
    } else {
        top.push(Span::styled("─╮", border_style));
    }
    out.push(Line::from(top));
    for line in body {
        let mut spans: Vec<Span<'static>> = line
            .spans
            .into_iter()
            .map(|span| {
                let style = span.style.bg(bg);
                Span::styled(span.content.into_owned(), style)
            })
            .collect();
        spans = clip_spans_with_ellipsis(spans, inner_w);
        let used = spans_width(&spans);
        let mut row = vec![Span::styled("│ ", border_style)];
        row.append(&mut spans);
        if used < inner_w {
            row.push(Span::styled(
                " ".repeat(inner_w - used),
                Style::default().bg(bg),
            ));
        }
        row.push(Span::styled(" │", border_style));
        out.push(Line::from(row));
    }
    out.push(Line::from(Span::styled(
        format!("╰{}╯", "─".repeat(box_width - 2)),
        border_style,
    )));
}

fn push_result(out: &mut Vec<Line<'static>>, item: &TranscriptItem, theme: &Theme, width: usize) {
    let error = matches!(item.kind, ItemKind::Result { error: true });
    let border = if error { theme.danger } else { theme.success };
    let title = item.title.clone().unwrap_or_else(|| "result".into());
    let full = item.full.as_deref().unwrap_or(&item.body);
    let total_lines = full.split('\n').count();
    let box_width = width.max(12);
    let inner_w = box_width.saturating_sub(4);
    let label = format!("Result · {title}");
    let lines_label = if total_lines == 1 {
        "1 line".to_string()
    } else {
        format!("{total_lines} lines")
    };
    let meta = if item.expanded {
        format!("{lines_label} · expanded")
    } else {
        format!("{lines_label} · press Ctrl+O")
    };
    let mut body = Vec::new();
    if item.expanded {
        for logical in full.split('\n') {
            for piece in wrap_line(logical, inner_w) {
                body.push(Line::from(Span::styled(
                    piece,
                    Style::default().fg(theme.text),
                )));
            }
        }
    } else {
        for logical in item.body.split('\n') {
            let trimmed = logical.trim_start();
            let style = if trimmed.starts_with('[')
                || trimmed.starts_with('…')
                || trimmed.starts_with("...")
            {
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::ITALIC)
            } else {
                Style::default().fg(theme.text)
            };
            for piece in wrap_line(logical, inner_w) {
                body.push(Line::from(Span::styled(piece, style)));
            }
        }
    }
    push_boxed_block(out, width, &label, Some(meta), border, theme.raised, body);
}

fn push_system(out: &mut Vec<Line<'static>>, item: &TranscriptItem, theme: &Theme, width: usize) {
    let base = Style::default().bg(theme.bg);
    let bar = Style::default()
        .bg(theme.bg)
        .fg(theme.muted)
        .add_modifier(Modifier::BOLD);
    let content_width = width.saturating_sub(2).max(1);
    let title = item.title.clone().unwrap_or_default();
    let body = one_line(&item.body);
    let mut combined = Vec::new();
    if !title.is_empty() {
        combined.push(Span::styled(
            format!("{title}  "),
            base.fg(theme.accent).add_modifier(Modifier::BOLD),
        ));
    }
    combined.push(Span::styled(body, base.fg(theme.muted)));
    let lines = wrap_spans(combined, content_width);
    for (index, spans) in lines.into_iter().enumerate() {
        let bar_text = if index == 0 { "│ " } else { "  " };
        out.push(gutter_line(bar_text, bar, spans, base, width));
    }
}

fn wrap_spans(spans: Vec<Span<'static>>, width: usize) -> Vec<Vec<Span<'static>>> {
    let mut out = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;
    for span in spans {
        let style = span.style;
        let text = span.content.into_owned();
        for (i, word) in text.split(' ').enumerate() {
            let piece = if i == 0 {
                word.to_string()
            } else {
                format!(" {word}")
            };
            for chunk in split_by_width(&piece, width) {
                let w = str_width(&chunk);
                if used > 0 && used + w > width {
                    out.push(std::mem::take(&mut current));
                    used = 0;
                }
                if !chunk.is_empty() {
                    current.push(Span::styled(chunk, style));
                    used += w;
                }
            }
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    if out.is_empty() {
        out.push(Vec::new());
    }
    out
}

fn split_by_width(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    if str_width(text) <= width {
        return vec![text.to_string()];
    }
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let index = prefix_byte_index(rest, width);
        let take = if index == 0 {
            rest.chars()
                .next()
                .map(|c| c.len_utf8())
                .unwrap_or(rest.len())
        } else {
            index
        };
        out.push(rest[..take].to_string());
        rest = &rest[take..];
    }
    out
}

fn push_error(out: &mut Vec<Line<'static>>, item: &TranscriptItem, theme: &Theme, width: usize) {
    let bg = theme.raised;
    let base = Style::default().bg(bg);
    let bar = Style::default()
        .bg(bg)
        .fg(theme.danger)
        .add_modifier(Modifier::BOLD);
    let mut head = vec![Span::styled(
        " Error ",
        Style::default()
            .bg(theme.danger)
            .fg(theme.bg)
            .add_modifier(Modifier::BOLD),
    )];
    if let Some(title) = &item.title {
        if !title.is_empty() {
            head.push(Span::styled(
                format!(" {title}"),
                base.fg(theme.danger).add_modifier(Modifier::BOLD),
            ));
        }
    }
    out.push(gutter_line("▌ ", bar, head, base, width));
    let content_width = width.saturating_sub(2).max(1);
    for piece in wrap_line(&item.body, content_width) {
        out.push(gutter_line(
            "▌ ",
            bar,
            vec![Span::styled(piece, base.fg(theme.text))],
            base.fg(theme.text),
            width,
        ));
    }
}

fn push_warning(out: &mut Vec<Line<'static>>, item: &TranscriptItem, theme: &Theme, width: usize) {
    let base = Style::default().bg(theme.bg);
    let content_width = width.saturating_sub(2).max(1);
    let bar = Style::default()
        .bg(theme.bg)
        .fg(theme.warning)
        .add_modifier(Modifier::BOLD);
    let mut head = vec![Span::styled(
        "▲ Notice",
        base.fg(theme.warning).add_modifier(Modifier::BOLD),
    )];
    if let Some(title) = &item.title {
        if !title.is_empty() {
            head.push(Span::styled(
                format!("  {title}"),
                base.fg(theme.text).add_modifier(Modifier::BOLD),
            ));
        }
    }
    out.push(gutter_line("▌ ", bar, head, base, width));
    for piece in wrap_line(&item.body, content_width) {
        out.push(gutter_line(
            "▌ ",
            bar,
            vec![Span::styled(piece, base.fg(theme.muted))],
            base.fg(theme.muted),
            width,
        ));
    }
}

fn push_verification(
    out: &mut Vec<Line<'static>>,
    item: &TranscriptItem,
    theme: &Theme,
    width: usize,
) {
    let base = Style::default().bg(theme.bg);
    let mut spans = vec![
        Span::styled("✓ ", base.fg(theme.success).add_modifier(Modifier::BOLD)),
        Span::styled(
            "Verification",
            base.fg(theme.success).add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
    ];
    if let Some(title) = &item.title {
        spans.push(Span::styled(
            title.clone(),
            base.fg(theme.text).add_modifier(Modifier::BOLD),
        ));
    }
    let content_width = width.max(8);
    let wrapped = wrap_spans(spans, content_width);
    out.extend(wrapped.into_iter().map(Line::from));
    for piece in wrap_line(&item.body, content_width) {
        if piece.is_empty() {
            continue;
        }
        out.push(Line::from(Span::styled(piece, base.fg(theme.muted))));
    }
}

fn push_permission_item(
    out: &mut Vec<Line<'static>>,
    item: &TranscriptItem,
    theme: &Theme,
    width: usize,
) {
    let base = Style::default().bg(theme.bg);
    let bar = Style::default()
        .bg(theme.bg)
        .fg(theme.warning)
        .add_modifier(Modifier::BOLD);
    let mut head = vec![
        Span::styled("◆ ", base.fg(theme.warning).add_modifier(Modifier::BOLD)),
        Span::styled(
            "Permission",
            base.fg(theme.warning).add_modifier(Modifier::BOLD),
        ),
    ];
    if let Some(title) = &item.title {
        if !title.is_empty() {
            head.push(Span::raw("  "));
            head.push(Span::styled(
                title.clone(),
                base.fg(theme.text).add_modifier(Modifier::BOLD),
            ));
        }
    }
    out.push(gutter_line("▌ ", bar, head, base, width));
    let content_width = width.saturating_sub(2).max(1);
    for piece in wrap_line(&item.body, content_width) {
        out.push(gutter_line(
            "▌ ",
            bar,
            vec![Span::styled(piece, base.fg(theme.muted))],
            base.fg(theme.muted),
            width,
        ));
    }
}

/// Build the conversation view-model lines for a given column width.
pub fn build_transcript_lines(ui: &UiState, width: usize) -> Vec<Line<'static>> {
    let width = width.max(8);
    let theme = &ui.theme;
    if ui.items.len() == 1 && ui.items[0].kind == ItemKind::Welcome {
        return welcome_hero_lines(ui, width.min(MAX_HERO_WIDTH as usize));
    }
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut previous: Option<ItemKind> = None;
    for (index, item) in ui.items.iter().enumerate() {
        if item.kind == ItemKind::Welcome {
            continue;
        }
        if item.kind == ItemKind::System {
            if !out.is_empty() {
                out.push(Line::from(""));
            }
            push_system(&mut out, item, theme, width);
            previous = Some(item.kind);
            continue;
        }
        let prev = previous;
        let suppress_blank = matches!(
            (prev, item.kind),
            (Some(ItemKind::Tool), ItemKind::Result { .. })
                | (Some(ItemKind::Result { .. }), ItemKind::Tool)
                | (Some(ItemKind::Tool), ItemKind::Tool)
                | (Some(ItemKind::Permission), ItemKind::Permission)
        );
        if !out.is_empty() && !suppress_blank && !matches!(item.kind, ItemKind::Verification) {
            out.push(Line::from(""));
        }
        match item.kind {
            ItemKind::Welcome => {}
            ItemKind::User => push_user(&mut out, item, theme, width),
            ItemKind::Assistant => push_assistant(&mut out, item, theme, width),
            ItemKind::Plan => push_plan_box(&mut out, item, theme, width),
            ItemKind::Diff => push_diff(&mut out, item, theme, width),
            ItemKind::Tool => {
                let mut result_error = None;
                for later in ui.items.iter().skip(index + 1) {
                    match later.kind {
                        ItemKind::Result { error } => {
                            result_error = Some(error);
                            break;
                        }
                        ItemKind::Permission => continue,
                        _ => break,
                    }
                }
                let running = result_error.is_none() && (item.streaming || ui.turn_active);
                push_tool(&mut out, item, result_error, running, theme);
            }
            ItemKind::Permission => push_permission_item(&mut out, item, theme, width),
            ItemKind::Result { .. } => push_result(&mut out, item, theme, width),
            ItemKind::Error => push_error(&mut out, item, theme, width),
            ItemKind::Warning => push_warning(&mut out, item, theme, width),
            ItemKind::System => {}
            ItemKind::Verification => push_verification(&mut out, item, theme, width),
        }
        previous = Some(item.kind);
    }
    if out.is_empty() {
        out.push(Line::from(Span::styled(
            "AUREL ready",
            Style::default().fg(theme.muted),
        )));
    }
    out
}

fn render_conversation(model: &mut FrameModel, area: Rect, ui: &UiState) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = &ui.theme;
    model.fill_rect(area, Style::default().bg(theme.bg).fg(theme.text));
    if ui.items.len() == 1 && ui.items[0].kind == ItemKind::Welcome {
        let hero_width = (area.width as usize).min(MAX_HERO_WIDTH as usize);
        let lines = welcome_hero_for_height(ui, hero_width, area.height as usize);
        let x = area.x + area.width.saturating_sub(hero_width as u16) / 2;
        let y = area.y + area.height.saturating_sub(lines.len() as u16) / 2;
        for (index, line) in lines.iter().enumerate() {
            let row = y + index as u16;
            if row >= area.y + area.height {
                break;
            }
            model.draw_line(x, row, line, hero_width);
        }
        return;
    }
    let all = build_transcript_lines(ui, area.width as usize);
    let view_h = area.height as usize;
    let scroll = if ui.follow_tail {
        all.len().saturating_sub(view_h)
    } else {
        ui.scroll_top.min(all.len().saturating_sub(view_h))
    };
    for (index, line) in all.iter().skip(scroll).take(view_h).enumerate() {
        model.draw_line(area.x, area.y + index as u16, line, area.width as usize);
    }
}

pub(crate) fn permission_panel_height(
    permission: &PermissionView,
    width: u16,
    body_height: u16,
) -> u16 {
    let content_w = (width as usize).saturating_sub(4).max(8);
    let mut rows = 0usize;
    let tool = format!(
        "{}  requires [{}]",
        permission.tool_name,
        permission
            .permissions
            .iter()
            .map(|p| p.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    rows += wrap_line(&tool, content_w).len();
    rows += wrap_line(&permission.summary, content_w).len();
    rows += wrap_line(&format!("risk: {}", permission.risk), content_w).len();
    if let Some(detail) = &permission.detail {
        rows += wrap_line(&format!("args: {detail}"), content_w).len();
    }
    let hint_h = wrap_line(PERMISSION_HINT, content_w).len();
    let total = 2 + 1 + rows + 1 + hint_h;
    let max_h = (body_height as usize).saturating_sub(2).max(7);
    total.clamp(7, max_h) as u16
}

fn render_permission(
    model: &mut FrameModel,
    area: Rect,
    permission: &PermissionView,
    ui: &UiState,
) {
    if area.width < 20 || area.height < 5 {
        return;
    }
    let theme = &ui.theme;
    model.fill_rect(area, Style::default().bg(theme.panel).fg(theme.text));
    let border_style = Style::default()
        .bg(theme.panel)
        .fg(theme.warning)
        .add_modifier(Modifier::BOLD);
    let x = area.x;
    let y = area.y;
    let w = area.width as usize;
    let h = area.height as usize;
    model.draw_str(x, y, &format!("╔{}╗", "═".repeat(w - 2)), border_style, w);
    for row in 1..h - 1 {
        model.draw_str(x, y + row as u16, "║", border_style, 1);
        model.draw_str(x + area.width - 1, y + row as u16, "║", border_style, 1);
    }
    model.draw_str(
        x,
        y + area.height - 1,
        &format!("╚{}╝", "═".repeat(w - 2)),
        border_style,
        w,
    );

    let title_y = y + 1;
    model.fill_rect(
        Rect::new(x + 1, title_y, area.width - 2, 1),
        Style::default().bg(theme.warning).fg(theme.bg),
    );
    let title_style = Style::default()
        .bg(theme.warning)
        .fg(theme.bg)
        .add_modifier(Modifier::BOLD);
    let title = " Permission required";
    model.draw_str(x + 2, title_y, title, title_style, w.saturating_sub(4));
    let tool = clip_with_ellipsis(&permission.tool_name, w.saturating_sub(24));
    let tool_w = str_width(&tool);
    if x + 2 + str_width(title) as u16 + 1 + tool_w as u16 <= x + area.width - 2 {
        model.draw_str(
            x + area.width - 2 - tool_w as u16,
            title_y,
            &tool,
            title_style,
            tool_w,
        );
    }

    let content_x = x + 2;
    let content_w = w.saturating_sub(4).max(8);
    let hint_lines = wrap_line(PERMISSION_HINT, content_w);
    let hint_h = hint_lines.len().min(h.saturating_sub(5)).max(1);
    let hint_start = y + area.height - 1 - hint_h as u16;
    let options_y = hint_start.saturating_sub(1);
    let content: Vec<String> = {
        let perms = permission
            .permissions
            .iter()
            .map(|p| p.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let mut rows = Vec::new();
        rows.extend(wrap_line(
            &format!("{}  requires [{perms}]", permission.tool_name),
            content_w,
        ));
        rows.extend(wrap_line(&permission.summary, content_w));
        rows.extend(wrap_line(&format!("risk: {}", permission.risk), content_w));
        if let Some(detail) = &permission.detail {
            rows.extend(wrap_line(&format!("args: {detail}"), content_w));
        }
        rows
    };
    for (row_y, (index, line)) in (y + 2..options_y).zip(content.iter().enumerate()) {
        let style = if index == 0 {
            Style::default()
                .bg(theme.panel)
                .fg(theme.tool)
                .add_modifier(Modifier::BOLD)
        } else if line.starts_with("risk:") {
            Style::default().bg(theme.panel).fg(theme.warning)
        } else if line.starts_with("args:") {
            Style::default().bg(theme.panel).fg(theme.muted)
        } else {
            Style::default().bg(theme.panel).fg(theme.text)
        };
        model.draw_str(content_x, row_y, line, style, content_w);
    }

    if options_y > title_y {
        let labels = PermissionView::option_labels();
        let mut spans: Vec<Span<'static>> = Vec::new();
        for (index, label) in labels.iter().enumerate() {
            if index > 0 {
                spans.push(Span::styled(" ", Style::default().bg(theme.panel)));
            }
            let selected = index == permission.selected;
            let style = if selected {
                Style::default()
                    .bg(theme.warning)
                    .fg(theme.bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
                    .bg(theme.raised)
                    .fg(theme.text)
                    .add_modifier(Modifier::BOLD)
            };
            spans.push(Span::styled(format!("[ {label} ]"), style));
        }
        let line = Line::from(spans);
        model.draw_line(content_x, options_y, &line, content_w);
    }
    for (index, line) in hint_lines.iter().take(hint_h).enumerate() {
        let row = hint_start + index as u16;
        if row >= y + area.height - 1 {
            break;
        }
        model.draw_str(
            content_x,
            row,
            line,
            Style::default().bg(theme.panel).fg(theme.muted),
            content_w,
        );
    }
}

fn step_detail(step: &crate::ui::PlanStepView) -> String {
    let mut parts = Vec::new();
    if !step.files.is_empty() {
        parts.push(format!("files: {}", step.files));
    }
    if !step.rationale.is_empty() {
        parts.push(format!("why: {}", step.rationale));
    }
    if !step.done_check.is_empty() {
        parts.push(format!("done: {}", step.done_check));
    }
    parts.join(" | ")
}

pub(crate) fn plan_panel_height(plan: &PlanView, width: u16, body_height: u16) -> u16 {
    let content_w = (width as usize).saturating_sub(4).max(8);
    let mut rows = 1 + wrap_line(&plan.summary, content_w).len();
    for step in &plan.steps {
        rows += 1;
        let detail = step_detail(step);
        if !detail.is_empty() {
            rows += wrap_line(&format!("   {detail}"), content_w).len();
        }
    }
    if plan.more_steps > 0 {
        rows += 1;
    }
    let hint_h = wrap_line(PLAN_HINT, content_w).len();
    let total = 2 + 1 + rows + 1 + hint_h;
    let max_h = (body_height as usize).saturating_sub(2).max(7);
    total.clamp(7, max_h) as u16
}

fn render_plan(model: &mut FrameModel, area: Rect, plan: &PlanView, ui: &UiState) {
    if area.width < 20 || area.height < 5 {
        return;
    }
    let theme = &ui.theme;
    model.fill_rect(area, Style::default().bg(theme.panel).fg(theme.text));
    let border_style = Style::default()
        .bg(theme.panel)
        .fg(theme.plan)
        .add_modifier(Modifier::BOLD);
    let x = area.x;
    let y = area.y;
    let w = area.width as usize;
    let h = area.height as usize;
    model.draw_str(x, y, &format!("╔{}╗", "═".repeat(w - 2)), border_style, w);
    for row in 1..h - 1 {
        model.draw_str(x, y + row as u16, "║", border_style, 1);
        model.draw_str(x + area.width - 1, y + row as u16, "║", border_style, 1);
    }
    model.draw_str(
        x,
        y + area.height - 1,
        &format!("╚{}╝", "═".repeat(w - 2)),
        border_style,
        w,
    );

    let title_y = y + 1;
    model.fill_rect(
        Rect::new(x + 1, title_y, area.width - 2, 1),
        Style::default().bg(theme.plan).fg(theme.bg),
    );
    let title_style = Style::default()
        .bg(theme.plan)
        .fg(theme.bg)
        .add_modifier(Modifier::BOLD);
    model.draw_str(
        x + 2,
        title_y,
        " Plan approval required",
        title_style,
        w.saturating_sub(4),
    );
    let right = clip_with_ellipsis(&plan.title, w.saturating_sub(26));
    let rw = str_width(&right);
    if rw > 0 && x + 24 + rw as u16 + 2 <= x + area.width - 2 {
        model.draw_str(
            x + area.width - 2 - rw as u16,
            title_y,
            &right,
            title_style,
            rw,
        );
    }

    let content_x = x + 2;
    let content_w = w.saturating_sub(4).max(8);
    let hint_lines = wrap_line(PLAN_HINT, content_w);
    let hint_h = hint_lines.len().min(h.saturating_sub(5)).max(1);
    let hint_start = y + area.height - 1 - hint_h as u16;
    let options_y = hint_start.saturating_sub(1);
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(vec![
        Span::styled(
            plan.title.clone(),
            Style::default()
                .bg(theme.panel)
                .fg(theme.text)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            "  awaiting approval",
            Style::default().bg(theme.panel).fg(theme.plan),
        ),
    ]));
    for piece in wrap_line(&plan.summary, content_w) {
        lines.push(Line::from(Span::styled(
            piece,
            Style::default().bg(theme.panel).fg(theme.muted),
        )));
    }
    for (index, step) in plan.steps.iter().enumerate() {
        let status_color = match step.status {
            PlanStepStatus::Done => theme.success,
            PlanStepStatus::Failed => theme.danger,
            PlanStepStatus::InProgress => theme.accent,
            _ => theme.plan,
        };
        lines.push(Line::from(vec![
            Span::styled(
                step_icon(step.status),
                Style::default()
                    .bg(theme.panel)
                    .fg(status_color)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" {} ", index + 1),
                Style::default().bg(theme.panel).fg(theme.muted),
            ),
            Span::styled(
                step.title.clone(),
                Style::default()
                    .bg(theme.panel)
                    .fg(theme.text)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
        let detail = step_detail(step);
        if !detail.is_empty() {
            for piece in wrap_line(&format!("   {detail}"), content_w) {
                lines.push(Line::from(Span::styled(
                    piece,
                    Style::default().bg(theme.panel).fg(theme.muted),
                )));
            }
        }
    }
    if plan.more_steps > 0 {
        lines.push(Line::from(Span::styled(
            format!("   … {} more step(s)", plan.more_steps),
            Style::default().bg(theme.panel).fg(theme.warning),
        )));
    }
    for (row_y, line) in (y + 2..options_y).zip(lines.iter()) {
        model.draw_line(content_x, row_y, line, content_w);
    }
    if options_y > title_y {
        let labels = PlanView::option_labels();
        let mut spans: Vec<Span<'static>> = Vec::new();
        for (index, label) in labels.iter().enumerate() {
            if index > 0 {
                spans.push(Span::styled(" ", Style::default().bg(theme.panel)));
            }
            let selected = index == plan.selected;
            let style = if selected {
                Style::default()
                    .bg(theme.plan)
                    .fg(theme.bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
                    .bg(theme.raised)
                    .fg(theme.text)
                    .add_modifier(Modifier::BOLD)
            };
            spans.push(Span::styled(format!("[ {label} ]"), style));
        }
        model.draw_line(content_x, options_y, &Line::from(spans), content_w);
    }
    for (index, line) in hint_lines.iter().take(hint_h).enumerate() {
        let row = hint_start + index as u16;
        if row >= y + area.height - 1 {
            break;
        }
        model.draw_str(
            content_x,
            row,
            line,
            Style::default().bg(theme.panel).fg(theme.muted),
            content_w,
        );
    }
}

fn panel_border_color(kind: PanelKind, theme: &Theme) -> Color {
    match kind {
        PanelKind::Plan => theme.plan,
        PanelKind::Diff => theme.accent,
        PanelKind::Context => theme.tool,
        PanelKind::Memory => theme.plan,
        PanelKind::Git => theme.user,
        PanelKind::Help => theme.accent,
        _ => theme.border,
    }
}

fn draw_titled_panel(
    model: &mut FrameModel,
    area: Rect,
    title: &str,
    bottom_hint: Option<&str>,
    border: Color,
    bg: Color,
    theme: &Theme,
) {
    if area.width < 8 || area.height < 3 {
        return;
    }
    let x = area.x;
    let y = area.y;
    let w = area.width as usize;
    let h = area.height as usize;
    let border_style = Style::default().bg(bg).fg(border);
    let bar_bg = theme.header_bg;
    model.fill_rect(area, Style::default().bg(bg).fg(theme.text));
    model.fill_rect(Rect::new(x, y, area.width, 1), Style::default().bg(bar_bg));
    model.draw_str(x, y, "╭", Style::default().bg(bar_bg).fg(border), 1);
    model.draw_str(
        x + area.width - 1,
        y,
        "╮",
        Style::default().bg(bar_bg).fg(border),
        1,
    );
    let title_text = format!(" {} ", one_line(title));
    let title_w = str_width(&title_text).min(w.saturating_sub(4));
    model.draw_str(
        x + 2,
        y,
        &title_text,
        Style::default()
            .bg(bar_bg)
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD),
        title_w,
    );
    for row in 1..h - 1 {
        model.draw_str(x, y + row as u16, "│", border_style, 1);
        model.draw_str(x + area.width - 1, y + row as u16, "│", border_style, 1);
    }
    model.fill_rect(
        Rect::new(x, y + area.height - 1, area.width, 1),
        Style::default().bg(bg),
    );
    model.draw_str(x, y + area.height - 1, "╰", border_style, 1);
    model.draw_str(
        x + area.width - 1,
        y + area.height - 1,
        "╯",
        border_style,
        1,
    );
    let mut fill_start = x + 1;
    if let Some(hint) = bottom_hint {
        let text = format!(" {} ", one_line(hint));
        let hw = str_width(&text).min(w.saturating_sub(4)) as u16;
        let hx = x + 1 + (area.width - 2).saturating_sub(hw) / 2;
        model.draw_str(
            hx,
            y + area.height - 1,
            clip_to_width(&text, hw as usize),
            Style::default().bg(bg).fg(theme.muted),
            hw as usize,
        );
        fill_start = hx + hw;
    }
    let fill_end = x + area.width - 1;
    if fill_end > fill_start {
        let dashes = "─".repeat((fill_end - fill_start) as usize);
        model.draw_str(
            fill_start,
            y + area.height - 1,
            &dashes,
            border_style,
            dashes.len(),
        );
    }
}

fn render_panel(model: &mut FrameModel, area: Rect, panel: &PanelState, ui: &UiState) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = &ui.theme;
    let border = panel_border_color(panel.kind, theme);
    model.fill_rect(area, Style::default().bg(theme.panel).fg(theme.text));
    if area.width < 14 || area.height < 3 {
        return;
    }
    let x = area.x;
    let y = area.y;
    let w = area.width as usize;
    let h = area.height as usize;
    let bar_bg = theme.header_bg;
    model.fill_rect(Rect::new(x, y, area.width, 1), Style::default().bg(bar_bg));
    model.fill_rect(
        Rect::new(x, y + area.height - 1, area.width, 1),
        Style::default().bg(theme.panel),
    );
    let border_style = Style::default().bg(theme.panel).fg(border);
    model.draw_str(x, y, "╭", Style::default().bg(bar_bg).fg(border), 1);
    model.draw_str(
        x + area.width - 1,
        y,
        "╮",
        Style::default().bg(bar_bg).fg(border),
        1,
    );
    for row in 1..h - 1 {
        model.draw_str(x, y + row as u16, "│", border_style, 1);
        model.draw_str(x + area.width - 1, y + row as u16, "│", border_style, 1);
    }
    let right_label = " Esc close ";
    let right_w = str_width(right_label).min(w.saturating_sub(4));
    let show_right = w >= 24;
    let title_space = if show_right {
        w.saturating_sub(4 + right_w + 1)
    } else {
        w.saturating_sub(4)
    };
    let title = format!(
        " {} ",
        middle_truncate(&panel.title, title_space.saturating_sub(2).max(1))
    );
    model.draw_str(
        x + 2,
        y,
        &title,
        Style::default()
            .bg(bar_bg)
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD),
        title_space,
    );
    if show_right {
        model.draw_str(
            x + area.width - 2 - right_w as u16,
            y,
            right_label,
            Style::default()
                .bg(bar_bg)
                .fg(theme.text)
                .add_modifier(Modifier::BOLD),
            right_w,
        );
    }
    let content = Rect::new(
        x + 2,
        y + 1,
        area.width.saturating_sub(4),
        area.height.saturating_sub(2),
    );
    if content.width == 0 || content.height == 0 {
        return;
    }
    let lines = panel_content_lines_themed(panel, content.width as usize, theme);
    let max_scroll = lines.len().saturating_sub(content.height as usize);
    let scroll = panel.scroll.min(max_scroll);
    for (index, line) in lines
        .iter()
        .skip(scroll)
        .take(content.height as usize)
        .enumerate()
    {
        model.draw_line(
            content.x,
            content.y + index as u16,
            line,
            content.width as usize,
        );
    }
    let bottom = format!("╰{}╯", "─".repeat(w.saturating_sub(2)));
    model.draw_str(x, y + area.height - 1, &bottom, border_style, w);
}

fn render_picker(model: &mut FrameModel, body: Rect, ui: &UiState) {
    let theme = &ui.theme;
    let Some(picker) = &ui.picker else {
        return;
    };
    let width = body.width.clamp(20, 64);
    let height = ((PanelKind::PICKER.len() as u16) + 4).min(body.height.max(6));
    let x = body.x + body.width.saturating_sub(width) / 2;
    let y = body.y + body.height.saturating_sub(height) / 2;
    let area = Rect::new(x, y, width, height);
    model.clear_rect(area, Style::default().bg(theme.panel).fg(theme.text));
    draw_titled_panel(
        model,
        area,
        "Panels",
        Some("↑↓ choose · Enter open · Esc close"),
        theme.accent,
        theme.panel,
        theme,
    );
    if area.height < 4 || area.width < 10 {
        return;
    }
    let inner_x = area.x + 2;
    let inner_w = area.width.saturating_sub(4) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let selected = picker.selected.min(PanelKind::PICKER.len() - 1);
    let max_scroll = PanelKind::PICKER.len().saturating_sub(inner_h);
    let start = selected
        .saturating_sub(inner_h.saturating_sub(1))
        .min(max_scroll);
    for (row, index) in (start..PanelKind::PICKER.len()).take(inner_h).enumerate() {
        let kind = PanelKind::PICKER[index];
        let y = area.y + 1 + row as u16;
        let is_selected = index == selected;
        if is_selected {
            model.fill_rect(
                Rect::new(area.x + 1, y, area.width - 2, 1),
                Style::default().bg(theme.chip_bg),
            );
        }
        let style = if is_selected {
            Style::default()
                .bg(theme.chip_bg)
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().bg(theme.panel).fg(theme.text)
        };
        let desc_style = Style::default()
            .bg(if is_selected {
                theme.chip_bg
            } else {
                theme.panel
            })
            .fg(if is_selected { theme.text } else { theme.muted });
        let cursor = if is_selected { "› " } else { "  " };
        let label = format!("{}{}", cursor, kind.picker_label());
        let label_w = str_width(&label).min(inner_w);
        model.draw_str(inner_x, y, &label, style, label_w);
        let desc = format!("  {}", kind.picker_description());
        let desc_w = inner_w.saturating_sub(label_w);
        if desc_w > 2 {
            model.draw_str(inner_x + label_w as u16, y, &desc, desc_style, desc_w);
        }
    }
}

fn render_slash_menu(model: &mut FrameModel, layout: LayoutAreas, ui: &UiState) {
    let theme = &ui.theme;
    let matches = crate::ui::slash_matches(&ui.input);
    if matches.is_empty() {
        return;
    }
    let width = layout
        .input
        .width
        .clamp(24, 64)
        .min(layout.body.width.max(20));
    let visible = matches.len().min(6);
    let height = (visible as u16 + 2).min(layout.input.y.saturating_sub(layout.body.y));
    if height < 3 {
        return;
    }
    let y = layout.input.y.saturating_sub(height);
    let area = Rect::new(layout.input.x, y, width, height);
    model.clear_rect(area, Style::default().bg(theme.panel).fg(theme.text));
    draw_titled_panel(
        model,
        area,
        "Commands",
        None,
        theme.accent,
        theme.panel,
        theme,
    );
    let inner_x = area.x + 2;
    let inner_w = area.width.saturating_sub(4) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let selected = ui.slash_index.min(matches.len().saturating_sub(1));
    let start = selected.saturating_sub(inner_h.saturating_sub(1));
    for (row, (index, command)) in matches
        .iter()
        .enumerate()
        .skip(start)
        .take(inner_h)
        .enumerate()
    {
        let y = area.y + 1 + row as u16;
        let is_selected = index == selected;
        if is_selected {
            model.fill_rect(
                Rect::new(area.x + 1, y, area.width - 2, 1),
                Style::default().bg(theme.chip_bg),
            );
        }
        let name_style = if is_selected {
            Style::default()
                .bg(theme.chip_bg)
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().bg(theme.panel).fg(theme.accent)
        };
        let desc_style = Style::default()
            .bg(if is_selected {
                theme.chip_bg
            } else {
                theme.panel
            })
            .fg(theme.muted);
        let name = format!("{} {}", if is_selected { "›" } else { " " }, command.name);
        let name_w = str_width(&name).min(inner_w);
        model.draw_str(inner_x, y, &name, name_style, name_w);
        let desc_w = inner_w.saturating_sub(name_w + 2);
        if desc_w > 3 {
            model.draw_str(
                inner_x + name_w as u16 + 2,
                y,
                command.description,
                desc_style,
                desc_w,
            );
        }
    }
}
