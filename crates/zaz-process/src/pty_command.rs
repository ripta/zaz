//! What a command in a PTY is started with, and the start of it with a fork.
//!
//! The rules for the shell, the directory, and `SHELL` are those of the PTY library, which zaz
//! once left the start to. Its own start loses the error of an `exec` that fails, since it closes
//! the pipe that would carry it. Such a command looked as if it had started.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use nix::unistd::{access, AccessFlags, Uid, User};
use portable_pty::CommandBuilder;

use crate::{shell, ProcessError};

/// The signals that have their default action when the command starts, whatever zaz does with them.
pub(crate) const DEFAULT_SIGNALS: [libc::c_int; 7] = [
    libc::SIGPIPE,
    libc::SIGCHLD,
    libc::SIGHUP,
    libc::SIGINT,
    libc::SIGQUIT,
    libc::SIGTERM,
    libc::SIGALRM,
];

/// A command to start in a PTY, with nothing left to look up.
pub(crate) struct PtyCommand {
    /// The full path of the shell.
    pub(crate) program: PathBuf,

    /// The arguments, from `argv[0]` on.
    pub(crate) args: [OsString; 3],

    pub(crate) dir: PathBuf,

    /// The complete environment, sorted by name.
    pub(crate) env: BTreeMap<OsString, OsString>,
}

impl PtyCommand {
    pub(crate) fn new(
        shell: &str,
        command: &str,
        working_dir: Option<&str>,
        env: &HashMap<OsString, OsString>,
    ) -> Result<Self, ProcessError> {
        let dir = match working_dir {
            Some(dir) => PathBuf::from(dir),
            None => home_dir(env),
        };
        if !dir.is_dir() {
            return Err(ProcessError::Spawn(shell::bad_working_dir(&dir)));
        }

        let full_dir = std::env::current_dir()
            .map(|current| current.join(&dir))
            .unwrap_or_else(|_| dir.clone());
        let program = find_shell(shell, &full_dir, env).map_err(ProcessError::Pty)?;

        let mut env: BTreeMap<OsString, OsString> = env.clone().into_iter().collect();
        env.entry("SHELL".into())
            .or_insert_with(|| login_shell().into());

        let args = [shell, "-c", command].map(OsString::from);
        let strings = args.iter().chain(env.keys()).chain(env.values());
        if strings.into_iter().any(|text| text.as_bytes().contains(&0)) {
            return Err(ProcessError::Pty(
                "nul byte found in provided data".to_string(),
            ));
        }

        Ok(Self {
            program,
            args,
            dir,
            env,
        })
    }

    /// Start the command with a fork, on the terminal `tty`, and return its pid.
    pub(crate) fn fork(&self, tty: &File) -> io::Result<u32> {
        let [name, args @ ..] = &self.args;
        let mut command = Command::new(&self.program);
        command
            .arg0(name)
            .args(args)
            .current_dir(&self.dir)
            .env_clear()
            .envs(&self.env)
            .stdin(tty.try_clone()?)
            .stdout(tty.try_clone()?)
            .stderr(tty.try_clone()?);

        // SAFETY: the closure makes system calls, and reads the list of open descriptors. The
        // reading allocates, which the allocators of macOS and Linux allow after a fork.
        unsafe {
            command.pre_exec(|| {
                reset_signals()?;
                nix::unistd::setsid()?;
                take_terminal()?;

                // Not closed, since one of them carries the error of the `exec`.
                close_others_on_exec();

                Ok(())
            });
        }

        #[cfg(target_os = "macos")]
        let _starting = crate::spawn::starting();

        // The standard library's handle neither kills nor reaps when it drops.
        command
            .spawn()
            .map(|child| child.id())
            .map_err(|e| shell::name_bad_working_dir(e, Some(&self.dir)))
    }
}

/// Give the signals of [`DEFAULT_SIGNALS`] their default action, and block none.
pub(crate) fn reset_signals() -> io::Result<()> {
    use nix::sys::signal::{sigprocmask, SigSet, SigmaskHow};

    for signal in DEFAULT_SIGNALS {
        // SAFETY: the default action runs no handler.
        if unsafe { libc::signal(signal, libc::SIG_DFL) } == libc::SIG_ERR {
            return Err(io::Error::last_os_error());
        }
    }

    sigprocmask(SigmaskHow::SIG_SETMASK, Some(&SigSet::empty()), None)?;

    Ok(())
}

