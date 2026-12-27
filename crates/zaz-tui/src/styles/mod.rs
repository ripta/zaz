//! Extensible style system for the TUI.
//!
//! This module provides a trait-based architecture for rendering different
//! TUI styles. New styles can be added by implementing the `StyleRenderer` trait.
//!
//! # Architecture
//!
//! Each style is responsible for:
//! - Drawing the UI (`draw`)
//! - Handling all keyboard input (`handle_key`)
//! - Managing its own state (scroll positions, selection, etc.)
//!
//! The `App` struct delegates input handling to the active style via the
//! `handle_key` method, allowing each style to have completely different
//! behavior for the same keys.

mod full;
mod multi_pane;

pub use full::FullStyle;
pub use multi_pane::MultiPaneStyle;

use crate::app::App;
use crate::daemon::ClientCommand;
use crossterm::event::KeyEvent;
use ratatui::{layout::Rect, Frame};

/// Layout information for a single pane in the TUI.
#[derive(Debug, Clone)]
pub struct PaneLayout {
    /// The rectangular area for this pane.
    pub area: Rect,
    /// The process name associated with this pane (if any).
    pub process: Option<String>,
    /// Whether this pane is currently focused.
    pub focused: bool,
}

/// Information about the currently selected process.
#[derive(Debug, Clone)]
pub struct SelectedProcess {
    /// The group name containing this process.
    pub group: String,
    /// The process name.
    pub process: String,
    /// Whether this is a group (vs individual task/daemon).
    pub is_group: bool,
}

/// Result of handling a key event.
#[derive(Debug, Clone)]
pub enum KeyResult {
    /// Key was handled, no further action needed.
    Handled,
    /// Key was not handled, try default handlers.
    NotHandled,
    /// Request to restart the selected process.
    Restart(SelectedProcess),
    /// Request to restart all groups.
    RestartAll,
    /// Request to send a command to the daemon.
    Command(ClientCommand),
    /// Request to set a status message.
    SetStatus(String),
    /// Request to set an error message.
    SetError(String),
}

/// Trait for rendering a TUI style.
///
/// Implement this trait to add a new display style to the TUI.
/// Each style is responsible for:
/// - Drawing the complete UI
/// - Handling all keyboard input (navigation, actions, etc.)
/// - Managing scroll state for its panes
///
/// # Required Methods
///
/// - `draw`: Render the UI for this style
/// - `handle_key`: Process keyboard input
/// - `name`: Return the style name for display
///
/// # State Management
///
/// Styles should use `App` fields for state:
/// - `selected_item`: Selection index for Full style's groups tree
/// - `selected_pane`: Selection index for Multi Pane style's panes
/// - `pane_anchor`: Per-pane number of the top line for Multi Pane style
/// - `log_anchor`: Number of the top line of the combined log for Full style
/// - `focus`: Which element is focused
pub trait StyleRenderer: Send + Sync {
    /// Draw the complete UI for this style.
    ///
    /// This method should render all UI elements including:
    /// - Main content area (groups tree, panes, logs)
    /// - Status bar
    /// - Any style-specific overlays
    fn draw(&self, frame: &mut Frame, app: &mut App);

    /// Handle a key press.
    ///
    /// This is the main entry point for all keyboard input when this style
    /// is active. The style should handle:
    /// - Navigation (j/k, arrows, Tab, etc.)
    /// - Actions (r for restart, c for clear, etc.)
    /// - Scrolling (g/G, PgUp/PgDn, Ctrl+d/u)
    /// - Mode switching (handled by App, but style can request it)
    ///
    /// Returns `KeyResult` indicating what happened:
    /// - `Handled`: Key was processed, no further action
    /// - `NotHandled`: Key was not recognized, try default handlers
    /// - `Restart(process)`: Request to restart a process
    /// - `Command(cmd)`: Send a command to the daemon
    fn handle_key(&self, app: &mut App, key: KeyEvent) -> KeyResult;

    /// Get the display name of this style.
    fn name(&self) -> &'static str;

    /// Calculate the layout of panes for the given area and task count.
    ///
    /// Returns a list of `PaneLayout` structs describing each pane's position.
    /// This is primarily used for testing and introspection.
    fn calculate_layout(&self, area: Rect, task_count: usize) -> Vec<PaneLayout>;

    /// Get information about the currently selected process.
    ///
    /// Returns `None` if nothing is selected or the selection is invalid.
    fn get_selected_process(&self, app: &App) -> Option<SelectedProcess>;

    /// Called when the style becomes active.
    ///
    /// Use this to initialize style-specific state.
    fn on_activate(&self, _app: &mut App) {}

    /// Get the total number of log lines visible in the current view.
    ///
    /// Used for calculating scroll limits. Returns (visible_height, total_lines).
    fn log_dimensions(&self, app: &App) -> (usize, usize) {
        (20, app.logs.log_total("*")) // Default: 20 visible lines
    }
}

