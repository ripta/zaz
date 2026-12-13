//! API request and response types.

use crate::env_report::EnvReport;
use crate::state::DaemonState;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

/// Source of a log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogSource {
    /// Output from a process (stdout/stderr).
    Process,
    /// Internal daemon log (zaz messages).
    Daemon,
}

/// Kind of output stream for process logs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputKind {
    /// Standard output.
    #[default]
    Stdout,
    /// Standard error.
    Stderr,
    /// Combined output (from PTY, cannot distinguish).
    Combined,
}

/// A single log line with metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogLine {
    /// Timestamp in milliseconds since Unix epoch.
    pub timestamp: u64,
    /// Process/task name this log is associated with.
    pub process: String,
    /// Group name (optional, for context).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// The log content.
    pub content: String,
    /// Source of the log (process output vs daemon internal).
    pub source: LogSource,
    /// Kind of output stream (stdout, stderr, or combined).
    /// Only meaningful when source is Process.
    #[serde(default)]
    pub output_kind: OutputKind,
}

impl LogLine {
    /// Create a new process log line, defaulting to combined output kind.
    pub fn process(process: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            timestamp: now_ms(),
            process: process.into(),
            group: None,
            content: content.into(),
            source: LogSource::Process,
            output_kind: OutputKind::Combined,
        }
    }

    /// Create a new process log line from stdout.
    pub fn stdout(process: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            timestamp: now_ms(),
            process: process.into(),
            group: None,
            content: content.into(),
            source: LogSource::Process,
            output_kind: OutputKind::Stdout,
        }
    }

    /// Create a new process log line from stderr.
    pub fn stderr(process: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            timestamp: now_ms(),
            process: process.into(),
            group: None,
            content: content.into(),
            source: LogSource::Process,
            output_kind: OutputKind::Stderr,
        }
    }

    /// Create a new daemon log line.
    pub fn daemon(process: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            timestamp: now_ms(),
            process: process.into(),
            group: None,
            content: content.into(),
            source: LogSource::Daemon,
            output_kind: OutputKind::Combined,
        }
    }

    /// Set the group for this log line.
    pub fn with_group(mut self, group: impl Into<String>) -> Self {
        self.group = Some(group.into());
        self
    }

    /// Set the output kind for this log line.
    pub fn with_output_kind(mut self, output_kind: OutputKind) -> Self {
        self.output_kind = output_kind;
        self
    }
}

fn now_ms() -> u64 {
    crate::time::EpochMillis::now().as_millis()
}

/// API request from client to daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ApiRequest {
    /// Get overall status (one-shot).
    Status,

    /// Subscribe to status updates (streaming).
    /// Server will send StatusUpdate messages until client disconnects.
    Subscribe,

    /// List all groups.
    ListGroups,

    /// Get logs for a process.
    GetLogs {
        /// Process name ("*" for all processes).
        name: String,
        /// Workspace project token selecting which member daemon to query. A
        /// single-config daemon ignores it; a supervisor routes by it. Unset in
        /// single-config mode, where it carries no meaning.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        /// Number of lines to return (None = all).
        /// Deprecated: use `limit` instead. Kept for backward compatibility.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lines: Option<usize>,
        /// Number of results to skip (for pagination).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset: Option<usize>,
        /// Maximum number of results to return (pagination).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
        /// Text search pattern (case-insensitive substring match).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        search: Option<String>,
    },

    /// Subscribe to logs for a process (streaming).
    SubscribeLogs {
        /// Process name.
        name: String,
    },

    /// Restart a specific group.
    RestartGroup {
        /// Group name.
        name: String,
        /// Workspace project token selecting which member daemon to target. A
        /// single-config daemon ignores it; a supervisor routes by it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
    },

    /// Restart a specific process (task or daemon) within a group.
    RestartProcess {
        /// Group name.
        group: String,
        /// Process name (task or daemon).
        process: String,
        /// Workspace project token selecting which member daemon to target. A
        /// single-config daemon ignores it; a supervisor routes by it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
    },

    /// Restart all groups.
    RestartAll,

    /// Reload configuration.
    ReloadConfig,

    /// Report the key names the running config loaded into each environment, never values.
    GetEnv {
        /// Workspace project token selecting which member daemon to query. A single-config
        /// daemon ignores it. A supervisor requires it, and answers for that one member.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
    },

    /// Report the config the daemon is serving, for identity verification.
    Identify,

    /// Graceful shutdown.
    Shutdown,
}

/// Whether `message` is an older daemon's answer to a request type it does not know.
///
/// The server answers a request it cannot parse with `invalid request: ` and the serde error. For
/// an unknown request type that error names the variant, as in ``unknown variant `get_env` ``. A
/// supervisor wraps a member's answer, so the text may sit inside a longer message.
pub fn is_unknown_request_error(message: &str, request_type: &str) -> bool {
    message.contains("invalid request")
        && message.contains(&format!("unknown variant `{request_type}`"))
}

/// Internal command sent from server to engine.
pub struct EngineCommand {
    /// The API request.
    pub request: ApiRequest,
    /// Channel to send the response back.
    pub response_tx: oneshot::Sender<ApiResponse>,
}

