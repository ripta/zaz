//! Core orchestration engine for zaz.
//!
//! The engine ties together configuration, file watching, and process management.

use crate::api::{LogLine, OutputKind};
use crate::console::Console;
use crate::dependency::{DependencyResolver, Gate, Restarting, Standing, Stopping};
use crate::env::{self, GroupEnv, ProcessRef};
use crate::evaluate::{self, EvaluatedEnv, Prepared};
use crate::log_storage::{LogQuery, LogQueryResult, NumberedRead};
use crate::log_store::LogSender;
use crate::notify::Notifier;
use crate::records::{Record, RecordKind, Recorder, RunEnd, Stopper, TriggerKind};
use crate::run_record::SpawnLedger;
use crate::sources::{self, MisspelledSource, SourceIndex};
use crate::state::{
    DaemonState, DaemonStatus, GroupState, GroupStatus, LoadError, PendingWatch, ProcessState,
    ProcessStatus,
};
use crate::time::{system_clock, EpochMillis, SharedClock};
use crate::{ApiResponse, DaemonError};
use indexmap::{IndexMap, IndexSet};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch, Notify};
use zaz_config::{Config, Group, LogFormat, LogStorageBackend, RestartHold, TaskCommand};
use zaz_process::{
    describe_signal, output_channel, CancelHandle, CommandEnd, Executor, ExpiredDeadline,
    GroupRegistry, HookOutputGuard, HookRun, KillAction, LineAssembler, LinePiece, LiveSilence,
    OutputLine, OutputPipes, ProcessError, ReadyPoll, Reservation, RunStop, Service,
    StopEscalation, KILL_GRACE, TERMINATE_GRACE,
};
use zaz_vars::Context;
use zaz_watch::{
    FileEvent, PatternSet, SourceIssue, SourcePrints, WatchTicket, Watcher, WatcherConfig,
};

mod file_count;
mod group_runs;
mod holds;
mod lifetimes;
mod limits;
mod notices;
mod reruns;
mod restarts;
mod run_files;
mod starts;
mod walk_schedule;

use file_count::{CountingRules, FileCount};
use group_runs::{trigger_kind, GroupRun};
use holds::Hold;
use lifetimes::{Lifetime, Recording};
use limits::{RunRecord, RunWatch, StopReason, WARN_AFTER};
use restarts::{Failure, RestartState};
use run_files::{CommandText, RunFiles};
use starts::{group_holds, PendingStart, StartChain, StartPhase};

const SERVICE_START_TASK_ID: &str = "__service_start__";
const SERVICE_RESTART_TASK_ID: &str = "__service_restart__";

/// The longest a shutdown waits for hook drivers to finish forwarding what their hooks printed.
/// It stops sooner when no line has been forwarded for [`KILL_GRACE`].
const HOOK_OUTPUT_CAP: Duration = Duration::from_secs(5);

/// How long a change of a file watch may take before status shows it. A normal start or reload is
/// done well within it.
const SHOW_PENDING_AFTER: Duration = Duration::from_secs(2);

/// The code of a daemon that watches nothing because the system stopped its event stream.
const WATCH_STOPPED: &str = "watch_stopped";

/// How often the ledger of spawned process groups drops the ones that have died.
const LEDGER_PRUNE_CADENCE: Duration = Duration::from_secs(1);

/// Period for the persistent-log retention tick.
///
/// The after-batch path in `LogStore::push_batch` covers steady-state
/// writes; this cadence only matters when writes pause long enough for
/// stored rows or DB size to drift past the configured budget without
/// a write to trigger a sweep.
const RETENTION_CADENCE: Duration = Duration::from_secs(60);

/// Completion signal from a spawned task execution.
#[derive(Debug)]
struct TaskCompletion {
    /// Unique task identifier ("group_name:task_name").
    task_id: String,
    /// Group name (for state updates).
    group_name: String,
    /// Task name. The result lands on the task of this name in the group as it is when the
    /// completion is drained, since a reload may have rebuilt the group and reordered its tasks
    /// while the run was in flight.
    task_name: String,
    /// Whether the task execution succeeded.
    success: bool,
    /// Final status.
    status: ProcessStatus,
    /// Duration in milliseconds.
    duration_ms: Option<u64>,
    /// Exit code.
    exit_code: Option<i32>,
    /// When the process exited. Stamped on the worker, because a completion can wait in the
    /// channel, or in the engine's side buffer, until a drain takes it.
    finished_at: EpochMillis,
    /// The build generation of the group when the run spawned. A completion that carries an
    /// older one than the group's current generation started before the group was rebuilt.
    generation: u64,
}

/// Context for executing a single task in a spawned task.
struct TaskExecutionContext {
    /// Unique task identifier ("group_name:task_name").
    task_id: String,
    /// Group name.
    group_name: String,
    /// Task name.
    task_name: String,
    /// Build generation of the group at spawn.
    generation: u64,
    /// Command to execute. A run record carries it as the config has it.
    command: CommandText,
    /// When the run started, as the task's state has it.
    started_at: EpochMillis,
    /// Where the record of the run goes.
    recorder: Recorder,
    /// Why the engine stopped the whole registry, once it has.
    stop_cause: Arc<OnceLock<Stopper>>,
    /// Executor for running commands.
    executor: Executor,
    /// Log suppression level.
    silence: zaz_config::Silence,
    /// Where the task's process group is recorded while it runs.
    groups: GroupRegistry,
    /// Holds the task's place in `groups` from the moment it is handed to the runtime, so a
    /// shutdown waits for a task that has not spawned yet.
    _reservation: Reservation,
    /// The clock the finish is read from.
    clock: SharedClock,
    /// Times the run against its limit and its warning.
    watch: RunWatch,
    /// Set for a `zaz run-tasks` run, which prints its warning and words it differently.
    console: Option<Console>,
    /// Where the warning of a long run may also be shown.
    notifier: Notifier,
}

/// Where a running service's output comes from.
enum OutputSource {
    /// One stream, with stdout and stderr already merged by the terminal.
    Pty(Box<dyn std::io::Read + Send>),

    /// The two pipes of a service spawned without a PTY.
    Pipes(OutputPipes),
}

/// The output of a service that just spawned, waiting for its readers to start.
struct ServiceOutput {
    process: String,
    group: String,
    source: OutputSource,

    /// The service's live `silence`, read once per line. A reload that changes it updates the
    /// value for readers that outlive the service they started with.
    silence: LiveSilence,
}

impl ServiceOutput {
    /// Claim the output of a service that just spawned. Returns None for a service that is
    /// not running.
    ///
    /// Call it once per spawn. A second call hands back pipes that are already taken.
    fn claim(service: &mut Service, group_name: &str) -> Option<Self> {
        let source = match service.try_clone_reader() {
            Some(reader) => OutputSource::Pty(reader),
            None => OutputSource::Pipes(service.take_output_pipes()?),
        };

        Some(Self {
            process: service.name().to_string(),
            group: group_name.to_string(),
            source,
            silence: service.live_silence(),
        })
    }
}

/// Read one pipe of a service to its end, sending each line to the log store.
///
/// The pipe is read even when nobody wants the lines. A pipe left unread fills, and the
/// service then blocks on its next write. So a closed log channel does not end the read.
async fn read_pipe(
    pipe: impl tokio::io::AsyncRead + Unpin,
    process: String,
    group: String,
    kind: OutputKind,
    silence: LiveSilence,
    log_tx: LogSender,
) {
    use tokio::io::AsyncBufReadExt;

    let mut reader = tokio::io::BufReader::new(pipe);
    let mut assembler = LineAssembler::new();
    let mut storing = true;
    let mut reading = true;

    while reading {
        let piece = match reader.fill_buf().await {
            Ok([]) => {
                reading = false;
                assembler.finish()
            }
            Ok(held) => {
                let (taken, piece) = assembler.take(held);
                reader.consume(taken);
                piece
            }
            Err(e) => {
                tracing::debug!(process = %process, error = %e, "service pipe read error");
                reading = false;
                assembler.finish()
            }
        };

        let line = piece.map(|piece| service_line(&process, &group, kind, &silence, piece));
        if let Some(line) = line.filter(|_| storing) {
            storing = log_tx.send(line).await.is_ok();
        }
    }

    tracing::debug!(process = %process, "service pipe reader finished");
}

/// Read the PTY of a service until it closes, sending each line to the log store. It ends early
/// once the store is gone.
fn read_pty(
    pty: impl std::io::Read,
    process: &str,
    group: &str,
    silence: &LiveSilence,
    log_tx: &LogSender,
) {
    use std::io::BufRead;

    let mut reader = std::io::BufReader::new(pty);
    let mut assembler = LineAssembler::new();
    let mut reading = true;

    while reading {
        let piece = match reader.fill_buf() {
            Ok([]) => {
                reading = false;
                assembler.finish()
            }
            Ok(held) => {
                let (taken, piece) = assembler.take(held);
                reader.consume(taken);
                piece
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            // Linux reports a PTY whose other end has closed as an error.
            Err(e) => {
                tracing::debug!(process = %process, error = %e, "PTY read error");
                reading = false;
                assembler.finish()
            }
        };

        let line =
            piece.map(|piece| service_line(process, group, OutputKind::Combined, silence, piece));
        if line.is_some_and(|line| log_tx.blocking_send(line).is_err()) {
            break;
        }
    }

    tracing::debug!(process = %process, "PTY reader finished");
}

/// The log line for a line of a service's output, marked by the service's silence now.
///
/// The line is kept as printed, as a task's is. A PTY puts a carriage return in front of each
/// newline, so a service that ends its lines with one leaves two there. The assembler drops one, and
/// the other is dropped here.
fn service_line(
    process: &str,
    group: &str,
    kind: OutputKind,
    silence: &LiveSilence,
    mut piece: LinePiece,
) -> LogLine {
    let ends_line = piece.split.is_none_or(|split| split.last);
    if kind == OutputKind::Combined && ends_line && piece.text.ends_with('\r') {
        piece.text.pop();
    }

    LogLine::process(process, String::new())
        .with_output_kind(kind)
        .with_group(group)
        .with_silenced(is_silenced(silence.get(), kind))
        .with_piece(piece)
}

/// Whether `silence` hides a line of `kind`.
///
/// A line is hidden when `silence` covers every stream the line may hold. A combined line comes
/// from a PTY, which merges stdout and stderr, so only `all` hides it.
fn is_silenced(silence: zaz_config::Silence, kind: OutputKind) -> bool {
    use zaz_config::Silence;

    match silence {
        Silence::None => false,
        Silence::All => true,
        Silence::Stdout => kind == OutputKind::Stdout,
        Silence::Stderr => kind == OutputKind::Stderr,
    }
}

/// The notification for a finished run. A run stopped for a restart has none, since it left no
/// outcome.
fn completion_event(
    completion: &TaskCompletion,
    stopped: Option<StopReason>,
) -> Option<crate::notify::NotifyEvent> {
    use crate::notify::NotifyEvent;

    if stopped == Some(StopReason::Restart) {
        return None;
    }

    if completion.success {
        return Some(NotifyEvent::task_success(
            &completion.task_name,
            &completion.group_name,
            completion.duration_ms.unwrap_or(0),
        ));
    }

    let failed = NotifyEvent::task_failed(
        &completion.task_name,
        &completion.group_name,
        completion.exit_code,
    );
    Some(match stopped {
        Some(StopReason::Limit(limit)) => failed.with_run_timeout(limit.duration()),
        Some(StopReason::Restart) | None => failed,
    })
}

/// The footer for a task that did not exit 0. A process killed by a signal has no exit code, so
/// the signal is named instead of printing a made-up status.
fn describe_task_failure(output: &CommandEnd) -> String {
    if output.outlived_kill {
        return "failed: process survived SIGKILL".to_string();
    }

    match (output.exit_code, output.signal) {
        (Some(code), _) => format!("failed: process exited with status {code}"),
        (None, Some(signal)) => {
            format!(
                "failed: process was killed by signal {}",
                describe_signal(signal)
            )
        }
        (None, None) => "failed: process ended without an exit code".to_string(),
    }
}

/// The log channel's sender for a running task. Each send wakes the waiter, so a task-only run
/// drains the channel as lines arrive instead of on a timer.
///
/// The wake is a stored permit, so a line sent while nobody waits still wakes the next wait.
#[derive(Clone)]
struct TaskLogSender {
    tx: LogSender,
    wake: Arc<Notify>,
    /// Where this run's silenced lines are also held, when `zaz run-tasks` prints them on failure.
    /// A sender exists per run, so no other process can add lines to it.
    held: Option<SharedSilencedRuns>,
}

type SharedSilencedRuns = Arc<std::sync::Mutex<crate::silenced_runs::SilencedRuns>>;

impl TaskLogSender {
    async fn send(&self, line: LogLine) -> Result<(), mpsc::error::SendError<LogLine>> {
        if let (true, Some(held)) = (line.silenced, &self.held) {
            held.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .hold(line.clone());
        }

        self.tx.send(line).await?;
        self.wake.notify_one();

        Ok(())
    }
}

/// The log line for one line of a task's output, marked by the `silence` the task started with.
fn task_output_line(
    task: &str,
    group: &str,
    silence: zaz_config::Silence,
    line: OutputLine,
) -> LogLine {
    let (log_line, kind) = match line {
        OutputLine::Stdout(piece) => (
            LogLine::stdout(task, "").with_piece(piece),
            OutputKind::Stdout,
        ),
        OutputLine::Stderr(piece) => (
            LogLine::stderr(task, "").with_piece(piece),
            OutputKind::Stderr,
        ),
    };

    log_line
        .with_group(group.to_string())
        .with_silenced(is_silenced(silence, kind))
}

/// Execute a single task in a spawned task.
/// Sends logs via log_tx and returns completion result.
async fn execute_task(mut ctx: TaskExecutionContext, log_tx: TaskLogSender) -> TaskCompletion {
    tracing::info!(task = %ctx.task_name, "running task");

    let start = std::time::Instant::now();
    let _ = ctx.watch.marks.started.set(tokio::time::Instant::now());

    let written = ctx.command.written.clone();
    let command = ctx
        .command
        .resolve(&ctx.groups, &mut ctx.watch.restart)
        .await;

    // Send "running" log
    if let Ok(Some(command)) = &command {
        let _ = log_tx
            .send(
                LogLine::daemon(&ctx.task_name, format!("running: {}", command.shown))
                    .with_group(ctx.group_name.clone()),
            )
            .await;
    }

    // Create channel for streaming output
    let (output_tx, mut output_rx) = output_channel();

    // Run command with streaming. The group is recorded from spawn to completion so an interrupt
    // can reach it. A task that reaches its spawn after a stop never starts. One whose stop lands
    // between the check and the track is signalled by the track.
    //
    // The run holds the record itself. A stop then keeps the group recorded past its leader's
    // exit, until nothing in the group can have outlived the stop's signals.
    let spawned = if ctx.groups.is_stopping() || ctx.watch.claim_unspawned_restart() {
        Ok(None)
    } else {
        match command {
            Ok(Some(command)) => ctx
                .executor
                .spawn_streaming(&command.text)
                .map(|run| Some(run.tracked_in(&ctx.groups)))
                .map_err(|e| command.spawn_error(e, ctx.executor.env())),
            Ok(None) => Ok(None),
            Err(e) => Err(e),
        }
    };
    let stopper = match &spawned {
        Ok(Some(run)) => run.stopper(),
        _ => None,
    };
    let spawn_failed = spawned.is_err();

    let command_future = async {
        match spawned? {
            Some(run) => run.stream(output_tx).await.map(Some),
            None => Ok(None),
        }
    };
    tokio::pin!(command_future);

    let sleep = tokio::time::sleep(Duration::ZERO);
    tokio::pin!(sleep);

    let (result, duration, finished_at) = loop {
        // Acted on before the wait, so a command that never stops printing cannot put it off.
        let mut wake = None;
        if let Some(run) = &stopper {
            let step = ctx.watch.step(run);
            wake = step.wake;

            if let Some(warning) = step.warning {
                let line = warning.line(run.pgid(), ctx.console.is_some());
                let line = LogLine::daemon(&ctx.task_name, line).with_group(ctx.group_name.clone());
                if let Some(console) = &ctx.console {
                    console.print(&line);
                }
                let _ = log_tx.send(line).await;

                ctx.notifier.send(crate::notify::NotifyEvent::task_overdue(
                    &ctx.task_name,
                    &ctx.group_name,
                    warning.elapsed,
                    warning.limit,
                ));
            }
        }

        // The timer is moved only when the deadline does, not for each line of output.
        if let Some(at) = wake.filter(|at| *at != sleep.deadline()) {
            sleep.as_mut().reset(at);
        }

        // The command comes ahead of its output. Something it left behind can print without pause,
        // and would hide the end of the run behind a line that is always ready.
        tokio::select! {
            biased;

            Ok(()) = ctx.watch.bound.changed() => {}

            Ok(()) = ctx.watch.restart.changed() => {}

            _ = &mut sleep, if wake.is_some() => {}

            result = &mut command_future => {
                let duration = start.elapsed();
                let finished_at = ctx.clock.now();

                // Ahead of the output still to be forwarded, which a shutdown may not drain in
                // time.
                if let Some(end) = observed_end(&result, spawn_failed) {
                    ctx.recorder.record(Record {
                        kind: RecordKind::Task,
                        group: ctx.group_name.clone(),
                        name: ctx.task_name.clone(),
                        command: Some(written.clone()),
                        started: ctx.started_at,
                        finished: finished_at,
                        duration,
                        ready: None,
                        usage: result
                            .as_ref()
                            .ok()
                            .and_then(Option::as_ref)
                            .and_then(|output| output.usage),
                        end,
                        stopper: stopper_of(&ctx.watch.marks, stopper.as_ref(), &ctx.stop_cause),
                        trigger: None,
                        spawned: Vec::new(),
                    });
                }

                // Drain remaining output
                while let Some(line) = output_rx.recv().await {
                    let line = task_output_line(&ctx.task_name, &ctx.group_name, ctx.silence, line);
                    let _ = log_tx.send(line).await;
                }
                break (result, duration, finished_at);
            }

            Some(line) = output_rx.recv() => {
                let line = task_output_line(&ctx.task_name, &ctx.group_name, ctx.silence, line);
                let _ = log_tx.send(line).await;
            }
        }
    };

    match result {
        Ok(None) => {
            let line = match ctx.watch.marks.stop_reason.get() {
                Some(reason) => reason.end_line(),
                None => "not started: stopping".to_string(),
            };
            tracing::info!(task = %ctx.task_name, "task not started: {line}");
            let _ = log_tx
                .send(LogLine::daemon(&ctx.task_name, line).with_group(ctx.group_name.clone()))
                .await;

            TaskCompletion {
                task_id: ctx.task_id,
                group_name: ctx.group_name,
                task_name: ctx.task_name,
                success: false,
                status: ProcessStatus::Failed,
                duration_ms: None,
                exit_code: None,
                finished_at,
                generation: ctx.generation,
            }
        }
        Ok(Some(output)) => {
            // A process killed by a signal has no exit code, and that is a failure. So is a run
            // zaz stopped, even one that then exits 0.
            let stopped = ctx.watch.marks.stop_reason.get().copied();
            let is_success = stopped.is_none() && output.exit_code == Some(0);
            let status = if is_success {
                ProcessStatus::Success
            } else {
                ProcessStatus::Failed
            };

            if let (true, Some(run)) = (output.outlived_kill, &stopper) {
                let pid = run.pgid();
                tracing::warn!(
                    task = %ctx.task_name,
                    pid,
                    "task outlived its force kill and is left running"
                );

                let line = format!("warning: process {pid} survived SIGKILL and is left running");
                let line = LogLine::daemon(&ctx.task_name, line).with_group(ctx.group_name.clone());
                if let Some(console) = &ctx.console {
                    console.print(&line);
                }
                let _ = log_tx.send(line).await;
            }

            // Send completion log
            let log_msg = match stopped {
                Some(reason) => reason.end_line(),
                None if is_success => {
                    format!("completed in {:.2}s (exit code: 0)", duration.as_secs_f64())
                }
                None => describe_task_failure(&output),
            };
            let _ = log_tx
                .send(LogLine::daemon(&ctx.task_name, log_msg).with_group(ctx.group_name.clone()))
                .await;

            TaskCompletion {
                task_id: ctx.task_id,
                group_name: ctx.group_name,
                task_name: ctx.task_name,
                success: is_success,
                status,
                duration_ms: Some(duration.as_millis() as u64),
                exit_code: output.exit_code,
                finished_at,
                generation: ctx.generation,
            }
        }
        Err(e) => {
            tracing::error!(task = %ctx.task_name, error = %e, "task execution failed");
            let _ = log_tx
                .send(
                    LogLine::daemon(&ctx.task_name, format!("failed: {}", e))
                        .with_group(ctx.group_name.clone()),
                )
                .await;

            TaskCompletion {
                task_id: ctx.task_id,
                group_name: ctx.group_name,
                task_name: ctx.task_name,
                success: false,
                status: ProcessStatus::Failed,
                duration_ms: Some(duration.as_millis() as u64),
                exit_code: None,
                finished_at,
                generation: ctx.generation,
            }
        }
    }
}

/// What a run record says of a task's end. None for a run that was never attempted.
fn observed_end(
    result: &Result<Option<CommandEnd>, ProcessError>,
    spawn_failed: bool,
) -> Option<RunEnd> {
    Some(match result {
        Ok(None) => return None,
        Ok(Some(output)) if output.outlived_kill => {
            RunEnd::Unobserved("the task outlived its force kill".to_string())
        }
        Ok(Some(output)) => match (output.exit_code, output.signal) {
            (Some(code), _) => RunEnd::Exited(code),
            (None, Some(signal)) => RunEnd::Signaled(signal),
            (None, None) => RunEnd::Unobserved("the exit status was lost".to_string()),
        },
        Err(e) if spawn_failed => RunEnd::NeverSpawned(e.to_string()),
        Err(e) => RunEnd::Unobserved(e.to_string()),
    })
}

/// Why zaz decided to stop a task's run, if it did. A stop of this run alone claims it before
/// its first signal, and no such claim follows a stop of the registry. So it is read first.
fn stopper_of(
    marks: &limits::RunMarks,
    run: Option<&RunStop>,
    registry_cause: &OnceLock<Stopper>,
) -> Option<Stopper> {
    if let Some(reason) = marks.stop_reason.get() {
        return Some(match reason {
            StopReason::Limit(_) => Stopper::Limit,
            StopReason::Restart => Stopper::Restart,
        });
    }

    run.is_some_and(RunStop::stopped_by_registry)
        .then(|| registry_cause.get().copied().unwrap_or(Stopper::Shutdown))
}

/// Which lifecycle hook a run belongs to. The label prefixes every line the run logs, so an
/// operator reading a service's log can tell a cleanup from a stop from a kill.
#[derive(Debug, Clone, Copy)]
enum HookKind {
    Cleanup,
    Ready,
    Stop,
    Kill,
}

impl HookKind {
    fn label(self) -> &'static str {
        match self {
            HookKind::Cleanup => "cleanup",
            HookKind::Ready => "ready check",
            HookKind::Stop => "stop",
            HookKind::Kill => "kill",
        }
    }
}

/// The signal a service falls back to when no `stop_command` runs.
#[derive(Debug, Clone, Copy)]
enum StopFallback {
    /// SIGTERM, as the shutdown and reload paths send.
    Terminate,

    /// The service's configured restart signal.
    Restart,
}

/// Stop a service, through its `stop_command` when it sets one.
///
/// A hook replaces the signal outright, which is why configuring both is a load-time error.
/// A hook that cannot be expanded or spawned falls back to the signal: a hook that never ran
/// is not replacing anything, and a service still has to be asked to go down.
///
/// The stop timeout is armed either way, so the escalation bounds the stop whichever path
/// ran. The hook itself is driven detached, since the poll branch that starts it is
/// cancelled whenever an API command arrives.
///
/// Nothing here waits, for the same reason. A caller that signals several services, or runs
/// several groups for one save, would lose the rest of them at the wait.
///
/// A service this daemon never spawned is left alone. Its `stop_command` would act on
/// whatever already answers to it, such as a container something else started.
fn stop_service(
    service: &mut Service,
    group_name: &str,
    fallback: StopFallback,
    expander: &zaz_vars::Expander<'_>,
    log_tx: &LogSender,
) -> Result<(), ProcessError> {
    if !service.has_started() {
        return Ok(());
    }

    let Some(template) = service.stop_command_template().map(str::to_string) else {
        return signal_service(service, fallback);
    };

    let name = service.name().to_string();
    let silence = service.live_silence();

    let command = match expander.expand(&template) {
        Ok(command) => command,
        Err(e) => {
            tracing::error!(
                service = %name,
                error = %e,
                "stop_command expansion failed; signalling the service instead"
            );
            log_hook_skipped(HookKind::Stop, &name, group_name, &e.to_string(), log_tx);
            return signal_service(service, fallback);
        }
    };

    tracing::info!(service = %name, command = %command, "running service stop hook");

    log_hook_header(HookKind::Stop, &name, group_name, &command, log_tx);

    let hook = match service.begin_hook(&command) {
        Ok(hook) => hook,
        Err(e) => {
            tracing::error!(
                service = %name,
                error = %e,
                "stop_command could not spawn; signalling the service instead"
            );
            log_tx.write(
                LogLine::daemon(&name, format!("stop failed: {}", e))
                    .with_group(group_name.to_string()),
            );
            return signal_service(service, fallback);
        }
    };

    service.arm_stop_deadline();
    spawn_hook_driver(
        HookKind::Stop,
        hook,
        name,
        group_name.to_string(),
        silence,
        log_tx.clone(),
    );

    Ok(())
}

/// Force kill a service whose stop timeout expired, through its `kill_command` when it sets
/// one. Falls back to SIGKILL on the same terms `stop_service` falls back to its signal.
async fn kill_service(
    service: &mut Service,
    group_name: &str,
    expander: &zaz_vars::Expander<'_>,
    log_tx: &LogSender,
) {
    let Some(template) = service.kill_command_template().map(str::to_string) else {
        service.force_kill();
        return;
    };

    let name = service.name().to_string();
    let silence = service.live_silence();

    let command = match expander.expand(&template) {
        Ok(command) => command,
        Err(e) => {
            tracing::error!(
                service = %name,
                error = %e,
                "kill_command expansion failed; force killing the service instead"
            );
            log_hook_skipped(HookKind::Kill, &name, group_name, &e.to_string(), log_tx);
            service.force_kill();
            return;
        }
    };

    tracing::warn!(service = %name, command = %command, "running service kill hook");

    log_hook_header(HookKind::Kill, &name, group_name, &command, log_tx);

    match service.begin_hook(&command) {
        Ok(hook) => spawn_hook_driver(
            HookKind::Kill,
            hook,
            name,
            group_name.to_string(),
            silence,
            log_tx.clone(),
        ),
        Err(e) => {
            tracing::error!(
                service = %name,
                error = %e,
                "kill_command could not spawn; force killing the service instead"
            );
            let _ = log_tx
                .send(
                    LogLine::daemon(&name, format!("kill failed: {}", e))
                        .with_group(group_name.to_string()),
                )
                .await;
            service.force_kill();
        }
    }
}

/// Act on an expired stop or kill timeout and report what it did to the service's own log.
///
/// An operator reads a service's lifecycle in that log, where its exits and its cleanup runs
/// already report themselves, so a force kill belongs there beside them.
async fn handle_escalation(
    service: &mut Service,
    group_name: &str,
    escalation: StopEscalation,
    expander: &zaz_vars::Expander<'_>,
    log_tx: &LogSender,
) {
    let mut steps = Vec::new();

    if escalation.killed_hook {
        steps.push(match escalation.expired {
            ExpiredDeadline::Stop => "killed the lifecycle hook still running".to_string(),
            ExpiredDeadline::Kill => "killed the kill command still running".to_string(),
        });
    }

    match escalation.action {
        Some(KillAction::SentSignal) => steps.push("sent SIGKILL".to_string()),
        Some(KillAction::RunKillCommand) => steps.push("running the kill command".to_string()),
        None => {}
    }

    if steps.is_empty() {
        return;
    }

    let (timeout, waited) = match escalation.expired {
        ExpiredDeadline::Stop => ("stop", service.stop_timeout()),
        ExpiredDeadline::Kill => ("kill", service.kill_timeout()),
    };

    let log_msg = format!(
        "{} timeout expired after {:.2}s; {}",
        timeout,
        waited.as_secs_f64(),
        steps.join("; ")
    );
    let _ = log_tx
        .send(LogLine::daemon(service.name(), log_msg).with_group(group_name.to_string()))
        .await;

    if escalation.action == Some(KillAction::RunKillCommand) {
        kill_service(service, group_name, expander, log_tx).await;
    }
}

/// How often a stop in progress is polled.
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Wait for stopped services to exit, each on its own deadline, force killing the ones that
/// outlive it. `only` limits the wait to the named groups. `stopping` holds the services
/// that were running when their stop began, as group and service name, so each one's exit
/// is logged once.
///
/// A stop hook that outlives its service is waited on too, so its output lands before the
/// caller lets go of the service. A kill hook is waited on until its kill timeout, since it
/// is what ends the service. The loop terminates because every service either exits, is
/// still inside a window, or escalates past each of its two deadlines once and clears it. A
/// hook left over from an earlier stop is dropped at its own deadline the same way.
///
/// The deadlines are state on each service. A caller cancelled mid-wait leaves them armed
/// for whoever polls the services next.
async fn wait_for_stops(
    groups: &mut IndexMap<String, ManagedGroup>,
    only: Option<&[String]>,
    mut stopping: HashSet<(String, String)>,
    cx: &StopContext<'_>,
) {
    while stop_pass(groups, only, &mut stopping, cx).await {
        tokio::time::sleep(STOP_POLL_INTERVAL).await;
    }
}

/// What a pass over stopping services reads and writes, apart from the groups.
struct StopContext<'a> {
    /// When the stops were sent.
    stop_began: Instant,
    expander: &'a zaz_vars::Expander<'a>,
    log_tx: &'a LogSender,
    to: Recording<'a>,
}

/// One pass of [`wait_for_stops`]: log the exits, enforce each deadline that has come due, and
/// say whether any stop is still in progress.
///
/// It borrows only the groups, so a caller that loops over it has the rest of the engine free
/// between passes.
async fn stop_pass(
    groups: &mut IndexMap<String, ManagedGroup>,
    only: Option<&[String]>,
    stopping: &mut HashSet<(String, String)>,
    cx: &StopContext<'_>,
) -> bool {
    let &StopContext {
        stop_began,
        expander,
        log_tx,
        to,
    } = cx;
    let now = Instant::now();
    let mut waiting = false;

    for (group_name, group) in groups.iter_mut() {
        if only.is_some_and(|names| !names.contains(group_name)) {
            continue;
        }

        for idx in 0..group.services.len() {
            let running = lifetimes::reap_service(group, idx, to);
            let service = &mut group.services[idx];
            let key = (group_name.clone(), service.name().to_string());

            if !running && stopping.remove(&key) {
                tracing::info!(
                    service = %service.name(),
                    group = %group_name,
                    elapsed_ms = stop_began.elapsed().as_millis() as u64,
                    "service stopped"
                );
            }

            if !running && !service.has_running_hook() {
                continue;
            }

            if let Some(escalation) = service.enforce_hook_deadline(now) {
                handle_escalation(service, group_name, escalation, expander, log_tx).await;
            }

            if let Some(escalation) = service.enforce_stop_deadline(now) {
                if running && escalation.expired == ExpiredDeadline::Stop {
                    tracing::warn!(
                        service = %service.name(),
                        group = %group_name,
                        pid = service.pid(),
                        elapsed_ms = stop_began.elapsed().as_millis() as u64,
                        "service outlived its stop timeout; killing it"
                    );
                    stopping.remove(&key);
                }

                handle_escalation(service, group_name, escalation, expander, log_tx).await;
            }

            // Checked after an escalation too: handing the kill to a kill hook arms
            // the hook's own deadline, and the loop must stay for it.
            if service.has_stop_deadline() {
                waiting = true;
            }
        }
    }

    waiting
}

/// Send the signal that stands in for an absent or unusable `stop_command`.
fn signal_service(service: &mut Service, fallback: StopFallback) -> Result<(), ProcessError> {
    match fallback {
        StopFallback::Terminate => service.stop(),
        StopFallback::Restart => service.signal_restart(),
    }
}

/// Drive a stop or kill hook to completion in a detached task.
///
/// Detaching is what keeps the hook alive across a cancelled poll. The daemon's main loop
/// selects over the poll branch and the API command channel, so an arriving command would
/// otherwise drop a hook mid-stop and leave the service neither stopped nor escalated.
fn spawn_hook_driver(
    kind: HookKind,
    hook: HookRun,
    name: String,
    group_name: String,
    silence: LiveSilence,
    log_tx: LogSender,
) {
    // Taken before the spawn, so a task dropped before it runs still marks the output done.
    let progress = hook.output_guard();

    tokio::spawn(async move {
        let (output_tx, output_rx) = output_channel();
        let run = hook.stream(output_tx);

        drive_hook(
            kind,
            run,
            output_rx,
            &name,
            &group_name,
            &silence,
            &log_tx,
            Some(&progress),
        )
        .await;

        drop(progress);
    });
}

/// Advance a service's readiness window by one tick.
///
/// Returns the status the service has settled on, or None while it is still starting or has
/// no `ready_check` at all. A service that never reports ready is left running: tearing it
/// down here would feed it straight back into the restart path, which would spawn it, arm a
/// fresh window, time out, and tear it down again.
///
/// Probe output is deliberately not streamed. A thirty-second window at the default interval
/// runs three hundred checks, and three hundred hook headers would bury the service's own
/// output. What the last failing check printed is carried by the timeout line instead, which
/// is where an operator actually needs it.
async fn tick_readiness(
    service: &mut Service,
    group_name: &str,
    now: Instant,
    expander: &zaz_vars::Expander<'_>,
    log_tx: &LogSender,
) -> Option<ProcessStatus> {
    match service.poll_readiness(now) {
        ReadyPoll::Idle | ReadyPoll::Waiting => None,

        ReadyPoll::Due { first } => {
            start_ready_probe(service, group_name, first, expander, log_tx).await
        }

        ReadyPoll::Passed { waited } => {
            tracing::info!(
                service = %service.name(),
                waited_ms = waited.as_millis(),
                "service reported ready"
            );

            let log_msg = format!("ready after {:.2}s", waited.as_secs_f64());
            let _ = log_tx
                .send(LogLine::daemon(service.name(), log_msg).with_group(group_name.to_string()))
                .await;

            Some(ProcessStatus::Running)
        }

        ReadyPoll::TimedOut {
            waited,
            last_failure,
        } => {
            tracing::warn!(
                service = %service.name(),
                waited_ms = waited.as_millis(),
                "ready timeout expired; treating the service as failed to start"
            );

            let log_msg = match last_failure {
                Some(failure) => format!(
                    "gave up waiting for readiness after {:.2}s: {}",
                    waited.as_secs_f64(),
                    failure
                ),
                None => format!(
                    "gave up waiting for readiness after {:.2}s",
                    waited.as_secs_f64()
                ),
            };
            let _ = log_tx
                .send(LogLine::daemon(service.name(), log_msg).with_group(group_name.to_string()))
                .await;

            Some(ProcessStatus::Failed)
        }
    }
}

/// Spawn one readiness probe, detached, and report the status when the check cannot run.
///
/// A check whose variables do not expand, or whose shell will not spawn, fails the service
/// outright rather than polling on to the timeout. Neither gets better inside the window, so
/// waiting would only repeat the same failure every interval before reaching the same verdict.
async fn start_ready_probe(
    service: &mut Service,
    group_name: &str,
    first: bool,
    expander: &zaz_vars::Expander<'_>,
    log_tx: &LogSender,
) -> Option<ProcessStatus> {
    let name = service.name().to_string();
    let template = service.ready_check_template()?.to_string();

    let command = match expander.expand(&template) {
        Ok(command) => command,
        Err(e) => {
            tracing::error!(
                service = %name,
                error = %e,
                "ready_check expansion failed; the service cannot report ready"
            );
            log_hook_skipped(HookKind::Ready, &name, group_name, &e.to_string(), log_tx);
            service.abandon_readiness();

            return Some(ProcessStatus::Failed);
        }
    };

    if first {
        log_hook_header(HookKind::Ready, &name, group_name, &command, log_tx);
    }

    match service.begin_ready_probe(&command) {
        Ok(probe) => {
            tokio::spawn(probe.run());
            None
        }
        Err(e) => {
            tracing::error!(
                service = %name,
                error = %e,
                "ready_check could not spawn; the service cannot report ready"
            );
            let _ = log_tx
                .send(
                    LogLine::daemon(&name, format!("ready check failed: {}", e))
                        .with_group(group_name.to_string()),
                )
                .await;
            service.abandon_readiness();

            Some(ProcessStatus::Failed)
        }
    }
}

/// Pump a hook's output into the log store until the run ends, then log its footer.
///
/// The header is logged by the caller, before the hook is spawned, so a hook that fails to
/// spawn still reports the command it would have run.
///
/// `progress` counts each forwarded line, for a stop or kill hook a shutdown may wait on.
#[allow(clippy::too_many_arguments)]
async fn drive_hook(
    kind: HookKind,
    run: impl Future<Output = Result<CommandEnd, ProcessError>>,
    mut output_rx: mpsc::Receiver<OutputLine>,
    name: &str,
    group_name: &str,
    silence: &LiveSilence,
    log_tx: &LogSender,
    progress: Option<&HookOutputGuard>,
) {
    let start = std::time::Instant::now();

    tokio::pin!(run);

    let result = loop {
        tokio::select! {
            biased;

            result = &mut run => {
                #[cfg(test)]
                hook_driver_gate::wait().await;

                while let Some(line) = output_rx.recv().await {
                    forward_hook_line(line, name, group_name, silence, log_tx).await;
                    progress.inspect(|guard| guard.record_line());
                }
                break result;
            }

            Some(line) = output_rx.recv() => {
                forward_hook_line(line, name, group_name, silence, log_tx).await;
                progress.inspect(|guard| guard.record_line());
            }
        }
    };

    let duration = start.elapsed();
    let label = kind.label();

    let log_msg = match result {
        Ok(output) => match output.exit_code {
            Some(0) => format!(
                "{} completed in {:.2}s (exit code: 0)",
                label,
                duration.as_secs_f64()
            ),
            Some(code) => {
                tracing::warn!(
                    service = %name,
                    hook = %label,
                    exit_code = code,
                    "service lifecycle hook exited nonzero; proceeding anyway"
                );
                format!("{} failed: process exited with status {}", label, code)
            }
            // A hook the stop timeout killed lands here, so reporting no exit code as
            // success would contradict the escalation line that killed it.
            None => {
                tracing::warn!(
                    service = %name,
                    hook = %label,
                    "service lifecycle hook was killed by a signal; proceeding anyway"
                );
                format!("{} failed: process was killed by a signal", label)
            }
        },
        Err(e) => {
            tracing::error!(
                service = %name,
                hook = %label,
                error = %e,
                "service lifecycle hook could not run; proceeding anyway"
            );
            format!("{} failed: {}", label, e)
        }
    };

    let _ = log_tx
        .send(LogLine::daemon(name, log_msg).with_group(group_name.to_string()))
        .await;
}

/// Log the header naming the expanded command a hook is about to run.
fn log_hook_header(
    kind: HookKind,
    name: &str,
    group_name: &str,
    command: &str,
    log_tx: &LogSender,
) {
    log_tx.write(
        LogLine::daemon(name, format!("{}: {}", kind.label(), command))
            .with_group(group_name.to_string()),
    );
}

/// Log a hook that never ran, naming why.
fn log_hook_skipped(
    kind: HookKind,
    name: &str,
    group_name: &str,
    reason: &str,
    log_tx: &LogSender,
) {
    log_tx.write(
        LogLine::daemon(name, format!("{} skipped: {}", kind.label(), reason))
            .with_group(group_name.to_string()),
    );
}

/// Send one line of hook output to the log store, marked by the service's silence now.
async fn forward_hook_line(
    line: OutputLine,
    name: &str,
    group_name: &str,
    silence: &LiveSilence,
    log_tx: &LogSender,
) {
    let (log_line, kind) = match line {
        OutputLine::Stdout(piece) => (
            LogLine::stdout(name, "").with_piece(piece),
            OutputKind::Stdout,
        ),
        OutputLine::Stderr(piece) => (
            LogLine::stderr(name, "").with_piece(piece),
            OutputKind::Stderr,
        ),
    };

    let _ = log_tx
        .send(
            log_line
                .with_group(group_name.to_string())
                .with_silenced(is_silenced(silence.get(), kind)),
        )
        .await;
}

// =============================================================================
// Trigger Types
// =============================================================================

/// Source of a trigger event that initiates group execution.
#[derive(Debug, Clone)]
pub enum TriggerSource {
    /// Initial daemon startup.
    Startup,
    /// File system change detected.
    FileChange {
        /// Files that changed.
        files: Vec<PathBuf>,
    },
    /// Service restarted, triggering dependent groups.
    ServiceRestart {
        /// Group whose service restarted.
        group: String,
    },
    /// Manual restart via API request.
    ManualRestart {
        /// Scope of the restart.
        scope: RestartScope,
    },
    /// Configuration reload after diffing and rebuilding groups.
    ConfigReload {
        /// Number of added groups.
        added: usize,
        /// Number of removed groups.
        removed: usize,
        /// Number of modified groups.
        modified: usize,
    },
    /// A watched `env_file` or `env_watch` source changed the environment of some groups.
    EnvChange {
        /// Number of groups whose environment changed.
        modified: usize,
    },
    /// Dependency became ready during startup.
    DependencyReady {
        /// Group that completed.
        completed_group: String,
    },
}

impl fmt::Display for TriggerSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TriggerSource::Startup => write!(f, "startup"),
            TriggerSource::FileChange { files } => {
                write!(f, "file change ({} files)", files.len())
            }
            TriggerSource::ServiceRestart { group } => {
                write!(f, "service restart in '{}'", group)
            }
            TriggerSource::ManualRestart { scope } => {
                write!(f, "manual restart ({})", scope)
            }
            TriggerSource::ConfigReload {
                added,
                removed,
                modified,
            } => write!(
                f,
                "config reload ({} added, {} removed, {} modified)",
                added, removed, modified
            ),
            TriggerSource::EnvChange { modified } => {
                write!(f, "environment change ({} groups)", modified)
            }
            TriggerSource::DependencyReady { completed_group } => {
                write!(f, "dependency '{}' ready", completed_group)
            }
        }
    }
}

/// Scope of a manual restart request.
#[derive(Debug, Clone)]
pub enum RestartScope {
    /// Restart a single group.
    Group(String),
    /// Restart a specific process within a group.
    Process {
        /// Group name.
        group: String,
        /// Process name (task or service).
        process: String,
    },
    /// Restart all groups.
    All,
}

impl fmt::Display for RestartScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RestartScope::Group(name) => write!(f, "group '{}'", name),
            RestartScope::Process { group, process } => {
                write!(f, "process '{}' in group '{}'", process, group)
            }
            RestartScope::All => write!(f, "all groups"),
        }
    }
}

/// Complete context for processing a trigger event.
///
/// This replaces the scattered `is_change_triggered` boolean parameter with
/// a more explicit and type-safe representation of trigger semantics.
#[derive(Debug, Clone)]
pub struct TriggerContext {
    /// The source of this trigger.
    pub source: TriggerSource,
    /// Whether a file change's run also stands for one that no change started, such as a startup
    /// run that the group still owed. Its startup tasks then cover every file.
    pub joins_full_run: bool,
    /// Whether to run `on_change_only` tasks.
    ///
    /// - `true` for file change triggers (run all tasks including on_change_only)
    /// - `false` for startup, reload, manual restarts, and dependency triggers
    pub run_on_change_tasks: bool,
    /// Whether to cascade/propagate to dependent groups after completion.
    pub should_cascade: bool,
    /// Whether the run's service restart goes out without waiting for a dependency that restarts.
    ///
    /// `true` for a restart the user asked for, of one group or process. What such a run starts
    /// while a dependency restarts is restarted again afterwards.
    pub acts_at_once: bool,
    /// Whether this is the run of a restart a group owed, whose signals wait for its tasks.
    ///
    /// Those signals are left out when the dependency has failed by the time the tasks finish.
    pub runs_owed_restart: bool,

    /// The user asked for this restart by name, so no service of the groups holds it.
    pub skips_hold: bool,
}

impl TriggerContext {
    /// The changed files this trigger carries. Only a file change carries any.
    fn changed_files(&self) -> &[PathBuf] {
        match &self.source {
            TriggerSource::FileChange { files } => files,
            _ => &[],
        }
    }

    /// The files a run of `task` under this trigger covers.
    ///
    /// An `on_change_only` task takes no part in a run without a change, so it missed none.
    fn run_files(&self, task: &TaskCommand) -> RunFiles {
        let mut covered = RunFiles::changed(self.changed_files().to_vec());
        if self.joins_full_run && !task.on_change_only {
            covered.join(&RunFiles::every());
        }

        covered
    }
}

/// What read-only requests answer from while an apply holds the engine.
///
/// The state is a live view of what the engine publishes. The environment is a copy.
pub(crate) struct BusySnapshot {
    /// The engine's latest published state.
    pub(crate) state: watch::Receiver<DaemonState>,

    /// The environment as the busy work began. It does not change while the work runs.
    pub(crate) env: crate::EnvReport,

    /// How long the engine's shutdown may take if it cuts the busy work short.
    pub(crate) stop_budget: Duration,

    /// The config as the busy work began, which a read of run records takes definitions from.
    pub(crate) config: Config,
}

/// The whole of a shutdown, given the longest stop among the services.
fn shutdown_budget(longest_service_stop: Duration) -> Duration {
    longest_service_stop.max(TERMINATE_GRACE) + KILL_GRACE + KILL_GRACE + HOOK_OUTPUT_CAP
}

#[cfg(test)]
type PublishObserver = Box<dyn Fn(&DaemonState) + Send>;

/// The core orchestration engine.
pub struct Engine {
    /// Loaded configuration.
    config: Config,

    /// Path to the configuration file.
    config_path: PathBuf,

    /// Environment layers evaluated from the sources `config` names.
    evaluated: EvaluatedEnv,

    /// File system watcher.
    watcher: Watcher,

    /// Pattern sets for each group.
    group_patterns: HashMap<String, PatternSet>,

    /// The count of watched files, and when to take it again.
    file_count: FileCount,

    /// Managed groups with their state (ordered by config file order).
    groups: IndexMap<String, ManagedGroup>,

    /// Current daemon state (for status queries).
    state: DaemonState,

    /// The newest published copy of `state`. A host that hands the engine to an apply keeps a
    /// receiver, so status requests during the apply read what the apply last published.
    state_tx: watch::Sender<DaemonState>,

    /// Sees every state published, where a subscriber keeps only the latest.
    #[cfg(test)]
    on_publish: Option<PublishObserver>,

    /// Topologically sorted group names for dependency ordering.
    execution_order: Vec<String>,

    /// Log storage with channel-based ingestion from spawned tasks.
    log_store: crate::log_store::SharedLogStore,

    /// Currently running tasks (by "group:task" id). All tasks can run in parallel.
    running_tasks: std::collections::HashSet<String>,
    task_groups: GroupRegistry,

    /// Where the record of each run goes. The default keeps none.
    recorder: Recorder,

    /// The group runs that have not ended, by group.
    group_runs: HashMap<String, GroupRun>,

    /// Why the whole registry is being stopped. The first reason stands.
    stop_cause: Arc<OnceLock<Stopper>>,

    /// The record of each run in flight that has a command, by "group:task" id.
    runs: HashMap<String, RunRecord>,

    /// How long a run on `"auto"` goes before its warning. Tests shorten it.
    warn_after: Duration,

    /// How long a run has between the SIGTERM and the SIGKILL of its stop. Tests lengthen it.
    stop_grace: Duration,

    /// How long a change of a file watch waits before status shows it. Tests shorten it.
    show_pending_after: Duration,

    /// Set when this engine runs tasks only, for `zaz run-tasks`.
    console: Option<Console>,

    /// Every process group this run spawned and has not yet seen gone.
    ledger: SpawnLedger,

    /// When the ledger last dropped the groups that have died.
    ledger_pruned_at: Instant,

    /// Tasks that need to re-run after their current execution completes, one rerun per task.
    ///
    /// Each holds the files that everything that queued it covers. The rerun expands
    /// `${zaz:files}` and the names derived from it with them, so a file saved during a run is not
    /// skipped.
    pending_tasks: HashMap<String, RunFiles>,

    /// Dependency resolver for managing group dependencies and waiting state.
    dependency_resolver: DependencyResolver,

    /// Channel for receiving task completion signals from spawned tasks.
    task_completion_rx: mpsc::Receiver<TaskCompletion>,

    /// Sender for spawned tasks to signal task completion.
    task_completion_tx: mpsc::Sender<TaskCompletion>,

    /// Woken when a spawned task logs a line or completes, so a waiter reacts without polling.
    task_wake: Arc<Notify>,

    /// Groups whose next task completion should not cascade to dependents.
    suppress_task_completion_cascade: std::collections::HashSet<String>,

    /// Sends the notifications the user config asks for.
    notifier: Notifier,

    /// Work was asked for since the last "all ready" notification.
    ready_notice_owed: bool,

    /// The watched sources of the running config, by the path the watcher reports.
    sources: SourceIndex,

    /// Each source path that has been warned about, with the name its file had then.
    warned_spellings: HashMap<PathBuf, PathBuf>,

    /// Where a source change asks the host for a partial evaluation. Unset when no host drives
    /// the engine.
    refresh_tx: Option<mpsc::UnboundedSender<BTreeSet<PathBuf>>>,

    /// Groups whose environment a requested refresh may still change.
    ///
    /// File-change batches for these groups wait in `held` until the refresh has been applied.
    stale_groups: HashSet<String>,

    /// File-change batches waiting for a refresh, in arrival order.
    held: Vec<HeldBatch>,

    /// Where every wall-clock stamp is read from. Tests swap in a clock they control.
    clock: SharedClock,

    /// The last build generation handed to a group. A group takes the next one each time
    /// `commit_groups` swaps in a rebuilt instance, so two instances of one group never share a
    /// generation.
    last_generation: u64,

    /// The silenced lines of the task runs in flight, held for a failed run to print. Only a
    /// `zaz run-tasks` run holds them. A foreground daemon echoes no marked line and prints nothing
    /// on failure.
    silenced_runs: Option<SharedSilencedRuns>,

    /// The format of the output this engine echoes to the console.
    log_format: LogFormat,

    /// Whether `zaz run-tasks` is stopping the run because it received a signal. A task that exits
    /// non-zero from that signal prints no silenced lines.
    interrupted: bool,

    /// The last id handed to a pending start. Ids are never reused, so a chain that crosses a
    /// commit still resolves.
    next_start_id: u64,

    /// Service actions a drain took off the completion channel and has not finished. Kept here
    /// so a drain cut short by an incoming request leaves them for the next one.
    owed_service_actions: VecDeque<OwedAction>,

    /// Completions for groups an apply was stopping when they arrived, in arrival order.
    ///
    /// The completion drain takes them first once the group leaves the stopping set, so a result
    /// is handled against the group as the commit left it, ahead of anything that came later.
    /// A completion is replayed and never dropped here. It clears its run and starts the rerun
    /// queued behind it, and the generation check already drops a stale service action.
    deferred_completions: VecDeque<TaskCompletion>,
}

/// A file-change batch whose groups wait for a refreshed environment.
struct HeldBatch {
    events: Vec<FileEvent>,
    groups: Vec<String>,
}

/// Why a config is being applied, which decides how the changed groups run.
enum ApplyTrigger {
    /// A reload of the config. Added and modified groups run under the reload context.
    Reload,

    /// A refresh of the environment under an unchanged config. Modified groups run under the
    /// environment-change context, except the ones in `skip`, which a held batch runs later.
    EnvChange { skip: HashSet<String> },
}

/// Result of a config reload operation.
#[derive(Debug, Clone)]
pub enum ReloadResult {
    /// Reload succeeded with details about what changed.
    Success {
        added: Vec<String>,
        removed: Vec<String>,
        modified: Vec<String>,
    },
    /// Reload failed with an error message.
    Failed(String),
}

/// The groups of a config being applied, built before any running service is stopped.
struct StagedGroups {
    patterns: HashMap<String, PatternSet>,
    built: HashMap<String, ManagedGroup>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ConfigDiff {
    added: Vec<String>,
    removed: Vec<String>,
    modified: Vec<String>,
    unchanged: Vec<String>,
}

/// A service action a completion drain took off the channel and has not finished.
///
/// It records how far the drain got, so a replay after a cut resumes there. The generation drops an
/// action whose group a reload has since rebuilt.
#[derive(Debug, Clone)]
struct OwedAction {
    group: String,
    generation: u64,
    start: bool,
    cascade: bool,

    /// Set once the starts are planned, which is before the first await. A replay never plans
    /// the group again.
    planned: bool,

    /// The id the planned starts share.
    plan: u64,

    /// The services still to signal for a restart, each with what its restart is for.
    signals: Vec<(usize, TriggerKind)>,

    /// The dependency whose restart alone asked for this action. It is unset when a change of the
    /// group's own asked for it.
    for_owed: Option<String>,

    /// What the services' processes record as their start.
    trigger: TriggerKind,
}

impl OwedAction {
    fn new(group: &str, generation: u64, start: bool, cascade: bool, trigger: TriggerKind) -> Self {
        Self {
            group: group.to_string(),
            generation,
            start,
            cascade,
            planned: false,
            plan: 0,
            signals: Vec::new(),
            for_owed: None,
            trigger,
        }
    }
}

/// The `Ready` transition a service's readiness check is holding back.
///
/// The cascade is decided where the starts are planned. The tick that eventually settles
/// readiness runs far from that decision, and a suppressed cascade is not recoverable there. The
/// transition waits for every pending start to spawn and for every readiness check to answer.
#[derive(Debug, Clone, Copy)]
struct PendingReady {
    cascade: bool,
}

/// A service start or restart a group has queued for itself, and has not yet performed.
///
/// A group that waited for its dependencies cannot start its services where it is released, so
/// the release queues the action and keeps this record. The record stops a second release from
/// queueing the start again, and the drain acts only on a group that still holds one.
#[derive(Debug, Clone, Copy)]
struct QueuedStart {
    /// Start the services, rather than signal them to restart.
    start: bool,

    /// Restart the dependents along with this group.
    cascade: bool,

    /// What the services' processes record as their start.
    trigger: TriggerKind,
}

/// A managed watch group with its processes.
struct ManagedGroup {
    /// Group configuration.
    config: Group,

    /// Directory that relative `working_dir` values resolve against.
    config_dir: PathBuf,

    /// Evaluated environment layers every process of the group is built from.
    env: GroupEnv,

    /// Task executor.
    executor: Executor,

    /// Managed services.
    services: Vec<Service>,

    /// Current group state.
    state: GroupState,

    /// Whether services have been started at least once.
    /// Used to determine if we should start services (first time) or signal them (subsequent).
    services_started: bool,

    /// The pending start of each service, by index. It holds a crash restart too, so a service
    /// has at most one.
    pending_starts: Vec<Option<PendingStart>>,

    /// What a hold keeps back for each service, by index.
    holds: Vec<Hold>,

    /// The process of each service whose end has not been recorded, by index.
    lifetimes: Vec<Option<Lifetime>>,

    /// What parked the group on its dependencies, when its services have not started since. A
    /// release by a dependency does not say.
    parked_by: Option<TriggerKind>,

    /// Which services, by index, failed the boot that failed the group.
    ///
    /// Only the cascade of a failed boot sets it. A new start of the service clears its entry, and
    /// a new run of the group, a `Ready`, a skip, or a wait clears them all. A run of a single task
    /// replaces no boot, so it leaves them. A service that reads `Failed` alone says nothing, since
    /// it still does after a new run of the group has replaced its failed boot.
    failed_boot: Vec<bool>,

    /// Which services, by index, crashed and have not run long since. Each had its notification.
    crash_told: Vec<bool>,

    /// Which build of the group this is. A run records the generation it spawned under, and a
    /// finish from an older generation than the group's current one is a carried result.
    ///
    /// Comparing wall-clock times would decide the same thing until the clock stepped.
    generation: u64,

    /// The `Ready` transition this group owes once its services report ready.
    ///
    /// Only the group's first `Ready` is gated. A group that already reached it stays there
    /// while a crashed service respawns and checks again, the same way it stays `Ready` while
    /// a crashed service sits in backoff.
    ///
    /// A respawn that then fails its check settles the group as failed. The debt is recorded at
    /// that failure.
    pending_ready: Option<PendingReady>,

    /// Whether this instance of the group reached `Ready` and has not failed since.
    ///
    /// Dependents read readiness from this flag and never from `state.status`, which also reads
    /// `Running` while a ready group's services restart. Only `mark_ready` sets it. A failure, a
    /// skip, and `restart_all` clear it.
    reached_ready: bool,

    /// A start the group has queued for itself, while it still reports `Waiting`.
    queued_start: Option<QueuedStart>,

    /// The trigger that sent a rebuilt group to wait, such as the file change of a held batch.
    ///
    /// The release runs the group under it, so its task filtering, variables, and cascade
    /// choice are the ones the trigger had. A group that waits holds one trigger, and a later
    /// one replaces it, since it is the newer request for the same run. A run, `Ready`, a
    /// failure or skip, `restart_all`, and a rebuild clear it.
    waiting_trigger: Option<TriggerContext>,

    /// Whether an apply rebuilt the group and left its first run to a held file-change batch.
    left_to_batch: bool,

    /// Whether an apply is stopping this instance. Until the commit drops it, the group reads to
    /// its dependents as not ready.
    stopping: bool,

    /// The restart the group owes and the change that waits with it. A kept group carries it
    /// through an apply, and no new run or wait clears it by itself.
    restart: RestartState,
}

impl ManagedGroup {
    /// Forget a failed boot that the group's next result replaces.
    fn clear_failed_boot(&mut self) {
        self.failed_boot.fill(false);
    }

    /// How the group reads to the groups that depend on it.
    ///
    /// A group an apply is stopping is not ready, and not failed either, so a dependent neither
    /// starts on it nor is skipped for it.
    fn standing(&self) -> Standing {
        if self.stopping {
            return Standing::Unresolved;
        }

        if self.reached_ready {
            return Standing::Ready;
        }

        match self.state.status {
            GroupStatus::Failed | GroupStatus::Skipped => Standing::Blocked,
            GroupStatus::Waiting if self.queued_start.is_none() => Standing::Waiting,
            _ => Standing::Unresolved,
        }
    }
}

/// Answer a `GetLogs` or `GetLogsByNumber` request from a log store.
///
/// The engine and the daemon host share this, so logs read the same whether or not the engine is
/// busy applying a config. The caller drains the store first when it needs fresh lines.
pub(crate) fn answer_log_request(
    store: &crate::log_store::SharedLogStore,
    request: crate::ApiRequest,
) -> crate::ApiResponse {
    use crate::{ApiRequest, ApiResponse};

    match request {
        ApiRequest::GetLogs {
            name,
            lines,
            offset,
            limit,
            search,
            exclude_silenced,
            ..
        } => {
            let use_pagination = offset.is_some() || limit.is_some() || search.is_some();
            let exclude_silenced = exclude_silenced.unwrap_or(false);

            if use_pagination {
                let mut query = if name == "*" {
                    LogQuery::all()
                } else {
                    LogQuery::process(&name)
                };

                if let Some(off) = offset {
                    query = query.with_offset(off);
                }
                if let Some(lim) = limit {
                    query = query.with_limit(lim);
                } else if let Some(lines_limit) = lines {
                    query = query.with_limit(lines_limit);
                }
                if let Some(ref pattern) = search {
                    query = query.with_search(pattern);
                }
                if exclude_silenced {
                    query = query.excluding_silenced();
                }

                match store.query(query) {
                    Ok(result) => ApiResponse::Logs {
                        name,
                        lines: result.logs,
                        total_count: Some(result.total_count),
                        has_more: Some(result.has_more),
                        offset: Some(result.offset),
                    },
                    Err(e) => ApiResponse::error(format!("log query failed: {}", e)),
                }
            } else {
                let tail = if exclude_silenced {
                    store.get_excluding_silenced(&name, lines)
                } else {
                    store.get(&name, lines)
                };

                match tail {
                    Ok(logs) => ApiResponse::Logs {
                        name,
                        lines: logs,
                        total_count: None,
                        has_more: None,
                        offset: None,
                    },
                    Err(e) => ApiResponse::error(format!("log query failed: {}", e)),
                }
            }
        }
        ApiRequest::GetLogsByNumber { .. } => {
            let read = match numbered_read(&request) {
                Ok(read) => read,
                Err(message) => return ApiResponse::error(message),
            };

            match store.read_numbered(&read) {
                Ok(reply) => {
                    let (skipped, rows_before) = match read {
                        NumberedRead::Follow { .. } => (Some(reply.page.count), None),
                        NumberedRead::Page { .. } => (None, Some(reply.page.count)),
                    };

                    ApiResponse::NumberedLogs {
                        lines: reply.page.lines,
                        store_token: Some(reply.token),
                        skipped,
                        rows_before,
                        dropped: reply.dropped,
                        scanned_to: reply.page.scanned_to,
                    }
                }
                Err(e) => ApiResponse::error(format!("log read failed: {e}")),
            }
        }
        _ => ApiResponse::error("not a log request"),
    }
}

/// The read a `GetLogsByNumber` request asks for, or why it is malformed.
pub(crate) fn numbered_read(request: &crate::ApiRequest) -> Result<NumberedRead, String> {
    use crate::{ApiRequest, NumberedForm};

    let ApiRequest::GetLogsByNumber {
        form,
        name,
        after,
        before,
        limit,
        exclude_silenced,
    } = request
    else {
        return Err("not a read by number".to_string());
    };

    match form {
        NumberedForm::Follow => {
            if name != "*" {
                return Err("the follow form reads `*` only".to_string());
            }
            if before.is_some() {
                return Err("the follow form takes no `before`".to_string());
            }

            Ok(NumberedRead::Follow {
                after: *after,
                limit: *limit,
                exclude_silenced: exclude_silenced.unwrap_or(false),
            })
        }
        NumberedForm::Page => Ok(NumberedRead::Page {
            process: (name != "*").then(|| name.clone()),
            after: *after,
            before: *before,
            limit: *limit,
            exclude_silenced: exclude_silenced.unwrap_or(false),
        }),
    }
}

/// The answer to a read by number when there is no store yet: no lines and no token.
pub(crate) fn numbered_answer_without_store(request: &crate::ApiRequest) -> crate::ApiResponse {
    use crate::ApiResponse;

    let read = match numbered_read(request) {
        Ok(read) => read,
        Err(message) => return ApiResponse::error(message),
    };
    let (skipped, rows_before) = match read {
        NumberedRead::Follow { .. } => (Some(0), None),
        NumberedRead::Page { .. } => (None, Some(0)),
    };

    ApiResponse::NumberedLogs {
        lines: Vec::new(),
        store_token: None,
        skipped,
        rows_before,
        dropped: 0,
        scanned_to: None,
    }
}

/// Hand each service of `rebuilt` the `silence` cell of the service it replaces, set to the new
/// value. Readers still attached to the old build then mark by the new `silence`.
fn adopt_service_silence(old: &ManagedGroup, rebuilt: &mut ManagedGroup) {
    for service in &mut rebuilt.services {
        let earlier = old
            .services
            .iter()
            .find(|earlier| earlier.name() == service.name());

        if let Some(earlier) = earlier {
            service.adopt_silence(earlier.live_silence());
        }
    }
}

impl ManagedGroup {
    /// The executor for the task at `index` of the group's config.
    fn task_executor(&self, index: usize) -> Executor {
        env::process_executor(
            &self.executor,
            &self.config_dir,
            self.config.tasks[index].working_dir.as_deref(),
            &self.env,
            ProcessRef::Task(index),
        )
    }
}

impl Engine {
    /// Create a new engine from a configuration file.
    ///
    /// This blocks on the config's sources. The daemon builds its engine from a load that ran
    /// elsewhere instead.
    pub fn new(config_path: &Path) -> Result<Self, DaemonError> {
        let config_path =
            zaz_config::absolute_config_path(config_path).map_err(DaemonError::Config)?;
        let prepared = evaluate::prepare(
            &config_path,
            evaluate::ENV_FILE_READ_DEADLINE,
            &CancelHandle::new(),
        )?;

        let log_format = prepared.config.settings.log_format;

        Self::from_prepared(prepared, config_path, true, log_format, false)
    }

    /// Create a task-only engine, awaiting the load and evaluation of its config.
    ///
    /// The evaluation runs on its own thread, and so does the start of the file watch. A source or
    /// a system call that blocks does not pin a runtime worker. `zaz run-tasks` has no event loop,
    /// so this is the one place it waits.
    ///
    /// `cancel` stops the command that is running. The load then fails with a cancelled error.
    pub async fn load_task_only(
        config_path: &Path,
        cancel: CancelHandle,
    ) -> Result<Self, DaemonError> {
        let config_path =
            zaz_config::absolute_config_path(config_path).map_err(DaemonError::Config)?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let path = config_path.clone();
        evaluate::run_detached(
            move || {
                let prepared = evaluate::prepare(&path, evaluate::ENV_FILE_READ_DEADLINE, &cancel)?;
                let watching = Watching::start(&prepared, &path)?;

                Ok((prepared, watching))
            },
            move |result| {
                let _ = tx.send(result);
            },
        );

        let (prepared, watching) = rx.await.unwrap_or(Err(DaemonError::EvaluationPanicked))?;

        let log_format = prepared.config.settings.log_format;

        Self::from_watching(prepared, watching, config_path, true, log_format, true)
    }

    /// Create a new engine from a loaded configuration.
    pub fn from_config(
        config: Config,
        config_path: PathBuf,
        verbose_output: bool,
    ) -> Result<Self, DaemonError> {
        let config_path =
            zaz_config::absolute_config_path(&config_path).map_err(DaemonError::Config)?;
        let evaluated = evaluate::evaluate(
            &config,
            &config_path,
            evaluate::ENV_FILE_READ_DEADLINE,
            &CancelHandle::new(),
        )?;

        let log_format = config.settings.log_format;

        Self::from_prepared(
            Prepared { config, evaluated },
            config_path,
            verbose_output,
            log_format,
            false,
        )
    }

    /// Build an engine from a config that is already loaded and evaluated.
    ///
    /// `config_path` must be absolute. This does no source reads, but it blocks until the file
    /// watches are live, which the system can hold up. An event loop starts them on another thread
    /// and calls [`Engine::from_watching`].
    pub(crate) fn from_prepared(
        prepared: Prepared,
        config_path: PathBuf,
        verbose_output: bool,
        log_format: LogFormat,
        task_only: bool,
    ) -> Result<Self, DaemonError> {
        let watching = Watching::start(&prepared, &config_path)?;

        Self::from_watching(
            prepared,
            watching,
            config_path,
            verbose_output,
            log_format,
            task_only,
        )
    }

    /// Build an engine from a loaded config whose files are already watched. It is quick.
    ///
    /// `log_format` is the format of the echoed output. The caller passes the one its own log
    /// lines use, since both go to one console. A reload leaves it as it is.
    ///
    /// A `task_only` engine holds no services at all. `zaz run-tasks` runs tasks only, so no start,
    /// no lifecycle hook, and no shutdown stop can reach a service. A group's dependents count it
    /// met once its tasks pass.
    pub(crate) fn from_watching(
        prepared: Prepared,
        watching: Watching,
        config_path: PathBuf,
        verbose_output: bool,
        log_format: LogFormat,
        task_only: bool,
    ) -> Result<Self, DaemonError> {
        let Watching {
            mut watcher,
            sources,
            warned_spellings,
        } = watching;
        let Prepared {
            mut config,
            evaluated,
        } = prepared;

        if task_only {
            for group in &mut config.groups {
                group.services.clear();
            }
        }

        // Load user config for notification settings
        let user_config = zaz_config::load_user_config();
        let notifier = Notifier::new(user_config.notifications);

        // Determine the config directory for variable expansion
        let config_dir = config_path.parent().unwrap_or(Path::new(".")).to_path_buf();

        // The ledger stamps spawns from the realtime clock, whatever clock the engine is given
        // later. Its stamps are compared with what `ps` reports, never with the engine's.
        let clock = system_clock();
        let ledger = SpawnLedger::new(clock.clone());

        // Build pattern sets and managed groups
        let mut group_patterns = HashMap::new();
        let mut groups = IndexMap::new();

        for group in &config.groups {
            // Create pattern set for this group
            let patterns = PatternSet::new(&group.patterns, &group.ignore, &config_dir)
                .map_err(DaemonError::Watch)?;
            group_patterns.insert(group.name.clone(), patterns);
            groups.insert(
                group.name.clone(),
                build_managed_group(
                    group,
                    config.settings.shell.clone(),
                    &config_dir,
                    group_env(&evaluated, &group.name)?,
                    &ledger,
                ),
            );
        }

        // Compute execution order based on dependencies
        let execution_order = topological_sort(&config.groups)?;

        // Build dependency resolver from group configs
        let dependency_resolver = DependencyResolver::from_groups(
            config
                .groups
                .iter()
                .map(|g| (g.name.as_str(), g.depends_on.as_slice())),
        );

        let state = DaemonState {
            status: DaemonStatus::Starting,
            daemon_version: Some(crate::VERSION.to_string()),
            groups: groups
                .iter()
                .map(|(k, v)| (k.clone(), v.state.clone()))
                .collect(),
            last_change: None,
            daemon_started_at: Some(clock.now()),
            ..Default::default()
        };

        // Only `zaz run-tasks` prints a failed task's silenced lines, and only while it echoes.
        let silenced_runs = (verbose_output && task_only).then(|| {
            Arc::new(std::sync::Mutex::new(
                crate::silenced_runs::SilencedRuns::new(
                    user_config.log_storage.hot_memory_limit_bytes(),
                ),
            ))
        });

        // Create log store with user config settings
        let log_store = {
            let mut store = crate::log_store::LogStore::new()
                .with_memory_limit(user_config.log_storage.hot_memory_limit_bytes())
                .with_max_lines_per_process(user_config.log_storage.hot_max_lines_per_process);

            if verbose_output {
                let console = Console::stdout(log_format);
                store = store.with_verbose_callback(move |log| console.print(log));
            }

            let db_path = match user_config.log_storage.backend {
                LogStorageBackend::Memory => None,
                LogStorageBackend::Sqlite => {
                    let db_path = crate::log_storage_sqlite::db_path_for_config(&config_path);
                    if db_path.is_none() {
                        tracing::warn!(
                            "no state directory for the sqlite log backend: set XDG_STATE_HOME \
                             or HOME to an absolute path. Logs stay in memory for this run"
                        );
                    }

                    db_path
                }
            };

            match db_path {
                None => {
                    tracing::info!(backend = "memory", "log storage backend selected");
                }
                Some(db_path) => {
                    let policy = crate::log_storage_sqlite::RetentionPolicy {
                        max_size_bytes: user_config.log_storage.sqlite.max_size_bytes(),
                        max_lines_per_process: user_config.log_storage.sqlite.max_lines_per_process,
                    };
                    let sqlite = crate::log_storage_sqlite::SqliteLogStorage::open(&db_path)
                        .map_err(DaemonError::LogStorage)?
                        .with_retention(policy);
                    tracing::info!(
                        backend = "sqlite",
                        path = %db_path.display(),
                        max_size_bytes = policy.max_size_bytes,
                        max_lines_per_process = policy.max_lines_per_process,
                        "log storage backend selected"
                    );
                    store = store.with_sqlite(sqlite);
                }
            }

            crate::log_store::SharedLogStore::new(store)
        };

        // Create mpsc channel for task completion signals
        let (task_completion_tx, task_completion_rx) = mpsc::channel(64);

        watcher.set_patterns(group_patterns.values().cloned().collect());

        let (state_tx, _) = watch::channel(state.clone());

        Ok(Self {
            config,
            config_path,
            evaluated,
            watcher,
            group_patterns,
            file_count: FileCount::new(),
            groups,
            state,
            state_tx,
            #[cfg(test)]
            on_publish: None,
            execution_order,
            log_store,
            running_tasks: std::collections::HashSet::new(),
            task_groups: GroupRegistry::new(),
            recorder: Recorder::default(),
            group_runs: HashMap::new(),
            stop_cause: Arc::default(),
            runs: HashMap::new(),
            warn_after: WARN_AFTER,
            stop_grace: TERMINATE_GRACE,
            show_pending_after: SHOW_PENDING_AFTER,
            console: task_only.then(|| Console::stdout(log_format)),
            ledger,
            ledger_pruned_at: Instant::now(),
            pending_tasks: HashMap::new(),
            dependency_resolver,
            task_completion_rx,
            task_completion_tx,
            task_wake: Arc::new(Notify::new()),
            suppress_task_completion_cascade: std::collections::HashSet::new(),
            notifier,
            ready_notice_owed: true,
            sources,
            warned_spellings,
            refresh_tx: None,
            stale_groups: HashSet::new(),
            held: Vec::new(),
            clock,
            last_generation: 0,
            silenced_runs,
            log_format,
            interrupted: false,
            next_start_id: 0,
            owed_service_actions: VecDeque::new(),
            deferred_completions: VecDeque::new(),
        })
    }

    /// Names the changes of the file watches that are not live yet, if there are any.
    pub(crate) fn watch_ticket(&self) -> Option<WatchTicket> {
        self.watcher.ticket()
    }

    /// Whether everything that `ticket` names is live, or has failed.
    pub(crate) fn is_watching(&self, ticket: WatchTicket) -> bool {
        self.watcher.is_done(ticket)
    }

    /// Show each unfinished change of a file watch at once from here on.
    #[cfg(test)]
    pub(crate) fn show_pending_at_once(&mut self) {
        self.show_pending_after = Duration::ZERO;
    }

    /// How many changes of a file watch the state shows as of `now`.
    #[cfg(test)]
    pub(crate) fn pending_watches_at(&mut self, now: Instant) -> usize {
        self.note_watches(now);
        self.state.pending_watches.len()
    }

    /// Copy what the watcher waits for as of `now`, or has lost, into the state.
    fn note_watches(&mut self, now: Instant) {
        // An apply publishes and does not poll, so the results are taken in here too.
        self.watcher.take_results();

        self.state.pending_watches = self
            .watcher
            .pending(now)
            .into_iter()
            .filter(|pending| pending.age >= self.show_pending_after)
            .map(|pending| PendingWatch {
                dir: pending.dir.display().to_string(),
                since: EpochMillis::from_system_time(pending.since),
                is_ending: pending.is_ending,
            })
            .collect();

        self.state.watch_error = self.watcher.outage().map(|error| {
            let error = LoadError::new(
                WATCH_STOPPED,
                format!("the system stopped watching files: {error} [{WATCH_STOPPED}]"),
            )
            .with_hint(
                "zaz keeps trying to watch them again. Until then, run a group with \
                 `zaz restart-group`",
            );

            Box::new(error)
        });
    }

    /// Register the sources of the config that was just applied with the watcher.
    fn resync_sources(&mut self) {
        let config_dir = self
            .config_path
            .parent()
            .unwrap_or(Path::new("."))
            .to_path_buf();

        self.sources = register_sources(
            &mut self.watcher,
            &self.config,
            self.evaluated.prints(),
            &config_dir,
            &mut self.warned_spellings,
        );
    }

    /// Whether a group waits for a dependency, with no start queued.
    #[cfg(test)]
    fn is_waiting(&self, group: &str) -> bool {
        self.standing_of(group) == Standing::Waiting
    }

    /// The dependencies a waiting group still waits for.
    #[cfg(test)]
    fn waiting_for(&self, group: &str) -> Option<HashSet<String>> {
        if !self.is_waiting(group) {
            return None;
        }

        let view = self.standing_view();

        Some(
            self.dependency_resolver
                .get_dependencies(group)
                .into_iter()
                .filter(|dep| !matches!(view(dep), Standing::Ready | Standing::Blocked))
                .collect(),
        )
    }

    /// Hold a batch for `group`, as a pending refresh would.
    #[cfg(test)]
    pub(crate) fn hold_batch_for_test(&mut self, group: &str) {
        self.stale_groups.insert(group.to_string());
        self.held.push(HeldBatch {
            events: Vec::new(),
            groups: vec![group.to_string()],
        });
    }

    /// How many batches wait for a refresh.
    #[cfg(test)]
    pub(crate) fn held_count(&self) -> usize {
        self.held.len()
    }

    /// Read every wall-clock stamp from `clock` from here on.
    pub(crate) fn set_clock(&mut self, clock: SharedClock) {
        self.clock = clock;
    }

    /// Warn a run on `"auto"` after `warn_after` from here on.
    #[cfg(test)]
    pub(crate) fn set_warn_after(&mut self, warn_after: Duration) {
        self.warn_after = warn_after;
    }

    /// Give each run started from here on `stop_grace` between the signals of its stop.
    #[cfg(test)]
    pub(crate) fn set_stop_grace(&mut self, stop_grace: Duration) {
        self.stop_grace = stop_grace;
    }

    /// Mirror the record of this run's process groups to `path`, for a later daemon to read if
    /// this one never shuts down cleanly.
    pub(crate) fn record_run_at(&self, path: PathBuf, started_at: EpochMillis) {
        self.ledger
            .record_at(path, self.config_path.clone(), started_at);
    }

    /// Report `started_at` as the daemon's start, for a daemon whose host started before the
    /// engine was built.
    pub(crate) fn set_daemon_started_at(&mut self, started_at: EpochMillis) {
        self.state.daemon_started_at = Some(started_at);
    }

    /// Let source changes ask a host for a partial evaluation.
    pub(crate) fn set_refresh_sender(&mut self, tx: mpsc::UnboundedSender<BTreeSet<PathBuf>>) {
        self.refresh_tx = Some(tx);
    }

    /// The running config, for an evaluation that must not read `zaz.toml` again.
    pub(crate) fn config_snapshot(&self) -> Config {
        self.config.clone()
    }

    pub(crate) fn config(&self) -> &Config {
        &self.config
    }

    fn group_has_runnable_tasks(&self, group_name: &str, trigger_ctx: &TriggerContext) -> bool {
        self.groups
            .get(group_name)
            .map(|g| {
                g.config.tasks.iter().any(|t| {
                    !t.on_change_only
                        || trigger_ctx.run_on_change_tasks
                        || g.restart.reruns.contains_key(t.name())
                })
            })
            .unwrap_or(false)
    }

    fn group_has_services(&self, group_name: &str) -> bool {
        self.groups
            .get(group_name)
            .map(|g| !g.services.is_empty())
            .unwrap_or(false)
    }

    /// Get current daemon state.
    pub fn state(&self) -> &DaemonState {
        &self.state
    }

    /// A refreshed copy of the daemon state, as a status request reports it.
    pub(crate) fn status_snapshot(&mut self) -> DaemonState {
        self.update_state();
        self.state.clone()
    }

    /// What the host answers read-only requests from while the engine is busy.
    ///
    /// The state follows the engine as it publishes. The environment report and the stop budget
    /// are fixed as of this call.
    pub(crate) fn busy_snapshot(&mut self) -> BusySnapshot {
        self.update_state();

        BusySnapshot {
            state: self.state_tx.subscribe(),
            env: self.env_report(),
            stop_budget: self.stop_budget(),
            config: self.config_snapshot(),
        }
    }

    /// Report the daemon as `Running`, as a first start does from the moment its groups are built.
    pub(crate) fn mark_running(&mut self) {
        self.state.status = DaemonStatus::Running;
        self.update_state();
    }

    /// A handle to the log store that outlives a borrow of the engine.
    pub(crate) fn log_handle(&self) -> crate::log_store::SharedLogStore {
        self.log_store.clone()
    }

    /// Get a sender for submitting logs (for spawned tasks).
    pub fn log_sender(&self) -> LogSender {
        self.log_store.sender()
    }

    /// Add a log line to storage.
    pub fn push_log(&mut self, log: LogLine) -> Result<(), DaemonError> {
        self.log_store.push(log)?;
        Ok(())
    }

    /// Get stored logs for a process.
    ///
    /// If `name` is "*", returns logs from all processes sorted by timestamp.
    pub fn get_logs(&self, name: &str, limit: Option<usize>) -> Result<Vec<LogLine>, DaemonError> {
        Ok(self.log_store.get(name, limit)?)
    }

    /// Query logs with pagination and filtering support.
    ///
    /// This is the new API for log retrieval that supports pagination.
    pub fn query_logs(&self, query: LogQuery) -> Result<LogQueryResult, DaemonError> {
        Ok(self.log_store.query(query)?)
    }

    /// Start reading a freshly spawned service's output into the logs.
    fn spawn_output_readers(&self, output: ServiceOutput) {
        let ServiceOutput {
            process,
            group,
            source,
            silence,
        } = output;

        match source {
            OutputSource::Pty(reader) => {
                let log_tx = self.log_store.sender();
                tokio::task::spawn_blocking(move || {
                    read_pty(reader, &process, &group, &silence, &log_tx);
                });
            }
            OutputSource::Pipes(pipes) => {
                if let Some(stdout) = pipes.stdout {
                    tokio::spawn(read_pipe(
                        stdout,
                        process.clone(),
                        group.clone(),
                        OutputKind::Stdout,
                        silence.clone(),
                        self.log_store.sender(),
                    ));
                }

                if let Some(stderr) = pipes.stderr {
                    tokio::spawn(read_pipe(
                        stderr,
                        process,
                        group,
                        OutputKind::Stderr,
                        silence,
                        self.log_store.sender(),
                    ));
                }
            }
        }
    }

    /// Process incoming logs from spawned tasks.
    ///
    /// This MUST be called before handling API requests to ensure fresh logs
    /// are visible. Also call periodically in the main loop.
    pub fn process_incoming_logs(&mut self) -> Result<(), DaemonError> {
        self.log_store.drain()?;
        Ok(())
    }

    /// Run the persistent-log retention sweep if the periodic cadence
    /// has elapsed. Cheap when nothing is due — the gate inside
    /// [`LogStore::maybe_enforce_retention_tick`] short-circuits without
    /// touching the SQLite connection.
    pub fn maybe_enforce_log_retention(&mut self) -> Result<(), DaemonError> {
        self.log_store
            .maybe_enforce_retention_tick(RETENTION_CADENCE)?;
        Ok(())
    }

    /// Run the initial startup sequence.
    ///
    /// This runs all tasks (respecting on_change_only) and starts all services.
    /// Groups with no tasks (or only on_change_only tasks) will have their services
    /// started immediately. Groups with tasks will have services started after
    /// all tasks complete successfully.
    pub async fn startup(&mut self) -> Result<(), DaemonError> {
        tracing::info!("starting initial run");
        self.mark_running();

        let trigger_ctx = self.startup_context();
        let ready_groups = self.park_groups_with_unready_dependencies(TriggerKind::Startup);

        self.update_state();

        let mut chain = StartChain::default();
        self.execute_groups(&ready_groups, &trigger_ctx, &mut chain)
            .await;

        self.update_state();
        Ok(())
    }

    /// Mark every group that has an unready dependency as `Waiting`, in execution order, and
    /// return the groups that can run now.
    ///
    /// A first start and `restart_all` begin from groups none of which has run, so the parking
    /// comes before any group runs. A group released later starts from the waiting set.
    fn park_groups_with_unready_dependencies(&mut self, parked_by: TriggerKind) -> Vec<String> {
        let mut ready_groups = Vec::new();

        for group_name in self.execution_order.clone() {
            match self.gate(&group_name) {
                Gate::Wait(unready_deps) => {
                    tracing::debug!(
                        group = %group_name,
                        waiting_for = ?unready_deps,
                        "group waiting for dependencies"
                    );
                    self.mark_waiting(&group_name);

                    if let Some(group) = self.groups.get_mut(&group_name) {
                        group.parked_by = Some(parked_by);
                    }
                }
                Gate::Skip | Gate::Run => ready_groups.push(group_name),
            }
        }

        ready_groups
    }

    /// The groups whose patterns match any of the events.
    fn groups_matching(&self, events: &[FileEvent]) -> Vec<String> {
        let mut affected_groups = Vec::new();

        for (name, patterns) in &self.group_patterns {
            if events.iter().any(|e| patterns.matches(&e.path)) {
                affected_groups.push(name.clone());
            }
        }

        affected_groups
    }

    /// The paths of a batch that the group's own patterns select.
    fn files_for_group(&self, group_name: &str, events: &[FileEvent]) -> Vec<PathBuf> {
        let Some(patterns) = self.group_patterns.get(group_name) else {
            return Vec::new();
        };

        // A file that two sources name has an event for each.
        let files: BTreeSet<&Path> = events
            .iter()
            .filter(|e| patterns.matches(&e.path))
            .map(|e| e.path.as_path())
            .collect();

        files.into_iter().map(Path::to_path_buf).collect()
    }

    /// Route one batch from the watcher.
    ///
    /// A batch with source paths asks the host for a partial evaluation. Groups whose environment
    /// that evaluation may change wait for it. The batch runs at once for every other group.
    async fn route_changes(&mut self, events: Vec<FileEvent>) -> Result<(), DaemonError> {
        // Stamped here and not at the run, since a save may only feed an environment, or wait for a
        // refresh. Neither may start a run that would publish the time.
        self.state.last_change = Some(self.clock.now());
        self.update_state();

        let sources: BTreeSet<PathBuf> = events.iter().filter_map(|e| e.source.clone()).collect();

        if !sources.is_empty() {
            self.request_refresh(sources);
        }

        let affected = self.groups_matching(&events);
        let (held, now): (Vec<String>, Vec<String>) = affected
            .into_iter()
            .partition(|group| self.stale_groups.contains(group));

        if !held.is_empty() {
            tracing::info!(
                groups = ?held,
                "holding file changes until the environment refresh is applied"
            );
            self.held.push(HeldBatch {
                events: events.clone(),
                groups: held,
            });
        }

        if !now.is_empty() {
            let mut chain = StartChain::default();
            self.run_changes(events, now, &mut chain).await;
        }

        Ok(())
    }

    /// Ask the host to evaluate the sources behind these paths again.
    fn request_refresh(&mut self, sources: BTreeSet<PathBuf>) {
        let Some(tx) = &self.refresh_tx else {
            return;
        };

        let mut levels = Vec::new();
        for key in &sources {
            levels.extend_from_slice(self.sources.levels(key));
        }

        let groups = sources::groups_fed_by(&self.config, &levels);

        tracing::info!(sources = ?sources, groups = ?groups, "watched sources changed");

        if tx.send(sources).is_ok() {
            self.stale_groups.extend(groups);
        }
    }

    /// Run the file-change triggers for `affected_groups`.
    ///
    /// A group waits with its change while a dependency restarts, or while the same save restarts
    /// one. The waiting changes are recorded before the first run is awaited, so a call cut short
    /// loses none.
    async fn run_changes(
        &mut self,
        events: Vec<FileEvent>,
        affected_groups: Vec<String>,
        chain: &mut StartChain,
    ) {
        if affected_groups.is_empty() {
            tracing::debug!("no groups affected by changes");
            return;
        }

        let targets: Vec<String> = self
            .execution_order
            .iter()
            .filter(|group| affected_groups.contains(*group))
            .cloned()
            .collect();

        tracing::info!(
            files = events.len(),
            affected = ?targets,
            "processing file changes"
        );

        // A rebuilt group that an apply left to this batch has not run yet, and takes its gate in
        // turn below.
        let waiting: HashSet<String> = targets
            .iter()
            .filter(|group| {
                !self.groups.get(*group).is_some_and(|g| g.left_to_batch)
                    && self.change_must_wait(group, &targets)
            })
            .cloned()
            .collect();

        for group_name in &waiting {
            let files = RunFiles::changed(self.files_for_group(group_name, &events));
            self.fold_change(group_name, &files);
            self.cut_group_run(group_name, Stopper::FileChange);
        }

        for group_name in targets.iter().filter(|group| !waiting.contains(*group)) {
            let files = RunFiles::changed(self.files_for_group(group_name, &events));

            // A change that waited and has not been released yet joins this run.
            let files = self.take_waiting_change(group_name, files);
            let mut trigger_ctx = self.file_change_context(files);

            if self.take_left_to_batch(group_name) {
                trigger_ctx.joins_full_run = true;
                self.run_gated(std::slice::from_ref(group_name), &trigger_ctx, chain)
                    .await;
            } else {
                self.execute_groups(std::slice::from_ref(group_name), &trigger_ctx, chain)
                    .await;
            }
        }

        self.report_restart_waits();
    }

    /// Run the batches that waited for a refresh, against the environment now in place.
    ///
    /// Groups the config no longer has are dropped from a batch. A batch runs a group only when
    /// one of its paths still matches the group's patterns, since a reload may have changed them.
    /// A group a reload rebuilt for its batch, and that no batch runs, runs once under the reload
    /// context so it is not left stopped.
    pub(crate) async fn release_held(&mut self) {
        self.stale_groups.clear();

        let mut chain = StartChain::default();

        for batch in std::mem::take(&mut self.held) {
            let groups: Vec<String> = batch
                .groups
                .into_iter()
                .filter(|group| self.groups.contains_key(group))
                .filter(|group| {
                    self.group_patterns.get(group).is_some_and(|patterns| {
                        batch.events.iter().any(|e| patterns.matches(&e.path))
                    })
                })
                .collect();

            self.run_changes(batch.events, groups, &mut chain).await;
        }

        let remaining: Vec<String> = self
            .execution_order
            .iter()
            .filter(|group| self.groups.get(*group).is_some_and(|g| g.left_to_batch))
            .cloned()
            .collect();

        if remaining.is_empty() {
            return;
        }

        for group in &remaining {
            self.take_left_to_batch(group);
        }

        let trigger_ctx = self.released_reload_context(remaining.len());
        self.run_gated(&remaining, &trigger_ctx, &mut chain).await;
    }

    /// Clear a group's mark that an apply left its first run to a held batch, and say whether it
    /// was set.
    fn take_left_to_batch(&mut self, group_name: &str) -> bool {
        self.groups
            .get_mut(group_name)
            .is_some_and(|group| std::mem::take(&mut group.left_to_batch))
    }

    /// Run the groups an apply rebuilt, each once its dependencies allow.
    ///
    /// The groups go in order, and each reads its dependencies as the groups before it left them.
    /// A group whose dependencies are all ready runs. A group with a dependency still short of
    /// `Ready` waits for it. A group with a failed or skipped dependency is skipped, and so are
    /// the groups behind it that were waiting for it.
    ///
    /// A rebuilt group that runs does not restart its `Ready` dependents when the trigger does
    /// not cascade.
    async fn run_gated(
        &mut self,
        groups: &[String],
        trigger_ctx: &TriggerContext,
        chain: &mut StartChain,
    ) {
        for group_name in groups {
            match self.gate(group_name) {
                Gate::Run => {
                    // A change that waited through the apply runs now, and cascades as a change.
                    let waited = self.gated_change_context(group_name);
                    let trigger_ctx = waited.as_ref().unwrap_or(trigger_ctx);

                    if !trigger_ctx.should_cascade
                        && self.group_has_runnable_tasks(group_name, trigger_ctx)
                    {
                        self.suppress_task_completion_cascade
                            .insert(group_name.clone());
                    }

                    self.execute_groups(std::slice::from_ref(group_name), trigger_ctx, chain)
                        .await;
                }
                Gate::Wait(unready_deps) => {
                    tracing::info!(
                        group = %group_name,
                        waiting_for = ?unready_deps,
                        "rebuilt group waiting for dependencies"
                    );
                    self.mark_waiting(group_name);
                    self.keep_waiting_trigger(group_name, trigger_ctx);
                }
                Gate::Skip => {
                    tracing::info!(
                        group = %group_name,
                        "skipping rebuilt group due to failed dependency"
                    );
                    self.cascade_skip(group_name, Stopping::NONE);
                }
            }
        }

        self.update_state();
    }

    /// The groups that have a file-change batch waiting for a refresh.
    fn held_groups(&self) -> HashSet<String> {
        self.held
            .iter()
            .flat_map(|batch| batch.groups.iter().cloned())
            .collect()
    }

    /// Apply the environment a refresh evaluated, rebuilding only the groups it changed.
    ///
    /// The held batches keep waiting. The host releases them once no refresh is queued.
    pub(crate) async fn apply_refresh(&mut self, evaluated: EvaluatedEnv) -> ReloadResult {
        let skip = self.held_groups();
        let prepared = Prepared {
            config: self.config.clone(),
            evaluated,
        };

        self.apply_with(prepared, ApplyTrigger::EnvChange { skip })
            .await
    }

    /// Record a refresh that failed. The running environment stays in place.
    pub(crate) fn refresh_failed(&mut self, error: &DaemonError) {
        tracing::error!(error = %error, "failed to refresh the environment from its sources");

        self.state.env_refresh_error = Some(error.to_load_error());

        if let Err(e) = self.push_log(LogLine::daemon(
            "zaz",
            format!("environment refresh failed, keeping the running environment: {error}"),
        )) {
            tracing::error!(error = %e, "failed to record the refresh failure");
        }
        self.update_state();
    }

    /// Execute the given groups under a shared trigger context.
    ///
    /// The services the groups start are chained in `chain`, so they spawn in the order the groups
    /// run, each after the delay of the one before it.
    async fn execute_groups(
        &mut self,
        groups: &[String],
        trigger_ctx: &TriggerContext,
        chain: &mut StartChain,
    ) {
        tracing::debug!(
            group_count = groups.len(),
            trigger_source = ?trigger_ctx.source,
            run_on_change_tasks = trigger_ctx.run_on_change_tasks,
            should_cascade = trigger_ctx.should_cascade,
            "executing groups"
        );

        for group_name in groups {
            if trigger_ctx.skips_hold {
                self.skip_hold(group_name);
            }

            if self.group_has_runnable_tasks(group_name, trigger_ctx) {
                self.spawn_group_tasks(group_name, trigger_ctx);
                continue;
            }

            if self.group_has_services(group_name) {
                let should_start = self
                    .groups
                    .get(group_name)
                    .map(|group| !group.services_started)
                    .unwrap_or(true);

                self.await_group_run(group_name, trigger_kind(trigger_ctx));
                let trigger = lifetimes::start_trigger(&self.groups[group_name], trigger_ctx);
                self.restart_services(
                    group_name,
                    should_start,
                    trigger_ctx.should_cascade,
                    trigger,
                    chain,
                );
                self.settle_or_hold(group_name, trigger_ctx.should_cascade, Stopping::NONE)
                    .await;

                continue;
            }

            // A group with nothing runnable still becomes Ready, so dependency markers and
            // task-only service groups can unblock dependents.
            if self.dependencies_ready(group_name) {
                self.settle_owed_restart(group_name);
            }

            self.begin_group_run(group_name, trigger_kind(trigger_ctx));
            self.finish_ready(group_name, trigger_ctx.should_cascade, Stopping::NONE)
                .await;
        }

        // Noted after the groups have run, so what they started is what gets restarted again.
        if trigger_ctx.acts_at_once {
            for group_name in groups {
                self.follow_manual_restart(group_name);
            }
        }
    }

    /// Spawn all tasks in a group. Each task runs in parallel with per-task deduplication.
    fn spawn_group_tasks(&mut self, group_name: &str, trigger_ctx: &TriggerContext) {
        tracing::debug!(
            group = %group_name,
            trigger_source = ?trigger_ctx.source,
            run_on_change_tasks = trigger_ctx.run_on_change_tasks,
            should_cascade = trigger_ctx.should_cascade,
            "spawning group tasks"
        );

        self.drop_owed_actions(group_name);

        // A group with no running service to signal later restarts by this run.
        let settles_restart = self
            .groups
            .get(group_name)
            .is_some_and(|group| !group.services_started || group.services.is_empty());

        if settles_restart && self.dependencies_ready(group_name) {
            self.settle_owed_restart(group_name);
        }

        // Get group configuration
        let (tasks, executors) = {
            let Some(group) = self.groups.get_mut(group_name) else {
                tracing::warn!(group = %group_name, "group not found");
                return;
            };
            group.state.status = GroupStatus::Running;
            group.clear_failed_boot();
            group.queued_start = None;
            group.waiting_trigger = None;
            group.left_to_batch = false;
            let trigger = lifetimes::start_trigger(group, trigger_ctx);
            group.restart.begin_run(trigger_ctx, trigger);
            let executors: Vec<Executor> = (0..group.config.tasks.len())
                .map(|idx| group.task_executor(idx))
                .collect();
            (group.config.tasks.clone(), executors)
        };

        self.begin_group_run(group_name, trigger_kind(trigger_ctx));

        // Spawn each task independently (parallel execution)
        for (idx, task) in tasks.iter().enumerate() {
            // An on_change_only task runs for a change, or for the rerun a restart owes it.
            if task.on_change_only
                && !trigger_ctx.run_on_change_tasks
                && !self.owes_rerun(group_name, task.name())
            {
                tracing::debug!(task = %task.name(), "skipping on_change_only task");
                continue;
            }

            self.note_task_in_run(group_name, task.name(), &task.command);

            // Expand variables in command
            let files = self.start_files(group_name, task, trigger_ctx);
            let command = match self.command_for(group_name, &task.command, &files) {
                Ok(cmd) => cmd,
                Err(e) => {
                    self.fail_task_start(
                        group_name,
                        task.name(),
                        &task.command,
                        &e.to_string(),
                        &files,
                    );
                    continue;
                }
            };

            self.spawn_task(
                group_name,
                task.name(),
                command,
                executors[idx].clone(),
                task.silence,
                &files,
            );
        }

        self.update_state();
    }

    /// Record that a task run started, and return the build generation of its group and the time
    /// of the start.
    fn mark_task_started(&mut self, group_name: &str, task_name: &str) -> (u64, EpochMillis) {
        self.take_held_places(group_name);

        let now = self.clock.now();
        let Some(group) = self.groups.get_mut(group_name) else {
            return (0, now);
        };

        if let Some(task) = group.state.tasks.iter_mut().find(|t| t.name == task_name) {
            task.status = ProcessStatus::Running;
            task.last_started_at = Some(now);
        }

        (group.generation, now)
    }

    /// Fail a task whose command did not expand, through the path every failed run takes. The
    /// task never runs. Its log says why, and its completion arrives as a failure, so the group
    /// settles and the groups behind it are skipped.
    ///
    /// A task that is already running queues a rerun instead, with `files`. The rerun expands
    /// again when the run ends, and fails there if the command still will not expand.
    fn fail_task_start(
        &mut self,
        group_name: &str,
        task_name: &str,
        written: &str,
        error: &str,
        files: &RunFiles,
    ) {
        let task_id = format!("{}:{}", group_name, task_name);

        if self.running_tasks.contains(&task_id) {
            self.queue_rerun(group_name, task_name, files);
            return;
        }

        tracing::error!(task = %task_name, group = %group_name, error = %error, "variable expansion failed");

        self.running_tasks.insert(task_id.clone());
        let (generation, _) = self.mark_task_started(group_name, task_name);

        // No worker listens, so a restart finds this run's completion on its way. The record keeps
        // the files for the rerun.
        let limit = self.run_limit(group_name, task_name);
        let (run, _) = RunRecord::new(
            group_name,
            task_name,
            limit,
            files,
            self.warn_after,
            self.stop_grace,
        );
        self.runs.insert(task_id.clone(), run);

        if let Some(held) = &self.silenced_runs {
            held.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .begin(group_name, task_name);
        }

        let log_tx = TaskLogSender {
            tx: self.log_store.sender(),
            wake: self.task_wake.clone(),
            held: self.silenced_runs.clone(),
        };
        let completion_tx = self.task_completion_tx.clone();
        let wake = self.task_wake.clone();
        let line = LogLine::daemon(
            task_name,
            format!("failed: variable expansion failed: {error}"),
        )
        .with_group(group_name);
        let now = self.clock.now();
        self.recorder.record(Record {
            kind: RecordKind::Task,
            group: group_name.to_string(),
            name: task_name.to_string(),
            command: Some(written.to_string()),
            started: now,
            finished: now,
            duration: Duration::ZERO,
            ready: None,
            usage: None,
            end: RunEnd::NeverSpawned(format!("variable expansion failed: {error}")),
            stopper: None,
            trigger: None,
            spawned: Vec::new(),
        });

        let completion = TaskCompletion {
            task_id,
            group_name: group_name.to_string(),
            task_name: task_name.to_string(),
            success: false,
            status: ProcessStatus::Failed,
            duration_ms: Some(0),
            exit_code: None,
            finished_at: now,
            generation,
        };

        tokio::spawn(async move {
            let _ = log_tx.send(line).await;
            let _ = completion_tx.send(completion).await;
            wake.notify_one();
        });
    }

    /// Queue one rerun of a running task, and add `files` to the files it will cover.
    ///
    /// A rerun that a restart already owes the task is that one rerun, and is due now.
    fn queue_rerun(&mut self, group_name: &str, task_name: &str, files: &RunFiles) {
        let task_id = format!("{}:{}", group_name, task_name);

        tracing::debug!(task_id = %task_id, "task already running, queuing for later");

        if let Some(rerun) = self.owed_rerun_mut(group_name, task_name) {
            rerun.files.join_changed(files);
            rerun.due = true;
            return;
        }

        self.pending_tasks
            .entry(task_id)
            .and_modify(|queued| queued.join(files))
            .or_insert_with(|| files.clone());
    }

    /// Spawn a single task if not already running.
    ///
    /// A task that is already running queues a rerun instead, which expands with `files` along
    /// with those of any other save that queued it.
    fn spawn_task(
        &mut self,
        group_name: &str,
        task_name: &str,
        command: CommandText,
        executor: Executor,
        silence: zaz_config::Silence,
        files: &RunFiles,
    ) {
        self.ready_notice_owed = true;

        let task_id = format!("{}:{}", group_name, task_name);

        if self.running_tasks.contains(&task_id) {
            self.queue_rerun(group_name, task_name, files);
            return;
        }

        // Mark task as running. A rerun replaces the start and leaves the previous finish, exit
        // code, and duration in place until this run ends.
        self.running_tasks.insert(task_id.clone());

        let (generation, started_at) = self.mark_task_started(group_name, task_name);

        let executor =
            executor.with_spawn_hook(self.ledger.hook(format!("{group_name}/{task_name}")));

        let limit = self.run_limit(group_name, task_name);
        let (run, watch) = RunRecord::new(
            group_name,
            task_name,
            limit,
            files,
            self.warn_after,
            self.stop_grace,
        );
        self.runs.insert(task_id.clone(), run);

        let ctx = TaskExecutionContext {
            task_id,
            group_name: group_name.to_string(),
            task_name: task_name.to_string(),
            generation,
            command,
            started_at,
            recorder: self.recorder.clone(),
            stop_cause: self.stop_cause.clone(),
            executor,
            silence,
            groups: self.task_groups.clone(),
            _reservation: self.task_groups.reserve(),
            clock: self.clock.clone(),
            watch,
            console: self.console.clone(),
            notifier: self.notifier.clone(),
        };

        if let Some(held) = &self.silenced_runs {
            held.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .begin(group_name, task_name);
        }

        let log_tx = TaskLogSender {
            tx: self.log_store.sender(),
            wake: self.task_wake.clone(),
            held: self.silenced_runs.clone(),
        };
        let completion_tx = self.task_completion_tx.clone();
        let wake = self.task_wake.clone();

        tracing::info!(task = %task_name, group = %group_name, "spawning task execution");

        // Spawn the task execution
        tokio::spawn(async move {
            let completion = execute_task(ctx, log_tx).await;
            // Send completion signal (ignore error if receiver dropped)
            let _ = completion_tx.send(completion).await;
            wake.notify_one();
        });
    }

    /// Print or drop the silenced lines a task run held, now that its completion arrived.
    ///
    /// The task's sender puts each silenced line into the run's buffer as it sends the line. The
    /// drain comes first so that the run's unmarked lines reach the console before the failure
    /// block does.
    ///
    /// A failed run prints. A run that passed drops its lines. So does a run that `zaz run-tasks`
    /// stopped with a signal of its own.
    fn settle_silenced_run(&mut self, completion: &TaskCompletion) {
        let Some(held) = self.silenced_runs.clone() else {
            return;
        };

        self.drain_task_logs();

        let run = held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take(&completion.group_name, &completion.task_name);

        if let Some(run) = run {
            if !completion.success && !self.interrupted {
                Console::stdout(self.log_format).print_block(|out, format| {
                    crate::silenced_runs::write_failed_run(
                        out,
                        format,
                        &completion.group_name,
                        &completion.task_name,
                        &run,
                    );
                });
            }
        }
    }

    /// Record that `zaz run-tasks` is stopping the run on a signal, so a task that exits non-zero
    /// from that signal prints no silenced lines. Call it before signalling the tasks.
    pub fn mark_interrupted(&mut self) {
        self.interrupted = true;
        let _ = self.stop_cause.set(Stopper::Interrupt);
        self.cut_all_group_runs(Stopper::Interrupt);
    }

    /// Keep a record of each run from now on.
    pub fn set_recorder(&mut self, recorder: Recorder) {
        self.recorder = recorder;
    }

    /// Process completed task executions and handle pending re-runs.
    ///
    /// When all tasks in a group complete successfully:
    /// - If services haven't been started yet, start them
    /// - If services are already running, signal them to restart
    pub async fn process_task_completions(&mut self) {
        self.drain_completions(Stopping::NONE).await;
    }

    /// Whether a poll that is not allowed to touch `group_name` must leave it alone.
    ///
    /// A group in `stopping` is being replaced by an apply. A kept group that directly depends on
    /// one, and has spawned no service in this run, has not started yet. Its start has to follow
    /// the commit, once the rebuilt dependency is there for it, so the poll holds it. A group that
    /// already spawned a service has started and carries on, since the apply does not rebuild it
    /// and anything dropped would be lost.
    ///
    /// The answer comes from the stopping set that is passed in. The engine keeps no mode for it.
    fn held_by(&self, group_name: &str, stopping: Stopping<'_>) -> bool {
        if stopping.contains(group_name) {
            return true;
        }

        let Some(group) = self.groups.get(group_name) else {
            return false;
        };

        let on_stopping = self
            .dependency_resolver
            .get_dependencies(group_name)
            .iter()
            .any(|dep| stopping.contains(dep));

        on_stopping
            && group
                .state
                .services
                .iter()
                .all(|process| process.last_started_at.is_none())
    }

    /// The next completion for a group a poll may touch, buffered ones first.
    ///
    /// A completion for a held group waits in the side buffer, in arrival order, until a drain
    /// runs that does not hold the group. The take and the store happen with no await between, so
    /// a drain cut short loses none.
    fn next_completion(&mut self, stopping: Stopping<'_>) -> Option<TaskCompletion> {
        if let Some(at) = self
            .deferred_completions
            .iter()
            .position(|completion| !self.held_by(&completion.group_name, stopping))
        {
            return self.deferred_completions.remove(at);
        }

        while let Ok(completion) = self.task_completion_rx.try_recv() {
            if self.held_by(&completion.group_name, stopping) {
                self.deferred_completions.push_back(completion);
            } else {
                return Some(completion);
            }
        }

        None
    }

    /// Process the completions of every group a poll may touch.
    ///
    /// A group in `stopping` is being replaced by an apply, and a kept group waiting to start on
    /// one is held with it. Their completions and owed actions wait for the commit, and nothing the
    /// drain starts, signals, or skips reaches a group in `stopping`.
    async fn drain_completions(&mut self, stopping: Stopping<'_>) {
        // Groups that failed, for the failure cascade. The service actions the drain finds go to
        // `owed_service_actions`, which belongs to the engine so a drain cut short keeps them.
        let mut failed_groups: Vec<String> = Vec::new();

        while let Some(completion) = self.next_completion(stopping) {
            // Handle synthetic service actions for groups without tasks.
            if completion.task_id == SERVICE_START_TASK_ID
                || completion.task_id == SERVICE_RESTART_TASK_ID
            {
                // The action runs only for the group instance that queued it, and only while that
                // instance still holds the record. A reload that rebuilt the group, a manual
                // restart, or a start that already ran leaves nothing to act on.
                let queued = self
                    .groups
                    .get(&completion.group_name)
                    .filter(|group| group.generation == completion.generation)
                    .and_then(|group| group.queued_start);

                let already_collected = self
                    .owed_service_actions
                    .iter()
                    .any(|owed| owed.group == completion.group_name);

                match queued {
                    Some(queued) if !already_collected => {
                        tracing::debug!(
                            group = %completion.group_name,
                            should_start = queued.start,
                            "processing a queued service action"
                        );
                        self.owed_service_actions.push_back(OwedAction::new(
                            &completion.group_name,
                            completion.generation,
                            queued.start,
                            queued.cascade,
                            queued.trigger,
                        ));
                    }
                    _ => tracing::debug!(
                        group = %completion.group_name,
                        "dropping a service action the group no longer holds"
                    ),
                }

                continue;
            }

            // What the run printed comes first on the console, so that the event cannot break up its
            // last line.
            self.drain_task_logs();

            tracing::info!(
                task_id = %completion.task_id,
                success = %completion.success,
                "task execution completed"
            );

            // Remove from running set first (needed for group status check)
            self.running_tasks.remove(&completion.task_id);
            let stopped = self
                .runs
                .remove(&completion.task_id)
                .and_then(|run| run.marks.stop_reason.get().copied());

            // A run zaz stopped for a restart leaves no outcome, however it ended.
            let dropped = stopped == Some(StopReason::Restart);

            self.settle_silenced_run(&completion);

            if let (Some(console), Some(reason)) = (self.console.clone(), stopped) {
                // The run's last lines may still be on their way, and they print first.
                self.drain_task_logs();
                console.print(&LogLine::daemon(&completion.task_name, reason.end_line()));
            }

            // A reload may have removed the task, renamed it, or replaced it with a service of
            // the same name. The run's result describes nothing that exists now, so it writes
            // no state and notifies nobody. The group still recomputes below, because this may
            // be the last run it was waiting on.
            let task_name = completion.task_name.clone();
            let task_exists = self
                .groups
                .get(&completion.group_name)
                .is_some_and(|group| group.state.tasks.iter().any(|t| t.name == task_name));

            if !task_exists {
                tracing::debug!(
                    task_id = %completion.task_id,
                    "dropping a completion for a task the rebuilt group no longer has"
                );

                // No rerun of it can follow, so none may keep the group from being computed.
                self.pending_tasks.remove(&completion.task_id);
            } else if let Some(event) = completion_event(&completion, stopped) {
                self.notifier.send(event);
            }

            // Update task state and recalculate group status. The result lands on the task of
            // this name, never on the one at the index it had when it spawned. A reload that
            // rebuilt the group in between may have reordered, renamed, or dropped it.
            if let Some(group) = self.groups.get_mut(&completion.group_name) {
                let current_generation = group.generation;

                let stale = completion.generation != current_generation;

                if let Some(task) = group
                    .state
                    .tasks
                    .iter_mut()
                    .find(|t| t.name == completion.task_name)
                {
                    if dropped {
                        task.status = ProcessStatus::Pending;
                        task.duration_ms = None;
                        task.exit_code = None;
                    } else {
                        task.status = completion.status;
                        task.duration_ms = completion.duration_ms;
                        task.exit_code = completion.exit_code;
                    }
                    task.last_finished_at = Some(completion.finished_at);
                    task.last_finish_carried = stale;
                }

                // Check if any tasks from this group are still running
                let group_prefix = format!("{}:", completion.group_name);
                let has_running_tasks = self
                    .running_tasks
                    .iter()
                    .any(|id| id.starts_with(&group_prefix));

                // A group settles on its own run. A result from an earlier instance may settle
                // it only when it is the last run the group was waiting on: the group is still
                // running, and no rerun of that task is queued behind it. A group that is
                // waiting, or held short of its first run, never settles on a result it did not
                // earn, since that would start it past the gate its dependencies hold.
                //
                // The reruns a restart owes settle the group, so no run does before them. That
                // holds for a run of any other task too, or services would start after a task that
                // the restart cut short.
                let settles = group.state.status != GroupStatus::Waiting
                    && group.restart.reruns.is_empty()
                    && (!stale
                        || (group.state.status == GroupStatus::Running
                            && group.pending_ready.is_none()
                            && !self.pending_tasks.contains_key(&completion.task_id)));

                if let Some(new_status) =
                    calculate_group_status_from_tasks(&group.state.tasks, has_running_tasks)
                {
                    if !settles {
                        tracing::debug!(
                            group = %completion.group_name,
                            "this result does not settle the group"
                        );
                    } else {
                        let should_cascade = !self
                            .suppress_task_completion_cascade
                            .remove(&completion.group_name);
                        let any_failed = new_status == GroupStatus::Failed;

                        if any_failed {
                            self.notifier.send(crate::notify::NotifyEvent::group_failed(
                                &completion.group_name,
                            ));
                            self.fail_group_run(&completion.group_name, &completion.task_id);

                            // Queue the failure cascade for this group
                            failed_groups.push(completion.group_name.clone());
                        } else {
                            // Queue service action: start if not yet started, signal if already
                            // running. A group without services still queues, so it reaches
                            // `Ready` and releases its dependents.
                            let should_start = group.services.is_empty() || !group.services_started;
                            let mut action = OwedAction::new(
                                &completion.group_name,
                                group.generation,
                                should_start,
                                should_cascade,
                                group.restart.run_trigger.unwrap_or(TriggerKind::FileChange),
                            );
                            if !group.restart.change_joined {
                                action.for_owed.clone_from(&group.restart.running_owed);
                            }
                            self.owed_service_actions.push_back(action);

                            if !should_cascade {
                                tracing::debug!(
                                    group = %completion.group_name,
                                    "suppressing dependent cascade for task completion"
                                );
                            }
                        }
                    }
                }
            }

            // Check if this task is pending re-run
            let pending = self.pending_tasks.remove(&completion.task_id);
            let owed = self.take_due_rerun(&completion.group_name, &completion.task_name);

            if pending.is_some() || owed.is_some() {
                tracing::info!(task_id = %completion.task_id, "re-running pending task");

                let asked_by_change = pending.is_some();
                let files = match (owed.clone(), pending) {
                    (Some(mut owed), Some(pending)) => {
                        owed.join_changed(&pending);
                        owed
                    }
                    (owed, pending) => owed.or(pending).unwrap_or_default(),
                };

                // A restart's own rerun starts in a waiting group too, when the restart ran the
                // group past its gate.
                let may_fold =
                    owed.is_none() || self.standing_of(&completion.group_name) != Standing::Waiting;

                if may_fold && self.fold_queued_rerun(&completion.group_name, &files) {
                    if let Some(files) = owed {
                        self.keep_owed_rerun(&completion.group_name, &completion.task_name, files);
                    }
                    self.end_runs(&completion.group_name);
                    self.update_state();
                    continue;
                }

                // Whatever asked for the run that ended, a change asks for this one.
                if asked_by_change {
                    if let Some(group) = self.groups.get_mut(&completion.group_name) {
                        group.restart.change_joined = true;
                        group.restart.run_trigger = Some(TriggerKind::FileChange);
                    }
                }

                let group_name = completion.group_name.as_str();
                let task_name = completion.task_name.as_str();

                // Get executor and command for re-run. The task is found by name in the group as
                // it is now, and the spawn finds its state the same way.
                if let Some(group) = self.groups.get(group_name) {
                    if let Some((task_idx, task)) = group
                        .config
                        .tasks
                        .iter()
                        .enumerate()
                        .find(|(_, t)| t.name() == task_name)
                    {
                        let written = task.command.clone();
                        let silence = task.silence;
                        match self.command_for(group_name, &written, &files) {
                            Ok(command) => {
                                let task_executor = group.task_executor(task_idx);
                                self.spawn_task(
                                    group_name,
                                    task_name,
                                    command,
                                    task_executor,
                                    silence,
                                    &files,
                                );
                            }
                            Err(e) => {
                                self.fail_task_start(
                                    group_name,
                                    task_name,
                                    &written,
                                    &e.to_string(),
                                    &files,
                                );
                            }
                        }
                    }
                }
            }

            self.end_runs(&completion.group_name);
            self.update_state();
        }

        // Skip everything waiting behind a group whose task failed
        for group_name in failed_groups {
            self.cascade_failure(&group_name, Failure::TaskRun, stopping);
        }

        self.run_owed_actions(stopping).await;
        self.release_restarts_and_run(stopping).await;

        self.update_state();
    }

    /// Carry out the service actions that runs have queued, in order.
    ///
    /// Each action leaves the queue once it is done. A drain cut short at an await finds the
    /// unfinished one still there on the next call. It resumes after the part already done, and
    /// drops an action whose group a reload has rebuilt since. An action stays queued while its
    /// group waits for a dependency that restarts.
    async fn run_owed_actions(&mut self, stopping: Stopping<'_>) {
        loop {
            let before = self.owed_service_actions.len();
            self.owed_service_actions
                .retain(|owed| !stopping.contains(&owed.group));

            if self.owed_service_actions.len() != before {
                tracing::debug!("dropped owed service actions for groups being stopped");
            }

            let Some(at) = self.owed_service_actions.iter().position(|owed| {
                !self.held_by(&owed.group, stopping)
                    && (owed.planned || !self.action_must_wait(&owed.group))
            }) else {
                break;
            };
            let owed = self.owed_service_actions[at].clone();

            let current = self
                .groups
                .get(&owed.group)
                .is_some_and(|group| group.generation == owed.generation);

            if !current {
                tracing::debug!(
                    group = %owed.group,
                    "dropping an owed service action the group no longer holds"
                );
                self.owed_service_actions.remove(at);
                continue;
            }

            if !owed.planned && self.held_result_stands(&owed.group) {
                let failed = self.groups.get(&owed.group).is_some_and(|group| {
                    group
                        .state
                        .services
                        .iter()
                        .any(|s| s.status == ProcessStatus::Failed)
                });

                // The action steps out of the queue meanwhile, so it does not count the group as
                // still restarting.
                let Some(action) = self.owed_service_actions.remove(at) else {
                    break;
                };
                self.settle_group_readiness(&owed.group, !failed, stopping)
                    .await;
                let back = at.min(self.owed_service_actions.len());
                self.owed_service_actions.insert(back, action);

                continue;
            }

            if !owed.planned {
                let has_services = self
                    .groups
                    .get(&owed.group)
                    .is_some_and(|g| !g.services.is_empty());
                let (plan, signals) =
                    if has_services && !self.restart_lost_its_dependency(&owed.group) {
                        let planned = self.plan_service_starts(
                            &owed.group,
                            owed.start,
                            owed.cascade,
                            owed.for_owed.as_deref(),
                            owed.trigger,
                            &mut StartChain::default(),
                        );

                        // Nothing restarts behind a group whose own restart is held. Its release
                        // marks them.
                        if owed.cascade && !planned.all_held {
                            self.mark_dependents_owed(&owed.group, stopping);
                        }

                        (planned.plan, planned.signals)
                    } else {
                        (0, Vec::new())
                    };

                // Planning settles the owed restart before its signals are out, and the next pass
                // over the groups settles readiness before it comes back to this queue. The action
                // stays queued until the signals are out, which holds the result of the old boot.
                if let Some(entry) = self.owed_service_actions.get_mut(at) {
                    entry.planned = true;
                    entry.plan = plan;
                    entry.signals = signals;
                }
            }

            while let Some((idx, trigger)) = self
                .owed_service_actions
                .get(at)
                .and_then(|entry| entry.signals.first().copied())
            {
                let plan = self.owed_service_actions.get(at).map_or(0, |e| e.plan);
                self.signal_if_unsignalled(&owed.group, idx, plan, trigger);

                if let Some(entry) = self.owed_service_actions.get_mut(at) {
                    entry.signals.remove(0);
                }
            }

            // The group is ready now, so its waiting dependents start. The action leaves first, so
            // it does not count the group as still restarting.
            tracing::debug!(
                group = %owed.group,
                should_cascade = owed.cascade,
                "settling a group after its run"
            );
            self.drop_owed_actions(&owed.group);
            if let Some(group) = self.groups.get_mut(&owed.group) {
                group.restart.at_once = false;
            }
            self.settle_or_hold(&owed.group, owed.cascade, stopping)
                .await;
        }
    }

    /// The process groups of the tasks that are running, for a caller that must stop them.
    pub fn task_groups(&self) -> GroupRegistry {
        self.task_groups.clone()
    }

    /// Wait for all running tasks to complete.
    ///
    /// A task's lines wake the waiter, which drains them to the log store as they arrive. That
    /// is how output reaches the console while the task runs. A full channel is drained by its
    /// sender, so the wait cannot stall on one. Lines from senders that do not wake the waiter,
    /// such as a service hook, drain on the 50 ms tick, or sooner when their own sender finds the
    /// channel full.
    ///
    /// Dropping the future loses no queued line, since the channel keeps them, and the wake is a
    /// stored permit. A completion already taken from the queue is lost with it when the drop
    /// lands inside the processing of that completion.
    pub async fn wait_for_tasks(&mut self) -> bool {
        while !self.running_tasks.is_empty() {
            self.drain_task_logs();
            self.process_task_completions().await;
            if self.running_tasks.is_empty() {
                break;
            }

            tokio::select! {
                _ = self.task_wake.notified() => {}
                _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
            }
        }

        self.process_task_completions().await;
        self.drain_task_logs();
        self.notify_when_settled();

        !self
            .groups
            .values()
            .flat_map(|group| group.state.tasks.iter())
            .any(|task| task.status == ProcessStatus::Failed)
    }

    /// Move the lines tasks have sent into the log store, which echoes them to the console.
    fn drain_task_logs(&mut self) {
        if let Err(error) = self.process_incoming_logs() {
            tracing::warn!(error = %error, "failed to drain task output");
        }
    }

    /// Poll for file changes and process them.
    pub async fn poll(&mut self) -> Result<bool, DaemonError> {
        // Process any completed tasks first
        self.process_task_completions().await;

        let batch = self.watcher.poll();

        let appeared = self.watcher.take_appeared();
        if !appeared.is_empty() {
            let misspelled = self.sources.misspelled(Some(&appeared));
            warn_misspelled(misspelled, &mut self.warned_spellings);
        }

        // This stays free of awaits, so that a tick the host cuts short loses no change.
        let changes = self.watcher.take_changes();
        self.follow_tree(changes, Instant::now());

        if let Some(events) = batch {
            self.route_changes(events).await?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Check service processes and handle restarts.
    ///
    /// This function is non-blocking. A service that exits gets a pending start, which a later
    /// tick spawns once its backoff has passed, so the main loop stays responsive to API commands.
    pub async fn check_services(&mut self) -> Result<(), DaemonError> {
        self.check_services_at(Instant::now()).await
    }

    /// One pass of [`Engine::check_services`] as of `now`.
    async fn check_services_at(&mut self, now: Instant) -> Result<(), DaemonError> {
        self.check_groups(now, Stopping::NONE).await;
        self.notify_when_settled();

        Ok(())
    }

    /// One pass of [`Engine::check_services`] over every group outside `stopping`.
    ///
    /// A group in `stopping` has its exits unrecorded, its starts unspawned, and its readiness
    /// unsettled. The apply that is stopping it owns the group until the commit.
    async fn check_groups(&mut self, now: Instant, stopping: Stopping<'_>) {
        // A start planned before this pass can spawn within it, and one the pass plans is still
        // there at its end, so both ends look.
        self.note_work();

        // A dead group's ID can be handed to an unrelated process, so the ledger lets go of it
        // within a second of its death.
        if self.ledger_pruned_at.elapsed() >= LEDGER_PRUNE_CADENCE {
            zaz_process::reap_abandoned();
            self.ledger.prune();
            self.ledger_pruned_at = Instant::now();
        }

        self.poll_services(now, stopping).await;
        self.advance_starts_outside(now, stopping);
        self.release_held_restarts(now, stopping);
        self.settle_groups(stopping).await;
        self.release_restarts_and_run(stopping).await;
        self.note_work();

        self.update_state();
    }

    /// Record the exit of every service that has one, enforce the stop deadlines, and tick the
    /// readiness windows.
    ///
    /// A service that fails to check is logged, and the poll goes on to the next one.
    async fn poll_services(&mut self, now: Instant, stopping: Stopping<'_>) {
        let config_dir = self
            .config_path
            .parent()
            .unwrap_or(Path::new("."))
            .to_path_buf();
        let var_context = Context::new()
            .with_variables(self.config.variables.clone())
            .with_root(config_dir);
        let expander = zaz_vars::Expander::new(&var_context);

        // Lifecycle hooks log through a pre-cloned sender: `push_log` takes `&mut self` and
        // is unusable while the borrow on `self.groups` below is live.
        let log_tx = self.log_store.sender();
        let clock = self.clock.clone();

        for (group_name, group) in self.groups.iter_mut() {
            if stopping.contains(group_name) {
                continue;
            }

            for idx in 0..group.services.len() {
                let service = &mut group.services[idx];

                // Ahead of everything else, so a pending start does not put the hook's
                // deadline out of reach.
                if let Some(escalation) = service.enforce_hook_deadline(now) {
                    handle_escalation(service, group_name, escalation, &expander, &log_tx).await;
                }

                // A service waiting for its start has no process to check.
                let has_process = group.pending_starts[idx]
                    .as_ref()
                    .is_none_or(|start| start.phase == StartPhase::Exiting);

                if !has_process {
                    continue;
                }

                if service.has_run_long(now) {
                    group.crash_told[idx] = false;
                }

                match service.check() {
                    Some(exit_info) => {
                        let name = service.name().to_string();
                        if let Some(event) =
                            notices::crash_event(group, group_name, idx, &exit_info)
                        {
                            self.notifier.send(event);
                        }

                        // The record and the pending start are written in the step that sees
                        // the exit, so a poll cancelled later cannot lose them.
                        let log_msg = starts::record_exit(
                            group,
                            idx,
                            &exit_info,
                            now,
                            Recording {
                                clock: &clock,
                                recorder: &self.recorder,
                            },
                            &mut self.next_start_id,
                        );

                        let _ = log_tx
                            .send(LogLine::daemon(&name, log_msg).with_group(group_name.clone()))
                            .await;
                    }
                    None => {
                        if let Some(escalation) = service.enforce_stop_deadline(now) {
                            handle_escalation(service, group_name, escalation, &expander, &log_tx)
                                .await;
                        }

                        if let Some(status) =
                            tick_readiness(service, group_name, now, &expander, &log_tx).await
                        {
                            group.state.services[idx].status = status;

                            // Nothing else settles a crash respawn of a `Ready` group. The debt is
                            // recorded only now, since an open window would count the group as
                            // restarting and hold the groups behind it.
                            //
                            // A waiting group keeps waiting, since its own start is still to come.
                            if status == ProcessStatus::Failed
                                && group.standing() != Standing::Waiting
                            {
                                group
                                    .pending_ready
                                    .get_or_insert(PendingReady { cascade: false });
                            }
                        }
                    }
                }
            }
        }
    }

    /// Settle each group whose readiness checks and pending starts are all done.
    ///
    /// A group with several services settles only once the last of them has an answer.
    async fn settle_groups(&mut self, stopping: Stopping<'_>) {
        let settled: Vec<(String, bool)> = self
            .groups
            .iter()
            .filter(|(name, _)| !self.held_by(name, stopping))
            .filter(|(_, group)| group.pending_ready.is_some() && !group_holds(group))
            .map(|(name, group)| {
                let failed = group
                    .state
                    .services
                    .iter()
                    .any(|s| s.status == ProcessStatus::Failed);

                (name.clone(), !failed)
            })
            .filter(|(name, all_ready)| !self.settling_must_wait(name, !all_ready))
            .collect();

        for (group_name, all_ready) in settled {
            self.settle_group_readiness(&group_name, all_ready, stopping)
                .await;
        }
    }

    /// Finish the `Ready` transition a group's readiness checks were holding back.
    ///
    /// A group whose every check passed reaches `Ready` and releases its waiting dependents.
    ///
    /// A group where one check timed out failed to come up. It is reported failed and everything
    /// waiting behind it is skipped, the same treatment a group whose task failed gets.
    ///
    /// A service that crashes before its group's first `Ready` has a pending restart, which holds
    /// the group short of `Ready` until the respawn passes its checks. A group that already
    /// reached `Ready` keeps it while a crashed service waits and checks again, until a respawn
    /// fails its check.
    async fn settle_group_readiness(
        &mut self,
        group_name: &str,
        all_ready: bool,
        stopping: Stopping<'_>,
    ) {
        let Some(pending) = self
            .groups
            .get_mut(group_name)
            .and_then(|group| group.pending_ready.take())
        else {
            return;
        };

        if !all_ready {
            tracing::warn!(group = %group_name, "group failed to become ready");

            self.notifier
                .send(crate::notify::NotifyEvent::group_failed(group_name));
            self.cascade_failure(group_name, Failure::Boot, stopping);

            return;
        }

        tracing::info!(group = %group_name, "every readiness check of the group passed");

        self.finish_ready(group_name, pending.cascade, stopping)
            .await;
    }

    /// Shutdown all processes gracefully.
    ///
    /// Stops every service, through its `stop_command` where one is configured and by
    /// SIGTERM otherwise, waits up to each service's own `stop_timeout` for it to exit, then
    /// force kills whatever is still running.
    ///
    /// A task still running is sent SIGTERM alongside the services, and SIGKILL once
    /// [`TERMINATE_GRACE`] has passed. A task handed to the runtime but not spawned yet never
    /// starts, and the wait covers it until it has given up.
    pub async fn shutdown(&mut self) -> Result<(), DaemonError> {
        tracing::info!("shutting down");
        self.state.status = DaemonStatus::Stopping;

        // Latched even with nothing running, so a task still on its way to spawn sees it.
        let running_tasks = self.task_groups.pgids();
        if !running_tasks.is_empty() {
            tracing::info!(groups = ?running_tasks, "stopping running tasks");
        }
        let _ = self.stop_cause.set(Stopper::Shutdown);
        let cause = self.stop_cause.get().copied().unwrap_or(Stopper::Shutdown);
        self.cut_all_group_runs(cause);
        self.task_groups.terminate();
        let task_deadline = tokio::time::Instant::now() + TERMINATE_GRACE;

        let config_dir = self
            .config_path
            .parent()
            .unwrap_or(Path::new("."))
            .to_path_buf();
        let var_context = Context::new()
            .with_variables(self.config.variables.clone())
            .with_root(config_dir);
        let expander = zaz_vars::Expander::new(&var_context);

        // Lifecycle hooks log through a pre-cloned sender: `push_log` takes `&mut self` and
        // is unusable while the borrow on `self.groups` below is live.
        let log_tx = self.log_store.sender();

        // A start still pending when the daemon goes down never spawns, and its cleanup hook is
        // killed rather than left to outlive the daemon.
        self.cancel_all_starts();

        let stop_began = Instant::now();
        let mut stopping: HashSet<(String, String)> = HashSet::new();

        // A stop that fails is logged, never returned. Returning would leave every later
        // service running with no daemon to stop it.
        for (group_name, group) in self.groups.iter_mut() {
            for idx in 0..group.services.len() {
                if group.services[idx].is_running() {
                    stopping.insert((group_name.clone(), group.services[idx].name().to_string()));
                }

                lifetimes::claim_stop(group, idx, cause);

                let service = &mut group.services[idx];
                let stopped = stop_service(
                    service,
                    group_name,
                    StopFallback::Terminate,
                    &expander,
                    &log_tx,
                );

                if let Err(e) = stopped {
                    tracing::warn!(
                        service = %service.name(),
                        group = %group_name,
                        error = %e,
                        "could not signal the service to stop; its stop timeout still applies"
                    );
                }
            }
        }

        let cx = StopContext {
            stop_began,
            expander: &expander,
            log_tx: &log_tx,
            to: Recording {
                clock: &self.clock,
                recorder: &self.recorder,
            },
        };
        wait_for_stops(&mut self.groups, None, stopping, &cx).await;

        self.wait_for_task_groups(task_deadline).await;

        // The drivers log the footers of the hooks that were killed. Waiting for them keeps those
        // lines in the flush below.
        self.wait_for_cleanups(None, KILL_GRACE).await;
        self.wait_for_hook_output().await;
        self.close_run_record().await;

        // Drain any residual log lines from the ingestion channel and run the
        // shutdown-time flush hook. The memory backend's `flush_now` is a
        // no-op; persistent backends commit and checkpoint here.
        self.log_store.drain_and_flush_now()?;

        Ok(())
    }

    /// How long [`Engine::shutdown`] may take.
    ///
    /// Services and tasks stop side by side. The services take up to the longest stop among
    /// them: a `stop_timeout`, then a `kill_timeout` where a `kill_command` does the force
    /// kill. The tasks take up to [`TERMINATE_GRACE`]. A killed task gets [`KILL_GRACE`] to
    /// go, and the final sweep waits as long again for anything still on its way out.
    pub fn stop_budget(&self) -> Duration {
        shutdown_budget(self.longest_service_stop())
    }

    /// How long [`Engine::shutdown`] may take while `incoming` is being applied.
    ///
    /// An apply holds the running groups until their stops finish, and the incoming ones after.
    /// A shutdown can cut it short on either side, so the budget covers the slower of the two.
    pub(crate) fn stop_budget_through(&self, incoming: &Config) -> Duration {
        let incoming = incoming
            .groups
            .iter()
            .flat_map(|group| group.services.iter())
            .map(Service::stop_budget_of)
            .max()
            .unwrap_or(Duration::ZERO);

        shutdown_budget(self.longest_service_stop().max(incoming))
    }

    fn longest_service_stop(&self) -> Duration {
        self.groups
            .values()
            .flat_map(|group| group.services.iter())
            .map(Service::stop_budget)
            .max()
            .unwrap_or(Duration::ZERO)
    }

    /// Name every process group this run spawned that is still alive, then close the crash record.
    ///
    /// A group killed a moment ago can still be on its way out, so the stragglers get
    /// [`KILL_GRACE`] before they are reported. Each service is reaped and recorded meanwhile. On
    /// Linux a group whose leader is an unreaped zombie still counts as alive. A service that has
    /// not exited by then is recorded as one whose end was not observed.
    async fn close_run_record(&mut self) {
        const POLL_INTERVAL: Duration = Duration::from_millis(20);

        let settle_by = tokio::time::Instant::now() + KILL_GRACE;
        let to = Recording {
            clock: &self.clock,
            recorder: &self.recorder,
        };

        let left = loop {
            let mut running = false;
            for group in self.groups.values_mut() {
                for idx in 0..group.services.len() {
                    running |= lifetimes::reap_service(group, idx, to);
                }
            }
            zaz_process::reap_abandoned();

            let live = self.ledger.live_groups();
            if (live.is_empty() && !running) || tokio::time::Instant::now() >= settle_by {
                break live;
            }

            tokio::time::sleep(POLL_INTERVAL).await;
        };

        for group in self.groups.values_mut() {
            for idx in 0..group.services.len() {
                lifetimes::give_up_on(group, idx, to);
            }
        }

        if left.is_empty() {
            tracing::info!("every process group this daemon spawned is gone");
        }

        for group in &left {
            tracing::warn!(
                pgid = group.pgid,
                owner = %group.owner,
                command = %group.command,
                "a process group outlived the shutdown and is left running"
            );
        }

        self.ledger.close();
    }

    /// Wait until every stop and kill hook driver has forwarded its hook's output and logged its
    /// footer, so the flush that ends a shutdown keeps them.
    ///
    /// A hook's process is done before its driver is, so a noisy hook can leave lines still on
    /// their way. The wait lasts while the drivers make progress. It stops when none has
    /// forwarded a line for [`KILL_GRACE`], as when a process the hook left behind holds its
    /// output open, or at [`HOOK_OUTPUT_CAP`]. Either way each hook still forwarding is named.
    async fn wait_for_hook_output(&mut self) {
        const POLL_INTERVAL: Duration = Duration::from_millis(20);

        #[cfg(test)]
        hook_driver_gate::mark_output_wait();

        let started = Instant::now();
        let mut last_progress = Instant::now();
        let mut last_count = None;

        while let Some(count) = self.pending_hook_output() {
            if last_count != Some(count) {
                last_count = Some(count);
                last_progress = Instant::now();
            }

            if last_progress.elapsed() >= KILL_GRACE || started.elapsed() >= HOOK_OUTPUT_CAP {
                self.warn_hook_output_left();
                return;
            }

            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// The lines forwarded so far by every hook driver still running, or `None` when none is.
    fn pending_hook_output(&mut self) -> Option<u64> {
        let mut pending = None;

        for group in self.groups.values_mut() {
            for service in &mut group.services {
                if let Some(count) = service.pending_hook_output() {
                    pending = Some(pending.unwrap_or(0) + count);
                }
            }
        }

        pending
    }

    /// Report each service whose hook output may be cut short by the flush that follows.
    fn warn_hook_output_left(&mut self) {
        for (group_name, group) in self.groups.iter_mut() {
            for service in &mut group.services {
                if service.pending_hook_output().is_some() {
                    tracing::warn!(
                        service = %service.name(),
                        group = %group_name,
                        "a stop hook's output was still arriving at shutdown; its end may be missing"
                    );
                }
            }
        }
    }

    /// Wait for the signalled task groups to exit, and kill whatever is left at `deadline`.
    ///
    /// The wait watches the group registry, not the completion channel. Processing a completion
    /// here would start the services of a group whose tasks had just finished.
    ///
    /// A group stays in the registry after its leader has exited, for as long as a member still
    /// holds the task's output open. Such a member gets the SIGKILL too.
    ///
    /// The log channel is drained while waiting. A task with more output than the channel holds
    /// could not finish otherwise, and would leave no run record.
    async fn wait_for_task_groups(&mut self, deadline: tokio::time::Instant) {
        const POLL_INTERVAL: Duration = Duration::from_millis(20);

        while !self.task_groups.is_empty() && tokio::time::Instant::now() < deadline {
            self.drain_task_output();
            tokio::time::sleep(POLL_INTERVAL).await;
        }

        // A command that is still spawning holds a place with no group yet. The kill has to reach it.
        if self.task_groups.is_empty() {
            tracing::info!("no task is running");
            return;
        }

        let stubborn = self.task_groups.pgids();
        tracing::warn!(groups = ?stubborn, "tasks ignored SIGTERM; sending SIGKILL");
        self.task_groups.kill();

        let killed_by = tokio::time::Instant::now() + KILL_GRACE;
        while !self.task_groups.is_empty() && tokio::time::Instant::now() < killed_by {
            self.drain_task_output();
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    fn drain_task_output(&mut self) {
        if let Err(e) = self.process_incoming_logs() {
            tracing::warn!(error = %e, "failed to drain task output during a stop");
        }
    }

    /// Restart a specific group.
    ///
    /// Spawns the group execution asynchronously. Returns immediately.
    pub async fn restart_group(&mut self, group_name: &str) -> Result<(), DaemonError> {
        if !self.groups.contains_key(group_name) {
            return Err(DaemonError::GroupNotFound(group_name.to_string()));
        }
        tracing::info!(group = group_name, "restarting group");
        let scope = RestartScope::Group(group_name.to_string());
        self.stop_runs_for_restart(&scope);
        let trigger_ctx = self.manual_restart_context(scope);
        let mut chain = StartChain::default();
        self.execute_groups(&[group_name.to_string()], &trigger_ctx, &mut chain)
            .await;
        Ok(())
    }

    /// Restart all groups.
    ///
    /// Spawns all group executions asynchronously while respecting dependency
    /// ordering. Returns immediately after queuing the work.
    pub async fn restart_all(&mut self) -> Result<(), DaemonError> {
        tracing::info!("restarting all groups");

        // Ahead of the reset and the parking, so no run goes on against a dependency being rebuilt.
        self.stop_runs_for_restart(&RestartScope::All);
        self.cut_all_group_runs(Stopper::Restart);
        self.reset_for_rerun();
        let trigger_ctx = self.manual_restart_context(RestartScope::All);

        // A group parked behind a dependency is not in the run below, and was named all the same.
        for group_name in self.groups.keys().cloned().collect::<Vec<_>>() {
            self.skip_hold(&group_name);
        }

        let ready_groups = self.park_groups_with_unready_dependencies(TriggerKind::ManualRestart);

        let mut chain = StartChain::default();
        self.execute_groups(&ready_groups, &trigger_ctx, &mut chain)
            .await;
        self.update_state();
        Ok(())
    }

    /// The API answer to a reload.
    pub(crate) fn reload_response(result: ReloadResult) -> ApiResponse {
        match result {
            ReloadResult::Success {
                added,
                removed,
                modified,
            } => ApiResponse::ok_with_message(format!(
                "config reloaded: {} added, {} removed, {} modified",
                added.len(),
                removed.len(),
                modified.len()
            )),
            ReloadResult::Failed(e) => ApiResponse::error(format!("reload failed: {}", e)),
        }
    }

    /// The reload result for a config that failed to load or evaluate. The running config stays
    /// in place.
    ///
    /// The message is the error's own, so a validation failure and an `env_file` failure both list
    /// one error per line with its code.
    pub(crate) fn prepare_failure(error: &DaemonError) -> ReloadResult {
        tracing::error!(error = %error, "failed to load config");

        ReloadResult::Failed(error.to_string())
    }

    /// Reload from disk and apply, blocking on the sources. The daemon loads on a separate thread
    /// instead, so only tests that have no event loop to protect call this.
    #[cfg(test)]
    async fn reload_config(&mut self) -> ReloadResult {
        match evaluate::prepare(
            &self.config_path,
            evaluate::ENV_FILE_READ_DEADLINE,
            &CancelHandle::new(),
        ) {
            Ok(prepared) => self.apply_prepared(prepared).await,
            Err(e) => Self::prepare_failure(&e),
        }
    }

    /// Apply a freshly loaded and evaluated config.
    ///
    /// This:
    /// 1. Works out everything that can fail, while the running config is untouched
    /// 2. Stops services in removed/modified groups
    /// 3. Updates group configurations
    /// 4. Starts services in new/modified groups
    /// 5. Records the reload result in the log and the status
    pub(crate) async fn apply_prepared(&mut self, prepared: Prepared) -> ReloadResult {
        self.apply_with(prepared, ApplyTrigger::Reload).await
    }

    async fn apply_with(&mut self, prepared: Prepared, trigger: ApplyTrigger) -> ReloadResult {
        let Prepared {
            config: new_config,
            evaluated: new_evaluated,
        } = prepared;

        // 1. Compute changes, and build everything the new config needs. A failure here leaves
        // the running config in place, with no service stopped.
        let diff = self.get_config_diff(&new_config, &new_evaluated);

        let execution_order = match topological_sort(&new_config.groups) {
            Ok(order) => order,
            Err(e) => {
                tracing::error!(error = %e, "failed to compute execution order");
                return ReloadResult::Failed(format!("dependency error: {}", e));
            }
        };

        let staged = match self.stage_groups(&new_config, &new_evaluated) {
            Ok(staged) => staged,
            Err(e) => {
                tracing::error!(error = %e, "failed to build groups");
                return ReloadResult::Failed(format!("rebuild error: {}", e));
            }
        };

        // Stop hooks expand against the config being replaced, since they belong to the
        // services that config started.
        let config_dir = self
            .config_path
            .parent()
            .unwrap_or(Path::new("."))
            .to_path_buf();
        let var_context = Context::new()
            .with_variables(self.config.variables.clone())
            .with_root(config_dir.clone());
        let expander = zaz_vars::Expander::new(&var_context);
        let log_tx = self.log_store.sender();

        // 2. Stop services in removed groups, then in modified groups (they'll be restarted),
        // and see every one of those stops through before the groups are dropped.
        let stopping: Vec<String> = diff
            .removed
            .iter()
            .chain(diff.modified.iter())
            .cloned()
            .collect();

        let stop_began = Instant::now();
        let mut stopping_services: HashSet<(String, String)> = HashSet::new();

        self.begin_stopping(&stopping);

        for group_name in &stopping {
            if let Some(group) = self.groups.get_mut(group_name) {
                for idx in 0..group.services.len() {
                    if group.services[idx].is_running() {
                        stopping_services
                            .insert((group_name.clone(), group.services[idx].name().to_string()));
                    }

                    lifetimes::claim_stop(group, idx, Stopper::Reload);

                    let service = &mut group.services[idx];
                    if let Err(e) = stop_service(
                        service,
                        group_name,
                        StopFallback::Terminate,
                        &expander,
                        &log_tx,
                    ) {
                        tracing::warn!(
                            service = %service.name(),
                            group = %group_name,
                            error = %e,
                            "failed to stop service during reload"
                        );
                    }
                }
            }
        }

        // A dropped service leaves its child running, and nothing polls it again. So a
        // service that ignores its stop has to be force killed here, while its deadlines and
        // its `kill_command` still have an owner. Waiting also keeps a rebuilt group's new
        // services from starting beside the old ones, where a `kill_command` that names its
        // target could hit the replacement.
        //
        // The running config is still in place, so a shutdown that cuts this short finds the
        // same services and stops them itself.
        //
        // Each pass records the exits it sees and publishes, so status shows the stops as they
        // finish. It then polls every group outside the stopping set, so an exit there is
        // recorded, a due restart spawns, and a group that becomes ready releases its dependents
        // before the reload returns.
        self.update_state();

        let clock = self.clock.clone();
        let recorder = self.recorder.clone();
        let cx = StopContext {
            stop_began,
            expander: &expander,
            log_tx: &log_tx,
            to: Recording {
                clock: &clock,
                recorder: &recorder,
            },
        };

        while stop_pass(
            &mut self.groups,
            Some(&stopping),
            &mut stopping_services,
            &cx,
        )
        .await
        {
            self.record_stopped(&stopping);
            self.update_state();
            self.poll_during_stops(Stopping::new(&stopping), Instant::now())
                .await;

            tokio::time::sleep(STOP_POLL_INTERVAL).await;
        }

        self.record_stopped(&stopping);
        self.update_state();

        self.reap_stopped(&stopping).await;

        // 3. Apply the new configuration. Nothing past this point can fail.
        let new_sources = SourceIndex::build(&new_config, &config_dir);
        if CountingRules::of(&self.config, self.sources.paths())
            != CountingRules::of(&new_config, new_sources.paths())
        {
            self.count_rules_changed();
        }
        self.config = new_config;
        self.evaluated = new_evaluated;
        self.execution_order = execution_order;
        self.dependency_resolver = DependencyResolver::from_groups(
            self.config
                .groups
                .iter()
                .map(|g| (g.name.as_str(), g.depends_on.as_slice())),
        );
        self.commit_groups(staged, &diff);

        let (skip, message) = match &trigger {
            ApplyTrigger::Reload => {
                self.resync_sources();
                self.count_reloaded();
                self.state.env_refresh_error = None;

                // A group with a held batch is rebuilt once, by that batch, under the file-change
                // context. Running it here as well would restart its services twice.
                (
                    self.held_groups(),
                    format!(
                        "configuration reloaded: {} added, {} removed, {} modified",
                        diff.added.len(),
                        diff.removed.len(),
                        diff.modified.len()
                    ),
                )
            }
            ApplyTrigger::EnvChange { skip } => {
                self.state.env_refresh_error = None;

                (
                    skip.clone(),
                    format!(
                        "environment refreshed from its sources: {} groups changed",
                        diff.modified.len()
                    ),
                )
            }
        };

        // A rebuilt group that a held batch will run has no run of its own to wait for. The
        // release finds it by this mark.
        for group_name in diff.added.iter().chain(diff.modified.iter()) {
            if skip.contains(group_name) {
                if let Some(group) = self.groups.get_mut(group_name) {
                    group.left_to_batch = true;
                }
            }
        }

        // 4. Run new/modified groups, each once its dependencies allow.
        let reload_targets: Vec<String> = self
            .execution_order
            .iter()
            .filter(|group_name| {
                diff.added.contains(group_name) || diff.modified.contains(group_name)
            })
            .filter(|group_name| !skip.contains(*group_name))
            .cloned()
            .collect();
        let trigger_ctx = match &trigger {
            ApplyTrigger::Reload => self.reload_context(&diff),
            ApplyTrigger::EnvChange { .. } => self.env_change_context(&diff),
        };
        let mut chain = StartChain::default();
        self.run_gated(&reload_targets, &trigger_ctx, &mut chain)
            .await;

        // 5. Record reload complete
        if let Err(e) = self.push_log(LogLine::daemon("zaz", message)) {
            tracing::error!(error = %e, "failed to record reload-complete log line");
        }
        self.update_state();

        ReloadResult::Success {
            added: diff.added,
            removed: diff.removed,
            modified: diff.modified,
        }
    }

    /// Record the stopped services of `groups` whose exit was seen as no longer running.
    ///
    /// `commit_groups` drops these groups before `check_services` could record the exits. A
    /// service whose state still holds a pid has an exit nobody recorded, so its code and
    /// duration stay empty. It reads `Pending`, since any other status would claim a result.
    fn record_stopped(&mut self, groups: &[String]) {
        let now = self.clock.now();

        for group_name in groups {
            let Some(group) = self.groups.get_mut(group_name) else {
                continue;
            };

            let to = Recording {
                clock: &self.clock,
                recorder: &self.recorder,
            };

            for idx in 0..group.services.len() {
                let running = lifetimes::reap_service(group, idx, to);
                let process = &mut group.state.services[idx];

                if running || process.pid.is_none() {
                    continue;
                }

                process.status = ProcessStatus::Pending;
                process.pid = None;
                process.last_finished_at = Some(now);
                process.exit_code = None;
                process.duration_ms = None;
            }
        }
    }

    /// Stamp the finish of a service that outlived its force kill.
    ///
    /// The service keeps its pid, since the process is still there.
    fn stamp_finish(&mut self, group_name: &str, service_name: &str) {
        let now = self.clock.now();

        let Some(group) = self.groups.get_mut(group_name) else {
            return;
        };

        if let Some(process) = group
            .state
            .services
            .iter_mut()
            .find(|p| p.name == service_name)
        {
            process.last_finished_at = Some(now);
            process.exit_code = None;
            process.duration_ms = None;
        }
    }

    /// Poll the groups an apply is not stopping, as of `now`.
    ///
    /// The drain comes first and the service checks after it, as the daemon's own tick does. It
    /// never reads the file watcher, so a file change waits for the apply to return. A failure on
    /// one service is logged inside the checks, and the poll goes on to the next.
    ///
    /// Everything a poll does to the groups in `stopping` is dropped or deferred, so the apply's
    /// commit finds them as the stops left them.
    async fn poll_during_stops(&mut self, stopping: Stopping<'_>, now: Instant) {
        self.drain_completions(stopping).await;
        self.check_groups(now, stopping).await;
    }

    /// Give the services of `groups` that were just force killed a moment to die.
    ///
    /// SIGKILL is not instant, and the stop's deadlines are already spent by the time it is
    /// sent. A service still running after [`KILL_GRACE`] could not be killed. It is reported
    /// and left, since waiting longer would hold the reload for good. A cleanup hook that is
    /// still running is waited on the same way.
    ///
    /// The groups outside `groups` are polled on every pass that keeps waiting.
    async fn reap_stopped(&mut self, groups: &[String]) {
        const POLL_INTERVAL: Duration = Duration::from_millis(20);

        let settle_by = Instant::now() + KILL_GRACE;

        loop {
            self.record_stopped(groups);
            self.update_state();

            let mut running = Vec::new();

            for group_name in groups {
                if let Some(group) = self.groups.get_mut(group_name) {
                    let to = Recording {
                        clock: &self.clock,
                        recorder: &self.recorder,
                    };

                    for idx in 0..group.services.len() {
                        if lifetimes::reap_service(group, idx, to) {
                            let name = group.services[idx].name().to_string();
                            running.push((group_name.clone(), idx, name));
                        }
                    }
                }
            }

            let cleaning = self.cleanups_running(Some(groups));

            if running.is_empty() && !cleaning {
                return;
            }

            if Instant::now() >= settle_by {
                self.warn_cleanups_left(Some(groups));

                for (group_name, idx, service) in running {
                    tracing::warn!(
                        service = %service,
                        group = %group_name,
                        "service outlived its force kill and is left running"
                    );
                    self.stamp_finish(&group_name, &service);

                    if let Some(group) = self.groups.get_mut(&group_name) {
                        let to = Recording {
                            clock: &self.clock,
                            recorder: &self.recorder,
                        };
                        lifetimes::give_up_on(group, idx, to);
                    }
                }

                self.update_state();

                return;
            }

            self.poll_during_stops(Stopping::new(groups), Instant::now())
                .await;

            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// Compute changes between current config and new config.
    fn get_config_diff(&self, new_config: &Config, new_evaluated: &EvaluatedEnv) -> ConfigDiff {
        compute_config_diff(&self.config, &self.evaluated, new_config, new_evaluated)
    }

    /// Build the pattern set and a fresh managed group for every group of `new_config`.
    ///
    /// This is the part of a rebuild that can fail, and it touches nothing running. A group the
    /// reload leaves unchanged keeps its running instance, so its fresh one goes unused.
    fn stage_groups(
        &self,
        new_config: &Config,
        new_evaluated: &EvaluatedEnv,
    ) -> Result<StagedGroups, DaemonError> {
        let config_dir = self.config_path.parent().unwrap_or(Path::new("."));
        let mut patterns = HashMap::new();
        let mut built = HashMap::new();

        for group in &new_config.groups {
            patterns.insert(
                group.name.clone(),
                PatternSet::new(&group.patterns, &group.ignore, config_dir)
                    .map_err(DaemonError::Watch)?,
            );
            built.insert(
                group.name.clone(),
                build_managed_group(
                    group,
                    new_config.settings.shell.clone(),
                    config_dir,
                    group_env(new_evaluated, &group.name)?,
                    &self.ledger,
                ),
            );
        }

        Ok(StagedGroups { patterns, built })
    }

    /// Swap the staged groups in for the running ones, keeping the runtime state of every
    /// unchanged group. `self.config` must already be the new config.
    fn commit_groups(&mut self, staged: StagedGroups, diff: &ConfigDiff) {
        let StagedGroups {
            patterns,
            mut built,
        } = staged;
        let mut old_groups = std::mem::take(&mut self.groups);
        let mut new_groups = IndexMap::new();

        for group in &self.config.groups {
            let kept = if diff.unchanged.contains(&group.name) {
                old_groups.swap_remove(&group.name)
            } else {
                None
            };

            let managed_group = match kept {
                Some(mut existing) => {
                    existing.config = group.clone();
                    Some(existing)
                }
                None => match built.remove(&group.name) {
                    Some(mut rebuilt) => {
                        self.last_generation += 1;
                        rebuilt.generation = self.last_generation;

                        if let Some(old) = old_groups.get(&group.name) {
                            carry_finished_runs(&old.state, &mut rebuilt.state);
                            rebuilt
                                .restart
                                .carry_change(&old.restart, &rebuilt.config.tasks);
                            adopt_service_silence(old, &mut rebuilt);
                        }

                        Some(rebuilt)
                    }
                    None => None,
                },
            };

            if let Some(managed_group) = managed_group {
                new_groups.insert(group.name.clone(), managed_group);
            }
        }

        self.watcher
            .set_patterns(patterns.values().cloned().collect());
        self.watcher
            .set_debounce(self.config.settings.debounce.as_duration());
        self.group_patterns = patterns;
        self.groups = new_groups;

        self.push_run_limits();
        self.update_state();
    }

    /// Restart a specific process (task or service) within a group.
    pub async fn restart_process(
        &mut self,
        group_name: &str,
        process_name: &str,
    ) -> Result<(), DaemonError> {
        // Check if group exists
        if !self.groups.contains_key(group_name) {
            return Err(DaemonError::GroupNotFound(group_name.to_string()));
        }

        // Build trigger context for process restart
        let trigger_ctx = self.manual_restart_context(RestartScope::Process {
            group: group_name.to_string(),
            process: process_name.to_string(),
        });

        // Check if it's a task
        let group = self.groups.get(group_name).unwrap();
        if let Some((task_idx, task_config)) = group
            .config
            .tasks
            .iter()
            .enumerate()
            .find(|(_, t)| t.name() == process_name)
        {
            let scope = RestartScope::Process {
                group: group_name.to_string(),
                process: process_name.to_string(),
            };
            tracing::info!(
                group = group_name,
                task = process_name,
                trigger_source = ?trigger_ctx.source,
                "restarting task"
            );

            // Expanded ahead of the stop, so a command that will not expand stops nothing.
            let files = self.rerun_files(group_name, process_name);
            let command = self
                .command_for(group_name, &task_config.command, &files)
                .map_err(|e| DaemonError::VarExpansion(e.to_string()))?;

            let executor = group.task_executor(task_idx);
            let silence = task_config.silence;

            self.stop_runs_for_restart(&scope);
            self.cut_group_run(group_name, Stopper::Restart);

            // A rerun queued behind a running task stays on record. One that starts now takes it.
            let task_id = format!("{group_name}:{process_name}");
            if !self.running_tasks.contains(&task_id) {
                self.forget_rerun(group_name, process_name);
            }

            // Spawn task in background (same as restart_group) for proper log streaming
            self.spawn_task(group_name, process_name, command, executor, silence, &files);

            if let Some(group) = self.groups.get_mut(group_name) {
                let trigger = lifetimes::start_trigger(group, &trigger_ctx);
                group.restart.begin_run(&trigger_ctx, trigger);
            }

            self.follow_manual_restart(group_name);

            return Ok(());
        }

        // Check if it's a service
        let group = self.groups.get(group_name).unwrap();
        if let Some((service_idx, _)) = group
            .services
            .iter()
            .enumerate()
            .find(|(_, d)| d.name() == process_name)
        {
            if let Some(reason) = self.services_not_started(group_name, service_idx) {
                return Err(DaemonError::ServicesNotStarted { reason });
            }

            tracing::info!(
                group = group_name,
                service = process_name,
                trigger_source = ?trigger_ctx.source,
                should_cascade = trigger_ctx.should_cascade,
                "restarting service"
            );

            self.push_log(
                LogLine::daemon(process_name, "restarting").with_group(group_name.to_string()),
            )?;

            self.cut_group_run(group_name, Stopper::Restart);

            // The user named this service, so its hold does not apply.
            let trigger_ctx = TriggerContext {
                skips_hold: true,
                ..trigger_ctx
            };
            self.restart_service(
                group_name,
                service_idx,
                trigger_ctx.should_cascade,
                trigger_ctx.skips_hold,
            )
            .await;

            self.update_state();
            return Ok(());
        }

        Err(DaemonError::ProcessNotFound {
            group: group_name.to_string(),
            process: process_name.to_string(),
        })
    }

    /// Handle an API request and return a response.
    pub async fn handle_request(&mut self, request: crate::ApiRequest) -> crate::ApiResponse {
        use crate::{ApiRequest, ApiResponse};

        match request {
            ApiRequest::Status | ApiRequest::ListGroups => {
                self.update_state();
                ApiResponse::Status {
                    state: self.state.clone(),
                }
            }
            request @ (ApiRequest::GetLogs { .. } | ApiRequest::GetLogsByNumber { .. }) => {
                answer_log_request(&self.log_store, request)
            }
            ApiRequest::RestartGroup { name, .. } => match self.restart_group(&name).await {
                Ok(()) => {
                    ApiResponse::ok_with_message(format!("restart initiated for group '{}'", name))
                }
                Err(e) => ApiResponse::error(format!("failed to restart group '{}': {}", name, e)),
            },
            ApiRequest::RestartProcess { group, process, .. } => {
                match self.restart_process(&group, &process).await {
                    Ok(()) => ApiResponse::ok_with_message(format!("restarted '{}'", process)),
                    Err(e) => ApiResponse::error(format!(
                        "failed to restart '{}' in group '{}': {}",
                        process, group, e
                    )),
                }
            }
            ApiRequest::RestartAll => match self.restart_all().await {
                Ok(()) => ApiResponse::ok_with_message("restart initiated for all groups"),
                Err(e) => ApiResponse::error(format!("failed to restart: {}", e)),
            },
            ApiRequest::ReloadConfig => ApiResponse::error(
                "the engine does not reload itself [reload_not_supported]: reloads go through the \
                 daemon host, which loads sources off the event loop",
            ),
            ApiRequest::GetEnv { .. } => ApiResponse::Env {
                report: self.env_report(),
            },
            ApiRequest::GetRecords { .. } => {
                ApiResponse::error("request is handled by the daemon host")
            }
            ApiRequest::Identify => {
                let config_path = self
                    .config_path
                    .canonicalize()
                    .unwrap_or_else(|_| self.config_path.clone());
                ApiResponse::Identity {
                    config_path: config_path.display().to_string(),
                }
            }
            ApiRequest::Shutdown => {
                // Signal handled by caller
                ApiResponse::ok_with_message("shutting down")
            }
        }
    }

    /// The key names the running config loaded, with their sources and the last refresh failure.
    ///
    /// It reads the environment the groups were built from, so it never shows an edit that has not
    /// been loaded.
    fn env_report(&self) -> crate::EnvReport {
        self.evaluated.report(
            &self.config,
            self.state.status,
            self.state.env_refresh_error.clone(),
        )
    }

    // =========================================================================
    // Dependency helper methods
    // =========================================================================

    /// A snapshot of how every group reads to its dependents.
    ///
    /// The snapshot is taken once, so a caller can change group state while it walks the result.
    /// A group that counts as restarting reads as neither ready nor failed.
    fn standing_view(&self) -> impl Fn(&str) -> Standing + 'static {
        let restarting: Restarting = self.restarting();
        let standings: HashMap<String, Standing> = self
            .groups
            .iter()
            .map(|(name, group)| (name.clone(), restarting.standing(name, group.standing())))
            .collect();

        move |name| standings.get(name).copied().unwrap_or(Standing::Unresolved)
    }

    /// How a group reads to its dependents right now.
    fn standing_of(&self, group_name: &str) -> Standing {
        self.groups
            .get(group_name)
            .map_or(Standing::Unresolved, ManagedGroup::standing)
    }

    /// What a group about to start does, given how its dependencies read.
    fn gate(&self, group_name: &str) -> Gate {
        self.dependency_resolver
            .gate(group_name, &self.standing_view())
    }

    /// Mark a group as waiting for its dependencies.
    fn mark_waiting(&mut self, group_name: &str) {
        self.cancel_starts(group_name, true);
        self.drop_owed_actions(group_name);

        if let Some(group) = self.groups.get_mut(group_name) {
            group.restart.park_reruns();
            group.state.status = GroupStatus::Waiting;
            group.clear_failed_boot();
            group.queued_start = None;
            group.waiting_trigger = None;
            group.left_to_batch = false;
        }
    }

    /// Forget the service actions a cut-short drain still owes a group.
    ///
    /// A new run of the group, or parking it, supersedes them. A replay would otherwise signal the
    /// services again, or mark the group `Ready` past its dependency gate.
    pub(super) fn drop_owed_actions(&mut self, group_name: &str) {
        let unsent: Vec<usize> = self
            .owed_service_actions
            .iter()
            .filter(|owed| owed.group == group_name)
            .flat_map(|owed| owed.signals.iter().map(|&(idx, _)| idx))
            .collect();

        // A signal dropped unsent leaves no restart on its way.
        if let Some(group) = self.groups.get_mut(group_name) {
            for idx in unsent {
                if let Some(hold) = group.holds.get_mut(idx) {
                    hold.on_its_way = false;
                }
            }
        }

        self.owed_service_actions
            .retain(|owed| owed.group != group_name);
    }

    /// Keep the trigger that sent a rebuilt group to wait, for its release.
    fn keep_waiting_trigger(&mut self, group_name: &str, trigger_ctx: &TriggerContext) {
        if let Some(group) = self.groups.get_mut(group_name) {
            group.waiting_trigger = Some(trigger_ctx.clone());
        }
    }

    /// Write `Ready`, the one place that does.
    ///
    /// The group counts as ready to its dependents from here until it fails, is skipped, or is
    /// reset for a rerun.
    fn mark_ready(&mut self, group_name: &str) {
        self.end_group_run(group_name, RunEnd::Ready);

        if let Some(group) = self.groups.get_mut(group_name) {
            group.state.status = GroupStatus::Ready;
            group.clear_failed_boot();
            group.reached_ready = true;
            group.pending_ready = None;
            group.queued_start = None;
            group.waiting_trigger = None;
            group.left_to_batch = false;
            group.restart.at_once = false;
        }
    }

    /// Write `Failed` or `Skipped`. The group stops counting as ready, and its next `Ready` is a
    /// first one again.
    fn mark_blocked(&mut self, group_name: &str, status: GroupStatus) {
        if status == GroupStatus::Skipped {
            self.owe_skipped_group(group_name);
        }

        if let Some(group) = self.groups.get_mut(group_name) {
            group.state.status = status;
            if status == GroupStatus::Skipped {
                group.restart.park_reruns();
                group.clear_failed_boot();
                group.restart.skips_hold = false;
            }
            group.reached_ready = false;
            group.pending_ready = None;
            group.queued_start = None;
            group.waiting_trigger = None;
            group.left_to_batch = false;
        }
    }

    /// Forget what every group reached, ahead of a rerun of all of them.
    fn reset_for_rerun(&mut self) {
        for group_name in self.groups.keys().cloned().collect::<Vec<_>>() {
            self.cancel_starts(&group_name, true);
        }

        for group in self.groups.values_mut() {
            group.restart.park_reruns();
            group.state.status = GroupStatus::Pending;
            group.clear_failed_boot();
            group.reached_ready = false;
            group.pending_ready = None;
            group.queued_start = None;
            group.waiting_trigger = None;
            group.left_to_batch = false;
            group.restart.at_once = false;
        }
    }

    /// Mark the groups an apply is about to stop, so their kept dependents read them as not
    /// ready until the commit drops them.
    ///
    /// Their pending starts are cancelled and their cleanup hooks killed here, before the commit.
    /// A hook left running would overlap the one the rebuilt group runs.
    ///
    /// A kept group that was released just before, with only a queued start, goes back to waiting
    /// when it directly depends on a group being stopped. The commit would otherwise start it
    /// before the rebuilt dependency is ready.
    fn begin_stopping(&mut self, group_names: &[String]) {
        for group_name in group_names {
            if let Some(group) = self.groups.get_mut(group_name) {
                group.stopping = true;
            }

            self.cancel_starts(group_name, false);
            self.cut_group_run(group_name, Stopper::Reload);
        }

        self.recall_unstarted_dependents(Stopping::new(group_names));
    }

    /// Send every kept group that was released and has begun nothing back to waiting, when it
    /// directly depends on a group in `stopping`.
    ///
    /// Such a group holds only a queued start. No task of it has run, and no service has spawned.
    /// After the commit its rebuilt dependency is not `Ready` yet, so the group has to wait for it.
    /// A group that began something is held by the poll instead, and proceeds after the commit as
    /// it would have without one. Sending it back would run its tasks a second time.
    ///
    /// The trigger that sent the group to wait is kept, so its release after the commit runs it
    /// as it would have run before.
    fn recall_unstarted_dependents(&mut self, stopping: Stopping<'_>) {
        let recalled: Vec<String> = self
            .groups
            .iter()
            .filter(|(name, _)| !stopping.contains(name))
            .filter(|(name, group)| {
                let on_stopping = self
                    .dependency_resolver
                    .get_dependencies(name)
                    .iter()
                    .any(|dep| stopping.contains(dep));
                let prefix = format!("{name}:");
                let tasks_running = self.running_tasks.iter().any(|id| id.starts_with(&prefix));

                on_stopping && !tasks_running && starts::released_but_unbegun(group)
            })
            .map(|(name, _)| name.clone())
            .collect();

        for group_name in recalled {
            tracing::info!(
                group = %group_name,
                "sending a group back to waiting, since a dependency is being stopped"
            );

            let trigger = self
                .groups
                .get(&group_name)
                .and_then(|group| group.waiting_trigger.clone());

            self.mark_waiting(&group_name);

            if let Some(group) = self.groups.get_mut(&group_name) {
                group.waiting_trigger = trigger;
                group.pending_ready = None;
            }
        }
    }

    /// Mark a group ready and start the groups that were waiting only for it.
    fn reach_ready(&mut self, group_name: &str, stopping: Stopping<'_>) {
        self.mark_ready(group_name);
        self.release_waiting_dependents(group_name, stopping);
    }

    /// Finish a group's `Ready` transition.
    ///
    /// Every first `Ready` starts the waiting dependents whose dependencies are all ready. A group
    /// with services owes its dependents a restart when the services are signalled. A group
    /// without them owes it here, once its run has passed, when `cascade` allows. A group whose
    /// last task run failed stays `Failed` through a restart of its services.
    ///
    /// A group that still owes a task a rerun keeps its status. The run that starts the rerun
    /// settles it.
    async fn finish_ready(&mut self, group_name: &str, cascade: bool, stopping: Stopping<'_>) {
        if self
            .groups
            .get(group_name)
            .is_some_and(restarts::keeps_failed)
        {
            self.cascade_failure(group_name, Failure::TaskRun, stopping);
            return;
        }

        if self
            .groups
            .get(group_name)
            .is_some_and(|group| !group.restart.reruns.is_empty())
        {
            return;
        }

        if cascade && !self.group_has_services(group_name) {
            self.mark_dependents_owed(group_name, stopping);
        }

        self.reach_ready(group_name, stopping);
    }

    // =========================================================================
    // TriggerContext Factory Methods
    // =========================================================================

    /// Create a trigger context for initial startup.
    fn startup_context(&self) -> TriggerContext {
        TriggerContext {
            source: TriggerSource::Startup,
            joins_full_run: false,
            run_on_change_tasks: false, // Don't run on_change_only tasks during startup
            should_cascade: true,
            acts_at_once: false,
            runs_owed_restart: false,
            skips_hold: false,
        }
    }

    /// The variables a command expands with for these changed files.
    fn vars_with_files(&self, files: Vec<PathBuf>) -> Context {
        let config_dir = self.config_path.parent().unwrap_or(Path::new("."));

        Context::new()
            .with_variables(self.config.variables.clone())
            .with_files(files)
            .with_root(config_dir.to_path_buf())
    }

    /// Create a trigger context for file change events.
    fn file_change_context(&self, files: RunFiles) -> TriggerContext {
        TriggerContext {
            joins_full_run: files.covers_every(),
            source: TriggerSource::FileChange {
                files: files.into_changed(),
            },
            run_on_change_tasks: true, // Run all tasks including on_change_only
            should_cascade: true,
            acts_at_once: false,
            runs_owed_restart: false,
            skips_hold: false,
        }
    }

    /// Create a trigger context for manual restart requests.
    fn manual_restart_context(&self, scope: RestartScope) -> TriggerContext {
        let acts_at_once = !matches!(scope, RestartScope::All);
        let skips_hold = !matches!(scope, RestartScope::Process { .. });
        TriggerContext {
            source: TriggerSource::ManualRestart { scope },
            joins_full_run: false,
            run_on_change_tasks: false, // Don't run on_change_only tasks for manual restarts
            should_cascade: true,       // Manual restarts cascade to dependents
            // A restart of every group orders them as a start does, so none of them jumps ahead.
            acts_at_once,
            runs_owed_restart: false,
            skips_hold,
        }
    }

    /// Create a trigger context for config reload execution.
    fn reload_context(&self, diff: &ConfigDiff) -> TriggerContext {
        TriggerContext {
            source: TriggerSource::ConfigReload {
                added: diff.added.len(),
                removed: diff.removed.len(),
                modified: diff.modified.len(),
            },
            joins_full_run: false,
            run_on_change_tasks: false, // Don't run on_change_only tasks during reload
            should_cascade: false,      // Reload only executes added/modified groups directly
            acts_at_once: false,
            runs_owed_restart: false,
            skips_hold: false,
        }
    }

    /// The reload context for groups a reload left to a held batch that no longer matched them.
    fn released_reload_context(&self, modified: usize) -> TriggerContext {
        TriggerContext {
            source: TriggerSource::ConfigReload {
                added: 0,
                removed: 0,
                modified,
            },
            joins_full_run: false,
            run_on_change_tasks: false,
            should_cascade: false,
            acts_at_once: false,
            runs_owed_restart: false,
            skips_hold: false,
        }
    }

    /// Create a trigger context for groups whose environment a watched source changed.
    ///
    /// It rebuilds like a reload does, so it neither runs `on_change_only` tasks nor cascades.
    fn env_change_context(&self, diff: &ConfigDiff) -> TriggerContext {
        TriggerContext {
            source: TriggerSource::EnvChange {
                modified: diff.modified.len(),
            },
            joins_full_run: false,
            run_on_change_tasks: false,
            should_cascade: false,
            acts_at_once: false,
            runs_owed_restart: false,
            skips_hold: false,
        }
    }

    /// Create a trigger context for when a dependency becomes ready.
    fn dependency_ready_context(&self, completed_group: &str) -> TriggerContext {
        TriggerContext {
            source: TriggerSource::DependencyReady {
                completed_group: completed_group.to_string(),
            },
            joins_full_run: false,
            run_on_change_tasks: false, // Don't run on_change_only for dependency triggers
            should_cascade: true,
            acts_at_once: false,
            runs_owed_restart: false,
            skips_hold: false,
        }
    }

    /// Create a trigger context for service restart cascades.
    fn service_restart_context(&self, source_group: &str) -> TriggerContext {
        TriggerContext {
            source: TriggerSource::ServiceRestart {
                group: source_group.to_string(),
            },
            joins_full_run: false,
            run_on_change_tasks: false, // Re-run startup tasks only
            should_cascade: true,
            acts_at_once: false,
            runs_owed_restart: true,
            skips_hold: false,
        }
    }

    /// Start the groups that were waiting only for `completed_group`, and skip the ones a
    /// failed dependency now blocks.
    ///
    /// Called once the group has reached `Ready`. A waiting group that still has another
    /// dependency unresolved stays waiting. A group in `stopping` is neither started nor skipped,
    /// since the apply that is stopping it rebuilds or removes it.
    fn release_waiting_dependents(&mut self, completed_group: &str, stopping: Stopping<'_>) {
        let released = self
            .dependency_resolver
            .released_by(completed_group, &self.standing_view());

        let trigger_ctx = self.dependency_ready_context(completed_group);

        for group_name in released
            .start
            .into_iter()
            .filter(|name| !stopping.contains(name))
        {
            tracing::info!(
                group = %group_name,
                triggered_by = %completed_group,
                "starting group after dependency completed"
            );
            self.start_waiting_group(&group_name, &trigger_ctx, stopping);
        }

        for group_name in released
            .skip
            .into_iter()
            .filter(|name| !stopping.contains(name))
        {
            tracing::info!(
                group = %group_name,
                "skipping group due to failed dependency"
            );
            self.cascade_skip(&group_name, stopping);
        }
    }

    /// Start a group that was waiting for dependencies.
    ///
    /// A change that waited with the group runs it as a change. Otherwise it runs under the
    /// trigger that sent it to wait, when one was kept, and under `released_by` when none was. A
    /// reload or a refresh keeps its trigger, which does not cascade, so a group it rebuilt
    /// restarts no dependent that is already `Ready`. Startup and `restart_all` keep none, and
    /// the dependency trigger they release under cascades.
    fn start_waiting_group(
        &mut self,
        group_name: &str,
        released_by: &TriggerContext,
        stopping: Stopping<'_>,
    ) {
        if self.standing_of(group_name) != Standing::Waiting {
            return;
        }

        let waited = self.gated_change_context(group_name);
        let kept = self
            .groups
            .get(group_name)
            .and_then(|group| group.waiting_trigger.clone());
        let released_ctx = waited.or(kept).unwrap_or_else(|| released_by.clone());
        let trigger_ctx = &released_ctx;
        let cascade = trigger_ctx.should_cascade;

        if self.group_has_runnable_tasks(group_name, trigger_ctx) {
            if !cascade {
                self.suppress_task_completion_cascade
                    .insert(group_name.to_string());
            }
            self.spawn_group_tasks(group_name, trigger_ctx);
        } else if !self.group_has_services(group_name) {
            self.settle_owed_restart(group_name);

            if cascade {
                self.mark_dependents_owed(group_name, stopping);
            }

            self.begin_group_run(group_name, trigger_kind(trigger_ctx));
            self.reach_ready(group_name, stopping);
        } else {
            let should_start = self
                .groups
                .get(group_name)
                .map(|group| !group.services_started)
                .unwrap_or(true);
            self.await_group_run(group_name, trigger_kind(trigger_ctx));
            let trigger = lifetimes::start_trigger(&self.groups[group_name], trigger_ctx);
            self.queue_service_action(group_name, should_start, cascade, trigger);
        }
    }

    /// Cascade skip status to dependents when a group is skipped.
    ///
    /// Marks the group as Skipped and recursively skips all dependents
    /// that were waiting for it.
    fn cascade_skip(&mut self, group_name: &str, stopping: Stopping<'_>) {
        self.mark_blocked(group_name, GroupStatus::Skipped);
        self.skip_waiting_dependents(group_name, stopping);
    }

    /// Cascade skip status to dependents when a group fails.
    ///
    /// The group that broke keeps `Failed` while everything waiting behind it is skipped. An
    /// operator looking at a run of skipped groups needs to see which one caused them, and
    /// folding the source into the skip it triggered hides exactly that.
    fn cascade_failure(&mut self, group_name: &str, failure: Failure, stopping: Stopping<'_>) {
        self.mark_blocked(group_name, GroupStatus::Failed);
        self.end_group_run(group_name, RunEnd::Failed);

        // Recorded ahead of the walks below, which read it.
        if failure == Failure::Boot {
            self.record_failed_boot(group_name);
        }

        if !self.failure_stands(group_name, failure) {
            self.skip_waiting_dependents(group_name, stopping);
            return;
        }

        let view = self.standing_view();
        let failed = group_name.to_string();
        self.skip_waiting_in(
            group_name,
            &move |name| {
                if name == failed {
                    Standing::Blocked
                } else {
                    view(name)
                }
            },
            stopping,
        );
    }

    /// Note which services failed the boot that just failed the group.
    fn record_failed_boot(&mut self, group_name: &str) {
        if let Some(group) = self.groups.get_mut(group_name) {
            group.failed_boot = group
                .state
                .services
                .iter()
                .map(|service| service.status == ProcessStatus::Failed)
                .collect();
        }
    }

    /// Skip every waiting group that a blocked group leaves with nothing to wait for.
    fn skip_waiting_dependents(&mut self, group_name: &str, stopping: Stopping<'_>) {
        let view = self.standing_view();
        self.skip_waiting_in(group_name, &view, stopping);
    }

    /// [`Engine::skip_waiting_dependents`] as the groups read in `view`.
    fn skip_waiting_in(
        &mut self,
        group_name: &str,
        view: &impl Fn(&str) -> Standing,
        stopping: Stopping<'_>,
    ) {
        let skipped = self
            .dependency_resolver
            .skip_walk(group_name, view, stopping);

        for skipped_group in skipped {
            self.mark_blocked(&skipped_group, GroupStatus::Skipped);
        }
    }

    /// Queue a start or restart of a group's services for the next drain of completions.
    ///
    /// The group keeps the record, so the drain acts only while this instance of the group
    /// still holds it.
    fn queue_service_action(
        &mut self,
        group_name: &str,
        should_start: bool,
        cascade: bool,
        trigger: TriggerKind,
    ) {
        self.drop_owed_actions(group_name);

        let Some(group) = self.groups.get_mut(group_name) else {
            return;
        };

        group.queued_start = Some(QueuedStart {
            start: should_start,
            cascade,
            trigger,
        });
        let generation = group.generation;

        let group_name = group_name.to_string();
        let task_completion_tx = self.task_completion_tx.clone();
        let task_id = if should_start {
            SERVICE_START_TASK_ID
        } else {
            SERVICE_RESTART_TASK_ID
        };

        tokio::spawn(async move {
            let _ = task_completion_tx
                .send(TaskCompletion {
                    group_name,
                    task_id: task_id.to_string(),
                    task_name: String::new(),
                    success: true,
                    status: ProcessStatus::Success,
                    duration_ms: None,
                    exit_code: None,
                    finished_at: EpochMillis::default(),
                    generation,
                })
                .await;
        });
    }

    /// Update the internal state from group states, and publish it.
    ///
    /// The owed restarts are written into the published copy only, so no group keeps one that has
    /// gone out.
    fn update_state(&mut self) {
        self.note_watches(Instant::now());

        let mut groups = self
            .groups
            .iter()
            .map(|(k, v)| (k.clone(), v.state.clone()))
            .collect();
        self.describe_owed_restarts(&mut groups);
        self.state.groups = groups;

        #[cfg(test)]
        if let Some(on_publish) = &self.on_publish {
            on_publish(&self.state);
        }

        self.state_tx.send_replace(self.state.clone());
    }
}

/// The live file watches of a config, before there is an engine to poll them.
pub(crate) struct Watching {
    watcher: Watcher,
    sources: SourceIndex,
    warned_spellings: HashMap<PathBuf, PathBuf>,
}

impl Watching {
    /// Watch the config's directory and sources, and wait until that is live.
    ///
    /// The system can take its time over it, so an event loop has this run on another thread.
    /// A source saved since `prepared` read it is reported by the first poll.
    pub(crate) fn start(prepared: &Prepared, config_path: &Path) -> Result<Self, DaemonError> {
        let config = &prepared.config;
        let config_dir = config_path.parent().unwrap_or(Path::new("."));
        let sources = index_sources(config, config_dir);
        let watcher_config = WatcherConfig {
            root: config_dir.to_path_buf(),
            debounce: config.settings.debounce.as_duration(),
        };

        let (watcher, issues) = Watcher::start(watcher_config, sources.paths())
            .and_then(|start| start.since(prepared.evaluated.prints()).wait())
            .map_err(DaemonError::Watch)?;

        let mut warned_spellings = HashMap::new();
        report_sources(&sources, &issues, &mut warned_spellings);

        Ok(Self {
            watcher,
            sources,
            warned_spellings,
        })
    }
}

/// Index the config's watched sources and register them with the watcher.
///
/// A directory that cannot be watched yet is tried again while the daemon runs. A new source that was
/// saved since `prints` were taken is reported by the next poll.
fn register_sources(
    watcher: &mut Watcher,
    config: &Config,
    prints: &SourcePrints,
    config_dir: &Path,
    warned_spellings: &mut HashMap<PathBuf, PathBuf>,
) -> SourceIndex {
    let index = index_sources(config, config_dir);
    let issues = watcher.set_sources_since(index.paths(), prints);
    report_sources(&index, &issues, warned_spellings);

    index
}

/// Index the config's watched sources.
///
/// Every `env_watch` path is logged once, and a path that does not exist is called out so a typo
/// shows up.
fn index_sources(config: &Config, config_dir: &Path) -> SourceIndex {
    let index = SourceIndex::build(config, config_dir);

    for listed in index.listed() {
        if std::fs::symlink_metadata(&listed.path).is_ok() {
            tracing::info!(field = %listed.field, path = %listed.path.display(), "watching env_watch path");
        } else {
            tracing::warn!(
                field = %listed.field,
                path = %listed.path.display(),
                "env_watch path does not exist yet, watching for it to appear"
            );
        }
    }

    index
}

/// Log what is wrong with the sources that were just registered.
fn report_sources(
    index: &SourceIndex,
    issues: &[SourceIssue],
    warned_spellings: &mut HashMap<PathBuf, PathBuf>,
) {
    issues.iter().for_each(SourceIssue::warn);

    warned_spellings.retain(|path, _| index.declares(path));
    warn_misspelled(index.misspelled(None), warned_spellings);
}

/// Warn of each source spelled differently from its file, once for each name the file has.
fn warn_misspelled(sources: Vec<MisspelledSource>, warned: &mut HashMap<PathBuf, PathBuf>) {
    for source in sources {
        if warned.insert(source.path.clone(), source.file.clone()) == Some(source.file.clone()) {
            continue;
        }

        let (form, elsewhere) = source.difference();
        tracing::warn!(
            field = %source.field,
            path = %source.path.display(),
            file = %source.file.display(),
            "a source is spelled in {form} than its file, so the same config does not find the \
             file on {elsewhere}"
        );
    }
}

fn build_group_state(group: &Group) -> GroupState {
    GroupState {
        name: group.name.clone(),
        status: GroupStatus::Pending,
        tasks: group
            .tasks
            .iter()
            .map(|t| ProcessState {
                name: t.name().to_string(),
                status: ProcessStatus::Pending,
                ..Default::default()
            })
            .collect(),
        services: group
            .services
            .iter()
            .map(|d| ProcessState {
                name: d.name().to_string(),
                status: ProcessStatus::Pending,
                ..Default::default()
            })
            .collect(),
    }
}

/// The evaluated layers of a group, which every group build requires.
fn group_env(evaluated: &EvaluatedEnv, name: &str) -> Result<GroupEnv, DaemonError> {
    evaluated
        .group(name)
        .cloned()
        .ok_or_else(|| DaemonError::GroupNotFound(name.to_string()))
}

fn build_managed_group(
    group: &Group,
    shell: Option<String>,
    config_dir: &Path,
    group_env: GroupEnv,
    ledger: &SpawnLedger,
) -> ManagedGroup {
    let executor = env::group_executor(shell, config_dir, group.working_dir.as_deref(), &group_env);

    let services: Vec<Service> = group
        .services
        .iter()
        .enumerate()
        .map(|(idx, d)| {
            let service_executor = env::process_executor(
                &executor,
                config_dir,
                d.working_dir.as_deref(),
                &group_env,
                ProcessRef::Service(idx),
            )
            .with_spawn_hook(ledger.hook(format!("{}/{}", group.name, d.name())));

            Service::new(d.clone(), service_executor)
        })
        .collect();

    let service_count = services.len();
    ManagedGroup {
        config: group.clone(),
        config_dir: config_dir.to_path_buf(),
        env: group_env,
        executor,
        services,
        state: build_group_state(group),
        services_started: false,
        pending_starts: vec![None; service_count],
        holds: vec![Hold::default(); service_count],
        lifetimes: (0..service_count).map(|_| None).collect(),
        parked_by: None,
        failed_boot: vec![false; service_count],
        crash_told: vec![false; service_count],
        generation: 0,
        pending_ready: None,
        reached_ready: false,
        queued_start: None,
        waiting_trigger: None,
        left_to_batch: false,
        stopping: false,
        restart: RestartState::default(),
    }
}

/// Carry each process's last finished run from a group's old state into its rebuilt state.
///
/// The finish, exit code, and duration move together by process name, so the record stays one
/// run's. Tasks carry to tasks and services to services. A process that was added, removed,
/// renamed, or changed kind has no counterpart and carries nothing. A process that never
/// finished has nothing to carry, so it is not marked.
///
/// Status, pid, and last start stay as the rebuild made them. A carried status would show a
/// pending rerun as finished, and would let a group read `Ready` before its readiness check
/// passed again.
fn carry_finished_runs(old: &GroupState, rebuilt: &mut GroupState) {
    fn carry(old: &[ProcessState], rebuilt: &mut [ProcessState]) {
        for process in rebuilt {
            let Some(previous) = old.iter().find(|p| p.name == process.name) else {
                continue;
            };
            let Some(finished_at) = previous.last_finished_at else {
                continue;
            };

            process.last_finished_at = Some(finished_at);
            process.exit_code = previous.exit_code;
            process.duration_ms = previous.duration_ms;
            process.last_finish_carried = true;
        }
    }

    carry(&old.tasks, &mut rebuilt.tasks);
    carry(&old.services, &mut rebuilt.services);
}

/// Calculate group status from task states.
///
/// Returns `None` if there are still tasks running, otherwise returns the final status.
fn calculate_group_status_from_tasks(
    task_states: &[ProcessState],
    has_running_tasks: bool,
) -> Option<GroupStatus> {
    if has_running_tasks {
        return None;
    }

    let any_failed = task_states
        .iter()
        .any(|t| t.status == ProcessStatus::Failed);

    Some(if any_failed {
        GroupStatus::Failed
    } else {
        GroupStatus::Ready
    })
}

/// Compute changes between the current and new configurations.
///
/// A group is modified when its config changed, when any setting changed, when the values
/// evaluated from its sources changed, or when a variable it names changed. The unchanged groups
/// keep their executors and their running processes, so each of those must mark its groups
/// modified or they would keep stale values.
fn compute_config_diff(
    old_config: &Config,
    old_evaluated: &EvaluatedEnv,
    new_config: &Config,
    new_evaluated: &EvaluatedEnv,
) -> ConfigDiff {
    use std::collections::HashSet;

    let old_groups = &old_config.groups;
    let new_groups = &new_config.groups;
    let old_names: HashSet<_> = old_groups.iter().map(|g| &g.name).collect();
    let new_names: HashSet<_> = new_groups.iter().map(|g| &g.name).collect();

    let added: Vec<String> = new_names
        .difference(&old_names)
        .map(|s| (*s).clone())
        .collect();
    let removed: Vec<String> = old_names
        .difference(&new_names)
        .map(|s| (*s).clone())
        .collect();

    let mut modified = Vec::new();
    let mut unchanged = Vec::new();
    let all_groups_modified = old_config.settings != new_config.settings;
    let changed_variables = changed_variables(&old_config.variables, &new_config.variables);

    for new_group in new_groups {
        if let Some(old_group) = old_groups.iter().find(|g| g.name == new_group.name) {
            let env_changed =
                old_evaluated.group(&new_group.name) != new_evaluated.group(&new_group.name);
            let variables_changed =
                !changed_variables.is_empty() && names_any_variable(new_group, &changed_variables);

            if all_groups_modified || old_group != new_group || env_changed || variables_changed {
                modified.push(new_group.name.clone());
            } else {
                unchanged.push(new_group.name.clone());
            }
        }
    }

    ConfigDiff {
        added,
        removed,
        modified,
        unchanged,
    }
}

/// The variables a reload added, removed, or gave a new value.
fn changed_variables<'a>(
    old: &'a HashMap<String, String>,
    new: &'a HashMap<String, String>,
) -> std::collections::HashSet<&'a str> {
    old.keys()
        .chain(new.keys())
        .filter(|name| old.get(*name) != new.get(*name))
        .map(String::as_str)
        .collect()
}

/// Whether any string in `group` references one of `names` as `${name}`.
///
/// Every string is scanned, not only the fields that expand, so a field added later cannot be
/// missed. A reference in a field that never expands costs one needless rebuild. Variable values
/// are inserted as written, never expanded again, so a group depends only on the names it holds.
fn names_any_variable(group: &Group, names: &std::collections::HashSet<&str>) -> bool {
    fn visit(value: &serde_json::Value, names: &std::collections::HashSet<&str>) -> bool {
        match value {
            serde_json::Value::String(text) => zaz_vars::references(text)
                .iter()
                .any(|name| names.contains(name)),
            serde_json::Value::Array(items) => items.iter().any(|item| visit(item, names)),
            serde_json::Value::Object(fields) => fields.iter().any(|(key, item)| {
                visit(&serde_json::Value::String(key.clone()), names) || visit(item, names)
            }),
            _ => false,
        }
    }

    match serde_json::to_value(group) {
        Ok(value) => visit(&value, names),
        // A group that cannot be inspected is rebuilt, since a stale one is the worse outcome.
        Err(_) => true,
    }
}

/// Topologically sort groups based on dependencies.
fn topological_sort(groups: &[Group]) -> Result<Vec<String>, DaemonError> {
    let mut result = Vec::new();
    let mut visited = HashMap::new();
    let mut temp_mark = HashMap::new();

    let group_map: HashMap<&str, &Group> = groups.iter().map(|g| (g.name.as_str(), g)).collect();

    fn visit<'a>(
        name: &'a str,
        group_map: &HashMap<&str, &'a Group>,
        visited: &mut HashMap<&'a str, bool>,
        temp_mark: &mut HashMap<&'a str, bool>,
        result: &mut Vec<String>,
    ) -> Result<(), DaemonError> {
        if visited.get(name).copied().unwrap_or(false) {
            return Ok(());
        }
        if temp_mark.get(name).copied().unwrap_or(false) {
            return Err(DaemonError::CyclicDependency(name.to_string()));
        }

        temp_mark.insert(name, true);

        if let Some(group) = group_map.get(name) {
            for dep in &group.depends_on {
                visit(dep, group_map, visited, temp_mark, result)?;
            }
        }

        temp_mark.insert(name, false);
        visited.insert(name, true);
        result.push(name.to_string());

        Ok(())
    }

    for group in groups {
        visit(
            &group.name,
            &group_map,
            &mut visited,
            &mut temp_mark,
            &mut result,
        )?;
    }

    Ok(result)
}

/// Lets a test hold a hook driver after its hook's process is done, and before it forwards the
/// rest of the output and the footer. A test runs on one thread, and so do the drivers it
/// spawns, so the gate is per thread and tests in parallel never share one.
#[cfg(test)]
mod hook_driver_gate {
    use std::cell::{Cell, RefCell};
    use std::sync::Arc;
    use tokio::sync::Semaphore;

    thread_local! {
        static GATE: RefCell<Option<Arc<Semaphore>>> = const { RefCell::new(None) };
        static OUTPUT_WAIT: Cell<bool> = const { Cell::new(false) };
    }

    /// Record that a shutdown on this thread has begun waiting for hook output.
    pub(super) fn mark_output_wait() {
        OUTPUT_WAIT.with(|began| began.set(true));
    }

    /// Whether a shutdown on this thread has begun waiting for hook output.
    pub(super) fn output_wait_began() -> bool {
        OUTPUT_WAIT.with(Cell::get)
    }

    /// Close the gate on this thread. Opening it is adding a permit.
    pub(super) fn install() -> Arc<Semaphore> {
        let gate = Arc::new(Semaphore::new(0));
        GATE.with(|cell| *cell.borrow_mut() = Some(Arc::clone(&gate)));

        gate
    }

    pub(super) async fn wait() {
        let gate = GATE.with(|cell| cell.borrow().clone());
        if let Some(gate) = gate {
            let _ = gate.acquire().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::file_count::tests::Logged;
    use crate::time::testing::{ManualClock, SteppingClock};
    use crate::{ApiRequest, NumberedForm};
    use zaz_config::{Group, ServiceCommand, Silence, TaskCommand};

    /// A task killed by a signal reports the signal, never a made-up status such as -1.
    #[test]
    fn task_failure_footer_names_the_signal_for_a_missing_exit_code() {
        let output = |exit_code, signal| CommandEnd {
            exit_code,
            signal,
            outlived_kill: false,
            usage: None,
        };

        assert_eq!(
            describe_task_failure(&output(None, Some(9))),
            "failed: process was killed by signal 9 (SIGKILL)"
        );
        assert_eq!(
            describe_task_failure(&output(Some(3), None)),
            "failed: process exited with status 3"
        );
        assert_eq!(
            describe_task_failure(&output(None, None)),
            "failed: process ended without an exit code"
        );
    }

    /// Catches a process that is still alive reported, or recorded, as one whose end was lost.
    #[test]
    fn a_task_that_outlived_its_kill_is_not_reported_as_ended() {
        let output = CommandEnd {
            exit_code: None,
            signal: None,
            outlived_kill: true,
            usage: None,
        };

        assert_eq!(
            describe_task_failure(&output),
            "failed: process survived SIGKILL"
        );
        assert!(matches!(
            observed_end(&Ok(Some(output)), false),
            Some(RunEnd::Unobserved(why)) if why == "the task outlived its force kill"
        ));
    }

    // =========================================================================
    // Test helpers
    // =========================================================================

    /// Create a minimal Engine for testing.
    ///
    /// Uses a temp directory for file watching to avoid needing real files.
    pub(super) fn create_test_engine(groups: Vec<Group>) -> KillOnDrop {
        use std::fs;

        // Create temp directory for watcher
        let temp_dir = std::env::temp_dir().join("zaz-test");
        fs::create_dir_all(&temp_dir).unwrap();

        let config = Config {
            settings: zaz_config::Settings::default(),
            variables: HashMap::new(),
            groups,
        };

        // Create a fake config path in temp dir
        let config_path = temp_dir.join("zaz.yaml");

        KillOnDrop(Engine::from_config(config, config_path, false).unwrap())
    }

    pub(super) fn create_test_task_only_engine(groups: Vec<Group>) -> KillOnDrop {
        let temp_dir = std::env::temp_dir().join("zaz-test");
        std::fs::create_dir_all(&temp_dir).unwrap();

        let config = Config {
            settings: zaz_config::Settings::default(),
            variables: HashMap::new(),
            groups,
        };
        let config_path = temp_dir.join("zaz.yaml");
        let evaluated = evaluate::evaluate(
            &config,
            &config_path,
            evaluate::ENV_FILE_READ_DEADLINE,
            &CancelHandle::new(),
        )
        .unwrap();

        KillOnDrop(
            Engine::from_prepared(
                Prepared { config, evaluated },
                config_path,
                false,
                LogFormat::Pretty,
                true,
            )
            .unwrap(),
        )
    }

    #[tokio::test]
    async fn identify_reports_engine_config_path() {
        let mut engine = create_test_engine(vec![]);
        let expected = engine
            .config_path
            .canonicalize()
            .unwrap_or_else(|_| engine.config_path.clone())
            .display()
            .to_string();
        match engine.handle_request(ApiRequest::Identify).await {
            ApiResponse::Identity { config_path } => assert_eq!(config_path, expected),
            other => panic!("expected Identity, got {:?}", other),
        }
    }

    /// Catches a process that does not exist being reported as a task that ran and failed.
    #[tokio::test]
    async fn restarting_an_unknown_process_does_not_report_a_failed_task() {
        let mut engine = create_test_engine(vec![test_group("web", &["build"])]);

        let request = ApiRequest::RestartProcess {
            group: "web".to_string(),
            process: "nope".to_string(),
            project: None,
        };
        match engine.handle_request(request).await {
            ApiResponse::Error { message } => assert_eq!(
                message,
                "failed to restart 'nope' in group 'web': process 'nope' not found in group 'web'"
            ),
            other => panic!("expected Error, got {:?}", other),
        }
    }

    /// Catches a restart that reports success for a service it did not start, one that starts a
    /// service ahead of its dependency, and a refusal that does not say what is in the way.
    #[tokio::test]
    async fn restarting_a_service_its_group_has_not_started_says_why_and_starts_nothing() {
        let behind = |command: &str| {
            let mut group = test_service_group("b", "sleep 30");
            group.depends_on = vec!["a".to_string()];
            vec![test_group_with_command("a", &["t"], command), group]
        };
        let own_task = |command: &str| {
            let mut group = test_service_group("b", "sleep 30");
            group.tasks = vec![TaskCommand::new("build", command)];
            vec![group]
        };

        for (groups, settled, reason) in [
            (
                behind("sleep 30"),
                GroupStatus::Waiting,
                "it is waiting for group 'a'",
            ),
            (
                behind("false"),
                GroupStatus::Skipped,
                "it was skipped because group 'a' failed or was skipped",
            ),
            (
                own_task("sleep 30"),
                GroupStatus::Running,
                "its tasks have not finished",
            ),
            (
                own_task("false"),
                GroupStatus::Failed,
                "one of its tasks failed",
            ),
        ] {
            let mut engine = create_test_engine(groups);
            engine.restart_all().await.unwrap();
            assert_eq!(pump_until_group(&mut engine, "b", settled).await, settled);

            let request = ApiRequest::RestartProcess {
                group: "b".to_string(),
                process: "service".to_string(),
                project: None,
            };
            let ApiResponse::Error { message } = engine.handle_request(request).await else {
                panic!("{settled:?}: the restart was accepted");
            };

            assert_eq!(
                message,
                format!(
                    "failed to restart 'service' in group 'b': the group has not started its \
                     services: {reason}. To start it anyway, restart the whole group, as \
                     `zaz restart-group` does"
                )
            );
            assert_eq!(group_status(&engine, "b"), settled);
            assert!(!engine.groups["b"].services[0].is_running(), "{settled:?}");
            engine.shutdown().await.unwrap();
        }
    }

    pub(super) fn test_config(groups: Vec<Group>) -> Config {
        Config {
            settings: zaz_config::Settings::default(),
            variables: HashMap::new(),
            groups,
        }
    }

    /// Create a test group with specified tasks.
    pub(super) fn test_group(name: &str, task_names: &[&str]) -> Group {
        test_group_with_command(name, task_names, "echo test")
    }

    pub(super) fn test_group_with_command(name: &str, task_names: &[&str], command: &str) -> Group {
        Group {
            name: name.to_string(),
            tasks: task_names
                .iter()
                .map(|n| TaskCommand::new(*n, command))
                .collect(),
            patterns: vec!["*.test".to_string()],
            ..Default::default()
        }
    }

    fn test_group_with_tasks(name: &str, tasks: Vec<TaskCommand>) -> Group {
        Group {
            name: name.to_string(),
            tasks,
            patterns: vec!["*.test".to_string()],
            ..Default::default()
        }
    }

    /// Create a test group with dependencies.
    pub(super) fn test_group_with_deps(
        name: &str,
        task_names: &[&str],
        depends_on: &[&str],
    ) -> Group {
        let mut group = test_group(name, task_names);
        group.depends_on = depends_on.iter().map(|s| s.to_string()).collect();
        group
    }

    fn test_group_with_deps_and_command(
        name: &str,
        task_names: &[&str],
        depends_on: &[&str],
        command: &str,
    ) -> Group {
        let mut group = test_group_with_command(name, task_names, command);
        group.depends_on = depends_on.iter().map(|s| s.to_string()).collect();
        group
    }

    pub(super) fn test_service_group(name: &str, command: &str) -> Group {
        Group {
            name: name.to_string(),
            patterns: vec!["*.test".to_string()],
            services: vec![ServiceCommand::new("service", command)],
            ..Default::default()
        }
    }

    /// Read a lifecycle-hook trace file, one marker per line.
    ///
    /// The hook and the service command both append to the same file, so the line order is
    /// what proves the hook ran before the spawn rather than merely alongside it.
    pub(super) fn read_trace(path: &Path) -> Vec<String> {
        std::fs::read_to_string(path)
            .map(|read| read.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }

    /// Poll a hook-trace file until it holds at least `expected` markers.
    async fn wait_for_trace(path: &Path, expected: usize) -> Vec<String> {
        for _ in 0..200 {
            let trace = read_trace(path);
            if trace.len() >= expected {
                return trace;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        read_trace(path)
    }

    /// Create a TaskCompletion for testing.
    pub(super) fn task_completion(group: &str, task: &str, success: bool) -> TaskCompletion {
        TaskCompletion {
            task_id: format!("{}:{}", group, task),
            group_name: group.to_string(),
            task_name: task.to_string(),
            success,
            status: if success {
                ProcessStatus::Success
            } else {
                ProcessStatus::Failed
            },
            duration_ms: Some(100),
            exit_code: Some(if success { 0 } else { 1 }),
            finished_at: EpochMillis::from_millis(1_000),
            generation: 0,
        }
    }

    // =========================================================================
    // process_task_completions() state machine tests
    // =========================================================================

    #[tokio::test]
    async fn test_process_completion_updates_task_state() {
        let groups = vec![test_group("mygroup", &["task1"])];
        let mut engine = create_test_engine(groups);

        // Simulate task running
        engine.running_tasks.insert("mygroup:task1".to_string());
        engine.groups.get_mut("mygroup").unwrap().state.tasks[0].status = ProcessStatus::Running;

        // Send completion
        let completion = task_completion("mygroup", "task1", true);
        engine.task_completion_tx.send(completion).await.unwrap();

        // Process completions
        engine.process_task_completions().await;

        // Verify task state updated
        let group = engine.groups.get("mygroup").unwrap();
        assert_eq!(group.state.tasks[0].status, ProcessStatus::Success);
        assert_eq!(group.state.tasks[0].duration_ms, Some(100));
        assert_eq!(group.state.tasks[0].exit_code, Some(0));

        // Running tasks should be empty
        assert!(engine.running_tasks.is_empty());
    }

    #[tokio::test]
    async fn test_process_completion_failed_task_updates_state() {
        let groups = vec![test_group("mygroup", &["task1"])];
        let mut engine = create_test_engine(groups);

        // Simulate task running
        engine.running_tasks.insert("mygroup:task1".to_string());
        engine.groups.get_mut("mygroup").unwrap().state.tasks[0].status = ProcessStatus::Running;

        // Send failed completion
        let completion = task_completion("mygroup", "task1", false);
        engine.task_completion_tx.send(completion).await.unwrap();

        // Process completions
        engine.process_task_completions().await;

        // Verify task state updated
        let group = engine.groups.get("mygroup").unwrap();
        assert_eq!(group.state.tasks[0].status, ProcessStatus::Failed);
        assert_eq!(group.state.tasks[0].exit_code, Some(1));
    }

    #[tokio::test]
    async fn test_wait_for_tasks_returns_true_when_all_tasks_succeed() {
        let groups = vec![test_group("mygroup", &["task1", "task2"])];
        let mut engine = create_test_engine(groups);

        engine.running_tasks.insert("mygroup:task1".to_string());
        engine.running_tasks.insert("mygroup:task2".to_string());
        engine.groups.get_mut("mygroup").unwrap().state.tasks[0].status = ProcessStatus::Running;
        engine.groups.get_mut("mygroup").unwrap().state.tasks[1].status = ProcessStatus::Running;

        engine
            .task_completion_tx
            .send(task_completion("mygroup", "task1", true))
            .await
            .unwrap();
        engine
            .task_completion_tx
            .send(task_completion("mygroup", "task2", true))
            .await
            .unwrap();

        let success = engine.wait_for_tasks().await;

        assert!(success);
        assert!(engine.running_tasks.is_empty());
    }

    #[tokio::test]
    async fn test_wait_for_tasks_returns_false_when_any_task_fails() {
        let groups = vec![test_group("mygroup", &["task1", "task2"])];
        let mut engine = create_test_engine(groups);

        engine.running_tasks.insert("mygroup:task1".to_string());
        engine.running_tasks.insert("mygroup:task2".to_string());
        engine.groups.get_mut("mygroup").unwrap().state.tasks[0].status = ProcessStatus::Running;
        engine.groups.get_mut("mygroup").unwrap().state.tasks[1].status = ProcessStatus::Running;

        engine
            .task_completion_tx
            .send(task_completion("mygroup", "task1", false))
            .await
            .unwrap();
        engine
            .task_completion_tx
            .send(task_completion("mygroup", "task2", true))
            .await
            .unwrap();

        let success = engine.wait_for_tasks().await;

        assert!(!success);
        assert!(engine.running_tasks.is_empty());
        let group = engine.groups.get("mygroup").unwrap();
        assert_eq!(group.state.tasks[0].status, ProcessStatus::Failed);
        assert_eq!(group.state.tasks[1].status, ProcessStatus::Success);
    }

    #[tokio::test]
    async fn test_handle_api_get_logs_legacy_response_omits_pagination_metadata() {
        let groups = vec![test_group("mygroup", &["task1"])];
        let mut engine = create_test_engine(groups);

        engine
            .push_log(LogLine::process("task1", "line 1").with_group("mygroup"))
            .unwrap();
        engine
            .push_log(LogLine::process("task1", "line 2").with_group("mygroup"))
            .unwrap();

        let response = engine
            .handle_request(ApiRequest::GetLogs {
                name: "task1".to_string(),
                project: None,
                lines: Some(1),
                offset: None,
                limit: None,
                search: None,
                exclude_silenced: None,
            })
            .await;

        match response {
            ApiResponse::Logs {
                name,
                lines,
                total_count,
                has_more,
                offset,
            } => {
                assert_eq!(name, "task1");
                assert_eq!(lines.len(), 1);
                assert_eq!(lines[0].content, "line 2");
                assert_eq!(total_count, None);
                assert_eq!(has_more, None);
                assert_eq!(offset, None);
            }
            other => panic!("expected logs response, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn the_engine_answers_both_numbered_forms_with_the_stores_token() {
        let groups = vec![test_group("mygroup", &["task1"])];
        let mut engine = create_test_engine(groups);
        for i in 1..=5 {
            engine
                .push_log(LogLine::process("task1", format!("line {i}")))
                .unwrap();
        }

        let follow = engine
            .handle_request(ApiRequest::GetLogsByNumber {
                form: NumberedForm::Follow,
                name: "*".to_string(),
                after: Some(1),
                before: None,
                limit: 2,
                exclude_silenced: None,
            })
            .await;
        let page = engine
            .handle_request(ApiRequest::GetLogsByNumber {
                form: NumberedForm::Page,
                name: "task1".to_string(),
                after: None,
                before: Some(4),
                limit: 2,
                exclude_silenced: None,
            })
            .await;

        let ApiResponse::NumberedLogs {
            lines,
            store_token: Some(token),
            skipped,
            rows_before,
            dropped,
            ..
        } = follow
        else {
            panic!("expected a numbered reply, got {follow:?}");
        };
        let numbers: Vec<u64> = lines.iter().map(|l| l.number).collect();
        assert_eq!(numbers, vec![4, 5]);
        assert_eq!((skipped, rows_before, dropped), (Some(2), None, 0));

        let ApiResponse::NumberedLogs {
            lines,
            store_token: Some(page_token),
            skipped,
            rows_before,
            ..
        } = page
        else {
            panic!("expected a numbered reply, got {page:?}");
        };
        let numbers: Vec<u64> = lines.iter().map(|l| l.number).collect();
        assert_eq!(numbers, vec![2, 3]);
        assert_eq!((skipped, rows_before), (None, Some(1)));
        assert_eq!(page_token, token);
    }

    #[tokio::test]
    async fn a_malformed_numbered_read_is_an_error_not_an_empty_answer() {
        let groups = vec![test_group("mygroup", &["task1"])];
        let mut engine = create_test_engine(groups);

        for (name, before) in [("task1", None), ("*", Some(3))] {
            let response = engine
                .handle_request(ApiRequest::GetLogsByNumber {
                    form: NumberedForm::Follow,
                    name: name.to_string(),
                    after: None,
                    before,
                    limit: 5,
                    exclude_silenced: None,
                })
                .await;

            assert!(
                matches!(response, ApiResponse::Error { ref message } if message.contains("follow form")),
                "{response:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_numbered_read_fails_with_the_storage_error_while_sqlite_does() {
        let groups = vec![test_group("mygroup", &["task1"])];
        let mut engine = create_test_engine(groups);
        let sqlite = crate::log_storage_sqlite::SqliteLogStorage::open_in_memory().unwrap();
        sqlite
            .conn_for_test()
            .execute("DROP TABLE log_entries", ())
            .unwrap();
        engine.log_store = crate::log_store::SharedLogStore::new(
            crate::log_store::LogStore::new().with_sqlite(sqlite),
        );

        let response = engine
            .handle_request(ApiRequest::GetLogsByNumber {
                form: NumberedForm::Follow,
                name: "*".to_string(),
                after: None,
                before: None,
                limit: 5,
                exclude_silenced: None,
            })
            .await;

        let ApiResponse::Error { message } = response else {
            panic!("expected an error, got {response:?}");
        };
        assert!(message.contains("failed to query logs"), "{message}");
        assert!(message.contains("log_entries"), "{message}");
    }

    #[tokio::test]
    async fn test_handle_api_get_logs_pagination_returns_metadata() {
        let groups = vec![test_group("mygroup", &["task1"])];
        let mut engine = create_test_engine(groups);

        for i in 0..5 {
            engine
                .push_log(
                    LogLine::process("task1", format!("error line {}", i)).with_group("mygroup"),
                )
                .unwrap();
        }

        let response = engine
            .handle_request(ApiRequest::GetLogs {
                name: "task1".to_string(),
                project: None,
                lines: None,
                offset: Some(1),
                limit: Some(2),
                search: Some("ERROR".to_string()),
                exclude_silenced: None,
            })
            .await;

        match response {
            ApiResponse::Logs {
                name,
                lines,
                total_count,
                has_more,
                offset,
            } => {
                assert_eq!(name, "task1");
                assert_eq!(lines.len(), 2);
                assert_eq!(lines[0].content, "error line 1");
                assert_eq!(lines[1].content, "error line 2");
                assert_eq!(total_count, Some(5));
                assert_eq!(has_more, Some(true));
                assert_eq!(offset, Some(1));
            }
            other => panic!("expected logs response, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_shutdown_drains_pending_log_lines() {
        let groups = vec![test_group("mygroup", &["task1"])];
        let mut engine = create_test_engine(groups);

        let sender = engine.log_sender();
        sender
            .send(LogLine::process("task1", "pre-shutdown 1").with_group("mygroup"))
            .await
            .unwrap();
        sender
            .send(LogLine::process("task1", "pre-shutdown 2").with_group("mygroup"))
            .await
            .unwrap();
        drop(sender);

        // Lines sit in the ingestion channel until shutdown drains them.
        assert!(engine.get_logs("task1", None).unwrap().is_empty());

        engine.shutdown().await.unwrap();

        let logs = engine.get_logs("task1", None).unwrap();
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0].content, "pre-shutdown 1");
        assert_eq!(logs[1].content, "pre-shutdown 2");
    }

    #[tokio::test]
    async fn test_process_completion_group_ready_when_all_tasks_succeed() {
        let groups = vec![test_group("mygroup", &["task1", "task2"])];
        let mut engine = create_test_engine(groups);

        // Set group to running
        engine.groups.get_mut("mygroup").unwrap().state.status = GroupStatus::Running;

        // Simulate both tasks running
        engine.running_tasks.insert("mygroup:task1".to_string());
        engine.running_tasks.insert("mygroup:task2".to_string());
        engine.groups.get_mut("mygroup").unwrap().state.tasks[0].status = ProcessStatus::Running;
        engine.groups.get_mut("mygroup").unwrap().state.tasks[1].status = ProcessStatus::Running;

        // Complete task1 - group should stay Running
        let completion1 = task_completion("mygroup", "task1", true);
        engine.task_completion_tx.send(completion1).await.unwrap();
        engine.process_task_completions().await;

        // Group still running (task2 still running)
        let group = engine.groups.get("mygroup").unwrap();
        assert_eq!(group.state.status, GroupStatus::Running);

        // Complete task2 - group should become Ready
        let completion2 = task_completion("mygroup", "task2", true);
        engine.task_completion_tx.send(completion2).await.unwrap();
        engine.process_task_completions().await;

        let group = engine.groups.get("mygroup").unwrap();
        assert_eq!(group.state.status, GroupStatus::Ready);
    }

    #[tokio::test]
    async fn test_process_completion_group_failed_when_any_task_fails() {
        let groups = vec![test_group("mygroup", &["task1", "task2"])];
        let mut engine = create_test_engine(groups);

        // Set group to running
        engine.groups.get_mut("mygroup").unwrap().state.status = GroupStatus::Running;

        // Simulate both tasks running
        engine.running_tasks.insert("mygroup:task1".to_string());
        engine.running_tasks.insert("mygroup:task2".to_string());

        // task1 succeeds
        let completion1 = task_completion("mygroup", "task1", true);
        engine.task_completion_tx.send(completion1).await.unwrap();
        engine.process_task_completions().await;

        // task2 fails
        let completion2 = task_completion("mygroup", "task2", false);
        engine.task_completion_tx.send(completion2).await.unwrap();
        engine.process_task_completions().await;

        let group = engine.groups.get("mygroup").unwrap();
        // Group goes to Failed, then cascade_skip may change it to Skipped
        // Both indicate failure - check for either
        assert!(
            group.state.status == GroupStatus::Failed || group.state.status == GroupStatus::Skipped,
            "Expected Failed or Skipped, got {:?}",
            group.state.status
        );
    }

    #[tokio::test]
    async fn test_process_completion_removes_from_running_tasks() {
        let groups = vec![test_group("mygroup", &["task1", "task2"])];
        let mut engine = create_test_engine(groups);

        engine.running_tasks.insert("mygroup:task1".to_string());
        engine.running_tasks.insert("mygroup:task2".to_string());

        // Complete task1
        let completion = task_completion("mygroup", "task1", true);
        engine.task_completion_tx.send(completion).await.unwrap();
        engine.process_task_completions().await;

        // task1 removed, task2 still running
        assert!(!engine.running_tasks.contains("mygroup:task1"));
        assert!(engine.running_tasks.contains("mygroup:task2"));
    }

    #[tokio::test]
    async fn test_process_completion_handles_pending_rerun() {
        let groups = vec![test_group("mygroup", &["task1"])];
        let mut engine = create_test_engine(groups);

        // Task is running AND pending (queued for re-run)
        engine.running_tasks.insert("mygroup:task1".to_string());
        engine
            .pending_tasks
            .insert("mygroup:task1".to_string(), Default::default());

        // Complete current run
        let completion = task_completion("mygroup", "task1", true);
        engine.task_completion_tx.send(completion).await.unwrap();
        engine.process_task_completions().await;

        // Pending should be removed (spawned for re-run)
        assert!(!engine.pending_tasks.contains_key("mygroup:task1"));
        // Task should be running again
        assert!(engine.running_tasks.contains("mygroup:task1"));
    }

    #[tokio::test]
    async fn test_process_completion_multiple_completions_in_batch() {
        let groups = vec![test_group("mygroup", &["task1", "task2", "task3"])];
        let mut engine = create_test_engine(groups);

        // Set group to running
        engine.groups.get_mut("mygroup").unwrap().state.status = GroupStatus::Running;

        // All tasks running
        engine.running_tasks.insert("mygroup:task1".to_string());
        engine.running_tasks.insert("mygroup:task2".to_string());
        engine.running_tasks.insert("mygroup:task3".to_string());

        // Send all completions at once
        engine
            .task_completion_tx
            .send(task_completion("mygroup", "task1", true))
            .await
            .unwrap();
        engine
            .task_completion_tx
            .send(task_completion("mygroup", "task2", true))
            .await
            .unwrap();
        engine
            .task_completion_tx
            .send(task_completion("mygroup", "task3", true))
            .await
            .unwrap();

        // Process all at once
        engine.process_task_completions().await;

        // All tasks should be complete
        let group = engine.groups.get("mygroup").unwrap();
        assert_eq!(group.state.tasks[0].status, ProcessStatus::Success);
        assert_eq!(group.state.tasks[1].status, ProcessStatus::Success);
        assert_eq!(group.state.tasks[2].status, ProcessStatus::Success);
        assert_eq!(group.state.status, GroupStatus::Ready);
        assert!(engine.running_tasks.is_empty());
    }

    #[tokio::test]
    async fn test_process_completion_service_start_signal() {
        // Special __service_start__ task ID for groups without tasks
        let groups = vec![test_group("mygroup", &[])]; // No tasks
        let mut engine = create_test_engine(groups);

        // Send service start signal
        let completion = TaskCompletion {
            task_id: SERVICE_START_TASK_ID.to_string(),
            group_name: "mygroup".to_string(),
            task_name: String::new(),
            success: true,
            status: ProcessStatus::Success,
            duration_ms: None,
            exit_code: None,
            finished_at: EpochMillis::default(),
            generation: 0,
        };
        engine.task_completion_tx.send(completion).await.unwrap();

        // The group holds no queued action, so the drain drops the completion and acts on nothing.
        engine.process_task_completions().await;

        let group = engine.groups.get("mygroup").unwrap();
        assert_eq!(group.state.status, GroupStatus::Pending);
        assert!(engine.owed_service_actions.is_empty());
    }

    #[tokio::test]
    async fn test_service_action_completion_leaves_every_task_untouched() {
        let groups = vec![test_group("mygroup", &["task1", "task2"])];
        let mut engine = create_test_engine(groups);
        let status_before = engine.groups.get("mygroup").unwrap().state.status;

        for task_id in [SERVICE_START_TASK_ID, SERVICE_RESTART_TASK_ID] {
            let completion = TaskCompletion {
                task_id: task_id.to_string(),
                group_name: "mygroup".to_string(),
                task_name: "task1".to_string(),
                success: true,
                status: ProcessStatus::Success,
                duration_ms: Some(7),
                exit_code: Some(0),
                finished_at: EpochMillis::from_millis(99),
                generation: 0,
            };
            engine.task_completion_tx.send(completion).await.unwrap();
        }

        engine.process_task_completions().await;

        let group = engine.groups.get("mygroup").unwrap();
        assert_eq!(group.state.status, status_before);
        for task in &group.state.tasks {
            assert_ne!(task.status, ProcessStatus::Success, "{}", task.name);
            assert_eq!(task.duration_ms, None, "{}", task.name);
            assert_eq!(task.exit_code, None, "{}", task.name);
            assert_eq!(task.last_finished_at, None, "{}", task.name);
        }
    }

    #[tokio::test]
    async fn test_process_completion_no_completions_is_noop() {
        let groups = vec![test_group("mygroup", &["task1"])];
        let mut engine = create_test_engine(groups);

        engine.running_tasks.insert("mygroup:task1".to_string());
        let initial_running = engine.running_tasks.clone();

        // Process with nothing in channel
        engine.process_task_completions().await;

        // Nothing should change
        assert_eq!(engine.running_tasks, initial_running);
    }

    #[tokio::test]
    async fn test_process_completion_unknown_group_ignored() {
        let groups = vec![test_group("mygroup", &["task1"])];
        let mut engine = create_test_engine(groups);

        // Send completion for non-existent group
        let completion = task_completion("nonexistent", "task1", true);
        engine.task_completion_tx.send(completion).await.unwrap();

        // Should not panic
        engine.process_task_completions().await;

        // Original group unchanged
        let group = engine.groups.get("mygroup").unwrap();
        assert_eq!(group.state.status, GroupStatus::Pending);
    }

    #[tokio::test]
    async fn test_process_completion_with_dependencies_triggers_cascade() {
        // Group "a" depends on "b"
        let groups = vec![
            test_group("b", &["task1"]),
            test_group_with_deps("a", &["task1"], &["b"]),
        ];
        let mut engine = create_test_engine(groups);

        // Set up: b is running, a is waiting for b
        engine.groups.get_mut("b").unwrap().state.status = GroupStatus::Running;
        engine.running_tasks.insert("b:task1".to_string());

        // a is waiting for b
        engine.groups.get_mut("a").unwrap().state.status = GroupStatus::Waiting;

        // b's task completes
        let completion = task_completion("b", "task1", true);
        engine.task_completion_tx.send(completion).await.unwrap();
        engine.process_task_completions().await;

        // b should be Ready
        assert_eq!(
            engine.groups.get("b").unwrap().state.status,
            GroupStatus::Ready
        );

        // a should have been triggered (waiting cleared, status Running or Ready)
        assert!(!engine.is_waiting("a"));
    }

    // =========================================================================
    // is_silenced() tests
    // =========================================================================

    /// Every `silence` value against every stream, written out. A combined line holds both
    /// streams, so only `all` hides it, and `stdout` or `stderr` alone leave it shown.
    #[test]
    fn a_line_is_silenced_when_silence_covers_every_stream_it_may_hold() {
        use OutputKind::{Combined, Stderr, Stdout};

        let expected = [
            (Silence::None, [false, false, false]),
            (Silence::Stdout, [true, false, false]),
            (Silence::Stderr, [false, true, false]),
            (Silence::All, [true, true, true]),
        ];

        for (silence, hidden) in expected {
            for (kind, hidden) in [Stdout, Stderr, Combined].into_iter().zip(hidden) {
                assert_eq!(is_silenced(silence, kind), hidden, "{silence:?} {kind:?}");
            }
        }
    }

    // =========================================================================
    // topological_sort() tests
    // =========================================================================

    #[test]
    fn test_topological_sort_simple() {
        let groups = vec![
            Group {
                name: "a".to_string(),
                depends_on: vec!["b".to_string()],
                ..Default::default()
            },
            Group {
                name: "b".to_string(),
                ..Default::default()
            },
        ];

        let order = topological_sort(&groups).unwrap();
        assert_eq!(order, vec!["b", "a"]);
    }

    #[test]
    fn test_topological_sort_no_deps() {
        let groups = vec![
            Group {
                name: "a".to_string(),
                ..Default::default()
            },
            Group {
                name: "b".to_string(),
                ..Default::default()
            },
        ];

        let order = topological_sort(&groups).unwrap();
        assert_eq!(order.len(), 2);
        assert!(order.contains(&"a".to_string()));
        assert!(order.contains(&"b".to_string()));
    }

    #[test]
    fn test_topological_sort_cyclic_dependency() {
        let groups = vec![
            Group {
                name: "a".to_string(),
                depends_on: vec!["b".to_string()],
                ..Default::default()
            },
            Group {
                name: "b".to_string(),
                depends_on: vec!["a".to_string()],
                ..Default::default()
            },
        ];

        let result = topological_sort(&groups);
        assert!(matches!(result, Err(DaemonError::CyclicDependency(_))));
    }

    #[test]
    fn test_topological_sort_self_dependency() {
        let groups = vec![Group {
            name: "a".to_string(),
            depends_on: vec!["a".to_string()],
            ..Default::default()
        }];

        let result = topological_sort(&groups);
        assert!(matches!(result, Err(DaemonError::CyclicDependency(_))));
    }

    #[test]
    fn test_topological_sort_diamond_dependency() {
        // Diamond: a depends on b,c; b,c depend on d
        let groups = vec![
            Group {
                name: "a".to_string(),
                depends_on: vec!["b".to_string(), "c".to_string()],
                ..Default::default()
            },
            Group {
                name: "b".to_string(),
                depends_on: vec!["d".to_string()],
                ..Default::default()
            },
            Group {
                name: "c".to_string(),
                depends_on: vec!["d".to_string()],
                ..Default::default()
            },
            Group {
                name: "d".to_string(),
                ..Default::default()
            },
        ];

        let order = topological_sort(&groups).unwrap();

        // d must come before b and c, which must come before a
        let pos_a = order.iter().position(|x| x == "a").unwrap();
        let pos_b = order.iter().position(|x| x == "b").unwrap();
        let pos_c = order.iter().position(|x| x == "c").unwrap();
        let pos_d = order.iter().position(|x| x == "d").unwrap();

        assert!(pos_d < pos_b, "d must come before b");
        assert!(pos_d < pos_c, "d must come before c");
        assert!(pos_b < pos_a, "b must come before a");
        assert!(pos_c < pos_a, "c must come before a");
    }

    #[test]
    fn test_topological_sort_deep_chain() {
        // Linear chain: a -> b -> c -> d -> e
        let groups = vec![
            Group {
                name: "a".to_string(),
                depends_on: vec!["b".to_string()],
                ..Default::default()
            },
            Group {
                name: "b".to_string(),
                depends_on: vec!["c".to_string()],
                ..Default::default()
            },
            Group {
                name: "c".to_string(),
                depends_on: vec!["d".to_string()],
                ..Default::default()
            },
            Group {
                name: "d".to_string(),
                depends_on: vec!["e".to_string()],
                ..Default::default()
            },
            Group {
                name: "e".to_string(),
                ..Default::default()
            },
        ];

        let order = topological_sort(&groups).unwrap();
        assert_eq!(order, vec!["e", "d", "c", "b", "a"]);
    }

    #[test]
    fn test_topological_sort_missing_dependency() {
        // Group depends on non-existent group - function visits it and includes
        // it in the result (graceful handling, doesn't error)
        let groups = vec![Group {
            name: "a".to_string(),
            depends_on: vec!["nonexistent".to_string()],
            ..Default::default()
        }];

        let order = topological_sort(&groups).unwrap();
        // The missing dependency is visited and added to result before "a"
        assert_eq!(order, vec!["nonexistent", "a"]);
    }

    #[test]
    fn test_topological_sort_complex_cycle() {
        // a -> b -> c -> a (3-node cycle)
        let groups = vec![
            Group {
                name: "a".to_string(),
                depends_on: vec!["b".to_string()],
                ..Default::default()
            },
            Group {
                name: "b".to_string(),
                depends_on: vec!["c".to_string()],
                ..Default::default()
            },
            Group {
                name: "c".to_string(),
                depends_on: vec!["a".to_string()],
                ..Default::default()
            },
        ];

        let result = topological_sort(&groups);
        assert!(matches!(result, Err(DaemonError::CyclicDependency(_))));
    }

    // =========================================================================
    // compute_config_diff() tests
    // =========================================================================

    #[test]
    fn test_compute_config_diff_no_changes() {
        let groups = vec![
            Group {
                name: "a".to_string(),
                ..Default::default()
            },
            Group {
                name: "b".to_string(),
                ..Default::default()
            },
        ];

        let diff = compute_config_diff(
            &test_config(groups.clone()),
            &EvaluatedEnv::default(),
            &test_config(groups),
            &EvaluatedEnv::default(),
        );
        assert!(diff.added.is_empty());
        assert!(diff.removed.is_empty());
        assert!(diff.modified.is_empty());
        assert_eq!(diff.unchanged, vec!["a", "b"]);
    }

    fn config_with_greeting(greeting: Option<&str>) -> Config {
        let mut config = test_config(vec![
            test_group_with_command("greets", &["say"], "echo ${greeting}"),
            test_group_with_command("plain", &["say"], "echo plain"),
        ]);
        if let Some(greeting) = greeting {
            config
                .variables
                .insert("greeting".to_string(), greeting.to_string());
        }
        config
            .variables
            .insert("other".to_string(), "x".to_string());

        config
    }

    /// A running group expanded its commands with the old values, so a change to a variable it
    /// names has to rebuild it. Catches a diff that ignores `[variables]`.
    #[test]
    fn a_changed_variable_modifies_only_the_groups_that_name_it() {
        let cases = [
            ("changed", Some("hello"), Some("bye")),
            ("added", None, Some("bye")),
            ("removed", Some("hello"), None),
        ];

        for (case, old, new) in cases {
            let diff = compute_config_diff(
                &config_with_greeting(old),
                &EvaluatedEnv::default(),
                &config_with_greeting(new),
                &EvaluatedEnv::default(),
            );

            assert_eq!(diff.modified, vec!["greets"], "{case}");
            assert_eq!(diff.unchanged, vec!["plain"], "{case}");
        }
    }

    /// Catches a fix that rebuilds every group whenever any variable changes.
    #[test]
    fn a_changed_variable_no_group_names_modifies_nothing() {
        let old = config_with_greeting(Some("hello"));
        let mut new = config_with_greeting(Some("hello"));
        new.variables.insert("other".to_string(), "y".to_string());

        let diff = compute_config_diff(
            &old,
            &EvaluatedEnv::default(),
            &new,
            &EvaluatedEnv::default(),
        );

        assert!(diff.modified.is_empty(), "{:?}", diff.modified);
        assert_eq!(diff.unchanged, vec!["greets", "plain"]);
    }

    #[test]
    fn test_compute_config_diff_added_groups() {
        let old = vec![Group {
            name: "a".to_string(),
            ..Default::default()
        }];
        let new = vec![
            Group {
                name: "a".to_string(),
                ..Default::default()
            },
            Group {
                name: "b".to_string(),
                ..Default::default()
            },
        ];

        let diff = compute_config_diff(
            &test_config(old),
            &EvaluatedEnv::default(),
            &test_config(new),
            &EvaluatedEnv::default(),
        );
        assert_eq!(diff.added, vec!["b"]);
        assert!(diff.removed.is_empty());
        assert!(diff.modified.is_empty());
        assert_eq!(diff.unchanged, vec!["a"]);
    }

    #[test]
    fn test_compute_config_diff_removed_groups() {
        let old = vec![
            Group {
                name: "a".to_string(),
                ..Default::default()
            },
            Group {
                name: "b".to_string(),
                ..Default::default()
            },
        ];
        let new = vec![Group {
            name: "a".to_string(),
            ..Default::default()
        }];

        let diff = compute_config_diff(
            &test_config(old),
            &EvaluatedEnv::default(),
            &test_config(new),
            &EvaluatedEnv::default(),
        );
        assert!(diff.added.is_empty());
        assert_eq!(diff.removed, vec!["b"]);
        assert!(diff.modified.is_empty());
        assert_eq!(diff.unchanged, vec!["a"]);
    }

    #[test]
    fn test_compute_config_diff_modified_patterns() {
        let old = vec![Group {
            name: "a".to_string(),
            patterns: vec!["*.rs".to_string()],
            ..Default::default()
        }];
        let new = vec![Group {
            name: "a".to_string(),
            patterns: vec!["*.go".to_string()],
            ..Default::default()
        }];

        let diff = compute_config_diff(
            &test_config(old),
            &EvaluatedEnv::default(),
            &test_config(new),
            &EvaluatedEnv::default(),
        );
        assert!(diff.added.is_empty());
        assert!(diff.removed.is_empty());
        assert_eq!(diff.modified, vec!["a"]);
        assert!(diff.unchanged.is_empty());
    }

    #[test]
    fn test_compute_config_diff_modified_depends_on() {
        let old = vec![Group {
            name: "a".to_string(),
            depends_on: vec!["b".to_string()],
            ..Default::default()
        }];
        let new = vec![Group {
            name: "a".to_string(),
            depends_on: vec!["c".to_string()],
            ..Default::default()
        }];

        let diff = compute_config_diff(
            &test_config(old),
            &EvaluatedEnv::default(),
            &test_config(new),
            &EvaluatedEnv::default(),
        );
        assert!(diff.added.is_empty());
        assert!(diff.removed.is_empty());
        assert_eq!(diff.modified, vec!["a"]);
        assert!(diff.unchanged.is_empty());
    }

    #[test]
    fn test_compute_config_diff_all_operations() {
        let old = vec![
            Group {
                name: "keep".to_string(),
                ..Default::default()
            },
            Group {
                name: "remove".to_string(),
                ..Default::default()
            },
            Group {
                name: "modify".to_string(),
                patterns: vec!["old".to_string()],
                ..Default::default()
            },
        ];
        let new = vec![
            Group {
                name: "keep".to_string(),
                ..Default::default()
            },
            Group {
                name: "add".to_string(),
                ..Default::default()
            },
            Group {
                name: "modify".to_string(),
                patterns: vec!["new".to_string()],
                ..Default::default()
            },
        ];

        let diff = compute_config_diff(
            &test_config(old),
            &EvaluatedEnv::default(),
            &test_config(new),
            &EvaluatedEnv::default(),
        );
        assert_eq!(diff.added, vec!["add"]);
        assert_eq!(diff.removed, vec!["remove"]);
        assert_eq!(diff.modified, vec!["modify"]);
        assert_eq!(diff.unchanged, vec!["keep"]);
    }

    #[test]
    fn test_compute_config_diff_empty_to_groups() {
        let old: Vec<Group> = vec![];
        let new = vec![
            Group {
                name: "a".to_string(),
                ..Default::default()
            },
            Group {
                name: "b".to_string(),
                ..Default::default()
            },
        ];

        let diff = compute_config_diff(
            &test_config(old),
            &EvaluatedEnv::default(),
            &test_config(new),
            &EvaluatedEnv::default(),
        );
        assert_eq!(diff.added.len(), 2);
        assert!(diff.added.contains(&"a".to_string()));
        assert!(diff.added.contains(&"b".to_string()));
        assert!(diff.removed.is_empty());
        assert!(diff.modified.is_empty());
        assert!(diff.unchanged.is_empty());
    }

    #[test]
    fn test_compute_config_diff_groups_to_empty() {
        let old = vec![
            Group {
                name: "a".to_string(),
                ..Default::default()
            },
            Group {
                name: "b".to_string(),
                ..Default::default()
            },
        ];
        let new: Vec<Group> = vec![];

        let diff = compute_config_diff(
            &test_config(old),
            &EvaluatedEnv::default(),
            &test_config(new),
            &EvaluatedEnv::default(),
        );
        assert!(diff.added.is_empty());
        assert_eq!(diff.removed.len(), 2);
        assert!(diff.removed.contains(&"a".to_string()));
        assert!(diff.removed.contains(&"b".to_string()));
        assert!(diff.modified.is_empty());
        assert!(diff.unchanged.is_empty());
    }

    #[test]
    fn test_compute_config_diff_global_shell_change_marks_common_groups_modified() {
        let groups = vec![Group {
            name: "a".to_string(),
            ..Default::default()
        }];
        let mut old_config = test_config(groups.clone());
        let mut new_config = test_config(groups);
        old_config.settings.shell = Some("bash".to_string());
        new_config.settings.shell = Some("zsh".to_string());

        let diff = compute_config_diff(
            &old_config,
            &EvaluatedEnv::default(),
            &new_config,
            &EvaluatedEnv::default(),
        );
        assert!(diff.added.is_empty());
        assert!(diff.removed.is_empty());
        assert_eq!(diff.modified, vec!["a"]);
        assert!(diff.unchanged.is_empty());
    }

    #[test]
    fn test_compute_config_diff_task_change_marks_group_modified() {
        let old = vec![Group {
            name: "a".to_string(),
            tasks: vec![TaskCommand::new("build", "echo old")],
            ..Default::default()
        }];
        let new = vec![Group {
            name: "a".to_string(),
            tasks: vec![TaskCommand::new("build", "echo new")],
            ..Default::default()
        }];

        let diff = compute_config_diff(
            &test_config(old),
            &EvaluatedEnv::default(),
            &test_config(new),
            &EvaluatedEnv::default(),
        );
        assert_eq!(diff.modified, vec!["a"]);
        assert!(diff.unchanged.is_empty());
    }

    // =========================================================================
    // calculate_group_status_from_tasks() tests
    // =========================================================================

    #[test]
    fn test_calculate_group_status_returns_none_when_tasks_running() {
        let tasks = vec![
            ProcessState {
                name: "task1".to_string(),
                status: ProcessStatus::Success,
                ..Default::default()
            },
            ProcessState {
                name: "task2".to_string(),
                status: ProcessStatus::Running,
                ..Default::default()
            },
        ];

        let result = calculate_group_status_from_tasks(&tasks, true);
        assert!(result.is_none());
    }

    #[test]
    fn test_calculate_group_status_ready_when_all_success() {
        let tasks = vec![
            ProcessState {
                name: "task1".to_string(),
                status: ProcessStatus::Success,
                ..Default::default()
            },
            ProcessState {
                name: "task2".to_string(),
                status: ProcessStatus::Success,
                ..Default::default()
            },
        ];

        let result = calculate_group_status_from_tasks(&tasks, false);
        assert_eq!(result, Some(GroupStatus::Ready));
    }

    #[test]
    fn test_calculate_group_status_failed_when_any_failed() {
        let tasks = vec![
            ProcessState {
                name: "task1".to_string(),
                status: ProcessStatus::Success,
                ..Default::default()
            },
            ProcessState {
                name: "task2".to_string(),
                status: ProcessStatus::Failed,
                ..Default::default()
            },
        ];

        let result = calculate_group_status_from_tasks(&tasks, false);
        assert_eq!(result, Some(GroupStatus::Failed));
    }

    #[test]
    fn test_calculate_group_status_ready_with_empty_tasks() {
        let tasks: Vec<ProcessState> = vec![];

        let result = calculate_group_status_from_tasks(&tasks, false);
        assert_eq!(result, Some(GroupStatus::Ready));
    }

    #[test]
    fn test_calculate_group_status_ready_with_pending_and_success() {
        // Pending tasks don't count as failed
        let tasks = vec![
            ProcessState {
                name: "task1".to_string(),
                status: ProcessStatus::Success,
                ..Default::default()
            },
            ProcessState {
                name: "task2".to_string(),
                status: ProcessStatus::Pending,
                ..Default::default()
            },
        ];

        let result = calculate_group_status_from_tasks(&tasks, false);
        assert_eq!(result, Some(GroupStatus::Ready));
    }

    // =========================================================================
    // startup() integration tests
    // =========================================================================

    #[tokio::test]
    async fn test_startup_group_no_deps_starts_immediately() {
        let groups = vec![test_group("mygroup", &["task1"])];
        let mut engine = create_test_engine(groups);

        engine.startup().await.unwrap();

        // Group should be Running (tasks spawned)
        let group = engine.groups.get("mygroup").unwrap();
        assert_eq!(group.state.status, GroupStatus::Running);
        // Task should be running
        assert!(engine.running_tasks.contains("mygroup:task1"));
    }

    #[tokio::test]
    async fn test_startup_group_with_deps_waits() {
        // a depends on b
        let groups = vec![
            test_group("b", &["task1"]),
            test_group_with_deps("a", &["task1"], &["b"]),
        ];
        let mut engine = create_test_engine(groups);

        engine.startup().await.unwrap();

        // b should be Running (no deps)
        let group_b = engine.groups.get("b").unwrap();
        assert_eq!(group_b.state.status, GroupStatus::Running);

        // a should be Waiting (depends on b)
        let group_a = engine.groups.get("a").unwrap();
        assert_eq!(group_a.state.status, GroupStatus::Waiting);
        assert!(engine.is_waiting("a"));
    }

    #[tokio::test]
    async fn test_startup_group_no_tasks_no_services_ready() {
        // Group with no tasks and no services should be Ready immediately
        let groups = vec![Group {
            name: "empty".to_string(),
            tasks: vec![],
            patterns: vec!["*.test".to_string()],
            ..Default::default()
        }];
        let mut engine = create_test_engine(groups);

        engine.startup().await.unwrap();

        // Group should be Ready (nothing to do)
        let group = engine.groups.get("empty").unwrap();
        assert_eq!(group.state.status, GroupStatus::Ready);
    }

    #[tokio::test]
    async fn test_handle_changes_triggers_only_root_affected_groups() {
        let groups = vec![
            test_group("a", &["task1"]),
            test_group_with_deps("b", &["task1"], &["a"]),
        ];
        let mut engine = create_test_engine(groups);

        engine
            .route_changes(vec![FileEvent {
                path: PathBuf::from("changed.test"),
                kind: zaz_watch::FileEventKind::Modified,
                source: None,
            }])
            .await
            .unwrap();

        assert!(engine.running_tasks.contains("a:task1"));
        assert!(!engine.running_tasks.contains("b:task1"));
        assert_eq!(
            engine.groups.get("a").unwrap().state.status,
            GroupStatus::Running
        );
        assert_eq!(
            engine.groups.get("b").unwrap().state.status,
            GroupStatus::Pending
        );
    }

    /// Saves that arrive while a task runs queue one rerun, which expands `${zaz:files}` with
    /// every file those saves named. Catches a rerun that expands with no files, so a task such as
    /// `lint ${zaz:files}` never checks what was saved during its run, and one that keeps only
    /// the latest save.
    #[tokio::test]
    async fn test_a_queued_rerun_expands_with_the_files_that_queued_it() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let out = temp_dir.path().join("out");

        std::fs::write(
            &config_path,
            format!(
                r#"[[group]]
name = "g"
patterns = ["*.txt"]

[[group.task]]
name = "t"
command = "sleep 0.5; echo files=${{zaz:files}} >> '{out}'"
on_change_only = true
"#,
                out = out.display()
            ),
        )
        .unwrap();

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        engine.wait_for_tasks().await;

        let save = |name: &str| FileEvent {
            path: temp_dir.path().join(name),
            kind: zaz_watch::FileEventKind::Modified,
            source: None,
        };

        engine.route_changes(vec![save("a.txt")]).await.unwrap();
        engine.route_changes(vec![save("b.txt")]).await.unwrap();
        engine.route_changes(vec![save("c.txt")]).await.unwrap();
        engine.wait_for_tasks().await;

        let lines = read_trace(&out);
        engine.shutdown().await.unwrap();

        assert_eq!(lines.len(), 2, "expected one run and one rerun: {lines:?}");
        assert!(
            lines[0].contains("a.txt") && !lines[0].contains("b.txt"),
            "the first run expands with its own save: {lines:?}"
        );
        assert!(
            lines[1].contains("b.txt") && lines[1].contains("c.txt") && !lines[1].contains("a.txt"),
            "the rerun expands with every save that queued it: {lines:?}"
        );
    }

    /// One batch hands each group only the files its own patterns select, whether the group runs at
    /// once or waits for a dependency. Catches a group that is given the whole batch, where a task
    /// such as `gofmt -w ${zaz:files}` would rewrite a file its group ignores.
    #[tokio::test]
    async fn test_each_group_expands_only_the_files_it_matches() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let group = |name: &str, keys: &str| {
            format!(
                r#"[[group]]
name = "{name}"
patterns = ["*.txt"]
{keys}

[[group.task]]
name = "t"
command = "echo files=${{zaz:files}} >> '{out}'"
on_change_only = true

"#,
                out = temp_dir.path().join(name).display()
            )
        };

        std::fs::write(
            &config_path,
            [
                group("all", ""),
                group("narrow", r#"ignore = ["other/**"]"#),
                group("waits", "ignore = [\"other/**\"]\ndepends_on = [\"all\"]"),
            ]
            .concat(),
        )
        .unwrap();

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        engine.wait_for_tasks().await;

        let save = |name: &str| FileEvent {
            path: temp_dir.path().join(name),
            kind: zaz_watch::FileEventKind::Modified,
            source: None,
        };

        engine
            .route_changes(vec![save("top.txt"), save("other/out.txt")])
            .await
            .unwrap();
        engine.wait_for_tasks().await;

        let ran = |name: &str| read_trace(&temp_dir.path().join(name));
        let (all, narrow, waits) = (ran("all"), ran("narrow"), ran("waits"));
        engine.shutdown().await.unwrap();

        assert_eq!(all.len(), 1, "{all:?}");
        assert!(
            all[0].contains("top.txt") && all[0].contains("other/out.txt"),
            "{all:?}"
        );

        for lines in [narrow, waits] {
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(
                lines[0].contains("top.txt") && !lines[0].contains("other/out.txt"),
                "a group was given a file it ignores: {lines:?}"
            );
        }
    }

    #[tokio::test]
    async fn test_startup_chain_deps_execution_order() {
        // c -> b -> a (a depends on b, b depends on c)
        let groups = vec![
            test_group("c", &["task1"]),
            test_group_with_deps("b", &["task1"], &["c"]),
            test_group_with_deps("a", &["task1"], &["b"]),
        ];
        let mut engine = create_test_engine(groups);

        engine.startup().await.unwrap();

        // c should be Running (no deps)
        assert_eq!(
            engine.groups.get("c").unwrap().state.status,
            GroupStatus::Running
        );

        // b should be Waiting for c
        assert_eq!(
            engine.groups.get("b").unwrap().state.status,
            GroupStatus::Waiting
        );
        assert!(engine.waiting_for("b").unwrap().contains("c"));

        // a should be Waiting for b
        assert_eq!(
            engine.groups.get("a").unwrap().state.status,
            GroupStatus::Waiting
        );
        assert!(engine.waiting_for("a").unwrap().contains("b"));
    }

    #[tokio::test]
    async fn test_startup_diamond_deps() {
        // Diamond: a -> b,c -> d
        let groups = vec![
            test_group("d", &["task1"]),
            test_group_with_deps("b", &["task1"], &["d"]),
            test_group_with_deps("c", &["task1"], &["d"]),
            test_group_with_deps("a", &["task1"], &["b", "c"]),
        ];
        let mut engine = create_test_engine(groups);

        engine.startup().await.unwrap();

        // d should be Running (no deps)
        assert_eq!(
            engine.groups.get("d").unwrap().state.status,
            GroupStatus::Running
        );

        // b and c should be Waiting for d
        assert_eq!(
            engine.groups.get("b").unwrap().state.status,
            GroupStatus::Waiting
        );
        assert_eq!(
            engine.groups.get("c").unwrap().state.status,
            GroupStatus::Waiting
        );

        // a should be Waiting for both b and c
        assert_eq!(
            engine.groups.get("a").unwrap().state.status,
            GroupStatus::Waiting
        );
        let waiting_for_a = engine.waiting_for("a").unwrap();
        assert!(waiting_for_a.contains("b"));
        assert!(waiting_for_a.contains("c"));
    }

    #[tokio::test]
    async fn test_startup_only_on_change_only_tasks_skips_to_service() {
        // Group with no startup tasks (only on_change_only or none) should skip to service handling
        // Since TaskCommand doesn't expose on_change_only directly, we test with an empty task list
        let groups = vec![Group {
            name: "mygroup".to_string(),
            tasks: vec![], // No tasks means it goes straight to service handling
            patterns: vec!["*.test".to_string()],
            ..Default::default()
        }];
        let mut engine = create_test_engine(groups);

        engine.startup().await.unwrap();

        // Group should be Ready (no tasks, no services)
        let group = engine.groups.get("mygroup").unwrap();
        assert_eq!(group.state.status, GroupStatus::Ready);
        // No tasks should be running
        assert!(engine.running_tasks.is_empty());
    }

    #[tokio::test]
    async fn test_task_only_startup_skips_service_only_group() {
        let groups = vec![Group {
            name: "service-only".to_string(),
            tasks: vec![],
            services: vec![ServiceCommand::new("server", "sleep 1")],
            patterns: vec!["*.test".to_string()],
            ..Default::default()
        }];
        let mut engine = create_test_task_only_engine(groups);

        engine.startup().await.unwrap();

        let group = engine.groups.get("service-only").unwrap();
        assert_eq!(group.state.status, GroupStatus::Ready);
        assert!(engine.running_tasks.is_empty());
        assert!(!group.services_started);
    }

    #[tokio::test]
    async fn test_task_only_dependency_on_service_only_group_triggers_dependents() {
        let service_only = Group {
            name: "a".to_string(),
            tasks: vec![],
            services: vec![ServiceCommand::new("server", "sleep 1")],
            patterns: vec!["*.test".to_string()],
            ..Default::default()
        };
        let dependent = test_group_with_deps("b", &["task1"], &["a"]);
        let mut engine = create_test_task_only_engine(vec![service_only, dependent]);

        engine.startup().await.unwrap();

        assert_eq!(
            engine.groups.get("a").unwrap().state.status,
            GroupStatus::Ready
        );
        assert_eq!(
            engine.groups.get("b").unwrap().state.status,
            GroupStatus::Running
        );
        assert!(engine.running_tasks.contains("b:task1"));
        assert!(!engine.is_waiting("b"));
    }

    #[tokio::test]
    async fn test_startup_service_only_group_triggers_dependents() {
        let service_only = test_service_group("a", "sleep 1");
        let dependent = test_group_with_deps("b", &["task1"], &["a"]);
        let mut engine = create_test_engine(vec![service_only, dependent]);

        engine.startup().await.unwrap();

        assert_eq!(
            engine.groups.get("a").unwrap().state.status,
            GroupStatus::Ready
        );
        assert!(engine.groups.get("a").unwrap().services_started);
        assert_eq!(
            engine.groups.get("b").unwrap().state.status,
            GroupStatus::Running
        );
        assert!(engine.running_tasks.contains("b:task1"));
        assert!(!engine.is_waiting("b"));

        engine.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_startup_empty_group_triggers_dependents() {
        let empty = Group {
            name: "a".to_string(),
            tasks: vec![],
            patterns: vec!["*.test".to_string()],
            ..Default::default()
        };
        let dependent = test_group_with_deps("b", &["task1"], &["a"]);
        let mut engine = create_test_engine(vec![empty, dependent]);

        engine.startup().await.unwrap();

        assert_eq!(
            engine.groups.get("a").unwrap().state.status,
            GroupStatus::Ready
        );
        assert_eq!(
            engine.groups.get("b").unwrap().state.status,
            GroupStatus::Running
        );
        assert!(engine.running_tasks.contains("b:task1"));
        assert!(!engine.is_waiting("b"));
    }

    #[tokio::test]
    async fn test_startup_sets_service_status_running() {
        let groups = vec![test_group("mygroup", &["task1"])];
        let mut engine = create_test_engine(groups);

        assert_eq!(engine.state.status, DaemonStatus::Starting);

        engine.startup().await.unwrap();

        assert_eq!(engine.state.status, DaemonStatus::Running);
    }

    // =========================================================================
    // reach_ready() and cascade tests
    // =========================================================================

    #[tokio::test]
    async fn test_reach_ready_starts_waiting_group() {
        // b depends on a
        let groups = vec![
            test_group("a", &["task1"]),
            test_group_with_deps("b", &["task1"], &["a"]),
        ];
        let mut engine = create_test_engine(groups);

        // Simulate: a is Ready, b is Waiting for a
        // Note: mark_waiting must be called BEFORE setting a to Ready,
        // otherwise the resolver sees all deps satisfied
        engine.groups.get_mut("b").unwrap().state.status = GroupStatus::Waiting;
        engine.groups.get_mut("a").unwrap().state.status = GroupStatus::Ready;

        // Trigger dependents of a
        engine.reach_ready("a", Stopping::NONE);

        // b should no longer be waiting
        assert!(!engine.is_waiting("b"));
        // b should be Running (tasks spawned) or have tasks in running_tasks
        assert!(
            engine.groups.get("b").unwrap().state.status == GroupStatus::Running
                || engine.running_tasks.contains("b:task1")
        );
    }

    #[tokio::test]
    async fn test_reach_ready_multiple_dependents() {
        // b and c both depend on a
        let groups = vec![
            test_group("a", &["task1"]),
            test_group_with_deps("b", &["task1"], &["a"]),
            test_group_with_deps("c", &["task1"], &["a"]),
        ];
        let mut engine = create_test_engine(groups);

        // Simulate: a is Ready, b and c are Waiting for a
        // Note: mark_waiting must be called BEFORE setting a to Ready
        engine.groups.get_mut("b").unwrap().state.status = GroupStatus::Waiting;
        engine.groups.get_mut("c").unwrap().state.status = GroupStatus::Waiting;
        engine.groups.get_mut("a").unwrap().state.status = GroupStatus::Ready;

        // Trigger dependents of a
        engine.reach_ready("a", Stopping::NONE);

        // Both b and c should no longer be waiting
        assert!(!engine.is_waiting("b"));
        assert!(!engine.is_waiting("c"));
    }

    #[tokio::test]
    async fn test_reach_ready_partial_deps_satisfied() {
        // a depends on both b and c
        let groups = vec![
            test_group("b", &["task1"]),
            test_group("c", &["task1"]),
            test_group_with_deps("a", &["task1"], &["b", "c"]),
        ];
        let mut engine = create_test_engine(groups);

        // Simulate: b is Ready, c is Running, a is Waiting for both
        // Note: mark_waiting must be called BEFORE setting b to Ready
        engine.groups.get_mut("c").unwrap().state.status = GroupStatus::Running;
        engine.groups.get_mut("a").unwrap().state.status = GroupStatus::Waiting;
        engine.groups.get_mut("b").unwrap().state.status = GroupStatus::Ready;

        // Trigger dependents of b
        engine.reach_ready("b", Stopping::NONE);

        // a should still be waiting (c not ready yet)
        assert!(engine.is_waiting("a"));
        // But b should be removed from waiting set
        let waiting_for_a = engine.waiting_for("a").unwrap();
        assert!(!waiting_for_a.contains("b"));
        assert!(waiting_for_a.contains("c"));
    }

    #[tokio::test]
    async fn test_restart_all_waits_for_dependencies() {
        let groups = vec![
            test_group_with_command("a", &["task1"], "sleep 0.05"),
            test_group_with_deps_and_command("b", &["task1"], &["a"], "sleep 0.05"),
        ];
        let mut engine = create_test_engine(groups);

        engine.restart_all().await.unwrap();

        assert_eq!(
            engine.groups.get("a").unwrap().state.status,
            GroupStatus::Running
        );
        assert_eq!(
            engine.groups.get("b").unwrap().state.status,
            GroupStatus::Waiting
        );
        assert!(engine.running_tasks.contains("a:task1"));
        assert!(!engine.running_tasks.contains("b:task1"));
        assert!(engine.is_waiting("b"));

        for _ in 0..20 {
            engine.process_task_completions().await;
            if engine.running_tasks.contains("b:task1") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        assert!(engine.running_tasks.contains("b:task1"));
        assert_eq!(
            engine.groups.get("b").unwrap().state.status,
            GroupStatus::Running
        );
        assert!(!engine.is_waiting("b"));
    }

    #[tokio::test]
    async fn test_restart_all_unblocks_dependency_chain_transitively() {
        let groups = vec![
            test_group_with_command("a", &["task1"], "sleep 0.05"),
            test_group_with_deps_and_command("b", &["task1"], &["a"], "sleep 0.05"),
            test_group_with_deps_and_command("c", &["task1"], &["b"], "sleep 0.05"),
        ];
        let mut engine = create_test_engine(groups);

        engine.restart_all().await.unwrap();

        assert!(engine.running_tasks.contains("a:task1"));
        assert_eq!(
            engine.groups.get("b").unwrap().state.status,
            GroupStatus::Waiting
        );
        assert_eq!(
            engine.groups.get("c").unwrap().state.status,
            GroupStatus::Waiting
        );

        for _ in 0..30 {
            engine.process_task_completions().await;
            if engine.running_tasks.contains("b:task1") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        assert!(engine.running_tasks.contains("b:task1"));
        assert_eq!(
            engine.groups.get("c").unwrap().state.status,
            GroupStatus::Waiting
        );

        for _ in 0..30 {
            engine.process_task_completions().await;
            if engine.running_tasks.contains("c:task1") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        assert!(engine.running_tasks.contains("c:task1"));
        assert!(!engine.is_waiting("b"));
        assert!(!engine.is_waiting("c"));
    }

    #[tokio::test]
    async fn test_restart_group_skips_on_change_only_tasks() {
        let build = TaskCommand::new("build", "sleep 0.05");
        let mut changed_only = TaskCommand::new("changed-only", "sleep 0.05");
        changed_only.on_change_only = true;

        let groups = vec![test_group_with_tasks("app", vec![build, changed_only])];
        let mut engine = create_test_engine(groups);

        engine.restart_group("app").await.unwrap();

        assert!(engine.running_tasks.contains("app:build"));
        assert!(!engine.running_tasks.contains("app:changed-only"));
        assert_eq!(
            engine.groups.get("app").unwrap().state.tasks[0].status,
            ProcessStatus::Running
        );
        assert_eq!(
            engine.groups.get("app").unwrap().state.tasks[1].status,
            ProcessStatus::Pending
        );
    }

    #[tokio::test]
    async fn test_restart_group_service_only_uses_shared_execution_and_restarts_dependents() {
        // The dependent restarts from the release pass, on the first tick.
        let groups = vec![
            test_service_group("a", "sleep 1"),
            test_group_with_deps_and_command("b", &["task1"], &["a"], "sleep 0.05"),
        ];
        let mut engine = create_test_engine(groups);

        engine.groups.get_mut("a").unwrap().services_started = true;
        engine.groups.get_mut("a").unwrap().state.status = GroupStatus::Ready;
        engine.groups.get_mut("b").unwrap().state.status = GroupStatus::Ready;
        engine.groups.get_mut("a").unwrap().reached_ready = true;
        engine.groups.get_mut("b").unwrap().reached_ready = true;

        engine.restart_group("a").await.unwrap();
        engine.check_services().await.unwrap();

        assert!(engine.groups.get("a").unwrap().services_started);
        assert_eq!(
            engine.groups.get("a").unwrap().state.status,
            GroupStatus::Ready
        );
        assert_eq!(
            engine.groups.get("a").unwrap().state.services[0].status,
            ProcessStatus::Running
        );
        assert!(engine.running_tasks.contains("b:task1"));

        // Avoid leaking the started service process from the test.
        engine.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_cascade_skip_propagates_failure() {
        // c -> b -> a
        let groups = vec![
            test_group("c", &["task1"]),
            test_group_with_deps("b", &["task1"], &["c"]),
            test_group_with_deps("a", &["task1"], &["b"]),
        ];
        let mut engine = create_test_engine(groups);

        // Simulate: b is waiting for c, a is waiting for b
        engine.groups.get_mut("b").unwrap().state.status = GroupStatus::Waiting;
        engine.groups.get_mut("a").unwrap().state.status = GroupStatus::Waiting;

        // c fails - cascade skip
        engine.cascade_skip("c", Stopping::NONE);

        // c should be Skipped
        assert_eq!(
            engine.groups.get("c").unwrap().state.status,
            GroupStatus::Skipped
        );
        // b should be Skipped (was waiting for c)
        assert_eq!(
            engine.groups.get("b").unwrap().state.status,
            GroupStatus::Skipped
        );
        // a should be Skipped (was waiting for b)
        assert_eq!(
            engine.groups.get("a").unwrap().state.status,
            GroupStatus::Skipped
        );
    }

    #[tokio::test]
    async fn test_cascade_skip_diamond_pattern() {
        // Diamond: a -> b,c -> d
        let groups = vec![
            test_group("d", &["task1"]),
            test_group_with_deps("b", &["task1"], &["d"]),
            test_group_with_deps("c", &["task1"], &["d"]),
            test_group_with_deps("a", &["task1"], &["b", "c"]),
        ];
        let mut engine = create_test_engine(groups);

        // Simulate: b,c waiting for d; a waiting for b,c
        engine.groups.get_mut("b").unwrap().state.status = GroupStatus::Waiting;
        engine.groups.get_mut("c").unwrap().state.status = GroupStatus::Waiting;
        engine.groups.get_mut("a").unwrap().state.status = GroupStatus::Waiting;

        // d fails - cascade skip
        engine.cascade_skip("d", Stopping::NONE);

        // All should be Skipped
        assert_eq!(
            engine.groups.get("d").unwrap().state.status,
            GroupStatus::Skipped
        );
        assert_eq!(
            engine.groups.get("b").unwrap().state.status,
            GroupStatus::Skipped
        );
        assert_eq!(
            engine.groups.get("c").unwrap().state.status,
            GroupStatus::Skipped
        );
        assert_eq!(
            engine.groups.get("a").unwrap().state.status,
            GroupStatus::Skipped
        );
    }

    #[tokio::test]
    async fn test_cascade_skip_not_waiting_groups_unaffected() {
        // b depends on a, but b is not waiting (already running)
        let groups = vec![
            test_group("a", &["task1"]),
            test_group_with_deps("b", &["task1"], &["a"]),
        ];
        let mut engine = create_test_engine(groups);

        // b is Running, not Waiting (not marked as waiting in resolver)
        engine.groups.get_mut("b").unwrap().state.status = GroupStatus::Running;

        // a fails
        engine.cascade_skip("a", Stopping::NONE);

        // a should be Skipped
        assert_eq!(
            engine.groups.get("a").unwrap().state.status,
            GroupStatus::Skipped
        );
        // b should still be Running (not affected because not waiting)
        assert_eq!(
            engine.groups.get("b").unwrap().state.status,
            GroupStatus::Running
        );
    }

    // =========================================================================
    // Full flow integration tests
    // =========================================================================

    #[tokio::test]
    async fn test_full_startup_completion_flow() {
        // Simple flow: a depends on b, both complete successfully
        let groups = vec![
            test_group("b", &["task1"]),
            test_group_with_deps("a", &["task1"], &["b"]),
        ];
        let mut engine = create_test_engine(groups);

        // Start up
        engine.startup().await.unwrap();

        // b running, a waiting
        assert_eq!(
            engine.groups.get("b").unwrap().state.status,
            GroupStatus::Running
        );
        assert_eq!(
            engine.groups.get("a").unwrap().state.status,
            GroupStatus::Waiting
        );

        // b's task completes
        let completion = task_completion("b", "task1", true);
        engine.task_completion_tx.send(completion).await.unwrap();
        engine.process_task_completions().await;

        // b should be Ready, a should be Running
        assert_eq!(
            engine.groups.get("b").unwrap().state.status,
            GroupStatus::Ready
        );
        // a should no longer be waiting and should be running
        assert!(!engine.is_waiting("a"));
        assert!(
            engine.groups.get("a").unwrap().state.status == GroupStatus::Running
                || engine.running_tasks.contains("a:task1")
        );
    }

    #[tokio::test]
    async fn test_full_startup_failure_cascade_flow() {
        // a depends on b, b fails
        let groups = vec![
            test_group("b", &["task1"]),
            test_group_with_deps("a", &["task1"], &["b"]),
        ];
        let mut engine = create_test_engine(groups);

        // Start up
        engine.startup().await.unwrap();

        // b's task fails
        let completion = task_completion("b", "task1", false);
        engine.task_completion_tx.send(completion).await.unwrap();
        engine.process_task_completions().await;

        // b should be Failed or Skipped
        assert!(
            engine.groups.get("b").unwrap().state.status == GroupStatus::Failed
                || engine.groups.get("b").unwrap().state.status == GroupStatus::Skipped
        );

        // a should be Skipped
        assert_eq!(
            engine.groups.get("a").unwrap().state.status,
            GroupStatus::Skipped
        );
    }

    #[test]
    fn test_rebuild_groups_preserves_unchanged_runtime_state() {
        let unchanged = test_service_group("keep", "sleep 30");
        let modified = test_group("change", &["task1"]);
        let mut engine = create_test_engine(vec![unchanged.clone(), modified.clone()]);

        {
            let keep = engine.groups.get_mut("keep").unwrap();
            keep.services_started = true;
            keep.state.status = GroupStatus::Ready;
            keep.state.services[0].status = ProcessStatus::Running;
            keep.state.services[0].pid = Some(4242);
            keep.pending_starts[0] = Some(PendingStart {
                id: 1,
                plan: 1,
                generation: keep.generation,
                cause: starts::StartCause::Crash,
                trigger: TriggerKind::CrashRestart,
                delay: Duration::ZERO,
                phase: StartPhase::Delayed {
                    due: Instant::now() + Duration::from_secs(5),
                },
                told: None,
            });
        }

        let mut updated_modified = modified.clone();
        updated_modified.patterns = vec!["*.rs".to_string()];
        let new_config = test_config(vec![unchanged, updated_modified]);
        let diff = compute_config_diff(
            &engine.config,
            &engine.evaluated,
            &new_config,
            &engine.evaluated,
        );

        let staged = engine.stage_groups(&new_config, &engine.evaluated).unwrap();
        engine.config = new_config;
        engine.commit_groups(staged, &diff);

        let keep = engine.groups.get("keep").unwrap();
        assert!(keep.services_started);
        assert_eq!(keep.state.status, GroupStatus::Ready);
        assert_eq!(keep.state.services[0].status, ProcessStatus::Running);
        assert_eq!(keep.state.services[0].pid, Some(4242));
        assert!(keep.pending_starts[0].is_some());

        let change = engine.groups.get("change").unwrap();
        assert!(!change.services_started);
        assert_eq!(change.state.status, GroupStatus::Pending);
        assert!(change.pending_starts.is_empty());
    }

    #[tokio::test]
    async fn test_an_engine_with_no_groups_polls_and_checks_services() {
        let mut engine = create_test_engine(Vec::new());

        engine.startup().await.unwrap();
        assert!(!engine.poll().await.unwrap());
        engine.check_services().await.unwrap();
        engine.shutdown().await.unwrap();

        assert!(engine.state().groups.is_empty());
    }

    #[tokio::test]
    async fn test_reload_with_a_dependency_cycle_stops_nothing() {
        let mut engine = create_test_engine(vec![test_service_group("keep", "sleep 30")]);
        engine.startup().await.unwrap();
        assert!(engine.groups["keep"].services[0].is_running());

        let cyclic = test_config(vec![
            test_group_with_deps("a", &["t"], &["b"]),
            test_group_with_deps("b", &["t"], &["a"]),
        ]);
        let result = engine
            .apply_prepared(Prepared {
                config: cyclic,
                evaluated: EvaluatedEnv::default(),
            })
            .await;

        match result {
            ReloadResult::Failed(message) => assert!(message.contains("dependency error")),
            other => panic!("expected the reload to fail, got {other:?}"),
        }
        assert!(engine.groups["keep"].services[0].is_running());
        assert!(engine.groups.contains_key("keep"));

        engine.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_reload_leaves_a_held_group_to_its_held_batch() {
        let mut engine = create_test_engine(vec![
            test_group_with_command("held", &["t"], "echo old"),
            test_group_with_command("free", &["t"], "echo old"),
        ]);
        engine.hold_batch_for_test("held");
        let evaluated = engine.evaluated.clone();

        let result = engine
            .apply_prepared(Prepared {
                config: test_config(vec![
                    test_group_with_command("held", &["t"], "echo new"),
                    test_group_with_command("free", &["t"], "echo new"),
                ]),
                evaluated,
            })
            .await;

        assert!(matches!(result, ReloadResult::Success { .. }), "{result:?}");
        assert!(engine.suppress_task_completion_cascade.contains("free"));
        assert!(!engine.suppress_task_completion_cascade.contains("held"));
        assert_eq!(engine.held_count(), 1);
    }

    #[tokio::test]
    async fn test_release_runs_a_reload_skipped_group_by_the_context_its_paths_allow() {
        let mut engine = create_test_engine(vec![
            test_group_with_command("keeps", &["t"], "echo old"),
            test_group_with_command("loses", &["t"], "echo old"),
        ]);
        let events = vec![FileEvent {
            path: PathBuf::from("changed.test"),
            kind: zaz_watch::FileEventKind::Modified,
            source: None,
        }];
        engine.stale_groups.insert("keeps".to_string());
        engine.stale_groups.insert("loses".to_string());
        engine.held.push(HeldBatch {
            events,
            groups: vec!["keeps".to_string(), "loses".to_string()],
        });
        let evaluated = engine.evaluated.clone();

        let mut loses = test_group_with_command("loses", &["t"], "echo new");
        loses.patterns = vec!["*.other".to_string()];
        let result = engine
            .apply_prepared(Prepared {
                config: test_config(vec![
                    test_group_with_command("keeps", &["t"], "echo new"),
                    loses,
                ]),
                evaluated,
            })
            .await;
        assert!(matches!(result, ReloadResult::Success { .. }), "{result:?}");
        assert!(engine.groups["keeps"].left_to_batch);
        assert!(engine.groups["loses"].left_to_batch);
        assert!(engine.running_tasks.is_empty());

        engine.release_held().await;

        assert!(!engine.groups["keeps"].left_to_batch);
        assert!(!engine.groups["loses"].left_to_batch);
        assert!(engine.running_tasks.contains("keeps:t"));
        assert!(engine.running_tasks.contains("loses:t"));
        assert!(!engine.suppress_task_completion_cascade.contains("keeps"));
        assert!(engine.suppress_task_completion_cascade.contains("loses"));
    }

    #[tokio::test]
    async fn test_reload_with_a_bad_pattern_stops_nothing() {
        let mut engine = create_test_engine(vec![test_service_group("keep", "sleep 30")]);
        engine.startup().await.unwrap();
        assert!(engine.groups["keep"].services[0].is_running());

        let mut broken = test_service_group("other", "sleep 30");
        broken.patterns = vec!["[".to_string()];

        let result = engine
            .apply_prepared(Prepared {
                config: test_config(vec![broken]),
                evaluated: EvaluatedEnv::default(),
            })
            .await;

        match result {
            ReloadResult::Failed(message) => assert!(message.contains("rebuild error")),
            other => panic!("expected the reload to fail, got {other:?}"),
        }
        assert!(engine.groups["keep"].services[0].is_running());
        assert!(!engine.groups.contains_key("other"));

        engine.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_reload_config_executes_only_diffed_groups_via_shared_path() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let source_log = temp_dir.path().join("source.log");
        let dependent_log = temp_dir.path().join("dependent.log");
        let changed_log = temp_dir.path().join("changed.log");

        let initial_config = format!(
            r#"
[[group]]
name = "server"
patterns = ["server.txt"]

[[group.service]]
name = "server"
command = "sleep 30"

[[group]]
name = "source"
patterns = ["source.txt"]

[[group.task]]
name = "source"
command = "printf source >> '{source_log}'"

[[group]]
name = "dependent"
patterns = ["dependent.txt"]
depends_on = ["source"]

[[group.task]]
name = "dependent"
command = "printf dependent >> '{dependent_log}'"
"#,
            source_log = source_log.display(),
            dependent_log = dependent_log.display(),
        );
        std::fs::write(&config_path, initial_config).unwrap();

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);

        let original_pid = engine.groups["server"].state.services[0].pid.unwrap();
        assert_eq!(std::fs::read_to_string(&source_log).unwrap(), "source");
        assert_eq!(
            std::fs::read_to_string(&dependent_log).unwrap(),
            "dependent"
        );

        let updated_config = format!(
            r#"
[[group]]
name = "server"
patterns = ["server.txt"]

[[group.service]]
name = "server"
command = "sleep 30"

[[group]]
name = "source"
patterns = ["source-changed.txt"]

[[group.task]]
name = "source"
command = "printf source >> '{source_log}'"

[[group]]
name = "dependent"
patterns = ["dependent.txt"]
depends_on = ["source"]

[[group.task]]
name = "dependent"
command = "printf dependent >> '{dependent_log}'"

[[group]]
name = "changed"
patterns = ["changed.txt"]

[[group.task]]
name = "startup"
command = "printf startup >> '{changed_log}'"

[[group.task]]
name = "watch-only"
command = "printf watch >> '{changed_log}'"
on_change_only = true

[[group]]
name = "new-service"
patterns = ["new-service.txt"]

[[group.service]]
name = "new-service"
command = "sleep 30"
"#,
            source_log = source_log.display(),
            dependent_log = dependent_log.display(),
            changed_log = changed_log.display(),
        );
        std::fs::write(&config_path, updated_config).unwrap();

        let result = engine.reload_config().await;
        match result {
            ReloadResult::Success {
                added,
                removed,
                modified,
            } => {
                assert_eq!(added.len(), 2);
                assert!(added.contains(&"changed".to_string()));
                assert!(added.contains(&"new-service".to_string()));
                assert!(removed.is_empty());
                assert_eq!(modified, vec!["source"]);
            }
            other => panic!("expected reload success, got {:?}", other),
        }

        assert!(engine.wait_for_tasks().await);

        let reloaded_pid = engine.groups["server"].state.services[0].pid.unwrap();
        assert_eq!(reloaded_pid, original_pid);
        assert_eq!(
            std::fs::read_to_string(&source_log).unwrap(),
            "sourcesource"
        );
        assert_eq!(
            std::fs::read_to_string(&dependent_log).unwrap(),
            "dependent"
        );
        assert_eq!(std::fs::read_to_string(&changed_log).unwrap(), "startup");
        assert!(engine.groups["new-service"].state.services[0].pid.is_some());

        engine.shutdown().await.unwrap();
    }

    // =========================================================================
    // Restarting dependents tests
    // =========================================================================

    #[tokio::test]
    async fn test_dependency_resolver_returns_dependents() {
        // b depends on a - when a restarts, b should restart
        let groups = vec![
            test_group("a", &["task1"]),
            test_group_with_deps("b", &["task1"], &["a"]),
        ];
        let engine = create_test_engine(groups);

        // Verify the resolver returns b as a dependent of a
        let dependents = engine.dependency_resolver.get_dependents("a");
        assert_eq!(dependents, vec!["b".to_string()]);

        // Verify the forward dependency is also correct
        let deps = engine.dependency_resolver.get_dependencies("b");
        assert_eq!(deps, vec!["a".to_string()]);
    }

    #[tokio::test]
    async fn test_dependency_resolver_chain_dependents() {
        // c depends on b, b depends on a
        // When a restarts, both b and c should be affected
        let groups = vec![
            test_group("a", &["task1"]),
            test_group_with_deps("b", &["task1"], &["a"]),
            test_group_with_deps("c", &["task1"], &["b"]),
        ];
        let engine = create_test_engine(groups);

        // a's immediate dependents should be just b
        let dependents_of_a = engine.dependency_resolver.get_dependents("a");
        assert_eq!(dependents_of_a, vec!["b".to_string()]);

        // b's immediate dependents should be just c
        let dependents_of_b = engine.dependency_resolver.get_dependents("b");
        assert_eq!(dependents_of_b, vec!["c".to_string()]);
    }

    #[tokio::test]
    async fn test_service_command_expands_user_variables() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let output_path = temp_dir.path().join("service-out");

        // The service writes the expanded value of `${sentinel}` to a file.
        // If expansion is broken, the shell sees an unset variable and the file
        // is empty. `no_pty` is required for environments where openpty is
        // disallowed.
        let config = format!(
            r#"
[variables]
sentinel = "expansion-worked"

[[group]]
name = "writer"
patterns = ["*.never-matches"]

[[group.service]]
name = "writer"
command = "printf '${{sentinel}}' > '{output}'; sleep 30"
no_pty = true
"#,
            output = output_path.display(),
        );
        std::fs::write(&config_path, config).unwrap();

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);

        // The shell's printf races with the test; poll until non-empty.
        let mut contents = String::new();
        for _ in 0..200 {
            if let Ok(read) = std::fs::read_to_string(&output_path) {
                if !read.is_empty() {
                    contents = read;
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }

        engine.shutdown().await.unwrap();

        assert_eq!(
            contents, "expansion-worked",
            "service command was not expanded; file contained {:?}",
            contents
        );
    }

    /// A service without a PTY writes to two pipes. Catches an engine that leaves them unread,
    /// which loses the output and blocks the service once a pipe's buffer fills. The 20000
    /// lines are about 109 KB, which blocked the service before its pipes were read.
    #[tokio::test]
    async fn test_a_service_without_a_pty_has_both_pipes_read_into_the_logs() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let marker_path = temp_dir.path().join("done.marker");

        let config = format!(
            r#"
[[group]]
name = "app"
patterns = ["*.never-matches"]

[[group.service]]
name = "svc"
command = "seq 1 20000; echo oops >&2; touch '{marker}'; sleep 30"
no_pty = true
"#,
            marker = marker_path.display(),
        );
        std::fs::write(&config_path, config).unwrap();

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);

        let kind_of = |engine: &Engine, content: &str| {
            engine
                .get_logs("svc", None)
                .unwrap()
                .into_iter()
                .find(|line| line.content == content)
                .map(|line| line.output_kind)
        };

        // The readers hand lines to a bounded channel, so the test drains it as the daemon's
        // loop does.
        let mut finished = false;
        for _ in 0..400 {
            engine.process_incoming_logs().unwrap();

            if marker_path.exists()
                && kind_of(&engine, "20000").is_some()
                && kind_of(&engine, "oops").is_some()
            {
                finished = true;
                break;
            }

            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }

        let wrote_everything = marker_path.exists();
        let last_stdout = kind_of(&engine, "20000");
        let stderr = kind_of(&engine, "oops");
        engine.shutdown().await.unwrap();

        assert!(
            wrote_everything,
            "the service never got past its output, so a pipe filled and blocked it"
        );
        assert!(finished, "the service's last lines never reached the logs");
        assert_eq!(last_stdout, Some(OutputKind::Stdout));
        assert_eq!(stderr, Some(OutputKind::Stderr));
    }

    /// Write a config whose service traces its own spawn and whose hook traces itself.
    ///
    /// `no_pty` is required for environments where openpty is disallowed, and the pattern
    /// never matches so the only trigger under test is the one the test drives.
    fn write_hook_trace_config(
        config_path: &Path,
        trace_path: &Path,
        command_tail: &str,
        cleanup_command: &str,
        extra_service_fields: &str,
    ) {
        let config = format!(
            r#"
[[group]]
name = "hooked"
patterns = ["*.never-matches"]

[[group.service]]
name = "hooked"
command = "echo start >> '{trace}'{tail}"
cleanup_command = "{cleanup}"
no_pty = true
{extra}
"#,
            trace = trace_path.display(),
            tail = command_tail,
            cleanup = cleanup_command,
            extra = extra_service_fields,
        );
        std::fs::write(config_path, config).unwrap();
    }

    #[tokio::test]
    async fn test_cleanup_command_runs_before_initial_start() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let trace_path = temp_dir.path().join("trace");

        write_hook_trace_config(
            &config_path,
            &trace_path,
            "; sleep 30",
            &format!("echo cleanup >> '{}'; echo swept", trace_path.display()),
            "",
        );

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);

        let trace = pump_until_trace(&mut engine, &trace_path, 2).await;
        engine.process_incoming_logs().unwrap();
        let logs: Vec<String> = engine
            .get_logs("hooked", None)
            .unwrap()
            .into_iter()
            .map(|line| line.content)
            .collect();
        engine.shutdown().await.unwrap();

        assert_eq!(
            trace,
            vec!["cleanup".to_string(), "start".to_string()],
            "cleanup_command did not run before the initial spawn"
        );

        assert!(
            logs.iter().any(|line| line.starts_with("cleanup: echo")),
            "cleanup header missing from logs: {:?}",
            logs
        );
        assert!(
            logs.iter().any(|line| line == "swept"),
            "cleanup output missing from logs: {:?}",
            logs
        );
        assert!(
            logs.iter()
                .any(|line| line.starts_with("cleanup completed in")),
            "cleanup footer missing from logs: {:?}",
            logs
        );
    }

    #[tokio::test]
    async fn test_cleanup_command_runs_before_every_restart() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let trace_path = temp_dir.path().join("trace");

        // The service exits as soon as it has traced itself, so the backoff restart path
        // drives the second spawn.
        write_hook_trace_config(
            &config_path,
            &trace_path,
            "",
            &format!("echo cleanup >> '{}'", trace_path.display()),
            "",
        );

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();

        let mut trace = Vec::new();
        for _ in 0..200 {
            engine.check_services().await.unwrap();
            trace = read_trace(&trace_path);
            if trace.len() >= 4 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        engine.shutdown().await.unwrap();

        assert!(
            trace.len() >= 4,
            "service did not spawn twice; trace was {:?}",
            trace
        );
        assert_eq!(
            trace[..4],
            ["cleanup", "start", "cleanup", "start"],
            "cleanup_command did not run before the restart spawn"
        );
    }

    #[tokio::test]
    async fn test_failing_cleanup_command_still_starts_service() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let trace_path = temp_dir.path().join("trace");

        write_hook_trace_config(
            &config_path,
            &trace_path,
            "; sleep 30",
            &format!("echo cleanup >> '{}'; exit 3", trace_path.display()),
            "",
        );

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();

        let trace = pump_until_trace(&mut engine, &trace_path, 2).await;
        engine.process_incoming_logs().unwrap();
        let logs: Vec<String> = engine
            .get_logs("hooked", None)
            .unwrap()
            .into_iter()
            .map(|line| line.content)
            .collect();
        let status = engine.groups.get("hooked").unwrap().state.services[0].status;
        engine.shutdown().await.unwrap();

        assert_eq!(trace, vec!["cleanup".to_string(), "start".to_string()]);
        assert_eq!(status, ProcessStatus::Running);
        assert!(
            logs.iter()
                .any(|line| line == "cleanup failed: process exited with status 3"),
            "nonzero cleanup exit was not reported: {:?}",
            logs
        );
    }

    #[tokio::test]
    async fn test_unexpandable_cleanup_command_still_starts_service() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let trace_path = temp_dir.path().join("trace");

        // An unclosed `${` loads, since only undefined names are rejected at load, so the hook
        // can only fail at spawn time.
        write_hook_trace_config(
            &config_path,
            &trace_path,
            "; sleep 30",
            &format!("echo cleanup-${{missing >> '{}'", trace_path.display()),
            "",
        );

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();

        let trace = wait_for_trace(&trace_path, 1).await;
        engine.process_incoming_logs().unwrap();
        let logs: Vec<String> = engine
            .get_logs("hooked", None)
            .unwrap()
            .into_iter()
            .map(|line| line.content)
            .collect();
        engine.shutdown().await.unwrap();

        assert_eq!(
            trace,
            vec!["start".to_string()],
            "the hook must not run when its own expansion failed"
        );
        assert!(
            logs.iter()
                .any(|line| line.starts_with("cleanup skipped: malformed variable syntax")),
            "expansion failure was not reported: {:?}",
            logs
        );
    }

    #[tokio::test]
    async fn test_silence_stores_and_marks_cleanup_output_but_not_lifecycle_lines() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let trace_path = temp_dir.path().join("trace");

        write_hook_trace_config(
            &config_path,
            &trace_path,
            "; sleep 30",
            &format!(
                "echo cleanup >> '{}'; echo swept; echo griped >&2",
                trace_path.display()
            ),
            r#"silence = "all""#,
        );

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();

        let trace = pump_until_trace(&mut engine, &trace_path, 2).await;
        engine.process_incoming_logs().unwrap();
        let logs = engine.get_logs("hooked", None).unwrap();
        engine.shutdown().await.unwrap();

        assert_eq!(trace, vec!["cleanup".to_string(), "start".to_string()]);
        for output in ["swept", "griped"] {
            let line = logs
                .iter()
                .find(|line| line.content == output)
                .unwrap_or_else(|| panic!("silenced hook output {output:?} was not stored"));
            assert!(line.silenced, "{output:?} must be marked");
        }

        let header = logs
            .iter()
            .find(|line| line.content.starts_with("cleanup: "))
            .expect("the hook's header is stored");
        let footer = logs
            .iter()
            .find(|line| line.content.starts_with("cleanup completed in"))
            .expect("the hook's footer is stored");
        assert!(!header.silenced && !footer.silenced);
        assert!(logs
            .iter()
            .filter(|line| line.source == crate::LogSource::Daemon)
            .all(|line| !line.silenced));
    }

    /// Write a config whose service ignores SIGTERM and traces every spawn.
    ///
    /// The service touches `ready_path` once its trap is installed. Signalling before that
    /// marker appears races the shell's own startup, where SIGTERM's default disposition
    /// kills it outright and the escalation never gets exercised.
    fn write_stubborn_service_config(
        config_path: &Path,
        trace_path: &Path,
        ready_path: &Path,
        stop_timeout: &str,
    ) {
        let config = format!(
            r#"
[[group]]
name = "stubborn"
patterns = ["*.never-matches"]

[[group.service]]
name = "stubborn"
command = "trap '' TERM; echo start >> '{trace}'; : > '{ready}'; while true; do sleep 1; done"
no_pty = true
stop_timeout = "{timeout}"
"#,
            trace = trace_path.display(),
            ready = ready_path.display(),
            timeout = stop_timeout,
        );
        std::fs::write(config_path, config).unwrap();
    }

    /// An engine whose process groups are force killed when the test lets go of it.
    ///
    /// A test that fails before its `shutdown` drops the engine with its services still
    /// running. One that ignores SIGTERM would then loop on after the test run is over.
    /// After a clean shutdown nothing is left to kill, and the drop does nothing.
    pub(super) struct KillOnDrop(pub(super) Engine);

    impl std::ops::Deref for KillOnDrop {
        type Target = Engine;

        fn deref(&self) -> &Engine {
            &self.0
        }
    }

    impl std::ops::DerefMut for KillOnDrop {
        fn deref_mut(&mut self) -> &mut Engine {
            &mut self.0
        }
    }

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let leftover = GroupRegistry::new();
            let _tracked: Vec<_> = self
                .0
                .ledger
                .live_groups()
                .iter()
                .map(|group| leftover.track(group.pgid))
                .collect();

            leftover.kill();
        }
    }

    /// Build an engine from a config file. The guard kills what the test left running, however it
    /// ends.
    pub(super) fn guarded_engine(config_path: &Path) -> KillOnDrop {
        KillOnDrop(Engine::new(config_path).unwrap())
    }

    /// Poll until the stubborn service has installed its SIGTERM trap.
    async fn wait_until_trapping(ready_path: &Path) {
        for _ in 0..200 {
            if ready_path.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        panic!("service never installed its SIGTERM trap");
    }

    /// Two services of one group, where one stops at once and the other ignores SIGTERM until its
    /// stop timeout.
    fn write_mixed_stop_config(paths: &HookPaths) {
        let config = format!(
            r#"
[[group]]
name = "g"
patterns = ["*.never-matches"]

[[group.service]]
name = "quick"
command = "sleep 60"
no_pty = true

[[group.service]]
name = "stubborn"
command = "trap '' TERM; : > '{ready}'; while true; do sleep 1; done"
no_pty = true
stop_timeout = "2s"
"#,
            ready = paths.ready.display(),
        );
        std::fs::write(&paths.config, config).unwrap();
    }

    /// Status during a reload's stop wait follows the stops. A stopped service reads `Pending`
    /// with no pid and a finish, and one still holding the wait reads `Running` with no finish.
    /// Catches a stop wait that publishes nothing, which leaves status frozen until the apply
    /// returns, and a finish stamped when the stop is sent instead of when the exit is seen.
    #[tokio::test]
    async fn status_during_a_reload_follows_each_stop_as_it_finishes() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let paths = hook_paths(temp_dir.path());
        write_mixed_stop_config(&paths);

        let mut engine = guarded_engine(&paths.config);
        engine.set_clock(ManualClock::at(7_000));
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        wait_until_trapping(&paths.ready).await;

        let mut config = engine.config.clone();
        config.groups[0].patterns = vec!["*.changed".to_string()];
        config.groups[0].services = vec![
            ServiceCommand::new("quick", "sleep 60"),
            ServiceCommand::new("stubborn", "sleep 60"),
        ];
        let evaluated = engine.evaluated.clone();

        let mut state = engine.busy_snapshot().state;
        let observer = async {
            loop {
                state.changed().await.unwrap();

                let group = state.borrow_and_update().groups["g"].clone();
                let quick = &group.services[0];
                let stubborn = &group.services[1];

                if quick.status == ProcessStatus::Pending
                    && quick.pid.is_none()
                    && stubborn.status == ProcessStatus::Running
                    && stubborn.pid.is_some()
                {
                    return group;
                }
            }
        };
        let observed = async {
            tokio::time::timeout(Duration::from_secs(10), observer)
                .await
                .expect("status never showed the stop in progress")
        };

        let (result, group) = tokio::join!(
            engine.apply_prepared(Prepared { config, evaluated }),
            observed
        );
        assert!(matches!(result, ReloadResult::Success { .. }), "{result:?}");

        let quick = &group.services[0];
        assert_eq!(quick.last_finished_at, at(7_000));
        assert_eq!(quick.exit_code, None);
        assert_eq!(quick.duration_ms, None);

        let stubborn = &group.services[1];
        assert_eq!(
            stubborn.last_finished_at, None,
            "the finish waits for the exit"
        );

        engine.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_restart_escalates_to_sigkill_when_the_stop_signal_is_ignored() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let trace_path = temp_dir.path().join("trace");
        let ready_path = temp_dir.path().join("trapping");

        write_stubborn_service_config(&config_path, &trace_path, &ready_path, "200ms");

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        wait_until_trapping(&ready_path).await;

        engine
            .restart_process("stubborn", "stubborn")
            .await
            .unwrap();

        let mut trace = Vec::new();
        for _ in 0..200 {
            engine.check_services().await.unwrap();
            trace = read_trace(&trace_path);
            if trace.len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        engine.process_incoming_logs().unwrap();
        let logs: Vec<String> = engine
            .get_logs("stubborn", None)
            .unwrap()
            .into_iter()
            .map(|line| line.content)
            .collect();
        engine.shutdown().await.unwrap();

        assert_eq!(
            trace.len(),
            2,
            "service that ignores SIGTERM never respawned; trace was {:?}",
            trace
        );
        assert!(
            logs.iter()
                .any(|line| line.starts_with("stop timeout expired after")),
            "escalation was not reported to the operator: {:?}",
            logs
        );
    }

    /// The stop budget covers the slowest service. Catches a budget that a caller would kill
    /// the daemon inside of, before the stop timeout has escalated.
    #[test]
    fn test_stop_budget_covers_the_longest_stop_timeout() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        std::fs::write(
            &config_path,
            r#"
[[group]]
name = "app"
patterns = ["*.never-matches"]

[[group.service]]
name = "quick"
command = "sleep 60"
stop_timeout = "200ms"

[[group.service]]
name = "slow"
command = "sleep 60"
stop_timeout = "45s"
"#,
        )
        .unwrap();

        let engine = guarded_engine(&config_path);

        assert_eq!(engine.stop_budget(), Duration::from_secs(52));
    }

    /// The stop budget covers a kill hook's own window. Catches a budget that a supervisor
    /// would reap the member inside of, while its kill hook is still working.
    #[test]
    fn test_stop_budget_covers_the_kill_timeout_of_a_kill_command() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        std::fs::write(
            &config_path,
            r#"
[[group]]
name = "app"
patterns = ["*.never-matches"]

[[group.service]]
name = "signalled"
command = "sleep 60"
stop_timeout = "20s"

[[group.service]]
name = "hooked"
command = "sleep 60"
stop_timeout = "5s"
kill_command = "true"
kill_timeout = "30s"

[[group.service]]
name = "defaulted"
command = "sleep 60"
stop_timeout = "1s"
kill_command = "true"
"#,
        )
        .unwrap();

        let engine = guarded_engine(&config_path);

        assert_eq!(engine.stop_budget(), Duration::from_secs(42));
    }

    /// With no service to wait on, the budget still covers a task that ignores SIGTERM.
    #[test]
    fn test_stop_budget_covers_the_task_grace_period() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        write_long_task_config(&config_path, &temp_dir.path().join("pid"), "true");

        let engine = guarded_engine(&config_path);

        assert_eq!(engine.stop_budget(), Duration::from_secs(9));
    }

    #[tokio::test]
    async fn test_shutdown_honors_a_service_stop_timeout() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let trace_path = temp_dir.path().join("trace");
        let ready_path = temp_dir.path().join("trapping");

        write_stubborn_service_config(&config_path, &trace_path, &ready_path, "200ms");

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        wait_until_trapping(&ready_path).await;

        let started = Instant::now();
        engine.shutdown().await.unwrap();
        let elapsed = started.elapsed();

        assert!(
            elapsed >= Duration::from_millis(200),
            "shutdown killed the service before its stop_timeout elapsed, taking {:?}",
            elapsed
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "shutdown fell back to the fixed grace period instead of the service's own \
             stop_timeout, taking {:?}",
            elapsed
        );
    }

    /// Catches a task that prints without pause having none of its output reach the log until it
    /// ends, while the lines queue up in memory.
    #[tokio::test]
    async fn output_reaches_the_log_while_a_task_prints_without_pause() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let pid_path = temp_dir.path().join("pid");
        write_long_task_config(&config_path, &pid_path, "echo $$ > '{pid}'; exec yes");

        // Silenced, so the flood is not echoed into the test run's own output.
        let config = std::fs::read_to_string(&config_path).unwrap();
        std::fs::write(&config_path, config + "silence = \"all\"\n").unwrap();

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        wait_for_task_group(&pid_path).await;

        let mut logged = false;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            engine.drain_task_logs();
            let lines = engine.get_logs("slow", None).unwrap();
            logged = lines.iter().any(|line| line.content == "y");
            if logged {
                break;
            }
        }
        engine.shutdown().await.unwrap();

        assert!(logged, "no output reached the log while the task ran");
    }

    /// Write a config whose only task records its process group and then outlives the test.
    fn write_long_task_config(config_path: &Path, pid_path: &Path, body: &str) {
        let config = format!(
            r#"
[[group]]
name = "slow"
patterns = ["*.never-matches"]

[[group.task]]
name = "slow"
command = "{body}"
"#,
            body = body.replace("{pid}", &pid_path.display().to_string()),
        );
        std::fs::write(config_path, config).unwrap();
    }

    /// Poll until the task has written its process group, and return it.
    async fn wait_for_task_group(pid_path: &Path) -> i32 {
        for _ in 0..200 {
            if let Ok(text) = std::fs::read_to_string(pid_path) {
                if let Ok(pgid) = text.trim().parse() {
                    return pgid;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        panic!("task never recorded its process group");
    }

    /// Catches a shutdown that gives up on a command still spawning at its deadline, which would
    /// then run on with no SIGKILL to follow.
    #[tokio::test]
    async fn a_command_still_spawning_at_the_stop_deadline_is_waited_for() {
        let mut engine = create_test_engine(vec![]);
        let reservation = engine.task_groups.reserve();

        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(reservation);
        });
        engine
            .wait_for_task_groups(tokio::time::Instant::now())
            .await;

        assert!(engine.task_groups.is_empty());
        release.await.unwrap();
    }

    /// A task still running at shutdown is stopped with the daemon. Catches a shutdown that
    /// walks only the services, which leaves the task's process group running with no owner.
    #[tokio::test]
    async fn test_shutdown_stops_a_running_task() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let pid_path = temp_dir.path().join("pid");

        write_long_task_config(&config_path, &pid_path, "echo $$ > '{pid}'; exec sleep 60");

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        let pgid = wait_for_task_group(&pid_path).await;

        engine.shutdown().await.unwrap();

        assert!(
            !zaz_process::SignalHandler::group_is_alive(pgid),
            "task group {pgid} outlived the shutdown"
        );
    }

    /// A task that ignores SIGTERM is killed once the grace period runs out. The wait is the
    /// real grace period, since the escalation is the contract and nothing cheaper reaches it.
    #[tokio::test]
    async fn test_shutdown_kills_a_task_that_ignores_sigterm() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let pid_path = temp_dir.path().join("pid");

        write_long_task_config(
            &config_path,
            &pid_path,
            "trap '' TERM; echo $$ > '{pid}'; while true; do sleep 1; done",
        );

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        let pgid = wait_for_task_group(&pid_path).await;

        engine.shutdown().await.unwrap();

        assert!(
            !zaz_process::SignalHandler::group_is_alive(pgid),
            "task group {pgid} ignored SIGTERM and outlived the shutdown"
        );
    }

    /// A task's process that ignores SIGTERM is killed even when the task's own shell has died
    /// of it. Catches a shutdown that forgets a group once its leader is gone, which leaves the
    /// survivor running with no owner. The wait is the real grace period, as above.
    #[tokio::test]
    async fn test_shutdown_kills_a_task_member_that_outlives_its_leader() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let pid_path = temp_dir.path().join("pid");

        // The subshell shares the task's process group. `$$` inside it is still the leader's
        // pid, and it is written only once the trap is in place.
        write_long_task_config(
            &config_path,
            &pid_path,
            "(trap '' TERM; echo $$ > '{pid}'; exec sleep 60) & exec sleep 60",
        );

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        let pgid = wait_for_task_group(&pid_path).await;

        engine.shutdown().await.unwrap();

        assert!(
            !zaz_process::SignalHandler::group_is_alive(pgid),
            "a member of task group {pgid} outlived its leader and the shutdown"
        );
    }

    /// The survivor above holds the task's output open, which is how the shutdown knows to wait
    /// for it. This one has closed its output. Catches a run that takes closed output to mean
    /// an empty group, and reaps the leader without the last signal.
    #[tokio::test]
    async fn test_shutdown_kills_a_quiet_task_member_that_outlives_its_leader() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let pid_path = temp_dir.path().join("pid");

        write_long_task_config(
            &config_path,
            &pid_path,
            "(trap '' TERM; echo $$ > '{pid}'; exec sleep 60) > /dev/null 2>&1 & exec sleep 60",
        );

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        let pgid = wait_for_task_group(&pid_path).await;

        engine.shutdown().await.unwrap();

        assert!(
            !zaz_process::SignalHandler::group_is_alive(pgid),
            "a member of task group {pgid} closed its output and outlived the shutdown"
        );
    }

    /// A service whose stop signal fails does not keep the shutdown from stopping the rest.
    ///
    /// The first service has exited and has not been reaped, so its group holds only a zombie.
    /// macOS refuses a signal to such a group with EPERM. Linux accepts it, so the failure this
    /// catches cannot be staged there.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn test_shutdown_stops_the_services_after_one_whose_signal_fails() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let first_pid = temp_dir.path().join("first.pid");
        let second_pid = temp_dir.path().join("second.pid");

        let config = format!(
            r#"
[[group]]
name = "pair"
patterns = ["*.never-matches"]

[[group.service]]
name = "first"
command = "echo $$ > '{first}'; exec sleep 60"
no_pty = true

[[group.service]]
name = "second"
command = "echo $$ > '{second}'; exec sleep 60"
no_pty = true
"#,
            first = first_pid.display(),
            second = second_pid.display(),
        );
        std::fs::write(&config_path, config).unwrap();

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);

        let first = wait_for_task_group(&first_pid).await;
        let second = wait_for_task_group(&second_pid).await;

        let killed = std::process::Command::new("kill")
            .args(["-KILL", &first.to_string()])
            .status()
            .unwrap();
        assert!(killed.success());

        for _ in 0..200 {
            if !zaz_process::SignalHandler::group_is_alive(first) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !zaz_process::SignalHandler::group_is_alive(first),
            "the first service never became a zombie"
        );

        let result = engine.shutdown().await;

        assert!(
            !zaz_process::SignalHandler::group_is_alive(second),
            "service group {second} outlived the shutdown"
        );
        result.unwrap();
    }

    /// Files a hook-driven service test writes through.
    struct HookPaths {
        config: PathBuf,
        trace: PathBuf,
        ready: PathBuf,
        pid: PathBuf,
    }

    fn hook_paths(dir: &Path) -> HookPaths {
        HookPaths {
            config: dir.join("zaz.toml"),
            trace: dir.join("trace"),
            ready: dir.join("trapping"),
            pid: dir.join("pid"),
        }
    }

    /// Write a config for a service whose stop runs through hooks.
    ///
    /// The service records its own process group so a hook can reach it, and traces every
    /// spawn. Trapping SIGTERM is what makes a hook-driven stop observably different from a
    /// signal-driven one: nothing else would tell them apart in the trace.
    fn write_stop_hook_config(
        paths: &HookPaths,
        stop_timeout: &str,
        trap_term: bool,
        extra_service_fields: &str,
    ) {
        let trap = if trap_term { "trap '' TERM; " } else { "" };
        let config = format!(
            r#"
[[group]]
name = "hooked"
patterns = ["*.never-matches"]

[[group.service]]
name = "hooked"
command = "{trap}echo $$ > '{pid}'; echo start >> '{trace}'; : > '{ready}'; while true; do sleep 1; done"
no_pty = true
stop_timeout = "{timeout}"
{extra}
"#,
            trap = trap,
            pid = paths.pid.display(),
            trace = paths.trace.display(),
            ready = paths.ready.display(),
            timeout = stop_timeout,
            extra = extra_service_fields,
        );
        std::fs::write(&paths.config, config).unwrap();
    }

    /// A hook command that traces itself and then force kills the service it belongs to.
    fn tracing_killer(paths: &HookPaths, marker: &str) -> String {
        format!(
            "echo {marker} >> '{trace}'; kill -KILL $(cat '{pid}')",
            marker = marker,
            trace = paths.trace.display(),
            pid = paths.pid.display(),
        )
    }

    /// Drive `check_services` until the trace holds `expected` markers.
    async fn pump_until_trace(engine: &mut Engine, path: &Path, expected: usize) -> Vec<String> {
        let mut trace = Vec::new();
        for _ in 0..200 {
            engine.check_services().await.unwrap();
            trace = read_trace(path);
            if trace.len() >= expected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        trace
    }

    fn service_logs(engine: &mut Engine) -> Vec<String> {
        engine.process_incoming_logs().unwrap();
        engine
            .get_logs("hooked", None)
            .unwrap()
            .into_iter()
            .map(|line| line.content)
            .collect()
    }

    /// Drive `check_services` until the stored logs hold a line starting with each prefix, or five
    /// seconds pass.
    ///
    /// A restart does not wait for its stop hook. The new service can trace itself before the
    /// hook's output and footer reach the store.
    async fn pump_until_logged(engine: &mut Engine, prefixes: &[&str]) -> Vec<crate::LogLine> {
        let mut logs = Vec::new();
        for _ in 0..200 {
            engine.check_services().await.unwrap();
            engine.process_incoming_logs().unwrap();
            logs = engine.get_logs("hooked", None).unwrap();

            let stored = |prefix: &&str| logs.iter().any(|line| line.content.starts_with(prefix));
            if prefixes.iter().all(stored) {
                break;
            }

            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        logs
    }

    /// The guard these tests build their engines through ends what a test left running.
    /// Catches a failed test leaving a SIGTERM-ignoring service behind for good, which the
    /// failing test itself cannot report.
    #[tokio::test]
    async fn test_an_engine_dropped_without_a_shutdown_kills_its_services() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let paths = hook_paths(temp_dir.path());

        write_stop_hook_config(&paths, "5s", true, "");

        let mut engine = guarded_engine(&paths.config);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        wait_until_trapping(&paths.ready).await;

        let pgid: i32 = std::fs::read_to_string(&paths.pid)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        drop(engine);

        for _ in 0..100 {
            zaz_process::reap_abandoned();
            if !zaz_process::SignalHandler::group_is_alive(pgid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        panic!("service group {pgid} outlived the engine that started it");
    }

    /// An engine built from groups is guarded too, with no step for a test to forget. Catches a
    /// failed test leaving its services behind because it never reached its `shutdown`.
    #[tokio::test]
    async fn test_an_engine_built_from_groups_kills_its_services_when_dropped() {
        let group = test_service_group("s", "sleep 30");

        let mut engine = create_test_engine(vec![group]);
        engine.startup().await.unwrap();

        let started = pump_until(&mut engine, |e| {
            e.groups["s"].state.services[0].pid.is_some()
        })
        .await;
        assert!(started);

        let pgid = engine.groups["s"].state.services[0].pid.unwrap() as i32;
        drop(engine);

        for _ in 0..100 {
            zaz_process::reap_abandoned();
            if !zaz_process::SignalHandler::group_is_alive(pgid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let leftover = GroupRegistry::new();
        let _tracked = leftover.track(pgid as u32);
        leftover.kill();
        panic!("service group {pgid} outlived the engine that started it");
    }

    #[tokio::test]
    async fn test_stop_command_replaces_the_restart_signal() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let paths = hook_paths(temp_dir.path());

        write_stop_hook_config(
            &paths,
            "5s",
            true,
            &format!(
                r#"stop_command = "{}""#,
                tracing_killer(&paths, "stop").replace('"', "\\\"")
            ),
        );

        let mut engine = guarded_engine(&paths.config);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        wait_until_trapping(&paths.ready).await;

        engine.restart_process("hooked", "hooked").await.unwrap();

        let trace = pump_until_trace(&mut engine, &paths.trace, 3).await;
        let logs = service_logs(&mut engine);
        engine.shutdown().await.unwrap();

        assert_eq!(
            trace[..3],
            ["start", "stop", "start"],
            "the stop hook did not replace the restart signal; trace was {:?}",
            trace
        );
        assert!(
            logs.iter().any(|line| line.starts_with("stop: echo stop")),
            "stop hook header missing from logs: {:?}",
            logs
        );
        assert!(
            !logs
                .iter()
                .any(|line| line.starts_with("stop timeout expired")),
            "the hook stopped the service, so nothing should have escalated: {:?}",
            logs
        );
    }

    #[tokio::test]
    async fn test_stop_command_runs_on_shutdown() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let paths = hook_paths(temp_dir.path());

        write_stop_hook_config(
            &paths,
            "5s",
            true,
            &format!(
                r#"stop_command = "{}""#,
                tracing_killer(&paths, "stop").replace('"', "\\\"")
            ),
        );

        let mut engine = guarded_engine(&paths.config);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        wait_until_trapping(&paths.ready).await;

        let started = Instant::now();
        engine.shutdown().await.unwrap();
        let elapsed = started.elapsed();

        assert_eq!(
            read_trace(&paths.trace),
            vec!["start".to_string(), "stop".to_string()],
            "shutdown did not run the stop hook"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "shutdown waited out the stop timeout instead of the hook's own exit, taking {:?}",
            elapsed
        );
    }

    /// Writes a config where group `b` waits behind a 30 s task in `a`, so its service never
    /// spawns, and group `c` runs a service at once. Both services' `stop_command`s append their
    /// group's name to `trace`. `variant` lands in both service commands, so changing it rebuilds
    /// `b` and `c` on a reload.
    fn write_unstarted_service_config(config: &Path, trace: &Path, variant: &str) {
        let config_text = format!(
            r#"
[[group]]
name = "a"
patterns = ["*.never-matches"]

[[group.task]]
name = "slow"
command = "sleep 30"

[[group]]
name = "b"
depends_on = ["a"]
patterns = ["*.never-matches"]

[[group.service]]
name = "b-srv"
command = "sleep 60 # {variant}"
stop_command = "echo b >> '{trace}'"
stop_timeout = "1s"

[[group]]
name = "c"
patterns = ["*.never-matches"]

[[group.service]]
name = "c-srv"
command = "sleep 60 # {variant}"
stop_command = "echo c >> '{trace}'"
stop_timeout = "1s"
"#,
            trace = trace.display(),
        );
        std::fs::write(config, config_text).unwrap();
    }

    /// Starts the engine and returns once `c`'s service runs while `b` still waits.
    async fn start_with_unstarted_service(config: &Path) -> KillOnDrop {
        let mut engine = guarded_engine(config);
        engine.startup().await.unwrap();

        for _ in 0..200 {
            if engine.groups["c"].state.services[0].pid.is_some() {
                break;
            }
            engine.check_services().await.unwrap();
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        assert!(engine.groups["c"].state.services[0].pid.is_some());
        assert_eq!(group_status(&engine, "b"), GroupStatus::Waiting);
        engine
    }

    /// A shutdown runs `stop_command` only for a service the daemon spawned. Catches a shutdown
    /// that runs the hook of a service still waiting on its dependency, which could stop a
    /// container something else started. `c`'s hook, run in the same pass, shows the pass ran.
    #[tokio::test]
    async fn test_shutdown_runs_no_stop_command_for_a_service_that_never_started() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = temp_dir.path().join("zaz.toml");
        let trace = temp_dir.path().join("trace");
        write_unstarted_service_config(&config, &trace, "one");

        let mut engine = start_with_unstarted_service(&config).await;
        engine.shutdown().await.unwrap();

        assert_eq!(read_trace(&trace), vec!["c".to_string()]);
    }

    /// A reload that rebuilds a group runs `stop_command` only for the services it spawned.
    /// Catches the reload path stopping a service of a waiting group. `c`'s respawn shows its
    /// stop, from the same pass, finished.
    #[tokio::test]
    async fn test_reload_runs_no_stop_command_for_a_service_that_never_started() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = temp_dir.path().join("zaz.toml");
        let trace = temp_dir.path().join("trace");
        write_unstarted_service_config(&config, &trace, "one");

        let mut engine = start_with_unstarted_service(&config).await;
        let first_pid = engine.groups["c"].state.services[0].pid;

        write_unstarted_service_config(&config, &trace, "two");
        let result = engine.reload_config().await;
        assert!(
            matches!(result, ReloadResult::Success { .. }),
            "reload failed: {:?}",
            result
        );

        for _ in 0..400 {
            let pid = engine.groups["c"].state.services[0].pid;
            if pid.is_some() && pid != first_pid {
                break;
            }
            engine.check_services().await.unwrap();
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let respawned = engine.groups["c"].state.services[0].pid;
        let lines = read_trace(&trace);
        engine.shutdown().await.unwrap();

        assert!(
            respawned.is_some() && respawned != first_pid,
            "c never respawned after the reload"
        );
        assert_eq!(lines, vec!["c".to_string()]);
    }

    /// The console echo runs inside a drain, which can be on a reader's thread. Catches a closed
    /// stdout panicking there.
    #[test]
    fn test_the_echo_ignores_a_closed_stdout() {
        struct Closed;

        impl std::io::Write for Closed {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
        }

        let mut console = crate::console::OpenLine::default();
        console.print(
            &mut Closed,
            LogFormat::Pretty,
            &LogLine::stdout("p", "line"),
        );

        let mut out = Vec::new();
        console.print(&mut out, LogFormat::Pretty, &LogLine::stdout("p", "line"));
        assert_eq!(out, b"[p] line\n");
    }

    /// A stop hook's footer, and what it printed, are stored by the time a shutdown returns.
    ///
    /// Catches a shutdown that flushes once the hook's process is done while its driver is still
    /// forwarding. The gate holds the driver right after the process ends, which is the moment
    /// a noisy hook's driver can still have lines queued. It opens once the shutdown waits for
    /// hook output. A shutdown that never waits has flushed and returned by the time the
    /// three-second fallback opens it.
    #[tokio::test]
    async fn a_shutdown_waits_for_a_stop_hook_driver_to_log_its_footer() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let paths = hook_paths(temp_dir.path());

        write_stop_hook_config(
            &paths,
            "20s",
            true,
            &format!(
                r#"stop_command = "echo late-line; kill -KILL $(cat '{}')""#,
                paths.pid.display()
            ),
        );

        let mut engine = guarded_engine(&paths.config);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        wait_until_trapping(&paths.ready).await;

        let store = engine.log_handle();
        let gate = hook_driver_gate::install();
        let release = async {
            let fallback = Instant::now() + Duration::from_secs(3);
            while !hook_driver_gate::output_wait_began() && Instant::now() < fallback {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }

            gate.add_permits(1);
        };
        let (result, ()) = tokio::join!(engine.shutdown(), release);
        result.unwrap();

        let lines = store.get("hooked", Some(10)).unwrap();
        let tail: Vec<&str> = lines.iter().map(|line| line.content.as_str()).collect();

        assert!(
            tail.contains(&"late-line"),
            "the stop hook's output was lost: {tail:?}"
        );
        assert!(
            tail.last()
                .is_some_and(|line| line.starts_with("stop completed")),
            "the stop hook's footer was lost: {tail:?}"
        );
    }

    /// A stop hook that prints more than the log channel holds must not stall the shutdown.
    /// Catches a shutdown that awaits the stop with nothing reading the channel, so the hook
    /// blocks on its output until the stop timeout kills the service.
    ///
    /// The hook holds its kill until the test has seen more lines in the store than the channel
    /// holds, so the check does not depend on how much of the hook's tail a shutdown waits for.
    /// The test reads the store without draining it. Only a sender that drains a full channel can
    /// push the count past the channel's size.
    #[tokio::test]
    async fn test_a_noisy_stop_command_does_not_stall_shutdown() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let paths = hook_paths(temp_dir.path());
        let proceed = temp_dir.path().join("proceed");

        write_stop_hook_config(
            &paths,
            "20s",
            true,
            &format!(
                r#"stop_command = "seq 5000; i=0; while [ ! -e '{}' ] && [ $i -lt 1000 ]; do sleep 0.02; i=$((i+1)); done; kill -KILL $(cat '{}')""#,
                proceed.display(),
                paths.pid.display()
            ),
        );

        let mut engine = guarded_engine(&paths.config);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        wait_until_trapping(&paths.ready).await;

        let store = engine.log_handle();
        let printed = || {
            store
                .get("hooked", Some(300_000))
                .unwrap()
                .iter()
                .filter(|line| line.content.parse::<u32>().is_ok())
                .count()
        };

        let watcher = async {
            let deadline = Instant::now() + Duration::from_secs(8);
            while printed() <= 1024 {
                if Instant::now() >= deadline {
                    return false;
                }

                tokio::time::sleep(Duration::from_millis(10)).await;
            }

            std::fs::write(&proceed, "").unwrap();
            true
        };

        let started = Instant::now();
        let (result, passed_the_channel) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(10), engine.shutdown()),
            watcher
        );
        let elapsed = started.elapsed();

        assert!(
            passed_the_channel,
            "only {} of the hook's lines were stored while shutdown ran, and the channel holds 1024",
            printed()
        );
        assert!(
            result.is_ok(),
            "shutdown stalled behind the stop hook's output"
        );
        assert!(
            elapsed < Duration::from_secs(8),
            "shutdown waited out the stop timeout, taking {elapsed:?}"
        );
        assert!(
            read_trace(&paths.trace).len() == 1,
            "the service never started"
        );
    }

    /// A cleanup hook that prints more than the log channel holds neither stalls the start that
    /// scheduled it nor the ticks that follow. Catches a start that awaits the hook, and a hook
    /// whose output nothing drains.
    #[tokio::test]
    async fn test_a_noisy_cleanup_hook_does_not_stall_a_service_start() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let paths = hook_paths(temp_dir.path());

        // The hook prints its flood and then waits on a gate file, so it is still running when the
        // start returns however slow the machine is.
        let gate = temp_dir.path().join("gate");
        write_stop_hook_config(
            &paths,
            "5s",
            true,
            &format!(
                "cleanup_command = \"seq 5000; while [ ! -f '{gate}' ]; do sleep 0.05; done\"",
                gate = gate.display(),
            ),
        );

        let mut engine = guarded_engine(&paths.config);
        let started = tokio::time::timeout(Duration::from_secs(60), engine.startup()).await;

        assert!(started.is_ok(), "start stalled behind the cleanup hook");
        started.unwrap().unwrap();
        assert!(
            engine.cleanups_running(None),
            "the start returns while the hook still runs"
        );
        assert!(
            read_trace(&paths.trace).is_empty(),
            "the service waits for its hook"
        );

        std::fs::write(&gate, "").unwrap();

        let mut last = false;
        for _ in 0..1200 {
            engine.check_services().await.unwrap();
            engine.process_incoming_logs().unwrap();
            last = engine
                .get_logs("hooked", Some(1000))
                .unwrap()
                .into_iter()
                .any(|line| line.content.contains("cleanup completed"));

            if last && !read_trace(&paths.trace).is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(last, "the cleanup hook's footer never arrived");
        assert_eq!(read_trace(&paths.trace), ["start"], "the service started");

        engine.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_kill_command_runs_when_the_stop_timeout_expires() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let paths = hook_paths(temp_dir.path());

        // The stop hook only reports itself, so the service outlives its window and the
        // kill hook is what actually ends it.
        write_stop_hook_config(
            &paths,
            "200ms",
            true,
            &format!(
                "stop_command = \"echo stop >> '{trace}'\"\nkill_command = \"{kill}\"",
                trace = paths.trace.display(),
                kill = tracing_killer(&paths, "kill").replace('"', "\\\""),
            ),
        );

        let mut engine = guarded_engine(&paths.config);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        wait_until_trapping(&paths.ready).await;

        engine.restart_process("hooked", "hooked").await.unwrap();

        let trace = pump_until_trace(&mut engine, &paths.trace, 4).await;
        let logs = service_logs(&mut engine);
        engine.shutdown().await.unwrap();

        assert_eq!(
            trace[..4],
            ["start", "stop", "kill", "start"],
            "the kill hook did not replace the escalation SIGKILL; trace was {:?}",
            trace
        );
        assert!(
            logs.iter()
                .any(|line| line.contains("stop timeout expired") && line.contains("kill command")),
            "the escalation did not report running the kill command: {:?}",
            logs
        );
    }

    /// A shutdown waits for a kill hook that is still working. Catches a daemon that exits
    /// with the hook orphaned and the service it was meant to kill still alive.
    ///
    /// The hook sleeps past the final sweep's grace period, which would otherwise let a quick
    /// hook finish in time by luck.
    #[tokio::test]
    async fn test_shutdown_waits_for_a_running_kill_command() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let paths = hook_paths(temp_dir.path());

        write_stop_hook_config(
            &paths,
            "200ms",
            true,
            &format!(
                "kill_command = \"sleep 1.5; {kill}\"",
                kill = tracing_killer(&paths, "kill").replace('"', "\\\""),
            ),
        );

        let mut engine = guarded_engine(&paths.config);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        wait_until_trapping(&paths.ready).await;

        engine.shutdown().await.unwrap();

        assert_eq!(
            read_trace(&paths.trace),
            vec!["start".to_string(), "kill".to_string()],
            "shutdown returned before the kill hook did its work"
        );
        assert!(
            engine.ledger.live_groups().is_empty(),
            "shutdown left process groups running: {:?}",
            engine.ledger.live_groups()
        );
    }

    /// A kill hook that hangs is bounded by the kill timeout. Catches a restart that never
    /// completes because nothing ends a service its kill hook failed to kill.
    #[tokio::test]
    async fn test_a_hung_kill_command_gives_way_to_sigkill_after_the_kill_timeout() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let paths = hook_paths(temp_dir.path());

        write_stop_hook_config(
            &paths,
            "200ms",
            true,
            &format!(
                "kill_command = \"echo kill >> '{trace}'; sleep 30\"\nkill_timeout = \"300ms\"",
                trace = paths.trace.display(),
            ),
        );

        let mut engine = guarded_engine(&paths.config);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        wait_until_trapping(&paths.ready).await;

        engine.restart_process("hooked", "hooked").await.unwrap();

        let trace = pump_until_trace(&mut engine, &paths.trace, 3).await;
        let logs = service_logs(&mut engine);
        engine.shutdown().await.unwrap();

        assert_eq!(
            trace,
            ["start", "kill", "start"],
            "the service never restarted behind its hung kill hook"
        );

        let escalation = logs
            .iter()
            .find(|line| line.starts_with("kill timeout expired after 0.30s"))
            .unwrap_or_else(|| panic!("nothing reported the kill timeout: {:?}", logs));
        let hook_kill = escalation
            .find("killed the kill command")
            .unwrap_or_else(|| panic!("the hung kill hook was not killed: {}", escalation));
        let service_kill = escalation
            .find("sent SIGKILL")
            .unwrap_or_else(|| panic!("the service was not force killed: {}", escalation));
        assert!(
            hook_kill < service_kill,
            "the hung kill hook must be killed before the service: {}",
            escalation
        );
    }

    #[tokio::test]
    async fn test_a_stop_hook_outliving_its_window_is_killed_before_the_kill_command() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let paths = hook_paths(temp_dir.path());

        write_stop_hook_config(
            &paths,
            "200ms",
            true,
            &format!(
                "stop_command = \"echo stop >> '{trace}'; sleep 30\"\nkill_command = \"{kill}\"",
                trace = paths.trace.display(),
                kill = tracing_killer(&paths, "kill").replace('"', "\\\""),
            ),
        );

        let mut engine = guarded_engine(&paths.config);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        wait_until_trapping(&paths.ready).await;

        engine.restart_process("hooked", "hooked").await.unwrap();

        let trace = pump_until_trace(&mut engine, &paths.trace, 4).await;
        let logs: Vec<String> = pump_until_logged(&mut engine, &["stop failed"])
            .await
            .into_iter()
            .map(|line| line.content)
            .collect();
        engine.shutdown().await.unwrap();

        assert_eq!(
            trace[..4],
            ["start", "stop", "kill", "start"],
            "a hung stop hook blocked the kill hook; trace was {:?}",
            trace
        );

        let escalation = logs
            .iter()
            .find(|line| line.starts_with("stop timeout expired"))
            .unwrap_or_else(|| panic!("nothing reported the escalation: {:?}", logs));
        let hook_kill = escalation
            .find("killed the lifecycle hook")
            .unwrap_or_else(|| panic!("the hung hook was not killed: {}", escalation));
        let service_kill = escalation
            .find("kill command")
            .unwrap_or_else(|| panic!("the kill command did not run: {}", escalation));
        assert!(
            hook_kill < service_kill,
            "the hung hook must be killed before the kill command runs: {}",
            escalation
        );

        assert!(
            logs.iter()
                .any(|line| line == "stop failed: process was killed by a signal"),
            "a killed hook must not report itself as completed: {:?}",
            logs
        );
    }

    #[tokio::test]
    async fn test_unexpandable_stop_command_falls_back_to_the_signal() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let paths = hook_paths(temp_dir.path());

        // An unclosed `${` loads, since only undefined names are rejected at load, so the hook
        // can only fail at stop time. The service does not trap SIGTERM, so the fallback signal
        // is enough to stop it.
        write_stop_hook_config(
            &paths,
            "5s",
            false,
            &format!(
                r#"stop_command = "echo stop-${{missing >> '{}'""#,
                paths.trace.display()
            ),
        );

        let mut engine = guarded_engine(&paths.config);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        wait_until_trapping(&paths.ready).await;

        engine.restart_process("hooked", "hooked").await.unwrap();

        let trace = pump_until_trace(&mut engine, &paths.trace, 2).await;
        let logs = service_logs(&mut engine);
        engine.shutdown().await.unwrap();

        assert_eq!(
            trace[..2],
            ["start", "start"],
            "a hook that could not expand must not run; trace was {:?}",
            trace
        );
        assert!(
            logs.iter()
                .any(|line| line.starts_with("stop skipped: malformed variable syntax")),
            "expansion failure was not reported: {:?}",
            logs
        );
        assert!(
            !logs
                .iter()
                .any(|line| line.starts_with("stop timeout expired")),
            "the fallback signal should have stopped the service without escalating: {:?}",
            logs
        );
    }

    #[tokio::test]
    async fn test_silence_stores_and_marks_stop_hook_output_but_not_lifecycle_lines() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let paths = hook_paths(temp_dir.path());

        write_stop_hook_config(
            &paths,
            "5s",
            true,
            &format!(
                "stop_command = \"echo swept; echo griped >&2; {kill}\"\nsilence = \"all\"",
                kill = tracing_killer(&paths, "stop").replace('"', "\\\""),
            ),
        );

        let mut engine = guarded_engine(&paths.config);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        wait_until_trapping(&paths.ready).await;

        engine.restart_process("hooked", "hooked").await.unwrap();

        pump_until_trace(&mut engine, &paths.trace, 3).await;
        let logs = pump_until_logged(&mut engine, &["stop completed in", "swept", "griped"]).await;
        engine.shutdown().await.unwrap();

        for output in ["swept", "griped"] {
            let line = logs
                .iter()
                .find(|line| line.content == output)
                .unwrap_or_else(|| panic!("silenced hook output {output:?} was not stored"));
            assert!(line.silenced, "{output:?} must be marked");
        }

        let header = logs
            .iter()
            .find(|line| line.content.starts_with("stop: echo swept"))
            .expect("the hook's header is stored");
        let footer = logs
            .iter()
            .find(|line| line.content.starts_with("stop completed in"))
            .expect("the hook's footer is stored");
        assert!(!header.silenced && !footer.silenced);
    }

    #[tokio::test]
    async fn test_shutdown_waits_for_a_stop_hook_that_outlives_its_service() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let paths = hook_paths(temp_dir.path());

        // The hook kills the service straight away and keeps working afterwards, which is
        // what `docker stop` does once the container it waited on is gone.
        write_stop_hook_config(
            &paths,
            "10s",
            true,
            &format!(
                "stop_command = \"kill -KILL $(cat '{pid}'); sleep 1; echo late >> '{trace}'\"",
                pid = paths.pid.display(),
                trace = paths.trace.display(),
            ),
        );

        let mut engine = guarded_engine(&paths.config);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        wait_until_trapping(&paths.ready).await;

        let started = Instant::now();
        engine.shutdown().await.unwrap();
        let elapsed = started.elapsed();

        assert_eq!(
            read_trace(&paths.trace),
            vec!["start".to_string(), "late".to_string()],
            "shutdown left before the stop hook finished"
        );
        assert!(
            elapsed >= Duration::from_millis(900),
            "shutdown did not wait for the hook, taking {:?}",
            elapsed
        );
        assert!(
            elapsed < Duration::from_secs(10),
            "shutdown waited out the stop timeout instead of the hook's own exit, taking {:?}",
            elapsed
        );
    }

    /// A stop hook that ends its service and then hangs is killed once the stop timeout
    /// passes, while the restart it belongs to goes ahead. Catches a hook left running for
    /// good because the service's exit disarmed the only deadline that reached it.
    ///
    /// It cannot show the bound surviving a later stop of the same service. The service's
    /// own tests cover that.
    #[tokio::test]
    async fn test_a_stop_hook_outliving_its_service_on_a_restart_is_killed() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let paths = hook_paths(temp_dir.path());

        // The stop timeout outlasts the one-second restart delay, so the hook's window
        // closes on a service that is already running again.
        write_stop_hook_config(
            &paths,
            "1500ms",
            true,
            &format!(
                "stop_command = \"kill -KILL $(cat '{pid}'); sleep 30\"",
                pid = paths.pid.display(),
            ),
        );

        let mut engine = guarded_engine(&paths.config);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        wait_until_trapping(&paths.ready).await;

        engine.restart_process("hooked", "hooked").await.unwrap();

        let mut logs = Vec::new();
        for _ in 0..120 {
            engine.check_services().await.unwrap();
            logs = service_logs(&mut engine);

            let restarted = read_trace(&paths.trace).len() >= 2;
            let hook_ended = logs.iter().any(|line| line.starts_with("stop failed"));
            if restarted && hook_ended {
                break;
            }

            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let restarted_pid: i32 = std::fs::read_to_string(&paths.pid)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let restarted_alive = zaz_process::SignalHandler::group_is_alive(restarted_pid);
        let trace = read_trace(&paths.trace);
        engine.shutdown().await.unwrap();

        assert_eq!(
            trace,
            ["start", "start"],
            "the restart must not wait for the hook, nor run twice"
        );
        assert!(
            logs.iter().any(|line| line
                == "stop timeout expired after 1.50s; killed the lifecycle hook still running"),
            "nothing killed the hook that outlived its service: {:?}",
            logs
        );
        assert!(
            logs.iter()
                .any(|line| line == "stop failed: process was killed by a signal"),
            "the hung hook never ended: {:?}",
            logs
        );
        assert!(
            restarted_alive,
            "killing the old hook must leave the restarted service alone"
        );
    }

    fn recorded_pgid(pid_path: &Path) -> i32 {
        std::fs::read_to_string(pid_path)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    /// Whether a process group is still there after it was given a second to be reaped. A
    /// killed group reads alive until its last member is reaped, which the reload does not
    /// wait for.
    async fn group_survives(pgid: i32) -> bool {
        for _ in 0..50 {
            if !zaz_process::SignalHandler::group_is_alive(pgid) {
                return false;
            }

            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        true
    }

    /// A reload that removes a group sees its services through their stop, force kill
    /// included. Catches a reload that drops a service still ignoring its stop signal, which
    /// leaves it running with nothing left to enforce its stop timeout.
    #[tokio::test]
    async fn test_reload_force_kills_a_removed_service_that_ignores_its_stop() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let paths = hook_paths(temp_dir.path());

        write_stop_hook_config(&paths, "200ms", true, "");

        let mut engine = guarded_engine(&paths.config);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        wait_until_trapping(&paths.ready).await;
        let removed = recorded_pgid(&paths.pid);

        std::fs::write(
            &paths.config,
            r#"
[[group]]
name = "other"
patterns = ["*.never-matches"]

[[group.task]]
name = "noop"
command = "true"
"#,
        )
        .unwrap();

        let result = engine.reload_config().await;
        let alive_after_reload = group_survives(removed).await;
        engine.shutdown().await.unwrap();

        assert!(
            matches!(result, ReloadResult::Success { .. }),
            "the reload failed: {result:?}"
        );
        assert!(
            !alive_after_reload,
            "the reload dropped service group {removed} while it was still running"
        );
    }

    /// A reload hands the force kill of a removed service to its `kill_command`, as a
    /// restart and a shutdown do. Catches a reload that drops the service before the hook
    /// could run, or that kills by signal past a configured hook.
    #[tokio::test]
    async fn test_reload_runs_the_kill_command_of_a_removed_service() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let paths = hook_paths(temp_dir.path());

        let kill_command = format!("kill_command = \"{}\"", tracing_killer(&paths, "kill"));
        write_stop_hook_config(&paths, "200ms", true, &kill_command);

        let mut engine = guarded_engine(&paths.config);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        wait_until_trapping(&paths.ready).await;
        let removed = recorded_pgid(&paths.pid);

        std::fs::write(
            &paths.config,
            r#"
[[group]]
name = "other"
patterns = ["*.never-matches"]

[[group.task]]
name = "noop"
command = "true"
"#,
        )
        .unwrap();

        let result = engine.reload_config().await;
        let alive_after_reload = group_survives(removed).await;
        let trace = read_trace(&paths.trace);
        engine.shutdown().await.unwrap();

        assert!(
            matches!(result, ReloadResult::Success { .. }),
            "the reload failed: {result:?}"
        );
        assert_eq!(trace, ["start", "kill"], "the kill hook did not run");
        assert!(
            !alive_after_reload,
            "the reload dropped service group {removed} while it was still running"
        );
    }

    /// A reload that rebuilds a group ends the old service before it starts the new one.
    /// Catches the replacement starting beside an old instance that ignored its stop signal.
    #[tokio::test]
    async fn test_reload_ends_a_modified_service_before_starting_its_replacement() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let paths = hook_paths(temp_dir.path());

        write_stop_hook_config(&paths, "200ms", true, "");

        let mut engine = guarded_engine(&paths.config);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        wait_until_trapping(&paths.ready).await;
        let old = recorded_pgid(&paths.pid);

        write_stop_hook_config(&paths, "250ms", true, "");

        let result = engine.reload_config().await;
        let old_alive_after_reload = group_survives(old).await;

        let trace = pump_until_trace(&mut engine, &paths.trace, 2).await;
        let logs = service_logs(&mut engine);
        engine.shutdown().await.unwrap();

        assert!(
            matches!(result, ReloadResult::Success { .. }),
            "the reload failed: {result:?}"
        );
        assert!(
            !old_alive_after_reload,
            "the reload started a replacement while service group {old} was still running"
        );
        assert_eq!(trace, ["start", "start"], "the replacement never started");
        assert!(
            logs.iter()
                .any(|line| line == "stop timeout expired after 0.20s; sent SIGKILL"),
            "nothing reported the force kill: {:?}",
            logs
        );
    }

    #[tokio::test]
    async fn test_reach_ready_on_restart_does_nothing_for_ready_groups() {
        // reach_ready only releases groups that are waiting. A restart is owed to a dependent when
        // its dependency is signalled, not when it turns ready.
        let groups = vec![
            test_group("a", &["task1"]),
            test_group_with_deps("b", &["task1"], &["a"]),
        ];
        let mut engine = create_test_engine(groups);

        // Both groups are already Ready (simulating post-startup state)
        engine.groups.get_mut("a").unwrap().state.status = GroupStatus::Ready;
        engine.groups.get_mut("b").unwrap().state.status = GroupStatus::Ready;

        // Reach ready, as a group does after a restart
        engine.reach_ready("a", Stopping::NONE);

        // b should still be Ready (not Running) because it wasn't waiting
        assert_eq!(
            engine.groups.get("b").unwrap().state.status,
            GroupStatus::Ready
        );
        assert!(engine.groups["b"].restart.owed.is_none());
    }

    /// Write a config whose lone service waits on a readiness check the test controls.
    ///
    /// `no_pty` is required for environments where openpty is disallowed, and the pattern never
    /// matches so the only trigger under test is the one the test drives.
    fn write_ready_check_config(config_path: &Path, extra_service_fields: &str) {
        let config = format!(
            r#"
[[group]]
name = "hooked"
patterns = ["*.never-matches"]

[[group.service]]
name = "hooked"
command = "sleep 30"
no_pty = true
{extra}
"#,
            extra = extra_service_fields,
        );
        std::fs::write(config_path, config).unwrap();
    }

    fn ready_status(engine: &Engine) -> ProcessStatus {
        engine.groups.get("hooked").unwrap().state.services[0].status
    }

    /// Drive `check_services` until the service reports `expected`, or give up after five
    /// seconds. Readiness settles a tick or more after the probe that decided it, since the
    /// probe runs detached and only a later tick reads its verdict.
    async fn pump_until_status(engine: &mut Engine, expected: ProcessStatus) -> ProcessStatus {
        for _ in 0..200 {
            engine.check_services().await.unwrap();
            if ready_status(engine) == expected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        ready_status(engine)
    }

    #[tokio::test]
    async fn test_a_service_without_a_ready_check_is_running_the_moment_it_spawns() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");

        write_ready_check_config(&config_path, "");

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);

        let status = ready_status(&engine);
        engine.shutdown().await.unwrap();

        assert_eq!(
            status,
            ProcessStatus::Running,
            "a service that configures no readiness check must behave exactly as it always has"
        );
    }

    #[tokio::test]
    async fn test_a_service_stays_starting_until_its_ready_check_passes() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let marker = temp_dir.path().join("listening");

        write_ready_check_config(
            &config_path,
            &format!(
                "ready_check = \"test -f '{marker}'\"\n\
                 ready_poll_interval = \"20ms\"\n\
                 ready_timeout = \"10s\"",
                marker = marker.display(),
            ),
        );

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);

        assert_eq!(
            ready_status(&engine),
            ProcessStatus::Starting,
            "a spawned service with a readiness check has not reported ready yet"
        );

        for _ in 0..5 {
            engine.check_services().await.unwrap();
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            ready_status(&engine),
            ProcessStatus::Starting,
            "a check that keeps failing must not move the service on"
        );

        std::fs::write(&marker, "").unwrap();

        let status = pump_until_status(&mut engine, ProcessStatus::Running).await;
        let logs = service_logs(&mut engine);
        engine.shutdown().await.unwrap();

        assert_eq!(status, ProcessStatus::Running);
        assert!(
            logs.iter()
                .any(|line| line.starts_with("ready check: test -f")),
            "the first probe must name the check being polled: {:?}",
            logs
        );
        assert!(
            logs.iter().any(|line| line.starts_with("ready after")),
            "the pass must be reported: {:?}",
            logs
        );
        assert_eq!(
            logs.iter()
                .filter(|line| line.starts_with("ready check: "))
                .count(),
            1,
            "only the first probe of a window names the check; the rest would flood: {:?}",
            logs
        );
    }

    #[tokio::test]
    async fn test_a_ready_check_that_never_passes_fails_the_service_but_leaves_it_running() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");

        write_ready_check_config(
            &config_path,
            "ready_check = \"echo not listening yet >&2; exit 7\"\n\
             ready_poll_interval = \"20ms\"\n\
             ready_timeout = \"200ms\"",
        );

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);

        let status = pump_until_status(&mut engine, ProcessStatus::Failed).await;
        let still_running = engine.groups.get_mut("hooked").unwrap().services[0].is_running();
        let logs = service_logs(&mut engine);
        engine.shutdown().await.unwrap();

        assert_eq!(status, ProcessStatus::Failed);
        assert!(
            still_running,
            "tearing the service down would feed it back into the restart path and time out again"
        );

        let gave_up = logs
            .iter()
            .find(|line| line.starts_with("gave up waiting for readiness after"))
            .unwrap_or_else(|| panic!("the timeout must be reported: {:?}", logs));
        assert!(
            gave_up.contains("exit code 7") && gave_up.contains("not listening yet"),
            "the timeout must carry what the last check printed, got {:?}",
            gave_up
        );
    }

    #[tokio::test]
    async fn test_a_restart_opens_a_fresh_readiness_window() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let marker = temp_dir.path().join("listening");
        std::fs::write(&marker, "").unwrap();

        write_ready_check_config(
            &config_path,
            &format!(
                "ready_check = \"test -f '{marker}'\"\n\
                 ready_poll_interval = \"20ms\"\n\
                 ready_timeout = \"10s\"",
                marker = marker.display(),
            ),
        );

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        assert_eq!(
            pump_until_status(&mut engine, ProcessStatus::Running).await,
            ProcessStatus::Running
        );

        std::fs::remove_file(&marker).unwrap();
        engine.restart_process("hooked", "hooked").await.unwrap();

        assert_eq!(
            pump_until_status(&mut engine, ProcessStatus::Starting).await,
            ProcessStatus::Starting,
            "a respawned service owes its readiness check all over again"
        );

        std::fs::write(&marker, "").unwrap();

        let status = pump_until_status(&mut engine, ProcessStatus::Running).await;
        engine.shutdown().await.unwrap();

        assert_eq!(status, ProcessStatus::Running);
    }

    #[tokio::test]
    async fn test_an_unexpandable_ready_check_fails_the_service() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");

        write_ready_check_config(
            &config_path,
            "ready_check = \"test -f ${no_such_variable\"\n\
             ready_poll_interval = \"20ms\"\n\
             ready_timeout = \"10s\"",
        );

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);

        let status = pump_until_status(&mut engine, ProcessStatus::Failed).await;
        let logs = service_logs(&mut engine);
        engine.shutdown().await.unwrap();

        assert_eq!(
            status,
            ProcessStatus::Failed,
            "a check that cannot be built is a check that can never pass, so waiting out the \
             ten-second window would only reach the same verdict"
        );
        assert!(
            logs.iter()
                .any(|line| line.starts_with("ready check skipped:")),
            "the failed expansion must be reported: {:?}",
            logs
        );
    }

    /// A task handed to the runtime but not yet spawned when a shutdown begins never starts.
    ///
    /// Catches a shutdown that signals only the groups already recorded. The task here has not
    /// been polled when `shutdown` runs, so it would spawn afterwards, unsignalled and unwaited,
    /// and write its marker after the daemon was gone.
    #[tokio::test]
    async fn a_task_scheduled_before_shutdown_never_starts_after_it() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let marker = temp_dir.path().join("ran-after-shutdown");
        std::fs::write(
            &config_path,
            format!(
                r#"
[[group]]
name = "app"
patterns = ["*.never-matches"]

[[group.task]]
name = "late"
command = "sleep 0.2; touch '{marker}'"
"#,
                marker = marker.display(),
            ),
        )
        .unwrap();

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        engine.shutdown().await.unwrap();

        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(
            !marker.exists(),
            "a task scheduled before the shutdown started and ran after it"
        );
    }

    /// Write a config where `api` depends on `web`, and `web`'s service carries the readiness
    /// fields the test supplies.
    ///
    /// `api` holds a task rather than a service, so whether it started is visible in
    /// `running_tasks` and not just in a status.
    fn write_dependent_ready_config(config_path: &Path, marker: &Path, extra_service_fields: &str) {
        let config = format!(
            r#"
[[group]]
name = "web"
patterns = ["*.never-matches"]

[[group.service]]
name = "web"
command = "sleep 30"
no_pty = true
{extra}

[[group]]
name = "api"
patterns = ["*.never-matches"]
depends_on = ["web"]

[[group.task]]
name = "api"
command = "touch '{marker}'"
"#,
            extra = extra_service_fields,
            marker = marker.display(),
        );
        std::fs::write(config_path, config).unwrap();
    }

    pub(super) fn group_status(engine: &Engine, group: &str) -> GroupStatus {
        engine.groups.get(group).unwrap().state.status
    }

    /// Drive `check_services` until `group` reports `expected`, or give up after five seconds.
    async fn pump_until_group(
        engine: &mut Engine,
        group: &str,
        expected: GroupStatus,
    ) -> GroupStatus {
        for _ in 0..200 {
            engine.check_services().await.unwrap();
            engine.process_task_completions().await;
            if group_status(engine, group) == expected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        group_status(engine, group)
    }

    #[tokio::test]
    async fn test_a_dependent_waits_for_its_dependency_to_report_ready() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let listening = temp_dir.path().join("listening");
        let api_ran = temp_dir.path().join("api-ran");

        write_dependent_ready_config(
            &config_path,
            &api_ran,
            &format!(
                "ready_check = \"test -f '{listening}'\"\n\
                 ready_poll_interval = \"20ms\"\n\
                 ready_timeout = \"10s\"",
                listening = listening.display(),
            ),
        );

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();

        assert_eq!(
            group_status(&engine, "web"),
            GroupStatus::Running,
            "a group whose service is still proving itself has not finished starting"
        );
        assert_eq!(group_status(&engine, "api"), GroupStatus::Waiting);

        for _ in 0..5 {
            engine.check_services().await.unwrap();
            engine.process_task_completions().await;
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            group_status(&engine, "api"),
            GroupStatus::Waiting,
            "a dependent must not start while the check it waits on keeps failing"
        );
        assert!(
            !api_ran.exists(),
            "the dependent's task ran before its dependency could accept work"
        );

        std::fs::write(&listening, "").unwrap();

        let web = pump_until_group(&mut engine, "web", GroupStatus::Ready).await;

        // The dependent's task must finish before the shutdown, which terminates any task
        // still running and would leave its marker unwritten.
        let api = pump_until_group(&mut engine, "api", GroupStatus::Ready).await;
        engine.shutdown().await.unwrap();

        assert_eq!(web, GroupStatus::Ready);
        assert!(
            !engine.is_waiting("api"),
            "the passing check must unblock the dependent"
        );
        assert_eq!(
            api,
            GroupStatus::Ready,
            "the dependent's task must run to completion"
        );
        assert!(
            api_ran.exists(),
            "the dependent never ran once its dependency reported ready"
        );
    }

    #[tokio::test]
    async fn test_a_readiness_timeout_fails_its_group_and_skips_dependents() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let api_ran = temp_dir.path().join("api-ran");

        write_dependent_ready_config(
            &config_path,
            &api_ran,
            "ready_check = \"echo not listening yet >&2; exit 7\"\n\
             ready_poll_interval = \"20ms\"\n\
             ready_timeout = \"200ms\"",
        );

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();

        let web = pump_until_group(&mut engine, "web", GroupStatus::Failed).await;
        let api = group_status(&engine, "api");
        engine.shutdown().await.unwrap();

        assert_eq!(
            web,
            GroupStatus::Failed,
            "the group that broke must say so rather than read as skipped behind itself"
        );
        assert_eq!(api, GroupStatus::Skipped);
        assert!(
            !api_ran.exists(),
            "a dependent behind a service that never came up must not run"
        );
    }

    #[tokio::test]
    async fn test_a_dependent_of_a_service_without_a_ready_check_starts_at_once() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let api_ran = temp_dir.path().join("api-ran");

        write_dependent_ready_config(&config_path, &api_ran, "");

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();

        let web = group_status(&engine, "web");
        assert!(engine.wait_for_tasks().await);
        engine.shutdown().await.unwrap();

        assert_eq!(
            web,
            GroupStatus::Ready,
            "a group with no readiness check anywhere must reach Ready the moment it spawns"
        );
        assert!(
            api_ran.exists(),
            "the dependent must start on spawn, exactly as it always has"
        );
    }

    #[tokio::test]
    async fn test_a_readiness_checked_group_with_no_dependents_still_reaches_ready() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let listening = temp_dir.path().join("listening");
        std::fs::write(&listening, "").unwrap();

        write_ready_check_config(
            &config_path,
            &format!(
                "ready_check = \"test -f '{listening}'\"\n\
                 ready_poll_interval = \"20ms\"\n\
                 ready_timeout = \"10s\"",
                listening = listening.display(),
            ),
        );

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();

        let status = pump_until_group(&mut engine, "hooked", GroupStatus::Ready).await;
        engine.shutdown().await.unwrap();

        assert_eq!(
            status,
            GroupStatus::Ready,
            "a group with nothing downstream still owes itself the transition"
        );
    }

    #[tokio::test]
    async fn test_a_ready_group_stays_ready_while_a_restarted_service_checks_again() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let listening = temp_dir.path().join("listening");
        std::fs::write(&listening, "").unwrap();

        write_ready_check_config(
            &config_path,
            &format!(
                "ready_check = \"test -f '{listening}'\"\n\
                 ready_poll_interval = \"20ms\"\n\
                 ready_timeout = \"10s\"",
                listening = listening.display(),
            ),
        );

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert_eq!(
            pump_until_group(&mut engine, "hooked", GroupStatus::Ready).await,
            GroupStatus::Ready
        );

        std::fs::remove_file(&listening).unwrap();
        engine.restart_process("hooked", "hooked").await.unwrap();

        assert_eq!(
            pump_until_status(&mut engine, ProcessStatus::Starting).await,
            ProcessStatus::Starting
        );
        let status = group_status(&engine, "hooked");
        engine.shutdown().await.unwrap();

        assert_eq!(
            status,
            GroupStatus::Ready,
            "only the first transition is gated; a group already Ready keeps it while a \
             respawned service checks again, the same as it does through a backoff"
        );
    }

    // =========================================================================
    // env_file tests
    // =========================================================================

    fn write_env_file_config(dir: &Path, task_out: &Path, hook_out: &Path) -> PathBuf {
        let config_path = dir.join("zaz.toml");
        let config = format!(
            r#"
[settings]
env_file = "settings.env"

[[group]]
name = "api"
patterns = ["never.txt"]
env_file = "group.env"
env = {{ C = "group-inline" }}

[[group.task]]
name = "show"
command = "printf '%s' \"$A $B $C $D $E\" > '{task_out}'"
env_file = "task.env"
env = {{ E = "task-inline" }}

[[group.service]]
name = "svc"
command = "sleep 30"
cleanup_command = "printf '%s' \"$A $B $C $F\" > '{hook_out}'"
env_file = "service.env"

[[group]]
name = "other"
patterns = ["never.txt"]

[[group.task]]
name = "quiet"
command = "true"
"#,
            task_out = task_out.display(),
            hook_out = hook_out.display(),
        );
        std::fs::write(&config_path, config).unwrap();
        std::fs::write(
            dir.join("settings.env"),
            "A=settings\nB=settings\nC=settings\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("group.env"),
            "B=group-file\nC=group-file\nD=group-file\n",
        )
        .unwrap();
        std::fs::write(dir.join("task.env"), "D=task-file\nE=task-file\n").unwrap();
        std::fs::write(dir.join("service.env"), "F=service-file\n").unwrap();

        config_path
    }

    #[tokio::test]
    async fn test_env_file_values_reach_tasks_services_and_hooks_in_precedence_order() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let task_out = temp_dir.path().join("task.out");
        let hook_out = temp_dir.path().join("hook.out");
        let config_path = write_env_file_config(temp_dir.path(), &task_out, &hook_out);

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);

        for _ in 0..200 {
            engine.check_services().await.unwrap();
            if hook_out.exists() && !std::fs::read_to_string(&hook_out).unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        assert_eq!(
            std::fs::read_to_string(&task_out).unwrap(),
            "settings group-file group-inline task-file task-inline"
        );
        assert_eq!(
            std::fs::read_to_string(&hook_out).unwrap(),
            "settings group-file group-inline service-file"
        );

        engine.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_reload_after_env_file_edit_rebuilds_only_the_affected_group() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let task_out = temp_dir.path().join("task.out");
        let hook_out = temp_dir.path().join("hook.out");
        let config_path = write_env_file_config(temp_dir.path(), &task_out, &hook_out);

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);

        match engine.reload_config().await {
            ReloadResult::Success { modified, .. } => assert!(modified.is_empty(), "{modified:?}"),
            other => panic!("expected reload success, got {:?}", other),
        }

        std::fs::write(temp_dir.path().join("task.env"), "D=edited\nE=task-file\n").unwrap();

        match engine.reload_config().await {
            ReloadResult::Success { modified, .. } => assert_eq!(modified, vec!["api"]),
            other => panic!("expected reload success, got {:?}", other),
        }
        assert!(engine.wait_for_tasks().await);

        assert_eq!(
            std::fs::read_to_string(&task_out).unwrap(),
            "settings group-file group-inline edited task-inline"
        );

        engine.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_reload_after_settings_env_file_edit_rebuilds_every_group() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let task_out = temp_dir.path().join("task.out");
        let hook_out = temp_dir.path().join("hook.out");
        let config_path = write_env_file_config(temp_dir.path(), &task_out, &hook_out);

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);

        std::fs::write(
            temp_dir.path().join("settings.env"),
            "A=edited\nB=settings\nC=settings\n",
        )
        .unwrap();

        match engine.reload_config().await {
            ReloadResult::Success { mut modified, .. } => {
                modified.sort();
                assert_eq!(modified, vec!["api", "other"]);
            }
            other => panic!("expected reload success, got {:?}", other),
        }
        assert!(engine.wait_for_tasks().await);

        assert!(std::fs::read_to_string(&task_out)
            .unwrap()
            .starts_with("edited "));

        engine.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_reload_with_a_missing_env_file_fails_and_keeps_the_running_config() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let task_out = temp_dir.path().join("task.out");
        let hook_out = temp_dir.path().join("hook.out");
        let config_path = write_env_file_config(temp_dir.path(), &task_out, &hook_out);

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        let before = engine.evaluated.clone();

        let removed = temp_dir.path().join("group.env");
        std::fs::remove_file(&removed).unwrap();

        match engine.reload_config().await {
            ReloadResult::Failed(message) => {
                assert!(message.contains("env_file_missing"), "{message}");
                assert!(
                    message.contains(&removed.display().to_string()),
                    "{message}"
                );
                assert!(message.contains("group 'api' env_file"), "{message}");
                assert!(
                    message.contains(&config_path.display().to_string()),
                    "{message}"
                );
            }
            other => panic!("expected reload failure, got {:?}", other),
        }

        assert_eq!(engine.evaluated, before);

        engine.shutdown().await.unwrap();
    }

    #[test]
    fn test_engine_start_with_a_malformed_env_file_is_a_coded_error() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        std::fs::write(
            &config_path,
            "[[group]]\nname = \"a\"\nenv_file = \"bad.env\"\n\n[[group.task]]\ncommand = \"true\"\n",
        )
        .unwrap();
        std::fs::write(temp_dir.path().join("bad.env"), "TOKEN=a b\n").unwrap();

        let Err(err) = Engine::new(&config_path) else {
            panic!("expected the engine to refuse a malformed env_file");
        };

        let message = err.to_string();
        assert!(
            message.contains("env_file_unquoted_whitespace"),
            "{message}"
        );
        assert!(message.contains("line 1"), "{message}");
        assert!(!message.contains("TOKEN"), "{message}");
    }

    // =========================================================================
    // Times in state
    // =========================================================================

    fn at(millis: u64) -> Option<EpochMillis> {
        Some(EpochMillis::from_millis(millis))
    }

    /// Swap `groups` in for the running ones the way a reload does, without running them.
    pub(super) fn rebuild_for_test(engine: &mut Engine, groups: Vec<Group>) {
        let new_config = test_config(groups);
        let diff = compute_config_diff(
            &engine.config,
            &engine.evaluated,
            &new_config,
            &engine.evaluated,
        );
        let staged = engine.stage_groups(&new_config, &engine.evaluated).unwrap();

        engine.config = new_config;
        engine.commit_groups(staged, &diff);
    }

    /// Record a finished run on `process`, as a completion would.
    fn finish_run(process: &mut ProcessState, started: u64, finished: u64, exit_code: i32) {
        process.status = if exit_code == 0 {
            ProcessStatus::Success
        } else {
            ProcessStatus::Failed
        };
        process.exit_code = Some(exit_code);
        process.duration_ms = Some(finished - started);
        process.last_started_at = at(started);
        process.last_finished_at = at(finished);
    }

    fn task<'a>(engine: &'a Engine, group: &str, name: &str) -> &'a ProcessState {
        engine.groups[group]
            .state
            .tasks
            .iter()
            .find(|t| t.name == name)
            .unwrap()
    }

    fn service<'a>(engine: &'a Engine, group: &str, name: &str) -> &'a ProcessState {
        engine.groups[group]
            .state
            .services
            .iter()
            .find(|t| t.name == name)
            .unwrap()
    }

    /// Pins a result to the process that ran it. A completion that landed by the index the task
    /// had at spawn would write the straggler's result onto `b`, the task a reload moved into
    /// that slot. It also pins the queued rerun to the right task.
    #[tokio::test]
    async fn a_completion_after_a_reorder_lands_on_the_task_with_its_name() {
        let mut engine =
            create_test_engine(vec![test_group_with_command("g", &["a", "b"], "true")]);

        engine.running_tasks.insert("g:a".to_string());
        engine.groups.get_mut("g").unwrap().state.tasks[0].status = ProcessStatus::Running;
        rebuild_for_test(
            &mut engine,
            vec![test_group_with_command("g", &["b", "a"], "true")],
        );

        engine
            .pending_tasks
            .insert("g:a".to_string(), Default::default());
        engine
            .task_completion_tx
            .send(task_completion("g", "a", false))
            .await
            .unwrap();
        engine.process_task_completions().await;

        let a = task(&engine, "g", "a");
        assert_eq!(a.status, ProcessStatus::Running, "the queued rerun started");
        assert!(a.last_started_at.is_some());
        assert_eq!(a.exit_code, Some(1), "the straggler's result");
        assert_eq!(a.last_finished_at, at(1_000));
        assert!(a.last_finish_carried);

        let b = task(&engine, "g", "b");
        assert_eq!(b.status, ProcessStatus::Pending);
        assert_eq!(b.exit_code, None);
        assert_eq!(b.last_started_at, None);
        assert_eq!(b.last_finished_at, None);
        assert!(!b.last_finish_carried);

        assert!(engine.wait_for_tasks().await);
        let a = task(&engine, "g", "a");
        assert_eq!(a.status, ProcessStatus::Success);
        assert_eq!(a.exit_code, Some(0));
        assert!(
            !a.last_finish_carried,
            "the rerun's finish clears the marker"
        );
        assert_eq!(task(&engine, "g", "b").status, ProcessStatus::Pending);
    }

    #[tokio::test]
    async fn a_completion_for_a_task_the_rebuild_dropped_is_discarded() {
        let mut engine = create_test_engine(vec![test_group_with_command(
            "g",
            &["gone", "kept"],
            "true",
        )]);
        engine.running_tasks.insert("g:gone".to_string());
        engine
            .pending_tasks
            .insert("g:gone".to_string(), Default::default());
        rebuild_for_test(
            &mut engine,
            vec![test_group_with_command("g", &["kept"], "true")],
        );

        engine
            .task_completion_tx
            .send(task_completion("g", "gone", false))
            .await
            .unwrap();
        engine.process_task_completions().await;

        let kept = task(&engine, "g", "kept");
        assert_eq!(kept.status, ProcessStatus::Pending);
        assert_eq!(kept.exit_code, None);
        assert_eq!(kept.last_finished_at, None);
        assert!(engine.running_tasks.is_empty());
        assert!(engine.pending_tasks.is_empty());
    }

    /// The other task finishes while the removed task's run is still counted as running, so
    /// the group cannot settle then. The dropped straggler that finishes last must still
    /// recompute the group, or it stays unsettled with nothing left to run.
    #[tokio::test]
    async fn a_dropped_straggler_that_finishes_last_still_settles_the_group() {
        let mut engine =
            create_test_engine(vec![test_group_with_command("g", &["a", "b"], "true")]);

        engine.running_tasks.insert("g:a".to_string());
        engine.running_tasks.insert("g:b".to_string());
        rebuild_for_test(
            &mut engine,
            vec![test_group_with_command("g", &["b"], "true")],
        );

        // The rebuilt group is running its own `b`, as `spawn_group_tasks` leaves a group. That
        // run's result carries the group's current generation, and the dropped `a` is an earlier
        // instance's straggler.
        let generation = engine.groups["g"].generation;
        engine.groups.get_mut("g").unwrap().state.status = GroupStatus::Running;

        let mut current = task_completion("g", "b", true);
        current.generation = generation;
        engine.task_completion_tx.send(current).await.unwrap();
        engine
            .task_completion_tx
            .send(task_completion("g", "a", true))
            .await
            .unwrap();
        engine.process_task_completions().await;

        assert_eq!(engine.groups["g"].state.status, GroupStatus::Ready);
        assert_eq!(task(&engine, "g", "b").status, ProcessStatus::Success);
        assert!(engine.running_tasks.is_empty());
    }

    /// A service that now holds the name of the old task is a different process. The task's
    /// result describes nothing the service did.
    #[tokio::test]
    async fn a_completion_for_a_name_that_became_a_service_is_discarded() {
        let mut engine = create_test_engine(vec![test_group_with_command("g", &["x"], "true")]);
        engine.running_tasks.insert("g:x".to_string());

        let mut as_service = test_group_with_command("g", &[], "true");
        as_service.services = vec![ServiceCommand::new("x", "sleep 30")];
        rebuild_for_test(&mut engine, vec![as_service]);

        engine
            .task_completion_tx
            .send(task_completion("g", "x", false))
            .await
            .unwrap();
        engine.process_task_completions().await;

        // The straggler belongs to an earlier instance of a group that has not run yet, so it
        // starts nothing. The task's result must not appear on the service either.
        let x = service(&engine, "g", "x");
        assert_ne!(x.status, ProcessStatus::Success);
        assert_ne!(x.status, ProcessStatus::Failed);
        assert_eq!(x.exit_code, None);
        assert_eq!(x.last_finished_at, None);

        engine.shutdown().await.unwrap();
    }

    #[test]
    fn a_rebuild_carries_the_last_finished_run_by_name() {
        let mut group = test_group_with_command("g", &["a", "b"], "true");
        group.services = vec![ServiceCommand::new("svc", "sleep 30")];
        let mut engine = create_test_engine(vec![group.clone()]);

        {
            let state = &mut engine.groups.get_mut("g").unwrap().state;
            finish_run(&mut state.tasks[0], 10, 20, 0);
            finish_run(&mut state.tasks[1], 30, 45, 1);
            finish_run(&mut state.services[0], 50, 60, 2);
            state.tasks[1].pid = Some(77);
        }

        let mut rebuilt = test_group_with_command("g", &["b", "a"], "true");
        rebuilt.services = group.services.clone();
        rebuilt.patterns = vec!["*.rs".to_string()];
        rebuild_for_test(&mut engine, vec![rebuilt]);

        let a = task(&engine, "g", "a");
        assert_eq!(a.last_finished_at, at(20));
        assert_eq!(a.exit_code, Some(0));
        assert_eq!(a.duration_ms, Some(10));
        assert!(a.last_finish_carried);

        let b = task(&engine, "g", "b");
        assert_eq!(b.last_finished_at, at(45));
        assert_eq!(b.exit_code, Some(1));
        assert_eq!(b.duration_ms, Some(15));
        assert!(b.last_finish_carried);

        let svc = service(&engine, "g", "svc");
        assert_eq!(svc.last_finished_at, at(60));
        assert_eq!(svc.exit_code, Some(2));
        assert_eq!(svc.duration_ms, Some(10));
        assert!(svc.last_finish_carried);

        for process in [a, b, svc] {
            assert_eq!(
                process.status,
                ProcessStatus::Pending,
                "status is the rebuild's"
            );
            assert_eq!(process.pid, None);
            assert_eq!(process.last_started_at, None, "the start is the rebuild's");
        }
        assert_eq!(engine.groups["g"].state.status, GroupStatus::Pending);
    }

    #[test]
    fn a_rebuild_carries_nothing_for_an_added_removed_renamed_or_re_kinded_process() {
        let mut old =
            test_group_with_command("g", &["keep", "removed", "old_name", "to_service"], "true");
        old.services = vec![ServiceCommand::new("to_task", "sleep 30")];
        let mut engine = create_test_engine(vec![old]);

        {
            let state = &mut engine.groups.get_mut("g").unwrap().state;
            for process in state.tasks.iter_mut().chain(state.services.iter_mut()) {
                finish_run(process, 100, 200, 0);
            }
        }

        let mut new =
            test_group_with_command("g", &["keep", "added", "new_name", "to_task"], "true");
        new.services = vec![ServiceCommand::new("to_service", "sleep 30")];
        rebuild_for_test(&mut engine, vec![new]);

        assert!(task(&engine, "g", "keep").last_finish_carried);

        for name in ["added", "new_name", "to_task"] {
            let process = task(&engine, "g", name);
            assert_eq!(process.last_finished_at, None, "{name}");
            assert_eq!(process.exit_code, None, "{name}");
            assert_eq!(process.duration_ms, None, "{name}");
            assert!(!process.last_finish_carried, "{name}");
        }

        let process = service(&engine, "g", "to_service");
        assert_eq!(process.last_finished_at, None);
        assert_eq!(process.exit_code, None);
        assert!(!process.last_finish_carried);
    }

    #[test]
    fn a_rebuild_marks_nothing_for_a_process_that_never_finished() {
        let mut engine = create_test_engine(vec![test_group_with_command("g", &["t"], "true")]);

        let mut rebuilt = test_group_with_command("g", &["t"], "true");
        rebuilt.patterns = vec!["*.rs".to_string()];
        rebuild_for_test(&mut engine, vec![rebuilt]);

        let t = task(&engine, "g", "t");
        assert_eq!(t.last_finished_at, None);
        assert!(!t.last_finish_carried);
    }

    /// A busy daemon answers from a snapshot, so the marker has to travel in the state it
    /// copies. The straggler and its rerun are decided by the generation, not by comparing times.
    #[tokio::test]
    async fn the_carried_marker_reads_right_in_the_busy_snapshot() {
        let mut engine = create_test_engine(vec![test_group_with_command("g", &["t"], "true")]);

        engine.running_tasks.insert("g:t".to_string());
        engine.groups.get_mut("g").unwrap().state.tasks[0].status = ProcessStatus::Running;

        let mut rebuilt = test_group_with_command("g", &["t"], "true");
        rebuilt.patterns = vec!["*.rs".to_string()];
        rebuild_for_test(&mut engine, vec![rebuilt]);
        assert!(engine.groups["g"].generation > 0);

        engine
            .pending_tasks
            .insert("g:t".to_string(), Default::default());
        engine
            .task_completion_tx
            .send(task_completion("g", "t", true))
            .await
            .unwrap();
        engine.process_task_completions().await;

        let snapshot = engine.busy_snapshot();
        let t = snapshot.state.borrow().groups["g"].tasks[0].clone();
        assert_eq!(t.status, ProcessStatus::Running);
        assert_eq!(t.last_finished_at, at(1_000));
        assert!(
            t.last_finish_carried,
            "a straggler stays marked while its rerun runs"
        );

        assert!(engine.wait_for_tasks().await);

        let snapshot = engine.busy_snapshot();
        let t = snapshot.state.borrow().groups["g"].tasks[0].clone();
        assert_ne!(t.last_finished_at, at(1_000));
        assert!(
            !t.last_finish_carried,
            "the rerun's finish clears the marker"
        );
    }

    /// A first start reports `Running` from the moment its groups are built, before startup runs.
    /// Catches a host that answers `Starting` to a request that lands ahead of the first poll.
    #[tokio::test]
    async fn the_daemon_reads_running_before_startup_is_first_polled() {
        let mut engine = create_test_engine(vec![test_group_with_command("g", &["t"], "true")]);
        assert_eq!(
            engine.busy_snapshot().state.borrow().status,
            DaemonStatus::Starting
        );

        engine.mark_running();

        let snapshot = engine.busy_snapshot();
        assert_eq!(snapshot.state.borrow().status, DaemonStatus::Running);
        assert_eq!(snapshot.env.status, DaemonStatus::Running);
    }

    /// The commit publishes the rebuilt groups, so status shows a rebuilt group that has not
    /// started yet. Catches a commit that leaves the old group's state in the published copy.
    #[test]
    fn a_commit_publishes_the_rebuilt_groups_before_they_start() {
        let mut engine = create_test_engine(vec![test_group_with_command("g", &["t"], "true")]);
        engine.groups.get_mut("g").unwrap().state.status = GroupStatus::Ready;
        let state = engine.busy_snapshot().state;
        assert_eq!(state.borrow().groups["g"].status, GroupStatus::Ready);

        let mut rebuilt = test_group_with_command("g", &["t"], "true");
        rebuilt.patterns = vec!["*.rs".to_string()];
        rebuild_for_test(&mut engine, vec![rebuilt]);

        assert_eq!(state.borrow().groups["g"].status, GroupStatus::Pending);
    }

    /// Each service of a group publishes as it starts, so status shows the first one running while
    /// the next waits out its delay. Catches a group that publishes only once all its services
    /// have started.
    #[tokio::test]
    async fn status_shows_the_first_service_running_while_the_next_waits_out_its_delay() {
        let mut waits = ServiceCommand::new("waits", "sleep 30");
        // Nothing advances the clock, so the delay never passes while the test observes.
        waits.delay = Some(zaz_config::HumanDuration::from_millis(3_600_000));
        let mut group = test_service_group("g", "sleep 30");
        group.services.push(waits);
        let mut engine = create_test_engine(vec![group]);

        let mut state = engine.busy_snapshot().state;
        let observer = async {
            loop {
                state.changed().await.unwrap();

                let group = state.borrow_and_update().groups["g"].clone();
                if group.services[0].status == ProcessStatus::Running {
                    return group;
                }
            }
        };
        let observed = async {
            tokio::time::timeout(Duration::from_secs(10), observer)
                .await
                .expect("status never showed the first service running")
        };

        let (started, group) = tokio::join!(engine.startup(), observed);
        started.unwrap();

        assert!(group.services[0].pid.is_some());
        assert_eq!(group.services[1].status, ProcessStatus::Pending);
        assert_eq!(group.services[1].pid, None);

        engine.shutdown().await.unwrap();
    }

    /// A wait that fails after the spawn leaves the end of a process that did run unknown. Catches
    /// one recorded as a process that never ran.
    #[test]
    fn a_failed_wait_is_told_apart_from_a_failed_spawn() {
        let failed = || Err(ProcessError::Pty("the wait failed".to_string()));

        assert!(matches!(
            observed_end(&failed(), false),
            Some(RunEnd::Unobserved(why)) if why.contains("the wait failed")
        ));
        assert!(matches!(
            observed_end(&failed(), true),
            Some(RunEnd::NeverSpawned(_))
        ));
    }

    #[tokio::test]
    async fn a_rerun_replaces_the_start_and_the_previous_finish_stays_until_it_ends() {
        let mut engine = create_test_engine(vec![test_group_with_command("g", &["t"], "true")]);
        engine.set_clock(SteppingClock::new(1_000, 1_000));

        engine.restart_process("g", "t").await.unwrap();
        assert_eq!(task(&engine, "g", "t").last_started_at, at(1_000));
        assert_eq!(task(&engine, "g", "t").last_finished_at, None);
        assert!(engine.wait_for_tasks().await);

        let first = task(&engine, "g", "t");
        assert_eq!(first.last_started_at, at(1_000));
        assert_eq!(first.last_finished_at, at(2_000));
        assert!(!first.last_finish_carried);

        engine.restart_process("g", "t").await.unwrap();
        let during = task(&engine, "g", "t");
        assert_eq!(during.status, ProcessStatus::Running);
        assert_eq!(
            during.last_started_at,
            at(3_000),
            "the rerun replaced the start"
        );
        assert_eq!(
            during.last_finished_at,
            at(2_000),
            "the previous finish stays"
        );
        assert_eq!(during.exit_code, Some(0));

        assert!(engine.wait_for_tasks().await);
        let second = task(&engine, "g", "t");
        assert_eq!(second.last_started_at, at(3_000));
        assert_eq!(second.last_finished_at, at(4_000));
    }

    /// Catches a limit stop reported by its exit code alone, which reads as the command's own
    /// failure, and a restart's stop reported at all.
    #[test]
    fn a_limit_stop_chooses_a_failure_notification_that_names_the_limit() {
        use crate::notify::NotifyEvent;

        let completion = |success| TaskCompletion {
            task_id: "g:t".to_string(),
            group_name: "g".to_string(),
            task_name: "t".to_string(),
            success,
            status: ProcessStatus::Failed,
            duration_ms: Some(1),
            exit_code: Some(0),
            finished_at: EpochMillis::from_millis(0),
            generation: 0,
        };
        let limit = StopReason::Limit(limits::RunLimit::Set(Duration::from_millis(600)));

        let event = completion_event(&completion(false), Some(limit)).unwrap();
        assert!(
            matches!(
                event,
                NotifyEvent::TaskFailed { run_timeout: Some(named), .. }
                    if named == Duration::from_millis(600)
            ),
            "{event:?}"
        );

        let event = completion_event(&completion(false), None).unwrap();
        assert!(
            matches!(
                event,
                NotifyEvent::TaskFailed {
                    run_timeout: None,
                    ..
                }
            ),
            "{event:?}"
        );

        assert!(completion_event(&completion(false), Some(StopReason::Restart)).is_none());
    }

    /// The clock reads 5000 when the process exits and 9000 when the completion is drained, as
    /// after an apply that held the engine. The finish must be the exit time.
    #[tokio::test]
    async fn a_task_finish_is_the_exit_time_even_when_the_drain_is_late() {
        let mut engine = create_test_engine(vec![test_group_with_command("g", &["t"], "true")]);
        let clock = ManualClock::at(5_000);
        let registry = GroupRegistry::new();

        let ctx = TaskExecutionContext {
            task_id: "g:t".to_string(),
            group_name: "g".to_string(),
            task_name: "t".to_string(),
            generation: engine.groups["g"].generation,
            command: engine.command_for("g", "true", &RunFiles::every()).unwrap(),
            started_at: EpochMillis::now(),
            recorder: Recorder::default(),
            stop_cause: Arc::default(),
            executor: engine.groups["g"].task_executor(0),
            silence: zaz_config::Silence::None,
            _reservation: registry.reserve(),
            groups: registry,
            clock: clock.clone(),
            watch: RunRecord::new(
                "g",
                "t",
                limits::RunLimit::Auto,
                &RunFiles::every(),
                WARN_AFTER,
                TERMINATE_GRACE,
            )
            .1,
            console: None,
            notifier: engine.notifier.clone(),
        };
        let log_tx = TaskLogSender {
            tx: engine.log_sender(),
            wake: Arc::new(Notify::new()),
            held: None,
        };
        let completion = execute_task(ctx, log_tx).await;
        assert_eq!(completion.finished_at, EpochMillis::from_millis(5_000));

        clock.set(9_000);
        engine.set_clock(clock);
        engine.running_tasks.insert("g:t".to_string());
        engine.task_completion_tx.send(completion).await.unwrap();
        engine.process_task_completions().await;

        assert_eq!(task(&engine, "g", "t").last_finished_at, at(5_000));
    }

    #[tokio::test]
    async fn a_service_records_its_spawn_and_then_its_exit() {
        let mut engine = create_test_engine(vec![test_service_group("svc", "exit 0")]);
        engine.set_clock(SteppingClock::new(1_000, 1_000));

        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        assert_eq!(
            service(&engine, "svc", "service").last_started_at,
            at(1_000)
        );
        assert_eq!(service(&engine, "svc", "service").last_finished_at, None);

        wait_for_service_exit(&mut engine, "svc").await;

        let exited = service(&engine, "svc", "service");
        assert_eq!(exited.status, ProcessStatus::Backoff);
        assert_eq!(exited.pid, None);
        assert_eq!(exited.last_started_at, at(1_000));
        assert_eq!(exited.last_finished_at, at(2_000));
        assert_eq!(exited.exit_code, Some(0));
        assert!(exited.duration_ms.is_some());
        assert!(!exited.last_finish_carried);

        engine.shutdown().await.unwrap();
    }

    /// A requested restart respawns in the same poll that sees the old run exit, however often
    /// it is asked for. Catches a respawn that waits out the crash backoff, which a signal death
    /// within 8 s of the spawn would otherwise double each time. A poll that reads `Backoff` is
    /// such a wait.
    #[tokio::test]
    async fn repeated_restarts_respawn_at_once_without_a_crash_backoff() {
        let mut engine = create_test_engine(vec![test_service_group("svc", "sleep 30")]);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);

        for round in 0..3 {
            let old_pid = service(&engine, "svc", "service").pid;
            assert!(
                old_pid.is_some(),
                "round {round}: the service is not running"
            );

            engine.restart_process("svc", "service").await.unwrap();

            let mut respawned = false;
            for _ in 0..200 {
                engine.check_services().await.unwrap();

                let process = service(&engine, "svc", "service");
                assert_ne!(
                    process.status,
                    ProcessStatus::Backoff,
                    "round {round}: the requested restart waits out a backoff"
                );
                if process.pid.is_some() && process.pid != old_pid {
                    respawned = true;
                    break;
                }

                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert!(respawned, "round {round}: the service never respawned");
        }

        engine.shutdown().await.unwrap();
    }

    async fn wait_for_service_exit(engine: &mut Engine, group: &str) {
        for _ in 0..200 {
            engine.check_services().await.unwrap();
            if service(engine, group, "service").status == ProcessStatus::Backoff {
                return;
            }

            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        panic!("the service never exited");
    }

    /// A restart signal does not spawn anything. The start moves when the respawn happens, and
    /// the finish of the run the signal ended stays.
    #[tokio::test]
    async fn a_restart_signal_does_not_move_the_start_until_the_respawn() {
        let mut engine = create_test_engine(vec![test_service_group("svc", "sleep 30")]);
        engine.set_clock(SteppingClock::new(1_000, 1_000));

        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        assert_eq!(
            service(&engine, "svc", "service").last_started_at,
            at(1_000)
        );

        engine.restart_process("svc", "service").await.unwrap();
        assert_eq!(
            service(&engine, "svc", "service").last_started_at,
            at(1_000),
            "a signal is not a spawn"
        );

        // A requested restart respawns in the poll that reaps the exit, so no poll sees the
        // service down. The clock's order shows the exit was stamped before the respawn.
        let mut finished = false;
        for _ in 0..200 {
            engine.check_services().await.unwrap();
            if service(&engine, "svc", "service")
                .last_finished_at
                .is_some()
            {
                finished = true;
                break;
            }

            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(finished, "the service never exited");

        let respawned = service(&engine, "svc", "service");
        assert_eq!(
            respawned.last_started_at,
            at(3_000),
            "the respawn replaced the start"
        );
        assert_eq!(
            respawned.last_finished_at,
            at(2_000),
            "the previous finish stays"
        );
        assert!(respawned.pid.is_some());

        engine.shutdown().await.unwrap();
    }

    /// Nothing watches the old child once the reload drops its group, so the reload stamps the
    /// finish. Its exit was never observed, so no exit code or duration is invented.
    #[tokio::test]
    async fn a_service_stopped_by_a_reload_carries_its_finish_without_an_exit_code() {
        let mut engine = create_test_engine(vec![test_service_group("svc", "sleep 30")]);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);

        {
            let process = &mut engine.groups.get_mut("svc").unwrap().state.services[0];
            assert!(process.pid.is_some());
            process.exit_code = Some(9);
            process.duration_ms = Some(9);
        }
        engine.set_clock(ManualClock::at(7_000));

        let mut changed = test_service_group("svc", "sleep 31");
        changed.patterns = vec!["*.rs".to_string()];
        let evaluated = engine.evaluated.clone();
        let result = engine
            .apply_prepared(Prepared {
                config: test_config(vec![changed]),
                evaluated,
            })
            .await;
        assert!(matches!(result, ReloadResult::Success { .. }), "{result:?}");

        let carried = service(&engine, "svc", "service");
        assert_eq!(carried.last_finished_at, at(7_000));
        assert_eq!(carried.exit_code, None);
        assert_eq!(carried.duration_ms, None);
        assert!(carried.last_finish_carried);

        engine.shutdown().await.unwrap();
    }

    /// An engine whose one PTY service has exited with no poll having seen it.
    async fn crashed_and_unpolled() -> KillOnDrop {
        let group: Group = test_service_group("svc", "exit 0");
        let mut engine = create_test_engine(vec![group]);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);

        for _ in 0..500 {
            if !engine.groups.get_mut("svc").unwrap().services[0].is_running() {
                return engine;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        panic!("the service never exited");
    }

    #[tokio::test]
    async fn a_reload_does_not_signal_a_crashed_service_it_already_reaped() {
        let mut engine = crashed_and_unpolled().await;
        let logged = Logged::capture();

        let mut changed = test_service_group("svc", "sleep 31");
        changed.patterns = vec!["*.rs".to_string()];
        let evaluated = engine.evaluated.clone();
        engine
            .apply_prepared(Prepared {
                config: test_config(vec![changed]),
                evaluated,
            })
            .await;

        assert_eq!(logged.count("failed to stop service during reload"), 0);
        engine.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_shutdown_does_not_signal_a_crashed_service_it_already_reaped() {
        let mut engine = crashed_and_unpolled().await;
        let logged = Logged::capture();

        engine.shutdown().await.unwrap();

        assert_eq!(logged.count("could not signal the service to stop"), 0);
    }

    /// Something else reaped the service's pid, so its status is gone. Catches that being treated
    /// as a failed check on every poll, which never restarts the service.
    #[tokio::test]
    async fn a_service_whose_status_was_lost_is_still_restarted() {
        let mut engine = create_test_engine(vec![test_service_group("svc", "sleep 30")]);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);

        let pid = engine.groups["svc"].state.services[0].pid.unwrap();
        let pid = nix::unistd::Pid::from_raw(pid as i32);
        nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL).unwrap();
        nix::sys::wait::waitpid(pid, None).unwrap();

        for _ in 0..100 {
            engine.check_services().await.unwrap();
            if engine.groups["svc"].pending_starts[0].is_some() {
                engine.shutdown().await.unwrap();
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        panic!("no restart was scheduled");
    }

    /// An exit the service loop already recorded is the whole record. A reload that stops the
    /// group afterwards must not stamp a second finish over it.
    #[tokio::test]
    async fn a_reload_keeps_the_record_of_an_exit_already_observed() {
        let mut engine = create_test_engine(vec![test_service_group("svc", "sleep 30")]);

        {
            let process = &mut engine.groups.get_mut("svc").unwrap().state.services[0];
            finish_run(process, 100, 200, 4);
            process.status = ProcessStatus::Backoff;
            process.pid = None;
        }
        engine.set_clock(ManualClock::at(7_000));

        let mut changed = test_service_group("svc", "sleep 31");
        changed.patterns = vec!["*.rs".to_string()];
        let evaluated = engine.evaluated.clone();
        engine
            .apply_prepared(Prepared {
                config: test_config(vec![changed]),
                evaluated,
            })
            .await;

        let carried = service(&engine, "svc", "service");
        assert_eq!(carried.last_finished_at, at(200));
        assert_eq!(carried.exit_code, Some(4));
        assert_eq!(carried.duration_ms, Some(100));

        engine.shutdown().await.unwrap();
    }

    #[test]
    fn an_engine_stamps_the_daemon_start_at_construction() {
        let engine = create_test_engine(vec![]);

        assert!(engine.state().daemon_started_at.is_some());
    }

    /// A clock that reads before the Unix epoch must not take the daemon down. The stamp
    /// saturates to zero.
    #[tokio::test]
    async fn a_clock_before_the_epoch_stamps_zero_and_never_panics() {
        #[derive(Debug)]
        struct BeforeTheEpoch;

        impl crate::time::WallClock for BeforeTheEpoch {
            fn now(&self) -> EpochMillis {
                EpochMillis::from_system_time(
                    std::time::UNIX_EPOCH - Duration::from_secs(86_400 * 365),
                )
            }
        }

        let mut engine = create_test_engine(vec![]);
        engine.set_clock(std::sync::Arc::new(BeforeTheEpoch));

        engine.route_changes(Vec::new()).await.unwrap();

        assert_eq!(engine.state().last_change, at(0));
    }

    /// The last change is when the file was saved, also for a save that only feeds an environment, and
    /// for one that waits for a refresh. Catches a source save that leaves the time as it was, and a
    /// held save that moves it when it is released.
    #[tokio::test]
    async fn a_save_moves_the_last_change_when_it_arrives() {
        let mut group = test_service_group("g", "sleep 30");
        group.patterns = vec!["*.txt".to_string()];
        let mut engine = create_test_engine(vec![group]);
        let save = |name: &str, is_source: bool| {
            let path = engine.config_path.parent().unwrap().join(name);

            FileEvent {
                source: is_source.then(|| path.clone()),
                path,
                kind: zaz_watch::FileEventKind::Modified,
            }
        };
        let (source, matched) = (save(".env", true), save("a.txt", false));

        engine.set_clock(ManualClock::at(1_000));
        engine.route_changes(vec![source]).await.unwrap();
        assert_eq!(engine.state_tx.borrow().last_change, at(1_000));

        engine.stale_groups.insert("g".to_string());
        engine.set_clock(ManualClock::at(2_000));
        engine.route_changes(vec![matched]).await.unwrap();
        assert_eq!(engine.state_tx.borrow().last_change, at(2_000));

        engine.set_clock(ManualClock::at(3_000));
        engine.release_held().await;
        assert_eq!(engine.state_tx.borrow().last_change, at(2_000));

        engine.shutdown().await.unwrap();
    }

    // =========================================================================
    // Silenced lines are stored and marked
    // =========================================================================

    /// Pump the log channel until `process` has `wanted` lines from a process, or fail after
    /// 10 seconds with what it holds.
    async fn wait_for_process_lines(
        engine: &mut Engine,
        process: &str,
        wanted: usize,
    ) -> Vec<LogLine> {
        let mut lines = Vec::new();
        for _ in 0..400 {
            engine.process_incoming_logs().unwrap();
            lines = engine
                .get_logs(process, None)
                .unwrap()
                .into_iter()
                .filter(|line| line.source == crate::LogSource::Process)
                .collect();
            if lines.len() >= wanted {
                return lines;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        panic!("{process} never reached {wanted} process lines, held {lines:?}");
    }

    /// A task stores every stdout and stderr line under each `silence`, and marks a line exactly
    /// when `silence` names its stream or is `all`. Lines the daemon writes stay unmarked.
    /// Catches a line dropped before storage, and a mark on the wrong stream.
    #[tokio::test]
    async fn a_task_stores_every_line_and_marks_it_by_its_stream() {
        use tempfile::TempDir;

        // Each stream of a task. The rule over every value is the `is_silenced` table's.
        let cases = [("stdout", [true, false]), ("stderr", [false, true])];

        for (silence, [out_marked, err_marked]) in cases {
            let temp_dir = TempDir::new().unwrap();
            let config_path = temp_dir.path().join("zaz.toml");
            std::fs::write(
                &config_path,
                format!(
                    r#"
[[group]]
name = "g"
patterns = ["*.never-matches"]

[[group.task]]
name = "t"
command = "echo out; echo err >&2"
silence = "{silence}"
"#
                ),
            )
            .unwrap();

            let mut engine = guarded_engine(&config_path);
            engine.startup().await.unwrap();
            assert!(engine.wait_for_tasks().await);
            engine.process_incoming_logs().unwrap();

            let all = engine.get_logs("t", None).unwrap();
            let marked = |content: &str| {
                all.iter()
                    .find(|line| line.content == content)
                    .unwrap_or_else(|| panic!("{silence}: {content:?} was not stored: {all:?}"))
                    .silenced
            };

            assert_eq!(marked("out"), out_marked, "{silence}: stdout");
            assert_eq!(marked("err"), err_marked, "{silence}: stderr");
            assert!(
                all.iter()
                    .filter(|line| line.source == crate::LogSource::Daemon)
                    .all(|line| !line.silenced),
                "{silence}: a daemon line was marked: {all:?}"
            );
            assert!(
                all.iter()
                    .any(|line| line.content.starts_with("completed in")),
                "{silence}: the completion line was not stored: {all:?}"
            );
        }
    }

    /// A service's own output honors `silence` by stream. A `no_pty` service logs its two streams
    /// apart. A PTY service logs one combined stream, which only `all` hides.
    #[tokio::test]
    async fn a_services_own_output_is_marked_by_the_rule_for_its_streams() {
        use tempfile::TempDir;

        // (silence, no_pty, marked): each pipe stream, and the PTY's combined stream.
        let cases = [
            ("stdout", true, [true, false]),
            ("stderr", true, [false, true]),
            ("all", false, [true, true]),
        ];

        for (silence, no_pty, expected) in cases {
            let temp_dir = TempDir::new().unwrap();
            let config_path = temp_dir.path().join("zaz.toml");
            std::fs::write(
                &config_path,
                format!(
                    r#"
[[group]]
name = "g"
patterns = ["*.never-matches"]

[[group.service]]
name = "s"
command = "echo out; echo err >&2; sleep 60"
no_pty = {no_pty}
silence = "{silence}"
"#
                ),
            )
            .unwrap();

            let mut engine = guarded_engine(&config_path);
            engine.startup().await.unwrap();
            assert!(engine.wait_for_tasks().await);

            let lines = wait_for_process_lines(&mut engine, "s", 2).await;
            engine.shutdown().await.unwrap();

            for (content, expected) in ["out", "err"].into_iter().zip(expected) {
                let line = lines
                    .iter()
                    .find(|line| line.content == content)
                    .unwrap_or_else(|| panic!("{silence} no_pty={no_pty}: {content:?} missing"));
                assert_eq!(
                    line.silenced, expected,
                    "{silence} no_pty={no_pty}: {content}"
                );

                if !no_pty {
                    assert_eq!(line.output_kind, OutputKind::Combined);
                }
            }
        }
    }

    /// A reader that outlives a reload marks by the new `silence`. The reload that changes only
    /// `silence` rebuilds the group, so the old service's readers hold the cell the new service
    /// adopted. Catches a reader left marking by the value it started with.
    #[tokio::test]
    async fn a_reload_that_changes_only_silence_reaches_readers_of_the_old_service() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let write = |silence: &str| {
            std::fs::write(
                &config_path,
                format!(
                    r#"
[[group]]
name = "g"
patterns = ["*.never-matches"]

[[group.service]]
name = "s"
command = "sleep 60"
no_pty = true
silence = "{silence}"
"#
                ),
            )
            .unwrap();
        };

        write("none");
        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);

        let old_readers = engine.groups["g"].services[0].live_silence();
        let generation = engine.groups["g"].generation;
        assert_eq!(old_readers.get(), zaz_config::Silence::None);

        for (next, expected) in [
            ("all", zaz_config::Silence::All),
            ("stdout", zaz_config::Silence::Stdout),
        ] {
            write(next);
            let result = engine.reload_config().await;

            assert!(matches!(result, ReloadResult::Success { .. }), "{result:?}");
            assert_ne!(
                engine.groups["g"].generation, generation,
                "the reload kept the old group, so it tested nothing"
            );
            assert_eq!(old_readers.get(), expected, "a reader of the first service");
            assert_eq!(engine.groups["g"].services[0].silence(), expected);
        }

        engine.shutdown().await.unwrap();
    }

    /// A service's reader reads its `silence` on every line, so a line after the value changes is
    /// marked by the new value.
    #[tokio::test]
    async fn a_pipe_reader_marks_each_line_by_the_value_in_force_when_it_arrives() {
        use tokio::io::AsyncWriteExt;

        let (mut writer, reader) = tokio::io::duplex(1024);
        let store = crate::log_store::SharedLogStore::new(crate::log_store::LogStore::new());
        let silence = LiveSilence::new(zaz_config::Silence::None);

        let task = tokio::spawn(read_pipe(
            reader,
            "s".to_string(),
            "g".to_string(),
            OutputKind::Stdout,
            silence.clone(),
            store.sender(),
        ));

        let wait_for = |count: usize| {
            let store = store.clone();
            async move {
                for _ in 0..400 {
                    store.drain().unwrap();
                    let lines = store.get("s", None).unwrap();
                    if lines.len() >= count {
                        return lines;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                panic!("the reader never stored {count} lines");
            }
        };

        writer.write_all(b"before\n").await.unwrap();
        wait_for(1).await;
        silence.set(zaz_config::Silence::Stdout);
        writer.write_all(b"after\n").await.unwrap();
        let lines = wait_for(2).await;
        drop(writer);
        task.await.unwrap();

        assert_eq!(
            lines
                .iter()
                .map(|l| (l.content.as_str(), l.silenced))
                .collect::<Vec<_>>(),
            [("before", false), ("after", true)]
        );
    }

    /// What a reader of `kind` stores for a service that prints `printed`, then closes its output.
    async fn stored(
        kind: OutputKind,
        silence: zaz_config::Silence,
        printed: &[u8],
    ) -> Vec<LogLine> {
        /// Linux ends the output of a PTY with this error, and macOS with an empty read.
        struct Closed;

        impl std::io::Read for Closed {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::from_raw_os_error(nix::libc::EIO))
            }
        }

        let store = crate::log_store::SharedLogStore::new(crate::log_store::LogStore::new());
        let silence = LiveSilence::new(silence);
        let sender = store.sender();

        if kind == OutputKind::Combined {
            let pty = std::io::Read::chain(printed, Closed);
            read_pty(pty, "s", "g", &silence, &sender);
        } else {
            read_pipe(printed, "s".into(), "g".into(), kind, silence, sender).await;
        }

        store.drain().unwrap();
        store.get("s", None).unwrap()
    }

    const EVERY_KIND: [OutputKind; 3] =
        [OutputKind::Stdout, OutputKind::Stderr, OutputKind::Combined];

    /// Catches a reader that drops a blank line or the space at the end of a line, both of which the
    /// log of a task keeps.
    #[tokio::test]
    async fn a_service_line_is_stored_as_printed() {
        for kind in EVERY_KIND {
            let lines = stored(kind, zaz_config::Silence::None, b"a  \n\n \n\tb\t\n\n").await;

            let lines: Vec<&str> = lines.iter().map(|line| line.content.as_str()).collect();
            assert_eq!(lines, ["a  ", "", " ", "\tb\t", ""], "{kind:?}");
        }
    }

    /// Catches a carriage return left at the end of a line, once a service that ends its lines with
    /// one runs under a PTY. The PTY puts another in front of each newline.
    #[tokio::test]
    async fn the_carriage_return_a_pty_adds_is_not_stored() {
        let long = "a".repeat(zaz_process::MAX_LINE_BYTES + 1);
        let printed = format!("a\r\r\n\r\r\n{long}\r\r\nb\r\n");
        let lines = stored(
            OutputKind::Combined,
            zaz_config::Silence::None,
            printed.as_bytes(),
        )
        .await;

        let lines: Vec<&str> = lines.iter().map(|line| line.content.as_str()).collect();
        assert_eq!(lines, ["a", "", &long[1..], "a", "b"]);
    }

    /// Catches a reader that stores a long line whole, one that trims the space at a cut, and one
    /// that loses the mark.
    #[tokio::test]
    async fn a_service_line_past_the_limit_is_stored_in_marked_pieces() {
        const MAX: usize = zaz_process::MAX_LINE_BYTES;

        let line = "a".repeat(MAX - 9) + &" ".repeat(MAX) + "tail";
        let printed = format!("before \r\n\r\n{line}\r\nafter");

        for kind in EVERY_KIND {
            let lines = stored(kind, zaz_config::Silence::None, printed.as_bytes()).await;

            let marks: Vec<bool> = lines.iter().map(|line| line.continued).collect();
            assert_eq!(marks, [false, false, false, true, false], "{kind:?}");
            assert_eq!(lines[0].content, "before ", "{kind:?}");
            assert_eq!(lines[1].content, "", "{kind:?}");
            assert!(
                lines[2].content.clone() + &lines[3].content == line,
                "{kind:?}"
            );
            assert_eq!(lines[4].content, "after", "{kind:?}");
            for line in &lines {
                assert_eq!(line.group.as_deref(), Some("g"), "{kind:?}");
                assert_eq!(line.output_kind, kind);
            }
        }
    }

    #[tokio::test]
    async fn each_piece_has_the_silence_mark_of_its_stream() {
        use zaz_config::Silence;

        let printed = "x".repeat(2 * zaz_process::MAX_LINE_BYTES + 1);
        for kind in EVERY_KIND {
            for silence in [
                Silence::None,
                Silence::All,
                Silence::Stdout,
                Silence::Stderr,
            ] {
                let lines = stored(kind, silence, printed.as_bytes()).await;

                assert_eq!(lines.len(), 3, "{kind:?} {silence:?}");
                for line in &lines {
                    assert_eq!(
                        line.silenced,
                        is_silenced(silence, kind),
                        "{kind:?} {silence:?}"
                    );
                }
            }
        }
    }

    /// Catches a PTY reader that stops for good at a byte that is not UTF-8.
    #[tokio::test]
    async fn a_byte_that_is_not_utf8_is_replaced_and_the_later_lines_are_stored() {
        for kind in EVERY_KIND {
            let printed = b"before\n\xff\nafter\n";
            let lines = stored(kind, zaz_config::Silence::None, printed).await;

            let text: Vec<&str> = lines.iter().map(|line| line.content.as_str()).collect();
            assert_eq!(text, ["before", "\u{fffd}", "after"], "{kind:?}");
        }
    }

    /// The tail path, taken with no offset, limit, or search, returns the newest `lines` unmarked
    /// lines. Catches a tail that ignores the field, or one that takes the newest lines first and
    /// then drops the marked ones, which returns fewer.
    #[test]
    fn a_tail_read_with_the_filter_returns_the_newest_n_unmarked_lines() {
        let store = crate::log_store::SharedLogStore::new(crate::log_store::LogStore::new());
        let marks = [false, true, false, true, false, true, true];
        let lines: Vec<LogLine> = marks
            .iter()
            .enumerate()
            .map(|(i, marked)| {
                LogLine {
                    timestamp: 100 + i as u64,
                    ..LogLine::stdout("t", format!("line {i}"))
                }
                .with_silenced(*marked)
            })
            .collect();
        for line in lines {
            store.push(line).unwrap();
        }

        let tail = |lines, exclude_silenced| {
            let request = crate::ApiRequest::GetLogs {
                name: "t".to_string(),
                project: None,
                lines: Some(lines),
                offset: None,
                limit: None,
                search: None,
                exclude_silenced,
            };
            match answer_log_request(&store, request) {
                crate::ApiResponse::Logs { lines, .. } => {
                    lines.into_iter().map(|l| l.content).collect::<Vec<_>>()
                }
                other => panic!("expected Logs, got {other:?}"),
            }
        };

        assert_eq!(tail(2, Some(true)), ["line 2", "line 4"]);
        assert_eq!(tail(2, None), ["line 5", "line 6"]);
    }

    /// Writes a task-only config whose group `g` holds a task and a service, and whose group `d`
    /// depends on `g`. The service's `stop_command` and `cleanup_command` leave markers in `dir`.
    fn write_task_and_service_config(dir: &Path) -> PathBuf {
        let config_path = dir.join("zaz.toml");
        let config = format!(
            r#"
[[group]]
name = "g"
patterns = ["*.never-matches"]

[[group.task]]
name = "t"
command = "true"

[[group.service]]
name = "s"
command = "sleep 60"
cleanup_command = "touch '{cleanup}'"
stop_command = "touch '{stop}'"
stop_timeout = "1s"

[[group]]
name = "d"
depends_on = ["g"]
patterns = ["*.never-matches"]

[[group.task]]
name = "after"
command = "true"
"#,
            cleanup = dir.join("cleanup-ran").display(),
            stop = dir.join("stop-ran").display(),
        );
        std::fs::write(&config_path, config).unwrap();
        config_path
    }

    /// `zaz run-tasks` runs tasks only. A group's passing tasks start none of its services, and its
    /// dependents still run. Catches a task completion that plans the group's service starts.
    #[tokio::test]
    async fn a_task_only_run_starts_no_service_and_still_runs_dependents() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let config_path = write_task_and_service_config(temp_dir.path());

        let mut engine = KillOnDrop(
            Engine::load_task_only(&config_path, CancelHandle::new())
                .await
                .unwrap(),
        );
        engine.startup().await.unwrap();
        let passed = tokio::time::timeout(Duration::from_secs(30), engine.wait_for_tasks())
            .await
            .expect("the task-only run settles");

        assert!(passed);
        assert_eq!(task(&engine, "d", "after").status, ProcessStatus::Success);

        let group = engine.groups.get_mut("g").unwrap();
        assert!(
            !group.services_started,
            "a task completion started g's services"
        );
        assert!(
            group
                .services
                .iter_mut()
                .all(|service| !service.is_running()),
            "a service is running under a task-only run"
        );

        engine.shutdown().await.unwrap();
        assert!(
            !temp_dir.path().join("cleanup-ran").exists(),
            "cleanup_command ran"
        );
    }

    /// `zaz run-tasks` runs none of a service's hooks, so its exit runs no `stop_command` for a
    /// service that never started. Catches a shutdown that stops every configured service.
    #[tokio::test]
    async fn a_task_only_shutdown_runs_no_stop_command() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let config_path = write_task_and_service_config(temp_dir.path());

        let mut engine = KillOnDrop(
            Engine::load_task_only(&config_path, CancelHandle::new())
                .await
                .unwrap(),
        );
        engine.shutdown().await.unwrap();

        assert!(
            !temp_dir.path().join("stop-ran").exists(),
            "stop_command ran"
        );
    }

    const UNSET_COMMAND: &str = "echo ${ZAZ_TEST_UNSET_VARIABLE}";

    /// A task whose command cannot expand never runs, and that is a failure. The group fails, the
    /// groups behind it are skipped, and the task's own log says why.
    #[tokio::test]
    async fn a_task_whose_command_will_not_expand_fails_its_group_and_skips_dependents() {
        let mut dependent = test_group("d", &["after"]);
        dependent.depends_on = vec!["g".to_string()];
        let mut engine = create_test_engine(vec![
            test_group_with_command("g", &["t"], UNSET_COMMAND),
            dependent,
        ]);

        engine.restart_all().await.unwrap();
        let passed = tokio::time::timeout(Duration::from_secs(30), engine.wait_for_tasks())
            .await
            .expect("the failed start settles");

        assert!(!passed);
        assert_eq!(task(&engine, "g", "t").status, ProcessStatus::Failed);
        assert_eq!(task(&engine, "g", "t").exit_code, None);
        assert_eq!(engine.groups["g"].state.status, GroupStatus::Failed);
        assert_eq!(engine.groups["d"].state.status, GroupStatus::Skipped);
        assert_eq!(task(&engine, "d", "after").status, ProcessStatus::Pending);
        assert!(engine.running_tasks.is_empty());

        let logs = engine.get_logs("t", None).unwrap();
        assert!(
            logs.iter().any(|line| line.content.starts_with("failed: ")
                && line.content.contains("ZAZ_TEST_UNSET_VARIABLE")),
            "the task's log names the variable: {logs:?}"
        );
    }

    /// A rerun queued behind a running task expands when the run ends. A command that will not
    /// expand then fails the task, and does not leave the earlier pass standing.
    #[tokio::test]
    async fn a_queued_rerun_whose_command_will_not_expand_fails_the_task() {
        let mut engine =
            create_test_engine(vec![test_group_with_command("g", &["t"], UNSET_COMMAND)]);

        engine.running_tasks.insert("g:t".to_string());
        engine
            .pending_tasks
            .insert("g:t".to_string(), Default::default());
        engine
            .task_completion_tx
            .send(task_completion("g", "t", true))
            .await
            .unwrap();
        engine.process_task_completions().await;

        let passed = tokio::time::timeout(Duration::from_secs(30), engine.wait_for_tasks())
            .await
            .expect("the failed rerun settles");

        assert!(!passed);
        assert_eq!(task(&engine, "g", "t").status, ProcessStatus::Failed);
        assert_eq!(engine.groups["g"].state.status, GroupStatus::Failed);
        assert!(engine.pending_tasks.is_empty());
        assert!(engine.running_tasks.is_empty());
    }

    // =========================================================================
    // Resolver state derived from the engine
    // =========================================================================

    /// The config the reload tests share. `base` proves itself with a marker file, `dependent`
    /// waits on it, and `other` is a task a reload can change without touching either.
    fn write_chain_config(
        path: &Path,
        marker: &Path,
        base_command: &str,
        dependent_command: &str,
        other_command: &str,
        ready_timeout: &str,
    ) {
        let config = format!(
            r#"
[[group]]
name = "base"
patterns = ["base.never-matches"]

[[group.service]]
name = "base"
command = "{base_command}"
no_pty = true
ready_check = "test -f '{marker}'"
ready_poll_interval = "20ms"
ready_timeout = "{ready_timeout}"

[[group]]
name = "dependent"
patterns = ["dependent.never-matches"]
depends_on = ["base"]

[[group.service]]
name = "dependent"
command = "{dependent_command}"
no_pty = true

[[group]]
name = "other"
patterns = ["other.never-matches"]

[[group.task]]
name = "other"
command = "{other_command}"
"#,
            marker = marker.display(),
        );
        std::fs::write(path, config).unwrap();
    }

    pub(super) async fn reload_from_disk(engine: &mut Engine) {
        match engine.reload_config().await {
            ReloadResult::Success { .. } => {}
            other => panic!("expected the reload to succeed, got {other:?}"),
        }
    }

    /// Drive the daemon loop's two steps until `done` holds, or give up after five seconds.
    pub(super) async fn pump_until(
        engine: &mut Engine,
        mut done: impl FnMut(&mut Engine) -> bool,
    ) -> bool {
        for _ in 0..200 {
            engine.check_services().await.unwrap();
            engine.process_task_completions().await;
            if done(engine) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        done(engine)
    }

    fn service_is_running(engine: &mut Engine, group: &str) -> bool {
        engine.groups[group].services[0].is_running()
    }

    /// A kept dependent that waits through a reload starts once its dependency passes its check.
    /// Catches a commit that forgets which groups wait, which strands the dependent.
    #[tokio::test]
    async fn a_dependent_waiting_through_a_reload_starts_once_its_dependency_is_ready() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let marker = temp_dir.path().join("listening");

        write_chain_config(&config_path, &marker, "sleep 30", "sleep 30", "true", "10s");
        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        assert_eq!(group_status(&engine, "dependent"), GroupStatus::Waiting);

        write_chain_config(
            &config_path,
            &marker,
            "sleep 30",
            "sleep 30",
            "echo changed",
            "10s",
        );
        reload_from_disk(&mut engine).await;
        assert_eq!(group_status(&engine, "dependent"), GroupStatus::Waiting);

        std::fs::write(&marker, "").unwrap();
        let started = pump_until(&mut engine, |e| service_is_running(e, "dependent")).await;
        let base = group_status(&engine, "base");
        engine.shutdown().await.unwrap();

        assert_eq!(base, GroupStatus::Ready);
        assert!(
            started,
            "the dependent must start once its dependency is ready"
        );
    }

    /// The reload rebuilds the dependency a kept dependent waits on. The rebuilt group's first
    /// `Ready` must still release the dependent, though a reload does not cascade.
    #[tokio::test]
    async fn a_dependent_waiting_on_a_rebuilt_dependency_starts_when_it_is_ready() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let marker = temp_dir.path().join("listening");

        write_chain_config(&config_path, &marker, "sleep 30", "sleep 30", "true", "10s");
        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        assert_eq!(group_status(&engine, "dependent"), GroupStatus::Waiting);

        write_chain_config(&config_path, &marker, "sleep 31", "sleep 30", "true", "10s");
        reload_from_disk(&mut engine).await;
        assert_eq!(
            group_status(&engine, "dependent"),
            GroupStatus::Waiting,
            "the rebuilt dependency has not passed its check"
        );

        std::fs::write(&marker, "").unwrap();
        let started = pump_until(&mut engine, |e| service_is_running(e, "dependent")).await;
        engine.shutdown().await.unwrap();

        assert!(
            started,
            "the rebuilt dependency's first Ready releases the dependent"
        );
    }

    /// A kept dependent waiting on a dependency whose check times out is skipped, reload or not.
    #[tokio::test]
    async fn a_dependent_waiting_through_a_reload_is_skipped_when_its_dependency_times_out() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let marker = temp_dir.path().join("never");

        write_chain_config(
            &config_path,
            &marker,
            "sleep 30",
            "sleep 30",
            "true",
            "400ms",
        );
        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);

        write_chain_config(
            &config_path,
            &marker,
            "sleep 30",
            "sleep 30",
            "echo changed",
            "400ms",
        );
        reload_from_disk(&mut engine).await;

        let skipped = pump_until(&mut engine, |e| {
            group_status(e, "dependent") == GroupStatus::Skipped
        })
        .await;
        let started = service_is_running(&mut engine, "dependent");
        engine.shutdown().await.unwrap();

        assert!(
            skipped,
            "the dependency timed out, so the dependent is skipped"
        );
        assert!(!started);
    }

    /// A rebuilt dependent with an unready dependency waits for it, as a startup group does.
    #[tokio::test]
    async fn a_rebuilt_dependent_waits_for_a_dependency_that_is_not_ready() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let marker = temp_dir.path().join("listening");

        write_chain_config(&config_path, &marker, "sleep 30", "sleep 30", "true", "10s");
        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);

        write_chain_config(&config_path, &marker, "sleep 30", "sleep 31", "true", "10s");
        reload_from_disk(&mut engine).await;

        assert_eq!(group_status(&engine, "dependent"), GroupStatus::Waiting);
        assert!(!service_is_running(&mut engine, "dependent"));

        std::fs::write(&marker, "").unwrap();
        let started = pump_until(&mut engine, |e| service_is_running(e, "dependent")).await;
        engine.shutdown().await.unwrap();

        assert!(started);
    }

    /// A rebuilt dependent whose dependency already failed is skipped, not run.
    #[tokio::test]
    async fn a_rebuilt_dependent_is_skipped_when_its_dependency_failed() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let marker = temp_dir.path().join("never");

        write_chain_config(
            &config_path,
            &marker,
            "sleep 30",
            "sleep 30",
            "true",
            "300ms",
        );
        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        assert!(
            pump_until(&mut engine, |e| group_status(e, "base")
                == GroupStatus::Failed)
            .await
        );

        write_chain_config(
            &config_path,
            &marker,
            "sleep 30",
            "sleep 31",
            "true",
            "300ms",
        );
        reload_from_disk(&mut engine).await;

        let status = group_status(&engine, "dependent");
        let started = service_is_running(&mut engine, "dependent");
        engine.shutdown().await.unwrap();

        assert_eq!(status, GroupStatus::Skipped);
        assert!(!started);
    }

    /// Two service groups, `r` and `d` depending on `r`.
    fn held_pair_engine() -> KillOnDrop {
        let r = test_service_group("r", "sleep 30");
        let mut d = test_service_group("d", "sleep 30");
        d.depends_on = vec!["r".to_string()];

        create_test_engine(vec![r, d])
    }

    /// Hold one batch that covers both groups of [`held_pair_engine`]. The pair starts first,
    /// since a group with a held change counts as restarting, and its dependents wait for it.
    fn hold_pair(engine: &mut Engine) {
        engine.stale_groups.insert("r".to_string());
        engine.stale_groups.insert("d".to_string());
        engine.held.push(HeldBatch {
            events: vec![FileEvent {
                path: PathBuf::from("changed.test"),
                kind: zaz_watch::FileEventKind::Modified,
                source: None,
            }],
            groups: vec!["r".to_string(), "d".to_string()],
        });
    }

    async fn rebuild_held_pair(engine: &mut Engine, rebuild_r: bool) {
        let r = test_service_group("r", if rebuild_r { "sleep 31" } else { "sleep 30" });
        let mut d = test_service_group("d", "sleep 31");
        d.depends_on = vec!["r".to_string()];
        let evaluated = engine.evaluated.clone();

        let result = engine
            .apply_prepared(Prepared {
                config: test_config(vec![r, d]),
                evaluated,
            })
            .await;
        assert!(matches!(result, ReloadResult::Success { .. }), "{result:?}");
    }

    /// A held batch covers a kept `r` and a rebuilt `d`. The release runs `r`, and its cascade
    /// passes over a `d` that never started, so `d` must be run in its own right.
    #[tokio::test]
    async fn a_held_batch_starts_a_rebuilt_dependent_of_a_kept_group() {
        let mut engine = held_pair_engine();
        engine.startup().await.unwrap();
        assert!(pump_until(&mut engine, |e| service_is_running(e, "d")).await);
        assert!(service_is_running(&mut engine, "r"));
        hold_pair(&mut engine);

        rebuild_held_pair(&mut engine, false).await;
        assert!(
            !service_is_running(&mut engine, "d"),
            "the batch owns d's run"
        );

        engine.release_held().await;
        let started = pump_until(&mut engine, |e| service_is_running(e, "d")).await;
        engine.shutdown().await.unwrap();

        assert!(started, "the release must start the rebuilt dependent");
    }

    /// The same batch, with both groups rebuilt. `r` runs from the batch and `d` follows it.
    #[tokio::test]
    async fn a_held_batch_starts_a_rebuilt_dependent_of_a_rebuilt_group() {
        let mut engine = held_pair_engine();
        engine.startup().await.unwrap();
        assert!(pump_until(&mut engine, |e| service_is_running(e, "d")).await);
        hold_pair(&mut engine);

        rebuild_held_pair(&mut engine, true).await;
        assert!(!service_is_running(&mut engine, "d"));

        engine.release_held().await;
        let started = pump_until(&mut engine, |e| service_is_running(e, "d")).await;
        engine.shutdown().await.unwrap();

        assert!(started, "the release must start the rebuilt dependent");
    }

    /// The group `d` of the gating tests: a service that depends on `r`.
    fn dependent_service_group(command: &str) -> Group {
        let mut d = test_service_group("d", command);
        d.depends_on = vec!["r".to_string()];
        d
    }

    /// How the gating tests rebuild `d`.
    #[derive(Debug, Clone, Copy)]
    enum Rebuild {
        Reload,
        EnvRefresh,
        HeldBatch,
        OwedRelease,
    }

    /// Rebuild `d` by `how`, while `r` sits in the state the test set.
    async fn rebuild_d(engine: &mut Engine, how: Rebuild) {
        let evaluated = engine.evaluated.clone();
        let prepared = Prepared {
            config: test_config(vec![
                test_service_group("r", "sleep 30"),
                dependent_service_group("sleep 31"),
            ]),
            evaluated,
        };

        match how {
            Rebuild::Reload => {
                engine.apply_prepared(prepared).await;
            }
            Rebuild::EnvRefresh => {
                engine
                    .apply_with(
                        prepared,
                        ApplyTrigger::EnvChange {
                            skip: HashSet::new(),
                        },
                    )
                    .await;
            }
            Rebuild::HeldBatch => {
                engine.stale_groups.insert("d".to_string());
                engine.held.push(HeldBatch {
                    events: vec![FileEvent {
                        path: PathBuf::from("changed.test"),
                        kind: zaz_watch::FileEventKind::Modified,
                        source: None,
                    }],
                    groups: vec!["d".to_string()],
                });
                engine.apply_prepared(prepared).await;
                assert!(!service_is_running(engine, "d"));
                engine.release_held().await;
            }
            Rebuild::OwedRelease => {
                engine.hold_batch_for_test("d");
                engine.apply_prepared(prepared).await;
                assert!(!service_is_running(engine, "d"));
                engine.release_held().await;
            }
        }
    }

    /// A rebuilt group waits for a dependency that is short of `Ready`, and is skipped for one
    /// that failed. That holds on every path that starts a rebuilt group: a reload's targets, an
    /// environment refresh, a held batch, and a release the batch did not cover.
    #[tokio::test]
    async fn a_rebuilt_group_is_gated_on_every_path_that_starts_one() {
        for how in [
            Rebuild::Reload,
            Rebuild::EnvRefresh,
            Rebuild::HeldBatch,
            Rebuild::OwedRelease,
        ] {
            let mut engine = create_test_engine(vec![
                test_service_group("r", "sleep 30"),
                dependent_service_group("sleep 30"),
            ]);
            engine.groups.get_mut("r").unwrap().state.status = GroupStatus::Running;

            rebuild_d(&mut engine, how).await;

            assert_eq!(group_status(&engine, "d"), GroupStatus::Waiting, "{how:?}");
            assert!(!service_is_running(&mut engine, "d"), "{how:?}");

            engine.reach_ready("r", Stopping::NONE);
            assert!(
                pump_until(&mut engine, |e| service_is_running(e, "d")).await,
                "{how:?}: the dependency's Ready starts the waiting group"
            );
            engine.shutdown().await.unwrap();

            let mut engine = create_test_engine(vec![
                test_service_group("r", "sleep 30"),
                dependent_service_group("sleep 30"),
            ]);
            engine.mark_blocked("r", GroupStatus::Failed);

            rebuild_d(&mut engine, how).await;

            assert_eq!(group_status(&engine, "d"), GroupStatus::Skipped, "{how:?}");
            assert!(!service_is_running(&mut engine, "d"), "{how:?}");
            engine.shutdown().await.unwrap();
        }
    }

    /// The skip of a rebuilt group carries on to the kept group that waits on it.
    #[tokio::test]
    async fn the_skip_of_a_rebuilt_group_reaches_the_kept_groups_waiting_on_it() {
        let mut e = test_service_group("e", "sleep 30");
        e.depends_on = vec!["d".to_string()];
        let mut engine = create_test_engine(vec![
            test_service_group("r", "sleep 30"),
            dependent_service_group("sleep 30"),
            e.clone(),
        ]);
        engine.mark_blocked("r", GroupStatus::Failed);
        engine.mark_waiting("d");
        engine.mark_waiting("e");

        let evaluated = engine.evaluated.clone();
        engine
            .apply_prepared(Prepared {
                config: test_config(vec![
                    test_service_group("r", "sleep 30"),
                    dependent_service_group("sleep 31"),
                    e,
                ]),
                evaluated,
            })
            .await;

        assert_eq!(group_status(&engine, "d"), GroupStatus::Skipped);
        assert_eq!(group_status(&engine, "e"), GroupStatus::Skipped);
        engine.shutdown().await.unwrap();
    }

    /// A rebuilt group that starts from the waiting set is starting for the first time. It does
    /// not restart the dependents that are already `Ready`, whether it runs tasks or only services.
    #[tokio::test]
    async fn a_rebuilt_group_started_from_the_waiting_set_leaves_ready_dependents_alone() {
        for with_tasks in [false, true] {
            let mut d = dependent_service_group("sleep 30");
            if with_tasks {
                d = test_group_with_deps("d", &["task1"], &["r"]);
            }
            let x = test_group_with_deps("x", &["task1"], &["d"]);
            let mut engine =
                create_test_engine(vec![test_service_group("r", "sleep 30"), d, x.clone()]);
            engine.groups.get_mut("r").unwrap().state.status = GroupStatus::Running;
            engine.mark_ready("x");

            let evaluated = engine.evaluated.clone();
            let mut rebuilt = if with_tasks {
                test_group_with_deps("d", &["task1"], &["r"])
            } else {
                dependent_service_group("sleep 31")
            };
            rebuilt.patterns = vec!["*.changed".to_string()];
            engine
                .apply_prepared(Prepared {
                    config: test_config(vec![test_service_group("r", "sleep 30"), rebuilt, x]),
                    evaluated,
                })
                .await;
            assert_eq!(group_status(&engine, "d"), GroupStatus::Waiting);

            engine.reach_ready("r", Stopping::NONE);
            if !with_tasks {
                assert_eq!(
                    group_status(&engine, "d"),
                    GroupStatus::Waiting,
                    "a queued start still reports an existing status"
                );
                assert!(
                    !engine.is_waiting("d"),
                    "a queued start leaves the waiting set, so a second release cannot queue it \
                     again"
                );
            }

            let started = if with_tasks {
                engine.wait_for_tasks().await;
                pump_until(&mut engine, |e| e.groups["d"].reached_ready).await
            } else {
                pump_until(&mut engine, |e| service_is_running(e, "d")).await
            };
            engine.wait_for_tasks().await;
            let restarted = task(&engine, "x", "task1").last_started_at.is_some();
            engine.shutdown().await.unwrap();

            assert!(started, "with_tasks={with_tasks}");
            assert!(!restarted, "with_tasks={with_tasks}");
        }
    }

    /// `restart_all` forgets what every group reached, parks the groups behind a dependency, and
    /// does not let an old failure skip them.
    #[tokio::test]
    async fn restart_all_clears_the_flag_and_does_not_skip_after_an_old_failure() {
        let mut engine = create_test_engine(vec![
            test_group_with_command("a", &["task1"], "sleep 0.05"),
            test_group_with_deps_and_command("b", &["task1"], &["a"], "sleep 0.05"),
        ]);
        engine.mark_blocked("a", GroupStatus::Failed);
        engine.mark_blocked("b", GroupStatus::Skipped);

        engine.restart_all().await.unwrap();

        assert!(!engine.groups["a"].reached_ready);
        assert!(!engine.groups["b"].reached_ready);
        assert_eq!(group_status(&engine, "a"), GroupStatus::Running);
        assert_eq!(group_status(&engine, "b"), GroupStatus::Waiting);

        assert!(
            pump_until(&mut engine, |e| e.groups["b"].reached_ready).await,
            "the dependent runs once the first group is ready again"
        );
        assert!(engine.groups["a"].reached_ready);
    }

    /// A startup task's pass does not make a group ready while its service still proves itself.
    /// Catches a task completion that writes `Ready`, which would start the waiting dependents
    /// before the check passes.
    #[tokio::test]
    async fn a_passing_startup_task_does_not_ready_a_group_whose_check_is_pending() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let marker = temp_dir.path().join("listening");

        let config = format!(
            r#"
[[group]]
name = "base"
patterns = ["base.never-matches"]

[[group.task]]
name = "setup"
command = "true"

[[group.service]]
name = "base"
command = "sleep 30"
no_pty = true
ready_check = "test -f '{marker}'"
ready_poll_interval = "20ms"
ready_timeout = "10s"

[[group]]
name = "dependent"
patterns = ["dependent.never-matches"]
depends_on = ["base"]

[[group.service]]
name = "dependent"
command = "sleep 30"
no_pty = true
"#,
            marker = marker.display(),
        );
        std::fs::write(&config_path, config).unwrap();

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        engine.check_services().await.unwrap();
        engine.process_task_completions().await;

        assert_eq!(group_status(&engine, "base"), GroupStatus::Running);
        assert!(!engine.groups["base"].reached_ready);
        assert!(engine.is_waiting("dependent"));

        std::fs::write(&marker, "").unwrap();
        let started = pump_until(&mut engine, |e| service_is_running(e, "dependent")).await;
        let ready = engine.groups["base"].reached_ready;
        engine.shutdown().await.unwrap();

        assert!(ready);
        assert!(started);
    }

    /// A reload that adds a dependent of a group whose startup tasks passed starts the dependent.
    /// Catches resolver state that never learned the group was ready.
    #[tokio::test]
    async fn a_reload_adding_a_dependent_of_a_ready_task_group_starts_it() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");

        let base = r#"
[[group]]
name = "a"
patterns = ["a.never-matches"]

[[group.task]]
name = "setup"
command = "true"
"#;
        std::fs::write(&config_path, base).unwrap();
        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        assert!(engine.groups["a"].reached_ready);

        let added = format!(
            r#"{base}
[[group]]
name = "b"
patterns = ["b.never-matches"]
depends_on = ["a"]

[[group.service]]
name = "b"
command = "sleep 30"
no_pty = true
"#
        );
        std::fs::write(&config_path, added).unwrap();
        reload_from_disk(&mut engine).await;

        let started = service_is_running(&mut engine, "b");
        engine.shutdown().await.unwrap();

        assert!(started);
    }

    /// A failed group's next `Ready` is a first one again, so it releases the dependents that
    /// were parked on it.
    #[tokio::test]
    async fn a_failed_groups_next_ready_starts_its_waiting_dependents() {
        let mut engine = create_test_engine(vec![
            test_group("z", &["task1"]),
            test_group("a", &["task1"]),
            test_group_with_deps("w", &["task1"], &["a", "z"]),
        ]);
        engine.mark_ready("z");
        engine.mark_blocked("a", GroupStatus::Failed);
        engine.mark_waiting("w");

        engine.restart_group("a").await.unwrap();
        assert!(engine.wait_for_tasks().await);

        assert!(engine.groups["a"].reached_ready);
        assert!(task(&engine, "w", "task1").last_started_at.is_some());
    }

    /// The same `Ready` still restarts a dependent that is `Ready`, as a fix to a failed group
    /// does today.
    #[tokio::test]
    async fn a_failed_groups_next_ready_still_restarts_its_ready_dependents() {
        let mut engine = create_test_engine(vec![
            test_group("a", &["task1"]),
            test_group_with_deps("s", &["task1"], &["a"]),
        ]);
        engine.mark_blocked("a", GroupStatus::Failed);
        engine.mark_ready("s");

        engine.restart_group("a").await.unwrap();
        assert!(engine.wait_for_tasks().await);

        assert!(task(&engine, "s", "task1").last_started_at.is_some());
    }

    /// A group an apply is stopping reads as not ready to its kept dependents, never as failed.
    #[tokio::test]
    async fn a_stopping_group_reads_as_not_ready_and_not_failed() {
        let mut engine = create_test_engine(vec![
            test_service_group("r", "sleep 30"),
            dependent_service_group("sleep 30"),
        ]);

        engine.mark_ready("r");
        assert_eq!(engine.gate("d"), Gate::Run);

        engine.begin_stopping(&["r".to_string()]);
        assert_eq!(engine.gate("d"), Gate::Wait(vec!["r".to_string()]));

        engine.mark_blocked("r", GroupStatus::Skipped);
        assert_eq!(
            engine.gate("d"),
            Gate::Wait(vec!["r".to_string()]),
            "a skip written onto a stopping group does not reach its dependents"
        );
    }

    /// A result from an earlier instance of a group never settles a rebuilt instance that has not
    /// run. It sets no flag, starts no service, and fails nothing.
    #[tokio::test]
    async fn a_completion_from_an_earlier_instance_does_not_settle_a_group_that_has_not_run() {
        for (status, success) in [
            (GroupStatus::Waiting, true),
            (GroupStatus::Pending, true),
            (GroupStatus::Pending, false),
        ] {
            let mut g = test_group_with_command("g", &["t"], "true");
            g.services = vec![ServiceCommand::new("svc", "sleep 30")];
            let mut engine =
                create_test_engine(vec![g, test_group_with_deps("after", &["task1"], &["g"])]);
            engine.mark_waiting("after");
            engine.groups.get_mut("g").unwrap().generation = 2;
            engine.groups.get_mut("g").unwrap().state.status = status;
            engine.running_tasks.insert("g:t".to_string());

            let mut stale = task_completion("g", "t", success);
            stale.generation = 1;
            engine.task_completion_tx.send(stale).await.unwrap();
            engine.process_task_completions().await;

            assert!(!engine.groups["g"].reached_ready, "{status:?} {success}");
            assert_eq!(group_status(&engine, "g"), status, "{status:?} {success}");
            assert!(
                !service_is_running(&mut engine, "g"),
                "{status:?} {success}"
            );
            assert!(engine.is_waiting("after"), "{status:?} {success}");
            assert!(engine.running_tasks.is_empty());
        }
    }

    /// A group running its own run keeps waiting for the rerun queued behind a stale result.
    #[tokio::test]
    async fn a_stale_result_with_a_rerun_queued_leaves_a_running_group_unsettled() {
        let mut engine = create_test_engine(vec![test_group("g", &["t"])]);
        engine.groups.get_mut("g").unwrap().generation = 2;
        engine.groups.get_mut("g").unwrap().state.status = GroupStatus::Running;
        engine.running_tasks.insert("g:t".to_string());
        engine
            .pending_tasks
            .insert("g:t".to_string(), Default::default());

        let mut stale = task_completion("g", "t", false);
        stale.generation = 1;
        engine.task_completion_tx.send(stale).await.unwrap();
        engine.process_task_completions().await;

        assert_eq!(group_status(&engine, "g"), GroupStatus::Running);
        assert!(!engine.groups["g"].reached_ready);

        assert!(engine.wait_for_tasks().await);
        assert_eq!(group_status(&engine, "g"), GroupStatus::Ready);
    }

    /// A queued service action runs only for the instance that queued it, and only once.
    #[tokio::test]
    async fn a_queued_service_action_from_another_instance_or_an_earlier_drain_is_dropped() {
        let mut engine = create_test_engine(vec![test_service_group("g", "sleep 30")]);
        engine.groups.get_mut("g").unwrap().generation = 2;
        engine.mark_waiting("g");

        let message = |generation| TaskCompletion {
            task_id: SERVICE_START_TASK_ID.to_string(),
            group_name: "g".to_string(),
            task_name: String::new(),
            success: true,
            status: ProcessStatus::Success,
            duration_ms: None,
            exit_code: None,
            finished_at: EpochMillis::default(),
            generation,
        };

        engine.groups.get_mut("g").unwrap().queued_start = Some(QueuedStart {
            start: true,
            cascade: false,
            trigger: TriggerKind::Startup,
        });
        engine.task_completion_tx.send(message(1)).await.unwrap();
        engine.process_task_completions().await;
        assert!(!service_is_running(&mut engine, "g"), "an earlier instance");

        engine.groups.get_mut("g").unwrap().queued_start = None;
        engine.task_completion_tx.send(message(2)).await.unwrap();
        engine.process_task_completions().await;
        assert!(!service_is_running(&mut engine, "g"), "no record is held");

        engine.groups.get_mut("g").unwrap().queued_start = Some(QueuedStart {
            start: true,
            cascade: false,
            trigger: TriggerKind::Startup,
        });
        engine.task_completion_tx.send(message(2)).await.unwrap();
        engine.process_task_completions().await;
        let started = service_is_running(&mut engine, "g");
        let ready = engine.groups["g"].reached_ready;
        engine.shutdown().await.unwrap();

        assert!(started);
        assert!(ready);
    }

    fn held_task_group(command: &str) -> Group {
        let mut oc = TaskCommand::new("oc", command);
        oc.on_change_only = true;

        let mut d = test_group_with_tasks("d", vec![TaskCommand::new("t", command), oc]);
        d.depends_on = vec!["r".to_string()];
        d
    }

    /// A held batch's rebuilt group that has to wait keeps the file change that triggered it. When
    /// its dependency is ready it runs the `on_change_only` task and restarts its `Ready`
    /// dependent, as it would have had it run at once. Catches a release that falls back to the
    /// dependency context, which drops the task and the restart.
    #[tokio::test]
    async fn a_held_group_that_waits_keeps_its_file_change_for_the_release() {
        let x = test_group_with_deps("x", &["task1"], &["d"]);
        let mut engine = create_test_engine(vec![
            test_service_group("r", "sleep 30"),
            held_task_group("echo old"),
            x.clone(),
        ]);
        engine.groups.get_mut("r").unwrap().state.status = GroupStatus::Running;
        engine.mark_ready("x");
        engine.stale_groups.insert("d".to_string());
        engine.held.push(HeldBatch {
            events: vec![FileEvent {
                path: PathBuf::from("changed.test"),
                kind: zaz_watch::FileEventKind::Modified,
                source: None,
            }],
            groups: vec!["d".to_string()],
        });

        let evaluated = engine.evaluated.clone();
        engine
            .apply_prepared(Prepared {
                config: test_config(vec![
                    test_service_group("r", "sleep 30"),
                    held_task_group("echo new"),
                    x,
                ]),
                evaluated,
            })
            .await;
        engine.release_held().await;
        assert_eq!(group_status(&engine, "d"), GroupStatus::Waiting);

        engine.reach_ready("r", Stopping::NONE);
        assert!(engine.wait_for_tasks().await);

        assert!(
            task(&engine, "d", "oc").last_started_at.is_some(),
            "the on_change_only task runs under the file change"
        );
        assert!(
            task(&engine, "x", "task1").last_started_at.is_some(),
            "the file change restarts the Ready dependent"
        );
        engine.shutdown().await.unwrap();
    }

    /// A reload target that runs without tasks leaves no suppress entry behind. The entry would
    /// swallow the cascade of a later, unrelated completion.
    #[tokio::test]
    async fn a_rebuilt_group_with_no_tasks_leaves_no_suppressed_cascade() {
        let mut engine = create_test_engine(vec![
            test_service_group("r", "sleep 30"),
            dependent_service_group("sleep 30"),
        ]);
        engine.mark_ready("r");

        rebuild_d(&mut engine, Rebuild::Reload).await;

        assert!(engine.suppress_task_completion_cascade.is_empty());
        engine.shutdown().await.unwrap();
    }

    /// Write a config of one group with the given service lines. The pattern never matches, so
    /// the only trigger under test is the one the test drives.
    fn write_service_config(config_path: &Path, group_extra: &str, services: &str) {
        let config = format!(
            "[[group]]\nname = \"g\"\npatterns = [\"*.never-matches\"]\n{group_extra}\n{services}\n"
        );
        std::fs::write(config_path, config).unwrap();
    }

    fn named_group_status(engine: &Engine, name: &str) -> GroupStatus {
        engine.groups.get(name).unwrap().state.status
    }

    /// A start that takes a crash restart's place leaves nothing of that restart behind.
    /// Catches the old restart falling due later and running the cleanup hook against the
    /// instance the new start spawned.
    #[tokio::test]
    async fn a_start_that_replaces_a_crash_restart_leaves_no_second_cleanup() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let trace = temp_dir.path().join("trace");
        let runs = temp_dir.path().join("runs");

        write_service_config(
            &config_path,
            "",
            &format!(
                "[[group.service]]\nname = \"s\"\nno_pty = true\n\
                 cleanup_command = \"echo cleanup >> '{trace}'\"\n\
                 command = \"echo run >> '{runs}'; if [ $(wc -l < '{runs}') -le 1 ]; then exit 1; fi; sleep 30\"\n",
                trace = trace.display(),
                runs = runs.display(),
            ),
        );

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();

        for _ in 0..200 {
            engine.check_services().await.unwrap();
            if engine.groups["g"].state.services[0].status == ProcessStatus::Backoff {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            engine.groups["g"].state.services[0].status,
            ProcessStatus::Backoff,
            "the service never crashed"
        );

        engine.restart_group("g").await.unwrap();

        let mut cleanups = read_trace(&trace);
        for _ in 0..1500 {
            engine.check_services().await.unwrap();
            cleanups = read_trace(&trace);
            if cleanups.len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(cleanups.len(), 2, "both cleanups ran: {cleanups:?}");

        // A stale crash restart that survived would fall due, and run a third cleanup, once the
        // clock passes its backoff. Jump the clock far past it and give the hook time to write.
        let later = Instant::now() + Duration::from_secs(3_600);
        for _ in 0..100 {
            engine.check_services_at(later).await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let cleanups = read_trace(&trace);
        engine.shutdown().await.unwrap();

        assert_eq!(
            cleanups,
            ["cleanup", "cleanup"],
            "one cleanup for the first start and one for the replacing start"
        );
    }

    /// Restarting a service inside its readiness window does not settle its group `Ready`.
    /// Catches the signal clearing the window, which left the group with nothing to wait on.
    #[tokio::test]
    async fn restarting_a_service_inside_its_window_keeps_the_group_short_of_ready() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let marker = temp_dir.path().join("listening");

        write_service_config(
            &config_path,
            "",
            &format!(
                "[[group.service]]\nname = \"s\"\nno_pty = true\ncommand = \"sleep 30\"\n\
                 ready_check = \"test -f '{marker}'\"\nready_poll_interval = \"20ms\"\n\
                 ready_timeout = \"30s\"\n",
                marker = marker.display(),
            ),
        );

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert_eq!(named_group_status(&engine, "g"), GroupStatus::Running);

        engine.restart_process("g", "s").await.unwrap();
        engine.check_services().await.unwrap();
        let after_signal = named_group_status(&engine, "g");

        std::fs::write(&marker, "").unwrap();
        let mut status = after_signal;
        for _ in 0..300 {
            engine.check_services().await.unwrap();
            status = named_group_status(&engine, "g");
            if status == GroupStatus::Ready {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        engine.shutdown().await.unwrap();

        assert_ne!(
            after_signal,
            GroupStatus::Ready,
            "no check had passed since the restart"
        );
        assert_eq!(status, GroupStatus::Ready, "the respawn's check passes");
    }

    /// A service whose command does not expand fails its group and says why in its own log.
    #[tokio::test]
    async fn a_service_whose_command_does_not_expand_fails_its_group() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");

        write_service_config(
            &config_path,
            "",
            "[[group.service]]\nname = \"s\"\nno_pty = true\ncommand = \"echo ${NOPE_UNSET; sleep 30\"\n",
        );

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        for _ in 0..5 {
            engine.check_services().await.unwrap();
        }
        let group = named_group_status(&engine, "g");
        let service = engine.groups["g"].state.services[0].status;
        engine.process_incoming_logs().unwrap();
        let logs: Vec<String> = engine
            .get_logs("s", None)
            .unwrap()
            .into_iter()
            .map(|line| line.content)
            .collect();
        engine.shutdown().await.unwrap();

        assert_eq!(group, GroupStatus::Failed);
        assert_eq!(service, ProcessStatus::Failed);
        assert!(
            logs.iter()
                .any(|line| line.contains("malformed variable syntax")),
            "the log names the cause: {logs:?}"
        );
    }

    /// A drain cut short during a delayed start loses nothing. Catches the delay sleeping inside
    /// the drain, where a dropped future takes the start with it.
    ///
    /// Every drain is cut at its first await, and the delay is an hour that only the injected
    /// clock passes, so the outcome never depends on how fast the machine is.
    #[tokio::test]
    async fn a_drain_cut_short_during_a_delayed_start_still_starts_the_service() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let trace = temp_dir.path().join("trace");

        write_service_config(
            &config_path,
            "[[group.task]]\nname = \"t\"\ncommand = \"true\"\n",
            &format!(
                "[[group.service]]\nname = \"s\"\nno_pty = true\ndelay = \"1h\"\n\
                 command = \"echo start >> '{trace}'; sleep 30\"\n",
                trace = trace.display(),
            ),
        );

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();

        let later = Instant::now() + Duration::from_secs(7_200);
        let mut ran = Vec::new();
        for _ in 0..1500 {
            let _ = tokio::time::timeout(Duration::ZERO, engine.process_task_completions()).await;
            engine.advance_starts(later);

            ran = read_trace(&trace);
            if !ran.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        engine.shutdown().await.unwrap();

        assert_eq!(ran, ["start"]);
    }

    fn delayed_group(name: &str, delays_ms: &[u64]) -> Group {
        let services = delays_ms
            .iter()
            .enumerate()
            .map(|(i, ms)| {
                let mut svc = ServiceCommand::new(format!("s{i}"), "sleep 30");
                if *ms > 0 {
                    svc.delay = Some(zaz_config::HumanDuration::from_millis(*ms));
                }
                svc
            })
            .collect();

        Group {
            name: name.to_string(),
            patterns: vec!["*.test".to_string()],
            services,
            ..Default::default()
        }
    }

    fn running_services(engine: &Engine, group: &str) -> Vec<bool> {
        engine.groups[group]
            .state
            .services
            .iter()
            .map(|s| s.pid.is_some())
            .collect()
    }

    /// An apply returns before any delay passes, and the service spawns once the clock reaches its
    /// delay. Catches a start that sleeps through the delay on the caller's task.
    #[tokio::test]
    async fn a_start_returns_before_its_delay_and_spawns_when_it_is_due() {
        let mut engine = create_test_engine(vec![delayed_group("g", &[5_000])]);
        let base = Instant::now();

        engine.startup().await.unwrap();
        assert!(base.elapsed() < Duration::from_secs(2));
        assert_eq!(running_services(&engine, "g"), [false]);
        assert_eq!(
            engine.groups["g"].state.services[0].status,
            ProcessStatus::Pending
        );

        engine.advance_starts(base + Duration::from_secs(4));
        assert_eq!(running_services(&engine, "g"), [false]);

        engine.advance_starts(base + Duration::from_secs(6));
        assert_eq!(running_services(&engine, "g"), [true]);

        engine.shutdown().await.unwrap();
    }

    /// Delays in one apply add up in execution order. Catches delays that run side by side from
    /// the same instant, which would start the third service after three seconds.
    #[tokio::test]
    async fn the_delays_of_one_apply_sum_in_execution_order() {
        let mut engine = create_test_engine(vec![delayed_group("g", &[1_000, 2_000, 3_000])]);
        let base = Instant::now();

        engine.startup().await.unwrap();
        assert_eq!(running_services(&engine, "g"), [false, false, false]);

        engine.advance_starts(base + Duration::from_millis(1_800));
        assert_eq!(running_services(&engine, "g"), [true, false, false]);

        engine.advance_starts(base + Duration::from_millis(3_900));
        assert_eq!(running_services(&engine, "g"), [true, true, false]);

        engine.advance_starts(base + Duration::from_millis(5_500));
        assert_eq!(running_services(&engine, "g"), [true, true, false]);

        engine.advance_starts(base + Duration::from_millis(7_000));
        assert_eq!(running_services(&engine, "g"), [true, true, true]);

        engine.shutdown().await.unwrap();
    }

    /// A group with a pending start reads Running, not Ready, until its last service has spawned.
    /// Catches a group that settles Ready the moment the starts are planned.
    #[tokio::test]
    async fn a_pending_start_holds_its_group_short_of_ready() {
        let mut engine = create_test_engine(vec![delayed_group("g", &[3_000])]);
        let base = Instant::now();

        engine.startup().await.unwrap();
        assert_eq!(named_group_status(&engine, "g"), GroupStatus::Running);

        engine.advance_starts(base + Duration::from_secs(4));
        engine
            .check_services_at(base + Duration::from_secs(4))
            .await
            .unwrap();
        assert_eq!(named_group_status(&engine, "g"), GroupStatus::Ready);

        engine.shutdown().await.unwrap();
    }

    /// A service waiting behind another says what it waits on, in its own log.
    #[tokio::test]
    async fn a_chained_start_logs_what_it_waits_on() {
        let mut engine = create_test_engine(vec![delayed_group("g", &[5_000, 0])]);

        engine.startup().await.unwrap();
        engine.advance_starts(Instant::now());
        engine.process_incoming_logs().unwrap();

        let logged: Vec<String> = engine
            .get_logs("s1", Some(100))
            .unwrap()
            .into_iter()
            .map(|line| line.content)
            .collect();
        assert!(
            logged.iter().any(|l| l.contains("waiting to start")
                && l.contains("'s0'")
                && l.contains("start delay")),
            "{logged:?}"
        );

        engine.shutdown().await.unwrap();
    }

    /// A service's cleanup hook runs detached. The poll that sees the crash returns while the hook
    /// runs, and cancelling the starts kills the hook and the respawn it guarded.
    #[tokio::test]
    async fn a_crash_restarts_cleanup_hook_runs_detached_and_cancel_kills_it() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let trace = temp_dir.path().join("trace");

        write_service_config(
            &config_path,
            "",
            &format!(
                "[[group.service]]\nname = \"s\"\nno_pty = true\n\
                 cleanup_command = \"sleep 30; echo late >> '{trace}'\"\n\
                 command = \"echo run >> '{trace}'; exit 1\"\n",
                trace = trace.display(),
            ),
        );

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();

        let mut hooked = false;
        for _ in 0..200 {
            let began = Instant::now();
            engine.check_services().await.unwrap();
            assert!(
                began.elapsed() < Duration::from_secs(5),
                "the poll waited for the hook"
            );

            if engine.cleanups_running(None) {
                hooked = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(hooked, "the hook never ran");

        engine.cancel_all_starts();
        engine.wait_for_cleanups(None, Duration::from_secs(5)).await;

        assert!(!engine.cleanups_running(None));
        assert!(engine.groups["g"]
            .pending_starts
            .iter()
            .all(Option::is_none));
        assert!(!read_trace(&trace).contains(&"late".to_string()));

        engine.shutdown().await.unwrap();
    }

    /// A crash loop beside a service that failed to start settles the group as Failed. Catches a
    /// group held short of Ready for as long as the loop runs.
    #[tokio::test]
    async fn a_crash_loop_beside_a_failed_sibling_settles_the_group_failed() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");

        write_service_config(
            &config_path,
            "",
            "[[group.service]]\nname = \"broken\"\ncommand = \"echo ${undefined_var\"\n\n\
             [[group.service]]\nname = \"loop\"\nno_pty = true\ncommand = \"exit 1\"\n",
        );

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();

        let status = pump_until_group(&mut engine, "g", GroupStatus::Failed).await;
        assert_eq!(status, GroupStatus::Failed);

        engine.shutdown().await.unwrap();
    }

    /// A delay-only chain across a reload that commits while its first start is still pending
    /// starts every dependent. Catches a commit that forgets which kept groups wait, which leaves
    /// them waiting for a `Ready` that no one will release them on.
    #[tokio::test]
    async fn a_delay_only_chain_across_a_reload_with_a_pending_start_starts_every_dependent() {
        let mut a = delayed_group("a", &[1_000]);
        a.patterns = vec!["*.a".to_string()];
        let mut b = delayed_group("b", &[1_000]);
        b.depends_on = vec!["a".to_string()];
        let mut c = delayed_group("c", &[1_000]);
        c.depends_on = vec!["b".to_string()];

        let mut engine = create_test_engine(vec![a.clone(), b.clone(), c.clone()]);
        let base = Instant::now();
        engine.startup().await.unwrap();
        assert_eq!(group_status(&engine, "b"), GroupStatus::Waiting);
        assert_eq!(running_services(&engine, "a"), [false]);

        let mut changed = a.clone();
        changed.patterns = vec!["*.changed".to_string()];
        let evaluated = engine.evaluated.clone();
        engine
            .apply_prepared(Prepared {
                config: test_config(vec![changed, b, c]),
                evaluated,
            })
            .await;
        assert_eq!(group_status(&engine, "b"), GroupStatus::Waiting);
        assert_eq!(group_status(&engine, "c"), GroupStatus::Waiting);

        for step in 1..=12u64 {
            let now = base + Duration::from_millis(step * 600);
            engine.check_services_at(now).await.unwrap();
            engine.process_task_completions().await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        assert_eq!(running_services(&engine, "a"), [true]);
        assert_eq!(running_services(&engine, "b"), [true]);
        assert_eq!(running_services(&engine, "c"), [true]);
        assert_eq!(group_status(&engine, "c"), GroupStatus::Ready);

        engine.shutdown().await.unwrap();
    }

    /// Queue a service action the way an interrupted drain leaves it. `stale` gives it the
    /// generation of an earlier build of the group, and `planned` marks the planning as done.
    fn push_owed(engine: &mut Engine, group: &str, start: bool, stale: bool, planned: bool) {
        let generation = engine.groups[group].generation;
        let mut owed = OwedAction::new(
            group,
            if stale {
                generation + 1_000
            } else {
                generation
            },
            start,
            false,
            TriggerKind::FileChange,
        );
        owed.planned = planned;
        engine.owed_service_actions.push_back(owed);
    }

    /// A drain cut short and replayed after a reload rebuilt the group leaves the new build alone.
    /// Catches an owed action that carries no generation, which starts the rebuilt group's
    /// services and marks it `Ready` while its tasks may still run.
    #[tokio::test]
    async fn an_owed_action_of_an_earlier_build_is_dropped_at_replay() {
        let mut group = test_service_group("g", "sleep 30");
        group.tasks = vec![TaskCommand::new("t", "true")];
        let mut engine = create_test_engine(vec![group]);

        push_owed(&mut engine, "g", true, true, false);
        engine.process_task_completions().await;

        assert_eq!(running_services(&engine, "g"), [false]);
        assert!(engine.groups["g"].pending_starts[0].is_none());
        assert_ne!(group_status(&engine, "g"), GroupStatus::Ready);
        assert!(engine.owed_service_actions.is_empty());

        engine.shutdown().await.unwrap();
    }

    /// A replayed restart action leaves alone the services its first pass already signalled and
    /// respawned. Catches a replay that plans the whole action again, which restarts them twice.
    #[tokio::test]
    async fn a_replayed_restart_action_does_not_signal_a_service_twice() {
        let mut engine = create_test_engine(vec![test_service_group("g", "sleep 30")]);
        engine.startup().await.unwrap();
        let pid = engine.groups["g"].state.services[0].pid;
        assert!(pid.is_some());

        push_owed(&mut engine, "g", false, false, true);
        engine.process_task_completions().await;

        assert!(
            engine.groups["g"].pending_starts[0].is_none(),
            "the service was signalled again"
        );
        assert_eq!(engine.groups["g"].state.services[0].pid, pid);
        assert!(engine.owed_service_actions.is_empty());

        engine.shutdown().await.unwrap();
    }

    /// A manual `restart_all` that parks a group takes back the action a cut-short drain owed it.
    /// Catches a replay of the old action, which signals the services of a group that waits on a
    /// dependency and marks it `Ready` past its gate.
    #[tokio::test]
    async fn restart_all_parking_a_group_drops_the_action_owed_to_it() {
        let mut dep = test_group_with_command("dep", &["t"], "sleep 30");
        dep.depends_on = vec![];
        let mut engine = create_test_engine(vec![
            dep,
            group_of("s", &["dep"], vec![svc("s", "sleep 30")]),
        ]);

        push_owed(&mut engine, "s", true, false, false);
        engine.restart_all().await.unwrap();

        assert_eq!(group_status(&engine, "s"), GroupStatus::Waiting);
        assert!(engine.owed_service_actions.is_empty());

        engine.process_task_completions().await;

        assert_eq!(group_status(&engine, "s"), GroupStatus::Waiting);
        assert_eq!(running_services(&engine, "s"), [false]);

        engine.shutdown().await.unwrap();
    }

    /// A manual restart of a group takes back the action a cut-short drain owed it, since the
    /// restart queues its own. Catches a stale action that replays beside the new one.
    #[tokio::test]
    async fn restarting_a_group_drops_the_action_owed_to_its_earlier_run() {
        let mut engine = create_test_engine(vec![test_service_group("g", "sleep 30")]);

        push_owed(&mut engine, "g", true, false, true);
        engine.restart_group("g").await.unwrap();

        assert!(engine.owed_service_actions.is_empty());

        engine.shutdown().await.unwrap();
    }

    /// A service without a `ready_check` that crashes before its group's first `Ready` does not
    /// hold that `Ready`, since it counts as ready the instant it spawns.
    #[tokio::test]
    async fn a_crash_restart_without_a_ready_check_does_not_hold_the_first_ready() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");

        write_service_config(
            &config_path,
            "",
            "[[group.service]]\nname = \"crasher\"\nno_pty = true\ncommand = \"exit 1\"\n\n\
             [[group.service]]\nname = \"late\"\nno_pty = true\ndelay = \"100ms\"\ncommand = \"sleep 30\"\n",
        );

        let mut engine = guarded_engine(&config_path);
        let base = Instant::now();
        engine.startup().await.unwrap();
        assert_eq!(named_group_status(&engine, "g"), GroupStatus::Running);

        tokio::time::sleep(Duration::from_millis(250)).await;
        let seen = Instant::now();
        engine.check_services_at(seen).await.unwrap();
        assert_eq!(
            engine.groups["g"].state.services[0].status,
            ProcessStatus::Backoff
        );

        engine
            .check_services_at(seen + Duration::from_millis(300))
            .await
            .unwrap();
        assert!(engine.groups["g"].pending_starts[0].is_some());
        assert_eq!(
            named_group_status(&engine, "g"),
            GroupStatus::Ready,
            "a crash restart held the group {:?} after the start",
            base.elapsed()
        );

        engine.shutdown().await.unwrap();
    }

    pub(super) fn svc(name: &str, command: &str) -> ServiceCommand {
        let mut service = ServiceCommand::new(name, command);
        service.no_pty = true;
        service
    }

    fn delayed(mut service: ServiceCommand, ms: u64) -> ServiceCommand {
        service.delay = Some(zaz_config::HumanDuration::from_millis(ms));
        service
    }

    pub(super) fn group_of(name: &str, deps: &[&str], services: Vec<ServiceCommand>) -> Group {
        Group {
            name: name.to_string(),
            patterns: vec!["*.test".to_string()],
            depends_on: deps.iter().map(|d| d.to_string()).collect(),
            services,
            ..Default::default()
        }
    }

    fn alive(pid: &str) -> bool {
        std::process::Command::new("kill")
            .args(["-0", pid])
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    async fn is_gone(pid: &str) -> bool {
        for _ in 0..120 {
            if !alive(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        false
    }

    /// Every way a start can end releases the start chained behind it. A start error also skips
    /// the rest of its group, and a failed expansion does not.
    #[tokio::test]
    async fn every_way_a_start_ends_releases_the_start_chained_behind_it() {
        // (outcome, whether the first service's group-mate runs afterwards)
        let outcomes = [
            ("start error", false),
            ("failed expansion", true),
            ("replacement", true),
            ("rebuild", false),
            ("cancelling stop", false),
        ];

        for (outcome, mate_runs) in outcomes {
            let first = match outcome {
                "start error" => {
                    let mut bad = svc("first", "sleep 30");
                    bad.working_dir = Some("/nonexistent-zaz-dir".to_string());
                    bad
                }
                "failed expansion" => svc("first", "echo ${undefined_zz}"),
                _ => delayed(svc("first", "sleep 30"), 10_000),
            };
            let g = group_of("g", &[], vec![first, svc("mate", "sleep 30")]);
            let h = group_of("h", &[], vec![delayed(svc("x", "sleep 30"), 1_000)]);

            let mut engine = create_test_engine(vec![g.clone(), h.clone()]);
            engine.startup().await.unwrap();
            assert!(
                engine.groups["h"].pending_starts[0].is_some(),
                "{outcome}: x waits behind g"
            );

            match outcome {
                "replacement" => engine.restart_service("g", 0, false, true).await,
                "cancelling stop" => engine.cancel_starts("g", false),
                "rebuild" => {
                    let mut changed = g.clone();
                    changed.patterns = vec!["*.changed".to_string()];
                    let evaluated = engine.evaluated.clone();
                    engine
                        .apply_prepared(Prepared {
                            config: test_config(vec![changed, h.clone()]),
                            evaluated,
                        })
                        .await;
                }
                _ => {}
            }

            let t0 = Instant::now();
            engine.advance_starts(t0);
            engine.advance_starts(t0 + Duration::from_secs(3));

            assert_eq!(
                running_services(&engine, "h"),
                [true],
                "{outcome}: x was never released"
            );
            assert_eq!(
                engine.groups["g"].state.services[1].pid.is_some(),
                mate_runs,
                "{outcome}: the group-mate"
            );
            if outcome == "start error" {
                assert_eq!(named_group_status(&engine, "g"), GroupStatus::Failed);
            }
            if outcome == "failed expansion" {
                assert_eq!(
                    engine.groups["g"].state.services[0].status,
                    ProcessStatus::Failed
                );
            }

            engine.shutdown().await.unwrap();
        }
    }

    /// Starts chain in execution order across the groups of one apply. A waiting target and a
    /// skipped target never hold the next group, and each group's delay counts from its turn.
    #[tokio::test]
    async fn waiting_and_skipped_groups_do_not_hold_the_chain() {
        let mut broken = svc("s", "echo ${undefined_zz}");
        broken.delay = None;
        let groups = vec![
            group_of("a", &[], vec![delayed(svc("s", "sleep 30"), 1_000)]),
            group_of("w", &["a"], vec![delayed(svc("s", "sleep 30"), 1_000)]),
            group_of("f", &[], vec![broken]),
            group_of("k", &["f"], vec![svc("s", "sleep 30")]),
            group_of("z", &[], vec![delayed(svc("s", "sleep 30"), 1_000)]),
        ];
        let mut engine = create_test_engine(groups);
        let t0 = Instant::now();
        engine.startup().await.unwrap();
        assert_eq!(group_status(&engine, "w"), GroupStatus::Waiting);
        assert_eq!(group_status(&engine, "k"), GroupStatus::Waiting);

        let at = |ms: u64| t0 + Duration::from_millis(ms);
        for step in [0, 400, 1_200] {
            engine.check_services_at(at(step)).await.unwrap();
            engine.process_task_completions().await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(running_services(&engine, "a"), [true]);
        assert_eq!(
            running_services(&engine, "z"),
            [false],
            "z follows f, not w"
        );
        assert_eq!(group_status(&engine, "k"), GroupStatus::Skipped);

        for step in [1_300, 2_500] {
            engine.check_services_at(at(step)).await.unwrap();
            engine.process_task_completions().await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(running_services(&engine, "z"), [true]);
        assert_eq!(running_services(&engine, "w"), [true]);

        engine.shutdown().await.unwrap();
    }

    /// A waiting target with several dependencies starts its own delay after the last of them is
    /// `Ready`. Targets one `Ready` releases each wait only their own delay. A dependency that
    /// turns `Ready` again while its dependent is queued gives exactly one spawn.
    #[tokio::test]
    async fn released_targets_wait_their_own_delay_after_the_last_ready() {
        let groups = vec![
            group_of("d1", &[], vec![svc("s", "sleep 30")]),
            group_of("d2", &[], vec![delayed(svc("s", "sleep 30"), 2_000)]),
            group_of(
                "t",
                &["d1", "d2"],
                vec![delayed(svc("s", "sleep 30"), 1_000)],
            ),
        ];
        let mut engine = create_test_engine(groups);
        let t0 = Instant::now();
        engine.startup().await.unwrap();

        for step in [0, 1_000] {
            engine
                .check_services_at(t0 + Duration::from_millis(step))
                .await
                .unwrap();
            engine.process_task_completions().await;
        }
        assert_eq!(group_status(&engine, "t"), GroupStatus::Waiting);
        assert_eq!(running_services(&engine, "t"), [false]);

        engine
            .check_services_at(t0 + Duration::from_millis(2_500))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;

        let before = Instant::now();
        engine.process_task_completions().await;
        match engine.groups["t"].pending_starts[0]
            .as_ref()
            .map(|s| s.phase)
        {
            Some(StartPhase::Delayed { due }) => assert!(
                due >= before + Duration::from_secs(1),
                "t counts its delay from the last Ready"
            ),
            other => panic!("expected a delayed start, got {other:?}"),
        }

        engine.shutdown().await.unwrap();

        let groups = vec![
            group_of("p", &[], vec![svc("s", "sleep 30")]),
            group_of("x1", &["p"], vec![delayed(svc("s", "sleep 30"), 1_000)]),
            group_of("x2", &["p"], vec![delayed(svc("s", "sleep 30"), 1_000)]),
        ];
        let mut engine = create_test_engine(groups);
        engine.startup().await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;

        let before = Instant::now();
        engine.process_task_completions().await;
        let after = Instant::now();
        for name in ["x1", "x2"] {
            let Some(StartPhase::Delayed { due }) = engine.groups[name].pending_starts[0]
                .as_ref()
                .map(|s| s.phase)
            else {
                panic!("{name} has no delayed start");
            };
            assert!(due >= before + Duration::from_secs(1));
            assert!(
                due <= after + Duration::from_millis(1_300),
                "{name} waited for the other's delay too"
            );
        }

        engine.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_dependency_turning_ready_again_while_its_dependent_is_queued_spawns_it_once() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let trace = temp_dir.path().join("trace");
        let groups = vec![
            group_of("p", &[], vec![svc("s", "sleep 30")]),
            group_of(
                "t",
                &["p"],
                vec![delayed(
                    svc("s", &format!("echo run >> '{}'; sleep 30", trace.display())),
                    300,
                )],
            ),
        ];
        let mut engine = create_test_engine(groups);
        engine.startup().await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        engine.reach_ready("p", Stopping::NONE);

        for _ in 0..60 {
            engine.process_task_completions().await;
            engine.check_services().await.unwrap();
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(read_trace(&trace), ["run"]);

        engine.shutdown().await.unwrap();
    }

    /// A cleanup hook dies with the start that owned it, and never overlaps the next one.
    #[tokio::test]
    async fn a_cleanup_hook_is_killed_with_its_start_and_never_overlaps_the_next() {
        use tempfile::TempDir;

        for outcome in [
            "stop",
            "replacement",
            "rebuild",
            "group removal",
            "shutdown",
        ] {
            let temp_dir = TempDir::new().unwrap();
            let pids = temp_dir.path().join("pids");
            let mut service = svc("s", "sleep 30");
            service.cleanup_command = Some(format!("echo $$ >> '{}'; sleep 30", pids.display()));
            let g = group_of("g", &[], vec![service]);
            let other = group_of("other", &[], vec![svc("s", "sleep 30")]);

            let mut engine = create_test_engine(vec![g.clone(), other.clone()]);
            engine.startup().await.unwrap();

            for _ in 0..200 {
                if !read_trace(&pids).is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            let first = read_trace(&pids);
            assert_eq!(first.len(), 1, "{outcome}: the hook never started");
            assert!(alive(&first[0]), "{outcome}: the hook should be running");

            match outcome {
                "stop" => engine.cancel_starts("g", false),
                "replacement" => engine.restart_service("g", 0, false, true).await,
                "rebuild" => {
                    let mut changed = g.clone();
                    changed.patterns = vec!["*.changed".to_string()];
                    let evaluated = engine.evaluated.clone();
                    engine
                        .apply_prepared(Prepared {
                            config: test_config(vec![changed, other.clone()]),
                            evaluated,
                        })
                        .await;
                }
                "group removal" => {
                    let evaluated = engine.evaluated.clone();
                    engine
                        .apply_prepared(Prepared {
                            config: test_config(vec![other.clone()]),
                            evaluated,
                        })
                        .await;
                }
                _ => engine.shutdown().await.unwrap(),
            }

            assert!(is_gone(&first[0]).await, "{outcome}: the old hook survived");

            if outcome == "replacement" || outcome == "rebuild" {
                for _ in 0..200 {
                    engine.check_services().await.unwrap();
                    if read_trace(&pids).len() >= 2 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                let all = read_trace(&pids);
                assert_eq!(all.len(), 2, "{outcome}: the next hook should run once");
                assert!(alive(&all[1]));
            }

            if outcome != "shutdown" {
                engine.shutdown().await.unwrap();
            }
            for pid in read_trace(&pids) {
                assert!(is_gone(&pid).await, "{outcome}: a hook outlived shutdown");
            }
        }
    }

    /// A hung cleanup hook holds the start chained behind it. The successor's log names the hook,
    /// and a restart of the hung service frees it.
    #[tokio::test]
    async fn a_hung_hook_holds_a_chained_start_until_the_service_is_restarted() {
        let mut hung = svc("hung", "sleep 30");
        hung.cleanup_command = Some("sleep 30".to_string());
        let mut engine = create_test_engine(vec![group_of(
            "g",
            &[],
            vec![hung, svc("after", "sleep 30")],
        )]);

        engine.startup().await.unwrap();
        let t0 = Instant::now();
        engine.advance_starts(t0 + Duration::from_secs(5));
        engine.process_incoming_logs().unwrap();

        assert_eq!(running_services(&engine, "g"), [false, false]);
        let logged: Vec<String> = engine
            .get_logs("after", Some(100))
            .unwrap()
            .into_iter()
            .map(|line| line.content)
            .collect();
        assert!(
            logged
                .iter()
                .any(|l| l.contains("'hung'") && l.contains("running its cleanup command")),
            "{logged:?}"
        );

        engine.restart_service("g", 0, false, true).await;
        engine.advance_starts(Instant::now());
        engine.advance_starts(Instant::now() + Duration::from_secs(5));
        assert_eq!(running_services(&engine, "g"), [false, true]);

        engine.shutdown().await.unwrap();
    }

    /// A restart request during any phase of a pending start, and a shutdown there, leaves at most
    /// one cleanup hook alive and none behind.
    #[tokio::test]
    async fn restarts_and_shutdown_during_each_start_phase_leave_one_hook_at_most() {
        use tempfile::TempDir;

        for phase in ["queued", "delayed", "cleaning", "exiting"] {
            for op in ["none", "restart_group", "restart_process", "restart_all"] {
                let temp_dir = TempDir::new().unwrap();
                let pids = temp_dir.path().join("pids");
                let hook = format!("echo $$ >> '{}'; sleep 30", pids.display());

                let mut a = match phase {
                    "exiting" => svc("a", "trap '' TERM; sleep 30"),
                    _ => svc("a", "sleep 30"),
                };
                a.stop_timeout = Some(zaz_config::HumanDuration::from_millis(300));
                if phase == "cleaning" || phase == "queued" {
                    a.cleanup_command = Some(hook.clone());
                }
                if phase == "delayed" || phase == "queued" {
                    a = delayed(a, 10_000);
                }
                let mut b = svc("b", "sleep 30");
                b.cleanup_command = Some(hook.clone());
                let services = if phase == "queued" {
                    vec![svc("pre", "sleep 30"), delayed(b, 0), a]
                } else {
                    vec![a, b]
                };

                let mut engine = create_test_engine(vec![group_of("g", &[], services)]);
                engine.startup().await.unwrap();
                tokio::time::sleep(Duration::from_millis(100)).await;

                if phase == "exiting" {
                    engine.restart_service("g", 0, false, true).await;
                    assert!(
                        engine.groups["g"].pending_starts[0]
                            .as_ref()
                            .is_some_and(|s| s.phase == StartPhase::Exiting),
                        "exiting: the signal should owe an exit"
                    );
                }

                let tag = format!("{phase}/{op}");
                match op {
                    "restart_group" => engine.restart_group("g").await.unwrap(),
                    "restart_process" => engine.restart_process("g", "a").await.unwrap(),
                    "restart_all" => engine.restart_all().await.unwrap(),
                    _ => {}
                }

                tokio::time::sleep(Duration::from_millis(100)).await;
                let live = read_trace(&pids).iter().filter(|p| alive(p)).count();
                assert!(live <= 2, "{tag}: {live} hooks alive");
                for idx in 0..engine.groups["g"].services.len() {
                    let running = engine.groups["g"].services[idx].cleanup_running();
                    let slot = engine.groups["g"].pending_starts[idx].is_some();
                    assert!(
                        !running || slot,
                        "{tag}: a hook runs with no start owning it"
                    );
                }

                engine.shutdown().await.unwrap();
                assert!(!engine.cleanups_running(None), "{tag}");
                for pid in read_trace(&pids) {
                    assert!(is_gone(&pid).await, "{tag}: a hook outlived shutdown");
                }
            }
        }
    }

    /// A service reads `Pending` before any run, and `Backoff` after a crash and for a start that
    /// replaces the crash restart.
    #[tokio::test]
    async fn pending_starts_read_pending_before_a_run_and_backoff_after_one() {
        let mut engine = create_test_engine(vec![
            group_of("crash", &[], vec![delayed(svc("s", "exit 1"), 50)]),
            group_of("later", &[], vec![delayed(svc("s", "sleep 30"), 10_000)]),
        ]);
        engine.startup().await.unwrap();
        assert_eq!(
            engine.groups["later"].state.services[0].status,
            ProcessStatus::Pending
        );

        let mut crashed = false;
        for _ in 0..200 {
            engine.check_services().await.unwrap();
            if engine.groups["crash"].state.services[0].status == ProcessStatus::Backoff {
                crashed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(crashed);
        assert_eq!(
            engine.groups["crash"].pending_starts[0]
                .as_ref()
                .map(|s| s.cause),
            Some(starts::StartCause::Crash)
        );

        engine.restart_service("crash", 0, false, true).await;
        assert_eq!(
            engine.groups["crash"].state.services[0].status,
            ProcessStatus::Backoff
        );
        assert_eq!(
            engine.groups["crash"].pending_starts[0]
                .as_ref()
                .map(|s| s.cause),
            Some(starts::StartCause::Planned)
        );

        engine.shutdown().await.unwrap();
    }

    /// A planned start that cannot spawn fails its group and skips its dependents.
    #[tokio::test]
    async fn a_spawn_error_on_a_planned_start_fails_its_group() {
        let mut bad = svc("s", "sleep 30");
        bad.working_dir = Some("/nonexistent-zaz-dir".to_string());
        let mut engine = create_test_engine(vec![
            group_of("g", &[], vec![bad]),
            group_of("d", &["g"], vec![svc("s", "sleep 30")]),
        ]);

        engine.startup().await.unwrap();
        for _ in 0..40 {
            engine.check_services().await.unwrap();
            engine.process_task_completions().await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert_eq!(group_status(&engine, "g"), GroupStatus::Failed);
        assert_eq!(group_status(&engine, "d"), GroupStatus::Skipped);
        assert_eq!(
            engine.groups["g"].state.services[0].status,
            ProcessStatus::Failed
        );

        engine.shutdown().await.unwrap();
    }

    /// A start planned by the completion drain that cannot spawn fails the group as well.
    #[tokio::test]
    async fn a_failed_start_on_the_completion_drain_path_fails_the_group() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        write_service_config(
            &config_path,
            "[[group.task]]\nname = \"t\"\ncommand = \"true\"\n",
            "[[group.service]]\nname = \"s\"\nno_pty = true\ncommand = \"sleep 30\"\n\
             working_dir = \"/nonexistent-zaz-dir\"\n",
        );

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();

        let status = pump_until_group(&mut engine, "g", GroupStatus::Failed).await;
        assert_eq!(status, GroupStatus::Failed);

        engine.shutdown().await.unwrap();
    }

    /// A crash restart that cannot spawn is rescheduled with a longer backoff, and the service is
    /// not left down for good.
    #[tokio::test]
    async fn a_crash_restart_that_cannot_spawn_is_rescheduled() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let work = temp_dir.path().join("work");
        std::fs::create_dir(&work).unwrap();
        write_service_config(
            &config_path,
            &format!("working_dir = \"{}\"", work.display()),
            "[[group.service]]\nname = \"s\"\nno_pty = true\ncommand = \"exit 1\"\n",
        );

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();

        let mut crashed = false;
        for _ in 0..200 {
            engine.check_services().await.unwrap();
            if engine.groups["g"].pending_starts[0].is_some() {
                crashed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(crashed);

        std::fs::remove_dir(&work).unwrap();
        let before = engine.groups["g"].services[0].restart_delay();
        let due = Instant::now() + Duration::from_secs(60);
        engine.advance_starts(due);

        let slot = engine.groups["g"].pending_starts[0].clone();
        assert!(slot.is_some(), "the restart was dropped");
        assert!(engine.groups["g"].services[0].restart_delay() > before);
        assert_ne!(
            engine.groups["g"].state.services[0].status,
            ProcessStatus::Failed
        );

        engine.shutdown().await.unwrap();
    }

    /// After `restart_all`, a dependent waits for the respawn and for its readiness check.
    #[tokio::test]
    async fn after_restart_all_a_dependent_waits_for_the_respawn_and_its_ready_check() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let ready = temp_dir.path().join("ready");
        std::fs::write(&ready, "").unwrap();
        std::fs::write(
            &config_path,
            format!(
                "[[group]]\nname = \"p\"\npatterns = [\"*.never\"]\n\n\
                 [[group.service]]\nname = \"s\"\nno_pty = true\ncommand = \"sleep 30\"\n\
                 ready_check = \"test -f '{ready}'\"\nready_poll_interval = \"20ms\"\n\
                 ready_timeout = \"20s\"\n\n\
                 [[group]]\nname = \"d\"\npatterns = [\"*.never\"]\ndepends_on = [\"p\"]\n\n\
                 [[group.service]]\nname = \"s\"\nno_pty = true\ncommand = \"sleep 30\"\n",
                ready = ready.display()
            ),
        )
        .unwrap();

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();
        assert_eq!(
            pump_until_group(&mut engine, "d", GroupStatus::Ready).await,
            GroupStatus::Ready
        );

        std::fs::remove_file(&ready).unwrap();
        engine.restart_all().await.unwrap();

        for _ in 0..40 {
            engine.check_services().await.unwrap();
            engine.process_task_completions().await;
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_ne!(group_status(&engine, "p"), GroupStatus::Ready);
        assert_eq!(group_status(&engine, "d"), GroupStatus::Waiting);

        std::fs::write(&ready, "").unwrap();
        assert_eq!(
            pump_until_group(&mut engine, "d", GroupStatus::Ready).await,
            GroupStatus::Ready
        );

        engine.shutdown().await.unwrap();
    }

    /// A service with a `ready_check` that crashes inside its window before its group's first
    /// `Ready` keeps the group short of `Ready` through the backoff, and the dependent waits.
    /// Once the respawn passes its check, the group reaches `Ready` and the dependent starts.
    #[tokio::test]
    async fn a_checked_service_crashing_before_the_first_ready_holds_the_group_through_backoff() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("zaz.toml");
        let runs = temp_dir.path().join("runs");
        let ready = temp_dir.path().join("ready");
        std::fs::write(
            &config_path,
            format!(
                "[[group]]\nname = \"p\"\npatterns = [\"*.never\"]\n\n\
                 [[group.service]]\nname = \"s\"\nno_pty = true\n\
                 command = \"n=$(wc -l < '{runs}' 2>/dev/null || echo 0); echo r >> '{runs}'; \
                 if [ $n -eq 0 ]; then exit 1; fi; sleep 30\"\n\
                 ready_check = \"test -f '{ready}'\"\nready_poll_interval = \"20ms\"\n\
                 ready_timeout = \"20s\"\n\n\
                 [[group]]\nname = \"d\"\npatterns = [\"*.never\"]\ndepends_on = [\"p\"]\n\n\
                 [[group.service]]\nname = \"s\"\nno_pty = true\ncommand = \"sleep 30\"\n",
                runs = runs.display(),
                ready = ready.display()
            ),
        )
        .unwrap();

        let mut engine = guarded_engine(&config_path);
        engine.startup().await.unwrap();

        let mut backing_off = false;
        for _ in 0..200 {
            engine.check_services().await.unwrap();
            if engine.groups["p"].pending_starts[0]
                .as_ref()
                .is_some_and(|s| s.cause == starts::StartCause::Crash)
            {
                backing_off = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(backing_off, "the first run never crashed");

        engine.check_services().await.unwrap();
        engine.process_task_completions().await;
        assert_eq!(group_status(&engine, "p"), GroupStatus::Running);
        assert_eq!(group_status(&engine, "d"), GroupStatus::Waiting);

        for _ in 0..80 {
            engine.check_services().await.unwrap();
            engine.process_task_completions().await;
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(read_trace(&runs).len() >= 2, "the service never respawned");
        assert_eq!(group_status(&engine, "p"), GroupStatus::Running);
        assert_eq!(group_status(&engine, "d"), GroupStatus::Waiting);

        std::fs::write(&ready, "").unwrap();
        assert_eq!(
            pump_until_group(&mut engine, "d", GroupStatus::Ready).await,
            GroupStatus::Ready
        );
        assert_eq!(group_status(&engine, "p"), GroupStatus::Ready);

        engine.shutdown().await.unwrap();
    }

    /// A held batch's release returns while the group's delayed start is pending, and a later
    /// tick spawns the service.
    #[tokio::test]
    async fn release_held_returns_before_a_delayed_start_and_a_later_tick_spawns_it() {
        let mut engine = create_test_engine(vec![group_of(
            "g",
            &[],
            vec![delayed(svc("s", "sleep 30"), 10_000)],
        )]);
        engine.groups.get_mut("g").unwrap().left_to_batch = true;

        let began = Instant::now();
        engine.release_held().await;
        assert!(began.elapsed() < Duration::from_secs(5));
        assert!(!engine.groups["g"].left_to_batch);
        assert!(engine.groups["g"].pending_starts[0].is_some());
        assert_eq!(running_services(&engine, "g"), [false]);

        engine.advance_starts(Instant::now() + Duration::from_secs(60));
        assert_eq!(running_services(&engine, "g"), [true]);

        engine.shutdown().await.unwrap();
    }

    // =========================================================================
    // Polling the untouched groups during a reload's stop wait
    // =========================================================================

    pub(super) fn names_of(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    /// Wait until the first service of `group` has exited, without recording the exit.
    async fn wait_until_exited(engine: &mut Engine, group: &str) {
        for _ in 0..400 {
            if !engine.groups.get_mut(group).unwrap().services[0].is_running() {
                return;
            }

            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        panic!("the service of {group} never exited");
    }

    /// The exit of a service in a stopping group is left for the commit to drop. Catches a poll
    /// that records it, which would write a crash restart over the stopping service's state.
    #[tokio::test]
    async fn a_poll_records_no_exit_in_a_stopping_group() {
        let mut engine = create_test_engine(vec![group_of("s", &[], vec![svc("s", "exit 1")])]);
        engine.startup().await.unwrap();
        wait_until_exited(&mut engine, "s").await;

        let stopping = names_of(&["s"]);
        engine
            .poll_services(Instant::now(), Stopping::new(&stopping))
            .await;

        assert!(engine.groups["s"].pending_starts[0].is_none());
        assert!(engine.groups["s"].state.services[0].pid.is_some());

        engine.poll_services(Instant::now(), Stopping::NONE).await;
        assert!(
            engine.groups["s"].pending_starts[0].is_some(),
            "without the set, the same poll records the exit"
        );

        engine.shutdown().await.unwrap();
    }

    /// A start that falls due in a stopping group stays pending. Catches a poll that spawns it
    /// beside the service being stopped.
    #[tokio::test]
    async fn a_poll_spawns_no_due_start_in_a_stopping_group() {
        let mut engine = create_test_engine(vec![
            group_of("s", &[], vec![delayed(svc("s", "sleep 30"), 1_000)]),
            group_of("k", &[], vec![delayed(svc("k", "sleep 30"), 1_000)]),
        ]);

        for name in ["s", "k"] {
            engine.plan_service_action(name, true, &mut StartChain::default());
        }

        let stopping = names_of(&["s"]);
        engine.advance_starts_outside(
            Instant::now() + Duration::from_secs(60),
            Stopping::new(&stopping),
        );

        assert!(engine.groups["s"].pending_starts[0].is_some());
        assert_eq!(running_services(&engine, "s"), [false]);
        assert_eq!(
            running_services(&engine, "k"),
            [true],
            "a group outside the set still spawns"
        );

        engine.shutdown().await.unwrap();
    }

    /// A stopping group does not settle its readiness during the wait. Catches a poll that makes
    /// it `Ready` and releases its dependents, while the stop has cleared the window it waited on.
    #[tokio::test]
    async fn a_poll_settles_no_stopping_group() {
        let mut engine = create_test_engine(vec![
            group_of("s", &[], vec![svc("s", "sleep 30")]),
            group_of("k", &[], vec![svc("k", "sleep 30")]),
        ]);
        engine.startup().await.unwrap();

        for name in ["s", "k"] {
            let group = engine.groups.get_mut(name).unwrap();
            group.state.status = GroupStatus::Running;
            group.reached_ready = false;
            group.pending_ready = Some(PendingReady { cascade: false });
        }

        let stopping = names_of(&["s"]);
        engine.settle_groups(Stopping::new(&stopping)).await;

        assert_eq!(group_status(&engine, "s"), GroupStatus::Running);
        assert!(engine.groups["s"].pending_ready.is_some());
        assert_eq!(
            group_status(&engine, "k"),
            GroupStatus::Ready,
            "a group outside the set settles"
        );

        engine.shutdown().await.unwrap();
    }

    /// A settlement releases waiting dependents, except the ones in the stopping set, whatever
    /// they would run. A group behind a stopping group stays waiting. Catches a release that
    /// spawns tasks, queues a start, or makes an empty group `Ready` inside the set.
    #[tokio::test]
    async fn a_release_starts_nothing_in_a_stopping_group() {
        let mut engine = create_test_engine(vec![
            test_group("a", &[]),
            test_group_with_deps("s1", &["t"], &["a"]),
            group_of("s2", &["a"], vec![svc("s2", "sleep 30")]),
            test_group_with_deps("s3", &[], &["a"]),
            test_group_with_deps("behind", &[], &["s3"]),
            test_group_with_deps("k", &[], &["a"]),
        ]);

        for name in ["s1", "s2", "s3", "behind", "k"] {
            engine.mark_waiting(name);
        }

        let stopping = names_of(&["s1", "s2", "s3"]);
        engine.reach_ready("a", Stopping::new(&stopping));

        assert_eq!(group_status(&engine, "k"), GroupStatus::Ready);
        for name in ["s1", "s2", "s3", "behind"] {
            assert_eq!(group_status(&engine, name), GroupStatus::Waiting, "{name}");
        }
        assert!(engine.running_tasks.is_empty());
        assert!(engine.groups["s2"].queued_start.is_none());
    }

    /// A failed dependency does not skip a waiting group inside the stopping set. Catches a
    /// release that writes a skip onto it.
    #[tokio::test]
    async fn a_release_skips_no_stopping_group() {
        let mut engine = create_test_engine(vec![
            test_group("a", &[]),
            test_group_with_deps("s", &[], &["a"]),
            test_group_with_deps("k", &[], &["a"]),
        ]);
        engine.mark_waiting("s");
        engine.mark_waiting("k");
        engine.mark_blocked("a", GroupStatus::Failed);

        let stopping = names_of(&["s"]);
        engine.release_waiting_dependents("a", Stopping::new(&stopping));

        assert_eq!(group_status(&engine, "s"), GroupStatus::Waiting);
        assert_eq!(group_status(&engine, "k"), GroupStatus::Skipped);
    }

    /// A task that fails during the wait skips what waits behind it, but not a stopping group,
    /// and not the groups behind that. Catches a failure cascade that walks through the set.
    #[tokio::test]
    async fn a_failed_task_during_the_wait_skips_nothing_in_a_stopping_group() {
        let mut engine = create_test_engine(vec![
            test_group("a", &["t"]),
            test_group_with_deps("s", &[], &["a"]),
            test_group_with_deps("behind", &[], &["s"]),
            test_group_with_deps("k", &[], &["a"]),
        ]);
        for name in ["s", "behind", "k"] {
            engine.mark_waiting(name);
        }

        engine.running_tasks.insert("a:t".to_string());
        engine
            .task_completion_tx
            .send(task_completion("a", "t", false))
            .await
            .unwrap();

        let stopping = names_of(&["s"]);
        engine.drain_completions(Stopping::new(&stopping)).await;

        assert_eq!(group_status(&engine, "a"), GroupStatus::Failed);
        assert_eq!(group_status(&engine, "k"), GroupStatus::Skipped);
        assert_eq!(group_status(&engine, "s"), GroupStatus::Waiting);
        assert_eq!(group_status(&engine, "behind"), GroupStatus::Waiting);
    }

    /// An owed restart signals no dependent in the stopping set. Catches a release that re-arms a
    /// stopping service's deadline.
    #[tokio::test]
    async fn an_owed_restart_signals_nothing_in_a_stopping_group() {
        let mut engine = create_test_engine(vec![
            group_of("a", &[], vec![svc("a", "sleep 30")]),
            group_of("s", &["a"], vec![svc("s", "sleep 30")]),
            group_of("k", &["a"], vec![svc("k", "sleep 30")]),
            group_of("behind", &["s"], vec![svc("behind", "sleep 30")]),
        ]);
        engine.startup().await.unwrap();

        let all_ready = pump_until(&mut engine, |e| {
            ["a", "s", "k", "behind"]
                .iter()
                .all(|name| group_status(e, name) == GroupStatus::Ready)
        })
        .await;
        assert!(all_ready, "the chain starts before the cascade is tried");

        let stopping = names_of(&["s"]);
        engine.mark_dependents_owed("a", Stopping::new(&stopping));
        for name in ["s", "behind"] {
            engine.groups.get_mut(name).unwrap().restart.owed = Some("a".to_string());
        }
        engine
            .release_restarts_and_run(Stopping::new(&stopping))
            .await;

        let signalled =
            |engine: &Engine, name: &str| engine.groups[name].services[0].has_stop_deadline();
        assert!(signalled(&engine, "k"), "a group outside the set restarts");
        assert!(!signalled(&engine, "s"));
        assert!(!signalled(&engine, "behind"));

        engine.shutdown().await.unwrap();
    }

    /// A completion for a stopping group waits in the side buffer, and the first drain without
    /// the group takes it ahead of a later one. Catches a drain that handles a stopping group's
    /// result, drops it, or reads it after a later completion.
    #[tokio::test]
    async fn a_stopping_groups_completion_waits_and_is_handled_first_after_the_commit() {
        let mut engine = create_test_engine(vec![test_group("s", &["t"]), test_group("g", &["u"])]);
        engine.running_tasks.insert("s:t".to_string());
        engine.running_tasks.insert("g:u".to_string());

        let mut first = task_completion("s", "t", true);
        first.finished_at = EpochMillis::from_millis(1_000);
        engine.task_completion_tx.send(first).await.unwrap();
        engine
            .task_completion_tx
            .send(task_completion("g", "u", true))
            .await
            .unwrap();

        let stopping = names_of(&["s"]);
        engine.drain_completions(Stopping::new(&stopping)).await;

        assert_eq!(task(&engine, "g", "u").status, ProcessStatus::Success);
        assert_eq!(task(&engine, "s", "t").status, ProcessStatus::Pending);
        assert!(engine.running_tasks.contains("s:t"));
        assert_eq!(engine.deferred_completions.len(), 1);

        let mut later = task_completion("s", "t", true);
        later.finished_at = EpochMillis::from_millis(2_000);
        engine.task_completion_tx.send(later).await.unwrap();
        engine.process_task_completions().await;

        assert!(engine.deferred_completions.is_empty());
        assert!(engine.running_tasks.is_empty());
        assert_eq!(task(&engine, "s", "t").last_finished_at, at(2_000));
    }

    /// A queued start for a stopping group waits in the buffer, and the commit then drops it as
    /// the rebuilt group no longer holds it. Catches a drain that acts on it during the wait, and
    /// a replay that starts the rebuilt group past its gate.
    #[tokio::test]
    async fn a_queued_start_for_a_stopping_group_is_dropped_after_the_commit() {
        let mut engine = create_test_engine(vec![group_of("s", &[], vec![svc("s", "sleep 30")])]);
        engine.mark_waiting("s");
        engine.queue_service_action("s", true, false, TriggerKind::Startup);
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        let stopping = names_of(&["s"]);
        engine.drain_completions(Stopping::new(&stopping)).await;

        assert_eq!(engine.deferred_completions.len(), 1);
        assert!(engine.groups["s"].queued_start.is_some());
        assert!(!engine.groups["s"].services_started);

        let mut rebuilt = group_of("s", &[], vec![svc("s", "sleep 31")]);
        rebuilt.patterns = vec!["*.changed".to_string()];
        rebuild_for_test(&mut engine, vec![rebuilt]);
        engine.process_task_completions().await;

        assert!(engine.deferred_completions.is_empty());
        assert!(engine.owed_service_actions.is_empty());
        assert!(!engine.groups["s"].services_started);
        assert_eq!(running_services(&engine, "s"), [false]);
    }

    /// An action the drain already owes a stopping group is dropped, not run. Catches a drain
    /// that starts the group's services on it.
    #[tokio::test]
    async fn an_owed_action_for_a_stopping_group_is_dropped() {
        let mut engine = create_test_engine(vec![group_of("s", &[], vec![svc("s", "sleep 30")])]);
        let generation = engine.groups["s"].generation;
        engine.owed_service_actions.push_back(OwedAction::new(
            "s",
            generation,
            true,
            false,
            TriggerKind::FileChange,
        ));

        let stopping = names_of(&["s"]);
        engine.drain_completions(Stopping::new(&stopping)).await;

        assert!(engine.owed_service_actions.is_empty());
        assert!(!engine.groups["s"].services_started);
        assert_eq!(running_services(&engine, "s"), [false]);
    }

    /// A skip written onto a stopping group does not reach its kept dependents, and the commit
    /// drops it. The rebuilt group's `Ready` then starts them. The skip is injected, since no
    /// route writes one once every cascade is guarded.
    #[tokio::test]
    async fn a_skip_on_a_stopping_group_spares_its_dependents_and_is_gone_after_the_commit() {
        let mut engine = create_test_engine(vec![
            test_group("r", &[]),
            test_group_with_deps("d", &[], &["r"]),
        ]);
        engine.mark_waiting("d");

        let stopping = names_of(&["r"]);
        engine.begin_stopping(&stopping);
        engine.cascade_skip("r", Stopping::new(&stopping));

        assert_eq!(group_status(&engine, "r"), GroupStatus::Skipped);
        assert_eq!(group_status(&engine, "d"), GroupStatus::Waiting);

        let mut rebuilt = test_group("r", &[]);
        rebuilt.patterns = vec!["*.changed".to_string()];
        rebuild_for_test(
            &mut engine,
            vec![rebuilt, test_group_with_deps("d", &[], &["r"])],
        );

        assert_eq!(group_status(&engine, "r"), GroupStatus::Pending);

        engine.reach_ready("r", Stopping::NONE);
        assert_eq!(group_status(&engine, "d"), GroupStatus::Ready);
    }

    /// A kept group released with only a queued start goes back to waiting when its dependency is
    /// about to stop, so the commit does not start it before the rebuilt dependency is ready. A
    /// group that began a task or spawned a service is not sent back. Catches a stop that leaves
    /// the queued start for the commit, and a recall that would rerun a finished task.
    #[tokio::test]
    async fn a_released_group_goes_back_to_waiting_when_its_dependency_starts_stopping() {
        let mut engine = create_test_engine(vec![
            group_of("r", &[], vec![svc("r", "sleep 30")]),
            group_of("queued", &["r"], vec![svc("queued", "sleep 30")]),
            group_of("running", &["r"], vec![svc("running", "sleep 30")]),
            group_of("elsewhere", &[], vec![svc("elsewhere", "sleep 30")]),
        ]);

        engine.mark_waiting("queued");
        let startup = engine.startup_context();
        engine.keep_waiting_trigger("queued", &startup);
        engine.queue_service_action("queued", true, false, TriggerKind::Startup);
        let generation = engine.groups["queued"].generation;
        engine.owed_service_actions.push_back(OwedAction::new(
            "queued",
            generation,
            true,
            false,
            TriggerKind::FileChange,
        ));

        engine.plan_service_action("running", true, &mut StartChain::default());
        assert_eq!(running_services(&engine, "running"), [true]);

        engine.begin_stopping(&names_of(&["r"]));

        let queued = &engine.groups["queued"];
        assert!(queued.queued_start.is_none());
        assert!(
            queued.waiting_trigger.is_some(),
            "the release keeps its trigger"
        );
        assert_eq!(queued.state.status, GroupStatus::Waiting);
        assert_eq!(engine.standing_of("queued"), Standing::Waiting);
        assert!(engine.owed_service_actions.is_empty());
        assert_eq!(running_services(&engine, "running"), [true]);

        engine.shutdown().await.unwrap();
    }

    /// A group with a finished task and a start still pending is held, not sent back. Its task
    /// ran once, and still has. Catches a recall that would run it again under another trigger.
    #[tokio::test]
    async fn a_group_with_a_finished_task_and_a_pending_start_is_held_and_starts_after_the_commit()
    {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let trace = temp_dir.path().join("trace");
        let mut held = test_group_with_command(
            "held",
            &["t"],
            &format!("echo ran >> '{}'", trace.display()),
        );
        held.depends_on = vec!["r".to_string()];
        held.services = vec![delayed(svc("held", "sleep 30"), 1_000)];
        let mut engine = create_test_engine(vec![group_of("r", &[], vec![]), held]);

        let ctx = engine.startup_context();
        engine.spawn_group_tasks("held", &ctx);
        assert!(engine.wait_for_tasks().await);
        assert!(engine.groups["held"].pending_starts[0].is_some());

        let stopping = names_of(&["r"]);
        engine.begin_stopping(&stopping);
        assert!(
            engine.groups["held"].pending_starts[0].is_some(),
            "the start is held, not recalled"
        );

        let later = Instant::now() + Duration::from_secs(60);
        engine
            .poll_during_stops(Stopping::new(&stopping), later)
            .await;
        assert_eq!(running_services(&engine, "held"), [false]);

        engine.poll_during_stops(Stopping::NONE, later).await;
        engine.poll_during_stops(Stopping::NONE, later).await;
        assert_eq!(running_services(&engine, "held"), [true]);
        assert_eq!(read_trace(&trace), ["ran"], "the task ran once");

        engine.shutdown().await.unwrap();
    }

    /// A held group's cleanup hook that is already running is left to finish, and the service
    /// spawns only after the commit. Catches a hold that kills the hook, or one that lets the
    /// service spawn beside its dependency's stop.
    #[tokio::test]
    async fn a_held_groups_running_cleanup_hook_finishes_and_its_service_spawns_after_the_commit() {
        let mut hooked = group_of("held", &["r"], vec![svc("held", "sleep 30")]);
        hooked.services[0].cleanup_command = Some("sleep 0.3".to_string());
        let mut engine = create_test_engine(vec![group_of("r", &[], vec![]), hooked]);

        engine.plan_service_action("held", true, &mut StartChain::default());
        assert!(engine.groups["held"].services[0].cleanup_running());

        let stopping = names_of(&["r"]);
        engine.begin_stopping(&stopping);
        assert!(
            engine.groups["held"].services[0].cleanup_running(),
            "the hold leaves a running hook alone"
        );

        tokio::time::sleep(Duration::from_millis(600)).await;
        let later = Instant::now() + Duration::from_secs(60);
        engine
            .poll_during_stops(Stopping::new(&stopping), later)
            .await;
        assert_eq!(running_services(&engine, "held"), [false]);

        engine.poll_during_stops(Stopping::NONE, later).await;
        assert_eq!(running_services(&engine, "held"), [true]);

        engine.shutdown().await.unwrap();
    }

    /// A group that already spawned a service carries on while its dependency stops. Its exit is
    /// recorded and its restart spawns when due. Catches a hold that is wider than "has not
    /// started", which would drop the restart.
    #[tokio::test]
    async fn a_group_that_already_spawned_carries_on_while_its_dependency_stops() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let trace = temp_dir.path().join("trace");
        let command = format!("echo run >> '{}'; exit 1", trace.display());
        let mut engine = create_test_engine(vec![
            group_of("r", &[], vec![svc("r", "sleep 30")]),
            group_of("c", &["r"], vec![svc("c", &command)]),
        ]);
        engine.plan_service_action("c", true, &mut StartChain::default());
        wait_until_exited(&mut engine, "c").await;

        let stopping = names_of(&["r"]);
        engine.begin_stopping(&stopping);
        let later = Instant::now() + Duration::from_secs(60);
        engine
            .poll_during_stops(Stopping::new(&stopping), later)
            .await;
        assert_eq!(engine.groups["c"].state.services[0].exit_code, Some(1));

        engine
            .poll_during_stops(Stopping::new(&stopping), later + Duration::from_secs(60))
            .await;
        for _ in 0..400 {
            if read_trace(&trace).len() == 2 {
                break;
            }

            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let ran = read_trace(&trace);
        engine.shutdown().await.unwrap();

        assert_eq!(ran, ["run", "run"], "the restart spawned during the wait");
    }

    /// A kept group of tasks only, depending on a group that is stopping, does not settle during
    /// the wait. Its result is handled after the commit, and its own dependents then start.
    /// Catches a drain that turns it `Ready` and starts them while their grandparent goes down.
    #[tokio::test]
    async fn a_task_only_group_depending_on_a_stopping_group_settles_after_the_commit() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let trace = temp_dir.path().join("trace");
        let mut engine = create_test_engine(vec![
            group_of("r", &[], vec![]),
            {
                let mut held = test_group_with_command(
                    "held",
                    &["t"],
                    &format!("echo ran >> '{}'", trace.display()),
                );
                held.depends_on = vec!["r".to_string()];
                held
            },
            test_group_with_deps("after", &[], &["held"]),
        ]);
        engine.mark_waiting("after");
        let ctx = engine.startup_context();
        engine.spawn_group_tasks("held", &ctx);

        let stopping = names_of(&["r"]);
        engine.begin_stopping(&stopping);
        for _ in 0..400 {
            engine
                .poll_during_stops(Stopping::new(&stopping), Instant::now())
                .await;
            if engine.deferred_completions.len() == 1 {
                break;
            }

            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert_eq!(engine.deferred_completions.len(), 1);
        assert_eq!(group_status(&engine, "held"), GroupStatus::Running);
        assert_eq!(group_status(&engine, "after"), GroupStatus::Waiting);

        engine.process_task_completions().await;

        assert_eq!(group_status(&engine, "held"), GroupStatus::Ready);
        assert_eq!(group_status(&engine, "after"), GroupStatus::Ready);
        assert_eq!(read_trace(&trace), ["ran"], "the task ran once");
    }

    /// A task that fails in a held group is reported after the commit, and skips its dependents
    /// then. Catches a failure that is lost, or one reported during the wait.
    #[tokio::test]
    async fn a_failed_task_in_a_held_group_is_reported_after_the_commit() {
        let mut engine = create_test_engine(vec![
            group_of("r", &[], vec![]),
            {
                let mut held = test_group_with_command("held", &["t"], "exit 1");
                held.depends_on = vec!["r".to_string()];
                held
            },
            test_group_with_deps("after", &[], &["held"]),
        ]);
        engine.mark_waiting("after");
        let ctx = engine.startup_context();
        engine.spawn_group_tasks("held", &ctx);

        let stopping = names_of(&["r"]);
        engine.begin_stopping(&stopping);
        for _ in 0..400 {
            engine
                .poll_during_stops(Stopping::new(&stopping), Instant::now())
                .await;
            if engine.deferred_completions.len() == 1 {
                break;
            }

            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert_eq!(engine.deferred_completions.len(), 1);
        assert_eq!(group_status(&engine, "held"), GroupStatus::Running);
        assert_eq!(group_status(&engine, "after"), GroupStatus::Waiting);

        engine.process_task_completions().await;

        assert_eq!(group_status(&engine, "held"), GroupStatus::Failed);
        assert_eq!(group_status(&engine, "after"), GroupStatus::Skipped);
    }

    /// A kept dependent whose startup task ends during the wait starts no service and turns none
    /// of its own dependents `Ready`. After the commit its service starts, and the task ran once.
    /// Catches a drain that settles the group during the wait, and a recall that reruns the task.
    #[tokio::test]
    async fn a_running_task_of_a_held_group_ends_during_the_wait_and_settles_after_the_commit() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let trace = temp_dir.path().join("trace");
        let mut held = test_group_with_command(
            "held",
            &["t"],
            &format!("sleep 0.2; echo ran >> '{}'", trace.display()),
        );
        held.depends_on = vec!["r".to_string()];
        held.services = vec![svc("held", "sleep 30")];
        let mut engine = create_test_engine(vec![
            group_of("r", &[], vec![]),
            held,
            test_group_with_deps("after", &[], &["held"]),
        ]);
        engine.mark_waiting("after");
        let ctx = engine.startup_context();
        engine.spawn_group_tasks("held", &ctx);

        let stopping = names_of(&["r"]);
        engine.begin_stopping(&stopping);
        for _ in 0..400 {
            engine
                .poll_during_stops(Stopping::new(&stopping), Instant::now())
                .await;
            if engine.deferred_completions.len() == 1 {
                break;
            }

            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert_eq!(engine.deferred_completions.len(), 1, "the task ended");
        assert_eq!(running_services(&engine, "held"), [false]);
        assert_eq!(group_status(&engine, "after"), GroupStatus::Waiting);

        let commit_poll = Instant::now() + Duration::from_secs(60);
        engine
            .poll_during_stops(Stopping::new(&stopping), commit_poll)
            .await;
        assert_eq!(running_services(&engine, "held"), [false]);

        let started = pump_until(&mut engine, |e| service_is_running(e, "held")).await;
        let ran = read_trace(&trace);
        engine.shutdown().await.unwrap();

        assert!(
            started,
            "the service starts once the poll no longer holds the group"
        );
        assert_eq!(ran, ["ran"], "the task ran once");
    }

    /// A completion for a held group stays in the buffer through every drain that holds the
    /// group, not only the first. Catches a buffer scan that reads the stopping set alone.
    #[tokio::test]
    async fn a_held_groups_buffered_completion_stays_buffered_until_the_set_is_empty() {
        let mut held = test_group_with_command("held", &["t"], "exit 0");
        held.depends_on = vec!["r".to_string()];
        let mut engine = create_test_engine(vec![group_of("r", &[], vec![]), held]);
        engine.running_tasks.insert("held:t".to_string());
        engine
            .task_completion_tx
            .send(task_completion("held", "t", true))
            .await
            .unwrap();

        let stopping = names_of(&["r"]);
        engine.drain_completions(Stopping::new(&stopping)).await;
        engine.drain_completions(Stopping::new(&stopping)).await;

        assert_eq!(engine.deferred_completions.len(), 1);
        assert!(engine.running_tasks.contains("held:t"));

        engine.drain_completions(Stopping::NONE).await;

        assert!(engine.deferred_completions.is_empty());
        assert!(engine.running_tasks.is_empty());
    }

    /// An action owed to a held group waits in the queue, behind nothing it blocks, and runs once
    /// the group is no longer held. Catches an owed loop that reads the stopping set alone.
    #[tokio::test]
    async fn an_owed_action_for_a_held_group_waits_for_the_commit() {
        let mut engine = create_test_engine(vec![
            group_of("r", &[], vec![]),
            group_of("held", &["r"], vec![svc("held", "sleep 30")]),
        ]);
        let generation = engine.groups["held"].generation;
        engine.owed_service_actions.push_back(OwedAction::new(
            "held",
            generation,
            true,
            false,
            TriggerKind::FileChange,
        ));

        let stopping = names_of(&["r"]);
        engine.drain_completions(Stopping::new(&stopping)).await;

        assert_eq!(engine.owed_service_actions.len(), 1);
        assert_eq!(running_services(&engine, "held"), [false]);

        engine.drain_completions(Stopping::NONE).await;

        assert!(engine.owed_service_actions.is_empty());
        assert_eq!(running_services(&engine, "held"), [true]);

        engine.shutdown().await.unwrap();
    }

    /// A held group does not settle its readiness during the wait. Catches a settlement that
    /// reads the stopping set alone, and turns a group `Ready` that has not started.
    #[tokio::test]
    async fn a_held_group_does_not_settle_during_the_wait() {
        let mut engine = create_test_engine(vec![
            group_of("r", &[], vec![]),
            test_group_with_deps("held", &[], &["r"]),
            test_group_with_deps("after", &[], &["held"]),
        ]);
        engine.mark_waiting("after");
        engine.groups.get_mut("held").unwrap().pending_ready =
            Some(PendingReady { cascade: false });

        let stopping = names_of(&["r"]);
        engine.settle_groups(Stopping::new(&stopping)).await;

        assert!(engine.groups["held"].pending_ready.is_some());
        assert_eq!(group_status(&engine, "after"), GroupStatus::Waiting);

        engine.settle_groups(Stopping::NONE).await;

        assert_eq!(group_status(&engine, "held"), GroupStatus::Ready);
        assert_eq!(group_status(&engine, "after"), GroupStatus::Ready);
    }

    /// A shutdown that cuts an apply short, with a completion still held, ends with no service
    /// left and no hang. Catches a shutdown that waits on the buffered completion.
    #[tokio::test]
    async fn a_shutdown_during_the_wait_with_a_held_completion_leaves_nothing_running() {
        let mut held = test_group_with_command("held", &["t"], "exit 0");
        held.depends_on = vec!["r".to_string()];
        let mut engine = create_test_engine(vec![
            group_of("r", &[], vec![svc("r", "sleep 30")]),
            held,
            group_of("k", &[], vec![svc("k", "sleep 30")]),
        ]);
        engine.startup().await.unwrap();
        engine.running_tasks.insert("held:t".to_string());
        engine
            .task_completion_tx
            .send(task_completion("held", "t", true))
            .await
            .unwrap();

        let stopping = names_of(&["r"]);
        engine.begin_stopping(&stopping);
        engine
            .poll_during_stops(Stopping::new(&stopping), Instant::now())
            .await;
        assert_eq!(engine.deferred_completions.len(), 1);

        let done = tokio::time::timeout(Duration::from_secs(20), engine.shutdown()).await;

        assert!(done.is_ok(), "the shutdown hung");
        for name in ["r", "k"] {
            assert!(!engine.groups.get_mut(name).unwrap().services[0].is_running());
        }
    }

    /// The force-kill wait that only a cleanup hook holds still polls the other groups. Catches a
    /// reap loop that sleeps through the hook wait.
    #[tokio::test]
    async fn a_reap_held_only_by_a_cleanup_hook_polls_the_other_groups() {
        let mut hooked = group_of("s", &[], vec![svc("s", "sleep 30")]);
        hooked.services[0].cleanup_command = Some("sleep 3".to_string());
        let mut engine = create_test_engine(vec![
            hooked,
            group_of("kept", &[], vec![svc("kept", "sleep 0.3; exit 3")]),
        ]);

        for name in ["s", "kept"] {
            engine.plan_service_action(name, true, &mut StartChain::default());
        }
        assert!(engine.groups["s"].services[0].cleanup_running());
        wait_until_exited(&mut engine, "kept").await;

        let began = Instant::now();
        engine.reap_stopped(&names_of(&["s"])).await;
        let elapsed = began.elapsed();
        let recorded = engine.groups["kept"].pending_starts[0].is_some();
        engine.shutdown().await.unwrap();

        assert!(
            elapsed >= Duration::from_millis(900),
            "the reap took {elapsed:?}"
        );
        assert!(
            recorded,
            "the exit was not recorded while the reap waited on the hook"
        );
    }

    /// Run `settle_groups` with `a` ready to settle, and `s` waiting on it.
    fn engine_with_stopping_waiter(extra_group: Option<Group>) -> KillOnDrop {
        let mut groups = vec![
            test_group("a", &[]),
            test_group_with_deps("s", &[], &["a"]),
            test_group_with_deps("k", &[], &["a"]),
        ];
        groups.extend(extra_group);

        let mut engine = create_test_engine(groups);
        engine.mark_waiting("s");
        engine.mark_waiting("k");
        engine
    }

    /// The forwarding hops of the stopping set, each reached through its real caller. Each
    /// assertion fails when that hop passes an empty set on, since the group in the set is then
    /// started or skipped by the next step down.
    #[tokio::test]
    async fn finish_ready_forwards_the_set_to_reach_ready() {
        let mut engine = engine_with_stopping_waiter(None);
        let stopping = names_of(&["s"]);

        engine
            .finish_ready("a", false, Stopping::new(&stopping))
            .await;

        assert_eq!(group_status(&engine, "k"), GroupStatus::Ready);
        assert_eq!(group_status(&engine, "s"), GroupStatus::Waiting);
    }

    #[tokio::test]
    async fn finish_ready_owes_no_restart_to_a_stopping_dependent() {
        // Only a group without services owes its dependents from here. One with services owes
        // them at its signal.
        let mut engine = create_test_engine(vec![
            group_of("a", &[], vec![]),
            group_of("s", &["a"], vec![svc("s", "sleep 30")]),
            group_of("k", &["a"], vec![svc("k", "sleep 30")]),
        ]);
        engine.startup().await.unwrap();
        let all_ready = pump_until(&mut engine, |e| {
            ["a", "s", "k"]
                .iter()
                .all(|name| group_status(e, name) == GroupStatus::Ready)
        })
        .await;
        assert!(all_ready);

        let stopping = names_of(&["s"]);
        engine
            .finish_ready("a", true, Stopping::new(&stopping))
            .await;
        assert!(engine.groups["s"].restart.owed.is_none());
        engine
            .release_restarts_and_run(Stopping::new(&stopping))
            .await;

        assert!(engine.groups["k"].services[0].has_stop_deadline());
        assert!(!engine.groups["s"].services[0].has_stop_deadline());

        engine.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_waiting_group_that_turns_ready_forwards_the_set_to_reach_ready() {
        let mut engine = create_test_engine(vec![
            test_group("a", &[]),
            test_group_with_deps("b", &[], &["a"]),
            test_group_with_deps("s", &[], &["b"]),
        ]);
        engine.mark_waiting("b");
        engine.mark_waiting("s");

        let stopping = names_of(&["s"]);
        engine.reach_ready("a", Stopping::new(&stopping));

        assert_eq!(group_status(&engine, "b"), GroupStatus::Ready);
        assert_eq!(group_status(&engine, "s"), GroupStatus::Waiting);
    }

    #[tokio::test]
    async fn a_failed_readiness_forwards_the_set_to_the_failure_cascade() {
        let mut engine = engine_with_stopping_waiter(None);
        engine.groups.get_mut("a").unwrap().pending_ready = Some(PendingReady { cascade: false });

        let stopping = names_of(&["s"]);
        engine
            .settle_group_readiness("a", false, Stopping::new(&stopping))
            .await;

        assert_eq!(group_status(&engine, "a"), GroupStatus::Failed);
        assert_eq!(group_status(&engine, "k"), GroupStatus::Skipped);
        assert_eq!(group_status(&engine, "s"), GroupStatus::Waiting);
    }

    #[tokio::test]
    async fn a_passed_readiness_forwards_the_set_to_finish_ready() {
        let mut engine = engine_with_stopping_waiter(None);
        engine.groups.get_mut("a").unwrap().pending_ready = Some(PendingReady { cascade: false });

        let stopping = names_of(&["s"]);
        engine
            .settle_group_readiness("a", true, Stopping::new(&stopping))
            .await;

        assert_eq!(group_status(&engine, "k"), GroupStatus::Ready);
        assert_eq!(group_status(&engine, "s"), GroupStatus::Waiting);
    }

    #[tokio::test]
    async fn settling_the_groups_forwards_the_set_to_the_readiness_step() {
        let mut engine = engine_with_stopping_waiter(None);
        engine.groups.get_mut("a").unwrap().pending_ready = Some(PendingReady { cascade: false });

        let stopping = names_of(&["s"]);
        engine.settle_groups(Stopping::new(&stopping)).await;

        assert_eq!(group_status(&engine, "k"), GroupStatus::Ready);
        assert_eq!(group_status(&engine, "s"), GroupStatus::Waiting);
    }

    #[tokio::test]
    async fn settle_or_hold_forwards_the_set_to_both_outcomes() {
        let stopping = names_of(&["s"]);

        let mut engine = engine_with_stopping_waiter(None);
        engine
            .settle_or_hold("a", false, Stopping::new(&stopping))
            .await;
        assert_eq!(group_status(&engine, "k"), GroupStatus::Ready);
        assert_eq!(group_status(&engine, "s"), GroupStatus::Waiting);

        let mut failing = create_test_engine(vec![
            group_of("a", &[], vec![svc("a", "sleep 30")]),
            test_group_with_deps("s", &[], &["a"]),
            test_group_with_deps("k", &[], &["a"]),
        ]);
        failing.mark_waiting("s");
        failing.mark_waiting("k");
        failing.groups.get_mut("a").unwrap().state.services[0].status = ProcessStatus::Failed;
        failing
            .settle_or_hold("a", false, Stopping::new(&stopping))
            .await;
        assert_eq!(group_status(&failing, "k"), GroupStatus::Skipped);
        assert_eq!(group_status(&failing, "s"), GroupStatus::Waiting);
    }

    #[tokio::test]
    async fn the_owed_loop_forwards_the_set_to_the_settlement() {
        let mut engine = engine_with_stopping_waiter(None);
        let generation = engine.groups["a"].generation;
        let mut owed = OwedAction::new("a", generation, true, false, TriggerKind::FileChange);
        owed.planned = true;
        engine.owed_service_actions.push_back(owed);

        let stopping = names_of(&["s"]);
        engine.drain_completions(Stopping::new(&stopping)).await;

        assert_eq!(group_status(&engine, "k"), GroupStatus::Ready);
        assert_eq!(group_status(&engine, "s"), GroupStatus::Waiting);
    }

    #[tokio::test]
    async fn a_release_forwards_the_set_to_the_skip_cascade() {
        let mut engine = create_test_engine(vec![
            test_group("a", &[]),
            test_group_with_deps("k", &[], &["a"]),
            test_group_with_deps("s", &[], &["k"]),
        ]);
        engine.mark_waiting("k");
        engine.mark_waiting("s");
        engine.mark_blocked("a", GroupStatus::Failed);

        let stopping = names_of(&["s"]);
        engine.release_waiting_dependents("a", Stopping::new(&stopping));

        assert_eq!(group_status(&engine, "k"), GroupStatus::Skipped);
        assert_eq!(group_status(&engine, "s"), GroupStatus::Waiting);
    }

    #[tokio::test]
    async fn both_skip_cascades_forward_the_set_to_the_walk() {
        let stopping = names_of(&["s"]);

        for failure in [false, true] {
            let mut engine = create_test_engine(vec![
                test_group("a", &[]),
                test_group_with_deps("s", &[], &["a"]),
            ]);
            engine.mark_waiting("s");

            if failure {
                engine.cascade_failure("a", Failure::TaskRun, Stopping::new(&stopping));
            } else {
                engine.cascade_skip("a", Stopping::new(&stopping));
            }

            assert_eq!(
                group_status(&engine, "s"),
                GroupStatus::Waiting,
                "{failure}"
            );
        }
    }

    #[tokio::test]
    async fn a_stopping_group_is_not_owed_the_restart_of_the_one_behind_a_dependent() {
        let mut engine = create_test_engine(vec![
            group_of("a", &[], vec![svc("a", "sleep 30")]),
            group_of("m", &["a"], vec![svc("m", "sleep 30")]),
            group_of("s", &["m"], vec![svc("s", "sleep 30")]),
        ]);
        engine.startup().await.unwrap();
        let all_ready = pump_until(&mut engine, |e| {
            ["a", "m", "s"]
                .iter()
                .all(|name| group_status(e, name) == GroupStatus::Ready)
        })
        .await;
        assert!(all_ready);

        let stopping = names_of(&["s"]);
        engine.mark_dependents_owed("a", Stopping::new(&stopping));
        engine
            .release_restarts_and_run(Stopping::new(&stopping))
            .await;

        assert!(engine.groups["s"].restart.owed.is_none());
        assert!(engine.groups["m"].services[0].has_stop_deadline());
        assert!(!engine.groups["s"].services[0].has_stop_deadline());

        engine.shutdown().await.unwrap();
    }

    /// A signal that fails for one service does not stop the rest of its group from being
    /// signalled. The first service moves itself out of its own process group, so the signal to
    /// that group finds nothing. Catches a loop that returns on the first failed signal.
    #[tokio::test]
    async fn a_failed_signal_to_one_service_does_not_skip_the_rest_of_its_group() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let moved = temp_dir.path().join("moved");
        let leave = format!(
            "exec perl -MPOSIX -e 'setpgid(0, getpgrp(getppid())) or die; open(F, \">{}\"); close(F); sleep 1'",
            moved.display()
        );
        let mut engine = create_test_engine(vec![group_of(
            "g",
            &[],
            vec![svc("bad", &leave), svc("good", "sleep 30")],
        )]);
        engine.startup().await.unwrap();
        for _ in 0..400 {
            if moved.exists() {
                break;
            }

            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(moved.exists(), "the first service never left its group");

        engine.plan_service_action("g", false, &mut StartChain::default());

        assert!(
            engine.groups["g"].services[1].has_stop_deadline(),
            "the second service was never signalled"
        );

        engine.shutdown().await.unwrap();
    }

    /// The pieces the apply tests share. A service that ignores SIGTERM holds the stop wait until
    /// the test writes `release`, and a patterns change makes its group a reload target.
    struct PollPaths {
        config: PathBuf,
        trapping: PathBuf,
        release: PathBuf,
        trace: PathBuf,
        marker: PathBuf,
        marker_late: PathBuf,
    }

    fn poll_paths(dir: &Path) -> PollPaths {
        PollPaths {
            config: dir.join("zaz.toml"),
            trapping: dir.join("trapping"),
            release: dir.join("release"),
            trace: dir.join("trace"),
            marker: dir.join("listening"),
            marker_late: dir.join("listening-late"),
        }
    }

    /// Write a config of the holding group `hold`, which `hold_pattern` lets a test change, and
    /// the extra groups the test needs.
    fn write_poll_config(paths: &PollPaths, hold_pattern: &str, extra: &str) {
        let config = format!(
            r#"
[[group]]
name = "hold"
patterns = ["{hold_pattern}"]

[[group.service]]
name = "hold"
command = "trap '' TERM; : > '{trapping}'; while [ ! -f '{release}' ]; do sleep 0.05; done"
no_pty = true
stop_timeout = "20s"
{extra}"#,
            trapping = paths.trapping.display(),
            release = paths.release.display(),
        );
        std::fs::write(&paths.config, config).unwrap();
    }

    fn checked_service_group(name: &str, depends: &[&str], marker: &Path, timeout: &str) -> String {
        let depends: Vec<String> = depends.iter().map(|d| format!("\"{d}\"")).collect();

        format!(
            r#"
[[group]]
name = "{name}"
patterns = ["{name}.never-matches"]
depends_on = [{depends}]

[[group.service]]
name = "{name}"
command = "sleep 30"
no_pty = true
ready_check = "test -f '{marker}'"
ready_poll_interval = "20ms"
ready_timeout = "{timeout}"
"#,
            depends = depends.join(", "),
            marker = marker.display(),
        )
    }

    fn plain_service_group(name: &str, depends: &[&str], command: &str) -> String {
        let depends: Vec<String> = depends.iter().map(|d| format!("\"{d}\"")).collect();

        format!(
            r#"
[[group]]
name = "{name}"
patterns = ["{name}.never-matches"]
depends_on = [{depends}]

[[group.service]]
name = "{name}"
command = "{command}"
no_pty = true
"#,
            depends = depends.join(", "),
        )
    }

    /// Wait on the published state until `done` holds, or give up after five seconds. Then write
    /// the release file, so the held stop ends whatever happened. It says whether `done` held.
    async fn watch_then_release(
        state: &mut watch::Receiver<DaemonState>,
        release: &Path,
        done: impl Fn(&DaemonState) -> bool,
    ) -> bool {
        let seen = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if done(&state.borrow_and_update()) {
                    return;
                }

                state.changed().await.unwrap();
            }
        })
        .await
        .is_ok();

        std::fs::write(release, "").unwrap();

        seen
    }

    /// Start the engine and wait for the holding service to trap SIGTERM.
    async fn start_holding(paths: &PollPaths) -> KillOnDrop {
        let mut engine = guarded_engine(&paths.config);
        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);
        wait_until_trapping(&paths.trapping).await;

        engine
    }

    /// A service in an untouched group that exits during a reload's stop wait is recorded then,
    /// with its true run length, while the stopping service still holds its pid. Catches a stop
    /// wait that polls nothing, which leaves the exit for the next tick after the reload.
    #[tokio::test]
    async fn an_exit_in_an_untouched_group_is_recorded_during_the_stop_wait() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let paths = poll_paths(temp_dir.path());
        let crasher = plain_service_group("kept", &[], "sleep 0.3; exit 3");
        write_poll_config(&paths, "hold.never-matches", &crasher);

        let started = Instant::now();
        let mut engine = start_holding(&paths).await;
        write_poll_config(&paths, "hold.changed", &crasher);

        let mut state = engine.busy_snapshot().state;
        let (result, seen) = tokio::join!(
            engine.reload_config(),
            watch_then_release(&mut state, &paths.release, |state| {
                let kept = &state.groups["kept"].services[0];
                let hold = &state.groups["hold"].services[0];

                kept.status == ProcessStatus::Backoff
                    && kept.exit_code == Some(3)
                    && hold.pid.is_some()
            })
        );
        let elapsed = started.elapsed().as_millis() as u64;
        let kept = engine.state().groups["kept"].services[0].clone();
        engine.shutdown().await.unwrap();

        assert!(matches!(result, ReloadResult::Success { .. }), "{result:?}");
        assert!(seen, "status never showed the exit during the wait");

        let run = kept.duration_ms.expect("the exit carries its run length");
        assert!(
            (250..=elapsed).contains(&run),
            "run {run} ms of {elapsed} ms"
        );
    }

    /// A crash loop in an untouched group keeps its schedule through the poll. A restart spawns
    /// when due, and the next exit doubles the delay. Catches a poll that resets the backoff or
    /// restarts early. The times are injected, so nothing sleeps through a delay.
    #[tokio::test]
    async fn a_crash_loop_polled_during_the_wait_restarts_when_due_with_growing_backoff() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let trace = temp_dir.path().join("trace");
        let command = format!("echo run >> '{}'; exit 1", trace.display());
        let mut engine = create_test_engine(vec![
            group_of("kept", &[], vec![svc("kept", &command)]),
            group_of("s", &[], vec![svc("s", "sleep 30")]),
        ]);
        engine.startup().await.unwrap();

        let stopping = names_of(&["s"]);
        let base = Instant::now();
        let due = |engine: &Engine| match engine.groups["kept"].pending_starts[0]
            .as_ref()
            .map(|start| start.phase)
        {
            Some(StartPhase::Delayed { due }) => Some(due),
            _ => None,
        };

        let mut at_base = None;
        for _ in 0..400 {
            engine
                .poll_during_stops(Stopping::new(&stopping), base)
                .await;
            at_base = due(&engine);
            if at_base.is_some() {
                break;
            }

            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(at_base, Some(base + Duration::from_secs(1)));
        assert_eq!(read_trace(&trace).len(), 1);

        let second = base + Duration::from_secs(1);
        let mut at_second = None;
        for _ in 0..400 {
            engine
                .poll_during_stops(Stopping::new(&stopping), second)
                .await;
            if read_trace(&trace).len() == 2 {
                at_second = due(&engine);
                if at_second.is_some() {
                    break;
                }
            }

            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(at_second, Some(second + Duration::from_secs(2)));

        engine.shutdown().await.unwrap();
    }

    /// A group whose readiness check passes during the stop wait reaches `Ready`, and its waiting
    /// dependent starts before the reload returns. Catches a stop wait that does not poll, which
    /// leaves both for the first tick after it.
    #[tokio::test]
    async fn a_ready_during_the_stop_wait_starts_its_dependent_before_the_reload_returns() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let paths = poll_paths(temp_dir.path());
        let extra = format!(
            "{}{}",
            checked_service_group("base", &[], &paths.marker, "10s"),
            plain_service_group("dependent", &["base"], "sleep 30"),
        );
        write_poll_config(&paths, "hold.never-matches", &extra);

        let mut engine = start_holding(&paths).await;
        assert_eq!(group_status(&engine, "dependent"), GroupStatus::Waiting);

        std::fs::write(&paths.marker, "").unwrap();
        write_poll_config(&paths, "hold.changed", &extra);

        let mut state = engine.busy_snapshot().state;
        let (result, seen) = tokio::join!(
            engine.reload_config(),
            watch_then_release(&mut state, &paths.release, |state| {
                state.groups["base"].status == GroupStatus::Ready
                    && state.groups["dependent"].services[0].pid.is_some()
                    && state.groups["hold"].services[0].pid.is_some()
            })
        );
        let base = group_status(&engine, "base");
        let started = service_is_running(&mut engine, "dependent");
        engine.shutdown().await.unwrap();

        assert!(matches!(result, ReloadResult::Success { .. }), "{result:?}");
        assert!(seen, "the dependent did not start during the wait");
        assert_eq!(base, GroupStatus::Ready);
        assert!(started);
    }

    /// A group whose readiness check times out during the stop wait reads `Failed`, and its
    /// waiting dependent is skipped, before the reload returns.
    #[tokio::test]
    async fn a_readiness_timeout_during_the_stop_wait_fails_the_group_and_skips_its_dependent() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let paths = poll_paths(temp_dir.path());
        let extra = format!(
            "{}{}",
            checked_service_group("base", &[], &paths.marker, "300ms"),
            plain_service_group("dependent", &["base"], "sleep 30"),
        );
        write_poll_config(&paths, "hold.never-matches", &extra);

        let mut engine = start_holding(&paths).await;
        write_poll_config(&paths, "hold.changed", &extra);

        let mut state = engine.busy_snapshot().state;
        let (result, seen) = tokio::join!(
            engine.reload_config(),
            watch_then_release(&mut state, &paths.release, |state| {
                state.groups["base"].status == GroupStatus::Failed
                    && state.groups["dependent"].status == GroupStatus::Skipped
                    && state.groups["hold"].services[0].pid.is_some()
            })
        );
        engine.shutdown().await.unwrap();

        assert!(matches!(result, ReloadResult::Success { .. }), "{result:?}");
        assert!(seen, "the timeout was not acted on during the wait");
    }

    /// A kept dependent of a group being stopped does not start during the wait, whether it was
    /// released just before the reload or is still waiting on another group that turns ready
    /// meanwhile. A sibling that depends only on a kept group does start, which shows the poll ran.
    /// After the commit, the rebuilt group's `Ready` starts both.
    #[tokio::test]
    async fn a_kept_dependent_of_a_stopping_group_waits_for_the_rebuilt_group() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let paths = poll_paths(temp_dir.path());
        let extra = format!(
            "{}{}{}{}{}",
            checked_service_group("base", &[], &paths.marker, "10s"),
            checked_service_group("late", &[], &paths.marker_late, "10s"),
            plain_service_group("sibling", &["base"], "sleep 30"),
            plain_service_group("released", &["base", "hold"], "sleep 30"),
            plain_service_group("waiting", &["late", "hold"], "sleep 30"),
        );
        write_poll_config(&paths, "hold.never-matches", &extra);

        let mut engine = start_holding(&paths).await;

        std::fs::write(&paths.marker, "").unwrap();
        let released = pump_until(&mut engine, |e| {
            group_status(e, "base") == GroupStatus::Ready
        })
        .await;
        assert!(released);
        assert!(engine.groups["released"].queued_start.is_some());
        assert!(engine.groups["sibling"].queued_start.is_some());

        write_poll_config(&paths, "hold.changed", &extra);
        let mut state = engine.busy_snapshot().state;
        let marker_late = paths.marker_late.clone();

        let observer = async {
            let sibling_up = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if state.borrow_and_update().groups["sibling"].services[0]
                        .pid
                        .is_some()
                    {
                        return;
                    }

                    state.changed().await.unwrap();
                }
            })
            .await
            .is_ok();
            let early = state.borrow().clone();

            std::fs::write(&marker_late, "").unwrap();
            let late_ready = watch_then_release(&mut state, &paths.release, |state| {
                state.groups["late"].status == GroupStatus::Ready
            })
            .await;
            let after = state.borrow().clone();

            (sibling_up, early, late_ready, after)
        };

        let (result, (sibling_up, early, late_ready, after)) =
            tokio::join!(engine.reload_config(), observer);

        assert!(matches!(result, ReloadResult::Success { .. }), "{result:?}");
        assert!(sibling_up, "the poll never started the sibling");
        assert!(late_ready, "the poll never settled the late group");
        assert!(early.groups["released"].services[0].pid.is_none());
        assert_eq!(early.groups["released"].status, GroupStatus::Waiting);
        assert!(after.groups["waiting"].services[0].pid.is_none());
        assert_eq!(after.groups["waiting"].status, GroupStatus::Waiting);

        let started = pump_until(&mut engine, |e| {
            service_is_running(e, "released") && service_is_running(e, "waiting")
        })
        .await;
        engine.shutdown().await.unwrap();

        assert!(started, "the rebuilt group's Ready starts both dependents");
    }

    /// The poll also runs while the reload waits for a force-killed service to die. Catches a
    /// reap loop that sleeps through the wait, leaving an exit in another group unrecorded.
    #[tokio::test]
    async fn the_poll_runs_while_the_reload_waits_for_a_killed_service_to_die() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let paths = poll_paths(temp_dir.path());
        let crasher = plain_service_group("kept", &[], "sleep 0.3; exit 3");
        write_poll_config(&paths, "hold.never-matches", &crasher);

        let mut engine = start_holding(&paths).await;
        let mut state = engine.busy_snapshot().state;
        let stopping = names_of(&["hold"]);

        let (_, seen) = tokio::join!(
            engine.reap_stopped(&stopping),
            watch_then_release(&mut state, &paths.release, |state| {
                let kept = &state.groups["kept"].services[0];

                kept.status == ProcessStatus::Backoff && kept.exit_code == Some(3)
            })
        );
        engine.shutdown().await.unwrap();

        assert!(seen, "the exit was not recorded while the reap waited");
    }

    /// A cleanup hook a poll begins in the wait does not hold the stopping services' deadlines.
    /// The service ignores SIGTERM with a short stop timeout, and the hook sleeps far longer than
    /// the apply may take. Catches a poll that runs the hook inline.
    #[tokio::test]
    async fn a_cleanup_hook_begun_during_the_stop_wait_does_not_hold_the_stop_deadline() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let paths = poll_paths(temp_dir.path());
        let first = temp_dir.path().join("first");
        let hooked = format!(
            r#"
[[group]]
name = "kept"
patterns = ["kept.never-matches"]

[[group.service]]
name = "kept"
command = "echo run >> '{trace}'; exit 1"
cleanup_command = "if [ -f '{first}' ]; then echo cleanup >> '{trace}'; sleep 30; else : > '{first}'; fi"
no_pty = true
"#,
            trace = paths.trace.display(),
            first = first.display(),
        );
        write_poll_config(&paths, "hold.never-matches", &hooked);
        let config = std::fs::read_to_string(&paths.config)
            .unwrap()
            .replace("stop_timeout = \"20s\"", "stop_timeout = \"2s\"");
        std::fs::write(&paths.config, config).unwrap();

        let mut engine = start_holding(&paths).await;
        let ran = pump_until_trace(&mut engine, &paths.trace, 1).await;
        assert_eq!(ran, ["run"]);

        let reloaded = std::fs::read_to_string(&paths.config)
            .unwrap()
            .replace("hold.never-matches", "hold.changed");
        std::fs::write(&paths.config, reloaded).unwrap();

        let began = Instant::now();
        let result = engine.reload_config().await;
        let elapsed = began.elapsed();
        let trace = read_trace(&paths.trace);
        engine.shutdown().await.unwrap();

        assert!(matches!(result, ReloadResult::Success { .. }), "{result:?}");
        assert!(
            elapsed < Duration::from_secs(10),
            "the reload took {elapsed:?}"
        );
        assert_eq!(trace, ["run", "cleanup"], "the hook began during the wait");
    }
}
