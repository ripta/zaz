//! Command execution.

use crate::capture::KILL_GRACE;
use crate::groups::{GroupGuard, GroupRegistry, RunStop};
use crate::pty::ManagedChild;
use crate::reaper::Usage;
use crate::{ProcessError, SignalHandler};
use nix::sys::signal::Signal;
use std::collections::HashMap;
use std::ffi::OsString;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::signal::unix::{signal, Signal as UnixSignal, SignalKind};
use tokio::sync::mpsc;
use tokio::time::Instant;

/// How long a finished command's output readers get to reach EOF before the run gives up on
/// them and returns what it has.
const OUTPUT_DRAIN_GRACE: Duration = Duration::from_millis(250);

/// How often a run whose leader has exited looks for a stop of its registry.
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// How much of the output of a process that outlived its run is thrown away at a time. A pipe holds
/// no more than this on the systems zaz runs on.
const DISCARD_CHUNK: usize = 64 * 1024;

/// How long to wait between two chunks. It bounds what a process that prints without pause costs.
const DISCARD_PAUSE: Duration = Duration::from_millis(10);

/// Output from a command execution.
#[derive(Debug, Clone)]
pub struct CommandOutput {
    /// Standard output lines.
    pub stdout: Vec<String>,

    /// Standard error lines.
    pub stderr: Vec<String>,

    /// Exit code (if process exited normally).
    pub exit_code: Option<i32>,

    /// Signal that killed the process, when it died by one. Such a process has no exit code.
    pub signal: Option<i32>,

    /// The process outlived a stop's SIGKILL, and is left running. Such a process has neither an
    /// exit code nor a signal.
    pub outlived_kill: bool,

    /// What the command used. Absent when it was not measured, which is not zero.
    pub usage: Option<Usage>,
}

/// Names a signal number for a message, such as `9 (SIGKILL)`. A number nix does not know stays
/// bare.
pub fn describe_signal(signal: i32) -> String {
    match nix::sys::signal::Signal::try_from(signal) {
        Ok(known) => format!("{signal} ({})", known.as_str()),
        Err(_) => signal.to_string(),
    }
}

/// Told about every command an executor spawns: its process group, then the command line.
///
/// Every spawn leads its own process group, so the group ID is also the pid of the shell that
/// runs the command.
#[derive(Clone)]
pub struct SpawnHook(Arc<SpawnCallback>);

type SpawnCallback = dyn Fn(u32, &str) + Send + Sync;

impl SpawnHook {
    pub fn new(hook: impl Fn(u32, &str) + Send + Sync + 'static) -> Self {
        Self(Arc::new(hook))
    }
}

/// Executes shell commands.
#[derive(Clone)]
pub struct Executor {
    shell: String,
    working_dir: Option<String>,
    env: HashMap<OsString, OsString>,
    on_spawn: Option<SpawnHook>,
}

const SHELL_ENV_VAR: &str = "SHELL";
const DEFAULT_SHELL: &str = "/bin/sh";

impl Executor {
    /// Create a new executor with the given shell.
    pub fn new(shell: Option<String>) -> Self {
        let shell = shell.unwrap_or_else(|| {
            std::env::var(SHELL_ENV_VAR).unwrap_or_else(|_| DEFAULT_SHELL.to_string())
        });

        Self {
            shell,
            working_dir: None,
            env: std::env::vars_os().collect(),
            on_spawn: None,
        }
    }

    /// Call `hook` for every command this executor spawns, in a PTY or not.
    pub fn with_spawn_hook(mut self, hook: SpawnHook) -> Self {
        self.on_spawn = Some(hook);
        self
    }

    fn note_spawn(&self, pgid: Option<u32>, command: &str) {
        if let (Some(hook), Some(pgid)) = (&self.on_spawn, pgid) {
            (hook.0)(pgid, command);
        }
    }

    /// The working directory commands run in, when one is set.
    pub fn working_dir(&self) -> Option<&str> {
        self.working_dir.as_deref()
    }

    /// The complete environment commands run with.
    pub fn env(&self) -> &HashMap<OsString, OsString> {
        &self.env
    }

