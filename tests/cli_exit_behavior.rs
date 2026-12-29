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
    run_zaz, stderr_string, stdout_string, wait_for_socket_gone, zaz_command, StartedDaemon,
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

#[test]
fn task_fails_and_skips_dependents_when_a_command_will_not_expand() {
    let temp = TempDir::new().unwrap();
    let config_path = temp.path().join("zaz.toml");
    let marker = temp.path().join("dependent-ran");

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
name = "unset"
command = "echo ${{ZAZ_TEST_UNCLOSED_REFERENCE"

[[group]]
name = "second"
patterns = ["**/*.rs"]
depends_on = ["first"]

[[group.task]]
name = "after"
command = "touch {}"
"#,
            marker.display()
        ),
    )
    .unwrap();

    let output = run_zaz(
        temp.path(),
        &["--config", config_path.to_str().unwrap(), "task"],
    );
    let stderr = stderr_string(&output);

    assert_eq!(output.status.code(), Some(1), "stderr: {stderr}");
    assert!(stderr.contains("one or more tasks failed"), "{stderr}");
    assert!(!marker.exists(), "a group behind the failed task ran");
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
    zaz_command()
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
        .expect("failed to start zaz run-daemon")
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
fn restart_group_returns_nonzero_on_api_error() {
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
        &["--socket", socket, "restart-group", "missing-group"],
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
    assert!(stdout.contains(&format!(
        "hint: start one with `zaz start --socket {socket}`, with a `--config` for each of its projects"
    )));
}

