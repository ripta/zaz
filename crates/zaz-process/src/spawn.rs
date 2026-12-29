//! Start a process in a new session on macOS, without a fork.
//!
//! macOS can kill a child between `fork` and `exec`, and such a child looks like a command that
//! failed. `posix_spawn` forks nothing. The standard library uses it too, but not for a process
//! that needs a session of its own. So a launched daemon starts here.
//!
//! So does the helper that a command in a PTY starts through. See [`crate::pty_helper`].
//!
//! The unsafe code of the start is all in this module, behind a safe API.

use std::ffi::{CString, OsStr, OsString};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::ExitStatus;
use std::ptr;
use std::sync::{PoisonError, RwLock, RwLockReadGuard};

use nix::fcntl::{fcntl, FcntlArg, FdFlag};

use crate::pty_command::DEFAULT_SIGNALS;

/// Start the process in a new session. It is in `sys/spawn.h`, and the libc crate lacks it.
const POSIX_SPAWN_SETSID: libc::c_int = 0x0400;

/// Held for reading by each start of a process, and for writing by [`uninherited`].
static STARTS: RwLock<()> = RwLock::new(());

/// Keep [`uninherited`] waiting for as long as the guard lives. Each start of a process holds it.
pub(crate) fn starting() -> RwLockReadGuard<'static, ()> {
    STARTS.read().unwrap_or_else(PoisonError::into_inner)
}

/// Open descriptors with `open`, which marks them close-on-exec only once they exist.
///
/// macOS has no call that does both. A process started in between would inherit them, and hold
/// them open for as long as it runs. A reader of such a pipe would then wait on a stranger.
pub(crate) fn uninherited<T>(open: impl FnOnce() -> T) -> T {
    let _alone = STARTS.write().unwrap_or_else(PoisonError::into_inner);
    open()
}

/// A pipe, as its read end and its write end, that no process zaz starts inherits by accident.
pub(crate) fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    uninherited(|| {
        let (read_end, write_end) = nix::unistd::pipe()?;
        for end in [&read_end, &write_end] {
            fcntl(end, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
        }

        Ok((read_end, write_end))
    })
}

/// The descriptor that [`SessionSpawn::spawn_reporting`] gives the process.
pub(crate) const REPORT: libc::c_int = 3;

/// What a process is started with. It leads a new session, and SIGPIPE has its default action.
pub(crate) struct SessionSpawn<'a> {
    /// The file to run.
    pub(crate) program: &'a Path,

    /// The arguments, from `argv[0]` on.
    pub(crate) args: &'a [&'a OsStr],

    /// The complete environment. Nothing is inherited.
    pub(crate) env: &'a [(OsString, OsString)],

    /// Its stdin, stdout, and stderr.
    pub(crate) stdio: [BorrowedFd<'a>; 3],
}

impl SessionSpawn<'_> {
    /// Start the process, and return its pid. The caller has to reap it.
    pub(crate) fn spawn(&self) -> io::Result<u32> {
        self.start(None)
    }

    /// Start the process with `report` as its descriptor [`REPORT`], and return its pid. The caller
    /// has to reap it.
    ///
    /// It gets no descriptor but these four. No signal is blocked, and those a command in a PTY
    /// starts with have their default action.
    pub(crate) fn spawn_reporting(&self, report: BorrowedFd) -> io::Result<u32> {
        self.start(Some(report))
    }

    fn start(&self, report: Option<BorrowedFd>) -> io::Result<u32> {
        let program = c_string(self.program.as_os_str())?;
        let args = self
            .args
            .iter()
            .map(|arg| c_string(arg))
            .collect::<io::Result<Vec<_>>>()?;
        let env = self
            .env
            .iter()
            .map(|(key, value)| {
                let mut variable = key.clone();
                variable.push("=");
                variable.push(value);
                c_string(&variable)
            })
            .collect::<io::Result<Vec<_>>>()?;
        let argv = pointers(&args);
        let envp = pointers(&env);

        let mut attributes = Attributes::new()?;
        let mut actions = FileActions::new()?;

        // A copy of a descriptor whose number is itself a target, held until the spawn is over.
        let mut copies: Vec<OwnedFd> = Vec::new();

        for (target, file) in (0..).zip(self.stdio.iter().chain(&report)) {
            // An earlier target would overwrite it before it is copied into place.
            let source = if file.as_raw_fd() <= REPORT {
                copies.push(copy_past_targets(file)?);
                copies[copies.len() - 1].as_raw_fd()
            } else {
                file.as_raw_fd()
            };

            actions.duplicate(source, target)?;
        }

        match report {
            None => attributes.start_session(&[libc::SIGPIPE], 0)?,
            Some(_) => attributes.start_session(
                &DEFAULT_SIGNALS,
                libc::POSIX_SPAWN_SETSIGMASK | libc::POSIX_SPAWN_CLOEXEC_DEFAULT,
            )?,
        }

        let _starting = starting();
        let mut pid: libc::pid_t = 0;

        // SAFETY: `program` and every string `argv` and `envp` point at are NUL-terminated, and
        // both arrays end in a null pointer. They, the attributes, and the actions all outlive the
        // call, which writes to nothing but `pid`.
        //
        // `posix_spawnp` has `/bin/sh` run a script with no `#!` line, where `posix_spawn` refuses
        // it. It searches `PATH` only for a program with no slash.
        let result = unsafe {
            libc::posix_spawnp(
                &mut pid,
                program.as_ptr(),
                &actions.0,
                &attributes.0,
                argv.as_ptr(),
                envp.as_ptr(),
            )
        };
        check(result)?;

        Ok(pid as u32)
    }
}

