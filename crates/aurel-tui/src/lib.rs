//! Interactive terminal interface for AUREL.

pub mod app;
pub mod theme;
pub mod ui;

pub use app::{run_tui, App, TuiError, TuiOptions};
pub use theme::Theme;
pub use ui::{ItemKind, PermissionView, TranscriptItem, UiState};
