//! Work run on a thread of its own, which the runtime does not wait for.

use std::sync::{Arc, Mutex};

/// Why detached work has no result of its own.
#[derive(Debug)]
pub(crate) enum DetachedError {
    Panicked,
    Spawn(std::io::Error),
}

/// Run `work` on its own detached thread and deliver its result to `done`.
///
/// The thread is detached, not a runtime blocking task, so the runtime can shut down while it
/// runs.
///
/// `done` runs exactly once. A panic in `work`, or a thread that cannot start, reaches it as an
/// error.
pub(crate) fn run<T, W, F>(name: &str, work: W, done: F)
where
    T: Send + 'static,
    W: FnOnce() -> T + Send + 'static,
    F: FnOnce(Result<T, DetachedError>) + Send + 'static,
{
    // A failed spawn drops the closure, and `done` with it. The slot keeps `done` reachable so the
    // failure can still be delivered.
    let slot = Arc::new(Mutex::new(Some(done)));
    let worker_slot = Arc::clone(&slot);

    let spawned = std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
                .map_err(|_| DetachedError::Panicked);

            if let Some(done) = take_done(&worker_slot) {
                done(result);
            }
        });

    if let Err(e) = spawned {
        if let Some(done) = take_done(&slot) {
            done(Err(DetachedError::Spawn(e)));
        }
    }
}

fn take_done<F>(slot: &Mutex<Option<F>>) -> Option<F> {
    slot.lock().ok().and_then(|mut slot| slot.take())
}
