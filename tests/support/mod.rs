//! Shared harness for CLI-daemon integration tests: spawning the real `zaz`
//! binary, waiting for a daemon to become ready, and tearing it down.
//!
//! Lives under `tests/support/` rather than `tests/support.rs` so Cargo does
//! not treat it as its own (empty) integration-test target.
//!
//! Each `tests/*.rs` file compiles as its own crate, with this module linked
//! in separately, so a given binary only exercises the subset of this API its
//! own tests need. Dead-code analysis can't see usage in sibling binaries,
//! hence the blanket allow rather than fighting per-item warnings.
#![allow(dead_code)]

use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use zaz_daemon::{
    is_unknown_request_error, ApiRequest, ApiResponse, DaemonLock, LockHolder, LogLine,
    NumberedForm, NumberedLine,
};

pub fn zaz_bin() -> &'static str {
    env!("CARGO_BIN_EXE_zaz")
}

/// A command that runs the `zaz` binary with the calling test's own state directory.
///
/// Every test spawns zaz through this, so none writes into the state directory of whoever runs the
/// suite. A test that sets or removes `XDG_STATE_HOME` afterwards wins over it.
pub fn zaz_command() -> Command {
    let mut command = Command::new(zaz_bin());
    command.env("XDG_STATE_HOME", test_state_home());
    command
}

/// The state directory of the calling test, which is removed when the test ends. It sits under
/// Cargo's directory for test files, which no daemon of a test watches.
///
/// It belongs to the calling thread. The harness gives each test a thread of its own and waits for
/// that thread to end. A test that spawns zaz from a second thread gets a second directory, which
/// goes when that thread ends.
pub fn test_state_home() -> PathBuf {
    thread_local! {
        static STATE: TempDir = tempfile::Builder::new()
            .prefix("state-")
            .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
            .expect("make a state directory");
    }

    STATE.with(|dir| dir.path().to_path_buf())
}

pub fn run_zaz(current_dir: &Path, args: &[&str]) -> Output {
    run_zaz_with_envs(current_dir, std::iter::empty::<(&str, &str)>(), args)
}

pub fn run_zaz_with_envs<I, S, E, K, V>(current_dir: &Path, envs: E, args: I) -> Output
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
    E: IntoIterator<Item = (K, V)>,
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    let mut cmd = zaz_command();
    cmd.args(args).current_dir(current_dir);
    for (key, value) in envs {
        cmd.env(key, value);
    }
    cmd.output().expect("failed to run zaz binary")
}

pub fn stdout_string(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("stdout should be valid utf-8")
}

pub fn stderr_string(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("stderr should be valid utf-8")
}

pub fn wait_for_socket_gone(socket: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !socket.exists() {
            return true;
        }
        thread::sleep(Duration::from_millis(25));
    }
    false
}

/// The uid the tests run as, read off a file they made.
pub fn own_uid() -> u32 {
    let made = tempfile::NamedTempFile::new().expect("make a file");
    std::fs::metadata(made.path()).expect("stat it").uid()
}

/// How long a command that is expected to return may run.
const COMMAND_BOUND: Duration = Duration::from_secs(60);

/// Run `command` to its end, and panic rather than hang when it does not end. A `zaz run-daemon` that
/// wrongly starts would otherwise run until the test run is killed.
pub fn run_bounded(command: &mut Command) -> Output {
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run zaz");
    let pid = child.id();
    let (done, output) = mpsc::channel();
    thread::spawn(move || done.send(child.wait_with_output()));

    match output.recv_timeout(COMMAND_BOUND) {
        Ok(output) => output.expect("wait for zaz"),
        Err(_) => {
            // SIGTERM first, so a daemon stops what it started.
            signal("-TERM", pid);
            if output.recv_timeout(Duration::from_secs(10)).is_err() {
                signal("-KILL", pid);
            }
            panic!("{command:?} did not exit within {COMMAND_BOUND:?}");
        }
    }
}

/// Send a signal by its `kill` flag, such as `-STOP`.
pub fn signal(name: &str, pid: u32) {
    let _ = Command::new("kill")
        .args([name, &pid.to_string()])
        .stderr(Stdio::null())
        .status();
}

