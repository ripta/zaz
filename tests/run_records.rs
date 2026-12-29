//! The run records a real daemon and a real `zaz run-tasks` leave behind.

mod support;

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use support::{
    run_zaz_with_envs, send_raw_lines, stderr_string, stdout_string, zaz_command, StartedDaemon,
};
use tempfile::TempDir;
use zaz_daemon::{
    read_records, store_path, ApiRequest, ApiResponse, DefinitionState, Record, RecordKind,
    RecordTarget, RecordsReport, RunEnd, RunKind, Stopper, WriterKind,
};

/// A config, a state directory, and a user config of one test's own.
struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new(config: &str) -> Self {
        // Canonical, since the store is named by the config's canonical path.
        let dir = TempDir::new().unwrap();
        let fixture = Self { dir };
        std::fs::create_dir_all(fixture.path("work")).unwrap();
        std::fs::create_dir_all(fixture.path("config/zaz")).unwrap();
        std::fs::write(fixture.config(), config).unwrap();

        fixture
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join(relative)
    }

    fn config(&self) -> PathBuf {
        self.path("work/zaz.toml")
    }

    fn state(&self) -> PathBuf {
        self.path("state")
    }

    fn store(&self) -> PathBuf {
        store_path(&self.state(), &self.config())
    }

    fn user_config(&self, text: &str) {
        std::fs::write(self.path("config/zaz/config.toml"), text).unwrap();
    }

    fn envs(&self) -> [(&'static str, PathBuf); 2] {
        [
            ("XDG_STATE_HOME", self.state()),
            ("XDG_CONFIG_HOME", self.path("config")),
        ]
    }

    fn task_command(&self) -> Command {
        let mut command = zaz_command();
        command
            .envs(self.envs())
            .current_dir(self.path("work"))
            .arg("task");
        command
    }

    fn task(&self) -> Output {
        run_zaz_with_envs(&self.path("work"), self.envs(), ["task"])
    }

    fn start(&self) -> StartedDaemon {
        let envs = self.envs();
        let envs: Vec<(&str, &Path)> = envs.iter().map(|(k, v)| (*k, v.as_path())).collect();
        StartedDaemon::launch_with_envs(
            &self.path("work"),
            &self.config(),
            &self.path("d.sock"),
            &envs,
        )
    }

    fn zaz(&self, args: &[&str]) -> Output {
        let socket = self.path("d.sock");
        let mut full = vec!["--socket", socket.to_str().unwrap()];
        full.extend(args);
        run_zaz_with_envs(&self.path("work"), self.envs(), full)
    }

    /// The records of one kind, oldest first.
    fn records(&self, kind: RecordKind) -> Vec<(Record, WriterKind)> {
        let mut records = read_records(&self.store(), &[kind]).unwrap_or_default();
        records.reverse();
        records.into_iter().map(|r| (r.record, r.writer)).collect()
    }

    fn tasks(&self) -> Vec<Record> {
        self.records(RecordKind::Task)
            .into_iter()
            .map(|(record, _)| record)
            .collect()
    }

    /// Wait for `count` task records to reach the store.
    fn wait_for_tasks(&self, count: usize) -> Vec<Record> {
        eventually("the task records", || self.tasks().len() >= count);
        self.tasks()
    }
}

fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// One group of tasks, each given as a name and a command.
fn config(tasks: &[(&str, &str)]) -> String {
    let mut config = String::from("[[groups]]\nname = \"g\"\npatterns = [\"*.watched\"]\n");
    for (name, command) in tasks {
        config.push_str(&format!(
            "[[groups.tasks]]\nname = \"{name}\"\ncommand = '''{command}'''\n"
        ));
    }

    config
}

fn warnings(output: &Output) -> Vec<String> {
    format!("{}{}", stdout_string(output), stderr_string(output))
        .lines()
        .filter(|line| line.contains("run record"))
        .map(str::to_string)
        .collect()
}

