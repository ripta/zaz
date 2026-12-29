//! A value whose own drop may block for a long time.

use std::ops::{Deref, DerefMut};
use std::thread;

/// Holds a value, and drops it on a thread of its own, so that its owner does not wait.
///
/// The thread is never joined, so a process may exit while the drop is still running.
///
/// For the watcher backend this has one cost. notify counts the live watched paths of the whole
/// process, and gives them back only once a backend has finished stopping.
pub(crate) struct DetachedDrop<T: Send + 'static>(Option<T>);

impl<T: Send + 'static> DetachedDrop<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(Some(value))
    }
}

impl<T: Send + 'static> Deref for DetachedDrop<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.0.as_ref().expect("the value is only taken by drop")
    }
}

impl<T: Send + 'static> DerefMut for DetachedDrop<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.0.as_mut().expect("the value is only taken by drop")
    }
}

impl<T: Send + 'static> Drop for DetachedDrop<T> {
    fn drop(&mut self) {
        if let Some(value) = self.0.take() {
            // A spawn that fails drops the closure here, and the value with it. The owner then
            // waits for the value after all.
            let _ = thread::Builder::new()
                .name("zaz-watch-stop".into())
                .spawn(move || drop(value));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    /// Only a drop that waits for the value reaches this.
    const LIMIT: Duration = Duration::from_secs(10);

    /// A value whose drop blocks until the test lets it go.
    struct Gated {
        gate: mpsc::Receiver<()>,
        dropped: mpsc::Sender<()>,
    }

    impl Drop for Gated {
        fn drop(&mut self) {
            let _ = self.gate.recv();
            let _ = self.dropped.send(());
        }
    }

    /// Catches an owner that waits for a slow drop again, or a value that is never dropped.
    #[test]
    fn a_drop_does_not_wait_for_the_value_to_drop() {
        let (release, gate) = mpsc::channel();
        let (dropped_tx, dropped) = mpsc::channel();
        let (returned_tx, returned) = mpsc::channel();
        let held = DetachedDrop::new(Gated {
            gate,
            dropped: dropped_tx,
        });

        std::thread::spawn(move || {
            drop(held);
            let _ = returned_tx.send(());
        });

        returned
            .recv_timeout(LIMIT)
            .expect("the drop waited for the value");

        release.send(()).unwrap();
        dropped
            .recv_timeout(LIMIT)
            .expect("the value was never dropped");
    }
}
