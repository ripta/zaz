//! Log storage with async channel support.
//!
//! This module provides a testable log storage abstraction that:
//! - Receives logs from spawned tasks via an async channel
//! - Stores logs in per-process ring buffers
//! - Returns logs sorted by timestamp
//! - Supports pagination via the `LogStorage` trait
//!
//! The key invariant is: logs sent to the channel are available
//! via `get()` after calling `drain()`.

use crate::api::{LogLine, LogSource, NumberedLine};
use crate::error::LogStorageError;
use crate::log_storage::{
    page_anchors_at_before, LogQuery, LogQueryResult, LogStorage, LogStorageStats, NumberedPage,
    NumberedRead, NumberedReply,
};
use crate::log_storage_sqlite::{SqliteLogStorage, BUSY_TIMEOUT};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Default maximum log lines to keep per process.
const DEFAULT_MAX_LINES_PER_PROCESS: usize = 100_000;

/// Default memory limit (100 MB).
const DEFAULT_MEMORY_LIMIT: usize = 100 * 1024 * 1024;

/// How many lines wait for SQLite after a failed write. Past it the oldest pending lines are
/// dropped and counted. It is fixed, and holds whatever the memory limit is.
const BACKLOG_CAP: usize = 100_000;

/// How many bytes make a line a long one. Shorter lines may fill the whole channel.
const LONG_LINE_BYTES: usize = 4 * 1024;

/// How many lines may wait in the channel ahead of a long one. The channel is bounded in lines, and
/// that many long ones would hold tens of megabytes.
const CHANNEL_LONG_LINES: usize = 16;

/// The wait before the first retry of a failed write. Each failure in a row doubles it.
const RETRY_BACKOFF_MIN: Duration = Duration::from_millis(250);

/// The longest wait between retries of a failed write.
const RETRY_BACKOFF_MAX: Duration = Duration::from_secs(5);

/// How long a retry waits on a lock another connection holds. A retry runs on the daemon's loop,
/// so it waits far less than the connection's normal busy timeout.
const RETRY_BUSY_TIMEOUT: Duration = Duration::from_millis(25);

/// Log storage with channel-based ingestion.
///
/// Spawned tasks send logs via the channel sender. The main loop
/// must call `drain()` to move logs from the channel to the buffer
/// before they become visible via `get()`.
pub struct LogStore {
    /// Per-process log ring buffers. Each line carries the number the store gave it, which the
    /// memory backend answers reads by. With SQLite attached the number only orders lines whose
    /// timestamps tie.
    buffers: HashMap<String, ProcessBuffer>,

    /// The number the next accepted line gets. Starts at 1 each run.
    next_number: u64,

    /// Names this run of the store, as 32 hex digits. Made when the store is built.
    token: String,

    /// Lines SQLite has not accepted yet, oldest first. Newer batches queue behind them, so
    /// SQLite assigns ids in the order the store accepted the lines.
    backlog: VecDeque<LogLine>,

    /// The most lines the backlog holds.
    backlog_cap: usize,

    /// Lines dropped from the backlog, past its cap or because SQLite rejected them on their own.
    /// Kept until the store is rebuilt.
    dropped_lines: u64,

    /// Why the last write attempt failed. Set while the backlog is non-empty.
    write_failure: Option<String>,

    /// Failed write attempts in a row.
    write_failures: u32,

    /// Whether this run of failures has already warned about the cap.
    cap_warned: bool,

    /// The earliest instant the next write attempt may run, while writes are failing.
    retry_at: Option<Instant>,

    /// Channel receiver for logs from spawned tasks.
    rx: mpsc::Receiver<LogLine>,

    /// Channel sender (cloned for spawned tasks).
    tx: mpsc::Sender<LogLine>,

    /// Maximum lines per process.
    max_lines_per_process: usize,

    /// Memory limit in bytes (for global eviction).
    memory_limit: Option<usize>,

    /// Estimated current memory usage in bytes.
    estimated_memory: usize,

    /// Callback for verbose output (optional).
    #[allow(clippy::type_complexity)]
    verbose_callback: Option<Box<dyn Fn(&LogLine) + Send>>,

    /// Optional persistent SQLite backend. When attached, drained batches are also written through
    /// to disk and historical queries route to SQLite; the hot buffer continues to back the simple
    /// `get(name, limit)` recent-tail path so the live UI stays responsive even when the disk
    /// backend is slow or degraded.
    sqlite: Option<Box<SqliteLogStorage>>,

    /// Wall-clock instant the persistent retention sweep last ran.
    /// `push_batch` and the periodic tick share this gate so the tick
    /// short-circuits when an after-batch sweep already covered the
    /// window.
    last_retention_at: Option<Instant>,
}

impl LogStore {
    /// Create a new log store with default settings.
    pub fn new() -> Self {
        Self::with_capacity(1024)
    }

    /// Create a new log store with specified channel capacity.
    pub fn with_capacity(capacity: usize) -> Self {
        let (tx, rx) = mpsc::channel(capacity);

        Self {
            buffers: HashMap::new(),
            next_number: 1,
            token: new_store_token(),
            backlog: VecDeque::new(),
            backlog_cap: BACKLOG_CAP,
            dropped_lines: 0,
            write_failure: None,
            write_failures: 0,
            cap_warned: false,
            retry_at: None,
            rx,
            tx,
            max_lines_per_process: DEFAULT_MAX_LINES_PER_PROCESS,
            memory_limit: Some(DEFAULT_MEMORY_LIMIT),
            estimated_memory: 0,
            verbose_callback: None,
            sqlite: None,
            last_retention_at: None,
        }
    }

    /// Attach a SQLite backend. When attached, drained batches are
    /// also written through to disk, historical queries route to
    /// SQLite, and `clear` / `clear_process` / `flush_now` /
    /// `enforce_retention` propagate to both backends.
    pub fn with_sqlite(mut self, storage: SqliteLogStorage) -> Self {
        self.sqlite = Some(Box::new(storage));
        self
    }

    /// Set a callback for verbose output.
    pub fn with_verbose_callback<F>(mut self, callback: F) -> Self
    where
        F: Fn(&LogLine) + Send + 'static,
    {
        self.verbose_callback = Some(Box::new(callback));
        self
    }

    /// Set maximum lines per process (builder pattern).
    pub fn with_max_lines_per_process(mut self, max: usize) -> Self {
        self.max_lines_per_process = max;
        self
    }

    /// Set memory limit in bytes (builder pattern).
    pub fn with_memory_limit(mut self, bytes: usize) -> Self {
        self.memory_limit = Some(bytes);
        self
    }

    /// Get a sender for spawned tasks to submit logs.
    pub fn sender(&self) -> mpsc::Sender<LogLine> {
        self.tx.clone()
    }

    /// Drain logs from the channel into the buffer.
    ///
    /// This MUST be called before `get()` to ensure logs from
    /// spawned tasks are visible. Call this:
    /// - Before handling any API request
    /// - Periodically in the main loop
    ///
    /// The drained lines are written through `push_batch` so persistent
    /// backends can commit the residual set inside a single transaction.
    ///
    /// With nothing to drain, this still retries a batch SQLite refused earlier, once its backoff
    /// has passed. The daemon's tick calls it, so a retry needs no new output.
    pub fn drain(&mut self) -> Result<(), LogStorageError> {
        self.drain_at(Instant::now())
    }

    fn drain_at(&mut self, now: Instant) -> Result<(), LogStorageError> {
        let mut batch = Vec::new();
        while let Ok(log) = self.rx.try_recv() {
            batch.push(log);
        }
        if batch.is_empty() {
            return self.write_backlog(now, false);
        }
        self.push_batch_at(batch, now)
    }

    /// Drain the channel and run the shutdown-time flush hook.
    ///
    /// This is the contract invoked from `Engine::shutdown` so persistent
    /// backends can commit and checkpoint before exit. The memory backend's
    /// `flush_now` is a no-op.
    ///
    /// The last write attempt ignores the retry backoff. Lines SQLite still refuses are lost
    /// when the daemon exits, so the count is logged.
    pub fn drain_and_flush_now(&mut self) -> Result<(), LogStorageError> {
        let mut batch = Vec::new();
        while let Ok(log) = self.rx.try_recv() {
            batch.push(log);
        }
        let now = Instant::now();
        let drained = if batch.is_empty() {
            self.write_backlog(now, true)
        } else {
            self.push_batch_forced(batch, now)
        };
        if !self.backlog.is_empty() {
            tracing::warn!(
                "shutting down with {} log lines that SQLite did not accept, which are lost",
                self.backlog.len()
            );
        }
        let flushed = self.flush_now();
        drained.and(flushed)
    }

    /// Run the persistent retention sweep if `cadence` has elapsed since
    /// the last run.
    ///
    /// The after-batch path inside [`push_batch`] also bumps the gate,
    /// so an active daemon under steady writes never re-runs retention
    /// here. The tick exists to keep the budget honest during quiet
    /// periods, and is a no-op when no SQLite backend is attached.
    pub fn maybe_enforce_retention_tick(
        &mut self,
        cadence: Duration,
    ) -> Result<(), LogStorageError> {
        if self.sqlite.is_none() {
            return Ok(());
        }
        let now = Instant::now();
        let due = match self.last_retention_at {
            Some(last) => now.duration_since(last) >= cadence,
            None => true,
        };
        if !due {
            return Ok(());
        }
        self.enforce_retention()?;
        self.last_retention_at = Some(now);
        Ok(())
    }

    /// Internal push that handles storage and trimming.
    fn push_internal(&mut self, log: LogLine) {
        // Verbose callback
        if let Some(ref callback) = self.verbose_callback {
            if log.source == LogSource::Process {
                callback(&log);
            }
        }

        // Track memory before adding
        let log_size = Self::estimate_log_size(&log);
        self.estimated_memory += log_size;

        // Number the line as the store accepts it, under the store's lock.
        let number = self.next_number;
        self.next_number += 1;

        // Store in per-process buffer
        let buffer = self.buffers.entry(log.process.clone()).or_default();
        buffer.push_back(NumberedLine { number, line: log });

        // Per-process eviction: trim to max size
        while buffer.len() > self.max_lines_per_process {
            if let Some(evicted) = buffer.pop_front() {
                self.estimated_memory = self
                    .estimated_memory
                    .saturating_sub(Self::estimate_log_size(&evicted.line));
            }
        }

        // Global memory eviction
        self.maybe_evict_for_memory();
    }

    /// Estimate the memory size of a log line in bytes.
    pub(crate) fn estimate_log_size(log: &LogLine) -> usize {
        std::mem::size_of::<LogLine>()
            + log.process.len()
            + log.content.len()
            + log.group.as_ref().map(|s| s.len()).unwrap_or(0)
    }

    /// Evict logs if memory limit is exceeded.
    ///
    /// Uses a fair eviction strategy: removes oldest logs from the processes that take the most
    /// memory until it is under the target threshold. A process with a few huge lines then loses
    /// its own, and not the history of the others.
    fn maybe_evict_for_memory(&mut self) {
        let Some(limit) = self.memory_limit else {
            return;
        };

        // Eviction threshold: 90% of limit
        let threshold = (limit as f64 * 0.9) as usize;
        // Target: 80% of limit
        let target = (limit as f64 * 0.8) as usize;

        if self.estimated_memory <= threshold {
            return;
        }

        // Evict from the processes that take the most memory until under target
        while self.estimated_memory > target {
            // Find the process that takes the most
            let max_process = self
                .buffers
                .iter()
                .filter(|(_, buf)| !buf.is_empty())
                .max_by_key(|(_, buf)| buf.bytes)
                .map(|(name, _)| name.clone());

            let Some(process_name) = max_process else {
                break; // All buffers empty
            };

            // Evict oldest log from that process
            if let Some(buffer) = self.buffers.get_mut(&process_name) {
                if let Some(evicted) = buffer.pop_front() {
                    self.estimated_memory = self
                        .estimated_memory
                        .saturating_sub(Self::estimate_log_size(&evicted.line));
                } else {
                    break;
                }
            } else {
                break;
            }
        }
    }

    /// Get all logs sorted by timestamp, with ties broken by number (internal helper).
    fn get_all_internal(&self, limit: Option<usize>, exclude_silenced: bool) -> Vec<LogLine> {
        let mut all: Vec<&NumberedLine> = self
            .buffers
            .values()
            .flat_map(|buf| buf.iter())
            .filter(|l| !(exclude_silenced && l.line.silenced))
            .collect();

        all.sort_by_key(|l| (l.line.timestamp, l.number));
        let all: Vec<LogLine> = all.into_iter().map(|l| l.line.clone()).collect();

        match limit {
            Some(n) => all
                .into_iter()
                .rev()
                .take(n)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect(),
            None => all,
        }
    }

    /// Get logs for a specific process (internal helper).
    fn get_process_internal(
        &self,
        name: &str,
        limit: Option<usize>,
        exclude_silenced: bool,
    ) -> Vec<LogLine> {
        self.buffers
            .get(name)
            .map(|buf| {
                let iter = buf
                    .iter()
                    .filter(|l| !(exclude_silenced && l.line.silenced))
                    .map(|l| l.line.clone());
                match limit {
                    Some(n) => iter
                        .rev()
                        .take(n)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect(),
                    None => iter.collect(),
                }
            })
            .unwrap_or_default()
    }

    /// Query logs with filtering support (internal helper).
    fn query_internal(&self, query: &LogQuery) -> (Vec<LogLine>, usize) {
        // Get base logs
        let mut logs = if query.is_all_processes() {
            self.get_all_internal(None, query.exclude_silenced)
        } else {
            self.get_process_internal(query.effective_process(), None, query.exclude_silenced)
        };

        // Apply group filter
        if let Some(ref group) = query.group {
            logs.retain(|l| l.group.as_ref() == Some(group));
        }

        // Apply timestamp filters
        if let Some(since) = query.since {
            logs.retain(|l| l.timestamp >= since);
        }
        if let Some(until) = query.until {
            logs.retain(|l| l.timestamp <= until);
        }

        // Apply search filter (case-insensitive)
        if let Some(ref search) = query.search {
            let search_lower = search.to_lowercase();
            logs.retain(|l| l.content.to_lowercase().contains(&search_lower));
        }

        let len = logs.len();
        (logs, len)
    }
}