/// Stop every daemon and supervisor whose lock file is under `root`, and wait for each to exit.
///
/// Call it when a fixture drops. It finds daemons by the lock each one holds, so it also reaches
/// one that a test did not mean to start.
pub fn reap_daemons(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            reap_daemons(&path);
            continue;
        }
        if !path.extension().is_some_and(|ext| ext == "lock") {
            continue;
        }

        let socket = path.with_extension("");
        let Some(holder) = LockHolder::read(&socket) else {
            continue;
        };
        if !DaemonLock::is_held(&socket) || holder.pid == std::process::id() {
            continue;
        }

        signal("-TERM", holder.pid);
        let deadline = Instant::now() + Duration::from_secs(10);
        while DaemonLock::is_held(&socket) {
            if Instant::now() >= deadline {
                signal("-KILL", holder.pid);
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
}

/// A daemon started via the real `zaz start` command, torn down automatically
/// on drop so a failed assertion does not leak processes or sockets.
pub struct StartedDaemon {
    current_dir: PathBuf,
    config: PathBuf,
    socket: PathBuf,
    envs: Vec<(String, PathBuf)>,
    stopped: bool,
}

impl StartedDaemon {
    pub fn launch(current_dir: &Path, config: &Path, socket: &Path) -> Self {
        Self::launch_with_envs(current_dir, config, socket, &[])
    }

    pub fn launch_with_envs(
        current_dir: &Path,
        config: &Path,
        socket: &Path,
        envs: &[(&str, &Path)],
    ) -> Self {
        let owned_envs: Vec<(String, PathBuf)> = envs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_path_buf()))
            .collect();
        let log_path = current_dir.join("zaz.log");
        let start_args: Vec<&OsStr> = vec![
            OsStr::new("--config"),
            config.as_os_str(),
            OsStr::new("--socket"),
            socket.as_os_str(),
            OsStr::new("--log-file"),
            log_path.as_os_str(),
            OsStr::new("start"),
        ];
        let output = run_zaz_with_envs(
            current_dir,
            owned_envs.iter().map(|(k, v)| (k.as_str(), v.as_path())),
            start_args,
        );

        if !output.status.success() {
            let daemon_log = current_dir.join("zaz.daemon-output.log");
            let daemon_log_contents = std::fs::read_to_string(&daemon_log).unwrap_or_else(|e| {
                format!("(no daemon-output.log at {}: {e})", daemon_log.display())
            });
            panic!(
                "zaz start exited with {:?}\nstdout: {}\nstderr: {}\ndaemon-output.log:\n{}",
                output.status.code(),
                stdout_string(&output),
                stderr_string(&output),
                daemon_log_contents,
            );
        }

        let daemon = Self {
            current_dir: current_dir.to_path_buf(),
            config: config.to_path_buf(),
            socket: socket.to_path_buf(),
            envs: owned_envs,
            stopped: false,
        };
        daemon.wait_for_ready();
        daemon
    }

    fn run(&self, args: &[&str]) -> Output {
        run_zaz_with_envs(
            &self.current_dir,
            self.envs.iter().map(|(k, v)| (k.as_str(), v.as_path())),
            args,
        )
    }

    fn wait_for_ready(&self) {
        let socket = self.socket.to_str().expect("socket path should be utf-8");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let output = self.run(&["--socket", socket, "status"]);
            if output.status.code() == Some(0)
                && stdout_string(&output).contains("Daemon Status: Running")
            {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("daemon did not become ready in time");
    }

    /// Stop the daemon and wait for its socket file to disappear, so a
    /// subsequent `zaz start` against the same path can bind cleanly.
    /// Idempotent: a second call is a no-op.
    pub fn stop(&mut self) {
        if self.stopped {
            return;
        }
        let socket = self.socket.to_str().expect("socket path should be utf-8");
        let _ = self.run(&["--socket", socket, "stop"]);
        wait_for_socket_gone(&self.socket, Duration::from_secs(5));
        self.stopped = true;
    }

    pub fn current_dir(&self) -> &Path {
        &self.current_dir
    }

    pub fn config_path(&self) -> &Path {
        &self.config
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket
    }
}

impl Drop for StartedDaemon {
    fn drop(&mut self) {
        self.stop();
    }
}

pub struct DaemonLogs {
    pub lines: Vec<LogLine>,
    pub total_count: Option<usize>,
    pub has_more: Option<bool>,
}

/// Send `ApiRequest::GetLogs` over the raw daemon socket and return the
/// response as-is, without assuming it's the `Logs` variant. Callers that
/// expect an error response (e.g. a rejected query) need this instead of
/// [`get_logs`].
pub fn get_logs_response(
    socket: &Path,
    project: Option<&str>,
    name: &str,
    offset: Option<usize>,
    limit: Option<usize>,
    search: Option<&str>,
) -> ApiResponse {
    get_logs_response_with(socket, project, name, offset, limit, search, None)
}

