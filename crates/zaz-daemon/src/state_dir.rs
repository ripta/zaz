//! Where the daemon keeps the files it writes for itself.
//!
//! The log database and the crash record are rewritten while the daemon runs. Both stay out of the
//! project, where a write could match a group's patterns and rerun the group that caused it. So
//! they live under the user's state directory, and a daemon with no state directory writes
//! neither.
//!
//! The socket and the daemon's own log files must live somewhere, so they have a last resort: a
//! per-user directory under `/tmp`. Everyone can write to `/tmp`, so that directory is used only
//! once [`secure_fallback`] has shown it belongs to this user alone.

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{DirBuilder, Metadata, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use crate::error::DaemonError;

/// How many symlinks a path may lead through. This is Linux's limit. macOS stops at 32, so the
/// walk covers every path that either kernel follows.
const MAX_LINKS: usize = 40;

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

/// The fallback is named by the uid that must own it. A daemon and its clients then agree on it
/// whatever their environment holds, and two users never want the same directory.
fn fallback_dir() -> PathBuf {
    tmp_dir().join(format!("zaz-{}", nix::unistd::geteuid()))
}

/// Where the fallback sits.
fn tmp_dir() -> PathBuf {
    // A test cannot share the user's own directory under `/tmp`, so a debug build lets it put the
    // fallback elsewhere. The fallback's name stays the one every build uses.
    #[cfg(debug_assertions)]
    if let Some(dir) = std::env::var_os("ZAZ_TEST_TMP_DIR") {
        return PathBuf::from(dir);
    }

    PathBuf::from("/tmp")
}

pub(crate) fn is_fallback(path: &Path) -> bool {
    Fallback::current().is_reached_by(path)
}

/// Make the `/tmp` fallback safe to use when `path` leads into it, creating it when `create` is
/// set. Without `create`, a missing fallback is a `NotFound` error, as a missing socket would be.
///
/// Any other path is left alone: the user chose it, or it sits under their home. Call this before
/// creating, binding, or connecting to anything that may be in the fallback. `path` is the thing
/// about to be used, such as a socket or a log file, and need not exist.
///
/// The fallback's name is predictable, so another user can create it first and own the place
/// where this user's socket goes. It is used only when it is a real directory that this user
/// owns and nobody else can write. Such a directory is then closed to everyone else. Anything else
/// is a [`DaemonError::FallbackRefused`].
pub fn secure_fallback(path: &Path, create: bool) -> Result<(), DaemonError> {
    Fallback::current().secure(path, create)
}

/// Where the fallback is, and the user it must belong to.
struct Fallback {
    dir: PathBuf,
    uid: u32,
}

impl Fallback {
    fn current() -> Self {
        Self {
            dir: fallback_dir(),
            uid: nix::unistd::geteuid().as_raw(),
        }
    }

    fn secure(&self, path: &Path, create: bool) -> Result<(), DaemonError> {
        if !self.is_reached_by(path) {
            return Ok(());
        }

        // The check runs on the fallback's own name, never on the spelling that reached it. A
        // link planted at that name is then seen as a link.
        secure_private_dir(&self.dir, self.uid, create)
    }

    /// Whether resolving `path` passes through the fallback's own directory entry.
    ///
    /// Comparing strings would miss a symlinked parent such as macOS `/tmp`, a relative path, a
    /// `..`, a link that points into the fallback, and another letter case. So the path is walked
    /// as the kernel walks it, and each step is compared by file identity.
    ///
    /// The entry itself is compared, without following it. A link planted at the fallback's name
    /// therefore does not put its target under the guard.
    fn is_reached_by(&self, path: &Path) -> bool {
        let mut pending: VecDeque<OsString> = components_of(path);
        let mut walked = PathBuf::from(".");
        let mut links = 0;

        if path.is_relative() && self.is_entry(&walked) {
            return true;
        }

        while let Some(name) = pending.pop_front() {
            if name == "/" {
                walked = PathBuf::from("/");
                continue;
            }

            walked.push(&name);
            if self.is_entry(&walked) {
                return true;
            }

            if name == ".." {
                continue;
            }

            if let Ok(target) = std::fs::read_link(&walked) {
                links += 1;
                if links > MAX_LINKS {
                    return false;
                }

                walked.pop();
                for part in components_of(&target).into_iter().rev() {
                    pending.push_front(part);
                }
            }
        }

        false
    }

    /// Whether `walked` names the fallback's entry.
    fn is_entry(&self, walked: &Path) -> bool {
        if let Ok(own) = std::fs::symlink_metadata(&self.dir) {
            return std::fs::symlink_metadata(walked).is_ok_and(|found| same_file(&own, &found));
        }

        // A fallback that does not exist yet has no identity. Its parent and its name stand in.
        let (Some(name), Some(parent)) = (walked.file_name(), walked.parent()) else {
            return false;
        };
        let Some((own_name, own_parent)) = self.dir.file_name().zip(self.dir.parent()) else {
            return false;
        };

        same_name(name, own_name) && anchored(parent) == anchored(own_parent)
    }
}

/// A directory that may not exist, named by the nearest ancestor that does and the names below
/// it. Two spellings of one directory then compare equal whether or not it has been made.
fn anchored(dir: &Path) -> Option<(u64, u64, Vec<OsString>)> {
    let mut below = Vec::new();
    let mut current = dir;

    loop {
        // A relative path runs out of parents at the working directory.
        if current.as_os_str().is_empty() {
            current = Path::new(".");
        }
        if let Ok(found) = std::fs::metadata(current) {
            below.reverse();
            return Some((found.dev(), found.ino(), below));
        }

        below.push(current.file_name()?.to_owned());
        current = current.parent()?;
    }
}

fn components_of(path: &Path) -> VecDeque<OsString> {
    path.components()
        .map(|part| match part {
            Component::RootDir => OsString::from("/"),
            other => other.as_os_str().to_owned(),
        })
        .collect()
}

fn same_file(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}

/// macOS file systems ignore letter case by default.
fn same_name(a: &OsStr, b: &OsStr) -> bool {
    if cfg!(target_os = "macos") {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// Why zaz will not use the `/tmp` fallback.
#[derive(Debug)]
pub enum RefusalReason {
    /// Another user owns what is at the fallback's name.
    OtherOwner,
    /// The name holds a symlink, a file, or anything else that is not a directory.
    NotADirectory,
    /// Group or others can write the directory.
    WritableByOthers,
    /// The directory could not be opened, read, or closed to others.
    Unchecked(io::Error),
}

impl RefusalReason {
    /// What the user can do about it. Nobody can remove another user's entry from `/tmp`.
    pub(crate) fn advice(&self) -> &'static str {
        match self {
            Self::OtherOwner => {
                "Set HOME to an absolute path, and give no --socket or --log-file path inside it"
            }
            Self::NotADirectory | Self::WritableByOthers | Self::Unchecked(_) => {
                "Remove it, or set HOME to an absolute path"
            }
        }
    }
}

impl fmt::Display for RefusalReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OtherOwner => f.write_str("belongs to another user"),
            Self::NotADirectory => f.write_str("is not a directory"),
            Self::WritableByOthers => f.write_str("can be written by other users"),
            Self::Unchecked(e) => write!(f, "could not be checked: {e}"),
        }
    }
}

