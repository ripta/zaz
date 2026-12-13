//! Application state and logic.

use crate::daemon::{ClientCommand, DaemonConnection};
use crate::logs::LogBuffer;
use crate::styles::{get_renderer, KeyResult};
use crate::{events, Event, TuiError};
use crossterm::{
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, Terminal};
use std::collections::HashMap;
use std::io::{self, Stdout};
use std::path::Path;
use std::time::Duration;
use zaz_config::{TuiStylePreference, UserConfig};
use zaz_daemon::DaemonState;

/// TUI display style.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TuiStyle {
    /// Full style with group tree and logs pane.
    #[default]
    Full,
    /// Multi-pane style with one pane per task.
    MultiPane,
}

impl From<TuiStylePreference> for TuiStyle {
    fn from(pref: TuiStylePreference) -> Self {
        match pref {
            TuiStylePreference::Full => TuiStyle::Full,
            TuiStylePreference::MultiPane => TuiStyle::MultiPane,
        }
    }
}

/// Current input mode for the TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InputMode {
    /// Normal navigation mode.
    #[default]
    Normal,
    /// Filtering logs.
    Filter,
    /// Searching logs.
    Search,
}

/// What should happen to the daemon once the TUI has exited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuitAction {
    /// Leave the daemon running.
    Detach,
    /// Stop the daemon.
    StopDaemon,
}

/// Which pane is focused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Focus {
    /// Groups tree (full style).
    #[default]
    Groups,
    /// Logs pane.
    Logs,
    /// Task pane (multipane style).
    Pane(usize),
}

/// Connection status for display in status bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConnectionStatus {
    /// Initial state, not yet connected.
    #[default]
    Initial,
    /// Connected and loaded config.
    Loaded,
    /// Disconnected from daemon.
    Disconnected,
    /// Just reconnected, waiting for sync.
    Reconnected,
}

/// Main application state.
pub struct App {
    // === Core ===
    /// Config file name (e.g., "zaz.toml").
    pub config_name: String,
    /// Current display style.
    pub style: TuiStyle,
    /// Daemon state (updated periodically).
    pub state: DaemonState,
    /// Connection to the daemon.
    pub daemon: Option<DaemonConnection>,
    /// Log buffer with filtering/search.
    pub logs: LogBuffer,

    // === UI State ===
    /// Currently focused element.
    pub focus: Focus,
    /// Selected item index in flat list (groups + tasks + daemons).
    pub selected_item: usize,
    /// Selected pane index (Multi Pane style).
    pub selected_pane: usize,
    /// Current page for pagination (Multi Pane style).
    pub current_page: usize,
    /// Number of panes per page (Multi Pane style, default 2-3 based on width).
    pub panes_per_page: usize,
    /// Log scroll offset (first visible line) for Full style.
    pub log_scroll: usize,
    /// Visible height of log pane (updated during render) for Full style.
    pub log_visible_height: usize,
    /// Sidebar width high-water mark (only grows, never shrinks) for Full style.
    pub sidebar_min_width: u16,
    /// Per-pane scroll offsets (for Multi Pane style).
    pub pane_scroll: HashMap<usize, usize>,
    /// Per-pane follow mode (for Multi Pane style).
    pub pane_follow: HashMap<usize, bool>,
    /// Per-pane visible height (for Multi Pane style, updated during render).
    pub pane_visible_height: HashMap<usize, usize>,
    /// Whether to show full timestamps (vs compact time-only).
    pub show_full_timestamp: bool,

    // === Input Modes ===
    /// Current input mode.
    pub input_mode: InputMode,
    /// Filter input buffer.
    pub filter_input: String,
    /// Search input buffer.
    pub search_input: String,

    // === Animation ===
    /// Animation tick counter (0-255, wraps).
    pub animation_tick: u8,
    /// User configuration.
    pub user_config: UserConfig,

