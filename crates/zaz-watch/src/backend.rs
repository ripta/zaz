//! The `notify` backend, on a thread of its own.
//!
//! Any call into it can block for as long as the system likes. On macOS each change of the watch
//! set stops an event stream and starts another, and both wait on `fseventsd`. So the owner only
//! sends commands here, and reads the results when they come.

use crate::rule::Rule;
use notify::event::CreateKind;
use notify::{
    ErrorKind, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher as NotifyWatcher,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Instant;
use walkdir::WalkDir;

/// An event or an error of the backend, with the time it was delivered.
pub(crate) type Delivery = (Instant, notify::Result<notify::Event>);

/// Something to do with the watch set. Each is answered by one [`Done`], in the order sent.
#[derive(Debug)]
pub(crate) enum Command {
    /// Watch a directory and everything under it.
    WatchTree(PathBuf),

    /// Watch the entries directly inside a directory.
    WatchDir(PathBuf),

    Unwatch(PathBuf),

    /// Watch all of these again, after the stream was lost.
    Restore {
        trees: Vec<PathBuf>,
        dirs: Vec<PathBuf>,
    },

    /// Report the files in new directories that `rule` matches, as if each had just been made.
    List {
        dirs: Vec<NewDir>,
        rule: Rule,
    },
}

/// A directory that arrived in a watched tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NewDir {
    pub(crate) path: PathBuf,

    /// Whether it was moved in. No event tells of the directories inside it then. A directory that
    /// was made has an event for each one.
    pub(crate) is_moved: bool,
}

/// How a command went. The directories are the ones a [`Command::Restore`] could not watch, while
/// the rest are watched again.
pub(crate) type Done = Result<Vec<(PathBuf, notify::Error)>, notify::Error>;

/// The owner's end of the thread.
///
/// The thread is never joined, so dropping this waits for nothing. A process may exit while the
/// thread is still inside a call, or is stopping the backend.
///
/// That has one cost. notify counts the live watched paths of the whole process, and gives them
/// back only once a backend has finished stopping.
pub(crate) struct Backend {
    commands: mpsc::Sender<Command>,
    pub(crate) done: mpsc::Receiver<Done>,
    is_dropped: Arc<AtomicBool>,
}

impl Backend {
    /// Start the thread, which makes the backend first. The first [`Done`] says how that went.
    pub(crate) fn spawn(events: mpsc::Sender<Delivery>) -> std::io::Result<Self> {
        let (commands, commands_rx) = mpsc::channel();
        let (done_tx, done) = mpsc::channel();
        let is_dropped = Arc::new(AtomicBool::new(false));

        thread::Builder::new().name("zaz-watch".into()).spawn({
            let is_dropped = Arc::clone(&is_dropped);
            move || run(events, &commands_rx, &done_tx, &is_dropped)
        })?;

        Ok(Self {
            commands,
            done,
            is_dropped,
        })
    }

    /// Queue a command. A thread that has ended drops it, and the owner learns that from `done`.
    pub(crate) fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        self.is_dropped.store(true, Ordering::Relaxed);
    }
}

fn run(
    events: mpsc::Sender<Delivery>,
    commands: &mpsc::Receiver<Command>,
    done: &mpsc::Sender<Done>,
    is_dropped: &AtomicBool,
) {
    let listed = events.clone();

    // Access events are never used, and inotify sends one for every directory a walk opens.
    // They are dropped here so that they never queue.
    let handler = move |result: notify::Result<notify::Event>| {
        if !matches!(&result, Ok(event) if event.kind.is_access()) {
            let _ = events.send((Instant::now(), result));
        }
    };

    // Linux gives a directory and the links to it one watch, and reports a save under one of
    // their names. With no link followed, that is always the real one, as on macOS.
    let options = notify::Config::default().with_follow_symlinks(false);
    let mut watcher = match RecommendedWatcher::new(handler, options) {
        Ok(watcher) => watcher,
        Err(error) => {
            let _ = done.send(Err(error));
            return;
        }
    };
    let _ = done.send(Ok(Vec::new()));

    // The commands still queued when the owner goes away are not worth the wait.
    while let Ok(command) = commands.recv() {
        if is_dropped.load(Ordering::Relaxed) {
            return;
        }

        let result = match command {
            Command::WatchTree(dir) => watch(&mut watcher, &dir, RecursiveMode::Recursive),
            Command::WatchDir(dir) => watch(&mut watcher, &dir, RecursiveMode::NonRecursive),
            Command::Unwatch(dir) => unwatch(&mut watcher, &dir),
            Command::Restore { trees, dirs } => {
                let _ = done.send(restore(&mut watcher, &trees, dirs));
                continue;
            }
            Command::List { dirs, rule } => {
                // notify answers only once it has dealt with the events it has read, so each
                // directory is watched by now. A file is then in the list or has its own event.
                let _ = watcher.watched_paths();
                list(&dirs, &rule, &listed, is_dropped);
                Ok(())
            }
        };
        let _ = done.send(result.map(|()| Vec::new()));
    }
}