/// API response from daemon to client.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ApiResponse {
    /// Success with optional message.
    Ok {
        message: Option<String>,

        /// How long the daemon may take to stop everything it runs, in milliseconds. Only the
        /// answer to a `Shutdown` carries it. A caller that owns the daemon's process waits at
        /// least this long before it gives up on a clean exit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_budget_ms: Option<u64>,
    },

    /// Status response (one-shot).
    Status { state: DaemonState },

    /// Status update (streaming).
    StatusUpdate { state: DaemonState },

    /// Log lines (one-shot).
    Logs {
        name: String,
        lines: Vec<LogLine>,
        /// Total number of matching logs (before pagination).
        /// Only present when pagination is used.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total_count: Option<usize>,
        /// Whether there are more results after this page.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        has_more: Option<bool>,
        /// The offset used for this query.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset: Option<usize>,
    },

    /// Log line (streaming).
    Log(LogLine),

    /// The key names the running config loaded, with their sources.
    Env { report: EnvReport },

    /// Identity of the config a daemon is serving (canonical path).
    Identity { config_path: String },

    /// Error response.
    Error { message: String },

    /// End of stream marker.
    EndOfStream,
}

impl ApiResponse {
    /// Create a success response.
    pub fn ok() -> Self {
        Self::Ok {
            message: None,
            stop_budget_ms: None,
        }
    }

    /// Create a success response with a message.
    pub fn ok_with_message(message: impl Into<String>) -> Self {
        Self::Ok {
            message: Some(message.into()),
            stop_budget_ms: None,
        }
    }

    /// The answer to a `Shutdown`, saying how long the shutdown may take.
    pub fn shutting_down(stop_budget: std::time::Duration) -> Self {
        Self::Ok {
            message: Some("shutting down".to_string()),
            stop_budget_ms: Some(u64::try_from(stop_budget.as_millis()).unwrap_or(u64::MAX)),
        }
    }

