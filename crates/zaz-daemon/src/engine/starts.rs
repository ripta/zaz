//! Scheduled service starts.
//!
//! A service start is engine state, not a wait. A trigger plans a pending start for each service
//! it starts, and the ordinary tick spawns the service once its turn comes. Nothing here awaits a
//! delay or a cleanup hook, so a request that cuts a tick short cannot lose a start.
//!
//! A service has at most one pending start. It holds the service's crash restart too, so a start
//! that takes the restart's place leaves nothing behind. Starts planned together are chained in
//! the order they were planned. A start waits only while the one it follows is still pending, so
//! every way a start can end releases the ones behind it.

use super::lifetimes::{self, Recording};
use super::*;
use crate::error::NotStarted;

/// Why a service has a pending start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StartCause {
    /// A trigger asked for the start: a first start, a file change, a restart, or a cascade.
    Planned,

    /// The service exited by itself and is waiting out its restart backoff.
    Crash,
}

/// How far a pending start has got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StartPhase {
    /// The old process was signalled and owes its exit. The start follows the exit.
    Exiting,

    /// Chained behind another start, which has not spawned or ended yet.
    Queued { after: u64 },

    /// Waiting for its due time. A cleanup hook, when the service has one, runs once it falls
    /// due.
    Delayed { due: Instant },

    /// The cleanup hook is running. The spawn follows it.
    Cleaning,
}

/// What planning a group's services left for the caller to do.
#[derive(Debug, Default)]
pub(super) struct PlannedStarts {
    /// The id the planned starts share.
    pub(super) plan: u64,

    /// The running services to signal for a restart, each with what its restart is for.
    pub(super) signals: Vec<(usize, TriggerKind)>,

    /// A hold kept back every restart, so the group restarts nothing yet.
    pub(super) all_held: bool,
}

/// A service start that is planned and has not spawned yet.
#[derive(Debug, Clone)]
pub(super) struct PendingStart {
    /// Never reused within an engine, so a chain that crosses a commit still resolves.
    pub(super) id: u64,

    /// Shared by the starts one group action planned together. A start error cancels the rest of
    /// its plan.
    pub(super) plan: u64,

    /// The group build that planned the start. A start of another build is dropped.
    pub(super) generation: u64,

    pub(super) cause: StartCause,

    /// What the spawned process records as its start.
    pub(super) trigger: TriggerKind,

    /// The service's own start delay. A crash restart has none.
    pub(super) delay: Duration,

    pub(super) phase: StartPhase,

    /// What the start last said it was waiting on, so the log repeats nothing.
    pub(super) told: Option<String>,
}

/// The starts one trigger plans in a row, in the order they spawn.
#[derive(Debug, Default)]
pub(super) struct StartChain {
    /// The last start planned. The next one waits for it.
    tail: Option<u64>,
}

/// Why a start could not spawn.
enum StartFailure {
    Expansion(String),
    Spawn(String),
}

/// A service that a start just spawned, as a group run lists it.
struct StartedService {
    name: String,
    /// The command as the config has it.
    command: String,
    crashed: bool,
}

/// What advancing starts leaves for the engine to do once its borrow of the groups ends.
#[derive(Default)]
struct StartEffects {
    logs: Vec<LogLine>,
    outputs: Vec<ServiceOutput>,
    drivers: Vec<CleanupDriver>,
    started: Vec<StartedService>,
}

impl StartEffects {
    fn is_empty(&self) -> bool {
        self.logs.is_empty() && self.outputs.is_empty() && self.drivers.is_empty()
    }
}

/// A cleanup hook waiting for a task to drive it.
struct CleanupDriver {
    run: zaz_process::CleanupRun,
    name: String,
    group: String,
    silence: LiveSilence,
}

/// What a pass over a group's starts reads and writes.
struct AdvanceContext<'a> {
    now: Instant,
    expander: &'a zaz_vars::Expander<'a>,
    to: Recording<'a>,

    /// The ids of the starts that are still pending, across every group.
    live: &'a mut HashSet<u64>,
}

/// Whether a group still owes its `Ready` to something that has yet to happen.
///
/// A readiness check in flight holds it. So does a planned start, which includes the respawn a
/// signal asked for. A crash restart holds only a group's first `Ready` and the `Ready` of a
/// restart still in progress, and only for a service with a `ready_check`, since one without it
/// counts as ready the instant it spawns. It holds only while no service has failed, so a crash
/// loop beside a failed sibling cannot hide the failure.
pub(super) fn group_holds(group: &ManagedGroup) -> bool {
    if group.services.iter().any(|s| s.awaiting_readiness()) {
        return true;
    }

    let starts = || group.pending_starts.iter().flatten();

    if starts().any(|start| start.cause == StartCause::Planned) {
        return true;
    }

    let settling = !group.reached_ready || group.pending_ready.is_some();

    settling && checked_crash_pending(group)
}

/// Whether a service with a `ready_check` waits out a crash restart, with no service failed.
pub(super) fn checked_crash_pending(group: &ManagedGroup) -> bool {
    let failed = group
        .state
        .services
        .iter()
        .any(|s| s.status == ProcessStatus::Failed);

    let checked_crash = group.pending_starts.iter().enumerate().any(|(idx, start)| {
        start
            .as_ref()
            .is_some_and(|start| start.cause == StartCause::Crash)
            && group.services[idx].ready_check_template().is_some()
    });

    checked_crash && !failed
}

/// Whether a group was released to start and has begun nothing.
///
/// It holds a queued start and no pending start. No task of it has run, none runs now, and no
/// service of it ever spawned. Such a group can go back to waiting and lose no work.
pub(super) fn released_but_unbegun(group: &ManagedGroup) -> bool {
    let nothing_ran = group
        .state
        .services
        .iter()
        .chain(group.state.tasks.iter())
        .all(|process| process.last_started_at.is_none());

    !group.reached_ready
        && group.queued_start.is_some()
        && group.pending_starts.iter().all(Option::is_none)
        && nothing_ran
}

