//! Who a client's socket is served by, and why it will not use one.
//!
//! A client trusts whatever answers on a socket, so after every connect it asks the system which
//! user holds the other end. Any user but its own is refused, root included. A connect the system
//! denies, a server too busy to accept one, and a lookup that fails are refused too. None of them
//! says that no daemon runs.

use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixDatagram;
use std::path::Path;

use nix::fcntl::AtFlags;
use nix::unistd::AccessFlags;
use tokio::net::UnixStream;

use crate::daemon_lock::DaemonLock;
use crate::error::DaemonError;

/// Why zaz will not use a socket.
#[derive(Debug)]
pub enum SocketReason {
    /// Another user serves it.
    OtherUser { peer_uid: u32, own_uid: u32 },
    /// The system would not say which user serves it.
    PeerUnknown(io::Error),
    /// The socket file itself denies the connect. No peer exists to ask, so this carries the
    /// file's owner, which need not be who serves it.
    Denied { owner: Option<u32> },
    /// A directory on the way to the socket cannot be searched.
    DeniedByDirectory,
    /// A server listens and its backlog is full.
    Busy,
    /// A process has the socket open, and a start got no answer from it.
    InUse,
    /// The path names something other than a socket.
    NotASocket,
}

impl SocketReason {
    /// The refusal of `socket` for this reason, without what to do about it.
    pub(crate) fn statement(&self, socket: &Path) -> String {
        let socket = socket.display();

        match self {
            Self::OtherUser { peer_uid, own_uid } => format!(
                "{socket} is served by uid {peer_uid}, and this command runs as uid {own_uid}, so \
                 zaz will not use it"
            ),
            Self::PeerUnknown(e) => {
                format!("zaz could not tell which user serves {socket}: {e}, so it will not use it")
            }
            Self::Denied { owner: Some(owner) } => format!(
                "the system denied the connect to {socket}, a socket file uid {owner} owns, so zaz \
                 will not use it"
            ),
            Self::Denied { owner: None } => {
                format!("the system denied the connect to {socket}, so zaz will not use it")
            }
            Self::DeniedByDirectory => format!(
                "the system denied the connect to {socket}: a directory on the way to it cannot be \
                 searched, so zaz will not use it"
            ),
            Self::Busy => format!(
                "{socket} has a server that is too busy to accept a connection, so zaz leaves it \
                 alone"
            ),
            Self::InUse => format!(
                "{socket} is open in a process that does not answer as a daemon, so zaz will not \
                 take it over"
            ),
            Self::NotASocket => {
                format!("{socket} exists and is not a socket, so zaz will not replace it")
            }
        }
    }
}

/// What the system said about the other end of a connection.
#[derive(Debug)]
enum PeerLookup {
    Uid(u32),
    /// The peer closed its end before the lookup, with its uid when the system still has it.
    Exited(Option<u32>),
    Failed(io::Error),
}

impl PeerLookup {
    fn of(stream: &UnixStream) -> Self {
        match stream.peer_cred() {
            Ok(peer) => Self::Uid(peer.uid()),
            Err(e) if e.kind() == io::ErrorKind::NotConnected => Self::Exited(exited_uid(stream)),
            Err(e) => Self::Failed(e),
        }
    }
}

/// The uid of a peer that has closed its end.
///
/// macOS asks for the peer's pid first, which fails then, while the uid is still there to read.
///
/// Without it, another user's server that accepts and closes at once would read as no server, and a
/// start would remove its socket.
#[cfg(target_vendor = "apple")]
fn exited_uid(stream: &UnixStream) -> Option<u32> {
    use std::os::fd::AsRawFd;

    let mut uid = 0;
    let mut gid = 0;
    // SAFETY: the descriptor is open for as long as `stream` is borrowed, and both pointers are to
    // live locals of the types the call writes.
    let result = unsafe { nix::libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };

    (result == 0).then_some(uid)
}

