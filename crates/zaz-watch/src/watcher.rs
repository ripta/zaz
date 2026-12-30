//! File system watcher implementation.

use crate::backend::{stops_everything, Backend, Command, Delivery, Done, NewDir};
use crate::known::{KnownFiles, WalkedFiles};
use crate::paths::{follow_links, normalize, normalize_cached, source_key, LinkChain};
use crate::rule::{Root, Rule};
use crate::spelling;
use crate::{EventBatch, PatternSet, WalkPlan, WatchError};
use notify::event::{ModifyKind, RemoveKind};
use notify::{ErrorKind, EventKind};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::broadcast;

/// How often the directories of the sources are looked at, to find one that was replaced or that
/// has appeared.
const DIR_CHECK_CADENCE: Duration = Duration::from_secs(1);

/// Whether a watch stays on a path, whatever directory is there. An inotify watch stays on the
/// directory instead. It ends when that is deleted, and it follows a move.
const WATCH_STAYS_ON_PATH: bool = cfg!(target_os = "macos");

/// Whether the backend tells of a file that was written before its new directory was watched.
/// FSEvents watches a whole tree at once. inotify needs a watch for each directory.
const REPORTS_FILES_OF_NEW_DIRS: bool = cfg!(target_os = "macos");

/// How long a change of the watches may take before the log says so.
const SLOW_AFTER: Duration = Duration::from_secs(5);

/// The first pause before lost watches are set up again. Each failure doubles it.
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_LAST: Duration = Duration::from_secs(60);

/// The device and inode of a directory, which tell it from another one at the same path.
type DirId = (u64, u64);

fn dir_id(path: &Path) -> Option<DirId> {
    let meta = std::fs::metadata(path).ok().filter(|meta| meta.is_dir())?;

    Some((meta.dev(), meta.ino()))
}

/// Configuration for the file watcher.
#[derive(Debug, Clone)]
pub struct WatcherConfig {
    /// Root directory to watch.
    pub root: PathBuf,

    /// Debounce duration.
    pub debounce: Duration,
}

impl Default for WatcherConfig {
    fn default() -> Self {
        Self {
            root: PathBuf::from("."),
            debounce: Duration::from_millis(100),
        }
    }
}

/// A file event from the watcher.
#[derive(Debug, Clone)]
pub struct FileEvent {
    /// The path that changed.
    pub path: PathBuf,

    /// The kind of change.
    pub kind: FileEventKind,

    /// The registered source this event concerns, by its [`source_key`].
    ///
    /// An event on a source symlink and an event on the file the link points at both name the
    /// link. It is `None` for an event that only the group patterns matched.
    ///
    /// A path that two sources name has one event for each of them.
    pub source: Option<PathBuf>,
}

/// The kind of file change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileEventKind {
    Created,
    Modified,
    Deleted,
    Renamed,
}

/// One watched source and the keys that name it.
#[derive(Debug, Clone)]
pub(crate) struct Source {
    /// What the source is known by, whatever its links lead to. See [`source_key`].
    pub(crate) key: PathBuf,

    /// The source path in normal form, as its directory resolves now. The last component is never
    /// resolved.
    pub(crate) real: PathBuf,

    /// While the source is a symlink, the file it leads to, which may not exist yet.
    ///
    /// notify reports an edit made through a link under the target's own entry, so the target
    /// is a second key for the same source.
    pub(crate) target: Option<PathBuf>,

    /// The links between the source and its target, each by its real path. Repointing one changes
    /// what the source reads, and only an event on that link says so, so each is a key too.
    middle: Vec<PathBuf>,
}

impl Source {
    /// The source `key`, with the links it leads through as they are now.
    fn new(key: PathBuf) -> Self {
        let real = normalize(&key);
        let LinkChain { middle, target } = follow_links(&real);

        Self {
            key,
            real,
            target,
            middle,
        }
    }

    /// Every path whose events name the source. Events name a file by its real path.
    fn keys(&self) -> impl Iterator<Item = &PathBuf> {
        std::iter::once(&self.real)
            .chain(&self.middle)
            .chain(&self.target)
    }

    /// The directory of each key, which is where the source has to be watched.
    fn dirs(&self) -> impl Iterator<Item = &Path> {
        self.keys().filter_map(|key| key.parent())
    }
}

/// What happened to the watched files since [`Watcher::take_changes`] was last called.
///
/// Each time is when the backend delivered the latest such event. A caller that reads late can
/// still tell what it saw before from what it did not.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TreeChanges {
    /// Something was created, deleted, or renamed, or the set of watched directories changed.
    pub changed: Option<Instant>,

    /// The backend said it dropped events.
    pub lost_events: Option<Instant>,
}

/// A source that could not be watched, and why.
#[derive(Debug)]
pub struct SourceIssue {
    /// The directory that could not be watched.
    pub dir: PathBuf,

    /// What the backend said.
    pub error: WatchError,
}

impl SourceIssue {
    /// Say in the log that saves of the sources in the directory go unnoticed for now.
    pub fn warn(&self) {
        tracing::warn!(
            dir = %self.dir.display(),
            error = %self.error,
            "cannot watch the directory of a source yet, so changes to it are not seen until it can be"
        );
    }
}

/// A change of the watches that the backend has not finished yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingWatch {
    /// The directory whose watch is being set up or ended.
    pub dir: PathBuf,

    /// Whether the watch is being ended.
    pub is_ending: bool,

    /// How long the backend has had the change.
    pub age: Duration,

    /// When the backend was given it.
    pub since: SystemTime,
}

/// Names every change of the watches asked for up to some point. See [`Watcher::ticket`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchTicket(u64);

/// What a command to the backend was for.
#[derive(Debug, Clone)]
enum Action {
    Create,
    WatchTree(PathBuf),
    WatchDir(PathBuf),
    Unwatch(PathBuf),
    Restore(Vec<PathBuf>),
    List(Vec<NewDir>),
}

impl Action {
    fn is_about(&self, dir: &Path) -> bool {
        match self {
            Self::WatchDir(own) | Self::Unwatch(own) => own == dir,
            Self::Create | Self::WatchTree(_) | Self::Restore(_) | Self::List(_) => false,
        }
    }
}

/// A command the backend has not answered yet.
#[derive(Debug)]
struct Sent {
    action: Action,
    at: Instant,
    since: SystemTime,
}

/// The backend watches nothing, because its event stream did not start again.
#[derive(Debug)]
struct Outage {
    error: String,
    began: Instant,
    retry_at: Instant,
    pause: Duration,

    /// Whether the events of the outage are gone for good. A stream that starts again delivers them,
    /// and a new backend does not.
    loses_events: bool,
}

/// What a source looked like at some moment, to tell later whether it was saved since. It covers
/// the source itself and the file it leads to.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Print {
    entry: Option<Stat>,
    file: Option<Stat>,
}

/// The device, inode, size, and times of a file. A save that keeps the size still moves the times.
type Stat = (u64, u64, u64, (i64, i64), (i64, i64));

impl Print {
    fn of(path: &Path) -> Self {
        let stat = |meta: std::io::Result<std::fs::Metadata>| {
            let meta = meta.ok()?;

            Some((
                meta.dev(),
                meta.ino(),
                meta.size(),
                (meta.mtime(), meta.mtime_nsec()),
                (meta.ctime(), meta.ctime_nsec()),
            ))
        };

        Self {
            entry: stat(std::fs::symlink_metadata(path)),
            file: stat(std::fs::metadata(path)),
        }
    }
}

/// What a set of sources looked like at some moment, so that a watcher which takes them on later can
/// tell the ones saved since.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourcePrints(HashMap<PathBuf, Print>);

impl SourcePrints {
    /// Look at each source now. The paths are the ones [`Watcher::set_sources`] takes.
    pub fn of(paths: &[PathBuf]) -> Self {
        let prints = paths.iter().map(|path| {
            let key = source_key(path);
            let print = Print::of(&key);

            (key, print)
        });

        Self(prints.collect())
    }
}

/// What was last known of a source, to tell whether it moved without an event that names it.
#[derive(Debug)]
struct Look {
    place: Place,

    /// As of the last event that named the source, or the last time its place changed.
    print: Print,
}

/// Where a source leads: its keys, and which directory was at the parent of each.
#[derive(Debug, PartialEq, Eq)]
struct Place {
    keys: Vec<PathBuf>,
    dirs: Vec<Option<DirId>>,
}

impl Look {
    fn at(key: &Path) -> Self {
        let source = Source::new(key.to_path_buf());

        Self {
            place: Place {
                keys: source.keys().cloned().collect(),
                dirs: source.dirs().map(dir_id).collect(),
            },
            print: Print::of(key),
        }
    }
}

/// A watcher whose first watches are not live yet.
///
/// It has nothing to poll. [`WatcherStart::wait`] turns it into a [`Watcher`].
pub struct WatcherStart {
    watcher: Watcher,

    /// The directories of sources that were missing at once.
    issues: Vec<SourceIssue>,

    /// What the sources in the watched tree looked like when the start began.
    prints: HashMap<PathBuf, Print>,
}

impl WatcherStart {
    /// Report the sources saved since `earlier` too, not only those saved since the start began.
    pub fn since(mut self, earlier: &SourcePrints) -> Self {
        for (key, print) in &mut self.prints {
            if let Some(before) = earlier.0.get(key) {
                print.clone_from(before);
            }
        }

        self
    }

    /// Block until every watch is live, however long the system takes.
    ///
    /// Call it on a thread that may block, and never on an event loop. The issues name the
    /// directories of sources that could not be watched. [`Watcher::poll`] keeps trying those. A
    /// source saved since the start began is reported by the first poll.
    pub fn wait(mut self) -> Result<(Watcher, Vec<SourceIssue>), WatchError> {
        let watcher = &mut self.watcher;

        while let Some(sent) = watcher.sent.front() {
            let first = sent.action.clone();
            let done = match watcher.backend.done.recv_timeout(SLOW_AFTER) {
                Ok(done) => done,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    watcher.warn_when_slow(Instant::now());
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(WatchError::Init(thread_ended()));
                }
            };

            match (first, done) {
                (Action::Create, Err(error)) => return Err(WatchError::Init(error)),
                (Action::WatchTree(path), Err(source)) => {
                    return Err(WatchError::WatchPath { path, source });
                }
                (_, done) => self.issues.extend(watcher.land(done)),
            }
        }

        watcher.report_changed_since(&self.prints);

        Ok((self.watcher, self.issues))
    }
}

fn thread_ended() -> notify::Error {
    notify::Error::generic("the thread that sets up the file watches ended")
}

/// File system watcher that monitors for changes.
///
/// No method waits for the backend. A change of the watches is asked for, and
/// [`Watcher::poll`] takes in how it went.
pub struct Watcher {
    backend: Backend,

    /// What a new backend delivers its events through.
    deliveries: mpsc::Sender<Delivery>,
    receiver: mpsc::Receiver<Delivery>,
    sender: broadcast::Sender<Vec<FileEvent>>,
    config: WatcherConfig,
    batch: EventBatch,

    /// The pattern sets, and the directories watched recursively.
    rule: Rule,

    /// The names of the files that the patterns select.
    known: KnownFiles,

    /// What the next [`Watcher::take_changes`] reports.
    changes: TreeChanges,

    /// The commands the backend has not answered yet, oldest first. It answers them in order.
    sent: VecDeque<Sent>,

    /// How many commands were sent, and how many of them were answered.
    sent_count: u64,
    done_count: u64,

    /// Whether the log said that the backend is slow, since `sent` was last empty.
    slow_since: Option<Instant>,

    /// Set while the backend watches nothing.
    outage: Option<Outage>,

    /// Whether the backend's thread ended, so that only a new one can watch anything.
    is_backend_gone: bool,

    /// Directories watched only for the sources that sit directly in them, once each watch is live.
    source_dirs: HashSet<PathBuf>,

    /// The directories of [`Self::source_dirs`], and the ones whose watch was asked for.
    requested_dirs: HashSet<PathBuf>,

    /// What the sources looked like in each directory they need that has no live watch, as of when
    /// that was first so. A save made meanwhile sends no event, and is found by comparing.
    unseen: HashMap<PathBuf, HashMap<PathBuf, Print>>,

    /// The directory that was last seen at each path the sources need watched. One that is missing
    /// has no entry.
    dir_ids: HashMap<PathBuf, DirId>,

