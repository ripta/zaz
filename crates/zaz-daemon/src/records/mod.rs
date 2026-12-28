//! The raw record of each run, kept in one SQLite store per config.
//!
//! A [`Recorder`] hands records to a writer thread and never waits for it, so a slow or broken disk
//! cannot hold up the run that is being recorded. The store's file name and the protocol of the
//! lock file beside it are shared between builds, since several of them can write to one store.

mod figures;
mod query;
mod report;
mod retention;
mod store;
mod writer;

#[cfg(test)]
mod tests;

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use zaz_config::RecordsSetting;
use zaz_process::Usage;

use crate::state_dir::state_dir_base;
use crate::time::EpochMillis;

pub(crate) use figures::Definition;
pub(crate) use query::{answer, RecordsQuery};
pub use report::{
    DefinitionState, EndKind, Figures, LeftOut, Outcomes, RecordTarget, RecordingReport,
    RecordingState, RecordsReport, RunKind, RunReport, StoreRead, UsageReport,
};
pub use store::{read_records, store_path};
pub use writer::Recorder;
pub(crate) use writer::RecordsReader;

/// Hold the lock of the store at `path` as a newer zaz's raise would, so that no read gets it.
#[cfg(test)]
pub(crate) fn hold_lock(path: &Path) -> impl Drop {
    store::lock_file(
        &store::lock_path(path),
        store::Hold::Exclusive,
        false,
        Duration::from_secs(20),
    )
    .expect("the writer lets the lock go")
}

/// What a record is of. A reader names the kinds it wants, so a kind added later never reaches it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordKind {
    Task,
    Group,
    /// One service process, from its spawn to its observed end.
    Service,
    /// Written by a newer build.
    Unknown,
}

impl RecordKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Group => "group",
            Self::Service => "service",
            Self::Unknown => "unknown",
        }
    }

    fn parse(text: &str) -> Self {
        match text {
            "task" => Self::Task,
            "group" => Self::Group,
            "service" => Self::Service,
            _ => Self::Unknown,
        }
    }
}

/// What zaz observed of the end of a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunEnd {
    Exited(i32),
    Signaled(i32),
    /// No process was started: the spawn or the expansion of the command failed.
    NeverSpawned(String),
    /// A process was started, and how it ended could not be learned.
    Unobserved(String),
    /// A group run that reached `Ready`.
    Ready,
    /// A group run that failed.
    Failed,
    /// A group run that was cut short, for the reason in the record's stopper.
    Cut,
    /// Written by a newer build.
    Unknown,
}

/// Why zaz decided to stop a run, when it did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stopper {
    Limit,
    Shutdown,
    Interrupt,
    Restart,
    FileChange,
    Reload,
    /// A dependency restarted.
    DependencyCascade,
    /// A reason a newer build wrote. The run was still stopped by zaz.
    #[serde(other)]
    Unknown,
}

impl Stopper {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Limit => "limit",
            Self::Shutdown => "shutdown",
            Self::Interrupt => "interrupt",
            Self::Restart => "restart",
            Self::FileChange => "file_change",
            Self::Reload => "reload",
            Self::DependencyCascade => "dependency_cascade",
            Self::Unknown => "unknown",
        }
    }

    fn parse(text: &str) -> Self {
        match text {
            "limit" => Self::Limit,
            "shutdown" => Self::Shutdown,
            "interrupt" => Self::Interrupt,
            "restart" => Self::Restart,
            "file_change" => Self::FileChange,
            "reload" => Self::Reload,
            "dependency_cascade" => Self::DependencyCascade,
            _ => Self::Unknown,
        }
    }
}

/// What started a group run or a service's process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerKind {
    Startup,
    FileChange,
    ManualRestart,
    ServiceRestart,
    Reload,
    DependencyReady,
    /// A service that exited by itself was started again.
    CrashRestart,
    /// Written by a newer build.
    #[serde(other)]
    Unknown,
}

impl TriggerKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Startup => "startup",
            Self::FileChange => "file_change",
            Self::ManualRestart => "manual_restart",
            Self::ServiceRestart => "service_restart",
            Self::Reload => "reload",
            Self::DependencyReady => "dependency_ready",
            Self::CrashRestart => "crash_restart",
            Self::Unknown => "unknown",
        }
    }

    fn parse(text: &str) -> Self {
        match text {
            "startup" => Self::Startup,
            "file_change" => Self::FileChange,
            "manual_restart" => Self::ManualRestart,
            "service_restart" => Self::ServiceRestart,
            "reload" => Self::Reload,
            "dependency_ready" => Self::DependencyReady,
            "crash_restart" => Self::CrashRestart,
            _ => Self::Unknown,
        }
    }
}

