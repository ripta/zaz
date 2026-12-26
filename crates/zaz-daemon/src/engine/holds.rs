//! Restarts that wait for a service to become ready.
//!
//! A service whose readiness window is open may set a hold. A restart that no user asked for by
//! name is then recorded here in place of a signal, and goes out once the hold ends. Each cause is
//! recorded for itself, since a task run, an exit, and a direct restart settle only the restart
//! that no dependency caused.
//!
//! A record lasts past the signal, until a spawn answers it. A release records its work
//! as an owed service action before anything awaits.
//!
//! The same per-service record carries two marks that no engine decision reads. One is for status,
//! and one is for the log.

use super::*;

/// What a hold keeps back for one service.
#[derive(Debug, Clone, Default)]
pub(super) struct Hold {
    /// A restart that no dependency caused is owed.
    pub(super) save: bool,

    /// A dependency's restart is owed. It names that dependency.
    pub(super) dependency: Option<String>,

    /// What the held restart that no dependency caused is for. It goes with `save`.
    pub(super) trigger: Option<TriggerKind>,

    /// When the first signal was withheld from the process that runs now. A duration counts from
    /// here, and only the next spawn resets it.
    pub(super) since: Option<Instant>,

    /// The owed restart restarts the groups behind this one too.
    pub(super) cascade: bool,

    /// A task run that is in progress took the place of a restart this hold withheld. It lasts
    /// until that run ends or a newer plan of the group's own takes over. A spawn of the service
    /// leaves it, since the run's pass restarts the service again.
    pub(super) replaced: bool,

    /// A passing run gave `save` back, and no plan has met it since. The next plan logs as if no
    /// save were owed.
    pub(super) restored: bool,

    /// A plan settled a dependency's restart, and this service has yet to spawn for it. Only status
    /// reads it, since the group owes nothing by then, whether or not the service holds.
    pub(super) on_its_way: bool,
}

impl Hold {
    /// Whether a restart is owed.
    pub(super) fn is_owed(&self) -> bool {
        self.save || self.dependency.is_some()
    }
}

/// Whether any service of the group is owed a restart that no dependency caused.
pub(super) fn owes_save(group: &ManagedGroup) -> bool {
    group.holds.iter().any(|hold| hold.save)
}

/// Whether any service of the group is owed a restart that a dependency caused.
pub(super) fn owes_dependency(group: &ManagedGroup) -> bool {
    group.holds.iter().any(|hold| hold.dependency.is_some())
}

/// Whether a task run took the place of a held restart of the group.
pub(super) fn took_held_place(group: &ManagedGroup) -> bool {
    group.holds.iter().any(|hold| hold.replaced)
}

/// Whether a service of the group that sets a hold failed, so its restart may still be owed.
pub(super) fn holding_service_failed(group: &ManagedGroup) -> bool {
    group
        .services
        .iter()
        .zip(&group.state.services)
        .any(|(service, process)| {
            process.status == ProcessStatus::Failed && sets_hold(service.restart_hold())
        })
}

fn sets_hold(hold: &RestartHold) -> bool {
    matches!(hold, RestartHold::UntilReady | RestartHold::AtMost(_))
}

/// Whether a signal to the service is withheld as of `now`.
///
/// Only a service whose readiness window is open is covered. One that was signalled already may
/// still read `Starting`, and its window is closed.
pub(super) fn holds_restart(group: &mut ManagedGroup, idx: usize, now: Instant) -> bool {
    let service = &mut group.services[idx];

    if !service.is_running() || !service.awaiting_readiness() {
        return false;
    }

    match service.restart_hold() {
        RestartHold::UntilReady => true,
        RestartHold::AtMost(limit) => group.holds[idx]
            .since
            .map_or(true, |since| now.saturating_duration_since(since) < *limit),
        RestartHold::Off | RestartHold::Invalid(_) => false,
    }
}

/// Why a hold that withheld a signal from the service has ended.
pub(super) fn why_hold_ended(group: &ManagedGroup, idx: usize) -> String {
    let service = &group.services[idx];

    match service.restart_hold() {
        RestartHold::AtMost(limit) if service.awaiting_readiness() => {
            format!("held for {}s", limit.as_secs_f64())
        }
        _ if group.state.services[idx].status == ProcessStatus::Running => {
            "the service is ready".to_string()
        }
        _ => "the service did not become ready".to_string(),
    }
}

/// The line that says a restart is now held.
pub(super) fn held_line(hold: &RestartHold) -> String {
    match hold {
        RestartHold::AtMost(limit) => {
            format!(
                "restart held until ready, for at most {}s",
                limit.as_secs_f64()
            )
        }
        _ => "restart held until ready".to_string(),
    }
}

impl Engine {
    /// Send each owed restart whose hold has ended, as of `now`.
    ///
    /// The signals are queued as an owed service action, so a tick cut short while they go out
    /// loses none of them. A record stays until its spawn, and a queued action that something
    /// drops is queued again here.
    pub(super) fn release_held_restarts(&mut self, now: Instant, stopping: Stopping<'_>) {
        let names: Vec<String> = self
            .groups
            .iter()
            .filter(|(_, group)| group.holds.iter().any(Hold::is_owed))
            .map(|(name, _)| name.clone())
            .collect();

        for group_name in names {
            self.release_held_group(&group_name, now, stopping);
        }
    }

    fn release_held_group(&mut self, group_name: &str, now: Instant, stopping: Stopping<'_>) {
        let Some(group) = self.groups.get_mut(group_name) else {
            return;
        };

        // A service that is gone, with no start planned, has nothing left to restart. An exit no
        // poll has recorded yet still shows a process, so its record stays for that poll.
        for (idx, hold) in group.holds.iter_mut().enumerate() {
            if group.state.services[idx].pid.is_none() && group.pending_starts[idx].is_none() {
                *hold = Hold::default();
            }
        }

        if stopping.contains(group_name)
            || self.held_by(group_name, stopping)
            || self.standing_of(group_name) == Standing::Waiting
        {
            return;
        }

        let stopping_dependency = self
            .dependency_resolver
            .get_dependencies(group_name)
            .iter()
            .any(|dep| stopping.contains(dep));

        if stopping_dependency
            || self.has_owed_action(group_name)
            || self.waits_for_dependency(group_name)
        {
            return;
        }

        let dependencies_ready = self.dependencies_ready(group_name);
        let unfinished = self.has_unfinished_tasks(group_name);
        let Some(group) = self.groups.get(group_name) else {
            return;
        };

        // A change that waits, or a restart the group has yet to send, restarts it by itself.
        if group.restart.waiting_change.is_some()
            || group.queued_start.is_some()
            || group.restart.owed.is_some() && dependencies_ready
        {
            return;
        }

        let due: Vec<usize> = (0..group.services.len())
            .filter(|&idx| {
                let hold = &group.holds[idx];
                let may_go =
                    hold.save || hold.dependency.is_some() && dependencies_ready && !unfinished;

                may_go && group.pending_starts[idx].is_none()
            })
            .collect();

        let mut signals = Vec::new();
        let mut lines = Vec::new();
        let mut cascade = false;
        let mut for_dependency = false;

        let Some(group) = self.groups.get_mut(group_name) else {
            return;
        };

        for idx in due {
            if !group.services[idx].is_running() {
                continue;
            }

            // A dependency's restart that waited for its dependencies may find the window of the
            // process open still. Its signal is withheld from here on.
            if holds_restart(group, idx, now) {
                group.holds[idx].since.get_or_insert(now);
                continue;
            }

            let why = why_hold_ended(group, idx);
            lines.push((idx, format!("sending the held restart: {why}")));
            cascade |= group.holds[idx].cascade;
            for_dependency |= group.holds[idx].dependency.is_some();
            let hold = &group.holds[idx];
            let trigger = if hold.save {
                hold.trigger.unwrap_or(TriggerKind::FileChange)
            } else {
                TriggerKind::ServiceRestart
            };
            signals.push((idx, trigger));
        }

        if signals.is_empty() {
            return;
        }

        let generation = group.generation;

        for (idx, line) in lines {
            self.log_for_service(group_name, idx, line);
        }

        if cascade {
            self.mark_dependents_owed(group_name, stopping);
        }

        if for_dependency {
            self.say_restart_goes_out(group_name);
        }

        // Every signal carries its own trigger, and the group is not being started.
        let mut action = OwedAction::new(
            group_name,
            generation,
            false,
            cascade,
            TriggerKind::ServiceRestart,
        );
        action.planned = true;
        action.plan = self.fresh_start_id();
        action.signals = signals;
        self.owed_service_actions.push_back(action);
    }

    /// Write a daemon line in the log of one service.
    pub(super) fn log_for_service(&mut self, group_name: &str, idx: usize, line: String) {
        let Some(name) = self
            .groups
            .get(group_name)
            .map(|group| group.services[idx].name().to_string())
        else {
            return;
        };

        if let Err(e) = self.process_incoming_logs() {
            tracing::warn!(error = %e, "failed to drain logs ahead of a restart");
        }

        tracing::info!(group = %group_name, service = %name, "{line}");

        if let Err(e) =
            self.push_log(LogLine::daemon(&name, line).with_group(group_name.to_string()))
        {
            tracing::error!(error = %e, "failed to record a restart's log line");
        }
    }

    /// Drop, for a task run that begins, each held restart that no dependency caused. The run
    /// takes its place, and gives it back when it passes.
    pub(super) fn take_held_places(&mut self, group_name: &str) {
        let Some(group) = self.groups.get_mut(group_name) else {
            return;
        };

        let mut taken = Vec::new();

        for (idx, hold) in group.holds.iter_mut().enumerate() {
            // A service with a start planned was signalled or has exited, so nothing is withheld.
            if hold.save && group.pending_starts[idx].is_none() {
                hold.save = false;
                hold.replaced = true;
                hold.restored = false;
                taken.push(idx);
            }
        }

        for idx in taken {
            self.log_for_service(
                group_name,
                idx,
                "a newer task run takes the held restart's place".to_string(),
            );
        }
    }

