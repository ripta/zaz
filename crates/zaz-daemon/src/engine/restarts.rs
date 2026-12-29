//! Restarts that wait for dependencies.
//!
//! A group restarts once, after every dependency that is restarting is ready again. Which groups
//! count as restarting is worked out from group state and the `depends_on` graph each time it is
//! asked. A group records the restart it owes and the file change that waits with it, in
//! [`RestartState`]. It records there too the task reruns that a manual restart owes it. The other
//! fields only say how those are carried out and reported.
//!
//! Three questions are asked of the walk, and they are not the same one. A change waits while a
//! direct dependency is restarting, or waits for its own. A group is owed a restart for what it
//! starts while a dependency restarts the groups behind it. An owed restart goes out, or is settled
//! by a spawn, only once every dependency is `Ready`.
//!
//! [`Engine::release_restarts`] does not await. It spawns tasks or queues a service action, so a
//! tick cut short by a request loses nothing.

use crate::records::Stopper;
use zaz_config::TaskCommand;

use super::starts::{checked_crash_pending, StartCause};
use super::*;
use crate::dependency::Activity;
use crate::records::TriggerKind;

/// What made a group fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Failure {
    /// Its services did not come up.
    Boot,

    /// A task run failed.
    TaskRun,
}

/// The restart a group owes and the change that waits with it.
#[derive(Debug, Default)]
pub(super) struct RestartState {
    /// Set while a dependency's restart is still to be followed. It names that dependency.
    pub(super) owed: Option<String>,

    /// The files of the saves that wait for the dependencies. It is set even when a save carried no
    /// file, so the run that follows counts as a change.
    pub(super) waiting_change: Option<RunFiles>,

    /// Copied from the trigger of the run in progress. Its service restart does not wait for a
    /// dependency.
    pub(super) at_once: bool,

    /// What the services' processes record as their start, for the run in progress.
    pub(super) run_trigger: Option<TriggerKind>,

    /// Set while the group's own tasks run for the restart it owes.
    pub(super) running_owed: Option<String>,

    /// Set when a queued rerun begins, since a change asked for it whatever the run before it was
    /// for.
    pub(super) change_joined: bool,

    /// A change that waited was handed to an owed service action without a line. The plan of that
    /// action says whether the restart goes out.
    pub(super) change_going_out: bool,

    /// The user asked for a restart of the group by name. It stays set until that restart has gone
    /// out or failed, across whatever runs come first.
    pub(super) skips_hold: bool,

    /// What the log last said the group waits for, so it repeats nothing.
    pub(super) told: Option<String>,

    /// The reruns that a manual restart owes the group's tasks, by task name. An entry lasts until
    /// its rerun starts.
    pub(super) reruns: IndexMap<String, OwedRerun>,
}

/// The rerun a restart owes one task.
#[derive(Debug, Clone, Default)]
pub(super) struct OwedRerun {
    /// The files the rerun covers: those of the run it stopped, then those queued behind that run.
    pub(super) files: RunFiles,

    /// A run of the group asked for the rerun while the old run was still in flight, so it starts
    /// when that run ends. Without it, the rerun waits for the next run of the group.
    pub(super) due: bool,
}

impl RestartState {
    /// Record how the run that begins now is carried out, in place of what an earlier run left.
    pub(super) fn begin_run(&mut self, trigger_ctx: &TriggerContext, trigger: TriggerKind) {
        self.at_once = trigger_ctx.acts_at_once;
        self.run_trigger = Some(trigger);
        self.running_owed = match &trigger_ctx.source {
            TriggerSource::ServiceRestart { group } if trigger_ctx.runs_owed_restart => {
                Some(group.clone())
            }
            _ => None,
        };
        self.change_joined = false;
    }

    /// Take over the change that waited with the build this one replaces. The owed restart is not
    /// taken over, since the old services were torn down. What was last said goes with the change
    /// only, so a new build that only owed a restart logs its own next wait.
    ///
    /// An owed rerun goes with its task, when the new build still has it.
    pub(super) fn carry_change(&mut self, replaced: &RestartState, tasks: &[TaskCommand]) {
        self.reruns = replaced.reruns.clone();
        self.reruns
            .retain(|name, _| tasks.iter().any(|task| task.name() == name));
        self.park_reruns();

        self.waiting_change = replaced.waiting_change.clone();
        self.told = replaced
            .waiting_change
            .as_ref()
            .and_then(|_| replaced.told.clone());
    }

    /// Hold every owed rerun until the next run of the group, since the run that asked for it is
    /// off.
    pub(super) fn park_reruns(&mut self) {
        for rerun in self.reruns.values_mut() {
            rerun.due = false;
        }
    }
}

/// A direct dependency that a restart waits for.
#[derive(Debug)]
struct Blocker {
    name: String,

    /// Why the dependency cannot become ready by itself, or `None` while it still may.
    dead_end: Option<DeadEnd>,
}

#[derive(Debug)]
enum DeadEnd {
    Failed,

    /// The groups that failed further up. It is empty once they have all recovered, since a group
    /// that was skipped at startup stays skipped.
    Skipped {
        behind: Vec<String>,
    },
}

/// The dependencies as the log and status name them.
///
/// The ones that may still become ready come first, so none of them reads as part of the clause
/// that says why another one cannot.
fn named<'a>(blockers: impl IntoIterator<Item = &'a Blocker>) -> String {
    let (dead, live): (Vec<_>, Vec<_>) = blockers.into_iter().partition(|b| b.dead_end.is_some());

    let names: Vec<String> = live
        .into_iter()
        .chain(dead)
        .map(|blocker| {
            let why = match &blocker.dead_end {
                None => String::new(),
                Some(DeadEnd::Failed) => ", which failed".to_string(),
                Some(DeadEnd::Skipped { behind }) if behind.is_empty() => {
                    ", which was skipped".to_string()
                }
                Some(DeadEnd::Skipped { behind }) => {
                    let failed: Vec<String> = behind.iter().map(|g| format!("'{g}'")).collect();
                    format!(
                        ", which was skipped because {} failed",
                        failed.join(" and ")
                    )
                }
            };
            format!("'{}'{why}", blocker.name)
        })
        .collect();

    names.join(" and ")
}

const WAITS_FOR_TASKS: &str = "waits for the group's task run";

/// Whether a group reads `Failed` for a task run, which a restart of its services does not clear.
pub(super) fn keeps_failed(group: &ManagedGroup) -> bool {
    group.state.status == GroupStatus::Failed && last_run_failed(group)
}

/// Whether a group reads `Skipped` or `Failed` while a restart still owes one of its tasks a rerun.
/// Its services can come back, but only the run that starts the rerun moves the group on.
pub(super) fn keeps_blocked_for_rerun(group: &ManagedGroup) -> bool {
    matches!(
        group.state.status,
        GroupStatus::Skipped | GroupStatus::Failed
    ) && !group.restart.reruns.is_empty()
}

pub(super) fn last_run_failed(group: &ManagedGroup) -> bool {
    group
        .state
        .tasks
        .iter()
        .any(|task| task.status == ProcessStatus::Failed)
}

/// Whether a group has anything a restart could reach: it has been `Ready`, one of its tasks
/// ran, or its services were started. A group an apply rebuilt has done none of these.
fn has_begun(group: &ManagedGroup) -> bool {
    let task_ran = group
        .state
        .tasks
        .iter()
        .any(|task| task.last_started_at.is_some());

    group.reached_ready || group.services_started || task_ran
}

fn has_startup_tasks(group: &ManagedGroup) -> bool {
    group.config.tasks.iter().any(|task| !task.on_change_only)
}

/// Whether every service of a group already has a start planned, so its spawn is on the way.
fn every_start_planned(group: &ManagedGroup) -> bool {
    !group.services.is_empty()
        && group.pending_starts.iter().all(|start| {
            start
                .as_ref()
                .is_some_and(|start| start.cause == StartCause::Planned)
        })
}

impl Engine {
    /// The groups that count as restarting right now.
    pub(super) fn restarting(&self) -> Restarting {
        let held = self.held_groups();

        self.dependency_resolver.restarting(
            self.groups.keys().map(String::as_str),
            &|name| self.standing_of(name),
            &|name| self.activity(name, &held),
        )
    }

    fn activity(&self, group_name: &str, held: &HashSet<String>) -> Activity {
        let Some(group) = self.groups.get(group_name) else {
            return Activity::default();
        };

        let window_open = group.pending_ready.is_some()
            && (group.services.iter().any(Service::awaiting_readiness)
                || checked_crash_pending(group));
        let planned = group
            .pending_starts
            .iter()
            .flatten()
            .any(|start| start.cause == StartCause::Planned);

        // Stopping alone does not count a group, since the run that follows the apply restarts
        // nothing behind it. The release of what waits behind it reads the stopping set itself.
        let running = held.contains(group_name)
            || self.has_running_tasks(group_name)
            || self.has_owed_action(group_name)
            || group.queued_start.is_some()
            || planned
            || window_open
            || holds::owes_save(group);

        // A planned start replaces the failure. A task or a queued action has not yet.
        let failed_boot = !planned && group.failed_boot.contains(&true);

        // A run a reload or a refresh asked for restarts nothing behind the group.
        let cascades = !self.suppress_task_completion_cascade.contains(group_name)
            && !group.pending_ready.is_some_and(|pending| !pending.cascade)
            && !group.queued_start.is_some_and(|queued| !queued.cascade)
            && !self
                .owed_service_actions
                .iter()
                .any(|owed| owed.group == group_name && !owed.cascade);

        Activity {
            running,
            cascades,
            owed: group.restart.owed.is_some() || holds::owes_dependency(group),
            failed_boot,
        }
    }

    fn has_running_tasks(&self, group_name: &str) -> bool {
        let prefix = format!("{group_name}:");

        self.running_tasks.iter().any(|id| id.starts_with(&prefix))
    }

    /// Whether a task of the group is running, or a rerun is queued behind one.
    pub(super) fn has_unfinished_tasks(&self, group_name: &str) -> bool {
        let prefix = format!("{group_name}:");

        self.has_running_tasks(group_name)
            || self.pending_tasks.keys().any(|id| id.starts_with(&prefix))
    }

    pub(super) fn has_owed_action(&self, group_name: &str) -> bool {
        self.owed_service_actions
            .iter()
            .any(|owed| owed.group == group_name)
    }

    /// Whether a change or a finished run of the group waits for a direct dependency.
    ///
    /// A dependency that is restarting reads as neither `Ready` nor failed, whether or not its run
    /// cascades. So does one that waits for its own dependencies.
    pub(super) fn waits_for_dependency(&self, group_name: &str) -> bool {
        let restarting = self.restarting();

        self.dependency_resolver
            .get_dependencies(group_name)
            .iter()
            .any(|dep| {
                let standing = restarting.standing(dep, self.standing_of(dep));

                standing == Standing::Waiting
                    || restarting.counts(dep) && standing != Standing::Blocked
            })
    }

    fn has_failed_dependency(&self, group_name: &str) -> bool {
        let standing = self.standing_view();

        self.dependency_resolver
            .get_dependencies(group_name)
            .iter()
            .any(|dep| standing(dep) == Standing::Blocked)
    }

    /// Whether a dependency of the group restarts the groups behind it.
    fn dependency_restarting(&self, group_name: &str) -> bool {
        let restarting = self.restarting();

        self.dependency_resolver
            .get_dependencies(group_name)
            .iter()
            .any(|dep| restarting.holds(dep))
    }

    /// Whether every dependency of the group is `Ready` and none is restarting.
    pub(super) fn dependencies_ready(&self, group_name: &str) -> bool {
        let standing = self.standing_view();

        self.dependency_resolver
            .get_dependencies(group_name)
            .iter()
            .all(|dep| standing(dep) == Standing::Ready)
    }

    /// Whether the group owes a restart that will still go out, so no result settles it yet.
    ///
    /// Behind a failed dependency the restart has no end in sight, and the result stands.
    pub(super) fn restart_on_its_way(&self, group_name: &str) -> bool {
        let owed = self
            .groups
            .get(group_name)
            .is_some_and(|group| group.restart.owed.is_some() || holds::owes_dependency(group));

        if !owed {
            return false;
        }

        self.dependency_restarting(group_name) || !self.has_failed_dependency(group_name)
    }

    /// Whether a readiness result of the group has to wait before it settles.
    ///
    /// A restart a dependency caused and a queued service action of the group's own hold a pass
    /// and a failure alike, since either one replaces the boot. A task of the group's own holds
    /// only a pass. It has no result yet, and a failed boot is a failure already.
    ///
    /// A held restart holds both too. So does the run that took its place, since the boot it was
    /// to replace is still about to be replaced.
    pub(super) fn settling_must_wait(&self, group_name: &str, failed: bool) -> bool {
        let group = self.groups.get(group_name);
        let owes_save = group.is_some_and(holds::owes_save);
        let replaced = group.is_some_and(holds::took_held_place);

        self.restart_on_its_way(group_name)
            || self.has_owed_action(group_name)
            || owes_save
            || (!failed || replaced) && self.has_unfinished_tasks(group_name)
    }

    /// Whether a failure of the group is its own result, so the groups behind it are skipped now.
    ///
    /// The group may still count as restarting because a dependency does, or because a task of it
    /// runs. With no restart owed to it and nothing of its own that would replace the failure, the
    /// failure stands. A task run replaces the result of an earlier run, and never a failed boot.
    pub(super) fn failure_stands(&self, group_name: &str, failure: Failure) -> bool {
        let starting = self.groups.get(group_name).is_some_and(|group| {
            group
                .pending_starts
                .iter()
                .flatten()
                .any(|start| start.cause == StartCause::Planned)
        });

        let rerun = failure == Failure::TaskRun && self.has_unfinished_tasks(group_name);

        let held = failure == Failure::Boot
            && self.groups.get(group_name).is_some_and(|group| {
                holds::owes_save(group)
                    || holds::took_held_place(group) && self.has_unfinished_tasks(group_name)
            });

        !starting && !rerun && !held && !self.restart_on_its_way(group_name)
    }

    /// Whether the group has a readiness result still unsettled as a delayed restart of its own
    /// comes free, and the wait has ended in a failed dependency. Usually that is a result the
    /// restart was holding.
    ///
    /// That result stands, so it settles before the restart goes out and replaces it.
    pub(super) fn held_result_stands(&self, group_name: &str) -> bool {
        // A service that sets a hold and failed its boot is about to be replaced by the restart.
        let answered = self.groups.get(group_name).is_some_and(|group| {
            group.pending_ready.is_some()
                && !group_holds(group)
                && !holds::holding_service_failed(group)
        });

        answered && !self.has_unfinished_tasks(group_name) && self.has_failed_dependency(group_name)
    }

    /// Whether a queued service action of the group stays queued for now.
    ///
    /// A run that passed while a dependency restarts signals nothing until the wait ends. A change
    /// that waits supersedes the action with a run of its own. A run the user asked for acts at
    /// once, and leaves what waits in place.
    pub(super) fn action_must_wait(&self, group_name: &str) -> bool {
        let Some(group) = self.groups.get(group_name) else {
            return false;
        };

        if group.restart.at_once {
            return false;
        }

        group.restart.waiting_change.is_some() || self.waits_for_dependency(group_name)
    }

    /// Record that the groups behind `source` restart after it, since it is restarting now.
    ///
    /// A group that never began is not reached, and a waiting one starts through its own gate.
    pub(super) fn mark_dependents_owed(&mut self, source: &str, stopping: Stopping<'_>) {
        for dependent in self.dependency_resolver.get_dependents(source) {
            if stopping.contains(&dependent) {
                continue;
            }

            let Some(group) = self.groups.get_mut(&dependent) else {
                continue;
            };

            if has_begun(group) && group.standing() != Standing::Waiting {
                group.restart.owed = Some(source.to_string());
            }
        }
    }

    /// Owe a restart to a group that is about to be skipped after it had begun, since it may hold
    /// a connection to an instance that is gone.
    pub(super) fn owe_skipped_group(&mut self, group_name: &str) {
        let standing = self.standing_view();
        let Some(source) = self
            .dependency_resolver
            .get_dependencies(group_name)
            .into_iter()
            .find(|dep| standing(dep) != Standing::Ready)
        else {
            return;
        };

        if let Some(group) = self.groups.get_mut(group_name) {
            if has_begun(group) {
                group.restart.owed = Some(source);
            }
        }
    }

    /// Owe the group a restart when it starts something while a dependency is restarting, since
    /// what it starts now connects to an instance that is about to go.
    fn owe_if_dependency_restarting(&mut self, group_name: &str) {
        let restarting = self.restarting();
        let Some(source) = self
            .dependency_resolver
            .get_dependencies(group_name)
            .into_iter()
            .find(|dep| restarting.holds(dep))
        else {
            return;
        };

        if let Some(group) = self.groups.get_mut(group_name) {
            group.restart.owed = Some(source);
        }
    }

    /// Whether the signals of a finished run are those of an owed restart whose dependency has
    /// since failed. They are left out, and the restart stays owed until it is `Ready`.
    pub(super) fn restart_lost_its_dependency(&self, group_name: &str) -> bool {
        self.groups.get(group_name).is_some_and(|group| {
            group.restart.running_owed.is_some()
                && group.restart.owed.is_some()
                && group.services_started
        }) && !self.dependencies_ready(group_name)
    }

    /// Note a restart of a group, or of one of its tasks, that the user asked for. What it starts
    /// while a dependency restarts is restarted again afterwards.
    pub(super) fn follow_manual_restart(&mut self, group_name: &str) {
        self.owe_if_dependency_restarting(group_name);
    }

