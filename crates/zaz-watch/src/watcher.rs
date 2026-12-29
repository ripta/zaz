//! File system watcher implementation.

use crate::detached::DetachedDrop;
use crate::paths::{normalize, normalize_cached};
use crate::rule::{Root, Rule};
use crate::spelling;
use crate::{EventBatch, PatternSet, WalkPlan, WatchError};
use notify::event::ModifyKind;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher as NotifyWatcher};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

/// How often the directories of the sources are looked at, to find one that was replaced or that
/// has appeared.
const DIR_CHECK_CADENCE: Duration = Duration::from_secs(1);

/// Whether a watch stays on a path, whatever directory is there. An inotify watch stays on the
/// directory instead. It ends when that is deleted, and it follows a move.
const WATCH_STAYS_ON_PATH: bool = cfg!(target_os = "macos");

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

    /// The registered source this event concerns, as [`Watcher::set_sources`] normalized it.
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
    /// The source path in normal form. The last component is never resolved.
    pub(crate) key: PathBuf,

    /// While the source is a symlink, the file it leads to, which may not exist yet. While its
    /// directory has become one, its real path.
    ///
    /// notify reports an edit made through a link under the target's own entry, so the target
    /// is a second key for the same source.
    pub(crate) target: Option<PathBuf>,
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

/// File system watcher that monitors for changes.
pub struct Watcher {
    watcher: DetachedDrop<RecommendedWatcher>,
    receiver: mpsc::Receiver<(Instant, Result<notify::Event, notify::Error>)>,
    sender: broadcast::Sender<Vec<FileEvent>>,
    config: WatcherConfig,
    batch: EventBatch,

    /// The pattern sets, and the directories watched recursively.
    rule: Rule,

    /// What the next [`Watcher::take_changes`] reports.
    changes: TreeChanges,

    /// Directories watched only for the sources that sit directly in them.
    source_dirs: HashSet<PathBuf>,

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

/// One key of a source: the source path itself, or its second key.
#[derive(Debug, Clone)]
struct SourceName {
    path: PathBuf,
    source: PathBuf,
}

impl Watcher {
    /// Create a new watcher with the given configuration.
    pub fn new(config: WatcherConfig) -> Result<Self, WatchError> {
        let (tx, rx) = mpsc::channel();

        // Access events are never used, and inotify sends one for every directory a walk opens.
        // They are dropped here so that they never queue.
        let handler = move |result: notify::Result<notify::Event>| {
            if !matches!(&result, Ok(event) if event.kind.is_access()) {
                let _ = tx.send((Instant::now(), result));
            }
        };

        // Linux gives a directory and the links to it one watch, and reports a save under one of
        // their names. With no link followed, that is always the real one, as on macOS.
        let options = notify::Config::default().with_follow_symlinks(false);
        let watcher = RecommendedWatcher::new(handler, options)?;
        let (broadcast_tx, _) = broadcast::channel(16);

        Ok(Self {
            watcher: DetachedDrop::new(watcher),
            receiver: rx,
            sender: broadcast_tx,
            config,
            batch: EventBatch::new(),
            rule: Rule::default(),
            changes: TreeChanges::default(),
            source_dirs: HashSet::new(),
            dir_ids: HashMap::new(),
            ended_dirs: HashSet::new(),
            unwatched_dirs: HashSet::new(),
            dirs_checked_at: Instant::now(),
            sources: HashMap::new(),
            by_fold: HashMap::new(),
            names: HashSet::new(),
            seen_as: HashMap::new(),
            appeared: HashSet::new(),
        })
    }

    /// Start watching a directory and everything under it.
    pub fn watch(&mut self, path: &Path) -> Result<(), WatchError> {
        let root = Root::new(path);

        self.watcher
            .watch(&root.reported, RecursiveMode::Recursive)
            .map_err(|e| WatchError::WatchPath {
                path: path.to_path_buf(),
                source: e,
            })?;

        if !self.rule.roots.contains(&root) {
            self.rule.roots.push(root);
        }

        Ok(())
    }

    /// Replace the pattern sets that select files under the watched trees.
    pub fn set_patterns(&mut self, sets: Vec<PatternSet>) {
        self.rule.sets = sets.into();
    }

    /// Take what happened to the watched files, as of the events [`Watcher::poll`] has read.
    pub fn take_changes(&mut self) -> TreeChanges {
        std::mem::take(&mut self.changes)
    }