    /// Close the account of a group's task runs, once none is left.
    ///
    /// A rerun that a restart owes keeps the account open. A run the restart stopped neither passed
    /// nor failed.
    ///
    /// No run has the place of a held restart any more. After a failure the services keep the code
    /// they have, and a restart that a dependency caused is still owed.
    ///
    /// After a pass, a held restart whose place a run took is owed again until the service spawns.
    /// The run may have been for a dependency's restart. That restart waits for the dependency,
    /// which can fail at any time before the signal. A save's restart does not wait for it, so it
    /// needs a record of its own.
    pub(super) fn end_runs(&mut self, group_name: &str) {
        let owes_rerun = self
            .groups
            .get(group_name)
            .is_some_and(|group| !group.restart.reruns.is_empty());

        if owes_rerun || self.has_unfinished_tasks(group_name) {
            return;
        }

        let unsent = self.restart_lost_its_dependency(group_name);
        let Some(group) = self.groups.get_mut(group_name) else {
            return;
        };

        let failed = restarts::last_run_failed(group);

        if failed {
            group.restart.skips_hold = false;
        }

        let mut lines = Vec::new();

        for (idx, hold) in group.holds.iter_mut().enumerate() {
            let replaced = std::mem::take(&mut hold.replaced);

            if !failed {
                if replaced {
                    // A run that sends no signal says so here, and nothing is left unsaid.
                    hold.restored = !unsent && !hold.save;
                    hold.save = true;

                    if unsent {
                        lines.push((
                            idx,
                            "the task run restarts nothing yet; the held restart still goes out"
                                .to_string(),
                        ));
                    }
                }

                continue;
            }

            // Nothing is left of a restart that the run took over, so neither is its cascade.
            if !hold.is_owed() {
                hold.cascade = false;
            }

            if let Some(source) = &hold.dependency {
                lines.push((
                    idx,
                    format!("the task run failed; the restart for '{source}' still goes out"),
                ));
            } else if replaced {
                lines.push((
                    idx,
                    "the task run failed; the service keeps its older code".to_string(),
                ));
            }
        }

        for (idx, line) in lines {
            self.log_for_service(group_name, idx, line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::restarts::tests::*;
    use super::super::tests::{
        create_test_engine, group_status, pump_until, read_trace, test_config,
    };
    use super::super::*;
    use std::path::Path;
    use tempfile::TempDir;
    use zaz_config::{Group, RestartHold, ServiceCommand, TaskCommand};

    /// [`super::super::restarts::tests::gated_for`], with a slower ready check.
    ///
    /// Many tests here keep a service booting. A check every 10ms for each of them starts so many
    /// processes that the whole test binary slows down.
    fn gated_for(name: &str, gate: &Path, timeout_ms: u64) -> ServiceCommand {
        let mut service = super::super::restarts::tests::gated_for(name, gate, timeout_ms);
        service.ready_poll_interval = Some(zaz_config::HumanDuration::from_millis(100));

        service
    }

    fn gated_group(name: &str, deps: &[&str], gate: &Path) -> Group {
        let mut group = service_group(name, deps);
        group.services = vec![gated_for(name, gate, 60_000)];

        group
    }

    /// A service group whose service holds until its gate file exists. Its window outlasts every
    /// test that does not force the clock.
    fn held_group(name: &str, deps: &[&str], gate: &Path) -> Group {
        held_group_with(name, deps, gate, RestartHold::UntilReady)
    }

    fn held_group_with(name: &str, deps: &[&str], gate: &Path, hold: RestartHold) -> Group {
        let mut group = service_group(name, deps);
        group.services = vec![gated_for(name, gate, 60_000).with_restart_hold(hold)];

        group
    }

    /// Start the engine and wait until the service of each group has spawned.
    async fn spawned(engine: &mut Engine, groups: &[&str]) {
        engine.startup().await.unwrap();
        let up = pump_until(engine, |e| {
            groups.iter().all(|group| pid(e, group).is_some())
        })
        .await;
        assert!(up, "never spawned: {:?}", engine.state().groups);
    }

    fn signalled(engine: &Engine, group: &str) -> bool {
        engine.groups[group].services[0].has_stop_deadline()
    }

    /// Assert that the process of the group's service is still `old` and was not told to stop.
    #[track_caller]
    fn assert_untouched(engine: &Engine, group: &str, old: Option<u32>) {
        assert!(!signalled(engine, group), "{group} was signalled");
        assert_eq!(pid(engine, group), old, "{group} was replaced");
    }

    fn status(engine: &Engine, group: &str) -> ProcessStatus {
        engine.groups[group].state.services[0].status
    }

    async fn until_status(engine: &mut Engine, group: &str, expected: ProcessStatus) {
        let got = pump_until(engine, |e| status(e, group) == expected).await;
        assert!(
            got,
            "{group} never read {expected:?}: {:?}",
            engine.state().groups
        );
    }

    async fn until_respawned(engine: &mut Engine, group: &str, old: Option<u32>) -> Option<u32> {
        let back = pump_until(engine, |e| pid(e, group).is_some() && pid(e, group) != old).await;
        assert!(back, "{group} never respawned: {:?}", engine.state().groups);

        pid(engine, group)
    }

    async fn until_group(engine: &mut Engine, group: &str, expected: GroupStatus) {
        let got = pump_until(engine, |e| group_status(e, group) == expected).await;
        assert!(
            got,
            "{group} never {expected:?}: {:?}",
            engine.state().groups
        );
    }

    /// Three saves during one boot send no signal, and one restart follows the check. Catches a
    /// signal per save, which starts the boot over each time.
    #[tokio::test]
    async fn three_saves_in_one_hold_restart_once() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");
        let mut engine = create_test_engine(vec![held_group("a", &[], &gate)]);
        spawned(&mut engine, &["a"]).await;

        let old = pid(&engine, "a");
        for _ in 0..3 {
            save(&mut engine, "x.a").await;
            tick(&mut engine, 2).await;
        }
        assert_untouched(&engine, "a", old);
        assert_eq!(status(&engine, "a"), ProcessStatus::Starting);
        assert_eq!(logged(&mut engine, "a", "restarting"), 0);
        assert_eq!(logged(&mut engine, "a", "restart held until ready"), 1);

        touch(&gate);
        let respawns = count_respawns(&mut engine, "a", old, |e| {
            has_nothing_waiting(e, &["a"]) && pid(e, "a") != old
        })
        .await;
        assert_eq!(respawns, 1);
        assert_eq!(
            logged(
                &mut engine,
                "a",
                "sending the held restart: the service is ready"
            ),
            1
        );

        engine.shutdown().await.unwrap();
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum End {
        Timeout,
        CannotRun,
        DurationAtThePlan,
    }

    /// The restart goes out when the window closes without a pass, and a save that finds the
    /// duration already over signals at once. Neither settles the group, which its respawn does.
    /// Catches a hold that outlives its window or its duration.
    #[tokio::test]
    async fn a_held_restart_goes_out_when_the_hold_ends() {
        for end in [End::Timeout, End::CannotRun, End::DurationAtThePlan] {
            let dir = TempDir::new().unwrap();
            let gate = dir.path().join("gate");
            let hold = if end == End::DurationAtThePlan {
                RestartHold::AtMost(Duration::from_secs(40))
            } else {
                RestartHold::UntilReady
            };
            let group = held_group_with("a", &[], &gate, hold);
            let mut engine = create_test_engine(vec![group, service_group("d", &["a"])]);
            spawned(&mut engine, &["a"]).await;

            let old = pid(&engine, "a");
            save(&mut engine, "x.a").await;
            tick(&mut engine, 3).await;
            assert_untouched(&engine, "a", old);

            match end {
                End::Timeout => expire_service(&mut engine, "a").await,
                End::CannotRun => {
                    let a = engine.groups.get_mut("a").unwrap();
                    a.services[0].abandon_readiness();
                    a.state.services[0].status = ProcessStatus::Failed;
                }
                End::DurationAtThePlan => {
                    let hold = &mut engine.groups.get_mut("a").unwrap().holds[0];
                    hold.since = Instant::now().checked_sub(Duration::from_secs(41));
                    save(&mut engine, "x.a").await;
                    assert!(signalled(&engine, "a"), "{end:?}");
                }
            }
            let second = until_respawned(&mut engine, "a", old).await;
            assert_eq!(group_status(&engine, "a"), GroupStatus::Running, "{end:?}");
            assert_eq!(group_status(&engine, "d"), GroupStatus::Waiting, "{end:?}");

            touch(&gate);
            until_group(&mut engine, "a", GroupStatus::Ready).await;
            until_group(&mut engine, "d", GroupStatus::Ready).await;
            tick(&mut engine, 5).await;
            assert_eq!(pid(&engine, "a"), second, "{end:?}: one restart");

            engine.shutdown().await.unwrap();
        }
    }

    /// The duration counts from the first withheld signal. Neither a later save nor a task run
    /// moves its end. Catches a clock that each change restarts.
    #[tokio::test]
    async fn a_later_change_or_task_run_does_not_move_the_end_of_a_duration() {
        for tasks in [false, true] {
            let dir = TempDir::new().unwrap();
            let gate = dir.path().join("gate");
            let limit = Duration::from_secs(40);
            let mut group = held_group_with("a", &[], &gate, RestartHold::AtMost(limit));
            if tasks {
                group.tasks = vec![TaskCommand::new("build", "true")];
            }
            let mut engine = create_test_engine(vec![group]);
            spawned(&mut engine, &["a"]).await;

            let old = pid(&engine, "a");
            save(&mut engine, "x.a").await;
            assert!(engine.wait_for_tasks().await);
            tick(&mut engine, 3).await;
            let since = engine.groups["a"].holds[0]
                .since
                .expect("a withheld signal");

            save(&mut engine, "x.a").await;
            assert!(engine.wait_for_tasks().await);
            tick(&mut engine, 3).await;
            assert_eq!(engine.groups["a"].holds[0].since, Some(since), "{tasks}");

            engine
                .check_services_at(since + limit - Duration::from_millis(1))
                .await
                .unwrap();
            assert_untouched(&engine, "a", old);

            engine.check_services_at(since + limit).await.unwrap();
            assert!(signalled(&engine, "a"), "{tasks}");
            assert_eq!(
                logged(&mut engine, "a", "sending the held restart: held for 40s"),
                1,
                "{tasks}"
            );

            engine.shutdown().await.unwrap();
        }
    }

    /// An exit during a hold leads to one respawn and no signal after it. Catches a crash restart
    /// followed by the owed restart, and a group that settles while the service is down.
    #[tokio::test]
    async fn an_exit_during_a_hold_is_the_held_restart() {
        for began in [false, true] {
            let dir = TempDir::new().unwrap();
            let gate = dir.path().join("gate");
            if began {
                touch(&gate);
            }
            let mut engine = create_test_engine(vec![
                held_group("a", &[], &gate),
                service_group("d", &["a"]),
            ]);
            spawned(&mut engine, &["a"]).await;

            if began {
                settle(&mut engine, &["a", "d"]).await;
                remove(&gate);
                save(&mut engine, "x.a").await;
                until_respawned(&mut engine, "a", None).await;
                until_status(&mut engine, "a", ProcessStatus::Starting).await;
            }

            let old = pid(&engine, "a");
            save(&mut engine, "x.a").await;
            assert_untouched(&engine, "a", old);
            let expected = group_status(&engine, "a");

            // The first pass sees the exit. The respawn is planned, so it waits out no backoff.
            kill(old);
            let gone = pump_until(&mut engine, |e| pid(e, "a") != old).await;
            assert!(gone, "began={began}");
            let cause = engine.groups["a"].pending_starts[0]
                .as_ref()
                .map(|start| start.cause);
            assert_ne!(cause, Some(super::super::starts::StartCause::Crash));
            assert_eq!(group_status(&engine, "a"), expected, "began={began}");

            let second = until_respawned(&mut engine, "a", old).await;
            engine.process_incoming_logs().unwrap();
            let answered = engine
                .get_logs("a", None)
                .unwrap()
                .iter()
                .any(|line| line.content.ends_with("; the respawn is the held restart"));
            assert!(answered, "began={began}");

            touch(&gate);
            settle(&mut engine, &["a", "d"]).await;
            tick(&mut engine, 10).await;
            assert_eq!(
                pid(&engine, "a"),
                second,
                "began={began}: no second restart"
            );

            engine.shutdown().await.unwrap();
        }
    }

    /// A direct restart during a hold goes out at once, and no second one follows. The group
    /// settles once the respawn passes and the newer run ends. Catches a held restart that is
    /// sent again, and a `Ready` recorded while a build runs.
    #[tokio::test]
    async fn a_direct_restart_replaces_the_held_restart() {
        for newer_run in [false, true] {
            let dir = TempDir::new().unwrap();
            let [gate, go, fail, trace] =
                ["gate", "go", "fail", "trace"].map(|n| dir.path().join(n));
            touch(&go);
            let mut group = held_group("a", &[], &gate);
            group.tasks = vec![TaskCommand::new("build", held_open(&trace, &go, &fail))];
            let mut engine = create_test_engine(vec![group]);
            spawned(&mut engine, &["a"]).await;

            let old = pid(&engine, "a");
            save(&mut engine, "x.a").await;
            assert!(engine.wait_for_tasks().await);
            tick(&mut engine, 3).await;
            assert_untouched(&engine, "a", old);

            if newer_run {
                remove(&go);
                save(&mut engine, "x.a").await;
                until_running(&mut engine, "a:build").await;
            }

            engine.restart_process("a", "a").await.unwrap();
            assert!(signalled(&engine, "a"), "newer_run={newer_run}");
            let second = until_respawned(&mut engine, "a", old).await;
            touch(&gate);
            until_status(&mut engine, "a", ProcessStatus::Running).await;
            tick(&mut engine, 5).await;

            if newer_run {
                assert_eq!(group_status(&engine, "a"), GroupStatus::Running);
                assert_eq!(pid(&engine, "a"), second);

                // The newer run restarts the service, which is up by now.
                touch(&go);
                until_respawned(&mut engine, "a", second).await;
                settle(&mut engine, &["a"]).await;
            } else {
                assert_eq!(group_status(&engine, "a"), GroupStatus::Ready);
                tick(&mut engine, 5).await;
                assert_eq!(pid(&engine, "a"), second, "no second restart");
            }

            engine.shutdown().await.unwrap();
        }
    }

    /// A reload that rebuilds the group, and a shutdown, leave no owed restart behind. Catches a
    /// held restart sent to the rebuilt service.
    #[tokio::test]
    async fn a_teardown_leaves_no_held_restart() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");
        let mut a = held_group("a", &[], &gate);
        let mut engine = create_test_engine(vec![a.clone()]);
        spawned(&mut engine, &["a"]).await;
        save(&mut engine, "x.a").await;

        a.services[0].command = "sleep 31".to_string();
        let evaluated = engine.evaluated.clone();
        engine
            .apply_prepared(Prepared {
                config: test_config(vec![a]),
                evaluated,
            })
            .await;
        assert!(!engine.groups["a"].holds[0].is_owed());

        let rebuilt = until_respawned(&mut engine, "a", None).await;
        touch(&gate);
        settle(&mut engine, &["a"]).await;
        tick(&mut engine, 5).await;
        assert_eq!(pid(&engine, "a"), rebuilt);

        remove(&gate);
        engine.restart_process("a", "a").await.unwrap();
        until_respawned(&mut engine, "a", rebuilt).await;
        save(&mut engine, "x.a").await;
        assert!(engine.groups["a"].holds[0].is_owed());

        engine.shutdown().await.unwrap();
        assert!(!engine.groups["a"].holds[0].is_owed());
    }

    /// A service that was signalled already still reads `Starting`, and a later save starts no
    /// hold. Catches a hold keyed on the status.
    #[tokio::test]
    async fn a_signalled_service_starts_no_hold() {
        let dir = TempDir::new().unwrap();
        let [gate, release] = ["gate", "release"].map(|n| dir.path().join(n));
        let mut group = held_group("a", &[], &gate);
        group.services[0].command = format!(
            "trap '' TERM; while [ -d '{}' ] && [ ! -f '{}' ]; do sleep 0.02; done",
            dir.path().display(),
            release.display()
        );
        let mut engine = create_test_engine(vec![group]);
        spawned(&mut engine, &["a"]).await;

        engine.restart_process("a", "a").await.unwrap();
        assert_eq!(status(&engine, "a"), ProcessStatus::Starting);
        save(&mut engine, "x.a").await;

        assert!(!engine.groups["a"].holds[0].is_owed());
        assert_eq!(logged(&mut engine, "a", "restart held"), 0);
        assert_eq!(logged(&mut engine, "a", "restarting"), 2);

        touch(&release);
        engine.shutdown().await.unwrap();
    }

    /// A release records its work before anything awaits. Here the tick ends right after it, as
    /// one cut short by a request does, and the next tick still signals. A pass meanwhile does not
    /// make the group `Ready`. Catches a hold forgotten ahead of the signal.
    #[tokio::test]
    async fn a_release_survives_a_tick_cut_short() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");
        let mut engine = create_test_engine(vec![held_group("a", &[], &gate)]);
        spawned(&mut engine, &["a"]).await;

        let old = pid(&engine, "a");
        save(&mut engine, "x.a").await;
        engine.groups.get_mut("a").unwrap().services[0].abandon_readiness();
        engine.groups.get_mut("a").unwrap().state.services[0].status = ProcessStatus::Running;

        engine.release_held_restarts(Instant::now(), Stopping::NONE);
        assert_untouched(&engine, "a", old);
        assert_eq!(engine.owed_service_actions.len(), 1);
        engine.settle_groups(Stopping::NONE).await;
        assert_eq!(group_status(&engine, "a"), GroupStatus::Running);

        engine.check_services().await.unwrap();
        assert!(signalled(&engine, "a"));
        until_respawned(&mut engine, "a", old).await;
        tick(&mut engine, 5).await;
        assert_eq!(logged(&mut engine, "a", "sending the held restart"), 1);

        engine.shutdown().await.unwrap();
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum RunBy {
        Save,
        TaskRestart,
        QueuedRerun,
    }

    /// A task run during a hold takes the place of the owed restart, however it started. A pass
    /// leads to one restart, and a failure leaves the service on the code it has. Catches a build
    /// that is running or broken going live when the check passes.
    #[tokio::test]
    async fn a_task_run_during_a_hold_takes_the_place_of_the_held_restart() {
        for by in [RunBy::Save, RunBy::TaskRestart, RunBy::QueuedRerun] {
            for fails in [false, true] {
                let case = format!("{by:?} fails={fails}");
                let dir = TempDir::new().unwrap();
                let [gate, go, fail, trace] =
                    ["gate", "go", "fail", "trace"].map(|n| dir.path().join(n));
                touch(&go);
                let mut group = held_group("a", &[], &gate);
                group.tasks = vec![TaskCommand::new("build", held_open(&trace, &go, &fail))];
                let mut engine = create_test_engine(vec![group]);
                spawned(&mut engine, &["a"]).await;

                let old = pid(&engine, "a");
                save(&mut engine, "x.a").await;
                assert!(engine.wait_for_tasks().await, "{case}");
                tick(&mut engine, 3).await;

                remove(&go);
                if fails {
                    touch(&fail);
                }
                match by {
                    RunBy::Save => save(&mut engine, "x.a").await,
                    RunBy::TaskRestart => engine.restart_process("a", "build").await.unwrap(),
                    RunBy::QueuedRerun => {
                        save(&mut engine, "x.a").await;
                        save(&mut engine, "x.a").await;
                    }
                }
                until_running(&mut engine, "a:build").await;
                assert_eq!(
                    logged(
                        &mut engine,
                        "a",
                        "a newer task run takes the held restart's place"
                    ),
                    1,
                    "{case}"
                );

                // The check passes while the run is in progress.
                touch(&gate);
                until_status(&mut engine, "a", ProcessStatus::Running).await;
                tick(&mut engine, 5).await;
                assert_untouched(&engine, "a", old);
                assert_eq!(group_status(&engine, "a"), GroupStatus::Running, "{case}");

                touch(&go);
                assert_eq!(engine.wait_for_tasks().await, !fails, "{case}");
                if fails {
                    tick(&mut engine, 10).await;
                    assert_untouched(&engine, "a", old);
                    assert_eq!(group_status(&engine, "a"), GroupStatus::Failed, "{case}");
                    assert_eq!(
                        logged(
                            &mut engine,
                            "a",
                            "the task run failed; the service keeps its older code"
                        ),
                        1,
                        "{case}"
                    );
                } else {
                    let respawns = count_respawns(&mut engine, "a", old, |e| {
                        has_nothing_waiting(e, &["a"]) && pid(e, "a") != old
                    })
                    .await;
                    assert_eq!(respawns, 1, "{case}");
                }

                engine.shutdown().await.unwrap();
            }
        }
    }

    /// A task that cannot expand never runs, and its failure leaves the service alone too.
    #[tokio::test]
    async fn a_task_that_cannot_expand_takes_the_place_of_the_held_restart() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");
        let mut group = held_group("a", &[], &gate);
        let mut broken = TaskCommand::new("broken", "echo ${zaz:nosuch}");
        broken.on_change_only = true;
        group.tasks = vec![broken];
        let mut engine = create_test_engine(vec![group]);
        spawned(&mut engine, &["a"]).await;

        let old = pid(&engine, "a");
        engine.groups.get_mut("a").unwrap().holds[0].save = true;
        save(&mut engine, "x.a").await;
        assert!(!engine.wait_for_tasks().await);

        touch(&gate);
        until_status(&mut engine, "a", ProcessStatus::Running).await;
        tick(&mut engine, 5).await;
        assert_untouched(&engine, "a", old);

        engine.shutdown().await.unwrap();
    }

    /// A restart that a dependency caused outlives a task run during its hold. It goes out once no
    /// task runs and the hold has ended, whether the run passed or failed. Catches a failed build
    /// that cancels a dependency's restart.
    #[tokio::test]
    async fn a_dependency_restart_outlives_a_task_run() {
        for fails in [false, true] {
            let dir = TempDir::new().unwrap();
            let [gate, go, fail, trace] =
                ["gate", "go", "fail", "trace"].map(|n| dir.path().join(n));
            touch(&go);
            let mut c = held_group("c", &["a"], &gate);
            c.tasks = vec![TaskCommand::new("build", held_open(&trace, &go, &fail))];
            let mut engine = create_test_engine(vec![service_group("a", &[]), c]);
            spawned(&mut engine, &["a", "c"]).await;

            // The owed restart runs the tasks of `c`, and the hold keeps its signal back.
            let old = pid(&engine, "c");
            save(&mut engine, "x.a").await;
            let owed =
                pump_until(&mut engine, |e| e.groups["c"].holds[0].dependency.is_some()).await;
            assert!(owed, "fails={fails}");
            assert_untouched(&engine, "c", old);

            remove(&go);
            if fails {
                touch(&fail);
            }
            save(&mut engine, "x.c").await;
            until_running(&mut engine, "c:build").await;

            touch(&gate);
            until_status(&mut engine, "c", ProcessStatus::Running).await;
            tick(&mut engine, 5).await;
            assert_untouched(&engine, "c", old);

            touch(&go);
            assert_eq!(engine.wait_for_tasks().await, !fails);
            let second = until_respawned(&mut engine, "c", old).await;
            tick(&mut engine, 10).await;
            assert_eq!(pid(&engine, "c"), second, "fails={fails}: one restart");
            if fails {
                assert_eq!(
                    logged(
                        &mut engine,
                        "c",
                        "the task run failed; the restart for 'a' still goes out"
                    ),
                    1
                );
            }

            engine.shutdown().await.unwrap();
        }
    }

    /// A service that is up, and a sibling that does not hold, are signalled by each passing run
    /// although a rerun is in progress, while the held sibling waits. Catches a hold that spreads
    /// to the whole group.
    #[tokio::test]
    async fn only_the_service_that_holds_is_kept_back_from_a_passing_run() {
        let dir = TempDir::new().unwrap();
        let [gate, go, once, fail, trace] =
            ["gate", "go", "once", "fail", "trace"].map(|n| dir.path().join(n));
        touch(&go);

        // `once` lets a single run through, so the rerun behind it stays in progress.
        let build = format!(
            "test -f '{}' || {{ {}; }}; rm -f '{}'",
            once.display(),
            held_open(&trace, &go, &fail),
            once.display()
        );
        let mut group = held_group("a", &[], &gate);
        group
            .services
            .push(super::super::tests::svc("plain", "sleep 30"));
        group.tasks = vec![TaskCommand::new("build", build)];
        let mut engine = create_test_engine(vec![group]);
        spawned(&mut engine, &["a"]).await;

        let held = pid(&engine, "a");
        let plain = engine.groups["a"].services[1].pid();
        remove(&go);
        save(&mut engine, "x.a").await;
        save(&mut engine, "x.a").await;
        touch(&go);
        let first = pump_until(&mut engine, |e| {
            e.groups["a"].services[1].pid() != plain
                || e.groups["a"].services[1].has_stop_deadline()
        })
        .await;
        assert!(first);
        assert_untouched(&engine, "a", held);

        assert!(engine.wait_for_tasks().await);
        tick(&mut engine, 5).await;
        assert_untouched(&engine, "a", held);

        touch(&gate);
        until_respawned(&mut engine, "a", held).await;
        settle(&mut engine, &["a"]).await;

        // Up now, it is restarted by a passing run with a rerun behind it, and by the rerun.
        let up = pid(&engine, "a");
        remove(&go);
        touch(&once);
        save(&mut engine, "x.a").await;
        save(&mut engine, "x.a").await;
        let second = until_respawned(&mut engine, "a", up).await;
        until_status(&mut engine, "a", ProcessStatus::Running).await;
        assert!(engine.running_tasks.contains("a:build"));

        touch(&go);
        assert!(engine.wait_for_tasks().await);
        until_respawned(&mut engine, "a", second).await;
        settle(&mut engine, &["a"]).await;

        engine.shutdown().await.unwrap();
    }

    /// The log says when a hold begins, when a newer run takes its place, and why it ended. A held
    /// dependent without tasks says the same. No line says "restarting" while a restart is held.
    #[tokio::test]
    async fn a_held_dependent_logs_its_hold() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");
        let mut engine = create_test_engine(vec![
            service_group("a", &[]),
            held_group("c", &["a"], &gate),
        ]);
        spawned(&mut engine, &["a", "c"]).await;

        save(&mut engine, "x.a").await;
        let held = pump_until(&mut engine, |e| e.groups["c"].holds[0].dependency.is_some()).await;
        assert!(held);
        assert_eq!(logged(&mut engine, "c", "restarting"), 0);
        assert_eq!(logged(&mut engine, "c", "restart goes out"), 0);
        assert_eq!(logged(&mut engine, "c", "restart held until ready"), 1);

        let old = pid(&engine, "c");
        touch(&gate);
        until_respawned(&mut engine, "c", old).await;
        assert_eq!(
            logged(
                &mut engine,
                "c",
                "sending the held restart: the service is ready"
            ),
            1
        );

        engine.shutdown().await.unwrap();
    }