#[test]
fn zaz_task_records_each_run_with_its_command_as_written() {
    let fixture = Fixture::new(&format!(
        "[variables]\nword = \"hello\"\n{}",
        config(&[
            ("pass", "echo ${word}"),
            ("fail", "exit 3"),
            ("killed", "kill -KILL $$"),
        ])
    ));

    let output = fixture.task();
    assert_eq!(output.status.code(), Some(1), "{}", stderr_string(&output));

    let records = fixture.records(RecordKind::Task);
    assert!(records
        .iter()
        .all(|(_, writer)| *writer == WriterKind::Task));
    let of = |name: &str| {
        let found = records.iter().find(|(r, _)| r.name == name);
        found
            .unwrap_or_else(|| panic!("no record of {name}: {records:?}"))
            .0
            .clone()
    };
    assert_eq!(records.len(), 3);

    let pass = of("pass");
    assert_eq!((pass.group.as_str(), &pass.end), ("g", &RunEnd::Exited(0)));
    assert_eq!(pass.command.as_deref(), Some("echo ${word}"));
    assert_eq!(pass.stopper, None);
    assert!(pass.started <= pass.finished && pass.started.as_millis() > 0);

    assert_eq!(of("fail").end, RunEnd::Exited(3));
    assert_eq!(of("fail").stopper, None);
    assert_eq!(of("killed").end, RunEnd::Signaled(9));

    let groups = fixture.records(RecordKind::Group);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].0.end, RunEnd::Failed);
    assert_eq!(groups[0].0.spawned.len(), 3);
}

/// The stored writer is data that older builds read, so renaming the command leaves it alone.
#[test]
fn a_run_under_either_command_name_is_recorded_as_a_task_run() {
    let fixture = Fixture::new(&config(&[("t", "true")]));

    for name in ["run-tasks", "task"] {
        let output = run_zaz_with_envs(&fixture.path("work"), fixture.envs(), [name]);
        assert!(
            output.status.success(),
            "{name}: {}",
            stderr_string(&output)
        );
    }

    let records = fixture.records(RecordKind::Task);
    assert_eq!(records.len(), 2);
    assert!(records
        .iter()
        .all(|(_, writer)| *writer == WriterKind::Task));
}

/// The shell is missing, so the task's process is never started.
#[test]
fn a_spawn_failure_is_recorded_as_never_spawned() {
    let fixture = Fixture::new(&format!(
        "[settings]\nshell = \"/nonexistent/shell\"\n{}",
        config(&[("t", "true")])
    ));

    fixture.task();

    let tasks = fixture.tasks();
    assert_eq!(tasks.len(), 1);
    assert!(
        matches!(tasks[0].end, RunEnd::NeverSpawned(_)),
        "{:?}",
        tasks[0].end
    );
}

#[test]
fn records_survive_a_daemon_restart() {
    let fixture = Fixture::new(&config(&[("t", "true")]));

    let mut daemon = fixture.start();
    fixture.wait_for_tasks(1);
    daemon.stop();
    let mut daemon = fixture.start();
    let tasks = fixture.wait_for_tasks(2);
    daemon.stop();

    assert_eq!(tasks.len(), 2);
    assert!(fixture
        .records(RecordKind::Task)
        .iter()
        .all(|(_, writer)| *writer == WriterKind::Daemon));
}