    /// Set the working directory for commands.
    pub fn with_working_dir(mut self, dir: String) -> Self {
        self.working_dir = Some(dir);
        self
    }

    /// Set the complete environment commands run with.
    ///
    /// The map replaces the executor's environment whole. Spawning clears the inherited
    /// environment first, so a variable absent from the map is absent from the command.
    ///
    /// A new executor starts from the daemon's own environment. Names and values are `OsString`
    /// because the daemon's environment need not be UTF-8.
    pub fn with_env(mut self, env: HashMap<OsString, OsString>) -> Self {
        self.env = env;
        self
    }

    /// Spawn a command and return the child process.
    ///
    /// If `use_pty` is true, the command runs in a pseudo-terminal,
    /// which is required for some interactive programs.
    pub fn spawn(&self, command: &str, use_pty: bool) -> Result<ManagedChild, ProcessError> {
        if use_pty {
            self.spawn_pty(command)
        } else {
            self.spawn_piped(command)
        }
    }

    /// Spawn a command in a PTY.
    fn spawn_pty(&self, command: &str) -> Result<ManagedChild, ProcessError> {
        let child = ManagedChild::spawn_pty_with_env(
            &self.shell,
            command,
            self.working_dir.as_deref(),
            &self.env,
        )?;

        self.note_spawn(child.id(), command);

        Ok(child)
    }

    /// Spawn a command with its output on pipes.
    fn spawn_piped(&self, command: &str) -> Result<ManagedChild, ProcessError> {
        let child = ManagedChild::spawn_piped(&self.shell, &self.env, |cmd| {
            cmd.arg("-c").arg(command);

            if let Some(dir) = &self.working_dir {
                cmd.current_dir(dir);
            }

            cmd.env_clear();
            cmd.envs(&self.env);
        })?;

        self.note_spawn(child.id(), command);

        Ok(child)
    }

    /// Run a command to completion and capture output.
    ///
    /// Note: This always runs without PTY since we need to capture stdout/stderr separately.
    pub async fn run(&self, command: &str) -> Result<CommandOutput, ProcessError> {
        self.run_with_callback(command, |_| {}).await
    }

    /// Run a command, streaming output through an unbounded channel as it arrives.
    ///
    /// Lines are sent to the channel immediately as they're produced, allowing
    /// real-time output display. Uses unbounded channel to avoid dropping lines
    /// when callback can't be async. The final CommandOutput is still returned
    /// for exit code checking.
    pub async fn run_streaming(
        &self,
        command: &str,
        output_tx: mpsc::UnboundedSender<OutputLine>,
    ) -> Result<CommandOutput, ProcessError> {
        tracing::debug!(command = %command, "run_streaming: starting");
        let result = self.spawn_streaming(command)?.stream(output_tx).await;
        tracing::debug!(command = %command, success = %result.is_ok(), "run_streaming: completed");
        result
    }

    /// Run a command to completion, streaming output to a callback.
    ///
    /// The callback is called for each line of stdout/stderr as it arrives.
    /// Lines are also collected and returned in the final output.
    pub async fn run_with_callback<F>(
        &self,
        command: &str,
        on_output: F,
    ) -> Result<CommandOutput, ProcessError>
    where
        F: Fn(OutputLine) + Send + 'static,
    {
        self.spawn_streaming(command)?.drive(on_output).await
    }

    /// Spawn a run-to-completion command without driving it.
    ///
    /// The spawn and the output pump are separated so a caller that needs the process group
    /// has it before the run starts. Signalling a run that has already been handed to
    /// another task is otherwise impossible.
    pub fn spawn_streaming(&self, command: &str) -> Result<StreamingRun, ProcessError> {
        let child = self.spawn_piped(command)?;

        let pgid = child.id();

        Ok(StreamingRun {
            child,
            pgid,
            tracked: None,
        })
    }
}

/// A spawned run-to-completion command that has not been driven yet.
///
/// Every command leads its own process group, so `pgid` is the group to signal to reach the command
/// and everything it started.
pub struct StreamingRun {
    // Fields drop in this order. An undriven run's group has to leave the registry before the child
    // is reaped, or a stop of the registry could signal a recycled group ID.
    tracked: Option<GroupGuard>,
    child: ManagedChild,
    pgid: Option<u32>,
}