/// Get a renderer for the specified style.
pub fn get_renderer(style: crate::app::TuiStyle) -> Box<dyn StyleRenderer> {
    match style {
        crate::app::TuiStyle::Full => Box::new(FullStyle),
        crate::app::TuiStyle::MultiPane => Box::new(MultiPaneStyle),
    }
}

/// Fixtures the render tests of the styles share.
#[cfg(test)]
mod testing {
    use super::StyleRenderer;
    use crate::app::App;

    /// The screen a style draws, one string for each row.
    pub(super) fn screen(style: &impl StyleRenderer, app: &mut App) -> String {
        let backend = ratatui::backend::TestBackend::new(150, 20);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|frame| style.draw(frame, app)).unwrap();

        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// A group whose task and service are both owed a restart.
    pub(super) fn owing(reason: &str) -> App {
        let mut app = App::default();
        let service = zaz_daemon::ProcessState {
            name: "db".to_string(),
            status: zaz_daemon::ProcessStatus::Starting,
            pid: Some(99),
            restart_owed: Some(reason.to_string()),
            ..Default::default()
        };
        let task = zaz_daemon::ProcessState {
            name: "seed".to_string(),
            restart_owed: Some(reason.to_string()),
            ..Default::default()
        };
        let group = zaz_daemon::GroupState {
            name: "g".to_string(),
            tasks: vec![task],
            services: vec![service],
            ..Default::default()
        };
        app.state.groups.insert("g".to_string(), group);

        app
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::TuiStyle;
    use ratatui::style::Color;

    #[test]
    fn test_get_renderer_full() {
        let renderer = get_renderer(TuiStyle::Full);
        assert_eq!(renderer.name(), "Full");
    }

    #[test]
    fn test_get_renderer_multi_pane() {
        let renderer = get_renderer(TuiStyle::MultiPane);
        assert_eq!(renderer.name(), "Multi Pane");
    }

    #[test]
    fn test_pane_layout() {
        let layout = PaneLayout {
            area: Rect::new(0, 0, 80, 24),
            process: Some("server".to_string()),
            focused: true,
        };
        assert!(layout.focused);
        assert_eq!(layout.process, Some("server".to_string()));
    }

    #[test]
    fn test_selected_process() {
        let selected = SelectedProcess {
            group: "backend".to_string(),
            process: "server".to_string(),
            is_group: false,
        };
        assert_eq!(selected.group, "backend");
        assert_eq!(selected.process, "server");
        assert!(!selected.is_group);
    }

    /// The foreground color of the first cell of `text` on the screen a style draws.
    fn color_of(style: TuiStyle, log_colors: zaz_config::LogColorConfig, text: &str) -> Color {
        let user_config = zaz_config::UserConfig {
            log_colors,
            ..Default::default()
        };
        let mut app = App::new(style, user_config, "zaz.toml".to_string());
        app.state.groups.insert(
            "g".to_string(),
            zaz_daemon::GroupState {
                name: "g".to_string(),
                services: vec![zaz_daemon::ProcessState {
                    name: "p".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let line = zaz_daemon::LogLine::stdout("p", "\x1b[34mBLUE\x1b[0m then ERROR here");
        let numbered = crate::daemon::NumberedLogLine {
            number: 1,
            line: line.into(),
        };
        app.logs.apply_follow(vec![numbered], 0);

        let backend = ratatui::backend::TestBackend::new(150, 20);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| get_renderer(style).draw(frame, &mut app))
            .unwrap();
        let buffer = terminal.backend().buffer();

        (0..buffer.area.height)
            .find_map(|y| {
                let row: Vec<&str> = (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect();
                let x = (0..row.len()).find(|&x| row[x..].concat().starts_with(text))?;

                Some(buffer[(x as u16, y)].fg)
            })
            .unwrap_or_else(|| panic!("{text:?} is not on the {style:?} screen"))
    }

    /// Catches a style that skips the rules or the ANSI setting, which each style once read for
    /// itself.
    #[test]
    fn every_style_follows_the_log_colors() {
        for style in [TuiStyle::Full, TuiStyle::MultiPane] {
            let defaults = zaz_config::LogColorConfig::default;
            let no_ansi = || zaz_config::LogColorConfig {
                preserve_ansi: false,
                ..defaults()
            };

            assert_eq!(
                color_of(style, defaults(), "BLUE"),
                Color::Blue,
                "{style:?}"
            );
            assert_eq!(
                color_of(style, defaults(), "ERROR"),
                Color::Red,
                "{style:?}"
            );
            assert_eq!(
                color_of(style, defaults(), "here"),
                Color::Reset,
                "{style:?}"
            );
            assert_eq!(
                color_of(style, no_ansi(), "BLUE"),
                Color::Reset,
                "{style:?}"
            );
            assert_eq!(color_of(style, no_ansi(), "ERROR"), Color::Red, "{style:?}");
        }
    }
}