/// The service runs on a PTY, so this is also the stop of a process zaz reaps itself.
#[test]
fn a_service_stopped_at_shutdown_is_on_disk_after_a_restart() {
    let marker = TempDir::new().unwrap();
    let ready = marker.path().join("ready");
    let fixture = Fixture::new(&format!(
        "[[groups]]\nname = \"g\"\npatterns = [\"*.watched\"]\n\
         [[groups.services]]\nname = \"web\"\ncommand = \"touch '{}'; exec sleep 60\"\n",
        ready.display()
    ));
    let services = || fixture.records(RecordKind::Service);

    let mut daemon = fixture.start();
    eventually("the service to start", || ready.exists());
    daemon.stop();
    let first = services();
    let mut daemon = fixture.start();
    daemon.stop();

    let [(record, writer)] = first.as_slice() else {
        panic!("expected one record, got {first:?}");
    };
    assert_eq!(*writer, WriterKind::Daemon);
    assert_eq!((record.group.as_str(), record.name.as_str()), ("g", "web"));
    assert_eq!(record.end, RunEnd::Signaled(15));
    assert_eq!(record.stopper, Some(Stopper::Shutdown));
    assert_eq!(services().first(), first.first());
}

/// The first task fails before the stop begins. The second prints more than the log channel holds,
/// and ignores SIGTERM until it has printed.
#[test]
fn a_shutdown_is_recorded_only_against_the_run_it_stopped() {
    let marker = TempDir::new().unwrap();
    let ready = marker.path().join("ready");
    let flood = format!("touch '{}'; while :; do echo line; done", ready.display());
    let fixture = Fixture::new(&config(&[("broken", "exit 7"), ("flood", &flood)]));

    let mut daemon = fixture.start();
    fixture.wait_for_tasks(1);
    eventually("the flood to start", || ready.exists());
    daemon.stop();

    let tasks = fixture.wait_for_tasks(2);
    let of = |name: &str| tasks.iter().find(|r| r.name == name).unwrap();
    assert_eq!(of("broken").stopper, None);
    assert_eq!(of("flood").stopper, Some(Stopper::Shutdown));
    assert_eq!(of("flood").end, RunEnd::Signaled(15));

    let groups = fixture.records(RecordKind::Group);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].0.end, RunEnd::Cut);
    assert_eq!(groups[0].0.stopper, Some(Stopper::Shutdown));
}

#[test]
fn an_interrupted_zaz_task_records_interrupt_as_the_reason() {
    let marker = TempDir::new().unwrap();
    let ready = marker.path().join("ready");
    let command = format!("touch '{}'; sleep 60", ready.display());
    let fixture = Fixture::new(&config(&[("slow", &command)]));

    let mut child = fixture
        .task_command()
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    eventually("the task to start", || ready.exists());
    interrupt(&child);
    let status = child.wait().unwrap();

    assert!(!status.success());
    let tasks = fixture.tasks();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].stopper, Some(Stopper::Interrupt));
    let groups = fixture.records(RecordKind::Group);
    assert_eq!(groups[0].0.stopper, Some(Stopper::Interrupt));
}

/// The first group's task traps the interrupt and exits 0, which releases the group behind it.
#[test]
fn an_interrupted_zaz_task_records_no_run_of_a_group_it_never_ran() {
    let marker = TempDir::new().unwrap();
    let ready = marker.path().join("ready");
    let command = format!(
        "trap 'exit 0' INT TERM; touch '{}'; while :; do sleep 0.05; done",
        ready.display()
    );
    let after = "[[groups]]\nname = \"after\"\npatterns = [\"*.watched\"]\ndepends_on = [\"g\"]\n\
                 [[groups.tasks]]\nname = \"dependent\"\ncommand = \"true\"\n";
    let fixture = Fixture::new(&format!("{}{after}", config(&[("t", &command)])));

    let mut child = fixture
        .task_command()
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    eventually("the task to start", || ready.exists());
    interrupt(&child);
    child.wait().unwrap();

    let groups: Vec<(String, RunEnd)> = fixture
        .records(RecordKind::Group)
        .into_iter()
        .map(|(r, _)| (r.group, r.end))
        .collect();
    assert_eq!(groups, [("g".to_string(), RunEnd::Cut)]);
}

