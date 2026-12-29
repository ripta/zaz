//! A service in a PTY, in a real daemon. On macOS it starts through a copy of the daemon's own
//! program, which becomes the shell.
//!
//! These tests need a PTY, and fail where none can be opened.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use zaz::process::{use_pty_helper, ManagedChild};
use zaz_daemon::{ApiRequest, ApiResponse};

mod support;

use support::{
    await_log_lines, reap_daemons, run_bounded, run_zaz, send_raw_lines, stderr_string,
    stdout_string, test_state_home, zaz_bin,
};

const PATIENCE: Duration = Duration::from_secs(20);

/// What the daemon logs of a start without a fork, and of one with it.
const THROUGH_THE_HELPER: &str = "started a command in a PTY through the helper";
const WITH_A_FORK: &str = "zaz cannot use its own program to start a service in a PTY";

/// The shell stays, and its child reports the terminal. bash would open a lost terminal again, so
/// the shell is another one.
const CONFIG: &str = r#"
[settings]
shell = "/bin/dash"

[[group]]
name = "g"
patterns = ["*.nonexistent"]

[[group.service]]
name = "s"
command = '''
perl -e '
    use POSIX;
    $| = 1;
    $SIG{WINCH} = sub { print "size ", `stty size` };
    print open(my $tty, "+<", "/dev/tty") ? "tty opens\n" : "no tty\n";
    print "up ", getppid(), " ", ttyname(0), "\n";
    sleep 1 while 1;
'
exit 3
'''
"#;

/// A daemon that runs from its own copy of zaz, which a test may replace. It stops when this drops.
struct Daemon {
    temp: TempDir,
}

impl Daemon {
    fn start() -> Self {
        let daemon = Self {
            temp: TempDir::new().unwrap(),
        };
        std::fs::copy(zaz_bin(), daemon.program()).unwrap();
        std::fs::write(daemon.temp.path().join("zaz.toml"), CONFIG).unwrap();

        let output = run_bounded(&mut daemon.zaz(daemon.program(), "start"));
        assert!(output.status.success(), "{}", stderr_string(&output));

        daemon
    }

    fn program(&self) -> PathBuf {
        self.temp.path().join("zaz")
    }

    fn socket(&self) -> PathBuf {
        self.temp.path().join("d.sock")
    }

    fn zaz(&self, program: impl AsRef<Path>, command: &str) -> Command {
        let mut zaz = Command::new(program.as_ref());
        zaz.current_dir(self.temp.path())
            .env("XDG_STATE_HOME", test_state_home())
            // Cargo sets it for a test, and zaz would launch that program instead.
            .env_remove("CARGO_BIN_EXE_zaz")
            .args(["--debug", "--config", "zaz.toml", "--log-file", "zaz.log"])
            .arg("--socket")
            .arg(self.socket())
            .arg(command);
        zaz
    }

    /// Wait for start number `count`, and return the pid of its shell and its terminal.
    fn service(&self, count: usize) -> (u32, String) {
        let lines = await_log_lines(&self.socket(), None, "s", "up ", count, PATIENCE);
        let mut words = lines[count - 1].content.split(' ').skip(1);

        (
            words.next().unwrap().parse().unwrap(),
            words.next().unwrap().to_string(),
        )
    }

    fn restart_service(&self) {
        let request = ApiRequest::RestartProcess {
            process: "s".to_string(),
            group: "g".to_string(),
            project: None,
        };
        let replies = send_raw_lines(&self.socket(), &[&serde_json::to_string(&request).unwrap()]);
        assert!(
            matches!(replies[..], [ApiResponse::Ok { .. }]),
            "{replies:?}"
        );
    }

