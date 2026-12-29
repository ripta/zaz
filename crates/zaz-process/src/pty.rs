//! PTY (pseudo-terminal) support for interactive processes.

use crate::pty_command::PtyCommand;
use crate::reaper::{Ended, Leader};
use crate::shell;
use crate::{ProcessError, SignalHandler};
use nix::sys::signal::Signal;
use portable_pty::{native_pty_system, MasterPty, PtyPair, PtySize};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::process::Stdio;
use std::sync::{Arc, Mutex};

/// The two output pipes of a process spawned without a PTY.
pub struct OutputPipes {
    pub stdout: Option<tokio::process::ChildStdout>,
    pub stderr: Option<tokio::process::ChildStderr>,
}

/// The process of a command: a task, a hook, a probe, or a service, which may be running in a PTY.
///
/// zaz reaps it by pid. Neither std nor tokio nor the PTY library holds a handle that could wait
/// on it, so no code path can take the status first.
pub struct ManagedChild {
    leader: Leader,
    io: ChildIo,
}

/// How zaz talks to a child.
enum ChildIo {
    /// The master side of its PTY.
    Pty(Arc<Mutex<Box<dyn MasterPty + Send>>>),

    /// Its output pipes, until a reader takes them.
    Pipes(OutputPipes),
}

impl ManagedChild {
    /// Spawn a command in a PTY.
    pub fn spawn_pty(
        shell: &str,
        command: &str,
        working_dir: Option<&str>,
    ) -> Result<Self, ProcessError> {
        let env: HashMap<OsString, OsString> = std::env::vars_os().collect();
        Self::spawn_pty_with_env(shell, command, working_dir, &env)
    }

    /// Spawn a command in a PTY with exactly the given environment.
    ///
    /// The daemon's own environment is not inherited. Names and values are bytes on Unix, so a
    /// value that is not UTF-8 reaches the command unchanged.
    pub fn spawn_pty_with_env(
        shell: &str,
        command: &str,
        working_dir: Option<&str>,
        env: &HashMap<OsString, OsString>,
    ) -> Result<Self, ProcessError> {
        let command = PtyCommand::new(shell, command, working_dir, env)?;

        #[cfg(target_os = "macos")]
        if let Some(helper) = crate::pty_helper::Helper::find() {
            let (master, tty) = open_pty()?;
            if let Some(started) = helper.start(&command, &tty) {
                return Ok(Self::in_pty(started?, master));
            }

            // What answered in place of the helper may have written to that terminal. So the
            // command gets another one.
        }

        let (master, tty) = open_pty()?;
        let pid = command.fork(&tty).map_err(ProcessError::Spawn)?;

        Ok(Self::in_pty(pid, master))
    }

    fn in_pty(pid: u32, master: Box<dyn MasterPty + Send>) -> Self {
        Self {
            leader: Leader::new(pid),
            io: ChildIo::Pty(Arc::new(Mutex::new(master))),
        }
    }

    /// Spawn `shell`, as `configure` sets it up, with its output on pipes, no stdin, and a process
    /// group of its own.
    ///
    /// It has to run inside a tokio runtime, which drives the pipes.
    pub(crate) fn spawn_piped(
        shell: &str,
        env: &HashMap<OsString, OsString>,
        configure: impl Fn(&mut std::process::Command),
    ) -> Result<Self, ProcessError> {
        use std::os::unix::process::CommandExt;

        let mut child = shell::spawn(shell, env, |command| {
            configure(command);
            command
                .process_group(0)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
        })
        .map_err(ProcessError::Spawn)?;

        let pid = child.id();
        let leader = Leader::new(pid);

        let pipes = child
            .stdout
            .take()
            .map(tokio::process::ChildStdout::from_std)
            .transpose()
            .and_then(|stdout| {
                let stderr = child
                    .stderr
                    .take()
                    .map(tokio::process::ChildStderr::from_std)
                    .transpose()?;

                Ok(OutputPipes { stdout, stderr })
            });

        match pipes {
            Ok(pipes) => Ok(Self {
                leader,
                io: ChildIo::Pipes(pipes),
            }),
            Err(e) => {
                // A command whose output nobody reads would block, so it does not stay.
                let _ = SignalHandler::send_to_group(pid as i32, Signal::SIGKILL);

                Err(ProcessError::Spawn(e))
            }
        }
    }

    /// The process ID, until the process is reaped.
    pub fn id(&self) -> Option<u32> {
        self.leader.id()
    }

    /// Whether the process has exited. It is not reaped, so its pid stays its own.
    pub fn has_exited(&self) -> bool {
        self.leader.has_exited()
    }

    /// Reap the process if it has exited.
    pub(crate) fn reap(&mut self) -> Option<Ended> {
        self.leader.reap()
    }

    /// Get a cloneable reader for PTY output.
    ///
    /// Returns None for non-PTY processes. The reader can be used in a
    /// background thread to stream output lines.
    pub fn try_clone_reader(&self) -> Option<Box<dyn Read + Send>> {
        match &self.io {
            ChildIo::Pipes(_) => None,
            ChildIo::Pty(master) => {
                let master = master.lock().ok()?;
                master.try_clone_reader().ok()
            }
        }
    }

