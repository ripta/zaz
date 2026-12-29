//! Error types for the daemon.

use crate::peer::SocketReason;
use crate::state::LoadError;
use crate::state_dir::RefusalReason;
use std::path::PathBuf;
use thiserror::Error;

/// Errors that can occur in the daemon.
#[derive(Debug, Error)]
pub enum DaemonError {
    /// The daemon could not set up its socket or the lock beside it.
    #[error("failed to bind to socket: {0}")]
    Bind(#[source] std::io::Error),

    /// A client could not reach the daemon's socket.
    #[error("failed to connect to {}: {source}", socket.display())]
    Connect {
        socket: PathBuf,
        source: std::io::Error,
    },

    /// Reading or writing an open connection failed, on either end of it.
    #[error("socket connection failed: {0}")]
    Connection(#[source] std::io::Error),

    /// A directory zaz keeps its files in could not be made or looked at.
    #[error("failed to use the directory {}: {source}", dir.display())]
    Directory {
        dir: PathBuf,
        source: std::io::Error,
    },

    /// zaz will not use the `/tmp` fallback. The advice is part of the message, since some
    /// clients pass the message on and drop any hint.
    #[error(
        "{} {reason}, so zaz will not use it. {}",
        dir.display(),
        reason.advice()
    )]
    FallbackRefused { dir: PathBuf, reason: RefusalReason },

    /// zaz will not use a socket, because of who serves it, or because the connect was denied or
    /// found the server too busy. The advice is part of the message, as for the fallback.
    #[error("{}. {advice}", reason.statement(socket))]
    SocketRefused {
        socket: PathBuf,
        reason: SocketReason,
        advice: String,
    },

    /// Another live daemon already serves the socket.
    #[error("daemon already running (socket {} is held by another daemon)", socket.display())]
    AlreadyRunning {
        /// The socket the other daemon serves.
        socket: PathBuf,
    },

    /// Configuration error.
    #[error("configuration error: {}", format_config_error(.0))]
    Config(#[from] zaz_config::ConfigError),

    /// One or more `env_file`s could not be loaded.
    #[error("{}", format_env_file_errors(.0))]
    EnvFile(Vec<zaz_config::EnvFileError>),

    /// An `env_command` failed.
    #[error("{}", .0.with_code())]
    EnvCommand(Box<crate::env_command::EnvCommandError>),

    /// The thread that loads and evaluates a config panicked.
    #[error("loading the config panicked")]
    EvaluationPanicked,

    /// The thread that loads and evaluates a config could not start.
    #[error("could not start the thread that loads the config: {0}")]
    EvaluationThread(std::io::Error),

    /// Watch error.
    #[error("watch error: {0}")]
    Watch(#[from] zaz_watch::WatchError),

    /// Process error.
    #[error("process error: {0}")]
    Process(#[from] zaz_process::ProcessError),

    /// Serialization error.
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    /// Group not found.
    #[error("group not found: {0}")]
    GroupNotFound(String),

    /// The group holds no task or service of this name.
    #[error("process '{process}' not found in group '{group}'")]
    ProcessNotFound { group: String, process: String },

    /// A restart named a service whose group has not started its services. Starting it would skip
    /// what the group still waits for.
    #[error(
        "the group has not started its services: {reason}. To start it anyway, restart the whole \
         group, as `zaz restart-group` does"
    )]
    ServicesNotStarted { reason: NotStarted },

    /// Cyclic dependency detected.
    #[error("cyclic dependency detected involving: {0}")]
    CyclicDependency(String),

    /// Variable expansion error.
    #[error("variable expansion error: {0}")]
    VarExpansion(String),

    /// Socket target could not be resolved from the current location.
    #[error("could not resolve daemon socket from {}", start_dir.display())]
    SocketResolution { start_dir: PathBuf },

    /// Workspace socket target could not be resolved from the current location.
    #[error("could not resolve workspace socket from {}", start_dir.display())]
    WorkspaceSocketResolution { start_dir: PathBuf },

    /// Log storage backend reported an error.
    #[error("log storage error: {0}")]
    LogStorage(#[from] LogStorageError),
}

/// Why a group has not started its services.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotStarted {
    /// These dependencies are not ready yet.
    WaitsFor(Vec<String>),
    /// It was skipped, and these dependencies still read as failed or skipped.
    SkippedBehind(Vec<String>),
    /// Its own tasks have to pass first.
    TasksUnfinished,
    /// One of its own tasks failed.
    TaskFailed,
}

impl std::fmt::Display for NotStarted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WaitsFor(groups) => write!(f, "it is waiting for {}", named_groups(groups)),
            Self::SkippedBehind(groups) if groups.is_empty() => {
                f.write_str("it was skipped because a group it depends on failed")
            }
            Self::SkippedBehind(groups) => write!(
                f,
                "it was skipped because {} failed or was skipped",
                named_groups(groups)
            ),
            Self::TasksUnfinished => f.write_str("its tasks have not finished"),
            Self::TaskFailed => f.write_str("one of its tasks failed"),
        }
    }
}

