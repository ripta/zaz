//! Where a group's run begins and ends, for its record.
//!
//! A run begins when a trigger reaches the whole group, and ends at `Ready` or `Failed`. Whatever
//! replaces it first cuts it short: another trigger, a restart of one of its processes, a reload,
//! or a shutdown. A restart of one process and a crash respawn begin no run.

use std::time::{Duration, Instant};

use super::{Engine, TriggerContext, TriggerSource};
use crate::records::{
    Record, RecordKind, RunEnd, SpawnedKind, SpawnedProcess, Stopper, TriggerKind,
};
use crate::time::EpochMillis;

/// A group run that has not ended.
pub(super) struct GroupRun {
    trigger: TriggerKind,

    /// None until the run starts. A group with no task starts it with its first service spawn.
    started: Option<(EpochMillis, Instant)>,

    /// Each process the run spawned, once.
    spawned: Vec<SpawnedProcess>,
}

impl GroupRun {
    fn add(&mut self, kind: SpawnedKind, name: &str, command: &str) {
        let listed = self
            .spawned
            .iter()
            .any(|process| process.kind == kind && process.name == name);

        if !listed {
            self.spawned.push(SpawnedProcess {
                kind,
                name: name.to_string(),
                command: command.to_string(),
            });
        }
    }
}

pub(super) fn trigger_kind(context: &TriggerContext) -> TriggerKind {
    match context.source {
        TriggerSource::Startup => TriggerKind::Startup,
        TriggerSource::FileChange { .. } => TriggerKind::FileChange,
        TriggerSource::ServiceRestart { .. } => TriggerKind::ServiceRestart,
        TriggerSource::ManualRestart { .. } => TriggerKind::ManualRestart,
        TriggerSource::ConfigReload { .. } | TriggerSource::EnvChange { .. } => TriggerKind::Reload,
        TriggerSource::DependencyReady { .. } => TriggerKind::DependencyReady,
    }
}

/// Why a run that a new trigger replaces was cut short.
fn replaced_by(trigger: TriggerKind) -> Stopper {
    match trigger {
        TriggerKind::FileChange => Stopper::FileChange,
        TriggerKind::Reload => Stopper::Reload,
        _ => Stopper::Restart,
    }
}

impl Engine {
    /// Replace the group's run with one for `trigger`, which starts now.
    pub(super) fn begin_group_run(&mut self, group_name: &str, trigger: TriggerKind) {
        self.await_group_run(group_name, trigger);

        if let Some(run) = self.group_runs.get_mut(group_name) {
            run.started = Some((self.clock.now(), Instant::now()));
        }
    }

    /// Replace the group's run with one for `trigger`, which starts with its first service spawn.
    pub(super) fn await_group_run(&mut self, group_name: &str, trigger: TriggerKind) {
        self.cut_group_run(group_name, replaced_by(trigger));
        // A stop releases dependents as the stopped tasks end. Nothing of theirs is spawned, so
        // they have no run.
        if !self.recorder.is_on() || self.stop_cause.get().is_some() {
            return;
        }

        self.group_runs.insert(
            group_name.to_string(),
            GroupRun {
                trigger,
                started: None,
                spawned: Vec::new(),
            },
        );
    }

    /// Like [`Engine::await_group_run`], for a path that may only be carrying out a run that has
    /// already begun.
    pub(super) fn await_group_run_if_none(&mut self, group_name: &str, trigger: TriggerKind) {
        if !self.group_runs.contains_key(group_name) {
            self.await_group_run(group_name, trigger);
        }
    }

    pub(super) fn note_task_in_run(&mut self, group_name: &str, name: &str, command: &str) {
        if let Some(run) = self.group_runs.get_mut(group_name) {
            run.add(SpawnedKind::Task, name, command);
        }
    }

