//! One record for each service lifetime, from the spawn to the observed end.
//!
//! Several places can see a service end: the poll, a stop of a reload or a shutdown, and the last
//! reap before exit. Whichever sees it first takes the open lifetime and records it, so there is one
//! record however they interleave.

use std::time::{Duration, Instant};

use zaz_process::{ServiceExitInfo, Usage};

use super::{ManagedGroup, TriggerContext, TriggerSource};
use crate::records::{Record, RecordKind, Recorder, RunEnd, Stopper, TriggerKind};
use crate::time::{EpochMillis, SharedClock};

/// Where lifetimes are timed and recorded.
#[derive(Clone, Copy)]
pub(super) struct Recording<'a> {
    pub(super) clock: &'a SharedClock,
    pub(super) recorder: &'a Recorder,
}

/// A service process whose end has not been recorded.
pub(super) struct Lifetime {
    started: EpochMillis,
    at: Instant,

    /// What started the process.
    trigger: TriggerKind,

    /// Why zaz stopped it, when zaz did.
    stopper: Option<Stopper>,
}

/// How one lifetime ended.
struct Ending {
    end: RunEnd,
    finished: EpochMillis,
    duration: Duration,
    ready: Option<Duration>,
    usage: Option<Usage>,
}

/// What started the services of `group` for a run of `context`.
///
/// A release by a dependency says nothing about why a group that never started was waiting, so that
/// group takes what parked it. For one that has run, the dependency is the cause.
pub(super) fn start_trigger(group: &ManagedGroup, context: &TriggerContext) -> TriggerKind {
    let kind = super::group_runs::trigger_kind(context);

    if !matches!(context.source, TriggerSource::DependencyReady { .. }) {
        return kind;
    }

    match group.parked_by {
        Some(parked_by) => parked_by,
        None if group.services_started => TriggerKind::ServiceRestart,
        None => TriggerKind::Startup,
    }
}

/// Why a restart that `trigger` asked for stops the process it replaces.
pub(super) fn restart_stopper(trigger: TriggerKind) -> Stopper {
    match trigger {
        TriggerKind::FileChange => Stopper::FileChange,
        TriggerKind::ServiceRestart => Stopper::DependencyCascade,
        TriggerKind::Reload => Stopper::Reload,
        _ => Stopper::Restart,
    }
}

/// Open the lifetime of a process that was spawned at `started`.
///
/// The caller reads the clock, so that the record and the process state give the same time.
pub(super) fn begin_lifetime(
    group: &mut ManagedGroup,
    idx: usize,
    trigger: TriggerKind,
    started: EpochMillis,
    to: Recording<'_>,
) {
    // A spawn over an unrecorded process would drop its record.
    if let Some(replaced) = group.lifetimes[idx].take() {
        let ending = Ending {
            end: RunEnd::Unobserved("replaced before its end was seen".to_string()),
            finished: started,
            duration: replaced.at.elapsed(),
            ready: None,
            usage: None,
        };
        record(group, idx, replaced, ending, to);
    }

    group.lifetimes[idx] = Some(Lifetime {
        started,
        at: Instant::now(),
        trigger,
        stopper: None,
    });
}

/// Note why zaz is about to stop the service, ahead of its first signal or `stop_command`.
///
/// The first reason stays. A process that has already exited was not stopped by anyone.
pub(super) fn claim_stop(group: &mut ManagedGroup, idx: usize, stopper: Stopper) {
    if !group.services[idx].is_running() {
        return;
    }

    if let Some(lifetime) = &mut group.lifetimes[idx] {
        lifetime.stopper.get_or_insert(stopper);
    }
}

/// Record the lifetime that `exit` ended, unless something already has.
pub(super) fn record_end(
    group: &mut ManagedGroup,
    idx: usize,
    exit: &ServiceExitInfo,
    finished: EpochMillis,
    to: Recording<'_>,
) {
    let Some(lifetime) = group.lifetimes[idx].take() else {
        return;
    };

    let end = match (exit.exit_code, exit.signal) {
        (Some(code), _) => RunEnd::Exited(code),
        (None, Some(signal)) => RunEnd::Signaled(signal),
        (None, None) => RunEnd::Unobserved("the exit status was lost".to_string()),
    };
    let ending = Ending {
        end,
        finished,
        duration: exit.duration,
        ready: group.services[idx].ready_after(),
        usage: exit.usage,
    };

    record(group, idx, lifetime, ending, to);
}

