//! Daemon launcher for detached background process startup.
//!
//! Encapsulates the new session and output log redirection behind a safe
//! public API. Both the TUI auto-start path and `zaz start` use this
//! interface.
//!
//! On macOS the daemon starts through `posix_spawn`, which forks nothing. macOS
//! can kill a child between `fork` and `exec`. Elsewhere it starts through the
//! standard library, with a `pre_exec` closure that calls `setsid`.

use crate::ProcessError;
use nix::sys::signal::{self, Signal};
use nix::unistd::Pid;
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::process::ExitStatus;

/// The daemon as its launcher waits on it. Both kinds have the same methods.
#[cfg(target_os = "macos")]
type Child = crate::spawn::Process;
#[cfg(not(target_os = "macos"))]
type Child = std::process::Child;

/// Builds and launches a daemon process detached from the controlling terminal.
///
/// The spawned process runs in a new session (via `setsid`) with stdout/stderr
/// redirected to a log file. The caller receives a [`LaunchHandle`] for
/// non-blocking crash detection during a readiness polling window.
pub struct DaemonLauncher {
    exe: PathBuf,
    args: Vec<OsString>,
    output_log: PathBuf,
    lifeline: bool,
    envs: Vec<(OsString, OsString)>,
}

impl DaemonLauncher {
    /// Create a launcher for the given executable, logging output to `output_log`.
    pub fn new(exe: impl Into<PathBuf>, output_log: impl Into<PathBuf>) -> Self {
        Self {
            exe: exe.into(),
            args: Vec::new(),
            output_log: output_log.into(),
            lifeline: false,
            envs: Vec::new(),
        }
    }

    /// Give the daemon a lifeline: a pipe as its stdin, whose write end the [`LaunchHandle`]
    /// keeps.
    ///
    /// The daemon reads end-of-file once the handle is dropped or the launching process exits,
    /// however it exits. A daemon that watches its stdin can then shut itself down, where it
    /// would otherwise run on with no owner. Without a lifeline the daemon's stdin is
    /// `/dev/null`.
    pub fn lifeline(&mut self) -> &mut Self {
        self.lifeline = true;
        self
    }

    /// Append a single argument.
    pub fn arg(&mut self, arg: impl Into<OsString>) -> &mut Self {
        self.args.push(arg.into());
        self
    }

