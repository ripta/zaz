//! End-to-end coverage for SQLite log persistence.
//!
//! Each test boots a real daemon with `backend = "sqlite"`, drives output
//! through normal process commands, stops the daemon, swaps the config to a
//! non-emitting variant (so the post-restart daemon does not re-emit), and
//! asserts the pre-restart lines come back through both the daemon API
//! (`ApiRequest::GetLogs` over a raw Unix socket) and the MCP `zaz_logs`
//! tool.
//!
//! `XDG_STATE_HOME` is overridden per test so the SQLite DB lands under a
//! per-test tempdir instead of the user's real state directory.

mod support;

use serde_json::{json, Value};
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use support::{await_log_lines, get_logs, zaz_bin, StartedDaemon};
use tempfile::TempDir;
use zaz_mcp::LogsReport;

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

/// Per-test XDG override dirs. `state` holds the SQLite DB, `config` holds
/// the user config that turns SQLite on.
#[derive(Clone)]
struct XdgDirs {
    state: PathBuf,
    config: PathBuf,
}

impl XdgDirs {
    fn as_envs(&self) -> [(&str, &Path); 2] {
        [
            ("XDG_STATE_HOME", self.state.as_path()),
            ("XDG_CONFIG_HOME", self.config.as_path()),
        ]
    }
}

fn xdg_dirs(temp: &TempDir) -> XdgDirs {
    let state = temp.path().join("state");
    let config = temp.path().join("config");
    std::fs::create_dir_all(&state).expect("create xdg state dir");
    std::fs::create_dir_all(config.join("zaz")).expect("create xdg config/zaz dir");
    XdgDirs { state, config }
}

/// Writes the SQLite-enabled user config to `<xdg.config>/zaz/config.toml`.
fn write_user_config(xdg: &XdgDirs) {
    let path = xdg.config.join("zaz").join("config.toml");
    std::fs::write(
        path,
        r#"
[log_storage]
backend = "sqlite"

[log_storage.sqlite]
max_size = "64MB"
max_lines_per_process = 100000
"#,
    )
    .expect("write user config");
}

fn unique_socket_path(temp: &TempDir, label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    temp.path().join(format!("{label}-{nanos}.sock"))
}

fn write_config(path: &Path, body: &str) {
    std::fs::write(path, body).expect("write config");
}

/// Emits `n` numbered lines under `marker`, then sleeps so the process stays
/// up. PTY mode is fine: the engine's line reader trims trailing CR/LF
/// before logging, so content assertions compare against exact strings.
fn emitter_config(marker: &str, n: usize) -> String {
    let mut echos = String::new();
    for i in 1..=n {
        echos.push_str(&format!("echo {marker}-{i:02}; "));
    }
    format!(
        r#"
[[group]]
name = "g"
patterns = []

[[group.daemon]]
name = "emitter"
command = "sh -c '{echos}sleep 600'"
"#
    )
}

/// Variant of `emitter_config` that tags some lines with the substring
/// `needle` so the search assertion has something to match.
fn emitter_with_needle_config(marker: &str, n: usize, needle_indices: &[usize]) -> String {
    let mut echos = String::new();
    for i in 1..=n {
        if needle_indices.contains(&i) {
            echos.push_str(&format!("echo {marker}-{i:02} needle; "));
        } else {
            echos.push_str(&format!("echo {marker}-{i:02}; "));
        }
    }
    format!(
        r#"
[[group]]
name = "g"
patterns = []

[[group.daemon]]
name = "emitter"
command = "sh -c '{echos}sleep 600'"
"#
    )
}

fn two_emitters_config() -> String {
    let body = |name: &str, marker: &str| {
        format!(
            r#"
[[group.daemon]]
name = "{name}"
command = "sh -c 'echo {marker}-LINE-1; echo {marker}-LINE-2; echo {marker}-LINE-3; sleep 600'"
"#
        )
    };
    format!(
        r#"
[[group]]
name = "g"
patterns = []
{a}{b}"#,
        a = body("emitter-a", "A"),
        b = body("emitter-b", "B"),
    )
}