    /// Note that the user asked for a restart of the group by name.
    pub(super) fn skip_hold(&mut self, group_name: &str) {
        if let Some(group) = self.groups.get_mut(group_name) {
            group.restart.skips_hold = true;
        }
    }

    /// Note a restart of one service that the user asked for, ahead of its signal or start.
    ///
    /// The group settles once the respawn is ready, and its dependents restart along with it.
    pub(super) fn follow_direct_restart(&mut self, group_name: &str, cascade: bool) {
        self.owe_if_dependency_restarting(group_name);

        if cascade {
            self.mark_dependents_owed(group_name, Stopping::NONE);
        }

        if let Some(group) = self.groups.get_mut(group_name) {
            if group.standing() != Standing::Waiting {
                group.pending_ready = Some(PendingReady { cascade });
            }
        }
    }

    /// Drop the restart a group owes, and say in the log that it has gone out.
    pub(super) fn settle_owed_restart(&mut self, group_name: &str) {
        let owed = self
            .groups
            .get_mut(group_name)
            .and_then(|group| group.restart.owed.take());

        if owed.is_some() {
            self.say_restart_goes_out(group_name);
        }
    }

    /// Settle the owed restart of a group whose services spawned after every dependency was ready.
    ///
    /// A service that still runs an old instance, with no start planned, keeps it owed. So does a
    /// task that is owed a rerun, since the owed restart is what starts it.
    pub(super) fn settle_owed_restart_on_spawn(&mut self, group_name: &str, spawned: &[String]) {
        if spawned.is_empty() {
            return;
        }

        let Some(group) = self.groups.get(group_name) else {
            return;
        };

        if group.restart.owed.is_none() || !group.restart.reruns.is_empty() {
            return;
        }

        let covered = group
            .services
            .iter()
            .zip(&group.pending_starts)
            .all(|(service, start)| {
                start.is_some() || spawned.iter().any(|name| name == service.name())
            });

        if covered && self.dependencies_ready(group_name) {
            self.settle_owed_restart(group_name);
        }
    }

    /// Whether a changed group waits instead of running.
    ///
    /// `targets` is every group the save matched. A group behind one of them waits, since that
    /// group is about to restart.
    pub(super) fn change_must_wait(&self, group_name: &str, targets: &[String]) -> bool {
        if self.standing_of(group_name) == Standing::Waiting {
            return true;
        }

        let mut seen = HashSet::new();
        let mut pending = self.dependency_resolver.get_dependencies(group_name);

        while let Some(dependency) = pending.pop() {
            if targets.contains(&dependency) {
                return true;
            }

            if seen.insert(dependency.clone()) {
                pending.extend(self.dependency_resolver.get_dependencies(&dependency));
            }
        }

        self.waits_for_dependency(group_name)
    }

    /// Add a save's files to the change that waits with the group.
    pub(super) fn fold_change(&mut self, group_name: &str, files: &RunFiles) {
        let Some(group) = self.groups.get_mut(group_name) else {
            return;
        };

        match &mut group.restart.waiting_change {
            Some(waiting) => waiting.join(files),
            none => *none = Some(files.clone()),
        }
    }

    /// Take the change that waited with the group, and return its files followed by `files`.
    pub(super) fn take_waiting_change(&mut self, group_name: &str, files: RunFiles) -> RunFiles {
        let waited = self
            .groups
            .get_mut(group_name)
            .and_then(|group| group.restart.waiting_change.take());

        let Some(mut waited) = waited else {
            return files;
        };

        waited.join(&files);
        self.say_restart_goes_out(group_name);

        waited
    }

    /// The trigger of the run that ends a group's wait, when a change waited with it.
    pub(super) fn waiting_change_context(&mut self, group_name: &str) -> Option<TriggerContext> {
        let files = self
            .groups
            .get_mut(group_name)?
            .restart
            .waiting_change
            .take()?;
        self.say_restart_goes_out(group_name);

        Some(self.file_change_context(files))
    }

    /// The same, for a group whose gate held back a run that no change started. The change's run
    /// stands for that one too.
    pub(super) fn gated_change_context(&mut self, group_name: &str) -> Option<TriggerContext> {
        let trigger_ctx = self.waiting_change_context(group_name)?;

        Some(TriggerContext {
            joins_full_run: true,
            ..trigger_ctx
        })
    }

    /// Keep a rerun queued behind a task from starting while its group waits. Says whether it did.
    ///
    /// Its files join the waiting change. A rerun without files is dropped only for a group that
    /// waits on its gate, since the release runs the task anyway.
    pub(super) fn fold_queued_rerun(&mut self, group_name: &str, files: &RunFiles) -> bool {
        let waiting = self.standing_of(group_name) == Standing::Waiting;
        let at_once = self
            .groups
            .get(group_name)
            .is_some_and(|group| group.restart.at_once);

        if !waiting && (!files.has_changes() || at_once || !self.waits_for_dependency(group_name)) {
            return false;
        }

        if files.has_changes() {
            self.fold_change(group_name, files);
            // The rerun had begun a run when it was queued.
            self.cut_group_run(group_name, Stopper::FileChange);
        }

        true
    }

    /// Release what no longer has anything to wait for, and carry out what that queues.
    pub(super) async fn release_restarts_and_run(&mut self, stopping: Stopping<'_>) {
        // Each round releases something or ends the loop. The bound is a guard against a release
        // that makes no progress, which the next tick picks up again.
        const MAX_ROUNDS: usize = 64;

        for round in 0..MAX_ROUNDS {
            let moved = self.release_restarts(stopping);

            // Run even when nothing moved. A call cut short leaves its actions queued.
            self.run_owed_actions(stopping).await;

            if !moved {
                break;
            }

            if round + 1 == MAX_ROUNDS {
                tracing::warn!("releasing restarts made no end; leaving the rest to the next tick");
            }
        }

        self.report_restart_waits();
        self.update_state();
    }

    /// Start every waiting group, run every waiting change, and send every owed restart whose
    /// wait is over. Says whether anything moved.
    ///
    /// Groups go in execution order, so a group reads its dependencies as the ones before it left
    /// them.
    pub(super) fn release_restarts(&mut self, stopping: Stopping<'_>) -> bool {
        let mut moved = false;

        for group_name in self.execution_order.clone() {
            if stopping.contains(&group_name) {
                continue;
            }

            if self.standing_of(&group_name) == Standing::Waiting {
                moved |= self.release_resolved_waiter(&group_name, stopping);
            } else if !self.held_by(&group_name, stopping) {
                moved |= self.release_group_restart(&group_name, stopping);
            }
        }

        moved
    }

    /// Start or skip a waiting group whose dependencies are all resolved.
    ///
    /// A dependency that reached `Ready` while it still counted as restarting released nothing,
    /// and nothing else comes back for its waiters.
    fn release_resolved_waiter(&mut self, group_name: &str, stopping: Stopping<'_>) -> bool {
        let Some(last) = self.dependency_resolver.get_dependencies(group_name).pop() else {
            return false;
        };

        match self.gate(group_name) {
            Gate::Run => {
                let trigger_ctx = self.dependency_ready_context(&last);
                self.start_waiting_group(group_name, &trigger_ctx, stopping);

                true
            }
            Gate::Skip => {
                let standing = self.standing_view();
                let resolved = self
                    .dependency_resolver
                    .get_dependencies(group_name)
                    .iter()
                    .all(|dep| matches!(standing(dep), Standing::Ready | Standing::Blocked));

                if resolved {
                    self.cascade_skip(group_name, stopping);
                }

                resolved
            }
            Gate::Wait(_) => false,
        }
    }

    /// Run the waiting change of a group, or send the restart it owes, once it may.
    fn release_group_restart(&mut self, group_name: &str, stopping: Stopping<'_>) -> bool {
        let Some(group) = self.groups.get(group_name) else {
            return false;
        };

        let change = group.restart.waiting_change.is_some();
        let owed = group.restart.owed.is_some();

        if !change && !owed {
            return false;
        }

        let busy = group.queued_start.is_some() || self.has_running_tasks(group_name);
        // A stopping dependency may have nothing left in progress, and its replacement is not there
        // yet.
        let replaced = self
            .dependency_resolver
            .get_dependencies(group_name)
            .iter()
            .any(|dep| stopping.contains(dep));

        if busy || replaced || self.waits_for_dependency(group_name) {
            return false;
        }

        if change {
            self.run_waiting_change(group_name, stopping);
            return true;
        }

        let spawn_on_its_way = self.groups.get(group_name).is_some_and(every_start_planned);

        if spawn_on_its_way
            || self.has_owed_action(group_name)
            || !self.dependencies_ready(group_name)
        {
            return false;
        }

        self.send_owed_restart(group_name, stopping);

        true
    }

    /// Run the change that waited, which also restarts the group.
    fn run_waiting_change(&mut self, group_name: &str, stopping: Stopping<'_>) {
        // A group with no tasks only signals, and a hold may keep that back. The planning says
        // whether the restart goes out, so the change is taken here without saying it.
        let only_services = self
            .groups
            .get(group_name)
            .is_some_and(|group| group.config.tasks.is_empty() && !group.services.is_empty());

        if only_services {
            if let Some(group) = self.groups.get_mut(group_name) {
                group.restart.waiting_change = None;
                group.restart.change_going_out = true;
            }

            self.drop_owed_actions(group_name);
            self.queue_owed_action(group_name, None);
            return;
        }

        let Some(trigger_ctx) = self.waiting_change_context(group_name) else {
            return;
        };

        self.drop_owed_actions(group_name);

        if self.group_has_runnable_tasks(group_name, &trigger_ctx) {
            self.spawn_group_tasks(group_name, &trigger_ctx);
        } else if self.group_has_services(group_name) {
            self.queue_owed_action(group_name, None);
        } else {
            self.pass_restart_on(group_name, stopping);
        }
    }

    /// Restart a group whose dependencies are all ready again.
    ///
    /// Services that have run are restarted after the startup tasks, or on what is on disk when
    /// the last task run failed. A group with no such services runs its startup tasks, and that
    /// run settles the restart whether it passes or fails.
    ///
    /// A rerun that a manual restart owes makes the tasks run even after a failed run. All startup
    /// tasks run beside it, and the services restart only if they pass.
    fn send_owed_restart(&mut self, group_name: &str, stopping: Stopping<'_>) {
        let Some(group) = self.groups.get(group_name) else {
            return;
        };

        let Some(source) = group.restart.owed.clone() else {
            return;
        };

        let restarts_services = group.services_started && !group.services.is_empty();
        let failed = last_run_failed(group);
        let runs_tasks = !group.restart.reruns.is_empty()
            || has_startup_tasks(group) && !(restarts_services && failed);
        let starts_services = !group.services.is_empty() && !failed;

        tracing::info!(
            group = %group_name,
            after = %source,
            tasks = runs_tasks,
            "restarting a group whose dependencies are ready"
        );

        if runs_tasks {
            self.say_restart_goes_out(group_name);

            let trigger_ctx = self.service_restart_context(&source);
            self.spawn_group_tasks(group_name, &trigger_ctx);
        } else if restarts_services || starts_services {
            self.queue_owed_action(group_name, Some(source));
        } else {
            self.pass_restart_on(group_name, stopping);
        }
    }

    /// Queue the start or restart of a group's services, for the next run of owed actions.
    ///
    /// `for_owed` names the dependency whose restart asked for it, when no change of the group's own
    /// did.
    fn queue_owed_action(&mut self, group_name: &str, for_owed: Option<String>) {
        if self.group_has_services(group_name) {
            self.await_group_run_if_none(group_name, TriggerKind::ServiceRestart);
        }

        let Some(group) = self.groups.get(group_name) else {
            return;
        };

        let trigger = match for_owed {
            Some(_) => TriggerKind::ServiceRestart,
            None => TriggerKind::FileChange,
        };
        let mut owed = OwedAction::new(
            group_name,
            group.generation,
            !group.services_started,
            true,
            trigger,
        );
        owed.for_owed = for_owed;
        self.owed_service_actions.push_back(owed);
    }

    /// A group with nothing to run for a restart passes it to the groups behind it.
    fn pass_restart_on(&mut self, group_name: &str, stopping: Stopping<'_>) {
        self.settle_owed_restart(group_name);

        if !self.group_has_services(group_name) {
            self.mark_dependents_owed(group_name, stopping);
        }
    }

    /// The names that carry a group's lines: its services, or its tasks when it has none.
    fn restart_log_names(&self, group_name: &str) -> Vec<String> {
        let Some(group) = self.groups.get(group_name) else {
            return Vec::new();
        };

        let processes = if group.state.services.is_empty() {
            &group.state.tasks
        } else {
            &group.state.services
        };

        processes.iter().map(|p| p.name.clone()).collect()
    }

    fn log_for_group(&mut self, group_name: &str, message: &str) {
        if let Err(e) = self.process_incoming_logs() {
            tracing::warn!(error = %e, "failed to drain logs ahead of a restart");
        }

        for name in self.restart_log_names(group_name) {
            let line = LogLine::daemon(&name, message).with_group(group_name.to_string());

            if let Err(e) = self.push_log(line) {
                tracing::error!(error = %e, "failed to record a restart's log line");
            }
        }
    }

    /// Say that the restart a group was told to wait for is going out.
    pub(super) fn say_restart_goes_out(&mut self, group_name: &str) {
        let told = self
            .groups
            .get_mut(group_name)
            .and_then(|group| group.restart.told.take());

        if told.is_some() {
            self.log_for_group(group_name, "restart goes out");
        }
    }

    /// Say what each group with a restart or a change waiting waits for, once per reason.
    pub(super) fn report_restart_waits(&mut self) {
        let restarting = self.restarting();
        let standing = self.standing_view();
        let mut reasons = Vec::new();

        for (group_name, group) in &self.groups {
            let waits = group.restart.owed.is_some()
                || group.restart.waiting_change.is_some()
                || holds::owes_dependency(group);

            if !waits {
                continue;
            }

            let behind = self.restart_blockers(group_name, &restarting, &standing);

            if !behind.is_empty() {
                let reason = format!("restart waits for {}", named(&behind));
                reasons.push((group_name.clone(), reason));
            }
        }

        for (group_name, reason) in reasons {
            let Some(group) = self.groups.get_mut(&group_name) else {
                continue;
            };

            if group.restart.told.as_deref() == Some(reason.as_str()) {
                continue;
            }

            group.restart.told = Some(reason.clone());
            tracing::info!(group = %group_name, "{reason}");
            self.log_for_group(&group_name, &reason);
        }
    }

    /// The direct dependencies that a restart of the group waits for.
    fn restart_blockers(
        &self,
        group_name: &str,
        restarting: &Restarting,
        standing: &impl Fn(&str) -> Standing,
    ) -> Vec<Blocker> {
        self.dependency_resolver
            .get_dependencies(group_name)
            .into_iter()
            .filter_map(|name| {
                let dead_end = self.dead_end(&name, standing);
                let waits = dead_end.is_some()
                    || restarting.holds(&name)
                    || standing(&name) != Standing::Ready;

                waits.then_some(Blocker { name, dead_end })
            })
            .collect()
    }

    /// Why a dependency cannot become ready by itself, or `None` while it still may.
    fn dead_end(&self, name: &str, standing: &impl Fn(&str) -> Standing) -> Option<DeadEnd> {
        if standing(name) != Standing::Blocked {
            return None;
        }

        if !self.is_skipped(name) {
            return Some(DeadEnd::Failed);
        }

        let mut behind = Vec::new();
        let mut seen = HashSet::new();
        let mut pending = self.dependency_resolver.get_dependencies(name);

        while let Some(group) = pending.pop() {
            if standing(&group) != Standing::Blocked || !seen.insert(group.clone()) {
                continue;
            }

            if self.is_skipped(&group) {
                pending.extend(self.dependency_resolver.get_dependencies(&group));
            } else {
                behind.push(group);
            }
        }

        // A stable order keeps the same wait from being logged again as a new reason.
        behind.sort();

        Some(DeadEnd::Skipped { behind })
    }

    fn is_skipped(&self, group_name: &str) -> bool {
        self.groups
            .get(group_name)
            .is_some_and(|group| group.state.status == GroupStatus::Skipped)
    }

    /// Write on each process of the published groups what its owed restart waits for.
    ///
    /// This only reads. It runs from the publisher, which is called in the middle of other work, so
    /// it must not reap an exit or settle anything.
    pub(super) fn describe_owed_restarts(&self, published: &mut IndexMap<String, GroupState>) {
        let mut views = None;

        for (group_name, group) in &self.groups {
            let records = group.restart.owed.is_some()
                || group
                    .holds
                    .iter()
                    .any(|hold| hold.is_owed() || hold.on_its_way);

            if !records || !has_begun(group) {
                continue;
            }

            let Some(state) = published.get_mut(group_name) else {
                continue;
            };

            let (restarting, standing) =
                views.get_or_insert_with(|| (self.restarting(), self.standing_view()));
            let blockers = self.restart_blockers(group_name, restarting, standing);

            for (idx, process) in state.services.iter_mut().enumerate() {
                process.restart_owed = self.service_restart_wait(group_name, group, idx, &blockers);
            }

            // A group without services is restarted by its startup tasks.
            if group.services.is_empty() && group.restart.owed.is_some() {
                let wait = self.task_restart_wait(group_name, &blockers);

                for (task, process) in group.config.tasks.iter().zip(&mut state.tasks) {
                    let runs =
                        !task.on_change_only || group.restart.reruns.contains_key(task.name());
                    if runs {
                        process.restart_owed = Some(wait.clone());
                    }
                }
            }
        }
    }

