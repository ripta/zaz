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
//!
//! A stop covers the whole registry, or one run through its [`RunStop`].

use nix::sys::signal::Signal;
use nix::unistd::{getpgid, Pid};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::Notify;

use crate::capture::leader_has_exited;
use crate::SignalHandler;

/// The process groups of the commands that are running now, and the commands about to run.
#[derive(Debug, Clone, Default)]
pub struct GroupRegistry {
    state: Arc<Mutex<State>>,
}

#[derive(Debug, Default)]
struct State {
    /// The recorded groups. The key is never reused, so a handle to a run that is over cannot
    /// reach a later run that was given the same group ID.
    groups: HashMap<u64, Tracked>,
    last_key: u64,
    reserved: usize,

    /// The strongest signal a stop of the registry has sent. SIGKILL is never replaced by
    /// SIGTERM.
    stop: Option<Signal>,
}

#[derive(Debug)]
struct Tracked {
    pgid: u32,

    /// The strongest signal a stop of this run alone has sent.
    stop: Option<Signal>,

    /// Set when a stop of the whole registry reaches this run while its command is still going.
    /// Shared with the run's handles, which outlive this entry.
    stopped_by_registry: Arc<AtomicBool>,

    /// Woken by a stop's SIGKILL. It stores the wake, so one sent before the run waits is kept.
    killed: Arc<Notify>,
}

impl Tracked {
    /// Send a stop's signal.
    fn stop_with(&self, signal: Signal) {
        let _ = self.send(signal);

        if signal == Signal::SIGKILL {
            self.killed.notify_one();
        }
    }

    /// Signal the run's group, and its leader by pid when the leader has moved to another group.
    ///
    /// The leader is unreaped while it is recorded, so its pid is still its own. The group it moved
    /// to is not signalled, since that one may belong to anything. The result is the leader's when
    /// it has moved, and the group's otherwise.
    fn send(&self, signal: Signal) -> Result<(), nix::Error> {
        let pid = self.pgid as i32;
        let sent = SignalHandler::send_to_group(pid, signal);

        match getpgid(Some(Pid::from_raw(pid))) {
            Ok(group) if group.as_raw() != pid => SignalHandler::send(pid, signal),
            _ => sent,
        }
    }

    /// Mark this run as stopped by the registry, unless its command had already ended on its own.
    fn claim(&self) {
        // A recorded leader is unreaped, so a failed check does not mean it is gone.
        if !leader_has_exited(self.pgid).unwrap_or(false) {
            self.stopped_by_registry.store(true, Ordering::SeqCst);
        }
    }
}

/// The stronger of two stops.
fn stronger(a: Option<Signal>, b: Option<Signal>) -> Option<Signal> {
    if a == Some(Signal::SIGKILL) || b.is_none() {
        a
    } else {
        b
    }
}

/// Removes its group from the registry when dropped.
#[derive(Debug)]
pub struct GroupGuard {
    state: Arc<Mutex<State>>,
    key: u64,
}

/// Stops one recorded run. It signals only while the run's group is recorded, which ends before
/// the leader is reaped, so it never reaches a recycled group ID.
#[derive(Debug, Clone)]
pub struct RunStop {
    state: Arc<Mutex<State>>,
    key: u64,
    pgid: u32,
    stopped_by_registry: Arc<AtomicBool>,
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
        state.last_key += 1;
        let key = state.last_key;
        let tracked = Tracked {
            pgid,
            stop: None,
            stopped_by_registry: Arc::default(),
            killed: Arc::default(),
        };

        if let Some(signal) = state.stop {
            tracked.claim();
            tracked.stop_with(signal);
        }
        state.groups.insert(key, tracked);

        GroupGuard {
            state: Arc::clone(&self.state),
            key,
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
        lock(&self.state)
            .groups
            .values()
            .map(|tracked| tracked.pgid)
            .collect()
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

        for tracked in state.groups.values() {
            tracked.claim();
            tracked.stop_with(signal);
        }
    }
}

impl GroupGuard {
    /// The strongest signal a stop has sent to this group, if any.
    pub fn stop(&self) -> Option<Signal> {
        lock(&self.state).stop_of(self.key)
    }

    /// Wait until a stop has sent this group SIGKILL. One waiter at a time is woken.
    pub(crate) async fn killed(&self) {
        let killed = lock(&self.state)
            .groups
            .get(&self.key)
            .map(|tracked| Arc::clone(&tracked.killed));

        match killed {
            Some(killed) => killed.notified().await,
            None => std::future::pending().await,
        }
    }

