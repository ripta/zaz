//! The thread that owns a store, and the handle that feeds it.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use super::retention;
use super::store::{sql_error, Store};
use super::{Limits, Record, RecordingReport, RecordingState, WriterKind};
use crate::error::RecordsError;
use crate::time::EpochMillis;

/// The records inserted in one transaction.
const BATCH: usize = 100;

/// How often the writer looks again while it is closing and the store will not take a write.
const CLOSING_PAUSE: Duration = Duration::from_millis(20);

/// Write failures in a row, after a good open, that make recording unavailable. One failure can be
/// another writer holding the store for a moment.
const FAILURES_TO_UNAVAILABLE: u32 = 3;

enum Message {
    Record(Box<Record>),
    /// Look at the closing flag.
    Wake,
}

#[derive(Default)]
struct Shared {
    /// When the writer gives up, once it has been asked to close.
    closing: OnceLock<Instant>,

    /// Records accepted and not yet written.
    pending: AtomicU64,

    /// Records lost to a full channel or a full backlog.
    dropped: AtomicU64,

    health: Mutex<Health>,
}

impl Shared {
    fn health(&self) -> MutexGuard<'_, Health> {
        self.health.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Move an accepted record to the dropped count.
    ///
    /// It is added there before it leaves `pending`, and a reader loads `pending` first. A read
    /// in the middle of a move can then count the record twice, but can never miss it.
    fn drop_pending(&self) {
        self.dropped.fetch_add(1, Ordering::SeqCst);
        self.pending.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct Health {
    /// Why recording is unavailable, while it is.
    problem: Option<String>,

    /// When recording last became unavailable, or last became available.
    since: EpochMillis,
}

struct Handle {
    tx: SyncSender<Message>,
    shared: Arc<Shared>,
    done: Mutex<Option<oneshot::Receiver<()>>>,
    writer: WriterKind,
    flush: Duration,
    path: PathBuf,
}

/// Takes the record of each run and has it written. The default takes none.
#[derive(Clone)]
pub struct Recorder {
    handle: Option<Arc<Handle>>,

    /// Why there is no handle, when there is none.
    off: RecordingReport,
}

/// What a read of the records needs from the recorder, as it was when the read was asked for.
pub(crate) struct RecordsReader {
    /// None when this process has no store to read.
    pub(crate) path: Option<PathBuf>,

    pub(crate) recording: RecordingReport,
    pub(crate) dropped: u64,
    pub(crate) waiting: u64,
}

impl Default for Recorder {
    fn default() -> Self {
        Self::off(
            RecordingState::Unavailable,
            "this daemon was not set up to record",
        )
    }
}

impl std::fmt::Debug for Recorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Recorder").field(&self.is_on()).finish()
    }
}

impl Recorder {
    /// A recorder that takes nothing, and says why.
    pub(super) fn off(state: RecordingState, reason: impl Into<String>) -> Self {
        Self {
            handle: None,
            off: RecordingReport {
                state,
                reason: Some(reason.into()),
                since: Some(EpochMillis::now()),
            },
        }
    }

    /// Where the records are, and what recording is doing now. This reads no disk.
    pub(crate) fn reader(&self) -> RecordsReader {
        let Some(handle) = &self.handle else {
            return RecordsReader {
                path: None,
                recording: self.off.clone(),
                dropped: 0,
                waiting: 0,
            };
        };

        let recording = {
            let health = handle.shared.health();
            RecordingReport {
                state: if health.problem.is_some() {
                    RecordingState::Unavailable
                } else {
                    RecordingState::On
                },
                reason: health.problem.clone(),
                since: Some(health.since),
            }
        };

        let waiting = handle.shared.pending.load(Ordering::SeqCst);

        RecordsReader {
            path: Some(handle.path.clone()),
            recording,
            dropped: handle.shared.dropped.load(Ordering::SeqCst),
            waiting,
        }
    }