    /// Watched directories that an event says were deleted or moved. A new directory can get the
    /// inode of a deleted one, so its [`DirId`] alone cannot tell.
    ended_dirs: HashSet<PathBuf>,

    /// Directories the sources need that could not be watched, so that each is logged once.
    unwatched_dirs: HashSet<PathBuf>,

    dirs_checked_at: Instant,

    /// Registered sources, by their link key.
    sources: HashMap<PathBuf, Source>,

    /// The last look at each source, by its link key.
    looks: HashMap<PathBuf, Look>,

    /// Every key, under its folded form, so that an event finds the keys it could name.
    by_fold: HashMap<OsString, Vec<SourceName>>,

    /// The last component of every key, folded. An event whose file name is not here names no
    /// source, so it never needs its path normalized to find out.
    names: HashSet<OsString>,

    /// The name each key's file was last seen under, where that is not the key itself. A deleted
    /// file has no inode left to compare, so its event is matched against this.
    seen_as: HashMap<PathBuf, PathBuf>,

    /// The sources whose file may have appeared since [`Watcher::take_appeared`] was last called.
    appeared: HashSet<PathBuf>,
}

/// One key of a source: the source path itself, a link it leads through, or its target.
#[derive(Debug, Clone)]
struct SourceName {
    path: PathBuf,
    source: PathBuf,
}

impl Watcher {
    /// Start watching the root of `config` with everything under it, and `sources` as
    /// [`Watcher::set_sources`] does.
    ///
    /// This asks for the watches and returns at once. Nothing can be polled before
    /// [`WatcherStart::wait`] says that they are live.
    pub fn start(config: WatcherConfig, sources: &[PathBuf]) -> Result<WatcherStart, WatchError> {
        let root = Root::new(&config.root);
        let mut watcher = Self::spawn(config)?;
        watcher.send(Action::WatchTree(root.reported.clone()));
        watcher.rule.roots.push(root);

        let issues = watcher.set_sources(sources);
        let prints = watcher
            .sources
            .keys()
            .map(|key| (key.clone(), Print::of(key)))
            .collect();

        Ok(WatcherStart {
            watcher,
            issues,
            prints,
        })
    }

    fn spawn(config: WatcherConfig) -> Result<Self, WatchError> {
        let (deliveries, receiver) = mpsc::channel();
        let backend = Backend::spawn(deliveries.clone())
            .map_err(|error| WatchError::Init(notify::Error::io(error)))?;
        let (broadcast_tx, _) = broadcast::channel(16);

        let mut watcher = Self {
            backend,
            deliveries,
            receiver,
            sender: broadcast_tx,
            config,
            batch: EventBatch::new(),
            rule: Rule::default(),
            known: KnownFiles::default(),
            changes: TreeChanges::default(),
            sent: VecDeque::new(),
            sent_count: 0,
            done_count: 0,
            slow_since: None,
            outage: None,
            is_backend_gone: false,
            source_dirs: HashSet::new(),
            requested_dirs: HashSet::new(),
            unseen: HashMap::new(),
            dir_ids: HashMap::new(),
            ended_dirs: HashSet::new(),
            unwatched_dirs: HashSet::new(),
            dirs_checked_at: Instant::now(),
            sources: HashMap::new(),
            looks: HashMap::new(),
            by_fold: HashMap::new(),
            names: HashSet::new(),
            seen_as: HashMap::new(),
            appeared: HashSet::new(),
        };
        watcher.expect(Action::Create);

        Ok(watcher)
    }

    /// Note that the backend owes an answer for `action`.
    fn expect(&mut self, action: Action) {
        self.sent_count += 1;
        self.sent.push_back(Sent {
            action,
            at: Instant::now(),
            since: SystemTime::now(),
        });
    }

    fn send(&mut self, action: Action) {
        let command = match &action {
            Action::Create => return,
            Action::WatchTree(dir) => Command::WatchTree(dir.clone()),
            Action::WatchDir(dir) => Command::WatchDir(dir.clone()),
            Action::Unwatch(dir) => Command::Unwatch(dir.clone()),
            Action::Restore(dirs) => Command::Restore {
                trees: self.trees(),
                dirs: dirs.clone(),
            },
            Action::List(dirs) => Command::List {
                dirs: dirs.clone(),
                rule: self.rule.clone(),
            },
        };

        self.expect(action);
        self.backend.send(command);
    }

    fn trees(&self) -> Vec<PathBuf> {
        self.rule
            .roots
            .iter()
            .map(|root| root.reported.clone())
            .collect()
    }

    /// Names every change of the watches asked for so far, or nothing when all of them are done.
    pub fn ticket(&self) -> Option<WatchTicket> {
        (!self.sent.is_empty()).then_some(WatchTicket(self.sent_count))
    }

    /// Whether the backend has done, or failed to do, everything `ticket` names.
    pub fn is_done(&self, ticket: WatchTicket) -> bool {
        self.done_count >= ticket.0
    }

    /// The changes of the watches that the backend has not finished as of `now`, oldest first.
    pub fn pending(&self, now: Instant) -> Vec<PendingWatch> {
        let mut pending: Vec<PendingWatch> = Vec::new();

        for sent in &self.sent {
            let (dirs, is_ending) = match &sent.action {
                Action::Create | Action::List(_) => (Vec::new(), false),
                Action::Unwatch(dir) => (vec![dir.clone()], true),
                Action::WatchTree(dir) | Action::WatchDir(dir) => (vec![dir.clone()], false),
                Action::Restore(_) => (self.trees(), false),
            };

            for dir in dirs {
                // What was asked for last is what the directory waits for.
                if let Some(known) = pending.iter_mut().find(|known| known.dir == dir) {
                    known.is_ending = is_ending;
                    continue;
                }

                pending.push(PendingWatch {
                    dir,
                    is_ending,
                    age: now.saturating_duration_since(sent.at),
                    since: sent.since,
                });
            }
        }

        pending
    }

    /// Why nothing is watched at all, while that is so. [`Watcher::poll`] keeps trying to set
    /// everything up again.
    pub fn outage(&self) -> Option<&str> {
        self.outage.as_ref().map(|outage| outage.error.as_str())
    }