/// The state change an exit makes, and the log line that reports it.
///
/// The exit becomes a pending start in the same step that sees it, so nothing that follows can
/// lose it. A start waiting on the old process keeps its identity. Any other service gets a crash
/// restart after its backoff.
pub(super) fn record_exit(
    group: &mut ManagedGroup,
    idx: usize,
    exit: &zaz_process::ServiceExitInfo,
    now: Instant,
    to: Recording<'_>,
    next_id: &mut u64,
) -> String {
    let finished = to.clock.now();
    lifetimes::record_end(group, idx, exit, finished, to);

    let process = &mut group.state.services[idx];
    process.status = ProcessStatus::Backoff;
    process.pid = None;
    process.last_finished_at = Some(finished);
    process.exit_code = exit.exit_code;
    process.duration_ms = Some(exit.duration.as_millis() as u64);
    process.last_finish_carried = false;

    group.failed_boot[idx] = false;

    // A service that exits while a save's restart is held is respawned on the new code, so the
    // respawn is that restart. One owed only for a dependency keeps its backoff.
    let mut held_restart = false;

    let (id, plan, cause, trigger) = match group.pending_starts[idx].take() {
        Some(old) => (old.id, old.plan, old.cause, old.trigger),
        None => {
            held_restart = group.holds[idx].save;

            let (cause, trigger) = if held_restart {
                let held_for = group.holds[idx].trigger;
                (
                    StartCause::Planned,
                    held_for.unwrap_or(TriggerKind::FileChange),
                )
            } else {
                (StartCause::Crash, TriggerKind::CrashRestart)
            };

            *next_id += 1;
            (*next_id, *next_id, cause, trigger)
        }
    };

    // The backoff throttles a service that keeps dying by itself. A start a trigger asked for
    // follows the exit it signalled for at once, however often triggers arrive.
    let delay = match cause {
        StartCause::Planned => Duration::ZERO,
        StartCause::Crash => group.services[idx].restart_delay(),
    };
    tracing::info!(
        service = %group.services[idx].name(),
        delay_ms = delay.as_millis(),
        "service exited, scheduling restart"
    );

    group.pending_starts[idx] = Some(PendingStart {
        id,
        plan,
        generation: group.generation,
        cause,
        trigger,
        delay: Duration::ZERO,
        phase: StartPhase::Delayed { due: now + delay },
        told: None,
    });

    let exit_code = exit
        .exit_code
        .map(|c| c.to_string())
        .unwrap_or_else(|| "?".to_string());

    let mut message = format!(
        "exited after {:.2}s (exit code: {})",
        exit.duration.as_secs_f64(),
        exit_code
    );

    if held_restart {
        message.push_str("; the respawn is the held restart");
    }

    message
}

/// Drop a service's pending start, and kill its cleanup hook if one is running.
fn cancel_slot(
    group: &mut ManagedGroup,
    group_name: &str,
    idx: usize,
    live: &mut HashSet<u64>,
    fx: &mut StartEffects,
) {
    if let Some(start) = group.pending_starts[idx].take() {
        live.remove(&start.id);
    }

    let service = &group.services[idx];

    if service.cleanup_running() && service.kill_cleanup() {
        fx.logs.push(
            LogLine::daemon(
                service.name(),
                "start cancelled; killed the cleanup command still running",
            )
            .with_group(group_name.to_string()),
        );
    }
}

/// Take a pending start one step further, and say whether it moved.
fn advance_service(
    group: &mut ManagedGroup,
    group_name: &str,
    idx: usize,
    cx: &mut AdvanceContext<'_>,
    fx: &mut StartEffects,
) -> bool {
    let Some(start) = group.pending_starts[idx].as_ref() else {
        return false;
    };
    let (generation, delay) = (start.generation, start.delay);
    let mut phase = start.phase;

    // A rebuild builds a new group with no pending starts, and every writer stamps the group's own
    // generation, so no reachable path leaves a start of another build here. The check guards a
    // future writer that carries a start across a commit.
    if generation != group.generation {
        cancel_slot(group, group_name, idx, cx.live, fx);
        return true;
    }

    let mut moved = false;

    if let StartPhase::Queued { after } = phase {
        if cx.live.contains(&after) {
            return false;
        }

        phase = StartPhase::Delayed {
            due: cx.now + delay,
        };
        set_phase(group, idx, phase);
        moved = true;
    }

    match phase {
        StartPhase::Exiting | StartPhase::Queued { .. } => moved,

        StartPhase::Cleaning => {
            if group.services[idx].cleanup_running() {
                return moved;
            }

            spawn_start(group, group_name, idx, cx, fx);
            true
        }

        StartPhase::Delayed { due } => {
            if cx.now < due || group.services[idx].cleanup_running() {
                return moved;
            }

            begin_or_spawn(group, group_name, idx, cx, fx);
            true
        }
    }
}

fn set_phase(group: &mut ManagedGroup, idx: usize, phase: StartPhase) {
    if let Some(start) = group.pending_starts[idx].as_mut() {
        start.phase = phase;
    }
}