    // === Lifecycle ===
    /// Whether quitting stops the daemon.
    pub stop_on_exit: bool,
    /// Set once the user quits. The event loop ends, and the caller acts on it after the
    /// terminal is restored.
    pub quit: Option<QuitAction>,
    /// Transient status message with expiration.
    pub transient_message: Option<TransientMessage>,
    /// Whether to show help overlay.
    pub show_help: bool,

    // === Lazy Loading ===
    /// Whether any page fetch is in-flight (Full style).
    pub log_loading: bool,
    /// Per-pane loading state (Multi Pane style).
    pub pane_loading: HashMap<usize, bool>,

    // === Connection State ===
    /// Current connection status for display.
    pub connection_status: ConnectionStatus,
    /// Previous connection state (to detect transitions).
    was_connected: bool,
}

/// A transient status message that auto-expires.
#[derive(Debug, Clone)]
pub struct TransientMessage {
    /// The message text.
    pub text: String,
    /// When the message was created (for expiration).
    pub created_at: std::time::Instant,
    /// Whether this is an error message (longer display time).
    pub is_error: bool,
}

impl TransientMessage {
    /// Duration before success messages expire.
    const SUCCESS_DURATION: std::time::Duration = std::time::Duration::from_secs(3);
    /// Duration before error messages expire.
    const ERROR_DURATION: std::time::Duration = std::time::Duration::from_secs(8);

    /// Create a new success message.
    pub fn success(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            created_at: std::time::Instant::now(),
            is_error: false,
        }
    }

    /// Create a new error message.
    pub fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            created_at: std::time::Instant::now(),
            is_error: true,
        }
    }

    /// Check if the message has expired.
    pub fn is_expired(&self) -> bool {
        let duration = if self.is_error {
            Self::ERROR_DURATION
        } else {
            Self::SUCCESS_DURATION
        };
        self.created_at.elapsed() > duration
    }
}

impl App {
    /// Create a new application with the given style, user config, and config file name.
    pub fn new(style: TuiStyle, user_config: UserConfig, config_name: String) -> Self {
        Self {
            config_name,
            style,
            state: DaemonState::default(),
            daemon: None,
            logs: LogBuffer::new(),
            focus: Focus::Groups,
            selected_item: 0,
            selected_pane: 0,
            current_page: 0,
            panes_per_page: 0, // 0 = auto (2 narrow, 3 wide), set during first render
            log_scroll: 0,
            log_visible_height: 20, // Default, updated during render
            sidebar_min_width: 0,   // High-water mark, grows but never shrinks
            pane_scroll: HashMap::new(),
            pane_follow: HashMap::new(),
            pane_visible_height: HashMap::new(),
            show_full_timestamp: false,
            input_mode: InputMode::Normal,
            filter_input: String::new(),
            search_input: String::new(),
            animation_tick: 0,
            user_config,
            stop_on_exit: false,
            quit: None,
            transient_message: None,
            show_help: false,
            log_loading: false,
            pane_loading: HashMap::new(),
            connection_status: ConnectionStatus::Initial,
            was_connected: false,
        }
    }

    /// Get scroll offset for a specific pane.
    pub fn get_pane_scroll(&self, pane: usize) -> usize {
        self.pane_scroll.get(&pane).copied().unwrap_or(0)
    }

    /// Set scroll offset for a specific pane.
    pub fn set_pane_scroll(&mut self, pane: usize, offset: usize) {
        self.pane_scroll.insert(pane, offset);
    }

    /// Connect to the daemon.
    pub async fn connect(&mut self, socket_path: &Path) {
        tracing::debug!(socket = %socket_path.display(), "App::connect starting");
        let connection = DaemonConnection::connect(socket_path).await;
        tracing::debug!(
            socket = %connection.socket_path().display(),
            "App::connect initialized daemon connection"
        );
        self.daemon = Some(connection);
    }

    /// Check if connected to the daemon.
    pub fn is_connected(&self) -> bool {
        self.daemon
            .as_ref()
            .map(|d| d.is_connected())
            .unwrap_or(false)
    }

