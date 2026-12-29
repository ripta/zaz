//! The reruns a manual restart owes.
//!
//! A manual restart stops each task run it covers, and owes that task one rerun. The group keeps
//! the rerun, with its files, until it starts. That way a skip, a reload, a second restart, or a
//! wait for a dependency cannot lose it. A file change stops nothing and only queues behind a run.

use super::restarts::OwedRerun;
use super::*;

impl Engine {
    /// Stop each task run a manual restart covers, and record the rerun it owes that task.
    ///
    /// This runs before the restart runs anything. It takes the rerun queued behind each run off the
    /// queue, so that rerun waits for the group's next run like the rest of what the restart owes.
    /// A run whose task a reload removed is stopped too, and owes nothing.
    pub(super) fn stop_runs_for_restart(&mut self, scope: &RestartScope) {
        let covered: Vec<(String, String)> = self
            .runs
            .keys()
            .filter_map(|task_id| task_id.split_once(':'))
            .filter(|(group, task)| match scope {
                RestartScope::Process {
                    group: named,
                    process,
                } => group == named && task == process,
                RestartScope::Group(named) => group == named,
                RestartScope::All => true,
            })
            .map(|(group, task)| (group.to_string(), task.to_string()))
            .collect();

        for (group_name, task_name) in covered {
            let task_id = format!("{group_name}:{task_name}");
            let files = self.rerun_files(&group_name, &task_name);

            let Some(run) = self.runs.get(&task_id) else {
                continue;
            };

            tracing::info!(
                group = %group_name,
                task = %task_name,
                "stopping a task run for a restart"
            );
            run.request_restart();
            self.pending_tasks.remove(&task_id);

            // A reload's run restarts nothing behind its group. The user's restart does.
            self.suppress_task_completion_cascade.remove(&group_name);

            let Some(group) = self.groups.get_mut(&group_name) else {
                continue;
            };

            if group.config.tasks.iter().any(|t| t.name() == task_name) {
                let rerun = group.restart.reruns.entry(task_name).or_default();
                rerun.files = files;
            }
        }
    }

    /// The files a rerun of the task covers now: those of an owed rerun, of the run in flight, and
    /// of the rerun queued behind it, in that order. With none of those, it covers every file.
    pub(super) fn rerun_files(&self, group_name: &str, task_name: &str) -> RunFiles {
        let task_id = format!("{group_name}:{task_name}");
        let owed = self
            .groups
            .get(group_name)
            .and_then(|group| group.restart.reruns.get(task_name))
            .map(|rerun| &rerun.files);
        let running = self.runs.get(&task_id).map(|run| &run.files);
        let queued = self.pending_tasks.get(&task_id);

        [owed, running, queued]
            .into_iter()
            .flatten()
            .cloned()
            .reduce(|mut files, more| {
                files.join(&more);
                files
            })
            .unwrap_or_default()
    }

    /// The files that a run of the group starts the task for.
    ///
    /// A task that is idle takes the rerun a restart owes it, so its files come ahead of the
    /// trigger's changed files. A running task leaves the record to [`Engine::queue_rerun`].
    pub(super) fn start_files(
        &mut self,
        group_name: &str,
        task: &TaskCommand,
        trigger_ctx: &TriggerContext,
    ) -> RunFiles {
        let task_name = task.name();
        let task_id = format!("{group_name}:{task_name}");
        let owed = if self.running_tasks.contains(&task_id) {
            None
        } else {
            self.forget_rerun(group_name, task_name)
        };

        let Some(owed) = owed else {
            return trigger_ctx.run_files(task);
        };

        let mut files = owed.files;
        files.join_changed(&trigger_ctx.run_files(task));

        files
    }

    pub(super) fn owes_rerun(&self, group_name: &str, task_name: &str) -> bool {
        self.groups
            .get(group_name)
            .is_some_and(|group| group.restart.reruns.contains_key(task_name))
    }

    pub(super) fn owed_rerun_mut(
        &mut self,
        group_name: &str,
        task_name: &str,
    ) -> Option<&mut OwedRerun> {
        self.groups
            .get_mut(group_name)?
            .restart
            .reruns
            .get_mut(task_name)
    }

    pub(super) fn forget_rerun(&mut self, group_name: &str, task_name: &str) -> Option<OwedRerun> {
        self.groups
            .get_mut(group_name)?
            .restart
            .reruns
            .shift_remove(task_name)
    }

    /// Take the owed rerun that starts as the run of its task ends, and return its files.
    pub(super) fn take_due_rerun(&mut self, group_name: &str, task_name: &str) -> Option<RunFiles> {
        if !self.owed_rerun_mut(group_name, task_name)?.due {
            return None;
        }

        self.forget_rerun(group_name, task_name)
            .map(|rerun| rerun.files)
    }