/// Start the cleanup hook of a start that fell due, or spawn the service when it has none.
///
/// The command is expanded first, so a service whose command cannot expand never runs its hook.
/// A hook that cannot expand or spawn is logged, and the service spawns anyway.
fn begin_or_spawn(
    group: &mut ManagedGroup,
    group_name: &str,
    idx: usize,
    cx: &mut AdvanceContext<'_>,
    fx: &mut StartEffects,
) {
    let service = &mut group.services[idx];
    let name = service.name().to_string();

    if let Err(e) = cx.expander.expand(service.command_template()) {
        fail_start(
            group,
            group_name,
            idx,
            StartFailure::Expansion(e.to_string()),
            cx,
            fx,
        );
        return;
    }

    let Some(template) = service.cleanup_command_template().map(str::to_string) else {
        spawn_start(group, group_name, idx, cx, fx);
        return;
    };

    let command = match cx.expander.expand(&template) {
        Ok(command) => command,
        Err(e) => {
            tracing::error!(
                service = %name,
                error = %e,
                "cleanup_command expansion failed; starting service anyway"
            );
            fx.logs.push(
                LogLine::daemon(&name, format!("cleanup skipped: {e}"))
                    .with_group(group_name.to_string()),
            );
            spawn_start(group, group_name, idx, cx, fx);
            return;
        }
    };

    tracing::info!(service = %name, command = %command, "running service cleanup hook");

    fx.logs.push(
        LogLine::daemon(&name, format!("cleanup: {command}")).with_group(group_name.to_string()),
    );

    match service.begin_cleanup(&command) {
        Ok(run) => {
            fx.drivers.push(CleanupDriver {
                run,
                name,
                group: group_name.to_string(),
                silence: service.live_silence(),
            });
            set_phase(group, idx, StartPhase::Cleaning);
        }
        Err(e) => {
            tracing::error!(
                service = %name,
                error = %e,
                "cleanup_command could not spawn; starting service anyway"
            );
            fx.logs.push(
                LogLine::daemon(&name, format!("cleanup failed: {e}"))
                    .with_group(group_name.to_string()),
            );
            spawn_start(group, group_name, idx, cx, fx);
        }
    }
}

/// Spawn the service of a start whose turn has come, and drop the start.
fn spawn_start(
    group: &mut ManagedGroup,
    group_name: &str,
    idx: usize,
    cx: &mut AdvanceContext<'_>,
    fx: &mut StartEffects,
) {
    // An exit nobody has recorded would lose its record to the spawn.
    lifetimes::reap_service(group, idx, cx.to);

    let Some(trigger) = group.pending_starts[idx]
        .as_ref()
        .map(|start| start.trigger)
    else {
        return;
    };
    let service = &mut group.services[idx];

    let command = match cx.expander.expand(service.command_template()) {
        Ok(command) => command,
        Err(e) => {
            fail_start(
                group,
                group_name,
                idx,
                StartFailure::Expansion(e.to_string()),
                cx,
                fx,
            );
            return;
        }
    };

    tracing::info!(service = %service.name(), "starting service");

    match service.start(&command) {
        Ok(true) => {
            service.arm_readiness();
            fx.outputs.extend(ServiceOutput::claim(service, group_name));

            let awaiting = service.awaiting_readiness();
            let pid = service.pid();
            let crashed = group.pending_starts[idx]
                .as_ref()
                .is_some_and(|start| start.cause == StartCause::Crash);
            let started = cx.to.clock.now();
            lifetimes::begin_lifetime(group, idx, trigger, started, cx.to);

            if let Some(start) = group.pending_starts[idx].take() {
                cx.live.remove(&start.id);
            }

            let service = &group.services[idx];
            fx.started.push(StartedService {
                name: service.name().to_string(),
                command: service.command_template().to_string(),
                crashed,
            });

            // The new process runs the code on disk. A dependency's restart is settled apart,
            // once every dependency is ready.
            //
            // A task run that took a held restart's place keeps it through this spawn. Its pass
            // restarts the service again, so this boot is about to be replaced too.
            let hold = &mut group.holds[idx];
            hold.save = false;
            hold.since = None;
            hold.restored = false;
            hold.on_its_way = false;

            let process = &mut group.state.services[idx];
            process.last_started_at = Some(started);
            process.pid = pid;
            process.status = if awaiting {
                ProcessStatus::Starting
            } else {
                ProcessStatus::Running
            };

            // A group whose services are still proving themselves has not finished starting. One
            // that already reached `Ready` keeps it, as it does through a backoff.
            //
            // A crash leaves a waiting group waiting, since its own start is still to come.
            let waits = crashed && group.standing() == Standing::Waiting;

            if awaiting && !group.reached_ready && !waits && !restarts::keeps_failed(group) {
                if !restarts::keeps_blocked_for_rerun(group) {
                    group.state.status = GroupStatus::Running;
                }

                // A group that failed or was skipped owes no `Ready` any more, so the respawn of
                // a crashed service has to owe one again for its check to settle the group.
                if crashed {
                    group
                        .pending_ready
                        .get_or_insert(PendingReady { cascade: false });
                }
            }
        }
        Ok(false) => {
            if let Some(start) = group.pending_starts[idx].take() {
                cx.live.remove(&start.id);
            }
        }
        Err(e) => fail_start(
            group,
            group_name,
            idx,
            StartFailure::Spawn(e.to_string()),
            cx,
            fx,
        ),
    }
}

/// Settle a start that could not spawn.
///
/// A crash restart that fails to spawn tries again after the service's backoff, since a passing
/// shortage may clear. Any other failure reads `Failed` in the service's own log, and the group
/// settles as failed. A planned start that cannot spawn also cancels the rest of its plan.
fn fail_start(
    group: &mut ManagedGroup,
    group_name: &str,
    idx: usize,
    failure: StartFailure,
    cx: &mut AdvanceContext<'_>,
    fx: &mut StartEffects,
) {
    let Some(mut start) = group.pending_starts[idx].take() else {
        return;
    };
    cx.live.remove(&start.id);

    let why = match &failure {
        StartFailure::Expansion(error) => format!("variable expansion failed: {error}"),
        StartFailure::Spawn(error) => error.clone(),
    };
    lifetimes::never_spawned(group, idx, start.trigger, &why, cx.to);

    let service = &mut group.services[idx];
    let name = service.name().to_string();

    match failure {
        StartFailure::Spawn(error) if start.cause == StartCause::Crash => {
            let delay = service.back_off();

            tracing::error!(service = %name, error = %error, "service restart failed to spawn");
            fx.logs.push(
                LogLine::daemon(
                    &name,
                    format!(
                        "restart failed: {error}; trying again in {:.1}s",
                        delay.as_secs_f64()
                    ),
                )
                .with_group(group_name.to_string()),
            );

            start.phase = StartPhase::Delayed {
                due: cx.now + delay,
            };
            cx.live.insert(start.id);
            group.pending_starts[idx] = Some(start);
        }
        failure => {
            let (message, spawn_error) = match failure {
                StartFailure::Expansion(error) => (
                    format!("failed to start: variable expansion failed: {error}"),
                    false,
                ),
                StartFailure::Spawn(error) => (format!("failed to start: {error}"), true),
            };

            tracing::error!(service = %name, "{message}");
            fx.logs
                .push(LogLine::daemon(&name, message).with_group(group_name.to_string()));

            group.holds[idx] = Hold::default();

            let process = &mut group.state.services[idx];
            process.status = ProcessStatus::Failed;
            process.pid = None;

            if spawn_error && start.cause == StartCause::Planned {
                for other in 0..group.pending_starts.len() {
                    let same_plan = group.pending_starts[other]
                        .as_ref()
                        .is_some_and(|s| s.plan == start.plan);

                    if same_plan {
                        cancel_slot(group, group_name, other, cx.live, fx);
                        group.holds[other].on_its_way = false;
                    }
                }
            }
        }
    }
}