    /// What the restart that one service is owed waits for now, or `None` when it is owed none.
    fn service_restart_wait(
        &self,
        group_name: &str,
        group: &ManagedGroup,
        idx: usize,
        blockers: &[Blocker],
    ) -> Option<String> {
        let hold = &group.holds[idx];
        let dependency_owed = group.restart.owed.is_some() || hold.dependency.is_some();

        if !dependency_owed && !hold.save && !hold.on_its_way {
            return None;
        }

        let start = group.pending_starts[idx].as_ref();
        let signal_queued = self
            .owed_service_actions
            .iter()
            .any(|owed| owed.group == group_name && owed.signals.iter().any(|&(at, _)| at == idx));
        let spawn_coming = start.is_some() || signal_queued;

        // Once the spawn is on its way, nothing the group or its dependencies do now blocks it.
        //
        // A dependency's restart that is still owed behind a blocker is another matter. A crash
        // respawn or a direct restart does not answer it.
        let still_blocked = dependency_owed && !blockers.is_empty();

        if (spawn_coming && !still_blocked) || (hold.on_its_way && !dependency_owed) {
            let exiting = start.is_some_and(|start| start.phase == StartPhase::Exiting);
            let wait = if exiting {
                "waits for the old process to exit"
            } else {
                "waits for the respawn"
            };

            return Some(wait.to_string());
        }

        let (dead, waiting): (Vec<_>, Vec<_>) = blockers.iter().partition(|b| b.dead_end.is_some());

        if !waiting.is_empty() {
            return Some(format!("waits for {}", named(waiting)));
        }

        if dependency_owed && self.has_unfinished_tasks(group_name) {
            return Some(WAITS_FOR_TASKS.to_string());
        }

        // A save's restart goes out whatever a failed dependency does, and a dependency's does not.
        if hold.save || dead.is_empty() {
            let booting = group.state.services[idx].status == ProcessStatus::Starting
                && group.services[idx].awaiting_readiness();

            if hold.is_owed() && booting {
                return Some(match group.services[idx].restart_hold() {
                    RestartHold::AtMost(limit) => format!(
                        "waits until the service is ready, for at most {}s",
                        limit.as_secs_f64()
                    ),
                    _ => "waits until the service is ready".to_string(),
                });
            }
        }

        if !dead.is_empty() {
            return Some(format!("waits for {}", named(dead)));
        }

        // What it waited for is over, and the next pass sends it.
        Some("waits for the respawn".to_string())
    }

    /// What the restart of a group without services waits for now.
    fn task_restart_wait(&self, group_name: &str, blockers: &[Blocker]) -> String {
        let (dead, waiting): (Vec<_>, Vec<_>) = blockers.iter().partition(|b| b.dead_end.is_some());

        if !waiting.is_empty() {
            format!("waits for {}", named(waiting))
        } else if self.has_unfinished_tasks(group_name) {
            WAITS_FOR_TASKS.to_string()
        } else if !dead.is_empty() {
            format!("waits for {}", named(dead))
        } else {
            "waits for the run to start".to_string()
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::tests::{
        create_test_engine, group_of, group_status, pump_until, read_trace, svc, test_config,
    };
    use super::super::*;
    use crate::log_store::{LogStore, SharedLogStore};
    use std::path::Path;
    use tempfile::TempDir;
    use zaz_config::{Group, ServiceCommand, TaskCommand};
    use zaz_watch::{FileEvent, FileEventKind};

    pub(in crate::engine) fn saved(path: &str) -> Vec<FileEvent> {
        vec![FileEvent {
            path: PathBuf::from(path),
            kind: FileEventKind::Modified,
            source: None,
        }]
    }

    pub(in crate::engine) async fn save(engine: &mut Engine, path: &str) {
        engine.route_changes(saved(path)).await.unwrap();
    }

    /// One service group that watches `*.<name>`.
    pub(in crate::engine) fn service_group(name: &str, deps: &[&str]) -> Group {
        let mut group = group_of(name, deps, vec![svc(name, "sleep 30")]);
        group.patterns = vec![format!("*.{name}")];
        group
    }

    pub(in crate::engine) fn task_group(name: &str, deps: &[&str], command: &str) -> Group {
        let mut group = group_of(name, deps, vec![]);
        group.patterns = vec![format!("*.{name}")];
        group.tasks = vec![TaskCommand::new(format!("{name}-task"), command)];
        group
    }

    /// A service that reads ready only while `gate` exists, so a test says when a boot ends.
    pub(in crate::engine) fn gated(name: &str, gate: &Path) -> ServiceCommand {
        let mut service = svc(name, "sleep 30");
        service.ready_check = Some(format!("test -f '{}'", gate.display()));
        service.ready_poll_interval = Some(zaz_config::HumanDuration::from_millis(10));
        service
    }

    pub(in crate::engine) fn pid(engine: &Engine, group: &str) -> Option<u32> {
        engine.groups[group].services[0].pid()
    }

    pub(in crate::engine) fn all_ready(engine: &mut Engine, groups: &[&str]) -> bool {
        engine.running_tasks.is_empty()
            && groups.iter().all(|name| {
                let group = &engine.groups[*name];
                group.state.status == GroupStatus::Ready
                    && group.pending_ready.is_none()
                    && group.pending_starts.iter().all(Option::is_none)
            })
    }

    pub(in crate::engine) async fn settle(engine: &mut Engine, groups: &[&str]) {
        let done = pump_until(engine, |e| all_ready(e, groups)).await;
        assert!(done, "never settled: {:?}", engine.state().groups);
    }

    /// Run a fixed number of ticks, for an assertion that something did not happen.
    pub(in crate::engine) async fn tick(engine: &mut Engine, times: usize) {
        for _ in 0..times {
            engine.check_services().await.unwrap();
            engine.process_task_completions().await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub(in crate::engine) fn logged(engine: &mut Engine, process: &str, prefix: &str) -> usize {
        engine.process_incoming_logs().unwrap();
        engine
            .get_logs(process, None)
            .unwrap()
            .iter()
            .filter(|line| line.content.starts_with(prefix))
            .count()
    }

    #[derive(Debug, Clone, Copy)]
    enum Trigger {
        Save,
        RestartGroup,
        RestartService,
    }

    /// `c` depends on `a` and on `b`, which depends on `a`. Whatever restarts `a`, and whichever
    /// group has a task or a check, `c` is signalled once, and only after the new `b` is up.
    /// Catches a cascade that acts on every direct dependent at once.
    ///
    /// Each shape names the groups that have a startup task, then the ones that have a check. The
    /// matrix is split across tests, since each case costs one to two seconds of real processes.
    async fn restarts_the_far_group_once(trigger: Trigger, shapes: &[(&str, &str)]) {
        for &(tasks, checks) in shapes {
            let case = format!("{trigger:?} tasks={tasks:?} checks={checks:?}");
            let dir = TempDir::new().unwrap();
            let gate = dir.path().join("gate");
            std::fs::write(&gate, "").unwrap();

            // Only the check of `b` is held shut. The others pass whenever they run.
            let open = dir.path().join("open");
            std::fs::write(&open, "").unwrap();
            let shaped = |name: &str, deps: &[&str]| {
                let mut group = service_group(name, deps);
                if tasks.contains(name) {
                    group.tasks = vec![TaskCommand::new(format!("{name}-task"), "true")];
                }
                if checks.contains(name) {
                    let file = if name == "b" { &gate } else { &open };
                    group.services = vec![gated(name, file)];
                }

                group
            };

            let mut engine = create_test_engine(vec![
                shaped("a", &[]),
                shaped("b", &["a"]),
                shaped("c", &["a", "b"]),
            ]);
            engine.startup().await.unwrap();
            settle(&mut engine, &["a", "b", "c"]).await;

            let (old_b, old_c) = (pid(&engine, "b"), pid(&engine, "c"));
            if checks.contains('b') {
                std::fs::remove_file(&gate).unwrap();
            }

            match trigger {
                Trigger::Save => save(&mut engine, "x.a").await,
                Trigger::RestartGroup => engine.restart_group("a").await.unwrap(),
                Trigger::RestartService => engine.restart_process("a", "a").await.unwrap(),
            }

            let mut seen = vec![old_c];
            let mut observe = |e: &mut Engine| {
                let signalled =
                    e.groups["c"].services[0].has_stop_deadline() || pid(e, "c") != old_c;
                if signalled {
                    assert!(
                        pid(e, "b").is_some() && pid(e, "b") != old_b,
                        "{case}: c was signalled before b was back"
                    );
                }

                if pid(e, "c").is_some() && !seen.contains(&pid(e, "c")) {
                    seen.push(pid(e, "c"));
                }
            };

            observe(&mut engine);

            if checks.contains('b') {
                let booting = pump_until(&mut engine, |e| {
                    observe(e);
                    pid(e, "b").is_some() && pid(e, "b") != old_b
                })
                .await;
                assert!(booting, "{case}: b never respawned");

                tick(&mut engine, 10).await;
                assert_eq!(pid(&engine, "c"), old_c, "{case}: c did not wait for b");
                assert!(
                    !engine.groups["c"].services[0].has_stop_deadline(),
                    "{case}"
                );
                std::fs::write(&gate, "").unwrap();
            }

            let restarted = pump_until(&mut engine, |e| {
                observe(e);
                all_ready(e, &["a", "b", "c"]) && pid(e, "c") != old_c
            })
            .await;
            assert!(restarted, "{case}: c never restarted");

            tick(&mut engine, 10).await;
            observe(&mut engine);
            assert_eq!(seen.len(), 2, "{case}: c restarts once, saw {seen:?}");

            engine.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_save_restarts_the_far_group_once_whatever_the_middle_one_has() {
        let shapes = [("", ""), ("b", ""), ("", "b"), ("b", "b"), ("abc", "abc")];
        restarts_the_far_group_once(Trigger::Save, &shapes).await;
    }

    #[tokio::test]
    async fn a_save_restarts_the_far_group_once_whatever_the_ends_have() {
        let shapes = [("a", ""), ("", "a"), ("c", ""), ("", "c")];
        restarts_the_far_group_once(Trigger::Save, &shapes).await;
    }

    /// The restarts by hand take three shapes, since the shape matters after the trigger.
    #[tokio::test]
    async fn a_group_restart_by_hand_restarts_the_far_group_once() {
        let shapes = [("", ""), ("b", "b"), ("abc", "abc")];
        restarts_the_far_group_once(Trigger::RestartGroup, &shapes).await;
    }

    #[tokio::test]
    async fn a_service_restart_by_hand_restarts_the_far_group_once() {
        let shapes = [("", ""), ("b", "b"), ("abc", "abc")];
        restarts_the_far_group_once(Trigger::RestartService, &shapes).await;
    }

    /// Restarting `a` again while the dependent is still stopping signals it no second time.
    /// Catches a cascade that runs the stop hook again and pushes back the force kill.
    #[tokio::test]
    async fn a_stopping_service_is_not_signalled_again() {
        // The dependent outlives its stop signal until the release file exists, so shutdown does
        // not wait out the stop timeout.
        let dir = TempDir::new().unwrap();
        let release = dir.path().join("release");
        let mut stubborn = service_group("b", &["a"]);
        stubborn.services[0].command = format!(
            "trap '' TERM; while [ -d '{}' ] && [ ! -f '{}' ]; do sleep 0.05; done",
            dir.path().display(),
            release.display()
        );
        stubborn.services[0].stop_command = Some("true".to_string());
        stubborn.services[0].stop_timeout = Some(zaz_config::HumanDuration::from_millis(60_000));

        let mut engine = create_test_engine(vec![service_group("a", &[]), stubborn]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "b"]).await;

        for round in 0..2 {
            let old_a = pid(&engine, "a");
            save(&mut engine, "x.a").await;

            let back = pump_until(&mut engine, |e| {
                pid(e, "a").is_some() && pid(e, "a") != old_a && all_ready(e, &["a"])
            })
            .await;
            assert!(back, "round {round}: a never came back");
            tick(&mut engine, 5).await;
        }

        assert_eq!(logged(&mut engine, "b", "stop: "), 1);

        std::fs::write(&release, "").unwrap();
        engine.shutdown().await.unwrap();
    }

    /// Restarting a failed service by name settles its group once the respawn passes its check.
    /// Catches a restart that records no `Ready` transition.
    #[tokio::test]
    async fn restarting_a_failed_service_brings_its_group_back_to_ready() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");

        let mut web = service_group("a", &[]);
        web.services = vec![gated("a", &gate)];
        web.services[0].ready_timeout = Some(zaz_config::HumanDuration::from_millis(60_000));

        let mut engine = create_test_engine(vec![web]);
        engine.startup().await.unwrap();
        // Each pass reads the clock two minutes ahead, so the window is long over and no real time
        // passes waiting for it.
        for _ in 0..200 {
            engine
                .check_services_at(Instant::now() + Duration::from_secs(120))
                .await
                .unwrap();
            if group_status(&engine, "a") == GroupStatus::Failed {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(group_status(&engine, "a"), GroupStatus::Failed);

        std::fs::write(&gate, "").unwrap();
        engine.restart_process("a", "a").await.unwrap();

        let ready = pump_until(&mut engine, |e| group_status(e, "a") == GroupStatus::Ready).await;
        assert!(ready, "the group stayed {:?}", group_status(&engine, "a"));

        engine.shutdown().await.unwrap();
    }

    /// A save to a group that waits at startup waits with it. Catches a file change that runs a
    /// group past its gate.
    #[tokio::test]
    async fn a_save_to_a_group_that_waits_at_startup_waits_with_it() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");
        let trace = dir.path().join("trace");

        let mut web = service_group("a", &[]);
        web.services = vec![gated("a", &gate)];
        let dependent = task_group("c", &["a"], &format!("echo ran >> '{}'", trace.display()));

        let mut engine = create_test_engine(vec![web, dependent]);
        engine.startup().await.unwrap();

        save(&mut engine, "x.c").await;

        assert!(engine.running_tasks.is_empty(), "c ran before a was ready");
        assert_eq!(group_status(&engine, "c"), GroupStatus::Waiting);

        std::fs::write(&gate, "").unwrap();
        settle(&mut engine, &["a", "c"]).await;
        assert_eq!(read_trace(&trace), ["ran"]);

        engine.shutdown().await.unwrap();
    }

    /// One save that matches a group and its dependent runs the dependent's `on_change_only` task
    /// with the file. Catches a dependent that is dropped from the change and reached only by a
    /// cascade that knows no files.
    #[tokio::test]
    async fn a_shared_save_runs_the_dependents_on_change_only_tasks() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace");

        let mut a = service_group("a", &[]);
        a.patterns = vec!["*.shared".to_string()];
        let mut c = task_group(
            "c",
            &["a"],
            &format!("echo ${{zaz:files}} >> '{}'", trace.display()),
        );
        c.patterns = vec!["*.shared".to_string()];
        c.tasks[0].on_change_only = true;

        let mut engine = create_test_engine(vec![a, c]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "c"]).await;

        save(&mut engine, "x.shared").await;

        let ran = pump_until(&mut engine, |_| !read_trace(&trace).is_empty()).await;
        assert!(ran, "the task of c never ran");
        assert!(read_trace(&trace)[0].contains("x.shared"));

        engine.shutdown().await.unwrap();
    }

    /// A rerun queued behind a run that a restart stops does not start while the group waits. The
    /// release runs it. Catches a rerun that starts past the gate and then runs again.
    #[tokio::test]
    async fn a_queued_rerun_does_not_start_while_its_group_waits() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");
        let release = dir.path().join("release");
        let trace = dir.path().join("trace");
        std::fs::write(&gate, "").unwrap();
        std::fs::write(&release, "").unwrap();

        let mut a = service_group("a", &[]);
        a.services = vec![gated("a", &gate)];
        let b = task_group(
            "b",
            &["a"],
            &format!(
                "while [ -d '{}' ] && [ ! -f '{}' ]; do sleep 0.01; done; echo ran >> '{}'",
                dir.path().display(),
                release.display(),
                trace.display()
            ),
        );

        let mut engine = create_test_engine(vec![a, b]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "b"]).await;

        std::fs::remove_file(&release).unwrap();
        save(&mut engine, "one.b").await;
        save(&mut engine, "two.b").await;

        std::fs::remove_file(&gate).unwrap();
        engine.restart_all().await.unwrap();
        std::fs::write(&release, "").unwrap();

        let stopped = pump_until(&mut engine, |e| e.running_tasks.is_empty()).await;
        assert!(stopped);
        tick(&mut engine, 5).await;
        assert!(engine.running_tasks.is_empty(), "the rerun started");
        assert_eq!(group_status(&engine, "b"), GroupStatus::Waiting);

        std::fs::write(&gate, "").unwrap();
        settle(&mut engine, &["a", "b"]).await;
        assert_eq!(read_trace(&trace), ["ran", "ran"]);

        engine.shutdown().await.unwrap();
    }

    /// A rerun that a change queued, and that no restart stops, waits for a restarting
    /// dependency. Catches a rerun that starts past the gate.
    #[tokio::test]
    async fn a_change_s_queued_rerun_waits_for_a_restarting_dependency() {
        let dir = TempDir::new().unwrap();
        let [gate, go, fail, trace] = ["gate", "go", "fail", "trace"].map(|n| dir.path().join(n));
        touch(&gate);
        touch(&go);

        let b = task_group("b", &["a"], &held_open(&trace, &go, &fail));
        let mut engine = create_test_engine(vec![gated_group("a", &[], &gate), b]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "b"]).await;

        remove(&go);
        save(&mut engine, "one.b").await;
        let held = pump_until(&mut engine, |_| read_trace(&trace).len() == 2).await;
        assert!(held);
        save(&mut engine, "two.b").await;

        remove(&gate);
        save(&mut engine, "x.a").await;
        tick(&mut engine, 5).await;
        touch(&go);
        let ended = pump_until(&mut engine, |e| !e.running_tasks.contains("b:b-task")).await;
        assert!(ended);
        tick(&mut engine, 5).await;
        assert_eq!(read_trace(&trace).len(), 2, "the rerun started early");

        touch(&gate);
        settle(&mut engine, &["a", "b"]).await;
        tick(&mut engine, 5).await;
        assert_eq!(read_trace(&trace).len(), 3);

        engine.shutdown().await.unwrap();
    }

