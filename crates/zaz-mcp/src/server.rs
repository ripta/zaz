//! Stdio-transport MCP server for zaz, with diagnostic and control tools.
//!
//! Tools dispatch to the running daemon via the Unix socket API, except for
//! `zaz_config` which loads the project config directly from disk. The bin
//! resolves the daemon socket and an optional explicit config path, then hands
//! them to [`run`] via [`McpRunOptions`]; this crate does not invoke
//! `resolve_target` itself. `zaz_shutdown` is intentionally not exposed.

use std::path::PathBuf;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::{Implementation, ProtocolVersion, ServerCapabilities, ServerConfig};
use rmcp::transport::stdio;
use rmcp::{tool, tool_handler, tool_router, ErrorData, ServerHandler, ServiceExt};

use zaz_daemon::{ApiRequest, EpochMillis, Outcomes, RecordTarget};

use crate::client;
use crate::error::McpError;
use crate::types::{
    ConfigReport, EnvRequest, EnvToolReport, GroupsReport, LogsReport, LogsRequest, MutationReport,
    RecordsOutcomes, RecordsRequest, RecordsTarget, RecordsToolReport, RestartGroupRequest,
    RestartProcessRequest, StatusReport,
};

/// Canonical vocabulary advertised in the server `instructions` field so an
/// agent can tell the background daemon from the process-type service.
const SERVER_INSTRUCTIONS: &str = "\
zaz MCP tool server.

Vocabulary:
- supervisor: the workspace parent. Owns one daemon per member config.
- daemon: the background process serving one config over a Unix socket.
- group: a named set of processes sharing file-watch patterns. The unit of depends_on ordering.
- task: a process that runs to completion.
- service: a long-running process. Does not exit on its own.
- process: the umbrella for a task or a service.";

/// Inputs the bin passes to [`run`] after socket and config resolution.
#[derive(Debug, Clone)]
pub struct McpRunOptions {
    /// Working directory used as the fallback for `zaz_config` discovery when
    /// no explicit `--config` path is provided.
    pub cwd: PathBuf,
    /// Daemon socket path, already resolved from `--socket` / `--config` /
    /// CWD walk-up by the bin.
    pub socket_path: PathBuf,
    /// Explicit config path from `--config`, if any. Takes precedence over CWD
    /// walk-up inside the `zaz_config` tool.
    pub explicit_config: Option<PathBuf>,
}

/// MCP server handler for zaz.
#[derive(Clone)]
pub struct ZazMcpServer {
    socket_path: PathBuf,
    cwd: PathBuf,
    explicit_config: Option<PathBuf>,
    tool_router: ToolRouter<Self>,
}

impl ZazMcpServer {
    /// Create a server with pre-resolved socket and config paths. `cwd` is
    /// retained only as the walk-up fallback for the `zaz_config` tool when
    /// no `explicit_config` was supplied.
    pub fn new(socket_path: PathBuf, cwd: PathBuf, explicit_config: Option<PathBuf>) -> Self {
        Self {
            socket_path,
            cwd,
            explicit_config,
            tool_router: Self::tool_router(),
        }
    }
}

