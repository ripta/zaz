//! `zaz restart`, which checks the config, stops the running daemon, and starts a new one.
//!
//! Every command names its config and its socket, so none reaches a daemon outside the test. The one
//! test that leaves the socket to be derived gives zaz a home directory inside its project.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use tempfile::TempDir;
use zaz_daemon::{ApiRequest, ApiResponse, DaemonLock, DaemonState, LockHolder};

mod support;

use support::{own_uid, reap_daemons, run_bounded, stderr_string, stdout_string, zaz_command};

const WARNING: &str = "may still be stopping its services";
const NONE_RUNNING: &str = "no daemon is running";
const NOTHING_STARTED: &str = "no new daemon was started";

fn config_with_group(group: &str) -> String {
    format!(
        "[[group]]\nname = \"{group}\"\npatterns = [\"**/*.nonexistent\"]\n\n\
         [[group.task]]\nname = \"noop\"\ncommand = \"true\"\n"
    )
}

/// A scratch project with its own config and socket. Its daemons are stopped when it drops.
struct Project {
    temp: TempDir,
}

impl Project {
    fn new() -> Self {
        let project = Self {
            temp: TempDir::new().unwrap(),
        };
        project.write_config(&config_with_group("first"));
        project
    }

    fn dir(&self) -> &Path {
        self.temp.path()
    }

    fn config(&self) -> PathBuf {
        self.dir().join("zaz.toml")
    }

    fn socket(&self) -> PathBuf {
        self.dir().join("d.sock")
    }

    fn write_config(&self, text: &str) {
        std::fs::write(self.config(), text).unwrap();
    }

    fn run_from(&self, dir: &Path, flags: &[&str], args: &[&str]) -> Output {
        let mut command = zaz_command();
        command
            .current_dir(dir)
            .args(flags)
            .arg("--socket")
            .arg(self.socket())
            .arg("--log-file")
            .arg(self.dir().join("zaz.log"))
            .args(args);
        run_bounded(&mut command)
    }

    fn run(&self, args: &[&str]) -> Output {
        let config = self.config();
        self.run_from(self.dir(), &["--config", config.to_str().unwrap()], args)
    }

    /// Run a command that has to succeed.
    fn ok(&self, args: &[&str]) -> Output {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "{args:?}: {}{}",
            stdout_string(&output),
            stderr_string(&output)
        );
        output
    }

    /// The pid of the daemon holding the socket's lock.
    fn holder(&self) -> Option<u32> {
        if !DaemonLock::is_held(&self.socket()) {
            return None;
        }

        LockHolder::read(&self.socket()).map(|holder| holder.pid)
    }

    fn status(&self) -> String {
        stdout_string(&self.run(&["status"]))
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        reap_daemons(self.dir());
    }
}

/// What a fake daemon leaves beside its socket in place of a held lock.
#[derive(Debug, Clone, Copy)]
enum Lock {
    Missing,
    Stale,
    Unreadable,
}

#[derive(Debug, Clone, Copy)]
enum OnShutdown {
    /// Reply, then remove the socket a moment later, as a v2026.7.1 daemon does.
    RemoveSocket,
    /// Refuse, and keep serving.
    Refuse,
    /// Reply, and keep serving.
    KeepServing,
}

/// A daemon that takes no lock. It answers `Status` and `Shutdown`, and records what it is sent.
struct FakeDaemon {
    requests: Arc<Mutex<Vec<ApiRequest>>>,
    stop: Arc<AtomicBool>,
    server: Option<thread::JoinHandle<()>>,
}

