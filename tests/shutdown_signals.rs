//! End-to-end coverage for the signals that shut zaz down.
//!
//! Each test runs the real binary in the foreground, signals it, and checks what became of the
//! processes it had started. A process that zaz leaves behind outlives the daemon with no owner,
//! so the tests read each child's pid from a file the child writes.
//!
//! The last tests cover what a shutdown leaves for whoever investigates it later: the lines in
//! the daemon's log, and the run record a daemon that was killed outright leaves behind.

mod support;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use support::zaz_bin;
use tempfile::TempDir;

struct Project {
    temp: TempDir,
}

impl Project {
    fn new(config: &str) -> Self {
        let temp = TempDir::new().unwrap();
        let project = Self { temp };
        let config = config.replace("{dir}", &project.path().display().to_string());
        std::fs::write(project.path().join("zaz.toml"), config).unwrap();

        project
    }

    fn path(&self) -> PathBuf {
        self.temp.path().canonicalize().unwrap()
    }

    fn spawn(&self, subcommand: &[&str]) -> Child {
        self.command(subcommand)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn zaz")
    }

    /// Spawn with stdout and stderr appended to `log`, as a launched daemon has them.
    fn spawn_logging(&self, subcommand: &[&str], log: &Path) -> Child {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
            .unwrap();

        self.command(subcommand)
            .stdout(file.try_clone().unwrap())
            .stderr(file)
            .spawn()
            .expect("spawn zaz")
    }

    /// The run records the daemons of this project have left.
    fn run_records(&self) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(self.path().join("state/zaz/runs")) else {
            return Vec::new();
        };

        entries.map(|entry| entry.unwrap().path()).collect()
    }

    fn command(&self, subcommand: &[&str]) -> Command {
        let mut command = Command::new(zaz_bin());
        command
            .arg("--config")
            .arg(self.path().join("zaz.toml"))
            .arg("--socket")
            .arg(self.path().join("z.sock"))
            .args(subcommand)
            .current_dir(self.path())
            .env("HOME", self.path())
            .env("XDG_STATE_HOME", self.path().join("state"))
            .stdin(Stdio::null());

        command
    }
}