impl StreamingRun {
    /// Process group of the spawned command, absent once it has been reaped.
    pub fn pgid(&self) -> Option<u32> {
        self.pgid
    }

    /// A handle that stops this run alone, for a run tracked in a registry.
    pub fn stopper(&self) -> Option<RunStop> {
        self.tracked.as_ref().and_then(GroupGuard::stopper)
    }

    /// Record the run's group in `registry` until the run is over, so a stop of the registry
    /// reaches it.
    ///
    /// A stop holds the run past its leader's exit. The leader stays unreaped, and the group
    /// recorded, while a member of the group still holds the command's output open. The stop's
    /// SIGKILL then reaches that member, and the group ID cannot have been recycled by then.
    /// The run ends once the output closes or the registry has sent SIGKILL.
    ///
    /// A leader still alive [`KILL_GRACE`] after the SIGKILL is given up on. The run then ends with
    /// [`CommandOutput::outlived_kill`] set, and [`crate::reap_abandoned`] reaps the leader if it
    /// ever exits.
    pub fn tracked_in(mut self, registry: &GroupRegistry) -> Self {
        self.tracked = self.pgid.map(|pgid| registry.track(pgid));
        self
    }

    /// Drive the command to completion, streaming output through an unbounded channel.
    pub async fn stream(
        self,
        output_tx: mpsc::UnboundedSender<OutputLine>,
    ) -> Result<CommandOutput, ProcessError> {
        self.drive(move |line| {
            // Unbounded send never blocks and only fails if receiver dropped
            let _ = output_tx.send(line);
        })
        .await
    }

    /// Drive the command to completion, discarding output as it arrives.
    ///
    /// The output still comes back collected in `CommandOutput`, so a caller that only wants
    /// it after the fact does not have to wire up a channel it will never read.
    pub async fn collect(self) -> Result<CommandOutput, ProcessError> {
        self.drive(|_| {}).await
    }