impl FakeDaemon {
    fn serve(socket: &Path, lock: Lock, on_shutdown: OnShutdown) -> Self {
        let lock_path = DaemonLock::path_for_socket(socket);
        match lock {
            Lock::Missing => {}
            Lock::Stale => std::fs::write(&lock_path, "99999999").unwrap(),
            Lock::Unreadable => {
                std::fs::write(&lock_path, "").unwrap();
                let none = std::fs::Permissions::from_mode(0o000);
                std::fs::set_permissions(&lock_path, none).unwrap();
            }
        }

        let listener = UnixListener::bind(socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let socket = socket.to_path_buf();
        let (recorded, stopped) = (Arc::clone(&requests), Arc::clone(&stop));
        let server = thread::spawn(move || {
            while !stopped.load(Ordering::SeqCst) {
                let Ok((stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();

                let (socket, recorded) = (socket.clone(), Arc::clone(&recorded));
                let stopped = Arc::clone(&stopped);
                thread::spawn(move || {
                    answer(stream, &socket, on_shutdown, &recorded, &stopped);
                });
            }
        });

        Self {
            requests,
            stop,
            server: Some(server),
        }
    }

    fn shutdowns(&self) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| matches!(request, ApiRequest::Shutdown))
            .count()
    }

    fn requests(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}

fn answer(
    mut stream: UnixStream,
    socket: &Path,
    on_shutdown: OnShutdown,
    recorded: &Mutex<Vec<ApiRequest>>,
    stopped: &AtomicBool,
) {
    let reader = BufReader::new(stream.try_clone().unwrap());

    for line in reader.lines() {
        let Ok(line) = line else { return };
        let Ok(request) = serde_json::from_str::<ApiRequest>(&line) else {
            return;
        };
        recorded.lock().unwrap().push(request.clone());

        let response = match (&request, on_shutdown) {
            (ApiRequest::Status, _) => ApiResponse::Status {
                state: DaemonState::default(),
            },
            (ApiRequest::Shutdown, OnShutdown::Refuse) => ApiResponse::error("not now"),
            _ => ApiResponse::ok_with_message("shutting down"),
        };

        let mut bytes = serde_json::to_vec(&response).unwrap();
        bytes.push(b'\n');
        if stream.write_all(&bytes).is_err() {
            return;
        }

        if matches!(request, ApiRequest::Shutdown)
            && matches!(on_shutdown, OnShutdown::RemoveSocket)
        {
            // Long enough that a start which does not wait finds this daemon still serving.
            thread::sleep(Duration::from_millis(500));
            std::fs::remove_file(socket).unwrap();
            stopped.store(true, Ordering::SeqCst);
        }
    }
}

/// Catches a restart that keeps the old daemon, one that does not wait for it to exit, and one that
/// warns about a daemon which held its lock.
#[test]
fn restart_replaces_the_running_daemon() {
    let project = Project::new();
    project.ok(&["start"]);
    let old = project.holder().expect("a running daemon holds the lock");
    project.write_config(&config_with_group("second"));

    let output = project.ok(&["restart"]);

    let new = project.holder().expect("the new daemon holds the lock");
    assert_ne!(new, old);
    let stdout = stdout_string(&output);
    assert!(
        stdout.contains(&format!("daemon started (pid {new})")),
        "{stdout}"
    );
    assert!(!stderr_string(&output).contains(WARNING));
    assert!(project.status().contains("second"), "{}", project.status());
}

/// Catches a restart that resolves the config another way than `start` does.
#[test]
fn restart_finds_the_config_above_the_current_directory() {
    let project = Project::new();
    let nested = project.dir().join("a/b");
    std::fs::create_dir_all(&nested).unwrap();

    let output = project.run_from(&nested, &[], &["restart"]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr_string(&output));
    assert!(project.status().contains("first"), "{}", project.status());
}

/// Also catches a restart that prints the no-daemon block on its way to starting one.
#[test]
fn restart_starts_a_daemon_when_none_runs() {
    let project = Project::new();

    let output = project.ok(&["restart"]);

    let pid = project.holder().expect("the daemon holds the lock");
    let stdout = stdout_string(&output);
    assert!(
        stdout.ends_with(&format!("daemon started (pid {pid})\n")),
        "{stdout}"
    );
    assert!(!stdout.contains("no daemon running"), "{stdout}");
    assert_eq!(stderr_string(&output), "");
}

/// A v2026.7.1 daemon takes no lock, and removes its socket after it replies. Catches a restart
/// that does not warn, one that starts while that daemon still serves, and one whose new socket the
/// old daemon removes.
#[test]
fn restart_of_a_daemon_that_holds_no_lock_warns_and_replaces_it() {
    for lock in [Lock::Missing, Lock::Stale] {
        let project = Project::new();
        let fake = FakeDaemon::serve(&project.socket(), lock, OnShutdown::RemoveSocket);

        let output = project.run(&["restart"]);
        let stderr = stderr_string(&output);

        assert_eq!(output.status.code(), Some(0), "{lock:?}: {stderr}");
        assert!(stderr.contains(WARNING), "{lock:?}: {stderr}");
        assert_eq!(fake.shutdowns(), 1, "{lock:?}");
        assert!(project.holder().is_some(), "{lock:?}: no new daemon");
        assert!(project.socket().exists(), "{lock:?}: the socket is gone");
        assert!(project.status().contains("first"), "{lock:?}");
    }
}

/// A lock file that cannot be read says nothing about the daemon. Catches a warning given on a
/// guess. The new daemon cannot take that lock either, so the start fails, and the error must not
/// claim that no daemon is running.
#[test]
fn restart_claims_nothing_it_cannot_tell_from_an_unreadable_lock_file() {
    if own_uid() == 0 {
        eprintln!("skipped: root can read any lock file");
        return;
    }

    let project = Project::new();
    let fake = FakeDaemon::serve(
        &project.socket(),
        Lock::Unreadable,
        OnShutdown::RemoveSocket,
    );

    let output = project.run(&["restart"]);
    let stderr = stderr_string(&output);

    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert_eq!(fake.shutdowns(), 1, "{stderr}");
    assert!(!stderr.contains(WARNING), "{stderr}");
    assert!(!stderr.contains(NONE_RUNNING), "{stderr}");
}

/// Catches a restart that stops the daemon over a config that `zaz check` rejects. The `env_file`
/// case loads, and only the check of its files fails it.
#[test]
fn restart_with_a_config_that_fails_the_check_keeps_the_daemon() {
    let broken_env_file = format!(
        "[settings]\nenv_file = \"bad.env\"\n\n{}",
        config_with_group("first")
    );

    let cases = [
        ("[[group\nname = ", "parse error"),
        (broken_env_file.as_str(), "entry has no ="),
    ];

    for (config, expected) in cases {
        let project = Project::new();
        project.ok(&["start"]);
        let old = project.holder().expect("a running daemon holds the lock");
        std::fs::write(project.dir().join("bad.env"), "not an assignment\n").unwrap();
        project.write_config(config);

        let output = project.run(&["restart"]);
        let stderr = stderr_string(&output);

        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains(expected), "{stderr}");
        assert!(stderr.contains("no daemon was stopped"), "{stderr}");
        assert_eq!(project.holder(), Some(old), "{stderr}");
        assert_eq!(stdout_string(&output), "", "{stderr}");
    }
}

/// Catches a restart that derives another socket than `start` does, which leaves the old daemon
/// running beside the new one. The project has no `.zaz/`, so the socket is the one hashed from the
/// config path, in the state directory under `HOME`.
#[test]
fn restart_without_a_socket_flag_replaces_the_daemon_that_start_launched() {
    let project = Project::new();
    let sockets = project.dir().join(".local/state/zaz");
    let run = |args: &[&str]| {
        let mut command = zaz_command();
        command
            .current_dir(project.dir())
            .env("HOME", project.dir())
            .args(args);
        let output = run_bounded(&mut command);
        assert!(
            output.status.success(),
            "{args:?}: {}{}",
            stdout_string(&output),
            stderr_string(&output)
        );
    };
    let held = || -> Vec<(PathBuf, u32)> {
        std::fs::read_dir(&sockets)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "sock"))
            .filter(|socket| DaemonLock::is_held(socket))
            .map(|socket| {
                let pid = LockHolder::read(&socket).expect("a holder").pid;
                (socket, pid)
            })
            .collect()
    };

    run(&["start"]);
    let old = held();
    assert_eq!(old.len(), 1, "{old:?}");

    run(&["restart"]);

    let new = held();
    assert_eq!(new.len(), 1, "{new:?}");
    assert_eq!(new[0].0, old[0].0);
    assert_ne!(new[0].1, old[0].1);
}