#[tool_router(router = tool_router)]
impl ZazMcpServer {
    /// Return the current state of the zaz daemon: groups, processes, watched files.
    #[tool(
        name = "zaz_status",
        annotations(read_only_hint = true),
        description = "Get the current state of the zaz daemon, including all groups, their processes (tasks and services), PIDs, and recent file-change activity. Use this to answer 'is the daemon running?' and 'is process X up?'. Every time is an RFC 3339 UTC string beside an age in milliseconds, and every age is as of the report's `now`, so an age you read earlier is stale. A group has no time of its own: its freshness is its processes' times. A process shows the start of its current or latest run beside the finish, exit code, and duration of its last finished run. A reload keeps that finished run, so a process with `last_finish_carried` set can describe its previous definition, even when the run finished after the rebuild. That result is stale until the process finishes a new run. A process with `restart_owed` set has a restart that has not happened yet, and the field says in words what it waits for. It is left out when no restart is owed. All times reset when the daemon restarts, and `daemon_started_at` shows when it did. A workspace has no top-level `daemon_started_at`: its `members` list gives each member's own start, and a member has null when it failed to attach or collided, did not reply, or is too old to report one. A time is null when unknown. `watched_files` is null when the count is unknown, which is not 0. A workspace's `watched_files` is the sum of its members' counts, and is null while any member's count is unknown or members are still attaching; `members` shows each member's own. The count does not prove that saves are seen. `client_version` is the version of this MCP server and `daemon_version` is the daemon's. They differ when the daemon started before zaz was upgraded, and a null `daemon_version` means the daemon is too old to report one. In a workspace, the top-level `daemon_version` is the supervisor's, and `members` gives each member's own, which is also null when the member did not reply."
    )]
    async fn zaz_status(&self) -> Result<Json<StatusReport>, ErrorData> {
        let state = client::fetch_status(&self.socket_path)
            .await
            .map_err(into_error)?;
        let now = EpochMillis::now();

        Ok(Json(StatusReport::from_state(&state, now)))
    }

    /// Slim listing of groups and their high-level status.
    #[tool(
        name = "zaz_list_groups",
        annotations(read_only_hint = true),
        description = "List the configured groups and their high-level status. Lighter than zaz_status; use this when you only need to know which groups exist and whether they are running."
    )]
    async fn zaz_list_groups(&self) -> Result<Json<GroupsReport>, ErrorData> {
        let state = client::fetch_status(&self.socket_path)
            .await
            .map_err(into_error)?;
        Ok(Json(GroupsReport::from(&state)))
    }

    /// Paginated, optionally-filtered log query.
    #[tool(
        name = "zaz_logs",
        annotations(read_only_hint = true),
        description = "Read captured log output for a process. `name` is the process name (e.g. \"server\"); use \"*\" or omit to query across all processes. Supports pagination (`offset`, `limit`) and case-insensitive substring search. Lines hidden by a process's `silence` setting are included, and each entry's `silenced` field marks them. A `silenced` of false can also mean unknown, because a daemon that predates the mark reports false for every line. Against a workspace supervisor, set `project` to select the member; a query is always scoped to one member."
    )]
    async fn zaz_logs(
        &self,
        Parameters(req): Parameters<LogsRequest>,
    ) -> Result<Json<LogsReport>, ErrorData> {
        let page = client::fetch_logs(&self.socket_path, &req)
            .await
            .map_err(into_error)?;
        Ok(Json(LogsReport {
            name: page.name,
            entries: page.lines.iter().map(Into::into).collect(),
            total_count: page.total_count,
            has_more: page.has_more,
            offset: page.offset,
        }))
    }

    /// Key names the running config loaded into each environment.
    #[tool(
        name = "zaz_env",
        annotations(read_only_hint = true),
        description = "Report which environment variable names the running config loaded for each group, task, and service, and which source each came from: an env_file, an env_command, or an inline env table. Also lists the names a source unset, the sources that produced no keys at all, the inherited names the base environment dropped, and the last source-refresh failure. Values are never returned, but the error of a failed source can carry that command's stderr. This describes the running config, so an edit that has not been reloaded is not in it; use zaz_config for the sources as written on disk. Use it to answer 'is FOO set for process X, and from where?' and 'did direnv load anything?'. Against a workspace supervisor, set `project` to select the member. Set `group` to narrow to one group."
    )]
    async fn zaz_env(
        &self,
        Parameters(req): Parameters<EnvRequest>,
    ) -> Result<Json<EnvToolReport>, ErrorData> {
        let report = client::fetch_env(&self.socket_path, req.project.as_deref())
            .await
            .map_err(into_error)?;
        let report =
            EnvToolReport::from_daemon(&report, req.group.as_deref()).ok_or_else(|| {
                ErrorData::invalid_params(
                    format!(
                        "no group named '{}' in the running config",
                        req.group.as_deref().unwrap_or_default()
                    ),
                    None,
                )
            })?;

        Ok(Json(report))
    }

    /// The record of each run, and percentiles of their durations.
    #[tool(
        name = "zaz_records",
        annotations(read_only_hint = true),
        description = "Read the stored record of each run of a task or group, or of each process lifetime of a service, newest first, with the p50, p95, and max duration of a task or group. Records survive a daemon restart, and include `zaz run-tasks` runs. Name what to read by `kind`, `group`, and, for a task or service, `name`. The figures cover the last 100 successful runs of the current definition: a task's current command, or each set of processes a group's current definition spawns, one entry per set. Without a current definition they cover the newest record's command or set. `outcomes: \"all\"` counts every outcome instead. Each entry says how many runs `matched` and how many `left_out` for each reason. Zero matched and zero left out means no recorded run, which is not the same as never ran: check `recording`, `dropped`, `store`, and `unplaced`. When `matched` is 0 and `left_out.outcome` is above 0, no success is recorded. The figures are absent, never 0, when none matched. Only `recording.state` of `on` means runs are being recorded; `unknown` does not. A record's `usage` holds what its processes used: CPU time in microseconds, peak resident memory of the largest single process in bytes (on Linux a small command can report the size of zaz itself), page faults, and block I/O counts. It covers the shell and each descendant waited for on the way up to it, so a shell stopped before it waited for its command leaves that command out. A record without `usage` was not measured, which is not zero. `limit` and `before` page the records and leave the figures alone. This answers while the daemon is starting or has a config error. Against a workspace supervisor, set `project`, or give `group` as `project/group`."
    )]
    async fn zaz_records(
        &self,
        Parameters(req): Parameters<RecordsRequest>,
    ) -> Result<Json<RecordsToolReport>, ErrorData> {
        let request = ApiRequest::GetRecords {
            kind: match req.kind {
                RecordsTarget::Task => RecordTarget::Task,
                RecordsTarget::Service => RecordTarget::Service,
                RecordsTarget::Group => RecordTarget::Group,
            },
            group: req.group,
            name: req.name,
            project: req.project,
            limit: req.limit,
            before: req.before,
            outcomes: req.outcomes.map(|outcomes| match outcomes {
                RecordsOutcomes::Successes => Outcomes::Successes,
                RecordsOutcomes::All => Outcomes::All,
            }),
        };
        let report = client::fetch_records(&self.socket_path, &request)
            .await
            .map_err(into_error)?;

        Ok(Json(RecordsToolReport::from_daemon(
            &report,
            EpochMillis::now(),
        )))
    }

    /// Return the parsed project configuration from disk.
    #[tool(
        name = "zaz_config",
        annotations(read_only_hint = true),
        description = "Return the parsed zaz project configuration: groups, file patterns, task and service commands, and global settings. Use this to understand how the project is wired up before diagnosing why something isn't restarting."
    )]
    async fn zaz_config(&self) -> Result<Json<ConfigReport>, ErrorData> {
        let cwd = self.cwd.clone();
        let explicit = self.explicit_config.clone();
        let (path, config) =
            tokio::task::spawn_blocking(move || client::discover_config(explicit.as_deref(), &cwd))
                .await
                .map_err(|e| ErrorData::internal_error(format!("config join error: {e}"), None))?
                .map_err(into_error)?;
        Ok(Json(ConfigReport::from_config(&path, &config)))
    }

    /// Restart every process in a single group.
    #[tool(
        name = "zaz_restart_group",
        annotations(read_only_hint = false, destructive_hint = true),
        description = "Restart all tasks and services in the named group. A running task is stopped and rerun. Services restart once the tasks that run have passed. An idle `on_change_only` task does not run, and a running one is stopped and rerun. A restart stops the run in flight, and a file change already queues a rerun, so no restart is needed after editing a watched file. Against a workspace supervisor, set `project` to select the member."
    )]
    async fn zaz_restart_group(
        &self,
        Parameters(req): Parameters<RestartGroupRequest>,
    ) -> Result<Json<MutationReport>, ErrorData> {
        let message = client::restart_group(&self.socket_path, &req.name, req.project.as_deref())
            .await
            .map_err(into_error)?;
        Ok(Json(MutationReport { message }))
    }

    /// Restart a single task or service within a group.
    #[tool(
        name = "zaz_restart_process",
        annotations(read_only_hint = false, destructive_hint = true),
        description = "Restart a single process inside a group. `group` is the group name and `process` is the task or service `name` field as declared in the config. A running task is stopped and rerun once. An idle task runs, even an `on_change_only` one. A service is restarted. A service whose group has not started its services yet, such as one that waits on a dependency, is refused with the reason, and `zaz_restart_group` starts it anyway. Against a workspace supervisor, set `project` to select the member."
    )]
    async fn zaz_restart_process(
        &self,
        Parameters(req): Parameters<RestartProcessRequest>,
    ) -> Result<Json<MutationReport>, ErrorData> {
        let message = client::restart_process(
            &self.socket_path,
            &req.group,
            &req.process,
            req.project.as_deref(),
        )
        .await
        .map_err(into_error)?;
        Ok(Json(MutationReport { message }))
    }

    /// Restart every group managed by the daemon.
    #[tool(
        name = "zaz_restart_all",
        annotations(read_only_hint = false, destructive_hint = true),
        description = "Restart every configured group, respecting `depends_on` ordering. Every running task is stopped and rerun, and the stops go out before any group restarts. An idle `on_change_only` task does not run, and a running one is stopped and rerun. A group with a `depends_on` waits for its dependencies before it runs or restarts anything. If such a group is skipped, its stopped tasks do not rerun until it next runs. Use sparingly; prefer `zaz_restart_group` when the change is scoped to one group."
    )]
    async fn zaz_restart_all(&self) -> Result<Json<MutationReport>, ErrorData> {
        let message = client::restart_all(&self.socket_path)
            .await
            .map_err(into_error)?;
        Ok(Json(MutationReport { message }))
    }

    /// Reload the project config from disk and apply additions, removals, and modifications.
    #[tool(
        name = "zaz_reload_config",
        annotations(read_only_hint = false, destructive_hint = true),
        description = "Re-read `zaz.toml`/`zaz.json` from disk. Added groups start, removed groups stop, and modified groups restart. The response message summarises counts; on parse or validation failure the daemon's error message is surfaced verbatim."
    )]
    async fn zaz_reload_config(&self) -> Result<Json<MutationReport>, ErrorData> {
        let message = client::reload_config(&self.socket_path)
            .await
            .map_err(into_error)?;
        Ok(Json(MutationReport { message }))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for ZazMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION"),
            ))
            .with_protocol_version(ProtocolVersion::LATEST)
            .with_instructions(SERVER_INSTRUCTIONS.to_string())
    }
}