    /// Drive the command to completion, streaming output to a callback.
    async fn drive<F>(self, on_output: F) -> Result<CommandOutput, ProcessError>
    where
        F: Fn(OutputLine) + Send + 'static,
    {
        let mut child = self.child;
        let pgid = self.pgid;
        let mut tracked = self.tracked;

        let (stdout, stderr) = match child.take_pipes() {
            Some(pipes) => (pipes.stdout, pipes.stderr),
            None => (None, None),
        };

        // Use unbounded channels to prevent deadlock when child produces lots of output
        let (stdout_tx, mut stdout_rx) = mpsc::unbounded_channel();
        let (stderr_tx, mut stderr_rx) = mpsc::unbounded_channel();

        // Spawn tasks to read stdout/stderr
        // Important: if not spawning a reader, drop the sender so recv() returns None
        if let Some(stdout) = stdout {
            tokio::spawn(read_lines(stdout, stdout_tx));
        } else {
            drop(stdout_tx);
        }

        if let Some(stderr) = stderr {
            tokio::spawn(read_lines(stderr, stderr_tx));
        } else {
            drop(stderr_tx);
        }

        // Wrap callback in Arc for sharing
        let on_output = std::sync::Arc::new(on_output);

        // Collect output while streaming to callback
        let mut stdout_lines = Vec::new();
        let mut stderr_lines = Vec::new();

        let mut children = signal(SignalKind::child()).map_err(ProcessError::Spawn)?;

        // Process output as it arrives
        tracing::debug!("streaming run: entering select loop");
        {
            let exited = leader_exit(&child, &mut children);
            tokio::pin!(exited);

            let given_up = async {
                match &tracked {
                    Some(guard) => guard.killed().await,
                    None => std::future::pending().await,
                }
                tokio::time::sleep(KILL_GRACE).await;
            };
            tokio::pin!(given_up);

            let mut looked_at = Instant::now();

            loop {
                // A line that is always ready keeps the exit below from ever being polled. It is
                // looked for here too, so something that prints without pause cannot hold the run
                // open past its leader.
                if looked_at.elapsed() >= STOP_POLL_INTERVAL {
                    if child.has_exited() {
                        break;
                    }
                    looked_at = Instant::now();
                }

                tokio::select! {
                    biased;  // Prefer earlier branches to ensure we drain output before checking wait

                    // Ahead of the output, which a leader that lives on may print without pause.
                    _ = &mut given_up => break,

                    Some(line) = stdout_rx.recv() => {
                        on_output(OutputLine::Stdout(line.clone()));
                        stdout_lines.push(line);
                    }
                    Some(line) = stderr_rx.recv() => {
                        on_output(OutputLine::Stderr(line.clone()));
                        stderr_lines.push(line);
                    }
                    _ = &mut exited => break,
                }
            }
        }
        let outlived_kill = !child.has_exited();
        tracing::debug!(outlived_kill, "streaming run: done waiting for the leader");

        // The child is gone, but its readers may still be working through what it left in the
        // pipes. Each closes its sender at EOF, which is what ends this drain, so a command that
        // exits the instant it prints still reports what it printed.
        //
        // The wait is bounded because a grandchild that inherited the pipe holds it open past the
        // child's own exit. A command that backgrounds something must not hang the run that
        // started it.
        //
        // A stop of the run's registry lifts the bound until the stop has sent SIGKILL. Whatever
        // holds the pipe may be a member of the group that ignored SIGTERM, and the run has to
        // keep the leader unreaped until that last signal is sent.
        let exited_at = Instant::now();
        let mut killed_at = None;
        let mut stdout_open = true;
        let mut stderr_open = true;

        while stdout_open || stderr_open {
            let now = Instant::now();

            let give_up_at = match tracked.as_ref().and_then(GroupGuard::stop) {
                Some(Signal::SIGKILL) => Some(*killed_at.get_or_insert(now) + OUTPUT_DRAIN_GRACE),
                Some(_) => None,
                None => Some(exited_at + OUTPUT_DRAIN_GRACE),
            };

            if give_up_at.is_some_and(|at| now >= at) {
                tracing::debug!("streaming run: output drain timed out, pipe still held");

                // What the readers have already taken off the pipes is kept. Something still
                // printing adds to it without end, so only what is queued now is taken.
                for _ in 0..stdout_rx.len() {
                    if let Ok(line) = stdout_rx.try_recv() {
                        on_output(OutputLine::Stdout(line.clone()));
                        stdout_lines.push(line);
                    }
                }
                for _ in 0..stderr_rx.len() {
                    if let Ok(line) = stderr_rx.try_recv() {
                        on_output(OutputLine::Stderr(line.clone()));
                        stderr_lines.push(line);
                    }
                }
                break;
            }

            tokio::select! {
                biased;

                line = stdout_rx.recv(), if stdout_open => match line {
                    Some(line) => {
                        on_output(OutputLine::Stdout(line.clone()));
                        stdout_lines.push(line);
                    }
                    None => stdout_open = false,
                },
                line = stderr_rx.recv(), if stderr_open => match line {
                    Some(line) => {
                        on_output(OutputLine::Stderr(line.clone()));
                        stderr_lines.push(line);
                    }
                    None => stderr_open = false,
                },
                _ = tokio::time::sleep(STOP_POLL_INTERVAL) => {}
            }
        }

        // The group leaves the registry before the leader is reaped, so the registry never
        // signals a group ID that may have been recycled. The leader is unreaped here, so the ID
        // is still this run's. A member that closed its output and ignored SIGTERM gets the
        // stop's last signal now.
        if let Some(guard) = tracked.take() {
            if let (Some(_), Some(pgid)) = (guard.release(), pgid) {
                let _ = SignalHandler::send_to_group(pgid as i32, Signal::SIGKILL);
            }
        }

        // A leader that has been seen to exit is taken by the first try. A status that something
        // else took still counts as reaped, with nothing known. A leader that was given up on gets
        // one try. Dropping `child` leaves it to be reaped later.
        let ended = loop {
            let ended = child.reap();
            if ended.is_some() || outlived_kill {
                break ended;
            }
            tokio::time::sleep(STOP_POLL_INTERVAL).await;
        };
        let status = ended.and_then(|ended| ended.status);
        let exit_code = status.and_then(|status| status.code());

        tracing::debug!(?exit_code, "streaming run: returning");
        // Always return output, even on non-zero exit.
        // Caller can check exit_code to determine success/failure.
        Ok(CommandOutput {
            stdout: stdout_lines,
            stderr: stderr_lines,
            exit_code,
            signal: status
                .and_then(|status| std::os::unix::process::ExitStatusExt::signal(&status)),
            outlived_kill: ended.is_none(),
            usage: ended.and_then(|ended| ended.usage),
        })
    }
}