impl Default for LogStore {
    fn default() -> Self {
        Self::new()
    }
}

/// The sending half of a [`SharedLogStore`]'s channel.
///
/// The channel is bounded, and the store is normally drained by one loop. That loop can be the
/// very one awaiting a send, such as a cleanup hook that prints more than the channel holds, or a
/// shutdown that waits on a stop hook. A send that finds the channel full therefore drains the
/// store itself and then retries, so a send makes progress whoever else is reading.
///
/// The sender holds the store weakly. A reader thread on a living child must not keep the store
/// and its database handle open after the engine is gone, and a send then fails.
#[derive(Clone)]
pub struct LogSender {
    tx: mpsc::Sender<LogLine>,
    store: std::sync::Weak<Mutex<LogStore>>,
}

impl LogSender {
    /// Send a line, draining the store whenever the channel is full.
    ///
    /// Fails only when the store is gone, which hands the line back.
    pub async fn send(&self, line: LogLine) -> Result<(), mpsc::error::SendError<LogLine>> {
        let mut line = line;

        loop {
            match self.offer(line) {
                Ok(sent) => return sent,
                Err(returned) => line = returned,
            }

            tokio::task::yield_now().await;
        }
    }

    /// Send a line from a thread outside the runtime, draining the store whenever the channel is
    /// full.
    pub fn blocking_send(&self, line: LogLine) -> Result<(), mpsc::error::SendError<LogLine>> {
        let mut line = line;

        loop {
            match self.offer(line) {
                Ok(sent) => return sent,
                Err(returned) => line = returned,
            }

            std::thread::yield_now();
        }
    }

    /// Write a line straight to the store, behind the lines already in the channel.
    ///
    /// It never waits, so a caller whose future may be dropped has no await here to be cut at. The
    /// line is lost when the store is gone, as nobody is left to read it.
    pub fn write(&self, line: LogLine) {
        let Some(store) = self.store.upgrade() else {
            return;
        };

        if let Err(error) = SharedLogStore(store).drain_and_push(line) {
            tracing::warn!(error = %error, "failed to write a log line to the store");
        }
    }

    /// One attempt to send. A full channel is drained and the line handed back to try again.
    ///
    /// For a long line the channel is full sooner, so that long lines cannot pile up in it.
    fn offer(&self, line: LogLine) -> Result<Result<(), mpsc::error::SendError<LogLine>>, LogLine> {
        let waiting = self.tx.max_capacity() - self.tx.capacity();
        let sent = if line.content.len() >= LONG_LINE_BYTES && waiting >= CHANNEL_LONG_LINES {
            Err(mpsc::error::TrySendError::Full(line))
        } else {
            self.tx.try_send(line)
        };

        match sent {
            Ok(()) => Ok(Ok(())),
            Err(mpsc::error::TrySendError::Closed(line)) => Ok(Err(mpsc::error::SendError(line))),
            Err(mpsc::error::TrySendError::Full(line)) => {
                let Some(store) = self.store.upgrade() else {
                    return Ok(Err(mpsc::error::SendError(line)));
                };

                if let Err(error) = SharedLogStore(store).drain() {
                    tracing::warn!(error = %error, "failed to drain a full log channel");
                }

                Err(line)
            }
        }
    }
}

/// A log store that the engine and the daemon host both hold.
///
/// The engine is borrowed for the whole of a reload or startup apply. The host answers log
/// requests during that time through its own handle, so logs never go dark while an apply runs.
/// Every method takes the lock for one synchronous call and never holds it across an await.
#[derive(Clone)]
pub struct SharedLogStore(Arc<Mutex<LogStore>>);

impl SharedLogStore {
    /// Share `store`.
    pub fn new(store: LogStore) -> Self {
        Self(Arc::new(Mutex::new(store)))
    }

    fn lock(&self) -> MutexGuard<'_, LogStore> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Get a sender for spawned tasks to submit logs.
    pub fn sender(&self) -> LogSender {
        LogSender {
            tx: self.lock().sender(),
            store: Arc::downgrade(&self.0),
        }
    }

    /// Drain logs from the channel into the buffer.
    pub fn drain(&self) -> Result<(), LogStorageError> {
        self.lock().drain()
    }

    /// Drain the channel and run the shutdown-time flush hook.
    pub fn drain_and_flush_now(&self) -> Result<(), LogStorageError> {
        self.lock().drain_and_flush_now()
    }

    /// Run the persistent retention sweep if `cadence` has elapsed.
    pub fn maybe_enforce_retention_tick(&self, cadence: Duration) -> Result<(), LogStorageError> {
        self.lock().maybe_enforce_retention_tick(cadence)
    }

    /// Add a log line to storage.
    pub fn push(&self, log: LogLine) -> Result<(), LogStorageError> {
        self.lock().push(log)
    }

    /// Add a log line to storage, behind the lines already in the channel.
    fn drain_and_push(&self, log: LogLine) -> Result<(), LogStorageError> {
        let mut store = self.lock();
        let drained = store.drain();

        store.push(log).and(drained)
    }

    /// Get stored logs for a process, or for all of them with `*`.
    pub fn get(&self, name: &str, limit: Option<usize>) -> Result<Vec<LogLine>, LogStorageError> {
        self.lock().get(name, limit)
    }

    /// Get the newest `limit` stored lines for a process, or for all of them with `*`, leaving
    /// silenced lines out before the limit applies.
    pub fn get_excluding_silenced(
        &self,
        name: &str,
        limit: Option<usize>,
    ) -> Result<Vec<LogLine>, LogStorageError> {
        Ok(self.lock().get_with(name, limit, true))
    }

    /// Query logs with pagination and filtering.
    pub fn query(&self, query: LogQuery) -> Result<LogQueryResult, LogStorageError> {
        self.lock().query(query)
    }

    /// Read lines by number.
    pub fn read_numbered(&self, read: &NumberedRead) -> Result<NumberedReply, LogStorageError> {
        self.lock().read_numbered(read)
    }
}

impl LogStore {
    /// The simple recent-tail path, with silenced lines left out before the limit when asked.
    ///
    /// The hot buffer is the source for this path, which keeps the immediate post-restart view
    /// aligned with what the live UI just saw. Historical reads beyond the hot buffer's window go
    /// through `query`.
    fn get_with(&self, name: &str, limit: Option<usize>, exclude_silenced: bool) -> Vec<LogLine> {
        if name == "*" {
            self.get_all_internal(limit, exclude_silenced)
        } else {
            self.get_process_internal(name, limit, exclude_silenced)
        }
    }

    /// Accept a batch at `now`.
    ///
    /// The hot buffer is authoritative for the live path and recent-tail, so it always lands
    /// first. Then the batch joins the backlog behind any lines SQLite refused earlier, and the
    /// backlog is written in order. A failed write keeps the lines for a later retry, and the
    /// error reaches the caller.
    fn push_batch_at(&mut self, logs: Vec<LogLine>, now: Instant) -> Result<(), LogStorageError> {
        self.accept(logs);
        let written = self.write_backlog(now, false);
        self.enforce_backlog_cap();
        written
    }

    /// Like [`push_batch_at`](Self::push_batch_at), but the write ignores the retry backoff.
    fn push_batch_forced(
        &mut self,
        logs: Vec<LogLine>,
        now: Instant,
    ) -> Result<(), LogStorageError> {
        self.accept(logs);
        let written = self.write_backlog(now, true);
        self.enforce_backlog_cap();
        written
    }

    /// Put a batch in the hot buffer, and queue it for SQLite when one is attached.
    fn accept(&mut self, logs: Vec<LogLine>) {
        let persisted = self.sqlite.is_some().then(|| logs.clone());
        for log in logs {
            self.push_internal(log);
        }
        if let Some(persisted) = persisted {
            self.backlog.extend(persisted);
        }
    }

    /// Write the backlog to SQLite in order, unless a failed write is still backing off at `now`.
    ///
    /// `force` ignores the backoff. A failure keeps the lines and widens the backoff. A line the
    /// database rejects for its own content is dropped and counted, and the rest are written. A
    /// retention failure after a committed insert returns its error, and leaves the committed
    /// lines out of the backlog.
    fn write_backlog(&mut self, now: Instant, force: bool) -> Result<(), LogStorageError> {
        if self.backlog.is_empty() {
            return Ok(());
        }
        let Some(sqlite) = self.sqlite.as_mut() else {
            return Ok(());
        };
        if !force && self.retry_at.is_some_and(|at| now < at) {
            return Ok(());
        }

        // The first attempt waits out a lock as long as the connection allows. A retry runs on the
        // daemon's loop every few ticks, so it waits briefly.
        if self.write_failures > 0 {
            let timeout = if force {
                BUSY_TIMEOUT
            } else {
                RETRY_BUSY_TIMEOUT
            };
            let _ = sqlite.set_busy_timeout(timeout);
        }

        let outcome = loop {
            let lines = self.backlog.make_contiguous();
            match sqlite.insert_lines(lines) {
                Ok(()) => break Ok(()),
                Err(failure) => match failure.bad_line {
                    Some(index) => {
                        if let Some(dropped) = self.backlog.remove(index) {
                            self.dropped_lines += 1;
                            tracing::warn!(
                                line_process = %dropped.process,
                                error = %failure.error,
                                "dropped a log line that SQLite rejects on its own"
                            );
                        }
                        if self.backlog.is_empty() {
                            break Ok(());
                        }
                    }
                    None => break Err(failure.error),
                },
            }
        };

        match outcome {
            Ok(()) => {
                self.backlog.clear();
                if self.write_failures > 0 {
                    let _ = sqlite.set_busy_timeout(BUSY_TIMEOUT);
                }
                self.write_failure = None;
                self.write_failures = 0;
                self.retry_at = None;
                self.cap_warned = false;
                // Retention sweeps directly after the batch so the persisted
                // row count and on-disk size stay near the configured budget
                // without waiting for the periodic tick. The sweep is cheap
                // when nothing needs trimming.
                sqlite.enforce_retention()?;
                self.last_retention_at = Some(Instant::now());
                Ok(())
            }
            Err(error) => {
                self.write_failures = self.write_failures.saturating_add(1);
                self.retry_at = Some(now + retry_backoff(self.write_failures));
                self.write_failure = Some(error.to_string());
                Err(error)
            }
        }
    }

    /// Drop the oldest pending lines past the cap, and count them.
    ///
    /// The cap is a line count, and also the memory limit when one is set, counted the way the hot
    /// buffer counts its lines. The readers split lines past 64 KiB, but the line count alone
    /// would still let that many of them hold gigabytes. This runs after a batch joins
    /// the backlog, so a batch that SQLite accepts is never trimmed.
    fn enforce_backlog_cap(&mut self) {
        let mut excess = self.backlog.len().saturating_sub(self.backlog_cap);
        if let Some(limit) = self.memory_limit {
            let mut bytes: usize = self
                .backlog
                .iter()
                .skip(excess)
                .map(Self::estimate_log_size)
                .sum();
            while bytes > limit && excess < self.backlog.len() {
                bytes -= Self::estimate_log_size(&self.backlog[excess]);
                excess += 1;
            }
        }
        if excess == 0 {
            return;
        }
        self.backlog.drain(..excess);
        self.dropped_lines += excess as u64;

        // Every later batch drops more while SQLite stays down, so the warning speaks once per
        // run of failures.
        if !self.cap_warned {
            self.cap_warned = true;
            tracing::warn!(
                dropped = excess,
                "dropping the oldest log lines waiting for SQLite, which is past the backlog cap"
            );
        }
    }

    /// Answer a read by number.
    ///
    /// With SQLite attached the read answers from SQLite, and fails while SQLite does or while
    /// lines wait to be written. Otherwise it answers from the hot buffers.
    pub fn read_numbered(&self, read: &NumberedRead) -> Result<NumberedReply, LogStorageError> {
        let page = match self.sqlite.as_ref() {
            Some(sqlite) => {
                if !self.backlog.is_empty() {
                    return Err(LogStorageError::Backlog {
                        pending: self.backlog.len(),
                        cause: self
                            .write_failure
                            .clone()
                            .unwrap_or_else(|| "a write has not been retried yet".to_string()),
                    });
                }
                sqlite.read_numbered(read)?
            }
            None => self.read_numbered_from_memory(read),
        };

        Ok(NumberedReply {
            page,
            token: self.token.clone(),
            dropped: self.dropped_lines,
        })
    }

    /// The hot buffers' answer to a read by number, for the memory backend.
    fn read_numbered_from_memory(&self, read: &NumberedRead) -> NumberedPage {
        match read {
            NumberedRead::Follow {
                after,
                limit,
                exclude_silenced,
            } => {
                let low = after.unwrap_or(0);
                let (lines, newer) =
                    self.take_numbered(None, low, u64::MAX, *limit, true, *exclude_silenced);

                // The lines, the count, and the highest number all come from this one borrow of
                // the store. A line pushed meanwhile cannot fall between them, so `scanned_to`
                // never passes an unmarked line the reply left out of both.
                let scanned_to = exclude_silenced
                    .then(|| self.next_number - 1)
                    .filter(|top| *top > lines.last().map_or(low, |last| last.number));
                let count = newer - lines.len();
                NumberedPage {
                    count,
                    lines,
                    scanned_to,
                }
            }
            NumberedRead::Page {
                process,
                after,
                before,
                limit,
                exclude_silenced,
            } => {
                let low = after.unwrap_or(0);
                let high = before.unwrap_or(u64::MAX);
                let newest = page_anchors_at_before(*after, *before);
                let (lines, _) = self.take_numbered(
                    process.as_deref(),
                    low,
                    high,
                    *limit,
                    newest,
                    *exclude_silenced,
                );

                // Rows before the page: those below its first line, or at or below `after` for an
                // empty page.
                let rows_before = match lines.first() {
                    Some(first) => {
                        self.count_numbered(process.as_deref(), *exclude_silenced, |n| {
                            n < first.number
                        })
                    }
                    None => {
                        self.count_numbered(process.as_deref(), *exclude_silenced, |n| n <= low)
                    }
                };
                NumberedPage {
                    lines,
                    count: rows_before,
                    scanned_to: None,
                }
            }
        }
    }