/// Run the MCP server over stdio until the peer disconnects.
pub async fn run(opts: McpRunOptions) -> Result<(), McpError> {
    let McpRunOptions {
        cwd,
        socket_path,
        explicit_config,
    } = opts;
    let service = ZazMcpServer::new(socket_path, cwd, explicit_config)
        .serve(stdio())
        .await
        .map_err(|e| McpError::Serve(e.to_string()))?;
    service
        .waiting()
        .await
        .map_err(|e| McpError::Serve(e.to_string()))?;
    Ok(())
}

/// The message is all a client shows, so it ends in the error's hint.
fn into_error(err: McpError) -> ErrorData {
    let message = match err.hint() {
        Some(hint) => format!("{err}; {hint}"),
        None => err.to_string(),
    };

    ErrorData::internal_error(message, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> ZazMcpServer {
        ZazMcpServer::new(
            PathBuf::from("/tmp/zaz-mcp-test.sock"),
            PathBuf::from("."),
            None,
        )
    }

    #[test]
    fn get_info_advertises_zaz_mcp() {
        let info = server().get_info();
        assert_eq!(info.server_info.name, "zaz-mcp");
        assert_eq!(info.server_info.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(info.instructions.as_deref(), Some(SERVER_INSTRUCTIONS));
    }

    #[test]
    fn instructions_carry_the_canonical_glossary() {
        let info = server().get_info();
        let instructions = info.instructions.expect("instructions must be set");
        for term in [
            "supervisor:",
            "daemon:",
            "group:",
            "task:",
            "service:",
            "process:",
        ] {
            assert!(
                instructions.contains(term),
                "glossary missing {term} in {instructions}"
            );
        }
    }

    #[test]
    fn process_type_descriptions_say_services() {
        let router = ZazMcpServer::tool_router();
        let tools = router.list_all();
        let describe = |name: &str| -> String {
            tools
                .iter()
                .find(|t| t.name.as_ref() == name)
                .and_then(|t| t.description.as_ref())
                .map(|d| d.to_string())
                .unwrap_or_default()
        };

        assert!(describe("zaz_restart_group").contains("tasks and services"));
        assert!(describe("zaz_status").contains("tasks and services"));
        assert!(describe("zaz_config").contains("task and service commands"));
        assert!(describe("zaz_restart_process").contains("task or service"));

        // The background-process sense must survive untouched.
        assert!(describe("zaz_status").contains("is the daemon running?"));
    }

    #[test]
    fn the_status_description_explains_freshness() {
        let router = ZazMcpServer::tool_router();
        let tools = router.list_all();
        let description = tools
            .iter()
            .find(|t| t.name.as_ref() == "zaz_status")
            .and_then(|t| t.description.as_ref())
            .map(|d| d.to_string())
            .unwrap_or_default();

        for phrase in [
            "as of the report's `now`",
            "freshness is its processes' times",
            "`last_finish_carried`",
            "previous definition",
            "even when the run finished after the rebuild",
            "reset when the daemon restarts",
            "`members` list gives each member's own start",
            "`restart_owed`",
            "`watched_files` is null when the count is unknown, which is not 0",
            "null while any member's count is unknown or members are still attaching",
            "does not prove that saves are seen",
            "a null `daemon_version` means the daemon is too old to report one",
        ] {
            assert!(description.contains(phrase), "missing {phrase:?}");
        }
    }

    /// Catches a restart description that promises a kill the daemon does not do, or compares a
    /// restart to a file change, which only queues behind a running task. It cannot prove that the
    /// daemon stops anything.
    #[test]
    fn the_restart_descriptions_say_a_running_task_is_stopped() {
        let router = ZazMcpServer::tool_router();
        let tools = router.list_all();
        let describe = |name: &str| -> String {
            tools
                .iter()
                .find(|t| t.name.as_ref() == name)
                .and_then(|t| t.description.as_ref())
                .map(|d| d.to_string())
                .unwrap_or_default()
        };

        for (tool, phrases) in [
            (
                "zaz_restart_group",
                &[
                    "A running task is stopped and rerun",
                    "idle `on_change_only` task does not run",
                    "a running one is stopped and rerun",
                    "stops the run in flight",
                    "a file change already queues a rerun",
                ][..],
            ),
            (
                "zaz_restart_process",
                &["A running task is stopped and rerun"][..],
            ),
            (
                "zaz_restart_all",
                &[
                    "Every running task is stopped and rerun",
                    "idle `on_change_only` task does not run",
                    "a running one is stopped and rerun",
                ][..],
            ),
        ] {
            let description = describe(tool);
            for phrase in phrases {
                assert!(description.contains(phrase), "{tool} missing {phrase:?}");
            }

            for stale in [
                "file-change-triggered",
                "the same way a file change would",
                "Use after editing code",
            ] {
                assert!(!description.contains(stale), "{tool} still says {stale:?}");
            }
        }
    }

    /// Catches a count declared as a plain number, so that a client rejects the `null` of an
    /// unknown one, and a description that leaves out what the number means.
    #[test]
    fn the_status_schema_says_when_the_file_count_is_unknown() {
        let router = ZazMcpServer::tool_router();
        let tools = router.list_all();
        let schema = tools
            .iter()
            .find(|t| t.name.as_ref() == "zaz_status")
            .and_then(|t| t.output_schema.as_ref())
            .map(|s| serde_json::Value::Object((**s).clone()))
            .expect("zaz_status declares an output schema");

        for (object, phrases) in [
            (
                &schema,
                &[
                    "`patterns` match",
                    "`null` when unknown, which is not 0",
                    "no config is loaded",
                    "predates the count",
                    "sum of the members' counts",
                    "members are still attaching",
                    "counts twice",
                    "does not prove that saves are seen",
                    "lag for a directory that Linux is not watching",
                ][..],
            ),
            (
                &schema["$defs"]["MemberReport"],
                &["`null` when unknown"][..],
            ),
        ] {
            let property = &object["properties"]["watched_files"];
            assert_eq!(
                property["type"],
                serde_json::json!(["integer", "null"]),
                "{property}"
            );

            let description = property["description"]
                .as_str()
                .unwrap_or_default()
                .replace('\n', " ");
            for phrase in phrases {
                assert!(description.contains(phrase), "missing {phrase:?}");
            }

            // An unknown count is written as `null`, never left out.
            let required = object["required"].as_array().expect("required keys");
            assert!(
                required.iter().any(|key| key == "watched_files"),
                "{required:?}"
            );
        }
    }

    /// A process that owes no restart leaves the key out, so a schema must not require it.
    #[test]
    fn the_status_schema_offers_an_owed_restart_without_requiring_it() {
        let router = ZazMcpServer::tool_router();
        let tools = router.list_all();
        let schema = tools
            .iter()
            .find(|t| t.name.as_ref() == "zaz_status")
            .and_then(|t| t.output_schema.as_ref())
            .expect("zaz_status declares an output schema");

        let process = &serde_json::Value::Object((**schema).clone())["$defs"]["ProcessReport"];
        assert!(
            process["properties"]["restart_owed"].is_object(),
            "{process}"
        );

        let required = process["required"].as_array().expect("required keys");
        assert!(
            !required.iter().any(|key| key == "restart_owed"),
            "{process}"
        );
    }

    #[test]
    fn the_status_schema_marks_every_absolute_time_as_a_date_time() {
        let router = ZazMcpServer::tool_router();
        let tools = router.list_all();
        let schema = tools
            .iter()
            .find(|t| t.name.as_ref() == "zaz_status")
            .and_then(|t| t.output_schema.as_ref())
            .map(|s| serde_json::Value::Object((**s).clone()))
            .expect("zaz_status declares an output schema");

        let mut formatted = std::collections::BTreeSet::new();
        let mut absolute = std::collections::BTreeSet::new();
        let mut unformatted = Vec::new();
        collect_time_properties(&schema, &mut formatted, &mut absolute, &mut unformatted);

        assert!(
            unformatted.is_empty(),
            "time properties without `format: date-time`: {unformatted:?}"
        );

        let expected: std::collections::BTreeSet<String> = [
            "now",
            "last_change_at",
            "daemon_started_at",
            "last_started_at",
            "last_finished_at",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        assert_eq!(formatted, expected);
        assert_eq!(absolute, expected);
    }

    fn collect_time_properties(
        value: &serde_json::Value,
        formatted: &mut std::collections::BTreeSet<String>,
        absolute: &mut std::collections::BTreeSet<String>,
        unformatted: &mut Vec<String>,
    ) {
        match value {
            serde_json::Value::Object(map) => {
                if let Some(serde_json::Value::Object(props)) = map.get("properties") {
                    for (name, prop) in props {
                        if name == "now" || name.ends_with("_at") {
                            absolute.insert(name.clone());

                            if prop.get("format").and_then(|f| f.as_str()) == Some("date-time") {
                                formatted.insert(name.clone());
                            } else {
                                unformatted.push(name.clone());
                            }
                        }
                    }
                }

                for child in map.values() {
                    collect_time_properties(child, formatted, absolute, unformatted);
                }
            }
            serde_json::Value::Array(items) => {
                for child in items {
                    collect_time_properties(child, formatted, absolute, unformatted);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn a_too_old_daemon_error_says_how_to_restart() {
        let error = into_error(McpError::DaemonTooOld {
            feature: "the loaded environment report",
        });

        assert!(error.message.contains("too old"), "{}", error.message);
        assert!(error.message.contains("zaz restart"), "{}", error.message);
        assert!(!error.message.contains("hint:"), "{}", error.message);
    }

    /// Catches a hint that stops at the error type, so a client is never told what to do.
    #[test]
    fn an_error_with_a_hint_ends_in_it() {
        for error in [
            McpError::DaemonNotRunning {
                socket: PathBuf::from("/tmp/zaz.sock"),
            },
            McpError::NoConfig {
                start_dir: PathBuf::from("/tmp/elsewhere"),
            },
        ] {
            let expected = format!("{error}; {}", error.hint().unwrap());

            assert_eq!(into_error(error).message, expected);
        }
    }

    #[test]
    fn get_info_enables_tool_capability() {
        let info = server().get_info();
        assert!(
            info.capabilities.tools.is_some(),
            "tools capability must be advertised"
        );
    }

    #[test]
    fn tool_router_lists_all_tools() {
        let router = ZazMcpServer::tool_router();
        let tools = router.list_all();
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
        for expected in [
            "zaz_status",
            "zaz_list_groups",
            "zaz_logs",
            "zaz_env",
            "zaz_config",
            "zaz_restart_group",
            "zaz_restart_process",
            "zaz_restart_all",
            "zaz_reload_config",
            "zaz_records",
        ] {
            assert!(names.contains(&expected), "missing {expected} in {names:?}");
        }
        assert_eq!(names.len(), 10, "expected exactly ten tools, got {names:?}");
    }

    /// Clients such as Claude Code's plan mode run a tool without asking only when it declares
    /// itself read-only. A tool that loses its hint prompts again, and a mutating tool that
    /// claims read-only would run unasked.
    #[test]
    fn tool_annotations_mark_read_only_and_destructive_tools() {
        let router = ZazMcpServer::tool_router();
        let tools = router.list_all();

        let expected = [
            ("zaz_status", true, None),
            ("zaz_list_groups", true, None),
            ("zaz_logs", true, None),
            ("zaz_env", true, None),
            ("zaz_config", true, None),
            ("zaz_records", true, None),
            ("zaz_restart_group", false, Some(true)),
            ("zaz_restart_process", false, Some(true)),
            ("zaz_restart_all", false, Some(true)),
            ("zaz_reload_config", false, Some(true)),
        ];
        assert_eq!(
            tools.len(),
            expected.len(),
            "a new tool needs an entry here"
        );

        for (name, read_only, destructive) in expected {
            let tool = tools
                .iter()
                .find(|t| t.name == name)
                .unwrap_or_else(|| panic!("missing {name}"));
            let annotations = tool
                .annotations
                .as_ref()
                .unwrap_or_else(|| panic!("{name} carries no annotations"));

            assert_eq!(
                annotations.read_only_hint,
                Some(read_only),
                "{name} readOnlyHint"
            );
            assert_eq!(
                annotations.destructive_hint, destructive,
                "{name} destructiveHint"
            );
        }
    }

    #[test]
    fn tool_router_does_not_expose_shutdown() {
        let router = ZazMcpServer::tool_router();
        let tools = router.list_all();
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
        assert!(
            !names.iter().any(|n| n.contains("shutdown")),
            "shutdown tool must not be exposed; got {names:?}"
        );
    }
}