/// A daemon that replies to the stop and never gives up its socket. Catches a restart that starts
/// over it, and a warning that calls it stopped.
#[test]
fn restart_gives_up_on_a_daemon_that_keeps_its_socket() {
    let project = Project::new();
    let fake = FakeDaemon::serve(&project.socket(), Lock::Missing, OnShutdown::KeepServing);

    let output = project.run(&["restart"]);
    let stderr = stderr_string(&output);

    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("warning: the daemon that was asked to stop held no lock"),
        "{stderr}"
    );
    assert!(!stderr.contains("was stopped"), "{stderr}");
    assert!(stderr.contains("the old daemon still serves"), "{stderr}");
    assert!(stderr.contains(NOTHING_STARTED), "{stderr}");
    assert_eq!(fake.shutdowns(), 1);
    assert_eq!(project.holder(), None);
}

/// Catches a restart that starts a second daemon over one that refused to stop.
#[test]
fn restart_starts_nothing_when_the_stop_fails() {
    let project = Project::new();
    let fake = FakeDaemon::serve(&project.socket(), Lock::Missing, OnShutdown::Refuse);

    let output = project.run(&["restart"]);
    let stderr = stderr_string(&output);

    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("stop failed: not now"), "{stderr}");
    assert!(stderr.contains(NOTHING_STARTED), "{stderr}");
    assert_eq!(fake.shutdowns(), 1);
    assert_eq!(project.holder(), None);
}