/// Read one pipe of a command to its end, sending each line on until the run is over.
///
/// The run is over once the receiver is gone. The end of the run is looked for during a line too,
/// since a process left behind may never end the one it is printing.
///
/// Bytes that are not UTF-8 are replaced, not treated as an error. A reader that stopped at them
/// would close the pipe, and the command would die at its next write.
async fn read_lines(pipe: impl AsyncRead + Unpin, lines: mpsc::UnboundedSender<String>) {
    let mut reader = BufReader::new(pipe);
    let mut line = Vec::new();

    loop {
        line.clear();

        let read = tokio::select! {
            biased;

            _ = lines.closed() => break,
            read = reader.read_until(b'\n', &mut line) => read,
        };

        match read {
            Ok(0) => return,
            Ok(_) => {}
            Err(e) => {
                tracing::debug!(error = %e, "could not read a command's output");
                return;
            }
        }

        let text = line.strip_suffix(b"\n").unwrap_or(&line);
        let text = text.strip_suffix(b"\r").unwrap_or(text);
        let _ = lines.send(String::from_utf8_lossy(text).into_owned());
    }

    drop(line);
    discard(reader.into_inner()).await;
}

/// Read a pipe to its end and keep nothing.
///
/// A process the run left behind may still hold the pipe. Closing it would kill that process at its
/// next write, and leaving it unread would block the process once the pipe is full.
async fn discard(mut pipe: impl AsyncRead + Unpin) {
    let mut chunk = vec![0; DISCARD_CHUNK];

    while let Ok(1..) = pipe.read(&mut chunk).await {
        tokio::time::sleep(DISCARD_PAUSE).await;
    }
}

/// Wait until the command's leader has exited, without reaping it.
///
/// The zombie leader keeps its process group ID taken, so a signal to the group can never reach
/// a recycled ID. Each SIGCHLD prompts one check. The listener exists before the first check, so
/// an exit between a check and the wait still wakes it.
async fn leader_exit(child: &ManagedChild, children: &mut UnixSignal) {
    while !child.has_exited() {
        if children.recv().await.is_none() {
            tokio::time::sleep(STOP_POLL_INTERVAL).await;
        }
    }
}

/// A line of output from a running command.
#[derive(Debug, Clone)]
pub enum OutputLine {
    /// Standard output line.
    Stdout(String),
    /// Standard error line.
    Stderr(String),
}

