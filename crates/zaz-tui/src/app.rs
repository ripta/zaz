//! Application state and logic.

use crate::colors::LogColors;
use crate::daemon::{ClientCommand, DaemonConnection, LogEvent, PageKey, ReadMode};
use crate::help::HelpScroll;
use crate::logs::LogBuffer;
use crate::search::{Direction, SearchJump};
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
use std::time::{Duration, Instant};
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
    /// zaz will not connect. [`App::refusal`] says why.
    Refused,
}

/// Main application state.
pub struct App {
    // === Core ===
    /// Config file name (e.g., "zaz.toml").
    pub config_name: String,
    /// The commands that messages suggest.
    pub commands: SuggestedCommands,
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
    /// Number of the first visible line of the all-process view, when it is not following.
    /// Lines are found by number, so the anchor stays on its line while others arrive or go.
    pub log_anchor: u64,
    /// Visible height of log pane (updated during render) for Full style.
    pub log_visible_height: usize,
    /// Sidebar width high-water mark (only grows, never shrinks) for Full style.
    pub sidebar_min_width: u16,
    /// Per-pane number of the first visible line, when the pane is not following (Multi Pane
    /// style).
    pub pane_anchor: HashMap<usize, u64>,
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
    /// Where the jumps between search matches stand.
    pub(crate) search_jump: SearchJump,

    // === Animation ===
    /// Animation tick counter (0-255, wraps).
    pub animation_tick: u8,
    /// User configuration.
    pub user_config: UserConfig,
    pub(crate) log_colors: LogColors,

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
    /// How far the help overlay is scrolled.
    pub(crate) help_scroll: HelpScroll,

    // === Lazy Loading ===
    /// Whether any page fetch is in-flight (Full style).
    pub log_loading: bool,
    /// Per-pane loading state (Multi Pane style).
    pub pane_loading: HashMap<usize, bool>,
    /// How many times the daemon's numbering started over. A page read carries it, so the
    /// daemon task can drop a page asked about numbers from before a reset.
    log_epoch: u64,
    /// Why the last follow read failed. It shows in the log views until a read succeeds.
    pub follow_error: Option<String>,
    /// How many lines the daemon has dropped since its log store started, because SQLite
    /// refused them. It shows in the status bar while it is not zero.
    pub log_dropped: u64,

    // === Connection State ===
    /// Current connection status for display.
    pub connection_status: ConnectionStatus,
    /// Why zaz will not connect, while it will not.
    pub refusal: Option<String>,
    /// Whether any connection succeeded since launch.
    has_connected: bool,
    /// Previous connection state (to detect transitions).
    was_connected: bool,
}

/// What the TUI says when it latches legacy mode against a daemon older than itself.
///
/// It follows the MCP server's too-old-daemon text. The status line cuts it short, so it leads
/// with the risk and the fix, then points to `docs/tui.md`, which holds the same text.
///
/// `restart` is [`SuggestedCommands::restart`].
fn legacy_notice(restart: &str) -> String {
    format!("The log view can miss log lines, because the running daemon is older than this zaz. To replace it, run {restart}. That stops the running services. See \"Reduced mode against an older daemon\" in docs/tui.md. The reduced mode can miss a line with the same timestamp as the newest one shown, a line that reaches the store after a later-stamped one, and a burst of more than 500 lines between two polls. A SQLite write failure leaves the view still, with no error. A cleared view shows no new lines once retention holds the count flat.")
}

/// The status bar's lasting mark of legacy mode. The notice expires, and this does not.
pub const LEGACY_MARKER: &str = "reduced log mode: older daemon";

/// Commands for the user to type, in backticks, that reach the daemon the TUI is attached to.
#[derive(Debug, Clone)]
pub struct SuggestedCommands {
    /// Reloads the daemon's config.
    pub reload: String,

    /// Replaces the daemon with one of this version.
    pub restart: String,
}

impl Default for SuggestedCommands {
    /// The commands for a TUI that was given no flags.
    fn default() -> Self {
        Self {
            reload: "`zaz reload`".to_string(),
            restart: "`zaz restart`".to_string(),
        }
    }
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
    pub fn new(
        style: TuiStyle,
        user_config: UserConfig,
        config_name: String,
        commands: SuggestedCommands,
    ) -> Self {
        Self {
            config_name,
            commands,
            style,
            state: DaemonState::default(),
            daemon: None,
            logs: LogBuffer::new().with_log_colors(&user_config.log_colors),
            focus: Focus::Groups,
            selected_item: 0,
            selected_pane: 0,
            current_page: 0,
            panes_per_page: 0, // 0 = auto (2 narrow, 3 wide), set during first render
            log_anchor: 0,
            log_visible_height: 20, // Default, updated during render
            sidebar_min_width: 0,   // High-water mark, grows but never shrinks
            pane_anchor: HashMap::new(),
            pane_follow: HashMap::new(),
            pane_visible_height: HashMap::new(),
            show_full_timestamp: false,
            input_mode: InputMode::Normal,
            filter_input: String::new(),
            search_input: String::new(),
            search_jump: SearchJump::default(),
            animation_tick: 0,
            log_colors: LogColors::new(&user_config.log_colors),
            user_config,
            stop_on_exit: false,
            quit: None,
            transient_message: None,
            show_help: false,
            help_scroll: HelpScroll::default(),
            log_loading: false,
            pane_loading: HashMap::new(),
            log_epoch: 0,
            follow_error: None,
            log_dropped: 0,
            connection_status: ConnectionStatus::Initial,
            refusal: None,
            has_connected: false,
            was_connected: false,
        }
    }