/// Drive a cleanup hook to its end in a detached task, then mark it done.
///
/// The hook is detached so a tick cut short cannot drop it. It is marked done after its footer
/// is logged, so the spawn that waits for it comes after the footer.
fn spawn_cleanup_driver(driver: CleanupDriver, log_tx: LogSender) {
    // Taken before the spawn, so a task dropped before it runs still marks the hook done.
    let done = driver.run.done_guard();

    tokio::spawn(async move {
        let _done = done;
        let CleanupDriver {
            run,
            name,
            group,
            silence,
        } = driver;

        let (output_tx, output_rx) = zaz_process::output_channel();
        let streamed = run.stream(output_tx);

        drive_hook(
            HookKind::Cleanup,
            streamed,
            output_rx,
            &name,
            &group,
            &silence,
            &log_tx,
            None,
        )
        .await;
    });
}

impl Engine {
    /// The id of a service's pending start, for a host test that must tell a replaced start from
    /// a kept one.
    #[cfg(test)]
    pub(crate) fn pending_start_id(&self, group_name: &str, idx: usize) -> Option<u64> {
        self.groups
            .get(group_name)
            .and_then(|group| group.pending_starts.get(idx))
            .and_then(|start| start.as_ref().map(|start| start.id))
    }

    /// A start id no other start has had.
    pub(super) fn fresh_start_id(&mut self) -> u64 {
        self.next_start_id += 1;

        self.next_start_id
    }

    /// Carry out what advancing starts left for the engine.
    ///
    /// The lines already in the log channel are drained first, so what the starts log keeps its
    /// place after them.
    fn apply_start_effects(&mut self, fx: StartEffects) {
        if fx.is_empty() {
            return;
        }

        let StartEffects {
            logs,
            outputs,
            drivers,
            // Listed by the caller ahead of this.
            started: _,
        } = fx;

        if let Err(e) = self.process_incoming_logs() {
            tracing::warn!(error = %e, "failed to drain logs ahead of a start");
        }

        for line in logs {
            if let Err(e) = self.push_log(line) {
                tracing::error!(error = %e, "failed to record a start's log line");
            }
        }

        for driver in drivers {
            spawn_cleanup_driver(driver, self.log_store.sender());
        }

        for output in outputs {
            self.spawn_output_readers(output);
        }
    }

    /// Take every pending start of one group as far as it goes, and say whether any moved.
    pub(super) fn advance_group(&mut self, group_name: &str, now: Instant) -> bool {
        let mut live: HashSet<u64> = self
            .groups
            .values()
            .flat_map(|group| group.pending_starts.iter().flatten().map(|start| start.id))
            .collect();

        let config_dir = self
            .config_path
            .parent()
            .unwrap_or(Path::new("."))
            .to_path_buf();
        let var_context = Context::new()
            .with_variables(self.config.variables.clone())
            .with_root(config_dir);
        let expander = zaz_vars::Expander::new(&var_context);
        let clock = self.clock.clone();
        let recorder = self.recorder.clone();

        let mut fx = StartEffects::default();
        let mut moved = false;

        if let Some(group) = self.groups.get_mut(group_name) {
            let mut cx = AdvanceContext {
                now,
                expander: &expander,
                to: Recording {
                    clock: &clock,
                    recorder: &recorder,
                },
                live: &mut live,
            };

            for idx in 0..group.services.len() {
                moved |= advance_service(group, group_name, idx, &mut cx, &mut fx);
            }
        }

        let spawned: Vec<String> = fx.outputs.iter().map(|out| out.process.clone()).collect();

        for service in std::mem::take(&mut fx.started) {
            self.note_service_in_run(group_name, &service.name, &service.command, service.crashed);
        }

        self.apply_start_effects(fx);
        self.settle_holds_on_spawn(group_name, &spawned);
        self.settle_owed_restart_on_spawn(group_name, &spawned);

        moved
    }

    /// Settle what the holds of the spawned services still record.
    ///
    /// The spawn is the restart that a record was for, so the groups behind it restart too. A
    /// dependency's restart stays recorded when the dependency is not ready.
    fn settle_holds_on_spawn(&mut self, group_name: &str, spawned: &[String]) {
        if spawned.is_empty() {
            return;
        }

        let dependencies_ready = self.dependencies_ready(group_name);
        let Some(group) = self.groups.get_mut(group_name) else {
            return;
        };

        let mut cascade = false;

        for (service, hold) in group.services.iter().zip(&mut group.holds) {
            if !spawned.iter().any(|name| name == service.name()) {
                continue;
            }

            if dependencies_ready {
                hold.dependency = None;
            }

            cascade |= hold.cascade;
            hold.cascade &= hold.is_owed();
        }

        if cascade {
            self.mark_dependents_owed(group_name, Stopping::NONE);
        }
    }

    /// Spawn every start that has fallen due, and move on the ones queued behind it.
    ///
    /// Groups go in execution order until nothing moves, so a start chained behind another group's
    /// spawns in the same call. It takes the time as an argument, so a test drives delays without
    /// sleeping.
    #[cfg(test)]
    pub(crate) fn advance_starts(&mut self, now: Instant) {
        self.advance_starts_outside(now, Stopping::NONE);
    }

