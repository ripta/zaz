//! What a daemon does while the system is slow to set up a file watch, or cannot set one up.
//!
//! A gate holds the backend call until the test lets it go. The host runs its loop on a thread of
//! its own, so a loop that waits for the call shows as a request that gets no answer.

use super::*;
use crate::state::GroupStatus;
use std::sync::mpsc as std_mpsc;
use std::time::Instant;
use zaz_watch::testing::{Call, Gate};

/// How long an answer may take from a daemon that is not held up. A held loop never answers.
const ANSWER: Duration = Duration::from_secs(5);

/// Only a failing test waits this out.
const WAIT: Duration = Duration::from_secs(20);

/// A daemon loop over a project directory, with a second directory for a source outside it.
struct Live {
    dir: tempfile::TempDir,
    outside: tempfile::TempDir,
    commands: mpsc::Sender<EngineCommand>,
    ended: std_mpsc::Receiver<()>,
}

impl Live {
    fn new(config: impl Fn(&Path) -> String) -> Self {
        Self::in_dir(tempfile::tempdir().unwrap(), config)
    }

    fn in_dir(dir: tempfile::TempDir, config: impl Fn(&Path) -> String) -> Self {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("zaz.toml"), config(outside.path())).unwrap();

        let (commands, commands_rx) = mpsc::channel(8);
        let (ended_tx, ended) = std_mpsc::channel();
        let live = Self {
            dir,
            outside,
            commands,
            ended,
        };
        live.spawn_loop(commands_rx, ended_tx);