    /// The anchor of the all-process view: `None` while it follows.
    pub fn full_anchor(&self) -> Option<u64> {
        if self.logs.is_following() {
            None
        } else {
            Some(self.log_anchor)
        }
    }

    /// Whether a pane follows its process's newest lines.
    pub fn is_pane_following(&self, pane: usize) -> bool {
        self.pane_follow.get(&pane).copied().unwrap_or(true)
    }

    /// The anchor of a pane's view: `None` while it follows.
    pub fn pane_view_anchor(&self, pane: usize) -> Option<u64> {
        if self.is_pane_following(pane) {
            None
        } else {
            Some(self.pane_anchor.get(&pane).copied().unwrap_or(0))
        }
    }

    /// The visible height of a pane, before its first draw a default.
    pub fn pane_height(&self, pane: usize) -> usize {
        self.pane_visible_height.get(&pane).copied().unwrap_or(20)
    }

    /// Move the all-process view by `delta` lines, down for a positive one. A manual scroll
    /// leaves follow mode.
    pub fn scroll_logs(&mut self, delta: isize) {
        let anchor = self
            .logs
            .log_step("*", self.full_anchor(), delta, self.log_visible_height);
        self.logs.disable_follow();
        self.log_anchor = anchor;
    }

    /// Jump to the oldest line of the all-process view.
    pub fn scroll_logs_to_top(&mut self) {
        self.log_anchor = 0;
        self.logs.disable_follow();
    }

    /// Jump to the newest line of the all-process view, and follow.
    pub fn scroll_logs_to_bottom(&mut self) {
        self.log_anchor = self.logs.log_bottom("*", self.log_visible_height);
        self.logs.enable_follow();
    }

    /// Turn follow mode of the all-process view on or off. Turning it off keeps the view where
    /// it is.
    pub fn toggle_logs_follow(&mut self) {
        if self.logs.is_following() {
            self.log_anchor = self.logs.log_bottom("*", self.log_visible_height);
            self.logs.disable_follow();
        } else {
            self.logs.enable_follow();
        }
    }

    /// Move a pane's view by `delta` lines, down for a positive one. A pane leaves follow mode
    /// unless the move ends at the newest window and `keep_follow_at_bottom` holds.
    pub fn scroll_pane(
        &mut self,
        pane: usize,
        name: &str,
        delta: isize,
        keep_follow_at_bottom: bool,
    ) {
        let visible = self.pane_height(pane);
        let anchor = self
            .logs
            .log_step(name, self.pane_view_anchor(pane), delta, visible);
        let bottom = self.logs.log_bottom(name, visible);
        if !keep_follow_at_bottom || anchor < bottom {
            self.pane_follow.insert(pane, false);
        }
        self.pane_anchor.insert(pane, anchor);
    }

    /// Jump to a pane's oldest line.
    pub fn scroll_pane_to_top(&mut self, pane: usize) {
        self.pane_anchor.insert(pane, 0);
        self.pane_follow.insert(pane, false);
    }

    /// Jump to a pane's newest line, and follow.
    pub fn scroll_pane_to_bottom(&mut self, pane: usize, name: &str) {
        let bottom = self.logs.log_bottom(name, self.pane_height(pane));
        self.pane_anchor.insert(pane, bottom);
        self.pane_follow.insert(pane, true);
    }

    /// Turn follow mode of a pane on or off. Turning it off keeps the view where it is.
    pub fn toggle_pane_follow(&mut self, pane: usize, name: &str) {
        if self.is_pane_following(pane) {
            let bottom = self.logs.log_bottom(name, self.pane_height(pane));
            self.pane_anchor.insert(pane, bottom);
            self.pane_follow.insert(pane, false);
        } else {
            self.pane_follow.insert(pane, true);
        }
    }

    /// What the status bar says about lines the daemon dropped, while there are any. A reader
    /// that sees no gap and no error would otherwise trust it missed nothing.
    pub fn dropped_notice(&self) -> Option<String> {
        match self.log_dropped {
            0 => None,
            1 => Some("1 log line dropped".to_string()),
            n => Some(format!("{n} log lines dropped")),
        }
    }

