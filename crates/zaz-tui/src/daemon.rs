//! Daemon connection wrapper for TUI.
//!
//! Provides non-blocking communication with the daemon via channels,
//! suitable for integration with the synchronous TUI event loop.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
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

/// How many lines the legacy follow reads from the end each poll.
const LEGACY_FOLLOW_LIMIT: usize = 500;

/// The request an older daemon answers with an unknown-request error.
const NUMBERED_REQUEST: &str = "get_logs_by_number";

/// How a connection reads the daemon's logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadMode {
    /// By line number. The daemon answers the numbered request.
    Numbered,
    /// By offset, with the poll that pages from the end. The daemon is older than the TUI and
    /// answers the numbered request with an unknown-request error.
    Legacy,
}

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
    /// Fetch a page of log lines by offset, from a daemon that cannot read by number.
    ///
    /// `epoch` works as it does for `FetchPage`.
    FetchOffsetPage {
        name: String,
        offset: usize,
        limit: usize,
        epoch: u64,
    },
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
        /// How many lines the daemon dropped while SQLite refused them. The status bar shows it while it is not zero.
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
    /// The connection settled how it reads the logs.
    ///
    /// It comes once for each connection that reads in legacy mode, and whenever a connection
    /// changes the mode the app holds.
    ReadMode {
        /// The mode the connection reads in.
        mode: ReadMode,
        /// Whether the mode differs from the one before it. Everything read in the other mode
        /// matches nothing, and the app drops it.
        reset: bool,
    },
    /// What the legacy follow read: the newest lines of the daemon's order, from the end.
    LegacyFollow {
        /// The lines newer than any sent before, oldest first.
        lines: Vec<LogLine>,
        /// How many rows the daemon holds.
        total_count: usize,
    },
    /// A page of lines read by offset.
    OffsetPage {
        /// Process name, or "*" for every process.
        name: String,
        /// The offset the page starts at.
        offset: usize,
        /// The lines, oldest first.
        lines: Vec<LogLine>,
        /// How many rows the daemon holds for the name.
        total_count: usize,
    },
    /// A page read by offset failed.
    OffsetPageError {
        /// Process name, or "*" for every process.
        name: String,
        /// The offset the page starts at.
        offset: usize,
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
    /// Whether the line goes on from an earlier one, as a piece of a long line that was split.
    pub continued: bool,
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
            continued: line.continued,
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
    refusal: Arc<Mutex<Option<String>>>,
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
        ClientCommand::FetchOffsetPage { .. } => "GetLogs",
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
        let refusal = Arc::new(Mutex::new(None));

        let socket_path_owned = socket_path.to_path_buf();
        let connected_clone = connected.clone();
        let refusal_clone = refusal.clone();

        // Spawn background task for daemon communication
        let task_handle = tokio::spawn(async move {
            background_task(
                socket_path_owned,
                poll_interval,
                command_rx,
                state_tx,
                logs_tx,
                connected_clone,
                refusal_clone,
            )
            .await;
        });

        Self {
            command_tx,
            state_rx,
            logs_rx,
            connected,
            refusal,
            socket_path: socket_path.to_path_buf(),
            _task_handle: task_handle,
        }
    }

    /// Check if we're currently connected to the daemon.
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    /// Why the last attempt to connect was refused, while it still is. The task keeps trying,
    /// since the user can fix the cause while the TUI runs.
    ///
    /// It stops only when a connect succeeds and the check names another user. A connect that is
    /// denied is tried again, whoever owns the socket.
    pub fn refusal(&self) -> Option<String> {
        self.refusal
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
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

    /// Request a page of log lines by offset, in legacy mode.
    pub fn fetch_offset_page(
        &self,
        name: &str,
        offset: usize,
        limit: usize,
        epoch: u64,
    ) -> Result<(), TuiError> {
        self.send_command(ClientCommand::FetchOffsetPage {
            name: name.to_string(),
            offset,
            limit,
            epoch,
        })
    }
}

