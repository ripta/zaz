//! A way for tests to hold a call into the file watch backend, or to make it fail.
//!
//! A slow or broken backend cannot be asked for, so a test stands a [`Gate`] in front of it. The
//! module is compiled only for tests and under the `testing` feature, which no build of the `zaz`
//! binary turns on by itself.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// Names a named pipe. Every backend call of the process waits until something has opened the pipe
/// for writing and closed it again. It lets a test hold the calls of a daemon it spawned.
pub const GATE_PIPE_VAR: &str = "ZAZ_TEST_WATCH_GATE";

/// Only a failing test waits this out.
const LIMIT: Duration = Duration::from_secs(30);

/// One call into the backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    Watch(PathBuf),
    Unwatch(PathBuf),
}

impl Call {
    fn path(&self) -> &Path {
        match self {
            Self::Watch(path) | Self::Unwatch(path) => path,
        }
    }
}

#[derive(Default)]
struct State {
    is_held: bool,

    /// The calls that wait at the gate now.
    waiting: usize,

    /// How many of the next calls fail.
    failures: usize,

    calls: Vec<Call>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn pass(&self, call: &Call) -> Result<(), notify::Error> {
        let mut state = self.lock();
        state.calls.push(call.clone());
        state.waiting += 1;
        self.changed.notify_all();

        while state.is_held {
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        state.waiting -= 1;

        if state.failures == 0 {
            return Ok(());
        }
        state.failures -= 1;

        Err(notify::Error::new(notify::ErrorKind::WatchStartFailed))
    }
}

static GATES: Mutex<Vec<(PathBuf, Arc<Shared>)>> = Mutex::new(Vec::new());

fn gates() -> MutexGuard<'static, Vec<(PathBuf, Arc<Shared>)>> {
    GATES.lock().unwrap_or_else(|e| e.into_inner())
}

/// Stands in front of every backend call for one directory, in the whole process.
///
/// Dropping it lets every held call go.
pub struct Gate {
    dir: PathBuf,
    shared: Arc<Shared>,
}

impl Gate {
    /// An open gate, which only records the calls. The directory need not exist yet.
    pub fn at(dir: &Path) -> Self {
        let dir = crate::paths::resolve_dir(dir);
        let shared = Arc::new(Shared::default());
        gates().push((dir.clone(), Arc::clone(&shared)));

        Self { dir, shared }
    }

    /// A gate that holds the first call that reaches it.
    pub fn held_at(dir: &Path) -> Self {
        let gate = Self::at(dir);
        gate.hold();
        gate
    }

    /// Hold every call from here on.
    pub fn hold(&self) {
        self.shared.lock().is_held = true;
    }

    /// Let every held call go on, and every later one through.
    pub fn release(&self) {
        self.shared.lock().is_held = false;
        self.shared.changed.notify_all();
    }

    /// Make the next `count` calls fail as an event stream that does not start does. They never
    /// reach the real backend.
    pub fn fail_next(&self, count: usize) {
        self.shared.lock().failures = count;
    }

    /// Block until a call waits at the gate.
    pub fn wait_for_held_call(&self) {
        let (state, _) = self
            .shared
            .changed
            .wait_timeout_while(self.shared.lock(), LIMIT, |state| state.waiting == 0)
            .unwrap_or_else(|e| e.into_inner());

        assert!(state.waiting > 0, "no call reached {}", self.dir.display());
    }

    /// Every call so far.
    pub fn calls(&self) -> Vec<Call> {
        self.shared.lock().calls.clone()
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        gates().retain(|(_, shared)| !Arc::ptr_eq(shared, &self.shared));
        self.release();
    }
}

/// Wait for each gate that `call` has to pass, just before the backend gets it.
pub(crate) fn enter(call: Call) -> Result<(), notify::Error> {
    pass_pipe().map_err(notify::Error::io)?;

    let dir = crate::paths::resolve_dir(call.path());
    let gate = gates()
        .iter()
        .find(|(gated, _)| *gated == dir)
        .map(|(_, shared)| Arc::clone(shared));

    match gate {
        Some(shared) => shared.pass(&call),
        None => Ok(()),
    }
}

fn pass_pipe() -> io::Result<()> {
    static HAS_PASSED: AtomicBool = AtomicBool::new(false);

    let Some(pipe) = std::env::var_os(GATE_PIPE_VAR) else {
        return Ok(());
    };
    if HAS_PASSED.load(Ordering::Acquire) {
        return Ok(());
    }

    std::fs::read(pipe)?;
    HAS_PASSED.store(true, Ordering::Release);

    Ok(())
}