    /// Get the total number of tasks/daemons.
    pub fn task_count(&self) -> usize {
        self.state
            .groups
            .values()
            .map(|g| g.tasks.len() + g.services.len())
            .sum()
    }

    /// Get the number of pages needed for Multi Pane style.
    pub fn page_count(&self) -> usize {
        let count = self.task_count();
        if count <= 6 {
            1
        } else {
            count.div_ceil(6) // Ceiling division
        }
    }

    /// Set a transient status message (auto-expires after a few seconds).
    pub fn set_status(&mut self, message: impl Into<String>) {
        self.transient_message = Some(TransientMessage::success(message));
    }

    /// Set a transient error message (auto-expires after longer delay).
    pub fn set_error(&mut self, message: impl Into<String>) {
        self.transient_message = Some(TransientMessage::error(message));
    }

    /// Get the active transient message (if not expired).
    pub fn active_transient_message(&self) -> Option<&TransientMessage> {
        self.transient_message.as_ref().filter(|m| !m.is_expired())
    }

    /// Clear the transient message.
    pub fn clear_status(&mut self) {
        self.transient_message = None;
    }

    /// Toggle the display style.
    pub fn toggle_style(&mut self) {
        self.style = match self.style {
            TuiStyle::Full => TuiStyle::MultiPane,
            TuiStyle::MultiPane => TuiStyle::Full,
        };
        // Reset focus based on new style
        self.focus = match self.style {
            TuiStyle::Full => Focus::Groups,
            TuiStyle::MultiPane => Focus::Pane(0),
        };
    }

    /// Toggle timestamp display mode (compact vs full).
    pub fn toggle_timestamp(&mut self) {
        self.show_full_timestamp = !self.show_full_timestamp;
    }

    /// Poll for updates from the daemon.
    pub fn poll_daemon(&mut self) {
        // Check for connection state transitions
        let is_connected = self.is_connected();
        if is_connected != self.was_connected {
            if is_connected {
                // Just reconnected
                self.connection_status = ConnectionStatus::Reconnected;
            } else {
                // Just disconnected
                self.connection_status = ConnectionStatus::Disconnected;
            }
            self.was_connected = is_connected;
        }

        if let Some(ref mut daemon) = self.daemon {
            // Receive state updates
            let mut received_state = false;
            while let Some(state) = daemon.try_recv_state() {
                self.state = state;
                received_state = true;
            }

            // If we received state after reconnecting, transition to Loaded
            if received_state
                && (self.connection_status == ConnectionStatus::Reconnected
                    || self.connection_status == ConnectionStatus::Initial)
            {
                self.connection_status = ConnectionStatus::Loaded;
            }

            // Receive log lines
            while let Some(log) = daemon.try_recv_log() {
                self.logs.push(log);
            }

            // Drain page fetch results
            while let Some(result) = daemon.try_recv_page() {
                if !result.lines.is_empty() {
                    self.logs.insert_page(
                        &result.name,
                        result.offset,
                        result.lines,
                        result.total_count,
                    );
                } else {
                    // Total count update only (from regular poll)
                    self.logs.set_total_count(&result.name, result.total_count);
                }
            }
        }

        // Request pages if needed for current scroll position
        self.request_pages_if_needed();
    }

