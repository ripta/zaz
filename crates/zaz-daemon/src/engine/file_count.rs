//! The count of watched files, kept current by walks that run off the engine's loop.
//!
//! Only [`Engine::poll`] starts a walk, so an engine that is never polled counts nothing.

use super::walk_schedule::WalkSchedule;
use super::Engine;
use crate::detached::{self, DetachedError};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;
use zaz_config::Config;
use zaz_watch::{TreeChanges, WalkError, WalkPlan, WalkedFiles};

/// The number of watched files, and their names.
type Walked = Result<(usize, WalkedFiles), WalkError>;

/// How a plan is walked. Tests swap in a walk they control.
pub(super) type WalkFn = Arc<dyn Fn(&WalkPlan, &AtomicBool) -> Walked + Send + Sync>;

struct WalkDone {
    generation: u64,
    ended: Instant,
    result: Result<Walked, DetachedError>,
}

pub(super) struct FileCount {
    schedule: WalkSchedule,

    /// Stops the walk that is running, or the last one that ran.
    cancel: Arc<AtomicBool>,

    done_tx: mpsc::UnboundedSender<WalkDone>,
    done_rx: mpsc::UnboundedReceiver<WalkDone>,

    pub(super) walk: WalkFn,

    /// What the last walk failed with, and nothing once one succeeds.
    failure: Option<String>,

    /// Where the end of a walk is stamped. Tests swap in times that agree with the ones they
    /// follow the tree at.
    clock: Arc<dyn Fn() -> Instant + Send + Sync>,
}

impl FileCount {
    pub(super) fn new() -> Self {
        let (done_tx, done_rx) = mpsc::unbounded_channel();

        Self {
            schedule: WalkSchedule::new(),
            cancel: Arc::new(AtomicBool::new(false)),
            done_tx,
            done_rx,
            walk: Arc::new(|plan: &WalkPlan, cancel: &AtomicBool| plan.walk(cancel)),
            failure: None,
            clock: Arc::new(Instant::now),
        }
    }

    fn start(&mut self, generation: u64, plan: WalkPlan) {
        self.cancel = Arc::new(AtomicBool::new(false));

        let cancel = Arc::clone(&self.cancel);
        let walk = Arc::clone(&self.walk);
        let clock = Arc::clone(&self.clock);
        let done_tx = self.done_tx.clone();

        detached::run(
            "zaz-count",
            move || walk(&plan, &cancel),
            move |result| {
                // Nothing is left to tell when the engine is gone.
                let _ = done_tx.send(WalkDone {
                    generation,
                    ended: clock(),
                    result,
                });
            },
        );
    }

    /// Log `failure` unless the last walk failed the same way.
    ///
    /// A log file under the config directory turns each line into a change, and so into another
    /// walk. A walk that keeps failing would otherwise never stop.
    fn report_failure(&mut self, failure: String) {
        if self.failure.as_ref() != Some(&failure) {
            tracing::warn!("{failure}");

            self.failure = Some(failure);
        }
    }
}

impl Drop for FileCount {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// What a config says about which files count. A reload that changes this makes the count unknown.
#[derive(PartialEq, Eq)]
pub(super) struct CountingRules {
    /// The patterns and ignores of every group that selects anything.
    sets: BTreeSet<(BTreeSet<String>, BTreeSet<String>)>,

