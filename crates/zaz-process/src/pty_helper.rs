//! The helper that starts a command in a PTY on macOS, where a child can be killed between `fork`
//! and `exec`.
//!
//! `posix_spawn` forks nothing, but it cannot make a terminal the controlling one of the new
//! process. Only that process can. So zaz starts its own program with `posix_spawn`, and that copy
//! takes the terminal and then becomes the shell with `exec`. The pid stays the same, so a signal,
//! the wait, and the count of what the command used work as for any other.
//!
//! The helper gets the directory, the program, and its arguments as arguments of its own. The
//! environment of the command comes as the helper's environment, with [`ENV_MARK`] before each
//! name. So no variable of the command, such as `DYLD_INSERT_LIBRARIES`, acts on the helper, and
//! none that the helper's libraries set reaches the command.
//!
//! The helper answers on a close-on-exec pipe. [`READY`] comes first, and says that the program is
//! a helper at all. Then comes a failure, or the end of the pipe once the shell runs. Until that
//! end the start is not over, so nobody else ever sees the helper.
//!
//! The program on disk can go away or change while a daemon runs. One that does not know
//! [`ARGUMENT`] never answers [`READY`]. The command then starts with a fork, and the log says so.
//! [`ARGUMENT`] holds the version of all this, and has to change with it.
//!
//! Linux kills no such child, so there none of this is used.

use std::path::PathBuf;

/// Be the helper, when zaz started this process as one. Else note that this program can be.
///
/// A program whose services run in PTYs calls this first in `main`, before it starts a thread or
/// reads its arguments. Without it such a service starts with a fork. It does nothing on Linux.
pub fn serve_pty_helper() {
    #[cfg(target_os = "macos")]
    macos::serve();
}

/// Use `program` as the helper, in place of the running one. It has to call [`serve_pty_helper`].
/// It does nothing on Linux.
pub fn use_pty_helper(program: impl Into<PathBuf>) {
    let program = program.into();

    #[cfg(target_os = "macos")]
    macos::set_program(program);
    #[cfg(not(target_os = "macos"))]
    drop(program);
}