/// A run stopped for a restart that exits 0 of its own accord is still not a success.
#[test]
fn a_restarted_run_that_exits_zero_records_the_restart() {
    let marker = TempDir::new().unwrap();
    let ready = marker.path().join("ready");
    let command = format!(
        "test -f '{ready}' && exit 0; trap 'exit 0' TERM; touch '{ready}'; sleep 60 & wait",
        ready = ready.display()
    );
    let fixture = Fixture::new(&config(&[("t", &command)]));

    let _daemon = fixture.start();
    eventually("the task to trap SIGTERM", || ready.exists());
    let restart = fixture.zaz(&["restart-group", "g"]);
    assert!(restart.status.success(), "{}", stderr_string(&restart));

    let tasks = fixture.wait_for_tasks(2);
    assert_eq!(tasks[0].end, RunEnd::Exited(0));
    assert_eq!(tasks[0].stopper, Some(Stopper::Restart));
    assert_eq!(tasks[1].stopper, None);
}

#[test]
fn a_run_stopped_at_its_time_limit_records_the_limit() {
    let fixture = Fixture::new(&format!(
        "{}run_timeout = \"200ms\"\n",
        config(&[("hung", "sleep 60")])
    ));

    let output = fixture.task();

    assert_eq!(output.status.code(), Some(1));
    let tasks = fixture.tasks();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].stopper, Some(Stopper::Limit));
    assert_eq!(tasks[0].end, RunEnd::Signaled(15));
    // Only zaz's own wait4 gives usage, so this holds on the path that stops a run.
    assert!(tasks[0].usage.is_some(), "{:?}", tasks[0]);
}

/// Catches usage that is absent, or that is the whole process tree of zaz rather than one run's. The
/// loop is well under a second of work, and only CPU time is compared, so a loaded machine changes
/// nothing.
#[test]
fn a_task_records_the_cpu_and_memory_it_used() {
    let fixture = Fixture::new(&config(&[
        ("sleeps", "sleep 0.2"),
        (
            "computes",
            "i=0; while [ $i -lt 50000 ]; do i=$((i+1)); done",
        ),
    ]));

    let output = fixture.task();

    assert!(output.status.success(), "{}", stderr_string(&output));
    let tasks = fixture.tasks();
    let used = |name: &str| {
        let task = tasks.iter().find(|task| task.name == name).unwrap();
        task.usage.unwrap_or_else(|| panic!("no usage: {task:?}"))
    };
    let cpu = |name: &str| used(name).cpu_user + used(name).cpu_system;
    assert!(cpu("computes") > Duration::ZERO);
    assert!(
        cpu("computes") > cpu("sleeps"),
        "computing took {:?}, sleeping took {:?}",
        cpu("computes"),
        cpu("sleeps")
    );
    assert!(used("computes").peak_rss_bytes > 0);
    assert!(used("sleeps").peak_rss_bytes > 0);
}

/// A file stands where the store's directory belongs, so no store can be opened.
#[test]
fn a_store_that_cannot_be_opened_changes_no_outcome_and_warns_once() {
    for (command, code) in [("true", 0), ("false", 1)] {
        let fixture = Fixture::new(&config(&[("t", command)]));
        std::fs::create_dir_all(fixture.path("state/zaz")).unwrap();
        std::fs::write(fixture.path("state/zaz/records"), "").unwrap();

        let output = fixture.task();

        assert_eq!(output.status.code(), Some(code), "{command}");
        let warned = warnings(&output);
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(warned[0].contains("were not written"), "{warned:?}");
    }

    let fixture = Fixture::new(&config(&[("t", "true")]));
    std::fs::create_dir_all(fixture.path("state/zaz")).unwrap();
    std::fs::write(fixture.path("state/zaz/records"), "").unwrap();
    let mut daemon = fixture.start();
    daemon.stop();
}

