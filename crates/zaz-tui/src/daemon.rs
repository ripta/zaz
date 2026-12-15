//! Daemon connection wrapper for TUI.
//!
//! Provides non-blocking communication with the daemon via channels,
//! suitable for integration with the synchronous TUI event loop.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;
use zaz_daemon::{ApiRequest, ApiResponse, Client, DaemonError, DaemonState, NumberedForm};

use crate::TuiError;

/// How often the background task polls the daemon.
pub const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// How many lines a follow read asks for. It matches what the TUI keeps for each process, so
/// a read never fetches lines the local buffer would drop.
const FOLLOW_LIMIT: usize = crate::logs::DEFAULT_MAX_LINES;

/// Commands that can be sent to the daemon.
#[derive(Debug, Clone)]
pub enum ClientCommand {
    /// Restart a specific group.
    RestartGroup(String),
    /// Restart a specific process (task or daemon) within a group.
    RestartProcess { group: String, process: String },
    /// Restart all groups.
    RestartAll,
    /// Request current status.
    RefreshStatus,
    /// Fetch a page of log lines by number.
    ///
    /// `epoch` is the count of resets the sender has seen. A page for an older epoch asks about
    /// numbers the daemon no longer holds, so the background task drops it.
    FetchPage { key: PageKey, epoch: u64 },
}

/// The read a page of log lines asks for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PageKey {
    /// Process name (or "*" for combined).
    pub name: String,
    /// Return only lines numbered above this.
    pub after: Option<u64>,
    /// Return only lines numbered below this.
    pub before: Option<u64>,
    /// Most lines to return.
    pub limit: usize,
}

/// A log line with the number the daemon gave it.
#[derive(Debug, Clone)]
pub struct NumberedLogLine {
    /// The daemon's number for the line.
    pub number: u64,
    /// The line, as the daemon stored it.
    pub line: LogLine,
}

/// What the background task reports about the daemon's logs.
///
/// One channel carries every event, so a reset always arrives before the replies that follow it.
#[derive(Debug)]
pub enum LogEvent {
    /// The newest lines after the cursor.
    Follow {
        /// The lines, oldest number first.
        lines: Vec<NumberedLogLine>,
        /// How many new lines the daemon left out because more than the limit were new.
        skipped: usize,
        /// How many lines the daemon dropped while SQLite refused them. Nothing shows it yet.
        dropped: u64,
    },
    /// The daemon has no log store yet. Nothing is held or reset.
    NoStore,
    /// The daemon's numbering started over. Everything held from before matches nothing.
    Reset,
    /// A follow read failed. The cursor stays, and the next tick reads again.
    FollowError(String),
    /// A page of lines.
    Page {
        /// The read this answers.
        key: PageKey,
        /// The lines, oldest number first.
        lines: Vec<NumberedLogLine>,
        /// How many rows the daemon holds below the first line, for the same process filter.
        rows_before: usize,
    },
    /// A page read failed.
    PageError {
        /// The read that failed.
        key: PageKey,
        /// The daemon's error, or what went wrong in reaching it. It shows in the view.
        message: String,
    },
}

/// Source of a log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogSource {
    /// Output from a process (stdout/stderr).
    Process,
    /// Internal daemon log (zaz messages).
    Daemon,
}

/// A log line received from the daemon.
#[derive(Debug, Clone)]
pub struct LogLine {
    /// Timestamp in milliseconds since Unix epoch.
    pub timestamp: u64,
    /// Process name that emitted this log.
    pub process: String,
    /// Group name (optional).
    pub group: Option<String>,
    /// The log content.
    pub content: String,
    /// Source of the log.
    pub source: LogSource,
}

impl From<zaz_daemon::LogLine> for LogLine {
    fn from(line: zaz_daemon::LogLine) -> Self {
        Self {
            timestamp: line.timestamp,
            process: line.process,
            group: line.group,
            content: line.content,
            source: match line.source {
                zaz_daemon::LogSource::Process => LogSource::Process,
                zaz_daemon::LogSource::Daemon => LogSource::Daemon,
            },
        }
    }
}