/// A missing `env_file` passes the check with a note, and fails the daemon's load. Catches a
/// restart that leaves the user to find out that no daemon is left.
#[test]
fn restart_says_that_no_daemon_runs_after_a_failed_start() {
    let project = Project::new();
    project.ok(&["start"]);
    project.write_config(&format!(
        "[settings]\nenv_file = \"absent.env\"\n\n{}",
        config_with_group("first")
    ));

    let output = project.run(&["restart"]);
    let stderr = stderr_string(&output);

    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("env_file_missing"), "{stderr}");
    assert!(stderr.contains(NONE_RUNNING), "{stderr}");
    assert_eq!(project.holder(), None, "{stderr}");
}

/// Catches a failed start after a daemon that held no lock, where the error no longer says that the
/// old daemon may still be stopping its services.
#[test]
fn restart_says_that_the_old_daemon_may_still_stop_services_after_a_failed_start() {
    let project = Project::new();
    project.write_config(&format!(
        "[settings]\nenv_file = \"absent.env\"\n\n{}",
        config_with_group("first")
    ));
    let fake = FakeDaemon::serve(&project.socket(), Lock::Missing, OnShutdown::RemoveSocket);

    let output = project.run(&["restart"]);
    let stderr = stderr_string(&output);

    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("env_file_missing"), "{stderr}");
    assert!(
        stderr.contains(&format!("{NONE_RUNNING}, though the old one {WARNING}")),
        "{stderr}"
    );
    assert_eq!(fake.shutdowns(), 1, "{stderr}");
    assert_eq!(project.holder(), None, "{stderr}");
}

/// Catches `zaz restart web` restarting the daemon, and a refusal that does not name the command
/// which restarts a group.
#[test]
fn restart_with_a_group_exits_2_sends_nothing_and_names_restart_group() {
    let project = Project::new();
    let fake = FakeDaemon::serve(&project.socket(), Lock::Missing, OnShutdown::RemoveSocket);

    for args in [&["restart", "web"][..], &["restart", "--debug", "web"]] {
        let output = project.run(args);
        let stderr = stderr_string(&output);

        assert_eq!(output.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(
            stderr.contains("zaz restart-group web"),
            "{args:?}: {stderr}"
        );
    }
    assert_eq!(fake.requests(), 0);
}
