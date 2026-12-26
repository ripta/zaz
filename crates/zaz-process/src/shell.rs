//! Start the process of a shell, through `posix_spawn` where that changes nothing.
//!
//! On macOS a child killed between `fork` and `exec` looks like a command that failed, and
//! `posix_spawn` forks nothing. The standard library uses it only with no `pre_exec` closure, and
//! for a command with an environment of its own, only when the program is a path.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

use nix::unistd::{access, AccessFlags};

/// Spawn `shell`, as `configure` sets it up. `env` is the environment the command runs with.
///
/// A shell given by a bare name is found here first, on the `PATH` of `env`, and is still called by
/// that name. When the file cannot be started, the bare name is started as if nothing had been
/// looked for, so the search goes on and an error reads as it would have.
pub(crate) fn spawn(
    shell: &str,
    env: &HashMap<OsString, OsString>,
    configure: impl Fn(&mut Command),
) -> io::Result<Child> {
    if let Some(file) = find_on_path(shell, env) {
        let mut command = Command::new(file);
        command.arg0(shell);
        configure(&mut command);

        if let Ok(child) = spawn_command(&mut command) {
            return Ok(child);
        }
    }

    let mut command = Command::new(shell);
    configure(&mut command);

    spawn_command(&mut command).map_err(|e| name_bad_working_dir(e, command.get_current_dir()))
}

/// What a spawn says of a working directory that is missing or is not a directory.
pub(crate) fn bad_working_dir(dir: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("working directory {} is not a directory", dir.display()),
    )
}

/// A spawn into a bad working directory fails with the errno of a missing program, and names no
/// path. Say that it is the directory, when it is.
fn name_bad_working_dir(error: io::Error, dir: Option<&Path>) -> io::Error {
    match (error.raw_os_error(), dir) {
        (Some(libc::ENOENT | libc::ENOTDIR), Some(dir)) if !dir.is_dir() => bad_working_dir(dir),
        _ => error,
    }
}

/// The file a bare name runs. None for a path, and wherever the answer is left to `execvp`.
///
/// A relative or empty entry of `PATH` is relative to the command's working directory, so the
/// search stops there. With no `PATH`, `execvp` has a default of its own.
fn find_on_path(shell: &str, env: &HashMap<OsString, OsString>) -> Option<PathBuf> {
    if shell.is_empty() || shell.contains('/') {
        return None;
    }

    for directory in std::env::split_paths(env.get(OsStr::new("PATH"))?) {
        if !directory.is_absolute() {
            return None;
        }

        let file = directory.join(shell);
        let executable = file
            .metadata()
            .is_ok_and(|found| found.is_file() && found.permissions().mode() & 0o111 != 0);

        if executable && access(&file, AccessFlags::X_OK).is_ok() {
            return Some(file);
        }
    }

    None
}

/// Spawn `command`, and have `/bin/sh` run a shell that is a script with no `#!` line.
///
/// Linux's `posix_spawn` refuses such a script, where `execvp` runs it. A `pre_exec` closure, even
/// an empty one, makes the standard library fork and call `execvp`.
fn spawn_command(command: &mut Command) -> io::Result<Child> {
    match command.spawn() {
        Err(e) if e.raw_os_error() == Some(libc::ENOEXEC) => {
            // SAFETY: the closure does nothing between `fork` and `exec`.
            unsafe {
                command.pre_exec(|| Ok(()));
            }

            command.spawn()
        }
        spawned => spawned,
    }
}