        live
    }

    /// Run what the daemon's main loop runs, up to its shutdown.
    fn spawn_loop(&self, mut commands: mpsc::Receiver<EngineCommand>, ended: std_mpsc::Sender<()>) {
        let config = self.dir.path().join("zaz.toml");

        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();

            runtime.block_on(async {
                let (mut host, mut outcomes) =
                    DaemonHost::new(&config, false, LogFormat::Pretty).unwrap();
                host.begin_first_load();

                while !host.shutting_down {
                    if let Slot::Loaded(engine) = &mut host.slot {
                        engine.show_pending_at_once();
                    }

                    tokio::select! {
                        Some(command) = commands.recv() => host.handle_command(command).await,
                        Some(outcome) = outcomes.recv() => {
                            host.finish_run(outcome, &mut commands).await;
                        }
                        _ = async {
                            host.tick().await;
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        } => {}
                    }
                }
                host.shutdown().await.unwrap();
            });

            let _ = ended.send(());
        });
    }

    fn write_config(&self, config: &str) {
        std::fs::write(self.dir.path().join("zaz.toml"), config).unwrap();
    }

    fn outside(&self) -> PathBuf {
        self.outside.path().canonicalize().unwrap()
    }

    fn send(&self, request: ApiRequest) -> oneshot::Receiver<ApiResponse> {
        let (response_tx, response) = oneshot::channel();
        self.commands
            .blocking_send(EngineCommand {
                request,
                response_tx,
            })
            .unwrap();

        response
    }

    fn ask(&self, request: ApiRequest) -> ApiResponse {
        answered(&mut self.send(request), ANSWER).expect("the daemon does not answer")
    }

    fn state(&self) -> DaemonState {
        match self.ask(ApiRequest::Status) {
            ApiResponse::Status { state } => state,
            other => panic!("expected a status, got {other:?}"),
        }
    }

    fn wait_for_state(&self, what: &str, is_reached: impl Fn(&DaemonState) -> bool) -> DaemonState {
        let deadline = Instant::now() + WAIT;

        loop {
            let state = self.state();
            if is_reached(&state) {
                return state;
            }
            assert!(Instant::now() < deadline, "never {what}: {state:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Wait until the group has run to its end.
    fn wait_until_ready(&self) {
        self.wait_for_state("ready", |state| {
            state.status == DaemonStatus::Running
                && state
                    .groups
                    .values()
                    .all(|g| g.status == GroupStatus::Ready)
        });
    }

    /// Wait until the group's task has written `text`.
    fn wait_for_seen(&self, text: &str) {
        let deadline = Instant::now() + WAIT;
        let seen = self.dir.path().join("seen");

        while std::fs::read_to_string(&seen).unwrap_or_default().trim() != text {
            assert!(Instant::now() < deadline, "the task never saw {text:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn shut_down(&self) {
        self.ask(ApiRequest::Shutdown);
        self.ended
            .recv_timeout(ANSWER)
            .expect("the daemon does not shut down");
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let (response_tx, _) = oneshot::channel();
        let _ = self.commands.try_send(EngineCommand {
            request: ApiRequest::Shutdown,
            response_tx,
        });
    }
}

/// The answer, if it comes within `limit`.
fn answered(response: &mut oneshot::Receiver<ApiResponse>, limit: Duration) -> Option<ApiResponse> {
    let deadline = Instant::now() + limit;

    loop {
        if let Ok(response) = response.try_recv() {
            return Some(response);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

const PLAIN: &str = "[[group]]\nname = \"app\"\n\n\
                     [[group.task]]\nname = \"show\"\ncommand = \"echo none > seen\"\n";

/// A group whose environment comes from `file`, and whose task writes down what it was given.
fn with_env_file(file: &Path) -> String {
    format!(
        "[settings]\ndebounce = \"10ms\"\n\n[[group]]\nname = \"app\"\nenv_file = \"{}\"\n\n\
         [[group.task]]\nname = \"show\"\ncommand = \"echo $V > seen\"\n",
        file.display()
    )
}

/// Like [`with_env_file`], for a JSON file that may be missing.
fn with_optional_source(file: &Path) -> String {
    let file = file.display();

    format!(
        "[settings]\ndebounce = \"10ms\"\n\n[[group]]\nname = \"app\"\n\
         env_command = '''cat {file} 2>/dev/null || echo '{{\"V\":\"missing\"}}''''\n\
         env_watch = [\"{file}\"]\n\n\
         [[group.task]]\nname = \"show\"\ncommand = \"echo $V > seen\"\n"
    )
}

fn error_text(response: &ApiResponse) -> &str {
    match response {
        ApiResponse::Error { message } => message,
        other => panic!("expected an error, got {other:?}"),
    }
}

/// Catches a loop that waits for the first watch, which holds up every answer and the shutdown.
#[test]
fn a_held_start_answers_starting_and_shuts_down_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let gate = Gate::held_at(dir.path());
    let live = Live::in_dir(dir, |_| PLAIN.to_string());
    gate.wait_for_held_call();

    let state = live.state();
    assert_eq!(state.status, DaemonStatus::Starting);
    assert_eq!(state.load_error, None);

    live.shut_down();
}

/// Catches an initial run that starts before the watch is live, so that a save made while the task
/// runs is lost.
#[test]
fn the_first_run_waits_for_every_watch() {
    let outside = tempfile::tempdir().unwrap();
    let file = outside.path().join("app.env");
    std::fs::write(&file, "V=one\n").unwrap();
    let gate = Gate::held_at(outside.path());

    let live = Live::new(|_| with_env_file(&file));
    gate.wait_for_held_call();
    assert_eq!(live.state().status, DaemonStatus::Starting);
    assert!(!live.dir.path().join("seen").exists());

    // The environment was read before the watch was asked for, so this save is newer than it.
    std::fs::write(&file, "V=two\n").unwrap();
    gate.release();
    live.wait_for_seen("two");

    live.shut_down();
}

/// Like [`with_env_file`], for a command that reads `file` and ends only once `go` exists beside it.
fn with_slow_command(file: &Path) -> String {
    let dir = file.parent().unwrap().display();
    let file = file.display();

    format!(
        "[settings]\ndebounce = \"10ms\"\n\n[[group]]\nname = \"app\"\n\
         env_command = \"cat {file}; touch {dir}/read; while [ ! -e {dir}/go ]; do sleep 0.02; done\"\n\
         env_watch = [\"{file}\"]\n\n\
         [[group.task]]\nname = \"show\"\ncommand = \"echo $V > seen\"\n"
    )
}

/// Catches a save that is lost because the evaluation has read the file, and nothing watches it yet.
#[test]
fn a_source_saved_during_the_evaluation_is_read_again() {
    for is_reload in [true, false] {
        let write = |live: &Live, name: &str, text: &str| {
            std::fs::write(live.outside.path().join(name), text).unwrap();
        };
        let slow = |outside: &Path| {
            let file = outside.join("app.json");
            std::fs::write(&file, r#"{"V":"one"}"#).unwrap();
            with_slow_command(&file)
        };

        let (live, _reload) = if is_reload {
            let live = Live::new(|_| PLAIN.to_string());
            live.wait_until_ready();
            live.write_config(&slow(live.outside.path()));
            let reload = live.send(ApiRequest::ReloadConfig);
            (live, Some(reload))
        } else {
            (Live::new(slow), None)
        };

        let deadline = Instant::now() + WAIT;
        while !live.outside.path().join("read").exists() {
            assert!(Instant::now() < deadline, "the command never ran");
            std::thread::sleep(Duration::from_millis(5));
        }
        write(&live, "app.json", r#"{"V":"two"}"#);
        write(&live, "go", "");

        live.wait_for_seen("two");
        live.shut_down();
    }
}

/// Catches a reload that holds up the daemon, one that replies before its watches are live, and
/// one that loses a save made in between.
#[test]
fn a_reload_replies_once_its_watch_is_live_and_the_daemon_answers_meanwhile() {
    let live = Live::new(|_| PLAIN.to_string());
    live.wait_until_ready();
    let file = live.outside().join("app.env");
    std::fs::write(&file, "V=one\n").unwrap();

    let gate = Gate::held_at(&live.outside());
    live.write_config(&with_env_file(&file));
    let mut reload = live.send(ApiRequest::ReloadConfig);
    gate.wait_for_held_call();

    let state = live.state();
    assert_eq!(state.status, DaemonStatus::Running);
    let [pending] = &state.pending_watches[..] else {
        panic!("expected one pending watch: {state:?}");
    };
    assert_eq!(pending.dir, live.outside().display().to_string());
    assert!(!pending.is_ending);
    assert!(pending.since.age_ms_at(EpochMillis::now()) < WAIT.as_millis() as u64);

    let restart = live.ask(ApiRequest::RestartAll);
    assert!(
        error_text(&restart).contains("[daemon_busy]"),
        "{restart:?}"
    );
    live.wait_for_seen("one");

    std::fs::write(&file, "V=two\n").unwrap();
    assert!(reload.try_recv().is_err(), "the watch is not live yet");

    gate.release();
    let reply = answered(&mut reload, WAIT).expect("the reload never replied");
    assert!(matches!(reply, ApiResponse::Ok { .. }), "{reply:?}");
    assert_eq!(live.state().pending_watches, []);
    live.wait_for_seen("two");

    let restart = live.ask(ApiRequest::RestartAll);
    assert!(matches!(restart, ApiResponse::Ok { .. }), "{restart:?}");
    live.shut_down();
}

/// Catches a tick that holds up the daemon while it watches a directory that appeared, one that
/// sends the same command again on every look, and a save that is lost before the watch is live.
#[test]
fn a_directory_that_appears_is_watched_without_holding_up_the_daemon() {
    let live = Live::new(|outside| with_optional_source(&outside.join("late/app.json")));
    live.wait_until_ready();
    live.wait_for_seen("missing");

    let dir = live.outside().join("late");
    let gate = Gate::held_at(&dir);
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("app.json"), r#"{"V":"one"}"#).unwrap();
    gate.wait_for_held_call();

    live.wait_for_seen("one");
    std::fs::write(dir.join("app.json"), r#"{"V":"two"}"#).unwrap();
    let state = live.state();
    assert_eq!(state.status, DaemonStatus::Running);
    assert_eq!(state.pending_watches.len(), 1, "{state:?}");
    assert_eq!(state.pending_watches[0].dir, dir.display().to_string());

    gate.release();
    live.wait_for_seen("two");
    assert_eq!(gate.calls(), [Call::Watch(dir)]);

    live.shut_down();
}

/// Catches a shutdown that waits for a watch, on a daemon that runs, and a reload that is left
/// without an answer.
#[test]
fn a_shutdown_during_a_held_reload_refuses_it_and_ends_at_once() {
    let live = Live::new(|_| PLAIN.to_string());
    live.wait_until_ready();
    let file = live.outside().join("app.env");
    std::fs::write(&file, "V=one\n").unwrap();

    let gate = Gate::held_at(&live.outside());
    live.write_config(&with_env_file(&file));
    let mut reload = live.send(ApiRequest::ReloadConfig);
    gate.wait_for_held_call();

    live.shut_down();
    let reply = answered(&mut reload, ANSWER).expect("the reload never replied");
    assert!(error_text(&reply).contains("shutting_down"), "{reply:?}");
}

/// The errors of a first watch fail the load, as they did when the loop made it.
#[test]
fn a_first_watch_that_fails_is_a_load_error_and_a_reload_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let gate = Gate::at(dir.path());
    gate.fail_next(1);
    let live = Live::in_dir(dir, |_| PLAIN.to_string());

    let state = live.wait_for_state("in load error", |state| state.load_error.is_some());
    assert_eq!(state.status, DaemonStatus::Starting);
    let error = state.load_error.unwrap();
    assert_eq!(error.code, "watch_error");
    assert!(error.message.contains("failed to watch path"), "{error:?}");

    // The reply waits for a real event stream, which the system can take seconds to start.
    let mut reload = live.send(ApiRequest::ReloadConfig);
    let reply = answered(&mut reload, WAIT).expect("the reload does not end");
    assert!(matches!(reply, ApiResponse::Ok { .. }), "{reply:?}");
    live.wait_until_ready();
    live.shut_down();
}

/// Catches a daemon that watches nothing and looks healthy, one that never tries again, and a reload
/// that waits for a stream which may never start.
#[test]
fn a_lost_event_stream_shows_in_the_status_until_it_is_back() {
    let live = Live::new(|_| PLAIN.to_string());
    live.wait_until_ready();
    let file = live.outside().join("app.env");
    std::fs::write(&file, "V=one\n").unwrap();

    let gate = Gate::at(&live.outside());
    gate.fail_next(usize::MAX);
    live.write_config(&with_env_file(&file));
    let reply = live.ask(ApiRequest::ReloadConfig);
    assert!(matches!(reply, ApiResponse::Ok { .. }), "{reply:?}");

    let error = live.state().watch_error.expect("nothing is watched");
    assert_eq!(error.code, "watch_stopped");
    assert_eq!(
        error.message,
        "the system stopped watching files: Failed to start watching. [watch_stopped]"
    );
    std::fs::write(&file, "V=two\n").unwrap();
    gate.fail_next(0);

    live.wait_for_state("watching again", |state| state.watch_error.is_none());
    live.wait_for_seen("two");
    live.shut_down();
}

/// Catches a wait that shows in the status of every normal start and reload.
#[test]
fn a_short_wait_for_a_watch_does_not_show() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let config = dir.path().join("zaz.toml");
    std::fs::write(&config, PLAIN).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    let mut engine = Engine::new(&config).unwrap();

    let gate = Gate::held_at(outside.path());
    std::fs::write(&config, with_env_file(&outside.path().join("app.env"))).unwrap();
    std::fs::write(outside.path().join("app.env"), "V=one\n").unwrap();
    let before = Instant::now();
    let prepared = evaluate::prepare(&config, WAIT, &CancelHandle::new()).unwrap();
    runtime.block_on(engine.apply_prepared(prepared));
    gate.wait_for_held_call();

    let shown_after = Duration::from_secs(2);
    assert_eq!(engine.pending_watches_at(before + shown_after / 2), 0);
    assert_eq!(engine.pending_watches_at(Instant::now() + shown_after), 1);

    runtime.block_on(engine.shutdown()).unwrap();
}