    /// Check if the current scroll position has uncached gaps and request
    /// page fetches for missing ranges.
    fn request_pages_if_needed(&mut self) {
        use crate::logs::PAGE_SIZE;

        match self.style {
            TuiStyle::Full => {
                if self.logs.is_following() {
                    self.log_loading = false;
                    return;
                }

                let total = self.logs.total_count("*");
                let visible = self.log_visible_height;
                let scroll = self.log_scroll.min(total.saturating_sub(visible));

                // Buffer: fetch 1 page before and after visible range
                let start = scroll.saturating_sub(PAGE_SIZE);
                let end = (scroll + visible + PAGE_SIZE).min(total);

                let fetches = self.logs.needs_fetch("*", start, end);
                self.log_loading = !fetches.is_empty();

                for (offset, limit) in fetches {
                    self.logs.mark_pending("*", offset / PAGE_SIZE);
                    if let Some(ref daemon) = self.daemon {
                        tracing::debug!(
                            socket = %daemon.socket_path().display(),
                            request = "GetLogs",
                            name = "*",
                            offset,
                            limit,
                            "scheduling full-view historical log fetch"
                        );
                        let _ = daemon.fetch_page("*", offset, limit);
                    }
                }
            }
            TuiStyle::MultiPane => {
                // Get process names for multi-pane
                let mut processes = Vec::new();
                for group in self.state.groups.values() {
                    for task in &group.tasks {
                        processes.push(task.name.clone());
                    }
                    for service in &group.services {
                        processes.push(service.name.clone());
                    }
                }

                let pane = self.selected_pane;
                let is_following = self.pane_follow.get(&pane).copied().unwrap_or(true);

                if is_following {
                    self.pane_loading.insert(pane, false);
                    return;
                }

                if let Some(process_name) = processes.get(pane) {
                    let total = self.logs.total_count(process_name);
                    let visible = self.pane_visible_height.get(&pane).copied().unwrap_or(20);
                    let scroll = self
                        .get_pane_scroll(pane)
                        .min(total.saturating_sub(visible));

                    let start = scroll.saturating_sub(PAGE_SIZE);
                    let end = (scroll + visible + PAGE_SIZE).min(total);

                    let fetches = self.logs.needs_fetch(process_name, start, end);
                    self.pane_loading.insert(pane, !fetches.is_empty());

                    for (offset, limit) in fetches {
                        self.logs.mark_pending(process_name, offset / PAGE_SIZE);
                        if let Some(ref daemon_conn) = self.daemon {
                            tracing::debug!(
                                socket = %daemon_conn.socket_path().display(),
                                request = "GetLogs",
                                name = %process_name,
                                offset,
                                limit,
                                pane,
                                "scheduling pane historical log fetch"
                            );
                            let _ = daemon_conn.fetch_page(process_name, offset, limit);
                        }
                    }
                }
            }
        }
    }

    /// Send a command to the daemon.
    pub fn send_command(&mut self, cmd: ClientCommand) {
        tracing::debug!(request = ?cmd, "App::send_command invoked");
        if let Some(ref daemon) = self.daemon {
            if let Err(e) = daemon.send_command(cmd) {
                self.set_status(format!("Command failed: {}", e));
            }
        } else {
            self.set_status("Not connected to daemon");
        }
    }

    /// Handle an event.
    pub fn handle_event(&mut self, event: Event) {
        use crossterm::event::KeyCode;

        // Handle help toggle first
        if self.show_help {
            if let Event::Key(key) = &event {
                if matches!(key.code, KeyCode::Char('?') | KeyCode::Esc) {
                    self.show_help = false;
                    return;
                }
            }
            // Ignore other keys when help is showing
            return;
        }

        if events::is_quit(&event, self.input_mode) {
            tracing::debug!(
                stop_on_exit = self.stop_on_exit,
                connected = self.is_connected(),
                "quit event received"
            );
            let action = if self.stop_on_exit {
                QuitAction::StopDaemon
            } else {
                QuitAction::Detach
            };
            self.quit = Some(action);
            tracing::debug!(?action, "TUI marked for exit");
            return;
        }

        // Handle events based on input mode
        match self.input_mode {
            InputMode::Normal => self.handle_normal_mode(event),
            InputMode::Filter => self.handle_filter_mode(event),
            InputMode::Search => self.handle_search_mode(event),
        }
    }