fn wait_for_log(log: &Path, needle: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);

    loop {
        let text = std::fs::read_to_string(log).unwrap_or_default();
        if let Some(line) = text.lines().find(|line| line.contains(needle)) {
            return line.to_string();
        }
        assert!(
            Instant::now() < deadline,
            "{needle:?} never appeared in the log:\n{text}"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn wait_for_pid(path: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);

    loop {
        if let Ok(text) = std::fs::read_to_string(path) {
            if !text.trim().is_empty() {
                return text.trim().to_string();
            }
        }
        assert!(
            Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn signal(target: &str, name: &str) {
    let status = Command::new("kill")
        .arg(format!("-{name}"))
        .arg(target)
        .status()
        .unwrap();
    assert!(status.success());
}

fn is_alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// Kill a process a failed assertion would otherwise leave running.
struct Reap(String);

impl Drop for Reap {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .args(["-KILL", &self.0])
            .stderr(Stdio::null())
            .status();
    }
}

fn wait_exit(mut child: Child, timeout: Duration) -> ExitStatus {
    let deadline = Instant::now() + timeout;

    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("zaz did not exit within {timeout:?}");
        }
        thread::sleep(Duration::from_millis(25));
    }
}

/// A service with no PTY and a stop hook. Nothing but the daemon's own shutdown stops it, since
/// no hangup reaches it when the daemon dies.
const SERVICE_CONFIG: &str = r#"
[[group]]
name = "app"
patterns = ["*.never-matches"]

[[group.service]]
name = "svc"
command = "echo $$ > '{dir}/svc.pid'; exec sleep 600"
no_pty = true
stop_command = "touch '{dir}/stop-ran'; kill -TERM $(cat '{dir}/svc.pid')"
"#;

fn assert_daemon_shuts_down_on(name: &str) {
    let project = Project::new(SERVICE_CONFIG);
    let daemon = project.spawn(&["daemon", "--quiet"]);
    let pid = wait_for_pid(&project.path().join("svc.pid"));
    let _reap = Reap(pid.clone());

    signal(&daemon.id().to_string(), name);
    let status = wait_exit(daemon, Duration::from_secs(20));

    assert_eq!(status.code(), Some(0), "the daemon died of the signal");
    assert!(
        project.path().join("stop-ran").exists(),
        "the stop hook never ran"
    );
    assert!(!is_alive(&pid), "service {pid} was left running");
}

#[test]
fn daemon_stops_its_services_on_sigterm() {
    assert_daemon_shuts_down_on("TERM");
}

#[test]
fn daemon_stops_its_services_on_sighup() {
    assert_daemon_shuts_down_on("HUP");
}

const TASK_CONFIG: &str = r#"
[[group]]
name = "app"
patterns = ["*.never-matches"]

[[group.task]]
name = "slow"
command = "echo $$ > '{dir}/task.pid'; exec sleep 600"
"#;

fn assert_task_run_stops_on(name: &str, exit_code: i32) {
    let project = Project::new(TASK_CONFIG);
    let run = project.spawn(&["task"]);
    let pid = wait_for_pid(&project.path().join("task.pid"));
    let _reap = Reap(pid.clone());

    signal(&run.id().to_string(), name);
    let status = wait_exit(run, Duration::from_secs(20));

    assert_eq!(
        status.code(),
        Some(exit_code),
        "zaz task did not report the signal"
    );
    assert!(!is_alive(&pid), "task {pid} was left running");
}

#[test]
fn task_run_stops_its_tasks_on_sigterm() {
    assert_task_run_stops_on("TERM", 143);
}

#[test]
fn task_run_stops_its_tasks_on_sighup() {
    assert_task_run_stops_on("HUP", 129);
}

/// A service with no PTY and no stop hook, so the only group it ever has is its own.
const PLAIN_SERVICE_CONFIG: &str = r#"
[[group]]
name = "app"
patterns = ["*.never-matches"]

[[group.service]]
name = "svc"
command = "echo $$ > '{dir}/svc.pid'; exec sleep 600"
no_pty = true
"#;

/// The log is shared by every daemon on the machine, so each line has to name its process, and
/// a shutdown has to say what caused it and whether anything outlived it.
#[test]
fn daemon_log_names_its_process_and_why_it_shut_down() {
    let project = Project::new(PLAIN_SERVICE_CONFIG);
    let log = project.path().join("zaz.log");
    let daemon = project.spawn_logging(&["daemon", "--quiet"], &log);
    let daemon_pid = daemon.id();
    let pid = wait_for_pid(&project.path().join("svc.pid"));
    let _reap = Reap(pid.clone());

    signal(&daemon_pid.to_string(), "TERM");
    wait_exit(daemon, Duration::from_secs(20));

    let text = std::fs::read_to_string(&log).unwrap();
    let prefix = format!("[{daemon_pid}] ");
    for line in text.lines() {
        assert!(line.starts_with(&prefix), "no pid on {line:?}");
    }

    let line_with = |needle: &str| {
        text.lines()
            .find(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} is not in the log:\n{text}"))
    };

    assert!(line_with("starting daemon").contains(&format!("pid={daemon_pid}")));
    assert!(line_with("spawned process group").contains(&format!("pgid={pid}")));
    assert!(line_with("shutting down: received a signal").contains("SIGTERM"));
    assert!(line_with("service stopped").contains("service=svc"));
    line_with("every process group this daemon spawned is gone");
    line_with("shutdown complete");

    assert_eq!(
        project.run_records(),
        Vec::<PathBuf>::new(),
        "a clean shutdown left its run record behind"
    );
}

/// A daemon that is killed outright logs nothing and stops nothing. Its run record is the only
/// trace, and the next daemon on the socket reports it without touching what it names.
#[test]
fn a_killed_daemon_is_reported_by_the_next_one() {
    let project = Project::new(PLAIN_SERVICE_CONFIG);
    let pid_file = project.path().join("svc.pid");
    let first = project.spawn(&["daemon", "--quiet"]);
    let first_pid = first.id();
    let orphan = wait_for_pid(&pid_file);
    let _reap_orphan = Reap(orphan.clone());

    signal(&first_pid.to_string(), "KILL");
    wait_exit(first, Duration::from_secs(5));

    let records = project.run_records();
    assert_eq!(records.len(), 1, "the killed daemon left no run record");
    let left = std::fs::read_to_string(&records[0]).unwrap();
    assert!(
        left.contains(&format!("\"pgid\": {orphan}")),
        "the record does not name the service's group:\n{left}"
    );

    std::fs::remove_file(&pid_file).unwrap();
    let log = project.path().join("second.log");
    let second = project.spawn_logging(&["daemon", "--quiet"], &log);
    let _reap_second = Reap(second.id().to_string());

    let unclean = wait_for_log(&log, "did not shut down cleanly");
    assert!(unclean.contains(&format!("previous_pid={first_pid}")));

    let survivor = wait_for_log(&log, "from the previous run is still alive");
    assert!(survivor.contains(&format!("pgid={orphan}")), "{survivor}");
    assert!(survivor.contains("app/svc"), "{survivor}");

    let replacement = wait_for_pid(&pid_file);
    let _reap_replacement = Reap(replacement.clone());
    assert!(is_alive(&orphan), "the report signalled the orphan");

    signal(&second.id().to_string(), "TERM");
    wait_exit(second, Duration::from_secs(20));

    assert!(
        !is_alive(&replacement),
        "the second daemon left its service"
    );
    assert_eq!(
        project.run_records(),
        Vec::<PathBuf>::new(),
        "the second daemon's clean shutdown left a run record"
    );
}

/// Tasks spawn through a different path than services. Catches a task whose group never
/// reaches the record, which would hide the processes a killed daemon most often leaves.
#[test]
fn a_running_task_is_in_the_run_record() {
    let project = Project::new(TASK_CONFIG);
    let log = project.path().join("zaz.log");
    let daemon = project.spawn_logging(&["daemon", "--quiet"], &log);
    let task = wait_for_pid(&project.path().join("task.pid"));
    let _reap = Reap(task.clone());

    let spawned = wait_for_log(&log, "spawned process group");
    assert!(spawned.contains(&format!("pgid={task}")), "{spawned}");

    signal(&daemon.id().to_string(), "KILL");
    wait_exit(daemon, Duration::from_secs(5));

    let records = project.run_records();
    assert_eq!(records.len(), 1, "the killed daemon left no run record");
    let left = std::fs::read_to_string(&records[0]).unwrap();
    assert!(left.contains(&format!("\"pgid\": {task}")), "{left}");
    assert!(left.contains("app/slow"), "{left}");
}