/// Catches the client reporting its own version as the daemon's.
#[test]
fn status_leads_with_the_client_version_and_the_daemons_own() {
    for (sent, shown) in [(Some("1.2.3"), "1.2.3"), (None, "unknown")] {
        let temp = TempDir::new().unwrap();
        let socket_path = temp.path().join("daemon.sock");
        let state = DaemonState {
            status: DaemonStatus::Running,
            daemon_version: sent.map(String::from),
            ..Default::default()
        };
        let server = start_fake_server(
            &socket_path,
            ApiRequest::Status,
            ApiResponse::Status { state },
        );

        let socket = socket_path.to_str().unwrap();
        let output = run_zaz(temp.path(), &["--socket", socket, "status"]);
        let stdout = stdout_string(&output);

        server.join().expect("fake server thread should finish");

        assert_eq!(output.status.code(), Some(0));
        let expected = format!(
            "Client version: {}\nDaemon version: {shown}\nDaemon Status: Running\n",
            env!("CARGO_PKG_VERSION")
        );
        assert!(stdout.starts_with(&expected), "{stdout}");
    }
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
fn restart_group_returns_nonzero_on_unexpected_response() {
    let temp = TempDir::new().unwrap();
    let socket_path = temp.path().join("daemon.sock");
    let server = start_fake_server(&socket_path, ApiRequest::RestartAll, unexpected_response());

    let socket = socket_path.to_str().unwrap();
    let output = run_zaz(temp.path(), &["--socket", socket, "restart-group", "--all"]);
    let stderr = stderr_string(&output);

    server.join().expect("fake server thread should finish");

    assert_eq!(output.status.code(), Some(1));
    assert!(stderr.contains("restart-group returned unexpected response"));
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
    assert!(stderr.contains(&format!(
        "hint: start one with `zaz start --socket {socket}`, with a `--config` for each of its projects"
    )));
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
fn start_then_restart_group_all_succeeds() {
    let temp = TempDir::new().unwrap();
    let config_path = write_lifecycle_config(&temp, "backend");
    let socket_path = temp.path().join("daemon.sock");

    let _guard = StartedDaemon::launch(temp.path(), &config_path, &socket_path);

    let socket = socket_path.to_str().unwrap();
    let output = run_zaz(temp.path(), &["--socket", socket, "restart-group", "--all"]);
    let stdout = stdout_string(&output);
    let stderr = stderr_string(&output);

    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(stdout.contains("restart initiated for all groups"));
}

#[test]
fn start_then_restart_group_by_name_succeeds() {
    let temp = TempDir::new().unwrap();
    let config_path = write_lifecycle_config(&temp, "backend");
    let socket_path = temp.path().join("daemon.sock");

    let _guard = StartedDaemon::launch(temp.path(), &config_path, &socket_path);

    let socket = socket_path.to_str().unwrap();
    let output = run_zaz(
        temp.path(),
        &["--socket", socket, "restart-group", "backend"],
    );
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

/// A socket that records whether anything connected to it, for commands that must send nothing.
fn untouched_listener(socket_path: &Path) -> UnixListener {
    let listener = UnixListener::bind(socket_path).expect("failed to bind fake socket");
    listener
        .set_nonblocking(true)
        .expect("failed to set the fake socket nonblocking");
    listener
}

/// The request lines are the ones a v2026.12.1 daemon already parses, so the new commands work
/// against it. Catches a new request type or field, which that daemon would refuse or ignore.
#[test]
fn restart_commands_send_requests_the_last_release_parses() {
    let cases: &[(&[&str], &str)] = &[
        (
            &["restart-group", "web"],
            r#"{"type":"restart_group","name":"web"}"#,
        ),
        (&["rg", "web"], r#"{"type":"restart_group","name":"web"}"#),
        (&["restart-group", "--all"], r#"{"type":"restart_all"}"#),
        (
            &["restart-group", "web/ui"],
            r#"{"type":"restart_group","name":"web/ui"}"#,
        ),
        (
            &["restart-process", "web/ui", "vite"],
            r#"{"type":"restart_process","group":"web/ui","process":"vite"}"#,
        ),
        (&["rg", "--all"], r#"{"type":"restart_all"}"#),
        (
            &["restart-process", "web", "vite"],
            r#"{"type":"restart_process","group":"web","process":"vite"}"#,
        ),
        (
            &["rp", "web", "vite"],
            r#"{"type":"restart_process","group":"web","process":"vite"}"#,
        ),
    ];

    for (args, expected) in cases {
        let temp = TempDir::new().unwrap();
        let socket_path = temp.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket_path).expect("failed to bind fake socket");
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("failed to accept connection");
            let mut line = String::new();
            BufReader::new(&stream)
                .read_line(&mut line)
                .expect("failed to read request line");

            to_writer(&mut stream, &ApiResponse::ok_with_message("done"))
                .expect("failed to serialize response");
            stream.write_all(b"\n").expect("failed to write newline");
            line
        });

        let socket = socket_path.to_str().unwrap();
        let mut full = vec!["--socket", socket];
        full.extend_from_slice(args);
        let output = run_zaz(temp.path(), &full);
        let stderr = stderr_string(&output);

        assert_eq!(output.status.code(), Some(0), "{args:?}: {stderr}");
        assert_eq!(stdout_string(&output), "done\n", "{args:?}");
        assert_eq!(
            server.join().expect("fake server").trim_end(),
            *expected,
            "{args:?}"
        );
    }
}

#[test]
fn an_incomplete_or_contradictory_restart_exits_2_and_sends_nothing() {
    let cases: &[&[&str]] = &[
        &["restart-group"],
        &["rg"],
        &["restart-group", "web", "--all"],
        &["rg", "--all", "web"],
        &["restart-process"],
        &["rp", "web"],
    ];

    let temp = TempDir::new().unwrap();
    let socket_path = temp.path().join("daemon.sock");
    let listener = untouched_listener(&socket_path);
    let socket = socket_path.to_str().unwrap();

    for args in cases {
        let mut full = vec!["--socket", socket];
        full.extend_from_slice(args);
        let output = run_zaz(temp.path(), &full);
        let stderr = stderr_string(&output);

        assert_eq!(output.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(stderr.contains("Usage:"), "{args:?}: {stderr}");
        assert!(
            !stderr.contains("unrecognized subcommand"),
            "{args:?}: {stderr}"
        );
        assert_eq!(
            listener.accept().map(|_| ()).map_err(|e| e.kind()),
            Err(std::io::ErrorKind::WouldBlock),
            "{args:?} reached the daemon"
        );
    }
}

/// A stand-in daemon for one client. It answers every request with `reply`, and returns the
/// request lines it read once the client hangs up.
fn recording_daemon(socket_path: &Path, reply: ApiResponse) -> thread::JoinHandle<Vec<String>> {
    let _ = std::fs::remove_file(socket_path);
    let listener = untouched_listener(socket_path);

    thread::spawn(move || {
        // Bounded, so a client that exits without connecting fails the test and does not hang it.
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("no client connected: {e}"),
            }
        };
        // macOS hands the accepted socket the listener's nonblocking mode.
        stream.set_nonblocking(false).expect("set blocking");
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .expect("set read timeout");

        let reader = BufReader::new(stream.try_clone().expect("clone the stream"));
        let mut lines = Vec::new();
        for line in reader.lines() {
            lines.push(line.expect("read a request line"));
            to_writer(&mut stream, &reply).expect("failed to serialize response");
            stream.write_all(b"\n").expect("failed to write newline");
        }
        lines
    })
}

/// Every command that takes `--project`, with the flag given.
const WITH_A_PROJECT: &[&[&str]] = &[
    &["show-env", "--project", "p"],
    &["show-env", "web", "--project", "p"],
    &["env", "--project", "p"],
    &["restart-group", "web", "--project", "p"],
    &["rg", "--project", "p", "web"],
    &["restart-process", "web", "vite", "--project", "p"],
    &["rp", "--project", "p", "web", "vite"],
];

/// Run `args` against a fake that answers with `reply`, and return the output with the lines the
/// fake read.
fn run_against(args: &[&str], reply: ApiResponse) -> (std::process::Output, Vec<String>) {
    let temp = TempDir::new().unwrap();
    let socket_path = temp.path().join("daemon.sock");
    let server = recording_daemon(&socket_path, reply);

    let mut full = vec!["--socket", socket_path.to_str().unwrap()];
    full.extend_from_slice(args);
    let output = run_zaz(temp.path(), &full);

    (output, server.join().expect("fake daemon"))
}

/// A daemon outside a workspace ignores the `project` of a request, so the client has to refuse
/// first. Catches a restart that is sent anyway.
#[test]
fn a_project_given_to_a_single_daemon_is_refused_before_anything_is_sent() {
    for args in WITH_A_PROJECT {
        let (output, lines) = run_against(
            args,
            ApiResponse::Identity {
                config_path: "/work/app/zaz.toml".to_string(),
            },
        );
        let stderr = stderr_string(&output);

        assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
        assert_eq!(lines, [r#"{"type":"identify"}"#], "{args:?}");
        // Following the first remedy named must not restart this project's group of the same name.
        let (first, then) = stderr
            .split_once("Without --project")
            .unwrap_or_else(|| panic!("{args:?}: {stderr}"));
        assert!(first.contains("--socket"), "{args:?}: {stderr}");
        assert!(
            then.contains("acts on /work/app/zaz.toml"),
            "{args:?}: {stderr}"
        );
    }
}

/// Only the supervisor's own reply means a workspace. Catches a client that reads any failure of
/// `identify` as one, and restarts through a daemon it could not tell apart.
#[test]
fn a_reply_that_does_not_say_what_the_daemon_is_stops_the_command() {
    let replies = [
        ("engine unavailable", "engine unavailable"),
        (
            "invalid request: unknown variant `identify`, expected one of `status`",
            "too old",
        ),
    ];
    let slashed: &[&str] = &["show-env", "a/web"];

    for args in WITH_A_PROJECT.iter().copied().chain([slashed]) {
        for (reply, expected) in replies {
            let (output, lines) = run_against(args, ApiResponse::error(reply));
            let stderr = stderr_string(&output);

            assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
            assert_eq!(lines, [r#"{"type":"identify"}"#], "{args:?}");
            assert!(stderr.contains(expected), "{args:?}: {stderr}");
        }
    }
}

/// `--all` names every group of every project, and its request has no project. An empty project
/// names none.
#[test]
fn a_contradictory_or_empty_project_exits_2_and_sends_nothing() {
    let cases: &[&[&str]] = &[
        &["restart-group", "--all", "--project", "p"],
        &["rg", "--project", "p", "--all"],
        &["restart-group", "--project", "p"],
        &["restart-group", "web", "--project", ""],
        &["restart-process", "web", "vite", "--project", ""],
        &["show-env", "--project", ""],
    ];

    let temp = TempDir::new().unwrap();
    let socket_path = temp.path().join("daemon.sock");
    let listener = untouched_listener(&socket_path);
    let socket = socket_path.to_str().unwrap();

    for args in cases {
        let mut full = vec!["--socket", socket];
        full.extend_from_slice(args);
        let output = run_zaz(temp.path(), &full);
        let stderr = stderr_string(&output);

        assert_eq!(output.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(stderr.contains("--project"), "{args:?}: {stderr}");
        assert!(
            !stderr.contains("unexpected argument"),
            "{args:?}: {stderr}"
        );
        assert_eq!(
            listener.accept().map(|_| ()).map_err(|e| e.kind()),
            Err(std::io::ErrorKind::WouldBlock),
            "{args:?} reached the daemon"
        );
    }
}

/// The task of a running daemon runs once at startup and once for the restart that names no
/// project. A refused restart adds no run.
#[test]
fn a_refused_project_restarts_nothing_in_a_running_daemon() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path().canonicalize().unwrap();
    let config_path = dir.join("zaz.toml");
    std::fs::write(
        &config_path,
        r#"
[[group]]
name = "backend"
patterns = []

[[group.task]]
name = "count"
command = "echo run >> runs"
"#,
    )
    .unwrap();

    let socket_path = temp.path().join("daemon.sock");
    let _guard = StartedDaemon::launch(&dir, &config_path, &socket_path);
    let socket = socket_path.to_str().unwrap();
    let runs = || std::fs::read_to_string(dir.join("runs")).map_or(0, |text| text.lines().count());
    let wait_for_runs = |wanted| {
        let deadline = Instant::now() + Duration::from_secs(20);
        while runs() < wanted {
            assert!(Instant::now() < deadline, "the task ran {} times", runs());
            thread::sleep(Duration::from_millis(20));
        }
    };
    wait_for_runs(1);

    for args in [
        &["restart-group", "backend", "--project", "p"][..],
        &["restart-process", "backend", "count", "--project", "p"],
    ] {
        let mut full = vec!["--socket", socket];
        full.extend_from_slice(args);
        let output = run_zaz(&dir, &full);
        let stderr = stderr_string(&output);

        assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(stderr.contains("Without --project"), "{args:?}: {stderr}");
    }

    let output = run_zaz(&dir, &["--socket", socket, "restart-group", "backend"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr_string(&output));
    wait_for_runs(2);
    assert_eq!(runs(), 2);
}

#[test]
fn restart_commands_restart_a_group_or_process_and_exit_1_for_an_unknown_one() {
    let temp = TempDir::new().unwrap();
    let config_path = write_lifecycle_config(&temp, "backend");
    let socket_path = temp.path().join("daemon.sock");
    let _guard = StartedDaemon::launch(temp.path(), &config_path, &socket_path);
    let socket = socket_path.to_str().unwrap();

    let cases: &[(&[&str], i32, &str)] = &[
        (
            &["restart-group", "backend"],
            0,
            "restart initiated for group 'backend'",
        ),
        (
            &["restart-group", "--all"],
            0,
            "restart initiated for all groups",
        ),
        (
            &["restart-process", "backend", "noop"],
            0,
            "restarted 'noop'",
        ),
        (
            &["restart-group", "nope"],
            1,
            "restart-group failed: failed to restart group 'nope': group not found: nope",
        ),
        (
            &["restart-process", "nope", "noop"],
            1,
            "group not found: nope",
        ),
        (
            &["restart-process", "backend", "nope"],
            1,
            "process 'nope' not found in group 'backend'",
        ),
    ];

    for (args, code, expected) in cases {
        let mut full = vec!["--socket", socket];
        full.extend_from_slice(args);
        let output = run_zaz(temp.path(), &full);
        let text = stdout_string(&output) + &stderr_string(&output);

        assert_eq!(output.status.code(), Some(*code), "{args:?}: {text}");
        assert!(text.contains(expected), "{args:?}: {text}");
    }
}

/// Both commands are strict-mutating: an absent daemon is a failure.
#[test]
fn restart_commands_exit_1_when_no_daemon_runs() {
    let temp = TempDir::new().unwrap();
    let socket_path = temp.path().join("missing.sock");
    let socket = socket_path.to_str().unwrap();

    for args in [
        &["restart-group", "web"][..],
        &["restart-group", "--all"],
        &["restart-process", "web", "vite"],
    ] {
        let mut full = vec!["--socket", socket];
        full.extend_from_slice(args);
        let output = run_zaz(temp.path(), &full);
        let stderr = stderr_string(&output);

        assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(
            stderr.contains("no daemon running at"),
            "{args:?}: {stderr}"
        );
    }
}

#[test]
fn root_help_shows_the_restart_aliases_and_that_dependents_restart() {
    let temp = TempDir::new().unwrap();
    let root = stdout_string(&run_zaz(temp.path(), &["--help"]));
    assert!(root.contains("[alias: rg]"), "{root}");
    assert!(root.contains("[alias: rp]"), "{root}");

    let help = stdout_string(&run_zaz(temp.path(), &["restart-group", "--help"]));
    assert!(help.contains("groups that depend on it"), "{help}");
}

#[test]
fn completions_offer_the_restart_aliases() {
    let temp = TempDir::new().unwrap();

    for (shell, expected) in [
        ("bash", ["zaz,rg)", "zaz,rp)"]),
        ("zsh", ["'rg:", "'rp:"]),
        ("fish", ["-a \"rg\"", "-a \"rp\""]),
    ] {
        let script = stdout_string(&run_zaz(temp.path(), &["completions", shell]));

        for offered in expected {
            assert!(script.contains(offered), "{shell}: {offered}");
        }
    }
}

#[test]
fn man_titles_a_page_asked_for_by_alias_with_the_commands_name() {
    let temp = TempDir::new().unwrap();

    for (alias, title) in [("rg", "RESTART-GROUP"), ("rp", "RESTART-PROCESS")] {
        let output = run_zaz(temp.path(), &["man", alias]);
        let stdout = stdout_string(&output);

        assert_eq!(output.status.code(), Some(0), "{alias}");
        assert!(
            stdout.contains(&format!(".TH ZAZ-{title} ")),
            "{alias}: {stdout}"
        );
    }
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

/// Runs `zaz run-tasks` with the log backend named, and kills it at the deadline. A hang then fails
/// the test and cannot stall the suite.
fn spawn_task_run(temp: &TempDir, backend: &str, command: &str) -> TaskRun {
    let config_path = write_task_config(temp, command);
    spawn_task_run_config(temp, backend, &config_path)
}

fn spawn_task_run_config(temp: &TempDir, backend: &str, config_path: &Path) -> TaskRun {
    spawn_task_run_with_user_config(
        temp,
        &format!("[log_storage]\nbackend = \"{backend}\"\n"),
        config_path,
    )
}

/// Like [`spawn_task_run_config`], with the user config's text given whole.
fn spawn_task_run_with_user_config(
    temp: &TempDir,
    user_config: &str,
    config_path: &Path,
) -> TaskRun {
    let config_home = temp.path().join("config");
    std::fs::create_dir_all(config_home.join("zaz")).unwrap();
    std::fs::write(config_home.join("zaz").join("config.toml"), user_config).unwrap();

    let state = temp.path().join("state");
    std::fs::create_dir_all(&state).unwrap();

    let out_path = temp.path().join("task.out");
    let out = std::fs::File::create(&out_path).unwrap();

    let child = zaz_command()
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

/// A `zaz run-tasks` child that is ended when the test ends, whether it passes, fails, or panics.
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

/// A task that prints more lines than the log channel holds must still finish, and the console
/// must show every line once and in order. Catches a full channel that stalls the task's send,
/// and a drain that drops, repeats, or reorders lines.
fn assert_noisy_task_completes(backend: &str) {
    const LINES: usize = 5_000;

    let temp = TempDir::new().unwrap();
    let mut run = spawn_task_run(&temp, backend, &format!("seq {LINES}"));

    let status = run.child.wait_timeout(Duration::from_secs(30)).unwrap();
    let status = status.unwrap_or_else(|| panic!("zaz run-tasks hung with {backend} logs"));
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

/// A run past its limit fails `zaz run-tasks`, and the console says why after the task's own output.
/// Catches a limit line that reaches only the stored log, which `zaz run-tasks` discards on exit.
#[test]
fn task_stopped_at_its_limit_exits_one_and_the_console_names_the_limit() {
    let temp = TempDir::new().unwrap();
    let config_path = write_task_config(&temp, "echo early-$((1+1)); exec sleep 60");
    let config = std::fs::read_to_string(&config_path).unwrap();
    std::fs::write(&config_path, config + "run_timeout = \"600ms\"\n").unwrap();

    let output = run_zaz(
        temp.path(),
        &["--config", config_path.to_str().unwrap(), "task"],
    );
    let stdout = stdout_string(&output);

    assert_eq!(output.status.code(), Some(1));
    let printed = stdout.find("early-2").expect("the task's output");
    let stopped = stdout
        .find("[run] failed: stopped after passing its run_timeout of 600ms")
        .unwrap_or_else(|| panic!("no limit line: {stdout}"));
    assert!(printed < stopped, "{stdout}");
}

/// Write a config of one group per `(group, task, command)`, each task silenced entirely.
fn write_silenced_config(temp: &TempDir, tasks: &[(&str, &str, &str)]) -> std::path::PathBuf {
    let mut config = String::from("[settings]\nshell = \"/bin/sh\"\n");
    for (group, task, command) in tasks {
        config.push_str(&format!(
            "\n[[group]]\nname = \"{group}\"\npatterns = [\"**/*.rs\"]\n\n[[group.task]]\nname = \"{task}\"\ncommand = \"{command}\"\nsilence = \"all\"\n"
        ));
    }

    let path = temp.path().join("zaz.toml");
    std::fs::write(&path, config).unwrap();
    path
}

/// Run `zaz run-tasks` to its end, failing the test at the deadline instead of hanging.
fn finish_task_run(run: &mut TaskRun, what: &str) -> (Option<i32>, String) {
    let status = run
        .child
        .wait_timeout(Duration::from_secs(30))
        .unwrap()
        .unwrap_or_else(|| panic!("zaz run-tasks hung: {what}"));

    (status.code(), run.output())
}

const BACKENDS: [&str; 2] = ["memory", "sqlite"];

/// A silenced task that fails prints what it silenced after it exits, under a header naming the
/// task and its group, and the last line it printed is in the block. Catches silenced output that
/// is lost with the failure, and a block that stops short of the last line.
#[test]
fn a_failing_silenced_task_prints_its_lines_under_a_header_with_the_last_line() {
    for backend in BACKENDS {
        let temp = TempDir::new().unwrap();
        let config = write_silenced_config(
            &temp,
            &[(
                "ci",
                "build",
                "echo quiet-out; echo quiet-err >&2; echo final-$((6*7)); exit 3",
            )],
        );
        let mut run = spawn_task_run_config(&temp, backend, &config);

        let (code, output) = finish_task_run(&mut run, backend);

        assert_eq!(code, Some(1), "{backend}: {output}");
        let header = output
            .find("--- task 'build' in group 'ci' failed. Its silenced output follows")
            .unwrap_or_else(|| panic!("{backend}: no header in {output}"));
        for line in ["[build] quiet-out", "[build] quiet-err", "[build] final-42"] {
            let at = output
                .find(line)
                .unwrap_or_else(|| panic!("{backend}: {line:?} missing from {output}"));
            assert!(
                at > header,
                "{backend}: {line:?} printed before the header: {output}"
            );
            assert_eq!(output.matches(line).count(), 1, "{backend}: {line:?} twice");
        }
    }
}

/// A silenced task that passes prints nothing of its own, and the run exits zero.
#[test]
fn a_passing_silenced_task_prints_nothing() {
    for backend in BACKENDS {
        let temp = TempDir::new().unwrap();
        let config = write_silenced_config(
            &temp,
            &[("ci", "build", "echo quiet-out; echo quiet-err >&2")],
        );
        let mut run = spawn_task_run_config(&temp, backend, &config);

        let (code, output) = finish_task_run(&mut run, backend);

        assert_eq!(code, Some(0), "{backend}: {output}");
        assert!(
            !output.lines().any(|l| l.starts_with("[build]")),
            "{backend}: {output}"
        );
        assert!(!output.contains("silenced output"), "{backend}: {output}");
    }
}

/// Two groups hold a task named alike, and each prints only its own lines under its own header.
/// Catches buffers keyed by the task's name alone.
///
/// The daemon's own log lines land between the headers, and one of them quotes the command of a
/// task as it starts. The held order puts the line for `second` after the header of `first` every
/// time, so the check has to read the tasks' output lines alone.
#[test]
fn two_failing_tasks_of_one_name_in_two_groups_print_their_own_lines() {
    for held in [false, true] {
        let temp = TempDir::new().unwrap();
        let config = write_silenced_config(
            &temp,
            &[
                ("first", "build", "echo from-first; exit 1"),
                ("second", "build", "echo from-second; exit 1"),
                (
                    "gate",
                    "wait",
                    "until grep -q '^.build. from-first' task.out; do sleep 0.02; done",
                ),
            ],
        );
        if held {
            let text = std::fs::read_to_string(&config).unwrap();
            let name = "name = \"second\"\n";
            assert!(text.contains(name));
            std::fs::write(
                &config,
                text.replace(name, &format!("{name}depends_on = [\"gate\"]\n")),
            )
            .unwrap();
        }
        let mut run = spawn_task_run_config(&temp, "memory", &config);

        let (code, output) = finish_task_run(&mut run, "two groups");

        assert_eq!(code, Some(1), "held={held}: {output}");
        let blocks: Vec<&str> = output.split("--- task ").skip(1).collect();
        assert_eq!(blocks.len(), 2, "held={held}: {output}");
        for (group, own) in [
            ("first", "[build] from-first"),
            ("second", "[build] from-second"),
        ] {
            let block = blocks
                .iter()
                .find(|b| b.contains(&format!("in group '{group}'")))
                .unwrap_or_else(|| panic!("held={held}: no block for {group}: {output}"));
            let printed: Vec<&str> = block.lines().filter(|l| l.starts_with("[build]")).collect();
            assert_eq!(printed, [own], "held={held}: {group}: {output}");
        }
    }
}

/// A silenced task that prints 5,000 lines completes, prints nothing when it passes, and prints
/// every line once when it fails. Catches a hang on a full channel and a lost line.
#[test]
fn a_noisy_silenced_task_completes_under_both_backends() {
    const LINES: usize = 5_000;

    for backend in BACKENDS {
        let temp = TempDir::new().unwrap();
        let config = write_silenced_config(&temp, &[("ci", "noisy", &format!("seq {LINES}"))]);
        let mut run = spawn_task_run_config(&temp, backend, &config);
        let (code, output) = finish_task_run(&mut run, backend);
        assert_eq!(code, Some(0), "{backend}");
        assert!(
            output.lines().all(|l| !l.starts_with("[noisy]")),
            "{backend}: printed a silenced line"
        );

        let temp = TempDir::new().unwrap();
        let config =
            write_silenced_config(&temp, &[("ci", "noisy", &format!("seq {LINES}; exit 1"))]);
        let mut run = spawn_task_run_config(&temp, backend, &config);
        let (code, output) = finish_task_run(&mut run, backend);
        assert_eq!(code, Some(1), "{backend}");
        let printed: Vec<usize> = output
            .lines()
            .filter_map(|l| l.strip_prefix("[noisy] ")?.parse().ok())
            .collect();
        assert_eq!(printed, (1..=LINES).collect::<Vec<_>>(), "{backend}");
    }
}

/// A failing task whose silenced output passes the memory limit prints its newest lines, and the
/// header says how many were dropped.
#[test]
fn a_failing_task_past_the_buffer_bound_prints_its_newest_lines_and_counts_the_drops() {
    let temp = TempDir::new().unwrap();
    let config = write_silenced_config(&temp, &[("ci", "noisy", "seq 5000; exit 1")]);
    let mut run = spawn_task_run_with_user_config(
        &temp,
        "[log_storage]\nhot_memory_limit = \"100KB\"\n",
        &config,
    );

    let (code, output) = finish_task_run(&mut run, "a small bound");

    assert_eq!(code, Some(1));
    let printed: Vec<usize> = output
        .lines()
        .filter_map(|l| l.strip_prefix("[noisy] ")?.parse().ok())
        .collect();
    assert!(
        !printed.is_empty() && printed.len() < 5_000,
        "printed {}",
        printed.len()
    );
    assert_eq!(
        printed.last(),
        Some(&5_000),
        "the newest line is the last one printed"
    );
    assert!(
        printed.windows(2).all(|w| w[1] == w[0] + 1),
        "the printed lines are a contiguous tail"
    );

    let dropped = 5_000 - printed.len();
    assert!(
        output.contains(&format!("the oldest {dropped} lines were dropped")),
        "the header does not count the {dropped} dropped lines: {}",
        output
            .lines()
            .find(|l| l.starts_with("--- task"))
            .unwrap_or("(no header)")
    );
}

/// A task that dies by a signal `zaz run-tasks` did not send is a failure, and prints its lines once.
#[test]
fn a_silenced_task_killed_by_another_signal_prints_its_lines_once() {
    let temp = TempDir::new().unwrap();
    let config =
        write_silenced_config(&temp, &[("ci", "doomed", "echo last-words; kill -KILL $$")]);
    let mut run = spawn_task_run_config(&temp, "memory", &config);

    let (code, output) = finish_task_run(&mut run, "a signal death");

    assert_eq!(code, Some(1), "{output}");
    assert_eq!(output.matches("[doomed] last-words").count(), 1, "{output}");
    assert_eq!(output.matches("--- task 'doomed'").count(), 1, "{output}");
}

/// A task stopped because `zaz run-tasks` received a signal prints no silenced lines, though it
/// exits non-zero from that signal. Catches an interrupt that flushes the buffer.
#[test]
fn an_interrupted_silenced_task_prints_nothing() {
    let temp = TempDir::new().unwrap();
    let ready = temp.path().join("ready");
    let config = write_silenced_config(
        &temp,
        &[(
            "ci",
            "slow",
            &format!("echo quiet-line; touch {}; sleep 30", ready.display()),
        )],
    );
    let mut run = spawn_task_run_config(&temp, "memory", &config);

    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready.exists() {
        assert!(Instant::now() < deadline, "the task never started");
        thread::sleep(Duration::from_millis(25));
    }
    thread::sleep(Duration::from_millis(100));

    let signalled = Command::new("kill")
        .arg(run.child.id().to_string())
        .status()
        .unwrap();
    assert!(signalled.success());

    let (code, output) = finish_task_run(&mut run, "an interrupt");

    assert_ne!(code, Some(0), "{output}");
    assert!(!output.lines().any(|l| l.starts_with("[slow]")), "{output}");
    assert!(!output.contains("silenced output"), "{output}");
}

/// A child that is killed and reaped when the test ends, whether it passes, fails, or panics.
struct KilledOnDrop(Child);

impl Drop for KilledOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A foreground daemon without `--quiet` echoes no marked line, and prints nothing on a failure.
/// The lines stay stored. Catches an echo that ignores the mark.
#[test]
fn a_foreground_daemon_echoes_no_silenced_line_and_does_not_print_on_failure() {
    let temp = TempDir::new().unwrap();
    let config_path = temp.path().join("zaz.toml");
    std::fs::write(
        &config_path,
        r#"
[settings]
shell = "/bin/sh"

[[group]]
name = "g"
patterns = ["**/*.rs"]

[[group.task]]
name = "loud"
command = "echo loud-line"

[[group.task]]
name = "hush"
command = "echo hush-line; exit 1"
silence = "all"
"#,
    )
    .unwrap();

    let socket = temp.path().join("daemon.sock");
    let out_path = temp.path().join("daemon.out");
    let out = std::fs::File::create(&out_path).unwrap();
    let _daemon = KilledOnDrop(
        zaz_command()
            .args([
                "--config",
                config_path.to_str().unwrap(),
                "--socket",
                socket.to_str().unwrap(),
                "daemon",
            ])
            .current_dir(temp.path())
            .env("XDG_STATE_HOME", temp.path().join("state"))
            .stdout(out.try_clone().unwrap())
            .stderr(out)
            .spawn()
            .unwrap(),
    );

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut stored = false;
    while Instant::now() < deadline {
        if socket.exists() {
            let logs = support::get_logs(&socket, None, "hush", None, None, None);
            stored = logs
                .lines
                .iter()
                .any(|l| l.content == "hush-line" && l.silenced);
            let echoed = std::fs::read_to_string(&out_path).unwrap_or_default();
            if stored && echoed.contains("loud-line") {
                break;
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    let echoed = std::fs::read_to_string(&out_path).unwrap_or_default();

    assert!(
        stored,
        "the silenced line was not stored and marked: {echoed}"
    );
    assert!(echoed.contains("[loud] loud-line"), "{echoed}");
    assert!(!echoed.lines().any(|l| l.starts_with("[hush]")), "{echoed}");
    assert!(!echoed.contains("silenced output"), "{echoed}");
}

/// Catches a bare `--log-file` name being refused, since its parent is the empty path.
#[test]
fn a_bare_log_file_name_is_written_in_the_current_directory() {
    let dir = tempfile::tempdir().unwrap();
    let output = support::run_zaz(dir.path(), &["--log-file", "zaz.log", "ignores"]);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(dir.path().join("zaz.log").exists());
}