/// A copy of `file` with a number above [`REPORT`].
fn copy_past_targets(file: &BorrowedFd) -> io::Result<OwnedFd> {
    let copy = fcntl(file, FcntlArg::F_DUPFD_CLOEXEC(REPORT + 1))?;

    // SAFETY: the call just made the descriptor, and nothing else knows of it.
    Ok(unsafe { OwnedFd::from_raw_fd(copy) })
}

/// The error the standard library gives for the same mistake.
fn c_string(text: &OsStr) -> io::Result<CString> {
    CString::new(text.as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "nul byte found in provided data",
        )
    })
}

/// The null-terminated array of pointers that C takes. It is valid for as long as `strings` is.
fn pointers(strings: &[CString]) -> Vec<*mut libc::c_char> {
    strings
        .iter()
        .map(|string| string.as_ptr().cast_mut())
        .chain([ptr::null_mut()])
        .collect()
}

/// The `posix_spawn` functions return their error, and leave `errno` alone.
fn check(result: libc::c_int) -> io::Result<()> {
    match result {
        0 => Ok(()),
        error => Err(io::Error::from_raw_os_error(error)),
    }
}

/// Spawn attributes, freed when dropped.
struct Attributes(libc::posix_spawnattr_t);

impl Attributes {
    fn new() -> io::Result<Self> {
        let mut raw: libc::posix_spawnattr_t = ptr::null_mut();

        // SAFETY: `raw` is writable. The value is only used further when this succeeds.
        check(unsafe { libc::posix_spawnattr_init(&mut raw) })?;

        Ok(Self(raw))
    }

    /// Have the process lead a new session, with the default action for `signals`. An empty signal
    /// mask is set for when `flags` ask for one.
    fn start_session(&mut self, signals: &[libc::c_int], flags: libc::c_int) -> io::Result<()> {
        let blocked = signal_set(&[])?;
        let signals = signal_set(signals)?;

        // SAFETY: `new` initialized the attributes, and `signals` is an initialized signal set
        // that the call copies.
        check(unsafe { libc::posix_spawnattr_setsigdefault(&mut self.0, &signals) })?;

        // SAFETY: as above, for `blocked`.
        check(unsafe { libc::posix_spawnattr_setsigmask(&mut self.0, &blocked) })?;

        let flags = POSIX_SPAWN_SETSID | libc::POSIX_SPAWN_SETSIGDEF | flags;

        // SAFETY: `new` initialized the attributes. Every flag fits the short that C takes.
        check(unsafe { libc::posix_spawnattr_setflags(&mut self.0, flags as libc::c_short) })
    }
}

fn signal_set(signals: &[libc::c_int]) -> io::Result<libc::sigset_t> {
    let mut set: libc::sigset_t = 0;

    // SAFETY: `set` is a valid, writable signal set.
    if unsafe { libc::sigemptyset(&mut set) } == -1 {
        return Err(io::Error::last_os_error());
    }

    for signal in signals {
        // SAFETY: `set` is a valid signal set that `sigemptyset` initialized.
        if unsafe { libc::sigaddset(&mut set, *signal) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }

    Ok(set)
}

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: `new` initialized the attributes, and nothing uses them after this.
        unsafe {
            libc::posix_spawnattr_destroy(&mut self.0);
        }
    }
}