    /// [`Engine::advance_starts`] for every group a poll may touch.
    ///
    /// A start of a group in `stopping` stays pending. The apply that is stopping the group
    /// cancels it, and a start spawned now would run beside the service being stopped. A start of
    /// a held group stays pending too, and neither begins its cleanup hook nor spawns. A hook
    /// already running is left to finish.
    pub(super) fn advance_starts_outside(&mut self, now: Instant, stopping: Stopping<'_>) {
        const MAX_PASSES: usize = 64;

        for _ in 0..MAX_PASSES {
            let mut moved = false;

            for group_name in self.execution_order.clone() {
                if self.held_by(&group_name, stopping) {
                    continue;
                }

                moved |= self.advance_group(&group_name, now);
            }

            if !moved {
                break;
            }
        }

        self.report_waits();
        self.update_state();
    }

    /// Say in a service's log what its chained start is waiting on, once per reason.
    fn report_waits(&mut self) {
        let mut live: HashMap<u64, (String, String, StartPhase)> = HashMap::new();

        for (group_name, group) in &self.groups {
            for (idx, start) in group.pending_starts.iter().enumerate() {
                if let Some(start) = start {
                    live.insert(
                        start.id,
                        (
                            group_name.clone(),
                            group.services[idx].name().to_string(),
                            start.phase,
                        ),
                    );
                }
            }
        }

        let mut lines = Vec::new();

        for (group_name, group) in self.groups.iter_mut() {
            for (idx, start) in group.pending_starts.iter_mut().enumerate() {
                let Some(start) = start else {
                    continue;
                };
                let StartPhase::Queued { mut after } = start.phase else {
                    continue;
                };

                let blocker = loop {
                    match live.get(&after) {
                        Some((_, _, StartPhase::Queued { after: next })) => after = *next,
                        other => break other,
                    }
                };

                let Some((blocker_group, blocker_name, phase)) = blocker else {
                    continue;
                };

                let what = match phase {
                    StartPhase::Cleaning => "running its cleanup command",
                    StartPhase::Delayed { .. } => "waiting out its start delay",
                    StartPhase::Exiting => "waiting for its old process to exit",
                    StartPhase::Queued { .. } => continue,
                };
                let reason = format!(
                    "waiting to start: '{blocker_name}' in group '{blocker_group}' is {what}"
                );

                if start.told.as_deref() != Some(reason.as_str()) {
                    lines.push(
                        LogLine::daemon(group.services[idx].name(), reason.clone())
                            .with_group(group_name.clone()),
                    );
                    start.told = Some(reason);
                }
            }
        }

        self.apply_start_effects(StartEffects {
            logs: lines,
            ..Default::default()
        });
    }

    /// Record the exit of a service whose process is gone and whose exit nobody has seen.
    ///
    /// A trigger that lands between a crash and the next poll would otherwise find the service
    /// still marked running, and its start would spawn nothing.
    fn observe_exit(&mut self, group_name: &str, idx: usize, now: Instant) {
        let clock = self.clock.clone();
        let Some(group) = self.groups.get_mut(group_name) else {
            return;
        };

        let Some(exit) = group.services[idx].check() else {
            return;
        };

        let to = Recording {
            clock: &clock,
            recorder: &self.recorder,
        };
        let message = record_exit(group, idx, &exit, now, to, &mut self.next_start_id);
        let name = group.services[idx].name().to_string();

        self.apply_start_effects(StartEffects {
            logs: vec![LogLine::daemon(&name, message).with_group(group_name.to_string())],
            ..Default::default()
        });
    }

    /// Write a planned start for a service that is not running, in place of whatever start it had.
    ///
    /// A service that has run in this instance reads `Backoff` while it waits, and any other reads
    /// `Pending`. Only a start that is chained waits behind another. The rest wait out their own
    /// delay.
    fn install_start(
        &mut self,
        group_name: &str,
        idx: usize,
        plan: u64,
        chain: Option<&mut StartChain>,
        trigger: TriggerKind,
        now: Instant,
    ) {
        // The process may have exited since the caller looked. A start planned over an exit nobody
        // has recorded would find the service still marked running, and spawn nothing.
        self.observe_exit(group_name, idx, now);

        let id = self.fresh_start_id();
        let mut fx = StartEffects::default();
        let mut live = HashSet::new();

        let Some(group) = self.groups.get_mut(group_name) else {
            return;
        };

        cancel_slot(group, group_name, idx, &mut live, &mut fx);

        let delay = group.services[idx]
            .startup_delay()
            .unwrap_or(Duration::ZERO);
        let tail = chain.as_ref().and_then(|chain| chain.tail);
        let phase = match tail {
            Some(after) => StartPhase::Queued { after },
            None => StartPhase::Delayed { due: now + delay },
        };

        if let Some(chain) = chain {
            chain.tail = Some(id);
        }

        group.pending_starts[idx] = Some(PendingStart {
            id,
            plan,
            generation: group.generation,
            cause: StartCause::Planned,
            trigger,
            delay,
            phase,
            told: None,
        });
        group.failed_boot[idx] = false;

        let process = &mut group.state.services[idx];
        process.pid = None;
        process.status = if process.last_started_at.is_some() {
            ProcessStatus::Backoff
        } else {
            ProcessStatus::Pending
        };

        self.apply_start_effects(fx);
    }

    /// [`Engine::restart_services`] without the cascade.
    #[cfg(test)]
    pub(super) fn plan_service_action(
        &mut self,
        group_name: &str,
        should_start: bool,
        chain: &mut StartChain,
    ) {
        self.restart_services(
            group_name,
            should_start,
            false,
            TriggerKind::ManualRestart,
            chain,
        );
    }

