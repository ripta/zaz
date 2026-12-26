//! The one place zaz reaps a service's process, by pid.
//!
//! An exited leader is left a zombie until [`Leader::reap`] takes it. A zombie keeps its pid and
//! its process group ID from being handed to another process. So a caller may look at the leader
//! with [`Leader::has_exited`], signal its group, and only then reap it, and the signal cannot
//! reach a stranger.
//!
//! Nothing else may wait on the pid. A second waiter takes the status, and the pid may then name
//! another process.

use std::io;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

use crate::capture::leader_has_exited;

/// Pids of processes that were dropped while still running, to be reaped once they exit.
static ABANDONED: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// How a reaped process ended.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Ended {
    /// None when the status is lost, which happens when something else waited on the pid.
    pub(crate) status: Option<ExitStatus>,

    /// When zaz learned of the exit.
    pub(crate) at: Instant,
}

/// A spawned process that zaz alone reaps.
#[derive(Debug)]
pub(crate) struct Leader {
    pid: u32,
    ended: Option<Ended>,
}

impl Leader {
    pub(crate) fn new(pid: u32) -> Self {
        Self { pid, ended: None }
    }

    /// The pid, until the process is reaped. After that the number may name another process.
    pub(crate) fn id(&self) -> Option<u32> {
        match self.ended {
            None => Some(self.pid),
            Some(_) => None,
        }
    }

    /// Whether the process has exited. It is not reaped.
    pub(crate) fn has_exited(&self) -> bool {
        if self.ended.is_some() {
            return true;
        }

        match leader_has_exited(self.pid) {
            Ok(exited) => exited,
            // Something else reaped it, so it is certainly gone.
            Err(e) if e.raw_os_error() == Some(libc::ECHILD) => true,
            Err(e) => {
                tracing::warn!(pid = self.pid, error = %e, "could not look at a process");
                false
            }
        }
    }

    /// Reap the process if it has exited, and return how it ended.
    ///
    /// The first answer is kept, so every later call returns it.
    pub(crate) fn reap(&mut self) -> Option<Ended> {
        if self.ended.is_none() {
            self.ended = reap_with(self.pid, wait_nohang).map(|status| Ended {
                status,
                at: Instant::now(),
            });
        }

        self.ended
    }
}

impl Drop for Leader {
    fn drop(&mut self) {
        if self.reap().is_none() {
            abandoned().push(self.pid);
        }
    }
}

/// Reap each process that was dropped while running and has exited since.
///
/// Something long-running has to call this now and then, or each one stays a zombie.
pub fn reap_abandoned() {
    abandoned().retain(|&pid| reap_with(pid, wait_nohang).is_none());
}

fn abandoned() -> MutexGuard<'static, Vec<u32>> {
    ABANDONED.lock().unwrap_or_else(|e| e.into_inner())
}

/// Reap `pid` through `wait`. Returns None while the process runs, and `Some(None)` when its
/// status is lost.
fn reap_with(
    pid: u32,
    mut wait: impl FnMut(u32) -> io::Result<Option<ExitStatus>>,
) -> Option<Option<ExitStatus>> {
    loop {
        match wait(pid) {
            Ok(Some(status)) => return Some(Some(status)),
            Ok(None) => return None,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                tracing::warn!(pid, error = %e, "the exit status of a process was lost");
                return Some(None);
            }
        }
    }
}

/// `wait4` on one pid without blocking.
fn wait_nohang(pid: u32) -> io::Result<Option<ExitStatus>> {
    let mut status: libc::c_int = 0;

    // SAFETY: `status` is a valid, writable int for the whole call, and a null `rusage` asks for no
    // usage. `WNOHANG` makes the call return at once.
    let reaped = unsafe {
        libc::wait4(
            pid as libc::pid_t,
            &mut status,
            libc::WNOHANG,
            std::ptr::null_mut(),
        )
    };

    match reaped {
        0 => Ok(None),
        -1 => Err(io::Error::last_os_error()),
        _ => Ok(Some(ExitStatus::from_raw(status))),
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::time::Duration;

    use super::*;

    /// A spawned process whose std handle is dropped at once, so only a [`Leader`] reaps it.
    // The leader is what waits on it, by pid.
    #[allow(clippy::zombie_processes)]
    fn spawn(command: &str) -> Leader {
        let child = Command::new("/bin/sh")
            .args(["-c", command])
            .spawn()
            .unwrap();

        Leader::new(child.id())
    }

    fn until(mut done: impl FnMut() -> bool) {
        for _ in 0..500 {
            if done() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        panic!("timed out");
    }

    #[test]
    fn looking_at_an_exited_process_leaves_it_to_be_reaped() {
        let mut leader = spawn("exit 3");
        until(|| leader.has_exited());

        assert!(leader.has_exited(), "the first look reaped it");
        assert!(leader.id().is_some());

        let ended = leader.reap().expect("an exited process is reaped");
        assert_eq!(ended.status.and_then(|s| s.code()), Some(3));
        assert_eq!(leader.id(), None);
        assert_eq!(leader.reap().unwrap().at, ended.at);
    }

    #[test]
    fn a_process_reaped_elsewhere_has_exited_with_its_status_lost() {
        let mut leader = spawn("exit 3");
        let pid = leader.id().unwrap();
        nix::sys::wait::waitpid(nix::unistd::Pid::from_raw(pid as i32), None).unwrap();

        assert!(leader.has_exited());
        assert!(leader.reap().expect("it is gone").status.is_none());
    }

    #[test]
    fn an_interrupted_wait_is_retried() {
        let mut calls = 0;

        let ended = reap_with(1, |_| {
            calls += 1;

            match calls {
                1 => Err(io::Error::from_raw_os_error(libc::EINTR)),
                _ => Ok(Some(ExitStatus::from_raw(0))),
            }
        });

        assert_eq!(ended, Some(Some(ExitStatus::from_raw(0))));
        assert_eq!(calls, 2);
    }

    /// Catches a pid forgotten with its handle, which leaves a zombie for as long as zaz runs.
    #[test]
    fn a_process_dropped_while_running_is_reaped_once_it_dies() {
        let leader = spawn("sleep 30");
        let pid = leader.id().unwrap();
        drop(leader);

        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid as i32),
            nix::sys::signal::Signal::SIGKILL,
        )
        .unwrap();

        until(|| {
            reap_abandoned();
            matches!(leader_has_exited(pid), Err(e) if e.raw_os_error() == Some(libc::ECHILD))
        });
    }
}