    sources: BTreeSet<PathBuf>,
}

impl CountingRules {
    pub(super) fn of(config: &Config, sources: &[PathBuf]) -> Self {
        let sorted = |list: &[String]| list.iter().cloned().collect();

        Self {
            sets: config
                .groups
                .iter()
                .filter(|group| !group.patterns.is_empty())
                .map(|group| (sorted(&group.patterns), sorted(&group.ignore)))
                .collect(),
            sources: sources.iter().cloned().collect(),
        }
    }
}

impl Engine {
    /// Publish the walks that ended, and start another when `changes` leave the count out of date.
    pub(super) fn follow_tree(&mut self, changes: TreeChanges, now: Instant) {
        // Finished walks come first, so that a notice read late is judged against the walk's end.
        while let Ok(done) = self.file_count.done_rx.try_recv() {
            if !self.file_count.schedule.finish(done.generation, done.ended) {
                continue;
            }

            let count = match done.result {
                Ok(Ok((count, files))) => {
                    self.watcher.remember(files);

                    Ok(count)
                }
                Ok(Err(WalkError::Cancelled)) => continue,
                Ok(Err(error)) => Err(format!("cannot count the watched files: {error}")),
                Err(DetachedError::Panicked) => {
                    Err("cannot count the watched files: the walk panicked".to_string())
                }
                Err(DetachedError::Spawn(error)) => Err(format!(
                    "cannot count the watched files: no thread to walk them on: {error}"
                )),
            };

            let count = match count {
                Ok(count) => {
                    self.file_count.failure = None;
                    Some(count)
                }
                Err(failure) => {
                    self.file_count.report_failure(failure);
                    None
                }
            };

            self.publish_file_count(count);
        }

        if let Some(at) = changes.changed {
            self.file_count.schedule.changed(at);
        }
        if let Some(at) = changes.lost_events {
            tracing::warn!(
                "the system dropped file events, so recent saves may have run nothing. To run \
                 their groups, save the files again."
            );
            self.file_count.schedule.lost_events(at);
        }

        if let Some(generation) = self.file_count.schedule.begin(now) {
            let plan = self.watcher.begin_walk();
            self.file_count.start(generation, plan);
        }
    }

    /// Forget the count, and drop any walk under way, because the files that count changed. The
    /// caller publishes.
    pub(super) fn count_rules_changed(&mut self) {
        self.file_count.schedule.rules_changed();
        self.file_count.cancel.store(true, Ordering::Relaxed);
        self.state.set_watched_file_count(None);
    }

    pub(super) fn count_reloaded(&mut self) {
        self.file_count.schedule.reloaded();
    }