/// Reap the service if its process has exited, record that, and say whether it still runs.
pub(super) fn reap_service(group: &mut ManagedGroup, idx: usize, to: Recording<'_>) -> bool {
    match group.services[idx].reap() {
        Some(exit) => {
            record_end(group, idx, &exit, to.clock.now(), to);
            false
        }
        None => group.services[idx].is_running(),
    }
}

/// Record a service that zaz stops watching. One last reap may still learn how it ended.
pub(super) fn give_up_on(group: &mut ManagedGroup, idx: usize, to: Recording<'_>) {
    if !reap_service(group, idx, to) {
        return;
    }

    if let Some(lifetime) = group.lifetimes[idx].take() {
        let ending = Ending {
            end: RunEnd::Unobserved("the service outlived its force kill".to_string()),
            finished: to.clock.now(),
            duration: lifetime.at.elapsed(),
            ready: group.services[idx].ready_after(),
            usage: None,
        };
        record(group, idx, lifetime, ending, to);
    }
}

/// Record a start that spawned nothing.
pub(super) fn never_spawned(
    group: &ManagedGroup,
    idx: usize,
    trigger: TriggerKind,
    why: &str,
    to: Recording<'_>,
) {
    let now = to.clock.now();
    let lifetime = Lifetime {
        started: now,
        at: Instant::now(),
        trigger,
        stopper: None,
    };
    let ending = Ending {
        end: RunEnd::NeverSpawned(why.to_string()),
        finished: now,
        duration: Duration::ZERO,
        ready: None,
        usage: None,
    };

    record(group, idx, lifetime, ending, to);
}