/// Like [`get_logs_response`], with the field that leaves silenced lines out.
pub fn get_logs_response_with(
    socket: &Path,
    project: Option<&str>,
    name: &str,
    offset: Option<usize>,
    limit: Option<usize>,
    search: Option<&str>,
    exclude_silenced: Option<bool>,
) -> ApiResponse {
    let request = ApiRequest::GetLogs {
        name: name.to_string(),
        project: project.map(str::to_string),
        lines: None,
        offset,
        limit,
        search: search.map(str::to_string),
        exclude_silenced,
    };
    let payload = serde_json::to_string(&request).expect("serialize ApiRequest");
    send_raw_lines(socket, &[&payload])
        .pop()
        .expect("one response per request")
}

/// What a daemon answered to a read by number.
pub struct NumberedReply {
    pub lines: Vec<NumberedLine>,
    pub store_token: Option<String>,
    pub skipped: Option<usize>,
    pub rows_before: Option<usize>,
    pub dropped: u64,
    pub scanned_to: Option<u64>,
}

impl NumberedReply {
    pub fn numbers(&self) -> Vec<u64> {
        self.lines.iter().map(|l| l.number).collect()
    }

    pub fn contents(&self) -> Vec<&str> {
        self.lines.iter().map(|l| l.line.content.as_str()).collect()
    }
}

/// Send `ApiRequest::GetLogsByNumber` and return the response as-is.
pub fn get_logs_by_number_response(
    socket: &Path,
    form: NumberedForm,
    name: &str,
    after: Option<u64>,
    before: Option<u64>,
    limit: usize,
) -> ApiResponse {
    get_logs_by_number_response_with(socket, form, name, after, before, limit, None)
}

/// Like [`get_logs_by_number_response`], with the field that leaves silenced lines out.
pub fn get_logs_by_number_response_with(
    socket: &Path,
    form: NumberedForm,
    name: &str,
    after: Option<u64>,
    before: Option<u64>,
    limit: usize,
    exclude_silenced: Option<bool>,
) -> ApiResponse {
    let request = ApiRequest::GetLogsByNumber {
        form,
        name: name.to_string(),
        after,
        before,
        limit,
        exclude_silenced,
    };
    let payload = serde_json::to_string(&request).expect("serialize ApiRequest");
    send_raw_lines(socket, &[&payload])
        .pop()
        .expect("one response per request")
}

/// Send a read by number and expect a numbered reply.
pub fn get_logs_by_number(
    socket: &Path,
    form: NumberedForm,
    name: &str,
    after: Option<u64>,
    before: Option<u64>,
    limit: usize,
) -> NumberedReply {
    get_logs_by_number_with(socket, form, name, after, before, limit, None)
}

/// Like [`get_logs_by_number`], with the field that leaves silenced lines out.
pub fn get_logs_by_number_with(
    socket: &Path,
    form: NumberedForm,
    name: &str,
    after: Option<u64>,
    before: Option<u64>,
    limit: usize,
    exclude_silenced: Option<bool>,
) -> NumberedReply {
    match get_logs_by_number_response_with(
        socket,
        form,
        name,
        after,
        before,
        limit,
        exclude_silenced,
    ) {
        ApiResponse::NumberedLogs {
            lines,
            store_token,
            skipped,
            rows_before,
            dropped,
            scanned_to,
        } => NumberedReply {
            lines,
            store_token,
            skipped,
            rows_before,
            dropped,
            scanned_to,
        },
        other => panic!("expected ApiResponse::NumberedLogs, got {other:?}"),
    }
}