impl Default for Executor {
    fn default() -> Self {
        Self::new(None)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    const PROBE: &str = "printf '%s' \"${ZAZ_TEST_ABSENT-unset}\"";

    fn executor_in(shell: &str, dir: &str) -> Executor {
        Executor::new(Some(shell.to_string())).with_working_dir(dir.to_string())
    }

    fn spawn_error<T>(spawned: Result<T, ProcessError>) -> String {
        spawned.err().expect("the spawn went ahead").to_string()
    }

    /// Catches a task, or a hook, whose working directory is missing or is a file failing with an
    /// error that names no path.
    #[tokio::test]
    async fn a_run_to_completion_names_a_bad_working_dir() {
        for dir in ["/nonexistent-zaz-dir", "/bin/sh"] {
            let error = spawn_error(executor_in("/bin/sh", dir).spawn_streaming("true"));
            assert!(
                error.contains(&format!("working directory {dir} is not a directory")),
                "{error}"
            );
        }
    }

    /// The same for a service without a PTY, under a shell given by path and by bare name.
    #[tokio::test]
    async fn a_piped_spawn_names_a_bad_working_dir() {
        for shell in ["/bin/sh", "sh"] {
            let error =
                spawn_error(executor_in(shell, "/nonexistent-zaz-dir").spawn("true", false));
            assert!(
                error.contains("working directory /nonexistent-zaz-dir is not a directory"),
                "{error}"
            );
        }
    }

    /// Catches a missing shell blamed on a working directory that is there.
    #[tokio::test]
    async fn a_missing_shell_is_not_blamed_on_the_working_dir() {
        let executor = executor_in("/nonexistent-zaz-shell", "/tmp");
        let error = executor
            .spawn_streaming("true")
            .err()
            .expect("the spawn went ahead");

        match error {
            ProcessError::Spawn(e) => {
                assert_eq!(e.kind(), std::io::ErrorKind::NotFound);
                assert_eq!(e.raw_os_error(), Some(libc::ENOENT), "{e}");
            }
            other => panic!("expected a spawn failure, got {other}"),
        }
    }

    /// The hook hears about a command spawned either way, with the group a signal would reach.
    /// Catches a spawn path that bypasses the hook, which would leave its group unrecorded.
    #[tokio::test]
    async fn spawn_hook_sees_regular_and_pty_spawns() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        let executor = Executor::new(Some("/bin/sh".to_string())).with_spawn_hook(SpawnHook::new(
            move |pgid, command| record.lock().unwrap().push((pgid, command.to_string())),
        ));

        let mut regular = executor.spawn("exit 0", false).unwrap();
        let mut pty = executor.spawn("exit 1", true).unwrap();
        let expected = vec![
            (regular.id().unwrap(), "exit 0".to_string()),
            (pty.id().unwrap(), "exit 1".to_string()),
        ];

        reaped(&mut regular).await;
        reaped(&mut pty).await;

        assert_eq!(*seen.lock().unwrap(), expected);
    }

    /// Removes a process variable when dropped, so a failed assertion cannot leak it into other
    /// tests.
    struct EnvVarGuard(&'static str);

    impl EnvVarGuard {
        fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
            std::env::set_var(key, value);
            Self(key)
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            std::env::remove_var(self.0);
        }
    }

    /// Poll until the process has exited and is reaped.
    async fn reaped(child: &mut ManagedChild) {
        for _ in 0..500 {
            if child.reap().is_some() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        panic!("the command never exited");
    }

    fn pty_available() -> bool {
        portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .is_ok()
    }

    fn complete_env_without_probe() -> HashMap<OsString, OsString> {
        std::env::set_var("ZAZ_TEST_ABSENT", "inherited");

        let mut env: HashMap<OsString, OsString> = std::env::vars_os().collect();
        env.remove(std::ffi::OsStr::new("ZAZ_TEST_ABSENT"));
        env
    }

    #[test]
    fn new_executor_starts_from_the_inherited_environment() {
        std::env::set_var("ZAZ_TEST_SEEDED", "seeded");

        let executor = Executor::new(Some("/bin/sh".to_string()));

        assert_eq!(
            executor
                .env()
                .get(std::ffi::OsStr::new("ZAZ_TEST_SEEDED"))
                .unwrap(),
            "seeded"
        );
    }

    #[test]
    fn a_non_utf8_inherited_value_does_not_panic_and_survives_into_the_map() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let value = OsString::from_vec(vec![b'o', b'k', 0xff, 0xfe]);
        let _guard = EnvVarGuard::set("ZAZ_TEST_NON_UTF8", &value);

        let executor = Executor::new(Some("/bin/sh".to_string()));

        let held = executor
            .env()
            .get(std::ffi::OsStr::new("ZAZ_TEST_NON_UTF8"))
            .unwrap();
        assert_eq!(held.as_bytes(), value.as_bytes());
    }

    #[tokio::test]
    async fn a_non_utf8_value_reaches_the_command_unchanged() {
        use std::os::unix::ffi::OsStringExt;

        let mut env = complete_env_without_probe();
        env.insert(
            OsString::from("ZAZ_TEST_BYTES"),
            OsString::from_vec(vec![0xff, b'a', 0xfe]),
        );
        let executor = Executor::new(Some("/bin/sh".to_string())).with_env(env);

        let output = executor
            .run("printf '%s' \"$ZAZ_TEST_BYTES\" | od -An -tx1 | tr -d ' \\n'")
            .await
            .unwrap();

        assert_eq!(output.stdout, vec!["ff61fe".to_string()]);
    }