    fn publish_file_count(&mut self, count: Option<usize>) {
        // A walk that found nothing new logs nothing. A log file under the config directory would
        // otherwise let each walk mark the tree for the next one.
        if self.state.watched_file_count != count {
            tracing::debug!(?count, "counted the watched files");

            self.state.set_watched_file_count(count);
            self.update_state();
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::engine::tests::KillOnDrop;
    use crate::evaluate::{self, Prepared};
    use crate::DaemonState;
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc as std_mpsc;
    use std::sync::Mutex;
    use std::time::Duration;
    use zaz_process::CancelHandle;

    /// Long enough for a loaded machine. Only a failing test waits this out.
    const WAIT: Duration = Duration::from_secs(60);

    /// An engine over its own directory, with one group that watches `*.txt`.
    struct Counted {
        engine: KillOnDrop,
        dir: tempfile::TempDir,
    }

    impl Counted {
        fn new(task_only: bool) -> Self {
            let dir = tempfile::tempdir().unwrap();
            write_config(dir.path(), "*.txt");
            fs::write(dir.path().join("a.txt"), "x").unwrap();

            let prepared = prepare(&dir.path().join("zaz.toml"));
            let engine = Engine::from_prepared(
                prepared,
                dir.path().join("zaz.toml"),
                false,
                zaz_config::LogFormat::Pretty,
                task_only,
            )
            .unwrap();

            Self {
                engine: KillOnDrop(engine),
                dir,
            }
        }

        fn published(&self) -> Option<usize> {
            self.engine.state_tx.borrow().watched_file_count
        }

        /// Follow the tree as of `now`, with no events, until the published count is `expected`.
        fn follow_until(&mut self, now: Instant, expected: Option<usize>) {
            let deadline = Instant::now() + WAIT;

            while self.published() != expected {
                assert!(Instant::now() < deadline, "still {:?}", self.published());
                std::thread::sleep(Duration::from_millis(5));
                self.engine.follow_tree(TreeChanges::default(), now);
            }
        }

        async fn reload(&mut self, patterns: &str) {
            write_config(self.dir.path(), patterns);
            let prepared = prepare(&self.dir.path().join("zaz.toml"));
            self.engine.apply_prepared(prepared).await;
        }
    }

    fn write_config(dir: &Path, patterns: &str) {
        write_group(dir, "a", patterns);
    }

    fn write_group(dir: &Path, name: &str, patterns: &str) {
        let config = format!("[[group]]\nname = \"{name}\"\npatterns = [\"{patterns}\"]\n");
        fs::write(dir.join("zaz.toml"), config).unwrap();
    }

    fn prepare(path: &Path) -> Prepared {
        evaluate::prepare(path, evaluate::ENV_FILE_READ_DEADLINE, &CancelHandle::new()).unwrap()
    }

    /// A walk that reports each start, and returns only when told what to return.
    struct GatedWalk {
        started: std_mpsc::Receiver<()>,
        release: std_mpsc::Sender<Result<usize, WalkError>>,
    }

    impl GatedWalk {
        fn install(engine: &mut Engine) -> Self {
            let (started_tx, started) = std_mpsc::channel();
            let (release, release_rx) = std_mpsc::channel();
            let release_rx = Mutex::new(release_rx);

            engine.file_count.walk = Arc::new(move |_, _| {
                started_tx.send(()).unwrap();
                release_rx
                    .lock()
                    .unwrap()
                    .recv()
                    .unwrap_or(Err(WalkError::Cancelled))
                    .map(|count| (count, WalkedFiles::default()))
            });

            Self { started, release }
        }

        fn wait_for_start(&self) {
            self.started.recv_timeout(WAIT).expect("a walk starts");
        }

        fn none_started(&self) -> bool {
            self.started
                .recv_timeout(Duration::from_millis(100))
                .is_err()
        }
    }

    fn changed(at: Instant) -> TreeChanges {
        TreeChanges {
            changed: Some(at),
            lost_events: None,
        }
    }

    /// The log lines written by this thread while it is held.
    pub(in crate::engine) struct Logged {
        lines: Arc<Mutex<Vec<u8>>>,
        _default: tracing::subscriber::DefaultGuard,
        _second: tracing::Dispatch,
    }

    #[derive(Clone)]
    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Logged {
        pub(in crate::engine) fn capture() -> Self {
            let lines = Arc::new(Mutex::new(Vec::new()));
            let sink = Sink(Arc::clone(&lines));
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(move || sink.clone())
                .finish();

            Self {
                lines,
                _default: tracing::subscriber::set_default(subscriber),
                // With one dispatcher alive, a call site that another test's thread reaches first
                // is cached as never enabled. A second one makes tracing ask them all.
                _second: tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()),
            }
        }

        pub(in crate::engine) fn count(&self, text: &str) -> usize {
            String::from_utf8_lossy(&self.lines.lock().unwrap())
                .matches(text)
                .count()
        }
    }

    fn later(seconds: u64) -> Instant {
        Instant::now() + Duration::from_secs(seconds)
    }

    /// Catches a count cleared only after the new groups are published, which shows the number of
    /// the old rules beside them.
    ///
    /// A status subscriber keeps only the latest state, so this records every one published.
    #[tokio::test]
    async fn a_reload_that_changes_the_patterns_clears_the_count_until_a_new_walk_ends() {
        let mut counted = Counted::new(false);
        let gate = GatedWalk::install(&mut counted.engine);

        counted
            .engine
            .follow_tree(TreeChanges::default(), Instant::now());
        gate.wait_for_start();
        gate.release.send(Ok(7)).unwrap();
        counted.follow_until(Instant::now(), Some(7));

        let (publications_tx, publications) = std_mpsc::channel();
        counted.engine.on_publish = Some(Box::new(move |state: &DaemonState| {
            let _ = publications_tx.send(state.clone());
        }));

        write_group(counted.dir.path(), "b", "*.rs");
        let prepared = prepare(&counted.dir.path().join("zaz.toml"));
        counted.engine.apply_prepared(prepared).await;
        assert_eq!(counted.published(), None);

        let with_new_group: Vec<_> = publications
            .try_iter()
            .filter(|state| state.groups.contains_key("b"))
            .collect();
        assert!(!with_new_group.is_empty());
        for state in &with_new_group {
            assert_eq!(state.watched_file_count, None);
            assert_eq!(state.watched_files_for_older_clients, 0);
        }

        counted
            .engine
            .follow_tree(TreeChanges::default(), later(60));
        gate.wait_for_start();
        assert_eq!(counted.published(), None);
        gate.release.send(Ok(3)).unwrap();
        counted.follow_until(later(60), Some(3));
    }

    /// Catches a reload that changes nothing about which files count, and clears the number.
    #[tokio::test]
    async fn a_reload_under_the_same_rules_keeps_the_count_and_walks_again() {
        let mut counted = Counted::new(false);
        let gate = GatedWalk::install(&mut counted.engine);
        counted
            .engine
            .follow_tree(TreeChanges::default(), Instant::now());
        gate.wait_for_start();
        gate.release.send(Ok(7)).unwrap();
        counted.follow_until(Instant::now(), Some(7));

        counted.reload("*.txt").await;
        assert_eq!(counted.published(), Some(7));

        counted
            .engine
            .follow_tree(TreeChanges::default(), later(60));
        gate.wait_for_start();
        gate.release.send(Ok(8)).unwrap();
        counted.follow_until(later(60), Some(8));
    }

    #[tokio::test]
    async fn a_walk_begun_under_the_old_rules_never_publishes() {
        let mut counted = Counted::new(false);
        let gate = GatedWalk::install(&mut counted.engine);
        counted
            .engine
            .follow_tree(TreeChanges::default(), Instant::now());
        gate.wait_for_start();

        counted.reload("*.rs").await;
        gate.release.send(Ok(7)).unwrap();

        // The next walk starts once the old one has been taken in.
        let deadline = Instant::now() + WAIT;
        loop {
            counted
                .engine
                .follow_tree(TreeChanges::default(), later(60));
            assert_eq!(counted.published(), None);
            if gate.started.try_recv().is_ok() {
                break;
            }
            assert!(Instant::now() < deadline, "the new walk never started");
            std::thread::sleep(Duration::from_millis(5));
        }

        gate.release.send(Ok(3)).unwrap();
        counted.follow_until(later(60), Some(3));
    }

    #[tokio::test]
    async fn a_failed_walk_makes_the_count_unknown_and_a_later_one_recovers() {
        let mut counted = Counted::new(false);
        let gate = GatedWalk::install(&mut counted.engine);
        counted
            .engine
            .follow_tree(TreeChanges::default(), Instant::now());
        gate.wait_for_start();
        gate.release.send(Ok(7)).unwrap();
        counted.follow_until(Instant::now(), Some(7));

        let changed = |at| TreeChanges {
            changed: Some(at),
            lost_events: None,
        };
        counted.engine.follow_tree(changed(later(30)), later(30));
        gate.wait_for_start();
        gate.release
            .send(Err(WalkError::Io {
                path: counted.dir.path().to_path_buf(),
                source: std::io::Error::other("disk"),
            }))
            .unwrap();
        counted.follow_until(later(30), None);
        assert!(
            gate.none_started(),
            "a failed walk is not retried by itself"
        );

        counted.engine.follow_tree(changed(later(90)), later(90));
        gate.wait_for_start();
        gate.release.send(Ok(5)).unwrap();
        counted.follow_until(later(90), Some(5));
    }

    /// Catches a walk that keeps failing and logs each time, which a log under the config
    /// directory turns into the next walk.
    #[tokio::test]
    async fn a_failure_is_logged_when_it_is_new() {
        let mut counted = Counted::new(false);
        let gate = GatedWalk::install(&mut counted.engine);
        let logged = Logged::capture();
        let failure = |name: &str| {
            Err(WalkError::Io {
                path: counted.dir.path().join(name),
                source: std::io::Error::other("disk"),
            })
        };

        let outcomes = [
            failure("one"),
            failure("one"),
            failure("two"),
            Ok(5),
            failure("two"),
        ];

        counted
            .engine
            .follow_tree(TreeChanges::default(), Instant::now());
        gate.wait_for_start();

        // The next walk starts only once the last one has been taken in.
        let mut logged_after = Vec::new();
        for (round, outcome) in outcomes.into_iter().enumerate() {
            let at = later(60 * (round as u64 + 1));
            gate.release.send(outcome).unwrap();

            counted.engine.follow_tree(changed(at), at);
            let deadline = Instant::now() + WAIT;
            while gate.started.try_recv().is_err() {
                assert!(Instant::now() < deadline, "no walk after round {round}");
                std::thread::sleep(Duration::from_millis(5));
                counted.engine.follow_tree(TreeChanges::default(), at);
            }

            logged_after.push(logged.count("cannot count the watched files"));
        }

        assert_eq!(logged_after, [1, 1, 2, 2, 3]);
    }

    /// Catches a watcher that drops file events and says nothing, so a save that ran no group looks
    /// like one that zaz never had to act on.
    #[tokio::test]
    async fn lost_events_are_logged_as_a_warning() {
        let mut counted = Counted::new(false);
        let logged = Logged::capture();
        let now = Instant::now();

        counted.engine.follow_tree(changed(now), now);
        assert_eq!(logged.count("WARN"), 0);

        let lost = TreeChanges {
            changed: None,
            lost_events: Some(now),
        };
        counted.engine.follow_tree(lost, now);
        assert_eq!(logged.count("WARN"), 1);
        assert_eq!(logged.count("save the files again"), 1);
    }

    /// A walk causes a notice, and the engine reads it only after a reload that waited on slow
    /// stops. Catches a notice judged by when it was read, which walks once more for each.
    #[tokio::test]
    async fn a_notice_from_during_slow_stops_causes_no_extra_walk() {
        let mut counted = Counted::new(false);
        let gate = GatedWalk::install(&mut counted.engine);
        let notice = |at| TreeChanges {
            changed: None,
            lost_events: Some(at),
        };

        // Every walk ends at the time the test sets, so the times it follows the tree at and the
        // ends of the walks share one clock.
        let first = Instant::now();
        let second = first + Duration::from_secs(30);
        let ended = Arc::new(Mutex::new(first));
        let read = Arc::clone(&ended);
        counted.engine.file_count.clock = Arc::new(move || *read.lock().unwrap());

        counted.engine.follow_tree(TreeChanges::default(), first);
        gate.wait_for_start();
        gate.release.send(Ok(1)).unwrap();
        counted.follow_until(first, Some(1));

        // The confirming walk the first one's notice asks for.
        *ended.lock().unwrap() = second;
        counted.engine.follow_tree(notice(first), second);
        gate.wait_for_start();
        gate.release.send(Ok(2)).unwrap();
        counted.follow_until(second, Some(2));

        // A notice from the confirming walk's gap, read long after.
        counted.engine.follow_tree(
            notice(second + Duration::from_millis(500)),
            second + Duration::from_secs(600),
        );
        assert!(gate.none_started());
    }

    /// Catches a walk that runs on the loop, where a status reply waits for it.
    #[test]
    fn status_is_answered_while_a_walk_runs() {
        let (polling_tx, polling) = std_mpsc::channel();
        let (answered_tx, answered) = std_mpsc::channel();

        std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(async {
                let mut counted = Counted::new(false);
                let gate = GatedWalk::install(&mut counted.engine);
                polling_tx.send(()).unwrap();

                counted.engine.poll().await.unwrap();
                gate.wait_for_start();
                let count = counted.engine.status_snapshot().watched_file_count;

                answered_tx.send(count).unwrap();
                gate.release.send(Ok(1)).unwrap();
            });
        });

