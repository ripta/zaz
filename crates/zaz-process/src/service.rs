//! Service process management.

use crate::executor::{output_channel, CommandEnd, OutputLine, StreamingRun};
use crate::groups::{GroupRegistry, RunStop};
use crate::pty::{ManagedChild, OutputPipes};
use crate::reaper::Usage;
use crate::{Executor, ProcessError, SignalHandler};
use nix::sys::signal::Signal;
use std::os::unix::process::ExitStatusExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use zaz_config::{RestartHold, ServiceCommand, Silence};

/// A service's `silence`, shared by everything that reads it.
///
/// A service's readers and its hook drivers outlive the `Service` that started them. A descendant
/// can hold a pipe open past a restart, and a service can survive its force kill. A reload that
/// changes only `silence` rebuilds the service, so the old readers need the new value too. Every
/// build of a service in one group therefore shares one cell, which a reload updates when it
/// commits. A task keeps the value it started with and has no cell.
#[derive(Debug, Clone)]
pub struct LiveSilence(Arc<Mutex<Silence>>);

impl LiveSilence {
    /// A cell holding `silence`.
    pub fn new(silence: Silence) -> Self {
        Self(Arc::new(Mutex::new(silence)))
    }

    /// The value now.
    pub fn get(&self) -> Silence {
        *self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Replace the value for every holder of the cell.
    pub fn set(&self, silence: Silence) {
        *self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = silence;
    }
}

/// Minimum restart delay.
const MIN_RESTART_DELAY: Duration = Duration::from_millis(500);

/// Maximum restart delay.
const MAX_RESTART_DELAY: Duration = Duration::from_secs(8);

/// Multiplier for exponential backoff.
const BACKOFF_MULTIPLIER: u32 = 2;

/// Grace period before escalating to SIGKILL when a service sets no `stop_timeout`.
const DEFAULT_STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a `kill_command` gets to end its service when the service sets no `kill_timeout`.
const DEFAULT_KILL_TIMEOUT: Duration = Duration::from_secs(10);

/// Gap between `ready_check` runs when a service sets no `ready_poll_interval`.
const DEFAULT_READY_POLL_INTERVAL: Duration = Duration::from_millis(100);

fn stop_timeout_of(config: &ServiceCommand) -> Duration {
    config
        .stop_timeout
        .map(|t| t.as_duration())
        .unwrap_or(DEFAULT_STOP_TIMEOUT)
}

fn kill_timeout_of(config: &ServiceCommand) -> Duration {
    config
        .kill_timeout
        .map(|t| t.as_duration())
        .unwrap_or(DEFAULT_KILL_TIMEOUT)
}

/// How long a `ready_check` may keep failing when a service sets no `ready_timeout`.
///
/// Longer than the stop timeout because legitimate startup times vary far more widely than
/// shutdowns do. A JVM warming up or a container running an entrypoint script would trip a
/// ten-second window that a graceful shutdown never gets near.
const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(30);

/// How many characters of a failed probe's output the readiness timeout message carries.
const READY_FAILURE_OUTPUT_LIMIT: usize = 400;

/// Information about a service that has exited.
#[derive(Debug)]
pub struct ServiceExitInfo {
    /// How long the service was running before it exited.
    pub duration: Duration,
    /// The exit code. None for a death by signal, or for a status that was lost.
    pub exit_code: Option<i32>,
    /// The signal that killed it. None for an exit, or for a status that was lost.
    pub signal: Option<i32>,

    /// What the process used over its whole lifetime. Absent when it was not measured, which is not
    /// zero.
    pub usage: Option<Usage>,
}

impl ServiceExitInfo {
    /// Whether the run lasted long enough to reset the crash backoff.
    pub fn ran_long(&self) -> bool {
        self.duration > MAX_RESTART_DELAY
    }
}

/// State of a service process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceState {
    /// Not yet started.
    Stopped,

    /// Currently running.
    Running,

    /// Waiting to restart after crash.
    Backoff,

    /// Shutting down.
    Stopping,
}

/// Make `run` killable from outside its driver, by recording its group in a registry of its own.
///
/// A kill through the handle cannot reach the group once the driver has moved on to reap its leader.
fn killable(run: StreamingRun) -> (StreamingRun, Option<RunStop>) {
    let run = run.tracked_in(&GroupRegistry::new());
    let group = run.stopper();

    (run, group)
}

/// A lifecycle hook process the daemon started for this service.
///
/// The run itself is driven by a detached task, so a cancelled poll can never drop the
/// child. The service keeps only what the stop deadline needs: the process group to
/// signal, and the flag that task raises once the run is over.
struct TrackedHook {
    group: RunStop,
    finished: Arc<AtomicBool>,
}

/// A hook still running after the stop it belonged to was over.
///
/// The stop's deadlines live on the service and describe its current child, so an exit
/// clears them and the next start must not inherit them. The hook keeps the bound it was
/// started under here instead, where it can only ever reach the hook's own process group.
struct OutlivingHook {
    hook: TrackedHook,
    deadline: Instant,
    expired: ExpiredDeadline,
}

/// How far a stop or kill hook's driver has got with the hook's output.
///
/// The hook's process can be done while its driver is still forwarding what it printed, and its
/// footer always comes after. `finished` cannot say when that ends, since it rises with the process.
/// A shutdown waits on `done` instead, and reads `forwarded` to tell a driver that is still making
/// progress from one that stalled.
#[derive(Debug, Clone, Default)]
struct HookOutput {
    done: Arc<AtomicBool>,
    forwarded: Arc<AtomicU64>,
}

/// Held by a hook's driver until it has logged the hook's footer. Counts each line it forwards,
/// and marks the hook's output done when dropped.
#[derive(Debug)]
pub struct HookOutputGuard(HookOutput);

impl HookOutputGuard {
    /// Count one forwarded line.
    pub fn record_line(&self) {
        self.0.forwarded.fetch_add(1, Ordering::Relaxed);
    }
}

impl Drop for HookOutputGuard {
    fn drop(&mut self) {
        self.0.done.store(true, Ordering::Release);
    }
}

/// A lifecycle hook handed to the caller to drive to completion.
///
/// Driving it elsewhere is what keeps a cancelled poll from dropping the hook's child. The
/// service that issued this handle already recorded the process group, so it can still kill
/// a hook that outlives the stop timeout.
pub struct HookRun {
    run: StreamingRun,
    output: HookOutput,

    // The guard lives on the handle rather than inside `stream`, so a driver dropped before
    // it was ever polled still clears the flag. Reporting a hook nobody is driving as
    // running would stall every later poll of the service.
    _guard: FinishedOnDrop,
}

impl HookRun {
    /// Drive the hook to completion, streaming its output through the channel.
    pub async fn stream(
        self,
        output_tx: mpsc::Sender<OutputLine>,
    ) -> Result<CommandEnd, ProcessError> {
        let _guard = self._guard;

        self.run.stream(output_tx).await
    }

    /// The guard the driver holds until the hook's footer is logged. Take it before the driver
    /// is spawned, so a driver dropped before it runs still marks the output done.
    pub fn output_guard(&self) -> HookOutputGuard {
        HookOutputGuard(self.output.clone())
    }
}

/// Raises a hook's finished flag however its run ends, including a dropped driver.
struct FinishedOnDrop(Arc<AtomicBool>);

impl Drop for FinishedOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// A cleanup hook the daemon started for this service.
///
/// The hook has no stop deadline. Its owner decides when it ends, by letting it run or by
/// killing its process group. Two flags describe it. `finished` rises when the run ends. `done`
/// rises once the driver has logged the hook's footer, and gates the spawn the hook precedes.
struct TrackedCleanup {
    group: Option<RunStop>,
    finished: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
}

/// A cleanup hook handed to the caller to drive to completion.
pub struct CleanupRun {
    run: StreamingRun,
    done: Arc<AtomicBool>,

    // Raises the finished flag however the run ends, including a driver dropped before it was
    // ever polled.
    _guard: FinishedOnDrop,
}

impl CleanupRun {
    /// Drive the hook to completion, streaming its output through the channel.
    pub async fn stream(
        self,
        output_tx: mpsc::Sender<OutputLine>,
    ) -> Result<CommandEnd, ProcessError> {
        let _guard = self._guard;

        self.run.stream(output_tx).await
    }

    /// A guard that marks the hook done when it is dropped. The driver holds it until the
    /// hook's footer is logged, so the spawn that waits on the hook comes after the footer.
    pub fn done_guard(&self) -> CleanupDoneGuard {
        CleanupDoneGuard(Arc::clone(&self.done))
    }
}

/// Marks a cleanup hook done on drop.
pub struct CleanupDoneGuard(Arc<AtomicBool>);

impl Drop for CleanupDoneGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// A readiness probe the daemon started for this service.
///
/// The run is driven by a detached task, so only what a later tick needs stays here: the
/// process group to kill if the window closes on a probe still running, the flags that task
/// raises, and whatever the probe printed if it reported not-ready.
struct TrackedProbe {
    group: Option<RunStop>,
    finished: Arc<AtomicBool>,
    passed: Arc<AtomicBool>,
    failure: Arc<Mutex<Option<String>>>,
}

impl TrackedProbe {
    /// Take what this probe printed when it failed, leaving the slot empty.
    fn take_failure(&self) -> Option<String> {
        self.failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }
}

/// The window a service spends spawned but not yet reporting ready.
///
/// Modelled on `stop_deadline`: the window lives on the service and `poll_readiness` decides
/// against a caller-supplied `now`, so readiness needs no clock of its own and stays testable
/// without one.
struct ReadyState {
    started_at: Instant,
    deadline: Instant,
    next_attempt: Instant,
    probe: Option<TrackedProbe>,
    attempts: u32,

    /// Set once a window past its deadline has handed out the probe it still owed. It is
    /// when that probe's time runs out.
    owed_probe_deadline: Option<Instant>,

    /// What the most recent failing probe printed, kept across probes for the message a
    /// readiness timeout logs.
    last_failure: Option<String>,
}

/// What a readiness tick calls for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadyPoll {
    /// The service has no `ready_check`, or its readiness is already settled.
    Idle,

    /// Still inside the window, with no probe due this tick.
    Waiting,

    /// A probe is due. The caller expands `ready_check` and hands the run back through
    /// `begin_ready_probe`.
    Due {
        /// True for the first probe of this window, which is where the check is worth naming
        /// in the log. Naming it on all three hundred would drown out the service's own
        /// output.
        first: bool,
    },

    /// A probe exited zero. The service is ready.
    Passed {
        /// How long the service spent waiting to report ready.
        waited: Duration,
    },

    /// The window closed with no probe reporting ready.
    TimedOut {
        /// How long the service was given before it was given up on.
        waited: Duration,

        /// What the last failing probe printed, absent when no probe ever finished.
        last_failure: Option<String>,
    },
}

/// A readiness probe handed to the caller to drive to completion.
///
/// The poll branch that starts a probe is cancelled whenever an API command arrives, and an
/// attached TUI asks for status twice a second. A probe awaited there would be dropped
/// mid-run on every one of those, so any check slower than that cadence would never finish.
/// Driving it from a detached task is what makes a slow check workable at all.
///
/// The outcome lands in the flags the service kept rather than being returned, since the
/// tick that reads it is a later one than the tick that started the run.
pub struct ReadyProbeRun {
    run: StreamingRun,
    passed: Arc<AtomicBool>,
    failure: Arc<Mutex<Option<String>>>,

    // Same placement as `HookRun`: on the handle, so a driver dropped before it was ever
    // polled still clears the flag and lets the next tick start a fresh probe.
    _guard: FinishedOnDrop,
}