fn secure_private_dir(dir: &Path, uid: u32, create: bool) -> Result<(), DaemonError> {
    let refuse = |reason: RefusalReason| DaemonError::FallbackRefused {
        dir: dir.to_path_buf(),
        reason,
    };
    let unchecked = |e: io::Error| match e.raw_os_error() {
        Some(nix::libc::ELOOP | nix::libc::ENOTDIR) => refuse(RefusalReason::NotADirectory),
        _ => refuse(RefusalReason::Unchecked(e)),
    };

    let unusable = |source| DaemonError::Directory {
        dir: dir.to_path_buf(),
        source,
    };

    if create {
        match DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(unusable(e)),
        }
    }

    // A missing directory is an error for a caller that does not create it. Passing it would
    // let another user create the directory, and a socket in it, before the caller connects.
    let found = std::fs::symlink_metadata(dir).map_err(unusable)?;
    if found.uid() != uid {
        return Err(refuse(RefusalReason::OtherOwner));
    }
    if !found.is_dir() {
        return Err(refuse(RefusalReason::NotADirectory));
    }

    // The checks run on the open directory, not on its name, so a swap between the look above
    // and this open cannot pass a different directory through them.
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_DIRECTORY)
        .open(dir)
        .map_err(unchecked)?;
    let metadata = opened.metadata().map_err(unchecked)?;

    if metadata.uid() != uid {
        return Err(refuse(RefusalReason::OtherOwner));
    }

    let mode = metadata.mode() & 0o777;
    if mode & 0o022 != 0 {
        return Err(refuse(RefusalReason::WritableByOthers));
    }
    if mode != 0o700 {
        opened
            .set_permissions(std::fs::Permissions::from_mode(0o700))
            .map_err(unchecked)?;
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

        assert!(
            matches!(
                &error,
                DaemonError::Directory { source, .. } if source.kind() == io::ErrorKind::NotFound
            ),
            "{error:?}"
        );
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

    /// Catches a directory that cannot be made reading as a socket that cannot be bound.
    #[test]
    fn a_fallback_that_cannot_be_made_is_named() {
        let temp = tempdir().unwrap();
        let dir = temp.path().join("missing/zaz-u");

        let message = secure_private_dir(&dir, own_uid(), true)
            .unwrap_err()
            .to_string();

        let expected = format!("failed to use the directory {}: ", dir.display());
        assert!(message.starts_with(&expected), "{message}");
    }

    fn guarding(dir: PathBuf) -> Fallback {
        Fallback {
            dir,
            uid: own_uid(),
        }
    }

    /// Catches a guard that compares spellings. Each path below is the fallback, or goes into it,
    /// and none of them is its name as written.
    #[test]
    fn every_spelling_of_the_fallback_is_guarded() {
        let temp = tempdir().unwrap();
        let real = temp.path().join("real");
        let alias = temp.path().join("alias");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();

        let dir = real.join("zaz-u");
        DirBuilder::new().mode(0o700).create(&dir).unwrap();
        std::fs::create_dir(dir.join("sub")).unwrap();
        std::fs::create_dir(real.join("other")).unwrap();
        std::os::unix::fs::symlink(&dir, temp.path().join("shortcut")).unwrap();
        std::os::unix::fs::symlink("real/zaz-u/x.sock", temp.path().join("linked.sock")).unwrap();
        let fallback = guarding(dir.clone());

        let mut spellings = vec![
            dir.join("x.sock"),
            alias.join("zaz-u/x.sock"),
            real.join("other/../zaz-u/x.sock"),
            real.join("zaz-u/sub/../x.sock"),
            temp.path().join("shortcut/x.sock"),
            temp.path().join("linked.sock"),
        ];

        // A relative path resolves against this process's working directory.
        let cwd = std::env::current_dir().unwrap();
        let up: PathBuf = cwd.components().skip(1).map(|_| "..").collect();
        spellings.push(up.join(dir.strip_prefix("/").unwrap()).join("x.sock"));

        if cfg!(target_os = "macos") && real.join("ZAZ-U").is_dir() {
            spellings.push(real.join("ZAZ-U/x.sock"));
        }

        for spelling in spellings {
            assert!(fallback.is_reached_by(&spelling), "{}", spelling.display());
        }

        for elsewhere in [
            real.join("other/x.sock"),
            real.join("zaz-u2/x.sock"),
            PathBuf::from("x.sock"),
        ] {
            assert!(
                !fallback.is_reached_by(&elsewhere),
                "{}",
                elsewhere.display()
            );
        }
    }

    /// A daemon creates the fallback through the guard, so a spelling must match before it
    /// exists. A miss would create it under the umask.
    #[test]
    fn a_fallback_not_made_yet_is_guarded_through_another_spelling() {
        let temp = tempdir().unwrap();
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(temp.path(), &alias).unwrap();
        let fallback = guarding(temp.path().join("zaz-u"));

        fallback.secure(&alias.join("zaz-u/x.sock"), true).unwrap();

        assert_eq!(mode_of(&temp.path().join("zaz-u")), 0o700);

        // Nor does a missing parent hide it. Whoever creates directories on the way to a socket
        // would create the fallback too.
        let deeper = guarding(temp.path().join("missing/zaz-u"));
        assert!(deeper.is_reached_by(&temp.path().join("missing/zaz-u/x.sock")));
    }

    /// Resolving the fallback's own name would follow a planted link, and accept its target.
    #[test]
    fn a_symlinked_fallback_is_refused_through_any_spelling() {
        let temp = tempdir().unwrap();
        let alias = temp.path().join("alias");
        let target = temp.path().join("target");
        let dir = temp.path().join("zaz-u");
        std::os::unix::fs::symlink(temp.path(), &alias).unwrap();
        DirBuilder::new().mode(0o700).create(&target).unwrap();
        std::os::unix::fs::symlink(&target, &dir).unwrap();
        std::os::unix::fs::symlink(&dir, temp.path().join("shortcut")).unwrap();
        let fallback = guarding(dir.clone());

        for spelling in [
            dir.join("x.sock"),
            alias.join("zaz-u/x.sock"),
            temp.path().join("shortcut/x.sock"),
        ] {
            let error = fallback.secure(&spelling, false).unwrap_err();

            assert!(
                matches!(
                    &error,
                    DaemonError::FallbackRefused { dir: refused, reason: RefusalReason::NotADirectory }
                        if refused == &dir
                ),
                "{}: {error:?}",
                spelling.display()
            );
        }

        // The link's target is not the fallback.
        assert!(!fallback.is_reached_by(&target.join("x.sock")));
    }

    /// Catches advice that cannot be followed: `/tmp` is sticky, so another user's entry stays.
    #[test]
    fn a_refusal_advises_what_its_reason_allows() {
        let temp = tempdir().unwrap();
        let dir = temp.path().join("zaz-u");
        DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let link = temp.path().join("zaz-link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();

        for owned_by_another in [&dir, &link] {
            let message = secure_private_dir(owned_by_another, own_uid() + 1, false)
                .unwrap_err()
                .to_string();

            assert!(message.contains("belongs to another user"), "{message}");
            assert!(
                message.contains("Set HOME to an absolute path"),
                "{message}"
            );
            assert!(!message.contains("Remove it"), "{message}");
        }

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o770)).unwrap();
        for refused in [&dir, &link] {
            let message = secure_private_dir(refused, own_uid(), false)
                .unwrap_err()
                .to_string();

            assert!(
                message.starts_with(&refused.display().to_string()),
                "{message}"
            );
            assert!(
                message.ends_with("Remove it, or set HOME to an absolute path"),
                "{message}"
            );
        }
    }
}