    #[tokio::test]
    async fn variable_absent_from_the_map_is_absent_from_the_command() {
        let executor =
            Executor::new(Some("/bin/sh".to_string())).with_env(complete_env_without_probe());

        let output = executor.run(PROBE).await.unwrap();

        assert_eq!(output.stdout, vec!["unset".to_string()]);
    }

    #[tokio::test]
    async fn variable_present_in_the_map_reaches_the_command() {
        let mut env = complete_env_without_probe();
        env.insert(OsString::from("ZAZ_TEST_ABSENT"), OsString::from("mapped"));
        let executor = Executor::new(Some("/bin/sh".to_string())).with_env(env);

        let output = executor.run(PROBE).await.unwrap();

        assert_eq!(output.stdout, vec!["mapped".to_string()]);
    }

    #[tokio::test]
    async fn variable_absent_from_the_map_is_absent_in_a_pty() {
        if !pty_available() {
            eprintln!("PTY not available in this environment, skipping test");
            return;
        }

        let temp = tempfile::TempDir::new().unwrap();
        let out = temp.path().join("probe.txt");
        let executor =
            Executor::new(Some("/bin/sh".to_string())).with_env(complete_env_without_probe());

        let command = format!("{PROBE} > '{}'", out.display());
        let mut child = executor.spawn(&command, true).unwrap();
        reaped(&mut child).await;

        assert_eq!(std::fs::read_to_string(&out).unwrap(), "unset");
    }

    #[tokio::test]
    async fn a_non_utf8_value_reaches_the_command_unchanged_in_a_pty() {
        use std::os::unix::ffi::OsStringExt;

        if !pty_available() {
            eprintln!("PTY not available in this environment, skipping test");
            return;
        }

        let mut env = complete_env_without_probe();
        env.insert(
            OsString::from("ZAZ_TEST_BYTES"),
            OsString::from_vec(vec![0xff, b'a', 0xfe]),
        );
        let executor = Executor::new(Some("/bin/sh".to_string())).with_env(env);

        let temp = tempfile::TempDir::new().unwrap();
        let out = temp.path().join("bytes.txt");
        let command = format!(
            "printf '%s' \"$ZAZ_TEST_BYTES\" | od -An -tx1 | tr -d ' \\n' > '{}'",
            out.display()
        );
        let mut child = executor.spawn(&command, true).unwrap();
        reaped(&mut child).await;

        assert_eq!(std::fs::read_to_string(&out).unwrap(), "ff61fe");
    }