/// What the new process does with its descriptors before the program runs. Freed when dropped.
struct FileActions(libc::posix_spawn_file_actions_t);

impl FileActions {
    fn new() -> io::Result<Self> {
        let mut raw: libc::posix_spawn_file_actions_t = ptr::null_mut();

        // SAFETY: `raw` is writable. The value is only used further when this succeeds.
        check(unsafe { libc::posix_spawn_file_actions_init(&mut raw) })?;

        Ok(Self(raw))
    }

    fn duplicate(&mut self, source: libc::c_int, target: libc::c_int) -> io::Result<()> {
        // SAFETY: `new` initialized the actions. The numbers are only used in the new process,
        // where a bad one fails the spawn.
        check(unsafe { libc::posix_spawn_file_actions_adddup2(&mut self.0, source, target) })
    }
}

impl Drop for FileActions {
    fn drop(&mut self) {
        // SAFETY: `new` initialized the actions, and nothing uses them after this.
        unsafe {
            libc::posix_spawn_file_actions_destroy(&mut self.0);
        }
    }
}

/// A started process that this handle alone waits on, as a `std::process::Child` is.
///
/// Dropping it leaves the process running, and has it reaped once it exits.
#[derive(Debug)]
pub(crate) struct Process {
    pid: u32,
    state: State,
}

#[derive(Debug, Clone, Copy)]
enum State {
    /// Not reaped. The pid is its own, whether or not it has exited.
    Unreaped,

    Reaped(ExitStatus),

    /// Something else reaped it. The pid may name another process by now.
    Lost,
}

impl Process {
    pub(crate) fn new(pid: u32) -> Self {
        Self {
            pid,
            state: State::Unreaped,
        }
    }

    pub(crate) fn id(&self) -> u32 {
        self.pid
    }

    /// How the process ended, or None while it runs. An error means that its status is lost, and
    /// that it is gone.
    pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.reap(libc::WNOHANG)
    }

    /// Wait for the process to end.
    pub(crate) fn wait(&mut self) -> io::Result<ExitStatus> {
        self.reap(0)?
            .ok_or_else(|| io::Error::other("a blocking wait returned with no status"))
    }

    /// Send SIGKILL, unless the process has been reaped.
    pub(crate) fn kill(&mut self) -> io::Result<()> {
        if self.try_wait()?.is_some() {
            return Ok(());
        }

        // It is unreaped, and only this handle reaps it. So the pid is still its own.
        crate::SignalHandler::send(self.pid as i32, nix::sys::signal::Signal::SIGKILL)
            .map_err(io::Error::from)
    }

    fn reap(&mut self, options: libc::c_int) -> io::Result<Option<ExitStatus>> {
        match self.state {
            State::Reaped(status) => return Ok(Some(status)),
            State::Lost => return Err(io::Error::from_raw_os_error(libc::ECHILD)),
            State::Unreaped => {}
        }

        match uninterrupted(|| wait_pid(self.pid, options)) {
            Ok(Some(status)) => {
                self.state = State::Reaped(status);
                Ok(Some(status))
            }
            Ok(None) => Ok(None),
            Err(e) => {
                if e.raw_os_error() == Some(libc::ECHILD) {
                    self.state = State::Lost;
                }
                Err(e)
            }
        }
    }
}

impl Drop for Process {
    /// A process that still runs is waited for on a thread of its own. The list of
    /// [`crate::reap_abandoned`] would not do, since only the daemon's engine works through it. A
    /// supervisor or a TUI has no engine.
    fn drop(&mut self) {
        if !matches!(self.try_wait(), Ok(None)) {
            return;
        }

        let pid = self.pid;
        let waiting = std::thread::Builder::new()
            .name("zaz-reap".to_string())
            .stack_size(64 * 1024)
            .spawn(move || {
                let _ = uninterrupted(|| wait_pid(pid, 0));
            });

        if let Err(e) = waiting {
            tracing::debug!(pid, error = %e, "nothing will reap a process that was let go");
        }
    }
}