    fn handle_normal_mode(&mut self, event: Event) {
        use crossterm::event::KeyCode;

        if let Event::Key(key) = event {
            // Handle global keys first (style switching, help, modes)
            match key.code {
                // Style switching
                KeyCode::F(1) => {
                    self.style = TuiStyle::Full;
                    let renderer = get_renderer(self.style);
                    renderer.on_activate(self);
                    return;
                }
                KeyCode::F(2) => {
                    self.style = TuiStyle::MultiPane;
                    let renderer = get_renderer(self.style);
                    renderer.on_activate(self);
                    return;
                }

                // Help toggle
                KeyCode::Char('?') => {
                    self.show_help = true;
                    return;
                }

                // Quit and stop the daemon. Matched on the key code alone, since Shift and Caps
                // Lock report different modifiers.
                KeyCode::Char('Q') => {
                    self.quit = Some(QuitAction::StopDaemon);
                    tracing::debug!("TUI marked for exit with daemon stop");
                    return;
                }

                // Input modes (filter/search)
                KeyCode::Char('f') => {
                    self.input_mode = InputMode::Filter;
                    self.filter_input.clear();
                    return;
                }
                KeyCode::Char('/') => {
                    self.input_mode = InputMode::Search;
                    self.search_input.clear();
                    return;
                }

                // Search navigation
                KeyCode::Char('n') => {
                    if let Some(line) = self.logs.next_search_match() {
                        self.log_scroll = line;
                    }
                    return;
                }
                KeyCode::Char('N') => {
                    if let Some(line) = self.logs.prev_search_match() {
                        self.log_scroll = line;
                    }
                    return;
                }

                // Clear filter/search
                KeyCode::Esc => {
                    self.logs.clear_filter();
                    self.logs.clear_search();
                    self.clear_status();
                    return;
                }

                _ => {}
            }

            // Delegate to style-specific handler
            let renderer = get_renderer(self.style);
            let result = renderer.handle_key(self, key);

            // Handle the result
            match result {
                KeyResult::Handled => {}
                KeyResult::NotHandled => {}
                KeyResult::Restart(selected) => {
                    if selected.is_group {
                        self.send_command(ClientCommand::RestartGroup(selected.group.clone()));
                        self.set_status(format!("Restarting group {}", selected.group));
                    } else {
                        self.send_command(ClientCommand::RestartProcess {
                            group: selected.group.clone(),
                            process: selected.process.clone(),
                        });
                        self.set_status(format!("Restarting {}", selected.process));
                    }
                }
                KeyResult::RestartAll => {
                    self.send_command(ClientCommand::RestartAll);
                    self.set_status("Restarting all groups");
                }
                KeyResult::Command(cmd) => {
                    self.send_command(cmd);
                }
                KeyResult::SetStatus(msg) => {
                    self.set_status(msg);
                }
                KeyResult::SetError(msg) => {
                    self.set_error(msg);
                }
            }
        }
    }

    fn handle_filter_mode(&mut self, event: Event) {
        use crossterm::event::KeyCode;

        if let Event::Key(key) = event {
            match key.code {
                KeyCode::Enter => {
                    if let Err(e) = self.logs.set_filter(&self.filter_input) {
                        self.set_status(format!("Invalid filter: {}", e));
                    }
                    self.input_mode = InputMode::Normal;
                }
                KeyCode::Esc => {
                    self.filter_input.clear();
                    self.input_mode = InputMode::Normal;
                }
                KeyCode::Backspace => {
                    self.filter_input.pop();
                }
                KeyCode::Char(c) => {
                    self.filter_input.push(c);
                }
                _ => {}
            }
        }
    }

    fn handle_search_mode(&mut self, event: Event) {
        use crossterm::event::KeyCode;

        if let Event::Key(key) = event {
            match key.code {
                KeyCode::Enter => {
                    if let Err(e) = self.logs.start_search(&self.search_input) {
                        self.set_status(format!("Invalid search: {}", e));
                    } else if let Some(line) = self.logs.next_search_match() {
                        self.log_scroll = line;
                    }
                    self.input_mode = InputMode::Normal;
                }
                KeyCode::Esc => {
                    self.search_input.clear();
                    self.input_mode = InputMode::Normal;
                }
                KeyCode::Backspace => {
                    self.search_input.pop();
                }
                KeyCode::Char(c) => {
                    self.search_input.push(c);
                }
                _ => {}
            }
        }
    }