    /// Take the stdout and stderr pipes of a process spawned without a PTY.
    ///
    /// Returns None for a PTY process, whose output comes through `try_clone_reader`. Either
    /// pipe is absent once it has been taken.
    ///
    /// The caller has to read both to the end. A pipe nobody reads fills, and the process
    /// then blocks on its next write.
    pub fn take_pipes(&mut self) -> Option<OutputPipes> {
        match &mut self.io {
            ChildIo::Pipes(pipes) => Some(OutputPipes {
                stdout: pipes.stdout.take(),
                stderr: pipes.stderr.take(),
            }),
            ChildIo::Pty(_) => None,
        }
    }

    /// Check if this is a PTY-managed process.
    pub fn is_pty(&self) -> bool {
        matches!(self.io, ChildIo::Pty(_))
    }
}

/// Open a PTY of the default size, as its master side and the terminal a command runs on.
fn open_pty() -> Result<(Box<dyn MasterPty + Send>, File), ProcessError> {
    let open = || {
        native_pty_system().openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
    };
    #[cfg(target_os = "macos")]
    let pair = crate::spawn::uninherited(open);
    #[cfg(not(target_os = "macos"))]
    let pair = open();

    let PtyPair { slave, master } = pair.map_err(|e| ProcessError::Pty(e.to_string()))?;

    // The library does not give out its descriptor of the terminal, so it is opened by name.
    let name = master
        .tty_name()
        .ok_or_else(|| ProcessError::Pty("the terminal has no name".to_string()))?;
    let tty = File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(&name)
        .map_err(|e| ProcessError::Pty(format!("opening {}: {e}", name.display())))?;

    // A terminal that nothing holds open hangs up, so the library's descriptor goes last.
    drop(slave);

    Ok((master, tty))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Check if PTY allocation is available in this environment.
    fn pty_available() -> bool {
        let pty_system = native_pty_system();
        pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .is_ok()
    }

    #[test]
    fn test_pty_spawn_and_exit() {
        if !pty_available() {
            eprintln!("PTY not available in this environment, skipping test");
            return;
        }

        let result = ManagedChild::spawn_pty("/bin/sh", "echo hello", None);
        assert!(result.is_ok(), "Failed to spawn PTY: {:?}", result.err());

        let mut child = result.unwrap();
        assert!(child.id().is_some());

        // A PTY process does not finish exiting while its output sits unread.
        let mut reader = child.try_clone_reader().expect("a PTY child has a reader");
        let _ = std::io::copy(&mut reader, &mut std::io::sink());

        for _ in 0..500 {
            if child.has_exited() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        assert!(child.has_exited());
        assert!(child.reap().is_some_and(|ended| ended.status.is_some()));
    }

    #[test]
    fn test_pty_with_working_dir() {
        if !pty_available() {
            eprintln!("PTY not available in this environment, skipping test");
            return;
        }

        let result = ManagedChild::spawn_pty("/bin/sh", "pwd", Some("/tmp"));
        assert!(result.is_ok(), "Failed to spawn PTY: {:?}", result.err());
    }

    /// Catches the PTY library running the command in the home directory when the working
    /// directory is missing.
    #[test]
    fn a_missing_working_dir_fails_the_spawn() {
        if !pty_available() {
            eprintln!("PTY not available in this environment, skipping test");
            return;
        }

        let result = ManagedChild::spawn_pty("/bin/sh", "true", Some("/nonexistent-zaz-dir"));

        let error = result.err().expect("the spawn went ahead");
        assert!(
            error.to_string().contains("/nonexistent-zaz-dir"),
            "{error}"
        );
    }

    /// Catches a command that is not told of a new size, which a background process or one with
    /// another controlling terminal would not be.
    #[test]
    fn a_resize_reaches_the_command() {
        let env = std::env::vars_os().collect();
        let command = r#"exec perl -e '
            $| = 1;
            $SIG{WINCH} = sub { system("stty size"); exit 0 };
            print "ready\n";
            sleep 30;
        '"#;
        let child = ManagedChild::spawn_pty_with_env("/bin/sh", command, Some("/"), &env)
            .expect("this test needs a PTY");
        let mut lines = std::io::BufReader::new(child.try_clone_reader().unwrap());
        let mut line = String::new();
        std::io::BufRead::read_line(&mut lines, &mut line).unwrap();
        assert_eq!(line.trim_end(), "ready");

        let ChildIo::Pty(master) = &child.io else {
            panic!("it is not in a PTY");
        };
        master
            .lock()
            .unwrap()
            .resize(PtySize {
                rows: 31,
                cols: 97,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();

        line.clear();
        std::io::BufRead::read_line(&mut lines, &mut line).unwrap();
        assert_eq!(line.trim_end(), "31 97");
    }
}