    /// List a service that was just spawned in the group's run, and start a run that was waiting
    /// for it. A crash respawn is listed in a run that is under way, and starts none.
    pub(super) fn note_service_in_run(
        &mut self,
        group_name: &str,
        name: &str,
        command: &str,
        crashed: bool,
    ) {
        let Some(run) = self.group_runs.get_mut(group_name) else {
            return;
        };

        if run.started.is_none() {
            if crashed {
                return;
            }
            run.started = Some((self.clock.now(), Instant::now()));
        }

        run.add(SpawnedKind::Service, name, command);
    }

    /// End the group's run at `Ready` or `Failed`.
    ///
    /// A run that spawned nothing is recorded as taking no time. A task still running or queued
    /// belongs to a run that has yet to end.
    pub(super) fn end_group_run(&mut self, group_name: &str, end: RunEnd) {
        if self.has_unfinished_tasks(group_name) {
            return;
        }

        if let Some(run) = self.group_runs.remove(group_name) {
            self.record_group_run(group_name, run, end, None);
        }
    }

    /// End the group's run as failed, at the completion of the task that failed it. A rerun queued
    /// behind that task means the result belongs to a run that was already replaced.
    pub(super) fn fail_group_run(&mut self, group_name: &str, task_id: &str) {
        if self.pending_tasks.contains_key(task_id) {
            return;
        }

        if let Some(run) = self.group_runs.remove(group_name) {
            self.record_group_run(group_name, run, RunEnd::Failed, None);
        }
    }

    /// End the group's run short of a result. A run that has not started leaves no record.
    pub(super) fn cut_group_run(&mut self, group_name: &str, stopper: Stopper) {
        if let Some(run) = self.group_runs.remove(group_name) {
            if run.started.is_some() {
                self.record_group_run(group_name, run, RunEnd::Cut, Some(stopper));
            }
        }
    }

    pub(super) fn cut_all_group_runs(&mut self, stopper: Stopper) {
        let open: Vec<String> = self.group_runs.keys().cloned().collect();

        for group_name in open {
            self.cut_group_run(&group_name, stopper);
        }
    }