    /// Increment animation tick.
    pub fn tick_animation(&mut self) {
        if !self.user_config.disable_animations {
            self.animation_tick = self.animation_tick.wrapping_add(1);
        }
    }

    /// Check if currently in a blinking "on" phase.
    pub fn blink_on(&self) -> bool {
        if self.user_config.disable_animations {
            true // Always show when animations disabled
        } else {
            // Blink every ~500ms (5 ticks at 100ms rate)
            (self.animation_tick / 5) % 2 == 0
        }
    }

    /// Run the TUI event loop until the user quits, and return what to do with the daemon.
    ///
    /// The daemon is never stopped from inside the TUI. A request queued on the way out would
    /// race the process exit, and its failure could not be reported once the terminal is gone.
    pub fn run(&mut self) -> Result<QuitAction, TuiError> {
        tracing::debug!("setting up terminal for TUI");
        let mut terminal = setup_terminal()?;

        tracing::debug!("entering TUI event loop");
        let result = self.event_loop(&mut terminal);

        tracing::debug!("restoring terminal after TUI event loop");
        restore_terminal(&mut terminal)?;
        tracing::debug!("terminal restored after TUI exit");
        result
    }

    fn event_loop(
        &mut self,
        terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    ) -> Result<QuitAction, TuiError> {
        let tick_rate = Duration::from_millis(100);

        loop {
            if let Some(action) = self.quit {
                tracing::debug!(connected = self.is_connected(), "TUI event loop finished");
                return Ok(action);
            }

            // Poll daemon for updates
            self.poll_daemon();

            // Tick animation
            self.tick_animation();

            // Draw UI
            terminal.draw(|frame| crate::ui::draw(frame, self))?;

            // Handle events
            if let Some(event) = events::poll(tick_rate)? {
                self.handle_event(event);
            }
        }
    }
}

impl Default for App {
    fn default() -> Self {
        Self::new(
            TuiStyle::Full,
            UserConfig::default(),
            "zaz.toml".to_string(),
        )
    }
}

