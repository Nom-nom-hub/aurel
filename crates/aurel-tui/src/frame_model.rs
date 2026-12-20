//! Cell-level frame model used by the renderer and layout tests.
//!
//! Rendering writes into this model first. Each text write is recorded per
//! cell so tests can fail when two spans land in the same cell. Background
//! fills do not count as text writes; overlays clear the region first.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use unicode_width::UnicodeWidthChar;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameCell {
    pub symbol: String,
    pub fg: Option<Color>,
    pub bg: Option<Color>,
    pub modifier: Modifier,
}

impl FrameCell {
    fn apply(&mut self, style: Style) {
        if let Some(fg) = style.fg {
            self.fg = Some(fg);
        }
        if let Some(bg) = style.bg {
            self.bg = Some(bg);
        }
        self.modifier = (self.modifier | style.add_modifier) & !style.sub_modifier;
    }
}

/// Result of composing one frame. `overlaps` counts text writes that landed on
/// cells already written by earlier text (ignoring explicit overlay clears).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameModel {
    width: u16,
    height: u16,
    cells: Vec<FrameCell>,
    text_writes: Vec<u32>,
    overlaps: usize,
}

impl FrameModel {
    pub fn new(width: u16, height: u16, base: Style) -> Self {
        let cell = FrameCell {
            symbol: " ".into(),
            fg: base.fg,
            bg: base.bg,
            modifier: base.add_modifier,
        };
        Self {
            width,
            height,
            cells: vec![cell; width as usize * height as usize],
            text_writes: vec![0; width as usize * height as usize],
            overlaps: 0,
        }
    }

    pub fn width(&self) -> u16 {
        self.width
    }

    pub fn height(&self) -> u16 {
        self.height
    }

    pub fn overlaps(&self) -> usize {
        self.overlaps
    }

    pub fn text_write_count(&self, x: u16, y: u16) -> u32 {
        self.index(x, y)
            .map(|index| self.text_writes[index])
            .unwrap_or(0)
    }

    pub fn cell(&self, x: u16, y: u16) -> &FrameCell {
        let index = self.index(x, y).unwrap_or(0);
        &self.cells[index]
    }

    fn index(&self, x: u16, y: u16) -> Option<usize> {
        if x < self.width && y < self.height {
            Some(y as usize * self.width as usize + x as usize)
        } else {
            None
        }
    }

    /// Paint a background surface without recording text writes.
    pub(crate) fn fill_rect(&mut self, rect: Rect, style: Style) {
        for y in rect.y..rect.y.saturating_add(rect.height).min(self.height) {
            for x in rect.x..rect.x.saturating_add(rect.width).min(self.width) {
                if let Some(index) = self.index(x, y) {
                    let cell = &mut self.cells[index];
                    cell.symbol = " ".into();
                    cell.apply(style);
                }
            }
        }
    }

    /// Clear a region for an overlay (picker, menu) and reset its write marks.
    pub(crate) fn clear_rect(&mut self, rect: Rect, style: Style) {
        self.fill_rect(rect, style);
        for y in rect.y..rect.y.saturating_add(rect.height).min(self.height) {
            for x in rect.x..rect.x.saturating_add(rect.width).min(self.width) {
                if let Some(index) = self.index(x, y) {
                    self.text_writes[index] = 0;
                }
            }
        }
    }

    pub(crate) fn put(&mut self, x: u16, y: u16, symbol: &str, style: Style) {
        let Some(index) = self.index(x, y) else {
            return;
        };
        if self.text_writes[index] > 0 {
            self.overlaps += 1;
        }
        self.text_writes[index] += 1;
        let cell = &mut self.cells[index];
        cell.symbol = symbol.to_string();
        cell.apply(style);
    }

    /// Draw one line of text, clipped to `max_width` cells. Returns the width
    /// in cells that was actually written.
    pub(crate) fn draw_str(
        &mut self,
        x: u16,
        y: u16,
        text: &str,
        style: Style,
        max_width: usize,
    ) -> usize {
        if y >= self.height || max_width == 0 {
            return 0;
        }
        let mut cx = x;
        let mut used = 0usize;
        for ch in text.chars() {
            if ch == '\n' || ch == '\r' {
                break;
            }
            let width = ch.width().unwrap_or(0);
            if width == 0 {
                continue;
            }
            if used + width > max_width || cx as usize + width > self.width as usize {
                break;
            }
            self.put(cx, y, &ch.to_string(), style);
            if width == 2 {
                self.put(cx + 1, y, "", style);
            }
            cx = cx.saturating_add(width as u16);
            used += width;
        }
        used
    }

    pub(crate) fn draw_line(&mut self, x: u16, y: u16, line: &Line<'_>, max_width: usize) -> usize {
        let mut used = 0usize;
        for span in &line.spans {
            let remaining = max_width.saturating_sub(used);
            if remaining == 0 {
                break;
            }
            let span_width = span.width();
            let written = self.draw_str(x + used as u16, y, &span.content, span.style, remaining);
            used += written;
            if written < span_width {
                break;
            }
        }
        used
    }

    pub(crate) fn blit(&self, buffer: &mut Buffer) {
        let area = *buffer.area();
        for y in 0..self.height.min(area.height) {
            for x in 0..self.width.min(area.width) {
                let source = &self.cells[y as usize * self.width as usize + x as usize];
                let cell = &mut buffer[(area.x + x, area.y + y)];
                cell.set_symbol(&source.symbol);
                let mut style = Style::default();
                if let Some(fg) = source.fg {
                    style = style.fg(fg);
                }
                if let Some(bg) = source.bg {
                    style = style.bg(bg);
                }
                style = style.add_modifier(source.modifier);
                cell.set_style(style);
            }
        }
    }
}
