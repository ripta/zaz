//! Process management for zaz.
//!
//! Handles command execution, process groups, signals, and PTY allocation.

mod ansi;
mod capture;
mod error;
mod executor;
mod groups;
mod launcher;
mod lines;
mod pty;
mod pty_command;
mod pty_helper;
mod reaper;
mod service;
mod shell;
mod signal;
#[cfg(target_os = "macos")]
mod spawn;
mod task;

pub use ansi::strip_ansi;
pub use capture::{
    capture, CancelHandle, CaptureError, CaptureSpec, Captured, KILL_GRACE, TERMINATE_GRACE,
};
pub use error::ProcessError;
pub use executor::{
    describe_signal, output_channel, CommandEnd, CommandOutput, Executor, OutputLine, SpawnHook,
    StreamingRun,
};
pub use groups::{GroupGuard, GroupRegistry, Reservation, RunStop};
pub use launcher::{DaemonLauncher, LaunchHandle};
pub use lines::{LineAssembler, LinePiece, LineSplit, MAX_LINE_BYTES};
pub use pty::{ManagedChild, OutputPipes};
pub use pty_helper::{serve_pty_helper, use_pty_helper};
pub use reaper::{reap_abandoned, Usage};
pub use service::{
    CleanupDoneGuard, CleanupRun, ExpiredDeadline, HookOutputGuard, HookRun, KillAction,
    LiveSilence, ReadyPoll, ReadyProbeRun, Service, ServiceExitInfo, ServiceState, StopEscalation,
};
pub use signal::SignalHandler;
pub use task::TaskRunner;