    /// Append multiple arguments.
    pub fn args(&mut self, args: impl IntoIterator<Item = impl Into<OsString>>) -> &mut Self {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Set a variable in the daemon's environment, over the one it would inherit.
    pub fn env(&mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> &mut Self {
        self.envs.push((key.into(), value.into()));
        self
    }

    /// Spawn the daemon in a new session with output redirected to the log file.
    ///
    /// Returns a [`LaunchHandle`] that can check whether the child has already
    /// exited (useful for distinguishing crash from slow startup).
    pub fn launch(&mut self) -> Result<LaunchHandle, ProcessError> {
        let log_file = File::options()
            .create(true)
            .append(true)
            .open(&self.output_log)
            .map_err(|e| {
                ProcessError::LaunchDaemon(format!(
                    "opening output log {}: {}",
                    self.output_log.display(),
                    e
                ))
            })?;

        let stdout_file = log_file
            .try_clone()
            .map_err(|e| ProcessError::LaunchDaemon(format!("cloning log fd: {}", e)))?;

        let (stdin, lifeline) = if self.lifeline {
            let (read_end, write_end) = lifeline_pipe()?;
            (Some(read_end), Some(write_end))
        } else {
            (None, None)
        };

        let child = self.spawn(stdin, stdout_file, log_file).map_err(|e| {
            ProcessError::LaunchDaemon(format!("spawning {}: {}", self.exe.display(), e))
        })?;

        Ok(LaunchHandle {
            child,
            _lifeline: lifeline,
        })
    }

    /// Start the daemon in a new session. Its stdin is `/dev/null` when `stdin` is None.
    #[cfg(target_os = "macos")]
    fn spawn(&self, stdin: Option<OwnedFd>, stdout: File, stderr: File) -> io::Result<Child> {
        use crate::spawn::{Process, SessionSpawn};
        use std::collections::HashMap;
        use std::ffi::OsStr;
        use std::os::fd::AsFd;

        let stdin = match stdin {
            Some(stdin) => stdin,
            None => File::open("/dev/null")?.into(),
        };

        let args: Vec<&OsStr> = std::iter::once(self.exe.as_os_str())
            .chain(self.args.iter().map(OsString::as_os_str))
            .collect();

        let mut env: HashMap<OsString, OsString> = std::env::vars_os().collect();
        env.extend(self.envs.iter().cloned());
        let env: Vec<_> = env.into_iter().collect();

        let pid = SessionSpawn {
            program: &self.exe,
            args: &args,
            env: &env,
            stdio: [stdin.as_fd(), stdout.as_fd(), stderr.as_fd()],
        }
        .spawn()?;

        Ok(Process::new(pid))
    }

    /// Start the daemon in a new session. Its stdin is `/dev/null` when `stdin` is None.
    #[cfg(not(target_os = "macos"))]
    fn spawn(&self, stdin: Option<OwnedFd>, stdout: File, stderr: File) -> io::Result<Child> {
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        let mut command = Command::new(&self.exe);
        command
            .args(&self.args)
            .envs(self.envs.iter().map(|(key, value)| (key, value)))
            .stdin(stdin.map_or_else(Stdio::null, Stdio::from))
            .stdout(stdout)
            .stderr(stderr);

        // SAFETY: setsid() is async-signal-safe and has no preconditions
        // beyond being called in the child process after fork.
        unsafe {
            command.pre_exec(|| {
                nix::unistd::setsid().map_err(io::Error::other)?;
                Ok(())
            });
        }

        command.spawn()
    }
}

/// A pipe whose ends are both close-on-exec.
///
/// Only the daemon may hold the read end, as its stdin, and only the launcher the write end. A
/// write end that leaked into another child would keep the pipe open after the launcher died,
/// and the daemon would never read end-of-file.
///
/// The flags are set after the pipe exists, since macOS has no `pipe2`. A child started from
/// another thread in that gap would inherit both ends, so a launcher must not spawn anything
/// else while it launches a daemon.
fn lifeline_pipe() -> Result<(OwnedFd, OwnedFd), ProcessError> {
    use nix::fcntl::{fcntl, FcntlArg, FdFlag};

    let failed = |e: nix::Error| ProcessError::LaunchDaemon(format!("creating lifeline: {}", e));

    let (read_end, write_end) = nix::unistd::pipe().map_err(failed)?;
    for end in [&read_end, &write_end] {
        fcntl(end, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).map_err(failed)?;
    }

    Ok((read_end, write_end))
}

/// Handle to a launched daemon process.
///
/// Provides non-blocking status checks so callers can detect an immediate
/// crash during the readiness polling window.
#[derive(Debug)]
pub struct LaunchHandle {
    child: Child,

    /// The write end of the daemon's lifeline. Held only to be closed when the handle drops.
    _lifeline: Option<OwnedFd>,
}

impl LaunchHandle {
    /// PID of the spawned daemon.
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Non-blocking check: returns `Some(status)` if the process has already
    /// exited, `None` if still running. An error means that something else
    /// took its status, so it is gone.
    pub fn try_wait(&mut self) -> Result<Option<ExitStatus>, ProcessError> {
        self.child.try_wait().map_err(ProcessError::Spawn)
    }

    /// Ask the daemon to shut down with SIGTERM, which reaches it even when its socket does not.
    /// Does nothing when it has already exited.
    pub fn terminate(&mut self) -> Result<(), ProcessError> {
        // Its pid is only free for reuse once it has been reaped, and that happens here or not at
        // all. So a daemon that has not exited is the one the signal goes to.
        if self.try_wait()?.is_some() {
            return Ok(());
        }

        signal::kill(Pid::from_raw(self.child.id() as i32), Signal::SIGTERM)?;

        Ok(())
    }

    /// Force-kill the launched daemon and reap it. Callers use this when the
    /// daemon fails to become ready. The process is detached via `setsid`, so a
    /// dropped handle would otherwise leave a slow-starting daemon running with
    /// no owner to stop it.
    ///
    /// The kill is best-effort: the child may have exited on its own between the
    /// last readiness poll and this call, so a failed signal is ignored. The
    /// reaping `wait` still runs to avoid leaving a zombie.
    pub fn kill(&mut self) -> Result<(), ProcessError> {
        let _ = self.child.kill();
        self.child.wait().map_err(ProcessError::Spawn)?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn launch_captures_output_to_log() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("test-output.log");

        let mut launcher = DaemonLauncher::new("/bin/sh", &log_path);
        launcher.args(["-c", "echo hello from daemon"]);

        let mut handle = launcher.launch().unwrap();

        // Wait for the short-lived process to finish.
        loop {
            match handle.try_wait().unwrap() {
                Some(status) => {
                    assert!(status.success());
                    break;
                }
                None => std::thread::sleep(std::time::Duration::from_millis(10)),
            }
        }

        let mut contents = String::new();
        File::open(&log_path)
            .unwrap()
            .read_to_string(&mut contents)
            .unwrap();
        assert_eq!(contents.trim(), "hello from daemon");
    }

    /// A daemon launched with a lifeline reads end-of-file once its handle is dropped, and not
    /// before. Catches a write end that leaks into the daemon, which would hold the pipe open.
    #[test]
    fn lifeline_reaches_end_of_file_when_the_handle_drops() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("test-output.log");
        let started = dir.path().join("started");
        let finished = dir.path().join("finished");

        let mut launcher = DaemonLauncher::new("/bin/sh", &log_path);
        launcher.lifeline().args([
            "-c".to_string(),
            format!(
                ": > '{}'; cat > /dev/null; : > '{}'",
                started.display(),
                finished.display()
            ),
        ]);

        let mut handle = launcher.launch().unwrap();
        wait_for(&started);

        assert!(
            handle.try_wait().unwrap().is_none(),
            "the daemon read end-of-file while its launcher still held the handle"
        );
        assert!(!finished.exists());

        drop(handle);
        wait_for(&finished);
    }

    fn wait_for(path: &std::path::Path) {
        for _ in 0..400 {
            if path.exists() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        panic!("{} never appeared", path.display());
    }

    #[test]
    fn launch_returns_pid() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("test-output.log");

        let mut launcher = DaemonLauncher::new("/bin/sh", &log_path);
        launcher.args(["-c", "sleep 0"]);

        let handle = launcher.launch().unwrap();
        assert!(handle.id() > 0);
    }

    #[test]
    fn launch_detects_crash() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("test-output.log");

        let mut launcher = DaemonLauncher::new("/bin/sh", &log_path);
        launcher.args(["-c", "exit 42"]);

        let mut handle = launcher.launch().unwrap();

        loop {
            match handle.try_wait().unwrap() {
                Some(status) => {
                    assert!(!status.success());
                    break;
                }
                None => std::thread::sleep(std::time::Duration::from_millis(10)),
            }
        }
    }

