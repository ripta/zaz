//! The time limit of a task run, and the stop of one run.
//!
//! The engine keeps a [`RunRecord`] for each run in flight, and the run's worker keeps a
//! [`RunWatch`]. The limit and the warning are timed in the worker, so they fire whether or not
//! the engine is being driven. The engine only tells a worker when a reload changes the limit or a
//! restart wants the run stopped, and reads afterwards why the run was stopped.
//!
//! Every stop of one run goes through its worker, which sends both signals. A restart never signals
//! a run itself, since the worker alone arms the SIGKILL.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;
use zaz_config::{Config, RunTimeout};
use zaz_process::RunStop;

use super::run_files::RunFiles;
use super::Engine;

/// What `"auto"` means today. The keyword is the contract, not this value.
pub(super) const AUTO_RUN_TIMEOUT: Duration = Duration::from_secs(4 * 60 * 60);

/// How long a run on `"auto"` goes before its one warning.
pub(super) const WARN_AFTER: Duration = Duration::from_secs(30 * 60);

/// The longest a worker sleeps before it looks at the run time again. A limit can be any
/// duration, and no timer is asked to hold one that large.
const LONGEST_WAIT: Duration = Duration::from_secs(24 * 60 * 60);

/// The limit in force for a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunLimit {
    /// Chosen by zaz. Only a run under this one is warned.
    Auto,
    /// Chosen by the config.
    Set(Duration),
}

impl RunLimit {
    /// The limit a task's own `run_timeout` and the `[settings]` one add up to. A value that
    /// validation rejects reads as `"auto"`, so a run is never left without a limit.
    pub(super) fn in_force(task: Option<&RunTimeout>, settings: Option<&RunTimeout>) -> Self {
        match task.or(settings) {
            Some(RunTimeout::After(limit)) => Self::Set(*limit),
            Some(RunTimeout::Auto | RunTimeout::Invalid(_)) | None => Self::Auto,
        }
    }

    pub(crate) fn duration(self) -> Duration {
        match self {
            Self::Auto => AUTO_RUN_TIMEOUT,
            Self::Set(limit) => limit,
        }
    }
}

/// Why zaz stopped a run. The first reason recorded for a run is the one that stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopReason {
    /// The run passed this limit.
    Limit(RunLimit),

    /// A manual restart reached the run.
    Restart,
}

impl StopReason {
    /// The line that reports the stop, in place of the one naming how the run ended.
    pub(super) fn end_line(self) -> String {
        match self {
            Self::Limit(limit) => {
                let auto = match limit {
                    RunLimit::Auto => " (\"auto\")",
                    RunLimit::Set(_) => "",
                };

                format!(
                    "failed: stopped after passing its run_timeout of {}{auto}",
                    humantime::format_duration(limit.duration())
                )
            }
            Self::Restart => "stopped for a restart".to_string(),
        }
    }
}

/// What the engine and the worker of one run both see.
#[derive(Debug, Default)]
pub(super) struct RunMarks {
    /// Taken before the spawn, from the clock the limit and the warning are measured on.
    pub(super) started: OnceLock<Instant>,

    /// Set before the first signal of a stop, so it is there however the run then ends.
    pub(super) stop_reason: OnceLock<StopReason>,
}

/// What the engine tells a run's worker about its limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Bound {
    pub(super) limit: RunLimit,

    /// A reload removed the task. The run keeps the limit it started with, and no later reload
    /// reaches it.
    pub(super) task_removed: bool,
}

/// The engine's record of a run in flight.
#[derive(Debug)]
pub(super) struct RunRecord {
    group: String,
    task: String,
    start_limit: RunLimit,
    bound: watch::Sender<Bound>,

    /// Set once a restart wants the run stopped. It is apart from `bound`, which a reload builds
    /// anew.
    restart: watch::Sender<bool>,

    /// The files the run was started for. A restart's rerun covers them again.
    pub(super) files: RunFiles,

    pub(super) marks: Arc<RunMarks>,
}