impl ReadyProbeRun {
    /// Drive the probe to completion and record whether the service reported ready.
    ///
    /// A zero exit means ready. Every other ending means not yet, and what the check printed
    /// is kept for the message a readiness timeout logs.
    pub async fn run(self) {
        let Self {
            run,
            passed,
            failure,
            _guard,
        } = self;

        let (output_tx, mut output_rx) = output_channel();
        let mut said = ProbeWords::default();
        let heard = async {
            while let Some(line) = output_rx.recv().await {
                said.hear(line);
            }
        };
        let (end, ()) = tokio::join!(run.stream(output_tx), heard);

        let message = match end {
            Ok(end) if end.exit_code == Some(0) => {
                passed.store(true, Ordering::Release);
                return;
            }
            Ok(end) => describe_failed_probe(&end, &said),
            Err(e) => format!("could not run: {}", e),
        };

        *failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(message);
    }
}

/// The start of what a readiness probe printed, which is all its failure message shows.
#[derive(Debug, Default)]
struct ProbeWords {
    stdout: String,
    stderr: String,
}

impl ProbeWords {
    /// Add a line, unless it is blank or its stream already fills the message.
    fn hear(&mut self, line: OutputLine) {
        let (said, line) = match line {
            OutputLine::Stdout(line) => (&mut self.stdout, line.text),
            OutputLine::Stderr(line) => (&mut self.stderr, line.text),
        };

        // The limit counts characters, and none takes more than 4 bytes.
        if line.trim().is_empty() || said.len() > READY_FAILURE_OUTPUT_LIMIT * 4 {
            return;
        }

        if !said.is_empty() {
            said.push_str("; ");
        }
        said.push_str(&line);
    }
}

/// Render a probe that reported not-ready: how it ended, then what it printed.
///
/// An operator reading a readiness timeout wants the check's own words. A bare exit code
/// says the check failed without saying what it saw.
fn describe_failed_probe(end: &CommandEnd, said: &ProbeWords) -> String {
    let ending = match end.exit_code {
        Some(code) => format!("exit code {}", code),
        None => "killed by a signal".to_string(),
    };

    let printed: Vec<&str> = [said.stdout.as_str(), said.stderr.as_str()]
        .into_iter()
        .filter(|said| !said.is_empty())
        .collect();

    if printed.is_empty() {
        return ending;
    }

    let joined = printed.join("; ");
    let truncated: String = joined.chars().take(READY_FAILURE_OUTPUT_LIMIT).collect();
    let ellipsis = if truncated.len() < joined.len() {
        "..."
    } else {
        ""
    };

    format!("{}: {}{}", ending, truncated, ellipsis)
}

/// The kill step an expired stop timeout reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillAction {
    /// SIGKILL went to the service's own process group.
    SentSignal,

    /// The service configures `kill_command`. The caller runs it as a hook.
    RunKillCommand,
}

/// Which of a stop's two deadlines expired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpiredDeadline {
    /// The stop timeout, which the service had to exit within.
    Stop,

    /// The kill timeout, which the `kill_command` had to end the service within.
    Kill,
}

/// What an expired deadline of a service's stop called for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StopEscalation {
    /// The deadline that expired.
    pub expired: ExpiredDeadline,

    /// A hook was still running when the timeout expired, so its process group was killed
    /// before the service's own kill step.
    pub killed_hook: bool,

    /// The kill step taken against the service, absent when the service was already gone or
    /// the signal could not be delivered.
    pub action: Option<KillAction>,
}

/// Manages a long-running service process.
pub struct Service {
    config: ServiceCommand,
    executor: Executor,
    child: Option<ManagedChild>,
    state: ServiceState,
    restart_delay: Duration,
    last_start: Option<Instant>,
    stop_deadline: Option<Instant>,
    kill_deadline: Option<Instant>,

    /// A stop or restart signal went out to the running child. Its exit was asked for, so it is
    /// no crash and leaves the backoff alone. Unlike `stop_deadline`, it survives the escalation
    /// to SIGKILL, and clears only when the exit is reaped or a new child spawns.
    stop_requested: bool,

    hook: Option<TrackedHook>,
    outliving_hooks: Vec<OutlivingHook>,
    hook_outputs: Vec<HookOutput>,
    cleanup: Option<TrackedCleanup>,
    ready: Option<ReadyState>,

    /// How long the process that runs now, or ran last, took to pass its readiness check.
    ready_after: Option<Duration>,
    silence: LiveSilence,
}

impl Service {
    /// Create a new service manager.
    pub fn new(config: ServiceCommand, executor: Executor) -> Self {
        let silence = LiveSilence::new(config.silence);

        Self {
            config,
            executor,
            child: None,
            state: ServiceState::Stopped,
            restart_delay: MIN_RESTART_DELAY,
            last_start: None,
            stop_deadline: None,
            kill_deadline: None,
            stop_requested: false,
            hook: None,
            outliving_hooks: Vec::new(),
            hook_outputs: Vec::new(),
            cleanup: None,
            ready: None,
            ready_after: None,
            silence,
        }
    }

    /// Get the service name.
    pub fn name(&self) -> &str {
        self.config.name()
    }

    /// Get the configured command template, before variable expansion.
    pub fn command_template(&self) -> &str {
        &self.config.command
    }

    /// Get the configured cleanup command template, before variable expansion.
    ///
    /// Returns None when the service has no cleanup hook.
    pub fn cleanup_command_template(&self) -> Option<&str> {
        self.config.cleanup_command.as_deref()
    }

    /// Get the configured stop command template, before variable expansion.
    ///
    /// Returns None when the service is stopped by a signal to its process group.
    pub fn stop_command_template(&self) -> Option<&str> {
        self.config.stop_command.as_deref()
    }

    /// Get the configured kill command template, before variable expansion.
    ///
    /// Returns None when the service is force killed by a signal to its process group.
    pub fn kill_command_template(&self) -> Option<&str> {
        self.config.kill_command.as_deref()
    }

    /// Get the configured readiness check template, before variable expansion.
    ///
    /// Returns None when the service counts as ready the moment it spawns.
    pub fn ready_check_template(&self) -> Option<&str> {
        self.config.ready_check.as_deref()
    }

    /// How long the service waits between `ready_check` runs.
    pub fn ready_poll_interval(&self) -> Duration {
        self.config
            .ready_poll_interval
            .map(|t| t.as_duration())
            .unwrap_or(DEFAULT_READY_POLL_INTERVAL)
    }

    /// How long the service's `ready_check` may keep failing before it is given up on.
    pub fn ready_timeout(&self) -> Duration {
        self.config
            .ready_timeout
            .map(|t| t.as_duration())
            .unwrap_or(DEFAULT_READY_TIMEOUT)
    }

    /// Whether a restart of the service waits while it is still starting.
    pub fn restart_hold(&self) -> &RestartHold {
        self.config.restart_hold()
    }

    /// Get the log suppression level in force for this service.
    pub fn silence(&self) -> Silence {
        self.silence.get()
    }

    /// The cell the service's `silence` lives in. Readers hold a clone and read it per line.
    pub fn live_silence(&self) -> LiveSilence {
        self.silence.clone()
    }

    /// Take over `earlier`'s cell, which carries on with this service's configured `silence`.
    ///
    /// A rebuilt service calls this with the cell of the build it replaces, so readers still
    /// attached to the old build mark by the new value.
    pub fn adopt_silence(&mut self, earlier: LiveSilence) {
        earlier.set(self.config.silence);
        self.silence = earlier;
    }

    /// Get the current state.
    pub fn state(&self) -> ServiceState {
        self.state
    }

