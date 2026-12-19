mod support;

use serde_json::to_writer;
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use support::{
    run_zaz, stderr_string, stdout_string, wait_for_socket_gone, zaz_bin, StartedDaemon,
};
use tempfile::TempDir;
use zaz_daemon::{ApiRequest, ApiResponse, DaemonState, DaemonStatus, EpochMillis};

fn write_task_config(temp: &TempDir, command: &str) -> std::path::PathBuf {
    let config_path = temp.path().join("zaz.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"
[[group]]
name = "tasks"
patterns = ["**/*.rs"]

[[group.task]]
name = "run"
command = "{command}"
"#
        ),
    )
    .unwrap();
    config_path
}

#[test]
fn daemon_help_describes_foreground_mode() {
    let temp = TempDir::new().unwrap();
    let output = run_zaz(temp.path(), &["daemon", "--help"]);
    let stdout = stdout_string(&output);

    assert!(output.status.success());
    assert!(stdout.contains("Run the daemon in the foreground"));
    assert!(stdout.contains("--quiet"));
    assert!(!stdout.contains("--detach"));
}

#[test]
fn daemon_rejects_detach_flag() {
    let temp = TempDir::new().unwrap();
    let output = run_zaz(temp.path(), &["daemon", "--detach"]);
    let stderr = stderr_string(&output);

    assert!(!output.status.success());
    assert!(stderr.contains("unexpected argument '--detach'"));
}

#[test]
fn task_returns_zero_when_all_tasks_succeed() {
    let temp = TempDir::new().unwrap();
    let config_path = write_task_config(&temp, "true");

    let output = run_zaz(
        temp.path(),
        &["--config", config_path.to_str().unwrap(), "task"],
    );

    assert_eq!(output.status.code(), Some(0));
}

// Each case runs a `pwd` task so the assertion covers the default working directory and not only
// the watcher setup.
#[test]
fn task_resolves_relative_config_paths_against_the_current_directory() {
    let temp = TempDir::new().unwrap();
    let nested = temp.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    let config_path = nested.join("zaz.toml");
    std::fs::write(
        &config_path,
        r#"
[[group]]
name = "tasks"

[[group.task]]
name = "where"
command = "pwd"
"#,
    )
    .unwrap();

    let cases = [
        ("bare filename", nested.as_path(), "zaz.toml"),
        ("dot-relative", nested.as_path(), "./zaz.toml"),
        ("other directory", temp.path(), "nested/zaz.toml"),
    ];

    for (name, current_dir, config) in cases {
        let output = run_zaz(current_dir, &["--config", config, "task"]);
        let stdout = stdout_string(&output);
        let stderr = stderr_string(&output);

        assert_eq!(output.status.code(), Some(0), "{name}: stderr: {stderr}");
        assert!(
            stdout.contains("/nested"),
            "{name}: task did not run in the config directory: {stdout}"
        );
    }
}

#[test]
fn task_returns_nonzero_when_any_task_fails() {
    let temp = TempDir::new().unwrap();
    let config_path = write_task_config(&temp, "false");

    let output = run_zaz(
        temp.path(),
        &["--config", config_path.to_str().unwrap(), "task"],
    );
    let stderr = stderr_string(&output);

    assert_eq!(output.status.code(), Some(1));
    assert!(stderr.contains("one or more tasks failed"));
}

fn start_daemon(current_dir: &Path, config_path: &Path, socket_path: &Path) -> Child {
    Command::new(zaz_bin())
        .args([
            "--config",
            config_path.to_str().expect("config path should be utf-8"),
            "--socket",
            socket_path.to_str().expect("socket path should be utf-8"),
            "daemon",
            "--quiet",
        ])
        .current_dir(current_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to start zaz daemon")
}

fn wait_for_daemon(current_dir: &Path, socket_path: &Path) {
    let socket = socket_path.to_str().expect("socket path should be utf-8");
    let deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < deadline {
        let output = run_zaz(current_dir, &["--socket", socket, "status"]);
        if output.status.code() == Some(0)
            && stdout_string(&output).contains("Daemon Status: Running")
        {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }

    panic!("daemon did not become ready in time");
}

/// A response that is neither `Ok`, `Error`, nor `Status`, so each verb treats it as unexpected.
fn unexpected_response() -> ApiResponse {
    ApiResponse::Identity {
        config_path: "/tmp/zaz.toml".to_string(),
    }
}

fn start_fake_server(
    socket_path: &Path,
    expected_request: ApiRequest,
    response: ApiResponse,
) -> thread::JoinHandle<()> {
    let _ = std::fs::remove_file(socket_path);
    let listener = UnixListener::bind(socket_path).expect("failed to bind fake socket");
    let socket_path = socket_path.to_path_buf();

    thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("failed to accept connection");
        let mut reader = BufReader::new(
            stream
                .try_clone()
                .expect("failed to clone stream for reading"),
        );
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .expect("failed to read request line");

        let request: ApiRequest = serde_json::from_str(&line).expect("request should deserialize");
        assert_request_matches(&request, &expected_request);

        to_writer(&mut stream, &response).expect("failed to serialize response");
        stream
            .write_all(b"\n")
            .expect("failed to write response newline");

        drop(stream);
        std::fs::remove_file(&socket_path).expect("failed to remove fake socket");
    })
}