/// Another connection holds the write lock, so no record can be written while the task and the
/// group behind it run.
#[test]
fn a_busy_store_delays_neither_a_task_nor_what_follows_it() {
    let after = "[[groups]]\nname = \"after\"\npatterns = [\"*.watched\"]\ndepends_on = [\"g\"]\n\
                 [[groups.tasks]]\nname = \"next\"\ncommand = \"touch ran\"\n";
    let fixture = Fixture::new(&format!("{}{after}", config(&[("t", "true")])));
    assert!(fixture.task().status.success());
    std::fs::remove_file(fixture.path("work/ran")).unwrap();
    let holder = rusqlite::Connection::open(fixture.store()).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();

    let mut daemon = fixture.start();
    eventually("the dependent task", || fixture.path("work/ran").exists());
    holder.execute_batch("COMMIT").unwrap();

    let tasks = fixture.wait_for_tasks(4);
    daemon.stop();
    assert_eq!(tasks.len(), 4);
}

/// The first signal interrupts the run. The second finds the records still waiting on a store that
/// another connection holds.
#[test]
fn a_second_signal_counts_the_records_it_cuts_off() {
    let marker = TempDir::new().unwrap();
    let ready = marker.path().join("ready");
    let command = format!(
        "test -f held || exit 0; touch '{}'; sleep 60",
        ready.display()
    );
    let fixture = Fixture::new(&config(&[("t", &command)]));
    assert!(fixture.task().status.success());
    std::fs::write(fixture.path("work/held"), "").unwrap();
    let holder = rusqlite::Connection::open(fixture.store()).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();

    let mut child = fixture
        .task_command()
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let (line, lines) = mpsc::channel();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let reader = std::thread::spawn(move || {
        for text in stdout.lines().map_while(Result::ok) {
            let _ = line.send(text);
        }
    });

    eventually("the task to start", || ready.exists());
    interrupt(&child);
    let mut seen = Vec::new();
    while !seen
        .iter()
        .any(|l: &String| l.contains("received shutdown signal"))
    {
        seen.push(
            lines
                .recv_timeout(Duration::from_secs(30))
                .expect("zaz never took the signal"),
        );
    }
    interrupt(&child);
    child.wait().unwrap();
    reader.join().unwrap();
    seen.extend(lines.try_iter());

    let warned: Vec<&String> = seen.iter().filter(|l| l.contains("run record")).collect();
    assert_eq!(warned.len(), 1, "{seen:#?}");
    // The task's record and its group's.
    assert!(warned[0].contains("records=2"), "{warned:?}");
    assert!(warned[0].contains("signal cut off"), "{warned:?}");
}

#[test]
fn records_go_under_home_when_the_state_home_is_relative() {
    let fixture = Fixture::new(&config(&[("t", "true")]));
    let home = fixture.path("home");

    let output = fixture
        .task_command()
        .env("XDG_STATE_HOME", "relative")
        .env("HOME", &home)
        .output()
        .unwrap();

    assert!(output.status.success());
    let store = store_path(&home.join(".local/state"), &fixture.config());
    assert_eq!(read_records(&store, &[RecordKind::Task]).unwrap().len(), 1);
    assert!(!fixture.path("work/relative").exists());
}

