//! Daemon client wrapper used by MCP tools.
//!
//! Each call opens a fresh connection to the daemon at the supplied
//! `socket_path` (resolved once by the bin), sends one request, and returns
//! the typed response. Errors are mapped to actionable [`McpError`] variants
//! so tool handlers can surface useful messages to the agent (e.g.,
//! "daemon is not running, start it with `zaz` or `zaz start`").

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use zaz_config::Config;
use zaz_daemon::{
    discover_config_upward, is_unknown_request_error, ApiRequest, ApiResponse, Client, DaemonLock,
    DaemonState, EnvReport, LogLine, RecordsReport,
};

use crate::error::McpError;
use crate::kind::{probe_kind, DaemonKind};
use crate::types::LogsRequest;

/// Result of a paginated logs query, mirroring the daemon's `ApiResponse::Logs` shape.
#[derive(Debug, Clone)]
pub struct LogsPage {
    pub name: String,
    pub lines: Vec<LogLine>,
    pub total_count: Option<usize>,
    pub has_more: Option<bool>,
    pub offset: Option<usize>,
}

/// Fetch the daemon's overall state.
pub async fn fetch_status(socket_path: &Path) -> Result<DaemonState, McpError> {
    let mut client = open_client(socket_path).await?;
    match client.request(&ApiRequest::Status).await? {
        ApiResponse::Status { state } => Ok(state),
        ApiResponse::Error { message } => Err(McpError::UnexpectedResponse(message)),
        other => Err(McpError::UnexpectedResponse(format!(
            "expected Status, got {:?}",
            other
        ))),
    }
}

/// Fetch a paginated page of logs.
pub async fn fetch_logs(socket_path: &Path, req: &LogsRequest) -> Result<LogsPage, McpError> {
    let name = req.name.clone().unwrap_or_else(|| "*".to_string());
    let mut client = open_client_for(socket_path, req.project.as_deref()).await?;
    let response = client
        .request(&ApiRequest::GetLogs {
            name: name.clone(),
            project: req.project.clone(),
            lines: None,
            offset: req.offset,
            limit: req.limit,
            search: req.search.clone(),
            exclude_silenced: None,
        })
        .await?;
    match response {
        ApiResponse::Logs {
            name,
            lines,
            total_count,
            has_more,
            offset,
        } => Ok(LogsPage {
            name,
            lines,
            total_count,
            has_more,
            offset,
        }),
        ApiResponse::Error { message } => Err(McpError::UnexpectedResponse(message)),
        other => Err(McpError::UnexpectedResponse(format!(
            "expected Logs, got {:?}",
            other
        ))),
    }
}

/// Fetch the key names the running config loaded.
///
/// An older daemon answers an unknown-request error, which becomes [`McpError::DaemonTooOld`].
pub async fn fetch_env(socket_path: &Path, project: Option<&str>) -> Result<EnvReport, McpError> {
    let mut client = open_client_for(socket_path, project).await?;
    let response = client
        .request(&ApiRequest::GetEnv {
            project: project.map(str::to_string),
        })
        .await?;

    env_from_response(response)
}

fn env_from_response(response: ApiResponse) -> Result<EnvReport, McpError> {
    match response {
        ApiResponse::Env { report } => Ok(report),
        ApiResponse::Error { message } if is_unknown_request_error(&message, "get_env") => {
            Err(McpError::DaemonTooOld {
                feature: "the loaded environment report",
            })
        }
        ApiResponse::Error { message } => Err(McpError::UnexpectedResponse(message)),
        other => Err(McpError::UnexpectedResponse(format!(
            "expected Env, got {:?}",
            other
        ))),
    }
}

/// Fetch run records and the figures computed from them.
///
/// `request` is an [`ApiRequest::GetRecords`]. An older daemon answers an unknown-request error,
/// which becomes [`McpError::DaemonTooOld`].
pub async fn fetch_records(
    socket_path: &Path,
    request: &ApiRequest,
) -> Result<RecordsReport, McpError> {
    let project = match request {
        ApiRequest::GetRecords { project, .. } => project.as_deref(),
        _ => None,
    };
    let mut client = open_client_for(socket_path, project).await?;
    let response = client.request(request).await?;

    records_from_response(response)
}