/// Follow from `after` every 50ms until a line whose content contains `needle` shows up, and
/// return every line read since `after`. Panics with what it saw when `timeout` elapses first.
pub fn follow_until(
    socket: &Path,
    after: Option<u64>,
    needle: &str,
    timeout: Duration,
) -> Vec<NumberedLine> {
    let deadline = Instant::now() + timeout;
    let mut cursor = after;
    let mut seen: Vec<NumberedLine> = Vec::new();
    loop {
        let reply = get_logs_by_number(socket, NumberedForm::Follow, "*", cursor, None, 1000);
        if let Some(last) = reply.lines.last() {
            cursor = Some(last.number);
        }
        seen.extend(reply.lines);
        if seen.iter().any(|l| l.line.content.contains(needle)) {
            return seen;
        }
        if Instant::now() >= deadline {
            let contents: Vec<&str> = seen.iter().map(|l| l.line.content.as_str()).collect();
            panic!("timed out waiting for a line containing {needle:?}; saw {contents:?}");
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Send raw JSON lines over one connection and return one parsed reply per line.
///
/// A line is written only after the previous reply arrived, so a reply is never mistaken for
/// another line's.
///
/// Raw text lets a test send a request type the protocol no longer defines.
pub fn send_raw_lines(socket: &Path, lines: &[&str]) -> Vec<ApiResponse> {
    let mut stream = UnixStream::connect(socket).expect("connect daemon socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    let mut reader = BufReader::new(stream.try_clone().expect("clone daemon stream"));
    let mut replies = Vec::with_capacity(lines.len());
    for line in lines {
        let mut payload = (*line).to_string();
        payload.push('\n');
        stream
            .write_all(payload.as_bytes())
            .unwrap_or_else(|e| panic!("write request {line}: {e}"));
        let mut response = String::new();
        let n = reader
            .read_line(&mut response)
            .unwrap_or_else(|e| panic!("read daemon response to {line}: {e}"));
        assert!(
            n > 0,
            "daemon closed the connection before answering {line}"
        );
        let trimmed = response.trim_end_matches('\n');
        replies.push(
            serde_json::from_str(trimmed)
                .unwrap_or_else(|e| panic!("parse ApiResponse failed ({e}): {trimmed}")),
        );
    }
    replies
}

/// Assert that the daemon at `socket` rejects the removed `subscribe` and `subscribe_logs`
/// request types with an unknown-variant error, and that the same connection then answers
/// `status`.
///
/// The rejection happens when the request line is parsed, before the daemon phase matters. So one
/// check covers starting, reloading, and `load_error`.
pub fn assert_subscribe_requests_are_rejected(socket: &Path) {
    let replies = send_raw_lines(
        socket,
        &[
            r#"{"type":"subscribe"}"#,
            r#"{"type":"subscribe_logs","name":"d"}"#,
            r#"{"type":"status"}"#,
        ],
    );
    assert_eq!(replies.len(), 3);
    for (reply, request_type) in replies.iter().zip(["subscribe", "subscribe_logs"]) {
        match reply {
            ApiResponse::Error { message } => assert!(
                is_unknown_request_error(message, request_type),
                "`{request_type}` should be an unknown request type: {message}"
            ),
            other => panic!("`{request_type}` should be rejected, got {other:?}"),
        }
    }
    assert!(
        matches!(replies[2], ApiResponse::Status { .. }),
        "the connection should still answer status after a rejected request: {:?}",
        replies[2]
    );
}

pub fn get_logs(
    socket: &Path,
    project: Option<&str>,
    name: &str,
    offset: Option<usize>,
    limit: Option<usize>,
    search: Option<&str>,
) -> DaemonLogs {
    get_logs_with(socket, project, name, offset, limit, search, None)
}

/// Like [`get_logs`], with the field that leaves silenced lines out.
pub fn get_logs_with(
    socket: &Path,
    project: Option<&str>,
    name: &str,
    offset: Option<usize>,
    limit: Option<usize>,
    search: Option<&str>,
    exclude_silenced: Option<bool>,
) -> DaemonLogs {
    match get_logs_response_with(
        socket,
        project,
        name,
        offset,
        limit,
        search,
        exclude_silenced,
    ) {
        ApiResponse::Logs {
            lines,
            total_count,
            has_more,
            ..
        } => DaemonLogs {
            lines,
            total_count,
            has_more,
        },
        other => panic!("expected ApiResponse::Logs, got {other:?}"),
    }
}

/// Poll `get_logs` every 50ms until at least `min_count` lines matching
/// `search` are seen, returning those lines. Panics with the last-observed
/// lines if `timeout` elapses first.
pub fn await_log_lines(
    socket: &Path,
    project: Option<&str>,
    name: &str,
    search: &str,
    min_count: usize,
    timeout: Duration,
) -> Vec<LogLine> {
    let deadline = Instant::now() + timeout;
    loop {
        let logs = get_logs(socket, project, name, None, Some(1024), Some(search));
        let count = logs.total_count.unwrap_or(logs.lines.len());
        if count >= min_count {
            return logs.lines;
        }
        if Instant::now() >= deadline {
            let observed: Vec<String> = logs
                .lines
                .iter()
                .map(|l| {
                    format!(
                        "[{:?}/{:?}] {}: {}",
                        l.source, l.output_kind, l.process, l.content
                    )
                })
                .collect();
            panic!(
                "timed out waiting for {min_count} `{name}` log lines matching {search:?}; last observed {count} within {timeout:?}\nlines:\n{}",
                observed.join("\n")
            );
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Whether the volume of `dir` takes two letter cases of a name for one file. A `false` is written
/// past the test harness's capture, so that a skipped test shows in the output.
#[allow(dead_code)]
pub fn volume_ignores_case(dir: &Path) -> bool {
    use std::io::Write;

    let probe = tempfile::tempdir_in(dir).unwrap();
    std::fs::write(probe.path().join("probe"), "x").unwrap();
    let ignores = probe.path().join("PROBE").exists();

    if !ignores {
        let _ = writeln!(
            std::io::stderr(),
            "SKIPPED: the volume tells letter cases apart"
        );
    }

    ignores
}