fn record(group: &ManagedGroup, idx: usize, lifetime: Lifetime, ending: Ending, to: Recording<'_>) {
    let service = &group.services[idx];

    to.recorder.record(Record {
        kind: RecordKind::Service,
        group: group.config.name.clone(),
        name: service.name().to_string(),
        command: Some(service.command_template().to_string()),
        started: lifetime.started,
        finished: ending.finished,
        duration: ending.duration,
        ready: ending.ready,
        usage: ending.usage,
        end: ending.end,
        stopper: lifetime.stopper,
        trigger: Some(lifetime.trigger),
        spawned: Vec::new(),
    });
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::Path;
    use std::time::Duration;

    use nix::sys::signal::Signal;
    use tempfile::TempDir;
    use zaz_config::{Group, RestartHold};

    use super::*;
    use crate::engine::group_runs::tests::Recorded;
    use crate::engine::restarts::tests::{gated, save, service_group, touch};
    use crate::engine::tests::{create_test_engine, pump_until, test_config, test_service_group};
    use crate::engine::{ApplyTrigger, Engine};
    use crate::evaluate::Prepared;

    /// How one lifetime ended, who stopped it, and what started it.
    type Life = (RunEnd, Option<Stopper>, TriggerKind);

    const TERM: RunEnd = RunEnd::Signaled(Signal::SIGTERM as i32);

    /// The lifetimes of the one service of `name`'s group.
    async fn lifetimes_of(run: &Recorded, name: &str) -> Vec<Life> {
        run.records(RecordKind::Service)
            .await
            .into_iter()
            .filter(|r| r.group == name)
            .map(|r| (r.end, r.stopper, r.trigger.unwrap()))
            .collect()
    }

    fn pid(engine: &Engine, group: &str) -> Option<u32> {
        engine.groups[group].services[0].pid()
    }

    async fn spawned(run: &mut Recorded, groups: &[&str]) {
        run.engine.startup().await.unwrap();
        let up = pump_until(&mut run.engine, |e| {
            groups.iter().all(|group| pid(e, group).is_some())
        })
        .await;
        assert!(up, "never spawned: {:?}", run.engine.state().groups);
    }

    async fn respawned(run: &mut Recorded, group: &str, old: Option<u32>) {
        let up = pump_until(&mut run.engine, |e| {
            pid(e, group).is_some_and(|new| Some(new) != old)
        })
        .await;
        assert!(up, "never respawned: {:?}", run.engine.state().groups);
    }

    fn changed(run: &Recorded, group: Group) -> Prepared {
        Prepared {
            config: test_config(vec![group]),
            evaluated: run.engine.evaluated.clone(),
        }
    }

    #[tokio::test]
    async fn a_lifetime_is_recorded_with_what_ran_and_how_long_it_took_to_be_ready() {
        let mut group = service_group("svc", &[]);
        group.services[0].command = "sleep 30".to_string();
        group.services[0].ready_check = Some("true".to_string());
        let mut run = Recorded::new(create_test_engine(vec![group]));

        spawned(&mut run, &["svc"]).await;
        let ready = pump_until(&mut run.engine, |e| {
            e.groups["svc"].services[0].ready_after().is_some()
        })
        .await;
        assert!(ready);
        run.engine.shutdown().await.unwrap();

        let records = run.records(RecordKind::Service).await;
        let [record] = records.as_slice() else {
            panic!("expected one record, got {records:?}");
        };
        assert_eq!(
            (record.group.as_str(), record.name.as_str()),
            ("svc", "svc")
        );
        assert_eq!(record.command.as_deref(), Some("sleep 30"));
        assert!(record.ready.is_some_and(|ready| ready <= record.duration));
        assert!(record.finished >= record.started);
        assert_eq!(record.end, TERM);
        assert_eq!(record.stopper, Some(Stopper::Shutdown));
        assert_eq!(record.trigger, Some(TriggerKind::Startup));
    }

    #[tokio::test]
    async fn an_interrupt_is_named_as_the_stopper() {
        let group = test_service_group("svc", "sleep 30");
        let mut run = Recorded::new(create_test_engine(vec![group]));
        spawned(&mut run, &["svc"]).await;

        run.engine.mark_interrupted();
        run.engine.shutdown().await.unwrap();

        assert_eq!(
            lifetimes_of(&run, "svc").await,
            [(TERM, Some(Stopper::Interrupt), TriggerKind::Startup)]
        );
    }

    /// Catches a restart that records the wrong reason on the process it stops, or the wrong cause
    /// on the one it starts.
    #[tokio::test]
    async fn each_restart_records_why_it_stopped_one_process_and_started_the_next() {
        enum By {
            FileChange,
            Request,
            Reload,
            EnvChange,
        }

        for (by, stopper, trigger) in [
            (By::FileChange, Stopper::FileChange, TriggerKind::FileChange),
            (By::Request, Stopper::Restart, TriggerKind::ManualRestart),
            (By::Reload, Stopper::Reload, TriggerKind::Reload),
            (By::EnvChange, Stopper::Reload, TriggerKind::Reload),
        ] {
            let group = service_group("svc", &[]);
            let mut run = Recorded::new(create_test_engine(vec![group.clone()]));
            spawned(&mut run, &["svc"]).await;
            let old = pid(&run.engine, "svc");

            let mut rebuilt = group;
            rebuilt.services[0].command = "sleep 31".to_string();
            match by {
                By::FileChange => save(&mut run.engine, "x.svc").await,
                By::Request => run.engine.restart_process("svc", "svc").await.unwrap(),
                By::Reload => {
                    let prepared = changed(&run, rebuilt);
                    run.engine.apply_prepared(prepared).await;
                }
                By::EnvChange => {
                    let prepared = changed(&run, rebuilt);
                    let skip = HashSet::new();
                    run.engine
                        .apply_with(prepared, ApplyTrigger::EnvChange { skip })
                        .await;
                }
            }
            respawned(&mut run, "svc", old).await;
            run.engine.shutdown().await.unwrap();

            assert_eq!(
                lifetimes_of(&run, "svc").await,
                [
                    (TERM, Some(stopper), TriggerKind::Startup),
                    (TERM, Some(Stopper::Shutdown), trigger),
                ]
            );
        }
    }

    /// `b` is parked at startup, which is its initial start, and restarts later because `a` did.
    #[tokio::test]
    async fn only_a_real_cascade_records_a_dependency_cascade() {
        let mut run = Recorded::new(create_test_engine(vec![
            service_group("a", &[]),
            service_group("b", &["a"]),
        ]));
        spawned(&mut run, &["a", "b"]).await;
        let old = pid(&run.engine, "b");

        run.engine.restart_process("a", "a").await.unwrap();
        respawned(&mut run, "b", old).await;
        run.engine.shutdown().await.unwrap();

        assert_eq!(
            lifetimes_of(&run, "b").await,
            [
                (TERM, Some(Stopper::DependencyCascade), TriggerKind::Startup),
                (TERM, Some(Stopper::Shutdown), TriggerKind::ServiceRestart),
            ]
        );
    }

    #[tokio::test]
    async fn a_service_parked_by_a_restart_of_everything_records_a_requested_restart() {
        let mut run = Recorded::new(create_test_engine(vec![
            service_group("a", &[]),
            service_group("b", &["a"]),
        ]));
        spawned(&mut run, &["a", "b"]).await;
        let old = pid(&run.engine, "b");

        run.engine.restart_all().await.unwrap();
        respawned(&mut run, "b", old).await;
        run.engine.shutdown().await.unwrap();

        assert_eq!(
            lifetimes_of(&run, "b").await,
            [
                (TERM, Some(Stopper::Restart), TriggerKind::Startup),
                (TERM, Some(Stopper::Shutdown), TriggerKind::ManualRestart),
            ]
        );
    }

    /// A PTY service and one on pipes, so both ways of spawning reach the same record.
    #[tokio::test]
    async fn an_exit_the_poll_sees_is_recorded_once_and_its_respawn_is_a_crash_restart() {
        for (no_pty, command, end) in [
            (false, "sleep 0.2; exit 3", RunEnd::Exited(3)),
            (true, "sleep 0.2; kill -KILL $$", RunEnd::Signaled(9)),
        ] {
            let mut group = test_service_group("svc", command);
            group.services[0].no_pty = no_pty;
            let mut run = Recorded::new(create_test_engine(vec![group]));
            spawned(&mut run, &["svc"]).await;
            let old = pid(&run.engine, "svc");

            respawned(&mut run, "svc", old).await;
            run.engine.shutdown().await.unwrap();

            let lives = lifetimes_of(&run, "svc").await;
            assert_eq!(lives.len(), 2, "no_pty={no_pty}: {lives:?}");
            assert_eq!(lives[0], (end, None, TriggerKind::Startup));
            assert_eq!(lives[1].2, TriggerKind::CrashRestart);
        }
    }

    /// Catches an end that leaves usage out, on a PTY or on pipes, and by itself or by a stop.
    #[tokio::test]
    async fn every_service_end_records_its_usage() {
        #[derive(Debug, Clone, Copy)]
        enum By {
            Itself,
            Shutdown,
            Reload,
        }

        for no_pty in [false, true] {
            for by in [By::Itself, By::Shutdown, By::Reload] {
                let mut group = test_service_group("svc", "sleep 30");
                if matches!(by, By::Itself) {
                    group.services[0].command = "sleep 0.2; exit 3".to_string();
                }
                group.services[0].no_pty = no_pty;
                let mut run = Recorded::new(create_test_engine(vec![group.clone()]));
                spawned(&mut run, &["svc"]).await;
                let old = pid(&run.engine, "svc");

                match by {
                    By::Itself => respawned(&mut run, "svc", old).await,
                    By::Shutdown => {}
                    By::Reload => {
                        group.services[0].command = "sleep 31".to_string();
                        let prepared = changed(&run, group);
                        run.engine.apply_prepared(prepared).await;
                        respawned(&mut run, "svc", old).await;
                    }
                }
                run.engine.shutdown().await.unwrap();

                let records = run.records(RecordKind::Service).await;
                let first = &records[0];
                assert!(
                    first.usage.is_some_and(|usage| usage.peak_rss_bytes > 0),
                    "no_pty={no_pty} {by:?}: {first:?}"
                );
            }
        }
    }

    /// Catches a stop that claims a process which had already exited by itself.
    #[tokio::test]
    async fn an_exit_that_no_poll_saw_before_a_stop_has_no_stopper() {
        let group = test_service_group("svc", "exit 0");
        let mut run = Recorded::new(create_test_engine(vec![group]));
        run.engine.startup().await.unwrap();
        assert!(run.engine.wait_for_tasks().await);
        for _ in 0..500 {
            if !run.engine.groups["svc"].services[0].is_running() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!run.engine.groups["svc"].services[0].is_running());

        run.engine.shutdown().await.unwrap();

        assert_eq!(
            lifetimes_of(&run, "svc").await,
            [(RunEnd::Exited(0), None, TriggerKind::Startup)]
        );
    }

    /// Nothing signals the service here, and the fresh ledger names no group. Catches the last
    /// reap leaving before an exit that is still to come.
    #[tokio::test]
    async fn the_last_reap_before_exit_records_a_service_still_on_its_way_out() {
        let group = test_service_group("svc", "sleep 30");
        let mut run = Recorded::new(create_test_engine(vec![group]));
        spawned(&mut run, &["svc"]).await;
        let service = pid(&run.engine, "svc").unwrap() as i32;
        run.engine.ledger = crate::run_record::SpawnLedger::new(run.engine.clock.clone());

        let killer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            zaz_process::SignalHandler::send_to_group(service, Signal::SIGKILL).unwrap();
        });
        run.engine.close_run_record().await;
        killer.join().unwrap();

        assert_eq!(
            lifetimes_of(&run, "svc").await,
            [(RunEnd::Signaled(9), None, TriggerKind::Startup)]
        );
    }

    #[tokio::test]
    async fn a_service_that_outlives_its_force_kill_is_recorded_once_as_unobserved() {
        let group = test_service_group("svc", "sleep 30");
        let mut run = Recorded::new(create_test_engine(vec![group]));
        spawned(&mut run, &["svc"]).await;

        run.engine.reap_stopped(&["svc".to_string()]).await;
        run.engine.shutdown().await.unwrap();

        let lives = lifetimes_of(&run, "svc").await;
        let [(RunEnd::Unobserved(why), None, TriggerKind::Startup)] = lives.as_slice() else {
            panic!("expected one unobserved end, got {lives:?}");
        };
        assert!(why.contains("outlived"), "{why}");
        assert_eq!(run.records(RecordKind::Service).await[0].usage, None);
    }

    /// Run the test `name` of this module in a process of its own, and say whether this is that
    /// process.
    ///
    /// The list of dropped processes is one for the whole process. Beside other tests, one of
    /// their engines can reap this test's process, and hide that this test's engine never did.
    fn alone(name: &str) -> bool {
        const ALONE: &str = "ZAZ_TEST_ALONE";
        if std::env::var_os(ALONE).is_some_and(|alone| alone == name) {
            return true;
        }

        let (_, module) = module_path!().split_once("::").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([&format!("{module}::{name}"), "--exact", "--test-threads=1"])
            .env(ALONE, name)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{said}");
        // A name that matches no test also exits with success.
        assert!(said.contains("1 passed"), "{name} did not run: {said}");

        false
    }

    /// Drop the running service of `svc` without stopping it, and return its pid.
    fn abandon(engine: &mut Engine) -> nix::unistd::Pid {
        let service = pid(engine, "svc").unwrap();
        engine.groups.get_mut("svc").unwrap().services.clear();

        nix::unistd::Pid::from_raw(service as i32)
    }

    fn kill_group(leader: nix::unistd::Pid) {
        zaz_process::SignalHandler::send_to_group(leader.as_raw(), Signal::SIGKILL).unwrap();
    }

    /// A zombie still takes a signal, so this is true only once the process has been reaped.
    fn reaped(pid: nix::unistd::Pid) -> bool {
        nix::sys::signal::kill(pid, None) == Err(nix::errno::Errno::ESRCH)
    }

    fn is_zombie(pid: nix::unistd::Pid) -> bool {
        #[cfg(target_os = "linux")]
        let state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| Some(stat.rsplit_once(") ")?.1.to_string()));
        #[cfg(not(target_os = "linux"))]
        let state = std::process::Command::new("ps")
            .args(["-o", "state=", "-p", &pid.to_string()])
            .output()
            .ok()
            .map(|output| String::from_utf8_lossy(&output.stdout).into_owned());

        state.is_some_and(|state| state.starts_with('Z'))
    }

    /// Catches a poll that never reaps what was dropped while running, which leaves a zombie for
    /// as long as the daemon runs.
    #[tokio::test]
    async fn the_poll_reaps_a_service_it_gave_up_on_and_records_it_once() {
        if !alone("the_poll_reaps_a_service_it_gave_up_on_and_records_it_once") {
            return;
        }

        let group = test_service_group("svc", "sleep 30");
        let mut run = Recorded::new(create_test_engine(vec![group]));
        spawned(&mut run, &["svc"]).await;
        run.engine.reap_stopped(&["svc".to_string()]).await;

        let service = abandon(&mut run.engine);
        kill_group(service);
        let gone = pump_until(&mut run.engine, |_| reaped(service)).await;

        assert!(gone, "the poll left {service} unreaped");
        assert_eq!(run.records(RecordKind::Service).await.len(), 1);
    }

    #[tokio::test]
    async fn the_shutdown_reaps_a_process_that_was_dropped_while_running() {
        if !alone("the_shutdown_reaps_a_process_that_was_dropped_while_running") {
            return;
        }

        let group = test_service_group("svc", "sleep 30");
        let mut run = Recorded::new(create_test_engine(vec![group]));
        spawned(&mut run, &["svc"]).await;

        let service = abandon(&mut run.engine);
        kill_group(service);
        for _ in 0..500 {
            if is_zombie(service) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(is_zombie(service), "{service} is not waiting to be reaped");

        // The poll's own reap is not due, so only the shutdown's can take it.
        run.engine.ledger_pruned_at = std::time::Instant::now();
        run.engine.shutdown().await.unwrap();

        assert!(reaped(service), "the shutdown left {service} unreaped");
    }

    #[tokio::test]
    async fn a_status_lost_to_another_waiter_is_recorded_as_unobserved() {
        let group = test_service_group("svc", "sleep 30");
        let mut run = Recorded::new(create_test_engine(vec![group]));
        spawned(&mut run, &["svc"]).await;
        let old = pid(&run.engine, "svc");
        let raw = nix::unistd::Pid::from_raw(old.unwrap() as i32);
        nix::sys::signal::kill(raw, Signal::SIGKILL).unwrap();
        nix::sys::wait::waitpid(raw, None).unwrap();

        respawned(&mut run, "svc", old).await;
        run.engine.shutdown().await.unwrap();

        let lives = lifetimes_of(&run, "svc").await;
        assert!(
            matches!(lives[0].0, RunEnd::Unobserved(ref why) if why.contains("lost")),
            "{lives:?}"
        );
        assert_eq!(lives.len(), 2);
        assert_eq!(run.records(RecordKind::Service).await[0].usage, None);
    }

    /// The service's `working_dir` is removed after its first spawn, so each crash restart fails
    /// to spawn. Catches an attempt that leaves no trace.
    #[tokio::test]
    async fn each_spawn_that_fails_is_recorded_as_never_spawned() {
        let dir = TempDir::new().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir(&work).unwrap();
        let mut group = test_service_group("svc", "sleep 0.3; exit 1");
        group.services[0].working_dir = Some(work.display().to_string());
        let mut run = Recorded::new(create_test_engine(vec![group]));
        spawned(&mut run, &["svc"]).await;
        std::fs::remove_dir(&work).unwrap();

        let gone = pump_until(&mut run.engine, |e| {
            e.groups["svc"].services[0].restart_delay() > Duration::from_secs(1)
        })
        .await;
        assert!(gone, "the restart never failed");
        run.engine.shutdown().await.unwrap();

        let lives = lifetimes_of(&run, "svc").await;
        assert!(
            matches!(
                lives.get(1),
                Some((RunEnd::NeverSpawned(_), None, TriggerKind::CrashRestart))
            ),
            "{lives:?}"
        );
    }

    /// Config validation refuses such a command, so only an engine built from parts reaches this.
    #[tokio::test]
    async fn a_service_command_that_does_not_expand_is_recorded_as_never_spawned() {
        let group = test_service_group("svc", "serve ${missing}");
        let mut run = Recorded::new(create_test_engine(vec![group]));

        run.engine.startup().await.unwrap();

        let records = run.records(RecordKind::Service).await;
        let [record] = records.as_slice() else {
            panic!("expected one record, got {records:?}");
        };
        assert_eq!(record.command.as_deref(), Some("serve ${missing}"));
        assert!(
            matches!(record.end, RunEnd::NeverSpawned(ref why) if why.contains("missing")),
            "{:?}",
            record.end
        );
    }

    fn held(gate: &Path, command: String) -> Group {
        let mut group = service_group("svc", &[]);
        group.services = vec![gated("svc", gate).with_restart_hold(RestartHold::UntilReady)];
        group.services[0].command = command;

        group
    }

    #[tokio::test]
    async fn a_held_restart_records_the_change_that_asked_for_it() {
        for exits in [false, true] {
            let dir = TempDir::new().unwrap();
            let (gate, go) = (dir.path().join("gate"), dir.path().join("go"));
            let command = format!(
                "while [ ! -f '{}' ]; do sleep 0.01; done; exit 3",
                go.display()
            );
            let mut run = Recorded::new(create_test_engine(vec![held(&gate, command)]));
            spawned(&mut run, &["svc"]).await;
            let old = pid(&run.engine, "svc");

            save(&mut run.engine, "x.svc").await;
            assert_eq!(pid(&run.engine, "svc"), old, "the restart was not held");
            touch(if exits { &go } else { &gate });
            respawned(&mut run, "svc", old).await;
            run.engine.shutdown().await.unwrap();

            let first = if exits {
                (RunEnd::Exited(3), None, TriggerKind::Startup)
            } else {
                (TERM, Some(Stopper::FileChange), TriggerKind::Startup)
            };
            let lives = lifetimes_of(&run, "svc").await;
            assert_eq!(lives[0], first, "exits={exits}");
            assert_eq!(lives[1].2, TriggerKind::FileChange, "exits={exits}");
        }
    }
}