    /// Take in what the backend has finished. [`Watcher::poll`] does it too.
    pub fn take_results(&mut self) {
        while !self.is_backend_gone {
            match self.backend.done.try_recv() {
                Ok(done) => {
                    for issue in self.land(done) {
                        issue.warn();
                    }
                }
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.abandon_backend();
                    self.lose(&thread_ended());
                }
            }
        }
    }

    /// Expect no more answers from a backend whose thread ended.
    fn abandon_backend(&mut self) {
        self.is_backend_gone = true;
        self.done_count = self.sent_count;
        self.sent.clear();
    }

    /// Take in the answer to the oldest command. Returns the directories that could not be watched
    /// and were not already known to be.
    fn land(&mut self, done: Done) -> Vec<SourceIssue> {
        let Some(sent) = self.sent.pop_front() else {
            return Vec::new();
        };
        self.done_count += 1;

        // A command that succeeds started the stream, with every watch that notify holds. A restore
        // then only has to confirm them.
        if let (Ok(_), Some(outage)) = (&done, self.outage.as_mut()) {
            if !matches!(sent.action, Action::List(_)) {
                outage.retry_at = Instant::now();
            }
        }

        let mut issues = Vec::new();
        match (sent.action, done) {
            (Action::Create | Action::WatchTree(_), Ok(_)) | (Action::List(_), _) => {}
            (Action::Create, Err(error)) => {
                self.abandon_backend();
                self.lose(&error);
            }
            (Action::WatchTree(_), Err(error)) => self.lose(&error),
            (Action::WatchDir(dir), Ok(_)) => {
                if self.is_current(&dir) {
                    self.go_live(dir);
                }
            }
            (Action::WatchDir(dir), Err(error)) => {
                if stops_everything(&error) {
                    self.lose(&error);
                } else if self.is_current(&dir) {
                    issues.extend(self.leave_unwatched(dir, error));
                }
            }
            (Action::Unwatch(_), Ok(_)) => {}
            (Action::Unwatch(dir), Err(error)) => {
                if stops_everything(&error) {
                    self.lose(&error);
                } else if matches!(error.kind, ErrorKind::WatchNotFound) {
                    // The system ends the watch of a directory that is deleted by itself.
                    tracing::debug!(dir = %dir.display(), "the file watch had already ended");
                } else {
                    tracing::warn!(
                        dir = %dir.display(),
                        %error,
                        "cannot end the file watch of a directory that is no longer needed"
                    );
                }
            }
            (Action::Restore(dirs), Ok(unwatched)) => {
                issues.extend(self.recover(dirs, unwatched));
            }
            (Action::Restore(_), Err(error)) => self.lose(&error),
        }

        if self.sent.is_empty() {
            if let Some(since) = self.slow_since.take() {
                tracing::info!(
                    took = %seconds(since.elapsed()),
                    "the system has finished setting up the file watches"
                );
            }
        }

        issues
    }

    /// Whether the last command about `dir` is the one that was just answered. A later one undoes
    /// or repeats it.
    fn is_current(&self, dir: &Path) -> bool {
        self.requested_dirs.contains(dir) && !self.sent.iter().any(|sent| sent.action.is_about(dir))
    }

    fn go_live(&mut self, dir: PathBuf) {
        self.unwatched_dirs.remove(&dir);

        if let Some(prints) = self.unseen.remove(&dir) {
            self.report_changed_since(&prints);
        }
        if self.source_dirs.insert(dir) {
            // A source may have appeared before its directory was watched, and FSEvents
            // restarts its stream for a new watch.
            self.note_change(Instant::now());
        }
    }

    /// Give up on a directory until the next look at it. Returns the issue unless it was known.
    fn leave_unwatched(&mut self, dir: PathBuf, source: notify::Error) -> Option<SourceIssue> {
        self.requested_dirs.remove(&dir);
        self.source_dirs.remove(&dir);

        self.unwatched_dirs
            .insert(dir.clone())
            .then(|| SourceIssue {
                error: WatchError::WatchPath {
                    path: dir.clone(),
                    source,
                },
                dir,
            })
    }

    /// Note that nothing is watched any more, and plan the next try.
    fn lose(&mut self, error: &notify::Error) {
        let now = Instant::now();
        let error = error.to_string();

        match &mut self.outage {
            Some(outage) => {
                outage.pause = (outage.pause * 2).min(RETRY_LAST);
                outage.retry_at = now + outage.pause;
                tracing::warn!(
                    %error,
                    retry_in = %seconds(outage.pause),
                    "the file watches could not be set up again"
                );
                outage.error = error;
            }
            None => {
                tracing::error!(
                    %error,
                    retry_in = %seconds(RETRY_FIRST),
                    "the system stopped watching files, so no save is noticed until it starts again"
                );
                self.outage = Some(Outage {
                    error,
                    began: now,
                    retry_at: now + RETRY_FIRST,
                    pause: RETRY_FIRST,
                    loses_events: false,
                });
            }
        }
    }

    /// Set everything up again once the pause after the last failure is over.
    fn retry_lost(&mut self, now: Instant) {
        let is_due = self
            .outage
            .as_ref()
            .is_some_and(|outage| now >= outage.retry_at);
        if !is_due || !self.sent.is_empty() {
            return;
        }

        if self.is_backend_gone {
            match Backend::spawn(self.deliveries.clone()) {
                Ok(backend) => {
                    self.backend = backend;
                    self.is_backend_gone = false;
                    self.expect(Action::Create);
                }
                Err(error) => return self.lose(&notify::Error::io(error)),
            }

            if let Some(outage) = &mut self.outage {
                outage.loses_events = true;
            }
        }

        self.send(Action::Restore(
            self.requested_dirs.iter().cloned().collect(),
        ));
    }

    fn recover(
        &mut self,
        dirs: Vec<PathBuf>,
        unwatched: Vec<(PathBuf, notify::Error)>,
    ) -> Vec<SourceIssue> {
        let mut unwatched: HashMap<PathBuf, notify::Error> = unwatched.into_iter().collect();
        let mut issues = Vec::new();

        for dir in dirs {
            if !self.is_current(&dir) {
                continue;
            }

            match unwatched.remove(&dir) {
                Some(error) => issues.extend(self.leave_unwatched(dir, error)),
                None => self.go_live(dir),
            }
        }

        if let Some(outage) = self.outage.take() {
            let now = Instant::now();
            self.note_change(now);
            if outage.loses_events {
                self.changes.lost_events = Some(now);
            }
            tracing::info!(
                after = %seconds(outage.began.elapsed()),
                "the system watches files again"
            );
        }

        issues
    }

    /// Say once per wait that the backend is slow.
    fn warn_when_slow(&mut self, now: Instant) {
        let Some(oldest) = self.sent.front() else {
            return;
        };
        let waited = now.saturating_duration_since(oldest.at);
        let is_list = matches!(oldest.action, Action::List(_));
        if self.slow_since.is_some() || waited < SLOW_AFTER || is_list {
            return;
        }

        self.slow_since = Some(oldest.at);
        let dirs: Vec<String> = self
            .pending(now)
            .iter()
            .map(|pending| pending.dir.display().to_string())
            .collect();
        tracing::warn!(
            dirs = %dirs.join(", "),
            waited = %seconds(waited),
            "the system is slow to set up a file watch, so saves may be noticed late"
        );
    }

    /// Replace the pattern sets that select files under the watched trees.
    pub fn set_patterns(&mut self, sets: Vec<PatternSet>) {
        self.rule.sets = sets.into();
    }

    /// Replace the debounce duration. It also applies to a batch that is already waiting, from the
    /// batch's first event on.
    pub fn set_debounce(&mut self, debounce: Duration) {
        self.config.debounce = debounce;
    }

    /// Take what happened to the watched files, as of the events [`Watcher::poll`] has read.
    pub fn take_changes(&mut self) -> TreeChanges {
        std::mem::take(&mut self.changes)
    }

    /// The plan of a walk that begins now, whose files go to [`Watcher::remember`].
    pub fn begin_walk(&mut self) -> WalkPlan {
        self.known.begin_walk();

        self.walk_plan()
    }

    /// Take the files that the walk of the last [`Watcher::begin_walk`] found.
    ///
    /// When a directory is moved away, the ones in it are reported as deleted. A directory that is
    /// moved before the first walk ends takes its files along unseen.
    pub fn remember(&mut self, files: WalkedFiles) {
        self.known.replace(files);
    }

    /// What a count of the watched files needs, as of now.
    pub fn walk_plan(&self) -> WalkPlan {
        WalkPlan {
            rule: self.rule.clone(),
            sources: self.sources.values().cloned().collect(),
            source_dirs: self.source_dirs.clone(),
        }
    }

    /// Replace the set of source paths the watcher reports regardless of group patterns.
    ///
    /// A source inside a recursively watched directory needs no watch of its own. Any other
    /// source is watched through its parent directory, non-recursively, and filtered by path. That
    /// survives an editor's write-and-rename, and it sees a file that does not exist yet. A source
    /// that is a symlink also registers its target and every link on the way there. The parent of
    /// each is watched the same way when it lies outside the watched trees.
    ///
    /// The filter changes at once, so every event read from here on is judged by the new sources.
    /// The watches follow. See [`Watcher::ticket`] for when they are live. A source saved before its
    /// watch is live is reported once it is.
    ///
    /// Returns the directories that are missing. [`Watcher::poll`] keeps looking for them, and logs
    /// any other directory that turns out not to be watchable.
    pub fn set_sources(&mut self, paths: &[PathBuf]) -> Vec<SourceIssue> {
        self.sources.clear();

        for path in paths {
            let key = source_key(path);

            self.sources.insert(key.clone(), Source::new(key));
        }

        self.looks = self
            .sources
            .keys()
            .map(|key| (key.clone(), Look::at(key)))
            .collect();

        self.reindex();
        self.sync_source_dirs()
    }

    /// [`Watcher::set_sources`], which also reports each new source that was saved since `earlier`.
    ///
    /// A source that was registered already is left out, since its events told of every save.
    pub fn set_sources_since(
        &mut self,
        paths: &[PathBuf],
        earlier: &SourcePrints,
    ) -> Vec<SourceIssue> {
        let known: HashSet<PathBuf> = self.sources.keys().cloned().collect();
        let issues = self.set_sources(paths);

        let mut prints = earlier.0.clone();
        prints.retain(|key, _| !known.contains(key));
        self.report_changed_since(&prints);

        issues
    }

    fn reindex(&mut self) {
        self.by_fold.clear();
        self.names.clear();
        let mut keys = HashSet::new();

        for source in self.sources.values() {
            for key in source.keys() {
                if let Some(name) = key.file_name() {
                    self.names.insert(spelling::fold(name));
                }

                let named = self
                    .by_fold
                    .entry(spelling::fold(key.as_os_str()))
                    .or_default();
                named.push(SourceName {
                    path: key.clone(),
                    source: source.key.clone(),
                });

                keys.insert(key.clone());
            }
        }

        self.seen_as.retain(|key, _| keys.contains(key));

        // A missing file keeps the name it had, since the event of its delete may be unread.
        for key in keys {
            if let Some(actual) = spelling::on_disk(&key) {
                self.seen_as.insert(key, actual);
            } else if key.exists() {
                self.seen_as.remove(&key);
            }
        }
    }

    /// The sources whose file may have appeared since the last call, each by its [`source_key`].
    pub fn take_appeared(&mut self) -> HashSet<PathBuf> {
        std::mem::take(&mut self.appeared)
    }

    /// The directories outside the watched trees that the registered sources need watched.
    fn wanted_dirs(&self) -> HashSet<PathBuf> {
        self.sources
            .values()
            .flat_map(Source::dirs)
            .filter(|parent| !self.rule.under_a_root(parent))
            .map(Path::to_path_buf)
            .collect()
    }

    /// Make the non-recursive watches match what the registered sources need.
    fn sync_source_dirs(&mut self) -> Vec<SourceIssue> {
        let wanted = self.wanted_dirs();
        self.dir_ids.retain(|dir, _| wanted.contains(dir));
        self.ended_dirs.retain(|dir| wanted.contains(dir));
        self.unwatched_dirs.retain(|dir| wanted.contains(dir));

        let stale: Vec<PathBuf> = self.requested_dirs.difference(&wanted).cloned().collect();
        for dir in stale {
            self.stop_watching(dir);
            self.note_change(Instant::now());
        }

        self.remember_unseen(&wanted);

        let mut issues = Vec::new();
        let missing: Vec<PathBuf> = wanted.difference(&self.requested_dirs).cloned().collect();

        for dir in missing {
            // Read before the watch is made, so that a directory swapped in between is noticed.
            //
            // A missing one is not handed to the backend. FSEvents would restart its stream for it.
            match dir_id(&dir) {
                Some(id) => {
                    self.dir_ids.insert(dir.clone(), id);
                    self.requested_dirs.insert(dir.clone());
                    self.send(Action::WatchDir(dir));
                }
                None => {
                    self.unwatched_dirs.insert(dir.clone());
                    issues.push(SourceIssue {
                        error: WatchError::WatchPath {
                            path: dir.clone(),
                            source: notify::Error::path_not_found(),
                        },
                        dir,
                    });
                }
            }
        }

        issues
    }

    fn stop_watching(&mut self, dir: PathBuf) {
        self.requested_dirs.remove(&dir);
        self.source_dirs.remove(&dir);
        self.send(Action::Unwatch(dir));
    }

    /// Take the print of each source in a wanted directory without a live watch, unless there is
    /// one from an earlier moment.
    fn remember_unseen(&mut self, wanted: &HashSet<PathBuf>) {
        self.unseen
            .retain(|dir, _| wanted.contains(dir) && !self.source_dirs.contains(dir));

        for source in self.sources.values() {
            for dir in source.dirs() {
                if !wanted.contains(dir) || self.source_dirs.contains(dir) {
                    continue;
                }

                self.unseen
                    .entry(dir.to_path_buf())
                    .or_default()
                    .entry(source.key.clone())
                    .or_insert_with(|| Print::of(&source.key));
            }
        }
    }

    /// Watch each source directory that was replaced or has appeared, and report its sources.
    ///
    /// No event tells of a directory that appears, or of one that moves because a directory above
    /// it did, so the paths are looked at. In a watched tree the event of a moved directory names
    /// only the directory, and nothing tells of a change behind a link.
    fn check_source_dirs(&mut self) {
        if self.ended_dirs.is_empty() && self.dirs_checked_at.elapsed() < DIR_CHECK_CADENCE {
            return;
        }
        self.dirs_checked_at = Instant::now();

        let ended = std::mem::take(&mut self.ended_dirs);
        let mut present_before = HashMap::new();
        let mut retry = false;

        for dir in self.wanted_dirs() {
            let seen = dir_id(&dir);
            let known = self.dir_ids.get(&dir).copied();

            if seen == known && !ended.contains(&dir) {
                retry |= seen.is_some() && !self.requested_dirs.contains(&dir);
                continue;
            }

            if !WATCH_STAYS_ON_PATH && self.requested_dirs.contains(&dir) {
                self.stop_watching(dir.clone());
            }

            // The sources are reported below, so only a later save is news.
            self.unseen.remove(&dir);

            match seen {
                Some(id) => self.dir_ids.insert(dir.clone(), id),
                None => self.dir_ids.remove(&dir),
            };
            self.note_change(Instant::now());
            present_before.insert(dir, known.is_some());
        }

        let moved = self.take_moved();
        if present_before.is_empty() && moved.is_empty() && !retry {
            return;
        }

        if !moved.is_empty() {
            self.note_change(Instant::now());
        }
        self.resync_targets();
        self.report_sources_in(&present_before);

        // Events may have told of these already, so only a file that differs is news.
        self.report_changed_since(&moved);
    }

    /// Look at every source again. Returns the ones whose place changed, with their earlier print.
    fn take_moved(&mut self) -> HashMap<PathBuf, Print> {
        let mut moved = HashMap::new();

        for (key, last) in &mut self.looks {
            let now = Look::at(key);

            if now.place != last.place {
                let before = std::mem::replace(last, now);
                moved.insert(key.clone(), before.print);
            }
        }

        moved
    }

    /// Report each source in `dirs` as created when it is there now, since a save made before the
    /// watch sent no event.
    ///
    /// One that is not there is reported as deleted, but only when its directory was there before,
    /// as the value in `dirs` says.
    fn report_sources_in(&mut self, dirs: &HashMap<PathBuf, bool>) {
        for source in self.sources.values() {
            let mut held_by = source.dirs().filter_map(|dir| dirs.get(dir)).peekable();

            if held_by.peek().is_none() {
                continue;
            }

            let kind = if source.key.exists() {
                FileEventKind::Created
            } else if held_by.any(|was_present| *was_present) {
                FileEventKind::Deleted
            } else {
                continue;
            };

            report(&mut self.batch, &mut self.appeared, &source.key, kind);
        }
    }

    /// Report each source that no longer looks as it did in `prints`, since no event told of it.
    fn report_changed_since(&mut self, prints: &HashMap<PathBuf, Print>) {
        for (key, before) in prints {
            if !self.sources.contains_key(key) {
                continue;
            }

            let now = Print::of(key);
            if now == *before {
                continue;
            }

            let kind = if now.file.is_some() {
                FileEventKind::Created
            } else {
                FileEventKind::Deleted
            };
            report(&mut self.batch, &mut self.appeared, key, kind);
        }
    }

    fn note_change(&mut self, at: Instant) {
        self.changes.changed = self.changes.changed.max(Some(at));
    }

    /// The sources that `path`, in normal form, names by any key.
    ///
    /// A key that is not `path` itself names it when the file system says both are one file, or
    /// when its file was last seen under `path`.
    fn sources_for(&mut self, path: &Path) -> Vec<PathBuf> {
        let Some(named) = self.by_fold.get(&spelling::fold(path.as_os_str())) else {
            return Vec::new();
        };

        let mut file = None;
        let mut sources: Vec<PathBuf> = Vec::new();

        for name in named {
            let is_named = if name.path == path {
                self.seen_as.remove(&name.path);
                true
            } else if self
                .seen_as
                .get(&name.path)
                .is_some_and(|seen| seen == path)
            {
                true
            } else {
                let file = *file.get_or_insert_with(|| spelling::entry_id(path));
                let is_one = file.is_some() && spelling::entry_id(&name.path) == file;
                if is_one {
                    self.seen_as.insert(name.path.clone(), path.to_path_buf());
                }

                is_one
            };

            if is_named && !sources.contains(&name.source) {
                sources.push(name.source.clone());
            }
        }

        sources
    }

    /// Subscribe to file events.
    pub fn subscribe(&self) -> broadcast::Receiver<Vec<FileEvent>> {
        self.sender.subscribe()
    }

    /// Process pending events and return batched events if ready.
    ///
    /// An event passes when it names a registered source, or when a pattern set selects a path under
    /// a recursively watched directory. A source is never subject to the patterns.
    ///
    /// What the events say about the set of watched files is kept for [`Watcher::take_changes`],
    /// whether or not they pass.
    ///
    /// The files of a directory that has just arrived come with a later call, once they are listed.
    ///
    /// A source directory that was replaced or has appeared since the last look is watched here.
    ///
    /// What the backend finished is taken in as well, and lost watches are set up again when their
    /// pause is over.
    pub fn poll(&mut self) -> Option<Vec<FileEvent>> {
        self.poll_at(Instant::now())
    }

    fn poll_at(&mut self, now: Instant) -> Option<Vec<FileEvent>> {
        self.take_results();
        self.warn_when_slow(now);
        self.retry_lost(now);

        let mut resync = false;
        let mut new_dirs: Vec<NewDir> = Vec::new();
        let mut parents: HashMap<PathBuf, PathBuf> = HashMap::new();

        // Made up for the files of a directory that was moved away, which have none of their own.
        let mut left: VecDeque<Delivery> = VecDeque::new();

        while let Some((at, result)) = left.pop_front().or_else(|| self.receiver.try_recv().ok()) {
            let event = match result {
                Ok(event) => event,
                Err(error) => {
                    // One directory that cannot be watched does not stop the rest of the tree.
                    tracing::warn!(%error, "part of a watched tree is not watched");
                    continue;
                }
            };

            if event.need_rescan() {
                self.changes.lost_events = self.changes.lost_events.max(Some(at));
                continue;
            }

            let kind = match event.kind {
                EventKind::Create(_) => FileEventKind::Created,
                EventKind::Modify(_) => FileEventKind::Modified,
                EventKind::Remove(_) => FileEventKind::Deleted,
                _ => continue,
            };
            let is_structural = matches!(
                event.kind,
                EventKind::Create(_)
                    | EventKind::Remove(_)
                    | EventKind::Modify(ModifyKind::Name(_))
            );

            for path in event.paths {
                // A renamed source directory is reported as itself on Linux.
                if is_structural
                    && (self
                        .rule
                        .roots
                        .iter()
                        .any(|root| path.starts_with(&root.reported))
                        || self.requested_dirs.contains(&path))
                {
                    self.note_change(at);
                }

                let is_ended = matches!(
                    event.kind,
                    EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
                );
                if !WATCH_STAYS_ON_PATH && is_ended && self.requested_dirs.contains(&path) {
                    self.ended_dirs.insert(path.clone());
                }

                if matches!(event.kind, EventKind::Modify(ModifyKind::Name(_))) {
                    left.extend(self.known.gone_from(&path).into_iter().map(|file| {
                        let gone = EventKind::Remove(RemoveKind::File);

                        (at, Ok(notify::Event::new(gone).add_path(file)))
                    }));
                }

                if is_structural {
                    let dir = self.new_dir(event.kind, &path);
                    new_dirs.extend(dir.filter(|dir| !new_dirs.contains(dir)));
                }

                let by_pattern = self.rule.matches(&path);
                let could_be_source = path
                    .file_name()
                    .is_some_and(|name| self.names.contains(&spelling::fold(name)));

                // Normalizing costs syscalls, so a path that no source and no pattern can match
                // is dropped before it.
                if !by_pattern && !could_be_source {
                    continue;
                }

                let normal = normalize_cached(&path, &mut parents);
                let sources = if could_be_source {
                    self.sources_for(&normal)
                } else {
                    Vec::new()
                };

                // An event on a source's own path, under any spelling, can move its other keys.
                let own = |source: &Source| {
                    spelling::fold(source.real.as_os_str()) == spelling::fold(normal.as_os_str())
                };
                if sources
                    .iter()
                    .any(|key| self.sources.get(key).is_some_and(own))
                {
                    resync = true;
                }

                // A target can itself be made as a link, which moves the end of the chain one further.
                if is_structural && !sources.is_empty() {
                    resync = true;
                    self.appeared.extend(sources.iter().cloned());
                    self.note_change(at);
                }

                let by_pattern = by_pattern && self.rule.admits(&normal);
                if by_pattern {
                    self.known.note(&path);
                }

                if sources.is_empty() {
                    if by_pattern {
                        self.batch.add(FileEvent {
                            path,
                            kind,
                            source: None,
                        });
                    }
                    continue;
                }

                for source in sources {
                    if let Some(look) = self.looks.get_mut(&source) {
                        look.print = Print::of(&source);
                    }

                    self.batch.add(FileEvent {
                        path: path.clone(),
                        kind,
                        source: Some(source),
                    });
                }
            }
        }

        if !new_dirs.is_empty() && !self.is_backend_gone {
            self.send(Action::List(new_dirs));
        }
        if resync {
            self.resync_targets();
        }
        self.check_source_dirs();

        if !self.batch.is_empty() && self.batch.is_ready(self.config.debounce) {
            let events = self.batch.drain();
            let _ = self.sender.send(events.clone());
            Some(events)
        } else {
            None
        }
    }

    /// The directory at `path` when it has just arrived with files that no event tells of, and a
    /// group could match one.
    fn new_dir(&self, kind: EventKind, path: &Path) -> Option<NewDir> {
        let is_moved = matches!(kind, EventKind::Modify(ModifyKind::Name(_)));
        let is_told = matches!(kind, EventKind::Create(_)) && REPORTS_FILES_OF_NEW_DIRS;

        if is_told || matches!(kind, EventKind::Remove(_)) || !self.rule.could_match_under(path) {
            return None;
        }

        // The old name of a moved directory has nothing left behind it.
        std::fs::symlink_metadata(path)
            .is_ok_and(|meta| meta.is_dir())
            .then(|| NewDir {
                path: path.to_path_buf(),
                is_moved,
            })
    }

    /// Follow the links of every source again after an event on a link or a change of a directory.
    ///
    /// A link can be created, deleted, or repointed, and a directory can come back as a link, so the
    /// other keys follow.
    fn resync_targets(&mut self) {
        for source in self.sources.values_mut() {
            *source = Source::new(source.key.clone());
        }

        self.reindex();
        let logged = self.unwatched_dirs.clone();

        for issue in self.sync_source_dirs() {
            if !logged.contains(&issue.dir) {
                issue.warn();
            }
        }
    }
}