/// Linux records the peer's credentials when it listens, so its lookup never finds the peer gone.
#[cfg(not(target_vendor = "apple"))]
fn exited_uid(_stream: &UnixStream) -> Option<u32> {
    None
}

/// The process that serves the other end of `stream`. The system reports 0 for one that this process
/// cannot see.
pub(crate) fn server_pid(stream: &UnixStream) -> Option<u32> {
    let pid = stream.peer_cred().ok()?.pid()?;

    u32::try_from(pid).ok().filter(|pid| *pid != 0)
}

#[derive(Debug)]
enum Verdict {
    Trusted,
    /// The peer is gone and nothing speaks against it, so there is nobody to reach.
    Gone,
    Refused(SocketReason),
}

fn judge(lookup: PeerLookup, own_uid: u32) -> Verdict {
    match lookup {
        PeerLookup::Uid(peer_uid) if peer_uid == own_uid => Verdict::Trusted,
        PeerLookup::Uid(peer_uid) => {
            Verdict::Refused(SocketReason::OtherUser { peer_uid, own_uid })
        }
        PeerLookup::Exited(Some(peer_uid)) if peer_uid != own_uid => {
            Verdict::Refused(SocketReason::OtherUser { peer_uid, own_uid })
        }
        PeerLookup::Exited(_) => Verdict::Gone,
        PeerLookup::Failed(e) => Verdict::Refused(SocketReason::PeerUnknown(e)),
    }
}

/// Check that the process on the other end of `stream`, which was connected to `socket`, runs as
/// `own_uid`.
pub(crate) fn check_server(
    stream: &UnixStream,
    socket: &Path,
    own_uid: u32,
) -> Result<(), DaemonError> {
    let lookup = PeerLookup::of(stream);

    // A test cannot serve a socket as another user, so a debug build lets it name one path whose
    // server counts as another user. The uid put in its place is never this user's, so the
    // variable can only add a refusal.
    #[cfg(debug_assertions)]
    let lookup = match std::env::var_os("ZAZ_TEST_FOREIGN_SOCKET") {
        Some(foreign) if Path::new(&foreign) == socket => PeerLookup::Uid(own_uid.wrapping_add(1)),
        _ => lookup,
    };

    match judge(lookup, own_uid) {
        Verdict::Trusted => Ok(()),
        Verdict::Gone => Err(DaemonError::Connect {
            socket: socket.to_path_buf(),
            source: io::ErrorKind::NotConnected.into(),
        }),
        Verdict::Refused(reason) => Err(refusal(socket, reason, own_uid)),
    }
}