    /// Create an error response.
    pub fn error(message: impl Into<String>) -> Self {
        Self::Error {
            message: message.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_request_serialization() {
        // Simple request
        let req = ApiRequest::Status;
        let json = serde_json::to_string(&req).unwrap();
        assert_eq!(json, r#"{"type":"status"}"#);

        // Request with field
        let req = ApiRequest::RestartGroup {
            name: "web".to_string(),
            project: None,
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains(r#""type":"restart_group""#));
        assert!(json.contains(r#""name":"web""#));
        // An unset project is omitted from the wire, keeping the shape compatible
        // with single-config clients.
        assert!(!json.contains("project"));
    }

    #[test]
    fn get_env_omits_an_unset_project_and_round_trips_a_set_one() {
        let json = serde_json::to_string(&ApiRequest::GetEnv { project: None }).unwrap();
        assert_eq!(json, r#"{"type":"get_env"}"#);

        let json = serde_json::to_string(&ApiRequest::GetEnv {
            project: Some("api".to_string()),
        })
        .unwrap();
        assert_eq!(json, r#"{"type":"get_env","project":"api"}"#);

        let req: ApiRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(req, ApiRequest::GetEnv { project: Some(p) } if p == "api"));
    }

    #[test]
    fn an_older_daemons_unknown_variant_answer_is_detected() {
        let err = serde_json::from_str::<ApiRequest>(r#"{"type":"get_envx"}"#).unwrap_err();
        let answer = format!("invalid request: {}", err);
        assert!(!is_unknown_request_error(&answer, "get_env"));
        assert!(is_unknown_request_error(&answer, "get_envx"));

        let older =
            "invalid request: unknown variant `get_env`, expected one of `status`, `subscribe`";
        assert!(is_unknown_request_error(older, "get_env"));

        let wrapped = format!("project 'api': {older}");
        assert!(is_unknown_request_error(&wrapped, "get_env"));

        assert!(!is_unknown_request_error(
            "unknown project 'api'",
            "get_env"
        ));
        assert!(!is_unknown_request_error(
            "invalid request: EOF while parsing",
            "get_env"
        ));
    }

    #[test]
    fn test_request_deserialization() {
        let json = r#"{"type":"status"}"#;
        let req: ApiRequest = serde_json::from_str(json).unwrap();
        assert!(matches!(req, ApiRequest::Status));

        let json = r#"{"type":"restart_group","name":"api"}"#;
        let req: ApiRequest = serde_json::from_str(json).unwrap();
        match req {
            ApiRequest::RestartGroup { name, project } => {
                assert_eq!(name, "api");
                assert_eq!(project, None);
            }
            _ => panic!("expected RestartGroup"),
        }

        // Legacy format (lines only) still works
        let json = r#"{"type":"get_logs","name":"server","lines":100}"#;
        let req: ApiRequest = serde_json::from_str(json).unwrap();
        match req {
            ApiRequest::GetLogs {
                name,
                project,
                lines,
                offset,
                limit,
                search,
            } => {
                assert_eq!(name, "server");
                assert_eq!(project, None);
                assert_eq!(lines, Some(100));
                assert_eq!(offset, None);
                assert_eq!(limit, None);
                assert_eq!(search, None);
            }
            _ => panic!("expected GetLogs"),
        }

        // New pagination format
        let json = r#"{"type":"get_logs","name":"*","offset":50,"limit":25,"search":"error"}"#;
        let req: ApiRequest = serde_json::from_str(json).unwrap();
        match req {
            ApiRequest::GetLogs {
                name,
                project,
                lines,
                offset,
                limit,
                search,
            } => {
                assert_eq!(name, "*");
                assert_eq!(project, None);
                assert_eq!(lines, None);
                assert_eq!(offset, Some(50));
                assert_eq!(limit, Some(25));
                assert_eq!(search, Some("error".to_string()));
            }
            _ => panic!("expected GetLogs"),
        }
    }

    #[test]
    fn test_identify_round_trip() {
        let req = ApiRequest::Identify;
        let json = serde_json::to_string(&req).unwrap();
        assert_eq!(json, r#"{"type":"identify"}"#);
        assert!(matches!(
            serde_json::from_str::<ApiRequest>(&json).unwrap(),
            ApiRequest::Identify
        ));

        let resp = ApiResponse::Identity {
            config_path: "/tmp/proj/zaz.toml".to_string(),
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains(r#""type":"identity""#));
        assert!(json.contains(r#""config_path":"/tmp/proj/zaz.toml""#));
        match serde_json::from_str::<ApiResponse>(&json).unwrap() {
            ApiResponse::Identity { config_path } => {
                assert_eq!(config_path, "/tmp/proj/zaz.toml")
            }
            _ => panic!("expected Identity"),
        }
    }

    #[test]
    fn test_response_serialization() {
        // Ok response
        let resp = ApiResponse::ok();
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains(r#""type":"ok""#));

        // Ok with message
        let resp = ApiResponse::ok_with_message("done");
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains(r#""message":"done""#));

        // Error response
        let resp = ApiResponse::error("something failed");
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains(r#""type":"error""#));
        assert!(json.contains(r#""message":"something failed""#));
    }

    #[test]
    fn test_response_deserialization() {
        let json = r#"{"type":"ok","message":null}"#;
        let resp: ApiResponse = serde_json::from_str(json).unwrap();
        assert!(matches!(resp, ApiResponse::Ok { message: None, .. }));

        let json = r#"{"type":"error","message":"not found"}"#;
        let resp: ApiResponse = serde_json::from_str(json).unwrap();
        match resp {
            ApiResponse::Error { message } => assert_eq!(message, "not found"),
            _ => panic!("expected Error"),
        }
    }

    #[test]
    fn test_logs_response_backward_compatible_serialization() {
        let resp = ApiResponse::Logs {
            name: "server".to_string(),
            lines: vec![],
            total_count: None,
            has_more: None,
            offset: None,
        };

        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains(r#""type":"logs""#));
        assert!(json.contains(r#""name":"server""#));
        assert!(json.contains(r#""lines":[]"#));
        assert!(!json.contains("total_count"));
        assert!(!json.contains("has_more"));
        assert!(!json.contains(r#""offset":"#));
    }

    #[test]
    fn test_logs_response_pagination_fields_round_trip() {
        let resp = ApiResponse::Logs {
            name: "*".to_string(),
            lines: vec![LogLine::process("server", "hello")],
            total_count: Some(125),
            has_more: Some(true),
            offset: Some(50),
        };

        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains(r#""total_count":125"#));
        assert!(json.contains(r#""has_more":true"#));
        assert!(json.contains(r#""offset":50"#));

        let parsed: ApiResponse = serde_json::from_str(&json).unwrap();
        match parsed {
            ApiResponse::Logs {
                name,
                lines,
                total_count,
                has_more,
                offset,
            } => {
                assert_eq!(name, "*");
                assert_eq!(lines.len(), 1);
                assert_eq!(lines[0].process, "server");
                assert_eq!(lines[0].content, "hello");
                assert_eq!(total_count, Some(125));
                assert_eq!(has_more, Some(true));
                assert_eq!(offset, Some(50));
            }
            _ => panic!("expected Logs"),
        }
    }

    #[test]
    fn test_all_request_variants() {
        // Ensure all variants can be serialized and deserialized
        let requests = vec![
            ApiRequest::Status,
            ApiRequest::Subscribe,
            ApiRequest::ListGroups,
            ApiRequest::GetLogs {
                name: "test".to_string(),
                project: None,
                lines: None,
                offset: None,
                limit: None,
                search: None,
            },
            ApiRequest::SubscribeLogs {
                name: "test".to_string(),
            },
            ApiRequest::RestartGroup {
                name: "test".to_string(),
                project: None,
            },
            ApiRequest::RestartAll,
            ApiRequest::ReloadConfig,
            ApiRequest::Identify,
            ApiRequest::Shutdown,
        ];

        for req in requests {
            let json = serde_json::to_string(&req).unwrap();
            let parsed: ApiRequest = serde_json::from_str(&json).unwrap();
            // Verify round-trip works by re-serializing
            let json2 = serde_json::to_string(&parsed).unwrap();
            assert_eq!(json, json2);
        }
    }
}