fn assert_request_matches(actual: &ApiRequest, expected: &ApiRequest) {
    match (actual, expected) {
        (ApiRequest::Shutdown, ApiRequest::Shutdown)
        | (ApiRequest::Status, ApiRequest::Status)
        | (ApiRequest::RestartAll, ApiRequest::RestartAll)
        | (ApiRequest::ReloadConfig, ApiRequest::ReloadConfig) => {}
        (
            ApiRequest::RestartGroup { name: actual, .. },
            ApiRequest::RestartGroup { name: expected, .. },
        ) => {
            assert_eq!(actual, expected, "restart group name should match");
        }
        _ => panic!("unexpected request: got {actual:?}, expected {expected:?}"),
    }
}

#[test]
fn restart_returns_nonzero_on_api_error() {
    let temp = TempDir::new().unwrap();
    let config_path = temp.path().join("zaz.toml");
    let socket_path = temp.path().join("daemon.sock");

    std::fs::write(
        &config_path,
        r#"
[[group]]
name = "backend"
patterns = ["**/*.rs"]

[[group.task]]
name = "noop"
command = "true"
"#,
    )
    .unwrap();

    let mut daemon = start_daemon(temp.path(), &config_path, &socket_path);
    wait_for_daemon(temp.path(), &socket_path);

    let socket = socket_path.to_str().unwrap();
    let output = run_zaz(
        temp.path(),
        &["--socket", socket, "restart", "missing-group"],
    );
    let stderr = stderr_string(&output);

    let stop_output = run_zaz(temp.path(), &["--socket", socket, "stop"]);
    let _ = daemon.wait_timeout(Duration::from_secs(5));
    if daemon.try_wait().unwrap().is_none() {
        let _ = daemon.kill();
        let _ = daemon.wait();
    }

    assert!(!output.status.success());
    assert!(
        stderr.contains("failed to restart group 'missing-group': group not found: missing-group")
    );
    assert!(stop_output.status.success());
}

#[test]
fn stop_returns_zero_on_shutdown_acknowledgement() {
    let temp = TempDir::new().unwrap();
    let socket_path = temp.path().join("daemon.sock");
    let server = start_fake_server(
        &socket_path,
        ApiRequest::Shutdown,
        ApiResponse::ok_with_message("shutting down"),
    );

    let socket = socket_path.to_str().unwrap();
    let output = run_zaz(temp.path(), &["--socket", socket, "stop"]);
    let stdout = stdout_string(&output);

    server.join().expect("fake server thread should finish");

    assert!(output.status.success());
    assert!(stdout.contains("shutting down"));
}

#[test]
fn stop_returns_zero_when_daemon_is_not_running() {
    let temp = TempDir::new().unwrap();
    let socket_path = temp.path().join("missing.sock");
    let socket = socket_path.to_str().unwrap();

    let output = run_zaz(temp.path(), &["--socket", socket, "stop"]);
    let stdout = stdout_string(&output);

    assert_eq!(output.status.code(), Some(0));
    assert!(stdout.contains("no daemon running at"));
    assert!(stdout.contains(socket));
    assert!(!stdout.contains("hint:"));
}

#[test]
fn stop_returns_nonzero_on_unexpected_response() {
    let temp = TempDir::new().unwrap();
    let socket_path = temp.path().join("daemon.sock");
    let server = start_fake_server(&socket_path, ApiRequest::Shutdown, unexpected_response());

    let socket = socket_path.to_str().unwrap();
    let output = run_zaz(temp.path(), &["--socket", socket, "stop"]);
    let stderr = stderr_string(&output);

    server.join().expect("fake server thread should finish");

    assert_eq!(output.status.code(), Some(1));
    assert!(stderr.contains("stop returned unexpected response"));
}

