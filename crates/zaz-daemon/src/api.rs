//! API request and response types.

use crate::env_report::EnvReport;
use crate::records::{Outcomes, RecordTarget, RecordsReport};
use crate::state::DaemonState;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use zaz_process::{LinePiece, LineSplit};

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
    /// Whether the line's `silence` setting hides it from displays. A peer that omits the field
    /// sends a line that is not marked, or a line from a daemon that predates the mark.
    #[serde(default)]
    pub silenced: bool,
    /// Whether this goes on from an earlier line, because the process printed a line of more than
    /// 64 KiB and it was split.
    ///
    /// The pieces put back to back are the line as printed. The piece before this one is the
    /// closest earlier line in store order with the same `process`, `group`, `source`, and
    /// `output_kind`. Lines of other processes, and of the process's other stream, can sit in
    /// between. A hook shares these with its service, so a line one of them prints while the other
    /// is in the middle of a long line cannot be told apart.
    ///
    /// The first piece is not marked. Its line went on if the next such line is marked. The first
    /// piece may be gone, since the oldest lines are dropped first.
    ///
    /// The field is left out when false. A peer that omits it sends a line that is whole, the
    /// first piece of one, or a line from a daemon that predates the mark.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub continued: bool,
    /// The place of a piece in its line, for the console of the zaz that read it. It is neither
    /// sent nor stored.
    #[serde(skip)]
    pub(crate) split: Option<LineSplit>,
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
            silenced: false,
            continued: false,
            split: None,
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
            silenced: false,
            continued: false,
            split: None,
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
            silenced: false,
            continued: false,
            split: None,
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
            silenced: false,
            continued: false,
            split: None,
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

    /// Mark this log line as silenced, so displays hide it.
    pub fn with_silenced(mut self, silenced: bool) -> Self {
        self.silenced = silenced;
        self
    }

    /// Fill this log line with a line of output, or with a piece of one.
    pub(crate) fn with_piece(mut self, piece: LinePiece) -> Self {
        self.continued = piece.is_continued();
        self.split = piece.split;
        self.content = piece.text;
        self
    }

    /// Mark this log line as a piece that goes on from an earlier one.
    pub fn with_continued(mut self, continued: bool) -> Self {
        self.continued = continued;
        self
    }
}

/// A log line with the number the store gave it.
///
/// Numbers increase in the order the store accepts lines. With SQLite attached the number is the
/// row's `id`. With the memory backend it comes from a counter that starts at 1 each run. The
/// line's own fields sit beside `number` on the wire.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NumberedLine {
    /// The store's number for this line.
    pub number: u64,
    /// The line itself.
    #[serde(flatten)]
    pub line: LogLine,
}

/// Which read a `get_logs_by_number` request asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NumberedForm {
    /// The newest lines after a number, for `*` only, with the count of new lines it skipped.
    Follow,
    /// Up to `limit` lines after one number, before another, or both.
    Page,
}

fn now_ms() -> u64 {
    crate::time::EpochMillis::now().as_millis()
}

/// API request from client to daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ApiRequest {
    /// Get overall status.
    Status,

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
        /// Leave silenced lines out. The totals, `has_more`, and offsets then count only the lines
        /// that stay.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exclude_silenced: Option<bool>,
    },

    /// Read logs by line number, to follow a process's output or page through it.
    ///
    /// The follow form takes `after` and no `before`, and reads `*` only. The page form takes
    /// `after`, `before`, or both, and reads `*` or one process. `limit` caps the lines returned.
    /// With only `before`, a page holds the lines nearest it. Otherwise it holds the lines nearest
    /// `after`.
    GetLogsByNumber {
        /// Which read to do.
        form: NumberedForm,
        /// Process name ("*" for all processes).
        name: String,
        /// Return only lines numbered above this.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<u64>,
        /// Return only lines numbered below this. The follow form takes none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<u64>,
        /// Maximum number of lines to return.
        limit: usize,
        /// Leave silenced lines out. `limit`, the skipped count, and the count before a page then
        /// count only the lines that stay.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exclude_silenced: Option<bool>,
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

    /// Read the run records of one task, service, or group, with the figures computed from them.
    /// A daemon answers this whether or not its config loaded.
    GetRecords {
        kind: RecordTarget,
        /// Group name. A supervisor also takes `project/group` here.
        group: String,
        /// The task or service. A group takes none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Workspace project token selecting which member daemon to query. A single-config
        /// daemon ignores it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        /// The most records to return: 100 when unset, and never more than 1,000. 0 asks for
        /// the figures alone.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
        /// Return only records with an id below this. The figures are not affected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<i64>,
        /// Which outcomes the figures cover. Unset covers successes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcomes: Option<Outcomes>,
    },

    /// Report the config the daemon is serving, for identity verification.
    Identify,

    /// Graceful shutdown.
    Shutdown,
}

