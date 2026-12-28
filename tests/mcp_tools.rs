//! Integration tests for the ten MCP tools against a running zaz daemon.
//!
//! Each test brings up a real daemon via `zaz start`, spawns `zaz mcp`,
//! drives the JSON-RPC handshake and a single `tools/call`, then asserts on
//! the structured response. The daemon is torn down by an RAII guard so a
//! failed assertion does not leak processes.

mod support;

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use support::{reap_daemons, send_raw_lines, zaz_command, StartedDaemon};
use tempfile::TempDir;
use zaz_daemon::{ApiResponse, EpochMillis};
use zaz_mcp::{
    ConfigReport, EnvSourceKindReport, EnvStartReport, EnvToolReport, GroupsReport, LogsReport,
    MutationReport, RecordsOutcomes, RecordsToolReport, StatusReport,
};

const INITIALIZE_REQUEST: &str = concat!(
    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","#,
    r#""params":{"protocolVersion":"2025-06-18","capabilities":{},"#,
    r#""clientInfo":{"name":"zaz-test","version":"0"}}}"#,
    "\n",
);

const INITIALIZED_NOTIFICATION: &str = concat!(
    r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    "\n",
);

fn write_test_config(temp: &TempDir) -> PathBuf {
    let config_path = temp.path().join("zaz.toml");
    std::fs::write(
        &config_path,
        r#"
[[group]]
name = "backend"
patterns = ["**/*.rs"]

[[group.task]]
name = "noop"
command = "true"

[[group.daemon]]
name = "sleeper"
command = "sleep 60"
"#,
    )
    .unwrap();
    config_path
}

fn unique_socket_path(temp: &TempDir, label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    temp.path().join(format!("{label}-{nanos}.sock"))
}

fn spawn_mcp(socket_str: &str, cwd: &Path) -> Child {
    zaz_command()
        .args(["--socket", socket_str, "mcp"])
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn zaz mcp")
}

fn read_response_with_id(child: &mut Child, id: u64, timeout: Duration) -> Value {
    let stdout = child
        .stdout
        .take()
        .expect("zaz mcp child should have piped stdout");
    let mut reader = BufReader::new(stdout);
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => panic!("read_line failed: {e}"),
        }
        let value: Value = match serde_json::from_str(line.trim()) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if value.get("id").and_then(Value::as_u64) == Some(id) {
            return value;
        }
    }
    panic!("did not receive JSON-RPC response with id {id} within {timeout:?}");
}

fn await_child_exit(child: &mut Child, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child
            .try_wait()
            .unwrap_or_else(|e| panic!("poll {label}: {e}"))
        {
            Some(_) => return,
            None if Instant::now() >= deadline => {
                child.kill().ok();
                panic!("{label} did not exit within 5s after stdin close");
            }
            None => thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// Spawn `zaz mcp`, run the initialize/initialized/tools-call sequence for a
/// single tool, and return the JSON-RPC response value (always with id=2).
fn call_tool(socket_path: &Path, cwd: &Path, tool_name: &str, arguments: Value) -> Value {
    let socket_str = socket_path.to_string_lossy().into_owned();
    let mut child = spawn_mcp(&socket_str, cwd);

    let request = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {"name": tool_name, "arguments": arguments},
    });
    let mut request_line = serde_json::to_string(&request).expect("serialize tools/call request");
    request_line.push('\n');

    {
        let mut stdin = child.stdin.take().expect("piped stdin");
        stdin.write_all(INITIALIZE_REQUEST.as_bytes()).unwrap();
        stdin
            .write_all(INITIALIZED_NOTIFICATION.as_bytes())
            .unwrap();
        stdin.write_all(request_line.as_bytes()).unwrap();
    }

    let response = read_response_with_id(&mut child, 2, Duration::from_secs(10));
    await_child_exit(&mut child, &format!("zaz mcp ({tool_name})"));
    response
}

fn structured_content(response: &Value) -> &Value {
    response
        .pointer("/result/structuredContent")
        .unwrap_or_else(|| panic!("response missing result.structuredContent: {response}"))
}

fn parse_structured<T: serde::de::DeserializeOwned>(response: &Value) -> T {
    let sc = structured_content(response);
    serde_json::from_value(sc.clone())
        .unwrap_or_else(|e| panic!("structuredContent did not parse ({e}): {sc}"))
}

