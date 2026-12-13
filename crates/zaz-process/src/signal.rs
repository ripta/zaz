//! Signal handling utilities.

use nix::sys::signal::{self, Signal};
use nix::unistd::Pid;
use zaz_config::Signal as ConfigSignal;

/// Handles signal operations for processes.
pub struct SignalHandler;

impl SignalHandler {
    /// Convert a config signal to a nix signal.
    pub fn to_nix_signal(signal: ConfigSignal) -> Signal {
        match signal {
            ConfigSignal::Sigterm => Signal::SIGTERM,
            ConfigSignal::Sigint => Signal::SIGINT,
            ConfigSignal::Sighup => Signal::SIGHUP,
            ConfigSignal::Sigkill => Signal::SIGKILL,
            ConfigSignal::Sigquit => Signal::SIGQUIT,
            ConfigSignal::Sigusr1 => Signal::SIGUSR1,
            ConfigSignal::Sigusr2 => Signal::SIGUSR2,
        }
    }

    /// Send a signal to a process.
    pub fn send(pid: i32, sig: Signal) -> Result<(), nix::Error> {
        signal::kill(Pid::from_raw(pid), sig)
    }

    /// Send a signal to a process group (negative PID).
    pub fn send_to_group(pgid: i32, sig: Signal) -> Result<(), nix::Error> {
        signal::kill(Pid::from_raw(-pgid), sig)
    }

    /// Whether a process exists that this process could signal.
    pub fn is_alive(pid: i32) -> bool {
        signal::kill(Pid::from_raw(pid), None).is_ok()
    }

    /// Whether a process group still has a member this process could signal.
    ///
    /// A group whose only members are unreaped zombies counts as gone. macOS answers the probe
    /// for such a group with EPERM, and Linux answers it with success until the leader is reaped.
    pub fn group_is_alive(pgid: i32) -> bool {
        signal::kill(Pid::from_raw(-pgid), None).is_ok()
    }
}