/// Connection to the daemon with async background communication.
///
/// The TUI event loop can use `try_recv_*` methods to poll for updates
/// without blocking, while a background task handles the actual async I/O.
pub struct DaemonConnection {
    /// Send commands to the background task.
    command_tx: mpsc::Sender<ClientCommand>,
    /// Receive state updates from the background task.
    state_rx: mpsc::Receiver<DaemonState>,
    /// Receive log events from the background task.
    logs_rx: mpsc::Receiver<LogEvent>,
    /// Whether we're currently connected.
    connected: Arc<AtomicBool>,
    /// Socket path for reconnection.
    socket_path: PathBuf,
    /// Handle to the background task.
    _task_handle: tokio::task::JoinHandle<()>,
}

fn command_name(cmd: &ClientCommand) -> &'static str {
    match cmd {
        ClientCommand::RestartGroup(_) => "RestartGroup",
        ClientCommand::RestartProcess { .. } => "RestartProcess",
        ClientCommand::RestartAll => "RestartAll",
        ClientCommand::RefreshStatus => "Status",
        ClientCommand::FetchPage { .. } => "GetLogsByNumber",
    }
}

impl DaemonConnection {
    /// Connect to the daemon at the given socket path.
    ///
    /// Spawns a background task that handles async communication. No socket is
    /// touched here, so there is nothing to fail: the spawned task owns every
    /// connection attempt behind its retry loop, and reports the outcome through
    /// the shared `connected` flag.
    pub async fn connect(socket_path: &Path) -> Self {
        Self::connect_with_interval(socket_path, POLL_INTERVAL).await
    }

    /// Connect, polling the daemon every `poll_interval` instead of every [`POLL_INTERVAL`].
    pub async fn connect_with_interval(socket_path: &Path, poll_interval: Duration) -> Self {
        tracing::debug!(
            socket = %socket_path.display(),
            "creating TUI daemon connection"
        );
        let (command_tx, command_rx) = mpsc::channel::<ClientCommand>(32);
        let (state_tx, state_rx) = mpsc::channel::<DaemonState>(32);
        let (logs_tx, logs_rx) = mpsc::channel::<LogEvent>(256);
        let connected = Arc::new(AtomicBool::new(false));

        let socket_path_owned = socket_path.to_path_buf();
        let connected_clone = connected.clone();

        // Spawn background task for daemon communication
        let task_handle = tokio::spawn(async move {
            background_task(
                socket_path_owned,
                poll_interval,
                command_rx,
                state_tx,
                logs_tx,
                connected_clone,
            )
            .await;
        });

        Self {
            command_tx,
            state_rx,
            logs_rx,
            connected,
            socket_path: socket_path.to_path_buf(),
            _task_handle: task_handle,
        }
    }

    /// Check if we're currently connected to the daemon.
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    /// Get the socket path.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Try to receive a state update without blocking.
    ///
    /// Returns `Some(state)` if an update is available, `None` otherwise.
    pub fn try_recv_state(&mut self) -> Option<DaemonState> {
        self.state_rx.try_recv().ok()
    }

    /// Try to receive a log event without blocking.
    ///
    /// Events arrive in the order the background task produced them.
    pub fn try_recv_log_event(&mut self) -> Option<LogEvent> {
        self.logs_rx.try_recv().ok()
    }

    /// Send a command to the daemon.
    ///
    /// Returns an error if the background task has stopped.
    pub fn send_command(&self, cmd: ClientCommand) -> Result<(), TuiError> {
        tracing::debug!(
            socket = %self.socket_path.display(),
            request = command_name(&cmd),
            "queueing daemon request from TUI"
        );
        self.command_tx
            .try_send(cmd)
            .map_err(|e| TuiError::Connection(format!("failed to send command: {}", e)))
    }

    /// Request a status refresh.
    pub fn refresh_status(&self) -> Result<(), TuiError> {
        self.send_command(ClientCommand::RefreshStatus)
    }

    /// Request restart of a specific group.
    pub fn restart_group(&self, name: &str) -> Result<(), TuiError> {
        self.send_command(ClientCommand::RestartGroup(name.to_string()))
    }

