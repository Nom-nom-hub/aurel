//! Interactive terminal interface for AUREL.

pub mod app;
pub mod frame_model;
pub mod render;
pub mod theme;
pub mod ui;

pub use app::{run_tui, App, TuiError, TuiOptions};
pub use frame_model::{FrameCell, FrameModel};
pub use theme::Theme;
pub use ui::{ItemKind, PermissionView, TranscriptItem, UiState};