/// Call `wait` again for as long as a signal interrupts it.
fn uninterrupted<T>(mut wait: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match wait() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

fn wait_pid(pid: u32, options: libc::c_int) -> io::Result<Option<ExitStatus>> {
    let mut status: libc::c_int = 0;

    // SAFETY: `status` is valid and writable for the whole call.
    match unsafe { libc::waitpid(pid as libc::pid_t, &mut status, options) } {
        0 => Ok(None),
        -1 => Err(io::Error::last_os_error()),
        _ => Ok(Some(ExitStatus::from_raw(status))),
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsFd;
    use std::process::{Child, Command};

    use nix::sys::signal::Signal;
    use nix::unistd::Pid;

    use super::*;

    fn sleeper() -> Child {
        Command::new("/bin/sleep").arg("30").spawn().unwrap()
    }

    /// End `child` with SIGTERM, and return the signal it died of. It is another one when an
    /// earlier signal reached it.
    fn died_of(mut child: Child) -> Option<i32> {
        crate::SignalHandler::send(child.id() as i32, Signal::SIGTERM).unwrap();
        child.wait().unwrap().signal()
    }

    /// The pid of a reaped process can name a stranger, which stands for it here. Catches a kill
    /// that goes by the pid alone.
    #[test]
    fn a_kill_after_the_process_is_reaped_signals_nothing() {
        for (state, killed) in [
            (State::Reaped(ExitStatus::from_raw(0)), true),
            (State::Lost, false),
        ] {
            let stranger = sleeper();
            let mut process = Process {
                pid: stranger.id(),
                state,
            };

            assert_eq!(process.kill().is_ok(), killed, "{state:?}");
            drop(process);

            assert_eq!(died_of(stranger), Some(libc::SIGTERM), "{state:?}");
        }
    }

    /// Catches a lost status that reads as a process still running, which a caller would wait on
    /// without end.
    #[test]
    fn a_status_something_else_took_is_an_error_every_time() {
        let mut child = sleeper();
        let mut process = Process::new(child.id());
        assert!(process.try_wait().unwrap().is_none());

        child.kill().unwrap();
        child.wait().unwrap();

        for _ in 0..2 {
            let error = process.try_wait().unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::ECHILD));
        }
        assert!(process.wait().is_err());
        assert!(matches!(process.state, State::Lost));
    }

    #[test]
    fn an_interrupted_wait_is_retried() {
        let mut calls = 0;

        let waited = uninterrupted(|| {
            calls += 1;

            match calls {
                1 => Err(io::Error::from_raw_os_error(libc::EINTR)),
                _ => Ok(calls),
            }
        });

        assert_eq!(waited.unwrap(), 2);
    }

    /// Catches a process that stays a zombie for as long as a supervisor or a TUI runs.
    #[test]
    fn a_process_let_go_while_running_is_reaped_once_it_exits() {
        let null = std::fs::File::open("/dev/null").unwrap();
        let pid = SessionSpawn {
            program: Path::new("/bin/sleep"),
            args: &["sleep", "30"].map(OsStr::new),
            env: &[],
            stdio: [null.as_fd(); 3],
        }
        .spawn()
        .unwrap();
        drop(Process::new(pid));

        let pid = Pid::from_raw(pid as i32);
        nix::sys::signal::kill(pid, Signal::SIGKILL).unwrap();

        // The signal probe finds a zombie, and nothing once it is reaped.
        for _ in 0..500 {
            if nix::sys::signal::kill(pid, None) == Err(nix::errno::Errno::ESRCH) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        panic!("nothing reaped the process");
    }

    #[test]
    fn a_nul_byte_anywhere_is_an_error() {
        let null = std::fs::File::open("/dev/null").unwrap();
        let bad = OsStr::new("a\0b");
        let good = OsStr::new("sh");
        let variable = |key: &str, value: &str| vec![(OsString::from(key), OsString::from(value))];

        for (program, arg, env) in [
            (bad, good, vec![]),
            (good, bad, vec![]),
            (good, good, variable("a\0b", "")),
            (good, good, variable("a", "a\0b")),
        ] {
            let error = SessionSpawn {
                program: Path::new(program),
                args: &[arg],
                env: &env,
                stdio: [null.as_fd(); 3],
            }
            .spawn()
            .unwrap_err();

            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert_eq!(error.to_string(), "nul byte found in provided data");
        }
    }
}
