//! Start the process of a shell on pipes, through `posix_spawn` where that changes nothing.
//!
//! On macOS a child killed between `fork` and `exec` looks like a command that failed, and
//! `posix_spawn` forks nothing. The standard library uses it only with no `pre_exec` closure. For a
//! command with an environment of its own, the program has to be a path. For one with a working
//! directory, macOS needs a full path. So on macOS the whole search that `execvp` would do is done
//! here, and every shell is started by a path.
//!
//! Linux does not kill such a child. There only a bare name on an absolute entry of `PATH` is looked
//! up here, and `execvp` settles the rest.

#[cfg(target_os = "macos")]
pub(crate) use macos::spawn;
#[cfg(not(target_os = "macos"))]
pub(crate) use other::spawn;

use std::io;
use std::path::Path;

/// What a spawn says of a working directory that is missing or is not a directory.
pub(crate) fn bad_working_dir(dir: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("working directory {} is not a directory", dir.display()),
    )
}

/// A spawn into a bad working directory fails with the errno of a missing program, and names no
/// path. Say that it is the directory, when it is.
pub(crate) fn name_bad_working_dir(error: io::Error, dir: Option<&Path>) -> io::Error {
    match (error.raw_os_error(), dir) {
        (Some(libc::ENOENT | libc::ENOTDIR), Some(dir)) if !dir.is_dir() => bad_working_dir(dir),
        _ => error,
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::collections::{BTreeSet, HashMap};
    use std::ffi::{OsStr, OsString};
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command};
    use std::sync::Mutex;

    use super::name_bad_working_dir;

    /// Where `execvp` looks with no `PATH`. It is `_PATH_DEFPATH` in `paths.h`.
    const DEFAULT_PATH: &str = "/usr/bin:/bin";

    /// The shells, with their working directories, that [`note_full_path`] has logged.
    static NOTED: Mutex<BTreeSet<(String, Option<PathBuf>)>> = Mutex::new(BTreeSet::new());

    /// Spawn `shell`, as `configure` sets it up. `env` is the environment the command runs with.
    ///
    /// It runs the file that `execvp` would, and is called by the name in `shell`.
    pub(crate) fn spawn(
        shell: &str,
        env: &HashMap<OsString, OsString>,
        configure: impl Fn(&mut Command),
    ) -> io::Result<Child> {
        let mut unresolved = Command::new(shell);
        configure(&mut unresolved);
        let dir = unresolved.get_current_dir();

        let start = |file: &Path| {
            let mut command = Command::new(file);
            command.arg0(shell);
            configure(&mut command);

            let _starting = crate::spawn::starting();
            command.spawn()
        };

        let started = if shell.contains('/') {
            spawn_path(shell, dir, start)
        } else {
            spawn_name(shell, dir, env, start)
        };

        started.map_err(|e| name_bad_working_dir(e, dir))
    }

    /// Start a shell given by a path. With a working directory a relative one is made full, since
    /// macOS can then start the program and still report that it was not found.
    fn spawn_path(
        shell: &str,
        dir: Option<&Path>,
        start: impl Fn(&Path) -> io::Result<Child>,
    ) -> io::Result<Child> {
        if dir.is_none() || shell.starts_with('/') {
            return start(Path::new(shell));
        }

        let file = full_path(dir, Path::new(shell))?;
        let child = start(&file)?;
        note_full_path(shell, dir, &file);

        Ok(child)
    }

    /// Start a shell given by a bare name, from the first entry of `PATH` that can start it.
    ///
    /// Like `execvp`, it passes over a file that is missing or whose interpreter is, and over one
    /// that may not be run. The last kind is what it reports when nothing else starts.
    fn spawn_name(
        shell: &str,
        dir: Option<&Path>,
        env: &HashMap<OsString, OsString>,
        start: impl Fn(&Path) -> io::Result<Child>,
    ) -> io::Result<Child> {
        let missing = || io::Error::from_raw_os_error(libc::ENOENT);
        if shell.is_empty() {
            return Err(missing());
        }

        let path = env
            .get(OsStr::new("PATH"))
            .map_or(OsStr::new(DEFAULT_PATH), OsString::as_os_str);
        let mut refused = None;
        let mut absent = None;

        for entry in std::env::split_paths(path) {
            let relative = !entry.is_absolute();
            let file = match full_path(dir, &entry.join(shell)) {
                Ok(file) => file,
                Err(e) if passed_over(&e) => continue,
                Err(e) => return Err(e),
            };

            if file.metadata().is_err() {
                absent = Some(file);
                continue;
            }

            match start(&file) {
                Ok(child) => {
                    if relative {
                        note_full_path(shell, dir, &file);
                    }
                    return Ok(child);
                }
                Err(e) if e.raw_os_error() == Some(libc::EACCES) => refused = Some(e),
                Err(e) if passed_over(&e) => {}
                Err(e) => return Err(e),
            }
        }

        match (refused, absent) {
            (Some(refused), _) => Err(refused),
            // Starting a file that is not there fails for the reason any start of this command
            // would, such as an argument that holds a NUL byte.
            (None, Some(file)) => start(&file),
            (None, None) => Err(missing()),
        }
    }

    /// Whether `execvp` goes on to the next entry of `PATH` after this error.
    fn passed_over(error: &io::Error) -> bool {
        matches!(
            error.raw_os_error(),
            Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP | libc::ENAMETOOLONG)
        )
    }

    /// `path` as a full path, when it is relative to `dir`. `dir` is relative to the directory of
    /// this process, and stands for that directory when it is None.
    fn full_path(dir: Option<&Path>, path: &Path) -> io::Result<PathBuf> {
        if path.is_absolute() {
            return Ok(path.to_path_buf());
        }

        let base = match dir {
            Some(dir) if dir.is_absolute() => dir.to_path_buf(),
            Some(dir) => std::env::current_dir()?.join(dir),
            None => std::env::current_dir()?,
        };

        // The leading `./` goes, so that the path reads well. It is cut as text, since going by
        // components would drop a trailing slash too. What is left of `.//sh` is not relative.
        let text = path.as_os_str().as_bytes();
        let rest = text
            .strip_prefix(b"./")
            .filter(|rest| !rest.starts_with(b"/"))
            .unwrap_or(text);

        Ok(base.join(OsStr::from_bytes(rest)))
    }

    /// Say that a shell found by a relative path was started as `file`, once for each shell and
    /// working directory. The kernel gives a script the path it was started by as `$0`.
    fn note_full_path(shell: &str, dir: Option<&Path>, file: &Path) {
        let key = (shell.to_string(), dir.map(Path::to_path_buf));
        let new = NOTED.lock().unwrap_or_else(|e| e.into_inner()).insert(key);

        if new {
            tracing::info!(
                shell = %shell,
                path = %file.display(),
                "starting the shell by its full path; a script used as the shell sees that path \
                 as $0"
            );
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod other {
    use std::collections::HashMap;
    use std::ffi::{OsStr, OsString};
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    use std::path::PathBuf;
    use std::process::{Child, Command};

    use nix::unistd::{access, AccessFlags};

    use super::name_bad_working_dir;

    /// Spawn `shell`, as `configure` sets it up. `env` is the environment the command runs with.
    ///
    /// A shell given by a bare name is found here first, on the `PATH` of `env`, and is still
    /// called by that name. When the file cannot be started, the bare name is started as if nothing
    /// had been looked for, so the search goes on and an error reads as it would have.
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
    /// Linux's `posix_spawn` refuses such a script, where `execvp` runs it. A `pre_exec` closure,
    /// even an empty one, makes the standard library fork and call `execvp`.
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
}