#[test]
fn status_returns_exit_code_3_when_daemon_is_not_running() {
    let temp = TempDir::new().unwrap();
    let socket_path = temp.path().join("missing.sock");
    let socket = socket_path.to_str().unwrap();

    let output = run_zaz(temp.path(), &["--socket", socket, "status"]);
    let stdout = stdout_string(&output);

    assert_eq!(output.status.code(), Some(3));
    assert!(stdout.contains("no daemon running at"));
    assert!(stdout.contains(socket));
    assert!(stdout.contains("hint: start one with `zaz start`"));
}

#[test]
fn status_timestamps_prints_local_time_with_a_numeric_offset() {
    let temp = TempDir::new().unwrap();
    let socket_path = temp.path().join("daemon.sock");

    // A time an hour ahead clamps to a zero age however slow the run is, so the line is stable.
    let future = EpochMillis::from_millis(EpochMillis::now().as_millis() + 3_600_000);
    let state = DaemonState {
        status: DaemonStatus::Running,
        daemon_started_at: Some(future),
        ..Default::default()
    };
    let server = start_fake_server(
        &socket_path,
        ApiRequest::Status,
        ApiResponse::Status { state },
    );

    let socket = socket_path.to_str().unwrap();
    let output = run_zaz(temp.path(), &["--socket", socket, "status", "--timestamps"]);
    let stdout = stdout_string(&output);

    server.join().expect("fake server thread should finish");

    assert_eq!(output.status.code(), Some(0));

    let line = stdout
        .lines()
        .find(|line| line.starts_with("Daemon started: "))
        .unwrap_or_else(|| panic!("no daemon start line in:\n{stdout}"));
    let (local, age) = line
        .trim_start_matches("Daemon started: ")
        .split_once("; ")
        .expect("local time and age");
    assert_eq!(age, "0s ago");

    let (_, offset) = local.rsplit_once(' ').expect("an offset after the time");
    let bytes = offset.as_bytes();
    assert_eq!(bytes.len(), 6, "offset {offset:?}");
    assert!(bytes[0] == b'+' || bytes[0] == b'-', "offset {offset:?}");
    assert_eq!(bytes[3], b':', "offset {offset:?}");
    assert!(offset[1..3].chars().all(|c| c.is_ascii_digit()));
    assert!(offset[4..].chars().all(|c| c.is_ascii_digit()));
}

#[test]
fn status_returns_nonzero_on_api_error_response() {
    let temp = TempDir::new().unwrap();
    let socket_path = temp.path().join("daemon.sock");
    let server = start_fake_server(
        &socket_path,
        ApiRequest::Status,
        ApiResponse::Error {
            message: "status unavailable".to_string(),
        },
    );

    let socket = socket_path.to_str().unwrap();
    let output = run_zaz(temp.path(), &["--socket", socket, "status"]);
    let stderr = stderr_string(&output);

    server.join().expect("fake server thread should finish");

    assert_eq!(output.status.code(), Some(1));
    assert!(stderr.contains("status request failed: status unavailable"));
}

#[test]
fn status_returns_nonzero_on_unexpected_response() {
    let temp = TempDir::new().unwrap();
    let socket_path = temp.path().join("daemon.sock");
    let server = start_fake_server(&socket_path, ApiRequest::Status, unexpected_response());

    let socket = socket_path.to_str().unwrap();
    let output = run_zaz(temp.path(), &["--socket", socket, "status"]);
    let stderr = stderr_string(&output);

    server.join().expect("fake server thread should finish");

    assert_eq!(output.status.code(), Some(1));
    assert!(stderr.contains("status request returned unexpected response"));
}

#[test]
fn check_json_returns_nonzero_on_validation_error() {
    let temp = TempDir::new().unwrap();
    let config_path = temp.path().join("zaz.toml");

    std::fs::write(
        &config_path,
        r#"
[[group]]
name = "backend"
patterns = ["**/*.rs"]

[[group.task]]
name = "broken"
command = ""
"#,
    )
    .unwrap();

    let config = config_path.to_str().unwrap();
    let output = run_zaz(temp.path(), &["check", "--json", config]);
    let stdout = stdout_string(&output);
    let stderr = stderr_string(&output);
    let payload: Value = serde_json::from_str(&stdout).expect("stdout should be valid json");

    assert!(!output.status.success());
    assert_eq!(payload["valid"], false);
    assert_eq!(payload["path"], Value::String(config.to_string()));
    assert!(payload["errors"]
        .as_array()
        .is_some_and(|errors| !errors.is_empty()));
    assert!(stderr.contains("configuration validation failed"));
}