#[cfg(target_os = "macos")]
pub(crate) use macos::Helper;

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{CString, OsStr, OsString};
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::os::fd::{AsFd, FromRawFd};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::ptr;
    use std::sync::{Mutex, MutexGuard, PoisonError};
    use std::time::{Duration, Instant};

    use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
    use nix::sys::signal::Signal;

    use crate::pty_command::{close_others_on_exec, reset_signals, take_terminal, PtyCommand};
    use crate::spawn::{self, Process, SessionSpawn, REPORT};
    use crate::{shell, SignalHandler};

    /// The first argument of a helper. A person has no use for it, so no help or reference has it.
    const ARGUMENT: &str = "__zaz-pty-exec-1";

    /// Stands before the name of each variable. No name starts with it, so nothing looks one up.
    const ENV_MARK: u8 = b'=';

    /// What a helper answers before anything else.
    const READY: u8 = b'r';

    /// How long a helper gets to answer [`READY`]. macOS can check a new program for a while.
    const PATIENCE: Duration = Duration::from_secs(10);

    /// The length of a failure: its [`Step`], and the error of the system.
    const FAILURE_LEN: usize = 5;

    /// What a helper was doing when it failed.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[repr(u8)]
    enum Step {
        Directory = b'd',
        Terminal = b't',
        Exec = b'x',
    }

    static STATE: Mutex<State> = Mutex::new(State {
        program: None,
        warned: None,
        hung: None,
    });

    struct State {
        program: Option<PathBuf>,

        /// Why the helper could not be used, as the log said last. None once it works.
        warned: Option<String>,

        /// The file that never answered. It is not tried again, since each try holds up the daemon.
        hung: Option<FileId>,
    }

    /// Which file a path names, and its version: device, inode, and time of change.
    type FileId = (u64, u64, i64, i64);

    fn state() -> MutexGuard<'static, State> {
        STATE.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn file_id(path: &Path) -> Option<FileId> {
        let found = path.metadata().ok()?;
        Some((found.dev(), found.ino(), found.ctime(), found.ctime_nsec()))
    }

    pub(super) fn set_program(program: PathBuf) {
        *state() = State {
            program: Some(program),
            warned: None,
            hung: None,
        };
    }

    pub(super) fn serve() {
        let mut args = std::env::args_os().skip(1);

        if args.next().is_some_and(|first| first == ARGUMENT) {
            let args: Vec<OsString> = args.collect();

            // A person who types the argument has no such pipe, and gets the usual error.
            if let ([dir, program, args @ ..], true) = (&args[..], is_pipe(REPORT)) {
                become_command(Path::new(dir), program, args);
            }
        }

        // An absolute path, since the process may change its directory.
        if let Ok(program) = std::env::current_exe().and_then(std::path::absolute) {
            set_program(program);
        }
    }

    fn is_pipe(descriptor: libc::c_int) -> bool {
        // SAFETY: `stat` is plain integers, for which all zeroes is a value.
        let mut found: libc::stat = unsafe { std::mem::zeroed() };

        // SAFETY: `found` is valid and writable for the whole call. A closed descriptor is an error.
        let asked = unsafe { libc::fstat(descriptor, &mut found) };

        asked == 0 && found.st_mode & libc::S_IFMT == libc::S_IFIFO
    }

    /// Answer that this is a helper, and become `program`. Say why when that fails.
    fn become_command(dir: &Path, program: &OsStr, args: &[OsString]) -> ! {
        close_others_on_exec();

        // SAFETY: zaz gave this process the descriptor for this use, and nothing else knows of it.
        let mut report = unsafe { File::from_raw_fd(REPORT) };

        // Nobody waits for a command whose zaz is gone.
        if report.write_all(&[READY]).is_ok() {
            let (step, error) = take_over(dir, program, args);
            let _ = report.write_all(&encode(step, &error));
        }

        // SAFETY: the call ends the process. It skips exit handlers, which have nothing to do.
        unsafe { libc::_exit(127) }
    }

    /// Returns only when it fails.
    fn take_over(dir: &Path, program: &OsStr, args: &[OsString]) -> (Step, io::Error) {
        if let Err(e) = std::env::set_current_dir(dir) {
            return (Step::Directory, e);
        }
        if let Err(e) = take_terminal() {
            return (Step::Terminal, e);
        }

        // The runtime of Rust ignores SIGPIPE.
        if let Err(e) = reset_signals() {
            return (Step::Exec, e);
        }

        (Step::Exec, exec(program, args))
    }

    fn exec(program: &OsStr, args: &[OsString]) -> io::Error {
        let strings = std::iter::once(program)
            .chain(args.iter().map(OsString::as_os_str))
            .map(|text| CString::new(text.as_bytes()))
            .collect::<Result<Vec<_>, _>>();
        let Ok(strings) = strings else {
            return io::Error::from_raw_os_error(libc::EINVAL);
        };

        let argv: Vec<*const libc::c_char> = strings[1..]
            .iter()
            .map(|arg| arg.as_ptr())
            .chain([ptr::null()])
            .collect();
        let mut env = command_env();

        // SAFETY: this process has one thread, so nothing reads the environment meanwhile. The
        // array ends in a null pointer, and lives until the process is replaced or ends.
        unsafe {
            *libc::_NSGetEnviron() = env.as_mut_ptr();
        }

        // SAFETY: the program and every argument are NUL-terminated, the array ends in a null
        // pointer, and all of them outlive the call.
        //
        // `execvp` has `/bin/sh` run a script with no `#!` line. The program has a slash, so
        // nothing is searched.
        unsafe {
            libc::execvp(strings[0].as_ptr(), argv.as_ptr());
        }

        io::Error::last_os_error()
    }

    /// The environment of the command, as the null-terminated array that C takes.
    fn command_env() -> Vec<*mut libc::c_char> {
        let mut env = Vec::new();

        // SAFETY: the environment is a null-terminated array of NUL-terminated strings. This
        // process has one thread, so nothing changes it meanwhile. The mark is one byte, so the
        // string goes on after it.
        unsafe {
            let mut next = *libc::_NSGetEnviron();
            while !(*next).is_null() {
                if **next as u8 == ENV_MARK {
                    env.push((*next).add(1));
                }
                next = next.add(1);
            }
        }

        env.push(ptr::null_mut());
        env
    }

    fn encode(step: Step, error: &io::Error) -> [u8; FAILURE_LEN] {
        let [a, b, c, d] = error.raw_os_error().unwrap_or(libc::EIO).to_ne_bytes();
        [step as u8, a, b, c, d]
    }

    fn decode(failure: [u8; FAILURE_LEN]) -> Option<(Step, io::Error)> {
        let [step, a, b, c, d] = failure;
        let step = [Step::Directory, Step::Terminal, Step::Exec]
            .into_iter()
            .find(|known| *known as u8 == step)?;

        Some((
            step,
            io::Error::from_raw_os_error(i32::from_ne_bytes([a, b, c, d])),
        ))
    }

    /// What came of a start through a helper.
    #[derive(Debug)]
    enum Outcome {
        /// The command runs, under this pid.
        Started(u32),

        /// The command cannot start, by any way.
        Failed(io::Error),

        /// The program is no helper, for this reason.
        Unusable(String),

        /// The program did not answer in time.
        Hung,
    }

    /// The program that may be a helper.
    pub(crate) struct Helper(PathBuf);

    impl Helper {
        /// The helper, unless there is none to try. The log then says that commands fork.
        pub(crate) fn find() -> Option<Self> {
            let (program, hung) = {
                let state = state();
                (state.program.clone(), state.hung)
            };

            let Some(program) = program else {
                warn_of_forks(None, "no helper is set".to_string());
                return None;
            };
            if hung.is_some() && hung == file_id(&program) {
                return None;
            }

            Some(Self(program))
        }

        /// Start `command` on the terminal `tty`, and return its pid. None means that the program
        /// is no helper, and that the command has not run. It may have written to the terminal.
        pub(crate) fn start(&self, command: &PtyCommand, tty: &File) -> Option<io::Result<u32>> {
            let program = &self.0;

            match start_through(program, command, tty, PATIENCE) {
                Outcome::Started(pid) => {
                    state().warned = None;
                    tracing::debug!(pid, "started a command in a PTY through the helper");
                    Some(Ok(pid))
                }
                Outcome::Failed(e) => Some(Err(e)),
                Outcome::Unusable(reason) => {
                    warn_of_forks(Some(program), reason);
                    None
                }
                Outcome::Hung => {
                    state().hung = file_id(program);
                    warn_of_forks(Some(program), "it did not answer".to_string());
                    None
                }
            }
        }
    }

    /// Say that commands in a PTY start with a fork, once for as long as the reason stays the same.
    fn warn_of_forks(program: Option<&Path>, reason: String) {
        let mut state = state();
        if state.warned.as_ref() == Some(&reason) {
            return;
        }

        tracing::warn!(
            helper = %program.unwrap_or(Path::new("none")).display(),
            reason = %reason,
            "zaz cannot use its own program to start a service in a PTY, and starts it with a \
             fork; macOS can then kill the service before it runs, though this is rare; if zaz was \
             replaced or removed, restart the daemon"
        );
        state.warned = Some(reason);
    }

    fn start_through(
        helper: &Path,
        command: &PtyCommand,
        tty: &File,
        patience: Duration,
    ) -> Outcome {
        let (read_end, write_end) = match spawn::pipe() {
            Ok(pipe) => pipe,
            Err(e) => return Outcome::Failed(e),
        };

        let mut args = vec![
            helper.as_os_str(),
            OsStr::new(ARGUMENT),
            command.dir.as_os_str(),
            command.program.as_os_str(),
        ];
        args.extend(command.args.iter().map(OsString::as_os_str));

        let env: Vec<_> = command
            .env
            .iter()
            .map(|(name, value)| {
                let mut marked = vec![ENV_MARK];
                marked.extend_from_slice(name.as_bytes());
                (OsString::from_vec(marked), value.clone())
            })
            .collect();

        let spawned = SessionSpawn {
            program: helper,
            args: &args,
            env: &env,
            stdio: [tty.as_fd(); 3],
        }
        .spawn_reporting(write_end.as_fd());
        let pid = match spawned {
            Ok(pid) => pid,
            Err(e) if would_fail_any_start(&e) => return Outcome::Failed(e),
            Err(e) => return Outcome::Unusable(e.to_string()),
        };

        // Only the helper may hold it, or the end of the pipe would never come.
        drop(write_end);

        let outcome = match hear(File::from(read_end), patience) {
            Ok(None) => return Outcome::Started(pid),
            Ok(Some((step, error))) => Outcome::Failed(explain(step, error, &command.dir)),
            Err(outcome) => outcome,
        };

        // It is unreaped, so the group is still its own. What is left is reaped once it is gone,
        // on a thread, since its exit waits for what it wrote to the terminal to be read.
        let _ = SignalHandler::send_to_group(pid as i32, Signal::SIGKILL);
        drop(Process::new(pid));

        outcome
    }

    /// Whether a spawn failed for the sake of the command or the system, and not of the helper.
    fn would_fail_any_start(error: &io::Error) -> bool {
        match error.raw_os_error() {
            None => true,
            Some(number) => matches!(
                number,
                libc::E2BIG | libc::EAGAIN | libc::ENOMEM | libc::EMFILE | libc::ENFILE
            ),
        }
    }

    fn explain(step: Step, error: io::Error, dir: &Path) -> io::Error {
        match step {
            Step::Directory => shell::name_bad_working_dir(error, Some(dir)),
            Step::Terminal => io::Error::new(
                error.kind(),
                format!("could not take its terminal: {error}"),
            ),
            Step::Exec => error,
        }
    }

    /// Read what a helper answers. None means that the command runs.
    ///
    /// Only the first answer has a time limit. After it the program is known to be a helper, and
    /// the end of the pipe comes with the `exec` or with its death.
    fn hear(mut report: File, patience: Duration) -> Result<Option<(Step, io::Error)>, Outcome> {
        let no_helper = |why: &str| Outcome::Unusable(why.to_string());

        if !readable_within(&report, patience).map_err(Outcome::Failed)? {
            return Err(Outcome::Hung);
        }

        let mut first = [0];
        match report.read(&mut first) {
            Ok(0) => return Err(no_helper("it ended without an answer")),
            Ok(_) if first == [READY] => {}
            Ok(_) => return Err(no_helper("its answer is unknown")),
            Err(e) => return Err(Outcome::Failed(e)),
        }

        let mut rest = Vec::new();
        report.read_to_end(&mut rest).map_err(Outcome::Failed)?;
        if rest.is_empty() {
            return Ok(None);
        }

        <[u8; FAILURE_LEN]>::try_from(rest)
            .ok()
            .and_then(decode)
            .map(Some)
            .ok_or_else(|| no_helper("its answer is unknown"))
    }

    /// Whether `report` has something to read, or ends, within `patience`.
    fn readable_within(report: &File, patience: Duration) -> io::Result<bool> {
        let deadline = Instant::now() + patience;

        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let timeout = PollTimeout::try_from(left).unwrap_or(PollTimeout::MAX);
            let mut polled = [PollFd::new(report.as_fd(), PollFlags::POLLIN)];

            match poll(&mut polled, timeout) {
                Err(nix::errno::Errno::EINTR) => {}
                Err(e) => return Err(e.into()),
                Ok(0) if left.is_zero() => return Ok(false),
                Ok(0) => {}
                Ok(_) => return Ok(true),
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use std::collections::HashMap;
        use std::os::fd::OwnedFd;
        use std::os::unix::fs::PermissionsExt;

        use portable_pty::{native_pty_system, PtySize};

        use super::*;

        /// Start `echo ran` through a script that stands in for the helper, on a fresh terminal.
        fn through(text: &str, patience: Duration) -> Outcome {
            let dir = tempfile::tempdir().unwrap();
            let helper = dir.path().join("helper");
            std::fs::write(&helper, text).unwrap();
            std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();

            let env = HashMap::from([(OsString::from("PATH"), OsString::from("/usr/bin:/bin"))]);
            let command = PtyCommand::new("/bin/sh", "echo ran", Some("/"), &env).unwrap();
            let pair = native_pty_system()
                .openpty(PtySize::default())
                .expect("this test needs a PTY");
            let tty = File::options()
                .read(true)
                .write(true)
                .open(pair.master.tty_name().unwrap())
                .unwrap();

            start_through(&helper, &command, &tty, patience)
        }

        /// Catches a wait without end for a program that is no helper and does not exit, and one
        /// that is taken for a helper.
        #[test]
        fn a_program_that_is_no_helper_is_found_out() {
            let long = Duration::from_secs(60);

            let ended = through("#!/bin/sh\necho usage\nexit 2\n", long);
            assert!(
                matches!(&ended, Outcome::Unusable(why) if why == "it ended without an answer"),
                "{ended:?}"
            );

            for answer in ["x", "rgarbage", "rzabcd"] {
                let odd = through(&format!("#!/bin/sh\nprintf {answer} >&3\n"), long);
                assert!(
                    matches!(&odd, Outcome::Unusable(why) if why == "its answer is unknown"),
                    "{answer}: {odd:?}"
                );
            }

            let silent = through("#!/bin/sh\nexec sleep 30\n", Duration::from_millis(50));
            assert!(matches!(silent, Outcome::Hung), "{silent:?}");
        }

        /// Catches a limit on how long the shell may take to load, which would start it twice.
        #[test]
        fn a_helper_that_answered_has_all_the_time_it_needs() {
            let (read_end, write_end) = spawn::pipe().unwrap();
            let mut answers = File::from(write_end);
            answers.write_all(&[READY]).unwrap();
            let hearing =
                std::thread::spawn(move || hear(File::from(read_end), Duration::ZERO).unwrap());

            answers
                .write_all(&encode(
                    Step::Exec,
                    &io::Error::from_raw_os_error(libc::E2BIG),
                ))
                .unwrap();
            drop(answers);

            let (step, error) = hearing.join().unwrap().unwrap();
            assert_eq!(step, Step::Exec);
            assert_eq!(error.raw_os_error(), Some(libc::E2BIG));
        }

        /// Catches a pipe that a process started at the wrong moment holds open.
        #[test]
        fn a_pipe_is_made_while_nothing_starts() {
            let starting = spawn::starting();
            let (made, wait) = std::sync::mpsc::channel::<(OwnedFd, OwnedFd)>();
            let making = std::thread::spawn(move || made.send(spawn::pipe().unwrap()));

            assert!(wait.recv_timeout(Duration::from_millis(50)).is_err());

            drop(starting);
            assert!(wait.recv().is_ok());
            making.join().unwrap().unwrap();
        }
    }
}
