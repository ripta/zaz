//! How a client tells whether the daemon it talks to is a workspace supervisor.

use zaz_daemon::{
    is_unknown_request_error, ApiRequest, ApiResponse, Client, NOT_IN_WORKSPACE_MODE,
};

use crate::error::McpError;

/// What serves a socket.
#[derive(Debug)]
pub enum DaemonKind {
    /// One project. It ignores the `project` of a request, and takes a `/` as part of a name.
    Single { config_path: String },

    /// A workspace supervisor.
    Supervisor,
}

/// Ask the daemon which kind it is.
///
/// A single daemon answers `identify` with its config, and every supervisor answers it with
/// [`NOT_IN_WORKSPACE_MODE`]. Any other reply says neither, so it is an error. Send the request
/// that depends on the answer on the same connection, so that the same process gets both.
pub async fn probe_kind(client: &mut Client) -> Result<DaemonKind, McpError> {
    let response = client
        .request(&ApiRequest::Identify)
        .await
        .map_err(|e| McpError::KindUnknown(e.to_string()))?;

    match response {
        ApiResponse::Identity { config_path } => Ok(DaemonKind::Single { config_path }),
        ApiResponse::Error { message } if message == NOT_IN_WORKSPACE_MODE => {
            Ok(DaemonKind::Supervisor)
        }
        ApiResponse::Error { message } if is_unknown_request_error(&message, "identify") => {
            Err(McpError::DaemonTooOld {
                feature: "whether it serves a workspace",
            })
        }
        ApiResponse::Error { message } => Err(McpError::KindUnknown(message)),
        _ => Err(McpError::KindUnknown("unexpected response".to_string())),
    }
}