#[cfg(test)]
impl Watcher {
    /// A watcher of nothing yet.
    pub(crate) fn new(config: WatcherConfig) -> Result<Self, WatchError> {
        let mut watcher = Self::spawn(config)?;
        watcher.settle();

        Ok(watcher)
    }

    /// Watch a directory and everything under it, and wait until the watch is live.
    pub(crate) fn watch(&mut self, path: &Path) -> Result<(), WatchError> {
        let root = Root::new(path);
        self.send(Action::WatchTree(root.reported.clone()));
        if !self.rule.roots.contains(&root) {
            self.rule.roots.push(root);
        }
        self.settle();
        assert_eq!(self.outage(), None);

        Ok(())
    }

    /// Wait until the backend has done everything it was asked for.
    pub(crate) fn settle(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(30);

        while self.ticket().is_some() {
            assert!(Instant::now() < deadline, "still {:?}", self.sent);
            std::thread::sleep(Duration::from_millis(1));
            self.take_results();
        }
    }
}

fn report(
    batch: &mut EventBatch,
    appeared: &mut HashSet<PathBuf>,
    source: &Path,
    kind: FileEventKind,
) {
    if kind == FileEventKind::Created {
        appeared.insert(source.to_path_buf());
    }

    batch.add(FileEvent {
        path: source.to_path_buf(),
        kind,
        source: Some(source.to_path_buf()),
    });
}

