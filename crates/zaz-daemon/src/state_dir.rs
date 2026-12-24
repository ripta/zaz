//! Where the daemon keeps the files it writes for itself.
//!
//! The log database and the run record are rewritten while the daemon runs. Both stay out of the
//! project, where a write could match a group's patterns and rerun the group that caused it. So
//! they live under the user's state directory, and a daemon with no state directory writes
//! neither.
//!
//! The socket and the daemon's own log files must live somewhere, so they have a last resort: a
//! per-user directory under `/tmp`. Everyone can write to `/tmp`, so that directory is used only
//! once [`secure_fallback`] has shown it belongs to this user alone.

use std::ffi::OsString;
use std::fs::{DirBuilder, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The user's state directory: `$XDG_STATE_HOME`, or `$HOME/.local/state`.
///
/// `None` when neither variable holds an absolute path. A relative path would resolve against the
/// daemon's working directory, which can sit inside a watched tree, so it never counts. The XDG
/// Base Directory specification says the same of a relative `XDG_STATE_HOME`: it is invalid, and
/// the default applies.
///
/// See: <https://specifications.freedesktop.org/basedir-spec/latest/>
pub(crate) fn state_dir_base() -> Option<PathBuf> {
    resolve(std::env::var_os("XDG_STATE_HOME"), std::env::var_os("HOME"))
}

/// The directory for the daemon's own log files: `zaz` under the state directory, or the `/tmp`
/// fallback when there is none.
pub fn log_dir() -> PathBuf {
    state_dir_base()
        .map(|base| base.join("zaz"))
        .unwrap_or_else(fallback_dir)
}

/// The directory for a socket derived from a config path: `$HOME/.local/state/zaz`, or the `/tmp`
/// fallback when `HOME` is not an absolute path.
///
/// `XDG_STATE_HOME` plays no part. A daemon and its clients must agree on the socket, and a
/// variable only one of them sets would send them to different paths.
pub(crate) fn socket_dir() -> PathBuf {
    socket_dir_for(std::env::var_os("HOME"))
}

fn socket_dir_for(home: Option<OsString>) -> PathBuf {
    resolve(None, home)
        .map(|base| base.join("zaz"))
        .unwrap_or_else(fallback_dir)
}

fn resolve(xdg_state_home: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let absolute = |value: Option<OsString>| value.map(PathBuf::from).filter(|p| p.is_absolute());

    absolute(xdg_state_home).or_else(|| absolute(home).map(|home| home.join(".local/state")))
}

fn fallback_dir() -> PathBuf {
    let user = std::env::var("USER").unwrap_or_else(|_| "unknown".to_string());

    PathBuf::from(format!("/tmp/zaz-{user}"))
}

pub(crate) fn is_fallback(dir: &Path) -> bool {
    dir == fallback_dir()
}

/// Make `dir` safe to use when it is the `/tmp` fallback, creating it when `create` is set.
/// Without `create`, a missing fallback is a `NotFound` error, as a missing socket would be.
///
/// Any other directory is left alone: the user chose it, or it sits under their home. Call this
/// before creating, binding, or connecting to anything in a directory that may be the fallback.
///
/// The fallback's name is predictable, so another user can create it first and own the place
/// where this user's socket goes. It is used only when it is a real directory that this user
/// owns and nobody else can write. Such a directory is then closed to everyone else.
pub fn secure_fallback(dir: &Path, create: bool) -> io::Result<()> {
    if !is_fallback(dir) {
        return Ok(());
    }

    secure_private_dir(dir, nix::unistd::geteuid().as_raw(), create)
}

fn secure_private_dir(dir: &Path, uid: u32, create: bool) -> io::Result<()> {
    let refuse = |why: &str| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} {why}, so zaz will not use it. Remove it, or set HOME to an absolute path",
                dir.display()
            ),
        )
    };

    if create {
        match DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }

    // A missing directory is an error for a caller that does not create it. Passing it would
    // let another user create the directory, and a socket in it, before the caller connects.
    let found = std::fs::symlink_metadata(dir)?;
    if !found.is_dir() {
        return Err(refuse("is not a directory"));
    }

    // The checks run on the open directory, not on its name, so a swap between the look above
    // and this open cannot pass a different directory through them.
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_DIRECTORY)
        .open(dir)
        .map_err(|_| refuse("is not a directory"))?;
    let metadata = opened.metadata()?;

    if metadata.uid() != uid {
        return Err(refuse("belongs to another user"));
    }

    let mode = metadata.mode() & 0o777;
    if mode & 0o022 != 0 {
        return Err(refuse("can be written by other users"));
    }
    if mode != 0o700 {
        opened.set_permissions(std::fs::Permissions::from_mode(0o700))?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn resolved(xdg_state_home: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
        resolve(xdg_state_home.map(OsString::from), home.map(OsString::from))
    }

    fn mode_of(dir: &Path) -> u32 {
        std::fs::metadata(dir).unwrap().mode() & 0o777
    }

    fn own_uid() -> u32 {
        nix::unistd::geteuid().as_raw()
    }

    /// Catches a state directory that could resolve against the working directory, and a usable
    /// variable that gets passed over. The daemon-level test owns what happens to the files.
    #[test]
    fn only_an_absolute_path_is_a_state_directory() {
        let cases = [
            (Some("/xdg"), Some("/home/u"), Some("/xdg")),
            (Some("/xdg"), None, Some("/xdg")),
            (None, Some("/home/u"), Some("/home/u/.local/state")),
            (Some(""), Some("/home/u"), Some("/home/u/.local/state")),
            (
                Some("relative"),
                Some("/home/u"),
                Some("/home/u/.local/state"),
            ),
            (
                Some("./relative"),
                Some("/home/u"),
                Some("/home/u/.local/state"),
            ),
            (None, None, None),
            (Some(""), None, None),
            (Some("relative"), None, None),
            (None, Some(""), None),
            (None, Some("relative"), None),
            (Some("relative"), Some("relative"), None),
        ];

        for (xdg_state_home, home, expected) in cases {
            assert_eq!(
                resolved(xdg_state_home, home),
                expected.map(PathBuf::from),
                "XDG_STATE_HOME={xdg_state_home:?} HOME={home:?}"
            );
        }
    }

    /// A relative socket directory sends a daemon and a client in another directory to different
    /// sockets. So anything but an absolute `HOME` falls back to the fixed directory.
    #[test]
    fn a_socket_directory_is_always_absolute() {
        assert_eq!(
            socket_dir_for(Some("/home/u".into())),
            Path::new("/home/u/.local/state/zaz")
        );

        for home in [None, Some(""), Some("relative"), Some("./relative")] {
            assert_eq!(
                socket_dir_for(home.map(OsString::from)),
                fallback_dir(),
                "HOME={home:?}"
            );
        }
    }

    #[test]
    fn a_missing_fallback_is_created_closed_to_others() {
        let temp = tempdir().unwrap();
        let dir = temp.path().join("zaz-u");

        secure_private_dir(&dir, own_uid(), true).unwrap();

        assert_eq!(mode_of(&dir), 0o700);
    }

    /// A client only checks, and never creates the directory. A missing one must fail the
    /// check: were it to pass, another user could create the directory and a socket in it
    /// before the client connects.
    #[test]
    fn a_missing_fallback_fails_a_caller_that_does_not_create_it() {
        let temp = tempdir().unwrap();
        let dir = temp.path().join("zaz-u");

        let error = secure_private_dir(&dir, own_uid(), false).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(!dir.exists());
    }

    /// Older builds made the fallback with mode 0755. Others cannot write there, so it is safe
    /// to keep using once it is closed.
    #[test]
    fn a_readable_fallback_of_our_own_is_closed_and_kept() {
        let temp = tempdir().unwrap();
        let dir = temp.path().join("zaz-u");
        DirBuilder::new().mode(0o755).create(&dir).unwrap();

        secure_private_dir(&dir, own_uid(), true).unwrap();

        assert_eq!(mode_of(&dir), 0o700);
    }

    #[test]
    fn a_fallback_others_can_write_is_refused() {
        let temp = tempdir().unwrap();
        let dir = temp.path().join("zaz-u");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();

        let error = secure_private_dir(&dir, own_uid(), true).unwrap_err();

        assert!(
            error.to_string().contains("written by other users"),
            "{error}"
        );
        assert_eq!(mode_of(&dir), 0o777, "a refused directory was changed");
    }

    #[test]
    fn a_symlinked_fallback_is_refused() {
        let temp = tempdir().unwrap();
        let real = temp.path().join("real");
        let dir = temp.path().join("zaz-u");
        DirBuilder::new().mode(0o755).create(&real).unwrap();
        std::os::unix::fs::symlink(&real, &dir).unwrap();

        let error = secure_private_dir(&dir, own_uid(), true).unwrap_err();

        assert!(error.to_string().contains("is not a directory"), "{error}");
        assert_eq!(mode_of(&real), 0o755, "the link's target was changed");
    }

    /// A test cannot make a directory another user owns without root. So the owner check runs
    /// against a uid that is not this process's.
    #[test]
    fn a_fallback_of_another_owner_is_refused() {
        let temp = tempdir().unwrap();
        let dir = temp.path().join("zaz-u");
        DirBuilder::new().mode(0o700).create(&dir).unwrap();

        let error = secure_private_dir(&dir, own_uid() + 1, true).unwrap_err();

        assert!(
            error.to_string().contains("belongs to another user"),
            "{error}"
        );
    }

    #[test]
    fn a_directory_that_is_not_the_fallback_is_left_alone() {
        let temp = tempdir().unwrap();
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o755)).unwrap();

        secure_fallback(temp.path(), true).unwrap();

        assert_eq!(mode_of(temp.path()), 0o755);
    }
}
