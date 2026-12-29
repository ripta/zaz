//! What `zaz` does about a daemon that runs and does not answer.
//!
//! Each test freezes a real daemon with SIGSTOP. The kernel still completes a connect to it, so a
//! client sees a daemon that accepts the request and never replies. A frozen process also keeps a
//! SIGTERM pending, as a daemon with a stuck main loop does.

use std::path::PathBuf;
use std::process::Output;
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use zaz_daemon::{DaemonLock, LockHolder};

mod support;

use support::{reap_daemons, run_bounded, signal, stderr_string, stdout_string, zaz_command};

const IDLE: &str = "[[group]]\nname = \"g\"\npatterns = [\"**/*.nonexistent\"]\n\n\
                    [[group.task]]\nname = \"noop\"\ncommand = \"true\"\n";

/// A service that ignores its stop signal, so its daemon takes the whole stop timeout to exit.
const SLOW_STOP: &str = "[[group]]\nname = \"g\"\npatterns = [\"**/*.nonexistent\"]\n\n\
                         [[group.service]]\nname = \"stubborn\"\nstop_timeout = \"4s\"\n\
                         command = \"trap '' TERM; touch up; while :; do sleep 0.1; done\"\n";

/// A scratch project with a running daemon.
struct Running {
    temp: TempDir,
    pid: u32,
}

impl Running {
    fn start(config: &str) -> Self {
        let mut project = Self {
            temp: TempDir::new().unwrap(),
            pid: 0,
        };
        std::fs::write(project.path("zaz.toml"), config).unwrap();

        let output = project.run(&["start"]);
        assert!(output.status.success(), "{}", stderr_string(&output));
        project.pid = LockHolder::read(&project.socket()).expect("a holder").pid;
        project
    }

    fn path(&self, name: &str) -> PathBuf {
        self.temp.path().join(name)
    }

    fn socket(&self) -> PathBuf {
        self.path("d.sock")
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut command = zaz_command();
        command
            .current_dir(self.temp.path())
            .arg("--config")
            .arg(self.path("zaz.toml"))
            .arg("--socket")
            .arg(self.socket())
            .arg("--log-file")
            .arg(self.path("zaz.log"))
            .args(args);
        run_bounded(&mut command)
    }

    fn holder(&self) -> Option<u32> {
        DaemonLock::is_held(&self.socket())
            .then(|| LockHolder::read(&self.socket()).expect("a holder").pid)
    }

    fn freeze(&self) {
        signal("-STOP", self.pid);
    }

    fn thaw(&self) {
        signal("-CONT", self.pid);
    }

    /// Wait for the daemon to exit once it has been thawed.
    fn exits(&self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.holder() == Some(self.pid) {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(25));
        }

        true
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if self.holder() == Some(self.pid) {
            self.thaw();
        }
        reap_daemons(self.temp.path());
    }
}

/// Catches a stop that waits forever, one that does not say which process is stuck, one that sends
/// no SIGTERM, and one that kills the daemon and so leaves its services running.
#[test]
fn stop_and_restart_give_up_on_a_hung_daemon_and_name_it() {
    for command in ["stop", "restart"] {
        let project = Running::start(IDLE);
        project.freeze();

        let output = project.run(&[command, "--wait-timeout", "1"]);
        let stderr = stderr_string(&output);

        let pid = project.pid;
        assert_eq!(output.status.code(), Some(1), "{command}: {stderr}");
        for expected in [
            format!("the daemon (pid {pid}) did not answer within 0.5s; sent it SIGTERM"),
            format!(
                "the daemon (pid {pid}) is running, but did not answer a request to stop within 1s"
            ),
            format!("hint: if it does not recover, end it with `kill -9 {pid}`"),
        ] {
            assert!(
                stderr.contains(&expected),
                "{command}: {expected}: {stderr}"
            );
        }
        assert_eq!(
            stderr.contains("no new daemon was started"),
            command == "restart",
            "{stderr}"
        );
        assert_eq!(project.holder(), Some(pid), "{command}: {stderr}");

        project.thaw();
        assert!(project.exits(), "{command}: a thawed daemon still stops");
    }
}

/// Catches a stop that fails once its SIGTERM has worked, since the daemon may exit without
/// answering the request.
#[test]
fn a_stop_succeeds_when_the_daemon_recovers_after_the_signal() {
    let project = Running::start(IDLE);
    project.freeze();

    let output = thread::scope(|scope| {
        let stop = scope.spawn(|| project.run(&["stop", "--wait-timeout", "8"]));
        thread::sleep(Duration::from_secs(5));
        project.thaw();
        stop.join().unwrap()
    });
    let stderr = stderr_string(&output);

    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("sent it SIGTERM"), "{stderr}");
    assert_eq!(stdout_string(&output), "shutting down\n");
    assert_eq!(project.holder(), None);
}

/// Catches a chosen limit that the daemon's stop budget extends, and a signal or a `kill -9` hint for
/// a daemon that is stopping as it should.
#[test]
fn a_chosen_wait_ends_before_a_slow_service_has_stopped() {
    let project = Running::start(SLOW_STOP);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !project.path("up").exists() {
        assert!(Instant::now() < deadline, "the service never started");
        thread::sleep(Duration::from_millis(25));
    }

    let output = project.run(&["stop", "--wait-timeout", "1s"]);
    let stderr = stderr_string(&output);

    let expected = format!(
        "the daemon (pid {}) is still running 1s after it was asked to stop",
        project.pid
    );
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains(&expected), "{stderr}");
    assert!(stderr.contains("a longer --wait-timeout"), "{stderr}");
    assert!(!stderr.contains("SIGTERM"), "{stderr}");
    assert!(!stderr.contains("kill -9"), "{stderr}");
    assert!(project.exits(), "the daemon goes on stopping");
}

/// Catches a start that blames a daemon which does not exist, and one that launches a daemon over a
/// held lock.
#[test]
fn start_names_a_daemon_that_does_not_answer() {
    let project = Running::start(IDLE);
    let launched = || {
        std::fs::read_to_string(project.path("zaz.daemon-output.log"))
            .unwrap()
            .matches("starting daemon")
            .count()
    };
    let before = launched();
    project.freeze();

    let output = project.run(&["start"]);
    let stderr = stderr_string(&output);

    let expected = format!(
        "the daemon (pid {}) is running, but did not answer a status request within 10s",
        project.pid
    );
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains(&expected), "{stderr}");
    assert!(!stderr.contains("another daemon"), "{stderr}");
    assert_eq!(launched(), before, "{stderr}");
    assert_eq!(project.holder(), Some(project.pid), "{stderr}");
}