    /// Request restart of all groups.
    pub fn restart_all(&self) -> Result<(), TuiError> {
        self.send_command(ClientCommand::RestartAll)
    }

    /// Request a page of log lines from the daemon.
    ///
    /// `epoch` is the count of [`LogEvent::Reset`] events the caller has seen.
    pub fn fetch_page(&self, key: PageKey, epoch: u64) -> Result<(), TuiError> {
        self.send_command(ClientCommand::FetchPage { key, epoch })
    }
}

/// What the background task holds between reads of the daemon's logs.
///
/// It survives a reconnect, so a daemon that restarted behind the socket shows as a new token.
#[derive(Debug, Default)]
struct LogCursor {
    /// The store token the last accepted reply carried.
    token: Option<String>,
    /// The highest number sent on, which the next follow read asks after.
    cursor: Option<u64>,
    /// How many resets this task has sent.
    epoch: u64,
}

/// What a reply's store token says about the numbers held.
#[derive(Debug, PartialEq, Eq)]
enum Token {
    /// Same store, or the first token seen. The reply's lines apply.
    Same,
    /// No token, so the daemon has no store yet. It says nothing about the numbers held.
    NoStore,
    /// A new token. Numbering started over.
    Changed,
}

impl LogCursor {
    fn observe(&mut self, token: Option<String>) -> Token {
        let Some(token) = token else {
            return Token::NoStore;
        };
        match &self.token {
            Some(held) if *held != token => {
                self.token = Some(token);
                self.cursor = None;
                self.epoch += 1;
                Token::Changed
            }
            _ => {
                self.token = Some(token);
                Token::Same
            }
        }
    }
}

fn connection_error(e: DaemonError) -> TuiError {
    TuiError::Connection(e.to_string())
}

fn numbered(lines: Vec<zaz_daemon::NumberedLine>) -> Vec<NumberedLogLine> {
    lines
        .into_iter()
        .map(|l| NumberedLogLine {
            number: l.number,
            line: l.line.into(),
        })
        .collect()
}

/// The event a follow reply makes, moving the cursor on when its lines apply.
fn follow_event(state: &mut LogCursor, response: ApiResponse) -> Option<LogEvent> {
    match response {
        ApiResponse::NumberedLogs {
            lines,
            store_token,
            skipped,
            dropped,
            ..
        } => match state.observe(store_token) {
            Token::NoStore => Some(LogEvent::NoStore),
            Token::Changed => Some(LogEvent::Reset),
            Token::Same => {
                if let Some(last) = lines.last() {
                    state.cursor = Some(last.number);
                }
                Some(LogEvent::Follow {
                    lines: numbered(lines),
                    skipped: skipped.unwrap_or(0),
                    dropped,
                })
            }
        },
        ApiResponse::Error { message } => Some(LogEvent::FollowError(message)),
        _ => None,
    }
}

/// The event a page reply makes. A page asked for before a reset is dropped without an event.
fn page_event(
    state: &mut LogCursor,
    key: PageKey,
    epoch: u64,
    response: ApiResponse,
) -> Option<LogEvent> {
    if epoch != state.epoch {
        return None;
    }
    match response {
        ApiResponse::NumberedLogs {
            lines,
            store_token,
            rows_before,
            ..
        } => match state.observe(store_token) {
            Token::NoStore => Some(LogEvent::PageError {
                key,
                message: "the daemon has no log store yet".to_string(),
            }),
            Token::Changed => Some(LogEvent::Reset),
            Token::Same => match rows_before {
                Some(rows_before) => Some(LogEvent::Page {
                    key,
                    lines: numbered(lines),
                    rows_before,
                }),
                None => Some(LogEvent::PageError {
                    key,
                    message: "the daemon's reply carried no row count".to_string(),
                }),
            },
        },
        ApiResponse::Error { message } => Some(LogEvent::PageError { key, message }),
        // A page read always ends in a page or an error. Answering with neither would leave the
        // read pending with no retry.
        other => Some(LogEvent::PageError {
            key,
            message: format!("unexpected reply to a log page read: {other:?}"),
        }),
    }
}

