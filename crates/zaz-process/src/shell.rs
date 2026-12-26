//! Start the process of a shell.

use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};

/// Spawn `command`, and have `/bin/sh` run a shell that is a script with no `#!` line.
///
/// The standard library starts a command through `posix_spawn` where it can, and Linux's refuses
/// such a script. `execvp` runs it. A `pre_exec` closure, even an empty one, makes the library fork
/// and call `execvp`.
pub(crate) fn spawn(command: &mut Command) -> io::Result<Child> {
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