fn named_groups(groups: &[String]) -> String {
    let names: Vec<String> = groups
        .iter()
        .map(|name| format!("group '{name}'"))
        .collect();

    names.join(" and ")
}

/// A validation failure with one line per error, each ending in its code. Any other config error
/// keeps its own message.
fn format_config_error(error: &zaz_config::ConfigError) -> String {
    match error {
        zaz_config::ConfigError::Validation(errors) => errors.display_with_codes(),
        other => other.to_string(),
    }
}

/// One line per error, each ending in its code.
fn format_env_file_errors(errors: &[zaz_config::EnvFileError]) -> String {
    errors
        .iter()
        .map(|e| format!("{e} [{}]", e.code()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Errors that can occur in a log storage backend.
///
/// The in-memory backend currently never returns these, but every variant maps
/// to a failure mode that the persistent SQLite backend must be able to surface
/// without silently dropping API log history.
#[derive(Debug, Error)]
pub enum LogStorageError {
    /// Failed to open the backing store.
    #[error("failed to open log storage: {0}")]
    Open(String),

    /// Failed to initialize the storage schema.
    #[error("failed to initialize log storage schema: {0}")]
    SchemaInit(String),

    /// Write to the backing store failed.
    #[error("failed to write logs: {0}")]
    Write(String),

    /// Query against the backing store failed.
    #[error("failed to query logs: {0}")]
    Query(String),

    /// Acquiring the write lock on the log database timed out. Another zaz process may hold it.
    #[error(
        "timed out waiting for the write lock on the log database {}: another zaz process may hold it",
        path.display()
    )]
    LockTimeout { path: PathBuf },

    /// Retention sweep failed.
    #[error("failed to enforce log retention: {0}")]
    Retention(String),

    /// Lines wait for SQLite to accept them, so a read by number would miss them.
    #[error("{pending} log lines are waiting for SQLite to accept writes: {cause}")]
    Backlog { pending: usize, cause: String },
}

/// Why a run record store could not be opened, read, or written.
#[derive(Debug, Error)]
pub enum RecordsError {
    #[error("cannot use {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("run record store {}: {source}", path.display())]
    Sqlite {
        path: PathBuf,
        #[source]
        source: rusqlite::Error,
    },

    #[error("another zaz process holds the lock {}", path.display())]
    Locked { path: PathBuf },

    #[error(
        "the run record store {} was written by a newer zaz (schema version {version}): \
         delete it to record with this build",
        path.display()
    )]
    Newer { path: PathBuf, version: i32 },
}

