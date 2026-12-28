//! End-to-end coverage for the signals that shut zaz down.
//!
//! Each test runs the real binary in the foreground, signals it, and checks what became of the
//! processes it had started. A process that zaz leaves behind outlives the daemon with no owner,
//! so the tests read each child's pid from a file the child writes.
//!
//! The last tests cover what a shutdown leaves for whoever investigates it later: the lines in
//! the daemon's log, and the crash record a daemon that was killed outright leaves behind.

mod support;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use support::zaz_command;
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

    /// The crash records the daemons of this project have left.
    fn run_records(&self) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(self.path().join("state/zaz/runs")) else {
            return Vec::new();
        };

        entries.map(|entry| entry.unwrap().path()).collect()
    }

    fn command(&self, subcommand: &[&str]) -> Command {
        let mut command = zaz_command();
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

/// Two groups. The second one's service ignores SIGTERM, so a reload that removes the group waits
/// out its whole stop timeout.
const STUBBORN_CONFIG: &str = r#"
[[group]]
name = "keep"
patterns = ["*.never-matches"]

[[group.service]]
name = "kept"
command = "echo $$ > '{dir}/kept.pid'; exec sleep 600"
no_pty = true

[[group]]
name = "stubborn"
patterns = ["*.never-matches"]

[[group.service]]
name = "stubborn"
command = "trap '' TERM; echo $$ > '{dir}/stubborn.pid'; while true; do sleep 1; done"
no_pty = true
stop_timeout = "30s"
"#;

const KEPT_ONLY_CONFIG: &str = r#"
[[group]]
name = "keep"
patterns = ["*.never-matches"]

[[group.service]]
name = "kept"
command = "echo $$ > '{dir}/kept.pid'; exec sleep 600"
no_pty = true
"#;

/// What tells the daemon to shut down.
enum Trigger {
    Sigterm,
    LostSupervisor,
}

/// Shut the daemon down while a reload waits on a stop, and check that it acts at once.
///
/// Catches a main loop that awaits the reload's apply inside one of its arms, so a signal or the
/// loss of the supervisor is not seen until the stop timeout ends the wait.
fn assert_shutdown_interrupts_a_reload(trigger: Trigger) {
    let project = Project::new(STUBBORN_CONFIG);
    let log = project.path().join("zaz.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .unwrap();

    let mut daemon = project
        .command(&["daemon", "--quiet", "--exit-when-stdin-closes"])
        .stdin(Stdio::piped())
        .stdout(file.try_clone().unwrap())
        .stderr(file)
        .spawn()
        .expect("spawn zaz");
    let _reap_daemon = Reap(daemon.id().to_string());
    let kept = wait_for_pid(&project.path().join("kept.pid"));
    let _reap_kept = Reap(kept.clone());
    let stubborn = wait_for_pid(&project.path().join("stubborn.pid"));
    let _reap_stubborn = Reap(stubborn.clone());

    let config = KEPT_ONLY_CONFIG.replace("{dir}", &project.path().display().to_string());
    std::fs::write(project.path().join("zaz.toml"), config).unwrap();
    let reload = project
        .command(&["reload"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn zaz reload");

    wait_for_log(&log, "stopping service name=stubborn");

    let needle = match trigger {
        Trigger::Sigterm => {
            signal(&daemon.id().to_string(), "TERM");
            "shutting down: received a signal"
        }
        Trigger::LostSupervisor => {
            drop(daemon.stdin.take());
            "shutting down: the supervisor that launched this daemon is gone"
        }
    };
    wait_for_log(&log, needle);

    let reply = reload.wait_with_output().unwrap();
    let reply = format!(
        "{}{}",
        String::from_utf8_lossy(&reply.stdout),
        String::from_utf8_lossy(&reply.stderr)
    );
    assert!(
        reply.contains("shutting down"),
        "the reload was not told the daemon is shutting down: {reply}"
    );

    signal(&stubborn, "KILL");
    let status = wait_exit(daemon, Duration::from_secs(20));

    assert_eq!(status.code(), Some(0), "the daemon did not exit cleanly");
    assert!(!is_alive(&kept), "service {kept} was left running");
}

#[test]
fn sigterm_interrupts_a_reload_waiting_on_a_stop() {
    assert_shutdown_interrupts_a_reload(Trigger::Sigterm);
}

#[test]
fn a_lost_supervisor_interrupts_a_reload_waiting_on_a_stop() {
    assert_shutdown_interrupts_a_reload(Trigger::LostSupervisor);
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
        "zaz run-tasks did not report the signal"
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

/// A task whose shell dies of SIGTERM while a process it started ignores the signal. The subshell
/// writes its pid only once the trap is in place.
const SURVIVOR_TASK_CONFIG: &str = r#"
[[group]]
name = "app"
patterns = ["*.never-matches"]

[[group.task]]
name = "slow"
command = "(trap '' TERM; exec sh -c 'echo $$ > {dir}/member.pid; exec sleep 60') & exec sleep 60"
"#;

/// `zaz run-tasks` escalates an interrupt by its own code, not the daemon's shutdown. Catches an
/// interrupt that forgets a task's group once its leader is gone, which leaves the survivor
/// running after `zaz run-tasks` has exited. The wait is the real grace period.
#[test]
fn task_run_kills_a_task_member_that_outlives_its_leader() {
    let project = Project::new(SURVIVOR_TASK_CONFIG);
    let run = project.spawn(&["task"]);
    let member = wait_for_pid(&project.path().join("member.pid"));
    let _reap = Reap(member.clone());

    signal(&run.id().to_string(), "TERM");
    let status = wait_exit(run, Duration::from_secs(20));

    assert_eq!(
        status.code(),
        Some(143),
        "zaz run-tasks did not report the signal"
    );
    assert!(!is_alive(&member), "task member {member} was left running");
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

/// A daemon that is killed outright logs nothing and stops nothing. Its crash record is the only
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