    /// What a count of the watched files needs, as of now.
    pub fn walk_plan(&self) -> WalkPlan {
        WalkPlan {
            rule: self.rule.clone(),
            sources: self.sources.values().cloned().collect(),
            source_dirs: self.source_dirs.clone(),
        }
    }

    /// Start watching the entries directly inside a directory.
    pub fn watch_dir(&mut self, path: &Path) -> Result<(), WatchError> {
        self.watcher
            .watch(path, RecursiveMode::NonRecursive)
            .map_err(|e| WatchError::WatchPath {
                path: path.to_path_buf(),
                source: e,
            })
    }

    /// Stop watching a path.
    pub fn unwatch(&mut self, path: &Path) -> Result<(), WatchError> {
        self.watcher
            .unwatch(path)
            .map_err(|e| WatchError::WatchPath {
                path: path.to_path_buf(),
                source: e,
            })
    }

    /// Replace the set of source paths the watcher reports regardless of group patterns.
    ///
    /// A source inside a recursively watched directory needs no watch of its own. Any other
    /// source is watched through its parent directory, non-recursively, and filtered by path. That
    /// survives an editor's write-and-rename, and it sees a file that does not exist yet. A source
    /// that is a symlink also registers its target, and the target's parent is watched the same way
    /// when it lies outside the watched trees.
    ///
    /// Returns the directories that could not be watched. [`Watcher::poll`] keeps trying them.
    pub fn set_sources(&mut self, paths: &[PathBuf]) -> Vec<SourceIssue> {
        self.sources.clear();

        for path in paths {
            let key = normalize(path);
            let target = crate::paths::link_target(&key);

            self.sources.insert(key.clone(), Source { key, target });
        }

        self.reindex();
        self.sync_source_dirs()
    }

    fn reindex(&mut self) {
        self.by_fold.clear();
        self.names.clear();
        let mut keys = HashSet::new();

        for source in self.sources.values() {
            for key in std::iter::once(&source.key).chain(source.target.as_ref()) {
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

    /// The sources whose file may have appeared since the last call, as
    /// [`Watcher::set_sources`] normalized them.
    pub fn take_appeared(&mut self) -> HashSet<PathBuf> {
        std::mem::take(&mut self.appeared)
    }

    /// The directories outside the watched trees that the registered sources need watched.
    fn wanted_dirs(&self) -> HashSet<PathBuf> {
        self.sources
            .values()
            .flat_map(|source| std::iter::once(&source.key).chain(source.target.as_ref()))
            .filter_map(|key| key.parent())
            .filter(|parent| !self.rule.under_a_root(parent))
            .map(Path::to_path_buf)
            .collect()
    }

    /// Make the non-recursive watches match what the registered sources need.
    fn sync_source_dirs(&mut self) -> Vec<SourceIssue> {
        let wanted = self.wanted_dirs();
        self.dir_ids.retain(|dir, _| wanted.contains(dir));
        self.ended_dirs.retain(|dir| wanted.contains(dir));

        let stale: Vec<PathBuf> = self.source_dirs.difference(&wanted).cloned().collect();
        for dir in stale {
            let _ = self.unwatch(&dir);
            self.source_dirs.remove(&dir);
            self.note_change(Instant::now());
        }

        let mut issues = Vec::new();
        let missing: Vec<PathBuf> = wanted.difference(&self.source_dirs).cloned().collect();

        for dir in missing {
            // Read before the watch is made, so that a directory swapped in between is noticed.
            //
            // A missing one is not handed to the backend. FSEvents would restart its stream for it.
            let result = match dir_id(&dir) {
                Some(id) => {
                    self.dir_ids.insert(dir.clone(), id);
                    self.watch_dir(&dir)
                }
                None => Err(WatchError::WatchPath {
                    path: dir.clone(),
                    source: notify::Error::path_not_found(),
                }),
            };

            match result {
                Ok(()) => {
                    self.source_dirs.insert(dir);

                    // A source may have appeared before its directory was watched, and FSEvents
                    // restarts its stream for a new watch.
                    self.note_change(Instant::now());
                }
                Err(error) => issues.push(SourceIssue { dir, error }),
            }
        }

        self.unwatched_dirs = issues.iter().map(|issue| issue.dir.clone()).collect();

        issues
    }

    /// Watch each source directory that was replaced or has appeared, and report its sources.
    ///
    /// No event tells of a directory that appears, or of one that moves because a directory above
    /// it did, so the paths are looked at.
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
                retry |= seen.is_some() && !self.source_dirs.contains(&dir);
                continue;
            }

            if !WATCH_STAYS_ON_PATH && self.source_dirs.remove(&dir) {
                let _ = self.unwatch(&dir);
            }

            match seen {
                Some(id) => self.dir_ids.insert(dir.clone(), id),
                None => self.dir_ids.remove(&dir),
            };
            self.note_change(Instant::now());
            present_before.insert(dir, known.is_some());
        }

        if present_before.is_empty() && !retry {
            return;
        }

        let watched_before = self.source_dirs.clone();
        self.resync_targets();

        for dir in self.source_dirs.difference(&watched_before) {
            present_before.entry(dir.clone()).or_insert(false);
        }

        self.report_sources_in(&present_before);
    }

