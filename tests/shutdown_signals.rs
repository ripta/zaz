//! End-to-end coverage for the signals that shut zaz down.
//!
//! Each test runs the real binary in the foreground, signals it, and checks what became of the
//! processes it had started. A process that zaz leaves behind outlives the daemon with no owner,
//! so the tests read each child's pid from a file the child writes.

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
        Command::new(zaz_bin())
            .arg("--config")
            .arg(self.path().join("zaz.toml"))
            .arg("--socket")
            .arg(self.path().join("z.sock"))
            .args(subcommand)
            .current_dir(self.path())
            .env("HOME", self.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn zaz")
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