    /// What the status bar says while the log views read in legacy mode. A follow that sees no
    /// gap and no error would otherwise look trustworthy once the notice expires.
    pub fn reduced_mode_notice(&self) -> Option<&'static str> {
        (self.logs.mode() == ReadMode::Legacy).then_some(LEGACY_MARKER)
    }

    /// The error a log view shows: a page read that failed for it, or else the failed follow
    /// read.
    pub fn log_view_error(&self, name: &str) -> Option<String> {
        self.logs
            .page_error(name)
            .map(str::to_string)
            .or_else(|| self.follow_error.clone())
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
        self.has_connected |= is_connected;

        let refusal = self.daemon.as_ref().and_then(DaemonConnection::refusal);
        self.apply_refusal(refusal);

        let mut events = Vec::new();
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

            // Receive log events, in the order the connection produced them
            while let Some(event) = daemon.try_recv_log_event() {
                events.push(event);
            }
        }

        for event in events {
            self.apply_log_event(event, Instant::now());
        }

        self.continue_jump();

        // Request pages if needed for current scroll position
        self.request_pages_if_needed(Instant::now());
    }

    /// Show why the connection is refused, or leave the refused state once it no longer is.
    fn apply_refusal(&mut self, refusal: Option<String>) {
        if refusal.is_some() {
            self.connection_status = ConnectionStatus::Refused;
        } else if self.connection_status == ConnectionStatus::Refused {
            self.connection_status = if self.has_connected {
                ConnectionStatus::Disconnected
            } else {
                ConnectionStatus::Initial
            };
        }

        self.refusal = refusal;
    }

    /// Apply one event from the daemon connection.
    fn apply_log_event(&mut self, event: LogEvent, now: Instant) {
        match event {
            LogEvent::Follow {
                lines,
                skipped,
                dropped,
            } => {
                self.follow_error = None;
                self.log_dropped = dropped;
                self.logs.apply_follow(lines, skipped);
            }
            LogEvent::NoStore => {
                self.follow_error = None;
            }
            LogEvent::Reset => self.reset_log_views(),
            LogEvent::ReadMode { mode, reset } => {
                if reset {
                    self.reset_log_views();
                }
                self.logs.set_mode(mode);
                if mode == ReadMode::Legacy {
                    self.set_error(legacy_notice(&self.commands.restart));
                }
            }
            LogEvent::LegacyFollow { lines, total_count } => {
                self.follow_error = None;
                for line in lines {
                    self.logs.push(line);
                }
                self.logs.set_total_count("*", total_count);
            }
            LogEvent::OffsetPage {
                name,
                offset,
                lines,
                total_count,
            } => {
                self.logs.insert_page(&name, offset, lines, total_count);
            }
            LogEvent::OffsetPageError {
                name,
                offset,
                message,
            } => {
                self.fail_search_offsets(&name, &message);
                self.logs.fail_offset_page(&name, offset, message, now);
            }
            LogEvent::FollowError(message) => {
                self.follow_error = Some(message);
            }
            LogEvent::Page {
                key,
                lines,
                rows_before,
            } => {
                if let Some(lines) = self.take_search_page(&key, lines) {
                    self.logs.apply_page(&key, lines, rows_before);
                }
            }
            LogEvent::PageError { key, message } => {
                if !self.fail_search_page(&key, &message) {
                    self.logs.fail_page(&key, message, now);
                }
            }
        }
    }

    /// Drop everything read of the daemon's logs. The daemon's numbering started over, or the
    /// connection reads in another mode, so the lines, the pages, the scroll anchors, and the
    /// clear cutoffs match nothing.
    fn reset_log_views(&mut self) {
        self.logs.clear_all();
        self.reset_jump();
        self.log_epoch += 1;
        self.log_anchor = 0;
        self.pane_anchor.clear();
        self.log_loading = false;
        self.pane_loading.clear();
        self.follow_error = None;
        self.log_dropped = 0;
    }

    /// Request the pages the visible log views need: the lines beyond the ends of a scrolled
    /// view, a range a skip left out, and the count a view needs after follow ends.
    ///
    /// A view asks again for a failed page once it moves, or after a wait.
    fn request_pages_if_needed(&mut self, now: Instant) {
        match self.style {
            TuiStyle::Full => {
                self.log_loading =
                    self.read_pages_for("*", self.full_anchor(), self.log_visible_height, now);
            }
            TuiStyle::MultiPane => {
                let processes = self.pane_names();
                let per_page = self.panes_per_page;
                let first = self.current_page * per_page;
                let last = (first + per_page).min(processes.len());
                for (pane, name) in processes.iter().enumerate().take(last).skip(first) {
                    let loading = self.read_pages_for(
                        name,
                        self.pane_view_anchor(pane),
                        self.pane_height(pane),
                        now,
                    );
                    self.pane_loading.insert(pane, loading);
                }
            }
        }
    }

    /// The process each pane shows, in pane order.
    pub(crate) fn pane_names(&self) -> Vec<String> {
        self.state
            .groups
            .values()
            .flat_map(|group| {
                let tasks = group.tasks.iter().map(|task| task.name.clone());
                let services = group.services.iter().map(|service| service.name.clone());

                tasks.chain(services)
            })
            .collect()
    }

    /// Plan and send the page reads of one view, by number or by offset as the mode says. Returns
    /// whether one is in flight for the view.
    fn read_pages_for(
        &mut self,
        name: &str,
        anchor: Option<u64>,
        visible: usize,
        now: Instant,
    ) -> bool {
        match self.logs.mode() {
            ReadMode::Numbered => {
                let keys = self.logs.plan_page_fetches(name, anchor, visible, now);
                self.send_page_reads(keys);
            }
            ReadMode::Legacy => {
                let reads = self.logs.plan_offset_fetches(name, anchor, visible, now);
                self.send_offset_page_reads(name, reads);
            }
        }
        self.logs.has_pending_pages(name)
    }

    fn send_offset_page_reads(&mut self, name: &str, reads: Vec<(usize, usize)>) {
        for (offset, limit) in reads {
            self.send_offset_page_read(name, offset, limit);
        }
    }

    /// Send a page read by offset that is marked as pending. Returns whether it was sent.
    pub(crate) fn send_offset_page_read(
        &mut self,
        name: &str,
        offset: usize,
        limit: usize,
    ) -> bool {
        let sent = match self.daemon {
            Some(ref daemon) => {
                tracing::debug!(
                    socket = %daemon.socket_path().display(),
                    request = "GetLogs",
                    name,
                    offset,
                    limit,
                    "scheduling log page read by offset"
                );
                daemon
                    .fetch_offset_page(name, offset, limit, self.log_epoch)
                    .is_ok()
            }
            None => false,
        };
        if !sent {
            self.logs.unsent_offset_page(name, offset);
        }

        sent
    }

    fn send_page_reads(&mut self, keys: Vec<PageKey>) {
        for key in keys {
            if !self.send_page_read(key.clone()) {
                self.logs.unsent_page(&key);
            }
        }
    }

    /// Send a page read by number. Returns whether it was sent.
    pub(crate) fn send_page_read(&self, key: PageKey) -> bool {
        let Some(daemon) = &self.daemon else {
            return false;
        };

        tracing::debug!(
            socket = %daemon.socket_path().display(),
            request = "GetLogsByNumber",
            name = %key.name,
            after = key.after,
            before = key.before,
            limit = key.limit,
            "scheduling log page read"
        );

        daemon.fetch_page(key, self.log_epoch).is_ok()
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
                } else {
                    self.help_scroll.handle_key(key);
                }
            }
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
                    self.help_scroll = HelpScroll::default();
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
                    self.jump_to_match(Direction::Down);
                    return;
                }
                KeyCode::Char('N') => {
                    self.jump_to_match(Direction::Up);
                    return;
                }

                // Clear filter/search
                KeyCode::Esc => {
                    self.logs.clear_filter();
                    self.end_search();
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
                    self.stop_jump();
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
                    let pattern = self.search_input.clone();
                    if let Err(e) = self.begin_search(&pattern) {
                        self.set_status(format!("Invalid search: {}", e));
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
            (self.animation_tick / 5).is_multiple_of(2)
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
            SuggestedCommands::default(),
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
            SuggestedCommands::default(),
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
        let mut app = App {
            input_mode: InputMode::Filter,
            ..Default::default()
        };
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
                let mut app = App {
                    stop_on_exit,
                    ..Default::default()
                };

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
                let mut app = App {
                    stop_on_exit,
                    ..Default::default()
                };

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
            let mut app = App {
                input_mode: mode,
                ..Default::default()
            };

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
            let mut app = App {
                input_mode: mode,
                ..Default::default()
            };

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

    // === Reading logs by number ===

    use crate::daemon::{LogLine, LogSource, NumberedLogLine};
    use ratatui::backend::TestBackend;

    fn lines(process: &str, numbers: std::ops::RangeInclusive<u64>) -> Vec<NumberedLogLine> {
        numbers
            .map(|number| NumberedLogLine {
                number,
                line: LogLine {
                    // Every line shares one millisecond.
                    timestamp: 1_000,
                    process: process.to_string(),
                    group: None,
                    content: format!("{process} line {number}"),
                    source: LogSource::Process,
                    continued: false,
                },
            })
            .collect()
    }

    fn follow(
        app: &mut App,
        process: &str,
        numbers: std::ops::RangeInclusive<u64>,
        skipped: usize,
    ) {
        app.apply_log_event(
            LogEvent::Follow {
                lines: lines(process, numbers),
                skipped,
                dropped: 0,
            },
            Instant::now(),
        );
    }

    fn render(app: &mut App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        terminal.draw(|frame| crate::ui::draw(frame, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let width = buffer.area.width as usize;
        buffer
            .content()
            .chunks(width)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn key(code: crossterm::event::KeyCode) -> Event {
        Event::Key(crossterm::event::KeyEvent::from(code))
    }

    #[test]
    fn lines_that_arrive_with_one_timestamp_all_show() {
        let mut app = App::default();

        follow(&mut app, "web", 1..=3, 0);
        follow(&mut app, "web", 4..=6, 0);

        let screen = render(&mut app);
        for number in 1..=6 {
            assert!(screen.contains(&format!("web line {number}")), "{screen}");
        }
    }

    #[test]
    fn a_failed_follow_read_keeps_the_lines_and_shows_an_error_until_a_read_succeeds() {
        let mut app = App::default();
        follow(&mut app, "web", 1..=3, 0);

        app.apply_log_event(
            LogEvent::FollowError("log read failed: database is locked".to_string()),
            Instant::now(),
        );
        let screen = render(&mut app);
        assert!(screen.contains("web line 3"), "{screen}");
        assert!(screen.contains("database is locked"), "{screen}");

        // The error does not time out like a status message.
        app.transient_message = None;
        assert!(render(&mut app).contains("database is locked"));

        follow(&mut app, "web", 4..=4, 0);
        let screen = render(&mut app);
        assert!(!screen.contains("database is locked"), "{screen}");
        assert!(screen.contains("web line 4"), "{screen}");
    }

    #[test]
    fn a_reply_with_no_store_clears_a_follow_error_and_nothing_else() {
        let mut app = App::default();
        follow(&mut app, "web", 1..=3, 0);
        app.apply_log_event(
            LogEvent::FollowError("log read failed".to_string()),
            Instant::now(),
        );

        app.apply_log_event(LogEvent::NoStore, Instant::now());

        assert!(app.follow_error.is_none());
        assert_eq!(app.logs.last_number(), 3);
    }

    #[test]
    fn a_failed_page_read_shows_an_error_in_the_scrolled_view() {
        let mut app = App::default();
        follow(&mut app, "web", 901..=1000, 900);
        app.log_visible_height = 10;
        app.scroll_logs(-5);
        assert!(app.full_anchor().is_some());

        let keys = app.logs.plan_page_fetches(
            "*",
            app.full_anchor(),
            app.log_visible_height,
            Instant::now(),
        );
        assert!(!keys.is_empty());
        for key in keys {
            app.apply_log_event(
                LogEvent::PageError {
                    key,
                    message: "log read failed: busy".to_string(),
                },
                Instant::now(),
            );
        }

        let screen = render(&mut app);
        assert!(screen.contains("log read failed: busy"), "{screen}");
        assert!(app.logs.page_error("*").is_some());
    }

    #[test]
    fn a_reset_drops_the_tail_the_anchors_and_the_cutoffs() {
        let mut app = App::default();
        follow(&mut app, "web", 1..=50, 0);
        app.logs.clear_log_view("*");
        app.logs.clear_log_view("web");
        app.log_anchor = 7;
        app.pane_anchor.insert(0, 9);
        app.follow_error = Some("log read failed".to_string());

        app.apply_log_event(LogEvent::Reset, Instant::now());

        assert_eq!(app.log_anchor, 0);
        assert!(app.pane_anchor.is_empty());
        assert_eq!(app.logs.last_number(), 0);
        assert_eq!(app.logs.log_total("*"), 0);
        assert!(app.follow_error.is_none());

        // The new store's lines show whole, with no cutoff left over from the old numbering.
        follow(&mut app, "web", 1..=5, 0);
        assert_eq!(app.logs.log_total("*"), 5);
        assert_eq!(app.logs.log_view("web", None, 10).entries.len(), 5);
    }

    #[test]
    fn scrolling_leaves_follow_and_moves_by_line_numbers() {
        use crossterm::event::KeyCode;

        let mut app = App {
            focus: Focus::Logs,
            log_visible_height: 10,
            ..Default::default()
        };
        follow(&mut app, "web", 1..=100, 0);
        assert!(app.logs.is_following());

        app.handle_event(key(KeyCode::Char('k')));
        assert!(!app.logs.is_following());
        assert_eq!(app.log_anchor, 90);

        app.handle_event(key(KeyCode::PageUp));
        assert_eq!(app.log_anchor, 80);

        // New lines arrive. The view stays on its line.
        follow(&mut app, "web", 101..=150, 0);
        assert_eq!(app.log_anchor, 80);
        let view = app.logs.log_view("*", app.full_anchor(), 10);
        assert!(view.entries[0]
            .as_ref()
            .unwrap()
            .log
            .content
            .ends_with("line 80"));

        app.handle_event(key(KeyCode::Char('g')));
        assert_eq!(app.log_anchor, 0);

        // `G` follows again, at the newest line.
        app.handle_event(key(KeyCode::Char('G')));
        assert!(app.logs.is_following());
        assert!(render(&mut app).contains("web line 150"));
    }

    #[test]
    fn the_position_title_reads_as_a_range_inside_the_total() {
        let mut app = App::default();
        follow(&mut app, "web", 901..=1000, 900);

        let screen = render(&mut app);

        assert!(screen.contains("-1000/1000"), "{screen}");
    }

    #[test]
    fn clearing_the_view_hides_the_lines_and_shows_new_ones() {
        use crossterm::event::KeyCode;

        let mut app = App {
            focus: Focus::Logs,
            ..Default::default()
        };
        follow(&mut app, "web", 1..=5, 0);

        app.handle_event(key(KeyCode::Char('c')));
        assert!(!render(&mut app).contains("web line 5"));

        follow(&mut app, "web", 6..=6, 0);
        let screen = render(&mut app);
        assert!(screen.contains("web line 6"), "{screen}");
        assert!(!screen.contains("web line 5"), "{screen}");
    }

    #[test]
    fn a_pane_scrolls_and_follows_by_line_numbers() {
        let mut app = App {
            style: TuiStyle::MultiPane,
            ..Default::default()
        };
        follow(&mut app, "web", 1..=100, 0);
        app.pane_visible_height.insert(0, 10);
        assert!(app.is_pane_following(0));

        // One line up leaves follow. Down again at the newest window does not.
        app.scroll_pane(0, "web", -1, true);
        assert!(!app.is_pane_following(0));
        assert_eq!(app.pane_view_anchor(0), Some(90));

        app.scroll_pane_to_bottom(0, "web");
        assert!(app.is_pane_following(0));
        app.scroll_pane(0, "web", 1, true);
        assert!(app.is_pane_following(0));

        app.toggle_pane_follow(0, "web");
        assert_eq!(app.pane_view_anchor(0), Some(91));
    }

    #[test]
    fn a_page_the_daemon_connection_cannot_send_is_not_left_pending() {
        let mut app = App::default();
        follow(&mut app, "web", 901..=1000, 900);
        app.log_visible_height = 10;
        app.scroll_logs(-5);

        // No daemon is connected, so nothing is sent. The read must stay wanted.
        app.request_pages_if_needed(Instant::now());

        assert!(!app.logs.has_pending_pages("*"));
        let again = app.logs.plan_page_fetches(
            "*",
            app.full_anchor(),
            app.log_visible_height,
            Instant::now(),
        );
        assert!(!again.is_empty());
    }

    fn follow_dropping(app: &mut App, numbers: std::ops::RangeInclusive<u64>, dropped: u64) {
        app.apply_log_event(
            LogEvent::Follow {
                lines: lines("web", numbers),
                skipped: 0,
                dropped,
            },
            Instant::now(),
        );
    }

    #[test]
    fn dropped_lines_show_in_both_styles_while_there_are_any_and_reset_with_the_token() {
        for style in [TuiStyle::Full, TuiStyle::MultiPane] {
            let mut app = App {
                style,
                ..Default::default()
            };
            follow_dropping(&mut app, 1..=3, 0);
            assert!(!render(&mut app).contains("dropped"), "{style:?}");

            follow_dropping(&mut app, 4..=5, 7);
            let screen = render(&mut app);
            assert!(
                screen.contains("7 log lines dropped"),
                "{style:?}\n{screen}"
            );

            // The count is the daemon's running total, and a later reply replaces it.
            follow_dropping(&mut app, 6..=6, 1);
            assert!(render(&mut app).contains("1 log line dropped"), "{style:?}");

            // A new store starts its own count.
            follow_dropping(&mut app, 7..=7, 9);
            app.apply_log_event(LogEvent::Reset, Instant::now());
            assert_eq!(app.dropped_notice(), None);
            assert!(!render(&mut app).contains("dropped"), "{style:?}");
        }
    }

    /// The end of the reason says what to do, so none of it may be cut off.
    #[test]
    fn a_refusal_shows_whole_in_both_styles_and_clears() {
        let reason =
            "/tmp/zaz-u can be written by other users, so zaz will not use it. Remove it, \
                      or set HOME to an absolute path";

        for style in [TuiStyle::Full, TuiStyle::MultiPane] {
            let mut app = App {
                style,
                ..App::default()
            };

            app.apply_refusal(Some(reason.to_string()));

            assert_eq!(app.connection_status, ConnectionStatus::Refused);
            let screen = render(&mut app);
            assert!(screen.contains("Not connected"), "{screen}");
            assert!(screen.contains("Refused"), "{screen}");
            assert!(!screen.contains("Connecting..."), "{screen}");
            let words: String = screen
                .split(|c: char| c.is_whitespace() || c == '│')
                .filter(|word| !word.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            assert!(words.contains(reason), "{words}");

            app.apply_refusal(None);

            assert_eq!(app.connection_status, ConnectionStatus::Initial);
            assert!(!render(&mut app).contains("Not connected"));
        }
    }

    #[test]
    fn dropped_lines_show_in_the_compact_full_status_bar() {
        let mut app = App::default();
        follow_dropping(&mut app, 1..=3, 4);
        let mut terminal = Terminal::new(TestBackend::new(50, 14)).unwrap();

        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();

        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("4 log lines dropped"), "{text}");
    }

    // === Reading logs by offset from an older daemon ===

    fn legacy_follow(app: &mut App, numbers: std::ops::RangeInclusive<u64>, total: usize) {
        let lines = numbers
            .map(|n| LogLine {
                timestamp: n * 10,
                process: "web".to_string(),
                group: None,
                content: format!("web line {n}"),
                source: LogSource::Process,
                continued: false,
            })
            .collect();
        app.apply_log_event(
            LogEvent::LegacyFollow {
                lines,
                total_count: total,
            },
            Instant::now(),
        );
    }

    fn latch_legacy(app: &mut App, reset: bool) {
        app.apply_log_event(
            LogEvent::ReadMode {
                mode: ReadMode::Legacy,
                reset,
            },
            Instant::now(),
        );
    }

    #[test]
    fn the_legacy_notice_names_what_the_reduced_mode_can_miss_and_how_to_replace_the_daemon() {
        let notice = legacy_notice("`zaz restart --config b.toml`");

        for part in [
            "can miss log lines",
            "older than this zaz",
            "Reduced mode against an older daemon",
            "docs/tui.md",
            "same timestamp as the newest one shown",
            "reaches the store after a later-stamped one",
            "more than 500 lines between two polls",
            "SQLite write failure leaves the view still, with no error",
            "cleared view shows no new lines once retention holds the count flat",
            "To replace it, run `zaz restart --config b.toml`.",
            "stops the running services",
        ] {
            assert!(notice.contains(part), "the notice lacks: {part}");
        }
    }

    #[test]
    fn latching_legacy_mode_shows_the_notice_as_an_error_and_reads_by_offset() {
        let mut app = App::default();
        assert_eq!(app.logs.mode(), ReadMode::Numbered);

        latch_legacy(&mut app, true);

        assert_eq!(app.logs.mode(), ReadMode::Legacy);
        let message = app.active_transient_message().expect("a notice");
        assert!(message.is_error);
        assert_eq!(message.text, legacy_notice("`zaz restart`"));
    }

    #[test]
    fn a_reconnect_to_the_same_old_daemon_shows_the_notice_again_and_resets_nothing() {
        let mut app = App::default();
        latch_legacy(&mut app, true);
        legacy_follow(&mut app, 1..=30, 30);
        app.clear_status();

        latch_legacy(&mut app, false);

        assert!(app.active_transient_message().is_some_and(|m| m.is_error));
        assert_eq!(app.logs.log_total("*"), 30, "the lines held stay");
    }

    #[test]
    fn legacy_lines_follow_and_scroll_by_offset() {
        let mut app = App {
            log_visible_height: 10,
            ..App::default()
        };
        latch_legacy(&mut app, true);
        legacy_follow(&mut app, 1..=100, 100);
        assert!(render(&mut app).contains("web line 100"));

        app.scroll_logs(-5);
        assert!(!app.logs.is_following());
        // The render set the visible height. The view moved five rows up from the newest window.
        assert_eq!(app.log_anchor, (100 - app.log_visible_height - 5) as u64);

        // A line that arrives moves the offsets, so the view moves with the end, as it always has.
        legacy_follow(&mut app, 101..=101, 101);
        assert_eq!(app.logs.log_total("*"), 101);
        app.scroll_logs_to_top();
        assert_eq!(app.log_anchor, 0);
        assert!(render(&mut app).contains("web line 1"));

        app.scroll_logs_to_bottom();
        assert!(app.logs.is_following());
        assert!(render(&mut app).contains("web line 101"));
    }

    #[test]
    fn a_failed_legacy_follow_read_shows_its_error_until_a_read_succeeds() {
        let mut app = App::default();
        latch_legacy(&mut app, true);
        legacy_follow(&mut app, 1..=3, 3);

        app.apply_log_event(
            LogEvent::FollowError("log query failed: database is locked".to_string()),
            Instant::now(),
        );
        app.transient_message = None;
        let screen = render(&mut app);
        assert!(screen.contains("web line 3"), "{screen}");
        assert!(screen.contains("database is locked"), "{screen}");

        legacy_follow(&mut app, 4..=4, 4);
        assert!(!render(&mut app).contains("database is locked"));
    }

    #[test]
    fn a_failed_legacy_page_read_shows_its_error_in_the_scrolled_view() {
        let mut app = App {
            log_visible_height: 10,
            ..App::default()
        };
        latch_legacy(&mut app, true);
        legacy_follow(&mut app, 501..=1000, 1000);
        app.scroll_logs(-600);
        assert_eq!(app.log_anchor, 390);

        let now = Instant::now();
        let reads =
            app.logs
                .plan_offset_fetches("*", app.full_anchor(), app.log_visible_height, now);
        assert!(!reads.is_empty());
        for (offset, _) in reads {
            app.apply_log_event(
                LogEvent::OffsetPageError {
                    name: "*".to_string(),
                    offset,
                    message: "log query failed: busy".to_string(),
                },
                now,
            );
        }

        let screen = render(&mut app);
        assert!(screen.contains("log query failed: busy"), "{screen}");
    }

    #[test]
    fn a_mode_change_drops_the_tail_the_pages_the_anchors_and_the_cutoffs() {
        let mut app = App {
            log_visible_height: 10,
            ..App::default()
        };
        latch_legacy(&mut app, true);
        legacy_follow(&mut app, 501..=1000, 1000);
        app.scroll_logs(-600);
        let reads = app
            .logs
            .plan_offset_fetches("*", app.full_anchor(), 10, Instant::now());
        assert!(!reads.is_empty());
        app.logs.clear_log_view("web");
        app.pane_anchor.insert(0, 9);
        app.follow_error = Some("log query failed".to_string());

        app.apply_log_event(
            LogEvent::ReadMode {
                mode: ReadMode::Numbered,
                reset: true,
            },
            Instant::now(),
        );

        assert_eq!(app.logs.mode(), ReadMode::Numbered);
        assert_eq!(app.log_anchor, 0);
        assert!(app.pane_anchor.is_empty());
        assert!(app.follow_error.is_none());
        assert!(!app.log_loading);

        // The new daemon's lines show whole. Nothing of the old tail, the page cache, or the
        // clear cutoff is left, in either model.
        follow(&mut app, "web", 1..=5, 0);
        assert_eq!(app.logs.log_total("*"), 5);
        assert_eq!(app.logs.log_view("web", None, 10).entries.len(), 5);
        app.logs.set_mode(ReadMode::Legacy);
        assert_eq!(app.logs.log_total("*"), 0, "the offset model is empty");
        assert!(!app.logs.has_pending_pages("*"));
    }

    #[test]
    fn a_mode_event_that_resets_bumps_the_epoch_and_one_that_does_not_leaves_it() {
        let mut app = App::default();
        assert_eq!(app.log_epoch, 0);

        latch_legacy(&mut app, true);
        assert_eq!(app.log_epoch, 1);

        // The daemon task's epoch moves in step, so it drops pages asked before the reset. A
        // reconnect that changes nothing leaves it alone.
        latch_legacy(&mut app, false);
        assert_eq!(app.log_epoch, 1);
    }

    #[test]
    fn a_lasting_marker_shows_in_both_styles_while_legacy_mode_holds_and_clears_with_the_mode() {
        for style in [TuiStyle::Full, TuiStyle::MultiPane] {
            let mut app = App {
                style,
                ..App::default()
            };
            legacy_follow(&mut app, 1..=3, 3);
            assert!(
                !render(&mut app).contains("reduced log mode"),
                "{style:?} shows no marker in numbered mode"
            );

            latch_legacy(&mut app, true);
            assert!(
                render(&mut app).contains("reduced log mode: older daemon"),
                "{style:?}"
            );

            // The notice goes after a while. The marker stays.
            app.clear_status();
            assert!(
                render(&mut app).contains("reduced log mode: older daemon"),
                "{style:?}"
            );

            // A reconnect to the same older daemon changes nothing.
            latch_legacy(&mut app, false);
            assert!(
                render(&mut app).contains("reduced log mode: older daemon"),
                "{style:?}"
            );

            // A daemon that reads by number clears it.
            app.apply_log_event(
                LogEvent::ReadMode {
                    mode: ReadMode::Numbered,
                    reset: true,
                },
                Instant::now(),
            );
            assert_eq!(app.reduced_mode_notice(), None);
            assert!(!render(&mut app).contains("reduced log mode"), "{style:?}");
        }
    }

    #[test]
    fn the_marker_shows_beside_the_dropped_line_count() {
        let mut app = App::default();
        latch_legacy(&mut app, true);
        follow_dropping(&mut app, 1..=3, 4);

        let screen = render(&mut app);

        assert!(
            screen.contains("reduced log mode: older daemon"),
            "{screen}"
        );
        assert!(screen.contains("4 log lines dropped"), "{screen}");
    }
}