    /// Catches a removed task's queued rerun that keeps its group from being computed, which
    /// leaves the group `Running` with nothing to end it.
    #[tokio::test]
    async fn a_removed_task_with_a_queued_rerun_does_not_hold_its_group() {
        let dir = TempDir::new().unwrap();
        let [go, fail, trace] = ["go", "fail", "trace"].map(|n| dir.path().join(n));
        let mut b = task_group("b", &[], &held_open(&trace, &go, &fail));
        b.tasks.push(TaskCommand::new("keep", "true"));

        let mut engine = create_test_engine(vec![b.clone()]);
        engine.startup().await.unwrap();
        until_running(&mut engine, "b:b-task").await;
        save(&mut engine, "x.b").await;

        b.tasks.remove(0);
        let evaluated = engine.evaluated.clone();
        engine
            .apply_prepared(Prepared {
                config: test_config(vec![b]),
                evaluated,
            })
            .await;

        // The rebuilt group's other run ends first, so the removed task's run is the last one.
        let kept = pump_until(&mut engine, |e| !e.running_tasks.contains("b:keep")).await;
        assert!(kept);
        std::fs::write(&go, "").unwrap();
        let ready = pump_until(&mut engine, |e| {
            e.running_tasks.is_empty() && group_status(e, "b") == GroupStatus::Ready
        })
        .await;
        assert!(ready, "{:?}", engine.state().groups);
        assert!(engine.pending_tasks.is_empty());

        engine.shutdown().await.unwrap();
    }

    pub(in crate::engine) fn has_nothing_waiting(engine: &mut Engine, groups: &[&str]) -> bool {
        all_ready(engine, groups)
            && engine.owed_service_actions.is_empty()
            && groups.iter().all(|name| {
                let restart = &engine.groups[*name].restart;
                restart.owed.is_none() && restart.waiting_change.is_none()
            })
    }

    /// Pump until `done`, and count the new processes the group's first service had on the way.
    pub(in crate::engine) async fn count_respawns(
        engine: &mut Engine,
        group: &str,
        before: Option<u32>,
        mut done: impl FnMut(&mut Engine) -> bool,
    ) -> usize {
        let mut seen = HashSet::new();
        let finished = pump_until(engine, |e| {
            seen.extend(pid(e, group).filter(|new| Some(*new) != before));
            done(e)
        })
        .await;
        assert!(finished, "never got there: {:?}", engine.state().groups);

        // Nothing is pending by now, so a later spawn would be one too many.
        tick(engine, 5).await;
        seen.extend(pid(engine, group).filter(|new| Some(*new) != before));

        seen.len()
    }

    /// Read the clock far enough ahead that the group's readiness window is over.
    pub(in crate::engine) async fn expire(engine: &mut Engine, group: &str) {
        for _ in 0..200 {
            engine
                .check_services_at(Instant::now() + Duration::from_secs(120))
                .await
                .unwrap();
            engine.process_task_completions().await;
            if group_status(engine, group) == GroupStatus::Failed {
                return;
            }

            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        panic!("{group} never failed: {:?}", engine.state().groups);
    }

    /// A gated service whose window outlasts every forced clock reading but the ones meant for it.
    pub(in crate::engine) fn gated_for(name: &str, gate: &Path, timeout_ms: u64) -> ServiceCommand {
        let mut service = gated(name, gate);
        service.ready_timeout = Some(zaz_config::HumanDuration::from_millis(timeout_ms));
        service
    }

    /// A service group whose boot waits for the gate file.
    pub(in crate::engine) fn gated_group(name: &str, deps: &[&str], gate: &Path) -> Group {
        let mut group = service_group(name, deps);
        group.services = vec![gated_for(name, gate, 60_000)];
        group
    }

    pub(in crate::engine) fn touch(path: &Path) {
        std::fs::write(path, "").unwrap();
    }

    pub(in crate::engine) fn remove(path: &Path) {
        std::fs::remove_file(path).unwrap();
    }

    /// A task that records its run, waits for `go`, and fails while `fail` exists.
    ///
    /// The wait also ends with the test's directory, so a failed test leaves no loop behind.
    pub(in crate::engine) fn held_open(trace: &Path, go: &Path, fail: &Path) -> String {
        let dir = go.parent().unwrap_or(go);

        format!(
            "echo run >> '{}'; while [ -d '{}' ] && [ ! -f '{}' ]; do sleep 0.02; done; \
             test ! -f '{}'",
            trace.display(),
            dir.display(),
            go.display(),
            fail.display()
        )
    }

    /// An `on_change_only` task that records the files it was given.
    pub(in crate::engine) fn recorder(trace: &Path) -> TaskCommand {
        let mut task = TaskCommand::new(
            "record",
            format!("echo ${{zaz:files}} >> '{}'", trace.display()),
        );
        task.on_change_only = true;
        task
    }

    pub(in crate::engine) fn kill(pid: Option<u32>) {
        let status = std::process::Command::new("kill")
            .args(["-9", &pid.expect("a running service").to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    }

    /// One save of `a` reaches `d` through both `b` and `c`. Catches a signal per path.
    #[tokio::test]
    async fn a_diamond_signals_the_far_group_once() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace");
        let mut d = service_group("d", &["b", "c"]);
        d.services[0].stop_command = Some(format!("echo stop >> '{}'", trace.display()));
        d.services[0].stop_timeout = Some(zaz_config::HumanDuration::from_millis(200));
        let mut engine = create_test_engine(vec![
            service_group("a", &[]),
            service_group("b", &["a"]),
            service_group("c", &["a"]),
            d,
        ]);
        let all = ["a", "b", "c", "d"];
        engine.startup().await.unwrap();
        settle(&mut engine, &all).await;

        let old = pid(&engine, "d");
        save(&mut engine, "x.a").await;

        let respawns = count_respawns(&mut engine, "d", old, |e| {
            has_nothing_waiting(e, &all) && pid(e, "d") != old
        })
        .await;
        assert_eq!(respawns, 1);
        assert_eq!(read_trace(&trace), ["stop"]);

        engine.shutdown().await.unwrap();
    }

    /// One save matches `a` and `c`, which reaches `a` only through `b`. Catches a `c` that runs
    /// for the save and again for the restart.
    #[tokio::test]
    async fn one_save_that_matches_both_ends_of_a_chain_restarts_the_far_end_once() {
        let mut c = service_group("c", &["b"]);
        c.patterns = vec!["*.a".to_string()];
        let mut engine =
            create_test_engine(vec![service_group("a", &[]), service_group("b", &["a"]), c]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "b", "c"]).await;

        let old = pid(&engine, "c");
        save(&mut engine, "x.a").await;

        let respawns = count_respawns(&mut engine, "c", old, |e| {
            has_nothing_waiting(e, &["a", "b", "c"]) && pid(e, "c") != old
        })
        .await;
        assert_eq!(respawns, 1);

        engine.shutdown().await.unwrap();
    }

    /// `c` depends on `a` and on `b`, two steps behind `a`. Catches a walk that only sees direct
    /// dependencies, which restarts `c` for `a` before `b` has begun.
    #[tokio::test]
    async fn a_dependent_waits_for_a_dependency_that_has_not_begun_to_restart() {
        let mut engine = create_test_engine(vec![
            service_group("a", &[]),
            service_group("x", &["a"]),
            service_group("b", &["x"]),
            service_group("c", &["a", "b"]),
        ]);
        let all = ["a", "x", "b", "c"];
        engine.startup().await.unwrap();
        settle(&mut engine, &all).await;

        let (old_b, old_c) = (pid(&engine, "b"), pid(&engine, "c"));
        save(&mut engine, "x.a").await;

        let respawns = count_respawns(&mut engine, "c", old_c, |e| {
            if e.groups["c"].services[0].has_stop_deadline() || pid(e, "c") != old_c {
                assert_ne!(pid(e, "b"), old_b, "c went ahead of b");
            }

            has_nothing_waiting(e, &all) && pid(e, "c") != old_c
        })
        .await;
        assert_eq!(respawns, 1);

        engine.shutdown().await.unwrap();
    }

    /// A task run of `c` is in progress when the wait begins. Its result signals nothing until the
    /// wait ends. A failed one leaves `c` `Failed` through the respawn and its check. Catches a
    /// drain that restarts the service at once, a failure that cancels the restart, and a respawn
    /// that clears `Failed`.
    #[tokio::test]
    async fn a_task_run_from_before_the_wait_neither_signals_early_nor_cancels_the_restart() {
        for fails in [false, true] {
            let dir = TempDir::new().unwrap();
            let [gate, check, go, fail, trace] =
                ["gate", "check", "go", "fail", "trace"].map(|n| dir.path().join(n));
            touch(&gate);
            touch(&check);
            touch(&go);

            let mut c = gated_group("c", &["a"], &check);
            c.tasks = vec![TaskCommand::new("build", held_open(&trace, &go, &fail))];
            let mut engine = create_test_engine(vec![gated_group("a", &[], &gate), c]);
            engine.startup().await.unwrap();
            settle(&mut engine, &["a", "c"]).await;

            let old = pid(&engine, "c");
            remove(&go);
            remove(&gate);
            remove(&check);
            if fails {
                touch(&fail);
            }
            save(&mut engine, "x.c").await;
            save(&mut engine, "x.a").await;
            touch(&go);
            assert!(engine.wait_for_tasks().await != fails);
            tick(&mut engine, 5).await;

            assert_eq!(pid(&engine, "c"), old, "fails={fails}");
            assert!(!engine.groups["c"].services[0].has_stop_deadline());

            touch(&gate);
            let respawned =
                pump_until(&mut engine, |e| pid(e, "c").is_some() && pid(e, "c") != old).await;
            assert!(respawned, "fails={fails}");

            let expected = if fails {
                GroupStatus::Failed
            } else {
                GroupStatus::Running
            };
            tick(&mut engine, 5).await;
            assert_eq!(group_status(&engine, "c"), expected);

            touch(&check);
            let done = pump_until(&mut engine, |e| {
                let group = &e.groups["c"];
                group.pending_ready.is_none() && group.restart.owed.is_none()
            })
            .await;
            assert!(done, "fails={fails}");
            tick(&mut engine, 5).await;

            let settled = if fails {
                GroupStatus::Failed
            } else {
                GroupStatus::Ready
            };
            assert_eq!(group_status(&engine, "c"), settled);

            engine.shutdown().await.unwrap();
        }
    }

    /// While `b` waits for `a`, its service crashes or is restarted by name. The new process is
    /// replaced again once `a` is ready. Catches a spawn during the wait that settles the restart.
    #[tokio::test]
    async fn a_spawn_during_the_wait_does_not_settle_the_restart() {
        for crash in [false, true] {
            let dir = TempDir::new().unwrap();
            let gate = dir.path().join("gate");
            touch(&gate);
            let mut engine = create_test_engine(vec![
                gated_group("a", &[], &gate),
                service_group("b", &["a"]),
            ]);
            engine.startup().await.unwrap();
            settle(&mut engine, &["a", "b"]).await;

            let first = pid(&engine, "b");
            remove(&gate);
            save(&mut engine, "x.a").await;

            if crash {
                kill(first);
            } else {
                engine.restart_process("b", "b").await.unwrap();
            }

            let back = pump_until(&mut engine, |e| {
                pid(e, "b").is_some() && pid(e, "b") != first
            })
            .await;
            assert!(back, "crash={crash}");
            let second = pid(&engine, "b");
            assert!(engine.groups["b"].restart.owed.is_some(), "crash={crash}");

            touch(&gate);
            let replaced = pump_until(&mut engine, |e| {
                has_nothing_waiting(e, &["a", "b"]) && pid(e, "b") != second
            })
            .await;
            assert!(replaced, "crash={crash}");

            engine.shutdown().await.unwrap();
        }
    }

    #[derive(Debug, Clone, Copy)]
    enum Recovery {
        DirectRestart,
        TaskRestart,
        Reload,
    }

    /// `a` fails to come back, so `c` keeps running and stays owed, and holds up nothing behind
    /// it. A crash of `c` meanwhile settles nothing. Any later `Ready` of `a` sends the restart.
    /// Catches a dependent that is skipped, signalled, or forgotten.
    #[tokio::test]
    async fn a_failed_dependency_keeps_the_restart_owed_until_it_is_ready() {
        for recovery in [
            Recovery::DirectRestart,
            Recovery::TaskRestart,
            Recovery::Reload,
        ] {
            let dir = TempDir::new().unwrap();
            let gate = dir.path().join("gate");
            touch(&gate);
            let mut a = gated_group("a", &[], &gate);
            a.tasks = vec![TaskCommand::new("a-task", "true")];
            let c = service_group("c", &["a"]);
            let mut engine =
                create_test_engine(vec![a.clone(), c.clone(), service_group("d", &["c"])]);
            engine.startup().await.unwrap();
            settle(&mut engine, &["a", "c", "d"]).await;

            let old = pid(&engine, "c");
            remove(&gate);
            save(&mut engine, "x.a").await;
            assert!(engine.wait_for_tasks().await);
            expire(&mut engine, "a").await;
            tick(&mut engine, 5).await;

            assert_eq!(pid(&engine, "c"), old, "{recovery:?}");
            assert_eq!(group_status(&engine, "c"), GroupStatus::Ready);
            assert!(!engine.restarting().holds("c"), "{recovery:?}");
            assert_eq!(
                logged(&mut engine, "c", "restart waits for 'a', which failed"),
                1,
                "{recovery:?}"
            );

            kill(old);
            let back =
                pump_until(&mut engine, |e| pid(e, "c").is_some() && pid(e, "c") != old).await;
            assert!(back, "{recovery:?}");
            let crashed = pid(&engine, "c");
            assert!(engine.groups["c"].restart.owed.is_some(), "{recovery:?}");

            touch(&gate);
            match recovery {
                Recovery::DirectRestart => engine.restart_process("a", "a").await.unwrap(),
                Recovery::TaskRestart => engine.restart_process("a", "a-task").await.unwrap(),
                Recovery::Reload => {
                    a.services[0].command = "sleep 31".to_string();
                    let evaluated = engine.evaluated.clone();
                    engine
                        .apply_prepared(Prepared {
                            config: test_config(vec![a, c, service_group("d", &["c"])]),
                            evaluated,
                        })
                        .await;
                }
            }

            let restarted = pump_until(&mut engine, |e| {
                has_nothing_waiting(e, &["a", "c", "d"]) && pid(e, "c") != crashed
            })
            .await;
            assert!(restarted, "{recovery:?}: {:?}", engine.state().groups);

            engine.shutdown().await.unwrap();
        }
    }

    /// A failed task run of `a` ends the waits behind it and restarts nothing. Catches a
    /// dependent that is left waiting, or restarted against a dependency that did not change.
    #[tokio::test]
    async fn a_failed_task_run_ends_every_wait_and_restarts_nothing() {
        let dir = TempDir::new().unwrap();
        let [go, fail, trace, runs] = ["go", "fail", "trace", "runs"].map(|n| dir.path().join(n));
        touch(&go);

        let mut a = service_group("a", &[]);
        a.tasks = vec![TaskCommand::new("build", held_open(&runs, &go, &fail))];
        let mut b = service_group("b", &["a"]);
        b.tasks = vec![recorder(&trace)];
        let mut engine = create_test_engine(vec![a, b, service_group("c", &["a"])]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "b", "c"]).await;

        let (old_b, old_c) = (pid(&engine, "b"), pid(&engine, "c"));
        remove(&go);
        touch(&fail);
        save(&mut engine, "x.a").await;
        save(&mut engine, "x.b").await;
        assert!(read_trace(&trace).is_empty());

        touch(&go);
        let ran = pump_until(&mut engine, |e| {
            has_nothing_waiting(e, &["b", "c"]) && pid(e, "b") != old_b
        })
        .await;
        assert!(ran);

        assert_eq!(group_status(&engine, "a"), GroupStatus::Failed);
        assert_eq!(read_trace(&trace).len(), 1);
        assert_eq!(pid(&engine, "c"), old_c);

        engine.shutdown().await.unwrap();
    }