/// A directory that cannot be read is left out. The failure to watch it was reported already.
fn list(dirs: &[NewDir], rule: &Rule, events: &mpsc::Sender<Delivery>, is_dropped: &AtomicBool) {
    for dir in dirs {
        let depth = if dir.is_moved { usize::MAX } else { 1 };
        let files = WalkDir::new(&dir.path)
            .max_depth(depth)
            .into_iter()
            .take_while(|_| !is_dropped.load(Ordering::Relaxed))
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_file() && rule.matches(entry.path()));

        for file in files {
            let event = Event::new(EventKind::Create(CreateKind::File)).add_path(file.into_path());
            let _ = events.send((Instant::now(), Ok(event)));
        }
    }
}

fn watch(watcher: &mut RecommendedWatcher, dir: &Path, mode: RecursiveMode) -> notify::Result<()> {
    #[cfg(any(test, feature = "testing"))]
    crate::testing::enter(crate::testing::Call::Watch(dir.to_path_buf()))?;

    watcher.watch(dir, mode)
}

fn unwatch(watcher: &mut RecommendedWatcher, dir: &Path) -> notify::Result<()> {
    #[cfg(any(test, feature = "testing"))]
    crate::testing::enter(crate::testing::Call::Unwatch(dir.to_path_buf()))?;

    watcher.unwatch(dir)
}

/// Watch everything again. notify still holds the paths whose stream did not start, and resumes from
/// the last event it delivered, so the first call that succeeds brings back every one of them.
fn restore(watcher: &mut RecommendedWatcher, trees: &[PathBuf], dirs: Vec<PathBuf>) -> Done {
    for tree in trees {
        watch(watcher, tree, RecursiveMode::Recursive)?;
    }

    let mut unwatched = Vec::new();
    for dir in dirs {
        match watch(watcher, &dir, RecursiveMode::NonRecursive) {
            Ok(()) => {}
            Err(error) if stops_everything(&error) => return Err(error),
            Err(error) => unwatched.push((dir, error)),
        }
    }

    Ok(unwatched)
}

/// Whether `error` says that the event stream did not start again, so that nothing is watched now.
/// Any other error is about one path, and leaves the other watches as they were.
///
/// Only FSEvents has one stream for every path. notify passes on a failure to start its thread as an
/// I/O error, and a thread that died as a generic one.
pub(crate) fn stops_everything(error: &notify::Error) -> bool {
    let is_thread_failure = matches!(error.kind, ErrorKind::Io(_) | ErrorKind::Generic(_));

    matches!(error.kind, ErrorKind::WatchStartFailed)
        || (cfg!(target_os = "macos") && is_thread_failure)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Gate;
    use std::time::Duration;

    /// Only a drop that waits for the backend reaches this.
    const LIMIT: Duration = Duration::from_secs(10);

    /// Catches an owner that waits for a slow backend when it lets go of it, or a backend that is
    /// never dropped.
    #[test]
    fn a_drop_does_not_wait_for_a_backend_that_is_held_up() {
        let tree = tempfile::tempdir().unwrap();
        let gate = Gate::held_at(tree.path());
        let (events, deliveries) = mpsc::channel();
        let backend = Backend::spawn(events).unwrap();
        backend.send(Command::WatchTree(tree.path().to_path_buf()));
        gate.wait_for_held_call();

        let (returned_tx, returned) = mpsc::channel();
        thread::spawn(move || {
            drop(backend);
            let _ = returned_tx.send(());
        });
        returned
            .recv_timeout(LIMIT)
            .expect("the drop waited for the value");

        // The backend holds the only sender of the events.
        gate.release();
        let deadline = Instant::now() + LIMIT;
        while !matches!(deliveries.try_recv(), Err(mpsc::TryRecvError::Disconnected)) {
            assert!(Instant::now() < deadline, "the value was never dropped");
            thread::sleep(Duration::from_millis(5));
        }
    }
}