/// The event for a page read that never got a reply, because the connection failed. It is
/// dropped like a reply is when a reset came after the request.
fn page_lost_event(
    state: &LogCursor,
    key: PageKey,
    epoch: u64,
    error: &TuiError,
) -> Option<LogEvent> {
    (epoch == state.epoch).then(|| LogEvent::PageError {
        key,
        message: format!("the log page read was lost: {error}"),
    })
}

/// Background task that handles async daemon communication.
async fn background_task(
    socket_path: PathBuf,
    poll_interval: Duration,
    mut command_rx: mpsc::Receiver<ClientCommand>,
    state_tx: mpsc::Sender<DaemonState>,
    logs_tx: mpsc::Sender<LogEvent>,
    connected: Arc<AtomicBool>,
) {
    let mut client: Option<Client> = None;
    let mut reconnect_delay = Duration::from_millis(100);
    const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(5);

    let mut cursor = LogCursor::default();

    // A command never waits for a poll that has not started. A tick missed while a poll or a
    // command ran is not made up, so a slow daemon sees no burst of reads.
    let mut ticker = tokio::time::interval(poll_interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        // Try to connect if not connected
        if client.is_none() {
            tracing::debug!(
                socket = %socket_path.display(),
                reconnect_delay_ms = reconnect_delay.as_millis(),
                "attempting to connect to daemon"
            );
            match Client::connect(&socket_path).await {
                Ok(c) => {
                    tracing::debug!(socket = %socket_path.display(), "connected to daemon");
                    client = Some(c);
                    connected.store(true, Ordering::Relaxed);
                    reconnect_delay = Duration::from_millis(100);

                    // Request initial status
                    if let Some(ref mut c) = client {
                        tracing::debug!(
                            socket = %socket_path.display(),
                            request = "Status",
                            "requesting initial daemon status after connect"
                        );
                        if let Ok(ApiResponse::Status { state }) =
                            c.request(&ApiRequest::Status).await
                        {
                            let _ = state_tx.send(state).await;
                        }
                    }
                }
                Err(e) => {
                    tracing::debug!(
                        socket = %socket_path.display(),
                        error = %e,
                        "failed to connect to daemon, retrying"
                    );
                    connected.store(false, Ordering::Relaxed);
                    tokio::time::sleep(reconnect_delay).await;
                    reconnect_delay = std::cmp::min(reconnect_delay * 2, MAX_RECONNECT_DELAY);
                    continue;
                }
            }
        }

        // Handle commands or poll for status
        tokio::select! {
            // Handle incoming commands
            command = command_rx.recv() => {
                // The connection was dropped, so nothing is left to serve.
                let Some(cmd) = command else {
                    return;
                };
                if let Some(ref mut c) = client {
                    let request = command_name(&cmd);
                    let result =
                        handle_command(c, cmd, &mut cursor, &state_tx, &logs_tx, &socket_path)
                            .await;
                    if result.is_err() {
                        // Connection lost, will reconnect
                        tracing::debug!(
                            socket = %socket_path.display(),
                            request,
                            "connection lost while handling daemon request, will reconnect"
                        );
                        client = None;
                        connected.store(false, Ordering::Relaxed);
                    }
                }
            }

            // Periodic status and logs poll
            _ = ticker.tick() => {
                if let Some(ref mut c) = client {
                    // Poll status
                    tracing::trace!(socket = %socket_path.display(), request = "Status", "polling daemon status");
                    match c.request(&ApiRequest::Status).await {
                        Ok(ApiResponse::Status { state }) => {
                            let _ = state_tx.send(state).await;
                        }
                        Ok(_) => {}
                        Err(_) => {
                            // Connection lost
                            tracing::debug!(
                                socket = %socket_path.display(),
                                request = "Status",
                                "connection lost during status poll, will reconnect"
                            );
                            client = None;
                            connected.store(false, Ordering::Relaxed);
                            continue;
                        }
                    }

                    // One follow read: the newest lines after the cursor. A tick sends no other
                    // log read, so a service that prints faster than this reads costs one
                    // request a tick.
                    tracing::trace!(
                        socket = %socket_path.display(),
                        request = "GetLogsByNumber",
                        name = "*",
                        after = cursor.cursor,
                        limit = FOLLOW_LIMIT,
                        "polling daemon logs"
                    );
                    let request = ApiRequest::GetLogsByNumber {
                        form: NumberedForm::Follow,
                        name: "*".to_string(),
                        after: cursor.cursor,
                        before: None,
                        limit: FOLLOW_LIMIT,
                    };
                    match c.request(&request).await {
                        Ok(response) => {
                            if let Some(event) = follow_event(&mut cursor, response) {
                                let _ = logs_tx.send(event).await;
                            }
                        }
                        Err(_) => {
                            // Connection lost
                            tracing::debug!(
                                socket = %socket_path.display(),
                                request = "GetLogsByNumber",
                                name = "*",
                                "connection lost during log poll, will reconnect"
                            );
                            client = None;
                            connected.store(false, Ordering::Relaxed);
                        }
                    }
                }
            }
        }
    }
}