fn records_from_response(response: ApiResponse) -> Result<RecordsReport, McpError> {
    match response {
        ApiResponse::Records { report } => Ok(report),
        ApiResponse::Error { message } if is_unknown_request_error(&message, "get_records") => {
            Err(McpError::DaemonTooOld {
                feature: "run records",
            })
        }
        ApiResponse::Error { message } => Err(McpError::DaemonRefused {
            operation: "get_records",
            message,
        }),
        other => Err(McpError::UnexpectedResponse(format!(
            "expected Records, got {:?}",
            other
        ))),
    }
}

/// Restart a single group by name, optionally scoped to a workspace project.
pub async fn restart_group(
    socket_path: &Path,
    name: &str,
    project: Option<&str>,
) -> Result<String, McpError> {
    send_mutation(
        socket_path,
        project,
        ApiRequest::RestartGroup {
            name: name.to_string(),
            project: project.map(str::to_string),
        },
        "restart_group",
    )
    .await
}

/// Restart a single process within a group, optionally scoped to a project.
pub async fn restart_process(
    socket_path: &Path,
    group: &str,
    process: &str,
    project: Option<&str>,
) -> Result<String, McpError> {
    send_mutation(
        socket_path,
        project,
        ApiRequest::RestartProcess {
            group: group.to_string(),
            process: process.to_string(),
            project: project.map(str::to_string),
        },
        "restart_process",
    )
    .await
}

/// Restart every configured group.
pub async fn restart_all(socket_path: &Path) -> Result<String, McpError> {
    send_mutation(socket_path, None, ApiRequest::RestartAll, "restart_all").await
}

/// Reload the project configuration from disk.
pub async fn reload_config(socket_path: &Path) -> Result<String, McpError> {
    send_mutation(socket_path, None, ApiRequest::ReloadConfig, "reload_config").await
}

async fn send_mutation(
    socket_path: &Path,
    project: Option<&str>,
    request: ApiRequest,
    operation: &'static str,
) -> Result<String, McpError> {
    let mut client = open_client_for(socket_path, project).await?;
    match client.request(&request).await? {
        ApiResponse::Ok { message, .. } => Ok(message.unwrap_or_else(|| "ok".to_string())),
        ApiResponse::Error { message } => Err(McpError::DaemonRefused { operation, message }),
        other => Err(McpError::UnexpectedResponse(format!(
            "expected Ok for {operation}, got {other:?}"
        ))),
    }
}

/// Discover and load the project config file. An `explicit` path takes
/// precedence over the CWD walk-up; if neither yields a config, returns
/// [`McpError::NoConfig`].
pub fn discover_config(explicit: Option<&Path>, cwd: &Path) -> Result<(PathBuf, Config), McpError> {
    let path = match explicit {
        Some(p) => p.to_path_buf(),
        None => discover_config_upward(cwd).ok_or_else(|| McpError::NoConfig {
            start_dir: cwd.to_path_buf(),
        })?,
    };
    let config = zaz_config::load(&path)?;
    Ok((path, config))
}

/// Whether a connect failed because nothing is there to reach. A server that exited before the
/// client could ask who it was counts.
fn is_no_daemon(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::NotFound | ErrorKind::ConnectionRefused | ErrorKind::NotConnected
    )
}

/// Connect to send a request that may name a workspace `project`.
///
/// A daemon outside a workspace ignores the name, and would act on its own group or process
/// instead. So a request that names one is refused here, before it is sent.
async fn open_client_for(socket_path: &Path, project: Option<&str>) -> Result<Client, McpError> {
    let mut client = open_client(socket_path).await?;

    if let Some(project) = project {
        if let DaemonKind::Single { config_path } = probe_kind(&mut client).await? {
            return Err(McpError::ProjectOutsideWorkspace {
                project: project.to_string(),
                socket: socket_path.to_path_buf(),
                config_path,
            });
        }
    }

    Ok(client)
}