/// Config used after restart so the new daemon does not re-emit anything.
fn quiet_config() -> &'static str {
    r#"
[[group]]
name = "g"
patterns = []

[[group.daemon]]
name = "quiet"
command = "sleep 600"
"#
}

fn launch_daemon(current_dir: &Path, xdg: &XdgDirs, config: &Path, socket: &Path) -> StartedDaemon {
    StartedDaemon::launch_with_envs(current_dir, config, socket, &xdg.as_envs())
}

/// Stop the daemon, swap the config file in place, and relaunch against the
/// same socket and config path so the SQLite hash resolves to the same DB.
fn restart_daemon(guard: StartedDaemon, xdg: &XdgDirs, new_config_body: &str) -> StartedDaemon {
    let current_dir = guard.current_dir().to_path_buf();
    let config = guard.config_path().to_path_buf();
    let socket = guard.socket_path().to_path_buf();
    let mut guard = guard;
    guard.stop();
    drop(guard);
    write_config(&config, new_config_body);
    launch_daemon(&current_dir, xdg, &config, &socket)
}

fn spawn_mcp(socket: &Path, cwd: &Path, xdg: &XdgDirs) -> Child {
    Command::new(zaz_bin())
        .args([
            OsStr::new("--socket"),
            socket.as_os_str(),
            OsStr::new("mcp"),
        ])
        .current_dir(cwd)
        .env("XDG_STATE_HOME", &xdg.state)
        .env("XDG_CONFIG_HOME", &xdg.config)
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

fn call_tool(socket: &Path, cwd: &Path, xdg: &XdgDirs, tool: &str, arguments: Value) -> Value {
    let mut child = spawn_mcp(socket, cwd, xdg);
    let request = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {"name": tool, "arguments": arguments},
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
    await_child_exit(&mut child, &format!("zaz mcp ({tool})"));
    response
}

fn parse_logs_report(response: &Value) -> LogsReport {
    let structured = response
        .pointer("/result/structuredContent")
        .unwrap_or_else(|| panic!("response missing result.structuredContent: {response}"));
    assert!(
        response.get("error").is_none(),
        "expected success result, got JSON-RPC error: {response}"
    );
    let is_error = response
        .pointer("/result/isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    assert!(!is_error, "tool result reported isError=true: {response}");
    serde_json::from_value(structured.clone())
        .unwrap_or_else(|e| panic!("structuredContent did not parse ({e}): {structured}"))
}

fn mcp_logs(
    socket: &Path,
    cwd: &Path,
    xdg: &XdgDirs,
    name: &str,
    offset: Option<usize>,
    limit: Option<usize>,
    search: Option<&str>,
) -> LogsReport {
    let mut args = json!({"name": name});
    if let Some(offset) = offset {
        args["offset"] = json!(offset);
    }
    if let Some(limit) = limit {
        args["limit"] = json!(limit);
    }
    if let Some(search) = search {
        args["search"] = json!(search);
    }
    let response = call_tool(socket, cwd, xdg, "zaz_logs", args);
    parse_logs_report(&response)
}

#[test]
fn persisted_logs_survive_daemon_restart() {
    let temp = TempDir::new().unwrap();
    let xdg = xdg_dirs(&temp);
    write_user_config(&xdg);
    let config_path = temp.path().join("zaz.toml");
    let socket = unique_socket_path(&temp, "persist-restart");

    write_config(&config_path, &emitter_config("PRE-LINE", 5));
    let guard = launch_daemon(temp.path(), &xdg, &config_path, &socket);
    await_log_lines(
        &socket,
        None,
        "emitter",
        "PRE-LINE",
        5,
        Duration::from_secs(10),
    );

    let guard = restart_daemon(guard, &xdg, quiet_config());

    let api = get_logs(&socket, None, "emitter", None, Some(10), Some("PRE-LINE"));
    assert_eq!(api.total_count, Some(5), "daemon API total_count");
    assert_eq!(api.lines.len(), 5, "daemon API page size");
    assert_eq!(api.has_more, Some(false));
    let api_contents: Vec<&str> = api.lines.iter().map(|l| l.content.as_str()).collect();
    assert_eq!(
        api_contents,
        vec![
            "PRE-LINE-01",
            "PRE-LINE-02",
            "PRE-LINE-03",
            "PRE-LINE-04",
            "PRE-LINE-05",
        ],
        "daemon API contents (oldest first)"
    );

    let mcp = mcp_logs(
        &socket,
        temp.path(),
        &xdg,
        "emitter",
        None,
        Some(10),
        Some("PRE-LINE"),
    );
    assert_eq!(mcp.total_count, Some(5), "mcp total_count");
    assert_eq!(mcp.entries.len(), 5, "mcp page size");
    let mcp_contents: Vec<&str> = mcp.entries.iter().map(|e| e.content.as_str()).collect();
    assert_eq!(mcp_contents, api_contents, "mcp contents match daemon API");

    drop(guard);
}

#[test]
fn paginated_and_search_queries_against_persisted_logs() {
    let temp = TempDir::new().unwrap();
    let xdg = xdg_dirs(&temp);
    write_user_config(&xdg);
    let config_path = temp.path().join("zaz.toml");
    let socket = unique_socket_path(&temp, "persist-page");

    let needle_indices = vec![3usize, 7, 11, 15, 19];
    write_config(
        &config_path,
        &emitter_with_needle_config("LINE", 25, &needle_indices),
    );

    let guard = launch_daemon(temp.path(), &xdg, &config_path, &socket);
    await_log_lines(
        &socket,
        None,
        "emitter",
        "LINE-",
        25,
        Duration::from_secs(15),
    );

    let guard = restart_daemon(guard, &xdg, quiet_config());

    // First page. `search = "LINE-"` scopes assertions to the 25 emitter
    // stdout lines, skipping internal daemon-source entries the engine
    // logs under the same process name.
    let api_p0 = get_logs(&socket, None, "emitter", None, Some(10), Some("LINE-"));
    assert_eq!(api_p0.total_count, Some(25));
    assert_eq!(api_p0.has_more, Some(true));
    assert_eq!(api_p0.lines.len(), 10);
    let api_p0_contents: Vec<&str> = api_p0.lines.iter().map(|l| l.content.as_str()).collect();
    let expected_p0: Vec<String> = (1..=10)
        .map(|i| format_line("LINE", i, &needle_indices))
        .collect();
    let expected_p0_refs: Vec<&str> = expected_p0.iter().map(String::as_str).collect();
    assert_eq!(
        api_p0_contents, expected_p0_refs,
        "daemon API page 0 contents"
    );

    let mcp_p0 = mcp_logs(
        &socket,
        temp.path(),
        &xdg,
        "emitter",
        None,
        Some(10),
        Some("LINE-"),
    );
    assert_eq!(mcp_p0.total_count, Some(25));
    assert_eq!(mcp_p0.has_more, Some(true));
    let mcp_p0_contents: Vec<&str> = mcp_p0.entries.iter().map(|e| e.content.as_str()).collect();
    assert_eq!(mcp_p0_contents, expected_p0_refs, "mcp page 0 contents");

    // Second page.
    let api_p1 = get_logs(&socket, None, "emitter", Some(10), Some(10), Some("LINE-"));
    assert_eq!(api_p1.total_count, Some(25));
    assert_eq!(api_p1.has_more, Some(true));
    let api_p1_contents: Vec<&str> = api_p1.lines.iter().map(|l| l.content.as_str()).collect();
    let expected_p1: Vec<String> = (11..=20)
        .map(|i| format_line("LINE", i, &needle_indices))
        .collect();
    let expected_p1_refs: Vec<&str> = expected_p1.iter().map(String::as_str).collect();
    assert_eq!(
        api_p1_contents, expected_p1_refs,
        "daemon API page 1 contents"
    );

    let mcp_p1 = mcp_logs(
        &socket,
        temp.path(),
        &xdg,
        "emitter",
        Some(10),
        Some(10),
        Some("LINE-"),
    );
    let mcp_p1_contents: Vec<&str> = mcp_p1.entries.iter().map(|e| e.content.as_str()).collect();
    assert_eq!(mcp_p1_contents, expected_p1_refs, "mcp page 1 contents");

    // Third (partial) page.
    let api_p2 = get_logs(&socket, None, "emitter", Some(20), Some(10), Some("LINE-"));
    assert_eq!(api_p2.total_count, Some(25));
    assert_eq!(api_p2.has_more, Some(false));
    assert_eq!(api_p2.lines.len(), 5);

    let mcp_p2 = mcp_logs(
        &socket,
        temp.path(),
        &xdg,
        "emitter",
        Some(20),
        Some(10),
        Some("LINE-"),
    );
    assert_eq!(mcp_p2.total_count, Some(25));
    assert_eq!(mcp_p2.has_more, Some(false));
    assert_eq!(mcp_p2.entries.len(), 5);

    // Search.
    let api_search = get_logs(&socket, None, "emitter", None, Some(50), Some("needle"));
    assert_eq!(api_search.total_count, Some(needle_indices.len()));
    assert_eq!(api_search.lines.len(), needle_indices.len());
    for line in &api_search.lines {
        assert!(
            line.content.contains("needle"),
            "daemon API search hit lacked needle: {}",
            line.content
        );
    }

    let mcp_search = mcp_logs(
        &socket,
        temp.path(),
        &xdg,
        "emitter",
        None,
        Some(50),
        Some("needle"),
    );
    assert_eq!(mcp_search.total_count, Some(needle_indices.len()));
    assert_eq!(mcp_search.entries.len(), needle_indices.len());
    for entry in &mcp_search.entries {
        assert!(
            entry.content.contains("needle"),
            "mcp search hit lacked needle: {}",
            entry.content
        );
    }

    drop(guard);
}

fn format_line(marker: &str, i: usize, needle_indices: &[usize]) -> String {
    if needle_indices.contains(&i) {
        format!("{marker}-{i:02} needle")
    } else {
        format!("{marker}-{i:02}")
    }
}

#[test]
fn process_filter_against_persisted_logs() {
    let temp = TempDir::new().unwrap();
    let xdg = xdg_dirs(&temp);
    write_user_config(&xdg);
    let config_path = temp.path().join("zaz.toml");
    let socket = unique_socket_path(&temp, "persist-filter");

    write_config(&config_path, &two_emitters_config());
    let guard = launch_daemon(temp.path(), &xdg, &config_path, &socket);
    await_log_lines(
        &socket,
        None,
        "emitter-a",
        "A-LINE-",
        3,
        Duration::from_secs(10),
    );
    await_log_lines(
        &socket,
        None,
        "emitter-b",
        "B-LINE-",
        3,
        Duration::from_secs(10),
    );

    let guard = restart_daemon(guard, &xdg, quiet_config());

    let api_a = get_logs(&socket, None, "emitter-a", None, Some(20), Some("A-LINE-"));
    assert_eq!(api_a.total_count, Some(3));
    let a_contents: Vec<&str> = api_a.lines.iter().map(|l| l.content.as_str()).collect();
    assert_eq!(a_contents, vec!["A-LINE-1", "A-LINE-2", "A-LINE-3"]);
    for line in &api_a.lines {
        assert_eq!(line.process, "emitter-a");
    }

    let api_b = get_logs(&socket, None, "emitter-b", None, Some(20), Some("B-LINE-"));
    assert_eq!(api_b.total_count, Some(3));
    let b_contents: Vec<&str> = api_b.lines.iter().map(|l| l.content.as_str()).collect();
    assert_eq!(b_contents, vec!["B-LINE-1", "B-LINE-2", "B-LINE-3"]);
    for line in &api_b.lines {
        assert_eq!(line.process, "emitter-b");
    }

    // "LINE-" matches both A-LINE-* and B-LINE-* but no daemon-source
    // text, so the cross-process query returns exactly six entries.
    let api_all = get_logs(&socket, None, "*", None, Some(20), Some("LINE-"));
    assert_eq!(api_all.total_count, Some(6));
    let processes: std::collections::HashSet<&str> =
        api_all.lines.iter().map(|l| l.process.as_str()).collect();
    assert!(processes.contains("emitter-a"));
    assert!(processes.contains("emitter-b"));

    let mcp_a = mcp_logs(
        &socket,
        temp.path(),
        &xdg,
        "emitter-a",
        None,
        Some(20),
        Some("A-LINE-"),
    );
    assert_eq!(mcp_a.total_count, Some(3));
    let mcp_a_contents: Vec<&str> = mcp_a.entries.iter().map(|e| e.content.as_str()).collect();
    assert_eq!(mcp_a_contents, vec!["A-LINE-1", "A-LINE-2", "A-LINE-3"]);

    let mcp_b = mcp_logs(
        &socket,
        temp.path(),
        &xdg,
        "emitter-b",
        None,
        Some(20),
        Some("B-LINE-"),
    );
    assert_eq!(mcp_b.total_count, Some(3));
    let mcp_b_contents: Vec<&str> = mcp_b.entries.iter().map(|e| e.content.as_str()).collect();
    assert_eq!(mcp_b_contents, vec!["B-LINE-1", "B-LINE-2", "B-LINE-3"]);

    let mcp_all = mcp_logs(
        &socket,
        temp.path(),
        &xdg,
        "*",
        None,
        Some(20),
        Some("LINE-"),
    );
    assert_eq!(mcp_all.total_count, Some(6));

    drop(guard);
}

const NO_LOG_STATE_DIR: &str = "no state directory for the sqlite log backend";
const NO_RUN_STATE_DIR: &str = "no state directory for the run record";

/// A foreground daemon with `backend = "sqlite"`, run until it serves and then stopped.
struct StateRun {
    temp: TempDir,
    log: String,
}

impl StateRun {
    /// Run the daemon with only `envs` to find a state directory with. `{home}` in a value stands
    /// for an absolute directory outside the project. The daemon's working directory is the
    /// project, which is where a relative state path would land.
    fn new(envs: &[(&str, &str)]) -> Self {
        let temp = TempDir::new().expect("tempdir");
        let xdg = xdg_dirs(&temp);
        write_user_config(&xdg);

        let project = temp.path().join("project");
        let home = temp.path().join("home");
        std::fs::create_dir_all(&project).expect("create project dir");
        std::fs::create_dir_all(&home).expect("create home dir");

        let config = project.join("zaz.toml");
        let socket = project.join("z.sock");
        let log_path = temp.path().join("daemon.log");
        write_config(
            &config,
            "[[group]]\nname = \"g\"\npatterns = []\ntasks = [{ name = \"noop\", command = \"true\" }]\n",
        );

        let log_file = std::fs::File::create(&log_path).expect("create daemon log");
        let mut command = Command::new(zaz_bin());
        command
            .arg("--config")
            .arg(&config)
            .arg("--socket")
            .arg(&socket)
            .args(["daemon", "--quiet"])
            .current_dir(&project)
            .env_remove("HOME")
            .env_remove("XDG_STATE_HOME")
            .env("XDG_CONFIG_HOME", &xdg.config)
            .stdin(Stdio::null())
            .stdout(log_file.try_clone().expect("clone daemon log"))
            .stderr(log_file);
        for (key, value) in envs {
            command.env(key, value.replace("{home}", &home.display().to_string()));
        }
        let mut daemon = command.spawn().expect("spawn zaz daemon");

        let client = |subcommand: &str| {
            support::run_zaz(
                &project,
                &[
                    "--socket",
                    socket.to_str().expect("utf-8 socket"),
                    subcommand,
                ],
            )
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while !String::from_utf8_lossy(&client("status").stdout).contains("Daemon Status: Running")
        {
            if Instant::now() >= deadline {
                daemon.kill().ok();
                let log = std::fs::read_to_string(&log_path).unwrap_or_default();
                panic!("the daemon never served:\n{log}");
            }
            thread::sleep(Duration::from_millis(50));
        }

        client("stop");
        await_child_exit(&mut daemon, "zaz daemon");

        let log = std::fs::read_to_string(&log_path).expect("read daemon log");
        Self { temp, log }
    }

    /// Every SQLite database and run record directory the daemon left, relative to the temp root
    /// and sorted. A clean shutdown removes the run record itself, so its directory is what shows
    /// that one was written.
    fn state_paths(&self) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut pending = vec![self.temp.path().to_path_buf()];

        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).expect("read dir") {
                let path = entry.expect("dir entry").path();
                let relative = || path.strip_prefix(self.temp.path()).unwrap().to_path_buf();

                if path.is_dir() {
                    if path.file_name() == Some(OsStr::new("runs")) {
                        found.push(relative());
                    }
                    pending.push(path);
                } else if path.extension() == Some(OsStr::new("sqlite3")) {
                    found.push(relative());
                }
            }
        }

        found.sort();
        found
    }

    fn warnings(&self, needle: &str) -> usize {
        self.log
            .lines()
            .filter(|line| line.contains(needle))
            .count()
    }
}