    fn record_group_run(
        &self,
        group_name: &str,
        run: GroupRun,
        end: RunEnd,
        stopper: Option<Stopper>,
    ) {
        let finished = self.clock.now();
        let (started, duration) = match run.started {
            Some((started, at)) => (started, at.elapsed()),
            None => (finished, Duration::ZERO),
        };

        self.recorder.record(Record {
            kind: RecordKind::Group,
            group: group_name.to_string(),
            name: String::new(),
            command: None,
            started,
            finished,
            duration,
            end,
            stopper,
            trigger: Some(run.trigger),
            ready: None,
            usage: None,
            spawned: run.spawned,
        });
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::path::Path;

    use tempfile::TempDir;
    use zaz_config::{Group, ServiceCommand, TaskCommand};

    use super::*;
    use crate::engine::restarts::tests::{gated, save, saved, service_group, settle, task_group};
    use crate::engine::tests::{
        create_test_engine, create_test_task_only_engine, guarded_engine, pump_until,
        reload_from_disk, test_group_with_command, KillOnDrop,
    };
    use crate::records::{read_records, Definition, RecordTarget, Recorder, RunKind, StoredRecord};
    use crate::GroupStatus;

    /// An engine that records into a store of the test's own.
    pub(in crate::engine) struct Recorded {
        pub(in crate::engine) engine: KillOnDrop,
        recorder: Recorder,
        dir: TempDir,
    }

    impl Recorded {
        pub(in crate::engine) fn new(mut engine: KillOnDrop) -> Self {
            let dir = TempDir::new().unwrap();
            let recorder = Recorder::at(dir.path().join("records.db"), Path::new("zaz.toml"));
            engine.set_recorder(recorder.clone());

            Self {
                engine,
                recorder,
                dir,
            }
        }

        pub(in crate::engine) async fn records(&self, kind: RecordKind) -> Vec<Record> {
            self.recorder.close().await;
            let mut records = read_records(&self.dir.path().join("records.db"), &[kind]).unwrap();
            records.reverse();
            records
                .into_iter()
                .map(|r: StoredRecord| r.record)
                .collect()
        }

        /// Each group run as how it ended, who stopped it, and what started it.
        async fn runs(&self) -> Vec<(RunEnd, Option<Stopper>, TriggerKind)> {
            self.records(RecordKind::Group)
                .await
                .into_iter()
                .map(|r| (r.end, r.stopper, r.trigger.unwrap()))
                .collect()
        }
    }

    fn spawned(record: &Record) -> Vec<(SpawnedKind, &str, &str)> {
        record
            .spawned
            .iter()
            .map(|p| (p.kind, p.name.as_str(), p.command.as_str()))
            .collect()
    }

    /// A shell command that waits for the file at `gate`.
    fn wait_for(gate: &Path) -> String {
        format!("while [ ! -f '{}' ]; do sleep 0.01; done", gate.display())
    }

    /// Task `build`, `on_change_only` task `lint`, and service `web`, watching `*.a`.
    fn one_of_each() -> Group {
        let mut group = service_group("a", &[]);
        group.tasks = vec![
            TaskCommand::new("build", "true"),
            TaskCommand::new("lint", "true "),
        ];
        group.tasks[1].on_change_only = true;
        group.services[0] = ServiceCommand::new("web", "sleep 30");
        group
    }

    /// Check what a real run spawned against the set a read expects of its kind of run.
    fn assert_spawned_as_defined(engine: &Engine, record: &Record, kind: RunKind) {
        let Definition::Group { sets } =
            Definition::of(engine.config(), RecordTarget::Group, "a", None)
        else {
            panic!("the group is defined");
        };
        let expected = &sets.iter().find(|(of, _)| *of == kind).unwrap().1;

        let mut actual = record.spawned.clone();
        actual.sort_by(|a, b| (a.kind, &a.name).cmp(&(b.kind, &b.name)));
        assert_eq!(record.end, RunEnd::Ready, "{kind:?}");
        assert_eq!(&actual, expected, "{kind:?}");
    }

    /// A read computes what each kind of run spawns from the config alone. Catches it drifting
    /// from what the engine spawns.
    #[tokio::test]
    async fn each_kind_of_run_spawns_what_a_read_expects_of_it() {
        let mut run = Recorded::new(create_test_engine(vec![one_of_each()]));
        run.engine.startup().await.unwrap();
        settle(&mut run.engine, &["a"]).await;
        save(&mut run.engine, "x.a").await;
        settle(&mut run.engine, &["a"]).await;

        let groups = run.records(RecordKind::Group).await;
        let triggers: Vec<_> = groups.iter().map(|g| g.trigger.unwrap()).collect();
        assert_eq!(triggers, [TriggerKind::Startup, TriggerKind::FileChange]);
        assert_spawned_as_defined(&run.engine, &groups[0], RunKind::Daemon);
        assert_spawned_as_defined(&run.engine, &groups[1], RunKind::FileChange);

        let mut run = Recorded::new(create_test_task_only_engine(vec![one_of_each()]));
        run.engine.startup().await.unwrap();
        assert!(run.engine.wait_for_tasks().await);

        let groups = run.records(RecordKind::Group).await;
        assert_eq!(groups.len(), 1);
        assert_spawned_as_defined(&run.engine, &groups[0], RunKind::ZazTask);
    }

    fn ready_after(trigger: TriggerKind) -> (RunEnd, Option<Stopper>, TriggerKind) {
        (RunEnd::Ready, None, trigger)
    }

    fn cut(by: Stopper, trigger: TriggerKind) -> (RunEnd, Option<Stopper>, TriggerKind) {
        (RunEnd::Cut, Some(by), trigger)
    }

    #[tokio::test]
    async fn a_run_lists_what_it_spawned_and_ends_ready() {
        let dir = TempDir::new().unwrap();
        let mut group = service_group("a", &[]);
        group.tasks = vec![TaskCommand::new("build", "true")];
        group.services[0].ready_check = Some(format!("test -d '{}'", dir.path().display()));
        let mut run = Recorded::new(create_test_engine(vec![group]));

        run.engine.startup().await.unwrap();
        settle(&mut run.engine, &["a"]).await;

        let groups = run.records(RecordKind::Group).await;
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].end, RunEnd::Ready);
        assert_eq!(groups[0].trigger, Some(TriggerKind::Startup));
        assert_eq!(
            (groups[0].name.as_str(), groups[0].command.as_ref()),
            ("", None)
        );
        assert_eq!(
            spawned(&groups[0]),
            [
                (SpawnedKind::Task, "build", "true"),
                (SpawnedKind::Service, "a", "sleep 30"),
            ]
        );
    }

    /// Catches a run that starts when its trigger is planned rather than at the first spawn, and a
    /// crash respawn that opens a run of its own.
    #[tokio::test]
    async fn a_group_of_services_runs_from_its_first_spawn_and_a_crash_opens_none() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");
        let mut group = service_group("a", &[]);
        group.services = vec![gated("a", &gate)];
        let mut run = Recorded::new(create_test_engine(vec![group]));

        run.engine.startup().await.unwrap();
        std::fs::write(&gate, "").unwrap();
        settle(&mut run.engine, &["a"]).await;

        let pid = run.engine.groups["a"].services[0].pid().unwrap();
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid as i32),
            nix::sys::signal::Signal::SIGKILL,
        )
        .unwrap();
        let respawned = pump_until(&mut run.engine, |e| {
            e.groups["a"].services[0]
                .pid()
                .is_some_and(|new| new != pid)
                && e.groups["a"].state.status == GroupStatus::Ready
        })
        .await;
        assert!(respawned, "the service never came back");

        assert_eq!(run.runs().await, [ready_after(TriggerKind::Startup)]);
    }

    #[tokio::test]
    async fn a_group_that_spawns_nothing_is_recorded_at_once() {
        let mut group = task_group("a", &[], "true");
        group.tasks[0].on_change_only = true;
        let mut run = Recorded::new(create_test_engine(vec![group]));

        run.engine.startup().await.unwrap();

        let groups = run.records(RecordKind::Group).await;
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].end, RunEnd::Ready);
        assert_eq!(groups[0].duration, Duration::ZERO);
        assert!(groups[0].spawned.is_empty());
    }

    /// The sibling is done and the slow task still runs when the change arrives. Catches the old
    /// run going on under the new trigger.
    #[tokio::test]
    async fn a_change_cuts_the_run_even_while_a_sibling_still_runs() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");
        let mut group = task_group("a", &[], &wait_for(&gate));
        group.tasks.push(TaskCommand::new("quick", "true"));
        let mut run = Recorded::new(create_test_engine(vec![group]));

        run.engine.startup().await.unwrap();
        let quick_done =
            pump_until(&mut run.engine, |e| !e.running_tasks.contains("a:quick")).await;
        assert!(quick_done);

        save(&mut run.engine, "x.a").await;
        std::fs::write(&gate, "").unwrap();
        settle(&mut run.engine, &["a"]).await;

        assert_eq!(
            run.runs().await,
            [
                cut(Stopper::FileChange, TriggerKind::Startup),
                ready_after(TriggerKind::FileChange),
            ]
        );
    }

    /// The first run fails after a change has queued its rerun. Catches that failure ending the
    /// run the change began.
    #[tokio::test]
    async fn a_failure_of_a_replaced_run_does_not_end_the_new_one() {
        let dir = TempDir::new().unwrap();
        let (gate, mark) = (dir.path().join("gate"), dir.path().join("mark"));
        let command = format!(
            "test -f '{mark}' && exit 0; touch '{mark}'; {wait}; exit 1",
            mark = mark.display(),
            wait = wait_for(&gate),
        );
        let group = task_group("a", &[], &command);
        let mut run = Recorded::new(create_test_engine(vec![group]));

        run.engine.startup().await.unwrap();
        assert!(pump_until(&mut run.engine, |_| mark.exists()).await);
        save(&mut run.engine, "x.a").await;
        std::fs::write(&gate, "").unwrap();
        settle(&mut run.engine, &["a"]).await;

        assert_eq!(
            run.runs().await,
            [
                cut(Stopper::FileChange, TriggerKind::Startup),
                ready_after(TriggerKind::FileChange),
            ]
        );
    }

    #[tokio::test]
    async fn a_failed_task_or_boot_ends_the_run_failed() {
        let tasks = test_group_with_command("tasks", &["t"], "exit 3");
        let mut services = service_group("boot", &[]);
        services.services[0].ready_check = Some("false".to_string());
        services.services[0].ready_timeout = Some(zaz_config::HumanDuration::from_millis(50));
        let mut run = Recorded::new(create_test_engine(vec![tasks, services]));

        run.engine.startup().await.unwrap();
        let failed = pump_until(&mut run.engine, |e| {
            ["tasks", "boot"]
                .iter()
                .all(|g| e.groups[*g].state.status == GroupStatus::Failed)
        })
        .await;
        assert!(failed);

        let groups = run.records(RecordKind::Group).await;
        let mut ends: Vec<(&str, &RunEnd, Option<Stopper>)> = groups
            .iter()
            .map(|r| (r.group.as_str(), &r.end, r.stopper))
            .collect();
        ends.sort_by_key(|(group, ..)| *group);
        assert_eq!(
            ends,
            [
                ("boot", &RunEnd::Failed, None),
                ("tasks", &RunEnd::Failed, None),
            ]
        );
    }

    /// `a` traps the signal and exits 0, which releases `b` once the stop has begun. Catches a run
    /// of `b` that records an end for tasks zaz never spawned, or for a group that spawns nothing.
    #[tokio::test]
    async fn no_run_begins_once_a_stop_has_begun() {
        for (interrupt, by) in [(false, Stopper::Shutdown), (true, Stopper::Interrupt)] {
            let dir = TempDir::new().unwrap();
            let ready = dir.path().join("ready");
            let command = format!(
                "trap 'exit 0' INT TERM; touch '{}'; while :; do sleep 0.01; done",
                ready.display()
            );
            let gate = dir.path().join("gate");
            let command = if interrupt { wait_for(&gate) } else { command };
            let first = task_group("a", &[], &command);
            let dependent = task_group("b", &["a"], "true");
            let mut idle = task_group("c", &["a"], "true");
            idle.tasks[0].on_change_only = true;
            let mut run = Recorded::new(create_test_engine(vec![first, dependent, idle]));

            run.engine.startup().await.unwrap();
            if interrupt {
                run.engine.mark_interrupted();
                std::fs::write(&gate, "").unwrap();
                run.engine.wait_for_tasks().await;
            } else {
                assert!(pump_until(&mut run.engine, |_| ready.exists()).await);
                run.engine.shutdown().await.unwrap();
            }

            let groups = run.records(RecordKind::Group).await;
            let ends: Vec<(&str, &RunEnd, Option<Stopper>)> = groups
                .iter()
                .map(|r| (r.group.as_str(), &r.end, r.stopper))
                .collect();
            assert_eq!(ends, [("a", &RunEnd::Cut, Some(by))]);
        }
    }

    /// One save matches `a` and the group behind it, while the group behind it still runs. Catches
    /// a parked run that lasts through the rebuild of `a`, whether that ends ready or failed.
    #[tokio::test]
    async fn a_change_that_parks_a_group_ends_its_open_run() {
        for fails in [false, true] {
            let dir = TempDir::new().unwrap();
            let (mark, again) = (dir.path().join("mark"), dir.path().join("again"));
            let gate = dir.path().join("gate");
            let first = format!(
                "test -f '{mark}' || {{ touch '{mark}'; exit 0; }}; {wait}; exit {code}",
                mark = mark.display(),
                wait = wait_for(&again),
                code = u8::from(fails),
            );
            let groups = vec![
                task_group("a", &[], &first),
                task_group("b", &["a"], &wait_for(&gate)),
            ];
            let mut run = Recorded::new(create_test_engine(groups));

            run.engine.startup().await.unwrap();
            let started =
                pump_until(&mut run.engine, |e| e.running_tasks.contains("b:b-task")).await;
            assert!(started);
            let mut events = saved("x.a");
            events.extend(saved("x.b"));
            run.engine.route_changes(events).await.unwrap();
            std::fs::write(&gate, "").unwrap();
            let done = pump_until(&mut run.engine, |e| !e.running_tasks.contains("b:b-task")).await;
            assert!(done);
            std::fs::write(&again, "").unwrap();
            assert!(pump_until(&mut run.engine, |e| e.running_tasks.is_empty()).await);

            // In the order recorded, so a run of `b` that lasts until `a` is done comes after the
            // record of `a`.
            let groups = run.records(RecordKind::Group).await;
            let order: Vec<(&str, &RunEnd, Option<Stopper>)> = groups
                .iter()
                .map(|r| (r.group.as_str(), &r.end, r.stopper))
                .collect();
            let mut expected = vec![
                ("a", &RunEnd::Ready, None),
                ("b", &RunEnd::Cut, Some(Stopper::FileChange)),
            ];
            // A failed `a` skips no group that has already run, so the change of `b` still runs.
            let of_a = if fails {
                &RunEnd::Failed
            } else {
                &RunEnd::Ready
            };
            expected.push(("a", of_a, None));
            expected.push(("b", &RunEnd::Ready, None));
            assert_eq!(order, expected, "a fails: {fails}");
        }
    }

    /// A rerun of `b` queued behind its task has a run of its own, and then a save of `a` keeps the
    /// rerun back. Catches that run lasting through the rebuild of `a`.
    #[tokio::test]
    async fn a_queued_rerun_that_is_parked_ends_its_run() {
        let dir = TempDir::new().unwrap();
        let (mark, again) = (dir.path().join("mark"), dir.path().join("again"));
        let gate = dir.path().join("gate");
        let first = format!(
            "test -f '{mark}' || {{ touch '{mark}'; exit 0; }}; {wait}",
            mark = mark.display(),
            wait = wait_for(&again),
        );
        let groups = vec![
            task_group("a", &[], &first),
            task_group("b", &["a"], &wait_for(&gate)),
        ];
        let mut run = Recorded::new(create_test_engine(groups));

        run.engine.startup().await.unwrap();
        assert!(pump_until(&mut run.engine, |e| e.running_tasks.contains("b:b-task")).await);
        run.engine.route_changes(saved("x.b")).await.unwrap();
        run.engine.route_changes(saved("x.a")).await.unwrap();
        std::fs::write(&gate, "").unwrap();
        assert!(pump_until(&mut run.engine, |e| !e.running_tasks.contains("b:b-task")).await);
        std::fs::write(&again, "").unwrap();
        assert!(pump_until(&mut run.engine, |e| e.running_tasks.is_empty()).await);

        let groups = run.records(RecordKind::Group).await;
        let order: Vec<(&str, &RunEnd, Option<Stopper>)> = groups
            .iter()
            .map(|r| (r.group.as_str(), &r.end, r.stopper))
            .collect();
        let cut = ("b", &RunEnd::Cut, Some(Stopper::FileChange));
        assert_eq!(
            order,
            [
                ("a", &RunEnd::Ready, None),
                cut,
                cut,
                ("a", &RunEnd::Ready, None),
                ("b", &RunEnd::Ready, None),
            ]
        );
    }

    #[tokio::test]
    async fn a_restart_of_one_task_cuts_the_run_and_begins_none() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");
        let group = task_group("a", &[], &wait_for(&gate));
        let mut run = Recorded::new(create_test_engine(vec![group]));

        run.engine.startup().await.unwrap();
        run.engine.restart_process("a", "a-task").await.unwrap();
        std::fs::write(&gate, "").unwrap();
        settle(&mut run.engine, &["a"]).await;

        assert_eq!(
            run.runs().await,
            [cut(Stopper::Restart, TriggerKind::Startup)]
        );
    }

    #[tokio::test]
    async fn a_reload_cuts_the_run_of_a_group_it_rebuilds() {
        let dir = TempDir::new().unwrap();
        let config = dir.path().join("zaz.toml");
        let write = |command: &str| {
            std::fs::write(
                &config,
                format!(
                    "[[groups]]\nname = \"a\"\npatterns = [\"*.a\"]\n\
                     [[groups.services]]\nname = \"web\"\ncommand = \"{command}\"\n\
                     ready_check = \"false\"\n"
                ),
            )
            .unwrap();
        };
        write("sleep 30");
        let mut run = Recorded::new(guarded_engine(&config));

        run.engine.startup().await.unwrap();
        write("sleep 31");
        reload_from_disk(&mut run.engine).await;

        assert_eq!(
            run.runs().await.first(),
            Some(&cut(Stopper::Reload, TriggerKind::Startup))
        );
    }

    #[tokio::test]
    async fn a_shutdown_or_interrupt_cuts_each_open_run() {
        for (interrupt, by) in [(false, Stopper::Shutdown), (true, Stopper::Interrupt)] {
            let mut group = service_group("a", &[]);
            group.services[0].ready_check = Some("false".to_string());
            let mut run = Recorded::new(create_test_engine(vec![group]));

            run.engine.startup().await.unwrap();
            if interrupt {
                run.engine.mark_interrupted();
            }
            run.engine.shutdown().await.unwrap();

            assert_eq!(run.runs().await, [cut(by, TriggerKind::Startup)]);
        }
    }

    /// The service has exited on its own and never read ready, so the shutdown has nothing to
    /// signal. Catches a run that is dropped unless a process was stopped.
    #[tokio::test]
    async fn a_run_that_zaz_signalled_nothing_in_is_still_cut() {
        let mut group = service_group("a", &[]);
        group.services[0].command = "true".to_string();
        group.services[0].ready_check = Some("false".to_string());
        let mut run = Recorded::new(create_test_engine(vec![group]));

        run.engine.startup().await.unwrap();
        let exited = pump_until(&mut run.engine, |e| !e.groups["a"].services[0].is_running()).await;
        assert!(exited);
        run.engine.shutdown().await.unwrap();

        assert_eq!(
            run.runs().await,
            [cut(Stopper::Shutdown, TriggerKind::Startup)]
        );
    }

    /// Config validation refuses such a command, so only an engine built from parts reaches this.
    #[tokio::test]
    async fn a_command_that_does_not_expand_is_recorded_as_never_spawned() {
        let group = task_group("a", &[], "echo ${missing}");
        let mut run = Recorded::new(create_test_engine(vec![group]));

        run.engine.startup().await.unwrap();
        run.engine.wait_for_tasks().await;

        let tasks = run.records(RecordKind::Task).await;
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].command.as_deref(), Some("echo ${missing}"));
        assert!(
            matches!(tasks[0].end, RunEnd::NeverSpawned(ref why) if why.contains("missing")),
            "{:?}",
            tasks[0].end
        );
    }

    /// A stop before the spawn attempts no process. Catches a task record for a run that never
    /// was.
    #[tokio::test]
    async fn a_task_cancelled_before_its_spawn_leaves_no_record() {
        let group = task_group("a", &[], "true");
        let mut run = Recorded::new(create_test_engine(vec![group]));
        run.engine.task_groups.terminate();

        run.engine.startup().await.unwrap();
        run.engine.wait_for_tasks().await;

        assert!(run.records(RecordKind::Task).await.is_empty());
    }
}