    /// Plan the start or restart of a group's services.
    ///
    /// A service that is not running gets a pending start, chained behind the ones before it. A
    /// running service is signalled when this is a restart and left alone when it is a start. The
    /// group then spawns what is due, which is every start with no delay, no hook, and nothing
    /// ahead of it.
    ///
    /// The groups behind this one restart too when `cascade` is set and the restart is not held.
    ///
    /// Nothing here waits. A dropped tick would otherwise lose the signals still to send.
    pub(super) fn restart_services(
        &mut self,
        group_name: &str,
        should_start: bool,
        cascade: bool,
        trigger: TriggerKind,
        chain: &mut StartChain,
    ) {
        self.drop_owed_actions(group_name);

        let planned =
            self.plan_service_starts(group_name, should_start, cascade, None, trigger, chain);

        if cascade && !planned.all_held {
            self.mark_dependents_owed(group_name, Stopping::NONE);
        }

        for (idx, trigger) in planned.signals {
            self.signal_if_unsignalled(group_name, idx, planned.plan, trigger);
        }

        self.update_state();
    }

    /// Plan the starts of a group's services, without awaiting, and say which running services a
    /// restart still has to signal.
    ///
    /// Splitting the signals off lets a caller that can be cut short record the plan as done
    /// before the first await.
    ///
    /// A service that holds is left out of the signals, and its restart is recorded as owed.
    /// `for_owed` names the dependency whose restart alone asked for this.
    pub(super) fn plan_service_starts(
        &mut self,
        group_name: &str,
        should_start: bool,
        cascade: bool,
        for_owed: Option<&str>,
        trigger: TriggerKind,
        chain: &mut StartChain,
    ) -> PlannedStarts {
        let now = Instant::now();
        let mut planned = PlannedStarts::default();

        let Some(group) = self.groups.get(group_name) else {
            return planned;
        };
        let names: Vec<String> = group
            .services
            .iter()
            .map(|service| service.name().to_string())
            .collect();

        if let Err(e) = self.process_incoming_logs() {
            tracing::warn!(error = %e, "failed to drain logs ahead of a start");
        }

        for idx in 0..names.len() {
            self.observe_exit(group_name, idx, now);
        }

        let held = if should_start {
            vec![false; names.len()]
        } else {
            self.withhold_signals(group_name, cascade, for_owed, trigger, now)
        };

        // A change that waited was taken without a line, since a hold may have kept its restart.
        let change_goes_out = self
            .groups
            .get_mut(group_name)
            .is_some_and(|group| std::mem::take(&mut group.restart.change_going_out));

        if change_goes_out {
            if held.contains(&false) {
                self.say_restart_goes_out(group_name);
            } else if let Some(group) = self.groups.get_mut(group_name) {
                if group.restart.owed.is_none() {
                    group.restart.told = None;
                }
            }
        }

        for (idx, name) in names.iter().enumerate() {
            if held[idx] {
                continue;
            }

            let what = if should_start {
                "starting"
            } else {
                "restarting"
            };

            if let Err(e) =
                self.push_log(LogLine::daemon(name, what).with_group(group_name.to_string()))
            {
                tracing::error!(error = %e, "failed to record a start's log line");
            }
        }

        planned.plan = self.fresh_start_id();
        let mut installed = false;

        // The tail below settles a dependency's restart before any signal is out, so each service
        // the plan reaches is marked for status until its spawn.
        let answers_dependency =
            self.groups
                .get(group_name)
                .is_some_and(|group| match group.restart.owed {
                    Some(_) => self.dependencies_ready(group_name),
                    None => for_owed.is_some(),
                });

        for (idx, name) in names.iter().enumerate() {
            let Some(group) = self.groups.get_mut(group_name) else {
                return planned;
            };

            if group.services[idx].is_running() {
                if !should_start && !held[idx] {
                    planned.signals.push((idx, trigger));
                    group.holds[idx].on_its_way |= answers_dependency;
                }

                continue;
            }

            if should_start {
                tracing::debug!(service = %name, "planning a start");
            } else {
                tracing::info!(service = %name, "service not running, starting instead of signaling");
            }

            if !held[idx] {
                group.holds[idx].on_its_way |= answers_dependency;
            }

            self.install_start(group_name, idx, planned.plan, Some(chain), trigger, now);
            installed = true;
        }

        planned.all_held = held.contains(&true) && planned.signals.is_empty() && !installed;

        if let Some(group) = self.groups.get_mut(group_name) {
            group.services_started = true;
            group.parked_by = None;
            group.queued_start = None;
            group.waiting_trigger = None;
            group.left_to_batch = false;
            group.restart.skips_hold = false;
        }

        // Every service of the group is now signalled, has a start planned, or is held. A held one
        // leaves a record in its hold, in the group's owed restart, or in a task run in progress.
        if self.dependencies_ready(group_name) {
            if planned.all_held {
                if let Some(group) = self.groups.get_mut(group_name) {
                    group.restart.owed = None;
                    group.restart.told = None;
                }
            } else {
                self.settle_owed_restart(group_name);
                self.say_restart_goes_out(group_name);
            }
        }

        self.advance_group(group_name, now);
        self.report_waits();
        self.update_state();

        planned
    }