impl DaemonError {
    /// A stable code for the failure. A load failure reports the code of its first error.
    pub fn code(&self) -> &'static str {
        match self {
            Self::EnvFile(errors) => errors.first().map_or("env_file_error", |e| e.code()),
            Self::EnvCommand(error) => error.code(),
            Self::Config(error) => error.code(),
            Self::EvaluationPanicked => "evaluation_panicked",
            Self::EvaluationThread(_) => "evaluation_unavailable",
            Self::CyclicDependency(_) => "dependency_cycle",
            Self::Watch(_) => "watch_error",
            Self::LogStorage(_) => "log_storage_error",
            Self::FallbackRefused { .. } => "fallback_refused",
            Self::SocketRefused { .. } => "socket_refused",
            _ => "load_failed",
        }
    }

    /// Whether zaz refused to go on, as opposed to finding no daemon. A client must report a
    /// refusal as itself, since starting a daemon would fail for the same reason.
    pub fn is_refusal(&self) -> bool {
        matches!(
            self,
            Self::FallbackRefused { .. } | Self::SocketRefused { .. }
        )
    }

    /// Whether a connect succeeded and found another user serving the socket. Nothing this user
    /// does while a client runs makes that server theirs, unlike the other refusals.
    ///
    /// Another user's zaz daemon keeps its socket to its owner, so a connect to one is usually
    /// denied, and that refusal does not count.
    pub fn is_peer_refusal(&self) -> bool {
        matches!(
            self,
            Self::SocketRefused {
                reason: SocketReason::OtherUser { .. },
                ..
            }
        )
    }

    /// Whether a server listens and is too busy to take the connect. That passes on its own, so a
    /// launcher polling a daemon counts it as no answer yet. A check made before a spawn or a bind
    /// still treats it as a refusal, so a live socket is never removed.
    pub fn is_busy_refusal(&self) -> bool {
        matches!(
            self,
            Self::SocketRefused {
                reason: SocketReason::Busy,
                ..
            }
        )
    }

    /// This failure in the form a daemon reports as its `load_error`.
    pub fn to_load_error(&self) -> LoadError {
        let error = LoadError::new(self.code(), self.to_string());

        match self.hint() {
            Some(hint) => error.with_hint(hint),
            None => error,
        }
    }

    /// Recovery suggestion for variants where a concrete next step exists.
    /// Returns `None` for terminal errors with no actionable recovery.
    pub fn hint(&self) -> Option<String> {
        match self {
            Self::EnvFile(errors) => errors.first().and_then(|e| e.hint()).map(str::to_string),
            Self::EnvCommand(errors) => errors.hint().map(str::to_string),
            Self::Config(zaz_config::ConfigError::Validation(errors)) => {
                errors.iter().next().and_then(|e| e.hint.clone())
            }
            Self::AlreadyRunning { .. } => Some(
                "attach with `zaz` or `zaz status`, or run `zaz stop` before starting another"
                    .to_string(),
            ),
            Self::SocketResolution { .. } => Some(
                "run this command from a zaz project directory or pass --socket <PATH>".to_string(),
            ),
            Self::WorkspaceSocketResolution { .. } => Some(
                "create a .zaz/ workspace root above your configs or pass --socket <PATH>"
                    .to_string(),
            ),
            Self::LogStorage(LogStorageError::LockTimeout { .. }) => Some(
                "wait for the other zaz process on this config to finish, or stop it, then run \
                 this command again"
                    .to_string(),
            ),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_resolution_display_omits_recovery_prose() {
        let err = DaemonError::SocketResolution {
            start_dir: PathBuf::from("/tmp/outside"),
        };
        let msg = err.to_string();
        assert!(msg.contains("could not resolve daemon socket from"));
        assert!(msg.contains("/tmp/outside"));
        assert!(!msg.contains("--socket"));
        assert!(!msg.contains("zaz project directory"));
    }

    #[test]
    fn socket_resolution_hint_returns_recovery_prose() {
        let err = DaemonError::SocketResolution {
            start_dir: PathBuf::from("/tmp/outside"),
        };
        assert_eq!(
            err.hint().as_deref(),
            Some("run this command from a zaz project directory or pass --socket <PATH>")
        );
    }

    #[test]
    fn workspace_socket_resolution_display_omits_recovery_prose() {
        let err = DaemonError::WorkspaceSocketResolution {
            start_dir: PathBuf::from("/tmp/outside"),
        };
        let msg = err.to_string();
        assert!(msg.contains("could not resolve workspace socket from"));
        assert!(msg.contains("/tmp/outside"));
        assert!(!msg.contains("--socket"));
        assert!(!msg.contains(".zaz/"));
    }

    #[test]
    fn workspace_socket_resolution_hint_returns_recovery_prose() {
        let err = DaemonError::WorkspaceSocketResolution {
            start_dir: PathBuf::from("/tmp/outside"),
        };
        assert_eq!(
            err.hint().as_deref(),
            Some("create a .zaz/ workspace root above your configs or pass --socket <PATH>")
        );
    }

    #[test]
    fn a_validation_failure_carries_a_code_on_every_line_and_the_first_hint() {
        let toml =
            "[[group]]\nname = \"api\"\npatterns = [\"*\"]\nenv_flie = \".env\"\nbogus = 1\n";
        let error = DaemonError::from(zaz_config::parse_toml(toml).unwrap_err());

        let message = error.to_string();
        assert_eq!(message.matches("[unknown_key]").count(), 2, "{message}");
        assert_eq!(error.code(), "unknown_key");
        assert_eq!(error.hint().as_deref(), Some("did you mean 'env_file'?"));
        assert_eq!(
            error.to_load_error().hint.as_deref(),
            Some("did you mean 'env_file'?")
        );
    }

    #[test]
    fn a_non_validation_config_failure_uses_the_shared_code() {
        let error = DaemonError::from(zaz_config::parse_toml("invalid = [").unwrap_err());

        assert_eq!(error.code(), "parse_error");
    }

    #[test]
    fn an_env_file_read_timeout_names_the_field_and_path_and_hints_at_pipes() {
        let error = DaemonError::EnvFile(vec![zaz_config::EnvFileError {
            config: PathBuf::from("/p/zaz.toml"),
            field: "settings env_file".to_string(),
            path: PathBuf::from("/p/slow.env"),
            kind: zaz_config::EnvFileErrorKind::Timeout {
                limit: std::time::Duration::from_secs(120),
            },
        }]);

        assert_eq!(error.code(), "env_file_read_timeout");

        let text = error.to_string();
        assert!(text.contains("settings env_file"), "{text}");
        assert!(text.contains("/p/slow.env"), "{text}");
        assert!(text.contains("did not finish within 120s"), "{text}");
        assert!(error.hint().unwrap().contains("named pipe"));
    }

    #[test]
    fn other_variants_have_no_hint() {
        assert_eq!(DaemonError::GroupNotFound("x".into()).hint(), None);
        assert_eq!(DaemonError::CyclicDependency("y".into()).hint(), None);
    }

    #[test]
    fn log_storage_error_wraps_into_daemon_error() {
        let err: DaemonError = LogStorageError::Write("disk full".into()).into();
        assert_eq!(
            err.to_string(),
            "log storage error: failed to write logs: disk full"
        );
    }
}