/// What the background task holds between reads of the daemon's logs.
///
/// It survives a reconnect, so a daemon that restarted behind the socket shows as a new token,
/// and a daemon replaced by another version shows as a new mode.
#[derive(Debug)]
struct LogCursor {
    /// The store token the last accepted reply carried.
    token: Option<String>,
    /// The highest number sent on, which the next follow read asks after.
    cursor: Option<u64>,
    /// How many resets this task has sent.
    epoch: u64,
    /// The mode the app holds, which is the mode of the last connection that settled one.
    held_mode: ReadMode,
    /// The mode this connection settled on. A connection settles once, since a daemon cannot
    /// change version without dropping the socket.
    mode: Option<ReadMode>,
    /// The newest timestamp the legacy follow sent on. It survives a reconnect to the same old
    /// daemon, as it always has.
    legacy_ts: u64,
}

impl Default for LogCursor {
    fn default() -> Self {
        Self {
            token: None,
            cursor: None,
            epoch: 0,
            held_mode: ReadMode::Numbered,
            mode: None,
            legacy_ts: 0,
        }
    }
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

    /// Settle the connection's mode. It happens once, on the first reply that decides it.
    ///
    /// A mode other than the one the app holds drops what the app read in the other mode, as a
    /// new token does.
    fn settle(&mut self, mode: ReadMode) -> Option<LogEvent> {
        if self.mode.is_some() {
            return None;
        }
        self.mode = Some(mode);
        let reset = mode != self.held_mode;
        if reset {
            self.held_mode = mode;
            self.token = None;
            self.cursor = None;
            self.legacy_ts = 0;
            self.epoch += 1;
        }
        // The app starts in numbered mode, so a numbered connection that changes nothing is
        // silent, as it was before the fallback.
        (mode == ReadMode::Legacy || reset).then_some(LogEvent::ReadMode { mode, reset })
    }

    fn is_legacy(&self) -> bool {
        self.mode == Some(ReadMode::Legacy)
    }
}