    /// Record the restart of each service that holds its signal as of `now`, and say which did.
    ///
    /// A change of the group's own owes a restart unless a task run is in progress, which takes
    /// its place. A dependency's restart is owed once the dependencies are ready. Until then the
    /// group itself still owes it.
    ///
    /// A spawn may settle the group's owed restart while the run for it is still in progress. The
    /// plan of that run then names the dependency in `for_owed`, so the signal it withholds is
    /// recorded.
    fn withhold_signals(
        &mut self,
        group_name: &str,
        cascade: bool,
        for_owed: Option<&str>,
        trigger: TriggerKind,
        now: Instant,
    ) -> Vec<bool> {
        let dependencies_ready = self.dependencies_ready(group_name);
        let unfinished = self.has_unfinished_tasks(group_name);
        let mut lines = Vec::new();

        let Some(group) = self.groups.get_mut(group_name) else {
            return Vec::new();
        };

        let skips = group.restart.skips_hold;
        let dependency = match &group.restart.owed {
            Some(owed) => dependencies_ready.then(|| owed.clone()),
            None => for_owed.map(str::to_string),
        };
        let mut held = vec![false; group.services.len()];

        for (idx, withheld) in held.iter_mut().enumerate() {
            // A plan for a dependency alone leaves a task run in the place it took.
            if for_owed.is_none() {
                group.holds[idx].replaced = false;
            }

            // A save that a passing run gave back has no line yet, so the lines below leave it out.
            let restored = std::mem::take(&mut group.holds[idx].restored);
            let hold = &group.holds[idx];
            let was_owed = hold.dependency.is_some() || hold.save && !restored;

            if skips || !holds::holds_restart(group, idx, now) {
                // One signalled already has nothing left to send.
                let unsent = group.pending_starts[idx].is_none();

                if was_owed && unsent && group.services[idx].is_running() {
                    let why = if skips {
                        "the restart you asked for replaces it".to_string()
                    } else {
                        holds::why_hold_ended(group, idx)
                    };
                    lines.push((idx, format!("sending the held restart: {why}")));
                }

                continue;
            }

            *withheld = true;

            let line = holds::held_line(group.services[idx].restart_hold());
            let hold = &mut group.holds[idx];

            hold.since.get_or_insert(now);
            hold.cascade |= cascade;

            if dependency.is_some() {
                hold.dependency.clone_from(&dependency);
            }

            if for_owed.is_none() {
                hold.save = !unfinished;
                hold.replaced = unfinished;
                hold.trigger = Some(trigger);
            }

            if !was_owed && hold.is_owed() {
                lines.push((idx, line));
            }
        }

        for (idx, line) in lines {
            self.log_for_service(group_name, idx, line);
        }

        held
    }

    /// Record a restart of one service that its hold keeps back.
    fn hold_service_restart(&mut self, group_name: &str, idx: usize, cascade: bool, now: Instant) {
        let Some(group) = self.groups.get_mut(group_name) else {
            return;
        };

        let line = holds::held_line(group.services[idx].restart_hold());
        let hold = &mut group.holds[idx];
        let was_owed = hold.is_owed();

        hold.since.get_or_insert(now);
        hold.cascade |= cascade;
        hold.save = true;
        hold.trigger = Some(TriggerKind::ManualRestart);

        if !was_owed {
            self.log_for_service(group_name, idx, line);
        }
    }

    /// Signal a running service to restart, unless it was signalled already.
    ///
    /// A replay after a cut finds the service signalled, or already respawned and not running by
    /// the old process, and leaves it alone.
    pub(super) fn signal_if_unsignalled(
        &mut self,
        group_name: &str,
        idx: usize,
        plan: u64,
        trigger: TriggerKind,
    ) {
        let Some(group) = self.groups.get_mut(group_name) else {
            return;
        };

        let signalled = group.pending_starts[idx]
            .as_ref()
            .is_some_and(|start| start.phase == StartPhase::Exiting);

        if group.services[idx].is_running() && !signalled {
            self.signal_for_restart(group_name, idx, plan, trigger);
        }
    }

    /// Signal a running service to restart, and record that its exit owes a start.
    ///
    /// The signal and the record are one step with no wait between them, so neither is left without
    /// the other.
    pub(super) fn signal_for_restart(
        &mut self,
        group_name: &str,
        idx: usize,
        plan: u64,
        trigger: TriggerKind,
    ) {
        let config_dir = self
            .config_path
            .parent()
            .unwrap_or(Path::new("."))
            .to_path_buf();
        let var_context = Context::new()
            .with_variables(self.config.variables.clone())
            .with_root(config_dir);
        let expander = zaz_vars::Expander::new(&var_context);
        let log_tx = self.log_store.sender();
        let id = self.fresh_start_id();

        let Some(group) = self.groups.get_mut(group_name) else {
            return;
        };

        lifetimes::claim_stop(group, idx, lifetimes::restart_stopper(trigger));

        let service = &mut group.services[idx];
        tracing::info!(service = %service.name(), "signaling service restart");

        if let Err(e) = stop_service(
            service,
            group_name,
            StopFallback::Restart,
            &expander,
            &log_tx,
        ) {
            tracing::warn!(
                service = %service.name(),
                error = %e,
                "could not signal the service to restart; its stop timeout still applies"
            );
        }

        let Some(group) = self.groups.get_mut(group_name) else {
            return;
        };

        group.pending_starts[idx] = Some(PendingStart {
            id,
            plan,
            generation: group.generation,
            cause: StartCause::Planned,
            trigger,
            delay: Duration::ZERO,
            phase: StartPhase::Exiting,
            told: None,
        });
        group.failed_boot[idx] = false;
    }

    /// Why a restart by name cannot start the service, when its group has not started its services.
    /// `None` when the restart can go ahead.
    pub(super) fn services_not_started(
        &mut self,
        group_name: &str,
        idx: usize,
    ) -> Option<NotStarted> {
        self.observe_exit(group_name, idx, Instant::now());

        let group = self.groups.get(group_name)?;
        if group.services_started || group.services[idx].is_running() {
            return None;
        }

        let standing = self.standing_view();
        let behind = |blocks: fn(Standing) -> bool| -> Vec<String> {
            self.dependency_resolver
                .get_dependencies(group_name)
                .iter()
                .filter(|dep| blocks(standing(dep)))
                .map(|dep| dep.to_string())
                .collect()
        };
        let unready = behind(|standing| standing != Standing::Ready);

        Some(match group.state.status {
            GroupStatus::Skipped => {
                NotStarted::SkippedBehind(behind(|standing| standing == Standing::Blocked))
            }
            GroupStatus::Failed => NotStarted::TaskFailed,
            _ if !unready.is_empty() => NotStarted::WaitsFor(unready),
            _ => NotStarted::TasksUnfinished,
        })
    }