    pub(super) fn open(
        path: PathBuf,
        config_path: &Path,
        writer: WriterKind,
        limits: Limits,
    ) -> Self {
        let (tx, rx) = sync_channel(limits.channel);
        let (done_tx, done_rx) = oneshot::channel();
        let shared = Arc::new(Shared::default());
        shared.health().since = EpochMillis::now();
        let flush = limits.flush;
        let thread = Writer {
            rx,
            shared: shared.clone(),
            path: path.clone(),
            config_path: config_path.to_path_buf(),
            writer,
            backoff: limits.backoff_min,
            retry_at: Instant::now(),
            trim_at: Instant::now(),
            limits,
            store: None,
            backlog: VecDeque::new(),
            backlog_bytes: 0,
            failures: 0,
            unswept: Vec::new(),
        };

        let spawned = std::thread::Builder::new()
            .name("zaz-records".to_string())
            .spawn(move || {
                thread.run();
                let _ = done_tx.send(());
            });
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "cannot start the run record writer, so no records are kept");
            return Self::off(
                RecordingState::Unavailable,
                format!("cannot start the run record writer: {e}"),
            );
        }

        Self {
            handle: Some(Arc::new(Handle {
                tx,
                shared,
                done: Mutex::new(Some(done_rx)),
                writer,
                flush,
                path,
            })),
            off: RecordingReport::default(),
        }
    }

    /// A recorder that writes to the store at `path`, whatever the user config says.
    #[cfg(test)]
    pub(crate) fn at(path: PathBuf, config_path: &Path) -> Self {
        Self::open(path, config_path, WriterKind::Daemon, Limits::default())
    }

    /// The longest [`Recorder::close`] takes.
    pub(crate) fn flush_bound(&self) -> Duration {
        self.handle
            .as_ref()
            .map_or(Duration::ZERO, |handle| handle.flush)
    }

    /// Whether anything is recorded. A caller with a record to build up over time asks first.
    pub(crate) fn is_on(&self) -> bool {
        self.handle.is_some()
    }

    /// Hand a record to the writer. This never blocks.
    pub(crate) fn record(&self, record: Record) {
        let Some(handle) = &self.handle else {
            return;
        };

        handle.shared.pending.fetch_add(1, Ordering::SeqCst);
        match handle.tx.try_send(Message::Record(Box::new(record))) {
            Ok(()) => {}
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                handle.shared.drop_pending();
            }
        }
    }

    /// Write what is waiting, for no longer than the flush bound, and warn of what was not.
    pub async fn close(&self) {
        let Some(handle) = &self.handle else {
            return;
        };

        let _ = handle.shared.closing.set(Instant::now() + handle.flush);
        // A full channel has the writer awake already.
        let _ = handle.tx.try_send(Message::Wake);

        let done = handle
            .done
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(done) = done else {
            return;
        };
        let _ = tokio::time::timeout(handle.flush, done).await;

        self.warn_unwritten("the store did not take them in time");
    }

    /// Warn of the records that are not on disk, for a caller that a signal stopped from waiting
    /// for them.
    pub fn warn_cut_off(&self) {
        self.warn_unwritten("a signal cut off the write");
    }

    fn warn_unwritten(&self, otherwise: &str) {
        let Some(handle) = &self.handle else {
            return;
        };

        let unwritten = handle.shared.pending.load(Ordering::SeqCst)
            + handle.shared.dropped.load(Ordering::SeqCst);
        let cause = handle.shared.health().problem.clone();
        // A daemon has already said why it cannot record. A `zaz run-tasks` run says it only here.
        let unsaid = handle.writer == WriterKind::Task && cause.is_some();

        if unwritten == 0 && !unsaid {
            return;
        }

        let cause = cause.unwrap_or_else(|| otherwise.to_string());
        tracing::warn!(records = unwritten, %cause, "run records were not written");
    }

    /// Records accepted and not yet written, and records lost.
    #[cfg(test)]
    pub(super) fn counts(&self) -> (u64, u64) {
        let handle = self.handle.as_ref().expect("a recorder that is on");

        (
            handle.shared.pending.load(Ordering::SeqCst),
            handle.shared.dropped.load(Ordering::SeqCst),
        )
    }

    #[cfg(test)]
    pub(super) fn unavailable(&self) -> Option<String> {
        self.handle.as_ref()?.shared.health().problem.clone()
    }
}

struct Writer {
    rx: Receiver<Message>,
    shared: Arc<Shared>,
    path: PathBuf,
    config_path: PathBuf,
    writer: WriterKind,
    limits: Limits,
    store: Option<Store>,

    /// Records waiting for the store to take them, oldest first.
    backlog: VecDeque<Record>,
    backlog_bytes: usize,

    failures: u32,
    backoff: Duration,
    retry_at: Instant,
    trim_at: Instant,

    /// Sibling stores still to look at since the last open.
    unswept: Vec<PathBuf>,
}

fn record_bytes(record: &Record) -> usize {
    let spawned: usize = record
        .spawned
        .iter()
        .map(|process| 32 + process.name.len() + process.command.len())
        .sum();

    128 + record.group.len()
        + record.name.len()
        + record.command.as_ref().map_or(0, String::len)
        + spawned
}