/// Latch legacy mode on an unknown-request error for the numbered request.
///
/// Any other error is for the caller to show. So is any error after the connection settled.
fn latch_event(state: &mut LogCursor, response: &ApiResponse) -> Option<LogEvent> {
    match response {
        ApiResponse::Error { message }
            if zaz_daemon::is_unknown_request_error(message, NUMBERED_REQUEST) =>
        {
            state.settle(ReadMode::Legacy)
        }
        _ => None,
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
            scanned_to,
            ..
        } => match state.observe(store_token) {
            Token::NoStore => Some(LogEvent::NoStore),
            Token::Changed => Some(LogEvent::Reset),
            Token::Same => {
                // The daemon scanned past silenced lines it did not return. Moving the cursor
                // there, even with no line to show, keeps the next read from scanning them again.
                let reached = lines.last().map(|last| last.number).max(scanned_to);
                if reached.is_some() {
                    state.cursor = reached.max(state.cursor);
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

/// The legacy follow's first read: the count of rows the daemon holds.
///
/// Nothing is fetched. The count comes from the same query the pages use.
fn legacy_count_request() -> ApiRequest {
    ApiRequest::GetLogs {
        name: "*".to_string(),
        project: None,
        lines: None,
        offset: None,
        limit: Some(0),
        search: None,
        exclude_silenced: Some(true),
    }
}

/// The legacy follow's second read: the last lines, by offset, of the store the count came from.
fn legacy_tail_request(count: usize) -> ApiRequest {
    ApiRequest::GetLogs {
        name: "*".to_string(),
        project: None,
        lines: None,
        offset: Some(count.saturating_sub(LEGACY_FOLLOW_LIMIT)),
        limit: Some(LEGACY_FOLLOW_LIMIT),
        search: None,
        exclude_silenced: Some(true),
    }
}

/// The row count in the legacy follow's first reply, or the event that shows why there is none.
fn legacy_count(response: ApiResponse) -> Result<usize, LogEvent> {
    match response {
        ApiResponse::Logs {
            total_count: Some(count),
            ..
        } => Ok(count),
        ApiResponse::Error { message } => Err(LogEvent::FollowError(message)),
        other => Err(LogEvent::FollowError(format!(
            "unexpected reply to a log count read: {other:?}"
        ))),
    }
}

/// The event the legacy follow's tail reply makes.
///
/// It sends the lines newer than the newest timestamp sent before, as the poll did before reads by
/// number.
///
/// `count` is the first read's row count, which sized the tail read. The event carries it, not the
/// tail reply's own count. A store that grew between the two reads would otherwise place the lines
/// by a total they were not sized from.
fn legacy_follow_event(state: &mut LogCursor, count: usize, response: ApiResponse) -> LogEvent {
    match response {
        ApiResponse::Logs { lines, .. } => {
            let newest = lines
                .iter()
                .map(|l| l.timestamp)
                .max()
                .unwrap_or(state.legacy_ts);
            let fresh: Vec<LogLine> = lines
                .into_iter()
                .filter(|l| l.timestamp > state.legacy_ts)
                .map(Into::into)
                .collect();
            state.legacy_ts = state.legacy_ts.max(newest);
            LogEvent::LegacyFollow {
                lines: fresh,
                total_count: count,
            }
        }
        ApiResponse::Error { message } => LogEvent::FollowError(message),
        other => LogEvent::FollowError(format!("unexpected reply to a log tail read: {other:?}")),
    }
}

/// The event an offset page reply makes. A page asked for before a reset is dropped.
fn offset_page_event(
    state: &LogCursor,
    name: String,
    offset: usize,
    epoch: u64,
    response: ApiResponse,
) -> Option<LogEvent> {
    if epoch != state.epoch {
        return None;
    }
    Some(match response {
        ApiResponse::Logs {
            lines,
            total_count: Some(total_count),
            ..
        } => LogEvent::OffsetPage {
            name,
            offset,
            lines: lines.into_iter().map(Into::into).collect(),
            total_count,
        },
        ApiResponse::Error { message } => LogEvent::OffsetPageError {
            name,
            offset,
            message,
        },
        other => LogEvent::OffsetPageError {
            name,
            offset,
            message: format!("unexpected reply to a log page read: {other:?}"),
        },
    })
}

/// The event for an offset page read that never got a reply.
fn offset_page_lost_event(
    state: &LogCursor,
    name: String,
    offset: usize,
    epoch: u64,
    error: &TuiError,
) -> Option<LogEvent> {
    (epoch == state.epoch).then(|| LogEvent::OffsetPageError {
        name,
        offset,
        message: format!("the log page read was lost: {error}"),
    })
}

/// One tick's log read.
///
/// The first read of a connection asks for the numbered follow. It settles the connection's mode.
/// A daemon that cannot read by number moves the connection to the legacy follow.
async fn poll_logs(
    client: &mut Client,
    cursor: &mut LogCursor,
    logs_tx: &mpsc::Sender<LogEvent>,
) -> Result<(), DaemonError> {
    if !cursor.is_legacy() {
        let request = ApiRequest::GetLogsByNumber {
            form: NumberedForm::Follow,
            name: "*".to_string(),
            after: cursor.cursor,
            before: None,
            limit: FOLLOW_LIMIT,
            exclude_silenced: Some(true),
        };
        let response = client.request(&request).await?;

        let settled = match &response {
            ApiResponse::NumberedLogs { .. } => cursor.settle(ReadMode::Numbered),
            _ => latch_event(cursor, &response),
        };
        let changed_mode = settled.is_some();
        if let Some(event) = settled {
            let _ = logs_tx.send(event).await;
        }
        if !cursor.is_legacy() {
            // A reply that changed the mode is dropped, as a reply with a new token is. The
            // next read starts with no cursor.
            if !changed_mode {
                if let Some(event) = follow_event(cursor, response) {
                    let _ = logs_tx.send(event).await;
                }
            }
            return Ok(());
        }
    }

    // Read the count, then the last lines by offset. Both come from the store's one order, so
    // the lines sit where offset pages put them.
    let count = match legacy_count(client.request(&legacy_count_request()).await?) {
        Ok(count) => count,
        Err(event) => {
            let _ = logs_tx.send(event).await;
            return Ok(());
        }
    };
    let response = client.request(&legacy_tail_request(count)).await?;
    let event = legacy_follow_event(cursor, count, response);
    let _ = logs_tx.send(event).await;
    Ok(())
}

/// Background task that handles async daemon communication.
async fn background_task(
    socket_path: PathBuf,
    poll_interval: Duration,
    mut command_rx: mpsc::Receiver<ClientCommand>,
    state_tx: mpsc::Sender<DaemonState>,
    logs_tx: mpsc::Sender<LogEvent>,
    connected: Arc<AtomicBool>,
    refusal: Arc<Mutex<Option<String>>>,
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
            let attempt = Client::connect(&socket_path).await;
            *refusal.lock().unwrap_or_else(PoisonError::into_inner) = attempt
                .as_ref()
                .err()
                .filter(|e| e.is_refusal())
                .map(ToString::to_string);

            match attempt {
                Ok(c) => {
                    tracing::debug!(socket = %socket_path.display(), "connected to daemon");
                    client = Some(c);
                    connected.store(true, Ordering::Relaxed);
                    reconnect_delay = Duration::from_millis(100);
                    // The daemon behind the socket may be another version. Each connection
                    // settles how it reads the logs.
                    cursor.mode = None;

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
                // Another user's server is not waited out. A later one on this path would be taken
                // up with nobody deciding to, so only a new TUI tries again.
                Err(e) if e.is_peer_refusal() => {
                    tracing::warn!(
                        socket = %socket_path.display(),
                        error = %e,
                        "another user serves the daemon socket, not retrying"
                    );
                    connected.store(false, Ordering::Relaxed);

                    // Commands are still taken, so the app does not queue them again each poll.
                    while command_rx.recv().await.is_some() {}
                    return;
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

                    // One follow read a tick in numbered mode: the newest lines after the
                    // cursor. A service that prints faster than this reads costs one request a
                    // tick. Legacy mode reads the count and then the tail, two requests.
                    tracing::trace!(
                        socket = %socket_path.display(),
                        request = "GetLogsByNumber",
                        name = "*",
                        after = cursor.cursor,
                        limit = FOLLOW_LIMIT,
                        legacy = cursor.is_legacy(),
                        "polling daemon logs"
                    );
                    if poll_logs(c, &mut cursor, &logs_tx).await.is_err() {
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
                exclude_silenced: Some(true),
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

        // A page can reach a connection before its first poll. An older daemon latches legacy
        // mode here too, and the page is dropped, since the app asks again by offset.
        if let Some(event) = latch_event(cursor, &response) {
            let _ = logs_tx.send(event).await;
            return Ok(());
        }

        if let Some(event) = page_event(cursor, key, epoch, response) {
            let _ = logs_tx.send(event).await;
        }

        return Ok(());
    }

    // An offset page answers on the log channel too
    if let ClientCommand::FetchOffsetPage {
        name,
        offset,
        limit,
        epoch,
    } = cmd
    {
        tracing::debug!(
            socket = %socket_path.display(),
            request = "GetLogs",
            name = %name,
            offset,
            limit,
            "requesting log page by offset from daemon"
        );
        let response = client
            .request(&ApiRequest::GetLogs {
                name: name.clone(),
                project: None,
                lines: None,
                offset: Some(offset),
                limit: Some(limit),
                search: None,
                exclude_silenced: Some(true),
            })
            .await
            .map_err(connection_error);
        let event = match response {
            Ok(response) => offset_page_event(cursor, name, offset, epoch, response),
            Err(error) => {
                if let Some(event) = offset_page_lost_event(cursor, name, offset, epoch, &error) {
                    let _ = logs_tx.send(event).await;
                }
                return Err(error);
            }
        };
        if let Some(event) = event {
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
        ClientCommand::FetchPage { .. } | ClientCommand::FetchOffsetPage { .. } => {
            unreachable!()
        }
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
            continued: false,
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
            command_name(&ClientCommand::FetchOffsetPage {
                name: "*".to_string(),
                offset: 0,
                limit: 1,
                epoch: 0,
            }),
            "GetLogs"
        );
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
            scanned_to: None,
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

    /// A reply with no line to show can still say the daemon scanned past silenced lines. The
    /// cursor moves there, so the next read does not scan them again.
    #[test]
    fn a_follow_reply_with_no_lines_moves_the_cursor_to_the_number_it_scanned_to() {
        let mut state = LogCursor::default();
        follow_event(&mut state, reply(Some("a"), &[4, 5, 6]));

        let mut response = reply(Some("a"), &[]);
        if let ApiResponse::NumberedLogs { scanned_to, .. } = &mut response {
            *scanned_to = Some(40);
        }
        let event = follow_event(&mut state, response);

        assert!(matches!(event, Some(LogEvent::Follow { ref lines, .. }) if lines.is_empty()));
        assert_eq!(state.cursor, Some(40));
    }

    #[test]
    fn a_scanned_number_behind_the_cursor_does_not_move_it_back() {
        let mut state = LogCursor::default();
        follow_event(&mut state, reply(Some("a"), &[4, 5, 6]));

        let mut response = reply(Some("a"), &[]);
        if let ApiResponse::NumberedLogs { scanned_to, .. } = &mut response {
            *scanned_to = Some(2);
        }
        follow_event(&mut state, response);

        assert_eq!(state.cursor, Some(6));
    }

    #[test]
    fn a_follow_reply_carries_its_skipped_and_dropped_counts() {
        let mut state = LogCursor::default();
        let mut response = reply(Some("a"), &[4, 5, 6]);
        if let ApiResponse::NumberedLogs {
            skipped, dropped, ..
        } = &mut response
        {
            *skipped = Some(7);
            *dropped = 3;
        }

        let event = follow_event(&mut state, response);

        assert!(matches!(
            event,
            Some(LogEvent::Follow {
                skipped: 7,
                dropped: 3,
                ..
            })
        ));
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

    // === Falling back against an older daemon ===

    /// What a daemon that predates the numbered request answers, from the server's own text.
    fn unknown_numbered_request() -> ApiResponse {
        ApiResponse::error(
            "invalid request: unknown variant `get_logs_by_number`, expected one of `status`, \
             `get_logs`",
        )
    }

    fn legacy_line(ts: u64, content: &str) -> zaz_daemon::LogLine {
        let mut line = zaz_daemon::LogLine::process("web", content);
        line.timestamp = ts;
        line
    }

    fn tail_reply(lines: Vec<zaz_daemon::LogLine>, total_count: usize) -> ApiResponse {
        ApiResponse::Logs {
            name: "*".to_string(),
            lines,
            total_count: Some(total_count),
            has_more: Some(false),
            offset: Some(0),
        }
    }

    #[test]
    fn the_unknown_variant_error_for_the_numbered_request_latches_legacy_mode() {
        let mut state = LogCursor::default();

        let event = latch_event(&mut state, &unknown_numbered_request());

        assert!(matches!(
            event,
            Some(LogEvent::ReadMode {
                mode: ReadMode::Legacy,
                reset: true
            })
        ));
        assert!(state.is_legacy());
    }

    #[test]
    fn a_connection_latches_once() {
        let mut state = LogCursor::default();
        assert!(latch_event(&mut state, &unknown_numbered_request()).is_some());

        // Another unknown-request error on the same connection latches nothing more.
        assert!(latch_event(&mut state, &unknown_numbered_request()).is_none());
    }

    #[test]
    fn a_reconnect_to_the_same_old_daemon_latches_again_without_a_reset() {
        let mut state = LogCursor::default();
        latch_event(&mut state, &unknown_numbered_request());
        state.legacy_ts = 500;
        let epoch = state.epoch;

        // The connection dropped. The next one settles again.
        state.mode = None;
        let event = latch_event(&mut state, &unknown_numbered_request());

        assert!(matches!(
            event,
            Some(LogEvent::ReadMode {
                mode: ReadMode::Legacy,
                reset: false
            })
        ));
        assert_eq!(state.epoch, epoch, "nothing reset");
        assert_eq!(state.legacy_ts, 500);
    }

    #[test]
    fn no_other_error_latches_legacy_mode() {
        let other_errors = [
            "log read failed: database is locked",
            "invalid request: unknown variant `get_env`, expected one of `status`",
            "invalid request: EOF while parsing a value",
            "unknown project 'api'",
            "not supported in workspace mode yet",
        ];
        for message in other_errors {
            let mut state = LogCursor::default();
            let response = ApiResponse::error(message);

            assert!(latch_event(&mut state, &response).is_none(), "{message}");
            assert_eq!(state.mode, None, "{message}");

            // The follow read shows the error, and the next tick reads by number again.
            let event = follow_event(&mut state, response);
            assert!(
                matches!(event, Some(LogEvent::FollowError(ref m)) if m == message),
                "{message}: {event:?}"
            );
        }
    }

    #[test]
    fn an_unknown_variant_error_after_the_connection_settled_is_shown() {
        let mut state = LogCursor::default();
        state.settle(ReadMode::Numbered);

        assert!(latch_event(&mut state, &unknown_numbered_request()).is_none());
        let event = follow_event(&mut state, unknown_numbered_request());

        assert!(matches!(event, Some(LogEvent::FollowError(_))), "{event:?}");
        assert!(!state.is_legacy());
    }

    #[test]
    fn a_numbered_connection_that_changes_nothing_sends_no_mode_event() {
        let mut state = LogCursor::default();

        assert!(state.settle(ReadMode::Numbered).is_none());
        assert_eq!(state.mode, Some(ReadMode::Numbered));
        assert_eq!(state.epoch, 0);
    }

    #[test]
    fn a_change_of_mode_resets_the_cursor_the_token_and_the_epoch() {
        let mut state = LogCursor::default();
        follow_event(&mut state, reply(Some("a"), &[4, 5, 6]));
        state.settle(ReadMode::Numbered);
        state.mode = None;

        let event = state.settle(ReadMode::Legacy);

        assert!(matches!(
            event,
            Some(LogEvent::ReadMode {
                mode: ReadMode::Legacy,
                reset: true
            })
        ));
        assert_eq!(state.cursor, None);
        assert_eq!(state.token, None);
        assert_eq!(state.epoch, 1);

        // The daemon was replaced by a newer one.
        state.legacy_ts = 900;
        state.mode = None;
        let event = state.settle(ReadMode::Numbered);

        assert!(matches!(
            event,
            Some(LogEvent::ReadMode {
                mode: ReadMode::Numbered,
                reset: true
            })
        ));
        assert_eq!(state.legacy_ts, 0);
        assert_eq!(state.epoch, 2);
    }

    #[test]
    fn an_offset_page_asked_before_a_mode_change_is_dropped() {
        let mut state = LogCursor::default();
        state.settle(ReadMode::Legacy);
        let page = || tail_reply(vec![legacy_line(1, "a")], 1);

        // Asked at epoch 0. The settle above reset, so epoch 1 is current.
        assert!(offset_page_event(&state, "web".to_string(), 0, 0, page()).is_none());
        let event = offset_page_event(&state, "web".to_string(), 0, 1, page());
        assert!(matches!(event, Some(LogEvent::OffsetPage { .. })));
    }

    #[test]
    fn the_legacy_follow_reads_the_count_and_then_the_last_500_by_offset() {
        let count = serde_json::to_value(legacy_count_request()).unwrap();
        assert_eq!(count["type"], "get_logs");
        assert_eq!(count["limit"], 0);
        assert!(count.get("offset").is_none());

        let tail = serde_json::to_value(legacy_tail_request(2600)).unwrap();
        assert_eq!(tail["offset"], 2100);
        assert_eq!(tail["limit"], 500);

        let short = serde_json::to_value(legacy_tail_request(40)).unwrap();
        assert_eq!(short["offset"], 0);
    }

    #[test]
    fn the_legacy_count_comes_from_the_reply_or_shows_the_error() {
        assert_eq!(legacy_count(tail_reply(Vec::new(), 12)).unwrap(), 12);

        let error = legacy_count(ApiResponse::error("log query failed: busy")).unwrap_err();
        assert!(matches!(error, LogEvent::FollowError(ref m) if m.contains("busy")));

        let unexpected = legacy_count(status_response()).unwrap_err();
        assert!(matches!(unexpected, LogEvent::FollowError(_)));
    }

    #[test]
    fn the_legacy_follow_sends_only_lines_newer_than_the_newest_timestamp_before() {
        let mut state = LogCursor::default();
        let first = tail_reply(vec![legacy_line(10, "a"), legacy_line(20, "b")], 2);
        let event = legacy_follow_event(&mut state, 2, first);
        assert!(matches!(
            event,
            LogEvent::LegacyFollow { ref lines, total_count: 2 } if lines.len() == 2
        ));
        assert_eq!(state.legacy_ts, 20);

        // A line stamped like the newest one is dropped. That is a loss legacy mode names.
        let second = tail_reply(
            vec![
                legacy_line(10, "a"),
                legacy_line(20, "b"),
                legacy_line(20, "same millisecond"),
                legacy_line(30, "c"),
            ],
            4,
        );
        let event = legacy_follow_event(&mut state, 4, second);
        match event {
            LogEvent::LegacyFollow { lines, total_count } => {
                assert_eq!(total_count, 4);
                assert_eq!(
                    lines.iter().map(|l| l.content.as_str()).collect::<Vec<_>>(),
                    ["c"]
                );
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(state.legacy_ts, 30);
    }

    #[test]
    fn the_legacy_total_is_the_first_reads_count_even_when_the_store_grew_since() {
        let mut state = LogCursor::default();
        // The tail was sized from a count of 1000. Three rows arrived before it was read.
        let tail = tail_reply(vec![legacy_line(10, "a")], 1003);

        let event = legacy_follow_event(&mut state, 1000, tail);

        assert!(matches!(
            event,
            LogEvent::LegacyFollow {
                total_count: 1000,
                ..
            }
        ));
    }

    #[test]
    fn a_legacy_tail_error_is_shown_and_keeps_the_timestamp() {
        let mut state = LogCursor {
            legacy_ts: 20,
            ..LogCursor::default()
        };

        let event =
            legacy_follow_event(&mut state, 9, ApiResponse::error("log query failed: busy"));

        assert!(matches!(event, LogEvent::FollowError(ref m) if m.contains("busy")));
        assert_eq!(state.legacy_ts, 20);
    }

    /// A socket that answers its first request with `response`.
    async fn answering_client(label: &str, response: ApiResponse) -> (Client, std::path::PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("zaz-tui-answer-{label}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("answer.sock");
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut line = String::new();
            let _ = tokio::io::BufReader::new(read).read_line(&mut line).await;
            let mut bytes = serde_json::to_vec(&response).unwrap();
            bytes.push(b'\n');
            write.write_all(&bytes).await.unwrap();
            // Keep the connection open until the test ends.
            std::future::pending::<()>().await;
        });
        let client = Client::connect(&path).await.unwrap();
        (client, dir)
    }

    #[tokio::test]
    async fn an_unknown_variant_answer_to_a_page_read_latches_legacy_mode_and_drops_the_page() {
        let (mut client, dir) = answering_client("latch", unknown_numbered_request()).await;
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

        assert!(result.is_ok());
        assert!(cursor.is_legacy());
        match logs_rx.try_recv() {
            Ok(LogEvent::ReadMode {
                mode: ReadMode::Legacy,
                ..
            }) => {}
            other => panic!("expected the legacy latch, got {other:?}"),
        }
        assert!(logs_rx.try_recv().is_err(), "the page is dropped");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn an_offset_page_read_answers_with_the_page_or_the_error() {
        let page = tail_reply(vec![legacy_line(1, "a")], 7);
        let (mut client, dir) = answering_client("offset", page).await;
        let mut cursor = LogCursor::default();
        let (state_tx, _state_rx) = mpsc::channel(4);
        let (logs_tx, mut logs_rx) = mpsc::channel(4);

        let command = || ClientCommand::FetchOffsetPage {
            name: "web".to_string(),
            offset: 400,
            limit: 200,
            epoch: 0,
        };
        handle_command(
            &mut client,
            command(),
            &mut cursor,
            &state_tx,
            &logs_tx,
            Path::new("/unused"),
        )
        .await
        .unwrap();

        match logs_rx.try_recv() {
            Ok(LogEvent::OffsetPage {
                name,
                offset,
                lines,
                total_count,
            }) => {
                assert_eq!(
                    (name.as_str(), offset, lines.len(), total_count),
                    ("web", 400, 1, 7)
                );
            }
            other => panic!("expected an offset page, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(dir);

        let event = offset_page_event(
            &cursor,
            "web".to_string(),
            400,
            0,
            ApiResponse::error("log query failed: busy"),
        );
        assert!(
            matches!(event, Some(LogEvent::OffsetPageError { offset: 400, ref message, .. }) if message.contains("busy"))
        );
    }
}