        polling.recv_timeout(WAIT).expect("the engine is built");
        let count = answered
            .recv_timeout(Duration::from_secs(10))
            .expect("status is answered while the walk is blocked");
        assert_eq!(count, None);
    }

    /// Catches a change of rules that leaves the walk under way to run to its end.
    #[tokio::test]
    async fn a_change_of_rules_cancels_the_walk_under_way() {
        let mut counted = Counted::new(false);
        let (started_tx, started) = std_mpsc::channel();
        let (cancelled_tx, cancelled) = std_mpsc::channel();
        counted.engine.file_count.walk = Arc::new(move |_, cancel: &AtomicBool| {
            started_tx.send(()).unwrap();

            let deadline = Instant::now() + Duration::from_secs(10);
            while !cancel.load(Ordering::Relaxed) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }

            let _ = cancelled_tx.send(cancel.load(Ordering::Relaxed));
            Err(WalkError::Cancelled)
        });

        counted
            .engine
            .follow_tree(TreeChanges::default(), Instant::now());
        started.recv_timeout(WAIT).expect("a walk starts");
        counted.reload("*.rs").await;

        assert_eq!(cancelled.recv_timeout(WAIT), Ok(true));
    }

    #[test]
    fn only_patterns_ignores_and_sources_are_counting_rules() {
        let base = r#"
            [[group]]
            name = "a"
            patterns = ["*.rs", "*.toml"]
            ignore = ["target/**"]

            [[group]]
            name = "b"
            patterns = ["*.md"]
        "#;
        let rules = |config: &str, sources: &[&str]| {
            let sources: Vec<PathBuf> = sources.iter().map(PathBuf::from).collect();
            CountingRules::of(&zaz_config::parse_toml(config).unwrap(), &sources)
        };
        let sources = ["/p/.env"];

        let cases = [
            (
                "groups renamed and reordered, patterns reordered",
                r#"
                    [[group]]
                    name = "docs"
                    patterns = ["*.md"]

                    [[group]]
                    name = "code"
                    patterns = ["*.toml", "*.rs"]
                    ignore = ["target/**"]
                "#
                .to_string(),
                &sources[..],
                true,
            ),
            (
                "a pattern",
                base.replace("*.md", "*.txt"),
                &sources[..],
                false,
            ),
            (
                "an ignore",
                base.replace("target/**", "out/**"),
                &sources[..],
                false,
            ),
            ("a source", base.to_string(), &["/p/other.env"][..], false),
        ];

        for (changed, config, changed_sources, same) in cases {
            assert!(
                (rules(&config, changed_sources) == rules(base, &sources)) == same,
                "{changed}"
            );
        }
    }

    /// Catches a walk the runtime waits for on the way down, as a blocking task would be.
    ///
    /// Only the runtime's drop is held to a short bound. Setting up and stopping an engine can
    /// take long on a loaded machine.
    #[test]
    fn shutdown_leaves_a_blocked_walk_behind() {
        let (dropping_tx, dropping) = std_mpsc::channel();
        let (done_tx, done) = std_mpsc::channel();

        std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let gate = runtime.block_on(async {
                let mut counted = Counted::new(false);
                let gate = GatedWalk::install(&mut counted.engine);

                counted.engine.poll().await.unwrap();
                gate.wait_for_start();
                counted.engine.shutdown().await.unwrap();

                gate
            });

            // The gate goes to the test, which holds it so that the walk stays blocked.
            dropping_tx.send(gate).unwrap();
            drop(runtime);
            done_tx.send(()).unwrap();
        });

        let _gate = dropping.recv_timeout(WAIT).expect("the engine shuts down");
        done.recv_timeout(Duration::from_secs(10))
            .expect("the runtime drops while the walk is blocked");
    }

    #[tokio::test]
    async fn a_task_only_run_starts_no_walk() {
        let mut counted = Counted::new(true);
        let walks = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&walks);
        counted.engine.file_count.walk = Arc::new(move |_, _| {
            seen.fetch_add(1, Ordering::SeqCst);
            Ok((0, WalkedFiles::default()))
        });

        counted.engine.startup().await.unwrap();
        counted.engine.wait_for_tasks().await;
        std::thread::sleep(Duration::from_millis(100));

        assert_eq!(walks.load(Ordering::SeqCst), 0);
    }
}