#[test]
fn check_json_reports_unknown_keys_with_line_and_column() {
    let temp = TempDir::new().unwrap();
    let config_path = temp.path().join("zaz.toml");

    std::fs::write(
        &config_path,
        r#"[settings]
shel = "bash"

[[group]]
name = "backend"
patterns = ["**/*.rs"]

[[group.task]]
name = "build"
comand = "cargo build"
command = "cargo build"
"#,
    )
    .unwrap();

    let config = config_path.to_str().unwrap();
    let output = run_zaz(temp.path(), &["check", "--json", config]);
    let payload: Value =
        serde_json::from_str(&stdout_string(&output)).expect("stdout should be valid json");

    assert!(!output.status.success());
    assert_eq!(payload["valid"], false);

    let errors = payload["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 2);

    assert_eq!(errors[0]["code"], "unknown_key");
    assert_eq!(errors[0]["line"], 2);
    assert_eq!(errors[0]["column"], 1);
    assert_eq!(errors[0]["hint"], "did you mean 'shell'?");

    assert_eq!(errors[1]["code"], "unknown_key");
    assert_eq!(errors[1]["line"], 10);
    assert_eq!(errors[1]["column"], 1);
    assert_eq!(errors[1]["hint"], "did you mean 'command'?");
}

#[test]
fn restart_returns_nonzero_on_unexpected_response() {
    let temp = TempDir::new().unwrap();
    let socket_path = temp.path().join("daemon.sock");
    let server = start_fake_server(&socket_path, ApiRequest::RestartAll, unexpected_response());

    let socket = socket_path.to_str().unwrap();
    let output = run_zaz(temp.path(), &["--socket", socket, "restart"]);
    let stderr = stderr_string(&output);

    server.join().expect("fake server thread should finish");

    assert_eq!(output.status.code(), Some(1));
    assert!(stderr.contains("restart returned unexpected response"));
}

#[test]
fn reload_returns_nonzero_when_daemon_is_not_running() {
    let temp = TempDir::new().unwrap();
    let socket_path = temp.path().join("missing.sock");
    let socket = socket_path.to_str().unwrap();

    let output = run_zaz(temp.path(), &["--socket", socket, "reload"]);
    let stderr = stderr_string(&output);

    assert_eq!(output.status.code(), Some(1));
    assert!(stderr.contains("no daemon running at"));
    assert!(stderr.contains(socket));
    assert!(stderr.contains("hint: start one with `zaz start`"));
}

#[test]
fn reload_returns_nonzero_on_api_error() {
    let temp = TempDir::new().unwrap();
    let socket_path = temp.path().join("daemon.sock");
    let server = start_fake_server(
        &socket_path,
        ApiRequest::ReloadConfig,
        ApiResponse::Error {
            message: "reload failed".to_string(),
        },
    );

    let socket = socket_path.to_str().unwrap();
    let output = run_zaz(temp.path(), &["--socket", socket, "reload"]);
    let stderr = stderr_string(&output);

    server.join().expect("fake server thread should finish");

    assert_eq!(output.status.code(), Some(1));
    assert!(stderr.contains("reload failed: reload failed"));
}

#[test]
fn reload_returns_nonzero_on_unexpected_response() {
    let temp = TempDir::new().unwrap();
    let socket_path = temp.path().join("daemon.sock");
    let server = start_fake_server(
        &socket_path,
        ApiRequest::ReloadConfig,
        unexpected_response(),
    );

    let socket = socket_path.to_str().unwrap();
    let output = run_zaz(temp.path(), &["--socket", socket, "reload"]);
    let stderr = stderr_string(&output);

    server.join().expect("fake server thread should finish");

    assert_eq!(output.status.code(), Some(1));
    assert!(stderr.contains("reload returned unexpected response"));
}

#[test]
fn task_command_does_not_start_daemons_for_daemon_only_groups() {
    let temp = TempDir::new().unwrap();
    let config_path = temp.path().join("zaz.toml");
    let daemon_marker = temp.path().join("daemon-started");

    std::fs::write(
        &config_path,
        format!(
            r#"
[settings]
shell = "/bin/sh"

[[group]]
name = "daemon-only"
patterns = ["**/*.rs"]

[[group.daemon]]
name = "server"
command = "echo started > {}"

[[group]]
name = "tasks"
patterns = ["**/*.rs"]
depends_on = ["daemon-only"]

[[group.task]]
name = "noop"
command = "true"
"#,
            daemon_marker.display()
        ),
    )
    .unwrap();

    let config = config_path.to_str().unwrap();
    let output = run_zaz(temp.path(), &["--config", config, "task"]);
    let stderr = stderr_string(&output);

    assert!(output.status.success(), "stderr: {stderr}");
    assert!(!daemon_marker.exists());
}

#[test]
fn check_pretty_returns_nonzero_on_parse_error() {
    let temp = TempDir::new().unwrap();
    let config_path = temp.path().join("zaz.toml");

    std::fs::write(
        &config_path,
        r#"
[[group]]
name = "backend"
patterns = ["**/*.rs"
"#,
    )
    .unwrap();

    let config = config_path.to_str().unwrap();
    let output = run_zaz(temp.path(), &["check", config]);
    let stderr = stderr_string(&output);

    assert!(!output.status.success());
    assert!(stderr.contains("error"));
    assert!(stderr.contains("Found 1 error"));
    assert!(stderr.contains("configuration parse failed"));
}

fn write_lifecycle_config(temp: &TempDir, group: &str) -> std::path::PathBuf {
    let config_path = temp.path().join("zaz.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"
[[group]]
name = "{group}"
patterns = ["**/*.rs"]

[[group.task]]
name = "noop"
command = "true"
"#
        ),
    )
    .unwrap();
    config_path
}

#[test]
fn start_then_status_reports_running() {
    let temp = TempDir::new().unwrap();
    let config_path = write_lifecycle_config(&temp, "backend");
    let socket_path = temp.path().join("daemon.sock");

    let _guard = StartedDaemon::launch(temp.path(), &config_path, &socket_path);

    let socket = socket_path.to_str().unwrap();
    let output = run_zaz(temp.path(), &["--socket", socket, "status"]);
    let stdout = stdout_string(&output);

    assert_eq!(output.status.code(), Some(0), "stdout: {stdout}");
    assert!(stdout.contains("Daemon Status: Running"));
    assert!(stdout.contains("backend"));
}

#[test]
fn start_then_stop_brings_status_back_to_not_running() {
    let temp = TempDir::new().unwrap();
    let config_path = write_lifecycle_config(&temp, "backend");
    let socket_path = temp.path().join("daemon.sock");

    let guard = StartedDaemon::launch(temp.path(), &config_path, &socket_path);
    let socket = socket_path.to_str().unwrap().to_string();
    drop(guard);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let output = run_zaz(temp.path(), &["--socket", &socket, "status"]);
        if output.status.code() == Some(3) {
            let stdout = stdout_string(&output);
            assert!(stdout.contains("no daemon running at"));
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "status did not report exit code 3 after stop; last code = {:?}",
                output.status.code()
            );
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn start_then_restart_all_succeeds() {
    let temp = TempDir::new().unwrap();
    let config_path = write_lifecycle_config(&temp, "backend");
    let socket_path = temp.path().join("daemon.sock");

    let _guard = StartedDaemon::launch(temp.path(), &config_path, &socket_path);

    let socket = socket_path.to_str().unwrap();
    let output = run_zaz(temp.path(), &["--socket", socket, "restart"]);
    let stdout = stdout_string(&output);
    let stderr = stderr_string(&output);

    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(stdout.contains("restart initiated for all groups"));
}

#[test]
fn start_then_restart_named_group_succeeds() {
    let temp = TempDir::new().unwrap();
    let config_path = write_lifecycle_config(&temp, "backend");
    let socket_path = temp.path().join("daemon.sock");

    let _guard = StartedDaemon::launch(temp.path(), &config_path, &socket_path);

    let socket = socket_path.to_str().unwrap();
    let output = run_zaz(temp.path(), &["--socket", socket, "restart", "backend"]);
    let stdout = stdout_string(&output);
    let stderr = stderr_string(&output);

    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(stdout.contains("restart initiated for group 'backend'"));
}

#[test]
fn start_is_idempotent_when_daemon_already_running() {
    let temp = TempDir::new().unwrap();
    let config_path = write_lifecycle_config(&temp, "backend");
    let socket_path = temp.path().join("daemon.sock");

    let _guard = StartedDaemon::launch(temp.path(), &config_path, &socket_path);

    let log_path = temp.path().join("zaz.log");
    let output = run_zaz(
        temp.path(),
        &[
            "--config",
            config_path.to_str().unwrap(),
            "--socket",
            socket_path.to_str().unwrap(),
            "--log-file",
            log_path.to_str().unwrap(),
            "start",
        ],
    );
    let stdout = stdout_string(&output);
    let stderr = stderr_string(&output);

    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stdout.contains("daemon already running"),
        "expected idempotent start message, got: {stdout}"
    );
}

#[test]
fn start_then_reload_with_no_changes_reports_zero_diff() {
    let temp = TempDir::new().unwrap();
    let config_path = write_lifecycle_config(&temp, "backend");
    let socket_path = temp.path().join("daemon.sock");

    let _guard = StartedDaemon::launch(temp.path(), &config_path, &socket_path);

    let socket = socket_path.to_str().unwrap();
    let output = run_zaz(temp.path(), &["--socket", socket, "reload"]);
    let stdout = stdout_string(&output);
    let stderr = stderr_string(&output);

    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stdout.contains("config reloaded: 0 added, 0 removed, 0 modified"),
        "expected zero-diff reload summary, got: {stdout}"
    );
}