    /// Check that the daemon has logged `text` in exactly `count` lines. The log is written in the
    /// background, so a line can come a little after what it tells of.
    fn assert_logged(&self, text: &str, count: usize) {
        let deadline = Instant::now() + PATIENCE;

        loop {
            let log = std::fs::read_to_string(self.temp.path().join("zaz.daemon.log")).unwrap();
            let found = log.lines().filter(|line| line.contains(text)).count();
            if found == count {
                return;
            }
            assert!(
                found < count && Instant::now() < deadline,
                "{text:?} is there {found} times, and not {count}:\n{log}"
            );
            thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        reap_daemons(self.temp.path());
    }
}

/// How `ps` shows a process, or None when it is gone.
fn shown(pid: u32) -> Option<String> {
    let output = Command::new("ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let said = stdout_string(&output);

    output.status.success().then(|| said.trim().to_string())
}

fn wait_until_gone(pid: u32) {
    let deadline = Instant::now() + PATIENCE;
    while let Some(command) = shown(pid) {
        assert!(Instant::now() < deadline, "{pid} still runs: {command}");
        thread::sleep(Duration::from_millis(25));
    }
}

/// Catches a service that is not its terminal's own, that the daemon does not know by its pid, or
/// that shows as zaz.
#[test]
fn a_service_starts_resizes_restarts_and_stops() {
    let daemon = Daemon::start();
    let (first, tty) = daemon.service(1);

    await_log_lines(&daemon.socket(), None, "s", "tty opens", 1, PATIENCE);
    let command = shown(first).expect("the shell runs");
    assert!(command.starts_with("/bin/dash -c"), "{command}");

    let resized = Command::new("/bin/sh")
        .args(["-c", "stty rows 31 cols 97 < \"$0\"", &tty])
        .status()
        .unwrap();
    assert!(resized.success());
    await_log_lines(&daemon.socket(), None, "s", "size 31 97", 1, PATIENCE);

    daemon.restart_service();
    let (second, _) = daemon.service(2);
    assert_ne!(first, second);
    assert_eq!(shown(first), None);

    let output = run_bounded(&mut daemon.zaz(zaz_bin(), "stop"));
    assert!(output.status.success(), "{}", stderr_string(&output));
    wait_until_gone(second);

    if cfg!(target_os = "macos") {
        daemon.assert_logged(THROUGH_THE_HELPER, 2);
    }
    daemon.assert_logged(WITH_A_FORK, 0);
}

/// Catches a service that an upgrade of zaz keeps from starting, output of whatever took the place
/// of the program, and a start with a fork that nobody is told of, or told of again and again.
#[test]
#[cfg(target_os = "macos")]
fn a_service_restarts_after_the_program_of_the_daemon_is_gone_or_replaced() {
    let daemon = Daemon::start();
    let (first, _) = daemon.service(1);

    std::fs::remove_file(daemon.program()).unwrap();
    daemon.restart_service();
    let (second, _) = daemon.service(2);
    daemon.restart_service();
    daemon.service(3);
    assert_ne!(first, second);
    daemon.assert_logged(WITH_A_FORK, 1);

    // An older zaz knows no helper, and answers with an error about its arguments.
    std::fs::write(
        daemon.program(),
        "#!/bin/sh\necho 'error: unrecognized subcommand'\nexit 2\n",
    )
    .unwrap();
    std::fs::set_permissions(daemon.program(), std::fs::Permissions::from_mode(0o755)).unwrap();
    daemon.restart_service();
    daemon.service(4);
    let stray = support::get_logs(
        &daemon.socket(),
        None,
        "s",
        None,
        None,
        Some("unrecognized"),
    );
    assert_eq!(stray.lines.len(), 0);
    daemon.assert_logged(WITH_A_FORK, 2);
    daemon.assert_logged(THROUGH_THE_HELPER, 1);

    std::fs::remove_file(daemon.program()).unwrap();
    std::fs::copy(zaz_bin(), daemon.program()).unwrap();
    daemon.restart_service();
    daemon.service(5);
    daemon.assert_logged(WITH_A_FORK, 2);
    daemon.assert_logged(THROUGH_THE_HELPER, 2);
}

/// Catches a variable that a library of zaz sets in the helper and that then reaches the service.
#[test]
fn the_libraries_of_zaz_add_nothing_to_the_environment_of_a_service() {
    let temp = TempDir::new().unwrap();
    let shell = temp.path().join("printer");
    std::fs::write(
        &shell,
        "#!/usr/bin/perl\nprint map { \"$_=$ENV{$_}\\n\" } sort keys %ENV;\n",
    )
    .unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
    let env = HashMap::from([
        (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
        (OsString::from("SHELL"), OsString::from("/bin/sh")),
    ]);

    use_pty_helper(zaz_bin());
    let child =
        ManagedChild::spawn_pty_with_env(shell.to_str().unwrap(), "", Some("/"), &env).unwrap();
    let mut said = String::new();
    let _ = child.try_clone_reader().unwrap().read_to_string(&mut said);

    assert_eq!(said, "PATH=/usr/bin:/bin\r\nSHELL=/bin/sh\r\n");
}

/// Catches the argument of the helper in what a person reads, and one that does something when a
/// person types it.
#[test]
fn the_helper_is_nowhere_to_be_found() {
    const ARGUMENT: &str = "__zaz-pty-exec";

    let temp = TempDir::new().unwrap();
    for args in [
        &["--help"][..],
        &["help"],
        &["man"],
        &["completions", "bash"],
        &["completions", "zsh"],
        &["completions", "fish"],
    ] {
        let output = run_zaz(temp.path(), args);
        assert!(output.status.success(), "{args:?}");
        assert!(!stdout_string(&output).contains(ARGUMENT), "{args:?}");
    }

    let reference = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/cli.md");
    assert!(!std::fs::read_to_string(reference)
        .unwrap()
        .contains(ARGUMENT));

    let typed = run_zaz(
        temp.path(),
        &["__zaz-pty-exec-1", "/", "/bin/echo", "echo", "ran"],
    );
    assert_eq!(typed.status.code(), Some(2));
    assert_eq!(stdout_string(&typed), "");
    assert!(stderr_string(&typed).contains("unrecognized subcommand"));
}