impl Writer {
    fn run(mut self) {
        loop {
            match self.rx.recv_timeout(self.wait()) {
                Ok(message) => self.take(message),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    let _ = self.shared.closing.set(Instant::now() + self.limits.flush);
                }
            }
            // Read before the channel is emptied. A writer that sees it set has then taken every
            // record sent before the close. Read after, a record and a close that came in between
            // would leave the record in the channel as the thread exits.
            let closing = self.shared.closing.get().copied();
            while let Ok(message) = self.rx.try_recv() {
                self.take(message);
            }

            let due = closing.is_some() || Instant::now() >= self.retry_at;
            if due && (self.store.is_none() || !self.backlog.is_empty()) {
                self.write();
            }

            match closing {
                Some(give_up) => {
                    if self.backlog.is_empty() || Instant::now() >= give_up {
                        return;
                    }
                    if self.failures > 0 {
                        std::thread::sleep(CLOSING_PAUSE);
                    }
                }
                None => {
                    if self.failures == 0 && self.backlog.is_empty() {
                        self.maintain();
                    }
                }
            }
        }
    }

    /// How long the thread may sleep before it has something to do.
    fn wait(&self) -> Duration {
        let now = Instant::now();

        if self.shared.closing.get().is_some() {
            Duration::ZERO
        } else if self.store.is_none() || self.failures > 0 {
            self.retry_at.saturating_duration_since(now)
        } else if !self.backlog.is_empty() || !self.unswept.is_empty() {
            Duration::ZERO
        } else {
            self.trim_at.saturating_duration_since(now)
        }
    }

    fn take(&mut self, message: Message) {
        let Message::Record(record) = message else {
            return;
        };

        let bytes = record_bytes(&record);
        if self.backlog.len() >= self.limits.backlog_records
            || self.backlog_bytes + bytes > self.limits.backlog_bytes
        {
            self.shared.drop_pending();
            return;
        }

        self.backlog_bytes += bytes;
        self.backlog.push_back(*record);
    }

    /// Open the store when it is not open, and write one batch.
    fn write(&mut self) {
        if self
            .store
            .as_ref()
            .is_some_and(|store| !store.still_current())
        {
            self.store = None;
        }

        if self.store.is_none() {
            match Store::open(&self.path, &self.config_path, &self.limits) {
                Ok(store) => {
                    self.store = Some(store);
                    self.trim_at = Instant::now();
                    self.unswept = retention::siblings(&self.path);
                }
                Err(e) => return self.failed(&e, true),
            }
        }

        let count = self.backlog.len().min(BATCH);
        if count > 0 {
            let Some(store) = &self.store else {
                return;
            };
            if let Err(e) = store.insert(self.backlog.iter().take(count), self.writer) {
                return self.failed(&e, false);
            }

            let written: usize = self.backlog.drain(..count).map(|r| record_bytes(&r)).sum();
            self.backlog_bytes -= written;
            self.shared
                .pending
                .fetch_sub(count as u64, Ordering::SeqCst);
        }

        self.succeeded();
    }

    fn failed(&mut self, error: &RecordsError, at_once: bool) {
        self.failures += 1;
        self.retry_at = Instant::now() + self.backoff;
        self.backoff = (self.backoff * 2).min(self.limits.backoff_max);

        if !at_once && self.failures < FAILURES_TO_UNAVAILABLE {
            return;
        }

        let mut health = self.shared.health();
        if health.problem.is_none() {
            health.since = EpochMillis::now();
            if self.writer == WriterKind::Daemon {
                tracing::warn!(error = %error, "run records cannot be written, and wait in memory");
            }
        }
        health.problem = Some(error.to_string());
    }

    fn succeeded(&mut self) {
        self.failures = 0;
        self.backoff = self.limits.backoff_min;

        let recovered = {
            let mut health = self.shared.health();
            let recovered = health.problem.take().is_some();
            if recovered {
                health.since = EpochMillis::now();
            }
            recovered
        };
        if recovered && self.writer == WriterKind::Daemon {
            let dropped = self.shared.dropped.load(Ordering::SeqCst);
            tracing::info!(dropped, "run records are being written again");
        }
    }

    /// One small step of upkeep, so that a record that arrives meanwhile is not kept waiting.
    fn maintain(&mut self) {
        let Some(store) = &self.store else {
            return;
        };

        if Instant::now() >= self.trim_at {
            match retention::trim_step(&store.conn, &self.limits).map_err(sql_error(&store.path)) {
                Ok(true) => {}
                Ok(false) => self.trim_at = Instant::now() + self.limits.trim_every,
                Err(e) => {
                    tracing::debug!(error = %e, "cannot trim the run records");
                    self.trim_at = Instant::now() + self.limits.trim_every;
                }
            }
        } else if let Some(sibling) = self.unswept.pop() {
            retention::sweep(&sibling, EpochMillis::now(), self.limits.sweep_age);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use tempfile::TempDir;

    use super::*;
    use crate::records::{read_records, RecordKind, RunEnd};
    use crate::store_path;

    /// A writer with no thread, which a test drives by hand.
    fn writer(dir: &TempDir) -> Writer {
        let (_, rx) = sync_channel(1);
        let limits = Limits::default();

        Writer {
            rx,
            shared: Arc::default(),
            path: store_path(dir.path(), Path::new("zaz.toml")),
            config_path: PathBuf::from("zaz.toml"),
            writer: WriterKind::Daemon,
            backoff: limits.backoff_min,
            retry_at: Instant::now(),
            trim_at: Instant::now(),
            limits,
            store: None,
            backlog: VecDeque::new(),
            backlog_bytes: 0,
            failures: 0,
            unswept: Vec::new(),
        }
    }

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Catches a daemon that warns at every retry of one outage.
    #[test]
    fn a_daemon_warns_once_each_time_recording_becomes_unavailable() {
        let sink = Sink::default();
        let captured = sink.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || captured.clone())
            .finish();
        let _default = tracing::subscriber::set_default(subscriber);
        // With one dispatcher alive, a call site that another test's thread reaches first is
        // cached as never enabled. A second one makes tracing ask them all.
        let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let warnings = || {
            String::from_utf8_lossy(&sink.0.lock().unwrap())
                .matches("cannot be written")
                .count()
        };
        let dir = TempDir::new().unwrap();
        let mut writer = writer(&dir);
        let locked = RecordsError::Locked {
            path: dir.path().to_path_buf(),
        };

        for _ in 0..5 {
            writer.failed(&locked, true);
        }
        assert_eq!(warnings(), 1);

        writer.succeeded();
        writer.failed(&locked, true);
        assert_eq!(warnings(), 2);
    }

    /// Catches a time that moves at every retry of one outage, or that keeps the outage's time
    /// once records are written again.
    #[test]
    fn the_time_of_an_outage_is_set_when_it_begins_and_when_it_ends() {
        let dir = TempDir::new().unwrap();
        let mut writer = writer(&dir);
        let locked = RecordsError::Locked {
            path: dir.path().to_path_buf(),
        };
        let marked = EpochMillis::from_millis(1);
        let set_since = |writer: &Writer| writer.shared.health().since = marked;
        let since = |writer: &Writer| writer.shared.health().since;

        set_since(&writer);
        writer.succeeded();
        assert_eq!(since(&writer), marked, "a write that was never refused");

        writer.failed(&locked, true);
        assert!(since(&writer) > marked);
        set_since(&writer);
        writer.failed(&locked, true);
        assert_eq!(since(&writer), marked, "a retry");

        writer.succeeded();
        assert!(since(&writer) > marked);
    }

    /// Catches an exit that leaves a record in the channel, such as a closing writer that takes one
    /// message a turn and leaves once its backlog is empty. It cannot force a record and a close
    /// into the middle of a turn, since the loop calls out to nothing there.
    #[test]
    fn a_closing_writer_empties_the_channel_before_it_exits() {
        let dir = TempDir::new().unwrap();
        let (tx, rx) = sync_channel(2);
        let mut writer = writer(&dir);
        writer.rx = rx;
        let path = writer.path.clone();
        writer
            .shared
            .closing
            .set(Instant::now() + writer.limits.flush)
            .unwrap();
        for name in ["a", "b"] {
            let record = Record {
                kind: RecordKind::Task,
                group: "g".to_string(),
                name: name.to_string(),
                command: None,
                started: EpochMillis::from_millis(1),
                finished: EpochMillis::from_millis(2),
                duration: Duration::from_millis(1),
                ready: None,
                usage: None,
                end: RunEnd::Exited(0),
                stopper: None,
                trigger: None,
                spawned: Vec::new(),
            };
            writer.shared.pending.fetch_add(1, Ordering::SeqCst);
            tx.send(Message::Record(Box::new(record))).unwrap();
        }

        writer.run();

        let written = read_records(&path, &[RecordKind::Task]).unwrap();
        assert_eq!(written.len(), 2);
    }

    /// Catches an upkeep step that sweeps every sibling, which would keep a queued record waiting.
    #[test]
    fn one_step_of_upkeep_sweeps_one_sibling() {
        let dir = TempDir::new().unwrap();
        let mut writer = writer(&dir);
        let siblings: Vec<PathBuf> = ["one.toml", "two.toml", "three.toml"]
            .iter()
            .map(|name| {
                let config = dir.path().join(name);
                let path = store_path(dir.path(), &config);
                Store::open(&path, &config, &writer.limits).unwrap();
                path
            })
            .collect();
        writer.store =
            Some(Store::open(&writer.path, &writer.config_path, &writer.limits).unwrap());
        writer.trim_at = Instant::now() + Duration::from_secs(60);
        writer.unswept = siblings.clone();

        writer.maintain();

        let left = siblings.iter().filter(|path| path.exists()).count();
        assert_eq!(left, 2);
    }
}