#[test]
fn start_then_reload_applies_added_group() {
    let temp = TempDir::new().unwrap();
    let config_path = write_lifecycle_config(&temp, "backend");
    let socket_path = temp.path().join("daemon.sock");

    let _guard = StartedDaemon::launch(temp.path(), &config_path, &socket_path);

    std::fs::write(
        &config_path,
        r#"
[[group]]
name = "backend"
patterns = ["**/*.rs"]

[[group.task]]
name = "noop"
command = "true"

[[group]]
name = "frontend"
patterns = ["**/*.rs"]

[[group.task]]
name = "noop"
command = "true"
"#,
    )
    .unwrap();

    let socket = socket_path.to_str().unwrap();
    let output = run_zaz(temp.path(), &["--socket", socket, "reload"]);
    let stdout = stdout_string(&output);
    let stderr = stderr_string(&output);

    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stdout.contains("config reloaded: 1 added, 0 removed, 0 modified"),
        "expected one-group-added reload summary, got: {stdout}"
    );

    let status_output = run_zaz(temp.path(), &["--socket", socket, "status"]);
    let status_stdout = stdout_string(&status_output);
    assert!(
        status_stdout.contains("frontend"),
        "status should reflect the newly reloaded group: {status_stdout}"
    );
}

#[test]
fn start_prints_the_coded_error_and_stops_the_daemon_when_config_is_invalid() {
    let temp = TempDir::new().unwrap();
    let config_path = temp.path().join("zaz.toml");
    std::fs::write(
        &config_path,
        r#"
[[group]]
name = "backend"
patterns = ["**/*.rs"
"#,
    )
    .unwrap();
    let socket_path = temp.path().join("daemon.sock");
    let log_path = temp.path().join("zaz.log");

    let output = run_zaz(
        temp.path(),
        &[
            "--config",
            config_path.to_str().unwrap(),
            "--socket",
            socket_path.to_str().unwrap(),
            "--log-file",
            log_path.to_str().unwrap(),
            "start",
        ],
    );
    let stderr = stderr_string(&output);

    assert!(!output.status.success());
    assert!(
        stderr.contains("daemon failed to load its configuration [parse_error]"),
        "expected the coded load error, got: {stderr}"
    );
    assert!(
        wait_for_socket_gone(&socket_path, Duration::from_secs(5)),
        "a daemon whose first load failed should be shut down"
    );
}

#[test]
fn completions_emits_script_for_each_shell() {
    let temp = TempDir::new().unwrap();
    for shell in ["bash", "zsh", "fish"] {
        let output = run_zaz(temp.path(), &["completions", shell]);
        assert!(
            output.status.success(),
            "completions {shell} failed: stderr={}",
            stderr_string(&output)
        );
        let stdout = stdout_string(&output);
        assert!(
            !stdout.is_empty(),
            "completions {shell} produced empty output"
        );
        assert!(
            stdout.contains("zaz"),
            "completions {shell} did not reference binary name; got: {stdout}"
        );
    }
}

#[test]
fn completions_help_lists_supported_shells() {
    let temp = TempDir::new().unwrap();
    let output = run_zaz(temp.path(), &["completions", "--help"]);
    assert!(output.status.success());
    let stdout = stdout_string(&output);
    for shell in ["bash", "zsh", "fish"] {
        assert!(
            stdout.contains(shell),
            "completions --help did not mention {shell}; got: {stdout}"
        );
    }
}

#[test]
fn man_emits_roff_for_root() {
    let temp = TempDir::new().unwrap();
    let output = run_zaz(temp.path(), &["man"]);
    assert!(
        output.status.success(),
        "zaz man failed: stderr={}",
        stderr_string(&output)
    );
    let stdout = stdout_string(&output);
    assert!(
        stdout.starts_with(".ie"),
        "expected roff prelude; got: {stdout}"
    );
    assert!(
        stdout.contains(".TH ZAZ "),
        "expected .TH ZAZ header; got: {stdout}"
    );
    assert!(
        stdout.contains(".SH NAME"),
        "expected NAME section; got: {stdout}"
    );
}

#[test]
fn man_emits_roff_for_named_subcommand() {
    let temp = TempDir::new().unwrap();
    let output = run_zaz(temp.path(), &["man", "status"]);
    assert!(
        output.status.success(),
        "zaz man status failed: stderr={}",
        stderr_string(&output)
    );
    let stdout = stdout_string(&output);
    assert!(
        stdout.contains(".TH ZAZ-STATUS "),
        "expected .TH ZAZ-STATUS header; got: {stdout}"
    );
}

#[test]
fn man_rejects_unknown_subcommand() {
    let temp = TempDir::new().unwrap();
    let output = run_zaz(temp.path(), &["man", "satus"]);
    assert!(!output.status.success());
    assert!(
        stderr_string(&output).contains("unknown subcommand: satus"),
        "expected unknown-subcommand error; got: {}",
        stderr_string(&output)
    );
}

#[test]
fn man_help_describes_command_argument() {
    let temp = TempDir::new().unwrap();
    let output = run_zaz(temp.path(), &["man", "--help"]);
    assert!(output.status.success());
    let stdout = stdout_string(&output);
    assert!(
        stdout.contains("[COMMAND]"),
        "man --help did not list COMMAND positional; got: {stdout}"
    );
}

trait ChildExt {
    fn wait_timeout(
        &mut self,
        timeout: Duration,
    ) -> std::io::Result<Option<std::process::ExitStatus>>;
}

impl ChildExt for Child {
    fn wait_timeout(
        &mut self,
        timeout: Duration,
    ) -> std::io::Result<Option<std::process::ExitStatus>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(Some(status));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

/// A task whose process dies by a signal has no exit code. It must fail the run and keep its
/// dependents from starting. Catches a missing exit code being read as success.
#[test]
fn task_killed_by_a_signal_fails_the_run_and_skips_dependents() {
    let temp = TempDir::new().unwrap();
    let config_path = temp.path().join("zaz.toml");
    let dependent_marker = temp.path().join("dependent-ran");

    std::fs::write(
        &config_path,
        format!(
            r#"
[settings]
shell = "/bin/sh"

[[group]]
name = "first"
patterns = ["**/*.rs"]

[[group.task]]
name = "doomed"
command = "echo hi; kill -KILL $$"

[[group]]
name = "second"
patterns = ["**/*.rs"]
depends_on = ["first"]

[[group.task]]
name = "after"
command = "touch {}"
"#,
            dependent_marker.display()
        ),
    )
    .unwrap();

    let config = config_path.to_str().unwrap();
    let output = run_zaz(temp.path(), &["--config", config, "task"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = stderr_string(&output);
    let combined = format!("{stdout}{stderr}");

    assert_eq!(output.status.code(), Some(1), "output: {combined}");
    assert!(!dependent_marker.exists(), "the dependent group ran");
}

/// Runs `zaz task` with the log backend named, and kills it at the deadline. A hang then fails
/// the test and cannot stall the suite.
fn spawn_task_run(temp: &TempDir, backend: &str, command: &str) -> TaskRun {
    let config_path = write_task_config(temp, command);
    spawn_task_run_config(temp, backend, &config_path)
}

fn spawn_task_run_config(temp: &TempDir, backend: &str, config_path: &Path) -> TaskRun {
    let config_home = temp.path().join("config");
    std::fs::create_dir_all(config_home.join("zaz")).unwrap();
    std::fs::write(
        config_home.join("zaz").join("config.toml"),
        format!("[log_storage]\nbackend = \"{backend}\"\n"),
    )
    .unwrap();

    let state = temp.path().join("state");
    std::fs::create_dir_all(&state).unwrap();

    let out_path = temp.path().join("task.out");
    let out = std::fs::File::create(&out_path).unwrap();

    let child = Command::new(zaz_bin())
        .args(["--config", config_path.to_str().unwrap(), "task"])
        .current_dir(temp.path())
        .env("XDG_CONFIG_HOME", &config_home)
        .env("XDG_STATE_HOME", &state)
        .stdout(out.try_clone().unwrap())
        .stderr(out)
        .spawn()
        .unwrap();

    TaskRun { child, out_path }
}

/// A `zaz task` child that is ended when the test ends, whether it passes, fails, or panics.
struct TaskRun {
    child: Child,
    out_path: std::path::PathBuf,
}

impl TaskRun {
    fn output(&self) -> String {
        std::fs::read_to_string(&self.out_path).unwrap()
    }
}

impl Drop for TaskRun {
    /// Sends SIGTERM, so `zaz` stops its own tasks, then reaps it.
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            return;
        }

        let _ = Command::new("kill")
            .arg(self.child.id().to_string())
            .status();
        if self
            .child
            .wait_timeout(Duration::from_secs(10))
            .ok()
            .flatten()
            .is_none()
        {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// A task that prints more lines than the log channel holds must still finish. Catches a waiter
/// that never drains the channel, so the task blocks on its send.
fn assert_noisy_task_completes(backend: &str) {
    const LINES: usize = 5_000;

    let temp = TempDir::new().unwrap();
    let mut run = spawn_task_run(&temp, backend, &format!("seq {LINES}"));

    let status = run.child.wait_timeout(Duration::from_secs(30)).unwrap();
    let status = status.unwrap_or_else(|| panic!("zaz task hung with {backend} logs"));
    let output = run.output();

    assert_eq!(
        status.code(),
        Some(0),
        "output tail: {}",
        &output[output.len().saturating_sub(300)..]
    );

    let printed: Vec<usize> = output
        .lines()
        .filter_map(|line| {
            line.rsplit(|c: char| c.is_whitespace())
                .next()?
                .parse()
                .ok()
        })
        .collect();
    let expected: Vec<usize> = (1..=LINES).collect();
    assert!(
        printed == expected,
        "printed {} numbered lines out of order or missing",
        printed.len()
    );
}

#[test]
fn task_printing_thousands_of_lines_completes_with_memory_logs() {
    assert_noisy_task_completes("memory");
}

#[test]
fn task_printing_thousands_of_lines_completes_with_sqlite_logs() {
    assert_noisy_task_completes("sqlite");
}

/// Output reaches the console while the task still runs. Catches output held until exit. The
/// expected text is computed by the shell, so the logged command line cannot contain it.
#[test]
fn task_output_reaches_the_console_before_the_task_exits() {
    let temp = TempDir::new().unwrap();
    let mut run = spawn_task_run(&temp, "memory", "echo early-$((1+1)); sleep 20");

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = false;
    while Instant::now() < deadline {
        if run.output().contains("early-2") {
            seen = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }

    assert!(seen, "the line never reached the console");
    assert!(
        run.child.try_wait().unwrap().is_none(),
        "the task exited before the line was checked"
    );
}

/// A service's cleanup hook runs while `zaz task` finishes the group's tasks, and it can print
/// more lines than the log channel holds. Catches a waiter that stops reading the channel while
/// it starts services.
#[test]
fn a_noisy_cleanup_hook_does_not_stall_zaz_task() {
    let temp = TempDir::new().unwrap();
    let config_path = temp.path().join("zaz.toml");
    std::fs::write(
        &config_path,
        r#"
[[group]]
name = "g"

[[group.task]]
name = "t"
command = "true"

[[group.service]]
name = "s"
command = "sleep 30"
cleanup_command = "seq 5000"
"#,
    )
    .unwrap();

    let mut run = spawn_task_run_config(&temp, "memory", &config_path);

    let status = run.child.wait_timeout(Duration::from_secs(30)).unwrap();
    assert!(status.is_some(), "zaz task hung in the cleanup hook");
    assert_eq!(status.unwrap().code(), Some(0), "{}", run.output());
}