/// Which kind of process wrote a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriterKind {
    Daemon,
    /// A `zaz run-tasks` run with no daemon.
    Task,
    #[serde(other)]
    Unknown,
}

impl WriterKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Daemon => "daemon",
            Self::Task => "task",
            Self::Unknown => "unknown",
        }
    }

    fn parse(text: &str) -> Self {
        match text {
            "daemon" => Self::Daemon,
            "task" => Self::Task,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SpawnedKind {
    Task,
    Service,
    #[serde(other)]
    Unknown,
}

/// A process that a group run spawned, with its command as written in the config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnedProcess {
    pub kind: SpawnedKind,
    pub name: String,
    pub command: String,
}

/// One run, or one service lifetime, that ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub kind: RecordKind,
    pub group: String,
    /// Empty for a group run.
    pub name: String,
    /// The command as written in the config, before any expansion. A group run has none.
    pub command: Option<String>,
    pub started: EpochMillis,
    pub finished: EpochMillis,
    /// How long the run took while the machine was awake.
    pub duration: Duration,
    /// How long a service took to pass its readiness check, when it has one and it passed.
    pub ready: Option<Duration>,
    /// What the run's processes used. A group run has none.
    pub usage: Option<Usage>,
    pub end: RunEnd,
    pub stopper: Option<Stopper>,
    pub trigger: Option<TriggerKind>,
    pub spawned: Vec<SpawnedProcess>,
}

/// A record as a store holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredRecord {
    /// Issued by the store. A higher one was written later.
    pub id: i64,
    pub record: Record,
    pub writer: WriterKind,
    pub version: String,
}

/// The bounds of a recorder and its store. Only tests use anything but the default.
#[derive(Debug, Clone)]
struct Limits {
    channel: usize,
    backlog_records: usize,
    backlog_bytes: usize,
    backoff_min: Duration,
    backoff_max: Duration,
    lock_wait: Duration,
    busy_timeout: Duration,
    flush: Duration,
    trim_every: Duration,
    records_per_process: u64,
    /// The bound of a service's crash restarts, counted apart from its other records.
    crash_restarts_per_process: u64,
    max_bytes: u64,
    delete_batch: usize,
    sweep_age: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            channel: 1_024,
            backlog_records: 10_000,
            backlog_bytes: 8 * 1024 * 1024,
            backoff_min: Duration::from_millis(250),
            backoff_max: Duration::from_secs(5),
            lock_wait: Duration::from_secs(1),
            busy_timeout: Duration::from_secs(1),
            flush: FLUSH_BOUND,
            trim_every: Duration::from_secs(60),
            records_per_process: 10_000,
            crash_restarts_per_process: 1_000,
            max_bytes: 64 * 1024 * 1024,
            delete_batch: 500,
            sweep_age: Duration::from_secs(90 * 24 * 60 * 60),
        }
    }
}

/// The longest an exit waits for records to be written.
pub const FLUSH_BOUND: Duration = Duration::from_secs(2);

impl Recorder {
    /// A recorder for the config at `config_path`, as the user config asks for.
    ///
    /// Recording never fails what it records, so this has no error. When it cannot record, it says
    /// why and returns a recorder that does nothing.
    pub fn start(config_path: &Path, writer: WriterKind) -> Self {
        match zaz_config::read_records_setting() {
            RecordsSetting::Enabled => {}
            RecordsSetting::Disabled => {
                return Self::off(
                    RecordingState::Off,
                    "`enabled = false` under `[records]` in the user config",
                )
            }
            RecordsSetting::Unreadable(problem) => {
                tracing::warn!(
                    %problem,
                    "cannot tell whether run records are enabled, so none are kept"
                );
                return Self::off(
                    RecordingState::Unavailable,
                    format!("cannot tell whether run records are enabled: {problem}"),
                );
            }
        }

        let Some(base) = state_dir_base() else {
            tracing::warn!(
                "no state directory: set XDG_STATE_HOME or HOME to an absolute path to keep run records"
            );
            return Self::off(
                RecordingState::Unavailable,
                "no state directory: set XDG_STATE_HOME or HOME to an absolute path",
            );
        };

        Self::open(
            store_path(&base, config_path),
            config_path,
            writer,
            Limits::default(),
        )
    }
}
