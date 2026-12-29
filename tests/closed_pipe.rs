//! `zaz` with nobody reading its output.
//!
//! Each case hands a real `zaz` process a pipe whose read end is already closed, so its first write
//! fails every time. A command finishes its work and exits with its own status. A write that fails
//! for any other reason is reported.

use std::io::{BufRead, BufReader, ErrorKind, PipeReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use zaz_daemon::{DaemonLock, LockHolder};

mod support;

use support::{reap_daemons, signal, stderr_string, stdout_string, zaz_bin, zaz_command};

const BOUND: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Closed {
    Stdout,
    Stderr,
    Both,
}

const EVERY: [Closed; 3] = [Closed::Stdout, Closed::Stderr, Closed::Both];

impl Closed {
    fn apply(self, command: &mut Command) {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());

        if self != Closed::Stderr {
            command.stdout(closed_pipe());
        }
        if self != Closed::Stdout {
            command.stderr(closed_pipe());
        }
    }
}

/// The write end of a pipe with no reader left.
///
/// A test on another thread may fork between the creation of the pipe and the close of its read
/// end, which keeps that end open for a while. The probe write rules that out.
fn closed_pipe() -> Stdio {
    loop {
        let (reader, mut writer) = std::io::pipe().expect("make a pipe");
        drop(reader);

        match writer.write(b"x") {
            Err(e) if e.kind() == ErrorKind::BrokenPipe => return writer.into(),
            _ => thread::yield_now(),
        }
    }
}

struct Project {
    temp: TempDir,
    dir: PathBuf,
    socket: PathBuf,
}

impl Project {
    fn new(config: &str) -> Self {
        let temp = TempDir::new().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        std::fs::create_dir(dir.join(".zaz")).unwrap();
        std::fs::write(dir.join("zaz.toml"), config).unwrap();

        let socket = dir.join(".zaz/daemon.sock");

        Self { temp, dir, socket }
    }

    /// A `zaz` command in this project. The socket and the log files stay inside it.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = zaz_command();
        command
            .current_dir(&self.dir)
            .arg("--socket")
            .arg(&self.socket)
            .arg("--config")
            .arg(self.dir.join("zaz.toml"))
            .args(args);

        command
    }

    /// The same, with `--log-file` for the commands that launch a daemon.
    fn launching(&self, args: &[&str]) -> Command {
        let mut command = self.command(&["--log-file"]);
        command.arg(self.dir.join("zaz.log")).args(args);

        command
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut command = self.command(args);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());

        finish(&mut command)
    }

    fn start(&self) {
        let mut command = self.launching(&["start"]);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let output = finish(&mut command);

        assert_eq!(output.status.code(), Some(0), "{}", stderr_string(&output));
    }

    fn daemon_pid(&self) -> u32 {
        assert!(DaemonLock::is_held(&self.socket), "no daemon is running");

        LockHolder::read(&self.socket)
            .expect("the daemon names itself")
            .pid
    }

    fn assert_running(&self) {
        let output = self.run(&["status"]);

        assert_eq!(
            output.status.code(),
            Some(0),
            "stdout: {}\nstderr: {}",
            stdout_string(&output),
            stderr_string(&output)
        );
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        reap_daemons(self.temp.path());
    }
}

/// Run `command` to its end with the streams it already has, and fail rather than hang.
fn finish(command: &mut Command) -> Output {
    command.stdin(Stdio::null());
    wait_bounded(command.spawn().expect("run zaz"))
}

fn wait_bounded(child: Child) -> Output {
    let pid = child.id();
    let (done, output) = mpsc::channel();
    thread::spawn(move || done.send(child.wait_with_output()));

    match output.recv_timeout(BOUND) {
        Ok(output) => output.expect("wait for zaz"),
        Err(_) => {
            signal("-KILL", pid);
            panic!("zaz did not exit within {BOUND:?}");
        }
    }
}

/// What is wrong with a run of a command whose output nobody read, if anything.
fn complaint(closed: Closed, expected: i32, output: &Output) -> Option<String> {
    // The stream that is still read must hold no trace of the closed one.
    let heard = match closed {
        Closed::Stdout => stderr_string(output),
        Closed::Stderr => stdout_string(output),
        Closed::Both => String::new(),
    };
    let noisy = ["panicked", "Broken pipe", "tracing-subscriber"]
        .iter()
        .any(|text| heard.contains(text));

    (output.status.code() != Some(expected) || noisy).then(|| {
        format!(
            "{closed:?} closed: expected exit {expected}, got {}: {heard}",
            output.status
        )
    })
}

fn assert_quiet(mut command: impl FnMut() -> Command, cases: &mut Vec<String>, expected: i32) {
    for closed in EVERY {
        let mut command = command();
        closed.apply(&mut command);
        let output = finish(&mut command);

        if let Some(complaint) = complaint(closed, expected, &output) {
            let args: Vec<_> = command.get_args().collect();
            cases.push(format!("{args:?}\n    {complaint}"));
        }
    }
}

const VALID: &str = "[[group]]\nname = \"app\"\n\n[[group.task]]\ncommand = \"true\"\n";
const INVALID: &str = "[[group]]\nname = \"app\"\nenv_flie = \".env\"\n";