    /// Catches a daemon left in the session of its launcher, where a closed terminal ends it, and
    /// one that ignores SIGPIPE because its launcher does.
    #[test]
    fn a_launched_daemon_leads_a_session_and_has_the_default_action_for_sigpipe() {
        use std::os::unix::process::ExitStatusExt;

        let dir = tempfile::tempdir().unwrap();

        // It waits for the end of its lifeline, so it is alive while its session is read.
        let mut launcher = DaemonLauncher::new("/bin/sh", dir.path().join("test-output.log"));
        launcher.lifeline().args(["-c", "read line; kill -PIPE $$"]);
        let mut handle = launcher.launch().unwrap();
        let pid = Pid::from_raw(handle.id() as i32);

        assert_eq!(nix::unistd::getsid(Some(pid)), Ok(pid));
        assert_eq!(nix::unistd::getpgid(Some(pid)), Ok(pid));

        handle._lifeline = None;
        let status = handle.child.wait().unwrap();
        assert_eq!(status.signal(), Some(libc::SIGPIPE), "{status}");
    }

    /// The daemon runs with the environment of its launcher, and what was set over it.
    #[test]
    fn a_launched_daemon_inherits_the_environment_under_its_own_variables() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("test-output.log");
        let inherited = std::env::var("PATH").unwrap();

        let mut launcher = DaemonLauncher::new("/bin/sh", &log_path);
        launcher
            .env("HOME", "/the/daemons/own")
            .args(["-c", "echo \"$PATH|$HOME|$0\""]);
        assert!(launcher.launch().unwrap().child.wait().unwrap().success());

        let said = std::fs::read_to_string(&log_path).unwrap();
        assert_eq!(
            said.trim_end(),
            format!("{inherited}|/the/daemons/own|/bin/sh")
        );
    }

    #[test]
    fn a_launch_that_fails_names_the_file_and_the_reason() {
        let dir = tempfile::tempdir().unwrap();
        let refused = dir.path().join("refused");
        std::fs::write(&refused, "").unwrap();
        let refused = refused.to_str().unwrap();
        let long = "x".repeat(4 * 1024 * 1024);

        for (exe, arg, reason) in [
            ("/no/such/zaz", "", "No such file or directory (os error 2)"),
            (refused, "", "Permission denied (os error 13)"),
            ("/bin/sh", "a\0b", "nul byte found in provided data"),
            ("/bin/sh", &long, "Argument list too long (os error 7)"),
        ] {
            let error = DaemonLauncher::new(exe, dir.path().join("test-output.log"))
                .arg(arg)
                .launch()
                .unwrap_err();

            assert_eq!(
                error.to_string(),
                format!("failed to launch daemon: spawning {exe}: {reason}")
            );
        }
    }

    #[test]
    fn launch_fails_on_bad_log_path() {
        let mut launcher = DaemonLauncher::new("/bin/sh", "/no/such/directory/output.log");
        launcher.args(["-c", "true"]);

        let err = launcher.launch().unwrap_err();
        assert!(
            matches!(err, ProcessError::LaunchDaemon(_)),
            "expected LaunchDaemon, got: {err}"
        );
    }

    #[test]
    fn kill_terminates_a_running_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("test-output.log");

        let mut launcher = DaemonLauncher::new("/bin/sh", &log_path);
        launcher.args(["-c", "sleep 600"]);

        let mut handle = launcher.launch().unwrap();
        let pid = nix::unistd::Pid::from_raw(handle.id() as i32);

        handle.kill().unwrap();

        // The child was killed and reaped, so a signal-0 existence probe reports
        // no such process. A still-running sleep would answer Ok here.
        assert!(
            nix::sys::signal::kill(pid, None).is_err(),
            "daemon should be reaped and gone after kill"
        );
    }
}