#[test]
fn no_state_directory_turns_recording_off_with_one_warning() {
    let fixture = Fixture::new(&config(&[("t", "true")]));

    let output = fixture
        .task_command()
        .env("XDG_STATE_HOME", "relative")
        .env("HOME", "relative")
        .output()
        .unwrap();

    assert!(output.status.success());
    let warned = warnings(&output);
    assert_eq!(warned.len(), 1, "{warned:?}");
    assert!(warned[0].contains("no state directory"), "{warned:?}");
    let left: Vec<_> = std::fs::read_dir(fixture.path("work"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, ["zaz.toml"]);
}

#[test]
fn a_setting_that_turns_records_off_or_cannot_be_read_writes_nothing() {
    for (user_config, warns) in [
        ("[records]\nenabled = false\n", None),
        (
            "[records]\nenabled = false\n[notifications]\nenabled = 3\n",
            None,
        ),
        ("[records\n", Some("TOML parse error")),
    ] {
        let fixture = Fixture::new(&config(&[("t", "true")]));
        fixture.user_config(user_config);

        let output = fixture.task();
        let mut daemon = fixture.start();
        daemon.stop();

        assert!(output.status.success());
        assert!(
            !fixture.path("state/zaz/records").exists(),
            "{user_config:?}"
        );
        let mut text = stdout_string(&output);
        text.push_str(&stderr_string(&output));
        match warns {
            Some(names) => assert!(text.contains(names), "{text}"),
            None => assert!(warnings(&output).is_empty(), "{text}"),
        }
    }
}

/// What the daemon on `fixture`'s socket answers for the task `name` of group `g`, or for the
/// group itself.
fn read_back(fixture: &Fixture, name: Option<&str>) -> RecordsReport {
    let request = ApiRequest::GetRecords {
        kind: if name.is_some() {
            RecordTarget::Task
        } else {
            RecordTarget::Group
        },
        group: "g".to_string(),
        name: name.map(str::to_string),
        project: None,
        limit: None,
        before: None,
        outcomes: None,
    };
    let line = serde_json::to_string(&request).unwrap();

    match send_raw_lines(&fixture.path("d.sock"), &[&line]).remove(0) {
        ApiResponse::Records { report } => report,
        other => panic!("expected records, got {other:?}"),
    }
}

/// Catches a name that left the config taking its records with it, and `zaz status` growing a
/// history of runs.
#[test]
fn a_task_renamed_by_a_reload_keeps_its_records_readable() {
    let fixture = Fixture::new(&config(&[("old", "true")]));
    let _daemon = fixture.start();
    fixture.wait_for_tasks(1);
    let before = read_back(&fixture, Some("old"));
    assert_eq!(before.definition, DefinitionState::Current);

    std::fs::write(fixture.config(), config(&[("new", "true")])).unwrap();
    let reloaded = fixture.zaz(&["reload"]);
    assert!(reloaded.status.success(), "{}", stderr_string(&reloaded));

    let report = read_back(&fixture, Some("old"));
    assert_eq!(report.definition, DefinitionState::Absent);
    assert_eq!(report.records, before.records);
    assert_eq!(report.figures[0].command.as_deref(), Some("true"));
    assert_eq!(report.figures[0].matched, 1);

    let status = fixture.zaz(&["status"]);
    let text = stdout_string(&status);
    assert!(status.status.success(), "{}", stderr_string(&status));
    for history in ["p50", "p95", "record"] {
        assert!(!text.contains(history), "{history} in {text}");
    }
}

/// `zaz run-tasks` starts no service, so a group of services alone spawns nothing under it.
#[test]
fn a_zaz_task_run_of_a_group_of_services_reads_back_as_having_no_duration() {
    let fixture = Fixture::new(
        "[[groups]]\nname = \"g\"\n[[groups.services]]\nname = \"s\"\ncommand = \"sleep 30\"\n",
    );
    let output = fixture.task();
    assert!(output.status.success(), "{}", stderr_string(&output));
    fixture.user_config("[records]\nenabled = true\n");
    let _daemon = fixture.start();
    eventually("the daemon's group run", || {
        fixture.records(RecordKind::Group).len() >= 2
    });

    let report = read_back(&fixture, None);

    let of = |kind| {
        let found = report.figures.iter().find(|f| f.runs.contains(&kind));
        found.unwrap_or_else(|| panic!("no set for {kind:?}: {report:?}"))
    };
    let task_set = of(RunKind::ZazTask);
    assert!(task_set.processes.is_empty());
    assert_eq!((task_set.matched, task_set.left_out.no_duration), (0, 1));
    assert_eq!(task_set.p50_ms, None);
    assert_eq!(of(RunKind::Daemon).matched, 1);
}

fn interrupt(child: &Child) {
    let status = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
}