impl RunRecord {
    /// The record of a run about to start under `limit`, and the watch its worker keeps.
    pub(super) fn new(
        group: &str,
        task: &str,
        limit: RunLimit,
        files: &RunFiles,
        warn_after: Duration,
        stop_grace: Duration,
    ) -> (Self, RunWatch) {
        let (bound, bound_listener) = watch::channel(Bound {
            limit,
            task_removed: false,
        });
        let (restart, restart_listener) = watch::channel(false);
        let record = Self {
            group: group.to_string(),
            task: task.to_string(),
            start_limit: limit,
            bound,
            restart,
            files: files.clone(),
            marks: Arc::default(),
        };
        let watch = RunWatch {
            bound: bound_listener,
            restart: restart_listener,
            marks: record.marks.clone(),
            warn_after,
            stop_grace,
            warned: false,
            kill_at: None,
        };

        (record, watch)
    }

    /// Ask the run's worker to stop it for a restart.
    ///
    /// The worker decides, at the signal, whether the run is still there to stop. A run that already
    /// ended, or that another stop has claimed, keeps its own outcome.
    pub(super) fn request_restart(&self) {
        self.restart.send_if_modified(|requested| {
            let changed = !*requested;
            *requested = true;

            changed
        });
    }

    /// Put the limit `config` gives this run's task in force.
    fn apply(&self, config: &Config) {
        if self.bound.borrow().task_removed {
            return;
        }

        let task = config
            .groups
            .iter()
            .find(|group| group.name == self.group)
            .and_then(|group| group.tasks.iter().find(|task| task.name() == self.task));
        let next = match task {
            Some(task) => Bound {
                limit: RunLimit::in_force(
                    task.run_timeout.as_ref(),
                    config.settings.run_timeout.as_ref(),
                ),
                task_removed: false,
            },
            None => Bound {
                limit: self.start_limit,
                task_removed: true,
            },
        };

        self.bound.send_if_modified(|bound| {
            let changed = *bound != next;
            *bound = next;

            changed
        });
    }
}

impl Engine {
    /// The limit the running config puts on a task.
    pub(super) fn run_limit(&self, group_name: &str, task_name: &str) -> RunLimit {
        let task = self
            .config
            .groups
            .iter()
            .find(|group| group.name == group_name)
            .and_then(|group| group.tasks.iter().find(|task| task.name() == task_name));

        RunLimit::in_force(
            task.and_then(|task| task.run_timeout.as_ref()),
            self.config.settings.run_timeout.as_ref(),
        )
    }

    /// Send every run in flight the limit the running config gives it.
    pub(super) fn push_run_limits(&self) {
        for run in self.runs.values() {
            run.apply(&self.config);
        }
    }
}

/// A warning that is due for a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Overdue {
    /// How long the run has gone, to the second.
    pub(super) elapsed: Duration,

    /// How long it has left, to the second.
    pub(super) remaining: Duration,

    pub(super) limit: Duration,
    pub(super) task_removed: bool,
}

impl Overdue {
    /// The warning for the task's log. `task_only` marks a `zaz run-tasks` run, which serves no
    /// socket for a reload to arrive on.
    pub(super) fn line(&self, pgid: u32, task_only: bool) -> String {
        let advice = match (self.task_removed, task_only) {
            (true, _) => "",
            (false, false) => {
                " To change the limit for this run, set run_timeout to a duration and run \
                 `zaz reload`."
            }
            (false, true) => {
                " To bound later runs, set run_timeout to a duration. Press Ctrl-C to stop this \
                 run."
            }
        };

        format!(
            "warning: running for {}, and will be stopped in {} at its limit of {} (process \
             group {pgid}). Run time counts only while the machine is awake.{advice}",
            humantime::format_duration(self.elapsed),
            humantime::format_duration(self.remaining),
            humantime::format_duration(self.limit),
        )
    }
}

fn to_the_second(duration: Duration) -> Duration {
    Duration::from_secs(
        duration
            .saturating_add(Duration::from_millis(500))
            .as_secs(),
    )
}

/// What a worker does next about its run's limit.
#[derive(Debug, Default)]
pub(super) struct Step {
    pub(super) warning: Option<Overdue>,

    /// When to look again. None leaves nothing to time.
    pub(super) wake: Option<Instant>,
}