/// A duration for a log line, in seconds with one decimal.
fn seconds(duration: Duration) -> String {
    format!("{:.1}s", duration.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Call, Gate};
    use crate::{volume, PatternSet};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicBool;
    use std::time::Instant;

    fn watcher() -> Watcher {
        Watcher::new(WatcherConfig {
            debounce: Duration::from_millis(30),
            ..Default::default()
        })
        .unwrap()
    }

    /// Poll until some batch satisfies `found`, or fail after a generous wait. The failure names the
    /// line of the caller, since one test can wait more than once.
    #[track_caller]
    fn wait_for(
        watcher: &mut Watcher,
        patterns: &PatternSet,
        mut found: impl FnMut(&[FileEvent]) -> bool,
    ) {
        watcher.set_patterns(vec![patterns.clone()]);

        let deadline = Instant::now() + Duration::from_secs(15);
        let mut others = Vec::new();

        while Instant::now() < deadline {
            if let Some(events) = watcher.poll() {
                if found(&events) {
                    return;
                }
                others.extend(events);
            }

            std::thread::sleep(Duration::from_millis(25));
        }

        let changes = watcher.take_changes();
        panic!("the expected event never arrived, only {others:?} with {changes:?}");
    }

    fn drain(watcher: &mut Watcher, patterns: &PatternSet) {
        watcher.set_patterns(vec![patterns.clone()]);

        let quiet_until = Instant::now() + Duration::from_millis(700);

        while Instant::now() < quiet_until {
            watcher.poll();
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn all_files() -> PatternSet {
        PatternSet::new(
            &["**/*".to_string()],
            &["**/.*".to_string()],
            Path::new("/"),
        )
        .unwrap()
    }

    /// Makes the [`UNREADABLE`] directories of a path readable again, so that its temp dir can be
    /// removed.
    struct Unlock(PathBuf);

    impl Drop for Unlock {
        fn drop(&mut self) {
            for name in UNREADABLE {
                let open = std::fs::Permissions::from_mode(0o755);
                let _ = std::fs::set_permissions(self.0.join(name), open);
            }
        }
    }

    const READABLE: [&str; 6] = ["a", "b", "c", "x", "y", "z"];

    /// One is made before the readable directories and one after. A walk that lists a directory in
    /// either order then meets one of them before a readable directory.
    const UNREADABLE: [&str; 2] = ["locked-first", "locked-last"];

    /// Fill `dir` with the [`READABLE`] and the [`UNREADABLE`] directories.
    fn dirs_beside_unreadable_ones(dir: &Path) {
        let [first, last] = UNREADABLE;
        for name in [first].iter().chain(&READABLE).chain(&[last]) {
            std::fs::create_dir_all(dir.join(name).join("deep")).unwrap();
        }

        for name in UNREADABLE {
            let closed = std::fs::Permissions::from_mode(0o000);
            std::fs::set_permissions(dir.join(name), closed).unwrap();
        }
    }

    /// Save a file two levels down in each readable directory, and fail unless every save fires.
    fn assert_every_readable_directory_fires(watcher: &mut Watcher, dir: &Path) {
        let mut silent: HashSet<PathBuf> = READABLE
            .iter()
            .map(|name| dir.join(name).join("deep/file.txt"))
            .collect();
        for file in &silent {
            std::fs::write(file, "x").unwrap();
        }

        let deadline = Instant::now() + Duration::from_secs(10);
        while !silent.is_empty() && Instant::now() < deadline {
            for event in watcher.poll().into_iter().flatten() {
                silent.remove(&event.path);
            }
            std::thread::sleep(Duration::from_millis(25));
        }

        assert!(silent.is_empty(), "saves that fired nothing: {silent:?}");
    }

    /// Catches a waiting batch that keeps the deadline of the old duration.
    #[test]
    fn a_new_debounce_applies_to_a_batch_that_waits() {
        let mut watcher = watcher();
        watcher.set_debounce(Duration::from_secs(3600));
        watcher.batch.add(FileEvent {
            path: PathBuf::from("saved.txt"),
            kind: FileEventKind::Modified,
            source: None,
        });
        assert!(watcher.poll().is_none());

        watcher.set_debounce(Duration::ZERO);

        assert_eq!(watcher.poll().map(|events| events.len()), Some(1));
    }

    /// Catches one unreadable directory that fails the watch of the whole tree.
    #[test]
    fn an_unreadable_directory_does_not_stop_the_watch_of_the_others() {
        let tree = tempfile::tempdir().unwrap();
        let root = tree.path().canonicalize().unwrap();
        dirs_beside_unreadable_ones(&root);
        let _unlock = Unlock(root.clone());

        let patterns = PatternSet::new(&["**/*.txt".to_string()], &[], &root).unwrap();
        let mut watcher = watcher();
        watcher.watch(&root).unwrap();
        drain(&mut watcher, &patterns);

        assert_every_readable_directory_fires(&mut watcher, &root);
    }

    /// Catches a tree moved in later whose watch ends at an unreadable directory it holds.
    #[test]
    fn a_tree_moved_in_is_watched_around_its_unreadable_directories() {
        let tree = tempfile::tempdir().unwrap();
        let base = tree.path().canonicalize().unwrap();
        let root = base.join("root");
        std::fs::create_dir(&root).unwrap();
        dirs_beside_unreadable_ones(&base.join("tree"));

        let patterns = PatternSet::new(&["**/*.txt".to_string()], &[], &root).unwrap();
        let mut watcher = watcher();
        watcher.watch(&root).unwrap();
        drain(&mut watcher, &patterns);

        let moved = root.join("tree");
        std::fs::rename(base.join("tree"), &moved).unwrap();
        let _unlock = Unlock(moved.clone());
        drain(&mut watcher, &patterns);

        assert_every_readable_directory_fires(&mut watcher, &moved);
    }

    /// Catches files that send no event of their own, since they arrive with their directory. The
    /// system tells of a moved directory alone, and Linux watches a new one only after the fact.
    #[test]
    fn the_files_that_arrive_with_a_directory_fire() {
        for is_moved in [false, true] {
            let tree = tempfile::tempdir().unwrap();
            let root = tree.path().canonicalize().unwrap();
            let elsewhere = tempfile::tempdir().unwrap();
            let up = root.join("up");
            let made_at = if is_moved {
                elsewhere.path().join("up")
            } else {
                up.clone()
            };
            let patterns = PatternSet::new(&["**/*.env".to_string()], &[], &root).unwrap();
            let mut watcher = watcher();
            watcher.watch(&root).unwrap();
            drain(&mut watcher, &patterns);

            std::fs::create_dir_all(made_at.join("deep/er")).unwrap();
            for file in ["app.env", "notes.txt", "deep/er/app.env"] {
                std::fs::write(made_at.join(file), "A=1\n").unwrap();
            }
            if is_moved {
                std::fs::rename(&made_at, &up).unwrap();
            }

            let mut missing = HashSet::from([up.join("app.env"), up.join("deep/er/app.env")]);
            wait_for(&mut watcher, &patterns, |events| {
                for event in events {
                    assert!(event.path.ends_with("app.env"), "{event:?}");
                    missing.remove(&event.path);
                }
                missing.is_empty()
            });
        }
    }

    /// Catches a directory that takes its files along unseen. The system tells of the directory alone,
    /// and by then its files cannot be listed.
    #[test]
    fn the_files_that_leave_with_a_directory_fire() {
        for stays_in_tree in [false, true] {
            let tree = tempfile::tempdir().unwrap();
            let root = tree.path().canonicalize().unwrap();
            let elsewhere = tempfile::tempdir().unwrap();
            let up = root.join("src/up");
            std::fs::create_dir_all(up.join("deep/er")).unwrap();
            for file in ["app.env", "notes.txt", "deep/er/app.env"] {
                std::fs::write(up.join(file), "A=1\n").unwrap();
            }
            let patterns = PatternSet::new(&["src/**/*.env".to_string()], &[], &root).unwrap();
            let mut watcher = watcher();
            watcher.watch(&root).unwrap();
            drain(&mut watcher, &patterns);
            let (_, files) = watcher.begin_walk().walk(&AtomicBool::new(false)).unwrap();
            watcher.remember(files);

            let gone_to = if stays_in_tree {
                root.join("old")
            } else {
                elsewhere.path().join("up")
            };
            std::fs::rename(&up, gone_to).unwrap();

            let mut missing = HashSet::from([up.join("app.env"), up.join("deep/er/app.env")]);
            wait_for(&mut watcher, &patterns, |events| {
                for event in events {
                    assert!(event.path.ends_with("app.env"), "{event:?}");
                    missing.remove(&event.path);
                }
                missing.is_empty()
            });
        }
    }

    /// Catches a build or an install that has every directory it makes listed for nothing.
    #[test]
    fn a_directory_that_every_group_ignores_is_not_listed() {
        let tree = tempfile::tempdir().unwrap();
        let root = tree.path().canonicalize().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let mut watcher = watcher();
        watcher.watch(&root).unwrap();
        watcher.set_patterns(vec![
            PatternSet::new(&["**/*".to_string()], &[], &root).unwrap()
        ]);

        for (name, is_listed) in [("target", false), ("src", true)] {
            let made_at = elsewhere.path().join(name);
            make_source(&made_at);
            std::fs::rename(&made_at, root.join(name)).unwrap();

            let before = watcher.sent_count;
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                watcher.poll();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(watcher.sent_count > before, is_listed, "{name}");
        }
    }

    /// Poll until an event of `kind` names `source`, or fail after a generous wait.
    fn wait_for_source(watcher: &mut Watcher, source: &Path, kind: FileEventKind) {
        wait_for(watcher, &all_files(), |events| {
            events
                .iter()
                .any(|e| e.source.as_deref() == Some(source) && e.kind == kind)
        });
    }

    /// Register `source` beside an empty tree, run `replace` on its directory, and fail unless both
    /// the file that `replace` left and a later save of it fire.
    fn assert_fires_after(source: &Path, replace: impl FnOnce()) {
        let tree = tempfile::tempdir().unwrap();

        assert_fires_in(tree.path(), source, |_| replace());
    }

    /// [`assert_fires_after`] with `tree` as the watched tree.
    fn assert_fires_in(tree: &Path, source: &Path, replace: impl FnOnce(&mut Watcher)) {
        let mut watcher = watcher();
        watcher.watch(tree).unwrap();
        watcher.set_sources(&[source.to_path_buf()]);
        drain(&mut watcher, &all_files());

        replace(&mut watcher);
        wait_for(&mut watcher, &all_files(), |events| {
            events
                .iter()
                .any(|e| e.source.as_deref() == Some(source) && e.kind != FileEventKind::Deleted)
        });
        drain(&mut watcher, &all_files());

        std::fs::write(source, "A=saved\n").unwrap();
        wait_for(&mut watcher, &all_files(), |events| {
            events.iter().any(|e| e.source.as_deref() == Some(source))
        });
    }

    /// Make `up/dir/app.env` in a new temp dir. Returns the temp dir, `up/dir`, and the file.
    fn source_in_its_own_dir() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let outside = tempfile::tempdir().unwrap();
        let dir = outside.path().canonicalize().unwrap().join("up/dir");
        let source = make_source(&dir);

        (outside, dir, source)
    }

    fn make_source(dir: &Path) -> PathBuf {
        let source = dir.join("app.env");
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(&source, "A=1\n").unwrap();

        source
    }

    /// Catches a watch that ends with the directory it was made on.
    #[test]
    fn a_source_fires_after_its_directory_is_deleted_and_made_again() {
        let (_outside, dir, source) = source_in_its_own_dir();

        assert_fires_after(&source, || {
            std::fs::remove_dir_all(&dir).unwrap();
            make_source(&dir);
        });
    }

    /// Catches a watch that follows a moved directory away from the path it was made for.
    #[test]
    fn a_source_fires_after_its_directory_is_swapped_for_another() {
        let (_outside, dir, source) = source_in_its_own_dir();

        assert_fires_after(&source, || {
            std::fs::rename(&dir, dir.with_file_name("old")).unwrap();
            make_source(&dir);
        });
    }

    /// Catches a check that relies on events. Moving a directory higher up sends none.
    #[test]
    fn a_source_fires_after_a_directory_above_it_is_swapped() {
        let (_outside, dir, source) = source_in_its_own_dir();
        let up = dir.parent().unwrap();

        assert_fires_after(&source, || {
            std::fs::rename(up, up.with_file_name("old")).unwrap();
            make_source(&dir);
        });
    }

    /// Catches a directory that is looked for only when the sources are registered.
    #[test]
    fn a_source_fires_once_its_missing_directory_appears() {
        let outside = tempfile::tempdir().unwrap();
        let dir = outside.path().canonicalize().unwrap().join("up/dir");

        assert_fires_after(&dir.join("app.env"), || {
            make_source(&dir);
        });
    }

    /// Catches a source key that no longer matches, since events name the directory behind a link.
    #[test]
    fn a_source_fires_after_its_directory_is_swapped_for_a_link() {
        let (_outside, dir, source) = source_in_its_own_dir();
        let real = dir.with_file_name("real");

        assert_fires_after(&source, || {
            std::fs::remove_dir_all(&dir).unwrap();
            make_source(&real);
            std::os::unix::fs::symlink(&real, &dir).unwrap();
        });
    }

    /// Catches a source that is gone with its directory while nothing says so.
    #[test]
    fn a_source_is_deleted_when_its_directory_is_moved_away_or_swapped_for_an_empty_one() {
        for swap in [false, true] {
            let tree = tempfile::tempdir().unwrap();
            let (_outside, dir, source) = source_in_its_own_dir();
            let mut watcher = watcher();
            watcher.watch(tree.path()).unwrap();
            assert!(watcher
                .set_sources(std::slice::from_ref(&source))
                .is_empty());
            drain(&mut watcher, &all_files());

            std::fs::rename(&dir, dir.with_file_name("old")).unwrap();
            if swap {
                std::fs::create_dir(&dir).unwrap();
            }

            wait_for_source(&mut watcher, &source, FileEventKind::Deleted);
        }
    }

    /// Make `app.env` in a new temp dir a link to `target`. Returns the temp dir and the link.
    fn link_in_its_own_dir(target: &Path) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().canonicalize().unwrap().join("app.env");
        std::os::unix::fs::symlink(target, &link).unwrap();

        (dir, link)
    }

    /// Catches a dangling link whose target is never registered.
    #[test]
    fn a_link_source_fires_once_its_missing_target_is_made() {
        let outside = tempfile::tempdir().unwrap();
        let dir = outside.path().canonicalize().unwrap();
        let (_links, link) = link_in_its_own_dir(&dir.join("app.env"));

        assert_fires_after(&link, || {
            make_source(&dir);
        });
    }

    /// Catches a missing target whose directory is never looked for.
    #[test]
    fn a_link_source_fires_once_the_missing_directory_of_its_target_appears() {
        let outside = tempfile::tempdir().unwrap();
        let dir = outside.path().canonicalize().unwrap().join("up/dir");
        let (_links, link) = link_in_its_own_dir(&dir.join("app.env"));

        assert_fires_after(&link, || {
            make_source(&dir);
        });
    }

    /// Catches a missing target under a watched tree, which needs its key and no watch of its own.
    #[test]
    fn a_link_source_fires_once_its_missing_target_is_made_in_the_watched_tree() {
        let tree = tempfile::tempdir().unwrap();
        let dir = tree.path().canonicalize().unwrap();
        let (_links, link) = link_in_its_own_dir(&dir.join("app.env"));

        assert_fires_in(&dir, &link, |_| {
            make_source(&dir);
        });
    }

    /// Catches a target that is dropped while its directory is gone.
    #[test]
    fn a_link_source_fires_after_the_directory_of_its_target_is_deleted_and_made_again() {
        let tree = tempfile::tempdir().unwrap();
        let (_outside, dir, target) = source_in_its_own_dir();
        let (_links, link) = link_in_its_own_dir(&target);

        assert_fires_in(tree.path(), &link, |watcher| {
            // The watcher has to look while the directory is gone.
            std::fs::remove_dir_all(&dir).unwrap();
            drain(watcher, &all_files());
            watcher.dirs_checked_at = Instant::now() - DIR_CHECK_CADENCE;
            watcher.poll();

            make_source(&dir);
        });
    }

    /// Catches a target that appears as a link and is not followed one link further.
    #[test]
    fn a_link_source_follows_a_target_that_is_made_as_a_link() {
        let outside = tempfile::tempdir().unwrap();
        let base = outside.path().canonicalize().unwrap();
        let target = base.join("first/app.env");
        std::fs::create_dir(base.join("first")).unwrap();
        let (_links, link) = link_in_its_own_dir(&target);

        assert_fires_after(&link, || {
            let real = make_source(&base.join("second"));
            std::os::unix::fs::symlink(real, &target).unwrap();
        });
    }

    /// Catches a link in the middle of a chain that no key names. Each link and file has a directory
    /// of its own, so each directory needs its own watch.
    #[test]
    fn a_link_source_follows_a_middle_link_that_is_repointed() {
        let (_first, _, first) = source_in_its_own_dir();
        let (_second, _, second) = source_in_its_own_dir();
        let (_middle, middle) = link_in_its_own_dir(&first);
        let (_links, link) = link_in_its_own_dir(&middle);

        assert_fires_after(&link, || repoint(&middle, &second));
    }

    /// Make `release-1/app.env` and `release-2/app.env` in a new temp dir, and link `current` to the
    /// first. Returns the temp dir and its path.
    fn releases() -> (tempfile::TempDir, PathBuf) {
        let outside = tempfile::tempdir().unwrap();
        let base = outside.path().canonicalize().unwrap();
        make_source(&base.join("release-1"));
        make_source(&base.join("release-2"));
        std::os::unix::fs::symlink("release-1", base.join("current")).unwrap();

        (outside, base)
    }

    /// Catches a source that is known by where its directory led at the load.
    #[test]
    fn a_source_follows_a_directory_link_in_its_path_that_is_repointed() {
        let (_outside, base) = releases();

        assert_fires_after(&base.join("current/app.env"), || {
            repoint(&base.join("current"), Path::new("release-2"));
        });
    }

    /// Catches a directory link that only the text of a source link names.
    #[test]
    fn a_link_source_follows_a_directory_link_in_its_text_that_is_repointed() {
        let (_outside, base) = releases();
        let (_links, link) = link_in_its_own_dir(&base.join("current/app.env"));

        assert_fires_after(&link, || {
            repoint(&base.join("current"), Path::new("release-2"));
        });
    }

    /// Catches a loop of links that is dropped whole, so that nothing sees its repair.
    #[test]
    fn a_link_source_fires_once_its_loop_of_links_is_repaired() {
        let (_outside, _, target) = source_in_its_own_dir();
        let (_middle, middle) = link_in_its_own_dir(Path::new("missing"));
        let (_links, link) = link_in_its_own_dir(&middle);
        repoint(&middle, &link);

        assert_fires_after(&link, || repoint(&middle, &target));
    }

    fn repoint(link: &Path, target: &Path) {
        std::fs::remove_file(link).unwrap();
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    /// Catches a directory inside the watched tree that is never looked at again, since the watch of
    /// the tree does not follow the link that it became.
    #[test]
    fn a_source_in_the_tree_fires_once_its_missing_directory_appears_as_a_link() {
        let tree = tempfile::tempdir().unwrap();
        let conf = tree.path().canonicalize().unwrap().join("conf");
        let (_outside, dir, _) = source_in_its_own_dir();

        assert_fires_in(tree.path(), &conf.join("app.env"), |_| {
            std::os::unix::fs::symlink(&dir, &conf).unwrap();
        });
    }

    /// Catches a directory inside the watched tree that is looked at only while it is missing.
    #[test]
    fn a_source_in_the_tree_fires_after_its_directory_is_moved_out_and_linked() {
        let tree = tempfile::tempdir().unwrap();
        let conf = tree.path().canonicalize().unwrap().join("conf");
        let source = make_source(&conf);
        let outside = tempfile::tempdir().unwrap();
        let moved = outside.path().canonicalize().unwrap().join("conf");

        assert_fires_in(tree.path(), &source, |watcher| {
            std::fs::rename(&conf, &moved).unwrap();
            wait_for_source(watcher, &source, FileEventKind::Deleted);
            drain(watcher, &all_files());

            std::os::unix::fs::symlink(&moved, &conf).unwrap();
        });
    }

    /// Catches a source that is still taken for the file its directory led to before.
    #[test]
    fn a_source_in_the_tree_is_deleted_when_the_link_to_its_directory_is() {
        let tree = tempfile::tempdir().unwrap();
        let conf = tree.path().canonicalize().unwrap().join("conf");
        let (_outside, dir, _) = source_in_its_own_dir();
        let source = conf.join("app.env");

        assert_fires_in(tree.path(), &source, |watcher| {
            std::os::unix::fs::symlink(&dir, &conf).unwrap();
            wait_for_source(watcher, &source, FileEventKind::Created);
            drain(watcher, &all_files());

            std::fs::remove_file(&conf).unwrap();
            wait_for_source(watcher, &source, FileEventKind::Deleted);

            make_source(&conf);
        });
    }

    /// Catches a link behind a linked directory whose own place outside the tree has no key.
    #[test]
    fn a_source_in_the_tree_follows_a_link_in_its_linked_directory() {
        let tree = tempfile::tempdir().unwrap();
        let conf = tree.path().canonicalize().unwrap().join("conf");
        let (_first, _, first) = source_in_its_own_dir();
        let (_second, _, second) = source_in_its_own_dir();
        let (links, link) = link_in_its_own_dir(&first);
        let source = conf.join("app.env");

        assert_fires_in(tree.path(), &source, |watcher| {
            std::os::unix::fs::symlink(links.path(), &conf).unwrap();
            wait_for_source(watcher, &source, FileEventKind::Created);
            drain(watcher, &all_files());

            repoint(&link, &second);
        });
    }

    /// Catches a move that is reported only for the directory, so that it names no source.
    #[test]
    fn a_source_in_the_tree_fires_when_its_directory_is_moved_away_and_another_moved_in() {
        let tree = tempfile::tempdir().unwrap();
        let base = tree.path().canonicalize().unwrap();
        let source = make_source(&base.join("conf"));
        make_source(&base.join("next"));

        assert_fires_in(&base, &source, |watcher| {
            std::fs::rename(base.join("conf"), base.join("old")).unwrap();
            wait_for_source(watcher, &source, FileEventKind::Deleted);
            drain(watcher, &all_files());

            std::fs::rename(base.join("next"), base.join("conf")).unwrap();
        });
    }

    /// Catches a look that reports what an event already did, which would run a group twice.
    #[test]
    fn a_source_in_the_tree_is_reported_once_when_its_directory_is_made_again() {
        let tree = tempfile::tempdir().unwrap();
        let conf = tree.path().canonicalize().unwrap().join("conf");
        let source = make_source(&conf);
        let mut watcher = watching_sources(tree.path(), std::slice::from_ref(&source));
        watcher.dirs_checked_at = Instant::now() + Duration::from_secs(60);

        std::fs::remove_dir_all(&conf).unwrap();
        make_source(&conf);
        named_sources(&mut watcher, &[&source], "the events alone");
        drain(&mut watcher, &all_files());

        look_again(&mut watcher);
        assert!(watcher.batch.is_empty());
    }

    /// Catches a target that leaves with its directory while nothing says so.
    #[test]
    fn a_link_source_is_deleted_when_the_directory_of_its_target_is_moved_away() {
        let tree = tempfile::tempdir().unwrap();
        let (_outside, dir, target) = source_in_its_own_dir();
        let (_links, link) = link_in_its_own_dir(&target);
        let mut watcher = watcher();
        watcher.watch(tree.path()).unwrap();
        assert!(watcher.set_sources(std::slice::from_ref(&link)).is_empty());
        drain(&mut watcher, &all_files());

        std::fs::rename(&dir, dir.with_file_name("old")).unwrap();

        wait_for_source(&mut watcher, &link, FileEventKind::Deleted);
    }

    /// Catches a check that reports a source again on every pass.
    #[test]
    fn a_source_directory_that_stays_put_fires_nothing() {
        let tree = tempfile::tempdir().unwrap();
        let (_outside, dir, source) = source_in_its_own_dir();
        let missing = dir.join("missing/app.env");
        let mut watcher = watcher();
        watcher.watch(tree.path()).unwrap();
        watcher.set_sources(&[source, missing]);
        drain(&mut watcher, &all_files());

        for _ in 0..3 {
            watcher.dirs_checked_at = Instant::now() - DIR_CHECK_CADENCE;
            assert!(watcher.poll().is_none());
            assert!(watcher.batch.is_empty());
        }
    }

    #[test]
    fn a_source_outside_the_watched_tree_is_seen_through_its_parent_and_bypasses_ignores() {
        let tree = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_dir = outside.path().canonicalize().unwrap();
        let source = outside_dir.join(".env");

        let mut watcher = watcher();
        watcher.watch(tree.path()).unwrap();
        let issues = watcher.set_sources(std::slice::from_ref(&source));
        assert!(issues.is_empty(), "{issues:?}");
        drain(&mut watcher, &all_files());

        std::fs::write(outside_dir.join("unrelated.txt"), "x").unwrap();
        std::fs::write(&source, "A=1\n").unwrap();

        wait_for(&mut watcher, &all_files(), |events| {
            assert!(
                events
                    .iter()
                    .all(|e| e.source.is_some() || !e.path.ends_with("unrelated.txt")),
                "a pattern leaked from outside the watched tree: {events:?}"
            );
            events.iter().any(|e| e.source.as_ref() == Some(&source))
        });
    }

    #[test]
    fn a_symlinked_source_follows_its_link_and_its_target() {
        let tree = tempfile::tempdir().unwrap();
        let tree_dir = tree.path().canonicalize().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_dir = outside.path().canonicalize().unwrap();
        let link = tree_dir.join(".env");
        let target = outside_dir.join("real.env");
        std::fs::write(&target, "A=1\n").unwrap();

        let mut watcher = watcher();
        watcher.watch(&tree_dir).unwrap();
        assert!(watcher.set_sources(std::slice::from_ref(&link)).is_empty());
        drain(&mut watcher, &all_files());

        std::os::unix::fs::symlink(&target, &link).unwrap();
        wait_for(&mut watcher, &all_files(), |events| {
            events.iter().any(|e| e.source.as_ref() == Some(&link))
        });
        drain(&mut watcher, &all_files());

        std::fs::write(&target, "A=2\n").unwrap();
        wait_for(&mut watcher, &all_files(), |events| {
            events.iter().any(|e| e.source.as_ref() == Some(&link))
        });
        drain(&mut watcher, &all_files());

        std::fs::remove_file(&link).unwrap();
        wait_for(&mut watcher, &all_files(), |events| {
            events
                .iter()
                .any(|e| e.source.as_ref() == Some(&link) && e.kind == FileEventKind::Deleted)
        });
    }

    #[test]
    fn set_sources_replaces_the_watch_set() {
        let tree = tempfile::tempdir().unwrap();
        let first = tempfile::tempdir().unwrap();
        let first_dir = first.path().canonicalize().unwrap();
        let second = tempfile::tempdir().unwrap();
        let second_dir = second.path().canonicalize().unwrap();

        let mut watcher = watcher();
        watcher.watch(tree.path()).unwrap();
        watcher.set_sources(&[first_dir.join("a")]);
        watcher.settle();
        assert_eq!(watcher.source_dirs, HashSet::from([first_dir.clone()]));

        watcher.set_sources(&[second_dir.join("b")]);
        watcher.settle();
        assert_eq!(watcher.source_dirs, HashSet::from([second_dir.clone()]));

        let missing = second_dir.join("gone").join("c");
        let issues = watcher.set_sources(&[missing]);
        assert_eq!(issues.len(), 1);
        assert!(watcher.source_dirs.is_empty());
    }

    /// Catches a notice stamped when it is read. A reader that was held up would then take an old
    /// notice for a new one.
    #[test]
    fn a_lost_events_notice_keeps_its_arrival_time() {
        let mut watcher = watcher();
        let (tx, rx) = mpsc::channel();
        watcher.receiver = rx;

        let arrived = Instant::now() - Duration::from_secs(60);
        let notice = notify::Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan);
        tx.send((arrived, Ok(notice))).unwrap();
        assert!(watcher.poll().is_none());

        let changes = watcher.take_changes();
        assert_eq!(changes.lost_events, Some(arrived));
        assert_eq!(changes.changed, None);
        assert_eq!(watcher.take_changes(), TreeChanges::default());
    }

    /// The next real event for `path` that `wanted` accepts. Every other event is dropped.
    fn next_event(
        watcher: &mut Watcher,
        path: &Path,
        wanted: fn(&EventKind) -> bool,
    ) -> (Instant, notify::Result<notify::Event>) {
        let deadline = Instant::now() + Duration::from_secs(15);

        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let (at, result) = watcher
                .receiver
                .recv_timeout(left)
                .expect("the expected event never arrived");

            if let Ok(event) = &result {
                if wanted(&event.kind) && event.paths.iter().any(|p| p == path) {
                    return (at, result);
                }
            }
        }
    }

    /// Whether `event`, polled by itself, marks the tree as changed.
    fn marks_a_change(
        watcher: &mut Watcher,
        event: (Instant, notify::Result<notify::Event>),
    ) -> bool {
        let (tx, rx) = mpsc::channel();
        tx.send(event).unwrap();

        let real = std::mem::replace(&mut watcher.receiver, rx);
        watcher.take_changes();
        watcher.poll();
        watcher.receiver = real;

        watcher.take_changes().changed.is_some()
    }

    /// Only a change to which files exist marks the tree, whether or not a pattern matches it.
    /// Outside the trees only a source does, so that the neighbors of a source cause no walk.
    #[test]
    fn a_structural_change_is_noted_whether_or_not_it_passes() {
        let tree = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = tree.path().canonicalize().unwrap();
        let outside = outside.path().canonicalize().unwrap();

        let mut watcher = watcher();
        watcher.watch(&root).unwrap();
        assert!(watcher.set_sources(&[outside.join(".env")]).is_empty());
        watcher.settle();

        let created = |kind: &EventKind| matches!(kind, EventKind::Create(_));
        let removed = |kind: &EventKind| matches!(kind, EventKind::Remove(_));

        std::fs::write(root.join("new.txt"), "x").unwrap();
        let event = next_event(&mut watcher, &root.join("new.txt"), created);
        assert!(marks_a_change(&mut watcher, event));

        std::fs::remove_file(root.join("new.txt")).unwrap();
        let event = next_event(&mut watcher, &root.join("new.txt"), removed);
        assert!(marks_a_change(&mut watcher, event));

        std::fs::write(outside.join("neighbor"), "x").unwrap();
        let event = next_event(&mut watcher, &outside.join("neighbor"), created);
        assert!(!marks_a_change(&mut watcher, event));

        std::fs::write(outside.join(".env"), "x").unwrap();
        let event = next_event(&mut watcher, &outside.join(".env"), created);
        assert!(marks_a_change(&mut watcher, event));
    }

    /// A moved source directory takes its sources with it, and inotify names only the directory.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_renamed_source_directory_is_noted_as_a_change() {
        let tree = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside = outside.path().canonicalize().unwrap();
        let dir = outside.join("secrets");
        std::fs::create_dir(&dir).unwrap();

        let mut watcher = watcher();
        watcher.watch(tree.path()).unwrap();
        assert!(watcher.set_sources(&[dir.join(".env")]).is_empty());
        watcher.settle();

        std::fs::rename(&dir, outside.join("moved")).unwrap();
        let event = next_event(&mut watcher, &dir, |kind| {
            matches!(kind, EventKind::Modify(ModifyKind::Name(_)))
        });
        assert!(marks_a_change(&mut watcher, event));
    }

    /// Catches a save that marks the tree, which would walk it on every edit.
    ///
    /// FSEvents may report the creation of a file again on a later write, so only Linux can say
    /// what a write alone does.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_content_write_is_not_noted_as_a_change() {
        let tree = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = tree.path().canonicalize().unwrap();
        let outside = outside.path().canonicalize().unwrap();
        let files = [root.join("a.txt"), outside.join(".env")];
        for file in &files {
            std::fs::write(file, "x").unwrap();
        }

        let mut watcher = watcher();
        watcher.watch(&root).unwrap();
        assert!(watcher.set_sources(&[files[1].clone()]).is_empty());
        watcher.settle();

        for file in &files {
            std::fs::write(file, "changed").unwrap();
            let event = next_event(&mut watcher, file, |kind| {
                matches!(kind, EventKind::Modify(ModifyKind::Data(_)))
            });
            assert!(!marks_a_change(&mut watcher, event), "{file:?}");
        }
    }

    /// FSEvents restarts its stream for a new watch, and inotify says nothing about a source that
    /// was there before its directory was watched.
    #[test]
    fn a_new_source_watch_is_noted_as_a_change() {
        let tree = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();

        let mut watcher = watcher();
        watcher.watch(tree.path()).unwrap();
        assert_eq!(watcher.take_changes().changed, None);

        watcher.set_sources(&[outside.path().join(".env")]);
        watcher.settle();
        assert!(watcher.take_changes().changed.is_some());

        watcher.set_sources(&[]);
        assert!(watcher.take_changes().changed.is_some());
    }

    /// The sources that events name until each of `expected` has been named and the watcher stays
    /// quiet. It fails when one of them never is.
    fn named_sources(watcher: &mut Watcher, expected: &[&PathBuf], what: &str) -> HashSet<PathBuf> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut named = HashSet::new();
        let mut quiet_since = Instant::now();

        while Instant::now() < deadline {
            if let Some(events) = watcher.poll() {
                named.extend(events.into_iter().filter_map(|event| event.source));
                quiet_since = Instant::now();
            }

            let all = expected.iter().all(|source| named.contains(*source));
            if all && quiet_since.elapsed() > Duration::from_millis(500) {
                return named;
            }

            std::thread::sleep(Duration::from_millis(25));
        }

        panic!("{what}: expected {expected:?}, got {named:?}");
    }

    /// A watched tree and a directory outside it, both in real form.
    struct Places {
        _dirs: [tempfile::TempDir; 2],
        root: PathBuf,
        outside: PathBuf,
    }

    fn places() -> Places {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let [root, outside] = [&dirs[0], &dirs[1]].map(|dir| dir.path().canonicalize().unwrap());

        Places {
            _dirs: dirs,
            root,
            outside,
        }
    }

    fn watching_sources(root: &Path, sources: &[PathBuf]) -> Watcher {
        let mut watcher = watcher();
        watcher.watch(root).unwrap();
        assert!(watcher.set_sources(sources).is_empty());
        drain(&mut watcher, &nothing());

        watcher
    }

    fn nothing() -> PatternSet {
        PatternSet::new(&[], &[], Path::new("/")).unwrap()
    }

    /// Save, rename away and back, delete, and recreate `file`, and expect `source` each time.
    fn assert_every_change_names(watcher: &mut Watcher, file: &Path, source: &PathBuf) {
        let aside = file.with_file_name("aside");
        let steps: [(&str, &dyn Fn()); 5] = [
            ("save", &|| std::fs::write(file, "saved").unwrap()),
            ("rename away", &|| std::fs::rename(file, &aside).unwrap()),
            ("rename back", &|| std::fs::rename(&aside, file).unwrap()),
            ("delete", &|| std::fs::remove_file(file).unwrap()),
            ("recreate", &|| std::fs::write(file, "again").unwrap()),
        ];

        for (what, change) in steps {
            change();
            named_sources(watcher, &[source], &format!("{what} of {file:?}"));
            drain(watcher, &nothing());
        }
    }

    /// Catches a source whose file is matched by name alone, so that a volume that ignores case
    /// loads it and no change of it is seen. A delete has no file left to ask about.
    #[test]
    fn a_source_in_another_case_sees_every_change_of_its_file() {
        let places = places();
        if !volume::ignores_case(&places.root) {
            return;
        }

        for dir in [&places.root, &places.outside] {
            let file = dir.join("app.env");
            std::fs::write(&file, "x").unwrap();
            let source = dir.join("APP.env");
            let mut watcher = watching_sources(&places.root, std::slice::from_ref(&source));

            assert_every_change_names(&mut watcher, &file, &source);
        }
    }

    /// Catches a source that can only be matched by what the disk held at registration.
    #[test]
    fn a_missing_source_that_appears_in_another_case_is_seen() {
        let places = places();
        if !volume::ignores_case(&places.root) {
            return;
        }

        for dir in [&places.root, &places.outside] {
            let source = dir.join("APP.env");
            let mut watcher = watching_sources(&places.root, std::slice::from_ref(&source));

            let file = dir.join("app.env");
            std::fs::write(&file, "x").unwrap();
            named_sources(&mut watcher, &[&source], "appearing");
            drain(&mut watcher, &nothing());

            assert_every_change_names(&mut watcher, &file, &source);
        }
    }

    #[test]
    fn a_missing_directory_in_another_case_inside_a_tree_is_seen() {
        let places = places();
        if !volume::ignores_case(&places.root) {
            return;
        }

        let source = places.root.join("Conf/app.env");
        let mut watcher = watching_sources(&places.root, std::slice::from_ref(&source));

        std::fs::create_dir(places.root.join("conf")).unwrap();
        let file = places.root.join("conf/app.env");
        std::fs::write(&file, "x").unwrap();
        named_sources(&mut watcher, &[&source], "appearing");
        drain(&mut watcher, &nothing());

        assert_every_change_names(&mut watcher, &file, &source);
    }

    #[test]
    fn a_source_in_another_unicode_form_sees_every_change_of_its_file() {
        let places = places();
        if !volume::ignores_unicode_form(&places.root) {
            return;
        }

        for dir in [&places.root, &places.outside] {
            let file = dir.join("e\u{301}.env");
            std::fs::write(&file, "x").unwrap();
            let source = dir.join("\u{e9}.env");
            let mut watcher = watching_sources(&places.root, std::slice::from_ref(&source));

            assert_every_change_names(&mut watcher, &file, &source);
        }
    }

    /// Catches a second key that is compared by name alone, so a recreated target is missed.
    #[test]
    fn a_recreated_link_target_spelled_in_another_case_is_seen() {
        let places = places();
        if !volume::ignores_case(&places.root) {
            return;
        }

        let file = places.outside.join("real.env");
        std::fs::write(&file, "x").unwrap();
        let link = places.root.join("link.env");
        std::os::unix::fs::symlink(places.outside.join("REAL.env"), &link).unwrap();
        let mut watcher = watching_sources(&places.root, std::slice::from_ref(&link));

        assert_every_change_names(&mut watcher, &file, &link);
    }

    #[test]
    fn a_save_names_every_spelling_that_is_configured() {
        let places = places();
        if !volume::ignores_case(&places.root) {
            return;
        }

        let file = places.root.join("app.env");
        std::fs::write(&file, "x").unwrap();
        let sources = [file.clone(), places.root.join("APP.env")];
        let mut watcher = watching_sources(&places.root, &sources);

        std::fs::write(&file, "saved").unwrap();
        named_sources(&mut watcher, &[&sources[0], &sources[1]], "save");
    }

    /// Catches a match by name alone, which hands a source the events of another file. The last
    /// save is the source's own, so it shows that the others were read.
    #[test]
    fn a_file_whose_name_only_looks_alike_names_no_source() {
        let places = places();
        let root = &places.root;
        std::fs::create_dir(root.join("sub")).unwrap();
        let mut alike = vec![
            root.join("app.env.bak"),
            root.join("\u{430}pp.env"),
            root.join("sub/APP.env"),
        ];

        // Only a volume that tells case apart can hold these two as other files.
        let source = root.join("APP.env");
        std::fs::write(&source, "x").unwrap();
        if !root.join("app.env").exists() {
            alike.push(root.join("app.env"));
        }
        let mut watcher = watching_sources(root, std::slice::from_ref(&source));

        for file in alike {
            std::fs::write(file, "x").unwrap();
        }
        let named = named_sources(&mut watcher, &[], "look-alikes");
        assert!(named.is_empty(), "{named:?}");

        std::fs::write(&source, "saved").unwrap();
        named_sources(&mut watcher, &[&source], "save");
    }

    /// Catches a save that names only one of the sources that lead to its file.
    #[test]
    fn a_save_names_every_link_to_the_file_and_the_file_itself() {
        let places = places();
        let file = places.outside.join("real.env");
        std::fs::write(&file, "x").unwrap();
        let [one, two] = ["one.env", "two.env"].map(|name| places.outside.join(name));
        for link in [&one, &two] {
            std::os::unix::fs::symlink(&file, link).unwrap();
        }

        for sources in [[&one, &two], [&one, &file]] {
            let mut watcher = watching_sources(&places.root, &sources.map(PathBuf::clone));

            std::fs::write(&file, "saved").unwrap();
            named_sources(&mut watcher, &sources, "a save");
        }
    }

    /// Catches a source that was watched all along and is reported again, which would run a group
    /// twice, and a new one whose save before the watch is lost.
    #[test]
    fn only_a_new_source_is_compared_with_how_it_looked_earlier() {
        let places = places();
        let [old, new, untouched] = ["old.env", "new.env", "untouched.env"].map(|name| {
            let file = places.outside.join(name);
            std::fs::write(&file, "x").unwrap();
            file
        });
        let mut watcher = watching_sources(&places.root, std::slice::from_ref(&old));
        let sources = [old.clone(), new.clone(), untouched];
        let earlier = SourcePrints::of(&sources);

        for file in [&old, &new] {
            std::fs::write(file, "saved").unwrap();
        }
        named_sources(&mut watcher, &[&old], "the save of a watched source");

        watcher.set_sources_since(&sources, &earlier);
        let named = named_sources(&mut watcher, &[&new], "the look at the new ones");
        assert_eq!(named, HashSet::from([new]));
    }

    /// Look at the directories of the sources again, as a poll a second later does.
    fn look_again(watcher: &mut Watcher) -> Option<Vec<FileEvent>> {
        watcher.dirs_checked_at = Instant::now() - DIR_CHECK_CADENCE;
        watcher.poll()
    }

    /// Poll until `is_reached` holds, or fail after a generous wait.
    fn poll_until(watcher: &mut Watcher, what: &str, is_reached: impl Fn(&Watcher) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);

        while !is_reached(watcher) {
            assert!(Instant::now() < deadline, "never {what}");
            std::thread::sleep(Duration::from_millis(5));
            watcher.poll();
        }
    }

    /// What this thread logs while it is held.
    struct Logged {
        lines: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        _default: tracing::subscriber::DefaultGuard,

        // With one dispatcher alive, a call site that another test's thread reaches first is cached
        // as never enabled. A second one makes tracing ask them all.
        _second: tracing::Dispatch,
    }

    #[derive(Clone)]
    struct Sink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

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
        fn capture() -> Self {
            let sink = Sink(Default::default());
            let lines = std::sync::Arc::clone(&sink.0);
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(move || sink.clone())
                .finish();

            Self {
                lines,
                _default: tracing::subscriber::set_default(subscriber),
                _second: tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()),
            }
        }

        fn count(&self, text: &str) -> usize {
            String::from_utf8_lossy(&self.lines.lock().unwrap())
                .matches(text)
                .count()
        }
    }

    /// Catches a watcher that hands out an unfinished start, and one that reports nothing of a save
    /// made while the system set the watch up.
    #[test]
    fn a_start_is_ready_once_every_watch_is_and_reports_what_changed_meanwhile() {
        let places = places();
        let sources = [places.root.join("in.env"), places.outside.join("out.env")];
        for source in &sources {
            std::fs::write(source, "x").unwrap();
        }
        let still = places.outside.join("still.env");
        std::fs::write(&still, "x").unwrap();

        let gate = Gate::held_at(&places.root);
        let all = [sources[0].clone(), sources[1].clone(), still];
        let config = WatcherConfig {
            root: places.root.clone(),
            debounce: Duration::from_millis(30),
        };
        let start = Watcher::start(config, &all).unwrap();
        gate.wait_for_held_call();
        for source in &sources {
            std::fs::write(source, "saved").unwrap();
        }

        let (ready_tx, ready) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = ready_tx.send(start.wait().map_err(|e| e.to_string()));
        });
        assert!(ready.try_recv().is_err());

        gate.release();
        let ready = ready.recv_timeout(Duration::from_secs(15)).unwrap();
        let (mut watcher, issues) = ready.unwrap();
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(watcher.ticket(), None);
        assert_eq!(watcher.source_dirs, HashSet::from([places.outside.clone()]));

        let named = named_sources(&mut watcher, &[&sources[0], &sources[1]], "saves");
        assert_eq!(named, HashSet::from(sources));
    }

    #[test]
    fn a_start_fails_when_its_tree_cannot_be_watched() {
        let tree = tempfile::tempdir().unwrap();
        let root = tree.path().canonicalize().unwrap();
        let gate = Gate::at(&root);
        gate.fail_next(1);

        let config = WatcherConfig {
            root: root.clone(),
            ..Default::default()
        };
        let start = Watcher::start(config, &[]).unwrap();
        let error = start.wait().err().expect("the start fails").to_string();
        assert!(error.contains("failed to watch path"), "{error}");
        assert!(error.contains(&root.display().to_string()), "{error}");
    }

    /// Catches a look that sends a command again while the first is still under way, and a pending
    /// watch that nobody can ask about.
    #[test]
    fn a_held_watch_is_pending_and_is_asked_for_once() {
        let places = places();
        let source = places.outside.join("app.env");
        std::fs::write(&source, "x").unwrap();
        let mut watcher = watching_sources(&places.root, &[]);

        let gate = Gate::held_at(&places.outside);
        assert!(watcher
            .set_sources(std::slice::from_ref(&source))
            .is_empty());
        let ticket = watcher.ticket().expect("the watch is not live yet");
        gate.wait_for_held_call();

        for _ in 0..3 {
            assert!(look_again(&mut watcher).is_none());
        }
        assert!(!watcher.is_done(ticket));
        assert!(watcher.source_dirs.is_empty());

        let pending = watcher.pending(Instant::now() + Duration::from_secs(60));
        assert_eq!(pending.len(), 1, "{pending:?}");
        assert_eq!(pending[0].dir, places.outside);
        assert!(!pending[0].is_ending);
        assert!(pending[0].age >= Duration::from_secs(60));

        std::fs::write(&source, "saved").unwrap();
        gate.release();
        named_sources(&mut watcher, &[&source], "the save during the wait");
        assert!(watcher.is_done(ticket));
        assert!(watcher.pending(Instant::now()).is_empty());
        assert_eq!(gate.calls(), [Call::Watch(places.outside.clone())]);
    }

    /// Catches an unchanged source that is reported once its watch is live, which would evaluate the
    /// environment a second time after every reload.
    #[test]
    fn a_source_that_did_not_change_during_the_wait_is_not_reported() {
        let places = places();
        let source = places.outside.join("app.env");
        std::fs::write(&source, "x").unwrap();
        let mut watcher = watching_sources(&places.root, &[]);

        watcher.set_sources(&[source]);
        watcher.settle();

        assert!(watcher.batch.is_empty());
    }

    /// Catches an answer that comes too late and brings back a watch that is no longer wanted.
    #[test]
    fn a_watch_that_is_out_of_date_when_it_lands_is_undone() {
        let places = places();
        let source = places.outside.join("app.env");
        let mut watcher = watching_sources(&places.root, &[]);

        let gate = Gate::held_at(&places.outside);
        watcher.set_sources(&[source]);
        gate.wait_for_held_call();
        watcher.set_sources(&[]);
        assert!(watcher.pending(Instant::now())[0].is_ending);

        gate.release();
        watcher.settle();
        assert!(watcher.source_dirs.is_empty());
        assert_eq!(
            gate.calls(),
            [
                Call::Watch(places.outside.clone()),
                Call::Unwatch(places.outside.clone())
            ]
        );
    }

    /// Catches a watch that fails and is forgotten. The directory goes away between the look at it
    /// and the call.
    #[test]
    fn a_watch_that_fails_is_logged_once_and_made_when_it_can_be() {
        let places = places();
        let dir = places.outside.join("late");
        let source = make_source(&dir);
        let mut watcher = watching_sources(&places.root, &[]);
        let logged = Logged::capture();

        let gate = Gate::held_at(&dir);
        watcher.set_sources(std::slice::from_ref(&source));
        gate.wait_for_held_call();
        std::fs::remove_dir_all(&dir).unwrap();
        gate.release();
        watcher.settle();
        for _ in 0..3 {
            look_again(&mut watcher);
        }

        assert_eq!(watcher.outage(), None);
        assert!(watcher.source_dirs.is_empty());
        assert_eq!(
            logged.count("cannot watch the directory of a source yet"),
            1
        );
        assert!(logged.count(&dir.display().to_string()) > 0);

        make_source(&dir);
        poll_until(&mut watcher, "watched", |w| w.source_dirs.contains(&dir));
    }

    /// Catches a warning that repeats on every poll, and a wait whose end is not told.
    #[test]
    fn a_slow_watch_is_logged_once_and_so_is_its_end() {
        let places = places();
        let mut watcher = watching_sources(&places.root, &[]);
        let logged = Logged::capture();
        let slow = "the system is slow to set up a file watch";
        let finished = "the system has finished setting up the file watches";

        let gate = Gate::held_at(&places.outside);
        watcher.set_sources(&[places.outside.join("app.env")]);
        gate.wait_for_held_call();
        watcher.poll_at(Instant::now() + SLOW_AFTER - Duration::from_secs(1));
        assert_eq!(logged.count(slow), 0);

        for _ in 0..3 {
            watcher.poll_at(Instant::now() + SLOW_AFTER);
        }
        assert_eq!(logged.count(slow), 1);
        assert_eq!(logged.count(&places.outside.display().to_string()), 1);
        assert_eq!(logged.count(finished), 0);

        gate.release();
        watcher.settle();
        assert_eq!(logged.count(finished), 1);
    }

    /// Catches an event stream that is gone while the watcher says nothing and never tries again,
    /// and a retry that does not slow down.
    #[test]
    fn a_lost_stream_is_known_and_set_up_again_with_a_growing_pause() {
        let places = places();
        let source = places.outside.join("app.env");
        std::fs::write(&source, "x").unwrap();
        let mut watcher = watching_sources(&places.root, &[]);
        let logged = Logged::capture();

        let gate = Gate::at(&places.outside);
        gate.fail_next(3);
        watcher.set_sources(std::slice::from_ref(&source));
        watcher.settle();
        assert_eq!(watcher.outage(), Some("Failed to start watching."));
        assert!(watcher.source_dirs.is_empty());

        // The looks at the directory leave it to the retry.
        look_again(&mut watcher);
        assert_eq!(gate.calls().len(), 1);

        let lost = Instant::now();
        for (pause, calls) in [(RETRY_FIRST, 2), (RETRY_FIRST * 2, 3)] {
            let retry_at = watcher.outage.as_ref().unwrap().retry_at;
            assert!(retry_at >= lost + pause - Duration::from_secs(1));
            assert_eq!(watcher.outage.as_ref().unwrap().pause, pause);

            watcher.poll_at(retry_at - Duration::from_millis(1));
            assert_eq!(watcher.ticket(), None);
            watcher.poll_at(retry_at);
            watcher.settle();
            assert_eq!(gate.calls().len(), calls);
            assert!(watcher.outage().is_some());
        }

        std::fs::write(&source, "saved during the outage").unwrap();
        watcher.poll_at(watcher.outage.as_ref().unwrap().retry_at);
        watcher.settle();
        assert_eq!(watcher.outage(), None);
        assert_eq!(watcher.source_dirs, HashSet::from([places.outside.clone()]));
        named_sources(&mut watcher, &[&source], "the save during the outage");

        assert_eq!(logged.count("the system stopped watching files"), 1);
        assert_eq!(logged.count("could not be set up again"), 2);
        assert_eq!(logged.count("the system watches files again"), 1);
    }

    /// Catches a watcher that waits for answers from a thread that died.
    #[test]
    fn a_backend_whose_thread_ended_is_replaced() {
        let places = places();
        let source = places.outside.join("app.env");
        let mut watcher = watching_sources(&places.root, &[]);

        watcher.backend.done = mpsc::channel().1;
        watcher.set_sources(std::slice::from_ref(&source));
        assert!(watcher.ticket().is_some());
        watcher.poll();
        assert!(watcher.outage().is_some());
        assert_eq!(watcher.ticket(), None);
        watcher.take_changes();

        watcher.poll_at(Instant::now() + RETRY_FIRST);
        watcher.settle();
        assert_eq!(watcher.outage(), None);
        assert!(watcher.take_changes().lost_events.is_some());

        let texts = PatternSet::new(&["*.txt".to_string()], &[], &places.root).unwrap();
        for file in [&source, &places.root.join("inside.txt")] {
            std::fs::write(file, "x").unwrap();
            wait_for(&mut watcher, &texts, |events| {
                events.iter().any(|e| e.path == *file)
            });
        }
    }
}