const SERVICE: &str = "[[group]]\nname = \"app\"\n\n\
                       [[group.service]]\nname = \"svc\"\n\
                       command = \"echo $$ > svc.pid; exec sleep 600\"\n";

#[test]
fn commands_without_a_daemon_keep_their_status() {
    let valid = Project::new(VALID);
    let invalid = Project::new(INVALID);
    let mut failures = Vec::new();

    let cases: &[(&Project, &[&str], i32)] = &[
        (&valid, &["completions", "bash"], 0),
        (&valid, &["completions", "zsh"], 0),
        (&valid, &["completions", "fish"], 0),
        (&valid, &["completions", "elvish"], 0),
        (&valid, &["completions", "powershell"], 0),
        (&valid, &["man"], 0),
        (&valid, &["man", "start"], 0),
        (&valid, &["list-default-ignores"], 0),
        (&valid, &["--help"], 0),
        (&valid, &["--version"], 0),
        (&valid, &["check"], 0),
        (&valid, &["check", "--json"], 0),
        (&invalid, &["check"], 1),
        (&invalid, &["check", "--json"], 1),
        (&valid, &["status"], 3),
        (&valid, &["show-env"], 3),
        (&valid, &["stop"], 0),
        (&valid, &["reload"], 1),
        (&valid, &["restart-group", "--all"], 1),
        (&valid, &["restart-process", "app", "true"], 1),
    ];

    for (project, args, expected) in cases {
        assert_quiet(|| project.command(args), &mut failures, *expected);
    }

    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn commands_with_a_daemon_keep_their_status() {
    let project = Project::new(SERVICE);
    project.start();
    let mut failures = Vec::new();

    let cases: &[&[&str]] = &[
        &["status"],
        &["show-env"],
        &["reload"],
        &["restart-group", "app"],
        &["restart-group", "--all"],
        &["restart-process", "app", "svc"],
    ];

    for args in cases {
        assert_quiet(|| project.command(args), &mut failures, 0);
    }
    assert_quiet(|| project.launching(&["start"]), &mut failures, 0);

    assert!(failures.is_empty(), "{}", failures.join("\n"));
    project.assert_running();
}

#[test]
fn start_leaves_a_daemon_running() {
    for closed in EVERY {
        let project = Project::new(SERVICE);
        let mut command = project.launching(&["start"]);
        closed.apply(&mut command);
        let output = finish(&mut command);

        assert_eq!(complaint(closed, 0, &output), None);
        project.assert_running();
    }
}

#[test]
fn restart_leaves_a_new_daemon_running() {
    for closed in EVERY {
        let project = Project::new(SERVICE);
        project.start();
        let old = project.daemon_pid();

        let mut command = project.launching(&["restart"]);
        closed.apply(&mut command);
        let output = finish(&mut command);

        assert_eq!(complaint(closed, 0, &output), None);
        project.assert_running();
        assert_ne!(project.daemon_pid(), old, "{closed:?} closed");
    }
}

#[test]
fn stop_returns_once_the_daemon_is_gone() {
    for closed in EVERY {
        let project = Project::new(SERVICE);
        project.start();

        let mut command = project.command(&["stop"]);
        closed.apply(&mut command);
        let output = finish(&mut command);
        let held = DaemonLock::is_held(&project.socket);

        assert_eq!(complaint(closed, 0, &output), None);
        assert!(!held, "{closed:?} closed: the daemon is still there");
    }
}

fn is_alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .stderr(Stdio::null())
        .status()
        .expect("run kill")
        .success()
}

/// Read `reader` until a line holds `needle`, and hand the reader back.
fn read_until(reader: PipeReader, needle: &'static str) -> PipeReader {
    let (done, found) = mpsc::channel();
    thread::spawn(move || {
        let mut lines = BufReader::new(reader);
        let mut line = String::new();
        while lines.read_line(&mut line).expect("read the daemon") > 0 {
            if line.contains(needle) {
                let _ = done.send(lines.into_inner());
                return;
            }
            line.clear();
        }
    });

    found
        .recv_timeout(BOUND)
        .unwrap_or_else(|_| panic!("the daemon never logged {needle:?}"))
}

fn wait_for_running(project: &Project, daemon: &mut Child) {
    let deadline = Instant::now() + BOUND;
    loop {
        let pid_written = std::fs::read_to_string(project.dir.join("svc.pid"))
            .is_ok_and(|pid| pid.ends_with('\n'));
        if pid_written && project.run(&["status"]).status.code() == Some(0) {
            return;
        }

        if let Some(status) = daemon.try_wait().expect("poll the daemon") {
            panic!("the daemon ended early: {status}");
        }
        assert!(Instant::now() < deadline, "the daemon never became ready");
        thread::sleep(Duration::from_millis(25));
    }
}