/// A worker's watch over the limit of its run.
#[derive(Debug)]
pub(super) struct RunWatch {
    pub(super) bound: watch::Receiver<Bound>,
    pub(super) restart: watch::Receiver<bool>,
    pub(super) marks: Arc<RunMarks>,
    warn_after: Duration,
    warned: bool,

    /// How long after the SIGTERM of a stop the SIGKILL goes out.
    stop_grace: Duration,

    /// When the grace of a stop in progress ends.
    kill_at: Option<Instant>,
}

impl RunWatch {
    /// Claim a restart that arrived before the run's command spawned, so it never does.
    pub(super) fn claim_unspawned_restart(&mut self) -> bool {
        *self.restart.borrow_and_update() && self.marks.stop_reason.set(StopReason::Restart).is_ok()
    }

    /// Send SIGTERM for `reason`, unless the run is over or another stop claimed it, and arm the
    /// SIGKILL.
    fn stop(&mut self, run: &RunStop, reason: StopReason, now: Instant) -> Step {
        let marks = &self.marks;
        if !run.terminate(|| marks.stop_reason.set(reason).is_ok()) {
            return Step::default();
        }

        let kill_at = now + self.stop_grace;
        self.kill_at = Some(kill_at);

        Step {
            warning: None,
            wake: Some(kill_at),
        }
    }