    /// Up to `limit` buffered lines of `process` (every process for `None`) numbered above `low`
    /// and below `high`, lowest number first, with how many lines the range holds in all.
    ///
    /// The lines are the highest-numbered ones in the range with `newest`, and the lowest-numbered
    /// ones otherwise. Each buffer holds its lines in number order, so a search finds its slice of
    /// the range and a merge across buffers stops at `limit`. Only the lines returned are cloned,
    /// since this runs under the lock that every drain and push waits on.
    ///
    /// With `exclude_silenced`, marked lines neither count toward the range nor toward `limit`.
    /// The range's count comes from each buffer's running count of unmarked lines. The merge steps
    /// over a marked line without spending the limit, and does not touch the lines it never
    /// reaches.
    fn take_numbered(
        &self,
        process: Option<&str>,
        low: u64,
        high: u64,
        limit: usize,
        newest: bool,
        exclude_silenced: bool,
    ) -> (Vec<NumberedLine>, usize) {
        use std::collections::BinaryHeap;

        let mut in_range = 0;
        let mut slices = Vec::new();
        for buffer in self.buffers_for(process) {
            let start = buffer.partition_point(|l| l.number <= low);
            let end = buffer.partition_point(|l| l.number < high).max(start);
            in_range += if exclude_silenced {
                buffer.unmarked_in(start, end)
            } else {
                end - start
            };
            slices.push(buffer.range(start..end));
        }

        // The heap holds each slice's next line by a key that puts the wanted end on top. Numbers
        // are unique, so no two keys tie.
        let key = |number: u64| if newest { number } else { u64::MAX - number };
        let mut heads: Vec<Option<&NumberedLine>> = Vec::with_capacity(slices.len());
        let mut heap = BinaryHeap::new();
        for (index, slice) in slices.iter_mut().enumerate() {
            let head = next_wanted(slice, newest, exclude_silenced);
            if let Some(line) = head {
                heap.push((key(line.number), index));
            }
            heads.push(head);
        }

        let mut lines = Vec::with_capacity(limit.min(in_range));
        while lines.len() < limit {
            let Some((_, index)) = heap.pop() else {
                break;
            };
            let Some(taken) = heads[index].take() else {
                break;
            };
            lines.push(taken.clone());

            let next = next_wanted(&mut slices[index], newest, exclude_silenced);
            if let Some(line) = next {
                heap.push((key(line.number), index));
            }
            heads[index] = next;
        }
        if newest {
            lines.reverse();
        }

        (lines, in_range)
    }

    /// How many buffered lines of `process` (every process for `None`) have a number `keep`
    /// accepts, where `keep` accepts a prefix of the numbers. With `exclude_silenced`, only
    /// unmarked lines count.
    fn count_numbered(
        &self,
        process: Option<&str>,
        exclude_silenced: bool,
        keep: impl Fn(u64) -> bool,
    ) -> usize {
        self.buffers_for(process)
            .map(|buffer| {
                let end = buffer.partition_point(|l| keep(l.number));
                if exclude_silenced {
                    buffer.unmarked_in(0, end)
                } else {
                    end
                }
            })
            .sum()
    }

    fn buffers_for<'a>(
        &'a self,
        process: Option<&'a str>,
    ) -> impl Iterator<Item = &'a ProcessBuffer> + 'a {
        self.buffers
            .iter()
            .filter(move |(name, _)| match process {
                Some(wanted) => wanted == name.as_str(),
                None => true,
            })
            .map(|(_, buffer)| buffer)
    }
}

/// One process's hot buffer, with a running count of the lines that are not silenced.
///
/// The buffer is still ordered by number, but `partition_point` positions no longer equal counts
/// of unmarked lines, because marked lines sit among them.
///
/// Reads that leave marked lines out need the count of unmarked lines in a range. They must not
/// scan the range to get it, since they run under the lock that ingest waits on.
///
/// Each line therefore records how many unmarked lines the buffer has taken in up to and
/// including it. Evicting from the front keeps the other lines' counts valid.
#[derive(Default)]
struct ProcessBuffer {
    lines: VecDeque<NumberedLine>,

    /// For each line in `lines`, the unmarked lines taken in so far, itself included.
    unmarked_through: VecDeque<u64>,

    /// The count at the line evicted last, which is the count before the first line held.
    unmarked_evicted: u64,

    /// The estimated size of the lines held.
    bytes: usize,
}

impl ProcessBuffer {
    fn len(&self) -> usize {
        self.lines.len()
    }

    fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    fn iter(&self) -> std::collections::vec_deque::Iter<'_, NumberedLine> {
        self.lines.iter()
    }

    fn range(
        &self,
        range: std::ops::Range<usize>,
    ) -> std::collections::vec_deque::Iter<'_, NumberedLine> {
        self.lines.range(range)
    }

    fn partition_point(&self, keep: impl FnMut(&NumberedLine) -> bool) -> usize {
        self.lines.partition_point(keep)
    }

    fn push_back(&mut self, line: NumberedLine) {
        let before = self
            .unmarked_through
            .back()
            .copied()
            .unwrap_or(self.unmarked_evicted);
        let through = before + u64::from(!line.line.silenced);
        self.bytes += LogStore::estimate_log_size(&line.line);
        self.lines.push_back(line);
        self.unmarked_through.push_back(through);
    }

    fn pop_front(&mut self) -> Option<NumberedLine> {
        let line = self.lines.pop_front()?;
        if let Some(through) = self.unmarked_through.pop_front() {
            self.unmarked_evicted = through;
        }
        self.bytes -= LogStore::estimate_log_size(&line.line);
        Some(line)
    }

    /// The unmarked lines among those at positions `start..end`.
    fn unmarked_in(&self, start: usize, end: usize) -> usize {
        let before = |index: usize| match index {
            0 => self.unmarked_evicted,
            index => self.unmarked_through[index - 1],
        };
        (before(end) - before(start)) as usize
    }
}

/// The next line from the wanted end of `slice`, stepping over silenced lines when they are left
/// out.
fn next_wanted<'a>(
    slice: &mut std::collections::vec_deque::Iter<'a, NumberedLine>,
    newest: bool,
    exclude_silenced: bool,
) -> Option<&'a NumberedLine> {
    loop {
        let line = if newest {
            slice.next_back()
        } else {
            slice.next()
        }?;

        if !(exclude_silenced && line.line.silenced) {
            return Some(line);
        }
    }
}

/// The wait before the retry that follows `failures` failed writes in a row.
fn retry_backoff(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1).min(16);
    RETRY_BACKOFF_MIN
        .saturating_mul(1 << doublings)
        .min(RETRY_BACKOFF_MAX)
}