    /// Report each source in `dirs` as created when it is there now, since a save made before the
    /// watch sent no event.
    ///
    /// One that is not there is reported as deleted, but only when its directory was there before,
    /// as the value in `dirs` says.
    fn report_sources_in(&mut self, dirs: &HashMap<PathBuf, bool>) {
        for source in self.sources.values() {
            let mut held_by = std::iter::once(&source.key)
                .chain(source.target.as_ref())
                .filter_map(|key| dirs.get(key.parent()?))
                .peekable();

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

            if kind == FileEventKind::Created {
                self.appeared.insert(source.key.clone());
            }

            self.batch.add(FileEvent {
                path: source.key.clone(),
                kind,
                source: Some(source.key.clone()),
            });
        }
    }

    fn note_change(&mut self, at: Instant) {
        self.changes.changed = self.changes.changed.max(Some(at));
    }

    /// The sources that `path`, in normal form, names by either key.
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
    /// A source directory that was replaced or has appeared since the last look is watched here.
    pub fn poll(&mut self) -> Option<Vec<FileEvent>> {
        let mut resync = false;
        let mut parents: HashMap<PathBuf, PathBuf> = HashMap::new();

        while let Ok((at, result)) = self.receiver.try_recv() {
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
                        || self.source_dirs.contains(&path))
                {
                    self.note_change(at);
                }

                let is_ended = matches!(
                    event.kind,
                    EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
                );
                if !WATCH_STAYS_ON_PATH && is_ended && self.source_dirs.contains(&path) {
                    self.ended_dirs.insert(path.clone());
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

                // An event on a source's own path, under any spelling, can move its second key.
                if sources.iter().any(|source| {
                    spelling::fold(source.as_os_str()) == spelling::fold(normal.as_os_str())
                }) {
                    resync = true;
                }

                // A target can itself be made as a link, which moves the second key one further.
                if is_structural && !sources.is_empty() {
                    resync = true;
                    self.appeared.extend(sources.iter().cloned());
                    self.note_change(at);
                }

                let by_pattern = by_pattern && self.rule.admits(&normal);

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
                    self.batch.add(FileEvent {
                        path: path.clone(),
                        kind,
                        source: Some(source),
                    });
                }
            }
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

    /// Recompute the target of every source after an event on a link or a change of a directory.
    ///
    /// A link can be created, deleted, or repointed, so its second key follows it. A directory can
    /// come back as a link, and events then name the files in it by their real path.
    fn resync_targets(&mut self) {
        for source in self.sources.values_mut() {
            source.target = crate::paths::link_target(&source.key).or_else(|| {
                let real = normalize(&source.key);
                (real != source.key).then_some(real)
            });
        }

        self.reindex();
        let logged = self.unwatched_dirs.clone();

        for issue in self.sync_source_dirs() {
            if !logged.contains(&issue.dir) {
                tracing::warn!(
                    dir = %issue.dir.display(),
                    error = %issue.error,
                    "cannot watch the directory of a source yet"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{volume, PatternSet};
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    fn watcher() -> Watcher {
        Watcher::new(WatcherConfig {
            debounce: Duration::from_millis(30),
            ..Default::default()
        })
        .unwrap()
    }

    /// Poll until some batch satisfies `found`, or fail after a generous wait.
    fn wait_for(
        watcher: &mut Watcher,
        patterns: &PatternSet,
        mut found: impl FnMut(&[FileEvent]) -> bool,
    ) {
        watcher.set_patterns(vec![patterns.clone()]);

        let deadline = Instant::now() + Duration::from_secs(15);

        while Instant::now() < deadline {
            if let Some(events) = watcher.poll() {
                if found(&events) {
                    return;
                }
            }

            std::thread::sleep(Duration::from_millis(25));
        }

        panic!("the expected event never arrived");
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
        assert_eq!(watcher.source_dirs, HashSet::from([first_dir.clone()]));

        watcher.set_sources(&[second_dir.join("b")]);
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
}
