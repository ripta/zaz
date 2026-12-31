//! Terminal UI for zaz.
//!
//! Provides an interactive terminal interface using Ratatui.

pub mod ansi;
mod app;
mod colors;
pub mod daemon;
mod error;
mod events;
pub mod help;
mod json;
pub mod logs;
mod numbered;
mod search;
pub mod styles;
mod ui;

pub use app::{App, Focus, InputMode, QuitAction, SuggestedCommands, TuiStyle};
// What `Event::Key` holds.
pub use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
pub use daemon::{
    ClientCommand, DaemonConnection, LogEvent, LogLine, LogSource, NumberedLogLine, PageKey,
    ReadMode, POLL_INTERVAL,
};
pub use error::TuiError;
pub use events::Event;
pub use help::{draw_help, HelpScroll};
pub use logs::{LogBuffer, StoredLog};
pub use numbered::NumberedView;
pub use styles::{get_renderer, FullStyle, MultiPaneStyle, PaneLayout, StyleRenderer};