fn assert_not_error(response: &Value) {
    assert!(
        response.get("error").is_none(),
        "expected success result, got JSON-RPC error: {response}"
    );
    let is_error = response
        .pointer("/result/isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    assert!(!is_error, "tool result reported isError=true: {response}");
}

#[test]
fn mcp_zaz_status_against_running_daemon() {
    let temp = TempDir::new().unwrap();
    let config = write_test_config(&temp);
    let socket = unique_socket_path(&temp, "mcp-status");
    let _guard = StartedDaemon::launch(temp.path(), &config, &socket);

    let response = call_tool(&socket, temp.path(), "zaz_status", json!({}));

    assert_not_error(&response);
    let report: StatusReport = parse_structured(&response);
    let group_names: Vec<&str> = report.groups.iter().map(|g| g.name.as_str()).collect();
    assert!(
        group_names.contains(&"backend"),
        "expected `backend` in groups, got {group_names:?}"
    );
    assert!(report.now.is_some(), "the report carries the client's now");
    assert!(
        report.daemon_started_at.is_some() && report.daemon_started_age_ms.is_some(),
        "a single daemon reports its start end to end"
    );
    assert_eq!(report.client_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(
        report.daemon_version.as_deref(),
        Some(env!("CARGO_PKG_VERSION"))
    );
}

/// A temporary directory that stops any daemon still holding a lock in it when it drops. A daemon
/// that fails to come up leaves no guard of its own.
struct Reaped(TempDir);

impl Drop for Reaped {
    fn drop(&mut self) {
        reap_daemons(self.0.path());
    }
}

/// Call `zaz_status` until `done` accepts its report. A count finishes after the daemon answers,
/// so one read says nothing.
fn wait_for_status(socket: &Path, cwd: &Path, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let response = call_tool(socket, cwd, "zaz_status", json!({}));
        assert_not_error(&response);
        let report = structured_content(&response).clone();
        if done(&report) {
            return report;
        }
        assert!(
            Instant::now() < deadline,
            "the status never settled: {report}"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn mcp_zaz_status_reports_the_watched_file_count() {
    let temp = Reaped(TempDir::new().unwrap());
    let dir = temp.0.path();
    let config = write_test_config(&temp.0);
    std::fs::write(dir.join("a.rs"), "").unwrap();
    let socket = unique_socket_path(&temp.0, "mcp-count");
    let _guard = StartedDaemon::launch(dir, &config, &socket);

    wait_for_status(&socket, dir, |report| report["watched_files"] == 1);

    std::fs::write(dir.join("b.rs"), "").unwrap();
    wait_for_status(&socket, dir, |report| report["watched_files"] == 2);

    std::fs::remove_file(dir.join("a.rs")).unwrap();
    wait_for_status(&socket, dir, |report| report["watched_files"] == 1);
}

/// A service's finish as status and the exit line report it. Catches a PTY failure read as exit
/// code 1, and a death by signal given a code.
#[test]
fn mcp_zaz_status_reports_the_real_exit_code_of_a_service() {
    let temp = Reaped(TempDir::new().unwrap());
    let dir = temp.0.path();
    let config = dir.join("zaz.toml");
    std::fs::write(
        &config,
        r#"
[[group]]
name = "exits"
patterns = ["*.never-matches"]

[[group.service]]
name = "pty"
command = "exit 2"

[[group.service]]
name = "signalled"
command = "kill -KILL $$"

[[group.service]]
name = "piped"
no_pty = true
command = "exit 3"
"#,
    )
    .unwrap();
    let socket = unique_socket_path(&temp.0, "mcp-exit");
    let _guard = StartedDaemon::launch(dir, &config, &socket);

    let report = wait_for_status(&socket, dir, |report| {
        report["groups"][0]["processes"]
            .as_array()
            .is_some_and(|processes| processes.iter().all(|p| !p["last_finished_at"].is_null()))
    });

    let exit_code = |name: &str| {
        report["groups"][0]["processes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == name)
            .map(|p| p["exit_code"].clone())
            .unwrap()
    };
    assert_eq!(exit_code("pty"), 2);
    assert_eq!(exit_code("signalled"), Value::Null);
    assert_eq!(exit_code("piped"), 3);

    for (name, line) in [
        ("pty", "(exit code: 2)"),
        ("signalled", "(exit code: ?)"),
        ("piped", "(exit code: 3)"),
    ] {
        let response = call_tool(&socket, dir, "zaz_logs", json!({ "name": name }));
        assert_not_error(&response);
        let logs: LogsReport = parse_structured(&response);

        assert!(
            logs.entries.iter().any(|e| e.content.contains(line)),
            "no `{line}` for {name}: {:?}",
            logs.entries
        );
    }
}

#[test]
fn mcp_zaz_list_groups_returns_summary() {
    let temp = TempDir::new().unwrap();
    let config = write_test_config(&temp);
    let socket = unique_socket_path(&temp, "mcp-list");
    let _guard = StartedDaemon::launch(temp.path(), &config, &socket);

    let response = call_tool(&socket, temp.path(), "zaz_list_groups", json!({}));

    assert_not_error(&response);
    let report: GroupsReport = parse_structured(&response);
    assert_eq!(
        report.groups.len(),
        1,
        "expected exactly one group, got {:?}",
        report.groups
    );
    let group = &report.groups[0];
    assert_eq!(group.name, "backend");
    assert_eq!(group.task_count, 1, "task_count mismatch: {group:?}");
    assert_eq!(group.service_count, 1, "service_count mismatch: {group:?}");
}

#[test]
fn mcp_zaz_logs_returns_paginated_envelope() {
    let temp = TempDir::new().unwrap();
    let config = write_test_config(&temp);
    let socket = unique_socket_path(&temp, "mcp-logs");
    let _guard = StartedDaemon::launch(temp.path(), &config, &socket);

    let response = call_tool(&socket, temp.path(), "zaz_logs", json!({}));

    assert_not_error(&response);
    let report: LogsReport = parse_structured(&response);
    assert_eq!(report.name, "*", "default name should resolve to wildcard");
}

/// A silenced task's stdout line is returned marked, and its unsilenced stderr line is not.
/// The assertion reads the raw JSON, so a field missing from the output schema fails it. It
/// cannot prove how a daemon that predates the mark answers.
#[test]
fn mcp_zaz_logs_reports_silenced_lines() {
    let temp = TempDir::new().unwrap();
    let config = temp.path().join("zaz.toml");
    std::fs::write(
        &config,
        r#"
[[group]]
name = "g"
patterns = []

[[group.task]]
name = "hush"
command = "sh -c 'echo quiet-$((1+1)); echo loud-$((2+2)) >&2'"
silence = "stdout"
"#,
    )
    .unwrap();
    let socket = unique_socket_path(&temp, "mcp-silenced");
    let _guard = StartedDaemon::launch(temp.path(), &config, &socket);

    let deadline = Instant::now() + Duration::from_secs(20);
    let entries = loop {
        let response = call_tool(&socket, temp.path(), "zaz_logs", json!({"name": "hush"}));
        assert_not_error(&response);
        let entries = structured_content(&response)["entries"]
            .as_array()
            .unwrap_or_else(|| panic!("entries is not an array: {response}"))
            .clone();
        let has = |text: &str| entries.iter().any(|e| e["content"] == text);
        if has("quiet-2") && has("loud-4") {
            break entries;
        }
        assert!(
            Instant::now() < deadline,
            "both lines were never stored: {entries:?}"
        );
        thread::sleep(Duration::from_millis(100));
    };

    let find = |text: &str| entries.iter().find(|e| e["content"] == text).unwrap();
    let quiet = find("quiet-2");
    assert_eq!(quiet["output_kind"], "stdout");
    assert_eq!(quiet["silenced"], json!(true), "{quiet}");
    let loud = find("loud-4");
    assert_eq!(loud["output_kind"], "stderr");
    assert_eq!(loud["silenced"], json!(false), "{loud}");
}

const HOLD_CONFIG: &str = r#"
[[group]]
name = "backend"
patterns = ["**/*.rs"]

[[group.task]]
name = "noop"
command = "true"

[[group.service]]
name = "sleeper"
command = "sleep 60"

[[group.service]]
name = "boots"
command = "sleep 60"
ready_check = "true"
restart_hold = "until_ready"

[[group.service]]
name = "capped"
command = "sleep 60"
ready_check = "true"
restart_hold = 5000
"#;

#[test]
fn mcp_zaz_config_returns_parsed_config() {
    let temp = TempDir::new().unwrap();
    let config = temp.path().join("zaz.toml");
    std::fs::write(&config, HOLD_CONFIG).unwrap();
    let socket = unique_socket_path(&temp, "mcp-config");
    let _guard = StartedDaemon::launch(temp.path(), &config, &socket);

    let response = call_tool(&socket, temp.path(), "zaz_config", json!({}));

    assert_not_error(&response);
    let report: ConfigReport = parse_structured(&response);
    assert!(
        report.path.ends_with("zaz.toml"),
        "config path should end with zaz.toml, got {:?}",
        report.path
    );
    assert_eq!(report.groups.len(), 1);
    let group = &report.groups[0];
    assert_eq!(group.name, "backend");
    assert_eq!(group.tasks.len(), 1);
    assert_eq!(group.tasks[0].name, "noop");
    let holds: Vec<(&str, &str)> = group
        .services
        .iter()
        .map(|s| (s.name.as_str(), s.restart_hold.as_str()))
        .collect();
    assert_eq!(
        holds,
        [
            ("sleeper", "off"),
            ("boots", "until_ready"),
            ("capped", "5s")
        ]
    );
}

const ENV_CONFIG: &str = r#"
[settings]
env_file = "base.env"

[[group]]
name = "api"
patterns = []
env_command = "cat group.json"
env = { INLINE_KEY = "zz-val-inline" }

[[group.task]]
name = "build"
command = "true"
env_file = "task.env"

[[group.service]]
name = "web"
command = "sleep 60"
env_command = "printf ''"

[[group]]
name = "plain"
patterns = []

[[group.task]]
name = "noop"
command = "true"
"#;

fn write_env_project(temp: &TempDir) -> PathBuf {
    let dir = temp.path();
    std::fs::write(dir.join("base.env"), "BASE_KEY=zz-val-base\n").unwrap();
    std::fs::write(dir.join("task.env"), "TASK_KEY=zz-val-task\n").unwrap();
    std::fs::write(
        dir.join("group.json"),
        r#"{"GROUP_KEY":"zz-val-group","BASE_KEY":null}"#,
    )
    .unwrap();

    let config = dir.join("zaz.toml");
    std::fs::write(&config, ENV_CONFIG).unwrap();
    config
}

#[test]
fn mcp_zaz_env_reports_key_names_and_sources_without_values() {
    let temp = TempDir::new().unwrap();
    let config = write_env_project(&temp);
    let socket = unique_socket_path(&temp, "mcp-env");
    let _guard = StartedDaemon::launch(temp.path(), &config, &socket);

    let response = call_tool(&socket, temp.path(), "zaz_env", json!({}));

    assert_not_error(&response);
    assert!(
        !response.to_string().contains("zz-val"),
        "no value may reach the tool result: {response}"
    );
    let report: EnvToolReport = parse_structured(&response);
    assert!(report.scope.contains("running config"));
    assert_eq!(report.groups.len(), 2);

    let api = &report.groups[0];
    assert!(matches!(api.starts_from, EnvStartReport::Base));
    let fields: Vec<&str> = api.sources.iter().map(|s| s.field.as_str()).collect();
    assert_eq!(
        fields,
        [
            "settings env_file",
            "group 'api' env_command",
            "group 'api' env"
        ]
    );
    assert_eq!(api.sources[0].set, ["BASE_KEY"]);
    assert_eq!(api.sources[1].set, ["GROUP_KEY"]);
    assert_eq!(api.sources[1].unset, ["BASE_KEY"]);
    assert!(matches!(api.sources[2].kind, EnvSourceKindReport::Inline));
    assert_eq!(api.sources[2].set, ["INLINE_KEY"]);

    let build = &api.tasks[0];
    assert_eq!(build.sources.last().unwrap().set, ["TASK_KEY"]);

    let web = &api.services[0];
    let silent = web.sources.last().unwrap();
    assert!(silent.produced_no_keys, "{silent:?}");
    assert_eq!(silent.origin.as_deref(), Some("printf ''"));

    let plain = &report.groups[1];
    assert!(matches!(plain.starts_from, EnvStartReport::Daemon));
}

#[test]
fn mcp_zaz_env_narrows_to_a_group_and_rejects_an_unknown_one() {
    let temp = TempDir::new().unwrap();
    let config = write_env_project(&temp);
    let socket = unique_socket_path(&temp, "mcp-env-group");
    let _guard = StartedDaemon::launch(temp.path(), &config, &socket);

    let response = call_tool(&socket, temp.path(), "zaz_env", json!({"group": "plain"}));
    assert_not_error(&response);
    let report: EnvToolReport = parse_structured(&response);
    assert_eq!(report.groups.len(), 1);
    assert_eq!(report.groups[0].name, "plain");

    let response = call_tool(&socket, temp.path(), "zaz_env", json!({"group": "nope"}));
    assert!(
        response.get("error").is_some()
            || response
                .pointer("/result/isError")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        "an unknown group should error: {response}"
    );
}

#[test]
fn mcp_zaz_restart_group_succeeds() {
    let temp = TempDir::new().unwrap();
    let config = write_test_config(&temp);
    let socket = unique_socket_path(&temp, "mcp-restart-group");
    let _guard = StartedDaemon::launch(temp.path(), &config, &socket);

    let response = call_tool(
        &socket,
        temp.path(),
        "zaz_restart_group",
        json!({"name": "backend"}),
    );

    assert_not_error(&response);
    let report: MutationReport = parse_structured(&response);
    assert!(
        report.message.contains("backend"),
        "restart_group message should mention the group name, got: {}",
        report.message
    );
}

#[test]
fn mcp_zaz_restart_process_succeeds() {
    let temp = TempDir::new().unwrap();
    let config = write_test_config(&temp);
    let socket = unique_socket_path(&temp, "mcp-restart-proc");
    let _guard = StartedDaemon::launch(temp.path(), &config, &socket);

    let response = call_tool(
        &socket,
        temp.path(),
        "zaz_restart_process",
        json!({"group": "backend", "process": "sleeper"}),
    );

    assert_not_error(&response);
    let report: MutationReport = parse_structured(&response);
    assert!(
        report.message.contains("sleeper"),
        "restart_process message should mention the process name, got: {}",
        report.message
    );
}

#[test]
fn mcp_zaz_restart_all_succeeds() {
    let temp = TempDir::new().unwrap();
    let config = write_test_config(&temp);
    let socket = unique_socket_path(&temp, "mcp-restart-all");
    let _guard = StartedDaemon::launch(temp.path(), &config, &socket);

    let response = call_tool(&socket, temp.path(), "zaz_restart_all", json!({}));

    assert_not_error(&response);
    let report: MutationReport = parse_structured(&response);
    assert!(
        report.message.contains("all groups"),
        "restart_all message should mention all groups, got: {}",
        report.message
    );
}

#[test]
fn mcp_zaz_reload_config_succeeds() {
    let temp = TempDir::new().unwrap();
    let config = write_test_config(&temp);
    let socket = unique_socket_path(&temp, "mcp-reload");
    let _guard = StartedDaemon::launch(temp.path(), &config, &socket);

    let response = call_tool(&socket, temp.path(), "zaz_reload_config", json!({}));

    assert_not_error(&response);
    let report: MutationReport = parse_structured(&response);
    assert!(
        report.message.contains("config reloaded"),
        "reload_config message should mention 'config reloaded', got: {}",
        report.message
    );
}

#[test]
fn mcp_zaz_restart_group_unknown_returns_error() {
    let temp = TempDir::new().unwrap();
    let config = write_test_config(&temp);
    let socket = unique_socket_path(&temp, "mcp-restart-bad");
    let _guard = StartedDaemon::launch(temp.path(), &config, &socket);

    let response = call_tool(
        &socket,
        temp.path(),
        "zaz_restart_group",
        json!({"name": "does-not-exist"}),
    );

    let serialized = response.to_string();
    let has_jsonrpc_error = response.get("error").is_some();
    let has_tool_error = response
        .pointer("/result/isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    assert!(
        has_jsonrpc_error || has_tool_error,
        "expected an error response for unknown group, got: {serialized}"
    );
    assert!(
        serialized.contains("does-not-exist"),
        "error response should mention the unknown group name, got: {serialized}"
    );
    assert!(
        serialized.contains("restart_group"),
        "error response should mention the operation, got: {serialized}"
    );
}

/// A daemon outside a workspace ignores `project`. Catches a tool that then restarts, or reports on,
/// a project the caller did not name.
#[test]
fn mcp_tools_refuse_a_project_outside_a_workspace() {
    let temp = TempDir::new().unwrap();
    let config = write_test_config(&temp);
    let socket = unique_socket_path(&temp, "mcp-project");
    let _guard = StartedDaemon::launch(temp.path(), &config, &socket);
    let pid = |status: &Value| {
        let report: StatusReport = serde_json::from_value(status.clone()).unwrap();
        let processes = &report.groups[0].processes;
        processes.iter().find(|p| p.name == "sleeper").unwrap().pid
    };
    let before = wait_for_status(&socket, temp.path(), |status| pid(status).is_some());

    for (tool, arguments) in [
        ("zaz_restart_group", json!({"name": "backend"})),
        (
            "zaz_restart_process",
            json!({"group": "backend", "process": "sleeper"}),
        ),
        ("zaz_logs", json!({})),
        ("zaz_env", json!({})),
        ("zaz_records", json!({"kind": "group", "group": "backend"})),
    ] {
        let mut named = arguments;
        named["project"] = json!("nope");
        let response = call_tool(&socket, temp.path(), tool, named);

        let message = response["error"]["message"]
            .as_str()
            .unwrap_or_else(|| panic!("{tool} accepted the project: {response}"));
        assert!(message.contains("project 'nope'"), "{tool}: {message}");
        assert!(message.contains("zaz.toml"), "{tool}: {message}");
        assert!(message.contains("leave out `project`"), "{tool}: {message}");
    }

    let after = call_tool(&socket, temp.path(), "zaz_status", json!({}));
    assert_eq!(
        pid(structured_content(&after)),
        pid(&before),
        "a refused restart restarts nothing"
    );
}

/// A two-member workspace supervisor for the qualified-name MCP round-trips.
/// The MCP server is pointed at the supervisor socket, so qualified
/// `project/group` names route through the supervisor to the member daemons.
struct StartedWorkspace {
    _temp: TempDir,
    home: PathBuf,
    root: PathBuf,
    ws_socket: PathBuf,
}

impl StartedWorkspace {
    fn launch() -> Self {
        Self::launch_with_files(&[])
    }

    /// Launch with `files`, named from the workspace root, already in place.
    fn launch_with_files(files: &[&str]) -> Self {
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let root = temp.path().join("ws");
        std::fs::create_dir_all(root.join(".zaz")).unwrap();
        let ws_socket = root.join(".zaz").join("daemon.sock");

        let a = Self::write_member(&root, "a");
        let b = Self::write_member(&root, "b");
        for file in files {
            std::fs::write(root.join(file), "").unwrap();
        }

        // Built before the start, so a failed or partial start is torn down too.
        let ws = Self {
            _temp: temp,
            home,
            root,
            ws_socket,
        };

        let output = zaz_command()
            .args([
                "-c",
                a.to_str().unwrap(),
                "-c",
                b.to_str().unwrap(),
                "--socket",
                ws.ws_socket.to_str().unwrap(),
                "start",
            ])
            .current_dir(&ws.root)
            .env("HOME", &ws.home)
            .output()
            .expect("run zaz start");
        assert!(
            output.status.success(),
            "workspace start failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        ws.wait_ready();
        ws
    }

    fn write_member(root: &Path, name: &str) -> PathBuf {
        let dir = root.join(name);
        std::fs::create_dir_all(dir.join(".zaz")).unwrap();
        let config = dir.join("zaz.toml");
        std::fs::write(
            &config,
            "[[group]]\nname = \"g\"\npatterns = [\"*.txt\"]\n\n[[group.daemon]]\nname = \"d\"\ncommand = \"sleep 600\"\n",
        )
        .unwrap();
        config
    }

    fn wait_ready(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let output = zaz_command()
                .args(["--socket", self.ws_socket.to_str().unwrap(), "status"])
                .current_dir(&self.root)
                .env("HOME", &self.home)
                .output()
                .expect("run zaz status");
            if output.status.code() == Some(0)
                && String::from_utf8_lossy(&output.stdout).contains("Daemon Status: Running")
            {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("workspace supervisor did not become ready in time");
    }
}

impl Drop for StartedWorkspace {
    fn drop(&mut self) {
        let _ = zaz_command()
            .args(["--socket", self.ws_socket.to_str().unwrap(), "stop"])
            .current_dir(&self.root)
            .env("HOME", &self.home)
            .output();
        reap_daemons(self._temp.path());
    }
}

#[test]
fn mcp_workspace_status_adds_up_its_members_counts() {
    let ws = StartedWorkspace::launch_with_files(&["a/one.txt", "b/one.txt", "b/two.txt"]);
    let counts = |report: &Value| {
        (
            report["watched_files"].clone(),
            report["members"][0]["watched_files"].clone(),
            report["members"][1]["watched_files"].clone(),
        )
    };

    wait_for_status(&ws.ws_socket, &ws.root, |report| {
        counts(report) == (json!(3), json!(1), json!(2))
    });

    let output = zaz_command()
        .args(["--config", "b/zaz.toml", "stop"])
        .current_dir(&ws.root)
        .env("HOME", &ws.home)
        .output()
        .expect("run zaz stop");
    assert!(
        output.status.success(),
        "member stop failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    wait_for_status(&ws.ws_socket, &ws.root, |report| {
        counts(report) == (Value::Null, json!(1), Value::Null)
    });
}

#[test]
fn mcp_workspace_status_reports_each_members_version_and_start() {
    let ws = StartedWorkspace::launch();

    let response = call_tool(&ws.ws_socket, &ws.root, "zaz_status", json!({}));

    assert_not_error(&response);
    let report: StatusReport = parse_structured(&response);

    let members: Vec<&str> = report.members.iter().map(|m| m.member.as_str()).collect();
    assert_eq!(members, ["a", "b"]);
    for member in &report.members {
        assert!(
            member.daemon_started_at.is_some() && member.daemon_started_age_ms.is_some(),
            "member {} reports its start: {member:?}",
            member.member
        );
        assert_eq!(
            member.daemon_version.as_deref(),
            Some(env!("CARGO_PKG_VERSION"))
        );
    }

    assert!(report.daemon_started_at.is_none());
    assert!(report.daemon_started_age_ms.is_none());
    assert!(
        report.now.is_some(),
        "the client stamps now after the merge"
    );
}

#[test]
fn mcp_workspace_restart_group_routes_qualified_name() {
    let ws = StartedWorkspace::launch();

    let response = call_tool(
        &ws.ws_socket,
        &ws.root,
        "zaz_restart_group",
        json!({"name": "a/g"}),
    );

    assert_not_error(&response);
    let report: MutationReport = parse_structured(&response);
    assert!(
        report.message.contains("a/g"),
        "qualified restart_group should re-qualify the group name, got: {}",
        report.message
    );
}

#[test]
fn mcp_workspace_restart_process_routes_qualified_name() {
    let ws = StartedWorkspace::launch();

    let response = call_tool(
        &ws.ws_socket,
        &ws.root,
        "zaz_restart_process",
        json!({"group": "a/g", "process": "d"}),
    );

    assert_not_error(&response);
    let report: MutationReport = parse_structured(&response);
    assert_eq!(report.message, "restarted 'd' in group 'a/g'");
}

#[test]
fn mcp_workspace_unknown_project_returns_error() {
    let ws = StartedWorkspace::launch();

    let response = call_tool(
        &ws.ws_socket,
        &ws.root,
        "zaz_restart_group",
        json!({"name": "nope/g"}),
    );

    let serialized = response.to_string();
    let has_jsonrpc_error = response.get("error").is_some();
    let has_tool_error = response
        .pointer("/result/isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    assert!(
        has_jsonrpc_error || has_tool_error,
        "expected an error response for unknown project, got: {serialized}"
    );
    assert!(
        serialized.contains("nope"),
        "error should name the unknown project, got: {serialized}"
    );
}

#[test]
fn mcp_workspace_restart_group_with_project_field() {
    let ws = StartedWorkspace::launch();

    let response = call_tool(
        &ws.ws_socket,
        &ws.root,
        "zaz_restart_group",
        json!({"name": "g", "project": "a"}),
    );

    assert_not_error(&response);
    let report: MutationReport = parse_structured(&response);
    assert!(
        report.message.contains("a/g"),
        "structured project field should route and re-qualify, got: {}",
        report.message
    );
}

#[test]
fn mcp_workspace_restart_process_with_project_field() {
    let ws = StartedWorkspace::launch();

    let response = call_tool(
        &ws.ws_socket,
        &ws.root,
        "zaz_restart_process",
        json!({"group": "g", "process": "d", "project": "a"}),
    );

    assert_not_error(&response);
    let report: MutationReport = parse_structured(&response);
    assert_eq!(report.message, "restarted 'd' in group 'a/g'");
}

#[test]
fn mcp_workspace_logs_scoped_by_project() {
    let ws = StartedWorkspace::launch();

    let response = call_tool(
        &ws.ws_socket,
        &ws.root,
        "zaz_logs",
        json!({"name": "*", "project": "a"}),
    );

    assert_not_error(&response);
    let report: LogsReport = parse_structured(&response);
    assert_eq!(
        report.name, "a/*",
        "scoped log query should echo the qualified name"
    );
}

#[test]
fn mcp_workspace_logs_without_project_errors() {
    let ws = StartedWorkspace::launch();

    let response = call_tool(&ws.ws_socket, &ws.root, "zaz_logs", json!({"name": "*"}));

    let serialized = response.to_string();
    let has_jsonrpc_error = response.get("error").is_some();
    let has_tool_error = response
        .pointer("/result/isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    assert!(
        has_jsonrpc_error || has_tool_error,
        "a workspace log query without a project should error, got: {serialized}"
    );
}

#[test]
fn mcp_workspace_env_scoped_by_project() {
    let ws = StartedWorkspace::launch();

    let response = call_tool(&ws.ws_socket, &ws.root, "zaz_env", json!({"project": "a"}));

    assert_not_error(&response);
    let report: EnvToolReport = parse_structured(&response);
    assert_eq!(report.project.as_deref(), Some("a"));
    assert_eq!(report.groups.len(), 1);
    assert_eq!(report.groups[0].name, "g");
}

#[test]
fn mcp_workspace_env_without_project_errors() {
    let ws = StartedWorkspace::launch();

    let response = call_tool(&ws.ws_socket, &ws.root, "zaz_env", json!({}));

    let serialized = response.to_string();
    let has_jsonrpc_error = response.get("error").is_some();
    let has_tool_error = response
        .pointer("/result/isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    assert!(
        has_jsonrpc_error || has_tool_error,
        "a workspace env query without a project should error, got: {serialized}"
    );
    assert!(serialized.contains("requires a project"), "{serialized}");
}

#[test]
fn records_returns_what_the_daemon_answers_on_its_socket() {
    let temp = TempDir::new().unwrap();
    let config = write_test_config(&temp);
    let socket = unique_socket_path(&temp, "records");
    let _daemon = StartedDaemon::launch(temp.path(), &config, &socket);

    let request = r#"{"type":"get_records","kind":"task","group":"backend","name":"noop"}"#;
    let deadline = Instant::now() + Duration::from_secs(60);
    let from_socket = loop {
        let ApiResponse::Records { report } = send_raw_lines(&socket, &[request]).remove(0) else {
            panic!("expected records");
        };
        if !report.records.is_empty() && report.waiting == 0 {
            break report;
        }
        assert!(Instant::now() < deadline, "the run was never recorded");
        thread::sleep(Duration::from_millis(20));
    };

    let response = call_tool(
        &socket,
        temp.path(),
        "zaz_records",
        json!({"kind": "task", "group": "backend", "name": "noop"}),
    );
    assert_not_error(&response);
    let tool: RecordsToolReport = parse_structured(&response);

    let expected = RecordsToolReport::from_daemon(&from_socket, EpochMillis::now());
    let comparable = |report: &RecordsToolReport| {
        let mut value = serde_json::to_value(report).unwrap();
        value.as_object_mut().unwrap().remove("now");
        value["recording"]
            .as_object_mut()
            .unwrap()
            .remove("since_age_ms");
        value
    };
    assert_eq!(comparable(&tool), comparable(&expected));
    assert!(
        tool.records[0].usage.is_some(),
        "the tool gave no usage: {response}"
    );
    assert_eq!(tool.figures[0].matched, 1);
}

/// Three runs, so that a lost limit, cursor, or outcomes each shows in the answer.
#[test]
fn records_passes_on_the_outcomes_limit_and_cursor() {
    let temp = TempDir::new().unwrap();
    let config = write_test_config(&temp);
    let socket = unique_socket_path(&temp, "records-page");
    let _daemon = StartedDaemon::launch(temp.path(), &config, &socket);

    let records = r#"{"type":"get_records","kind":"task","group":"backend","name":"noop"}"#;
    let recorded = |count: usize| {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let ApiResponse::Records { report } = send_raw_lines(&socket, &[records]).remove(0)
            else {
                panic!("expected records");
            };
            if report.records.len() >= count && report.waiting == 0 {
                break report.records;
            }
            assert!(Instant::now() < deadline, "run {count} was never recorded");
            thread::sleep(Duration::from_millis(20));
        }
    };
    for count in 1..3 {
        recorded(count);
        let restarted = send_raw_lines(&socket, &[r#"{"type":"restart_group","name":"backend"}"#]);
        assert!(
            matches!(restarted[0], ApiResponse::Ok { .. }),
            "{restarted:?}"
        );
    }
    let ids: Vec<i64> = recorded(3).iter().map(|run| run.id).collect();

    let response = call_tool(
        &socket,
        temp.path(),
        "zaz_records",
        json!({
            "kind": "task", "group": "backend", "name": "noop",
            "outcomes": "all", "limit": 1, "before": ids[0],
        }),
    );
    assert_not_error(&response);
    let tool: RecordsToolReport = parse_structured(&response);

    let page: Vec<i64> = tool.records.iter().map(|run| run.id).collect();
    assert_eq!(page, [ids[1]]);
    assert_eq!(tool.next_before, Some(ids[1]));
    assert_eq!(tool.figures[0].outcomes, RecordsOutcomes::All);
}