    /// Get the process ID if running.
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().and_then(|c| c.id())
    }

    /// Spawn the pre-spawn cleanup hook with the given fully expanded command.
    ///
    /// The handle is driven by the caller, so the hook outlives the tick that started it. The
    /// hook runs under the service's own working directory and environment, which the
    /// group-level executor does not carry. It always runs without a PTY, so its stdout and
    /// stderr stay separable, and in its own process group, so `kill_cleanup` can end it.
    ///
    /// A cleanup hook gets no stop deadline and no timeout.
    pub fn begin_cleanup(&mut self, command: &str) -> Result<CleanupRun, ProcessError> {
        let (run, group) = killable(self.executor.spawn_streaming(command)?);
        let finished = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));

        self.cleanup = Some(TrackedCleanup {
            group,
            finished: Arc::clone(&finished),
            done: Arc::clone(&done),
        });

        Ok(CleanupRun {
            run,
            done,
            _guard: FinishedOnDrop(finished),
        })
    }

    /// Returns true until the cleanup hook this service started has run to its end and the
    /// driver has logged its footer.
    pub fn cleanup_running(&self) -> bool {
        self.cleanup
            .as_ref()
            .is_some_and(|cleanup| !cleanup.done.load(Ordering::Acquire))
    }

    /// Kill the process group of a cleanup hook that is still running. Returns true if a kill
    /// was delivered.
    ///
    /// The driver is left alone, since it reaps the child and logs the footer.
    pub fn kill_cleanup(&self) -> bool {
        let Some(cleanup) = &self.cleanup else {
            return false;
        };
        let Some(group) = &cleanup.group else {
            return false;
        };
        let pgid = group.pgid();

        if cleanup.finished.load(Ordering::Acquire) {
            return false;
        }

        tracing::warn!(name = %self.config.name(), pgid, "killing the cleanup hook");

        match group.signal_group(Signal::SIGKILL) {
            Some(Ok(())) => true,
            Some(Err(e)) => {
                tracing::warn!(
                    name = %self.config.name(),
                    pgid,
                    error = %e,
                    "could not kill the cleanup hook; it has most likely already exited"
                );
                false
            }
            None => false,
        }
    }

    /// Spawn a stop or kill hook with the given fully expanded command, recording its
    /// process group so a hook that outlives the stop timeout can be killed.
    ///
    /// The returned handle is driven by the caller rather than here, since a hook outlives
    /// the poll tick that started it. The cleanup hook does not go through this: it runs
    /// before a spawn, when no stop timeout is running, and `begin_cleanup` owns it.
    pub fn begin_hook(&mut self, command: &str) -> Result<HookRun, ProcessError> {
        let (run, group) = killable(self.executor.spawn_streaming(command)?);
        let finished = Arc::new(AtomicBool::new(false));

        // A second stop can begin while the first one's hook is still running. That hook
        // keeps its own bound rather than being forgotten when the slot is reused.
        self.set_aside_running_hook();

        if let Some(group) = group {
            self.hook = Some(TrackedHook {
                group,
                finished: Arc::clone(&finished),
            });
        }

        let output = HookOutput::default();
        self.hook_outputs
            .retain(|output| !output.done.load(Ordering::Acquire));
        self.hook_outputs.push(output.clone());

        Ok(HookRun {
            run,
            output,
            _guard: FinishedOnDrop(finished),
        })
    }

    /// The lines forwarded so far by the drivers of this service's stop and kill hooks that have
    /// not logged their footers yet. `None` once every one has.
    ///
    /// A caller about to let go of the service's output waits while this is `Some`, and reads the
    /// count to see whether the drivers are still making progress.
    pub fn pending_hook_output(&mut self) -> Option<u64> {
        self.hook_outputs
            .retain(|output| !output.done.load(Ordering::Acquire));

        if self.hook_outputs.is_empty() {
            return None;
        }

        Some(
            self.hook_outputs
                .iter()
                .map(|output| output.forwarded.load(Ordering::Relaxed))
                .sum(),
        )
    }

    /// Returns true while a stop or kill hook this service started is still running. That
    /// includes a hook that outlived the stop it belonged to.
    pub fn has_running_hook(&self) -> bool {
        let current = self
            .hook
            .as_ref()
            .is_some_and(|hook| !hook.finished.load(Ordering::Acquire));

        current || self.has_outliving_hook()
    }

    fn has_outliving_hook(&self) -> bool {
        self.outliving_hooks
            .iter()
            .any(|outliving| !outliving.hook.finished.load(Ordering::Acquire))
    }

    /// Move a hook that is still running out of the service's slot, keeping the deadline it
    /// was started under.
    ///
    /// A kill hook runs under the kill deadline, which is only ever armed once the stop
    /// deadline has cleared. A hook with neither armed began against a service that had no
    /// child to stop, so its window opens now.
    fn set_aside_running_hook(&mut self) {
        let Some(hook) = self.hook.take() else {
            return;
        };

        if hook.finished.load(Ordering::Acquire) {
            return;
        }

        let (deadline, expired) = match (self.stop_deadline, self.kill_deadline) {
            (Some(deadline), _) => (deadline, ExpiredDeadline::Stop),
            (None, Some(deadline)) => (deadline, ExpiredDeadline::Kill),
            (None, None) => (Instant::now() + self.stop_timeout(), ExpiredDeadline::Stop),
        };

        self.outliving_hooks.push(OutlivingHook {
            hook,
            deadline,
            expired,
        });
    }

    /// Start the stop timeout without sending a signal, for a service whose `stop_command`
    /// replaced the signal.
    ///
    /// Mirrors the guard in `stop`: a service with no live child owes no exit, so arming a
    /// deadline against it would escalate at nothing. A hook already started for such a
    /// service is still bounded by the stop timeout, on its own.
    pub fn arm_stop_deadline(&mut self) {
        if self.child.as_ref().and_then(|child| child.id()).is_none() {
            self.set_aside_running_hook();
            return;
        }

        self.ready = None;
        self.stop_deadline = Some(Instant::now() + self.stop_timeout());
        self.stop_requested = true;
    }

    /// Open a readiness window for a service that just spawned. Does nothing for a service
    /// with no `ready_check`, which counts as ready the moment it starts.
    ///
    /// The first probe is due immediately. A service that is already accepting work should
    /// not have to sit through a poll interval before it can say so.
    pub fn arm_readiness(&mut self) {
        if self.config.ready_check.is_none() {
            return;
        }

        let now = Instant::now();

        self.ready = Some(ReadyState {
            started_at: now,
            deadline: now + self.ready_timeout(),
            next_attempt: now,
            probe: None,
            attempts: 0,
            owed_probe_deadline: None,
            last_failure: None,
        });
    }

    /// Returns true while the service is spawned but has not yet reported ready.
    pub fn awaiting_readiness(&self) -> bool {
        self.ready.is_some()
    }

    /// Close the readiness window for a check that cannot be run at all, such as one whose
    /// variables do not expand or whose shell will not spawn.
    ///
    /// Neither gets better inside the window, so polling on to the timeout would only repeat
    /// the same failure every interval. The caller decides what the service's status becomes.
    pub fn abandon_readiness(&mut self) {
        self.kill_running_probe();
        self.ready = None;
    }

    /// Decide what an open readiness window owes this tick, against a caller-supplied `now`.
    ///
    /// Pure and non-awaiting, the same shape as `enforce_stop_deadline`. The probe itself
    /// runs detached, so all this does is read the flags its driver raised and hand back the
    /// next step.
    ///
    /// Both `Passed` and `TimedOut` close the window, so readiness settles once per spawn and
    /// a service given up on is not polled forever. A restart opens a fresh window.
    ///
    /// A probe that passed wins over a deadline reached in the same tick. The check did
    /// report ready, and the window is there to bound waiting, not to overrule an answer that
    /// is already in.
    ///
    /// A window that has never dispatched a probe cannot time out. A `ready_timeout` too
    /// short to contain one poll tick still gets its one check.
    ///
    /// Nor can a window time out while it owes a probe. A caller that polls late, past a
    /// probe that fell due inside the window, gets that probe as `Due` once before the
    /// timeout.
    pub fn poll_readiness(&mut self, now: Instant) -> ReadyPoll {
        let Some(ready) = self.ready.as_mut() else {
            return ReadyPoll::Idle;
        };

        let waited = now.saturating_duration_since(ready.started_at);
        let expired = now >= ready.deadline;

        let mut probe_running = false;
        if let Some(probe) = ready.probe.take() {
            if !probe.finished.load(Ordering::Acquire) {
                probe_running = true;
                ready.probe = Some(probe);
            } else if probe.passed.load(Ordering::Acquire) {
                self.ready = None;
                self.ready_after = Some(waited);
                return ReadyPoll::Passed { waited };
            } else if let Some(failure) = probe.take_failure() {
                ready.last_failure = Some(failure);
            }
        }

        // A window owes one probe before it can close. A `ready_timeout` shorter than a poll
        // tick, zero included, means run the check and give up, not give up without running
        // it. Once the probe is dispatched the deadline applies as usual, so a check that
        // hangs is still killed rather than holding the window open.
        if !expired || ready.attempts == 0 {
            if probe_running || now < ready.next_attempt {
                return ReadyPoll::Waiting;
            }

            return ReadyPoll::Due {
                first: ready.attempts == 0,
            };
        }

        // The caller may not have polled for a while, and a probe that fell due inside the
        // window may never have run. The window owes that one probe before it closes, or a
        // service that became ready during the gap is reported as timed out.
        //
        // The owed probe gets the time it would have had left when it fell due. A check that
        // hangs is still killed, and a late poll never buys more than the window allowed.
        match ready.owed_probe_deadline {
            Some(owed_until) if probe_running && now < owed_until => return ReadyPoll::Waiting,
            Some(_) => {}
            None if !probe_running && ready.next_attempt <= ready.deadline => {
                let left = ready.deadline.duration_since(ready.next_attempt);
                ready.owed_probe_deadline = Some(now + left);

                return ReadyPoll::Due { first: false };
            }
            None => {}
        }

        let last_failure = ready.last_failure.take();

        // A probe outliving the window it belongs to is orphaned the moment the window
        // closes, so its process group goes with it. Leaving it would leak a shell per
        // service that never came up.
        self.kill_running_probe();
        self.ready = None;

        ReadyPoll::TimedOut {
            waited,
            last_failure,
        }
    }

    /// Spawn a readiness probe with the given fully expanded command, recording its process
    /// group so a probe still running when the window closes can be killed.
    ///
    /// The returned handle is driven by the caller rather than here, since a probe outlives
    /// the poll tick that started it.
    ///
    /// The next attempt is scheduled from the start of this probe rather than from its end,
    /// which makes the interval a floor on the gap between starts. A probe slower than its
    /// interval simply runs back to back. Probes never overlap either way, since a window
    /// holding one reports `Waiting` until it finishes.
    pub fn begin_ready_probe(&mut self, command: &str) -> Result<ReadyProbeRun, ProcessError> {
        let next_attempt = Instant::now() + self.ready_poll_interval();
        if let Some(ready) = self.ready.as_mut() {
            ready.next_attempt = next_attempt;
            ready.attempts += 1;
        }

        let (run, group) = killable(self.executor.spawn_streaming(command)?);
        let finished = Arc::new(AtomicBool::new(false));
        let passed = Arc::new(AtomicBool::new(false));
        let failure = Arc::new(Mutex::new(None));

        if let Some(ready) = self.ready.as_mut() {
            ready.probe = Some(TrackedProbe {
                group,
                finished: Arc::clone(&finished),
                passed: Arc::clone(&passed),
                failure: Arc::clone(&failure),
            });
        }

        Ok(ReadyProbeRun {
            run,
            passed,
            failure,
            _guard: FinishedOnDrop(finished),
        })
    }

    /// Kill the process group of a readiness probe that is still running. Returns true if
    /// one was.
    fn kill_running_probe(&self) -> bool {
        let Some(probe) = self.ready.as_ref().and_then(|ready| ready.probe.as_ref()) else {
            return false;
        };

        if probe.finished.load(Ordering::Acquire) {
            return false;
        }

        let Some(group) = &probe.group else {
            return false;
        };
        let pgid = group.pgid();

        tracing::warn!(
            name = %self.config.name(),
            pgid = pgid,
            "ready timeout expired with a check still running, killing it"
        );

        match group.signal_group(Signal::SIGKILL) {
            Some(Ok(())) => true,
            Some(Err(e)) => {
                tracing::warn!(
                    name = %self.config.name(),
                    pgid = pgid,
                    error = %e,
                    "could not kill readiness check; it has most likely already exited"
                );
                false
            }
            None => false,
        }
    }

    /// Start the service with the given fully expanded command.
    ///
    /// Variable expansion happens at the caller layer so the service does not
    /// need to know about `zaz_vars` or the engine's expansion context.
    ///
    /// Returns true when a process was spawned. A service whose state is still `Running` is
    /// left alone and reports false, so a caller never stamps a start that did not happen.
    pub fn start(&mut self, command: &str) -> Result<bool, ProcessError> {
        if self.state == ServiceState::Running {
            return Ok(false);
        }

        tracing::info!(name = %self.config.name(), "starting service");

        let child = self.executor.spawn(command, !self.config.no_pty)?;
        self.child = Some(child);
        self.state = ServiceState::Running;
        self.last_start = Some(Instant::now());
        self.stop_deadline = None;
        self.kill_deadline = None;
        self.stop_requested = false;
        self.ready = None;
        self.ready_after = None;

        Ok(true)
    }

    /// How long the service gets to exit after a stop signal before it is force killed.
    pub fn stop_timeout(&self) -> Duration {
        stop_timeout_of(&self.config)
    }

    /// How long a `kill_command` gets to end the service before SIGKILL takes over.
    pub fn kill_timeout(&self) -> Duration {
        kill_timeout_of(&self.config)
    }

    /// The longest a stop of this service can take: the stop timeout, then the kill timeout
    /// when a `kill_command` does the force kill.
    pub fn stop_budget(&self) -> Duration {
        Self::stop_budget_of(&self.config)
    }

    /// The longest a stop of a service built from `config` can take.
    ///
    /// This answers for a config whose services are not built yet, such as one a reload is
    /// about to apply.
    pub fn stop_budget_of(config: &ServiceCommand) -> Duration {
        if config.kill_command.is_some() {
            stop_timeout_of(config) + kill_timeout_of(config)
        } else {
            stop_timeout_of(config)
        }
    }

    /// Returns true while the service owes an exit within its stop timeout, or its
    /// `kill_command` owes one within the kill timeout. A hook that outlived its stop keeps
    /// this true until it ends or `enforce_hook_deadline` kills it.
    pub fn has_stop_deadline(&self) -> bool {
        self.stop_deadline.is_some() || self.kill_deadline.is_some() || self.has_outliving_hook()
    }

    /// Send restart signal to the service.
    ///
    /// The stop timeout is armed even when the signal fails, as `stop` does, so the escalation
    /// still reaches a service the signal could not.
    pub fn signal_restart(&mut self) -> Result<(), ProcessError> {
        if let Some(child) = &self.child {
            if let Some(pid) = child.id() {
                let signal = SignalHandler::to_nix_signal(self.config.signal());
                tracing::info!(
                    name = %self.config.name(),
                    pid = pid,
                    signal = ?signal,
                    "sending restart signal"
                );
                let sent = SignalHandler::send_to_group(pid as i32, signal);

                self.ready = None;
                self.stop_deadline = Some(Instant::now() + self.stop_timeout());
                self.stop_requested = true;

                // A group holding only the exited leader refuses the signal on macOS.
                if !child.has_exited() {
                    sent?;
                }
            }
        }
        Ok(())
    }

    /// Stop the service gracefully (SIGTERM).
    ///
    /// The stop timeout is armed even when the signal fails, so the escalation still reaches a
    /// service the signal could not.
    pub fn stop(&mut self) -> Result<(), ProcessError> {
        self.state = ServiceState::Stopping;

        if let Some(child) = &self.child {
            if let Some(pid) = child.id() {
                tracing::info!(name = %self.config.name(), pid = pid, "stopping service");
                let sent = SignalHandler::send_to_group(pid as i32, Signal::SIGTERM);

                self.ready = None;
                self.stop_deadline = Some(Instant::now() + self.stop_timeout());
                self.stop_requested = true;

                if !child.has_exited() {
                    sent?;
                }
            }
        }

        Ok(())
    }

    /// Force kill the service if a deadline of its stop has elapsed. Returns what the expired
    /// deadline called for, or None while the service is still inside its window.
    ///
    /// The stop deadline is armed by whichever of `signal_restart`, `stop`, or
    /// `arm_stop_deadline` began the stop, and is one-shot. It clears whether or not the kill
    /// lands, so a caller polling this cannot spin forever on a process it is unable to kill.
    ///
    /// A service with a `kill_command` gets a second deadline, armed when the first one hands
    /// the kill to that command. The command has the kill timeout to end the service. Past
    /// it the command is killed and SIGKILL goes to the service's own process group, so a
    /// kill command that hangs or fails cannot leave the stop open for good.
    ///
    /// A hook still running at this point outlived the window the whole stop is bounded by,
    /// so its process group is killed first. Leaving it would reproduce, one level removed,
    /// the orphan it exists to prevent.
    ///
    /// A signal that fails is logged rather than returned. The group can exit between the
    /// caller's liveness check and this signal, and a stop must not be blocked by a service
    /// that is already gone.
    ///
    /// The child stays so the ordinary `check` path reaps the exit and schedules the
    /// restart. Dropping it here would strand a restarting service with no exit for anyone
    /// to observe.
    pub fn enforce_stop_deadline(&mut self, now: Instant) -> Option<StopEscalation> {
        if self.stop_deadline.is_some_and(|deadline| now >= deadline) {
            return Some(self.escalate_past_stop_timeout(now));
        }

        if self.kill_deadline.is_some_and(|deadline| now >= deadline) {
            return Some(self.escalate_past_kill_timeout());
        }

        None
    }

    /// Kill a hook that outlived the stop it belonged to, once the deadline it was started
    /// under has passed. Returns what was done, or None while every such hook is still
    /// inside its window.
    ///
    /// A stop or kill hook may end its service and keep running. The service's exit ends
    /// the stop, and the service may be running again by the time the hook's window
    /// closes. So this only ever signals the hook's own process group, and the returned
    /// escalation never carries a kill step for the service.
    ///
    /// One hook is handled per call. Like the stop deadline, a hook's deadline is one-shot:
    /// it is dropped whether or not the kill lands.
    pub fn enforce_hook_deadline(&mut self, now: Instant) -> Option<StopEscalation> {
        self.outliving_hooks
            .retain(|outliving| !outliving.hook.finished.load(Ordering::Acquire));

        let due = self
            .outliving_hooks
            .iter()
            .position(|outliving| now >= outliving.deadline)?;
        let outliving = self.outliving_hooks.remove(due);

        Some(StopEscalation {
            expired: outliving.expired,
            killed_hook: self.kill_hook(&outliving.hook, outliving.expired),
            action: None,
        })
    }

    fn escalate_past_stop_timeout(&mut self, now: Instant) -> StopEscalation {
        let expired = ExpiredDeadline::Stop;

        self.stop_deadline = None;

        let killed_hook = self.kill_running_hook(expired);

        // A service that already exited needs no kill step. Running `kill_command` against
        // it would report a force kill of something that stopped on its own.
        if !self.is_running() {
            return StopEscalation {
                expired,
                killed_hook,
                action: None,
            };
        }

        tracing::warn!(
            name = %self.config.name(),
            timeout_ms = self.stop_timeout().as_millis(),
            "stop timeout expired, force killing service"
        );

        if self.config.kill_command.is_some() {
            self.kill_deadline = Some(now + self.kill_timeout());

            return StopEscalation {
                expired,
                killed_hook,
                action: Some(KillAction::RunKillCommand),
            };
        }

        let action = self.force_kill().then_some(KillAction::SentSignal);

        StopEscalation {
            expired,
            killed_hook,
            action,
        }
    }

    fn escalate_past_kill_timeout(&mut self) -> StopEscalation {
        let expired = ExpiredDeadline::Kill;

        self.kill_deadline = None;

        let killed_hook = self.kill_running_hook(expired);

        if !self.is_running() {
            return StopEscalation {
                expired,
                killed_hook,
                action: None,
            };
        }

        tracing::warn!(
            name = %self.config.name(),
            timeout_ms = self.kill_timeout().as_millis(),
            "kill timeout expired with the service still running, force killing it"
        );

        let action = self.force_kill().then_some(KillAction::SentSignal);

        StopEscalation {
            expired,
            killed_hook,
            action,
        }
    }

    /// Send SIGKILL to the service's process group. Returns true if it was delivered.
    ///
    /// A signal that fails is logged rather than returned. The group can exit between a
    /// caller's liveness check and this signal, and a stop must not be blocked by a service
    /// that is already gone.
    ///
    /// The child stays so the ordinary `check` path reaps the exit and schedules the
    /// restart. Dropping it here would strand a restarting service with no exit for anyone
    /// to observe.
    pub fn force_kill(&self) -> bool {
        let Some(pid) = self.child.as_ref().and_then(|child| child.id()) else {
            return false;
        };

        tracing::warn!(name = %self.config.name(), pid = pid, "force killing service");

        if let Err(e) = SignalHandler::send_to_group(pid as i32, Signal::SIGKILL) {
            tracing::warn!(
                name = %self.config.name(),
                pid = pid,
                error = %e,
                "could not force kill service; it has most likely already exited"
            );
            return false;
        }

        true
    }

    /// Kill the process group of a hook that is still running. Returns true if one was.
    fn kill_running_hook(&mut self, expired: ExpiredDeadline) -> bool {
        let Some(hook) = self.hook.as_ref() else {
            return false;
        };

        self.kill_hook(hook, expired)
    }

    /// Kill a hook's process group unless its run is already over. Returns true if the
    /// signal was delivered.
    fn kill_hook(&self, hook: &TrackedHook, expired: ExpiredDeadline) -> bool {
        if hook.finished.load(Ordering::Acquire) {
            return false;
        }

        match expired {
            ExpiredDeadline::Stop => tracing::warn!(
                name = %self.config.name(),
                pgid = hook.group.pgid(),
                "stop timeout expired with a lifecycle hook still running, killing it"
            ),
            ExpiredDeadline::Kill => tracing::warn!(
                name = %self.config.name(),
                pgid = hook.group.pgid(),
                "kill timeout expired with the kill command still running, killing it"
            ),
        }

        match hook.group.signal_group(Signal::SIGKILL) {
            Some(Ok(())) => true,
            Some(Err(e)) => {
                tracing::warn!(
                    name = %self.config.name(),
                    pgid = hook.group.pgid(),
                    error = %e,
                    "could not kill lifecycle hook; it has most likely already exited"
                );
                false
            }
            None => false,
        }
    }

    /// How long the latest process took to pass its readiness check, when it did.
    pub fn ready_after(&self) -> Option<Duration> {
        self.ready_after
    }

    /// Check if the service is still running.
    ///
    /// An exited process is not reaped here, so a caller may still signal its group.
    pub fn is_running(&self) -> bool {
        self.child.as_ref().is_some_and(|child| !child.has_exited())
    }

    /// Reap the process if it has exited, and say how it ended.
    ///
    /// It changes nothing else about the service, and returns the same answer on every call until
    /// [`Service::check`] takes the exit.
    pub fn reap(&mut self) -> Option<ServiceExitInfo> {
        let ended = self.child.as_mut()?.reap()?;
        let duration = self
            .last_start
            .map(|started| ended.at.saturating_duration_since(started))
            .unwrap_or(Duration::ZERO);

        Some(ServiceExitInfo {
            duration,
            exit_code: ended.status.and_then(|status| status.code()),
            signal: ended.status.and_then(|status| status.signal()),
            usage: ended.usage,
        })
    }

    /// Whether the running process has lasted long enough, as of `now`, to reset the crash
    /// backoff.
    pub fn has_run_long(&self, now: Instant) -> bool {
        self.is_running()
            && self
                .last_start
                .is_some_and(|started| now.saturating_duration_since(started) > MAX_RESTART_DELAY)
    }

    /// Whether this service has ever spawned a process, running now or not.
    ///
    /// A service whose process has exited may still have left something running, such as a
    /// container, so this answers "is there anything to stop" where `is_running` cannot.
    pub fn has_started(&self) -> bool {
        self.last_start.is_some()
    }

    /// Check if the service has exited and handle restart logic.
    ///
    /// Returns `Some(ServiceExitInfo)` if the service has exited, `None` if still running.
    pub fn check(&mut self) -> Option<ServiceExitInfo> {
        let exit = self.reap()?;

        if exit.ran_long() || exit.exit_code == Some(0) {
            // Reset backoff on long run or clean exit
            self.restart_delay = MIN_RESTART_DELAY;
        } else if !self.stop_requested {
            // Increase backoff on quick failure
            self.restart_delay =
                std::cmp::min(self.restart_delay * BACKOFF_MULTIPLIER, MAX_RESTART_DELAY);
        }

        tracing::info!(
            name = %self.config.name(),
            exit_code = ?exit.exit_code,
            signal = ?exit.signal,
            next_delay = ?self.restart_delay,
            "service exited"
        );

        // Before the deadlines clear, since a hook still running takes its bound
        // from them.
        self.set_aside_running_hook();

        self.child = None;
        self.state = ServiceState::Stopped;
        self.stop_deadline = None;
        self.stop_requested = false;
        self.kill_deadline = None;
        self.ready = None;

        Some(exit)
    }

    /// Get the current restart delay.
    pub fn restart_delay(&self) -> Duration {
        self.restart_delay
    }

    /// Grow the restart delay after a restart that could not spawn, and return the new value.
    ///
    /// `check` grows it for a run that ended quickly. A spawn that fails is the same kind of
    /// quick failure, so a service that cannot spawn backs off the same way.
    pub fn back_off(&mut self) -> Duration {
        self.restart_delay =
            std::cmp::min(self.restart_delay * BACKOFF_MULTIPLIER, MAX_RESTART_DELAY);

        self.restart_delay
    }

    /// Get the startup delay configured for this service.
    /// Returns None if no delay is configured.
    pub fn startup_delay(&self) -> Option<Duration> {
        self.config.delay.map(|d| d.as_duration())
    }

    /// Get a reader for PTY output, if available.
    ///
    /// Returns None if:
    /// - The service is not running
    /// - The service is not using a PTY
    pub fn try_clone_reader(&self) -> Option<Box<dyn std::io::Read + Send>> {
        self.child.as_ref().and_then(|c| c.try_clone_reader())
    }

    /// Take the output pipes of a service running without a PTY.
    ///
    /// Returns None when the service is not running or uses a PTY. The caller has to read
    /// both pipes to the end, or the service blocks once one fills.
    pub fn take_output_pipes(&mut self) -> Option<OutputPipes> {
        self.child.as_mut().and_then(|c| c.take_pipes())
    }

    /// Check if this service uses a PTY.
    pub fn is_pty(&self) -> bool {
        self.child.as_ref().map(|c| c.is_pty()).unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::tests::KillGroup;
    use std::path::Path;

    fn service_with_cleanup(command: &str, cleanup: Option<&str>) -> ServiceCommand {
        let mut config = ServiceCommand::new("svc", command);
        config.cleanup_command = cleanup.map(str::to_string);
        config
    }

    /// A service that is force killed when the test lets go of it.
    ///
    /// A `Service` leaves its child running when dropped. A test that ends with a
    /// SIGTERM-ignoring service still up, by design or by a failed assertion, would
    /// otherwise leave that shell looping after the test run is over.
    ///
    /// Hooks and readiness probes run in process groups of their own, so each is killed too.
    struct KillOnDrop(Service);

    impl std::ops::Deref for KillOnDrop {
        type Target = Service;

        fn deref(&self) -> &Service {
            &self.0
        }
    }

    impl std::ops::DerefMut for KillOnDrop {
        fn deref_mut(&mut self) -> &mut Service {
            &mut self.0
        }
    }

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            self.0.force_kill();
            self.0.kill_running_hook(ExpiredDeadline::Stop);
            self.0.kill_running_probe();
            self.0.kill_cleanup();
        }
    }

    /// Build a service whose only way out is the escalation to SIGKILL.
    fn stubborn_service(stop_timeout: Option<Duration>) -> KillOnDrop {
        let mut config = ServiceCommand::new("svc", "unused");
        config.no_pty = true;
        config.stop_timeout = stop_timeout.map(zaz_config::HumanDuration::new);

        KillOnDrop(Service::new(
            config,
            Executor::new(Some("/bin/sh".to_string())),
        ))
    }

    /// A command that ignores SIGTERM, touching `ready` once the trap is installed.
    ///
    /// Signalling before the marker appears races the shell's own startup, and the default
    /// disposition kills it outright before the trap takes effect.
    fn stubborn_command(ready: &Path) -> String {
        format!(
            "trap '' TERM; : > '{}'; while true; do sleep 1; done",
            ready.display()
        )
    }

    /// Poll until the stubborn service has installed its SIGTERM trap.
    async fn wait_until_trapping(ready: &Path) {
        for _ in 0..200 {
            if ready.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        panic!("service never installed its SIGTERM trap");
    }

    /// Poll `enforce_stop_deadline` until it escalates, or give up after a second.
    async fn wait_for_escalation(service: &mut Service) -> Option<StopEscalation> {
        for _ in 0..100 {
            if let Some(escalation) = service.enforce_stop_deadline(Instant::now()) {
                return Some(escalation);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        None
    }

    /// Poll `check` until the service reports its exit, or give up after a second.
    async fn wait_for_exit(service: &mut Service) -> Option<ServiceExitInfo> {
        for _ in 0..100 {
            if let Some(info) = service.check() {
                return Some(info);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        None
    }

    fn drain(mut rx: mpsc::Receiver<OutputLine>) -> Vec<String> {
        let mut lines = Vec::new();
        while let Ok(line) = rx.try_recv() {
            lines.push(match line {
                OutputLine::Stdout(s) => format!("out: {}", s.text),
                OutputLine::Stderr(s) => format!("err: {}", s.text),
            });
        }
        lines
    }

    #[test]
    fn test_cleanup_command_template_unset_is_none() {
        let service = Service::new(
            service_with_cleanup("sleep 30", None),
            Executor::new(Some("/bin/sh".to_string())),
        );

        assert_eq!(service.cleanup_command_template(), None);
    }

    #[tokio::test]
    async fn test_begin_cleanup_streams_both_output_streams() {
        let mut service = Service::new(
            service_with_cleanup("sleep 30", Some("echo clean; echo noisy >&2")),
            Executor::new(Some("/bin/sh".to_string())),
        );

        let (tx, rx) = output_channel();
        let command = service.cleanup_command_template().unwrap().to_string();
        let output = service
            .begin_cleanup(&command)
            .unwrap()
            .stream(tx)
            .await
            .unwrap();

        assert_eq!(output.exit_code, Some(0));
        // The two streams are read apart, so their lines can swap.
        let mut lines = drain(rx);
        lines.sort();
        assert_eq!(lines, ["err: noisy", "out: clean"]);
    }

    /// A detached hook is killed by its process group, and a hook that already finished is left
    /// alone. Catches a kill that signals a group id the system may have handed to something else.
    #[tokio::test]
    async fn test_kill_cleanup_ends_a_running_hook_and_ignores_a_finished_one() {
        let mut service = KillOnDrop(Service::new(
            service_with_cleanup("sleep 30", Some("sleep 30")),
            Executor::new(Some("/bin/sh".to_string())),
        ));

        let (tx, _rx) = output_channel();
        let run = service.begin_cleanup("sleep 30").unwrap();
        assert!(service.cleanup_running());

        let guard = run.done_guard();
        let handle = tokio::spawn(async move {
            let output = run.stream(tx).await;
            drop(guard);
            output
        });
        assert!(service.kill_cleanup());

        let output = handle.await.unwrap().unwrap();
        assert_ne!(output.exit_code, Some(0));
        assert!(!service.cleanup_running());
        assert!(!service.kill_cleanup(), "nothing is left to kill");
    }

    #[test]
    fn test_back_off_grows_the_restart_delay_up_to_its_cap() {
        let mut service = Service::new(
            service_with_cleanup("sleep 30", None),
            Executor::new(Some("/bin/sh".to_string())),
        );

        let first = service.restart_delay();
        let second = service.back_off();
        assert!(second > first);

        for _ in 0..40 {
            service.back_off();
        }
        assert_eq!(service.restart_delay(), MAX_RESTART_DELAY);
    }

    /// An exit that a restart signal asked for is not a crash, so it leaves the backoff alone.
    /// That holds when the signal ends the service, and when only the SIGKILL escalation does.
    /// A crash after a requested exit still grows the backoff, which catches a request mark that
    /// outlives the exit it was for.
    #[tokio::test]
    async fn test_a_requested_exit_does_not_grow_the_restart_delay() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let ready = temp_dir.path().join("trapping");
        let mut service = stubborn_service(Some(Duration::from_millis(100)));

        service.start("sleep 30").unwrap();
        service.signal_restart().unwrap();
        let exit = wait_for_exit(&mut service)
            .await
            .expect("service ignored its restart signal");
        assert_eq!(
            exit.exit_code, None,
            "the signal ended it, so it was no success"
        );
        assert_eq!(service.restart_delay(), MIN_RESTART_DELAY);

        service.start("exit 1").unwrap();
        wait_for_exit(&mut service)
            .await
            .expect("crashing service never exited");
        let crashed = service.restart_delay();
        assert_eq!(crashed, MIN_RESTART_DELAY * BACKOFF_MULTIPLIER);

        service.start(&stubborn_command(&ready)).unwrap();
        wait_until_trapping(&ready).await;
        service.signal_restart().unwrap();
        assert!(wait_for_escalation(&mut service).await.is_some());
        wait_for_exit(&mut service)
            .await
            .expect("SIGKILLed service never reported its exit");
        assert_eq!(service.restart_delay(), crashed);
    }

    #[tokio::test]
    async fn test_begin_cleanup_reports_nonzero_exit() {
        let mut service = Service::new(
            service_with_cleanup("sleep 30", Some("exit 3")),
            Executor::new(Some("/bin/sh".to_string())),
        );

        let (tx, _rx) = output_channel();
        let output = service
            .begin_cleanup("exit 3")
            .unwrap()
            .stream(tx)
            .await
            .unwrap();

        assert_eq!(output.exit_code, Some(3));
    }

    #[tokio::test]
    async fn test_begin_cleanup_uses_service_working_dir_and_env() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let canonical = temp_dir.path().canonicalize().unwrap();

        let executor = Executor::new(Some("/bin/sh".to_string()))
            .with_working_dir(canonical.display().to_string())
            .with_env(
                [("ZAZ_CLEANUP_MARKER".into(), "marked".into())]
                    .into_iter()
                    .collect(),
            );
        let mut service = Service::new(service_with_cleanup("sleep 30", None), executor);

        let (tx, rx) = output_channel();
        service
            .begin_cleanup("pwd; printf '%s\\n' \"$ZAZ_CLEANUP_MARKER\"")
            .unwrap()
            .stream(tx)
            .await
            .unwrap();

        assert_eq!(
            drain(rx),
            [
                format!("out: {}", canonical.display()),
                "out: marked".to_string()
            ]
        );
    }

    /// Catches a probe that holds all it printed, though only the start is ever shown. The blank
    /// lines catch one that counts only the text.
    #[test]
    fn a_probe_that_prints_a_lot_is_remembered_by_its_start() {
        let mut said = ProbeWords::default();
        for _ in 0..10_000 {
            said.hear(OutputLine::Stdout(String::new().into()));
            said.hear(OutputLine::Stdout("\u{e9}t\u{e9}".to_string().into()));
            said.hear(OutputLine::Stderr("no".to_string().into()));
        }

        assert!(said.stdout.len() + said.stderr.len() < 4 << 10);

        let end = CommandEnd {
            exit_code: Some(1),
            signal: None,
            outlived_kill: false,
            usage: None,
        };
        let shown: String = "\u{e9}t\u{e9}; ".chars().cycle().take(400).collect();
        assert_eq!(
            describe_failed_probe(&end, &said),
            format!("exit code 1: {shown}...")
        );
    }

    /// Catches a hook whose working directory is missing failing with an error that names no path.
    #[tokio::test]
    async fn a_hook_names_a_missing_working_dir() {
        let executor = Executor::new(Some("/bin/sh".to_string()))
            .with_working_dir("/nonexistent-zaz-dir".to_string());
        let mut service = Service::new(service_with_cleanup("sleep 30", None), executor);

        let error = service
            .begin_cleanup("true")
            .err()
            .expect("the hook was spawned");

        assert!(
            error
                .to_string()
                .contains("working directory /nonexistent-zaz-dir is not a directory"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn test_begin_cleanup_omits_variables_absent_from_the_service_env() {
        std::env::set_var("ZAZ_TEST_HOOK_ABSENT", "inherited");

        let mut env: std::collections::HashMap<std::ffi::OsString, std::ffi::OsString> =
            std::env::vars_os().collect();
        env.remove(std::ffi::OsStr::new("ZAZ_TEST_HOOK_ABSENT"));
        let executor = Executor::new(Some("/bin/sh".to_string())).with_env(env);
        let mut service = Service::new(service_with_cleanup("sleep 30", None), executor);

        let (tx, rx) = output_channel();
        service
            .begin_cleanup("printf '%s' \"${ZAZ_TEST_HOOK_ABSENT-unset}\"")
            .unwrap()
            .stream(tx)
            .await
            .unwrap();

        assert_eq!(drain(rx), ["out: unset"]);
    }

    #[test]
    fn test_unset_stop_timeout_falls_back_to_the_default() {
        let service = stubborn_service(None);

        assert_eq!(service.stop_timeout(), DEFAULT_STOP_TIMEOUT);
    }

    #[test]
    fn test_configured_stop_timeout_overrides_the_default() {
        let service = stubborn_service(Some(Duration::from_secs(45)));

        assert_eq!(service.stop_timeout(), Duration::from_secs(45));
    }

    #[test]
    fn test_no_deadline_is_armed_until_a_signal_is_sent() {
        let mut service = stubborn_service(Some(Duration::from_millis(50)));

        assert!(!service.has_stop_deadline());
        assert!(service.enforce_stop_deadline(Instant::now()).is_none());
    }

    #[tokio::test]
    async fn test_restart_signal_escalates_to_sigkill_after_the_stop_timeout() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let ready = temp_dir.path().join("trapping");

        let mut service = stubborn_service(Some(Duration::from_millis(100)));
        service.start(&stubborn_command(&ready)).unwrap();
        wait_until_trapping(&ready).await;

        service.signal_restart().unwrap();
        assert!(service.has_stop_deadline());

        let escalation = wait_for_escalation(&mut service)
            .await
            .expect("stop timeout never escalated to SIGKILL");
        assert_eq!(escalation.action, Some(KillAction::SentSignal));
        assert!(
            !service.has_stop_deadline(),
            "the deadline must clear so the escalation stays one-shot"
        );

        let exit = wait_for_exit(&mut service)
            .await
            .expect("SIGKILLed service never reported its exit");
        assert_eq!(
            exit.exit_code, None,
            "a signalled exit carries no exit code, so SIGKILL is what ended it"
        );
    }

    #[tokio::test]
    async fn test_service_that_exits_within_the_timeout_never_escalates() {
        let mut service = stubborn_service(Some(Duration::from_secs(30)));
        service.start("sleep 30").unwrap();

        service.signal_restart().unwrap();

        let exit = wait_for_exit(&mut service)
            .await
            .expect("service ignored its restart signal");
        assert_eq!(exit.exit_code, None);
        assert!(
            !service.has_stop_deadline(),
            "an observed exit must disarm the deadline"
        );
        assert!(service.enforce_stop_deadline(Instant::now()).is_none());
    }

    #[tokio::test]
    async fn test_stop_arms_the_same_deadline_as_a_restart() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let ready = temp_dir.path().join("trapping");

        let mut service = stubborn_service(Some(Duration::from_millis(100)));
        service.start(&stubborn_command(&ready)).unwrap();
        wait_until_trapping(&ready).await;

        service.stop().unwrap();
        assert!(service.has_stop_deadline());

        let escalation = wait_for_escalation(&mut service)
            .await
            .expect("shutdown-path stop never escalated to SIGKILL");
        assert_eq!(escalation.action, Some(KillAction::SentSignal));

        let exit = wait_for_exit(&mut service)
            .await
            .expect("SIGKILLed service never reported its exit");
        assert_eq!(exit.exit_code, None);
    }

    #[tokio::test]
    async fn test_arm_stop_deadline_escalates_without_a_signal() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let ready = temp_dir.path().join("trapping");

        let mut service = stubborn_service(Some(Duration::from_millis(100)));
        service.start(&stubborn_command(&ready)).unwrap();
        wait_until_trapping(&ready).await;

        service.arm_stop_deadline();
        assert!(service.has_stop_deadline());

        let escalation = wait_for_escalation(&mut service)
            .await
            .expect("a hook-armed deadline never escalated");
        assert_eq!(escalation.action, Some(KillAction::SentSignal));
        assert!(!escalation.killed_hook);
    }

    #[test]
    fn test_arm_stop_deadline_ignores_a_service_with_no_child() {
        let mut service = stubborn_service(Some(Duration::from_millis(50)));

        service.arm_stop_deadline();

        assert!(!service.has_stop_deadline());
    }

    /// A driver reaps its shell before it raises the finished flag. Catches a kill that lands in
    /// between and signals a group ID that is no longer the run's.
    ///
    /// Each run leaves a member behind in its group, so a signal sent after the reap is delivered,
    /// and the kill says so. The flag's guard is held, which keeps the run inside that gap.
    #[tokio::test]
    async fn test_no_kill_signals_the_group_of_a_reaped_hook_cleanup_or_probe() {
        let leaves_a_member = "sleep 30 >/dev/null 2>&1 & exit 0";
        let mut service = ready_service(Some("unused"), None, None);
        service.arm_readiness();

        let hook = service.begin_hook(leaves_a_member).unwrap();
        let cleanup = service.begin_cleanup(leaves_a_member).unwrap();
        let probe = service.begin_ready_probe(leaves_a_member).unwrap();
        let _groups = [&hook.run, &cleanup.run, &probe.run]
            .map(|run| KillGroup(run.pgid().expect("a started run has a group")));

        let HookRun {
            run: hook,
            _guard: _hook_guard,
            ..
        } = hook;
        let CleanupRun {
            run: cleanup,
            _guard: _cleanup_guard,
            ..
        } = cleanup;
        let ReadyProbeRun {
            run: probe,
            _guard: _probe_guard,
            ..
        } = probe;

        for run in [hook, cleanup, probe] {
            assert_eq!(run.collect().await.unwrap().end.exit_code, Some(0));
        }

        assert_eq!(
            [
                service.kill_running_hook(ExpiredDeadline::Stop),
                service.kill_cleanup(),
                service.kill_running_probe(),
            ],
            [false; 3],
            "hook, cleanup, and probe, in that order"
        );
    }

    #[tokio::test]
    async fn test_a_hook_reports_itself_finished_once_its_run_ends() {
        let mut service = stubborn_service(None);

        let hook = service.begin_hook("exit 0").unwrap();
        assert!(service.has_running_hook());

        let (tx, _rx) = output_channel();
        let output = hook.stream(tx).await.unwrap();

        assert_eq!(output.exit_code, Some(0));
        assert!(!service.has_running_hook());
    }

    #[tokio::test]
    async fn test_a_dropped_hook_driver_stops_reporting_the_hook_as_running() {
        let mut service = stubborn_service(None);

        let hook = service.begin_hook("sleep 30").unwrap();
        // Dropping the driver marks the hook finished, so the service's guard would skip it.
        let _group = KillGroup(hook.run.pgid().expect("a started hook has a group"));
        assert!(service.has_running_hook());

        let (tx, _rx) = output_channel();
        drop(hook.stream(tx));

        assert!(!service.has_running_hook());
    }

    #[tokio::test]
    async fn test_a_hook_outliving_the_stop_timeout_is_killed_first() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let ready = temp_dir.path().join("trapping");

        let mut service = stubborn_service(Some(Duration::from_millis(100)));
        service.start(&stubborn_command(&ready)).unwrap();
        wait_until_trapping(&ready).await;

        let hook = service.begin_hook("sleep 30").unwrap();
        service.arm_stop_deadline();

        let (tx, _rx) = output_channel();
        let driver = tokio::spawn(hook.stream(tx));

        let escalation = wait_for_escalation(&mut service)
            .await
            .expect("a service held up by its own stop hook never escalated");
        assert!(escalation.killed_hook);
        assert_eq!(escalation.action, Some(KillAction::SentSignal));

        let output = driver
            .await
            .expect("the hook driver panicked")
            .expect("the killed hook reported no exit");
        assert_eq!(
            output.exit_code, None,
            "a signalled exit carries no exit code, so SIGKILL is what ended the hook"
        );
    }

    /// The guard these tests build their services through ends a service nothing else
    /// stopped. Catches a test run that leaves SIGTERM-ignoring shells behind, which no
    /// assertion in the test that started them would notice.
    #[tokio::test]
    async fn test_a_service_still_running_when_its_test_ends_is_killed() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let ready = temp_dir.path().join("trapping");

        let mut service = stubborn_service(None);
        service.start(&stubborn_command(&ready)).unwrap();
        wait_until_trapping(&ready).await;

        let pgid = service.pid().expect("a started service has a pid") as i32;
        drop(service);

        for _ in 0..100 {
            crate::reap_abandoned();
            if !SignalHandler::group_is_alive(pgid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        panic!("service group {pgid} outlived the test that started it");
    }

    /// The same guard ends a hook or a probe that the test left running. Each has a process group
    /// of its own, so killing the service does not reach it.
    #[tokio::test]
    async fn test_a_hook_or_probe_still_running_when_its_test_ends_is_killed() {
        let mut hooked = stubborn_service(None);
        let hook = hooked.begin_hook("sleep 30").unwrap();
        let hook_group = hook.run.pgid().expect("a started hook has a group");

        let mut probed = ready_service(Some("sleep 30"), None, None);
        probed.arm_readiness();
        let probe = probed.begin_ready_probe("sleep 30").unwrap();
        let probe_group = probe.run.pgid().expect("a started probe has a group");

        let _groups = [KillGroup(hook_group), KillGroup(probe_group)];
        drop(hooked);
        drop(probed);

        let (tx, _rx) = output_channel();
        let limit = Duration::from_secs(2);
        let hook_ended = tokio::time::timeout(limit, hook.stream(tx)).await.is_ok();
        let probe_ended = tokio::time::timeout(limit, probe.run()).await.is_ok();

        assert!(hook_ended, "the hook outlived the test that started it");
        assert!(probe_ended, "the probe outlived the test that started it");
    }

    #[tokio::test]
    async fn test_a_kill_command_replaces_the_escalation_signal() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let ready = temp_dir.path().join("trapping");

        let mut config = ServiceCommand::new("svc", "unused");
        config.no_pty = true;
        config.stop_timeout = Some(zaz_config::HumanDuration::new(Duration::from_millis(100)));
        config.kill_command = Some("true".to_string());
        let mut service = KillOnDrop(Service::new(
            config,
            Executor::new(Some("/bin/sh".to_string())),
        ));

        service.start(&stubborn_command(&ready)).unwrap();
        wait_until_trapping(&ready).await;
        service.arm_stop_deadline();

        let escalation = wait_for_escalation(&mut service)
            .await
            .expect("a service with a kill command never escalated");
        assert_eq!(escalation.action, Some(KillAction::RunKillCommand));
        assert!(
            service.is_running(),
            "the escalation must leave the kill to the hook rather than signal the group"
        );
    }

    /// Build a stubborn service whose force kill runs through a kill command.
    fn kill_command_service(kill_timeout: Option<Duration>) -> KillOnDrop {
        let mut config = ServiceCommand::new("svc", "unused");
        config.no_pty = true;
        config.stop_timeout = Some(zaz_config::HumanDuration::new(Duration::from_millis(100)));
        config.kill_command = Some("true".to_string());
        config.kill_timeout = kill_timeout.map(zaz_config::HumanDuration::new);

        KillOnDrop(Service::new(
            config,
            Executor::new(Some("/bin/sh".to_string())),
        ))
    }

    #[test]
    fn test_unset_kill_timeout_falls_back_to_the_default() {
        let service = kill_command_service(None);

        assert_eq!(service.kill_timeout(), DEFAULT_KILL_TIMEOUT);
    }

    #[test]
    fn test_stop_budget_adds_the_kill_timeout_only_for_a_kill_command() {
        let hooked = kill_command_service(Some(Duration::from_secs(7)));
        let signalled = stubborn_service(Some(Duration::from_secs(3)));

        assert_eq!(hooked.stop_budget(), Duration::from_millis(7_100));
        assert_eq!(signalled.stop_budget(), Duration::from_secs(3));
    }

    /// A kill command that never ends the service is bounded. Catches a stop left open for
    /// good behind a kill hook that hangs.
    #[tokio::test]
    async fn test_a_kill_command_outliving_the_kill_timeout_gives_way_to_sigkill() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let ready = temp_dir.path().join("trapping");

        let mut service = kill_command_service(Some(Duration::from_millis(100)));
        service.start(&stubborn_command(&ready)).unwrap();
        wait_until_trapping(&ready).await;
        service.arm_stop_deadline();

        let escalation = wait_for_escalation(&mut service)
            .await
            .expect("a service with a kill command never escalated");
        assert_eq!(escalation.expired, ExpiredDeadline::Stop);
        assert_eq!(escalation.action, Some(KillAction::RunKillCommand));
        assert!(
            service.has_stop_deadline(),
            "the kill command's own deadline must keep the stop open"
        );

        let hook = service.begin_hook("sleep 30").unwrap();
        let (tx, _rx) = output_channel();
        let driver = tokio::spawn(hook.stream(tx));

        let escalation = wait_for_escalation(&mut service)
            .await
            .expect("the kill timeout never escalated");
        assert_eq!(escalation.expired, ExpiredDeadline::Kill);
        assert!(escalation.killed_hook);
        assert_eq!(escalation.action, Some(KillAction::SentSignal));
        assert!(
            !service.has_stop_deadline(),
            "both deadlines must clear so the escalation stays one-shot"
        );

        let output = driver
            .await
            .expect("the hook driver panicked")
            .expect("the killed hook reported no exit");
        assert_eq!(
            output.exit_code, None,
            "a signalled exit carries no exit code, so SIGKILL is what ended the hook"
        );

        let exit = wait_for_exit(&mut service)
            .await
            .expect("SIGKILLed service never reported its exit");
        assert_eq!(exit.exit_code, None);
    }

    /// An observed exit ends the kill command's deadline. Catches a stale deadline that
    /// would SIGKILL the next instance of the service.
    #[tokio::test]
    async fn test_an_exit_inside_the_kill_timeout_disarms_it() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let ready = temp_dir.path().join("trapping");

        let mut service = kill_command_service(Some(Duration::from_secs(30)));
        service.start(&stubborn_command(&ready)).unwrap();
        wait_until_trapping(&ready).await;
        service.arm_stop_deadline();

        let escalation = wait_for_escalation(&mut service)
            .await
            .expect("a service with a kill command never escalated");
        assert_eq!(escalation.action, Some(KillAction::RunKillCommand));

        assert!(service.force_kill());
        wait_for_exit(&mut service)
            .await
            .expect("killed service never reported its exit");

        assert!(!service.has_stop_deadline());
    }

    #[tokio::test]
    async fn test_a_deadline_reached_after_the_service_exited_takes_no_kill_step() {
        let mut service = stubborn_service(Some(Duration::from_millis(50)));
        service.start("exit 0").unwrap();
        service.arm_stop_deadline();

        for _ in 0..100 {
            if !service.is_running() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let escalation = wait_for_escalation(&mut service)
            .await
            .expect("an expired deadline must still report itself");
        assert_eq!(escalation.action, None);
        assert!(!escalation.killed_hook);
    }

    /// Poll `enforce_hook_deadline` until it acts on a hook, or give up after a second.
    async fn wait_for_hook_escalation(service: &mut Service) -> Option<StopEscalation> {
        for _ in 0..100 {
            if let Some(escalation) = service.enforce_hook_deadline(Instant::now()) {
                return Some(escalation);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        None
    }

    /// Await a hook driver whose hook was killed, asserting that a signal ended it.
    async fn assert_killed(driver: tokio::task::JoinHandle<Result<CommandEnd, ProcessError>>) {
        let output = driver
            .await
            .expect("the hook driver panicked")
            .expect("the killed hook reported no exit");
        assert_eq!(
            output.exit_code, None,
            "a signalled exit carries no exit code, so SIGKILL is what ended the hook"
        );
    }

    /// A stop hook that outlives its service keeps the stop timeout as its own bound, across
    /// the next start. Catches a hook left running for good once the exit disarms the stop,
    /// and a stale deadline that would signal the next instance instead.
    #[tokio::test]
    async fn test_a_stop_hook_outliving_its_service_is_killed_at_the_stop_timeout() {
        let mut service = stubborn_service(Some(Duration::from_millis(200)));
        service.start("sleep 30").unwrap();

        let hook = service.begin_hook("sleep 30").unwrap();
        service.arm_stop_deadline();

        let (tx, _rx) = output_channel();
        let driver = tokio::spawn(hook.stream(tx));

        assert!(service.force_kill());
        wait_for_exit(&mut service)
            .await
            .expect("killed service never reported its exit");
        assert!(
            service.has_running_hook(),
            "the exit must not make the service forget its hook"
        );

        service.start("sleep 30").unwrap();

        let escalation = wait_for_hook_escalation(&mut service)
            .await
            .expect("nothing bounded the hook once its service had exited");
        assert_eq!(escalation.expired, ExpiredDeadline::Stop);
        assert!(escalation.killed_hook);
        assert_eq!(escalation.action, None);
        assert_killed(driver).await;

        assert!(
            service.enforce_stop_deadline(Instant::now()).is_none(),
            "the old stop must leave no deadline against the next instance"
        );
        assert!(service.is_running());
        assert!(!service.has_stop_deadline());

        assert!(service.force_kill());
        wait_for_exit(&mut service).await.unwrap();
    }

    /// A kill hook that outlives its service is bounded by the kill timeout it was started
    /// under.
    #[tokio::test]
    async fn test_a_kill_hook_outliving_its_service_is_killed_at_the_kill_timeout() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let ready = temp_dir.path().join("trapping");

        let mut service = kill_command_service(Some(Duration::from_millis(200)));
        service.start(&stubborn_command(&ready)).unwrap();
        wait_until_trapping(&ready).await;
        service.arm_stop_deadline();

        let escalation = wait_for_escalation(&mut service)
            .await
            .expect("a service with a kill command never escalated");
        assert_eq!(escalation.action, Some(KillAction::RunKillCommand));

        let hook = service.begin_hook("sleep 30").unwrap();
        let (tx, _rx) = output_channel();
        let driver = tokio::spawn(hook.stream(tx));

        assert!(service.force_kill());
        wait_for_exit(&mut service)
            .await
            .expect("killed service never reported its exit");

        let escalation = wait_for_hook_escalation(&mut service)
            .await
            .expect("nothing bounded the kill hook once its service had exited");
        assert_eq!(escalation.expired, ExpiredDeadline::Kill);
        assert!(escalation.killed_hook);
        assert_eq!(escalation.action, None);
        assert_killed(driver).await;
    }

    /// A second stop that starts its own hook must not make the service forget the first
    /// one. Each is killed at its deadline.
    #[tokio::test]
    async fn test_a_hook_replaced_by_a_later_stop_keeps_its_own_deadline() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let ready = temp_dir.path().join("trapping");

        let mut service = stubborn_service(Some(Duration::from_millis(200)));
        service.start(&stubborn_command(&ready)).unwrap();
        wait_until_trapping(&ready).await;

        let (tx, _rx) = output_channel();

        let first = service.begin_hook("sleep 30").unwrap();
        service.arm_stop_deadline();
        let first = tokio::spawn(first.stream(tx.clone()));

        let second = service.begin_hook("sleep 30").unwrap();
        service.arm_stop_deadline();
        let second = tokio::spawn(second.stream(tx));

        let escalation = wait_for_hook_escalation(&mut service)
            .await
            .expect("the replaced hook was never killed");
        assert!(escalation.killed_hook);
        assert_eq!(escalation.action, None);
        assert_killed(first).await;

        let escalation = wait_for_escalation(&mut service)
            .await
            .expect("the second stop never escalated");
        assert!(escalation.killed_hook);
        assert_eq!(escalation.action, Some(KillAction::SentSignal));
        assert_killed(second).await;

        wait_for_exit(&mut service)
            .await
            .expect("SIGKILLed service never reported its exit");
    }

    /// A stop hook run for a service with no child still gets the stop timeout. Catches a
    /// hook nothing bounds because no stop deadline was armed for it.
    #[tokio::test]
    async fn test_a_stop_hook_for_a_service_with_no_child_is_bounded() {
        let mut service = stubborn_service(Some(Duration::from_millis(100)));

        let hook = service.begin_hook("sleep 30").unwrap();
        service.arm_stop_deadline();
        assert!(service.has_stop_deadline());

        let (tx, _rx) = output_channel();
        let driver = tokio::spawn(hook.stream(tx));

        let escalation = wait_for_hook_escalation(&mut service)
            .await
            .expect("nothing bounded a hook whose service had no child");
        assert!(escalation.killed_hook);
        assert_eq!(escalation.action, None);
        assert_killed(driver).await;

        assert!(!service.has_stop_deadline());
    }

    /// Build a service whose readiness window is under the test's control.
    fn ready_service(
        check: Option<&str>,
        interval: Option<u64>,
        timeout: Option<u64>,
    ) -> KillOnDrop {
        let mut config = ServiceCommand::new("svc", "sleep 30");
        config.no_pty = true;
        config.ready_check = check.map(str::to_string);
        config.ready_poll_interval = interval.map(zaz_config::HumanDuration::from_millis);
        config.ready_timeout = timeout.map(zaz_config::HumanDuration::from_millis);

        KillOnDrop(Service::new(
            config,
            Executor::new(Some("/bin/sh".to_string())),
        ))
    }

    /// Start a probe and drive it to completion, the way the daemon's detached task does.
    async fn probe(service: &mut Service, command: &str) {
        service.begin_ready_probe(command).unwrap().run().await;
    }

    #[test]
    fn test_a_service_without_a_ready_check_never_opens_a_window() {
        let mut service = ready_service(None, None, None);
        service.arm_readiness();

        assert!(!service.awaiting_readiness());
        assert_eq!(service.poll_readiness(Instant::now()), ReadyPoll::Idle);
    }

    #[test]
    fn test_unset_ready_tuning_falls_back_to_the_defaults() {
        let service = ready_service(Some("true"), None, None);

        assert_eq!(service.ready_poll_interval(), Duration::from_millis(100));
        assert_eq!(service.ready_timeout(), Duration::from_secs(30));
    }

    #[test]
    fn test_configured_ready_tuning_overrides_the_defaults() {
        let service = ready_service(Some("true"), Some(250), Some(5_000));

        assert_eq!(service.ready_poll_interval(), Duration::from_millis(250));
        assert_eq!(service.ready_timeout(), Duration::from_secs(5));
    }

    #[test]
    fn test_arming_readiness_makes_the_first_probe_due_immediately() {
        let mut service = ready_service(Some("true"), None, None);
        service.arm_readiness();

        assert!(service.awaiting_readiness());
        assert_eq!(
            service.poll_readiness(Instant::now()),
            ReadyPoll::Due { first: true },
            "a service that is already up must not wait out an interval to say so"
        );
    }

    #[tokio::test]
    async fn test_a_passing_probe_settles_readiness() {
        let mut service = ready_service(Some("true"), None, None);
        service.arm_readiness();

        probe(&mut service, "true").await;

        assert!(matches!(
            service.poll_readiness(Instant::now()),
            ReadyPoll::Passed { .. }
        ));
        assert!(
            !service.awaiting_readiness(),
            "readiness settles once per spawn, so the window must close behind a pass"
        );
    }

    #[tokio::test]
    async fn test_a_failing_probe_waits_out_the_interval_before_the_next_one() {
        // The interval runs from the start of the probe, which a busy machine can make slow.
        let mut service = ready_service(Some("false"), Some(60_000), Some(600_000));
        service.arm_readiness();

        probe(&mut service, "false").await;

        let now = Instant::now();
        assert_eq!(service.poll_readiness(now), ReadyPoll::Waiting);
        assert_eq!(
            service.poll_readiness(now + Duration::from_secs(60)),
            ReadyPoll::Due { first: false },
            "only the first probe of a window names the check in the log"
        );
    }

    #[tokio::test]
    async fn test_a_probe_still_running_holds_off_a_second_one() {
        let mut service = ready_service(Some("sleep 30"), Some(1), None);
        service.arm_readiness();

        let running = service.begin_ready_probe("sleep 30").unwrap();

        // The run drops before the service, which marks the probe finished, so the service's
        // guard would skip it.
        let _group = KillGroup(running.run.pgid().expect("a started probe has a group"));

        assert_eq!(
            service.poll_readiness(Instant::now() + Duration::from_secs(1)),
            ReadyPoll::Waiting,
            "probes must never overlap, however short the interval"
        );
    }

    #[tokio::test]
    async fn test_a_closed_window_reports_what_the_last_failing_check_printed() {
        let mut service = ready_service(Some("unused"), None, Some(50));
        service.arm_readiness();

        probe(&mut service, "echo not listening yet >&2; exit 7").await;

        let ReadyPoll::TimedOut { last_failure, .. } =
            service.poll_readiness(Instant::now() + Duration::from_secs(60))
        else {
            panic!("a window past its deadline must time out");
        };

        let failure = last_failure.expect("the last failing probe's output must survive");
        assert!(
            failure.contains("exit code 7") && failure.contains("not listening yet"),
            "an operator needs the check's own words, got {:?}",
            failure
        );
        assert!(!service.awaiting_readiness());
    }

    #[tokio::test]
    async fn test_a_probe_outliving_its_window_is_killed() {
        let mut service = ready_service(Some("sleep 30"), None, Some(50));
        service.arm_readiness();

        let running = service.begin_ready_probe("sleep 30").unwrap();

        assert!(matches!(
            service.poll_readiness(Instant::now() + Duration::from_secs(60)),
            ReadyPoll::TimedOut { .. }
        ));

        tokio::time::timeout(Duration::from_secs(5), running.run())
            .await
            .expect("the closed window left its probe running, leaking a shell");
    }

    #[tokio::test]
    async fn test_a_pass_wins_a_deadline_reached_in_the_same_tick() {
        let mut service = ready_service(Some("true"), None, Some(50));
        service.arm_readiness();

        probe(&mut service, "true").await;

        assert!(
            matches!(
                service.poll_readiness(Instant::now() + Duration::from_secs(60)),
                ReadyPoll::Passed { .. }
            ),
            "the window bounds waiting; it must not overrule an answer already in"
        );
    }

    /// The daemon can go seconds without polling a service, such as while a reload waits on a
    /// slow stop elsewhere. Catches a window that times out on the first poll after such a gap
    /// without running the probe that fell due inside it, which fails a service that became
    /// ready meanwhile. It cannot show what makes the daemon poll late.
    #[tokio::test]
    async fn test_a_probe_that_fell_due_inside_the_window_runs_after_a_late_poll() {
        let mut service = ready_service(Some("unused"), Some(100), Some(4_000));
        service.arm_readiness();

        probe(&mut service, "false").await;

        let late = Instant::now() + Duration::from_secs(60);
        assert_eq!(
            service.poll_readiness(late),
            ReadyPoll::Due { first: false },
            "a probe was due at 100ms, so the window owes it before it can close"
        );

        probe(&mut service, "true").await;

        assert!(matches!(
            service.poll_readiness(late),
            ReadyPoll::Passed { .. }
        ));
    }

    #[tokio::test]
    async fn test_a_late_poll_owes_one_probe_and_no_more() {
        let mut service = ready_service(Some("unused"), Some(100), Some(4_000));
        service.arm_readiness();

        probe(&mut service, "false").await;

        let late = Instant::now() + Duration::from_secs(60);
        assert_eq!(
            service.poll_readiness(late),
            ReadyPoll::Due { first: false }
        );

        probe(&mut service, "echo still down >&2; exit 7").await;

        let ReadyPoll::TimedOut { last_failure, .. } = service.poll_readiness(late) else {
            panic!("the owed probe failed, so the window must close");
        };

        let failure = last_failure.expect("the owed probe's verdict must survive");
        assert!(
            failure.contains("still down"),
            "the timeout should carry the owed probe's words, got {:?}",
            failure
        );
    }

    #[tokio::test]
    async fn test_an_owed_probe_gets_the_time_it_had_left_and_is_then_killed() {
        let mut service = ready_service(Some("sleep 30"), Some(100), Some(4_000));
        service.arm_readiness();

        probe(&mut service, "false").await;

        let late = Instant::now() + Duration::from_secs(60);
        assert_eq!(
            service.poll_readiness(late),
            ReadyPoll::Due { first: false }
        );

        let running = service.begin_ready_probe("sleep 30").unwrap();

        // Due at 100ms into a 4s window, the probe had about 3.9s left.
        assert_eq!(
            service.poll_readiness(late + Duration::from_secs(3)),
            ReadyPoll::Waiting
        );
        assert!(matches!(
            service.poll_readiness(late + Duration::from_secs(5)),
            ReadyPoll::TimedOut { .. }
        ));

        tokio::time::timeout(Duration::from_secs(5), running.run())
            .await
            .expect("the closed window left its owed probe running, leaking a shell");
    }

    #[test]
    fn test_a_zero_ready_timeout_still_runs_its_one_check() {
        let mut service = ready_service(Some("true"), None, Some(0));
        service.arm_readiness();

        assert_eq!(
            service.poll_readiness(Instant::now() + Duration::from_secs(60)),
            ReadyPoll::Due { first: true },
            "a zero timeout means one check then give up, not give up without checking"
        );
    }

    #[tokio::test]
    async fn test_a_zero_ready_timeout_honors_a_check_that_passes() {
        let mut service = ready_service(Some("true"), None, Some(0));
        service.arm_readiness();

        probe(&mut service, "true").await;

        assert!(matches!(
            service.poll_readiness(Instant::now() + Duration::from_secs(60)),
            ReadyPoll::Passed { .. }
        ));
    }

    #[tokio::test]
    async fn test_a_zero_ready_timeout_gives_up_after_its_one_check() {
        let mut service = ready_service(Some("unused"), None, Some(0));
        service.arm_readiness();

        probe(&mut service, "exit 7").await;

        let ReadyPoll::TimedOut { last_failure, .. } =
            service.poll_readiness(Instant::now() + Duration::from_secs(60))
        else {
            panic!("the one check failed, so the window must close");
        };

        let failure = last_failure.expect("the check did run, so its verdict must survive");
        assert!(
            failure.contains("exit code 7"),
            "an operator needs the check's own words, got {:?}",
            failure
        );
    }

    #[tokio::test]
    async fn test_a_reaped_exit_closes_the_readiness_window() {
        let mut service = ready_service(Some("true"), None, None);
        service.start("exit 0").unwrap();
        service.arm_readiness();

        wait_for_exit(&mut service)
            .await
            .expect("the service never reported its exit");

        assert!(
            !service.awaiting_readiness(),
            "a service that exited is not going to report ready; its restart opens a new window"
        );
    }

    #[test]
    fn test_abandoning_readiness_closes_the_window() {
        let mut service = ready_service(Some("true"), None, None);
        service.arm_readiness();

        service.abandon_readiness();

        assert!(!service.awaiting_readiness());
        assert_eq!(service.poll_readiness(Instant::now()), ReadyPoll::Idle);
    }

    #[tokio::test]
    async fn test_a_stop_closes_the_readiness_window() {
        let mut service = ready_service(Some("true"), None, None);
        service.start("sleep 30").unwrap();
        service.arm_readiness();

        service.stop().unwrap();

        assert!(
            !service.awaiting_readiness(),
            "a service on its way down owes no readiness"
        );
    }

    /// A rebuilt service takes the cell of the build it replaces. A reader still holding the old
    /// build's cell then sees the new value, and a later rebuild passes it on again.
    #[test]
    fn a_rebuilt_service_adopts_the_cell_so_old_readers_see_the_new_silence() {
        let build = |silence| {
            let mut config = ServiceCommand::new("svc", "unused");
            config.silence = silence;
            Service::new(config, Executor::new(Some("/bin/sh".to_string())))
        };

        let first = build(zaz_config::Silence::None);
        let old_reader = first.live_silence();
        assert_eq!(old_reader.get(), zaz_config::Silence::None);

        let mut second = build(zaz_config::Silence::All);
        assert_eq!(second.silence(), zaz_config::Silence::All);
        assert_eq!(
            old_reader.get(),
            zaz_config::Silence::None,
            "not adopted yet"
        );
        second.adopt_silence(first.live_silence());

        assert_eq!(old_reader.get(), zaz_config::Silence::All);
        assert_eq!(second.silence(), zaz_config::Silence::All);

        let mut third = build(zaz_config::Silence::Stderr);
        third.adopt_silence(second.live_silence());
        assert_eq!(old_reader.get(), zaz_config::Silence::Stderr);
    }

    fn pty_service() -> KillOnDrop {
        KillOnDrop(Service::new(
            ServiceCommand::new("svc", "unused"),
            Executor::new(Some("/bin/sh".to_string())),
        ))
    }

    /// Catches the terminal library's stand-in status, which reads every failure as exit code 1.
    #[tokio::test]
    async fn a_pty_service_reports_the_code_it_exited_with() {
        let mut service = pty_service();
        service.start("exit 2").unwrap();

        let exit = wait_for_exit(&mut service)
            .await
            .expect("the service never reported its exit");

        assert_eq!(exit.exit_code, Some(2));
    }

    /// A signal death has no exit code. Catches it being reported as a plain failure.
    #[tokio::test]
    async fn a_pty_service_killed_by_a_signal_reports_no_exit_code() {
        let mut service = pty_service();
        service.start("kill -KILL $$").unwrap();

        let exit = wait_for_exit(&mut service)
            .await
            .expect("the service never reported its exit");

        assert_eq!(exit.exit_code, None);
        assert_eq!(exit.signal, Some(libc::SIGKILL));
    }

    /// Catches a signal dropped on the way out of a service that runs on pipes.
    #[tokio::test]
    async fn a_piped_service_killed_by_a_signal_reports_it() {
        let mut service = stubborn_service(None);
        service.start("kill -KILL $$").unwrap();

        let exit = wait_for_exit(&mut service)
            .await
            .expect("the service never reported its exit");

        assert_eq!((exit.exit_code, exit.signal), (None, Some(libc::SIGKILL)));
    }

    /// Catches a signal withheld from the group of an exited leader, which would leave running
    /// whatever the service left behind.
    #[tokio::test]
    async fn stopping_an_exited_service_still_signals_what_it_left_running() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let ready = temp_dir.path().join("trapping");
        let signalled = temp_dir.path().join("signalled");

        let mut service = stubborn_service(None);
        service
            .start(&format!(
                "(trap \": > '{}'; exit\" TERM; : > '{}'; while true; do sleep 0.05; done) &",
                signalled.display(),
                ready.display()
            ))
            .unwrap();
        let _group = KillGroup(service.pid().unwrap());
        wait_until_trapping(&ready).await;
        for _ in 0..500 {
            if !service.is_running() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!service.is_running(), "the leader never exited");

        service.stop().unwrap();

        wait_until_trapping(&signalled).await;
    }

    /// Catches a stop that signals a pid its own liveness check already reaped. That pid is free
    /// to name another process.
    #[tokio::test]
    async fn stopping_a_service_that_exited_unpolled_is_not_an_error() {
        let mut service = pty_service();
        service.start("exit 0").unwrap();

        for _ in 0..500 {
            if !service.is_running() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!service.is_running(), "the service never exited");

        service
            .stop()
            .expect("a service that has already exited is stopped");
    }
}