    /// An exit while a newer run has the place of a held restart backs off, and settles nothing
    /// while the service is down. Catches a group that reads `Ready` with nothing running.
    #[tokio::test]
    async fn an_exit_while_a_newer_run_is_in_progress_keeps_its_backoff() {
        for began in [false, true] {
            let dir = TempDir::new().unwrap();
            let [gate, go, fail, trace] =
                ["gate", "go", "fail", "trace"].map(|n| dir.path().join(n));
            touch(&go);
            if began {
                touch(&gate);
            }
            let mut group = held_group("a", &[], &gate);
            group.tasks = vec![TaskCommand::new("build", held_open(&trace, &go, &fail))];
            let mut engine = create_test_engine(vec![group]);
            spawned(&mut engine, &["a"]).await;

            if began {
                settle(&mut engine, &["a"]).await;
                remove(&gate);
                engine.restart_process("a", "a").await.unwrap();
                until_status(&mut engine, "a", ProcessStatus::Starting).await;
            }

            let old = pid(&engine, "a");
            save(&mut engine, "x.a").await;
            assert!(engine.wait_for_tasks().await);
            tick(&mut engine, 3).await;
            remove(&go);
            save(&mut engine, "x.a").await;
            until_running(&mut engine, "a:build").await;
            let expected = group_status(&engine, "a");

            kill(old);
            let gone = pump_until(&mut engine, |e| pid(e, "a") != old).await;
            assert!(gone);
            let start = engine.groups["a"].pending_starts[0].as_ref().unwrap();
            assert_eq!(start.cause, super::super::starts::StartCause::Crash);
            assert_eq!(group_status(&engine, "a"), expected, "began={began}");

            // The run still has the held restart's place, so a timeout of the respawn fails nothing.
            until_respawned(&mut engine, "a", old).await;
            expire_service(&mut engine, "a").await;
            tick(&mut engine, 3).await;
            assert_ne!(
                group_status(&engine, "a"),
                GroupStatus::Failed,
                "began={began}"
            );

            touch(&go);
            assert!(engine.wait_for_tasks().await);
            touch(&gate);
            settle(&mut engine, &["a"]).await;

            engine.shutdown().await.unwrap();
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Owes {
        TheHold,
        TheNewerRun,
    }

    /// A timeout during a hold, or while the run that took the held restart's place is in
    /// progress, skips no dependent. The respawn settles the group. Catches dependents skipped
    /// for a boot that is about to be replaced.
    #[tokio::test]
    async fn a_timeout_during_a_hold_does_not_fail_the_group() {
        for owes in [Owes::TheHold, Owes::TheNewerRun] {
            for began in [false, true] {
                let case = format!("{owes:?} began={began}");
                let dir = TempDir::new().unwrap();
                let [gate, go, fail, trace] =
                    ["gate", "go", "fail", "trace"].map(|n| dir.path().join(n));
                touch(&go);
                if began {
                    touch(&gate);
                }
                let mut group = held_group("a", &[], &gate);
                group.tasks = vec![TaskCommand::new("build", held_open(&trace, &go, &fail))];
                let mut engine = create_test_engine(vec![group, service_group("d", &["a"])]);
                spawned(&mut engine, &["a"]).await;

                if began {
                    settle(&mut engine, &["a", "d"]).await;
                    remove(&gate);
                    engine.restart_process("a", "a").await.unwrap();
                    until_status(&mut engine, "a", ProcessStatus::Starting).await;
                }

                let old = pid(&engine, "a");
                save(&mut engine, "x.a").await;
                assert!(engine.wait_for_tasks().await, "{case}");
                tick(&mut engine, 3).await;
                assert_untouched(&engine, "a", old);
                let (a, d) = (group_status(&engine, "a"), group_status(&engine, "d"));

                if owes == Owes::TheNewerRun {
                    remove(&go);
                    save(&mut engine, "x.a").await;
                    until_running(&mut engine, "a:build").await;
                }
                expire_service(&mut engine, "a").await;
                tick(&mut engine, 3).await;

                assert_ne!(group_status(&engine, "a"), GroupStatus::Failed, "{case}");
                assert_eq!(group_status(&engine, "d"), d, "{case}");
                if !began {
                    assert_eq!(a, GroupStatus::Running, "{case}");
                }

                touch(&go);
                assert!(engine.wait_for_tasks().await, "{case}");
                until_respawned(&mut engine, "a", old).await;
                touch(&gate);
                settle(&mut engine, &["a"]).await;
                until_group(&mut engine, "d", GroupStatus::Ready).await;

                engine.shutdown().await.unwrap();
            }
        }
    }

    /// Read the clock `ahead` until the boot of the group's service has timed out.
    async fn expire_at(engine: &mut Engine, group: &str, ahead: Duration) -> bool {
        for _ in 0..200 {
            if status(engine, group) == ProcessStatus::Failed {
                return true;
            }

            engine
                .check_services_at(Instant::now() + ahead)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        false
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum DependencyRun {
        Passes,
        TimesOutThenPasses,
        TimesOutThenFails,
    }

    /// A save held before a dependency's run takes its place still goes out when the dependency
    /// fails during that run, and the dependency's restart stays owed. A timeout meanwhile is held
    /// only while the save's restart can still come. Catches a save dropped with the restart that
    /// was skipped, and a timeout held with no boot on its way.
    #[tokio::test]
    async fn a_held_save_outlives_a_run_whose_dependency_failed() {
        for how in [
            DependencyRun::Passes,
            DependencyRun::TimesOutThenPasses,
            DependencyRun::TimesOutThenFails,
        ] {
            let dir = TempDir::new().unwrap();
            let [a_gate, c_gate, go, fail, trace] =
                ["a", "c", "go", "fail", "trace"].map(|n| dir.path().join(n));
            touch(&a_gate);
            touch(&go);
            let mut c = held_group("c", &["a"], &c_gate);
            c.services =
                vec![gated_for("c", &c_gate, 300_000).with_restart_hold(RestartHold::UntilReady)];
            c.tasks = vec![TaskCommand::new("build", held_open(&trace, &go, &fail))];
            let mut engine = create_test_engine(vec![gated_group("a", &[], &a_gate), c]);
            spawned(&mut engine, &["a", "c"]).await;

            save(&mut engine, "x.c").await;
            assert!(engine.wait_for_tasks().await);
            tick(&mut engine, 3).await;
            assert!(engine.groups["c"].holds[0].save, "{how:?}");

            // The run for the dependency's restart takes the held restart's place.
            let old = pid(&engine, "c");
            remove(&go);
            remove(&a_gate);
            save(&mut engine, "x.a").await;
            touch(&a_gate);
            until_running(&mut engine, "c:build").await;
            assert!(engine.groups["c"].holds[0].replaced, "{how:?}");

            remove(&a_gate);
            save(&mut engine, "x.a").await;
            expire(&mut engine, "a").await;

            if how != DependencyRun::Passes {
                let timed_out = expire_at(&mut engine, "c", Duration::from_secs(400)).await;
                assert!(timed_out, "{how:?}");
                tick(&mut engine, 3).await;
                assert_eq!(group_status(&engine, "c"), GroupStatus::Running, "{how:?}");
            }
            if how == DependencyRun::TimesOutThenFails {
                touch(&fail);
            }
            touch(&go);
            assert_eq!(
                engine.wait_for_tasks().await,
                how != DependencyRun::TimesOutThenFails
            );

            if how == DependencyRun::TimesOutThenFails {
                until_group(&mut engine, "c", GroupStatus::Failed).await;
                assert_untouched(&engine, "c", old);
            } else {
                if how == DependencyRun::Passes {
                    tick(&mut engine, 3).await;
                    assert_untouched(&engine, "c", old);
                    touch(&c_gate);
                }
                until_respawned(&mut engine, "c", old).await;
                assert!(engine.groups["c"].restart.owed.is_some(), "{how:?}");
                assert!(!engine.groups["c"].holds[0].replaced, "{how:?}");
            }

            engine.shutdown().await.unwrap();
        }
    }

    /// A save held before a dependency's run takes its place still goes out when that run passes
    /// and the dependency fails afterwards. One restart follows whether the dependency fails or
    /// stays ready. Catches a save that only the dependency's record remembers, and a second signal
    /// for the two records.
    #[tokio::test]
    async fn a_held_save_outlives_a_dependency_that_fails_after_its_run() {
        for fails in [true, false] {
            let dir = TempDir::new().unwrap();
            let [a_gate, c_gate, go, fail, trace] =
                ["a", "c", "go", "fail", "trace"].map(|n| dir.path().join(n));
            touch(&a_gate);
            touch(&go);
            let mut c = held_group("c", &["a"], &c_gate);
            c.services =
                vec![gated_for("c", &c_gate, 300_000).with_restart_hold(RestartHold::UntilReady)];
            c.tasks = vec![TaskCommand::new("build", held_open(&trace, &go, &fail))];
            let mut engine = create_test_engine(vec![gated_group("a", &[], &a_gate), c]);
            spawned(&mut engine, &["a", "c"]).await;

            let old = pid(&engine, "c");
            save(&mut engine, "x.c").await;
            assert!(engine.wait_for_tasks().await);
            tick(&mut engine, 3).await;
            assert_untouched(&engine, "c", old);

            // The run for the dependency's restart takes the held restart's place, and passes.
            remove(&a_gate);
            save(&mut engine, "x.a").await;
            touch(&a_gate);
            let held =
                pump_until(&mut engine, |e| e.groups["c"].holds[0].dependency.is_some()).await;
            assert!(held, "fails={fails}");
            assert_untouched(&engine, "c", old);
            assert_eq!(logged(&mut engine, "c", "restart held until ready"), 2);

            if fails {
                remove(&a_gate);
                save(&mut engine, "x.a").await;
                expire(&mut engine, "a").await;
            }
            touch(&c_gate);

            let respawns = count_respawns(&mut engine, "c", old, |e| {
                pid(e, "c").is_some()
                    && pid(e, "c") != old
                    && status(e, "c") == ProcessStatus::Running
            })
            .await;
            assert_eq!(respawns, 1, "fails={fails}");
            assert_eq!(
                engine.groups["c"].restart.owed.is_some(),
                fails,
                "fails={fails}"
            );

            engine.shutdown().await.unwrap();
        }
    }

    /// A restart held again after a newer run says so again, and a run that passes once the service
    /// is up restarts it without saying a restart was held. Catches a record restored at the end of
    /// a run that changes what the log says.
    #[tokio::test]
    async fn a_newer_run_leaves_the_lines_of_a_hold_as_they_were() {
        for up in [false, true] {
            let dir = TempDir::new().unwrap();
            let [gate, go, fail, trace] =
                ["gate", "go", "fail", "trace"].map(|n| dir.path().join(n));
            touch(&go);
            let mut group = held_group("a", &[], &gate);
            group.tasks = vec![TaskCommand::new("build", held_open(&trace, &go, &fail))];
            let mut engine = create_test_engine(vec![group]);
            spawned(&mut engine, &["a"]).await;

            let old = pid(&engine, "a");
            save(&mut engine, "x.a").await;
            assert!(engine.wait_for_tasks().await);
            tick(&mut engine, 3).await;

            remove(&go);
            save(&mut engine, "x.a").await;
            until_running(&mut engine, "a:build").await;
            if up {
                touch(&gate);
                until_status(&mut engine, "a", ProcessStatus::Running).await;
            }
            touch(&go);
            assert!(engine.wait_for_tasks().await);

            let (held, sent) = if up { (1, 0) } else { (2, 1) };
            if !up {
                tick(&mut engine, 3).await;
                assert_untouched(&engine, "a", old);
                touch(&gate);
            }
            until_respawned(&mut engine, "a", old).await;

            assert_eq!(
                logged(&mut engine, "a", "restart held until ready"),
                held,
                "up={up}"
            );
            assert_eq!(
                logged(&mut engine, "a", "sending the held restart"),
                sent,
                "up={up}"
            );

            engine.shutdown().await.unwrap();
        }
    }

    /// A plan for a dependency's restart alone keeps the mark of a task restart that is running.
    /// Catches a timeout that fails the group under the run that took the held restart's place.
    #[tokio::test]
    async fn a_plan_for_a_dependency_keeps_the_mark_of_a_running_task() {
        let dir = TempDir::new().unwrap();
        let [gate, go, fail, trace] = ["gate", "go", "fail", "trace"].map(|n| dir.path().join(n));
        touch(&go);
        let mut group = held_group("a", &[], &gate);
        group.tasks = vec![TaskCommand::new("build", held_open(&trace, &go, &fail))];
        let mut engine = create_test_engine(vec![group]);
        spawned(&mut engine, &["a"]).await;
        assert!(engine.wait_for_tasks().await);

        save(&mut engine, "x.a").await;
        assert!(engine.wait_for_tasks().await);
        tick(&mut engine, 3).await;
        remove(&go);
        engine.restart_process("a", "build").await.unwrap();
        assert!(engine.groups["a"].holds[0].replaced, "before the plan");

        engine.plan_service_starts(
            "a",
            false,
            true,
            Some("other"),
            TriggerKind::FileChange,
            &mut Default::default(),
        );
        assert!(engine.groups["a"].holds[0].replaced, "after the plan");

        touch(&go);
        engine.shutdown().await.unwrap();
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum During {
        DirectRestart,
        Crash,
    }

    /// A direct restart or an exit during a run for a dependency's restart respawns the service
    /// before the build is done. The run's pass still restarts it, and the groups behind it.
    /// Catches a restart withheld with nothing recording it.
    #[tokio::test]
    async fn a_respawn_during_a_dependency_run_is_restarted_by_that_run() {
        for during in [During::DirectRestart, During::Crash] {
            let dir = TempDir::new().unwrap();
            let [a_gate, c_gate, go, fail, trace] =
                ["a", "c", "go", "fail", "trace"].map(|n| dir.path().join(n));
            touch(&a_gate);
            touch(&c_gate);
            touch(&go);
            let mut c = held_group("c", &["a"], &c_gate);
            c.tasks = vec![TaskCommand::new("build", held_open(&trace, &go, &fail))];
            let mut engine = create_test_engine(vec![
                gated_group("a", &[], &a_gate),
                c,
                service_group("d", &["c"]),
            ]);
            spawned(&mut engine, &["a", "c"]).await;
            settle(&mut engine, &["a", "c", "d"]).await;

            remove(&go);
            save(&mut engine, "x.a").await;
            until_running(&mut engine, "c:build").await;

            remove(&c_gate);
            let first = pid(&engine, "c");
            match during {
                During::DirectRestart => engine.restart_process("c", "c").await.unwrap(),
                During::Crash => kill(first),
            }
            let booting = until_respawned(&mut engine, "c", first).await;

            touch(&go);
            assert!(engine.wait_for_tasks().await);
            tick(&mut engine, 3).await;
            assert_untouched(&engine, "c", booting);
            assert!(engine.groups["c"].holds[0].is_owed(), "{during:?}");

            let behind = pid(&engine, "d");
            touch(&c_gate);
            until_respawned(&mut engine, "c", booting).await;
            until_respawned(&mut engine, "d", behind).await;
            settle(&mut engine, &["a", "c", "d"]).await;

            engine.shutdown().await.unwrap();
        }
    }

    /// A direct restart or an exit respawns the service while the run that took a held restart's
    /// place is still in progress. A timeout of that respawn skips no dependent, since the run's
    /// pass restarts the service again. The run's failure fails the group. Catches a spawn that
    /// ends the run's place, so the timeout fails the group under a build that is about to replace
    /// the boot.
    #[tokio::test]
    async fn a_respawn_during_the_replacing_run_does_not_fail_the_group_on_a_timeout() {
        for (during, passes) in [
            (During::DirectRestart, true),
            (During::Crash, true),
            (During::DirectRestart, false),
            (During::Crash, false),
        ] {
            let case = format!("{during:?} passes={passes}");
            let dir = TempDir::new().unwrap();
            let [gate, go, fail, trace] =
                ["gate", "go", "fail", "trace"].map(|n| dir.path().join(n));
            touch(&go);
            touch(&gate);
            let mut group = held_group("a", &[], &gate);
            group.tasks = vec![TaskCommand::new("build", held_open(&trace, &go, &fail))];
            let mut engine = create_test_engine(vec![group, service_group("d", &["a"])]);
            spawned(&mut engine, &["a"]).await;
            settle(&mut engine, &["a", "d"]).await;

            remove(&gate);
            engine.restart_process("a", "a").await.unwrap();
            until_status(&mut engine, "a", ProcessStatus::Starting).await;

            let old = pid(&engine, "a");
            save(&mut engine, "x.a").await;
            assert!(engine.wait_for_tasks().await, "{case}");
            tick(&mut engine, 3).await;
            assert_untouched(&engine, "a", old);

            remove(&go);
            save(&mut engine, "x.a").await;
            until_running(&mut engine, "a:build").await;
            assert!(engine.groups["a"].holds[0].replaced, "{case}");

            match during {
                During::DirectRestart => {
                    touch(&gate);
                    until_status(&mut engine, "a", ProcessStatus::Running).await;
                    remove(&gate);
                    engine.restart_process("a", "a").await.unwrap();
                }
                During::Crash => kill(old),
            }
            let booting = until_respawned(&mut engine, "a", old).await;

            expire_service(&mut engine, "a").await;
            tick(&mut engine, 3).await;
            assert!(engine.running_tasks.contains("a:build"), "{case}");
            assert_ne!(group_status(&engine, "a"), GroupStatus::Failed, "{case}");
            assert_ne!(group_status(&engine, "d"), GroupStatus::Skipped, "{case}");

            if !passes {
                touch(&fail);
            }
            touch(&go);
            assert_eq!(engine.wait_for_tasks().await, passes, "{case}");

            if passes {
                until_respawned(&mut engine, "a", booting).await;
                touch(&gate);
                settle(&mut engine, &["a", "d"]).await;
            } else {
                until_group(&mut engine, "a", GroupStatus::Failed).await;
                assert_untouched(&engine, "a", booting);
            }

            engine.shutdown().await.unwrap();
        }
    }

    /// An exit that answers a held save restarts the groups behind, once, after the respawn is
    /// ready. Catches a cascade that stays in the record the spawn settled.
    #[tokio::test]
    async fn a_respawn_that_answers_a_held_save_restarts_the_groups_behind() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");
        touch(&gate);
        let mut engine = create_test_engine(vec![
            held_group("a", &[], &gate),
            service_group("b", &["a"]),
        ]);
        spawned(&mut engine, &["a"]).await;
        settle(&mut engine, &["a", "b"]).await;

        remove(&gate);
        let first = pid(&engine, "a");
        kill(first);
        let booting = until_respawned(&mut engine, "a", first).await;
        let behind = pid(&engine, "b");
        save(&mut engine, "x.a").await;
        assert_untouched(&engine, "a", booting);

        kill(booting);
        until_respawned(&mut engine, "a", booting).await;
        tick(&mut engine, 5).await;
        assert_untouched(&engine, "b", behind);

        touch(&gate);
        let respawns = count_respawns(&mut engine, "b", behind, |e| {
            has_nothing_waiting(e, &["a", "b"]) && pid(e, "b") != behind
        })
        .await;
        assert_eq!(respawns, 1);

        engine.shutdown().await.unwrap();
    }

    /// A crash after a failed run owes the groups behind nothing, as it does with no hold. Catches a
    /// cascade that outlasts the record it belonged to.
    #[tokio::test]
    async fn a_failed_run_leaves_no_cascade_behind_for_a_later_crash() {
        for hold in [RestartHold::Off, RestartHold::UntilReady] {
            let case = format!("{hold:?}");
            let dir = TempDir::new().unwrap();
            let [gate, go, fail, trace] =
                ["gate", "go", "fail", "trace"].map(|n| dir.path().join(n));
            touch(&go);
            touch(&gate);
            let mut a = held_group_with("a", &[], &gate, hold);
            a.tasks = vec![TaskCommand::new("build", held_open(&trace, &go, &fail))];
            let mut engine = create_test_engine(vec![a, service_group("b", &["a"])]);
            spawned(&mut engine, &["a"]).await;
            settle(&mut engine, &["a", "b"]).await;

            // Boot again, so that a passing run finds the window open.
            remove(&gate);
            let first = pid(&engine, "a");
            kill(first);
            until_respawned(&mut engine, "a", first).await;
            save(&mut engine, "x.a").await;
            assert!(engine.wait_for_tasks().await, "{case}");
            tick(&mut engine, 3).await;

            touch(&fail);
            save(&mut engine, "x.a").await;
            assert!(!engine.wait_for_tasks().await, "{case}");
            touch(&gate);
            settle(&mut engine, &["b"]).await;
            tick(&mut engine, 10).await;

            // With no hold the first change restarted `a`, so `b` may be owed a restart already.
            let owed = engine.groups["b"].restart.owed.clone();
            let behind = pid(&engine, "b");
            let old = pid(&engine, "a");
            kill(old);
            until_respawned(&mut engine, "a", old).await;
            until_status(&mut engine, "a", ProcessStatus::Running).await;
            tick(&mut engine, 10).await;
            assert_eq!(pid(&engine, "b"), behind, "{case}");
            assert_eq!(engine.groups["b"].restart.owed, owed, "{case}");

            engine.shutdown().await.unwrap();
        }
    }

    /// A group with no tasks whose waiting change a failed dependency frees says that its restart
    /// goes out, and a held one does not. Catches the line lost, and claimed for a held restart.
    #[tokio::test]
    async fn a_freed_change_without_tasks_says_its_restart_goes_out_unless_held() {
        for holds in [false, true] {
            let dir = TempDir::new().unwrap();
            let [a_gate, c_gate] = ["a", "c"].map(|n| dir.path().join(n));
            touch(&a_gate);
            let hold = if holds {
                RestartHold::UntilReady
            } else {
                RestartHold::Off
            };
            // `c` outlasts the reading that fails `a`, so its window is still open at the plan.
            let mut c = held_group_with("c", &["a"], &c_gate, hold.clone());
            c.services = vec![gated_for("c", &c_gate, 300_000).with_restart_hold(hold)];
            let mut engine = create_test_engine(vec![gated_group("a", &[], &a_gate), c]);
            spawned(&mut engine, &["a", "c"]).await;

            remove(&a_gate);
            save(&mut engine, "x.a").await;
            save(&mut engine, "x.c").await;
            assert_eq!(logged(&mut engine, "c", "restart waits for"), 1);
            expire(&mut engine, "a").await;
            tick(&mut engine, 3).await;

            let line = logged(&mut engine, "c", "restart goes out");
            assert_eq!(line, usize::from(!holds), "holds={holds}");
            let waits = logged(&mut engine, "c", "restart waits for");
            assert_eq!(waits, 2, "holds={holds}: the wait for `a` is said again");
            assert_eq!(
                engine.groups["c"].holds[0].is_owed(),
                holds,
                "holds={holds}"
            );

            // What is said last is the wait for the dependency's restart, which is still owed.
            let told = engine.groups["c"].restart.told.as_deref();
            assert_eq!(
                told,
                Some("restart waits for 'a', which failed"),
                "holds={holds}"
            );

            engine.shutdown().await.unwrap();
        }
    }

    /// The service half of a restart signals a held service or records the restart, as its trigger
    /// says. Catches a hold skipped because of which function was called.
    #[tokio::test]
    async fn a_single_service_restart_holds_or_signals_by_its_trigger() {
        for skips in [false, true] {
            let dir = TempDir::new().unwrap();
            let gate = dir.path().join("gate");
            let mut engine = create_test_engine(vec![held_group("a", &[], &gate)]);
            spawned(&mut engine, &["a"]).await;

            let old = pid(&engine, "a");
            engine.restart_service("a", 0, false, skips).await;
            assert_eq!(signalled(&engine, "a"), skips);

            if !skips {
                assert!(engine.groups["a"].holds[0].save);
                touch(&gate);
            }
            until_respawned(&mut engine, "a", old).await;

            engine.shutdown().await.unwrap();
        }
    }

    /// A pass with a save's restart owed leaves the group short of `Ready` while nothing can send
    /// the restart, as behind a dependency that a reload is rebuilding. Catches a `Ready` recorded
    /// for a boot about to be replaced.
    #[tokio::test]
    async fn a_pass_with_an_owed_save_is_not_ready() {
        let dir = TempDir::new().unwrap();
        let [a_gate, c_gate] = ["a", "c"].map(|n| dir.path().join(n));
        touch(&a_gate);
        let mut a = gated_group("a", &[], &a_gate);
        let c = held_group("c", &["a"], &c_gate);
        let mut engine = create_test_engine(vec![a.clone(), c.clone()]);
        spawned(&mut engine, &["a", "c"]).await;

        let old = pid(&engine, "c");
        save(&mut engine, "x.c").await;
        remove(&a_gate);
        a.services[0].command = "sleep 31".to_string();
        let evaluated = engine.evaluated.clone();
        engine
            .apply_prepared(Prepared {
                config: test_config(vec![a, c]),
                evaluated,
            })
            .await;

        touch(&c_gate);
        until_status(&mut engine, "c", ProcessStatus::Running).await;
        tick(&mut engine, 5).await;
        assert_untouched(&engine, "c", old);
        assert_eq!(group_status(&engine, "c"), GroupStatus::Running);

        touch(&a_gate);
        until_respawned(&mut engine, "c", old).await;

        engine.shutdown().await.unwrap();
    }

    /// While a dependency restarts, a group sends no held restart, and none fails or settles it.
    /// The release leads to one restart. Catches a restart sent against a dependency that is down.
    #[tokio::test]
    async fn a_dependency_that_restarts_keeps_a_held_restart_back() {
        for startup in [true, false] {
            let dir = TempDir::new().unwrap();
            let [a_gate, c_gate] = ["a", "c"].map(|n| dir.path().join(n));
            touch(&a_gate);
            let c = held_group("c", &["a"], &c_gate);
            let mut engine = create_test_engine(vec![
                gated_group("a", &[], &a_gate),
                c,
                service_group("d", &["c"]),
            ]);
            spawned(&mut engine, &["a", "c"]).await;
            if !startup {
                touch(&c_gate);
                settle(&mut engine, &["a", "c", "d"]).await;
                remove(&c_gate);
                engine.restart_process("c", "c").await.unwrap();
                until_status(&mut engine, "c", ProcessStatus::Starting).await;
            }

            let old = pid(&engine, "c");
            save(&mut engine, "x.c").await;
            assert_untouched(&engine, "c", old);
            let (c, d) = (group_status(&engine, "c"), group_status(&engine, "d"));
            remove(&a_gate);
            save(&mut engine, "x.a").await;

            // The window of `c` times out during the wait.
            expire_service(&mut engine, "c").await;
            tick(&mut engine, 3).await;
            assert_untouched(&engine, "c", old);
            assert_eq!(group_status(&engine, "c"), c, "startup={startup}");
            assert_eq!(group_status(&engine, "d"), d, "startup={startup}");

            touch(&a_gate);
            let respawns = count_respawns(&mut engine, "c", old, |e| {
                pid(e, "c").is_some() && pid(e, "c") != old
            })
            .await;
            assert_eq!(respawns, 1, "startup={startup}");
            touch(&c_gate);
            settle(&mut engine, &["a", "c", "d"]).await;

            engine.shutdown().await.unwrap();
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Answer {
        Passes,
        TimesOut,
    }

    /// Behind a failed dependency a pass settles the group and a timeout fails it. A save's restart
    /// still goes out by the hold's rules, while the dependency's restart stays owed. No group
    /// behind starts while the save's restart is owed. Catches a save that waits for a broken
    /// dependency, and a dependent started against a service about to go down.
    #[tokio::test]
    async fn behind_a_failed_dependency_a_save_goes_out_by_the_hold() {
        for (answer, saved_too) in [
            (Answer::Passes, false),
            (Answer::TimesOut, false),
            (Answer::Passes, true),
            (Answer::TimesOut, true),
        ] {
            let case = format!("{answer:?} saved={saved_too}");
            let dir = TempDir::new().unwrap();
            let [a_gate, c_gate] = ["a", "c"].map(|n| dir.path().join(n));
            touch(&a_gate);
            let mut a = service_group("a", &[]);
            a.services = vec![gated_for("a", &a_gate, 30_000)];
            let c = held_group("c", &["a"], &c_gate);
            let mut engine = create_test_engine(vec![a, c, service_group("d", &["c"])]);
            spawned(&mut engine, &["a", "c"]).await;

            // `c` is owed a restart for `a`, and `a` then fails.
            remove(&a_gate);
            save(&mut engine, "x.a").await;
            let held = pump_until(&mut engine, |e| {
                e.groups["a"].pending_starts[0].is_none() && pid(e, "a").is_some()
            })
            .await;
            assert!(held, "{case}");
            for _ in 0..200 {
                engine
                    .check_services_at(Instant::now() + Duration::from_secs(45))
                    .await
                    .unwrap();
                if group_status(&engine, "a") == GroupStatus::Failed {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(group_status(&engine, "a"), GroupStatus::Failed, "{case}");
            assert!(engine.groups["c"].restart.owed.is_some(), "{case}");

            let old = pid(&engine, "c");
            if saved_too {
                save(&mut engine, "x.c").await;
            }
            assert_untouched(&engine, "c", old);
            tick(&mut engine, 3).await;
            assert_eq!(group_status(&engine, "d"), GroupStatus::Waiting, "{case}");

            match answer {
                Answer::Passes => touch(&c_gate),
                Answer::TimesOut => expire_service(&mut engine, "c").await,
            }

            if saved_too {
                // The restart goes out on the pass, and nothing behind `c` started for the old boot.
                let out =
                    pump_until(&mut engine, |e| signalled(e, "c") || pid(e, "c") != old).await;
                assert!(out, "{case}");
                assert_eq!(group_status(&engine, "d"), GroupStatus::Waiting, "{case}");
                if answer == Answer::Passes {
                    remove(&c_gate);
                }

                let second = until_respawned(&mut engine, "c", old).await;
                tick(&mut engine, 5).await;
                assert_eq!(group_status(&engine, "d"), GroupStatus::Waiting, "{case}");
                touch(&c_gate);
                until_group(&mut engine, "c", GroupStatus::Ready).await;
                tick(&mut engine, 5).await;
                assert_eq!(pid(&engine, "c"), second, "{case}");
            } else {
                let settled = if answer == Answer::Passes {
                    GroupStatus::Ready
                } else {
                    GroupStatus::Failed
                };
                until_group(&mut engine, "c", settled).await;
                tick(&mut engine, 5).await;
                assert_untouched(&engine, "c", old);
            }
            assert!(
                engine.groups["c"].restart.owed.is_some()
                    || engine.groups["c"].holds[0].dependency.is_some(),
                "{case}: the restart for `a` is still owed"
            );

            engine.shutdown().await.unwrap();
        }
    }

    /// A task of `a` that fails before `a` restarts leaves `c` owed only its save's restart.
    #[tokio::test]
    async fn a_failed_task_of_the_dependency_leaves_only_the_save_owed() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");
        let mut a = service_group("a", &[]);
        a.tasks = vec![TaskCommand::new("build", "false")];
        let mut engine = create_test_engine(vec![a, held_group("c", &["a"], &gate)]);
        engine.startup().await.unwrap();
        assert!(!engine.wait_for_tasks().await);

        // The failed first run skipped `c`, so its service is started by name.
        engine.groups.get_mut("c").unwrap().services_started = true;
        engine.restart_process("c", "c").await.unwrap();
        until_status(&mut engine, "c", ProcessStatus::Starting).await;

        let old = pid(&engine, "c");
        save(&mut engine, "x.a").await;
        assert!(!engine.wait_for_tasks().await);
        save(&mut engine, "x.c").await;
        assert_untouched(&engine, "c", old);
        assert!(engine.groups["c"].restart.owed.is_none());
        assert!(engine.groups["c"].holds[0].dependency.is_none());
        assert!(engine.groups["c"].holds[0].save);

        engine.shutdown().await.unwrap();
    }

    /// A change that a failed dependency frees begins before the earlier timeout of its group
    /// settles. Without tasks the signal goes out, and the respawn decides. With tasks the run
    /// begins first, and the timeout then fails the group unless a restart was withheld before the
    /// wait. Catches a timeout settled ahead of the change, and a held record that stops counting.
    #[tokio::test]
    async fn a_freed_change_begins_before_an_earlier_timeout() {
        for (tasks, record) in [(false, false), (false, true), (true, false), (true, true)] {
            let case = format!("tasks={tasks} record={record}");
            let dir = TempDir::new().unwrap();
            let [a_gate, c_gate, go, fail, trace] =
                ["a", "c", "go", "fail", "trace"].map(|n| dir.path().join(n));
            touch(&a_gate);
            touch(&go);
            let mut a = service_group("a", &[]);
            a.services = vec![gated_for("a", &a_gate, 600_000)];
            let mut c = held_group("c", &["a"], &c_gate);
            if tasks {
                c.tasks = vec![TaskCommand::new("build", held_open(&trace, &go, &fail))];
            }
            let mut engine = create_test_engine(vec![a, c, service_group("d", &["c"])]);
            spawned(&mut engine, &["a", "c"]).await;
            assert!(engine.wait_for_tasks().await);
            tick(&mut engine, 3).await;

            let old = pid(&engine, "c");
            if record {
                save(&mut engine, "x.c").await;
                assert!(engine.wait_for_tasks().await);
                tick(&mut engine, 3).await;
                assert!(engine.groups["c"].holds[0].save, "{case}");
            }
            if tasks {
                remove(&go);
            }
            remove(&a_gate);
            save(&mut engine, "x.a").await;
            save(&mut engine, "x.c").await;
            expire_service(&mut engine, "c").await;
            assert_ne!(group_status(&engine, "a"), GroupStatus::Failed, "{case}");

            // One tick at a time, so a timeout settled ahead of the change would show.
            let mut begun = false;
            for _ in 0..200 {
                engine
                    .check_services_at(Instant::now() + Duration::from_secs(900))
                    .await
                    .unwrap();
                begun = engine.running_tasks.contains("c:build")
                    || signalled(&engine, "c")
                    || pid(&engine, "c") != old;
                if begun {
                    break;
                }
                assert_ne!(group_status(&engine, "c"), GroupStatus::Failed, "{case}");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(begun, "{case}");

            if tasks && !record {
                until_group(&mut engine, "c", GroupStatus::Failed).await;
                assert_eq!(group_status(&engine, "d"), GroupStatus::Skipped, "{case}");
                assert_untouched(&engine, "c", old);
                touch(&go);
            } else {
                tick(&mut engine, 3).await;
                assert_eq!(group_status(&engine, "c"), GroupStatus::Running, "{case}");
                assert_eq!(group_status(&engine, "d"), GroupStatus::Waiting, "{case}");

                touch(&go);
                until_respawned(&mut engine, "c", old).await;
                touch(&c_gate);
                until_group(&mut engine, "c", GroupStatus::Ready).await;
            }

            engine.shutdown().await.unwrap();
        }
    }

    /// A duration that began before a wait keeps running through it, and one that only the wait
    /// delayed starts when the wait ends. Catches a clock the wait restarts, and one it eats up.
    #[tokio::test]
    async fn a_duration_is_measured_from_the_first_withheld_signal_around_a_wait() {
        for before in [true, false] {
            let dir = TempDir::new().unwrap();
            let [a_gate, c_gate] = ["a", "c"].map(|n| dir.path().join(n));
            touch(&a_gate);
            let limit = Duration::from_secs(40);
            let c = held_group_with("c", &["a"], &c_gate, RestartHold::AtMost(limit));
            let mut engine = create_test_engine(vec![gated_group("a", &[], &a_gate), c]);
            spawned(&mut engine, &["a", "c"]).await;

            let old = pid(&engine, "c");
            if before {
                save(&mut engine, "x.c").await;
            }
            let first = engine.groups["c"].holds[0].since;
            assert_eq!(first.is_some(), before);

            remove(&a_gate);
            save(&mut engine, "x.a").await;
            save(&mut engine, "x.c").await;
            tick(&mut engine, 3).await;
            assert_eq!(engine.groups["c"].holds[0].since, first, "before={before}");

            let released = Instant::now();
            touch(&a_gate);
            let owed =
                pump_until(&mut engine, |e| e.groups["c"].holds[0].dependency.is_some()).await;
            assert!(owed, "before={before}");

            let since = engine.groups["c"].holds[0].since.unwrap();
            match first {
                Some(first) => assert_eq!(since, first),
                None => assert!(since >= released, "the wait used the duration up"),
            }

            engine
                .check_services_at(since + limit - Duration::from_millis(1))
                .await
                .unwrap();
            assert_untouched(&engine, "c", old);
            engine.check_services_at(since + limit).await.unwrap();
            assert!(signalled(&engine, "c"), "before={before}");

            engine.shutdown().await.unwrap();
        }
    }

    /// A direct restart settles a save's restart that was owed already, and not a change that
    /// joined the wait. Catches a restart sent twice, and a waiting change that is dropped.
    #[tokio::test]
    async fn a_direct_restart_keeps_a_change_that_joined_the_wait() {
        let dir = TempDir::new().unwrap();
        let [a_gate, c_gate] = ["a", "c"].map(|n| dir.path().join(n));
        touch(&a_gate);
        let c = held_group("c", &["a"], &c_gate);
        let mut engine = create_test_engine(vec![gated_group("a", &[], &a_gate), c]);
        spawned(&mut engine, &["a", "c"]).await;

        save(&mut engine, "x.c").await;
        remove(&a_gate);
        save(&mut engine, "x.a").await;
        save(&mut engine, "x.c").await;

        let old = pid(&engine, "c");
        engine.restart_process("c", "c").await.unwrap();
        until_respawned(&mut engine, "c", old).await;
        assert!(!engine.groups["c"].holds[0].save);
        assert!(engine.groups["c"].restart.waiting_change.is_some());

        touch(&c_gate);
        touch(&a_gate);
        settle(&mut engine, &["a", "c"]).await;

        engine.shutdown().await.unwrap();
    }

    /// A held service that keeps exiting while only a dependency's restart is owed keeps its
    /// backoff, during a wait and behind a failed dependency. Catches an exit turned into a
    /// planned start, which respawns with no backoff for as long as the dependency is away.
    #[tokio::test]
    async fn an_exit_with_only_a_dependency_restart_owed_keeps_its_backoff() {
        for failed in [false, true] {
            let dir = TempDir::new().unwrap();
            let [a_gate, c_gate] = ["a", "c"].map(|n| dir.path().join(n));
            touch(&a_gate);
            let c = held_group("c", &["a"], &c_gate);
            let mut engine = create_test_engine(vec![gated_group("a", &[], &a_gate), c]);
            spawned(&mut engine, &["a", "c"]).await;

            save(&mut engine, "x.a").await;
            let owed =
                pump_until(&mut engine, |e| e.groups["c"].holds[0].dependency.is_some()).await;
            assert!(owed);

            remove(&a_gate);
            save(&mut engine, "x.a").await;
            if failed {
                expire(&mut engine, "a").await;
            }

            let old = pid(&engine, "c");
            kill(old);
            let gone = pump_until(&mut engine, |e| pid(e, "c") != old).await;
            assert!(gone);
            let start = engine.groups["c"].pending_starts[0].as_ref().unwrap();
            assert_eq!(
                start.cause,
                super::super::starts::StartCause::Crash,
                "failed={failed}"
            );

            // The restart for `a` outlives the respawn, and goes out once `a` is ready.
            let second = until_respawned(&mut engine, "c", old).await;
            assert!(
                engine.groups["c"].restart.owed.is_some()
                    || engine.groups["c"].holds[0].dependency.is_some(),
                "failed={failed}"
            );
            touch(&c_gate);
            touch(&a_gate);
            if failed {
                engine.restart_process("a", "a").await.unwrap();
            }
            until_respawned(&mut engine, "c", second).await;

            engine.shutdown().await.unwrap();
        }
    }

    /// A manual restart of the group during a wait acts at once, and leaves the dependency's
    /// restart owed.
    #[tokio::test]
    async fn a_manual_restart_during_a_wait_keeps_the_dependency_restart_owed() {
        let dir = TempDir::new().unwrap();
        let [a_gate, c_gate] = ["a", "c"].map(|n| dir.path().join(n));
        touch(&a_gate);
        let c = held_group("c", &["a"], &c_gate);
        let mut engine = create_test_engine(vec![gated_group("a", &[], &a_gate), c]);
        spawned(&mut engine, &["a", "c"]).await;

        remove(&a_gate);
        save(&mut engine, "x.a").await;
        let old = pid(&engine, "c");
        engine.restart_group("c").await.unwrap();
        assert!(signalled(&engine, "c"));

        let second = until_respawned(&mut engine, "c", old).await;
        assert!(engine.groups["c"].restart.owed.is_some());

        touch(&c_gate);
        touch(&a_gate);
        until_respawned(&mut engine, "c", second).await;
        settle(&mut engine, &["a", "c"]).await;

        engine.shutdown().await.unwrap();
    }

    /// A process that exits between a poll and the release keeps its record, so the poll that sees
    /// the exit still knows what was owed. Catches a record dropped for an exit nobody has seen.
    #[tokio::test]
    async fn an_exit_nobody_has_seen_keeps_the_owed_restart() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");
        let mut engine = create_test_engine(vec![held_group("a", &[], &gate)]);
        spawned(&mut engine, &["a"]).await;

        save(&mut engine, "x.a").await;
        kill(pid(&engine, "a"));
        while engine.groups.get_mut("a").unwrap().services[0].is_running() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        engine.release_held_restarts(Instant::now(), Stopping::NONE);
        assert!(engine.groups["a"].holds[0].save);

        engine.shutdown().await.unwrap();
    }

    /// A held restart waits while a reload is stopping the group. Catches a signal sent to a
    /// service the reload is replacing.
    #[tokio::test]
    async fn a_held_restart_waits_while_the_group_is_stopping() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");
        let mut engine = create_test_engine(vec![held_group("a", &[], &gate)]);
        spawned(&mut engine, &["a"]).await;

        save(&mut engine, "x.a").await;
        engine.groups.get_mut("a").unwrap().services[0].abandon_readiness();
        let stopping = vec!["a".to_string()];
        engine.release_held_restarts(Instant::now(), Stopping::new(&stopping));
        assert!(engine.owed_service_actions.is_empty());

        engine.release_held_restarts(Instant::now(), Stopping::NONE);
        assert_eq!(engine.owed_service_actions.len(), 1);

        engine.shutdown().await.unwrap();
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Route {
        Save,
        SaveWithTasks,
        TaskRestart,
        CascadeWithoutTasks,
        CascadeWithTasks,
        CascadeFromManualRestart,
        GroupRestart,
        RestartAll,
        ServiceRestart,
    }

    /// Each route that restarts a booting service holds or signals by who asked. A restart by name
    /// of the group or service goes out at once, and everything else is held. Catches a cascade
    /// that cuts a boot short, and an explicit request that is kept waiting.
    #[tokio::test]
    async fn each_route_holds_or_signals() {
        for route in [
            Route::Save,
            Route::SaveWithTasks,
            Route::TaskRestart,
            Route::CascadeWithoutTasks,
            Route::CascadeWithTasks,
            Route::CascadeFromManualRestart,
            Route::GroupRestart,
            Route::RestartAll,
            Route::ServiceRestart,
        ] {
            let dir = TempDir::new().unwrap();
            let gate = dir.path().join("gate");
            let mut b = held_group("b", &["a"], &gate);
            if matches!(
                route,
                Route::SaveWithTasks | Route::TaskRestart | Route::CascadeWithTasks
            ) {
                b.tasks = vec![TaskCommand::new("build", "true")];
            }
            let mut engine = create_test_engine(vec![service_group("a", &[]), b]);
            spawned(&mut engine, &["a", "b"]).await;
            assert!(engine.wait_for_tasks().await);
            tick(&mut engine, 3).await;

            let old = pid(&engine, "b");
            let mut cut = false;
            match route {
                Route::Save | Route::SaveWithTasks => save(&mut engine, "x.b").await,
                Route::TaskRestart => engine.restart_process("b", "build").await.unwrap(),
                Route::CascadeWithoutTasks | Route::CascadeWithTasks => {
                    save(&mut engine, "x.a").await
                }
                Route::CascadeFromManualRestart => engine.restart_group("a").await.unwrap(),
                Route::GroupRestart => {
                    engine.restart_group("b").await.unwrap();
                    cut = true;
                }
                Route::RestartAll => {
                    engine.restart_all().await.unwrap();
                    cut = true;
                }
                Route::ServiceRestart => {
                    engine.restart_process("b", "b").await.unwrap();
                    cut = true;
                }
            }

            let moved = pump_until(&mut engine, |e| {
                signalled(e, "b") || pid(e, "b") != old || e.groups["b"].holds[0].is_owed()
            })
            .await;
            assert!(moved, "{route:?}: {:?}", engine.state().groups);
            tick(&mut engine, 5).await;
            assert_eq!(pid(&engine, "b") != old, cut, "{route:?}");

            touch(&gate);
            until_respawned(&mut engine, "b", old).await;

            engine.shutdown().await.unwrap();
        }
    }

    /// A group behind a held service restarts once, after the respawn is ready, as it does behind
    /// a service that does not hold.
    #[tokio::test]
    async fn a_group_behind_a_held_service_restarts_once_after_its_respawn() {
        for holds in [true, false] {
            let dir = TempDir::new().unwrap();
            let gate = dir.path().join("gate");
            let hold = if holds {
                RestartHold::UntilReady
            } else {
                RestartHold::Off
            };
            let b = held_group_with("b", &["a"], &gate, hold);
            let mut engine = create_test_engine(vec![
                service_group("a", &[]),
                b,
                service_group("c", &["a", "b"]),
            ]);
            spawned(&mut engine, &["a", "b"]).await;
            touch(&gate);
            settle(&mut engine, &["a", "b", "c"]).await;

            // `b` is put back into its boot by name, and `a` is saved during it.
            remove(&gate);
            let first = pid(&engine, "b");
            engine.restart_process("b", "b").await.unwrap();
            let booting = until_respawned(&mut engine, "b", first).await;

            let old = pid(&engine, "c");
            save(&mut engine, "x.a").await;
            tick(&mut engine, 10).await;
            assert_eq!(pid(&engine, "b") == booting, holds);
            assert_untouched(&engine, "c", old);

            touch(&gate);
            let mut behind = None;
            let respawns = count_respawns(&mut engine, "c", old, |e| {
                if signalled(e, "c") && behind.is_none() {
                    behind = Some(status(e, "b"));
                }

                has_nothing_waiting(e, &["a", "b", "c"]) && pid(e, "c") != old
            })
            .await;
            assert_eq!(respawns, 1, "holds={holds}");
            assert_eq!(behind, Some(ProcessStatus::Running), "holds={holds}");
            assert_ne!(pid(&engine, "b"), booting);

            engine.shutdown().await.unwrap();
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum ByName {
        DuringARun,
        AfterAFailedRun,
    }

    /// A manual restart of the group during a file change's run is immediate. So is one that finds
    /// the run already failed, with the rerun still to come. Catches a later run that forgets the
    /// request.
    #[tokio::test]
    async fn a_manual_group_restart_during_a_run_is_immediate() {
        for case in [ByName::DuringARun, ByName::AfterAFailedRun] {
            let dir = TempDir::new().unwrap();
            let [gate, go, fail, trace] =
                ["gate", "go", "fail", "trace"].map(|n| dir.path().join(n));
            touch(&go);
            let mut command = held_open(&trace, &go, &fail);
            if case == ByName::AfterAFailedRun {
                // The second run of the task fails. The first is the startup, and the third is the
                // rerun that the manual restart queues.
                command = format!("{command} && test $(wc -l < '{}') -ne 2", trace.display());
            }
            let mut group = held_group("a", &[], &gate);
            group.tasks = vec![TaskCommand::new("build", command)];
            let mut engine = create_test_engine(vec![group]);
            spawned(&mut engine, &["a"]).await;
            assert!(engine.wait_for_tasks().await, "{case:?}");

            let old = pid(&engine, "a");
            remove(&go);
            save(&mut engine, "x.a").await;
            until_running(&mut engine, "a:build").await;
            let started = pump_until(&mut engine, |_| read_trace(&trace).len() == 2).await;
            assert!(started, "{case:?}");

            // The run ends, and nothing drains it before the restart.
            if case == ByName::AfterAFailedRun {
                touch(&go);
                let over = tokio::time::timeout(Duration::from_secs(5), async {
                    while !engine.task_groups.is_empty() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                });
                over.await.expect("the failed run never ended");
            }
            engine.restart_group("a").await.unwrap();

            assert_untouched(&engine, "a", old);
            touch(&go);
            let cut = pump_until(&mut engine, |e| signalled(e, "a") || pid(e, "a") != old).await;
            assert!(cut, "{case:?}: {:?}", engine.state().groups);

            engine.shutdown().await.unwrap();
        }
    }

    /// A restart of every group is immediate for a dependent that first waits for its dependency.
    /// Catches a request forgotten while the group is parked.
    #[tokio::test]
    async fn a_restart_of_every_group_reaches_a_waiting_dependent_at_once() {
        let dir = TempDir::new().unwrap();
        let [a_gate, c_gate] = ["a", "c"].map(|n| dir.path().join(n));
        touch(&a_gate);
        let c = held_group("c", &["a"], &c_gate);
        let mut engine = create_test_engine(vec![gated_group("a", &[], &a_gate), c]);
        spawned(&mut engine, &["a", "c"]).await;

        let old = pid(&engine, "c");
        remove(&a_gate);
        engine.restart_all().await.unwrap();
        assert_eq!(group_status(&engine, "c"), GroupStatus::Waiting);
        assert_untouched(&engine, "c", old);

        touch(&a_gate);
        until_respawned(&mut engine, "c", old).await;

        engine.shutdown().await.unwrap();
    }

    /// A manual group restart that finds the service down leaves no later save unheld. Catches a
    /// request that stays set after the start it asked for.
    #[tokio::test]
    async fn a_manual_restart_of_a_service_that_is_down_leaves_later_saves_held() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");
        let mut engine = create_test_engine(vec![held_group("a", &[], &gate)]);
        spawned(&mut engine, &["a"]).await;

        let old = pid(&engine, "a");
        kill(old);
        let gone = pump_until(&mut engine, |e| pid(e, "a") != old).await;
        assert!(gone);
        engine.restart_group("a").await.unwrap();
        let second = until_respawned(&mut engine, "a", old).await;

        save(&mut engine, "x.a").await;
        tick(&mut engine, 3).await;
        assert_untouched(&engine, "a", second);

        engine.shutdown().await.unwrap();
    }

    /// A service with no hold set is signalled while `Starting`.
    #[tokio::test]
    async fn an_unset_hold_is_signalled_while_starting() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");
        let mut engine = create_test_engine(vec![gated_group("a", &[], &gate)]);
        spawned(&mut engine, &["a"]).await;

        assert_eq!(status(&engine, "a"), ProcessStatus::Starting);
        save(&mut engine, "x.a").await;
        assert!(signalled(&engine, "a"));
        assert_eq!(logged(&mut engine, "a", "restarting"), 1);

        engine.shutdown().await.unwrap();
    }

    /// What status says the restart of one service of the group waits for.
    fn owed_at(engine: &mut Engine, group: &str, idx: usize) -> Option<String> {
        engine.status_snapshot().groups[group].services[idx]
            .restart_owed
            .clone()
    }

    fn owed(engine: &mut Engine, group: &str) -> Option<String> {
        owed_at(engine, group, 0)
    }

    fn says(text: &str) -> Option<String> {
        Some(text.to_string())
    }

    /// A service command that ignores its stop signal until `release` exists. A process started
    /// after that sleeps as any other does.
    fn stubborn(release: &Path) -> String {
        let dir = release.parent().unwrap_or(release);

        format!(
            "if [ -f '{release}' ]; then exec sleep 30; fi; trap '' TERM; \
             while [ -d '{dir}' ] && [ ! -f '{release}' ]; do sleep 0.02; done",
            release = release.display(),
            dir = dir.display(),
        )
    }

    /// Kill one service and reap it with no exit recorded, so it is down with no start planned.
    async fn gone(engine: &mut Engine, group: &str, idx: usize) {
        let group = engine.groups.get_mut(group).unwrap();
        kill(group.services[idx].pid());

        while group.services[idx].check().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        group.state.services[idx].pid = None;
    }

    /// Status says that a held restart is owed, and for how long at most, from the save to the
    /// respawn. Catches a field that is never set, or that stays after the restart.
    #[tokio::test]
    async fn status_says_what_a_held_restart_waits_for() {
        let capped = RestartHold::AtMost(Duration::from_secs(40));
        for (hold, text) in [
            (RestartHold::UntilReady, "waits until the service is ready"),
            (capped, "waits until the service is ready, for at most 40s"),
        ] {
            let dir = TempDir::new().unwrap();
            let gate = dir.path().join("gate");
            let mut engine = create_test_engine(vec![held_group_with("a", &[], &gate, hold)]);
            spawned(&mut engine, &["a"]).await;
            assert_eq!(owed(&mut engine, "a"), None);

            let old = pid(&engine, "a");
            save(&mut engine, "x.a").await;
            assert_eq!(owed(&mut engine, "a"), says(text));

            touch(&gate);
            until_respawned(&mut engine, "a", old).await;
            assert_eq!(owed(&mut engine, "a"), None, "{text}");

            engine.shutdown().await.unwrap();
        }
    }

    /// A service that owes a save's restart and a dependency's names what blocks it now, stage by
    /// stage. Catches the hold named while the dependency is away, and a failed dependency named as
    /// the block of a restart that goes out by the hold.
    #[tokio::test]
    async fn status_names_what_blocks_a_save_and_a_dependency_restart() {
        for fails in [false, true] {
            let dir = TempDir::new().unwrap();
            let [a_gate, c_gate] = ["a", "c"].map(|n| dir.path().join(n));
            touch(&a_gate);
            // The window of `c` outlasts the reading that fails `a`.
            let mut c = held_group("c", &["a"], &c_gate);
            c.services =
                vec![gated_for("c", &c_gate, 300_000).with_restart_hold(RestartHold::UntilReady)];
            let mut engine = create_test_engine(vec![gated_group("a", &[], &a_gate), c]);
            spawned(&mut engine, &["a", "c"]).await;

            let old = pid(&engine, "c");
            save(&mut engine, "x.c").await;
            assert_eq!(
                owed(&mut engine, "c"),
                says("waits until the service is ready")
            );

            remove(&a_gate);
            save(&mut engine, "x.a").await;
            assert_eq!(
                owed(&mut engine, "c"),
                says("waits for 'a'"),
                "fails={fails}"
            );

            if fails {
                expire(&mut engine, "a").await;
                tick(&mut engine, 3).await;
                assert_eq!(
                    owed(&mut engine, "c"),
                    says("waits until the service is ready")
                );

                touch(&c_gate);
                until_respawned(&mut engine, "c", old).await;
                assert_eq!(owed(&mut engine, "c"), says("waits for 'a', which failed"));
            } else {
                touch(&a_gate);
                let held =
                    pump_until(&mut engine, |e| e.groups["c"].holds[0].dependency.is_some()).await;
                assert!(held);
                assert_eq!(
                    owed(&mut engine, "c"),
                    says("waits until the service is ready")
                );

                touch(&c_gate);
                until_respawned(&mut engine, "c", old).await;
                assert_eq!(owed(&mut engine, "c"), None);
            }

            engine.shutdown().await.unwrap();
        }
    }

    /// In a group without services, each task the restart will run carries the field, and an
    /// `on_change_only` task does not. Catches a restart that status cannot show at all.
    #[tokio::test]
    async fn status_shows_an_owed_restart_on_the_tasks_of_a_group_without_services() {
        let dir = TempDir::new().unwrap();
        let a_gate = dir.path().join("a");
        touch(&a_gate);
        let mut c = task_group("c", &["a"], "true");
        let mut on_change = TaskCommand::new("lint", "true");
        on_change.on_change_only = true;
        c.tasks.push(on_change);
        let mut engine = create_test_engine(vec![gated_group("a", &[], &a_gate), c]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "c"]).await;

        let tasks = |engine: &mut Engine| -> Vec<Option<String>> {
            engine.status_snapshot().groups["c"]
                .tasks
                .iter()
                .map(|task| task.restart_owed.clone())
                .collect()
        };
        assert_eq!(tasks(&mut engine), [None, None]);

        remove(&a_gate);
        save(&mut engine, "x.a").await;
        assert_eq!(tasks(&mut engine), [says("waits for 'a'"), None]);

        expire(&mut engine, "a").await;
        tick(&mut engine, 3).await;
        assert_eq!(
            tasks(&mut engine),
            [says("waits for 'a', which failed"), None]
        );

        touch(&a_gate);
        engine.restart_process("a", "a").await.unwrap();
        settle(&mut engine, &["a", "c"]).await;
        assert_eq!(tasks(&mut engine), [None, None]);

        engine.shutdown().await.unwrap();
    }

    /// The field stays past the signal, while the old process exits, until the respawn. Catches a
    /// field that ends with the signal.
    #[tokio::test]
    async fn status_keeps_a_held_restart_until_the_respawn() {
        let dir = TempDir::new().unwrap();
        let [gate, release] = ["gate", "release"].map(|n| dir.path().join(n));
        let mut group = held_group("a", &[], &gate);
        group.services[0].command = stubborn(&release);
        let mut engine = create_test_engine(vec![group]);
        spawned(&mut engine, &["a"]).await;

        let old = pid(&engine, "a");
        save(&mut engine, "x.a").await;
        touch(&gate);
        let out = pump_until(&mut engine, |e| signalled(e, "a")).await;
        assert!(out);
        assert_eq!(
            owed(&mut engine, "a"),
            says("waits for the old process to exit")
        );

        touch(&release);
        until_respawned(&mut engine, "a", old).await;
        assert_eq!(owed(&mut engine, "a"), None);

        engine.shutdown().await.unwrap();
    }

    /// A restart that waited for a dependency stays on each service until its own respawn, with no
    /// hold. Catches the field lost at the plan that settles the group's debt, and lost for a slow
    /// service once its sibling has respawned.
    #[tokio::test]
    async fn status_keeps_a_dependency_restart_until_each_respawn() {
        let dir = TempDir::new().unwrap();
        let [a_gate, release] = ["a", "release"].map(|n| dir.path().join(n));
        touch(&a_gate);
        let mut b = service_group("b", &["a"]);
        b.services[0].command = stubborn(&release);
        b.services
            .push(super::super::tests::svc("plain", "sleep 30"));
        let mut engine = create_test_engine(vec![gated_group("a", &[], &a_gate), b]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "b"]).await;

        let old = pid(&engine, "b");
        let plain = engine.groups["b"].services[1].pid();
        remove(&a_gate);
        save(&mut engine, "x.a").await;
        assert_eq!(owed_at(&mut engine, "b", 0), says("waits for 'a'"));
        assert_eq!(owed_at(&mut engine, "b", 1), says("waits for 'a'"));

        touch(&a_gate);
        let back = pump_until(&mut engine, |e| {
            let pid = e.groups["b"].services[1].pid();
            pid.is_some() && pid != plain
        })
        .await;
        assert!(back);
        assert!(engine.groups["b"].restart.owed.is_none());
        assert_eq!(
            owed_at(&mut engine, "b", 0),
            says("waits for the old process to exit")
        );
        assert_eq!(owed_at(&mut engine, "b", 1), None);

        touch(&release);
        until_respawned(&mut engine, "b", old).await;
        assert_eq!(owed_at(&mut engine, "b", 0), None);

        engine.shutdown().await.unwrap();
    }

    /// A plan settles the group's debt before it signals, and the tick may be cut there. Catches a
    /// state published in between that shows no owed restart.
    #[tokio::test]
    async fn status_shows_an_owed_restart_between_the_plan_and_the_signal() {
        let mut engine =
            create_test_engine(vec![service_group("a", &[]), service_group("b", &["a"])]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "b"]).await;

        engine.groups.get_mut("b").unwrap().restart.owed = Some("a".to_string());
        let planned = engine.plan_service_starts(
            "b",
            false,
            false,
            None,
            TriggerKind::FileChange,
            &mut Default::default(),
        );
        assert_eq!(planned.signals, [(0, TriggerKind::FileChange)]);
        assert!(engine.groups["b"].restart.owed.is_none());
        assert_eq!(
            engine.state().groups["b"].services[0].restart_owed,
            says("waits for the respawn")
        );

        // A queued signal that something supersedes is never sent, so nothing is on its way.
        let generation = engine.groups["b"].generation;
        let mut action = OwedAction::new("b", generation, false, false, TriggerKind::FileChange);
        action.planned = true;
        action.signals = planned.signals;
        engine.owed_service_actions.push_back(action);
        engine.drop_owed_actions("b");
        assert_eq!(owed(&mut engine, "b"), None);

        engine.shutdown().await.unwrap();
    }

    /// A restart behind the group's own startup task says that it waits for that run. Catches a
    /// running build that status does not connect with the owed restart.
    #[tokio::test]
    async fn status_says_a_dependency_restart_waits_for_the_task_run() {
        let dir = TempDir::new().unwrap();
        let [go, fail, trace] = ["go", "fail", "trace"].map(|n| dir.path().join(n));
        touch(&go);
        let mut b = service_group("b", &["a"]);
        b.tasks = vec![TaskCommand::new("build", held_open(&trace, &go, &fail))];
        let mut engine = create_test_engine(vec![service_group("a", &[]), b]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "b"]).await;

        remove(&go);
        save(&mut engine, "x.a").await;
        until_running(&mut engine, "b:build").await;
        assert_eq!(
            owed(&mut engine, "b"),
            says("waits for the group's task run")
        );

        let old = pid(&engine, "b");
        touch(&go);
        assert!(engine.wait_for_tasks().await);
        until_respawned(&mut engine, "b", old).await;
        assert_eq!(owed(&mut engine, "b"), None);

        engine.shutdown().await.unwrap();
    }

    /// A restart that a dependency caused reads as owed while a task run that started during its
    /// hold is in progress, and after that run fails. Catches a field that the run drops.
    #[tokio::test]
    async fn status_says_a_dependency_restart_is_owed_through_a_task_run() {
        for fails in [false, true] {
            let dir = TempDir::new().unwrap();
            let [gate, go, fail, trace] =
                ["gate", "go", "fail", "trace"].map(|n| dir.path().join(n));
            touch(&go);
            let mut c = held_group("c", &["a"], &gate);
            c.tasks = vec![TaskCommand::new("build", held_open(&trace, &go, &fail))];
            let mut engine = create_test_engine(vec![service_group("a", &[]), c]);
            spawned(&mut engine, &["a", "c"]).await;

            let old = pid(&engine, "c");
            save(&mut engine, "x.a").await;
            let held =
                pump_until(&mut engine, |e| e.groups["c"].holds[0].dependency.is_some()).await;
            assert!(held);

            remove(&go);
            if fails {
                touch(&fail);
            }
            save(&mut engine, "x.c").await;
            until_running(&mut engine, "c:build").await;
            assert_eq!(
                owed(&mut engine, "c"),
                says("waits for the group's task run"),
                "fails={fails}"
            );

            touch(&go);
            assert_eq!(engine.wait_for_tasks().await, !fails);
            tick(&mut engine, 3).await;
            assert_eq!(
                owed(&mut engine, "c"),
                says("waits until the service is ready"),
                "fails={fails}"
            );

            touch(&gate);
            until_respawned(&mut engine, "c", old).await;
            assert_eq!(owed(&mut engine, "c"), None, "fails={fails}");

            engine.shutdown().await.unwrap();
        }
    }

    /// Once the signal is out, the spawn waits for the exit alone. A task run that starts then is
    /// not what blocks it. Catches status naming a build that the respawn does not wait for.
    #[tokio::test]
    async fn status_names_the_exit_while_a_newer_run_is_in_progress() {
        let dir = TempDir::new().unwrap();
        let [gate, release, go, fail, trace] =
            ["gate", "release", "go", "fail", "trace"].map(|n| dir.path().join(n));
        touch(&go);
        let mut c = held_group("c", &["a"], &gate);
        c.services[0].command = stubborn(&release);
        c.tasks = vec![TaskCommand::new("build", held_open(&trace, &go, &fail))];
        let mut engine = create_test_engine(vec![service_group("a", &[]), c]);
        spawned(&mut engine, &["a", "c"]).await;

        let old = pid(&engine, "c");
        save(&mut engine, "x.a").await;
        let held = pump_until(&mut engine, |e| e.groups["c"].holds[0].dependency.is_some()).await;
        assert!(held);
        touch(&gate);
        let out = pump_until(&mut engine, |e| signalled(e, "c")).await;
        assert!(out);

        remove(&go);
        save(&mut engine, "x.c").await;
        until_running(&mut engine, "c:build").await;
        assert_eq!(
            owed(&mut engine, "c"),
            says("waits for the old process to exit")
        );

        touch(&release);
        until_respawned(&mut engine, "c", old).await;
        assert_eq!(owed(&mut engine, "c"), None);

        touch(&go);
        engine.shutdown().await.unwrap();
    }

    /// A crash respawn does not answer a dependency's restart, which still waits after it. Catches
    /// the pending crash start read as the owed restart.
    #[tokio::test]
    async fn status_names_the_dependency_through_a_crash_respawn() {
        let dir = TempDir::new().unwrap();
        let a_gate = dir.path().join("a");
        touch(&a_gate);
        let a = gated_group("a", &[], &a_gate);
        let mut engine = create_test_engine(vec![a, service_group("b", &["a"])]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "b"]).await;

        remove(&a_gate);
        save(&mut engine, "x.a").await;
        assert_eq!(owed(&mut engine, "b"), says("waits for 'a'"));

        kill(pid(&engine, "b"));
        let pending = pump_until(&mut engine, |e| e.groups["b"].pending_starts[0].is_some()).await;
        assert!(pending);
        assert_eq!(owed(&mut engine, "b"), says("waits for 'a'"));

        engine.shutdown().await.unwrap();
    }

    /// A direct restart while a dependency is away leaves the dependency's restart owed past its
    /// respawn. Catches status naming the direct restart's exit as what the owed one waits for.
    #[tokio::test]
    async fn status_names_the_dependency_through_a_direct_restart() {
        let dir = TempDir::new().unwrap();
        let [a_gate, release] = ["a", "release"].map(|n| dir.path().join(n));
        touch(&a_gate);
        let mut b = service_group("b", &["a"]);
        b.services[0].command = stubborn(&release);
        let mut engine = create_test_engine(vec![gated_group("a", &[], &a_gate), b]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "b"]).await;

        let old = pid(&engine, "b");
        remove(&a_gate);
        save(&mut engine, "x.a").await;
        engine.restart_process("b", "b").await.unwrap();
        assert!(engine.groups["b"].pending_starts[0].is_some());
        assert_eq!(owed(&mut engine, "b"), says("waits for 'a'"));

        touch(&release);
        until_respawned(&mut engine, "b", old).await;
        assert_eq!(owed(&mut engine, "b"), says("waits for 'a'"));

        engine.shutdown().await.unwrap();
    }

    /// A start cancelled because another of its plan could not spawn is no longer on its way.
    /// Catches a field that outlasts every start and every debt.
    #[tokio::test]
    async fn status_drops_the_restart_of_a_start_cancelled_with_its_plan() {
        let dir = TempDir::new().unwrap();
        let workdir = dir.path().join("work");
        std::fs::create_dir(&workdir).unwrap();
        let mut b = service_group("b", &["a"]);
        b.services[0].working_dir = Some(workdir.display().to_string());
        b.services
            .push(super::super::tests::svc("other", "sleep 30"));
        let mut engine = create_test_engine(vec![service_group("a", &[]), b]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "b"]).await;

        gone(&mut engine, "b", 0).await;
        gone(&mut engine, "b", 1).await;
        std::fs::remove_dir(&workdir).unwrap();
        engine.groups.get_mut("b").unwrap().restart.owed = Some("a".to_string());
        engine.plan_service_starts(
            "b",
            false,
            false,
            None,
            TriggerKind::FileChange,
            &mut Default::default(),
        );
        tick(&mut engine, 3).await;

        // The first service failed to spawn, and its plan's other start went with it.
        assert_eq!(
            engine.groups["b"].state.services[0].status,
            ProcessStatus::Failed
        );
        assert!(engine.groups["b"]
            .pending_starts
            .iter()
            .all(Option::is_none));
        assert!(engine.groups["b"].restart.owed.is_none());
        assert_eq!(owed_at(&mut engine, "b", 1), None);

        engine.shutdown().await.unwrap();
    }