/// Whether a process has the socket at `path` open.
///
/// A stream connect cannot say. macOS refuses one to a full backlog exactly as it refuses one to a
/// socket file that a dead server left. A datagram connect can. The system looks up the socket's
/// owner, then compares the types, and only a socket that is open has a type to differ in. The
/// server never sees the attempt.
pub(crate) fn is_open(path: &Path) -> io::Result<bool> {
    match UnixDatagram::unbound()?.connect(path) {
        Ok(()) => Ok(true),
        Err(e) if e.raw_os_error() == Some(nix::libc::EPROTOTYPE) => Ok(true),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            ) =>
        {
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

/// Check that a daemon may remove what is at `socket` and bind there. Only a missing path and a
/// socket that no process has open pass.
pub(crate) fn check_replaceable(socket: &Path, own_uid: u32) -> Result<(), DaemonError> {
    match std::fs::metadata(socket) {
        Ok(found) if !found.file_type().is_socket() => {
            return Err(refusal(socket, SocketReason::NotASocket, own_uid))
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(connect_error(socket, e, own_uid)),
    }

    match is_open(socket) {
        Ok(false) => Ok(()),
        Ok(true) => Err(refusal(socket, SocketReason::InUse, own_uid)),
        Err(e) => Err(connect_error(socket, e, own_uid)),
    }
}

/// The refusal of a server whose backlog is full.
pub(crate) fn busy(socket: &Path, own_uid: u32) -> DaemonError {
    refusal(socket, SocketReason::Busy, own_uid)
}

/// What a failed connect to `socket` means. A denied one is a refusal, since a daemon may well be
/// there. One that finds the backlog full is a refusal too, since a server is there.
pub(crate) fn connect_error(socket: &Path, source: io::Error, own_uid: u32) -> DaemonError {
    let unreached = |source| DaemonError::Connect {
        socket: socket.to_path_buf(),
        source,
    };

    match source.kind() {
        io::ErrorKind::PermissionDenied => {}
        io::ErrorKind::WouldBlock => return busy(socket, own_uid),
        _ => return unreached(source),
    }

    // The connect follows a link, so this looks at what the connect was denied.
    let reason = match std::fs::metadata(socket) {
        Ok(found) => SocketReason::Denied {
            owner: Some(found.uid()),
        },
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => SocketReason::DeniedByDirectory,
        // It went away since the connect, which is a socket that is not there.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return unreached(e),
        Err(_) => SocketReason::Denied { owner: None },
    };

    refusal(socket, reason, own_uid)
}

fn refusal(socket: &Path, reason: SocketReason, own_uid: u32) -> DaemonError {
    let advice = advice(socket, &reason, own_uid);

    DaemonError::SocketRefused {
        socket: socket.to_path_buf(),
        reason,
        advice,
    }
}

/// What the user can do about a refused socket.
fn advice(socket: &Path, reason: &SocketReason, own_uid: u32) -> String {
    const ELSEWHERE: &str = "pass another path with --socket";

    match reason {
        SocketReason::OtherUser { .. } => takeover_advice(socket, own_uid),
        SocketReason::Denied { owner: Some(owner) } if *owner != own_uid => {
            takeover_advice(socket, own_uid)
        }
        // This user's own socket may be their live daemon's, behind a changed mode or a sandbox.
        SocketReason::Denied { .. } => {
            "Check its mode, and whether a sandbox limits this command".to_string()
        }
        SocketReason::DeniedByDirectory => {
            format!("Check the modes of the directories above it, or {ELSEWHERE}")
        }
        SocketReason::PeerUnknown(_) | SocketReason::Busy => {
            format!("Run the command again, or {ELSEWHERE}")
        }
        SocketReason::InUse => format!("Stop that process first, or {ELSEWHERE}"),
        SocketReason::NotASocket => format!("Check the path, or {ELSEWHERE}"),
    }
}

/// How to take over a path that another user's socket sits on.
fn takeover_advice(socket: &Path, own_uid: u32) -> String {
    // Another user's daemon leaves a lock file this user cannot open, so a start fails on it until
    // it is gone too.
    let lock = DaemonLock::path_for_socket(socket);
    let foreign_lock = std::fs::symlink_metadata(&lock).is_ok_and(|found| found.uid() != own_uid);

    let removable = may_remove(socket, own_uid) && (!foreign_lock || may_remove(&lock, own_uid));
    if !removable {
        return "You cannot remove it, so pass another path with --socket".to_string();
    }

    let files = if foreign_lock {
        format!("it and {}", lock.display())
    } else {
        "it".to_string()
    };

    // Under sudo the other user is often the person themselves, with a daemon still running.
    format!(
        "Stop that server first, then remove {files} to take the path over, or pass another path \
         with --socket"
    )
}

/// Whether this user can unlink what is at `path`.
fn may_remove(path: &Path, own_uid: u32) -> bool {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let (Ok(dir), Ok(entry)) = (std::fs::metadata(parent), std::fs::symlink_metadata(path)) else {
        return false;
    };
    let writable = nix::unistd::faccessat(
        nix::fcntl::AT_FDCWD,
        parent,
        AccessFlags::W_OK | AccessFlags::X_OK,
        AtFlags::AT_EACCESS,
    )
    .is_ok();

    writable && sticky_allows(dir.mode(), dir.uid(), entry.uid(), own_uid)
}

/// A sticky directory lets only root, its owner, or an entry's owner remove the entry.
fn sticky_allows(dir_mode: u32, dir_uid: u32, entry_uid: u32, own_uid: u32) -> bool {
    const STICKY: u32 = 0o1000;

    dir_mode & STICKY == 0 || own_uid == 0 || own_uid == dir_uid || own_uid == entry_uid
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use tempfile::TempDir;

    fn own_uid() -> u32 {
        nix::unistd::geteuid().as_raw()
    }

    /// Catches a rule that lets root through on either side, or that reads an exited peer of
    /// another user as nobody.
    #[test]
    fn only_the_users_own_server_is_trusted() {
        let refused = |lookup, own| {
            matches!(
                judge(lookup, own),
                Verdict::Refused(SocketReason::OtherUser { .. })
            )
        };

        assert!(matches!(judge(PeerLookup::Uid(501), 501), Verdict::Trusted));
        assert!(refused(PeerLookup::Uid(502), 501));
        assert!(refused(PeerLookup::Uid(0), 501));
        assert!(refused(PeerLookup::Uid(501), 0));
        assert!(refused(PeerLookup::Exited(Some(502)), 501));
        assert!(matches!(
            judge(PeerLookup::Exited(Some(501)), 501),
            Verdict::Gone
        ));
        assert!(matches!(
            judge(PeerLookup::Exited(None), 501),
            Verdict::Gone
        ));

        let failed = PeerLookup::Failed(io::ErrorKind::InvalidInput.into());
        assert!(matches!(
            judge(failed, 501),
            Verdict::Refused(SocketReason::PeerUnknown(_))
        ));
    }

    /// The system must still name the user behind a server that accepts and closes at once.
    /// Otherwise a start reads another user's live socket as stale.
    #[tokio::test]
    async fn a_peer_that_closed_its_end_still_has_a_uid() {
        let temp = TempDir::new().unwrap();
        let socket = temp.path().join("x.sock");
        let listener = UnixListener::bind(&socket).unwrap();

        let stream = UnixStream::connect(&socket).await.unwrap();
        drop(listener.accept().unwrap());

        let lookup = PeerLookup::of(&stream);
        let expected = own_uid();
        if cfg!(target_vendor = "apple") {
            assert!(
                matches!(lookup, PeerLookup::Exited(Some(uid)) if uid == expected),
                "{lookup:?}"
            );
        } else {
            assert!(
                matches!(lookup, PeerLookup::Uid(uid) if uid == expected),
                "{lookup:?}"
            );
        }
    }

    #[test]
    fn a_sticky_directory_keeps_other_users_entries() {
        let cases = [
            (0o755, 1, 2, 501, true),
            (0o1777, 0, 502, 501, false),
            (0o1777, 0, 501, 501, true),
            (0o1777, 501, 502, 501, true),
            (0o1777, 1, 502, 0, true),
        ];

        for (mode, dir_uid, entry_uid, own, expected) in cases {
            assert_eq!(
                sticky_allows(mode, dir_uid, entry_uid, own),
                expected,
                "mode {mode:o}, dir {dir_uid}, entry {entry_uid}, own {own}"
            );
        }
    }

    /// Catches advice that cannot be followed, and a takeover that leaves the lock file in the
    /// way.
    ///
    /// The files here belong to whoever runs the test, so a uid one higher sees them as another
    /// user's.
    #[test]
    fn the_advice_names_what_has_to_go() {
        let temp = TempDir::new().unwrap();
        let socket = temp.path().join("x.sock");
        std::fs::write(&socket, "").unwrap();
        let lock = DaemonLock::path_for_socket(&socket);
        let other = own_uid().wrapping_add(1);

        assert_eq!(
            takeover_advice(&socket, other),
            "Stop that server first, then remove it to take the path over, or pass another path \
             with --socket"
        );

        std::fs::write(&lock, "").unwrap();
        assert_eq!(
            takeover_advice(&socket, other),
            format!(
                "Stop that server first, then remove it and {} to take the path over, or pass \
                 another path with --socket",
                lock.display()
            )
        );
        // A lock of the user's own does not stop a start.
        assert_eq!(
            takeover_advice(&socket, own_uid()),
            "Stop that server first, then remove it to take the path over, or pass another path \
             with --socket"
        );

        assert_eq!(
            takeover_advice(&temp.path().join("missing/x.sock"), other),
            "You cannot remove it, so pass another path with --socket"
        );
    }

    /// Linux answers `EAGAIN` while a listener's backlog is full. Catches that read as no daemon,
    /// which lets a start remove a live server's socket.
    #[test]
    fn a_server_too_busy_to_accept_is_a_refusal() {
        let busy = io::Error::from_raw_os_error(nix::libc::EAGAIN);

        let error = connect_error(Path::new("/nowhere/x.sock"), busy, 501);

        assert!(error.is_refusal(), "{error:?}");
        assert!(!error.is_peer_refusal(), "{error:?}");
        assert_eq!(
            error.to_string(),
            "/nowhere/x.sock has a server that is too busy to accept a connection, so zaz leaves \
             it alone. Run the command again, or pass another path with --socket"
        );
    }

    /// The same through a real full backlog, which macOS answers as it does for a dead socket.
    /// Nothing here accepts a connection.
    #[tokio::test]
    async fn a_full_backlog_is_a_busy_server() {
        let temp = TempDir::new().unwrap();
        let socket = temp.path().join("x.sock");
        let unbound = tokio::net::UnixSocket::new_stream().unwrap();
        unbound.bind(&socket).unwrap();
        let _listener = unbound.listen(1).unwrap();
        let mut pending = Vec::new();
        while let Ok(stream) = UnixStream::connect(&socket).await {
            pending.push(stream);
            assert!(pending.len() < 100, "the backlog never filled");
        }

        let refused = crate::server::Client::connect(&socket).await.err();

        assert!(
            refused.as_ref().is_some_and(DaemonError::is_busy_refusal),
            "{refused:?}"
        );
    }

    /// Catches a start that is stopped by the socket file a killed daemon left.
    #[tokio::test]
    async fn a_dead_servers_socket_is_replaceable_and_unreachable() {
        let temp = TempDir::new().unwrap();
        let socket = temp.path().join("x.sock");
        drop(UnixListener::bind(&socket).unwrap());

        let unreached = crate::server::Client::connect(&socket).await.err();

        assert!(
            matches!(unreached, Some(DaemonError::Connect { .. })),
            "{unreached:?}"
        );
        check_replaceable(&socket, own_uid()).unwrap();
        check_replaceable(&temp.path().join("missing.sock"), own_uid()).unwrap();
    }

    #[test]
    fn a_denied_socket_of_the_users_own_is_not_to_be_removed() {
        let socket = Path::new("/nowhere/x.sock");
        let own = SocketReason::Denied { owner: Some(501) };

        let advised = advice(socket, &own, 501);

        assert!(advised.starts_with("Check its mode"), "{advised}");
        assert!(!advised.contains("Remove"), "{advised}");
    }

    #[test]
    fn a_failed_lookup_is_a_refusal_that_names_the_socket() {
        let reason = SocketReason::PeerUnknown(io::Error::other("lookup broke"));

        let message = refusal(Path::new("/nowhere/x.sock"), reason, 501).to_string();

        assert_eq!(
            message,
            "zaz could not tell which user serves /nowhere/x.sock: lookup broke, so it will not \
             use it. Run the command again, or pass another path with --socket"
        );
    }
}