async fn open_client(socket_path: &Path) -> Result<Client, McpError> {
    match Client::connect(socket_path).await {
        Ok(client) => Ok(client),
        Err(zaz_daemon::DaemonError::Connect { source, .. }) if is_no_daemon(source.kind()) => {
            let socket = socket_path.to_path_buf();

            // A daemon closes its socket before it stops its services, and holds the lock until it
            // exits.
            if DaemonLock::is_held(socket_path) {
                Err(McpError::DaemonClosed { socket })
            } else {
                Err(McpError::DaemonNotRunning { socket })
            }
        }
        Err(other) => Err(McpError::from(other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// Catches a tool that says no daemon runs while one still stops its services.
    #[tokio::test]
    async fn a_daemon_that_holds_its_lock_without_a_socket_is_not_absent() {
        let temp = TempDir::new().unwrap();
        let socket = missing_socket(temp.path());

        let lock = DaemonLock::acquire(&socket).unwrap();
        let held = open_client(&socket).await.err().unwrap();
        assert!(matches!(held, McpError::DaemonClosed { .. }), "{held:?}");

        drop(lock);
        let free = open_client(&socket).await.err().unwrap();
        assert!(
            matches!(free, McpError::DaemonNotRunning { .. }),
            "{free:?}"
        );
    }

    fn missing_socket(dir: &Path) -> PathBuf {
        dir.join("nonexistent.sock")
    }

    #[tokio::test]
    async fn fetch_status_returns_daemon_not_running_when_socket_absent() {
        let tmp = TempDir::new().unwrap();
        let socket = missing_socket(tmp.path());
        let err = fetch_status(&socket).await.unwrap_err();
        match err {
            McpError::DaemonNotRunning { socket: s } => {
                assert_eq!(s, socket, "error must echo the supplied socket path");
            }
            other => panic!("expected DaemonNotRunning, got: {:?}", other),
        }
    }

    /// Catches a server that exited mid-connect reading as some other failure.
    #[test]
    fn a_server_that_is_gone_is_no_daemon() {
        for kind in [
            ErrorKind::NotFound,
            ErrorKind::ConnectionRefused,
            ErrorKind::NotConnected,
        ] {
            assert!(is_no_daemon(kind), "{kind:?}");
        }
        assert!(!is_no_daemon(ErrorKind::PermissionDenied));
    }

    /// A socket file whose daemon is gone refuses the connect. That is no daemon, however the
    /// connect error is worded.
    #[tokio::test]
    async fn fetch_status_returns_daemon_not_running_for_a_dead_socket() {
        let tmp = TempDir::new().unwrap();
        let socket = missing_socket(tmp.path());
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());

        let err = fetch_status(&socket).await.unwrap_err();

        assert!(matches!(err, McpError::DaemonNotRunning { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn fetch_env_returns_daemon_not_running_when_socket_absent() {
        let tmp = TempDir::new().unwrap();
        let err = fetch_env(&missing_socket(tmp.path()), None)
            .await
            .unwrap_err();

        assert!(matches!(err, McpError::DaemonNotRunning { .. }), "{err:?}");
    }

    #[test]
    fn an_unknown_request_answer_means_the_daemon_is_too_old() {
        let older = ApiResponse::error(
            "invalid request: unknown variant `get_env`, expected one of `status`, `subscribe`",
        );
        assert!(matches!(
            env_from_response(older),
            Err(McpError::DaemonTooOld { .. })
        ));

        let refused = ApiResponse::error("unknown project 'x'");
        assert!(matches!(
            env_from_response(refused),
            Err(McpError::UnexpectedResponse(message)) if message == "unknown project 'x'"
        ));
    }

    #[test]
    fn an_older_daemon_is_too_old_for_run_records_directly_and_through_a_supervisor() {
        let older = "invalid request: unknown variant `get_records`, expected one of `status`";
        for message in [older.to_string(), format!("project 'api': {older}")] {
            assert!(
                matches!(
                    records_from_response(ApiResponse::error(message)),
                    Err(McpError::DaemonTooOld { .. })
                ),
                "{older}"
            );
        }

        let refused = ApiResponse::error("unknown project 'x'; projects: a");
        assert!(matches!(
            records_from_response(refused),
            Err(McpError::DaemonRefused { message, .. }) if message.starts_with("unknown project")
        ));
    }

    #[tokio::test]
    async fn restart_group_returns_daemon_not_running_when_socket_absent() {
        let tmp = TempDir::new().unwrap();
        let socket = missing_socket(tmp.path());
        let err = restart_group(&socket, "backend", None).await.unwrap_err();
        assert!(
            matches!(err, McpError::DaemonNotRunning { .. }),
            "expected DaemonNotRunning, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn restart_process_returns_daemon_not_running_when_socket_absent() {
        let tmp = TempDir::new().unwrap();
        let socket = missing_socket(tmp.path());
        let err = restart_process(&socket, "backend", "server", None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, McpError::DaemonNotRunning { .. }),
            "expected DaemonNotRunning, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn restart_all_returns_daemon_not_running_when_socket_absent() {
        let tmp = TempDir::new().unwrap();
        let socket = missing_socket(tmp.path());
        let err = restart_all(&socket).await.unwrap_err();
        assert!(
            matches!(err, McpError::DaemonNotRunning { .. }),
            "expected DaemonNotRunning, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn reload_config_returns_daemon_not_running_when_socket_absent() {
        let tmp = TempDir::new().unwrap();
        let socket = missing_socket(tmp.path());
        let err = reload_config(&socket).await.unwrap_err();
        assert!(
            matches!(err, McpError::DaemonNotRunning { .. }),
            "expected DaemonNotRunning, got: {err:?}"
        );
    }

    #[test]
    fn discover_config_walks_upward() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("zaz.toml"),
            "[settings]\ndebounce = \"100ms\"\n",
        )
        .unwrap();
        let nested = tmp.path().join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();

        let (path, _config) = discover_config(None, &nested).unwrap();
        assert_eq!(path, tmp.path().join("zaz.toml"));
    }

    #[test]
    fn discover_config_reports_missing_project() {
        let tmp = TempDir::new().unwrap();
        let err = discover_config(None, tmp.path()).unwrap_err();
        assert!(matches!(err, McpError::NoConfig { .. }));
    }

    #[test]
    fn discover_config_honors_explicit_path() {
        // Outer directory has its own zaz.toml that walk-up would otherwise pick.
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("zaz.toml"), "[settings]\n").unwrap();

        // Explicit config sits in a sibling subdirectory.
        let custom_dir = tmp.path().join("custom");
        std::fs::create_dir_all(&custom_dir).unwrap();
        let custom_path = custom_dir.join("alt.toml");
        std::fs::write(&custom_path, "[settings]\ndebounce = \"250ms\"\n").unwrap();

        let nested = tmp.path().join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();

        let (path, _config) = discover_config(Some(&custom_path), &nested).unwrap();
        assert_eq!(path, custom_path);
    }

    #[tokio::test]
    async fn fetch_status_uses_provided_socket_path() {
        // A path that has no chance of being walked-up to from cwd; the error
        // must echo it back verbatim, proving the supplied path was used.
        let socket = PathBuf::from("/tmp/zaz-mcp-explicit-override-test.sock");
        let _ = std::fs::remove_file(&socket);
        let err = fetch_status(&socket).await.unwrap_err();
        match err {
            McpError::DaemonNotRunning { socket: s } => assert_eq!(s, socket),
            other => panic!("expected DaemonNotRunning, got: {:?}", other),
        }
    }
}