    /// Put back a due rerun that has to wait after all, for the group's next run.
    pub(super) fn keep_owed_rerun(&mut self, group_name: &str, task_name: &str, files: RunFiles) {
        if let Some(group) = self.groups.get_mut(group_name) {
            let rerun = OwedRerun { files, due: false };
            group.restart.reruns.insert(task_name.to_string(), rerun);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use tempfile::TempDir;
    use zaz_config::{Group, HumanDuration, RunTimeout, TaskCommand};

    use super::super::restarts::tests::{
        crash_and_see_it, expire, expire_service, gated, gated_group, pid, remove, save,
        service_group, settle, tick, touch,
    };
    use super::super::tests::{
        create_test_engine, group_status, pump_until, read_trace, test_config, KillOnDrop,
    };
    use super::super::*;

    /// A directory of files that drive and record the runs of probe tasks.
    struct Probes {
        dir: TempDir,
    }

    impl Probes {
        fn new() -> Self {
            Self {
                dir: TempDir::new().unwrap(),
            }
        }

        fn path(&self, task: &str, kind: &str) -> PathBuf {
            self.dir.path().join(format!("{task}.{kind}"))
        }

        /// A task that records each start with its files, and holds until its `go` file. It then
        /// fails while its `fail` file exists.
        ///
        /// A SIGTERM is recorded too. The task then lingers until its `die` file, so a test says
        /// how long the grace of a stop lasts. Every wait ends with the directory.
        fn task(&self, name: &str) -> TaskCommand {
            let dir = self.dir.path().display();
            let file = |kind| self.path(name, kind).display().to_string();
            let wait = |kind| {
                let path = file(kind);
                format!("while [ -d '{dir}' ] && [ ! -f '{path}' ]; do sleep 0.02; done")
            };

            TaskCommand::new(
                name,
                format!(
                    "trap \"echo term >> '{term}'; {die}; test ! -f '{fail}'; exit\" TERM; \
                     echo run ${{zaz:files}} >> '{runs}'; {go}; test ! -f '{fail}'",
                    term = file("term"),
                    die = wait("die"),
                    fail = file("fail"),
                    runs = file("runs"),
                    go = wait("go"),
                ),
            )
        }

        fn on_change(&self, name: &str) -> TaskCommand {
            let mut task = self.task(name);
            task.on_change_only = true;
            task
        }

        fn touch(&self, task: &str, kind: &str) {
            touch(&self.path(task, kind));
        }

        fn remove(&self, task: &str, kind: &str) {
            remove(&self.path(task, kind));
        }

        /// What each start of the task was given.
        fn runs(&self, task: &str) -> Vec<String> {
            read_trace(&self.path(task, "runs"))
        }

        fn signals(&self, task: &str) -> usize {
            read_trace(&self.path(task, "term")).len()
        }

        async fn started(&self, engine: &mut Engine, task: &str, count: usize) {
            let started = pump_until(engine, |_| self.runs(task).len() >= count).await;
            assert!(started, "{task} ran {:?}", self.runs(task));
        }

        async fn signalled(&self, engine: &mut Engine, task: &str) {
            let signalled = pump_until(engine, |_| self.signals(task) > 0).await;
            assert!(signalled, "{task} was never stopped");
        }
    }

    /// A group that watches `*.<name>` and has these tasks.
    fn group_with(name: &str, deps: &[&str], tasks: Vec<TaskCommand>) -> Group {
        let mut group = service_group(name, deps);
        group.services = vec![];
        group.tasks = tasks;
        group
    }

    /// The service group `a`, ready only while `gate` exists.
    fn gated_a(gate: &Path) -> Group {
        let mut a = service_group("a", &[]);
        a.services = vec![gated("a", gate)];
        a.services[0].ready_timeout = Some(HumanDuration::from_millis(60_000));
        a
    }

    /// An engine that never kills a run it stops within the time a test takes. A stop then lasts
    /// until the test lets the task die, however slow the machine is.
    async fn started_engine(groups: Vec<Group>) -> KillOnDrop {
        let mut engine = create_test_engine(groups);
        engine.set_stop_grace(Duration::from_secs(600));
        engine.startup().await.unwrap();
        engine
    }

    /// Apply these groups as a reload does.
    async fn apply(engine: &mut Engine, groups: Vec<Group>) {
        let evaluated = engine.evaluated.clone();
        engine
            .apply_prepared(Prepared {
                config: test_config(groups),
                evaluated,
            })
            .await;
    }

    /// The group with a limit that a run already going has passed. A reload that changes only
    /// limits rebuilds nothing, and pushes them to the runs in flight.
    fn past_its_limit(group: &Group) -> Group {
        let mut group = group.clone();
        for task in &mut group.tasks {
            task.run_timeout = Some(RunTimeout::After(Duration::from_millis(1)));
        }

        group
    }

    async fn drained(engine: &mut Engine, task_id: &str) {
        let drained = pump_until(engine, |e| !e.running_tasks.contains(task_id)).await;
        assert!(drained, "{task_id} never completed");
    }

    /// Wait for the processes of every run to be gone, with nothing driving the engine.
    async fn runs_over(engine: &Engine) {
        for _ in 0..500 {
            if engine.task_groups.is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        panic!("a run never ended");
    }

    fn task_state(engine: &Engine, group: &str, task: &str) -> ProcessState {
        engine.groups[group]
            .state
            .tasks
            .iter()
            .find(|state| state.name == task)
            .unwrap()
            .clone()
    }

    fn owed(engine: &Engine, group: &str) -> Vec<String> {
        engine.groups[group]
            .restart
            .reruns
            .keys()
            .cloned()
            .collect()
    }

    fn logs(engine: &mut Engine, task: &str) -> Vec<String> {
        engine.process_incoming_logs().unwrap();
        engine
            .get_logs(task, None)
            .unwrap()
            .into_iter()
            .map(|line| line.content)
            .collect()
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum By {
        Process,
        Group,
        All,
    }

    async fn restart(engine: &mut Engine, by: By, group: &str, task: &str) {
        match by {
            By::Process => engine.restart_process(group, task).await.unwrap(),
            By::Group => engine.restart_group(group).await.unwrap(),
            By::All => engine.restart_all().await.unwrap(),
        }
    }

    /// Every restart path stops the runs in its scope and starts one rerun of each, with the run's
    /// files and then the queued ones. An idle `on_change_only` task stays idle. Catches a restart
    /// that queues behind a run, one that drops a run's files, and one that reaches past its
    /// scope.
    #[tokio::test]
    async fn a_restart_stops_the_runs_in_its_scope_and_reruns_each_with_its_files() {
        for by in [By::Process, By::Group, By::All] {
            let probes = Probes::new();
            let mut g = group_with(
                "g",
                &[],
                vec![probes.task("plain"), probes.on_change("watch")],
            );
            g.tasks.push(probes.on_change("idle"));
            for task in ["plain", "watch", "idle"] {
                probes.touch(task, "die");
            }
            probes.touch("plain", "go");
            probes.touch("idle", "go");
            let mut engine = started_engine(vec![g]).await;
            settle(&mut engine, &["g"]).await;

            probes.remove("plain", "go");
            save(&mut engine, "one.g").await;
            probes.started(&mut engine, "plain", 2).await;
            probes.started(&mut engine, "watch", 1).await;
            drained(&mut engine, "g:idle").await;
            save(&mut engine, "two.g").await;
            probes.started(&mut engine, "idle", 2).await;
            drained(&mut engine, "g:idle").await;

            restart(&mut engine, by, "g", "watch").await;
            assert_eq!(group_status(&engine, "g"), GroupStatus::Running, "{by:?}");

            probes.started(&mut engine, "watch", 2).await;
            let rerun = probes.runs("watch")[1].clone();
            let at = |file| {
                rerun
                    .find(file)
                    .unwrap_or_else(|| panic!("{by:?}: {rerun}"))
            };
            assert!(at("one.g") < at("two.g"), "{by:?}: {rerun}");
            assert_eq!(
                task_state(&engine, "g", "watch").status,
                ProcessStatus::Running
            );

            let stopped = if by == By::Process { 0 } else { 1 };
            assert_eq!(probes.signals("watch"), 1, "{by:?}");
            assert_eq!(probes.signals("plain"), stopped, "{by:?}");
            if stopped == 1 {
                probes.started(&mut engine, "plain", 3).await;
                assert!(probes.runs("plain")[2].contains("two.g"), "{by:?}");
            }

            for task in ["plain", "watch"] {
                probes.touch(task, "go");
            }
            settle(&mut engine, &["g"]).await;
            tick(&mut engine, 5).await;

            assert_eq!(probes.runs("watch").len(), 2, "{by:?}");
            assert_eq!(probes.runs("idle").len(), 2, "{by:?}");
            // Without a stop, the rerun queued by the second save still follows.
            assert_eq!(probes.runs("plain").len(), 3, "{by:?}");
            assert!(owed(&engine, "g").is_empty(), "{by:?}");

            engine.shutdown().await.unwrap();
        }
    }

    /// The stopped run is dropped however it ends, and the rerun settles the group. A second
    /// restart during the grace signals nothing and adds no rerun. Catches a run judged by its
    /// exit after zaz cut it short.
    #[tokio::test]
    async fn a_stopped_run_never_settles_its_group() {
        for fails in [false, true] {
            let probes = Probes::new();
            let b = group_with("b", &[], vec![probes.task("build")]);
            let d = service_group("d", &["b"]);
            probes.touch("build", "go");
            let mut engine = started_engine(vec![b, d]).await;
            settle(&mut engine, &["b", "d"]).await;

            let old = pid(&engine, "d");
            probes.remove("build", "go");
            save(&mut engine, "x.b").await;
            probes.started(&mut engine, "build", 2).await;

            if fails {
                probes.touch("build", "fail");
            }
            engine.restart_group("b").await.unwrap();
            probes.signalled(&mut engine, "build").await;
            engine.restart_group("b").await.unwrap();
            tick(&mut engine, 5).await;
            assert_eq!(probes.runs("build").len(), 2);
            probes.touch("build", "die");

            probes.started(&mut engine, "build", 3).await;
            assert_eq!(probes.signals("build"), 1, "fails={fails}");
            assert_eq!(group_status(&engine, "b"), GroupStatus::Running);
            assert_eq!(group_status(&engine, "d"), GroupStatus::Ready);
            assert_eq!(pid(&engine, "d"), old);

            if fails {
                probes.remove("build", "fail");
            }
            probes.touch("build", "go");
            let followed = pump_until(&mut engine, |e| pid(e, "d") != old).await;
            assert!(followed, "fails={fails}");
            settle(&mut engine, &["b", "d"]).await;
            tick(&mut engine, 5).await;

            assert_eq!(probes.runs("build").len(), 3);
            assert_eq!(
                task_state(&engine, "b", "build").status,
                ProcessStatus::Success
            );

            engine.shutdown().await.unwrap();
        }
    }

    /// The restart's line stands in place of the one that names the signal.
    #[tokio::test]
    async fn the_log_names_the_restart_and_not_the_signal() {
        let task = TaskCommand::new("build", "exec sleep 30");
        let mut engine = started_engine(vec![group_with("b", &[], vec![task])]).await;
        let spawned = pump_until(&mut engine, |e| !e.task_groups.pgids().is_empty()).await;
        assert!(spawned);
        let first = engine.task_groups.pgids()[0];

        engine.restart_process("b", "build").await.unwrap();
        let rerun = pump_until(&mut engine, |e| {
            let pgids = e.task_groups.pgids();
            pgids.len() == 1 && pgids[0] != first
        })
        .await;
        assert!(rerun);

        let lines = logs(&mut engine, "build");
        assert!(
            lines.contains(&"stopped for a restart".to_string()),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|line| line.contains("signal")),
            "{lines:?}"
        );

        engine.shutdown().await.unwrap();
    }

    /// A run that ignores SIGTERM is killed once the grace is over, and the run beside it is left
    /// alone.
    #[tokio::test]
    async fn a_run_that_ignores_sigterm_is_killed_and_no_other() {
        let probes = Probes::new();
        let mut stubborn = probes.task("stubborn");
        let cut = stubborn.command.find("; echo run").unwrap();
        stubborn.command = format!("trap '' TERM{}", &stubborn.command[cut..]);
        let b = group_with("b", &[], vec![stubborn, probes.task("other")]);
        let mut engine = create_test_engine(vec![b]);
        engine.startup().await.unwrap();
        probes.started(&mut engine, "stubborn", 1).await;
        probes.started(&mut engine, "other", 1).await;

        engine.restart_process("b", "stubborn").await.unwrap();
        probes.started(&mut engine, "stubborn", 2).await;

        assert_eq!(probes.signals("other"), 0);
        assert_eq!(probes.runs("other").len(), 1);
        for task in ["stubborn", "other"] {
            probes.touch(task, "go");
        }
        settle(&mut engine, &["b"]).await;

        engine.shutdown().await.unwrap();
    }

    /// `zaz_restart_all` stops the runs of a group it then leaves waiting. Its tasks read
    /// `Pending`, and one rerun each starts at the release, with every file. A save during the wait
    /// joins that run. Catches a queued rerun that starts past the gate, and a run that goes on
    /// against a dependency being rebuilt.
    #[tokio::test]
    async fn restart_all_reruns_a_waiting_group_at_its_release() {
        let probes = Probes::new();
        let gate = probes.dir.path().join("gate");
        touch(&gate);
        let b = group_with(
            "b",
            &["a"],
            vec![probes.task("plain"), probes.on_change("watch")],
        );
        probes.touch("plain", "go");
        for task in ["plain", "watch"] {
            probes.touch(task, "die");
        }
        let mut engine = started_engine(vec![gated_a(&gate), b]).await;
        settle(&mut engine, &["a", "b"]).await;

        probes.remove("plain", "go");
        save(&mut engine, "one.b").await;
        probes.started(&mut engine, "plain", 2).await;
        probes.started(&mut engine, "watch", 1).await;
        save(&mut engine, "two.b").await;

        remove(&gate);
        engine.restart_all().await.unwrap();
        drained(&mut engine, "b:plain").await;
        drained(&mut engine, "b:watch").await;
        tick(&mut engine, 5).await;

        assert!(engine.running_tasks.is_empty(), "a rerun started early");
        assert_eq!(group_status(&engine, "b"), GroupStatus::Waiting);
        for task in ["plain", "watch"] {
            let state = task_state(&engine, "b", task);
            assert_eq!(state.status, ProcessStatus::Pending, "{task}");
            assert!(state.last_finished_at.is_some(), "{task}");
            assert_eq!((state.exit_code, state.duration_ms), (None, None), "{task}");
        }

        save(&mut engine, "three.b").await;
        for task in ["plain", "watch"] {
            probes.touch(task, "go");
        }
        touch(&gate);
        settle(&mut engine, &["a", "b"]).await;
        tick(&mut engine, 5).await;

        for (task, runs) in [("plain", 3), ("watch", 2)] {
            let seen = probes.runs(task);
            assert_eq!(seen.len(), runs, "{task}: {seen:?}");
            for file in ["one.b", "two.b", "three.b"] {
                assert!(seen[runs - 1].contains(file), "{task}: {seen:?}");
            }
        }
        assert!(owed(&engine, "b").is_empty());

        engine.shutdown().await.unwrap();
    }

    /// Catches a release that starts a second rerun beside the one that waits out the grace.
    #[tokio::test]
    async fn a_release_during_the_grace_gives_one_rerun() {
        let probes = Probes::new();
        let b = group_with("b", &["a"], vec![probes.task("build")]);
        probes.touch("build", "go");
        let mut engine = started_engine(vec![service_group("a", &[]), b]).await;
        settle(&mut engine, &["a", "b"]).await;

        probes.remove("build", "go");
        save(&mut engine, "x.b").await;
        probes.started(&mut engine, "build", 2).await;
        engine.restart_all().await.unwrap();

        let released = pump_until(&mut engine, |e| {
            group_status(e, "b") == GroupStatus::Running
        })
        .await;
        assert!(released);
        assert_eq!(probes.runs("build").len(), 2);

        probes.touch("build", "go");
        probes.touch("build", "die");
        settle(&mut engine, &["a", "b"]).await;
        tick(&mut engine, 5).await;
        assert_eq!(probes.runs("build").len(), 3);

        engine.shutdown().await.unwrap();
    }

    /// An owed rerun outlives a skip, a second restart, and a reload that keeps its task. The next
    /// run of the group starts it, even the restart a skipped group is owed, in a group with no
    /// startup task. Catches a record lost on the way, and a cascade that finds nothing to run.
    #[tokio::test]
    async fn an_owed_rerun_waits_out_a_skip_a_second_restart_and_a_reload() {
        for reloaded in [false, true] {
            let probes = Probes::new();
            let gate = probes.dir.path().join("gate");
            touch(&gate);
            let mut b = group_with(
                "b",
                &["a"],
                vec![probes.on_change("watch"), probes.on_change("gone")],
            );
            for task in ["watch", "gone"] {
                probes.touch(task, "die");
            }
            let a = gated_a(&gate);
            let mut engine = started_engine(vec![a.clone(), b.clone()]).await;
            settle(&mut engine, &["a", "b"]).await;

            save(&mut engine, "x.b").await;
            probes.started(&mut engine, "watch", 1).await;
            probes.started(&mut engine, "gone", 1).await;
            remove(&gate);
            engine.restart_all().await.unwrap();
            expire(&mut engine, "a").await;
            drained(&mut engine, "b:watch").await;
            drained(&mut engine, "b:gone").await;
            assert_eq!(group_status(&engine, "b"), GroupStatus::Skipped);
            assert_eq!(
                task_state(&engine, "b", "watch").status,
                ProcessStatus::Pending
            );

            engine.restart_all().await.unwrap();
            expire(&mut engine, "a").await;
            assert_eq!(owed(&engine, "b").len(), 2, "reloaded={reloaded}");
            // Status shows what the owed restart waits for on each task it will run.
            let status = engine.status_snapshot();
            assert!(status.groups["b"]
                .tasks
                .iter()
                .all(|task| task.restart_owed.is_some()));

            for task in ["watch", "gone"] {
                probes.touch(task, "go");
            }
            if reloaded {
                b.tasks.pop();
                apply(&mut engine, vec![a, b]).await;
                assert_eq!(owed(&engine, "b"), ["watch"]);
            }

            touch(&gate);
            engine.restart_process("a", "a").await.unwrap();
            settle(&mut engine, &["a"]).await;
            if reloaded {
                // A rebuilt group has not begun, so it is owed no restart and waits for a run.
                engine.restart_group("b").await.unwrap();
            }
            settle(&mut engine, &["a", "b"]).await;
            tick(&mut engine, 5).await;

            let runs = probes.runs("watch");
            assert_eq!(runs.len(), 2, "reloaded={reloaded}: {runs:?}");
            assert!(runs[1].contains("x.b"), "{runs:?}");
            let gone = if reloaded { 1 } else { 2 };
            assert_eq!(probes.runs("gone").len(), gone, "reloaded={reloaded}");
            assert!(owed(&engine, "b").is_empty());

            engine.shutdown().await.unwrap();
        }
    }

    /// A restart of one task takes the rerun owed to it, and starts it right after the stop even in
    /// a waiting group. A later restart of the group then finds nothing owed. Catches an entry
    /// left behind, which would run an idle `on_change_only` task.
    #[tokio::test]
    async fn a_task_restart_takes_the_owed_rerun() {
        for during_the_grace in [true, false] {
            let probes = Probes::new();
            let gate = probes.dir.path().join("gate");
            touch(&gate);
            let b = group_with("b", &["a"], vec![probes.on_change("watch")]);
            let mut engine = started_engine(vec![gated_a(&gate), b]).await;
            settle(&mut engine, &["a", "b"]).await;

            save(&mut engine, "x.b").await;
            probes.started(&mut engine, "watch", 1).await;
            remove(&gate);
            engine.restart_all().await.unwrap();
            probes.signalled(&mut engine, "watch").await;
            if !during_the_grace {
                probes.touch("watch", "die");
                drained(&mut engine, "b:watch").await;
            }

            engine.restart_process("b", "watch").await.unwrap();
            probes.touch("watch", "die");
            probes.started(&mut engine, "watch", 2).await;
            assert_eq!(group_status(&engine, "b"), GroupStatus::Waiting);
            assert!(probes.runs("watch")[1].contains("x.b"));
            assert!(owed(&engine, "b").is_empty(), "{during_the_grace}");

            probes.touch("watch", "go");
            drained(&mut engine, "b:watch").await;
            touch(&gate);
            settle(&mut engine, &["a", "b"]).await;
            engine.restart_group("b").await.unwrap();
            settle(&mut engine, &["a", "b"]).await;
            tick(&mut engine, 5).await;
            assert_eq!(probes.runs("watch").len(), 2, "{during_the_grace}");

            engine.shutdown().await.unwrap();
        }
    }

    /// A restart of one task in a skipped group does not settle the group while another task is owed
    /// a rerun, whether the restarted task passes or fails. The group settles on its next run, which
    /// starts the owed rerun. Catches services started after a task that was cut short.
    #[tokio::test]
    async fn a_task_restart_never_settles_a_skipped_group_that_owes_another_rerun() {
        for fails in [false, true] {
            let probes = Probes::new();
            let gate = probes.dir.path().join("gate");
            touch(&gate);
            let mut b = service_group("b", &["a"]);
            b.tasks = vec![probes.task("cut"), probes.task("other")];
            probes.touch("cut", "die");
            probes.touch("other", "go");
            let mut engine = started_engine(vec![gated_a(&gate), b]).await;
            probes.started(&mut engine, "cut", 1).await;
            drained(&mut engine, "b:other").await;

            remove(&gate);
            engine.restart_all().await.unwrap();
            drained(&mut engine, "b:cut").await;
            expire(&mut engine, "a").await;
            assert_eq!(group_status(&engine, "b"), GroupStatus::Skipped);

            if fails {
                probes.touch("other", "fail");
            }
            engine.restart_process("b", "other").await.unwrap();
            drained(&mut engine, "b:other").await;
            tick(&mut engine, 5).await;

            let ended = if fails {
                ProcessStatus::Failed
            } else {
                ProcessStatus::Success
            };
            assert_eq!(task_state(&engine, "b", "other").status, ended);
            assert_eq!(group_status(&engine, "b"), GroupStatus::Skipped);
            assert!(pid(&engine, "b").is_none(), "fails={fails}");
            assert_eq!(owed(&engine, "b"), ["cut"]);

            if fails {
                probes.remove("other", "fail");
            }
            probes.touch("cut", "go");
            touch(&gate);
            engine.restart_group("a").await.unwrap();
            settle(&mut engine, &["a", "b"]).await;
            assert_eq!(probes.runs("cut").len(), 2, "fails={fails}");
            assert!(pid(&engine, "b").is_some(), "fails={fails}");

            engine.shutdown().await.unwrap();
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Respawn {
        Crash,
        Restart,
        RestartWithoutCheck,
        CrashAfterTimeout,
    }

    /// Wait for a new service process of `b`, other than `old`, to count as ready.
    async fn respawned(engine: &mut Engine, old: Option<u32>) {
        let done = pump_until(engine, |e| {
            pid(e, "b").is_some()
                && pid(e, "b") != old
                && e.groups["b"].state.services[0].status == ProcessStatus::Running
                && e.groups["b"].pending_ready.is_none()
        })
        .await;
        assert!(done, "{:?}", engine.state().groups);
    }

    /// Run `b`'s task, stop it with a restart of every group, and let `a` fail its boot. `b` is then
    /// skipped and owes its task a rerun, and its old service still runs.
    async fn skip_b_while_it_owes_a_rerun(engine: &mut Engine, probes: &Probes, gate: &Path) {
        settle(engine, &["a", "b", "c"]).await;
        probes.touch("watch", "die");
        save(engine, "x.b").await;
        probes.started(engine, "watch", 1).await;

        remove(gate);
        engine.restart_all().await.unwrap();
        drained(engine, "b:watch").await;
        expire(engine, "a").await;
        tick(engine, 5).await;

        assert_eq!(group_status(engine, "b"), GroupStatus::Skipped);
        assert_eq!(owed(engine, "b"), ["watch"]);
    }

    /// A service that comes back and passes leaves its skipped or failed group blocked while the
    /// group owes a rerun. The rerun runs once its dependency recovers. Catches a group, and the
    /// ones behind it, that read `Ready` on a task that never ran.
    #[tokio::test]
    async fn a_service_that_comes_back_leaves_a_group_that_owes_a_rerun_blocked() {
        for case in [
            Respawn::Crash,
            Respawn::Restart,
            Respawn::RestartWithoutCheck,
            Respawn::CrashAfterTimeout,
        ] {
            let probes = Probes::new();
            let [a_gate, b_gate] = ["a", "b"].map(|n| probes.dir.path().join(n));
            touch(&a_gate);
            touch(&b_gate);
            let mut b = if case == Respawn::RestartWithoutCheck {
                service_group("b", &["a"])
            } else {
                gated_group("b", &["a"], &b_gate)
            };
            b.tasks = vec![probes.on_change("watch")];
            let c = service_group("c", &["b"]);
            let mut engine = started_engine(vec![gated_a(&a_gate), b, c]).await;
            skip_b_while_it_owes_a_rerun(&mut engine, &probes, &a_gate).await;

            let mut old = pid(&engine, "b");
            let mut blocked = GroupStatus::Skipped;
            match case {
                Respawn::Crash => crash_and_see_it(&mut engine, "b").await,
                Respawn::Restart | Respawn::RestartWithoutCheck => {
                    engine.restart_process("b", "b").await.unwrap();
                }
                Respawn::CrashAfterTimeout => {
                    remove(&b_gate);
                    crash_and_see_it(&mut engine, "b").await;
                    expire_service(&mut engine, "b").await;
                    tick(&mut engine, 5).await;
                    blocked = GroupStatus::Failed;
                    assert_eq!(group_status(&engine, "b"), blocked);

                    touch(&b_gate);
                    old = pid(&engine, "b");
                    crash_and_see_it(&mut engine, "b").await;
                }
            }
            respawned(&mut engine, old).await;
            tick(&mut engine, 5).await;

            assert_eq!(group_status(&engine, "b"), blocked, "{case:?}");
            assert!(
                matches!(
                    group_status(&engine, "c"),
                    GroupStatus::Skipped | GroupStatus::Waiting
                ),
                "{case:?}: {:?}",
                engine.state().groups
            );
            assert_eq!(owed(&engine, "b"), ["watch"], "{case:?}");

            probes.touch("watch", "go");
            touch(&a_gate);
            engine.restart_process("a", "a").await.unwrap();
            settle(&mut engine, &["a", "b", "c"]).await;
            tick(&mut engine, 5).await;

            assert_eq!(probes.runs("watch").len(), 2, "{case:?}");
            assert!(owed(&engine, "b").is_empty(), "{case:?}");
            assert_eq!(group_status(&engine, "b"), GroupStatus::Ready, "{case:?}");
            assert_eq!(group_status(&engine, "c"), GroupStatus::Ready, "{case:?}");

            engine.shutdown().await.unwrap();
        }
    }

    /// A service restarted by name is still exiting as its dependency recovers, so it spawns after
    /// that. Catches a spawn that drops the owed restart, which is what would start the rerun.
    #[tokio::test]
    async fn a_service_that_spawns_after_its_dependency_recovers_keeps_the_owed_rerun() {
        let probes = Probes::new();
        let gate = probes.dir.path().join("gate");
        touch(&gate);
        let mut b = service_group("b", &["a"]);
        b.tasks = vec![probes.on_change("watch")];
        b.services[0].command = format!(
            "trap \"while [ -d '{dir}' ] && [ ! -f '{die}' ]; do sleep 0.02; done; exit\" TERM; \
             while [ -d '{dir}' ]; do sleep 0.02; done",
            dir = probes.dir.path().display(),
            die = probes.path("service", "die").display(),
        );
        let c = service_group("c", &["b"]);
        let mut engine = started_engine(vec![gated_a(&gate), b, c]).await;
        skip_b_while_it_owes_a_rerun(&mut engine, &probes, &gate).await;

        let old = pid(&engine, "b");
        engine.restart_process("b", "b").await.unwrap();
        probes.touch("watch", "go");
        touch(&gate);
        engine.restart_process("a", "a").await.unwrap();
        settle(&mut engine, &["a"]).await;
        tick(&mut engine, 5).await;
        assert_eq!(pid(&engine, "b"), old, "the old service exited early");

        probes.touch("service", "die");
        let ran = pump_until(&mut engine, |_| probes.runs("watch").len() == 2).await;
        assert!(ran, "{:?}", engine.state().groups);
        settle(&mut engine, &["a", "b", "c"]).await;
        tick(&mut engine, 5).await;

        assert_eq!(probes.runs("watch").len(), 2);
        assert!(owed(&engine, "b").is_empty());
        assert_eq!(group_status(&engine, "c"), GroupStatus::Ready);

        engine.shutdown().await.unwrap();
    }

    /// A restart of a waiting group runs what it is owed, and leaves the change that waits.
    #[tokio::test]
    async fn a_restart_of_a_waiting_group_keeps_its_waiting_change() {
        let probes = Probes::new();
        let gate = probes.dir.path().join("gate");
        touch(&gate);
        let b = group_with("b", &["a"], vec![probes.on_change("watch")]);
        probes.touch("watch", "die");
        let mut engine = started_engine(vec![gated_a(&gate), b]).await;
        settle(&mut engine, &["a", "b"]).await;

        save(&mut engine, "one.b").await;
        probes.started(&mut engine, "watch", 1).await;
        remove(&gate);
        engine.restart_all().await.unwrap();
        drained(&mut engine, "b:watch").await;
        save(&mut engine, "two.b").await;

        probes.touch("watch", "go");
        engine.restart_group("b").await.unwrap();
        probes.started(&mut engine, "watch", 2).await;
        drained(&mut engine, "b:watch").await;
        assert!(owed(&engine, "b").is_empty());
        assert!(engine.groups["b"].restart.waiting_change.is_some());
        assert!(!probes.runs("watch")[1].contains("two.b"));

        touch(&gate);
        settle(&mut engine, &["a", "b"]).await;
        tick(&mut engine, 5).await;
        let runs = probes.runs("watch");
        assert_eq!(runs.len(), 3, "{runs:?}");
        assert!(runs[2].contains("two.b"), "{runs:?}");

        engine.shutdown().await.unwrap();
    }

    /// A group reads `Running` until the rerun it is owed completes, and settles once. Its service
    /// restarts after that, whether or not a startup task runs beside the rerun. Catches a group
    /// settled on its other tasks, and one settled a second time by the rerun.
    #[tokio::test]
    async fn a_group_settles_once_on_the_rerun_it_is_owed() {
        for ordinary in [false, true] {
            let probes = Probes::new();
            let mut b = service_group("b", &[]);
            b.tasks = vec![probes.on_change("watch")];
            if ordinary {
                b.tasks.push(TaskCommand::new("quick", "true"));
            }
            probes.touch("watch", "die");
            let mut engine = started_engine(vec![b]).await;
            settle(&mut engine, &["b"]).await;

            save(&mut engine, "x.b").await;
            probes.started(&mut engine, "watch", 1).await;
            let old = pid(&engine, "b");

            engine.restart_group("b").await.unwrap();
            probes.started(&mut engine, "watch", 2).await;
            tick(&mut engine, 5).await;
            assert_eq!(group_status(&engine, "b"), GroupStatus::Running);
            assert_eq!(pid(&engine, "b"), old, "ordinary={ordinary}");

            probes.touch("watch", "go");
            let mut seen = HashSet::new();
            let settled = pump_until(&mut engine, |e| {
                seen.extend(pid(e, "b").filter(|new| Some(*new) != old));
                !seen.is_empty() && group_status(e, "b") == GroupStatus::Ready
            })
            .await;
            assert!(settled, "ordinary={ordinary}");
            tick(&mut engine, 10).await;
            seen.extend(pid(&engine, "b").filter(|new| Some(*new) != old));
            assert_eq!(seen.len(), 1, "ordinary={ordinary}");

            engine.shutdown().await.unwrap();
        }
    }

    /// A run that ended before the restart reached it keeps its failure. The group still waits for
    /// the rerun, so nothing behind it is skipped. Catches a mark that drops a finished run, and a
    /// failure that settles in the middle of a restart.
    #[tokio::test]
    async fn a_run_already_over_keeps_its_outcome_and_waits_for_the_rerun() {
        let probes = Probes::new();
        let b = group_with("b", &[], vec![probes.task("build")]);
        let d = service_group("d", &["b"]);
        probes.touch("build", "go");
        let mut engine = started_engine(vec![b, d]).await;
        settle(&mut engine, &["b", "d"]).await;

        probes.remove("build", "go");
        save(&mut engine, "x.b").await;
        probes.started(&mut engine, "build", 2).await;
        probes.touch("build", "fail");
        probes.touch("build", "go");
        runs_over(&engine).await;
        probes.remove("build", "go");
        probes.remove("build", "fail");

        engine.restart_all().await.unwrap();
        probes.started(&mut engine, "build", 3).await;

        let lines = logs(&mut engine, "build");
        assert!(
            lines.contains(&"failed: process exited with status 1".to_string()),
            "{lines:?}"
        );
        assert!(
            !lines.contains(&"stopped for a restart".to_string()),
            "{lines:?}"
        );
        assert_eq!(probes.signals("build"), 0);
        assert_eq!(group_status(&engine, "b"), GroupStatus::Running);
        assert_eq!(group_status(&engine, "d"), GroupStatus::Waiting);
        assert!(probes.runs("build")[2].contains("x.b"));

        probes.touch("build", "go");
        settle(&mut engine, &["b", "d"]).await;
        tick(&mut engine, 5).await;
        assert_eq!(probes.runs("build").len(), 3);

        engine.shutdown().await.unwrap();
    }

    /// The files queued behind a run in its limit stop, or behind one already over, wait with the
    /// rerun in a waiting group. The task is `on_change_only`, since a reload reruns any other task
    /// for every file.
    #[tokio::test]
    async fn a_waiting_group_keeps_the_queued_files_of_a_run_it_could_not_stop() {
        for at_its_limit in [true, false] {
            let probes = Probes::new();
            let gate = probes.dir.path().join("gate");
            touch(&gate);
            let b = group_with("b", &["a"], vec![probes.on_change("build")]);
            probes.touch("build", "go");
            let a = gated_a(&gate);
            let mut engine = started_engine(vec![a.clone(), b.clone()]).await;
            settle(&mut engine, &["a", "b"]).await;

            probes.remove("build", "go");
            save(&mut engine, "one.b").await;
            probes.started(&mut engine, "build", 1).await;
            save(&mut engine, "two.b").await;
            if at_its_limit {
                apply(&mut engine, vec![a.clone(), past_its_limit(&b)]).await;
                probes.signalled(&mut engine, "build").await;
                apply(&mut engine, vec![a, b]).await;
            } else {
                probes.touch("build", "go");
                runs_over(&engine).await;
            }

            remove(&gate);
            engine.restart_all().await.unwrap();
            probes.touch("build", "die");
            drained(&mut engine, "b:build").await;
            tick(&mut engine, 5).await;
            assert!(engine.running_tasks.is_empty(), "{at_its_limit}");
            assert_eq!(group_status(&engine, "b"), GroupStatus::Waiting);
            // The failure the run keeps is not the restart's, so its request for a hold to be
            // skipped still stands.
            assert!(engine.groups["b"].restart.skips_hold);

            probes.touch("build", "go");
            touch(&gate);
            settle(&mut engine, &["a", "b"]).await;
            tick(&mut engine, 5).await;
            let runs = probes.runs("build");
            assert_eq!(runs.len(), 2, "{runs:?}");
            assert!(
                runs[1].contains("one.b") && runs[1].contains("two.b"),
                "{at_its_limit}: {runs:?}"
            );

            engine.shutdown().await.unwrap();
        }
    }

    /// A restart that reaches a run in its limit stop signals nothing more. The task reads
    /// `Failed` for its limit, and the groups behind wait for the rerun. A run that passes its
    /// limit during a restart's stop is the restart's, and leaves no failure. Catches a second
    /// signal, and a reason taken over by the later stop.
    #[tokio::test]
    async fn the_first_of_a_limit_and_a_restart_names_the_stop() {
        for limit_first in [true, false] {
            let probes = Probes::new();
            let b = group_with("b", &[], vec![probes.task("build")]);
            let d = service_group("d", &["b"]);
            probes.touch("build", "go");
            let mut engine = started_engine(vec![b.clone(), d.clone()]).await;
            settle(&mut engine, &["b", "d"]).await;

            probes.remove("build", "go");
            save(&mut engine, "x.b").await;
            probes.started(&mut engine, "build", 2).await;
            let lowered = vec![past_its_limit(&b), d.clone()];
            if limit_first {
                apply(&mut engine, lowered).await;
                probes.signalled(&mut engine, "build").await;
                engine.restart_all().await.unwrap();
            } else {
                engine.restart_group("b").await.unwrap();
                probes.signalled(&mut engine, "build").await;
                apply(&mut engine, lowered).await;
                tick(&mut engine, 5).await;
            }
            apply(&mut engine, vec![b, d]).await;
            probes.touch("build", "go");
            probes.touch("build", "die");
            probes.started(&mut engine, "build", 3).await;

            assert_eq!(probes.signals("build"), 1, "{limit_first}");
            assert_ne!(group_status(&engine, "d"), GroupStatus::Skipped);
            let lines = logs(&mut engine, "build");
            let limit = "failed: stopped after passing its run_timeout";
            assert_eq!(
                lines.iter().any(|line| line.starts_with(limit)),
                limit_first,
                "{lines:?}"
            );
            assert_eq!(
                lines.contains(&"stopped for a restart".to_string()),
                !limit_first,
                "{lines:?}"
            );

            settle(&mut engine, &["b", "d"]).await;
            engine.shutdown().await.unwrap();
        }
    }

    /// A restart's cascade, and a file change, queue behind a run and stop nothing.
    #[tokio::test]
    async fn a_cascade_and_a_change_stop_nothing() {
        let probes = Probes::new();
        let c = group_with("c", &["a"], vec![probes.task("build")]);
        probes.touch("build", "go");
        let mut engine = started_engine(vec![service_group("a", &[]), c]).await;
        settle(&mut engine, &["a", "c"]).await;

        probes.remove("build", "go");
        save(&mut engine, "x.c").await;
        probes.started(&mut engine, "build", 2).await;
        let old = pid(&engine, "a");
        engine.restart_group("a").await.unwrap();
        save(&mut engine, "y.c").await;
        let respawned = pump_until(&mut engine, |e| pid(e, "a").is_some() && pid(e, "a") != old);
        assert!(respawned.await);
        tick(&mut engine, 10).await;

        assert_eq!(probes.signals("build"), 0);
        assert_eq!(probes.runs("build").len(), 2);
        probes.touch("build", "go");
        settle(&mut engine, &["a", "c"]).await;

        engine.shutdown().await.unwrap();
    }

    /// A rerun that a file change queued is not a restart's. The failed run still settles its group.
    #[tokio::test]
    async fn a_failed_run_with_a_change_s_rerun_queued_still_fails_its_group() {
        let probes = Probes::new();
        let b = group_with("b", &[], vec![probes.task("build")]);
        let d = service_group("d", &["b"]);
        probes.touch("build", "fail");
        let mut engine = started_engine(vec![b, d]).await;
        probes.started(&mut engine, "build", 1).await;

        save(&mut engine, "x.b").await;
        probes.touch("build", "go");
        probes.started(&mut engine, "build", 2).await;
        drained(&mut engine, "b:build").await;

        assert_eq!(group_status(&engine, "d"), GroupStatus::Skipped);

        engine.shutdown().await.unwrap();
    }

    /// A task restart expands its rerun before it stops anything. Catches a run cut short with no
    /// rerun to follow it.
    #[tokio::test]
    async fn a_task_restart_that_will_not_expand_stops_nothing() {
        let probes = Probes::new();
        let mut b = group_with("b", &[], vec![probes.task("build")]);
        let mut engine = started_engine(vec![b.clone()]).await;
        probes.started(&mut engine, "build", 1).await;

        b.tasks[0].command = "echo ${nope}".to_string();
        apply(&mut engine, vec![b]).await;

        assert!(engine.restart_process("b", "build").await.is_err());
        tick(&mut engine, 5).await;
        assert_eq!(probes.signals("build"), 0);
        assert!(engine.running_tasks.contains("b:build"));
        assert!(owed(&engine, "b").is_empty());

        probes.touch("build", "go");
        engine.shutdown().await.unwrap();
    }

    /// A rerun that a change asks for, and that then waits for a restarting dependency, stays owed
    /// to the restart. A skip that drops the waiting change leaves it. Catches the owed rerun lost
    /// as the old run ends.
    #[tokio::test]
    async fn an_owed_rerun_that_must_wait_after_all_stays_owed() {
        let probes = Probes::new();
        let gate = probes.dir.path().join("gate");
        touch(&gate);
        let b = group_with("b", &["a"], vec![probes.on_change("watch")]);
        let mut engine = started_engine(vec![gated_a(&gate), b]).await;
        settle(&mut engine, &["a", "b"]).await;

        save(&mut engine, "one.b").await;
        probes.started(&mut engine, "watch", 1).await;
        engine.restart_group("b").await.unwrap();
        probes.signalled(&mut engine, "watch").await;
        save(&mut engine, "two.b").await;
        remove(&gate);
        save(&mut engine, "x.a").await;
        tick(&mut engine, 5).await;

        probes.touch("watch", "die");
        drained(&mut engine, "b:watch").await;
        assert_eq!(owed(&engine, "b"), ["watch"]);
        assert_eq!(probes.runs("watch").len(), 1);

        probes.touch("watch", "go");
        touch(&gate);
        settle(&mut engine, &["a", "b"]).await;
        tick(&mut engine, 5).await;
        let runs = probes.runs("watch");
        assert_eq!(runs.len(), 2, "{runs:?}");
        assert!(runs[1].contains("one.b") && runs[1].contains("two.b"));

        engine.shutdown().await.unwrap();
    }

    /// A reload that leaves a rebuilt group to a held batch parks the rerun it owes. Catches a
    /// rerun that starts, ahead of the batch, as the old run ends.
    #[tokio::test]
    async fn a_rebuilt_group_left_to_a_held_batch_keeps_its_owed_rerun_back() {
        let probes = Probes::new();
        let mut b = group_with("b", &[], vec![probes.task("build")]);
        probes.touch("build", "go");
        let mut engine = started_engine(vec![b.clone()]).await;
        settle(&mut engine, &["b"]).await;

        probes.remove("build", "go");
        save(&mut engine, "x.b").await;
        probes.started(&mut engine, "build", 2).await;
        engine.restart_group("b").await.unwrap();
        probes.signalled(&mut engine, "build").await;

        engine.hold_batch_for_test("b");
        b.ignore = vec!["*.tmp".to_string()];
        apply(&mut engine, vec![b]).await;
        probes.touch("build", "die");
        drained(&mut engine, "b:build").await;
        tick(&mut engine, 5).await;
        assert_eq!(probes.runs("build").len(), 2, "the rerun started early");

        probes.touch("build", "go");
        engine.release_held().await;
        settle(&mut engine, &["b"]).await;
        tick(&mut engine, 5).await;
        let runs = probes.runs("build");
        assert_eq!(runs.len(), 3, "{runs:?}");
        assert!(runs[2].contains("x.b"), "{runs:?}");

        engine.shutdown().await.unwrap();
    }

    /// A run whose command would not expand has no process, so its failure is already on its way.
    /// A restart reruns it, and the groups behind wait for that. Catches a failure that settles the
    /// group in the middle of the restart.
    #[tokio::test]
    async fn a_restart_finds_a_failed_expansion_already_on_its_way() {
        let b = group_with("b", &[], vec![TaskCommand::new("build", "echo ${later}")]);
        let mut engine = create_test_engine(vec![b, service_group("d", &["b"])]);
        engine.startup().await.unwrap();

        engine
            .config
            .variables
            .insert("later".to_string(), "now".to_string());
        engine.restart_group("b").await.unwrap();

        let mut settled_as_failed = false;
        let ready = pump_until(&mut engine, |e| {
            settled_as_failed |= group_status(e, "b") == GroupStatus::Failed
                || group_status(e, "d") == GroupStatus::Skipped;
            group_status(e, "d") == GroupStatus::Ready
        })
        .await;
        assert!(ready, "{:?}", engine.state().groups);
        assert!(!settled_as_failed);

        engine.shutdown().await.unwrap();
    }

    /// A restart that arrives before the run's command spawned keeps it from spawning. The task's
    /// working directory is missing, so a spawn would leave an error.
    #[tokio::test]
    async fn a_restart_ahead_of_the_spawn_skips_it() {
        let probes = Probes::new();
        let mut task = TaskCommand::new("build", "true");
        task.working_dir = Some(probes.dir.path().join("missing").display().to_string());
        let mut engine = create_test_engine(vec![group_with("b", &[], vec![task])]);

        // Neither call yields, so the first run's worker has not run when the second arrives.
        engine.restart_process("b", "build").await.unwrap();
        engine.restart_process("b", "build").await.unwrap();
        let over = pump_until(&mut engine, |e| {
            e.running_tasks.is_empty() && group_status(e, "b") == GroupStatus::Failed
        })
        .await;
        assert!(over);

        let lines = logs(&mut engine, "build");
        let failures = lines.iter().filter(|line| line.starts_with("failed:"));
        assert_eq!(failures.count(), 1, "{lines:?}");
        assert!(
            lines.contains(&"stopped for a restart".to_string()),
            "{lines:?}"
        );

        engine.shutdown().await.unwrap();
    }

    /// A reload's run restarts nothing behind its group. A restart that stops that run does.
    #[tokio::test]
    async fn a_restart_of_a_reload_s_run_restarts_the_groups_behind() {
        let probes = Probes::new();
        let mut b = group_with("b", &[], vec![probes.task("build")]);
        let d = service_group("d", &["b"]);
        probes.touch("build", "go");
        probes.touch("build", "die");
        let mut engine = started_engine(vec![b.clone(), d.clone()]).await;
        settle(&mut engine, &["b", "d"]).await;

        probes.remove("build", "go");
        let old = pid(&engine, "d");
        b.ignore = vec!["*.tmp".to_string()];
        apply(&mut engine, vec![b, d]).await;
        probes.started(&mut engine, "build", 2).await;

        engine.restart_group("b").await.unwrap();
        probes.started(&mut engine, "build", 3).await;
        probes.touch("build", "go");
        let followed = pump_until(&mut engine, |e| pid(e, "d").is_some() && pid(e, "d") != old);
        assert!(followed.await);

        engine.shutdown().await.unwrap();
    }

    /// A reload removes a task while a restart stops it, or after it ended. The group is computed
    /// from its other tasks, a waiting one stays waiting, and the ended run writes nothing.
    /// Catches a group left `Running` with nothing to end it.
    #[tokio::test]
    async fn a_task_removed_during_a_restart_leaves_its_group_to_the_others() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Case {
            Stopping,
            AlreadyOver,
            Waiting,
        }

        for case in [Case::Stopping, Case::AlreadyOver, Case::Waiting] {
            let probes = Probes::new();
            let gate = probes.dir.path().join("gate");
            touch(&gate);
            let a = gated_a(&gate);
            let keep = TaskCommand::new("keep", "true");
            let mut b = group_with("b", &["a"], vec![probes.task("gone"), keep]);
            probes.touch("gone", "go");
            let mut engine = started_engine(vec![a.clone(), b.clone()]).await;
            settle(&mut engine, &["a", "b"]).await;

            probes.remove("gone", "go");
            save(&mut engine, "x.b").await;
            probes.started(&mut engine, "gone", 2).await;
            drained(&mut engine, "b:keep").await;
            if case == Case::AlreadyOver {
                probes.touch("gone", "fail");
                probes.touch("gone", "go");
                runs_over(&engine).await;
            }
            if case == Case::Waiting {
                remove(&gate);
                engine.restart_all().await.unwrap();
            } else {
                engine.restart_group("b").await.unwrap();
            }

            b.tasks.remove(0);
            apply(&mut engine, vec![a, b]).await;
            probes.touch("gone", "die");
            drained(&mut engine, "b:gone").await;
            drained(&mut engine, "b:keep").await;
            tick(&mut engine, 5).await;

            let expected = if case == Case::Waiting {
                GroupStatus::Waiting
            } else {
                GroupStatus::Ready
            };
            assert_eq!(group_status(&engine, "b"), expected, "{case:?}");
            assert!(engine.pending_tasks.is_empty(), "{case:?}");
            assert!(owed(&engine, "b").is_empty(), "{case:?}");
            assert_eq!(probes.runs("gone").len(), 2, "{case:?}");

            engine.shutdown().await.unwrap();
        }
    }
}