/// Handle a single command.
async fn handle_command(
    client: &mut Client,
    cmd: ClientCommand,
    cursor: &mut LogCursor,
    state_tx: &mpsc::Sender<DaemonState>,
    logs_tx: &mpsc::Sender<LogEvent>,
    socket_path: &Path,
) -> Result<(), TuiError> {
    // A page read answers on the log channel
    if let ClientCommand::FetchPage { key, epoch } = cmd {
        tracing::debug!(
            socket = %socket_path.display(),
            request = "GetLogsByNumber",
            name = %key.name,
            after = key.after,
            before = key.before,
            limit = key.limit,
            "requesting log page from daemon"
        );
        let response = client
            .request(&ApiRequest::GetLogsByNumber {
                form: NumberedForm::Page,
                name: key.name.clone(),
                after: key.after,
                before: key.before,
                limit: key.limit,
            })
            .await
            .map_err(connection_error);
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                // The view waits on this read. Tell it, so it asks again once connected.
                if let Some(event) = page_lost_event(cursor, key, epoch, &error) {
                    let _ = logs_tx.send(event).await;
                }
                return Err(error);
            }
        };

        if let Some(event) = page_event(cursor, key, epoch, response) {
            let _ = logs_tx.send(event).await;
        }

        return Ok(());
    }

    let request_name = command_name(&cmd);
    let request = match cmd {
        ClientCommand::RestartGroup(name) => ApiRequest::RestartGroup {
            name,
            project: None,
        },
        ClientCommand::RestartProcess { group, process } => ApiRequest::RestartProcess {
            group,
            process,
            project: None,
        },
        ClientCommand::RestartAll => ApiRequest::RestartAll,
        ClientCommand::RefreshStatus => ApiRequest::Status,
        ClientCommand::FetchPage { .. } => unreachable!(),
    };

    tracing::debug!(
        socket = %socket_path.display(),
        request = request_name,
        "sending daemon request"
    );

    let response = client.request(&request).await.map_err(connection_error)?;

    // Handle response
    match response {
        ApiResponse::Status { state } => {
            tracing::debug!(
                socket = %socket_path.display(),
                request = "Status",
                groups = state.groups.len(),
                status = ?state.status,
                "received daemon status response"
            );
            let _ = state_tx.send(state).await;
        }
        ApiResponse::Ok { message, .. } => {
            tracing::debug!(
                socket = %socket_path.display(),
                request = request_name,
                message = message.as_deref(),
                "daemon request completed successfully"
            );
            if let Some(msg) = message {
                tracing::info!("{}", msg);
            }
            // Refresh status after successful command
            tracing::debug!(
                socket = %socket_path.display(),
                request = "Status",
                "refreshing daemon status after successful command"
            );
            if let Ok(ApiResponse::Status { state }) = client.request(&ApiRequest::Status).await {
                let _ = state_tx.send(state).await;
            }
        }
        ApiResponse::Error { message } => {
            tracing::debug!(
                socket = %socket_path.display(),
                request = request_name,
                error = %message,
                "daemon request returned error response"
            );
            tracing::error!("daemon error: {}", message);
        }
        _ => {}
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_client_command_variants() {
        // Just ensure the enum variants compile
        let _ = ClientCommand::RestartGroup("test".to_string());
        let _ = ClientCommand::RestartAll;
        let _ = ClientCommand::RefreshStatus;
    }

    #[test]
    fn test_log_line() {
        let log = LogLine {
            timestamp: 1234567890,
            process: "server".to_string(),
            group: Some("web".to_string()),
            content: "Started on :8080".to_string(),
            source: LogSource::Process,
        };
        assert_eq!(log.process, "server");
        assert_eq!(log.content, "Started on :8080");
        assert_eq!(log.source, LogSource::Process);
    }

    #[tokio::test]
    async fn connect_succeeds_against_a_socket_nothing_is_listening_on() {
        let connection = DaemonConnection::connect(Path::new("/nonexistent/zaz.sock")).await;

        assert_eq!(connection.socket_path(), Path::new("/nonexistent/zaz.sock"));
        assert!(!connection.is_connected());
    }

    #[test]
    fn test_command_name_labels_requests() {
        assert_eq!(command_name(&ClientCommand::RefreshStatus), "Status");
        assert_eq!(
            command_name(&ClientCommand::FetchPage {
                key: key("*"),
                epoch: 0,
            }),
            "GetLogsByNumber"
        );
    }

    fn key(name: &str) -> PageKey {
        PageKey {
            name: name.to_string(),
            after: None,
            before: Some(10),
            limit: 5,
        }
    }

    fn reply(token: Option<&str>, numbers: &[u64]) -> ApiResponse {
        ApiResponse::NumberedLogs {
            lines: numbers
                .iter()
                .map(|&number| zaz_daemon::NumberedLine {
                    number,
                    line: zaz_daemon::LogLine::process("web", format!("line {number}")),
                })
                .collect(),
            store_token: token.map(str::to_string),
            skipped: Some(0),
            rows_before: Some(0),
            dropped: 0,
        }
    }

    #[test]
    fn a_follow_reply_moves_the_cursor_to_its_last_number() {
        let mut state = LogCursor::default();

        let event = follow_event(&mut state, reply(Some("a"), &[4, 5, 6]));

        assert!(matches!(event, Some(LogEvent::Follow { ref lines, .. }) if lines.len() == 3));
        assert_eq!(state.cursor, Some(6));
        assert_eq!(state.token.as_deref(), Some("a"));
    }

    #[test]
    fn a_reply_with_no_token_resets_nothing() {
        let mut state = LogCursor::default();
        follow_event(&mut state, reply(Some("a"), &[4, 5, 6]));

        let event = follow_event(&mut state, reply(None, &[]));

        assert!(matches!(event, Some(LogEvent::NoStore)));
        assert_eq!(state.cursor, Some(6));
        assert_eq!(state.token.as_deref(), Some("a"));
        assert_eq!(state.epoch, 0);
    }

    #[test]
    fn a_new_token_drops_the_reply_and_the_cursor() {
        let mut state = LogCursor::default();
        follow_event(&mut state, reply(Some("a"), &[4, 5, 6]));

        let event = follow_event(&mut state, reply(Some("b"), &[1, 2]));

        assert!(matches!(event, Some(LogEvent::Reset)));
        assert_eq!(state.cursor, None, "the next read starts with no cursor");
        assert_eq!(state.token.as_deref(), Some("b"));
        assert_eq!(state.epoch, 1);

        // The read after it starts over from the newest lines, and is taken.
        let event = follow_event(&mut state, reply(Some("b"), &[1, 2]));
        assert!(matches!(event, Some(LogEvent::Follow { ref lines, .. }) if lines.len() == 2));
        assert_eq!(state.cursor, Some(2));
    }

    #[test]
    fn a_follow_error_keeps_the_cursor() {
        let mut state = LogCursor::default();
        follow_event(&mut state, reply(Some("a"), &[4, 5, 6]));

        let event = follow_event(&mut state, ApiResponse::error("log read failed: busy"));

        assert!(matches!(event, Some(LogEvent::FollowError(ref m)) if m.contains("busy")));
        assert_eq!(state.cursor, Some(6));
    }

    #[test]
    fn a_page_asked_before_a_reset_is_dropped() {
        let mut state = LogCursor::default();
        follow_event(&mut state, reply(Some("a"), &[4]));
        follow_event(&mut state, reply(Some("b"), &[]));
        assert_eq!(state.epoch, 1);

        // Sent when the sender had seen no reset, and answered by the new store.
        let stale = page_event(&mut state, key("*"), 0, reply(Some("b"), &[1, 2]));
        assert!(stale.is_none());

        let current = page_event(&mut state, key("*"), 1, reply(Some("b"), &[1, 2]));
        assert!(matches!(current, Some(LogEvent::Page { ref lines, .. }) if lines.len() == 2));
    }

    #[test]
    fn a_page_with_a_new_token_resets_and_is_not_applied() {
        let mut state = LogCursor::default();
        follow_event(&mut state, reply(Some("a"), &[4]));

        let event = page_event(&mut state, key("*"), 0, reply(Some("b"), &[1, 2]));

        assert!(matches!(event, Some(LogEvent::Reset)));
        assert_eq!(state.cursor, None);
    }

    #[test]
    fn a_page_from_a_daemon_with_no_store_is_an_error_not_an_empty_page() {
        let mut state = LogCursor::default();

        let event = page_event(&mut state, key("*"), 0, reply(None, &[]));

        assert!(matches!(event, Some(LogEvent::PageError { .. })));
        assert_eq!(state.token, None);
    }

    #[test]
    fn a_failed_page_read_names_its_key() {
        let mut state = LogCursor::default();

        let event = page_event(
            &mut state,
            key("web"),
            0,
            ApiResponse::error("log read failed: database is locked"),
        );

        match event {
            Some(LogEvent::PageError { key, message }) => {
                assert_eq!(key.name, "web");
                assert!(message.contains("locked"));
            }
            other => panic!("expected a page error, got {other:?}"),
        }
    }

    #[test]
    fn an_unexpected_reply_to_a_page_read_is_an_error_not_silence() {
        let mut state = LogCursor::default();

        let event = page_event(&mut state, key("*"), 0, status_response());

        assert!(
            matches!(event, Some(LogEvent::PageError { ref message, .. }) if message.contains("unexpected")),
            "{event:?}"
        );
    }

    fn status_response() -> ApiResponse {
        ApiResponse::Status {
            state: DaemonState::default(),
        }
    }

    #[test]
    fn a_lost_page_read_is_an_error_unless_a_reset_came_after_it() {
        let mut state = LogCursor::default();
        let error = TuiError::Connection("broken pipe".to_string());

        let event = page_lost_event(&state, key("web"), 0, &error);
        assert!(
            matches!(event, Some(LogEvent::PageError { ref key, ref message }) if key.name == "web" && message.contains("broken pipe")),
            "{event:?}"
        );

        state.epoch = 1;
        assert!(page_lost_event(&state, key("web"), 0, &error).is_none());
    }

    /// A socket that takes one request and hangs up.
    async fn hanging_up_client() -> (Client, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("zaz-tui-hangup-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hangup.sock");
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let (stream, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            let _ = tokio::io::BufReader::new(stream).read_line(&mut line).await;
        });
        let client = Client::connect(&path).await.unwrap();
        (client, dir)
    }

    #[tokio::test]
    async fn a_page_read_lost_to_a_dropped_connection_reports_an_error() {
        let (mut client, dir) = hanging_up_client().await;
        let mut cursor = LogCursor::default();
        let (state_tx, _state_rx) = mpsc::channel(4);
        let (logs_tx, mut logs_rx) = mpsc::channel(4);

        let result = handle_command(
            &mut client,
            ClientCommand::FetchPage {
                key: key("web"),
                epoch: 0,
            },
            &mut cursor,
            &state_tx,
            &logs_tx,
            Path::new("/unused"),
        )
        .await;

        assert!(result.is_err(), "the connection is lost");
        match logs_rx.try_recv() {
            Ok(LogEvent::PageError { key, .. }) => assert_eq!(key.name, "web"),
            other => panic!("expected a page error, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