    /// A direct restart of a service leaves a group whose last task run failed reading `Failed`.
    /// Catches a `Ready` recorded from the respawn alone.
    #[tokio::test]
    async fn a_direct_restart_leaves_a_failed_task_run_failed() {
        let mut a = service_group("a", &[]);
        a.tasks = vec![TaskCommand::new("build", "true")];
        let mut engine = create_test_engine(vec![a]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a"]).await;

        let group = engine.groups.get_mut("a").unwrap();
        group.state.tasks[0].status = ProcessStatus::Failed;
        group.state.status = GroupStatus::Failed;
        let old = pid(&engine, "a");
        engine.restart_process("a", "a").await.unwrap();

        let back = pump_until(&mut engine, |e| {
            pid(e, "a").is_some() && pid(e, "a") != old && e.groups["a"].pending_ready.is_none()
        })
        .await;
        assert!(back);
        assert_eq!(group_status(&engine, "a"), GroupStatus::Failed);

        engine.shutdown().await.unwrap();
    }

    /// A group with nothing to run passes the restart to the groups behind it.
    #[tokio::test]
    async fn an_empty_group_passes_a_restart_on() {
        let mut engine = create_test_engine(vec![
            service_group("a", &[]),
            group_of("m", &["a"], vec![]),
            service_group("c", &["m"]),
        ]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "c"]).await;

        let old = pid(&engine, "c");
        save(&mut engine, "x.a").await;

        let respawns = count_respawns(&mut engine, "c", old, |e| {
            has_nothing_waiting(e, &["a", "m", "c"]) && pid(e, "c") != old
        })
        .await;
        assert_eq!(respawns, 1);

        engine.shutdown().await.unwrap();
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum FirstBoot {
        RetryPasses,
        RetryFails,
        DependencyFails,
    }

    /// The first task run of `c` fails while `a` restarts. `d` is not skipped yet, and `c` runs
    /// again once `a` is ready. A run that fails never starts the service. When `a` fails instead,
    /// the failed run stands. Catches a failure that skips for good, or a lost rerun.
    #[tokio::test]
    async fn a_failed_first_run_is_settled_by_the_run_after_the_wait() {
        for case in [
            FirstBoot::RetryPasses,
            FirstBoot::RetryFails,
            FirstBoot::DependencyFails,
        ] {
            let dir = TempDir::new().unwrap();
            let [gate, go, fail, trace] =
                ["gate", "go", "fail", "trace"].map(|n| dir.path().join(n));
            touch(&gate);
            touch(&fail);

            let mut c = service_group("c", &["a"]);
            c.tasks = vec![TaskCommand::new("build", held_open(&trace, &go, &fail))];
            let mut engine = create_test_engine(vec![
                gated_group("a", &[], &gate),
                c,
                service_group("d", &["c"]),
            ]);
            engine.startup().await.unwrap();
            let building = pump_until(&mut engine, |e| e.running_tasks.contains("c:build")).await;
            assert!(building, "{case:?}");

            remove(&gate);
            save(&mut engine, "x.a").await;
            touch(&go);
            assert!(!engine.wait_for_tasks().await);
            tick(&mut engine, 5).await;

            assert_eq!(group_status(&engine, "c"), GroupStatus::Failed, "{case:?}");
            assert_eq!(group_status(&engine, "d"), GroupStatus::Waiting, "{case:?}");

            if case == FirstBoot::DependencyFails {
                expire(&mut engine, "a").await;
            } else {
                if case == FirstBoot::RetryPasses {
                    remove(&fail);
                }
                touch(&gate);
            }

            let settled = pump_until(&mut engine, |e| {
                e.running_tasks.is_empty()
                    && group_status(e, "d") != GroupStatus::Waiting
                    && group_status(e, "d") != GroupStatus::Running
            })
            .await;
            assert!(settled, "{case:?}: {:?}", engine.state().groups);
            tick(&mut engine, 5).await;

            let passed = case == FirstBoot::RetryPasses;
            let runs = if case == FirstBoot::DependencyFails {
                1
            } else {
                2
            };
            assert_eq!(read_trace(&trace).len(), runs, "{case:?}");
            assert_eq!(pid(&engine, "c").is_some(), passed, "{case:?}");
            assert_eq!(
                group_status(&engine, "d"),
                if passed {
                    GroupStatus::Ready
                } else {
                    GroupStatus::Skipped
                },
                "{case:?}"
            );

            engine.shutdown().await.unwrap();
        }
    }

    /// A restart of every group skips `c` while its old service runs, and it is restarted when
    /// `a` comes back. A `c` skipped at startup stays down. Catches a skip that drops the restart,
    /// and one that revives a group that never began.
    #[tokio::test]
    async fn a_skipped_group_restarts_only_when_it_had_begun() {
        for began in [true, false] {
            let dir = TempDir::new().unwrap();
            let gate = dir.path().join("gate");
            if began {
                touch(&gate);
            }
            let mut engine = create_test_engine(vec![
                gated_group("a", &[], &gate),
                service_group("c", &["a"]),
            ]);
            engine.startup().await.unwrap();

            if began {
                settle(&mut engine, &["a", "c"]).await;
                remove(&gate);
                engine.restart_all().await.unwrap();
            }
            let old = pid(&engine, "c");
            expire(&mut engine, "a").await;
            tick(&mut engine, 5).await;
            assert_eq!(group_status(&engine, "c"), GroupStatus::Skipped);
            assert_eq!(pid(&engine, "c"), old, "began={began}");

            touch(&gate);
            engine.restart_process("a", "a").await.unwrap();
            let ready = pump_until(&mut engine, |e| has_nothing_waiting(e, &["a"])).await;
            assert!(ready);
            tick(&mut engine, 10).await;

            if began {
                let back = pump_until(&mut engine, |e| {
                    has_nothing_waiting(e, &["c"]) && pid(e, "c") != old
                })
                .await;
                assert!(back);
            } else {
                assert_eq!(pid(&engine, "c"), None);
                assert_eq!(group_status(&engine, "c"), GroupStatus::Skipped);
            }

            engine.shutdown().await.unwrap();
        }
    }

    /// A service that could not spawn still counts as begun, so a restart of `a` starts it.
    #[tokio::test]
    async fn a_group_whose_service_could_not_spawn_is_started_by_the_restart() {
        let dir = TempDir::new().unwrap();
        let workdir = dir.path().join("later");
        let mut c = service_group("c", &["a"]);
        c.services[0].working_dir = Some(workdir.display().to_string());
        let mut engine = create_test_engine(vec![service_group("a", &[]), c]);
        engine.startup().await.unwrap();
        let failed = pump_until(&mut engine, |e| group_status(e, "c") == GroupStatus::Failed).await;
        assert!(failed);

        std::fs::create_dir(&workdir).unwrap();
        save(&mut engine, "x.a").await;

        let started = pump_until(&mut engine, |e| {
            has_nothing_waiting(e, &["a", "c"]) && pid(e, "c").is_some()
        })
        .await;
        assert!(started, "{:?}", engine.state().groups);

        engine.shutdown().await.unwrap();
    }

    /// Saves to `c` during its wait join into one run, with the files of each. Catches a run per
    /// save, a lost file, and `on_change_only` tasks that are left out.
    #[tokio::test]
    async fn changes_during_the_wait_run_once_with_every_file() {
        let dir = TempDir::new().unwrap();
        let [gate, trace] = ["gate", "trace"].map(|n| dir.path().join(n));
        touch(&gate);
        let mut c = service_group("c", &["a"]);
        c.tasks = vec![recorder(&trace)];
        let mut engine = create_test_engine(vec![gated_group("a", &[], &gate), c]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "c"]).await;

        let old = pid(&engine, "c");
        remove(&gate);
        save(&mut engine, "x.a").await;
        save(&mut engine, "one.c").await;
        save(&mut engine, "two.c").await;
        tick(&mut engine, 5).await;
        assert!(read_trace(&trace).is_empty());
        assert_eq!(pid(&engine, "c"), old);

        touch(&gate);
        let respawns = count_respawns(&mut engine, "c", old, |e| {
            has_nothing_waiting(e, &["a", "c"]) && pid(e, "c") != old
        })
        .await;
        assert_eq!(respawns, 1);

        let runs = read_trace(&trace);
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert!(
            runs[0].contains("one.c") && runs[0].contains("two.c"),
            "{runs:?}"
        );

        engine.shutdown().await.unwrap();
    }

    /// The waiting change of `c` keeps waiting while one dependency still restarts after another
    /// failed, and runs once only the failed one is left.
    #[tokio::test]
    async fn a_failed_dependency_frees_the_change_once_no_other_restarts() {
        let dir = TempDir::new().unwrap();
        let [a_gate, b_gate, trace] = ["a", "b", "trace"].map(|n| dir.path().join(n));
        touch(&a_gate);
        touch(&b_gate);
        let mut b = gated_group("b", &[], &b_gate);
        b.services = vec![gated_for("b", &b_gate, 600_000)];
        let mut c = service_group("c", &["a", "b"]);
        c.tasks = vec![recorder(&trace)];
        let mut engine = create_test_engine(vec![gated_group("a", &[], &a_gate), b, c]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "b", "c"]).await;

        remove(&a_gate);
        remove(&b_gate);
        save(&mut engine, "x.a").await;
        save(&mut engine, "x.b").await;
        save(&mut engine, "one.c").await;

        expire(&mut engine, "a").await;
        tick(&mut engine, 5).await;
        assert!(read_trace(&trace).is_empty(), "b still restarts");

        touch(&b_gate);
        let ran = pump_until(&mut engine, |e| {
            e.running_tasks.is_empty() && e.groups["c"].restart.waiting_change.is_none()
        })
        .await;
        assert!(ran);
        tick(&mut engine, 5).await;
        assert_eq!(read_trace(&trace).len(), 1);
        assert!(engine.groups["c"].restart.owed.is_some(), "a is still down");