/// With no absolute state directory to be had, the daemon still serves, keeps its logs in memory,
/// and writes no database and no run record. A relative path would resolve against the working
/// directory, which can sit inside a watched tree. Each case is one way to have no state
/// directory. The scan covers only the test's own directories, so the backend line in the log is
/// what shows that no database was opened anywhere else. This cannot show that the hot buffer
/// still serves reads; the memory backend's own tests do.
#[test]
fn no_state_directory_keeps_state_files_out_of_the_working_directory() {
    let cases: [&[(&str, &str)]; 5] = [
        &[],
        &[("XDG_STATE_HOME", "relstate")],
        &[("XDG_STATE_HOME", "")],
        &[("HOME", "relhome")],
        &[("HOME", "")],
    ];

    for envs in cases {
        let run = StateRun::new(envs);

        assert_eq!(
            run.state_paths(),
            Vec::<PathBuf>::new(),
            "{envs:?} left state files:\n{}",
            run.log
        );
        assert_eq!(run.warnings(NO_LOG_STATE_DIR), 1, "{envs:?}:\n{}", run.log);
        assert_eq!(run.warnings(NO_RUN_STATE_DIR), 1, "{envs:?}:\n{}", run.log);
        assert_eq!(
            run.warnings("backend=\"memory\""),
            1,
            "{envs:?}:\n{}",
            run.log
        );
        assert_eq!(
            run.warnings("backend=\"sqlite\""),
            0,
            "{envs:?}:\n{}",
            run.log
        );
    }
}

/// A relative `XDG_STATE_HOME` is not a state directory, so the daemon passes over it for `HOME`.
/// The database and the run record land under `$HOME/.local/state`, and nothing lands under the
/// relative path.
#[test]
fn a_relative_xdg_state_home_is_passed_over_for_home() {
    let run = StateRun::new(&[("XDG_STATE_HOME", "relstate"), ("HOME", "{home}")]);

    let paths = run.state_paths();
    assert_eq!(paths.len(), 2, "{paths:?}\n{}", run.log);
    assert!(
        paths[0].starts_with("home/.local/state/zaz/logs"),
        "{paths:?}"
    );
    assert_eq!(paths[1], Path::new("home/.local/state/zaz/runs"));
    assert_eq!(run.warnings(NO_LOG_STATE_DIR), 0, "{}", run.log);
    assert_eq!(run.warnings(NO_RUN_STATE_DIR), 0, "{}", run.log);
}
