//! Keeps two daemons from serving one socket.
//!
//! A daemon takes an exclusive `flock` on a lock file beside its socket before it probes or binds,
//! and holds it until it exits. `flock` locks the inode, so the lock is shared exactly when the
//! socket is, however its path is spelled. The kernel drops the lock when the process dies,
//! however it dies, so a lock is never stale. The file is opened close-on-exec, so the processes
//! a daemon spawns never inherit it, and an orphaned service cannot keep it held.
//!
//! The lock file is never removed. Unlinking it would let a newcomer lock a fresh inode while the
//! holder still locks the old one.
//!
//! The holder writes its pid into the file, so a waiter can tell its daemon from the next one.
//! `zaz stop` waits for the lock to come free with brief shared probes. A daemon that finds the
//! lock held retries for [`CONTENDED_RETRY`] before it gives up, so a probe never refuses it.

use crate::error::DaemonError;
use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a daemon keeps trying a held lock. A live daemon holds it for its whole life, so this
/// only rides out a waiter's shared probe, which holds it for microseconds.
pub const CONTENDED_RETRY: Duration = Duration::from_millis(250);

/// Proof that this process is the only daemon serving a socket. Dropping it releases the socket.
#[derive(Debug)]
pub struct DaemonLock {
    _lock: Flock<File>,
    path: PathBuf,
}

impl DaemonLock {
    /// The lock file for `socket_path`: the socket's own path with `.lock` appended.
    pub fn path_for_socket(socket_path: &Path) -> PathBuf {
        let mut path = socket_path.as_os_str().to_owned();
        path.push(".lock");

        PathBuf::from(path)
    }

    /// Take the lock for `socket_path`, without waiting.
    ///
    /// Fails with [`DaemonError::AlreadyRunning`] when another live daemon holds it.
    pub fn acquire(socket_path: &Path) -> Result<Self, DaemonError> {
        let path = Self::path_for_socket(socket_path);

        if let Some(parent) = path.parent() {
            crate::state_dir::secure_fallback(&path, true)?;
            std::fs::create_dir_all(parent).map_err(DaemonError::Bind)?;
        }

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .map_err(DaemonError::Bind)?;

        let give_up = Instant::now() + CONTENDED_RETRY;
        let mut file = file;

        loop {
            match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
                Ok(mut lock) => {
                    lock.set_len(0).map_err(DaemonError::Bind)?;
                    write!(lock, "{}", std::process::id()).map_err(DaemonError::Bind)?;

                    return Ok(Self { _lock: lock, path });
                }
                Err((returned, Errno::EWOULDBLOCK)) if Instant::now() < give_up => {
                    file = returned;
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err((_, Errno::EWOULDBLOCK)) => {
                    return Err(DaemonError::AlreadyRunning {
                        socket: socket_path.to_path_buf(),
                    })
                }
                Err((_, errno)) => return Err(DaemonError::Bind(errno.into())),
            }
        }
    }

    /// Whether a daemon holds the lock for `socket_path`. A socket with no lock file has no
    /// holder, which is also how a daemon from a zaz that takes no lock looks.
    ///
    /// The probe takes a shared lock and drops it at once. A daemon starting at that moment
    /// retries past it.
    pub fn is_held(socket_path: &Path) -> bool {
        let Ok(file) = File::open(Self::path_for_socket(socket_path)) else {
            return false;
        };

        matches!(
            Flock::lock(file, FlockArg::LockSharedNonblock),
            Err((_, Errno::EWOULDBLOCK))
        )
    }

    /// The lock file this lock holds.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// The daemon that last took the lock for a socket, read from its lock file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockHolder {
    /// The holder's process id.
    pub pid: u32,
}

impl LockHolder {
    /// Read the holder of `socket_path`'s lock. `None` when there is no lock file or no pid in it,
    /// which is also how a daemon from a zaz that takes no lock looks.
    pub fn read(socket_path: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(DaemonLock::path_for_socket(socket_path)).ok()?;
        let pid = text.trim().parse().ok()?;

        Some(Self { pid })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn a_second_lock_on_one_socket_is_refused_until_the_first_is_dropped() {
        let temp = TempDir::new().unwrap();
        let socket = temp.path().join("run").join("z.sock");

        let first = DaemonLock::acquire(&socket).unwrap();
        assert_eq!(first.path(), temp.path().join("run").join("z.sock.lock"));
        assert_eq!(
            LockHolder::read(&socket),
            Some(LockHolder {
                pid: std::process::id()
            })
        );
        assert!(DaemonLock::is_held(&socket));

        let second = DaemonLock::acquire(&socket).unwrap_err();
        assert!(
            matches!(&second, DaemonError::AlreadyRunning { socket: s } if *s == socket),
            "{second:?}"
        );

        drop(first);
        assert!(!DaemonLock::is_held(&socket));
        DaemonLock::acquire(&socket).unwrap();
    }

    /// The lock follows the inode, so a socket reached through a symlinked directory shares it.
    #[test]
    fn a_socket_reached_through_a_symlink_shares_the_lock() {
        let temp = TempDir::new().unwrap();
        let real = temp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let _held = DaemonLock::acquire(&real.join("z.sock")).unwrap();
        let refused = DaemonLock::acquire(&link.join("z.sock")).unwrap_err();

        assert!(
            matches!(refused, DaemonError::AlreadyRunning { .. }),
            "{refused:?}"
        );
    }
}