/// Make stdin the controlling terminal of this process, which has to lead a session without one.
/// Its process group is then the one in the foreground.
pub(crate) fn take_terminal() -> io::Result<()> {
    // SAFETY: the request takes an integer, and touches no memory of this process. The type of the
    // request differs between systems.
    match unsafe { libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) } {
        -1 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

/// Have an `exec` close every descriptor but the standard streams. What cannot be listed or marked
/// is left as it is.
pub(crate) fn close_others_on_exec() {
    let Ok(open) = std::fs::read_dir("/dev/fd") else {
        return;
    };
    let descriptors = open
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<libc::c_int>().ok());

    for descriptor in descriptors.filter(|descriptor| *descriptor > libc::STDERR_FILENO) {
        // SAFETY: setting a flag of a descriptor touches no memory, and a closed one is an error.
        unsafe {
            libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
}

/// Where a command runs that names no directory.
fn home_dir(env: &HashMap<OsString, OsString>) -> PathBuf {
    if let Some(home) = env.get(OsStr::new("HOME")).and_then(|home| home.to_str()) {
        return PathBuf::from(home);
    }

    match User::from_uid(Uid::current()) {
        Ok(Some(user)) => user.dir,
        _ => PathBuf::from("/"),
    }
}

/// The login shell of the user, or `/bin/sh` when it cannot be run.
fn login_shell() -> String {
    let mut builder = CommandBuilder::new_default_prog();
    builder.env_clear();
    builder.get_shell()
}

/// The file that `shell` names, for a command that runs in `dir`. The error is the whole reason.
///
/// This differs from `execvp`. A name with a slash is still looked for on `PATH`, unless it starts
/// with a slash, `./`, or `../`. Without a `PATH` nothing is found.
fn find_shell(
    shell: &str,
    dir: &Path,
    env: &HashMap<OsString, OsString>,
) -> Result<PathBuf, String> {
    let path = Path::new(shell);
    let unusable =
        |file: &Path, why: String| Err(format!("Unable to spawn {} because {why}", file.display()));

    if path.is_absolute() {
        return match look_at(path) {
            Found::Usable => Ok(path.to_path_buf()),
            Found::Directory => unusable(path, "it is a directory".to_string()),
            Found::Refused(e) => unusable(path, format!("it is not executable ({e})")),
            Found::Missing(e) => {
                unusable(path, format!("it doesn't exist on the filesystem ({e})"))
            }
        };
    }

    if let Some(Component::CurDir | Component::ParentDir) = path.components().next() {
        let file = dir.join(path);
        return match look_at(&file) {
            Found::Usable => Ok(file),
            Found::Directory => unusable(&file, "it is a directory".to_string()),
            Found::Refused(_) => unusable(&file, "it is not executable".to_string()),
            Found::Missing(_) => unusable(&file, "it does not exist".to_string()),
        };
    }

    let mut reasons = Vec::new();
    match env.get(OsStr::new("PATH")) {
        Some(search) => {
            for entry in std::env::split_paths(search) {
                let file = dir.join(entry).join(path);
                match look_at(&file) {
                    Found::Usable => return Ok(file),
                    Found::Directory => {
                        reasons.push(format!("{} exists but is a directory", file.display()));
                    }
                    Found::Refused(_) => {
                        reasons.push(format!("{} exists but is not executable", file.display()));
                    }
                    Found::Missing(_) => {}
                }
            }
            reasons.push(format!("No viable candidates found in PATH {search:?}"));
        }
        None => reasons.push("Unable to resolve the PATH".to_string()),
    }

    Err(format!(
        "Unable to spawn {} because:\n{}",
        path.display(),
        reasons.join(".\n")
    ))
}

enum Found {
    Usable,
    Directory,
    Refused(nix::Error),
    Missing(nix::Error),
}

fn look_at(file: &Path) -> Found {
    if file.is_dir() {
        return Found::Directory;
    }

    match access(file, AccessFlags::X_OK) {
        Ok(()) => Found::Usable,
        Err(e) if access(file, AccessFlags::F_OK).is_ok() => Found::Refused(e),
        Err(e) => Found::Missing(e),
    }
}