    /// Act on whatever is due, through `run`.
    pub(super) fn step(&mut self, run: &RunStop) -> Step {
        let now = Instant::now();

        if let Some(kill_at) = self.kill_at {
            if now < kill_at {
                return Step {
                    warning: None,
                    wake: Some(kill_at),
                };
            }

            run.kill();
            self.kill_at = None;
        }

        if self.marks.stop_reason.get().is_some() {
            return Step::default();
        }

        // Looked at before the limit, so a run due for both is the restart's.
        if *self.restart.borrow_and_update() {
            return self.stop(run, StopReason::Restart, now);
        }

        let bound = *self.bound.borrow_and_update();
        let limit = bound.limit.duration();
        let started = *self.marks.started.get_or_init(|| now);
        let elapsed = now.saturating_duration_since(started);

        // The limit is looked at first, so a run due for both is stopped and not warned.
        if elapsed >= limit {
            return self.stop(run, StopReason::Limit(bound.limit), now);
        }

        // How far into the run the next thing comes due.
        let mut due = limit;
        let mut warning = None;

        if bound.limit == RunLimit::Auto && !self.warned {
            if elapsed < self.warn_after {
                due = due.min(self.warn_after);
            } else if run.is_running() {
                self.warned = true;
                warning = Some(Overdue {
                    elapsed: to_the_second(elapsed),
                    remaining: to_the_second(limit - elapsed),
                    limit,
                    task_removed: bound.task_removed,
                });
            }
        }

        // A long wait is cut at whole days of the run, so the deadline holds still between calls.
        let days = elapsed.as_secs() / LONGEST_WAIT.as_secs() + 1;
        let cut = LONGEST_WAIT.saturating_mul(u32::try_from(days).unwrap_or(u32::MAX));

        Step {
            warning,
            wake: started.checked_add(due.min(cut)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::{Path, PathBuf};

    use tempfile::TempDir;
    use zaz_process::{CancelHandle, SignalHandler, TERMINATE_GRACE};

    use crate::engine::restarts::tests::save;
    use crate::engine::tests::{guarded_engine, pump_until, reload_from_disk, KillOnDrop};
    use crate::state::{ProcessState, ProcessStatus};

    /// A config of one group, rewritten for each reload, in a directory its tasks write to.
    struct Project {
        dir: TempDir,
    }

    impl Project {
        /// `settings` is the `[settings]` `run_timeout`. Each task is its name, its `run_timeout`,
        /// and its command, where `{dir}` stands for the project's directory.
        fn new(settings: Option<&str>, tasks: &[(&str, Option<&str>, &str)]) -> Self {
            let project = Self {
                dir: TempDir::new().unwrap(),
            };
            project.write(settings, tasks);

            project
        }

        fn write(&self, settings: Option<&str>, tasks: &[(&str, Option<&str>, &str)]) {
            let dir = self.dir.path().display().to_string();
            let mut config = String::new();
            if let Some(limit) = settings {
                config.push_str(&format!("[settings]\nrun_timeout = \"{limit}\"\n"));
            }
            config.push_str("[[group]]\nname = \"g\"\npatterns = [\"*.never-matches\"]\n");

            for (name, limit, command) in tasks {
                config.push_str(&format!("[[group.task]]\nname = \"{name}\"\n"));
                if let Some(limit) = limit {
                    config.push_str(&format!("run_timeout = \"{limit}\"\n"));
                }
                config.push_str(&format!(
                    "command = '''{}'''\n",
                    command.replace("{dir}", &dir)
                ));
            }

            std::fs::write(self.config_path(), config).unwrap();
        }

        fn config_path(&self) -> PathBuf {
            self.dir.path().join("zaz.toml")
        }

        fn file(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        async fn start(&self, warn_after: Duration) -> KillOnDrop {
            let mut engine = guarded_engine(&self.config_path());
            engine.set_warn_after(warn_after);
            engine.startup().await.unwrap();

            engine
        }
    }

    /// Kills the process a test let out of its task's group, which no stop reaches.
    struct Escaped(PathBuf);

    impl Drop for Escaped {
        fn drop(&mut self) {
            let pid = std::fs::read_to_string(&self.0)
                .ok()
                .and_then(|text| text.trim().parse().ok());
            if let Some(pid) = pid {
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(pid),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
        }
    }

    /// What an engine printed, in place of the console.
    #[derive(Clone, Default)]
    struct Printed(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Printed {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);

            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    const NEVER_WARN: Duration = WARN_AFTER;
    const SLEEP: &str = "echo $$ > '{dir}/pid'; exec sleep 60";

    async fn poll_until(what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..600 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        panic!("timed out waiting for {what}");
    }

    fn pid_in(path: &Path) -> Option<i32> {
        std::fs::read_to_string(path).ok()?.trim().parse().ok()
    }

    async fn group_of(path: &Path) -> i32 {
        poll_until("the task's process group", || pid_in(path).is_some()).await;

        pid_in(path).unwrap()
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

    fn warnings(engine: &mut Engine, task: &str) -> Vec<String> {
        logs(engine, task)
            .into_iter()
            .filter(|line| line.starts_with("warning:"))
            .collect()
    }

    /// Put a run in flight under `limit`, once the test has seen what the run has to have done
    /// first. A limit set in the config instead races the shell's own setup.
    fn limit_now(engine: &Engine, task: &str, limit: Duration) {
        engine.runs[&format!("g:{task}")].bound.send_replace(Bound {
            limit: RunLimit::Set(limit),
            task_removed: false,
        });
    }

    fn state_of(engine: &Engine, task: &str) -> ProcessState {
        engine.groups["g"]
            .state
            .tasks
            .iter()
            .find(|state| state.name == task)
            .unwrap()
            .clone()
    }

    #[test]
    fn the_limit_in_force_is_the_task_s_then_the_settings_then_auto() {
        let after = |secs| RunTimeout::After(Duration::from_secs(secs));
        let set = |secs| RunLimit::Set(Duration::from_secs(secs));
        let cases = [
            (None, None, RunLimit::Auto),
            (None, Some(after(60)), set(60)),
            (None, Some(RunTimeout::Auto), RunLimit::Auto),
            (Some(after(5)), Some(after(60)), set(5)),
            (Some(RunTimeout::Auto), Some(after(60)), RunLimit::Auto),
        ];

        for (task, settings, expected) in cases {
            assert_eq!(
                RunLimit::in_force(task.as_ref(), settings.as_ref()),
                expected,
                "{task:?} {settings:?}"
            );
        }

        assert_eq!(RunLimit::Auto.duration(), Duration::from_secs(4 * 60 * 60));
    }

    /// Nothing drives the engine while the limit comes due, as under a long reload. Catches a
    /// limit timed by the engine's tick, a stopped run reported by its signal, and a queued rerun
    /// left behind the stop.
    #[tokio::test]
    async fn a_run_past_its_limit_fails_with_the_limit_named_and_its_rerun_starts() {
        let project = Project::new(None, &[("t", Some("300ms"), SLEEP)]);
        let mut engine = project.start(NEVER_WARN).await;
        let first = group_of(&project.file("pid")).await;
        save(&mut engine, "x.never-matches").await;

        poll_until("the limit stop", || !SignalHandler::group_is_alive(first)).await;
        std::fs::remove_file(project.file("pid")).unwrap();

        // The process is gone before its completion is sent, so one look can come too early.
        let rerun = pump_until(&mut engine, |_| project.file("pid").exists()).await;
        assert!(rerun, "no rerun started");
        assert_ne!(group_of(&project.file("pid")).await, first);

        let lines = logs(&mut engine, "t");
        assert!(
            lines.contains(&"failed: stopped after passing its run_timeout of 300ms".to_string()),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|line| line.contains("signal")),
            "{lines:?}"
        );

        engine.shutdown().await.unwrap();
    }

    /// A leader that moved to another process group is missed by a signal to the group it led.
    /// Catches a stop that sends only that signal. The run then never ends, and it holds its rerun
    /// for as long.
    #[tokio::test]
    async fn a_run_whose_leader_left_its_group_is_stopped_and_its_rerun_starts() {
        let project = Project::new(
            None,
            &[("t", None, "exec perl '{dir}/leave.pl' '{dir}/pid'")],
        );
        // The pid appears only once the leader has moved to the group of the test's own process.
        std::fs::write(
            project.file("leave.pl"),
            r#"
                setpgrp(0, getpgrp(getppid())) or die;
                open(my $out, ">", "$ARGV[0].tmp") or die;
                print $out $$;
                close($out);
                rename("$ARGV[0].tmp", $ARGV[0]) or die;
                sleep 60;
            "#,
        )
        .unwrap();

        let mut engine = project.start(NEVER_WARN).await;
        let first = group_of(&project.file("pid")).await;
        std::fs::rename(project.file("pid"), project.file("first")).unwrap();
        let _escaped = [Escaped(project.file("first")), Escaped(project.file("pid"))];

        save(&mut engine, "x.never-matches").await;
        limit_now(&engine, "t", Duration::from_millis(1));

        let rerun = pump_until(&mut engine, |_| project.file("pid").exists()).await;
        assert!(rerun, "no rerun started");
        assert!(!SignalHandler::is_alive(first), "the first leader lives on");

        engine.shutdown().await.unwrap();
    }

    /// The `[settings]` limit ends a run of a task that sets none. A task's own `"auto"` is not
    /// overridden by it, and neither is a task's own duration.
    #[tokio::test]
    async fn the_settings_limit_applies_only_to_a_task_that_sets_none() {
        let project = Project::new(
            Some("200ms"),
            &[
                ("unset", None, "exec sleep 60"),
                ("auto", Some("auto"), "exec sleep 60"),
                ("long", Some("1h"), "exec sleep 60"),
            ],
        );
        let mut engine = project.start(NEVER_WARN).await;

        tokio::time::timeout(Duration::from_secs(10), async {
            while state_of(&engine, "unset").status != ProcessStatus::Failed {
                tokio::time::sleep(Duration::from_millis(20)).await;
                engine.process_task_completions().await;
            }
        })
        .await
        .expect("the unset task was never stopped");

        for task in ["auto", "long"] {
            let marks = &engine.runs[&format!("g:{task}")].marks;
            assert_eq!(marks.stop_reason.get(), None, "{task}");
        }
        assert_eq!(state_of(&engine, "auto").status, ProcessStatus::Running);
        assert_eq!(state_of(&engine, "long").status, ProcessStatus::Running);

        engine.shutdown().await.unwrap();
    }

    /// Catches a run judged by its exit code after zaz stopped it, which would settle its group as
    /// ready on a run that was cut short.
    #[tokio::test]
    async fn a_stopped_run_that_exits_zero_is_failed_and_keeps_its_exit() {
        let project = Project::new(
            None,
            &[(
                "t",
                Some("1h"),
                "trap 'exit 0' TERM; echo $$ > '{dir}/pid'; sleep 60 & wait",
            )],
        );
        let mut engine = project.start(NEVER_WARN).await;
        group_of(&project.file("pid")).await;
        limit_now(&engine, "t", Duration::from_millis(200));

        assert!(!engine.wait_for_tasks().await);

        let state = state_of(&engine, "t");
        assert_eq!(state.status, ProcessStatus::Failed);
        assert_eq!(state.exit_code, Some(0));
        let lines = logs(&mut engine, "t");
        assert!(
            !lines.iter().any(|line| line.starts_with("completed")),
            "{lines:?}"
        );

        engine.shutdown().await.unwrap();
    }

    /// A member that closed its output outlives a leader that dies on SIGTERM. Catches a stop
    /// that forgets it, and one that sits out the grace with nothing left to wait for.
    #[tokio::test]
    async fn a_limit_stop_kills_a_quiet_member_and_leaves_the_grace_early() {
        let project = Project::new(
            None,
            &[(
                "t",
                Some("1h"),
                "(trap '' TERM; echo $$ > '{dir}/pid'; exec sleep 60) > /dev/null 2>&1 & \
                 exec sleep 60",
            )],
        );
        let mut engine = project.start(NEVER_WARN).await;
        let group = group_of(&project.file("pid")).await;
        let started = std::time::Instant::now();
        limit_now(&engine, "t", Duration::from_millis(200));

        assert!(!engine.wait_for_tasks().await);
        let took = started.elapsed();

        assert!(took < TERMINATE_GRACE, "sat out the grace: {took:?}");
        poll_until("the member's death", || {
            !SignalHandler::group_is_alive(group)
        })
        .await;

        engine.shutdown().await.unwrap();
    }

    /// The real grace period is waited out once, by runs that need it side by side: a leader that
    /// ignores SIGTERM, a member that does and holds the output, and a child that left the group
    /// and holds it past SIGKILL. A fourth run has no limit to pass.
    ///
    /// Catches a stop that sends no SIGKILL, one that drops the group once the leader is gone, one
    /// that waits on a process it cannot reach, one that reaches another run, and a reason recorded
    /// after the signal.
    #[tokio::test]
    async fn a_limit_stop_escalates_and_stops_only_its_own_run() {
        let project = Project::new(
            None,
            &[
                (
                    "leader",
                    Some("1h"),
                    "trap 'touch \"{dir}/termed\"' TERM; echo $$ > '{dir}/leader'; \
                     while true; do sleep 1; done",
                ),
                (
                    "member",
                    Some("1h"),
                    "(trap '' TERM; echo $$ > '{dir}/member'; exec sleep 60) & exec sleep 60",
                ),
                (
                    "escaped",
                    Some("1h"),
                    "perl -e 'setpgrp(0, 0); open(my $f, \">\", $ARGV[0]); print $f $$; close($f); \
                     exec \"sleep\", \"60\"' '{dir}/escaped' & exec sleep 60",
                ),
                (
                    "bystander",
                    None,
                    "echo $$ > '{dir}/bystander'; exec sleep 60",
                ),
            ],
        );
        let _escaped = Escaped(project.file("escaped"));
        let mut engine = project.start(NEVER_WARN).await;
        let leader = group_of(&project.file("leader")).await;
        let member = group_of(&project.file("member")).await;
        let bystander = group_of(&project.file("bystander")).await;

        // Its pid is written after `setpgrp`, so it has left the task's group by now.
        let escaped = group_of(&project.file("escaped")).await;
        for task in ["leader", "member", "escaped"] {
            limit_now(&engine, task, Duration::from_millis(200));
        }

        poll_until("SIGTERM", || project.file("termed").exists()).await;
        assert_eq!(
            engine.runs["g:leader"].marks.stop_reason.get(),
            Some(&StopReason::Limit(RunLimit::Set(Duration::from_millis(
                200
            ))))
        );

        poll_until("all three stops", || {
            engine.drain_task_logs();
            engine.running_tasks.len() == 1
                || !SignalHandler::group_is_alive(leader) && !SignalHandler::group_is_alive(member)
        })
        .await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while engine.running_tasks.len() > 1 {
                tokio::time::sleep(Duration::from_millis(20)).await;
                engine.process_task_completions().await;
            }
        })
        .await
        .expect("a limit stop never completed");

        assert!(!SignalHandler::group_is_alive(leader));
        assert!(!SignalHandler::group_is_alive(member));
        assert!(SignalHandler::group_is_alive(escaped), "it never escaped");
        for task in ["leader", "member", "escaped"] {
            assert_eq!(
                state_of(&engine, task).status,
                ProcessStatus::Failed,
                "{task}"
            );
        }
        assert!(engine.running_tasks.contains("g:bystander"));
        assert!(SignalHandler::group_is_alive(bystander));
        assert!(!engine.task_groups.is_stopping());

        engine.shutdown().await.unwrap();
    }

    /// Catches a timer that only gets its turn when the command pauses.
    #[tokio::test]
    async fn a_command_that_never_stops_printing_is_stopped_at_its_limit() {
        let project = Project::new(None, &[("t", Some("200ms"), "exec yes")]);

        // Silenced, so the flood is not echoed into the test run's own output.
        let config = std::fs::read_to_string(project.config_path()).unwrap();
        std::fs::write(project.config_path(), config + "silence = \"all\"\n").unwrap();
        let mut engine = project.start(NEVER_WARN).await;

        tokio::time::timeout(Duration::from_secs(10), engine.wait_for_tasks())
            .await
            .expect("the limit never came due");

        assert_eq!(state_of(&engine, "t").status, ProcessStatus::Failed);

        engine.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn the_largest_limit_a_config_can_hold_leaves_a_run_alone() {
        let project = Project::new(None, &[("t", Some("18446744073709551615s"), "sleep 0.2")]);
        let mut engine = project.start(Duration::from_millis(50)).await;

        assert!(engine.wait_for_tasks().await);
        assert!(warnings(&mut engine, "t").is_empty());

        engine.shutdown().await.unwrap();
    }

    /// Only a limit nobody chose is warned about, and once.
    #[tokio::test]
    async fn a_run_on_auto_is_warned_once_and_a_run_under_a_duration_never() {
        let project = Project::new(
            Some("1h"),
            &[
                ("auto", Some("auto"), SLEEP),
                ("from_settings", None, "exec sleep 60"),
                ("own", Some("1h"), "exec sleep 60"),
            ],
        );
        let mut engine = project.start(Duration::from_millis(200)).await;
        let group = group_of(&project.file("pid")).await;

        poll_until("the warning", || !warnings(&mut engine, "auto").is_empty()).await;
        tokio::time::sleep(Duration::from_millis(400)).await;

        let warned = warnings(&mut engine, "auto");
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(warned[0].starts_with("warning: running for "), "{warned:?}");
        assert!(
            warned[0].ends_with(&format!(
                "at its limit of 4h (process group {group}). Run time counts only while the \
                 machine is awake. To change the limit for this run, set run_timeout to a duration \
                 and run `zaz reload`."
            )),
            "{warned:?}"
        );
        assert!(warnings(&mut engine, "from_settings").is_empty());
        assert!(warnings(&mut engine, "own").is_empty());

        engine.shutdown().await.unwrap();
    }

    /// Catches a reload that leaves a run in flight on the limit it spawned with, and a
    /// `[settings]` change that does not reach the runs relying on it.
    #[tokio::test]
    async fn a_reload_applies_a_new_limit_to_a_run_already_past_it() {
        for (before, task_before, after, task_after) in [
            (None, None, None, Some("200ms")),
            (None, Some("1h"), Some("200ms"), None),
            (Some("1h"), None, Some("200ms"), None),
        ] {
            let context = format!("{before:?} {task_before:?} -> {after:?} {task_after:?}");
            let project = Project::new(before, &[("t", task_before, SLEEP)]);
            let mut engine = project.start(NEVER_WARN).await;
            let group = group_of(&project.file("pid")).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(SignalHandler::group_is_alive(group), "{context}");

            project.write(after, &[("t", task_after, "exec sleep 60")]);
            reload_from_disk(&mut engine).await;

            poll_until(&context, || !SignalHandler::group_is_alive(group)).await;
            engine.shutdown().await.unwrap();
        }
    }

    /// A reload onto `"auto"` warns a run past the threshold at once. One off `"auto"` before the
    /// threshold cancels the warning, and a run is warned once however often it moves.
    #[tokio::test]
    async fn a_reload_moves_the_warning_with_the_limit_and_never_repeats_it() {
        let auto: [(&str, Option<&str>, &str); 1] = [("t", None, "exec sleep 60")];
        let chosen: [(&str, Option<&str>, &str); 1] = [("t", Some("1h"), "exec sleep 60")];

        // Long enough that the first reload lands well before it.
        let warn_after = Duration::from_millis(1500);
        let project = Project::new(None, &auto);
        let mut engine = project.start(warn_after).await;
        project.write(None, &chosen);
        reload_from_disk(&mut engine).await;
        tokio::time::sleep(warn_after + Duration::from_millis(200)).await;
        assert!(warnings(&mut engine, "t").is_empty(), "not cancelled");

        project.write(None, &auto);
        reload_from_disk(&mut engine).await;
        poll_until("the warning", || warnings(&mut engine, "t").len() == 1).await;

        for tasks in [&chosen, &auto] {
            project.write(None, tasks);
            reload_from_disk(&mut engine).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(warnings(&mut engine, "t").len(), 1);

        engine.shutdown().await.unwrap();
    }

    /// Catches a removed task's run that takes the `[settings]` limit, that a task added again
    /// under its name reaches, or whose warning points at a config key that no longer reaches it.
    #[tokio::test]
    async fn a_run_whose_task_was_removed_keeps_its_limit_and_is_still_warned() {
        let keeper: (&str, Option<&str>, &str) = ("keeper", Some("1h"), "true");
        let project = Project::new(None, &[("t", None, SLEEP), keeper]);
        // Long enough that both reloads land before the warning.
        let mut engine = project.start(Duration::from_secs(2)).await;
        let group = group_of(&project.file("pid")).await;

        project.write(Some("100ms"), &[keeper]);
        reload_from_disk(&mut engine).await;
        project.write(Some("100ms"), &[("t", Some("100ms"), "true"), keeper]);
        reload_from_disk(&mut engine).await;

        poll_until("the warning", || !warnings(&mut engine, "t").is_empty()).await;
        assert!(SignalHandler::group_is_alive(group));
        let warned = warnings(&mut engine, "t");
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(warned[0].starts_with("warning: running for "), "{warned:?}");
        assert!(
            warned[0].ends_with(&format!(
                "at its limit of 4h (process group {group}). Run time counts only while the \
                 machine is awake."
            )),
            "{warned:?}"
        );

        engine.shutdown().await.unwrap();
    }

    /// `zaz run-tasks` serves no socket, so no `zaz reload` can reach its runs.
    #[tokio::test]
    async fn a_task_only_run_is_stopped_at_its_limit_and_its_warning_names_ctrl_c() {
        let project = Project::new(
            None,
            &[
                ("limited", Some("200ms"), "exec sleep 60"),
                ("auto", None, "sleep 1.5"),
            ],
        );
        let mut engine = Engine::load_task_only(&project.config_path(), CancelHandle::new())
            .await
            .unwrap();
        engine.set_warn_after(Duration::from_millis(100));
        let printed = Printed::default();
        let out: Box<dyn std::io::Write + Send> = Box::new(printed.clone());
        engine.console = Some(crate::engine::Console::new(
            out,
            zaz_config::LogFormat::Pretty,
        ));
        engine.startup().await.unwrap();

        assert!(!engine.wait_for_tasks().await);

        assert_eq!(state_of(&engine, "limited").status, ProcessStatus::Failed);
        assert_eq!(state_of(&engine, "auto").status, ProcessStatus::Success);
        let warned = warnings(&mut engine, "auto");
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(warned[0].contains("Press Ctrl-C"), "{warned:?}");
        assert!(!warned[0].contains("zaz reload"), "{warned:?}");
        let printed = String::from_utf8(printed.0.lock().unwrap().clone()).unwrap();
        assert!(
            printed.contains(&format!("[auto] {}\n", warned[0])),
            "{printed}"
        );
        assert!(
            printed.contains("[limited] failed: stopped after passing its run_timeout of 200ms\n"),
            "{printed}"
        );

        engine.shutdown().await.unwrap();
    }
}