    /// Restart one service on request.
    ///
    /// A running service is signalled, and its exit owes a start. A service with a pending start
    /// or none at all gets a start in place of whatever it had, with no chain. That recovers a
    /// service that failed to start, and frees the starts chained behind one stuck on a hung
    /// cleanup hook. A group that has not started its services yet is left alone, so a group
    /// still waiting on its dependencies keeps its gate.
    pub(super) async fn restart_service(
        &mut self,
        group_name: &str,
        idx: usize,
        cascade: bool,
        skips_hold: bool,
    ) {
        let now = Instant::now();

        self.observe_exit(group_name, idx, now);

        let Some(group) = self.groups.get_mut(group_name) else {
            return;
        };

        if group.services[idx].is_running() {
            let signalled = group.pending_starts[idx]
                .as_ref()
                .is_some_and(|start| start.phase == StartPhase::Exiting);

            if !signalled {
                let group = self.groups.get_mut(group_name);
                let held =
                    group.is_some_and(|group| !skips_hold && holds::holds_restart(group, idx, now));

                if held {
                    self.hold_service_restart(group_name, idx, cascade, now);
                    return;
                }

                let plan = self.fresh_start_id();

                if self.groups[group_name].holds[idx].is_owed() {
                    self.log_for_service(
                        group_name,
                        idx,
                        "sending the held restart: the restart you asked for replaces it"
                            .to_string(),
                    );
                }

                self.follow_direct_restart(group_name, cascade);
                self.signal_for_restart(group_name, idx, plan, TriggerKind::ManualRestart);
            }

            return;
        }

        if !group.services_started {
            tracing::debug!(
                group = %group_name,
                "the group has not started its services, so there is nothing to restart"
            );
            return;
        }

        let plan = self.fresh_start_id();
        self.follow_direct_restart(group_name, cascade);
        self.install_start(group_name, idx, plan, None, TriggerKind::ManualRestart, now);
        self.advance_group(group_name, now);
        self.report_waits();
        self.update_state();
    }

    /// Drop the pending starts of a group, and kill the cleanup hooks they were running.
    ///
    /// `planned_only` leaves crash restarts and starts that wait on a signalled process, since
    /// those still owe the service its respawn.
    pub(super) fn cancel_starts(&mut self, group_name: &str, planned_only: bool) {
        let mut fx = StartEffects::default();
        let mut live = HashSet::new();

        let Some(group) = self.groups.get_mut(group_name) else {
            return;
        };

        for idx in 0..group.pending_starts.len() {
            let cancel = group.pending_starts[idx].as_ref().is_some_and(|start| {
                !planned_only
                    || (start.cause == StartCause::Planned && start.phase != StartPhase::Exiting)
            });

            if !cancel {
                continue;
            }

            cancel_slot(group, group_name, idx, &mut live, &mut fx);
            group.holds[idx].on_its_way = false;

            let process = &mut group.state.services[idx];
            if process.pid.is_none() {
                process.status = ProcessStatus::Pending;
            }
        }

        // A teardown leaves nothing to restart.
        if !planned_only {
            group.holds.fill(Hold::default());
        }

        self.apply_start_effects(fx);
    }

    /// Drop every pending start of every group, and kill their cleanup hooks.
    pub(super) fn cancel_all_starts(&mut self) {
        for group_name in self.groups.keys().cloned().collect::<Vec<_>>() {
            self.cancel_starts(&group_name, false);
        }
    }

    /// Whether any service of the groups is running a cleanup hook.
    pub(super) fn cleanups_running(&self, only: Option<&[String]>) -> bool {
        self.groups
            .iter()
            .filter(|(name, _)| only.is_none_or(|names| names.contains(name)))
            .any(|(_, group)| group.services.iter().any(Service::cleanup_running))
    }

    /// Wait until no cleanup hook of the groups is running, or `grace` has passed.
    ///
    /// A hook that outlives its kill is reported and left. Waiting longer would hold the caller
    /// for good.
    pub(super) async fn wait_for_cleanups(&mut self, only: Option<&[String]>, grace: Duration) {
        const POLL_INTERVAL: Duration = Duration::from_millis(20);

        let settle_by = Instant::now() + grace;

        while self.cleanups_running(only) {
            if Instant::now() >= settle_by {
                self.warn_cleanups_left(only);

                return;
            }

            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// Report each cleanup hook of the groups that is still running past its kill.
    pub(super) fn warn_cleanups_left(&self, only: Option<&[String]>) {
        for (group_name, group) in &self.groups {
            if only.is_some_and(|names| !names.contains(group_name)) {
                continue;
            }

            for service in group.services.iter().filter(|s| s.cleanup_running()) {
                tracing::warn!(
                    service = %service.name(),
                    group = %group_name,
                    "cleanup command outlived its kill and is left running"
                );
            }
        }
    }

    /// Finish a group's `Ready` transition, or hold it for what is still pending.
    ///
    /// A group that holds records the transition and reads `Running`. The tick that sees the hold
    /// end settles it, with the cascade recorded here. A group that does not hold fails when a
    /// service could not start, and reaches `Ready` otherwise. A restart the group still owes, or
    /// has queued, holds it too, since what has booted is about to be replaced. A task still
    /// running or queued holds only a group with no failed service, since the run has no result
    /// yet.
    pub(super) async fn settle_or_hold(
        &mut self,
        group_name: &str,
        cascade: bool,
        stopping: Stopping<'_>,
    ) {
        let failed = self.groups.get(group_name).is_some_and(|group| {
            group
                .state
                .services
                .iter()
                .any(|s| s.status == ProcessStatus::Failed)
        });
        let must_wait = self.settling_must_wait(group_name, failed);

        let Some(group) = self.groups.get_mut(group_name) else {
            return;
        };

        if must_wait || group_holds(group) {
            group.pending_ready = Some(PendingReady { cascade });

            if group.state.status != GroupStatus::Ready
                && !restarts::keeps_failed(group)
                && !restarts::keeps_blocked_for_rerun(group)
            {
                group.state.status = GroupStatus::Running;
            }

            return;
        }

        if failed {
            group.pending_ready = Some(PendingReady { cascade });
            self.settle_group_readiness(group_name, false, stopping)
                .await;

            return;
        }

        self.finish_ready(group_name, cascade, stopping).await;
    }
}