/// The reader goes away while the daemon runs, and the daemon logs after that.
#[test]
fn a_running_daemon_outlives_the_reader_of_both_streams() {
    let project = Project::new(SERVICE);
    let (reader, writer) = std::io::pipe().unwrap();

    let mut command = project.command(&["run-daemon"]);
    command
        .stdin(Stdio::null())
        .stdout(writer.try_clone().unwrap())
        .stderr(writer);
    let mut daemon = command.spawn().expect("run the daemon");
    drop(command);

    let reader = read_until(reader, "watching for file changes");
    wait_for_running(&project, &mut daemon);
    let service = std::fs::read_to_string(project.dir.join("svc.pid")).unwrap();
    drop(reader);

    // A reload logs, and so does the shutdown.
    let reload = project.run(&["reload"]);
    assert_eq!(reload.status.code(), Some(0), "{}", stderr_string(&reload));
    project.assert_running();

    let stop = project.run(&["stop"]);
    assert_eq!(stop.status.code(), Some(0), "{}", stderr_string(&stop));
    assert_eq!(wait_bounded(daemon).status.code(), Some(0));
    assert!(!is_alive(service.trim()), "the service was left running");
}

#[test]
fn a_daemon_that_never_had_a_reader_serves_and_stops() {
    for closed in EVERY {
        let project = Project::new(SERVICE);
        let mut command = project.command(&["run-daemon"]);
        closed.apply(&mut command);
        command.stdin(Stdio::null());
        let mut daemon = command.spawn().expect("run the daemon");
        drop(command);

        // The stream that is still read is drained at the end. The daemon logs far less than a
        // pipe holds.
        wait_for_running(&project, &mut daemon);
        let service = std::fs::read_to_string(project.dir.join("svc.pid")).unwrap();

        signal("-TERM", daemon.id());
        let output = wait_bounded(daemon);

        assert_eq!(complaint(closed, 0, &output), None);
        assert!(!is_alive(service.trim()), "the service was left running");
    }
}

#[test]
fn run_tasks_finishes_with_its_own_status() {
    let task = |command: &str| {
        Project::new(&format!(
            "[[group]]\nname = \"app\"\n\n[[group.task]]\ncommand = \"{command}\"\n"
        ))
    };
    let passes = task("echo hello; touch ran");
    let fails = task("echo hello; exit 7");
    let mut failures = Vec::new();

    assert_quiet(|| passes.command(&["run-tasks"]), &mut failures, 0);
    assert_quiet(|| fails.command(&["run-tasks"]), &mut failures, 1);

    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(passes.dir.join("ran").exists());
}

/// `zaz mcp` exits 1 when its client stops reading. The log and the error that say so may have
/// nowhere to go either.
#[test]
fn mcp_exits_as_before_when_its_client_stops_reading() {
    const INITIALIZE: &str = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"#,
        r#""2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#,
        "\n"
    );
    let project = Project::new(VALID);

    for closed in [Closed::Stdout, Closed::Both] {
        let mut command = project.command(&["mcp"]);
        closed.apply(&mut command);
        command.stdin(Stdio::piped());
        let mut child = command.spawn().expect("run zaz mcp");
        drop(command);
        child
            .stdin
            .take()
            .unwrap()
            .write_all(INITIALIZE.as_bytes())
            .unwrap();
        let output = wait_bounded(child);

        assert_eq!(output.status.code(), Some(1), "{closed:?} closed");
        assert!(!stderr_string(&output).contains("panicked"));
    }
}

/// Run `zaz` with stdout on a file that may not grow, which fails each write with `EFBIG`.
fn run_with_full_stdout(project: &Project, args: &[&str]) -> Output {
    let zaz = project.command(args);

    let mut command = Command::new("sh");
    command
        .args(["-c", "trap '' XFSZ; ulimit -f 0; exec \"$0\" \"$@\" > out"])
        .arg(zaz_bin())
        .args(zaz.get_args())
        .current_dir(&project.dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in zaz.get_envs() {
        if let Some(value) = value {
            command.env(key, value);
        }
    }

    finish(&mut command)
}

#[test]
fn a_write_that_fails_for_another_reason_is_reported() {
    let project = Project::new(VALID);
    let cases: &[&[&str]] = &[
        &["completions", "bash"],
        &["man"],
        &["list-default-ignores"],
        &["check"],
        &["check", "--json"],
        &["status"],
        &["show-env"],
    ];
    let mut failures = Vec::new();

    for args in cases {
        let output = run_with_full_stdout(&project, args);
        let stderr = stderr_string(&output);

        if output.status.code() != Some(1)
            || !stderr.contains("Error: could not write to stdout: ")
            || stderr.contains("panicked")
        {
            failures.push(format!("{args:?}: {}: {stderr}", output.status));
        }
    }

    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A command that acts does so first, and then reports the output it lost.
#[cfg(target_os = "linux")]
#[test]
fn restart_on_a_full_device_restarts_and_reports() {
    let project = Project::new(SERVICE);
    project.start();
    let old = project.daemon_pid();

    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let mut command = project.launching(&["restart"]);
    command.stdout(full).stderr(Stdio::piped());
    let output = finish(&mut command);
    let stderr = stderr_string(&output);

    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("Error: could not write to stdout: "),
        "{stderr}"
    );
    project.assert_running();
    assert_ne!(project.daemon_pid(), old);
}