        engine.shutdown().await.unwrap();
    }

    /// A group with tasks only waits with its status unchanged, and each task logs what for and
    /// that the restart goes out.
    #[tokio::test]
    async fn a_task_group_logs_its_wait_and_keeps_its_status() {
        let dir = TempDir::new().unwrap();
        let [gate, trace] = ["gate", "trace"].map(|n| dir.path().join(n));
        touch(&gate);
        let command = format!("echo run >> '{}'", trace.display());
        let mut engine = create_test_engine(vec![
            gated_group("a", &[], &gate),
            task_group("c", &["a"], &command),
        ]);
        engine.startup().await.unwrap();
        let ran = pump_until(&mut engine, |e| group_status(e, "c") == GroupStatus::Ready).await;
        assert!(ran);

        remove(&gate);
        save(&mut engine, "x.a").await;
        tick(&mut engine, 5).await;

        assert_eq!(group_status(&engine, "c"), GroupStatus::Ready);
        assert_eq!(logged(&mut engine, "c-task", "restart waits for 'a'"), 1);

        touch(&gate);
        let done = pump_until(&mut engine, |e| has_nothing_waiting(e, &["a", "c"])).await;
        assert!(done);
        assert_eq!(logged(&mut engine, "c-task", "restart goes out"), 1);
        assert_eq!(read_trace(&trace).len(), 2);

        engine.shutdown().await.unwrap();
    }

    /// `c` passes or times out on its first boot while `a` restarts. Neither settles it, so `d`
    /// neither starts nor is skipped. Once `a` fails, the result stands.
    #[tokio::test]
    async fn a_boot_result_settles_nothing_while_the_restart_is_on_its_way() {
        for passes in [true, false] {
            let dir = TempDir::new().unwrap();
            let [a_gate, c_gate] = ["a", "c"].map(|n| dir.path().join(n));
            touch(&a_gate);

            // The one that is to fail first gets the shorter window.
            let (a_window, c_window) = if passes {
                (60_000, 600_000)
            } else {
                (600_000, 60_000)
            };
            let mut a = service_group("a", &[]);
            a.services = vec![gated_for("a", &a_gate, a_window)];
            let mut c = service_group("c", &["a"]);
            c.services = vec![gated_for("c", &c_gate, c_window)];
            let mut engine = create_test_engine(vec![a, c, service_group("d", &["c"])]);
            engine.startup().await.unwrap();
            let booting = pump_until(&mut engine, |e| pid(e, "c").is_some()).await;
            assert!(booting);

            remove(&a_gate);
            save(&mut engine, "x.a").await;
            if passes {
                touch(&c_gate);
                tick(&mut engine, 30).await;
            } else {
                for _ in 0..5 {
                    engine
                        .check_services_at(Instant::now() + Duration::from_secs(120))
                        .await
                        .unwrap();
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }

            assert_eq!(group_status(&engine, "c"), GroupStatus::Running, "{passes}");
            assert_eq!(group_status(&engine, "d"), GroupStatus::Waiting, "{passes}");

            for _ in 0..200 {
                engine
                    .check_services_at(Instant::now() + Duration::from_secs(700))
                    .await
                    .unwrap();
                if group_status(&engine, "d") != GroupStatus::Waiting {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }

            let (c_status, d_started) = if passes {
                (GroupStatus::Ready, true)
            } else {
                (GroupStatus::Failed, false)
            };
            assert_eq!(group_status(&engine, "c"), c_status);
            tick(&mut engine, 5).await;
            assert_eq!(pid(&engine, "d").is_some(), d_started);

            engine.shutdown().await.unwrap();
        }
    }

    /// The first spawn of `c` is delayed past the restart of `a`, so it already follows it.
    /// Catches a second restart on top of that spawn.
    #[tokio::test]
    async fn a_first_spawn_after_the_dependencies_are_ready_settles_the_restart() {
        let mut c = service_group("c", &["a"]);
        c.services[0].delay = Some(zaz_config::HumanDuration::from_millis(600_000));
        let mut engine = create_test_engine(vec![service_group("a", &[]), c]);
        engine.startup().await.unwrap();
        assert!(pump_until(&mut engine, |e| e.groups["c"].services_started).await);

        save(&mut engine, "x.a").await;
        let back = pump_until(&mut engine, |e| all_ready(e, &["a"])).await;
        assert!(back);
        assert_eq!(pid(&engine, "c"), None);

        engine.advance_starts(Instant::now() + Duration::from_secs(900));
        let first = pid(&engine, "c");
        assert!(first.is_some());

        let respawns = count_respawns(&mut engine, "c", first, |e| {
            has_nothing_waiting(e, &["a", "c"])
        })
        .await;
        assert_eq!(respawns, 0);

        engine.shutdown().await.unwrap();
    }

    /// A crash inside the window of `b`'s restart holds `c` until the respawn passes. A crash
    /// after that pass holds no one.
    #[tokio::test]
    async fn a_crash_holds_dependents_only_until_the_restart_has_passed() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");
        touch(&gate);
        let mut engine = create_test_engine(vec![
            gated_group("b", &[], &gate),
            service_group("c", &["b"]),
        ]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["b", "c"]).await;

        let (first, old_c) = (pid(&engine, "b"), pid(&engine, "c"));
        remove(&gate);
        save(&mut engine, "x.b").await;
        let booting = pump_until(&mut engine, |e| {
            pid(e, "b").is_some() && pid(e, "b") != first
        })
        .await;
        assert!(booting);

        crash_and_see_it(&mut engine, "b").await;
        assert!(engine.restarting().holds("b"), "the crash is in the window");
        assert_eq!(pid(&engine, "c"), old_c);

        touch(&gate);
        let respawns = count_respawns(&mut engine, "c", old_c, |e| {
            has_nothing_waiting(e, &["b", "c"]) && pid(e, "c") != old_c
        })
        .await;
        assert_eq!(respawns, 1);

        remove(&gate);
        let new_c = pid(&engine, "c");
        for crash in 1..=2 {
            let respawned = pump_until(&mut engine, |e| pid(e, "b").is_some()).await;
            assert!(respawned, "crash {crash}");

            crash_and_see_it(&mut engine, "b").await;
            assert!(!engine.restarting().holds("b"), "crash {crash}");
            assert!(engine.groups["c"].restart.owed.is_none(), "crash {crash}");
            assert_eq!(pid(&engine, "c"), new_c, "crash {crash}");
        }

        touch(&gate);
        engine.shutdown().await.unwrap();
    }

    /// Kill the group's first service, and tick until the exit has been recorded.
    pub(in crate::engine) async fn crash_and_see_it(engine: &mut Engine, group: &str) {
        let killed = pid(engine, group);
        kill(killed);

        let seen = pump_until(engine, |e| pid(e, group) != killed).await;
        assert!(seen, "the exit of {group} was never seen");
    }

    /// Without a `ready_check` a respawn is ready at once, so a crash loop that follows it holds
    /// no group.
    #[tokio::test]
    async fn a_crash_loop_without_a_ready_check_holds_no_dependent() {
        let dir = TempDir::new().unwrap();
        let die = dir.path().join("die");
        let mut b = service_group("b", &[]);
        b.services[0].command = format!(
            "if [ -f '{}' ]; then exit 1; fi; exec sleep 30",
            die.display()
        );
        let mut engine = create_test_engine(vec![b, service_group("c", &["b"])]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["b", "c"]).await;

        let old = pid(&engine, "c");
        touch(&die);
        save(&mut engine, "x.b").await;

        let restarted =
            pump_until(&mut engine, |e| pid(e, "c").is_some() && pid(e, "c") != old).await;
        assert!(restarted);
        assert!(!engine.restarting().holds("b"));

        engine.shutdown().await.unwrap();
    }

    /// The change of `c` waited on a batch of `a` that a reload then drops. It still runs.
    #[tokio::test]
    async fn a_change_that_waited_on_a_dropped_batch_runs() {
        let dir = TempDir::new().unwrap();
        let trace = dir.path().join("trace");
        let mut a = service_group("a", &[]);
        let mut c = service_group("c", &["a"]);
        c.tasks = vec![recorder(&trace)];
        let mut engine = create_test_engine(vec![a.clone(), c.clone()]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "c"]).await;

        engine.stale_groups.insert("a".to_string());
        save(&mut engine, "x.a").await;
        save(&mut engine, "one.c").await;
        tick(&mut engine, 5).await;
        assert!(read_trace(&trace).is_empty(), "c waits on the held batch");

        a.patterns = vec!["*.other".to_string()];
        let evaluated = engine.evaluated.clone();
        engine
            .apply_prepared(Prepared {
                config: test_config(vec![a, c]),
                evaluated,
            })
            .await;
        engine.release_held().await;

        let ran = pump_until(&mut engine, |e| has_nothing_waiting(e, &["a", "c"])).await;
        assert!(ran);
        assert_eq!(read_trace(&trace).len(), 1);

        engine.shutdown().await.unwrap();
    }

    /// The restart's one run of a group without services settles it even when it fails.
    #[tokio::test]
    async fn a_failed_run_settles_the_restart_of_a_task_group() {
        let dir = TempDir::new().unwrap();
        let [fail, trace] = ["fail", "trace"].map(|n| dir.path().join(n));
        let command = format!(
            "echo run >> '{}'; test ! -f '{}'",
            trace.display(),
            fail.display()
        );
        let mut engine = create_test_engine(vec![
            service_group("a", &[]),
            task_group("c", &["a"], &command),
        ]);
        engine.startup().await.unwrap();
        let ran = pump_until(&mut engine, |e| group_status(e, "c") == GroupStatus::Ready).await;
        assert!(ran);

        touch(&fail);
        save(&mut engine, "x.a").await;
        let failed = pump_until(&mut engine, |e| group_status(e, "c") == GroupStatus::Failed).await;
        assert!(failed);
        tick(&mut engine, 10).await;

        assert_eq!(read_trace(&trace).len(), 2);
        assert!(engine.groups["c"].restart.owed.is_none());

        engine.shutdown().await.unwrap();
    }

    /// One save matches `a`, whose change waits for an environment refresh, and `c`.
    #[tokio::test]
    async fn a_save_that_is_partly_held_restarts_the_dependent_once() {
        let mut c = service_group("c", &["a"]);
        c.patterns = vec!["*.a".to_string()];
        let mut engine = create_test_engine(vec![service_group("a", &[]), c]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "c"]).await;

        let old = pid(&engine, "c");
        engine.stale_groups.insert("a".to_string());
        save(&mut engine, "x.a").await;
        tick(&mut engine, 5).await;
        assert_eq!(pid(&engine, "c"), old);

        engine.release_held().await;
        let respawns = count_respawns(&mut engine, "c", old, |e| {
            has_nothing_waiting(e, &["a", "c"]) && pid(e, "c") != old
        })
        .await;
        assert_eq!(respawns, 1);

        engine.shutdown().await.unwrap();
    }

    /// An apply that rebuilds the dependency leaves the owed restart in place.
    #[tokio::test]
    async fn an_owed_restart_survives_an_apply_that_rebuilds_the_dependency() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");
        touch(&gate);
        let mut a = gated_group("a", &[], &gate);
        let c = service_group("c", &["a"]);
        let mut engine = create_test_engine(vec![a.clone(), c.clone()]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "c"]).await;

        let old = pid(&engine, "c");
        remove(&gate);
        save(&mut engine, "x.a").await;

        a.services[0].command = "sleep 31".to_string();
        let evaluated = engine.evaluated.clone();
        engine
            .apply_prepared(Prepared {
                config: test_config(vec![a, c]),
                evaluated,
            })
            .await;
        tick(&mut engine, 5).await;
        assert_eq!(pid(&engine, "c"), old);
        assert!(engine.groups["c"].restart.owed.is_some());

        touch(&gate);
        let respawns = count_respawns(&mut engine, "c", old, |e| {
            has_nothing_waiting(e, &["a", "c"]) && pid(e, "c") != old
        })
        .await;
        assert_eq!(respawns, 1);

        engine.shutdown().await.unwrap();
    }

    /// A release records its work before anything awaits. Here the tick ends right after it, as
    /// one cut short by a request does, and the next tick still signals. Catches a debt cleared
    /// ahead of the signal.
    #[tokio::test]
    async fn an_owed_restart_survives_a_tick_cut_short_after_the_release() {
        let mut engine =
            create_test_engine(vec![service_group("a", &[]), service_group("c", &["a"])]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "c"]).await;

        engine.mark_dependents_owed("a", Stopping::NONE);
        assert!(engine.release_restarts(Stopping::NONE));
        assert!(!engine.groups["c"].services[0].has_stop_deadline());
        assert!(engine.groups["c"].restart.owed.is_some());

        engine.check_services().await.unwrap();
        assert!(engine.groups["c"].services[0].has_stop_deadline());

        engine.shutdown().await.unwrap();
    }

    /// One save restarts `a`, which has two services, and `b`. The log channel fills after the first
    /// signal, and the save is dropped at its first await, as a tick is when a request comes in.
    /// Catches a signal that waits for room in the log and takes the rest of the save with it.
    #[tokio::test]
    async fn a_save_signals_every_service_when_a_full_log_cuts_its_tick_short() {
        let mut a = service_group("a", &[]);
        a.services.push(svc("a2", "sleep 30"));
        let mut b = service_group("b", &[]);
        b.patterns = a.patterns.clone();
        for service in a.services.iter_mut().chain(&mut b.services) {
            service.stop_command = Some("true".to_string());
        }

        let mut engine = create_test_engine(vec![a, b]);
        engine.log_store = SharedLogStore::new(LogStore::with_capacity(1));
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "b"]).await;

        let finished = {
            let mut save = std::pin::pin!(save(&mut engine, "x.a"));
            std::future::poll_fn(|cx| std::task::Poll::Ready(save.as_mut().poll(cx).is_ready()))
                .await
        };
        tick(&mut engine, 3).await;

        let signalled =
            |group: &str, idx: usize| engine.groups[group].services[idx].has_stop_deadline();
        assert_eq!(
            [signalled("a", 0), signalled("a", 1), signalled("b", 0)],
            [true; 3],
            "the save finished in one poll: {finished}"
        );

        engine.shutdown().await.unwrap();
    }

    /// `zaz restart-group --all` during a wait leaves one restart of each group.
    #[tokio::test]
    async fn a_restart_of_every_group_during_a_wait_restarts_each_once() {
        let dir = TempDir::new().unwrap();
        let [gate, trace] = ["gate", "trace"].map(|n| dir.path().join(n));
        touch(&gate);
        let mut c = service_group("c", &["a"]);
        c.tasks = vec![recorder(&trace)];
        let mut engine = create_test_engine(vec![gated_group("a", &[], &gate), c]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "c"]).await;

        let old = pid(&engine, "c");
        remove(&gate);
        save(&mut engine, "x.a").await;
        save(&mut engine, "one.c").await;
        engine.restart_all().await.unwrap();
        tick(&mut engine, 5).await;

        touch(&gate);
        let respawns = count_respawns(&mut engine, "c", old, |e| {
            has_nothing_waiting(e, &["a", "c"]) && pid(e, "c") != old
        })
        .await;
        assert_eq!(respawns, 1);
        assert_eq!(read_trace(&trace).len(), 1);

        engine.shutdown().await.unwrap();
    }

    /// `a` restarts again while `c` runs its tasks for the first restart, and then fails. Those
    /// tasks pass and `c` is not signalled against the failed `a`. Catches a held action that goes
    /// out once the wait ends in a failure.
    #[tokio::test]
    async fn an_owed_restart_is_not_sent_to_a_dependency_that_failed_during_its_tasks() {
        let dir = TempDir::new().unwrap();
        let [gate, go, fail, trace] = ["gate", "go", "fail", "trace"].map(|n| dir.path().join(n));
        touch(&gate);
        touch(&go);

        let mut c = service_group("c", &["a"]);
        c.tasks = vec![TaskCommand::new("build", held_open(&trace, &go, &fail))];
        let mut engine = create_test_engine(vec![gated_group("a", &[], &gate), c]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "c"]).await;

        let old = pid(&engine, "c");
        remove(&go);
        save(&mut engine, "x.a").await;
        let building = pump_until(&mut engine, |e| e.running_tasks.contains("c:build")).await;
        assert!(building);

        remove(&gate);
        save(&mut engine, "y.a").await;
        expire(&mut engine, "a").await;
        touch(&go);
        assert!(engine.wait_for_tasks().await);
        tick(&mut engine, 10).await;

        assert_eq!(pid(&engine, "c"), old);
        assert!(!engine.groups["c"].services[0].has_stop_deadline());
        assert!(engine.groups["c"].restart.owed.is_some());

        touch(&gate);
        engine.restart_process("a", "a").await.unwrap();
        let replaced = pump_until(&mut engine, |e| {
            has_nothing_waiting(e, &["a", "c"]) && pid(e, "c") != old
        })
        .await;
        assert!(replaced);

        engine.shutdown().await.unwrap();
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Manual {
        Group,
        Service,
        Task,
    }

    /// A manual restart of `c`, of its service, or of its startup task restarts the service at
    /// once during the wait, with or without startup tasks. The waiting change and the owed
    /// restart still follow. Catches a manual restart that the waiting change holds back, or one
    /// that drops what waits.
    #[tokio::test]
    async fn a_manual_restart_during_the_wait_acts_at_once_and_keeps_what_waits() {
        for (manual, startup_task) in [
            (Manual::Group, false),
            (Manual::Service, false),
            (Manual::Group, true),
            (Manual::Service, true),
            (Manual::Task, true),
        ] {
            let case = format!("{manual:?} startup_task={startup_task}");
            let dir = TempDir::new().unwrap();
            let [gate, trace] = ["gate", "trace"].map(|n| dir.path().join(n));
            touch(&gate);
            let mut c = service_group("c", &["a"]);
            c.tasks = vec![recorder(&trace)];
            if startup_task {
                c.tasks.push(TaskCommand::new("build", "true"));
            }
            let mut engine = create_test_engine(vec![gated_group("a", &[], &gate), c]);
            engine.startup().await.unwrap();
            settle(&mut engine, &["a", "c"]).await;

            let first = pid(&engine, "c");
            remove(&gate);
            save(&mut engine, "x.a").await;
            save(&mut engine, "one.c").await;

            match manual {
                Manual::Group => engine.restart_group("c").await.unwrap(),
                Manual::Service => engine.restart_process("c", "c").await.unwrap(),
                Manual::Task => engine.restart_process("c", "build").await.unwrap(),
            }
            let back = pump_until(&mut engine, |e| {
                pid(e, "c").is_some() && pid(e, "c") != first
            })
            .await;
            assert!(back, "{case}");
            let second = pid(&engine, "c");
            assert!(read_trace(&trace).is_empty(), "{case}");
            assert!(
                engine.groups["c"].restart.waiting_change.is_some(),
                "{case}"
            );
            assert!(engine.groups["c"].restart.owed.is_some(), "{case}");

            touch(&gate);
            let followed = pump_until(&mut engine, |e| {
                has_nothing_waiting(e, &["a", "c"]) && pid(e, "c") != second
            })
            .await;
            assert!(followed, "{case}");
            assert_eq!(read_trace(&trace).len(), 1, "{case}");

            engine.shutdown().await.unwrap();
        }
    }

    pub(in crate::engine) async fn until_running(engine: &mut Engine, task: &str) {
        let running = pump_until(engine, |e| e.running_tasks.contains(task)).await;
        assert!(running, "{task} never ran: {:?}", engine.state().groups);
    }

    /// The rerun that an owed restart starts keeps its group short of `Ready`, so a failure of it
    /// restarts nothing behind. Catches a `Ready` held from the earlier run that settles while the
    /// rerun is in progress.
    #[tokio::test]
    async fn a_task_group_does_not_read_ready_while_its_owed_rerun_runs() {
        let dir = TempDir::new().unwrap();
        let [gate, go, fail, trace] = ["gate", "go", "fail", "trace"].map(|n| dir.path().join(n));
        touch(&gate);
        touch(&go);

        let c = task_group("c", &["a"], &held_open(&trace, &go, &fail));
        let mut engine = create_test_engine(vec![
            gated_group("a", &[], &gate),
            c,
            service_group("d", &["c"]),
        ]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "c", "d"]).await;

        let old = pid(&engine, "d");
        remove(&go);
        save(&mut engine, "x.c").await;
        until_running(&mut engine, "c:c-task").await;
        remove(&gate);
        save(&mut engine, "x.a").await;
        touch(&go);
        assert!(engine.wait_for_tasks().await);
        tick(&mut engine, 5).await;

        remove(&go);
        touch(&gate);
        until_running(&mut engine, "c:c-task").await;
        tick(&mut engine, 5).await;

        assert_ne!(group_status(&engine, "c"), GroupStatus::Ready);
        assert!(engine.groups["d"].restart.owed.is_none());
        assert_eq!(pid(&engine, "d"), old);

        touch(&fail);
        touch(&go);
        assert!(!engine.wait_for_tasks().await);
        tick(&mut engine, 10).await;

        assert_eq!(group_status(&engine, "c"), GroupStatus::Failed);
        assert!(engine.groups["d"].restart.owed.is_none());
        assert_eq!(pid(&engine, "d"), old);

        engine.shutdown().await.unwrap();
    }

    /// A service restarted by name while a task of its group runs does not settle the group.
    #[tokio::test]
    async fn a_direct_restart_does_not_make_a_group_ready_while_its_task_runs() {
        let dir = TempDir::new().unwrap();
        let [go, fail, trace] = ["go", "fail", "trace"].map(|n| dir.path().join(n));
        touch(&go);

        let mut c = service_group("c", &[]);
        c.tasks = vec![TaskCommand::new("build", held_open(&trace, &go, &fail))];
        let mut engine = create_test_engine(vec![c]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["c"]).await;

        let old = pid(&engine, "c");
        remove(&go);
        save(&mut engine, "x.c").await;
        until_running(&mut engine, "c:build").await;
        engine.restart_process("c", "c").await.unwrap();
        let back = pump_until(&mut engine, |e| pid(e, "c").is_some() && pid(e, "c") != old).await;
        assert!(back);
        tick(&mut engine, 5).await;

        assert_ne!(group_status(&engine, "c"), GroupStatus::Ready);

        touch(&go);
        settle(&mut engine, &["c"]).await;

        engine.shutdown().await.unwrap();
    }

    /// A reload of `a` while it restarts does not end the wait of `c`. Its change and its owed
    /// restart go out once the new `a` is ready. Catches a reload that frees the waiting change
    /// against a dependency that is still booting.
    #[tokio::test]
    async fn a_reload_of_a_restarting_dependency_does_not_end_the_wait() {
        for booting in [true, false] {
            let dir = TempDir::new().unwrap();
            let [gate, trace] = ["gate", "trace"].map(|n| dir.path().join(n));
            touch(&gate);
            let mut a = gated_group("a", &[], &gate);
            let mut c = service_group("c", &["a"]);
            c.tasks = vec![recorder(&trace)];
            let mut engine = create_test_engine(vec![a.clone(), c.clone()]);
            engine.startup().await.unwrap();
            settle(&mut engine, &["a", "c"]).await;

            let (old, old_a) = (pid(&engine, "c"), pid(&engine, "a"));
            remove(&gate);
            save(&mut engine, "x.a").await;
            save(&mut engine, "one.c").await;

            // The reload finds `a` either before its respawn or waiting on the check of the respawn.
            if booting {
                let respawned = pump_until(&mut engine, |e| {
                    pid(e, "a").is_some() && pid(e, "a") != old_a
                })
                .await;
                assert!(respawned);
                assert!(engine.groups["a"].pending_ready.is_some());
            } else {
                assert!(engine.groups["a"].pending_starts[0].is_some());
            }

            a.services[0].command = "sleep 31".to_string();
            let evaluated = engine.evaluated.clone();
            engine
                .apply_prepared(Prepared {
                    config: test_config(vec![a, c]),
                    evaluated,
                })
                .await;
            tick(&mut engine, 5).await;

            assert!(read_trace(&trace).is_empty(), "booting={booting}");
            assert!(engine.running_tasks.is_empty());
            assert_eq!(pid(&engine, "c"), old);
            assert!(engine.groups["c"].restart.owed.is_some());

            touch(&gate);
            let respawns = count_respawns(&mut engine, "c", old, |e| {
                has_nothing_waiting(e, &["a", "c"]) && pid(e, "c") != old
            })
            .await;
            assert_eq!(respawns, 1);
            assert_eq!(read_trace(&trace).len(), 1);

            engine.shutdown().await.unwrap();
        }
    }

    /// A reload that rebuilds the waiting group ends its wait, and the new build logs its own next
    /// wait. Catches a rebuilt group that takes over what was last said and stays silent.
    #[tokio::test]
    async fn a_rebuilt_group_logs_its_next_wait() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");
        touch(&gate);
        let a = gated_group("a", &[], &gate);
        let mut c = service_group("c", &["a"]);
        let mut engine = create_test_engine(vec![a.clone(), c.clone()]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "c"]).await;

        remove(&gate);
        save(&mut engine, "x.a").await;
        tick(&mut engine, 5).await;
        assert_eq!(logged(&mut engine, "c", "restart waits for 'a'"), 1);

        c.services[0].command = "sleep 31".to_string();
        let evaluated = engine.evaluated.clone();
        engine
            .apply_prepared(Prepared {
                config: test_config(vec![a, c]),
                evaluated,
            })
            .await;
        assert_eq!(group_status(&engine, "c"), GroupStatus::Waiting);
        assert!(engine.groups["c"].restart.owed.is_none());

        touch(&gate);
        settle(&mut engine, &["a", "c"]).await;

        remove(&gate);
        save(&mut engine, "x.a").await;
        tick(&mut engine, 5).await;
        assert_eq!(logged(&mut engine, "c", "restart waits for 'a'"), 2);

        touch(&gate);
        engine.shutdown().await.unwrap();
    }

    /// The debt of `c` names the dependency it waits for, not the first one listed.
    #[tokio::test]
    async fn an_owed_restart_names_the_dependency_it_waits_for() {
        for skipped in [false, true] {
            let dir = TempDir::new().unwrap();
            let gate = dir.path().join("gate");
            touch(&gate);
            let mut engine = create_test_engine(vec![
                service_group("x", &[]),
                gated_group("a", &[], &gate),
                service_group("c", &["x", "a"]),
            ]);
            engine.startup().await.unwrap();
            settle(&mut engine, &["x", "a", "c"]).await;

            remove(&gate);
            if skipped {
                engine.restart_all().await.unwrap();
                expire(&mut engine, "a").await;
                tick(&mut engine, 5).await;
                assert_eq!(group_status(&engine, "c"), GroupStatus::Skipped);
            } else {
                save(&mut engine, "x.a").await;
                engine.restart_process("c", "c").await.unwrap();
                assert_eq!(logged(&mut engine, "c", "restart waits for 'a'"), 1);
            }

            assert_eq!(
                engine.groups["c"].restart.owed.as_deref(),
                Some("a"),
                "skipped={skipped}"
            );

            touch(&gate);
            engine.shutdown().await.unwrap();
        }
    }

    fn status_wait(engine: &mut Engine, group: &str) -> Option<String> {
        engine.status_snapshot().groups[group].services[0]
            .restart_owed
            .clone()
    }

    /// `a` fails under a restart of every group, so `b`, `c`, and `d` are skipped in turn. Each
    /// names the dependency it waits for, and the group that failed, however far up it is.
    /// Catches a skipped dependency that is called failed, in the log or in status.
    #[tokio::test]
    async fn a_wait_on_a_skipped_dependency_names_the_group_that_failed() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");
        touch(&gate);
        let mut engine = create_test_engine(vec![
            gated_group("a", &[], &gate),
            service_group("b", &["a"]),
            service_group("c", &["b"]),
            service_group("d", &["c"]),
        ]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "b", "c", "d"]).await;

        remove(&gate);
        engine.restart_all().await.unwrap();
        expire(&mut engine, "a").await;
        tick(&mut engine, 5).await;

        for (group, wait) in [
            ("b", "waits for 'a', which failed"),
            ("c", "waits for 'b', which was skipped because 'a' failed"),
            ("d", "waits for 'c', which was skipped because 'a' failed"),
        ] {
            assert_eq!(group_status(&engine, group), GroupStatus::Skipped);
            assert_eq!(status_wait(&mut engine, group).as_deref(), Some(wait));
            assert_eq!(
                logged(&mut engine, group, &format!("restart {wait}")),
                1,
                "{group}"
            );
        }

        touch(&gate);
        engine.shutdown().await.unwrap();
    }

    /// `b` is skipped at startup and stays skipped after `a` recovers, so no failure is left to
    /// name. Catches a wait that blames a group which is `Ready`.
    #[tokio::test]
    async fn a_wait_on_a_skipped_dependency_names_no_group_that_recovered() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");
        let mut engine = create_test_engine(vec![
            gated_group("a", &[], &gate),
            service_group("b", &["a"]),
            service_group("x", &[]),
            service_group("c", &["b", "x"]),
        ]);
        engine.startup().await.unwrap();
        expire(&mut engine, "a").await;
        tick(&mut engine, 5).await;
        assert_eq!(group_status(&engine, "b"), GroupStatus::Skipped);

        engine.restart_group("c").await.unwrap();
        let running = pump_until(&mut engine, |e| pid(e, "c").is_some()).await;
        assert!(running);
        touch(&gate);
        engine.restart_process("a", "a").await.unwrap();
        settle(&mut engine, &["a", "x"]).await;
        assert_eq!(group_status(&engine, "b"), GroupStatus::Skipped);

        save(&mut engine, "y.x").await;
        settle(&mut engine, &["x"]).await;
        tick(&mut engine, 5).await;

        assert_eq!(
            status_wait(&mut engine, "c").as_deref(),
            Some("waits for 'b', which was skipped")
        );

        engine.shutdown().await.unwrap();
    }

    /// `c` times out on its boot while `a` runs tasks and has signalled nothing. No restart is
    /// owed, so the timeout fails `c` and skips `d`. Catches a `d` left waiting behind a failed
    /// group.
    #[tokio::test]
    async fn a_timeout_with_no_restart_owed_skips_the_dependents() {
        let dir = TempDir::new().unwrap();
        let [c_gate, go, fail, trace] = ["c", "go", "fail", "trace"].map(|n| dir.path().join(n));
        touch(&go);

        let mut a = service_group("a", &[]);
        a.tasks = vec![TaskCommand::new("build", held_open(&trace, &go, &fail))];
        let c = gated_group("c", &["a"], &c_gate);
        let mut engine = create_test_engine(vec![a, c, service_group("d", &["c"])]);
        engine.startup().await.unwrap();
        let booting = pump_until(&mut engine, |e| pid(e, "c").is_some()).await;
        assert!(booting);

        let old = pid(&engine, "c");
        remove(&go);
        save(&mut engine, "x.a").await;
        expire(&mut engine, "c").await;

        assert!(engine.groups["c"].restart.owed.is_none());
        assert_eq!(group_status(&engine, "d"), GroupStatus::Skipped);

        touch(&c_gate);
        touch(&go);
        let restarted = pump_until(&mut engine, |e| {
            has_nothing_waiting(e, &["a", "c"]) && pid(e, "c") != old
        })
        .await;
        assert!(restarted, "{:?}", engine.state().groups);
        assert_eq!(group_status(&engine, "d"), GroupStatus::Skipped);

        engine.shutdown().await.unwrap();
    }

    /// A restart of one task, after an owed restart has run the group's tasks, signals the service
    /// although the dependency has since failed, as a restart of the group does. Catches a run that
    /// keeps what an earlier run recorded and drops its signals.
    #[tokio::test]
    async fn a_task_restart_after_an_owed_run_signals_although_the_dependency_failed() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");
        touch(&gate);
        let mut c = service_group("c", &["a"]);
        c.tasks = vec![TaskCommand::new("build", "true")];
        let mut engine = create_test_engine(vec![gated_group("a", &[], &gate), c]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "c"]).await;

        let first = pid(&engine, "c");
        save(&mut engine, "x.a").await;
        let followed = pump_until(&mut engine, |e| {
            has_nothing_waiting(e, &["a", "c"]) && pid(e, "c") != first
        })
        .await;
        assert!(followed);

        let second = pid(&engine, "c");
        remove(&gate);
        save(&mut engine, "x.a").await;
        expire(&mut engine, "a").await;
        tick(&mut engine, 5).await;
        assert!(engine.groups["c"].restart.owed.is_some());

        engine.restart_process("c", "build").await.unwrap();
        assert!(engine.wait_for_tasks().await);
        let signalled = pump_until(&mut engine, |e| {
            pid(e, "c").is_some() && pid(e, "c") != second
        })
        .await;
        assert!(signalled, "the service of c was never signalled");
        assert!(engine.groups["c"].restart.owed.is_some());

        engine.shutdown().await.unwrap();
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum OtherDependency {
        ResolvesWhileFailed,
        ResolvesAfterRecovery,
        WaiterRebuiltWhileFailed,
    }

    /// `d` waits for `c` and for `x`. The boot of `c` times out while a task of `c` runs, and `c`
    /// reads failed all through that task. `d` still waits for `x`, and is skipped when `x`
    /// finishes. When `c` recovers first, `d` starts. A `d` that a reload rebuilds meanwhile is
    /// skipped at its gate. Catches a failed `c` that reads as restarting because its task runs.
    #[tokio::test]
    async fn a_failed_boot_reads_as_failed_to_a_waiter_while_a_task_runs() {
        for case in [
            OtherDependency::ResolvesWhileFailed,
            OtherDependency::ResolvesAfterRecovery,
            OtherDependency::WaiterRebuiltWhileFailed,
        ] {
            let dir = TempDir::new().unwrap();
            let [c_gate, c_go, x_go, fail, trace] =
                ["c", "c-go", "x-go", "fail", "trace"].map(|n| dir.path().join(n));
            touch(&c_go);

            let mut c = gated_group("c", &[], &c_gate);
            c.tasks = vec![TaskCommand::new("build", held_open(&trace, &c_go, &fail))];
            let x = task_group("x", &[], &held_open(&trace, &x_go, &fail));
            let mut d = service_group("d", &["c", "x"]);
            let mut engine = create_test_engine(vec![c.clone(), x.clone(), d.clone()]);
            engine.startup().await.unwrap();
            let booting = pump_until(&mut engine, |e| pid(e, "c").is_some()).await;
            assert!(booting, "{case:?}");

            let old = pid(&engine, "c");
            remove(&c_go);
            save(&mut engine, "x.c").await;
            until_running(&mut engine, "c:build").await;

            expire_service(&mut engine, "c").await;
            tick(&mut engine, 5).await;
            assert_eq!(group_status(&engine, "d"), GroupStatus::Waiting, "{case:?}");

            match case {
                OtherDependency::ResolvesWhileFailed => {
                    touch(&x_go);
                    let finished =
                        pump_until(&mut engine, |e| group_status(e, "x") == GroupStatus::Ready)
                            .await;
                    assert!(finished);
                    tick(&mut engine, 5).await;

                    assert!(engine.running_tasks.contains("c:build"));
                    assert_eq!(group_status(&engine, "c"), GroupStatus::Failed);
                    assert_eq!(group_status(&engine, "d"), GroupStatus::Skipped, "{case:?}");
                }
                OtherDependency::ResolvesAfterRecovery => {
                    touch(&c_gate);
                    touch(&c_go);
                    let recovered = pump_until(&mut engine, |e| {
                        pid(e, "c") != old && group_status(e, "c") == GroupStatus::Ready
                    })
                    .await;
                    assert!(recovered, "{:?}", engine.state().groups);
                    assert_eq!(group_status(&engine, "d"), GroupStatus::Waiting);

                    touch(&x_go);
                    let started =
                        pump_until(&mut engine, |e| group_status(e, "d") == GroupStatus::Ready)
                            .await;
                    assert!(started, "{:?}", engine.state().groups);
                }
                OtherDependency::WaiterRebuiltWhileFailed => {
                    d.services[0].command = "sleep 31".to_string();
                    let evaluated = engine.evaluated.clone();
                    engine
                        .apply_prepared(Prepared {
                            config: test_config(vec![c, x, d]),
                            evaluated,
                        })
                        .await;

                    assert!(engine.running_tasks.contains("c:build"));
                    assert_eq!(group_status(&engine, "d"), GroupStatus::Skipped, "{case:?}");
                }
            }

            engine.shutdown().await.unwrap();
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum LaterRun {
        TaskRestart,
        QueuedRerun,
    }

    /// A crash respawn of a `Ready` `c` times out, which fails the group. A save then runs the
    /// task of `c`, which replaces that failure. The run fails too, and `c` reads `Failed` while
    /// another run of the task is in progress. `d` waits for that run, and starts once it passes.
    /// Catches a task failure that reads as a failed boot because a service of the group still
    /// reads `Failed`.
    #[tokio::test]
    async fn a_failed_task_run_beside_a_timed_out_respawn_is_not_a_failed_boot() {
        for case in [LaterRun::TaskRestart, LaterRun::QueuedRerun] {
            let dir = TempDir::new().unwrap();
            let [c_gate, c_go, x_go, fail, never, trace] =
                ["c", "c-go", "x-go", "fail", "never", "trace"].map(|n| dir.path().join(n));
            touch(&c_gate);
            touch(&c_go);

            // Each run of the task takes the file that lets it go, so the next one is held.
            let build = format!(
                "while [ -d '{}' ] && [ ! -f '{go}' ]; do sleep 0.02; done; rm -f '{go}'; \
                 test ! -f '{}'",
                dir.path().display(),
                fail.display(),
                go = c_go.display(),
            );
            let mut c = gated_group("c", &[], &c_gate);
            c.tasks = vec![TaskCommand::new("build", build)];
            let x = task_group("x", &[], &held_open(&trace, &x_go, &never));
            let mut engine = create_test_engine(vec![c, x, service_group("d", &["c", "x"])]);
            engine.startup().await.unwrap();
            let up = pump_until(&mut engine, |e| group_status(e, "c") == GroupStatus::Ready).await;
            assert!(up, "{case:?}");

            remove(&c_gate);
            crash_and_see_it(&mut engine, "c").await;
            let back = pump_until(&mut engine, |e| pid(e, "c").is_some()).await;
            assert!(back, "{case:?}");
            expire_service(&mut engine, "c").await;
            tick(&mut engine, 5).await;
            assert_eq!(group_status(&engine, "c"), GroupStatus::Failed, "{case:?}");

            touch(&fail);
            save(&mut engine, "x.c").await;
            until_running(&mut engine, "c:build").await;
            if case == LaterRun::QueuedRerun {
                save(&mut engine, "x.c").await;
            }
            touch(&c_go);
            let failed =
                pump_until(&mut engine, |e| group_status(e, "c") == GroupStatus::Failed).await;
            assert!(failed, "{case:?}");
            if case == LaterRun::TaskRestart {
                engine.restart_process("c", "build").await.unwrap();
            }
            until_running(&mut engine, "c:build").await;

            touch(&x_go);
            let finished =
                pump_until(&mut engine, |e| group_status(e, "x") == GroupStatus::Ready).await;
            assert!(finished, "{case:?}");
            tick(&mut engine, 5).await;
            assert!(engine.running_tasks.contains("c:build"), "{case:?}");
            assert_eq!(group_status(&engine, "d"), GroupStatus::Waiting, "{case:?}");

            remove(&fail);
            touch(&c_gate);
            touch(&c_go);
            let started =
                pump_until(&mut engine, |e| group_status(e, "d") == GroupStatus::Ready).await;
            assert!(started, "{case:?}: {:?}", engine.state().groups);

            engine.shutdown().await.unwrap();
        }
    }

    /// A restart of the service that failed the boot of `c` replaces that failure. A failed task
    /// run has `c` read `Failed` all through the new window, and `d` still waits the window out.
    /// Catches a failed boot that stays on record past the next start.
    #[tokio::test]
    async fn a_new_start_of_the_service_replaces_a_failed_boot() {
        let dir = TempDir::new().unwrap();
        let [c_gate, x_go, fail, never, trace] =
            ["c", "x-go", "fail", "never", "trace"].map(|n| dir.path().join(n));
        let x = task_group("x", &[], &held_open(&trace, &x_go, &never));
        let mut c = gated_group("c", &[], &c_gate);
        c.tasks = vec![TaskCommand::new(
            "build",
            format!("test ! -f '{}'", fail.display()),
        )];
        let mut engine = create_test_engine(vec![c, x, service_group("d", &["c", "x"])]);
        engine.startup().await.unwrap();
        let booting = pump_until(&mut engine, |e| pid(e, "c").is_some()).await;
        assert!(booting);
        expire_service(&mut engine, "c").await;
        tick(&mut engine, 5).await;
        touch(&fail);
        engine.restart_process("c", "build").await.unwrap();
        let ran = pump_until(&mut engine, |e| !e.running_tasks.contains("c:build")).await;
        assert!(ran);

        let old = pid(&engine, "c");
        engine.restart_process("c", "c").await.unwrap();
        let back = pump_until(&mut engine, |e| pid(e, "c").is_some() && pid(e, "c") != old).await;
        assert!(back);
        touch(&x_go);
        let finished =
            pump_until(&mut engine, |e| group_status(e, "x") == GroupStatus::Ready).await;
        assert!(finished);
        tick(&mut engine, 5).await;
        assert_eq!(group_status(&engine, "c"), GroupStatus::Failed);
        assert_eq!(group_status(&engine, "d"), GroupStatus::Waiting);

        // The window passes, and the failed task run then settles the group.
        touch(&c_gate);
        let skipped = pump_until(&mut engine, |e| {
            group_status(e, "d") == GroupStatus::Skipped
        })
        .await;
        assert!(skipped, "{:?}", engine.state().groups);

        engine.shutdown().await.unwrap();
    }

    /// `c` was `Ready` when its service crashed, and the respawn never passes its check. The
    /// timeout fails `c` as a first boot's does. `d` already runs and is left alone. Catches a
    /// group that reads `Ready` while its service has failed.
    #[tokio::test]
    async fn a_timeout_on_a_crash_respawn_fails_a_ready_group() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");
        touch(&gate);
        let mut engine = create_test_engine(vec![
            gated_group("c", &[], &gate),
            service_group("d", &["c"]),
        ]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["c", "d"]).await;
        let old_d = pid(&engine, "d");

        remove(&gate);
        crash_and_see_it(&mut engine, "c").await;
        let respawned = pump_until(&mut engine, |e| pid(e, "c").is_some()).await;
        assert!(respawned);
        assert_eq!(group_status(&engine, "c"), GroupStatus::Ready);
        expire_service(&mut engine, "c").await;
        tick(&mut engine, 5).await;

        assert_eq!(group_status(&engine, "c"), GroupStatus::Failed);
        assert_eq!(engine.standing_of("c"), Standing::Blocked);
        assert_eq!(group_status(&engine, "d"), GroupStatus::Ready);
        assert_eq!(pid(&engine, "d"), old_d);

        // A later respawn that passes brings the group back.
        touch(&gate);
        crash_and_see_it(&mut engine, "c").await;
        settle(&mut engine, &["c", "d"]).await;
        assert_eq!(pid(&engine, "d"), old_d);

        engine.shutdown().await.unwrap();
    }

    /// `c` failed its boot, and its process then crashes. The respawn passes its check, so `c` is
    /// `Ready` and releases `d`, which still waits for the slow `x`. Catches a respawn that leaves
    /// a failed group `Running` with nothing to settle it.
    #[tokio::test]
    async fn a_crash_respawn_that_passes_recovers_a_failed_group() {
        let dir = TempDir::new().unwrap();
        let [gate, go, fail, trace] = ["gate", "go", "fail", "trace"].map(|n| dir.path().join(n));
        let mut engine = create_test_engine(vec![
            gated_group("c", &[], &gate),
            task_group("x", &[], &held_open(&trace, &go, &fail)),
            service_group("d", &["c", "x"]),
        ]);
        engine.startup().await.unwrap();
        let booting = pump_until(&mut engine, |e| pid(e, "c").is_some()).await;
        assert!(booting);
        expire_service(&mut engine, "c").await;
        tick(&mut engine, 5).await;
        assert_eq!(group_status(&engine, "c"), GroupStatus::Failed);
        assert_eq!(group_status(&engine, "d"), GroupStatus::Waiting);

        touch(&gate);
        crash_and_see_it(&mut engine, "c").await;
        let respawned = pump_until(&mut engine, |e| {
            pid(e, "c").is_some()
                && e.groups["c"].state.services[0].status == ProcessStatus::Running
        })
        .await;
        assert!(respawned);
        tick(&mut engine, 5).await;
        assert_eq!(group_status(&engine, "c"), GroupStatus::Ready);

        touch(&go);
        settle(&mut engine, &["c", "x", "d"]).await;

        engine.shutdown().await.unwrap();
    }

    /// A `zaz restart-group --all` leaves `b` behind `a`, with its old service still running. That
    /// service crashes, and `b` still waits for `a`, whether the respawn passes its check or times
    /// out. It restarts once `a` is `Ready`. Catches a crash that takes a group out of its wait.
    #[tokio::test]
    async fn a_crash_respawn_leaves_a_waiting_group_waiting() {
        let dir = TempDir::new().unwrap();
        let [a_gate, b_gate] = ["a", "b"].map(|n| dir.path().join(n));
        touch(&a_gate);
        touch(&b_gate);
        let mut b = gated_group("b", &["a"], &b_gate);
        b.services = vec![gated_for("b", &b_gate, 300)];
        let mut engine = create_test_engine(vec![gated_group("a", &[], &a_gate), b]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "b"]).await;

        remove(&a_gate);
        engine.restart_all().await.unwrap();
        assert_eq!(group_status(&engine, "b"), GroupStatus::Waiting);

        crash_and_see_it(&mut engine, "b").await;
        let respawned = pump_until(&mut engine, |e| {
            pid(e, "b").is_some()
                && e.groups["b"].state.services[0].status == ProcessStatus::Running
        })
        .await;
        assert!(respawned);
        tick(&mut engine, 5).await;
        assert_eq!(group_status(&engine, "b"), GroupStatus::Waiting);

        // The next respawn never passes. Its window is short, so `a` is still booting.
        remove(&b_gate);
        crash_and_see_it(&mut engine, "b").await;
        let gave_up = pump_until(&mut engine, |e| {
            e.groups["b"].state.services[0].status == ProcessStatus::Failed
        })
        .await;
        assert!(gave_up);
        tick(&mut engine, 5).await;
        assert_eq!(group_status(&engine, "b"), GroupStatus::Waiting);

        touch(&b_gate);
        let crashed = pid(&engine, "b");
        touch(&a_gate);
        let restarted = pump_until(&mut engine, |e| {
            has_nothing_waiting(e, &["a", "b"]) && pid(e, "b").is_some() && pid(e, "b") != crashed
        })
        .await;
        assert!(restarted, "{:?}", engine.state().groups);

        engine.shutdown().await.unwrap();
    }

    /// `b` was skipped behind `a`, and its old service crashes. The respawn passes its check, so
    /// `b` settles. It still owes the restart that waits for `a`. Catches a skipped group that a
    /// crash leaves `Running` for good, or that forgets its restart.
    #[tokio::test]
    async fn a_crash_respawn_settles_a_skipped_group_and_keeps_its_restart() {
        let dir = TempDir::new().unwrap();
        let [a_gate, b_gate] = ["a", "b"].map(|n| dir.path().join(n));
        touch(&a_gate);
        touch(&b_gate);
        let mut engine = create_test_engine(vec![
            gated_group("a", &[], &a_gate),
            gated_group("b", &["a"], &b_gate),
        ]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "b"]).await;

        remove(&a_gate);
        engine.restart_all().await.unwrap();
        expire(&mut engine, "a").await;
        tick(&mut engine, 5).await;
        assert_eq!(group_status(&engine, "b"), GroupStatus::Skipped);

        crash_and_see_it(&mut engine, "b").await;
        let ready = pump_until(&mut engine, |e| {
            group_status(e, "b") == GroupStatus::Ready && pid(e, "b").is_some()
        })
        .await;
        assert!(ready, "{:?}", engine.state().groups);
        assert!(engine.groups["b"].restart.owed.is_some());

        engine.shutdown().await.unwrap();
    }

    /// Read the clock two minutes ahead until the boot of the group's service has timed out.
    pub(in crate::engine) async fn expire_service(engine: &mut Engine, group: &str) {
        for _ in 0..200 {
            if engine.groups[group].state.services[0].status == ProcessStatus::Failed {
                return;
            }

            engine
                .check_services_at(Instant::now() + Duration::from_secs(120))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        panic!("the boot of {group} never timed out");
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum HeldTask {
        PassesAfterTimeout,
        FailsAfterTimeout,
        FailsAfterPass,
    }

    /// `c` answers its boot while a task of its own runs, and no restart is owed. The task holds a
    /// pass, and a failed run then clears it. It does not hold a timeout, so `c` reads `Failed` and
    /// `d` is skipped at once. A later pass of the task restarts the service with a window of its
    /// own, and a later failure leaves `c` `Failed`. Catches a running task that keeps a timed out
    /// `c` `Running` and `d` `Waiting`.
    #[tokio::test]
    async fn a_running_task_holds_a_boot_pass_and_not_a_timeout() {
        for case in [
            HeldTask::PassesAfterTimeout,
            HeldTask::FailsAfterTimeout,
            HeldTask::FailsAfterPass,
        ] {
            let dir = TempDir::new().unwrap();
            let [c_gate, go, fail, trace] =
                ["c", "go", "fail", "trace"].map(|n| dir.path().join(n));
            touch(&go);

            let mut c = gated_group("c", &[], &c_gate);
            c.tasks = vec![TaskCommand::new("build", held_open(&trace, &go, &fail))];
            let mut engine = create_test_engine(vec![c, service_group("d", &["c"])]);
            engine.startup().await.unwrap();
            let booting = pump_until(&mut engine, |e| pid(e, "c").is_some()).await;
            assert!(booting, "{case:?}");

            let old = pid(&engine, "c");
            remove(&go);
            save(&mut engine, "x.c").await;
            until_running(&mut engine, "c:build").await;

            if case == HeldTask::FailsAfterPass {
                touch(&c_gate);
                let up = pump_until(&mut engine, |e| {
                    e.groups["c"].state.services[0].status == ProcessStatus::Running
                })
                .await;
                assert!(up);
                tick(&mut engine, 5).await;
                assert_eq!(group_status(&engine, "c"), GroupStatus::Running);
                assert_eq!(group_status(&engine, "d"), GroupStatus::Waiting);
            } else {
                expire_service(&mut engine, "c").await;
                tick(&mut engine, 5).await;
                assert!(engine.running_tasks.contains("c:build"), "{case:?}");
                assert_eq!(group_status(&engine, "c"), GroupStatus::Failed, "{case:?}");
                assert_eq!(group_status(&engine, "d"), GroupStatus::Skipped, "{case:?}");
            }

            if case != HeldTask::PassesAfterTimeout {
                touch(&fail);
            }
            touch(&go);
            engine.wait_for_tasks().await;

            if case == HeldTask::PassesAfterTimeout {
                let back =
                    pump_until(&mut engine, |e| pid(e, "c").is_some() && pid(e, "c") != old).await;
                assert!(back, "{:?}", engine.state().groups);
                assert_eq!(group_status(&engine, "c"), GroupStatus::Running);

                touch(&c_gate);
                let up =
                    pump_until(&mut engine, |e| group_status(e, "c") == GroupStatus::Ready).await;
                assert!(up, "{:?}", engine.state().groups);
            } else {
                tick(&mut engine, 10).await;
                assert_eq!(group_status(&engine, "c"), GroupStatus::Failed, "{case:?}");
                assert_eq!(pid(&engine, "c"), old, "{case:?}");
            }
            assert_eq!(group_status(&engine, "d"), GroupStatus::Skipped, "{case:?}");

            engine.shutdown().await.unwrap();
        }
    }

    /// The settlement after a service action fails a group whose service could not come up,
    /// although a task of it still runs. Catches a failure held for the task.
    #[tokio::test]
    async fn a_service_action_does_not_hold_a_failure_for_a_running_task() {
        let mut engine =
            create_test_engine(vec![service_group("c", &[]), service_group("d", &["c"])]);
        engine.mark_waiting("d");
        engine.running_tasks.insert("c:build".to_string());
        engine.groups.get_mut("c").unwrap().state.services[0].status = ProcessStatus::Failed;

        engine.settle_or_hold("c", false, Stopping::NONE).await;

        assert_eq!(group_status(&engine, "c"), GroupStatus::Failed);
        assert_eq!(group_status(&engine, "d"), GroupStatus::Skipped);
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum DelayedBoot {
        PassesAndDependencyFails,
        TimesOutAndDependencyFails,
        TimesOutAndRespawnPasses,
        TimesOutAndRespawnTimesOut,
    }

    /// A passed run of `c` has queued its restart, which the wait on `a` delays. The old boot of
    /// `c` passes or times out meanwhile and settles nothing. When `a` fails, that result settles
    /// `c`, and the queued restart still goes out: `d` starts once the restart is up after a pass,
    /// and stays skipped after a timeout. When `a` comes back after a timeout, the restart goes out
    /// and its respawn has a window of its own, which can pass or time out. Catches a delayed
    /// restart that does not hold a boot result, or a held result that is lost.
    #[tokio::test]
    async fn a_delayed_restart_of_its_own_holds_a_boot_pass_and_a_timeout() {
        for case in [
            DelayedBoot::PassesAndDependencyFails,
            DelayedBoot::TimesOutAndDependencyFails,
            DelayedBoot::TimesOutAndRespawnPasses,
            DelayedBoot::TimesOutAndRespawnTimesOut,
        ] {
            let passes = case == DelayedBoot::PassesAndDependencyFails;
            let a_fails = matches!(
                case,
                DelayedBoot::PassesAndDependencyFails | DelayedBoot::TimesOutAndDependencyFails
            );
            let dir = TempDir::new().unwrap();
            let [c_gate, a_go, a_fail, c_go, c_fail, trace] =
                ["c", "a-go", "a-fail", "c-go", "c-fail", "trace"].map(|n| dir.path().join(n));
            touch(&a_go);
            touch(&c_go);

            let mut a = service_group("a", &[]);
            a.tasks = vec![TaskCommand::new("build", held_open(&trace, &a_go, &a_fail))];
            let mut c = gated_group("c", &["a"], &c_gate);
            c.tasks = vec![TaskCommand::new("build", held_open(&trace, &c_go, &c_fail))];
            let mut engine = create_test_engine(vec![a, c, service_group("d", &["c"])]);
            engine.startup().await.unwrap();
            let booting = pump_until(&mut engine, |e| pid(e, "c").is_some()).await;
            assert!(booting, "{case:?}");

            let old = pid(&engine, "c");
            remove(&c_go);
            save(&mut engine, "x.c").await;
            until_running(&mut engine, "c:build").await;
            remove(&a_go);
            save(&mut engine, "x.a").await;
            touch(&c_go);
            let queued = pump_until(&mut engine, |e| {
                e.owed_service_actions.iter().any(|owed| owed.group == "c")
            })
            .await;
            assert!(queued, "{case:?}");

            // Each result is waited for, so it has arrived before `a` fails or comes back.
            if passes {
                touch(&c_gate);
                let up = pump_until(&mut engine, |e| {
                    e.groups["c"].state.services[0].status == ProcessStatus::Running
                })
                .await;
                assert!(up, "{case:?}");
            } else {
                expire_service(&mut engine, "c").await;
            }
            tick(&mut engine, 5).await;

            assert_eq!(group_status(&engine, "c"), GroupStatus::Running, "{case:?}");
            assert_eq!(group_status(&engine, "d"), GroupStatus::Waiting, "{case:?}");
            assert_eq!(pid(&engine, "c"), old, "{case:?}");

            // With the check shut again, only the held result can settle `c`.
            if passes {
                remove(&c_gate);
            }

            if a_fails {
                touch(&a_fail);
            }
            touch(&a_go);
            let a_status = if a_fails {
                GroupStatus::Failed
            } else {
                GroupStatus::Ready
            };
            let restarted = pump_until(&mut engine, |e| {
                pid(e, "c").is_some() && pid(e, "c") != old && group_status(e, "a") == a_status
            })
            .await;
            assert!(restarted, "{case:?}: {:?}", engine.state().groups);

            // The delayed restart is under way, so a first start of `d` waits for it as any does.
            let (c_status, d_status) = match case {
                DelayedBoot::PassesAndDependencyFails => (GroupStatus::Ready, GroupStatus::Waiting),
                DelayedBoot::TimesOutAndDependencyFails => {
                    (GroupStatus::Running, GroupStatus::Skipped)
                }
                _ => (GroupStatus::Running, GroupStatus::Waiting),
            };
            assert_eq!(group_status(&engine, "c"), c_status, "{case:?}");
            assert_eq!(group_status(&engine, "d"), d_status, "{case:?}");

            if case == DelayedBoot::TimesOutAndRespawnTimesOut {
                let status = engine.groups["c"].state.services[0].status;
                assert_ne!(status, ProcessStatus::Failed, "{case:?}");
                expire_service(&mut engine, "c").await;
                tick(&mut engine, 5).await;
                assert_eq!(group_status(&engine, "c"), GroupStatus::Failed, "{case:?}");
                assert_eq!(group_status(&engine, "d"), GroupStatus::Skipped, "{case:?}");
            } else {
                touch(&c_gate);
                let up =
                    pump_until(&mut engine, |e| group_status(e, "c") == GroupStatus::Ready).await;
                assert!(up, "{case:?}: {:?}", engine.state().groups);

                if case == DelayedBoot::TimesOutAndDependencyFails {
                    assert_eq!(group_status(&engine, "d"), GroupStatus::Skipped, "{case:?}");
                } else {
                    let started =
                        pump_until(&mut engine, |e| group_status(e, "d") == GroupStatus::Ready)
                            .await;
                    assert!(started, "{case:?}: {:?}", engine.state().groups);
                }
            }

            engine.shutdown().await.unwrap();
        }
    }

    /// A group that reads `Failed` from a run before the trigger, with its service still running,
    /// is restarted and still reads `Failed`.
    #[tokio::test]
    async fn a_dependent_that_failed_before_the_trigger_is_restarted() {
        let dir = TempDir::new().unwrap();
        let fail = dir.path().join("fail");
        let mut c = service_group("c", &["a"]);
        c.tasks = vec![TaskCommand::new(
            "build",
            format!("test ! -f '{}'", fail.display()),
        )];
        let mut engine = create_test_engine(vec![service_group("a", &[]), c]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "c"]).await;

        let old = pid(&engine, "c");
        touch(&fail);
        save(&mut engine, "x.c").await;
        assert!(!engine.wait_for_tasks().await);
        tick(&mut engine, 5).await;
        assert_eq!(group_status(&engine, "c"), GroupStatus::Failed);
        assert_eq!(pid(&engine, "c"), old);

        save(&mut engine, "x.a").await;
        let restarted = pump_until(&mut engine, |e| {
            has_nothing_waiting_but_failed(e, "c") && pid(e, "c").is_some() && pid(e, "c") != old
        })
        .await;
        assert!(restarted, "{:?}", engine.state().groups);
        tick(&mut engine, 5).await;
        assert_eq!(group_status(&engine, "c"), GroupStatus::Failed);

        engine.shutdown().await.unwrap();
    }

    fn has_nothing_waiting_but_failed(engine: &Engine, group: &str) -> bool {
        let group = &engine.groups[group];

        group.restart.owed.is_none() && group.pending_starts.iter().all(Option::is_none)
    }

    /// The respawn that follows a held timeout has a readiness window of its own, and a timeout
    /// there fails the group.
    #[tokio::test]
    async fn the_respawn_after_a_held_timeout_can_time_out_itself() {
        let dir = TempDir::new().unwrap();
        let [a_gate, c_gate] = ["a", "c"].map(|n| dir.path().join(n));
        touch(&a_gate);

        let mut a = service_group("a", &[]);
        a.services = vec![gated_for("a", &a_gate, 3_600_000)];
        let c = gated_group("c", &["a"], &c_gate);
        let mut engine = create_test_engine(vec![a, c, service_group("d", &["c"])]);
        engine.startup().await.unwrap();
        let booting = pump_until(&mut engine, |e| pid(e, "c").is_some()).await;
        assert!(booting);

        let old = pid(&engine, "c");
        remove(&a_gate);
        save(&mut engine, "x.a").await;
        for _ in 0..5 {
            at_offset(&mut engine, 120).await;
        }
        assert_eq!(group_status(&engine, "c"), GroupStatus::Running);

        // Every later reading stays ahead of the one before, so the probes keep being due.
        touch(&a_gate);
        for _ in 0..200 {
            at_offset(&mut engine, 200).await;
            if pid(&engine, "c").is_some() && pid(&engine, "c") != old {
                break;
            }
        }
        assert_ne!(pid(&engine, "c"), old);
        assert_eq!(group_status(&engine, "c"), GroupStatus::Running);
        assert_eq!(group_status(&engine, "d"), GroupStatus::Waiting);

        for _ in 0..200 {
            at_offset(&mut engine, 1_000).await;
            if group_status(&engine, "c") == GroupStatus::Failed {
                break;
            }
        }
        assert_eq!(group_status(&engine, "c"), GroupStatus::Failed);
        assert_eq!(group_status(&engine, "d"), GroupStatus::Skipped);

        engine.shutdown().await.unwrap();
    }

    /// One pass of the daemon loop's two steps, with the clock read `secs` ahead.
    async fn at_offset(engine: &mut Engine, secs: u64) {
        engine
            .check_services_at(Instant::now() + Duration::from_secs(secs))
            .await
            .unwrap();
        engine.process_task_completions().await;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