    /// A handle that stops this run alone. None once the group is no longer recorded.
    pub fn stopper(&self) -> Option<RunStop> {
        let state = lock(&self.state);
        let tracked = state.groups.get(&self.key)?;

        Some(RunStop {
            state: Arc::clone(&self.state),
            key: self.key,
            pgid: tracked.pgid,
            stopped_by_registry: Arc::clone(&tracked.stopped_by_registry),
        })
    }

    /// Remove the group from the registry, and return the strongest signal a stop sent it.
    ///
    /// Both happen under one lock. A stop that lands later no longer signals this group, and one
    /// that landed earlier is always reported.
    pub fn release(self) -> Option<Signal> {
        let mut state = lock(&self.state);
        let stop = state.stop_of(self.key);
        state.groups.remove(&self.key);

        stop
    }
}

impl State {
    fn stop_of(&self, key: u64) -> Option<Signal> {
        let own = self.groups.get(&key).and_then(|tracked| tracked.stop);

        stronger(self.stop, own)
    }
}

impl RunStop {
    /// The run's process group ID.
    pub fn pgid(&self) -> u32 {
        self.pgid
    }

    /// Whether [`GroupRegistry::terminate`] or [`GroupRegistry::kill`] reached this run before its
    /// command ended. It stays readable after the run is over.
    pub fn stopped_by_registry(&self) -> bool {
        self.stopped_by_registry.load(Ordering::SeqCst)
    }

    /// Whether the run's command is still going: its group is recorded, its leader has not
    /// exited, and no stop of the registry has begun.
    pub fn is_running(&self) -> bool {
        self.running(&lock(&self.state))
    }

    /// Send SIGTERM to this run's group, if its command is still going.
    ///
    /// `claim` runs before the signal, under the registry's lock. It records why the run is being
    /// stopped, and returns false to leave the run to a stop that claimed it first. Returns whether
    /// the signal was sent. Follow it with [`RunStop::kill`] once the grace period is over.
    pub fn terminate(&self, claim: impl FnOnce() -> bool) -> bool {
        let mut state = lock(&self.state);
        if !self.running(&state) || !claim() {
            return false;
        }

        self.signal(&mut state, Signal::SIGTERM);

        true
    }

    /// Send SIGKILL to this run's group, if it is still recorded. Members that outlived the
    /// leader get it too.
    pub fn kill(&self) {
        self.signal(&mut lock(&self.state), Signal::SIGKILL);
    }

    /// Send `signal` to the run's group while it is recorded, without stopping the run. The run's
    /// drain bound is left as it is.
    ///
    /// None once the group is no longer recorded. The run removes it before it reaps the leader,
    /// and the check and the signal share one lock, so the group ID is still the run's.
    pub(crate) fn signal_group(&self, signal: Signal) -> Option<Result<(), nix::Error>> {
        let state = lock(&self.state);

        state
            .groups
            .get(&self.key)
            .map(|tracked| tracked.send(signal))
    }

    fn running(&self, state: &State) -> bool {
        state.stop.is_none()
            && state.groups.contains_key(&self.key)
            // A recorded leader is unreaped, so a failed check does not mean it is gone.
            && !leader_has_exited(self.pgid).unwrap_or(false)
    }

    fn signal(&self, state: &mut State, signal: Signal) {
        let Some(tracked) = state.groups.get_mut(&self.key) else {
            return;
        };

        tracked.stop = stronger(tracked.stop, Some(signal));
        tracked.stop_with(signal);
    }
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        lock(&self.state).groups.remove(&self.key);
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