/// A fresh token for a store: 128 random bits as 32 hex digits.
///
/// The system's random source supplies the bits. When it fails, the bits come from the clock, the
/// process id, and a counter, hashed together, which still differ between two runs.
fn new_store_token() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static FALLBACK: AtomicU64 = AtomicU64::new(0);

    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let mut hasher = Sha256::new();
        hasher.update(nanos.to_le_bytes());
        hasher.update(std::process::id().to_le_bytes());
        hasher.update(FALLBACK.fetch_add(1, Ordering::Relaxed).to_le_bytes());
        bytes.copy_from_slice(&hasher.finalize()[..16]);
    }

    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl LogStorage for LogStore {
    fn push(&mut self, log: LogLine) -> Result<(), LogStorageError> {
        // Mirror the batched path so the SQLite side gets the same
        // single-insert transaction shape even when callers push one
        // line at a time.
        self.push_batch(vec![log])
    }

    fn push_batch(&mut self, logs: Vec<LogLine>) -> Result<(), LogStorageError> {
        self.push_batch_at(logs, Instant::now())
    }

    fn get(&self, name: &str, limit: Option<usize>) -> Result<Vec<LogLine>, LogStorageError> {
        Ok(self.get_with(name, limit, false))
    }

    fn query(&self, query: LogQuery) -> Result<LogQueryResult, LogStorageError> {
        if let Some(sqlite) = self.sqlite.as_ref() {
            return sqlite.query(query);
        }

        let (logs, _) = self.query_internal(&query);
        let total_count = logs.len();

        // Apply pagination
        let offset = query.offset.unwrap_or(0);
        let paginated: Vec<LogLine> = match query.limit {
            Some(limit) => logs.into_iter().skip(offset).take(limit).collect(),
            None => logs.into_iter().skip(offset).collect(),
        };

        let has_more = offset + paginated.len() < total_count;

        Ok(LogQueryResult {
            logs: paginated,
            total_count,
            has_more,
            offset,
        })
    }

    fn stats(&self) -> Result<LogStorageStats, LogStorageError> {
        if let Some(sqlite) = self.sqlite.as_ref() {
            // Persistent aggregates win for total_lines / process_count /
            // oldest / newest because the hot buffer only holds a recent
            // slice. Memory pressure fields stay sourced from the hot
            // buffer since the operator tunes them there.
            let persisted = sqlite.stats()?;
            return Ok(LogStorageStats {
                total_lines: persisted.total_lines,
                process_count: persisted.process_count,
                memory_bytes: self.estimated_memory,
                oldest_timestamp: persisted.oldest_timestamp,
                newest_timestamp: persisted.newest_timestamp,
                memory_limit: self.memory_limit,
                max_lines_per_process: self.max_lines_per_process,
            });
        }

        let total_lines: usize = self.buffers.values().map(|b| b.len()).sum();
        let process_count = self.buffers.len();

        let (oldest, newest): (Option<u64>, Option<u64>) = self
            .buffers
            .values()
            .flat_map(|b| b.iter())
            .map(|numbered| &numbered.line)
            .fold((None, None), |(oldest, newest), log| {
                let oldest = match oldest {
                    None => Some(log.timestamp),
                    Some(t) => Some(t.min(log.timestamp)),
                };
                let newest = match newest {
                    None => Some(log.timestamp),
                    Some(t) => Some(t.max(log.timestamp)),
                };
                (oldest, newest)
            });

        Ok(LogStorageStats {
            total_lines,
            process_count,
            memory_bytes: self.estimated_memory,
            oldest_timestamp: oldest,
            newest_timestamp: newest,
            memory_limit: self.memory_limit,
            max_lines_per_process: self.max_lines_per_process,
        })
    }

    fn clear(&mut self) -> Result<(), LogStorageError> {
        self.buffers.clear();
        self.backlog.clear();
        self.estimated_memory = 0;
        if let Some(sqlite) = self.sqlite.as_mut() {
            sqlite.clear()?;
        }
        Ok(())
    }

    fn clear_process(&mut self, name: &str) -> Result<(), LogStorageError> {
        if let Some(buffer) = self.buffers.remove(name) {
            let memory_freed: usize = buffer
                .iter()
                .map(|numbered| Self::estimate_log_size(&numbered.line))
                .sum();
            self.estimated_memory = self.estimated_memory.saturating_sub(memory_freed);
        }
        self.backlog.retain(|line| line.process != name);
        if let Some(sqlite) = self.sqlite.as_mut() {
            sqlite.clear_process(name)?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), LogStorageError> {
        Ok(())
    }

    fn flush_now(&mut self) -> Result<(), LogStorageError> {
        if let Some(sqlite) = self.sqlite.as_mut() {
            sqlite.flush_now()?;
        }
        Ok(())
    }

    fn enforce_retention(&mut self) -> Result<(), LogStorageError> {
        if let Some(sqlite) = self.sqlite.as_mut() {
            sqlite.enforce_retention()?;
        }
        Ok(())
    }

    fn memory_limit(&self) -> Option<usize> {
        self.memory_limit
    }

    fn set_memory_limit(&mut self, bytes: usize) -> Option<usize> {
        let old = self.memory_limit;
        self.memory_limit = Some(bytes);
        // Trigger eviction if new limit is lower
        self.maybe_evict_for_memory();
        old
    }

    fn max_lines_per_process(&self) -> usize {
        self.max_lines_per_process
    }

    fn set_max_lines_per_process(&mut self, max: usize) -> usize {
        let old = self.max_lines_per_process;
        self.max_lines_per_process = max;
        // Trim existing buffers if needed
        for buffer in self.buffers.values_mut() {
            while buffer.len() > max {
                if let Some(evicted) = buffer.pop_front() {
                    self.estimated_memory = self
                        .estimated_memory
                        .saturating_sub(Self::estimate_log_size(&evicted.line));
                }
            }
        }
        old
    }
}

/// Test-only methods for LogStore.
#[cfg(test)]
impl LogStore {
    /// Set maximum lines to keep per process (test helper, same as with_max_lines_per_process).
    pub fn with_max_lines(mut self, max_lines: usize) -> Self {
        self.max_lines_per_process = max_lines;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_storage::LogQuery;

    /// The scenario a user sees: one service prints a little, then another prints one huge line.
    /// Catches an eviction that counts lines, which takes them from the quiet service first.
    #[test]
    fn a_huge_line_does_not_push_out_the_history_of_a_quiet_process() {
        use zaz_process::LineAssembler;

        let mut store = LogStore::new().with_memory_limit(2 << 20);
        for n in 0..500 {
            store
                .push(LogLine::stdout("quiet", format!("line {n}")))
                .unwrap();
        }

        let printed = [b"x".repeat(5 << 20), b"\nend\n".to_vec()].concat();
        let mut assembler = LineAssembler::new();
        let mut rest = &printed[..];
        while !rest.is_empty() {
            let (taken, piece) = assembler.take(rest);
            rest = &rest[taken..];
            if let Some(piece) = piece {
                store
                    .push(LogLine::stdout("noisy", "").with_piece(piece))
                    .unwrap();
            }
        }

        assert_eq!(store.get("quiet", None).unwrap().len(), 500);
        let noisy = store.get("noisy", None).unwrap();
        assert_eq!(noisy.last().unwrap().content, "end");
        assert!(noisy.len() > 10, "{}", noisy.len());
        assert!(noisy[0].continued);
        assert!(store.stats().unwrap().memory_bytes <= 2 << 20);
    }

    /// Catches a channel that fills up with long lines, each of which may hold 64 KiB.
    #[test]
    fn long_lines_do_not_pile_up_in_the_channel() {
        let store = SharedLogStore::new(LogStore::new());
        let sender = store.sender();

        for n in 0..100 {
            let line = LogLine::stdout("p", format!("{n} ") + &"x".repeat(LONG_LINE_BYTES));
            sender.blocking_send(line).unwrap();

            let waiting = sender.tx.max_capacity() - sender.tx.capacity();
            assert!(waiting <= CHANNEL_LONG_LINES, "{waiting}");
        }
        store.drain().unwrap();

        let numbers: Vec<usize> = store
            .get("p", None)
            .unwrap()
            .iter()
            .map(|line| line.content.split(' ').next().unwrap().parse().unwrap())
            .collect();
        assert_eq!(numbers, (0..100).collect::<Vec<_>>());
    }

    /// A sender must not keep the store alive. Catches a reader thread on a living child holding
    /// the store and its database open after the engine is gone.
    #[tokio::test]
    async fn a_send_fails_once_the_last_store_handle_is_dropped() {
        let store = SharedLogStore::new(LogStore::new());
        let sender = store.sender();
        drop(store);

        let sent = sender.send(LogLine::stdout("p", "late")).await;
        assert_eq!(sent.unwrap_err().0.content, "late");

        let sent = sender.blocking_send(LogLine::stdout("p", "late"));
        assert!(sent.is_err());
    }

    fn make_log(process: &str, content: &str, timestamp: u64) -> LogLine {
        LogLine {
            process: process.to_string(),
            group: None,
            content: content.to_string(),
            timestamp,
            source: LogSource::Process,
            output_kind: crate::api::OutputKind::Combined,
            silenced: false,
            continued: false,
            split: None,
        }
    }

    #[test]
    fn test_push_and_get() {
        let mut store = LogStore::new();

        store.push(make_log("task1", "line 1", 100)).unwrap();
        store.push(make_log("task1", "line 2", 200)).unwrap();

        let logs = store.get("task1", None).unwrap();
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0].content, "line 1");
        assert_eq!(logs[1].content, "line 2");
    }

    #[test]
    fn test_get_nonexistent_process() {
        let store = LogStore::new();
        let logs = store.get("nonexistent", None).unwrap();
        assert!(logs.is_empty());
    }

    #[test]
    fn test_get_with_limit() {
        let mut store = LogStore::new();

        for i in 0..10 {
            store
                .push(make_log("task1", &format!("line {}", i), i as u64 * 100))
                .unwrap();
        }

        let logs = store.get("task1", Some(3)).unwrap();
        assert_eq!(logs.len(), 3);
        // Should get the LAST 3 lines
        assert_eq!(logs[0].content, "line 7");
        assert_eq!(logs[1].content, "line 8");
        assert_eq!(logs[2].content, "line 9");
    }

    #[test]
    fn test_get_all_sorted_by_timestamp() {
        let mut store = LogStore::new();

        // Push logs out of timestamp order
        store.push(make_log("task1", "task1 line 1", 300)).unwrap();
        store.push(make_log("task2", "task2 line 1", 100)).unwrap();
        store.push(make_log("task1", "task1 line 2", 400)).unwrap();
        store.push(make_log("task2", "task2 line 2", 200)).unwrap();

        let logs = store.get("*", None).unwrap();
        assert_eq!(logs.len(), 4);

        // Should be sorted by timestamp
        assert_eq!(logs[0].timestamp, 100);
        assert_eq!(logs[0].content, "task2 line 1");

        assert_eq!(logs[1].timestamp, 200);
        assert_eq!(logs[1].content, "task2 line 2");

        assert_eq!(logs[2].timestamp, 300);
        assert_eq!(logs[2].content, "task1 line 1");

        assert_eq!(logs[3].timestamp, 400);
        assert_eq!(logs[3].content, "task1 line 2");
    }

    #[test]
    fn test_max_lines_enforced() {
        let mut store = LogStore::new().with_max_lines(5);

        for i in 0..10 {
            store
                .push(make_log("task1", &format!("line {}", i), i as u64 * 100))
                .unwrap();
        }

        let logs = store.get("task1", None).unwrap();
        assert_eq!(logs.len(), 5);
        // Should keep the most recent 5
        assert_eq!(logs[0].content, "line 5");
        assert_eq!(logs[4].content, "line 9");
    }

    #[tokio::test]
    async fn test_drain_moves_channel_logs_to_buffer() {
        let mut store = LogStore::new();
        let sender = store.sender();

        // Send logs via channel (simulating spawned task)
        sender
            .send(make_log("task1", "async line 1", 100))
            .await
            .unwrap();
        sender
            .send(make_log("task1", "async line 2", 200))
            .await
            .unwrap();

        // Logs should NOT be visible yet
        assert!(store.get("task1", None).unwrap().is_empty());

        // Drain the channel
        store.drain().unwrap();

        // Now logs should be visible
        let logs = store.get("task1", None).unwrap();
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0].content, "async line 1");
        assert_eq!(logs[1].content, "async line 2");
    }

    #[tokio::test]
    async fn test_drain_before_get_ensures_fresh_logs() {
        let mut store = LogStore::new();
        let sender = store.sender();

        // Simulate task sending logs
        sender.send(make_log("task1", "line 1", 100)).await.unwrap();

        // Without drain, logs are not visible
        assert!(store.get("task1", None).unwrap().is_empty());

        // Drain and get
        store.drain().unwrap();
        assert_eq!(store.get("task1", None).unwrap().len(), 1);

        // Send more logs
        sender.send(make_log("task1", "line 2", 200)).await.unwrap();

        // Still only 1 visible (haven't drained)
        assert_eq!(store.get("task1", None).unwrap().len(), 1);

        // Drain again
        store.drain().unwrap();
        assert_eq!(store.get("task1", None).unwrap().len(), 2);
    }

    #[tokio::test]
    async fn test_interleaved_push_and_channel() {
        let mut store = LogStore::new();
        let sender = store.sender();

        // Direct push
        store.push(make_log("task1", "direct 1", 100)).unwrap();

        // Channel send
        sender
            .send(make_log("task1", "channel 1", 200))
            .await
            .unwrap();

        // Direct push again
        store.push(make_log("task1", "direct 2", 300)).unwrap();

        // Only direct pushes visible
        let logs = store.get("task1", None).unwrap();
        assert_eq!(logs.len(), 2);

        // Drain
        store.drain().unwrap();

        // Now all 3 visible
        let logs = store.get("task1", None).unwrap();
        assert_eq!(logs.len(), 3);
    }

    #[tokio::test]
    async fn test_multiple_processes_via_channel() {
        let mut store = LogStore::new();
        let sender = store.sender();

        // Simulate multiple tasks running concurrently
        sender
            .send(make_log("task1", "t1 line", 100))
            .await
            .unwrap();
        sender
            .send(make_log("task2", "t2 line", 150))
            .await
            .unwrap();
        sender
            .send(make_log("task3", "t3 line", 120))
            .await
            .unwrap();

        store.drain().unwrap();

        // Each process has its logs
        assert_eq!(store.get("task1", None).unwrap().len(), 1);
        assert_eq!(store.get("task2", None).unwrap().len(), 1);
        assert_eq!(store.get("task3", None).unwrap().len(), 1);

        // All logs sorted by timestamp
        let all = store.get("*", None).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].timestamp, 100); // task1
        assert_eq!(all[1].timestamp, 120); // task3
        assert_eq!(all[2].timestamp, 150); // task2
    }

    #[test]
    fn test_query_pagination() {
        let mut store = LogStore::new();

        // Add 20 logs
        for i in 0..20 {
            store
                .push(make_log("task1", &format!("line {}", i), i as u64 * 100))
                .unwrap();
        }

        // Query without pagination
        let result = store.query(LogQuery::process("task1")).unwrap();
        assert_eq!(result.logs.len(), 20);
        assert_eq!(result.total_count, 20);
        assert!(!result.has_more);
        assert_eq!(result.offset, 0);

        // Query with limit
        let result = store
            .query(LogQuery::process("task1").with_limit(5))
            .unwrap();
        assert_eq!(result.logs.len(), 5);
        assert_eq!(result.total_count, 20);
        assert!(result.has_more);
        assert_eq!(result.offset, 0);
        assert_eq!(result.logs[0].content, "line 0");

        // Query with offset and limit
        let result = store
            .query(LogQuery::process("task1").with_offset(10).with_limit(5))
            .unwrap();
        assert_eq!(result.logs.len(), 5);
        assert_eq!(result.total_count, 20);
        assert!(result.has_more);
        assert_eq!(result.offset, 10);
        assert_eq!(result.logs[0].content, "line 10");

        // Query at the end
        let result = store
            .query(LogQuery::process("task1").with_offset(15).with_limit(10))
            .unwrap();
        assert_eq!(result.logs.len(), 5); // Only 5 remaining
        assert_eq!(result.total_count, 20);
        assert!(!result.has_more);
        assert_eq!(result.offset, 15);
    }

    #[test]
    fn test_query_search() {
        let mut store = LogStore::new();

        store.push(make_log("task1", "INFO: started", 100)).unwrap();
        store
            .push(make_log("task1", "ERROR: something failed", 200))
            .unwrap();
        store
            .push(make_log("task1", "INFO: processing", 300))
            .unwrap();
        store
            .push(make_log("task1", "ERROR: another failure", 400))
            .unwrap();
        store.push(make_log("task1", "INFO: done", 500)).unwrap();

        // Search for ERROR (case-insensitive)
        let result = store
            .query(LogQuery::process("task1").with_search("error"))
            .unwrap();
        assert_eq!(result.logs.len(), 2);
        assert_eq!(result.total_count, 2);
        assert!(result.logs[0].content.contains("ERROR"));
        assert!(result.logs[1].content.contains("ERROR"));

        // Search with pagination
        let result = store
            .query(LogQuery::process("task1").with_search("INFO").with_limit(2))
            .unwrap();
        assert_eq!(result.logs.len(), 2);
        assert_eq!(result.total_count, 3);
        assert!(result.has_more);
    }

    #[test]
    fn test_query_all_processes() {
        let mut store = LogStore::new();

        store.push(make_log("task1", "task1 line", 100)).unwrap();
        store.push(make_log("task2", "task2 line", 200)).unwrap();
        store.push(make_log("task3", "task3 line", 150)).unwrap();

        // Query all processes
        let result = store.query(LogQuery::all()).unwrap();
        assert_eq!(result.logs.len(), 3);

        // Should be sorted by timestamp
        assert_eq!(result.logs[0].timestamp, 100);
        assert_eq!(result.logs[1].timestamp, 150);
        assert_eq!(result.logs[2].timestamp, 200);

        // Pagination on all
        let result = store.query(LogQuery::all().with_limit(2)).unwrap();
        assert_eq!(result.logs.len(), 2);
        assert!(result.has_more);
    }

    #[test]
    fn test_memory_eviction() {
        // Create store with tiny memory limit
        let mut store = LogStore::new().with_memory_limit(1000); // ~1KB limit

        // Add logs until eviction kicks in
        for i in 0..100 {
            store
                .push(make_log(
                    "task1",
                    &format!("a longer line to take up more memory {}", i),
                    i as u64 * 100,
                ))
                .unwrap();
        }

        // Should have evicted some logs due to memory pressure
        let stats = store.stats().unwrap();
        assert!(stats.memory_bytes < 1000); // Under the target (80% of limit = 800)

        // Logs should still be retrievable
        let result = store.query(LogQuery::process("task1")).unwrap();
        assert!(result.total_count < 100); // Some were evicted
        assert!(result.total_count > 0); // But not all
    }

    #[test]
    fn test_max_lines_per_process_enforcement() {
        let mut store = LogStore::new();
        store.set_max_lines_per_process(10);

        // Add 20 logs
        for i in 0..20 {
            store
                .push(make_log("task1", &format!("line {}", i), i as u64 * 100))
                .unwrap();
        }

        // Should only have 10
        let result = store.query(LogQuery::process("task1")).unwrap();
        assert_eq!(result.total_count, 10);

        // Should have the most recent 10 (lines 10-19)
        assert_eq!(result.logs[0].content, "line 10");
        assert_eq!(result.logs[9].content, "line 19");
    }

    #[test]
    fn test_push_batch_makes_lines_visible() {
        let mut store = LogStore::new();
        let batch = vec![
            make_log("task1", "batch 1", 100),
            make_log("task1", "batch 2", 200),
            make_log("task2", "other", 150),
        ];

        store.push_batch(batch).unwrap();

        let result = store.query(LogQuery::all()).unwrap();
        assert_eq!(result.total_count, 3);
        assert_eq!(result.logs[0].timestamp, 100);
        assert_eq!(result.logs[1].timestamp, 150);
        assert_eq!(result.logs[2].timestamp, 200);
    }

    #[test]
    fn test_flush_is_noop_for_memory_backend() {
        let mut store = LogStore::new();
        store.push(make_log("task1", "before flush", 100)).unwrap();

        store.flush().unwrap();

        let logs = store.get("task1", None).unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].content, "before flush");
    }

    #[test]
    fn test_flush_now_is_noop_for_memory_backend() {
        let mut store = LogStore::new();
        store
            .push(make_log("task1", "before flush_now", 100))
            .unwrap();

        store.flush_now().unwrap();

        let logs = store.get("task1", None).unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].content, "before flush_now");
    }

    #[test]
    fn test_enforce_retention_is_noop_for_memory_backend() {
        let mut store = LogStore::new();
        for i in 0..5 {
            store
                .push(make_log("task1", &format!("line {}", i), i as u64 * 100))
                .unwrap();
        }
        let before = store.query(LogQuery::all()).unwrap().total_count;

        store.enforce_retention().unwrap();

        let after = store.query(LogQuery::all()).unwrap().total_count;
        assert_eq!(before, after);
    }

    #[tokio::test]
    async fn test_drain_and_flush_now_visibility() {
        let mut store = LogStore::new();
        let sender = store.sender();

        sender
            .send(make_log("task1", "shutdown line 1", 100))
            .await
            .unwrap();
        sender
            .send(make_log("task1", "shutdown line 2", 200))
            .await
            .unwrap();

        store.drain_and_flush_now().unwrap();

        let logs = store.get("task1", None).unwrap();
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0].content, "shutdown line 1");
        assert_eq!(logs[1].content, "shutdown line 2");
    }

    // =========================================================================
    // Hybrid runtime: hot buffer + SQLite
    // =========================================================================

    fn hybrid_store() -> LogStore {
        LogStore::new()
            .with_sqlite(SqliteLogStorage::open_in_memory().expect("open in-memory sqlite"))
    }

    fn hybrid_store_with_retention(policy: crate::log_storage_sqlite::RetentionPolicy) -> LogStore {
        LogStore::new().with_sqlite(
            SqliteLogStorage::open_in_memory()
                .expect("open in-memory sqlite")
                .with_retention(policy),
        )
    }

    /// Make SQLite refuse every write on the store's connection, while reads keep working.
    fn make_writes_fail(store: &LogStore) {
        store
            .sqlite
            .as_ref()
            .expect("hybrid store has sqlite")
            .conn_for_test()
            .pragma_update(None, "query_only", "ON")
            .expect("turn on query_only");
    }

    /// Let SQLite accept writes again.
    fn allow_writes(store: &LogStore) {
        store
            .sqlite
            .as_ref()
            .expect("hybrid store has sqlite")
            .conn_for_test()
            .pragma_update(None, "query_only", "OFF")
            .expect("turn off query_only");
    }

    fn contents(lines: &[NumberedLine]) -> Vec<&str> {
        lines.iter().map(|l| l.line.content.as_str()).collect()
    }

    fn numbers(lines: &[NumberedLine]) -> Vec<u64> {
        lines.iter().map(|l| l.number).collect()
    }

    fn follow(store: &LogStore, after: Option<u64>, limit: usize) -> NumberedReply {
        store
            .read_numbered(&NumberedRead::Follow {
                after,
                limit,
                exclude_silenced: false,
            })
            .expect("follow read")
    }

    fn page(
        store: &LogStore,
        process: Option<&str>,
        after: Option<u64>,
        before: Option<u64>,
        limit: usize,
    ) -> NumberedReply {
        store
            .read_numbered(&NumberedRead::Page {
                process: process.map(str::to_string),
                after,
                before,
                limit,
                exclude_silenced: false,
            })
            .expect("page read")
    }

    #[test]
    fn hybrid_get_serves_from_hot_buffer() {
        let mut store = hybrid_store();
        store.push(make_log("task1", "one", 100)).unwrap();
        store.push(make_log("task1", "two", 200)).unwrap();
        store.push(make_log("task1", "three", 300)).unwrap();

        // Recent-tail path stays in memory, so persisted history shouldn't perturb it.
        let logs = store.get("task1", Some(2)).unwrap();
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0].content, "two");
        assert_eq!(logs[1].content, "three");
    }

    #[test]
    fn hybrid_query_routes_to_sqlite() {
        let mut store = hybrid_store();
        for i in 0..5 {
            store
                .push(make_log("task1", &format!("line {i}"), i as u64 * 100))
                .unwrap();
        }
        // Drop the hot buffer so any rows the query returns must have
        // come from SQLite.
        store.buffers.clear();
        store.estimated_memory = 0;

        let result = store.query(LogQuery::process("task1")).unwrap();
        assert_eq!(result.total_count, 5);
        assert_eq!(result.logs.len(), 5);
        assert_eq!(result.logs[0].content, "line 0");
        assert_eq!(result.logs[4].content, "line 4");
    }

    #[test]
    fn hybrid_push_keeps_every_line_in_the_hot_buffer() {
        let mut store = hybrid_store();

        store.push(make_log("task1", "alpha", 100)).unwrap();
        store.push(make_log("task1", "beta", 200)).unwrap();
        store.push(make_log("task1", "gamma", 300)).unwrap();

        // The hot buffer fills inside push_internal before the SQLite write, so the live path sees
        // every line in order.
        let contents: Vec<String> = store
            .get("task1", None)
            .unwrap()
            .into_iter()
            .map(|line| line.content)
            .collect();
        assert_eq!(contents, vec!["alpha", "beta", "gamma"]);
    }

    #[tokio::test]
    async fn hybrid_drain_writes_batch_to_sqlite() {
        let mut store = hybrid_store();
        let sender = store.sender();

        for i in 0..4 {
            sender
                .send(make_log("task1", &format!("c{i}"), i as u64 * 100))
                .await
                .unwrap();
        }
        store.drain().unwrap();

        // Query path routes to SQLite when attached, so a positive count
        // here proves the drained batch reached the persistent backend.
        let result = store.query(LogQuery::process("task1")).unwrap();
        assert_eq!(result.total_count, 4);
        assert_eq!(result.logs[0].content, "c0");
        assert_eq!(result.logs[3].content, "c3");
    }

    #[test]
    fn hybrid_clear_wipes_both_backends() {
        let mut store = hybrid_store();
        store.push(make_log("task1", "a", 100)).unwrap();
        store.push(make_log("task2", "b", 200)).unwrap();

        store.clear().unwrap();

        assert!(store.get("task1", None).unwrap().is_empty());
        assert!(store.get("task2", None).unwrap().is_empty());
        let result = store.query(LogQuery::all()).unwrap();
        assert_eq!(result.total_count, 0);
    }

    #[test]
    fn hybrid_clear_process_wipes_only_named_in_both_backends() {
        let mut store = hybrid_store();
        store.push(make_log("task1", "a", 100)).unwrap();
        store.push(make_log("task2", "b", 200)).unwrap();
        store.push(make_log("task1", "c", 300)).unwrap();

        store.clear_process("task1").unwrap();

        assert!(store.get("task1", None).unwrap().is_empty());
        let remaining = store.query(LogQuery::all()).unwrap();
        assert_eq!(remaining.total_count, 1);
        assert_eq!(remaining.logs[0].process, "task2");
    }

    #[test]
    fn hybrid_flush_now_propagates_to_sqlite() {
        let mut store = hybrid_store();
        store.push(make_log("task1", "before flush", 100)).unwrap();
        // In-memory SQLite journal mode is `memory`, so the underlying
        // wal_checkpoint is a no-op; this asserts the propagation path
        // returns Ok regardless.
        store.flush_now().unwrap();
        let result = store.query(LogQuery::process("task1")).unwrap();
        assert_eq!(result.total_count, 1);
    }

    #[test]
    fn hybrid_stats_combine_persistent_aggregates_with_memory_pressure() {
        let mut store = hybrid_store();
        store.push(make_log("task1", "a", 100)).unwrap();
        store.push(make_log("task2", "b", 200)).unwrap();
        store.push(make_log("task1", "c", 300)).unwrap();

        let stats = store.stats().unwrap();
        // Aggregates come from SQLite.
        assert_eq!(stats.total_lines, 3);
        assert_eq!(stats.process_count, 2);
        assert_eq!(stats.oldest_timestamp, Some(100));
        assert_eq!(stats.newest_timestamp, Some(300));
        // Memory-side fields come from the hot buffer.
        assert!(stats.memory_bytes > 0);
        assert_eq!(stats.memory_limit, Some(DEFAULT_MEMORY_LIMIT));
        assert_eq!(stats.max_lines_per_process, DEFAULT_MAX_LINES_PER_PROCESS);
    }

    #[test]
    fn hybrid_push_batch_enforces_per_process_retention() {
        let mut store = hybrid_store_with_retention(crate::log_storage_sqlite::RetentionPolicy {
            max_size_bytes: 100 * 1024 * 1024,
            max_lines_per_process: 3,
        });

        // Ten rows into the same process; the after-batch retention sweep should trim the persisted
        // side back to the policy limit while the hot-buffer path still sees everything.
        let batch: Vec<LogLine> = (0..10)
            .map(|i| make_log("task1", &format!("l{i}"), i as u64))
            .collect();
        store.push_batch(batch).unwrap();

        let result = store.query(LogQuery::process("task1")).unwrap();
        assert_eq!(result.total_count, 3);
        // The three most recent lines survive: ascending-order id is
        // insertion order, so contents `l7`, `l8`, `l9` remain.
        assert_eq!(result.logs[0].content, "l7");
        assert_eq!(result.logs[2].content, "l9");
    }

    #[test]
    fn hybrid_maybe_enforce_retention_tick_skips_within_cadence() {
        let mut store = hybrid_store_with_retention(crate::log_storage_sqlite::RetentionPolicy {
            max_size_bytes: 100 * 1024 * 1024,
            max_lines_per_process: 3,
        });

        // First batch goes through push_batch and bumps the retention gate.
        let initial: Vec<LogLine> = (0..5)
            .map(|i| make_log("task1", &format!("init{i}"), i as u64))
            .collect();
        store.push_batch(initial).unwrap();
        assert_eq!(
            store.query(LogQuery::process("task1")).unwrap().total_count,
            3
        );

        // Re-seed the persistent side directly so the gate stays fresh;
        // the tick should see "due == false" and skip the SQL.
        let sqlite = store.sqlite.as_mut().expect("sqlite attached");
        sqlite
            .push_batch(vec![
                make_log("task1", "extra1", 100),
                make_log("task1", "extra2", 200),
            ])
            .unwrap();
        assert_eq!(
            store.query(LogQuery::process("task1")).unwrap().total_count,
            5
        );

        store
            .maybe_enforce_retention_tick(Duration::from_secs(60))
            .unwrap();
        assert_eq!(
            store.query(LogQuery::process("task1")).unwrap().total_count,
            5,
            "tick within cadence should be a no-op",
        );
    }

    #[test]
    fn hybrid_maybe_enforce_retention_tick_runs_after_cadence_elapsed() {
        let mut store = hybrid_store_with_retention(crate::log_storage_sqlite::RetentionPolicy {
            max_size_bytes: 100 * 1024 * 1024,
            max_lines_per_process: 3,
        });

        let initial: Vec<LogLine> = (0..5)
            .map(|i| make_log("task1", &format!("init{i}"), i as u64))
            .collect();
        store.push_batch(initial).unwrap();

        let sqlite = store.sqlite.as_mut().expect("sqlite attached");
        sqlite
            .push_batch(vec![
                make_log("task1", "extra1", 100),
                make_log("task1", "extra2", 200),
            ])
            .unwrap();
        assert_eq!(
            store.query(LogQuery::process("task1")).unwrap().total_count,
            5
        );

        // Wind the gate back so the cadence elapses.
        store.last_retention_at = Some(Instant::now() - Duration::from_secs(120));

        store
            .maybe_enforce_retention_tick(Duration::from_secs(60))
            .unwrap();
        assert_eq!(
            store.query(LogQuery::process("task1")).unwrap().total_count,
            3,
            "tick past the cadence should sweep persistent rows",
        );
    }

    #[test]
    fn hybrid_maybe_enforce_retention_tick_runs_first_call_without_gate() {
        let mut store = hybrid_store_with_retention(crate::log_storage_sqlite::RetentionPolicy {
            max_size_bytes: 100 * 1024 * 1024,
            max_lines_per_process: 3,
        });

        // Seed directly so `last_retention_at` stays `None`.
        let sqlite = store.sqlite.as_mut().expect("sqlite attached");
        let initial: Vec<LogLine> = (0..6)
            .map(|i| make_log("task1", &format!("seed{i}"), i as u64))
            .collect();
        sqlite.push_batch(initial).unwrap();
        assert_eq!(
            store.query(LogQuery::process("task1")).unwrap().total_count,
            6
        );

        // First-ever tick runs unconditionally.
        store
            .maybe_enforce_retention_tick(Duration::from_secs(60))
            .unwrap();
        assert_eq!(
            store.query(LogQuery::process("task1")).unwrap().total_count,
            3
        );
        assert!(store.last_retention_at.is_some());
    }

    #[test]
    fn hybrid_maybe_enforce_retention_tick_noop_without_sqlite() {
        let mut store = LogStore::new();
        store
            .maybe_enforce_retention_tick(Duration::from_secs(60))
            .unwrap();
        // No SQLite, no gate bump.
        assert!(store.last_retention_at.is_none());
    }

    #[test]
    fn hybrid_sqlite_write_failure_does_not_drop_hot_buffer_line() {
        let mut store = hybrid_store();
        make_writes_fail(&store);

        let err = store
            .push(make_log("task1", "refused", 100))
            .expect_err("expected SQLite write to fail");
        match err {
            LogStorageError::Write(msg) => assert!(msg.contains("readonly"), "msg was {msg}"),
            other => panic!("expected Write, got {other:?}"),
        }

        // Hot buffer kept the line so live UI does not silently drop it even though SQLite
        // refused to persist it. The backlog keeps it for a retry.
        let mem = store.get("task1", None).unwrap();
        assert_eq!(mem.len(), 1);
        assert_eq!(mem[0].content, "refused");
        assert_eq!(store.backlog.len(), 1);
    }

    // =========================================================================
    // Degraded-mode contract: SQLite errors surface through the trait while the hot buffer keeps
    // the live path alive, and subsequent operations resume durable storage once the underlying
    // issue clears.
    //
    // ZAZ-012 milestone 6 pinned the contract via these three scenarios:
    // (1) write failure mid-batch, (2) query failure, (3) lock timeout
    // under contention.
    // =========================================================================

    #[test]
    fn degraded_mode_write_failure_mid_batch_keeps_live_path_alive_and_recovers() {
        let mut store = hybrid_store();

        // Seed two persisted rows so the assertions have a positive pre-existing set to compare
        // against.
        store.push(make_log("task1", "seed-a", 50)).unwrap();
        store.push(make_log("task1", "seed-b", 75)).unwrap();

        // Install a trigger that aborts inserts whose content matches the sentinel. The poisoned
        // line sits mid-batch, so the assertions prove the rest of the batch still lands.
        let sentinel = "__POISON__";
        let install_sql = format!(
            "CREATE TRIGGER abort_on_poison
             BEFORE INSERT ON log_entries
             FOR EACH ROW WHEN NEW.content = '{sentinel}'
             BEGIN
                 SELECT RAISE(ABORT, 'poison row rejected');
             END"
        );
        store
            .sqlite
            .as_ref()
            .expect("hybrid store has sqlite")
            .conn_for_test()
            .execute(&install_sql, ())
            .expect("install trigger");

        let batch = vec![
            make_log("task1", "batch-1", 100),
            make_log("task1", sentinel, 200),
            make_log("task1", "batch-3", 300),
        ];
        store
            .push_batch(batch)
            .expect("a line that fails on its own must not hold the batch back");

        // Live path survives: push_internal landed every batch line in the hot buffer before the
        // SQLite transaction ran, including the poisoned line.
        let mem = store.get("task1", None).unwrap();
        let mem_contents: Vec<&str> = mem.iter().map(|l| l.content.as_str()).collect();
        assert_eq!(
            mem_contents,
            vec!["seed-a", "seed-b", "batch-1", sentinel, "batch-3"],
        );

        // The poisoned line was dropped and counted. The lines around it persisted in order.
        let persisted = store.query(LogQuery::process("task1")).unwrap();
        let persisted_contents: Vec<&str> =
            persisted.logs.iter().map(|l| l.content.as_str()).collect();
        assert_eq!(
            persisted_contents,
            vec!["seed-a", "seed-b", "batch-1", "batch-3"],
        );
        assert!(store.backlog.is_empty());
        assert_eq!(store.dropped_lines, 1);

        // The next batch persists without operator intervention, and every reply reports the
        // drop.
        store
            .push_batch(vec![
                make_log("task1", "recovery-1", 400),
                make_log("task1", "recovery-2", 500),
            ])
            .expect("recovery batch persists");

        let recovered = store.query(LogQuery::process("task1")).unwrap();
        let recovered_contents: Vec<&str> =
            recovered.logs.iter().map(|l| l.content.as_str()).collect();
        assert_eq!(
            recovered_contents,
            vec![
                "seed-a",
                "seed-b",
                "batch-1",
                "batch-3",
                "recovery-1",
                "recovery-2"
            ],
        );
        assert_eq!(follow(&store, None, 100).dropped, 1);
    }

    #[test]
    fn degraded_mode_query_failure_keeps_hot_buffer_get_serving() {
        let mut store = hybrid_store();

        store.push(make_log("task1", "alpha", 100)).unwrap();
        store.push(make_log("task1", "beta", 200)).unwrap();

        // Drop the table so any SQLite-routed read fails. The hot buffer
        // path is independent of the persistent backend, so `get` keeps
        // serving recent-tail reads.
        store
            .sqlite
            .as_ref()
            .expect("hybrid store has sqlite")
            .conn_for_test()
            .execute("DROP TABLE log_entries", ())
            .expect("drop table");

        let err = store
            .query(LogQuery::process("task1"))
            .expect_err("expected SQLite query to fail without the table");
        match err {
            LogStorageError::Query(msg) => {
                let lower = msg.to_lowercase();
                assert!(
                    lower.contains("log_entries") || lower.contains("no such table"),
                    "expected query error to name the missing table, got: {msg}",
                );
            }
            other => panic!("expected Query, got {other:?}"),
        }

        let mem = store.get("task1", None).unwrap();
        let mem_contents: Vec<&str> = mem.iter().map(|l| l.content.as_str()).collect();
        assert_eq!(mem_contents, vec!["alpha", "beta"]);

        // Recreate the schema so subsequent writes can resume. Mirrors the initial migration's
        // DDL, plus the column that is added after the versioned migrations.
        store
            .sqlite
            .as_ref()
            .unwrap()
            .conn_for_test()
            .execute_batch(
                "CREATE TABLE log_entries (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     timestamp_ms INTEGER NOT NULL,
                     process TEXT NOT NULL,
                     group_name TEXT,
                     source TEXT NOT NULL,
                     output_kind TEXT NOT NULL,
                     content TEXT NOT NULL,
                     silenced INTEGER NOT NULL DEFAULT 0,
                     continued INTEGER NOT NULL DEFAULT 0
                 );
                 CREATE INDEX log_entries_process_id_idx ON log_entries(process, id);
                 CREATE INDEX log_entries_time_id_idx ON log_entries(timestamp_ms, id);
                 CREATE INDEX log_entries_group_id_idx ON log_entries(group_name, id);",
            )
            .expect("recreate schema");

        store
            .push(make_log("task1", "gamma", 300))
            .expect("post-recovery push persists");

        // The hot buffer served the whole sequence through the outage and the recovery.
        let mem = store.get("task1", None).unwrap();
        let mem_contents: Vec<&str> = mem.iter().map(|l| l.content.as_str()).collect();
        assert_eq!(mem_contents, vec!["alpha", "beta", "gamma"]);

        // Persisted set only contains the post-recovery row; the dropped
        // rows are gone, but the query surface works again.
        let persisted = store.query(LogQuery::process("task1")).unwrap();
        let persisted_contents: Vec<&str> =
            persisted.logs.iter().map(|l| l.content.as_str()).collect();
        assert_eq!(persisted_contents, vec!["gamma"]);
    }

    #[test]
    fn degraded_mode_lock_timeout_under_contention_keeps_live_path_alive() {
        // File-backed DB so a second connection can contend over the same
        // WAL writer slot; :memory: databases are private per connection.
        let tempdir = tempfile::TempDir::new().expect("tempdir");
        let db_path = tempdir.path().join("logs.sqlite3");

        let sqlite = SqliteLogStorage::open(&db_path).expect("open sqlite");
        // Shorten the busy timeout so the test does not sit on the
        // production five-second budget while the blocker holds the lock.
        sqlite
            .conn_for_test()
            .busy_timeout(std::time::Duration::from_millis(50))
            .expect("shorten busy timeout");
        let mut store = LogStore::new().with_sqlite(sqlite);
        let t0 = Instant::now();

        store
            .push_batch_at(vec![make_log("task1", "before", 100)], t0)
            .expect("pre-contention push persists");

        // Open a competing connection and hold the WAL writer slot via
        // BEGIN IMMEDIATE plus an uncommitted insert.
        let blocker = rusqlite::Connection::open(&db_path).expect("open competing connection");
        blocker
            .busy_timeout(std::time::Duration::from_millis(0))
            .expect("blocker timeout");
        blocker
            .execute("BEGIN IMMEDIATE", ())
            .expect("blocker begin");
        blocker
            .execute(
                "INSERT INTO log_entries
                    (timestamp_ms, process, group_name, source, output_kind, content)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    150_i64,
                    "blocker",
                    Option::<&str>::None,
                    "process",
                    "combined",
                    "blocker-row",
                ],
            )
            .expect("blocker insert");

        // Push through the hybrid store. The SQLite transaction's first
        // insert hits SQLITE_BUSY and the busy-timeout retry expires.
        let err = store
            .push_batch_at(vec![make_log("task1", "during", 200)], t0)
            .expect_err("expected SQLite write to fail under lock contention");
        match err {
            LogStorageError::Write(msg) => {
                let lower = msg.to_lowercase();
                assert!(
                    lower.contains("lock") || lower.contains("busy"),
                    "expected SQLite busy/lock error, got: {msg}",
                );
            }
            other => panic!("expected Write, got {other:?}"),
        }

        let mem = store.get("task1", None).unwrap();
        let mem_contents: Vec<&str> = mem.iter().map(|l| l.content.as_str()).collect();
        assert_eq!(mem_contents, vec!["before", "during"]);

        // Release the lock. The failed line waits in the backlog, and the next batch queues
        // behind it. Both write once the backoff has passed.
        blocker.execute("COMMIT", ()).expect("blocker commit");
        drop(blocker);

        store
            .push_batch_at(
                vec![make_log("task1", "after", 300)],
                t0 + Duration::from_millis(10),
            )
            .expect("a batch inside the backoff queues without a write");
        assert_eq!(store.backlog.len(), 2);

        store
            .push_batch_at(
                vec![make_log("task1", "later", 400)],
                t0 + Duration::from_secs(10),
            )
            .expect("post-recovery push persists");
        assert!(store.backlog.is_empty());

        let persisted = store.query(LogQuery::process("task1")).unwrap();
        let persisted_contents: Vec<&str> =
            persisted.logs.iter().map(|l| l.content.as_str()).collect();
        assert_eq!(
            persisted_contents,
            vec!["before", "during", "after", "later"],
            "the contended line is written, in order, once the lock clears",
        );
    }

    // =========================================================================
    // Reads by number
    // =========================================================================

    #[test]
    fn the_memory_backend_numbers_lines_from_one_in_the_order_it_accepts_them() {
        let mut store = LogStore::new();
        store.push(make_log("web", "a", 300)).unwrap();
        store.push(make_log("api", "b", 100)).unwrap();
        store
            .push_batch(vec![make_log("web", "c", 200), make_log("api", "d", 50)])
            .unwrap();

        let reply = follow(&store, None, 100);

        // Arrival order, not timestamp order.
        assert_eq!(contents(&reply.page.lines), vec!["a", "b", "c", "d"]);
        assert_eq!(numbers(&reply.page.lines), vec![1, 2, 3, 4]);
        assert_eq!(reply.page.count, 0);
        assert_eq!(reply.dropped, 0);
    }

    #[test]
    fn a_follow_read_returns_the_newest_lines_after_a_number_and_counts_what_it_skipped() {
        let mut store = LogStore::new();
        for i in 1..=10 {
            store
                .push(make_log("web", &format!("line {i}"), i * 10))
                .unwrap();
        }

        let reply = follow(&store, Some(3), 4);
        assert_eq!(numbers(&reply.page.lines), vec![7, 8, 9, 10]);
        assert_eq!(reply.page.count, 3, "lines 4, 5 and 6 were left out");

        let reply = follow(&store, Some(3), 100);
        assert_eq!(numbers(&reply.page.lines), vec![4, 5, 6, 7, 8, 9, 10]);
        assert_eq!(reply.page.count, 0);

        let reply = follow(&store, Some(10), 100);
        assert!(reply.page.lines.is_empty());
        assert_eq!(reply.page.count, 0);

        // With no cursor, the newest `limit` lines come back and the skipped count covers every
        // row before them.
        let reply = follow(&store, None, 4);
        assert_eq!(numbers(&reply.page.lines), vec![7, 8, 9, 10]);
        assert_eq!(reply.page.count, 6);
    }

    #[test]
    fn a_page_read_takes_lines_after_a_number_before_one_or_both() {
        let mut store = LogStore::new();
        for i in 1..=10 {
            let process = if i % 2 == 0 { "even" } else { "odd" };
            store
                .push(make_log(process, &format!("line {i}"), i * 10))
                .unwrap();
        }

        // After only: the lowest lines past the number.
        let reply = page(&store, None, Some(2), None, 3);
        assert_eq!(numbers(&reply.page.lines), vec![3, 4, 5]);
        assert_eq!(reply.page.count, 2);

        // Before only: the highest lines under the number.
        let reply = page(&store, None, None, Some(8), 3);
        assert_eq!(numbers(&reply.page.lines), vec![5, 6, 7]);
        assert_eq!(reply.page.count, 4);

        // Both: the lowest lines in the range.
        let reply = page(&store, None, Some(2), Some(9), 3);
        assert_eq!(numbers(&reply.page.lines), vec![3, 4, 5]);
        assert_eq!(reply.page.count, 2);

        // One process: its own lines, and its own count of rows before.
        let reply = page(&store, Some("even"), Some(2), None, 2);
        assert_eq!(numbers(&reply.page.lines), vec![4, 6]);
        assert_eq!(reply.page.count, 1);

        let reply = page(&store, Some("odd"), None, Some(9), 10);
        assert_eq!(numbers(&reply.page.lines), vec![1, 3, 5, 7]);
        assert_eq!(reply.page.count, 0);

        // An empty page still says how many rows sit at or below `after`.
        let reply = page(&store, None, Some(10), None, 5);
        assert!(reply.page.lines.is_empty());
        assert_eq!(reply.page.count, 10);

        let reply = page(&store, Some("even"), Some(7), None, 0);
        assert!(reply.page.lines.is_empty());
        assert_eq!(reply.page.count, 3);
    }

    #[test]
    fn a_gap_in_the_numbers_marks_an_eviction() {
        let mut store = LogStore::new().with_max_lines(2);
        for i in 1..=3 {
            store.push(make_log("web", &format!("web {i}"), i)).unwrap();
        }
        store.push(make_log("api", "api 1", 4)).unwrap();

        let reply = follow(&store, None, 100);

        assert_eq!(
            numbers(&reply.page.lines),
            vec![2, 3, 4],
            "line 1 was evicted"
        );
    }

    #[test]
    fn memory_offset_pages_break_timestamp_ties_by_number() {
        let mut store = LogStore::new();
        // Many processes at one timestamp, so a sort over HashMap values would show an order
        // that is not the arrival order.
        let names: Vec<String> = (0..24).map(|i| format!("proc-{i:02}")).collect();
        for name in names.iter().rev() {
            store.push(make_log(name, "same", 1_000)).unwrap();
        }

        let all = store.get("*", None).unwrap();
        let order: Vec<&str> = all.iter().map(|l| l.process.as_str()).collect();
        let expected: Vec<&str> = names.iter().rev().map(String::as_str).collect();
        assert_eq!(order, expected);

        let result = store
            .query(LogQuery::all().with_offset(20).with_limit(10))
            .unwrap();
        let order: Vec<&str> = result.logs.iter().map(|l| l.process.as_str()).collect();
        assert_eq!(order, expected[20..].to_vec());
    }

    #[test]
    fn every_store_gets_its_own_token_of_32_hex_digits() {
        let first = LogStore::new();
        let second = LogStore::new();

        assert_eq!(first.token.len(), 32);
        assert!(first.token.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(first.token, second.token);
        assert_eq!(follow(&first, None, 1).token, first.token);
    }

    #[test]
    fn with_sqlite_a_lines_number_is_its_row_id_and_reads_answer_from_sqlite() {
        let mut store = hybrid_store();
        for i in 1..=6 {
            store
                .push(make_log("web", &format!("line {i}"), i * 10))
                .unwrap();
        }
        // The hot buffer's own numbers must not matter, so drop it.
        store.buffers.clear();

        let reply = follow(&store, Some(2), 3);
        assert_eq!(numbers(&reply.page.lines), vec![4, 5, 6]);
        assert_eq!(reply.page.count, 1);

        let reply = page(&store, Some("web"), None, Some(5), 2);
        assert_eq!(numbers(&reply.page.lines), vec![3, 4]);
        assert_eq!(reply.page.count, 2);

        let reply = follow(&store, None, 2);
        assert_eq!(numbers(&reply.page.lines), vec![5, 6]);
        assert_eq!(reply.page.count, 4);
    }

    #[test]
    fn sqlite_numbers_are_never_reused_after_rows_are_deleted() {
        let mut store = hybrid_store();
        store.push(make_log("web", "one", 10)).unwrap();
        store.push(make_log("web", "two", 20)).unwrap();
        assert_eq!(numbers(&follow(&store, None, 10).page.lines), vec![1, 2]);

        // Deleting the newest rows, then every row, must not hand their ids out again.
        store
            .sqlite
            .as_ref()
            .unwrap()
            .conn_for_test()
            .execute("DELETE FROM log_entries WHERE id = 2", ())
            .unwrap();
        store.push(make_log("web", "three", 30)).unwrap();
        assert_eq!(numbers(&follow(&store, None, 10).page.lines), vec![1, 3]);

        store.clear().unwrap();
        store.push(make_log("web", "four", 40)).unwrap();
        assert_eq!(numbers(&follow(&store, None, 10).page.lines), vec![4]);
    }

    #[test]
    fn while_sqlite_queries_fail_both_forms_answer_with_an_error_naming_the_failure() {
        let mut store = hybrid_store();
        store.push(make_log("web", "one", 10)).unwrap();
        store
            .sqlite
            .as_ref()
            .unwrap()
            .conn_for_test()
            .execute("DROP TABLE log_entries", ())
            .unwrap();

        for read in [
            NumberedRead::Follow {
                after: None,
                limit: 10,
                exclude_silenced: false,
            },
            NumberedRead::Page {
                process: None,
                after: None,
                before: None,
                limit: 10,
                exclude_silenced: false,
            },
        ] {
            let err = store
                .read_numbered(&read)
                .expect_err("the read should fail");
            let message = err.to_string();
            assert!(
                matches!(err, LogStorageError::Query(_)),
                "expected a query error, got {message}"
            );
            assert!(message.contains("log_entries"), "{message}");
        }
    }

    // =========================================================================
    // The failed-write backlog
    // =========================================================================

    #[test]
    fn a_failed_batch_is_kept_and_written_in_order_ahead_of_newer_batches() {
        let mut store = hybrid_store();
        let t0 = Instant::now();
        store
            .push_batch_at(vec![make_log("web", "seed", 10)], t0)
            .unwrap();
        make_writes_fail(&store);

        store
            .push_batch_at(vec![make_log("web", "a", 20), make_log("web", "b", 30)], t0)
            .expect_err("SQLite refuses the batch");
        // A newer batch inside the backoff queues behind it without another write.
        store
            .push_batch_at(vec![make_log("api", "c", 5)], t0 + Duration::from_millis(1))
            .expect("queued");
        assert_eq!(store.backlog.len(), 3);

        allow_writes(&store);
        store
            .push_batch_at(vec![make_log("web", "d", 40)], t0 + Duration::from_secs(10))
            .expect("the backlog drains");

        assert!(store.backlog.is_empty());
        let reply = follow(&store, None, 100);
        assert_eq!(
            contents(&reply.page.lines),
            vec!["seed", "a", "b", "c", "d"]
        );
        // The drained lines took fresh ids above the committed one, in the order accepted.
        assert_eq!(numbers(&reply.page.lines), vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn the_backlog_drains_on_the_tick_with_no_new_output() {
        let mut store = hybrid_store();
        let t0 = Instant::now();
        make_writes_fail(&store);
        store
            .push_batch_at(vec![make_log("web", "stuck", 10)], t0)
            .expect_err("SQLite refuses the batch");
        allow_writes(&store);

        // Inside the backoff nothing is attempted, and the lines stay queued.
        store.drain_at(t0 + Duration::from_millis(100)).unwrap();
        assert_eq!(store.backlog.len(), 1);

        // Once it passes, a drain with an empty channel retries.
        store.drain_at(t0 + Duration::from_secs(1)).unwrap();
        assert!(store.backlog.is_empty());
        assert_eq!(
            contents(&follow(&store, None, 10).page.lines),
            vec!["stuck"]
        );
    }

    #[test]
    fn both_forms_answer_with_an_error_naming_the_backlog_until_it_drains() {
        let mut store = hybrid_store();
        let t0 = Instant::now();
        make_writes_fail(&store);
        store
            .push_batch_at(vec![make_log("web", "a", 10), make_log("web", "b", 20)], t0)
            .expect_err("SQLite refuses the batch");

        for read in [
            NumberedRead::Follow {
                after: None,
                limit: 10,
                exclude_silenced: false,
            },
            NumberedRead::Page {
                process: Some("web".to_string()),
                after: None,
                before: None,
                limit: 10,
                exclude_silenced: false,
            },
        ] {
            let err = store
                .read_numbered(&read)
                .expect_err("the backlog blocks reads");
            assert!(
                matches!(err, LogStorageError::Backlog { pending: 2, .. }),
                "{err}"
            );
            let message = err.to_string();
            assert!(message.contains("2 log lines are waiting"), "{message}");
            assert!(
                message.contains("readonly"),
                "the cause is named: {message}"
            );
        }

        allow_writes(&store);
        store.drain_at(t0 + Duration::from_secs(1)).unwrap();
        assert_eq!(
            contents(&follow(&store, None, 10).page.lines),
            vec!["a", "b"]
        );
    }

    #[test]
    fn the_backoff_widens_with_each_failure_and_stops_at_its_cap() {
        assert_eq!(retry_backoff(1), Duration::from_millis(250));
        assert_eq!(retry_backoff(2), Duration::from_millis(500));
        assert_eq!(retry_backoff(3), Duration::from_secs(1));
        assert_eq!(retry_backoff(5), Duration::from_secs(4));
        assert_eq!(retry_backoff(6), RETRY_BACKOFF_MAX);
        assert_eq!(retry_backoff(u32::MAX), RETRY_BACKOFF_MAX);

        let mut store = hybrid_store();
        let t0 = Instant::now();
        make_writes_fail(&store);
        store
            .push_batch_at(vec![make_log("web", "a", 10)], t0)
            .expect_err("first failure");
        assert_eq!(store.retry_at, Some(t0 + Duration::from_millis(250)));

        let t1 = t0 + Duration::from_millis(300);
        store.drain_at(t1).expect_err("second failure");
        assert_eq!(store.retry_at, Some(t1 + Duration::from_millis(500)));
    }

    #[test]
    fn a_retry_against_a_held_lock_waits_briefly_and_backs_off() {
        let tempdir = tempfile::TempDir::new().expect("tempdir");
        let db_path = tempdir.path().join("logs.sqlite3");
        let sqlite = SqliteLogStorage::open(&db_path).expect("open sqlite");
        // The connection keeps its production busy timeout. A retry must not use it.
        let mut store = LogStore::new().with_sqlite(sqlite);
        let t0 = Instant::now();

        // The first attempt fails at once, with no lock involved.
        make_writes_fail(&store);
        store
            .push_batch_at(vec![make_log("web", "a", 10)], t0)
            .expect_err("first failure");
        allow_writes(&store);

        let blocker = rusqlite::Connection::open(&db_path).expect("open competing connection");
        blocker
            .execute("BEGIN IMMEDIATE", ())
            .expect("hold the writer slot");

        let started = std::time::Instant::now();
        store
            .drain_at(t0 + Duration::from_secs(1))
            .expect_err("the lock is held");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "a retry waited {:?} on a held lock",
            started.elapsed()
        );

        // The retry that failed backed off further, so a drain just after it attempts nothing.
        let started = std::time::Instant::now();
        store
            .drain_at(t0 + Duration::from_secs(1) + Duration::from_millis(1))
            .expect("inside the backoff, nothing is attempted");
        assert!(started.elapsed() < Duration::from_millis(20));
        assert_eq!(store.backlog.len(), 1);

        blocker.execute("COMMIT", ()).expect("release the lock");
        store.drain_at(t0 + Duration::from_secs(30)).unwrap();
        assert!(store.backlog.is_empty());
        assert_eq!(contents(&follow(&store, None, 10).page.lines), vec!["a"]);
    }

    #[test]
    fn past_the_cap_the_oldest_pending_lines_are_dropped_and_counted_on_every_reply() {
        // No memory limit that could evict first: the cap is on the backlog alone.
        let mut store = hybrid_store().with_memory_limit(usize::MAX / 2);
        store.backlog_cap = 3;
        let t0 = Instant::now();
        make_writes_fail(&store);

        store
            .push_batch_at(
                (1..=5)
                    .map(|i| make_log("web", &format!("line {i}"), i * 10))
                    .collect(),
                t0,
            )
            .expect_err("SQLite refuses the batch");

        assert_eq!(store.backlog.len(), 3);
        assert_eq!(store.dropped_lines, 2);

        allow_writes(&store);
        store.drain_at(t0 + Duration::from_secs(1)).unwrap();

        let reply = follow(&store, None, 100);
        assert_eq!(
            contents(&reply.page.lines),
            vec!["line 3", "line 4", "line 5"]
        );
        assert_eq!(reply.dropped, 2, "the count stays after the backlog drains");
        assert_eq!(page(&store, None, None, None, 10).dropped, 2);
    }

    #[test]
    fn the_cap_does_not_trim_a_batch_that_sqlite_accepts() {
        let mut store = hybrid_store();
        store.backlog_cap = 3;

        store
            .push_batch_at(
                (1..=5)
                    .map(|i| make_log("web", &format!("line {i}"), i * 10))
                    .collect(),
                Instant::now(),
            )
            .unwrap();

        assert_eq!(follow(&store, None, 100).page.lines.len(), 5);
        assert_eq!(store.dropped_lines, 0);
    }

    #[test]
    fn a_line_that_fails_on_its_own_during_a_retry_is_dropped_and_the_backlog_moves_on() {
        let mut store = hybrid_store();
        let t0 = Instant::now();
        store
            .sqlite
            .as_ref()
            .unwrap()
            .conn_for_test()
            .execute(
                "CREATE TRIGGER abort_on_poison BEFORE INSERT ON log_entries
                 FOR EACH ROW WHEN NEW.content = 'poison'
                 BEGIN SELECT RAISE(ABORT, 'poison row rejected'); END",
                (),
            )
            .unwrap();
        make_writes_fail(&store);
        store
            .push_batch_at(
                vec![
                    make_log("web", "a", 10),
                    make_log("web", "poison", 20),
                    make_log("web", "b", 30),
                ],
                t0,
            )
            .expect_err("the database refuses writes");
        assert_eq!(store.dropped_lines, 0, "a database fault drops nothing");

        allow_writes(&store);
        store.drain_at(t0 + Duration::from_secs(1)).unwrap();

        let reply = follow(&store, None, 100);
        assert_eq!(contents(&reply.page.lines), vec!["a", "b"]);
        assert_eq!(reply.dropped, 1);
    }

    #[test]
    fn a_retention_failure_after_a_committed_insert_neither_requeues_nor_counts_the_batch() {
        let mut store = hybrid_store_with_retention(crate::log_storage_sqlite::RetentionPolicy {
            max_size_bytes: usize::MAX,
            max_lines_per_process: 1,
        });
        // Retention deletes the excess row, and this trigger makes that delete fail.
        store
            .sqlite
            .as_ref()
            .unwrap()
            .conn_for_test()
            .execute(
                "CREATE TRIGGER abort_on_delete BEFORE DELETE ON log_entries
                 BEGIN SELECT RAISE(ABORT, 'delete refused'); END",
                (),
            )
            .unwrap();

        let err = store
            .push_batch(vec![make_log("web", "a", 10), make_log("web", "b", 20)])
            .expect_err("retention fails");

        assert!(matches!(err, LogStorageError::Retention(_)), "{err}");
        assert!(store.backlog.is_empty(), "the insert committed");
        assert_eq!(store.dropped_lines, 0);
        assert_eq!(
            contents(&follow(&store, None, 10).page.lines),
            vec!["a", "b"],
            "both rows stay, and the read is not blocked"
        );
    }

    #[test]
    fn shutdown_ignores_the_backoff_and_logs_how_many_lines_it_could_not_write() {
        use std::sync::{Arc, Mutex};
        use tracing_subscriber::fmt::MakeWriter;

        #[derive(Clone, Default)]
        struct Captured(Arc<Mutex<Vec<u8>>>);

        impl std::io::Write for Captured {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl<'a> MakeWriter<'a> for Captured {
            type Writer = Captured;

            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let mut store = hybrid_store();
        make_writes_fail(&store);
        store
            .push_batch(vec![make_log("web", "a", 10), make_log("web", "b", 20)])
            .expect_err("SQLite refuses the batch");

        // Still inside the backoff, with writes allowed again: shutdown writes anyway.
        allow_writes(&store);
        store
            .drain_and_flush_now()
            .expect("the final write succeeds");
        assert!(store.backlog.is_empty());
        assert_eq!(
            contents(&follow(&store, None, 10).page.lines),
            vec!["a", "b"]
        );

        // With writes still refused, shutdown says how many lines it lost.
        make_writes_fail(&store);
        store
            .push_batch(vec![make_log("web", "c", 30)])
            .expect_err("SQLite refuses the batch");
        store
            .push_batch(vec![make_log("web", "d", 40)])
            .expect("inside the backoff");
        let captured = Captured::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(captured.clone())
            .with_ansi(false)
            .finish();
        let result = tracing::subscriber::with_default(subscriber, || store.drain_and_flush_now());

        assert!(result.is_err());
        let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        assert!(
            text.contains("shutting down with 2 log lines that SQLite did not accept"),
            "{text}"
        );
    }

    #[test]
    fn a_merged_memory_read_matches_sorting_every_line_in_the_range() {
        // Five processes, assigned by a fixed pseudo-random sequence, so each buffer interleaves
        // with the others and no buffer is a run of consecutive numbers.
        let mut store = LogStore::new();
        let mut state: u64 = 12345;
        for i in 1..=200u64 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let process = format!("p{}", (state >> 33) % 5);
            store
                .push(make_log(&process, &format!("line {i}"), i))
                .unwrap();
        }

        let everything = follow(&store, None, 1000).page.lines;
        assert_eq!(numbers(&everything), (1..=200).collect::<Vec<u64>>());

        for (after, before, limit) in [
            (None, None, 7),
            (Some(50), None, 7),
            (Some(50), Some(120), 7),
            (None, Some(120), 7),
            (Some(190), Some(200), 50),
            (Some(10), Some(11), 5),
            (Some(150), None, 0),
        ] {
            for process in [None, Some("p0"), Some("p3")] {
                let in_range: Vec<&NumberedLine> = everything
                    .iter()
                    .filter(|l| process.is_none_or(|p| p == l.line.process))
                    .filter(|l| after.is_none_or(|a| l.number > a))
                    .filter(|l| before.is_none_or(|b| l.number < b))
                    .collect();
                let expected: Vec<u64> = if after.is_none() && before.is_some() {
                    let skip = in_range.len().saturating_sub(limit);
                    in_range[skip..].iter().map(|l| l.number).collect()
                } else {
                    in_range.iter().take(limit).map(|l| l.number).collect()
                };

                let reply = page(&store, process, after, before, limit);
                assert_eq!(
                    numbers(&reply.page.lines),
                    expected,
                    "{process:?} {after:?} {before:?} {limit}"
                );
                let first_below = expected.first().copied().unwrap_or(after.unwrap_or(0) + 1);
                let rows_before = everything
                    .iter()
                    .filter(|l| process.is_none_or(|p| p == l.line.process))
                    .filter(|l| l.number < first_below)
                    .count();
                assert_eq!(
                    reply.page.count, rows_before,
                    "{process:?} {after:?} {before:?}"
                );
            }

            // The follow form is the same merge with no `before`, newest first.
            if before.is_none() {
                let newer: Vec<u64> = everything
                    .iter()
                    .map(|l| l.number)
                    .filter(|n| after.is_none_or(|a| *n > a))
                    .collect();
                let reply = follow(&store, after, limit);
                let skip = newer.len().saturating_sub(limit);
                assert_eq!(numbers(&reply.page.lines), newer[skip..].to_vec());
                assert_eq!(reply.page.count, skip);
            }
        }
    }

    #[test]
    fn a_number_above_i64_max_is_unbounded_in_both_backends() {
        let mut memory = LogStore::new();
        let mut sqlite = hybrid_store();
        for store in [&mut memory, &mut sqlite] {
            for i in 1..=3 {
                store
                    .push(make_log("web", &format!("line {i}"), i))
                    .unwrap();
            }
        }

        for store in [&memory, &sqlite] {
            // Nothing is numbered above it, so a read after it finds nothing.
            let reply = follow(store, Some(u64::MAX), 10);
            assert!(reply.page.lines.is_empty());
            assert_eq!(reply.page.count, 0);
            let reply = page(store, None, Some(u64::MAX), None, 10);
            assert!(reply.page.lines.is_empty());
            assert_eq!(reply.page.count, 3);

            // Every line is numbered below it, so a read before it takes the newest.
            let reply = page(store, None, None, Some(u64::MAX), 2);
            assert_eq!(numbers(&reply.page.lines), vec![2, 3]);
            assert_eq!(reply.page.count, 1);
            let reply = page(store, None, Some(1), Some(1 << 63), 10);
            assert_eq!(numbers(&reply.page.lines), vec![2, 3]);
        }
    }

    #[test]
    fn the_backlog_is_also_bounded_in_bytes_by_the_memory_limit() {
        let line = |i: u32| make_log("web", &format!("{i:040}"), i as u64);
        let one = LogStore::estimate_log_size(&line(0));
        // Room for three lines, however few lines the line cap allows.
        let mut store = hybrid_store().with_memory_limit(3 * one);
        let t0 = Instant::now();
        make_writes_fail(&store);

        store
            .push_batch_at((1..=5).map(line).collect(), t0)
            .expect_err("SQLite refuses the batch");
        assert_eq!(store.backlog.len(), 3);
        assert_eq!(store.dropped_lines, 2);

        // Later batches push the oldest pending lines out the same way.
        store
            .push_batch_at(vec![line(6)], t0 + Duration::from_millis(1))
            .expect("queued");
        assert_eq!(store.backlog.len(), 3);
        assert_eq!(store.dropped_lines, 3);

        allow_writes(&store);
        store.drain_at(t0 + Duration::from_secs(1)).unwrap();
        let reply = follow(&store, None, 10);
        assert_eq!(
            contents(&reply.page.lines),
            vec![
                format!("{:040}", 4),
                format!("{:040}", 5),
                format!("{:040}", 6)
            ]
        );
        assert_eq!(reply.dropped, 3);
    }

    #[test]
    fn a_line_larger_than_the_memory_limit_is_dropped_and_counted_while_writes_fail() {
        let mut store = hybrid_store().with_memory_limit(10);
        make_writes_fail(&store);

        store
            .push_batch_at(vec![make_log("web", "big", 1)], Instant::now())
            .expect_err("SQLite refuses the batch");

        assert!(store.backlog.is_empty());
        assert_eq!(store.dropped_lines, 1);
    }

    // =========================================================================
    // Reads that leave silenced lines out
    // =========================================================================

    /// A line the way a silenced task writes it. Timestamps rise with the push order, so the
    /// timestamp order and the number order agree.
    fn marked_line(process: &str, index: u64, silenced: bool) -> LogLine {
        LogLine {
            silenced,
            ..make_log(process, &format!("line {index}"), index)
        }
    }

    /// Fill `store` with lines from three processes, in runs of silenced and shown lines of
    /// uneven length.
    fn fill_with_silenced_runs(store: &mut LogStore) {
        let processes = ["alpha", "beta", "gamma"];
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };

        let mut silenced = false;
        let mut batch = Vec::new();
        for index in 1..=300u64 {
            if next() % 4 == 0 {
                silenced = !silenced;
            }
            let process = processes[(next() % 3) as usize];
            batch.push(marked_line(process, index, silenced));
        }
        store.push_batch(batch).expect("fill the store");
    }

    /// Check every filtered read against a filter written the plain way over the same store's
    /// unfiltered answer. It covers the follow and page forms of a read by number, an offset page,
    /// and the tail, and it is run against each backend.
    fn check_filtered_reads_match_a_plain_filter(store: &LogStore) {
        let everything = follow(store, None, 100_000).page.lines;
        let kept = |l: &&NumberedLine| !l.line.silenced;
        assert!(everything.iter().any(|l| l.line.silenced));
        assert!(everything.iter().any(|l| !l.line.silenced));
        let top = everything.last().expect("lines").number;

        let afters = [
            None,
            Some(0),
            Some(7),
            Some(150),
            Some(299),
            Some(top),
            Some(top + 50),
        ];
        let limits = [0usize, 1, 5, 40, 100_000];

        for after in afters {
            for limit in limits {
                let reply = store
                    .read_numbered(&NumberedRead::Follow {
                        after,
                        limit,
                        exclude_silenced: true,
                    })
                    .expect("filtered follow");

                let low = after.unwrap_or(0);
                let newer: Vec<&NumberedLine> = everything
                    .iter()
                    .filter(kept)
                    .filter(|l| l.number > low)
                    .collect();
                let returned = &newer[newer.len().saturating_sub(limit)..];
                let expected_numbers: Vec<u64> = returned.iter().map(|l| l.number).collect();

                let ctx = format!("follow after {after:?} limit {limit}");
                assert_eq!(numbers(&reply.page.lines), expected_numbers, "{ctx}");
                assert!(reply.page.lines.iter().all(|l| !l.line.silenced), "{ctx}");
                assert_eq!(reply.page.count, newer.len() - returned.len(), "{ctx}");

                let reached = returned.last().map_or(low, |l| l.number);
                let expected_scanned = (top > reached).then_some(top);
                assert_eq!(reply.page.scanned_to, expected_scanned, "{ctx}");

                // The cursor never moves past an unmarked line that was neither returned nor
                // counted as skipped.
                if let Some(scanned) = reply.page.scanned_to {
                    assert!(scanned >= low, "{ctx}");
                }
            }
        }

        let befores = [None, Some(10), Some(120), Some(301)];
        let processes = [None, Some("alpha"), Some("beta"), Some("missing")];
        for process in processes {
            for after in afters {
                for before in befores {
                    for limit in limits {
                        let reply = store
                            .read_numbered(&NumberedRead::Page {
                                process: process.map(str::to_string),
                                after,
                                before,
                                limit,
                                exclude_silenced: true,
                            })
                            .expect("filtered page");

                        let low = after.unwrap_or(0);
                        let high = before.unwrap_or(u64::MAX);
                        let in_process =
                            |l: &&NumberedLine| process.is_none_or(|p| l.line.process == p);
                        let candidates: Vec<&NumberedLine> = everything
                            .iter()
                            .filter(kept)
                            .filter(in_process)
                            .filter(|l| l.number > low && l.number < high)
                            .collect();
                        let returned: Vec<&NumberedLine> = if after.is_none() && before.is_some() {
                            candidates[candidates.len().saturating_sub(limit)..].to_vec()
                        } else {
                            candidates.iter().take(limit).copied().collect()
                        };
                        let expected_numbers: Vec<u64> =
                            returned.iter().map(|l| l.number).collect();

                        let rows_before = everything
                            .iter()
                            .filter(kept)
                            .filter(in_process)
                            .filter(|l| match returned.first() {
                                Some(first) => l.number < first.number,
                                None => l.number <= low,
                            })
                            .count();

                        let ctx = format!(
                            "page of {process:?} after {after:?} before {before:?} limit {limit}"
                        );
                        assert_eq!(numbers(&reply.page.lines), expected_numbers, "{ctx}");
                        assert_eq!(reply.page.count, rows_before, "{ctx}");
                        assert_eq!(reply.page.scanned_to, None, "{ctx}");
                    }
                }
            }
        }

        let shown: Vec<&NumberedLine> = everything.iter().filter(kept).collect();
        for (offset, limit) in [
            (0usize, 10usize),
            (3, 7),
            (shown.len() - 2, 50),
            (shown.len(), 5),
        ] {
            let result = store
                .query(
                    LogQuery::all()
                        .excluding_silenced()
                        .with_offset(offset)
                        .with_limit(limit),
                )
                .expect("filtered query");

            let expected: Vec<&str> = shown
                .iter()
                .skip(offset)
                .take(limit)
                .map(|l| l.line.content.as_str())
                .collect();
            let got: Vec<&str> = result.logs.iter().map(|l| l.content.as_str()).collect();
            assert_eq!(got, expected, "query at {offset} limit {limit}");
            assert_eq!(result.total_count, shown.len());
            assert_eq!(result.has_more, offset + expected.len() < shown.len());
        }

        // The tail takes the newest unmarked lines, not the unmarked lines among the newest.
        for limit in [1usize, 5, 40] {
            let tail = store.get_with("*", Some(limit), true);
            let expected: Vec<&str> = shown[shown.len() - limit..]
                .iter()
                .map(|l| l.line.content.as_str())
                .collect();
            let got: Vec<&str> = tail.iter().map(|l| l.content.as_str()).collect();
            assert_eq!(got, expected, "tail of {limit}");
        }
    }

    #[test]
    fn filtered_reads_match_a_plain_filter_in_the_memory_backend_through_eviction() {
        let mut store = LogStore::new().with_max_lines_per_process(60);
        fill_with_silenced_runs(&mut store);

        // The cap evicted lines from the front of each buffer, so the counts must stay right
        // when the oldest lines are gone.
        let held = follow(&store, None, 100_000).page.lines.len();
        assert!(held < 300, "the cap evicted nothing, held {held}");

        check_filtered_reads_match_a_plain_filter(&store);
    }

    #[test]
    fn filtered_reads_match_a_plain_filter_in_the_sqlite_backend() {
        let mut store = hybrid_store();
        fill_with_silenced_runs(&mut store);

        check_filtered_reads_match_a_plain_filter(&store);
    }

    /// A limit applied before the filter would hand the TUI a short page, which it reads as the
    /// end of the range. The newest lines here are all silenced.
    #[test]
    fn a_limit_counts_only_the_lines_that_stay() {
        for mut store in [LogStore::new(), hybrid_store()] {
            store
                .push_batch(vec![
                    marked_line("p", 1, false),
                    marked_line("p", 2, false),
                    marked_line("p", 3, true),
                    marked_line("p", 4, true),
                    marked_line("p", 5, true),
                ])
                .unwrap();

            let reply = store
                .read_numbered(&NumberedRead::Follow {
                    after: None,
                    limit: 2,
                    exclude_silenced: true,
                })
                .unwrap();

            assert_eq!(numbers(&reply.page.lines), [1, 2]);
            assert_eq!(reply.page.count, 0);
            assert_eq!(reply.page.scanned_to, Some(5));
        }
    }

    /// Without the field, nothing is left out and the follow reply carries no scanned number.
    #[test]
    fn without_the_field_marked_lines_are_returned_and_no_number_is_scanned() {
        let mut store = LogStore::new();
        store
            .push_batch(vec![marked_line("p", 1, true), marked_line("p", 2, false)])
            .unwrap();

        let reply = follow(&store, None, 10);

        assert_eq!(numbers(&reply.page.lines), [1, 2]);
        assert!(reply.page.lines[0].line.silenced);
        assert_eq!(reply.page.scanned_to, None);
    }
}