fn setup_terminal() -> Result<Terminal<CrosstermBackend<Stdout>>, TuiError> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let terminal = Terminal::new(backend)?;
    Ok(terminal)
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> Result<(), TuiError> {
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_new_app() {
        let app = App::new(
            TuiStyle::Full,
            UserConfig::default(),
            "test.toml".to_string(),
        );
        assert_eq!(app.style, TuiStyle::Full);
        assert_eq!(app.quit, None);
        assert!(!app.stop_on_exit);
        assert_eq!(app.input_mode, InputMode::Normal);
    }

    #[test]
    fn test_style_toggle() {
        let mut app = App::default();
        assert_eq!(app.style, TuiStyle::Full);

        app.toggle_style();
        assert_eq!(app.style, TuiStyle::MultiPane);
        assert!(matches!(app.focus, Focus::Pane(0)));

        app.toggle_style();
        assert_eq!(app.style, TuiStyle::Full);
        assert_eq!(app.focus, Focus::Groups);
    }

    #[test]
    fn test_input_modes() {
        let mut app = App::default();

        app.input_mode = InputMode::Filter;
        assert_eq!(app.input_mode, InputMode::Filter);

        app.input_mode = InputMode::Search;
        assert_eq!(app.input_mode, InputMode::Search);
    }

    #[test]
    fn test_transient_message() {
        let mut app = App::default();
        assert!(app.transient_message.is_none());

        app.set_status("Test message");
        assert!(app.transient_message.is_some());
        assert_eq!(app.transient_message.as_ref().unwrap().text, "Test message");
        assert!(!app.transient_message.as_ref().unwrap().is_error);

        app.set_error("Error message");
        assert!(app.transient_message.as_ref().unwrap().is_error);

        app.clear_status();
        assert!(app.transient_message.is_none());
    }

    #[test]
    fn test_blink() {
        let mut app = App::default();
        app.user_config.disable_animations = false;

        // Should blink
        app.animation_tick = 0;
        assert!(app.blink_on());

        app.animation_tick = 5;
        assert!(!app.blink_on());

        // Disable animations
        app.user_config.disable_animations = true;
        assert!(app.blink_on()); // Always on
    }

    #[test]
    fn test_page_count() {
        let app = App::default();
        assert_eq!(app.task_count(), 0);
        assert_eq!(app.page_count(), 1);
    }

    #[test]
    fn test_tui_style_from_preference() {
        assert_eq!(TuiStyle::from(TuiStylePreference::Full), TuiStyle::Full);
        assert_eq!(
            TuiStyle::from(TuiStylePreference::MultiPane),
            TuiStyle::MultiPane
        );
    }

    /// Quitting decides what happens to the daemon, but never contacts it from inside the
    /// TUI. A key and flag mapped to the wrong action would stop a daemon the user meant to
    /// keep, or keep one they meant to stop.
    #[test]
    fn test_quit_action_follows_stop_on_exit() {
        let quit_keys = [
            crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Char('q')),
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('c'),
                crossterm::event::KeyModifiers::CONTROL,
            ),
        ];

        for key in quit_keys {
            for (stop_on_exit, expected) in
                [(false, QuitAction::Detach), (true, QuitAction::StopDaemon)]
            {
                let mut app = App::default();
                app.stop_on_exit = stop_on_exit;

                app.handle_event(Event::Key(key));

                assert_eq!(
                    app.quit,
                    Some(expected),
                    "{key:?}, stop_on_exit={stop_on_exit}"
                );
                assert!(app.transient_message.is_none());
            }
        }
    }

    /// `Q` quits and stops the daemon whatever `--stop-on-exit` says. Terminals report it with
    /// or without the Shift modifier, depending on whether Shift or Caps Lock produced it.
    #[test]
    fn test_shift_q_quits_and_stops_the_daemon() {
        for modifiers in [
            crossterm::event::KeyModifiers::SHIFT,
            crossterm::event::KeyModifiers::NONE,
        ] {
            for stop_on_exit in [false, true] {
                let mut app = App::default();
                app.stop_on_exit = stop_on_exit;

                app.handle_event(Event::Key(crossterm::event::KeyEvent::new(
                    crossterm::event::KeyCode::Char('Q'),
                    modifiers,
                )));

                assert_eq!(
                    app.quit,
                    Some(QuitAction::StopDaemon),
                    "{modifiers:?}, stop_on_exit={stop_on_exit}"
                );
            }
        }
    }

    /// A capital Q typed into a regex must never stop the daemon.
    #[test]
    fn test_shift_q_is_typed_into_filter_and_search_input() {
        for mode in [InputMode::Filter, InputMode::Search] {
            let mut app = App::default();
            app.input_mode = mode;

            app.handle_event(Event::Key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('Q'),
                crossterm::event::KeyModifiers::SHIFT,
            )));

            assert_eq!(app.quit, None, "Q quit the TUI in {mode:?} mode");
            let typed = match mode {
                InputMode::Filter => &app.filter_input,
                _ => &app.search_input,
            };
            assert_eq!(typed, "Q", "Q was not typed in {mode:?} mode");
        }
    }

    /// A filter or search regex can contain `q`. Treating it as quit makes the TUI exit
    /// mid-typing, and drops the regex.
    #[test]
    fn test_q_is_typed_into_filter_and_search_input() {
        for mode in [InputMode::Filter, InputMode::Search] {
            let mut app = App::default();
            app.input_mode = mode;

            app.handle_event(Event::Key(crossterm::event::KeyEvent::from(
                crossterm::event::KeyCode::Char('q'),
            )));

            assert_eq!(app.quit, None, "q quit the TUI in {mode:?} mode");
            let typed = match mode {
                InputMode::Filter => &app.filter_input,
                _ => &app.search_input,
            };
            assert_eq!(typed, "q", "q was not typed in {mode:?} mode");
        }
    }
}