    /// A hook is killed through its group without its run counting as stopped, which would move the
    /// run's drain bound. Catches that, and a signal sent once the group is no longer recorded.
    #[test]
    fn signalling_a_group_is_no_stop_and_ends_with_its_release() {
        let registry = GroupRegistry::new();
        let mut child = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let guard = registry.track(child.id());
        let run = guard.stopper().unwrap();

        assert_eq!(run.signal_group(Signal::SIGKILL), Some(Ok(())));
        assert_eq!(guard.stop(), None);
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));

        drop(guard);
        assert_eq!(run.signal_group(Signal::SIGKILL), None);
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

    /// A run that ended on its own must not read as stopped by zaz. Catches a claim made for a
    /// leader that exited before the stop, and one missed for a run tracked after it.
    #[test]
    fn a_stop_of_the_registry_claims_only_the_runs_it_cut_short() {
        let sleeper = || {
            Command::new("sleep")
                .arg("30")
                .process_group(0)
                .spawn()
                .unwrap()
        };
        let registry = GroupRegistry::new();

        let mut running = sleeper();
        let mut over = Command::new("true").process_group(0).spawn().unwrap();
        while !leader_has_exited(over.id()).unwrap() {
            std::thread::yield_now();
        }

        let running_guard = registry.track(running.id());
        let over_guard = registry.track(over.id());
        let running_stop = running_guard.stopper().unwrap();
        let over_stop = over_guard.stopper().unwrap();
        assert!(!running_stop.stopped_by_registry());

        registry.terminate();

        let mut late = sleeper();
        let late_guard = registry.track(late.id());
        let late_stop = late_guard.stopper().unwrap();
        drop((running_guard, over_guard, late_guard));

        assert!(running_stop.stopped_by_registry());
        assert!(late_stop.stopped_by_registry());
        assert!(!over_stop.stopped_by_registry());

        for child in [&mut running, &mut over, &mut late] {
            child.wait().unwrap();
        }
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

    /// A child in a group of its own, killed and reaped however its test ends.
    struct Sleeper(std::process::Child);

    impl std::ops::Deref for Sleeper {
        type Target = std::process::Child;

        fn deref(&self) -> &std::process::Child {
            &self.0
        }
    }

    impl std::ops::DerefMut for Sleeper {
        fn deref_mut(&mut self) -> &mut std::process::Child {
            &mut self.0
        }
    }

    impl Drop for Sleeper {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn sleeper() -> Sleeper {
        Sleeper(
            Command::new("sleep")
                .arg("30")
                .process_group(0)
                .spawn()
                .unwrap(),
        )
    }

    fn wait_for_exit(pid: u32) {
        while !leader_has_exited(pid).unwrap() {
            std::thread::yield_now();
        }
    }

    /// Catches a stop of one run that reaches another run, or latches the whole registry.
    #[test]
    fn a_run_stop_signals_its_own_group_and_no_other() {
        let registry = GroupRegistry::new();
        let mut stopped = sleeper();
        let mut kept = sleeper();
        let stopped_guard = registry.track(stopped.id());
        let kept_guard = registry.track(kept.id());

        assert!(stopped_guard.stopper().unwrap().terminate(|| true));
        assert_eq!(stopped.wait().unwrap().signal(), Some(libc::SIGTERM));

        assert_eq!(stopped_guard.stop(), Some(Signal::SIGTERM));
        assert_eq!(kept_guard.stop(), None);
        assert!(!registry.is_stopping());
        assert!(kept.try_wait().unwrap().is_none());

        kept.kill().unwrap();
        kept.wait().unwrap();
    }

    /// Catches a stop that signals a group after its run left the registry, when the group ID may
    /// belong to a later run, and one that claims a run whose leader already exited.
    #[test]
    fn a_run_stop_does_nothing_once_the_run_is_over() {
        let registry = GroupRegistry::new();
        let mut child = sleeper();
        let guard = registry.track(child.id());
        let stop = guard.stopper().unwrap();
        assert_eq!(guard.release(), None);

        // The same group ID, recorded again the way a later run would record it.
        let later = registry.track(child.id());
        assert!(!stop.is_running());
        assert!(!stop.terminate(|| panic!("claimed a released run")));
        stop.kill();
        assert_eq!(later.stop(), None);
        assert!(child.try_wait().unwrap().is_none());

        child.kill().unwrap();
        wait_for_exit(child.id());
        let exited = later.stopper().unwrap();
        assert!(!exited.terminate(|| panic!("claimed an exited run")));

        child.wait().unwrap();
    }

    /// Catches a stop that signals before the reason is recorded, or over a reason that was there
    /// first, or during a stop of the whole registry.
    #[test]
    fn a_run_stop_is_claimed_before_it_signals_and_yields_to_an_earlier_stop() {
        let registry = GroupRegistry::new();
        let mut child = sleeper();
        let guard = registry.track(child.id());
        let stop = guard.stopper().unwrap();

        assert!(!stop.terminate(|| false));
        assert_eq!(guard.stop(), None);

        assert!(stop.terminate(|| {
            assert!(
                child.try_wait().unwrap().is_none(),
                "signalled before the claim"
            );
            true
        }));
        child.wait().unwrap();

        let mut other = sleeper();
        registry.kill();
        let other_guard = registry.track(other.id());
        let other_stop = other_guard.stopper().unwrap();
        assert!(!other_stop.terminate(|| panic!("claimed a run the registry is stopping")));
        assert_eq!(other_guard.stop(), Some(Signal::SIGKILL));
        other.wait().unwrap();
    }
}
