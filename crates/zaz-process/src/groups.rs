//! A shared record of the process groups of commands that are running.
//!
//! Each run-to-completion command lives in a process group of its own, so a terminal's Ctrl+C
//! reaches none of them. A caller that must stop them on its own interrupt keeps this registry.
//!
//! A command is reserved before it is handed to the runtime, and its group is tracked once it
//! spawns. A stop latches its signal. A command that reaches its spawn after the latch does not
//! spawn, and a group tracked after it is signalled at once, under the same lock as the insert.
//! The registry stays non-empty while any reservation is held, so a waiter never misses a command
//! that has yet to spawn.
//!
//! A run tracked with [`crate::StreamingRun::tracked_in`] keeps its group recorded, and its leader
//! unreaped, while a stop may still have a signal to send. The group ID cannot be recycled
//! meanwhile, so the stop's SIGKILL reaches a member that outlived the leader.

use nix::sys::signal::Signal;
use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::SignalHandler;

/// The process groups of the commands that are running now, and the commands about to run.
#[derive(Debug, Clone, Default)]
pub struct GroupRegistry {
    state: Arc<Mutex<State>>,
}

#[derive(Debug, Default)]
struct State {
    groups: HashSet<u32>,
    reserved: usize,

    /// The strongest signal a stop has sent. SIGKILL is never replaced by SIGTERM.
    stop: Option<Signal>,
}

/// Removes its group from the registry when dropped.
#[derive(Debug)]
pub struct GroupGuard {
    state: Arc<Mutex<State>>,
    pgid: u32,
}

/// Holds a place in the registry for a command that has not spawned yet. Released when dropped.
#[derive(Debug)]
pub struct Reservation {
    state: Arc<Mutex<State>>,
}

impl GroupRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Hold a place for a command about to be handed to the runtime, until the reservation drops.
    pub fn reserve(&self) -> Reservation {
        lock(&self.state).reserved += 1;

        Reservation {
            state: Arc::clone(&self.state),
        }
    }

    /// Record a running group until the guard drops. A group tracked after a stop gets the stop's
    /// signal at once.
    pub fn track(&self, pgid: u32) -> GroupGuard {
        let mut state = lock(&self.state);
        state.groups.insert(pgid);

        if let Some(signal) = state.stop {
            let _ = SignalHandler::send_to_group(pgid as i32, signal);
        }

        GroupGuard {
            state: Arc::clone(&self.state),
            pgid,
        }
    }

    /// Whether a stop has been requested. A command that has not spawned yet must not spawn.
    pub fn is_stopping(&self) -> bool {
        lock(&self.state).stop.is_some()
    }

    /// Whether no group is recorded and no command is reserved.
    pub fn is_empty(&self) -> bool {
        let state = lock(&self.state);

        state.groups.is_empty() && state.reserved == 0
    }

    /// The recorded groups, in no particular order.
    pub fn pgids(&self) -> Vec<u32> {
        lock(&self.state).groups.iter().copied().collect()
    }

    /// Send SIGTERM to every recorded group, and to every group tracked from now on.
    ///
    /// A tracked run whose leader has exited then waits for [`GroupRegistry::kill`] while a
    /// member of its group holds its output open. Follow a `terminate` with a `kill` once the
    /// grace period is over.
    pub fn terminate(&self) {
        self.signal(Signal::SIGTERM);
    }

    /// Send SIGKILL to every recorded group, and to every group tracked from now on.
    pub fn kill(&self) {
        self.signal(Signal::SIGKILL);
    }

    fn signal(&self, signal: Signal) {
        let mut state = lock(&self.state);
        if state.stop != Some(Signal::SIGKILL) {
            state.stop = Some(signal);
        }

        for pgid in state.groups.iter() {
            let _ = SignalHandler::send_to_group(*pgid as i32, signal);
        }
    }
}

impl GroupGuard {
    /// The strongest signal a stop has sent to this group, if any.
    pub fn stop(&self) -> Option<Signal> {
        lock(&self.state).stop
    }

    /// Remove the group from the registry, and return the strongest signal a stop sent it.
    ///
    /// Both happen under one lock. A stop that lands later no longer signals this group, and one
    /// that landed earlier is always reported.
    pub fn release(self) -> Option<Signal> {
        let mut state = lock(&self.state);
        state.groups.remove(&self.pgid);

        state.stop
    }
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        lock(&self.state).groups.remove(&self.pgid);
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut state = lock(&self.state);
        state.reserved = state.reserved.saturating_sub(1);
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::Command;

    #[test]
    fn a_guard_removes_its_group_when_dropped() {
        let registry = GroupRegistry::new();
        assert!(registry.is_empty());

        let guard = registry.track(4_000_000);
        assert!(!registry.is_empty());

        drop(guard);
        assert!(registry.is_empty());
    }

    /// A run decides whether to send the last signal from what `release` returns. Catches a
    /// release that forgets the stop, or one that leaves its group recorded.
    #[test]
    fn a_released_guard_reports_the_stop_and_leaves_the_registry() {
        let registry = GroupRegistry::new();

        assert_eq!(registry.track(4_000_000).release(), None);
        assert!(registry.is_empty());

        // The stop signals whatever is tracked after it, so the group has to be one this test owns.
        let mut child = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();

        registry.terminate();
        let guard = registry.track(child.id());
        assert_eq!(guard.stop(), Some(Signal::SIGTERM));
        assert_eq!(guard.release(), Some(Signal::SIGTERM));
        assert!(registry.is_empty());

        child.wait().unwrap();
    }

    /// Catches a waiter that sees an empty registry while a command is still on its way to spawn.
    #[test]
    fn a_reservation_keeps_the_registry_non_empty_until_dropped() {
        let registry = GroupRegistry::new();

        let reservation = registry.reserve();
        assert!(!registry.is_empty());
        assert!(registry.pgids().is_empty());

        drop(reservation);
        assert!(registry.is_empty());
    }

    /// A group that registers after a stop still gets its signal, and a later SIGTERM never
    /// downgrades a SIGKILL. Catches a stop that reaches only the groups recorded when it ran.
    #[test]
    fn a_group_tracked_after_a_stop_gets_the_strongest_signal_sent() {
        for (stops, expected) in [
            (&[Signal::SIGTERM][..], libc::SIGTERM),
            (&[Signal::SIGKILL, Signal::SIGTERM][..], libc::SIGKILL),
        ] {
            let registry = GroupRegistry::new();
            for stop in stops {
                match stop {
                    Signal::SIGKILL => registry.kill(),
                    _ => registry.terminate(),
                }
            }
            assert!(registry.is_stopping());

            let mut child = Command::new("sleep")
                .arg("30")
                .process_group(0)
                .spawn()
                .unwrap();
            let _guard = registry.track(child.id());

            let status = child.wait().unwrap();
            assert_eq!(status.signal(), Some(expected), "{stops:?}");
        }
    }
}