    /// Catches output already read off the pipes being dropped when the drain gives up, which a
    /// reader slower than the command reaches with nothing still holding the pipes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lines_still_queued_when_the_drain_gives_up_are_kept() {
        let run = Executor::new(None).spawn_streaming("seq 100").unwrap();
        let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&seen);

        let output = run
            .drive(move |_| {
                std::thread::sleep(std::time::Duration::from_millis(10));
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
            .await
            .unwrap();

        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 100);
        assert_eq!(output.stdout.len(), 100);
    }

    /// Catches a reader that stops at the first byte that is not UTF-8. The rest of the output is
    /// then lost, and the closed pipe kills the command at its next write.
    #[tokio::test]
    async fn output_that_is_not_utf8_is_replaced_and_the_rest_is_kept() {
        let output = Executor::new(Some("/bin/sh".to_string()))
            .run("for fd in 1 2; do printf 'a\\377b\\r\\n' >&$fd; sleep 0.2; printf 'more\\n\\nend' >&$fd; done")
            .await
            .unwrap();

        assert_eq!((output.exit_code, output.signal), (Some(0), None));
        let expected = ["a\u{fffd}b", "more", "", "end"];
        assert_eq!(output.stdout, expected);
        assert_eq!(output.stderr, expected);
    }

    /// Kills a test's process group, however the test ends.
    pub(crate) struct KillGroup(pub(crate) u32);

    impl Drop for KillGroup {
        fn drop(&mut self) {
            let _ = SignalHandler::send_to_group(self.0 as i32, Signal::SIGKILL);
        }
    }

    /// Catches a run that never ends because something it left behind keeps printing, which hides
    /// its leader's exit behind a line that is always ready. A reader slower than the printer
    /// makes sure one always is.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_ends_when_its_leader_exits_under_a_flood_of_output() {
        let run = Executor::new(None)
            .spawn_streaming("while :; do echo y; sleep 0.005; done & sleep 0.3")
            .unwrap();
        let _group = KillGroup(run.pgid().unwrap());
        let slow = |_| std::thread::sleep(std::time::Duration::from_millis(10));

        let output = tokio::time::timeout(std::time::Duration::from_secs(5), run.drive(slow))
            .await
            .expect("the leader's exit was never seen")
            .unwrap();

        assert_eq!(output.exit_code, Some(0));
    }

    /// The stop signals a decoy, so the leader outlives its SIGKILL as one stuck in the kernel does.
    /// Catches a run that waits for such a leader without end, whether or not it still prints.
    #[tokio::test]
    async fn a_run_whose_leader_survives_the_kill_is_given_up_on() {
        for command in [
            "echo hi; exec sleep 30",
            "echo hi; while :; do echo y; done",
        ] {
            let executor = Executor::new(Some("/bin/sh".to_string()));
            let mut decoy = executor.spawn("exec sleep 30", false).unwrap();
            let mut run = executor.spawn_streaming(command).unwrap();
            let leader = run.pgid().unwrap();
            let _group = KillGroup(leader);

            let registry = GroupRegistry::new();
            run.tracked = Some(registry.track(decoy.id().unwrap()));
            let stop = run.stopper().unwrap();
            let (printed, mut first_line) = mpsc::unbounded_channel();
            let run = tokio::spawn(run.stream(printed));
            first_line.recv().await.unwrap();
            stop.kill();

            let output = tokio::time::timeout(Duration::from_secs(10), run)
                .await
                .expect("the run never ended")
                .unwrap()
                .unwrap();

            assert!(SignalHandler::is_alive(leader as i32), "the leader died");
            assert!(output.outlived_kill);
            assert_eq!((output.exit_code, output.signal), (None, None));
            assert_eq!(output.stdout[0], "hi");
            assert!(registry.is_empty());
            reaped(&mut decoy).await;
        }
    }

    /// Catches a status taken by another waiter surfacing as a run that could not spawn.
    #[tokio::test]
    async fn a_status_taken_by_another_waiter_is_lost_not_an_error() {
        let run = Executor::new(Some("/bin/sh".to_string()))
            .spawn_streaming("exit 3")
            .unwrap();
        let pid = nix::unistd::Pid::from_raw(run.pgid().unwrap() as i32);
        nix::sys::wait::waitpid(pid, None).unwrap();

        let output = run.collect().await.expect("a lost status is not an error");

        assert_eq!((output.exit_code, output.signal), (None, None));
        assert!(!output.outlived_kill);
        assert_eq!(output.usage, None);
    }

    /// Catches a reaper that loses a status or a usage to another run's.
    #[tokio::test]
    async fn runs_that_end_together_each_keep_their_own_status_and_usage() {
        let executor = Executor::new(Some("/bin/sh".to_string()));
        let runs: Vec<_> = (0..20)
            .map(|_| {
                let executor = executor.clone();
                tokio::spawn(async move { executor.run("exit 3").await })
            })
            .collect();

        for run in runs {
            let output = run.await.unwrap().unwrap();
            assert_eq!(output.exit_code, Some(3));
            assert!(output.usage.is_some());
        }
    }

    /// Catches a peak taken in the kernel's unit, which would miss by 1024 on one system or the
    /// other. The command holds one buffer of 64 MiB.
    #[tokio::test]
    async fn the_peak_memory_of_a_run_is_in_bytes() {
        let output = Executor::new(Some("/bin/sh".to_string()))
            .run("dd if=/dev/zero of=/dev/null bs=67108864 count=1")
            .await
            .unwrap();

        assert_eq!(output.exit_code, Some(0));
        let peak = output.usage.expect("a reaped run has usage").peak_rss_bytes;
        assert!((64 << 20..1 << 30).contains(&peak), "{peak}");
    }
}
