//! Error types for the MCP server.

use std::path::PathBuf;
use thiserror::Error;

/// Errors that can occur while running the MCP server or servicing tools.
#[derive(Debug, Error)]
pub enum McpError {
    /// I/O failure on the stdio transport or the daemon socket connection.
    #[error("mcp transport error: {0}")]
    Io(#[from] std::io::Error),

    /// Failure raised by the rmcp service layer (initialize, dispatch, shutdown).
    #[error("mcp service error: {0}")]
    Serve(String),

    /// The daemon socket exists in resolution but no process is listening on it.
    #[error("daemon is not running at {}", socket.display())]
    DaemonNotRunning { socket: PathBuf },

    /// A daemon holds the socket's lock, and nothing can connect to it.
    #[error("the daemon at {} is running, but takes no connections", socket.display())]
    DaemonClosed { socket: PathBuf },

    /// Could not locate a zaz project from the current working directory.
    #[error("no zaz config found at or above {}", start_dir.display())]
    NoConfig { start_dir: PathBuf },

    /// Underlying daemon library error (socket resolution, serialization, etc.).
    #[error("daemon error: {0}")]
    Daemon(#[from] zaz_daemon::DaemonError),

    /// Configuration loading or validation error.
    #[error("config error: {0}")]
    Config(#[from] zaz_config::ConfigError),

    /// The daemon returned a response shape the client did not expect.
    #[error("unexpected daemon response: {0}")]
    UnexpectedResponse(String),

    /// The daemon predates a request this build sends, so it answered with an unknown-request
    /// error.
    #[error("the running daemon is too old to provide {feature}")]
    DaemonTooOld { feature: &'static str },

    /// The daemon's answer did not say whether it is a workspace supervisor.
    #[error("could not tell whether the daemon serves a workspace: {0}")]
    KindUnknown(String),

    /// A request named a workspace project, and the daemon serves a single config. Such a daemon
    /// ignores the name, so the request was not sent.
    #[error(
        "project '{project}' names a project of a workspace, and the daemon at {} serves only \
         {config_path}",
        socket.display()
    )]
    ProjectOutsideWorkspace {
        project: String,
        socket: PathBuf,
        config_path: String,
    },

    /// The daemon understood the request but refused to perform the operation,
    /// e.g. an unknown group name or a config reload that fails to parse.
    #[error("daemon refused {operation}: {message}")]
    DaemonRefused {
        operation: &'static str,
        message: String,
    },
}

impl McpError {
    /// Recovery suggestion for variants where a concrete next step exists.
    /// Returns `None` for terminal errors with no actionable recovery.
    pub fn hint(&self) -> Option<&'static str> {
        match self {
            // `zaz mcp` may have been pointed at a socket that a bare start would not use.
            Self::DaemonNotRunning { .. } => Some(
                "start it with `zaz` or `zaz start`, adding any `--socket` or `--config` that \
                 `zaz mcp` was given",
            ),
            Self::DaemonClosed { .. } => {
                Some("it is starting, or still stopping its services; try again in a moment")
            }
            Self::NoConfig { .. } => {
                Some("run `zaz mcp` from a project directory containing zaz.toml or zaz.json")
            }
            // `zaz restart` finds its config from where it runs, and not from the socket.
            Self::DaemonTooOld { .. } => Some(
                "to replace it with this version of zaz, run `zaz restart` with the `--config` of its \
                 project, and with the `--socket` that `zaz mcp` was given, if any",
            ),
            Self::ProjectOutsideWorkspace { .. } => Some(
                "leave out `project` to use that config, or point `zaz mcp` at the workspace's \
                 socket with `--socket`",
            ),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_not_running_display_omits_recovery_prose() {
        let err = McpError::DaemonNotRunning {
            socket: PathBuf::from("/tmp/zaz.sock"),
        };
        let msg = err.to_string();
        assert!(msg.contains("daemon is not running at"));
        assert!(msg.contains("/tmp/zaz.sock"));
        assert!(!msg.contains("zaz start"));
    }

    #[test]
    fn daemon_not_running_hint_returns_recovery_prose() {
        let err = McpError::DaemonNotRunning {
            socket: PathBuf::from("/tmp/zaz.sock"),
        };
        assert_eq!(
            err.hint(),
            Some(
                "start it with `zaz` or `zaz start`, adding any `--socket` or `--config` that \
                 `zaz mcp` was given"
            )
        );
    }

    #[test]
    fn no_config_display_omits_recovery_prose() {
        let err = McpError::NoConfig {
            start_dir: PathBuf::from("/tmp/elsewhere"),
        };
        let msg = err.to_string();
        assert!(msg.contains("no zaz config found at or above"));
        assert!(msg.contains("/tmp/elsewhere"));
        assert!(!msg.contains("zaz mcp"));
        assert!(!msg.contains("zaz.toml"));
    }

    #[test]
    fn no_config_hint_returns_recovery_prose() {
        let err = McpError::NoConfig {
            start_dir: PathBuf::from("/tmp/elsewhere"),
        };
        assert_eq!(
            err.hint(),
            Some("run `zaz mcp` from a project directory containing zaz.toml or zaz.json")
        );
    }

    #[test]
    fn daemon_too_old_names_the_feature_and_says_how_to_restart() {
        let err = McpError::DaemonTooOld {
            feature: "the loaded environment report",
        };
        let hint = err.hint().unwrap();

        assert_eq!(
            err.to_string(),
            "the running daemon is too old to provide the loaded environment report"
        );
        for part in ["`zaz restart`", "`--config`", "`--socket`"] {
            assert!(hint.contains(part), "{hint}");
        }
    }

    #[test]
    fn other_variants_have_no_hint() {
        assert_eq!(McpError::Serve("x".into()).hint(), None);
        assert_eq!(McpError::UnexpectedResponse("y".into()).hint(), None);
        assert_eq!(
            McpError::DaemonRefused {
                operation: "restart_group",
                message: "unknown".into(),
            }
            .hint(),
            None
        );
    }
}