/// The error a workspace supervisor answers a request with when only a single daemon takes it.
///
/// The text is part of the wire contract. A client tells a supervisor from a single daemon by the
/// supervisor's answer to [`ApiRequest::Identify`], and every release has answered with exactly
/// this.
pub const NOT_IN_WORKSPACE_MODE: &str = "not supported in workspace mode yet";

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

    /// Status response.
    Status { state: DaemonState },

    /// Log lines.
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

    /// Log lines read by number.
    NumberedLogs {
        /// The lines, oldest number first, each with its number.
        lines: Vec<NumberedLine>,
        /// Names this run of the log store. A new token means numbering started over, so numbers
        /// held from before match nothing. No token means the daemon has no store yet, which
        /// resets nothing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        store_token: Option<String>,
        /// The follow form: how many new lines the reply left out, because more than `limit`
        /// were new. The skipped lines are the oldest of the new ones.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skipped: Option<usize>,
        /// The page form: how many rows the same store holds before the page, for the same
        /// process filter.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rows_before: Option<usize>,
        /// How many lines the store dropped while SQLite refused them, since the token was made.
        #[serde(default)]
        dropped: u64,
        /// The follow form with silenced lines left out: the highest number the read scanned,
        /// which can lie past the last line returned. A reader moves its cursor here, so the next
        /// read does not scan the same silenced lines again. Absent means the cursor is the last
        /// line returned.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scanned_to: Option<u64>,
    },

    /// The key names the running config loaded, with their sources.
    Env { report: EnvReport },

    /// The run records of one task, service, or group.
    Records { report: RecordsReport },

    /// Identity of the config a daemon is serving (canonical path).
    Identity { config_path: String },

    /// Error response.
    Error { message: String },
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

    /// The answer to any other request once a shutdown has begun.
    pub fn refused_shutting_down() -> Self {
        Self::error("daemon is shutting down [shutting_down]")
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
                exclude_silenced,
            } => {
                assert_eq!(exclude_silenced, None);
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
                exclude_silenced,
            } => {
                assert_eq!(exclude_silenced, None);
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

    /// Pins the exact bytes of the follow request, since the field is a published contract. An
    /// unset field must stay off the wire so an older daemon sees the request it always saw.
    #[test]
    fn exclude_silenced_is_omitted_when_unset_and_named_exactly_when_set() {
        let follow = |exclude_silenced| ApiRequest::GetLogsByNumber {
            form: NumberedForm::Follow,
            name: "*".to_string(),
            after: Some(7),
            before: None,
            limit: 500,
            exclude_silenced,
        };

        assert_eq!(
            serde_json::to_string(&follow(None)).unwrap(),
            r#"{"type":"get_logs_by_number","form":"follow","name":"*","after":7,"limit":500}"#
        );
        assert_eq!(
            serde_json::to_string(&follow(Some(true))).unwrap(),
            r#"{"type":"get_logs_by_number","form":"follow","name":"*","after":7,"limit":500,"exclude_silenced":true}"#
        );

        let get_logs = ApiRequest::GetLogs {
            name: "*".to_string(),
            project: None,
            lines: None,
            offset: None,
            limit: Some(5),
            search: None,
            exclude_silenced: Some(true),
        };
        assert_eq!(
            serde_json::to_string(&get_logs).unwrap(),
            r#"{"type":"get_logs","name":"*","limit":5,"exclude_silenced":true}"#
        );
    }

    #[test]
    fn a_log_line_without_the_mark_reads_as_unmarked_and_a_marked_one_keeps_it() {
        let bare = r#"{"timestamp":1,"process":"p","content":"c","source":"process"}"#;
        let line: LogLine = serde_json::from_str(bare).unwrap();
        assert!(!line.silenced);

        let marked = LogLine::stdout("p", "c").with_silenced(true);
        let json = serde_json::to_string(&marked).unwrap();
        assert!(json.contains(r#""silenced":true"#), "{json}");
        let back: LogLine = serde_json::from_str(&json).unwrap();
        assert!(back.silenced);
    }

    /// A peer that predates the mark neither sends it nor expects it.
    #[test]
    fn a_whole_line_is_sent_without_the_continued_field_and_reads_back_without_it() {
        let whole = serde_json::to_string(&LogLine::stdout("p", "c")).unwrap();
        assert!(!whole.contains("continued"), "{whole}");
        assert!(!whole.contains("split"), "{whole}");
        let back: LogLine = serde_json::from_str(&whole).unwrap();
        assert!(!back.continued);

        let piece = LogLine::stdout("p", "c").with_continued(true);
        let numbered = NumberedLine {
            number: 7,
            line: piece,
        };
        let json = serde_json::to_string(&numbered).unwrap();
        assert!(json.contains(r#""continued":true"#), "{json}");
        let back: NumberedLine = serde_json::from_str(&json).unwrap();
        assert!(back.line.continued);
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
    fn a_read_by_number_has_a_wire_name_and_two_forms() {
        let follow = ApiRequest::GetLogsByNumber {
            form: NumberedForm::Follow,
            name: "*".to_string(),
            after: Some(40),
            before: None,
            limit: 500,
            exclude_silenced: None,
        };
        assert_eq!(
            serde_json::to_string(&follow).unwrap(),
            r#"{"type":"get_logs_by_number","form":"follow","name":"*","after":40,"limit":500}"#
        );

        let page: ApiRequest = serde_json::from_str(
            r#"{"type":"get_logs_by_number","form":"page","name":"web","before":9,"limit":3}"#,
        )
        .unwrap();
        match page {
            ApiRequest::GetLogsByNumber {
                form,
                name,
                after,
                before,
                limit,
                ..
            } => {
                assert_eq!(form, NumberedForm::Page);
                assert_eq!(name, "web");
                assert_eq!(after, None);
                assert_eq!(before, Some(9));
                assert_eq!(limit, 3);
            }
            _ => panic!("expected GetLogsByNumber"),
        }

        // A read with no limit is not a read with an unbounded one.
        assert!(serde_json::from_str::<ApiRequest>(
            r#"{"type":"get_logs_by_number","form":"follow","name":"*"}"#
        )
        .is_err());
    }

    #[test]
    fn a_numbered_reply_carries_each_number_beside_the_lines_own_fields() {
        let reply = ApiResponse::NumberedLogs {
            lines: vec![NumberedLine {
                number: 7,
                line: LogLine::process("web", "hello").with_group("app"),
            }],
            store_token: Some("abc".to_string()),
            skipped: Some(2),
            rows_before: None,
            dropped: 4,
            scanned_to: None,
        };

        let json = serde_json::to_string(&reply).unwrap();
        assert!(json.contains(r#""type":"numbered_logs""#), "{json}");
        assert!(json.contains(r#""number":7,"#), "{json}");
        assert!(json.contains(r#""process":"web""#), "{json}");
        assert!(json.contains(r#""store_token":"abc""#), "{json}");
        assert!(json.contains(r#""skipped":2"#), "{json}");
        assert!(!json.contains("rows_before"), "{json}");
        assert!(json.contains(r#""dropped":4"#), "{json}");

        match serde_json::from_str::<ApiResponse>(&json).unwrap() {
            ApiResponse::NumberedLogs {
                lines,
                store_token,
                skipped,
                rows_before,
                dropped,
                ..
            } => {
                assert_eq!(lines.len(), 1);
                assert_eq!(lines[0].number, 7);
                assert_eq!(lines[0].line.content, "hello");
                assert_eq!(lines[0].line.group.as_deref(), Some("app"));
                assert_eq!(store_token.as_deref(), Some("abc"));
                assert_eq!(skipped, Some(2));
                assert_eq!(rows_before, None);
                assert_eq!(dropped, 4);
            }
            _ => panic!("expected NumberedLogs"),
        }
    }

    #[test]
    fn a_reply_with_no_store_has_no_token_on_the_wire() {
        let reply = ApiResponse::NumberedLogs {
            lines: Vec::new(),
            store_token: None,
            skipped: Some(0),
            rows_before: None,
            dropped: 0,
            scanned_to: None,
        };

        let json = serde_json::to_string(&reply).unwrap();

        assert!(!json.contains("store_token"), "{json}");
    }

    #[test]
    fn test_all_request_variants() {
        // Ensure all variants can be serialized and deserialized
        let requests = vec![
            ApiRequest::Status,
            ApiRequest::ListGroups,
            ApiRequest::GetLogs {
                name: "test".to_string(),
                project: None,
                lines: None,
                offset: None,
                limit: None,
                search: None,
                exclude_silenced: None,
            },
            ApiRequest::GetLogsByNumber {
                form: NumberedForm::Page,
                name: "test".to_string(),
                after: Some(1),
                before: Some(9),
                limit: 5,
                exclude_silenced: None,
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