    /// A service that is down when its dependency's restart is planned owes a spawn, until
    /// something cancels that start. Catches a down service with no field, and a field that the
    /// cancel leaves behind.
    #[tokio::test]
    async fn status_follows_the_planned_start_of_a_down_service_to_its_cancel() {
        let dir = TempDir::new().unwrap();
        let block = dir.path().join("block");
        let mut b = service_group("b", &["a"]);
        b.services[0].cleanup_command = Some(format!(
            "while [ -f '{}' ]; do sleep 0.02; done",
            block.display()
        ));
        let mut engine = create_test_engine(vec![service_group("a", &[]), b]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "b"]).await;

        gone(&mut engine, "b", 0).await;
        touch(&block);
        engine.groups.get_mut("b").unwrap().restart.owed = Some("a".to_string());
        engine.plan_service_starts(
            "b",
            false,
            false,
            None,
            TriggerKind::FileChange,
            &mut Default::default(),
        );
        assert_eq!(owed(&mut engine, "b"), says("waits for the respawn"));

        engine.cancel_starts("b", true);
        assert_eq!(owed(&mut engine, "b"), None);

        engine.shutdown().await.unwrap();
    }

    /// A save's signal that is queued but not sent has nothing left to wait for, and neither has a
    /// restart between the end of its wait and the pass that sends it. Catches status that still
    /// names the hold once the signal is queued.
    #[tokio::test]
    async fn status_says_the_respawn_is_next_once_a_wait_is_over() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");
        let mut engine = create_test_engine(vec![held_group("a", &[], &gate)]);
        spawned(&mut engine, &["a"]).await;

        engine.groups.get_mut("a").unwrap().holds[0].save = true;
        assert_eq!(
            owed(&mut engine, "a"),
            says("waits until the service is ready")
        );

        let generation = engine.groups["a"].generation;
        let mut action = OwedAction::new("a", generation, false, false, TriggerKind::FileChange);
        action.signals = vec![(0, TriggerKind::FileChange)];
        engine.owed_service_actions.push_back(action);
        assert_eq!(owed(&mut engine, "a"), says("waits for the respawn"));
        engine.drop_owed_actions("a");

        engine.groups.get_mut("a").unwrap().holds[0].save = false;
        touch(&gate);
        until_status(&mut engine, "a", ProcessStatus::Running).await;
        engine.groups.get_mut("a").unwrap().holds[0].save = true;
        assert_eq!(owed(&mut engine, "a"), says("waits for the respawn"));

        engine.shutdown().await.unwrap();
    }

    /// A group without services with no run in progress says that its run has yet to start. With
    /// a failed dependency and a run in progress, it names that run. Catches a run reported where
    /// none exists.
    #[tokio::test]
    async fn status_names_what_the_restart_of_a_task_group_waits_for() {
        let dir = TempDir::new().unwrap();
        let [go, fail, trace] = ["go", "fail", "trace"].map(|n| dir.path().join(n));
        touch(&go);
        let c = task_group("c", &["a"], &held_open(&trace, &go, &fail));
        let mut engine = create_test_engine(vec![service_group("a", &[]), c]);
        engine.startup().await.unwrap();
        settle(&mut engine, &["a", "c"]).await;
        let wait = |engine: &mut Engine| {
            engine.status_snapshot().groups["c"].tasks[0]
                .restart_owed
                .clone()
        };

        engine.groups.get_mut("c").unwrap().restart.owed = Some("a".to_string());
        assert_eq!(wait(&mut engine), says("waits for the run to start"));

        engine.groups.get_mut("c").unwrap().restart.owed = None;
        remove(&go);
        save(&mut engine, "x.c").await;
        until_running(&mut engine, "c:c-task").await;
        engine.mark_blocked("a", GroupStatus::Failed);
        engine.groups.get_mut("c").unwrap().restart.owed = Some("a".to_string());
        assert_eq!(wait(&mut engine), says("waits for the group's task run"));

        touch(&go);
        engine.shutdown().await.unwrap();
    }

    /// A dependent that never began, and a group that an apply rebuilt, carry no field while their
    /// dependency restarts. Catches a restart shown for a group with nothing to restart.
    #[tokio::test]
    async fn a_group_that_never_began_carries_no_owed_restart() {
        let dir = TempDir::new().unwrap();
        let [a_gate, c_gate] = ["a", "c"].map(|n| dir.path().join(n));
        let a = gated_group("a", &[], &a_gate);
        let mut c = held_group("c", &["a"], &c_gate);
        let mut engine = create_test_engine(vec![a.clone(), c.clone()]);
        engine.startup().await.unwrap();

        save(&mut engine, "x.a").await;
        save(&mut engine, "x.c").await;
        assert_eq!(group_status(&engine, "c"), GroupStatus::Waiting);
        assert_eq!(owed(&mut engine, "c"), None);

        touch(&a_gate);
        let up = pump_until(&mut engine, |e| pid(e, "c").is_some()).await;
        assert!(up);
        remove(&a_gate);
        save(&mut engine, "x.a").await;
        assert_eq!(owed(&mut engine, "c"), says("waits for 'a'"));

        c.services[0].command = "sleep 31".to_string();
        let evaluated = engine.evaluated.clone();
        engine
            .apply_prepared(Prepared {
                config: test_config(vec![a, c]),
                evaluated,
            })
            .await;
        assert_eq!(owed(&mut engine, "c"), None);

        engine.shutdown().await.unwrap();
    }
}
