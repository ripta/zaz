//! Background daemon and API server for zaz.
//!
//! Provides a Unix socket API for controlling zaz and querying state.

mod api;
mod console;
mod daemon_lock;
mod dependency;
mod detached;
mod engine;
mod env;
mod env_command;
mod env_report;
mod error;
mod evaluate;
mod host;
mod json_line;
mod log_layer;
mod log_storage;
mod log_storage_sqlite;
mod log_store;
pub mod notify;
mod peer;
mod records;
mod run_record;
mod server;
mod silenced_runs;
mod sources;
mod sqlite;
mod state;
mod state_dir;
mod target;
mod time;

pub use api::{
    is_unknown_request_error, ApiRequest, ApiResponse, EngineCommand, LogLine, LogSource,
    NumberedForm, NumberedLine, OutputKind, NOT_IN_WORKSPACE_MODE,
};
pub use console::{end_console_line, ConsoleLog};
pub use daemon_lock::{DaemonLock, LockHolder, LockProbe};
pub use engine::Engine;
pub use env_command::{EnvCommandError, EnvCommandErrorKind};
pub use env_report::{
    EnvLevel, EnvReport, EnvSourceKind, EnvSourceReport, EnvStart, GroupEnvReport, ProcessEnvReport,
};
pub use error::{DaemonError, LogStorageError, NotStarted, RecordsError};
pub use host::{DaemonHost, RunOutcome};
pub use json_line::JsonLine;
pub use log_layer::DaemonLogLayer;
pub use log_storage::{LogQuery, LogQueryResult, LogStorage, LogStorageStats};
pub use peer::SocketReason;
pub use records::{
    read_records, store_path, DefinitionState, EndKind, Figures, LeftOut, Outcomes, Record,
    RecordKind, RecordTarget, Recorder, RecordingReport, RecordingState, RecordsReport, RunEnd,
    RunKind, RunReport, SpawnedKind, SpawnedProcess, Stopper, StoreRead, StoredRecord, TriggerKind,
    UsageReport, WriterKind, FLUSH_BOUND,
};
pub use run_record::{RunRecord, SpawnedGroup};
pub use server::{
    discover_config_upward, discover_workspace_root_upward, resolve_control_target, resolve_target,
    resolve_workspace_socket, socket_path_for_config, Client, Replies, Server,
};
pub use sources::{misspelled_sources, MisspelledSource};
pub use state::{
    DaemonState, DaemonStatus, GroupState, GroupStatus, LoadError, MemberError, MemberState,
    PendingWatch, ProcessState, ProcessStatus,
};
pub use state_dir::{log_dir, secure_fallback, RefusalReason};
pub use target::{ConfigOrigin, DaemonTarget};
pub use time::EpochMillis;

/// The version of this build of zaz. Every crate of the workspace shares it.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
