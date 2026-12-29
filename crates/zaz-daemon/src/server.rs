//! Unix socket server.

use crate::{
    ApiRequest, ApiResponse, ConfigOrigin, DaemonError, DaemonLock, DaemonTarget, EngineCommand,
};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixSocket, UnixStream};
use tokio::sync::{mpsc, watch};

/// Connections the kernel may queue before the server accepts them. The kernel caps it lower.
const LISTEN_BACKLOG: u32 = 1024;

/// How long a refused client gets to read why, before its connection closes.
const REFUSAL_LINGER: Duration = Duration::from_secs(1);

/// Get socket path for a specific config file.
///
/// 1. If `.zaz/` directory exists in the config's parent directory, uses `.zaz/daemon.sock`
/// 2. Otherwise, uses `~/.local/state/zaz/<hash>.sock` where hash is based on config path
/// 3. With no absolute `HOME`, uses `/tmp/zaz-<uid>/<hash>.sock`. Whoever binds or connects
///    there first checks that directory with [`secure_fallback`](crate::secure_fallback).
pub fn socket_path_for_config(config_path: &Path) -> PathBuf {
    // Canonicalize the config path for consistent hashing
    let canonical = config_path
        .canonicalize()
        .unwrap_or_else(|_| config_path.to_path_buf());

    // Check if .zaz directory exists in project
    if let Some(parent) = canonical.parent() {
        let zaz_dir = parent.join(".zaz");
        if zaz_dir.is_dir() {
            return zaz_dir.join("daemon.sock");
        }
    }

    // Fall back to user state directory with hashed path
    let hash = {
        let mut hasher = DefaultHasher::new();
        canonical.hash(&mut hasher);
        hasher.finish()
    };

    // The fallback is created by whoever binds there, through the check that guards it.
    let state_dir = crate::state_dir::socket_dir();
    if !crate::state_dir::is_fallback(&state_dir) && !state_dir.exists() {
        let _ = std::fs::create_dir_all(&state_dir);
        let _ = std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700));
    }

    state_dir.join(format!("{:016x}.sock", hash))
}

/// Resolve the daemon a command invocation is addressing.
///
/// Resolution order:
/// 1. Explicit `--socket` override, if provided
/// 2. Project config discovered by walking upward from `start_dir`
/// 3. Actionable error if no project config can be found
pub fn resolve_target(
    explicit_socket: Option<PathBuf>,
    start_dir: &Path,
) -> Result<DaemonTarget, DaemonError> {
    if let Some(socket) = explicit_socket {
        return Ok(DaemonTarget::explicit(socket));
    }

    let (config_path, origin) =
        discover_config_with_origin(start_dir).ok_or_else(|| DaemonError::SocketResolution {
            start_dir: start_dir.to_path_buf(),
        })?;

    Ok(DaemonTarget::for_config(config_path, origin))
}

/// Resolve the daemon or the workspace supervisor that a control command addresses.
///
/// The nearest match above `start_dir` wins. A directory with a config is a project, and one with a
/// `.zaz/` directory and no config is a workspace root. [`resolve_target`] passes a workspace root,
/// and can reach an unrelated project above it. It is for the clients that serve one project.
pub fn resolve_control_target(start_dir: &Path) -> Result<DaemonTarget, DaemonError> {
    let project = discover_config_with_origin(start_dir);
    let workspace = discover_workspace_root_upward(start_dir);

    // Both paths are ancestors of one directory, so the longer one is the nearer one. No directory
    // is both, since a config rules out a workspace root.
    match (project, workspace) {
        (Some((config, origin)), Some(root))
            if config.parent().is_some_and(|dir| dir.starts_with(&root)) =>
        {
            Ok(DaemonTarget::for_config(config, origin))
        }
        (_, Some(root)) => {
            let origin = if root == start_dir {
                ConfigOrigin::CurrentDir
            } else {
                ConfigOrigin::Upward
            };

            Ok(DaemonTarget::workspace(root, origin))
        }
        (Some((config, origin)), None) => Ok(DaemonTarget::for_config(config, origin)),
        (None, None) => Err(DaemonError::SocketResolution {
            start_dir: start_dir.to_path_buf(),
        }),
    }
}

/// Walk upward from `start_dir` looking for a zaz config file.
///
/// Returns the path of the first matching `zaz.toml` or `zaz.json` found, or
/// `None` if the walk reaches the filesystem root without finding one.
pub fn discover_config_upward(start_dir: &Path) -> Option<PathBuf> {
    discover_config_with_origin(start_dir).map(|(path, _)| path)
}

/// Walk upward from `start_dir`, reporting whether the config was found in that
/// directory or above it.
///
/// The distinction is what lets a message stay quiet about a config the operator
/// is standing next to, and explain one that was found somewhere they cannot see.
fn discover_config_with_origin(start_dir: &Path) -> Option<(PathBuf, ConfigOrigin)> {
    let mut current = if start_dir.is_file() {
        start_dir.parent()?.to_path_buf()
    } else {
        start_dir.to_path_buf()
    };

    let mut origin = ConfigOrigin::CurrentDir;

    loop {
        for filename in zaz_config::CONFIG_FILES {
            let path = current.join(filename);
            if path.is_file() {
                return Some((path, origin));
            }
        }

        if !current.pop() {
            return None;
        }

        origin = ConfigOrigin::Upward;
    }
}

/// Walk upward from `start_dir` looking for a workspace root.
///
/// A workspace root is a directory that holds a `.zaz/` directory but no
/// `zaz.toml`/`zaz.json`. The config-file exclusion is what distinguishes a
/// workspace root from a member config directory: a member that owns its own
/// `.zaz/daemon.sock` keeps it for the member daemon, so the walk steps past
/// the member and the supervisor binds the root above it.
///
/// Returns the workspace root directory, or `None` if the walk reaches the
/// filesystem root without finding one.
pub fn discover_workspace_root_upward(start_dir: &Path) -> Option<PathBuf> {
    let mut current = if start_dir.is_file() {
        start_dir.parent()?.to_path_buf()
    } else {
        start_dir.to_path_buf()
    };

    loop {
        let has_zaz_dir = current.join(".zaz").is_dir();
        let has_config = zaz_config::CONFIG_FILES
            .iter()
            .any(|filename| current.join(filename).is_file());

        if has_zaz_dir && !has_config {
            return Some(current);
        }

        if !current.pop() {
            return None;
        }
    }
}

/// Resolve the workspace supervisor's socket for a command invocation.
///
/// Resolution order mirrors [`resolve_target`]:
/// 1. Explicit `--socket` override, if provided
/// 2. `<root>/.zaz/daemon.sock` for the nearest workspace root above `start_dir`
/// 3. Actionable error if no workspace root can be found
pub fn resolve_workspace_socket(
    explicit_socket: Option<PathBuf>,
    start_dir: &Path,
) -> Result<PathBuf, DaemonError> {
    if let Some(socket) = explicit_socket {
        return Ok(socket);
    }

    let root = discover_workspace_root_upward(start_dir).ok_or_else(|| {
        DaemonError::WorkspaceSocketResolution {
            start_dir: start_dir.to_path_buf(),
        }
    })?;

    Ok(workspace_socket(&root))
}

/// The socket of the supervisor of the workspace at `root`.
pub(crate) fn workspace_socket(root: &Path) -> PathBuf {
    root.join(".zaz").join("daemon.sock")
}

/// How long an exiting daemon waits for clients to read the replies it owes them. It has to stay
/// well under the margin a launcher adds to the daemon's stop budget before it kills the daemon.
const REPLY_WAIT: Duration = Duration::from_secs(2);

/// The replies a server owes: one for each request it has read and not yet answered in full.
///
/// A connection writes its reply on a task of its own, which ends with the process. So an exiting
/// daemon waits here, or it cuts off a client that is still reading.
#[derive(Debug, Clone, Default)]
pub struct Replies {
    owed: Arc<watch::Sender<usize>>,
}

/// One reply that is owed, until this drops.
struct OwedReply(Arc<watch::Sender<usize>>);

impl Drop for OwedReply {
    fn drop(&mut self) {
        self.0.send_modify(|owed| *owed -= 1);
    }
}

impl Replies {
    fn owe(&self) -> OwedReply {
        self.owed.send_modify(|owed| *owed += 1);

        OwedReply(Arc::clone(&self.owed))
    }

    /// Wait until every owed reply is written, or for [`REPLY_WAIT`]. A connection with no request
    /// in progress is owed nothing.
    ///
    /// Call this last, once nothing is left that could still answer a request.
    pub async fn finish(&self) {
        if !self.finish_within(REPLY_WAIT).await {
            tracing::warn!("a client did not read its reply before the shutdown ended");
        }
    }

    /// Returns whether every owed reply was written within `limit`.
    async fn finish_within(&self, limit: Duration) -> bool {
        let mut owed = self.owed.subscribe();
        let waiting = *owed.borrow();
        if waiting == 0 {
            return true;
        }

        tracing::info!(
            replies = waiting,
            "waiting for clients to read their replies"
        );
        let written = async { owed.wait_for(|owed| *owed == 0).await.is_ok() };

        tokio::time::timeout(limit, written).await.unwrap_or(false)
    }
}

/// Unix socket server for the daemon API.
pub struct Server {
    listener: UnixListener,
    socket_path: PathBuf,

    /// The only user this server answers.
    owner_uid: u32,

    command_tx: mpsc::Sender<EngineCommand>,
    shutdown_tx: mpsc::Sender<()>,
    replies: Replies,
}

impl Server {
    /// Create a new server bound to the given socket path.
    ///
    /// `shutdown_tx` is fired by a connection handler once it has written the
    /// response to a `Shutdown` request, so the daemon only tears down after the
    /// acknowledgement has reached the wire.
    ///
    /// `lock` must be held for `path`, which keeps out every daemon that takes
    /// the lock. A socket file already there is replaced when no process has it
    /// open. One that is open, and a file that is not a socket, are refused.
    ///
    /// The server answers only clients that run as this process's effective user.
    pub async fn bind(
        path: impl AsRef<Path>,
        lock: &DaemonLock,
        command_tx: mpsc::Sender<EngineCommand>,
        shutdown_tx: mpsc::Sender<()>,
    ) -> Result<Self, DaemonError> {
        let path = path.as_ref();
        debug_assert_eq!(lock.path(), DaemonLock::path_for_socket(path));

        // Before anything is removed, since the removal is in the directory being checked.
        crate::state_dir::secure_fallback(path, true)?;

        // An older daemon takes no lock, and another program knows of none. The check sits right
        // before the removal, since a process can still bind the path between the two.
        let owner_uid = nix::unistd::geteuid().as_raw();
        crate::peer::check_replaceable(path, owner_uid)?;
        if path.exists() {
            std::fs::remove_file(path).map_err(DaemonError::Bind)?;
        }

        // Ensure parent directory exists
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(DaemonError::Bind)?;
        }

        // The socket file starts with the mode the umask gives it. A socket that does not listen
        // refuses every connect, so nobody gets in before the mode is narrowed.
        let socket = UnixSocket::new_stream().map_err(DaemonError::Bind)?;
        socket.bind(path).map_err(DaemonError::Bind)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(DaemonError::Bind)?;
        let listener = socket.listen(LISTEN_BACKLOG).map_err(DaemonError::Bind)?;

        tracing::info!(path = %path.display(), "API server listening");
        Ok(Self {
            listener,
            socket_path: path.to_path_buf(),
            owner_uid,
            command_tx,
            shutdown_tx,
            replies: Replies::default(),
        })
    }

    /// The replies this server owes. They outlive the server.
    pub fn replies(&self) -> Replies {
        self.replies.clone()
    }

    /// Get the socket path.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Accept and handle connections.
    pub async fn run(&self) -> Result<(), DaemonError> {
        loop {
            match self.listener.accept().await {
                Ok((stream, _)) => {
                    // The socket's mode is not enough. Whoever can write its directory can move the
                    // socket aside before the mode is set, and a mode can be loosened later.
                    if let Err(reason) = check_peer(&stream, self.owner_uid) {
                        tracing::warn!(%reason, "client refused");
                        tokio::spawn(refuse_connection(stream, reason));
                        continue;
                    }

                    tracing::info!("client connected");
                    let command_tx = self.command_tx.clone();
                    let shutdown_tx = self.shutdown_tx.clone();
                    let replies = self.replies.clone();
                    tokio::spawn(async move {
                        if let Err(e) =
                            handle_connection(stream, command_tx, shutdown_tx, replies).await
                        {
                            tracing::info!(error = %e, "client disconnected");
                        } else {
                            tracing::info!("client disconnected");
                        }
                    });
                }
                Err(e) => {
                    tracing::error!(error = %e, "accept error");
                }
            }
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // Clean up socket file
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

/// Check that the process on the other end of `stream` runs as `owner_uid`. The error says why
/// not. Root gets no exception.
fn check_peer(stream: &UnixStream, owner_uid: u32) -> Result<(), String> {
    match stream.peer_cred() {
        Ok(peer) if peer.uid() == owner_uid => Ok(()),
        Ok(peer) => Err(format!(
            "this daemon runs as uid {owner_uid} and refuses clients of other users; \
             this client runs as uid {}",
            peer.uid()
        )),
        Err(e) => Err(format!("could not tell which user the client runs as: {e}")),
    }
}

/// Tell a client why it is refused, then close its connection. None of its input is acted on.
async fn refuse_connection(mut stream: UnixStream, reason: String) {
    let Ok(mut reply) = serde_json::to_vec(&ApiResponse::error(reason)) else {
        return;
    };
    reply.push(b'\n');

    // Closing at once would fail the client's own write, and it would never read the reply. So its
    // input is thrown away until it hangs up.
    let _ = tokio::time::timeout(REFUSAL_LINGER, async {
        stream.write_all(&reply).await?;
        tokio::io::copy(&mut stream, &mut tokio::io::sink()).await
    })
    .await;
}

async fn handle_connection(
    stream: UnixStream,
    command_tx: mpsc::Sender<EngineCommand>,
    shutdown_tx: mpsc::Sender<()>,
    replies: Replies,
) -> Result<(), DaemonError> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut line = String::new();

    while reader
        .read_line(&mut line)
        .await
        .map_err(DaemonError::Connection)?
        > 0
    {
        let owed = replies.owe();
        let mut is_shutdown = false;
        let response = match serde_json::from_str::<ApiRequest>(&line) {
            Ok(request) => {
                is_shutdown = matches!(request, ApiRequest::Shutdown);

                // Send command to engine and wait for response
                let (response_tx, response_rx) = tokio::sync::oneshot::channel();
                let command = EngineCommand {
                    request,
                    response_tx,
                };

                if command_tx.send(command).await.is_err() {
                    ApiResponse::error("engine unavailable")
                } else {
                    match response_rx.await {
                        Ok(response) => response,
                        Err(_) => ApiResponse::error("no response from engine"),
                    }
                }
            }
            Err(e) => ApiResponse::error(format!("invalid request: {}", e)),
        };

        let response_json = serde_json::to_string(&response)?;
        let write_result = async {
            writer.write_all(response_json.as_bytes()).await?;
            writer.write_all(b"\n").await
        }
        .await;
        drop(owed);

        if is_shutdown {
            // Trigger teardown only after the acknowledgement has been written,
            // so the client reliably receives the response before the daemon
            // drops the connection. Fire even on a write error so an explicit
            // shutdown request is still honored when the client has gone away.
            let _ = shutdown_tx.send(()).await;
        }
        write_result.map_err(DaemonError::Connection)?;

        line.clear();
    }

    Ok(())
}

/// How long a connect waits before it tries a refused socket again. A server is between its bind and
/// its listen for microseconds.
const REFUSED_RETRY: Duration = Duration::from_millis(20);

/// Connect to `path`, and tell a full backlog from a socket that nobody serves.
async fn connect_stream(path: &Path, own_uid: u32) -> Result<UnixStream, DaemonError> {
    let refused = match UnixStream::connect(path).await {
        Ok(stream) => return Ok(stream),
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => e,
        Err(e) => return Err(crate::peer::connect_error(path, e, own_uid)),
    };
    if !crate::peer::is_open(path).unwrap_or(false) {
        return Err(crate::peer::connect_error(path, refused, own_uid));
    }

    // A server that has bound and does not listen yet refuses too, and is not busy.
    tokio::time::sleep(REFUSED_RETRY).await;
    match UnixStream::connect(path).await {
        Ok(stream) => Ok(stream),
        Err(e)
            if e.kind() == std::io::ErrorKind::ConnectionRefused
                && crate::peer::is_open(path).unwrap_or(false) =>
        {
            Err(crate::peer::busy(path, own_uid))
        }
        Err(e) => Err(crate::peer::connect_error(path, e, own_uid)),
    }
}

/// Client for connecting to the daemon API.
pub struct Client {
    reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    writer: tokio::net::unix::OwnedWriteHalf,
    server_pid: Option<u32>,
}

impl Client {
    /// Connect to the daemon at the given socket path.
    ///
    /// The server must run as this process's effective user. One that does not, and a connect the
    /// system denies, are a [`DaemonError::SocketRefused`].
    pub async fn connect(path: impl AsRef<Path>) -> Result<Self, DaemonError> {
        Self::connect_as(path.as_ref(), nix::unistd::geteuid().as_raw()).await
    }

    async fn connect_as(path: &Path, own_uid: u32) -> Result<Self, DaemonError> {
        // A socket in the shared fallback is trusted only when the directory is this user's.
        crate::state_dir::secure_fallback(path, false).map_err(|e| match e {
            // A missing fallback is a socket that cannot be reached, as any missing directory is.
            DaemonError::Directory { source, .. } => DaemonError::Connect {
                socket: path.to_path_buf(),
                source,
            },
            other => other,
        })?;

        let stream = connect_stream(path, own_uid).await?;
        crate::peer::check_server(&stream, path, own_uid)?;
        let server_pid = crate::peer::server_pid(&stream);
        let (reader, writer) = stream.into_split();
        Ok(Self {
            reader: BufReader::new(reader),
            writer,
            server_pid,
        })
    }

    /// The process that serves the socket, as the system reported it at the connect. `None` when
    /// this process cannot see it, as from another pid namespace.
    pub fn server_pid(&self) -> Option<u32> {
        self.server_pid
    }

    /// Wait for the server to close this connection, and drop whatever it still sends.
    ///
    /// A daemon keeps a connection open until its client leaves or the daemon exits, so after a
    /// `Shutdown` this returns when the daemon is gone. Unlike a check of its pid, that holds for
    /// a daemon whose parent has not reaped it.
    pub async fn closed(&mut self) {
        let mut line = Vec::new();
        while let Ok(1..) = self.reader.read_until(b'\n', &mut line).await {
            line.clear();
        }
    }

    /// Send a request and receive a response.
    pub async fn request(&mut self, request: &ApiRequest) -> Result<ApiResponse, DaemonError> {
        let request_json = serde_json::to_string(request)?;
        self.writer
            .write_all(request_json.as_bytes())
            .await
            .map_err(DaemonError::Connection)?;
        self.writer
            .write_all(b"\n")
            .await
            .map_err(DaemonError::Connection)?;

        let mut line = String::new();
        self.reader
            .read_line(&mut line)
            .await
            .map_err(DaemonError::Connection)?;
        if !line.ends_with('\n') {
            return Err(DaemonError::Connection(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "the daemon closed the connection before it finished its reply",
            )));
        }

        let response: ApiResponse = serde_json::from_str(&line)?;
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ApiRequest;
    use tempfile::TempDir;

    /// Catches a cut-off reply that reads as malformed JSON, which hides that the daemon went away.
    #[tokio::test]
    async fn a_reply_that_is_cut_off_says_the_daemon_closed_the_connection() {
        for part in ["", r#"{"type":"#] {
            let temp = TempDir::new().unwrap();
            let socket = temp.path().join("x.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let server = async {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                stream.read_line(&mut String::new()).await.unwrap();
                stream.write_all(part.as_bytes()).await.unwrap();
            };
            let client = async {
                let mut client = Client::connect(&socket).await.unwrap();
                client.request(&ApiRequest::Status).await
            };

            let ((), reply) = tokio::join!(server, client);

            let error = reply.unwrap_err().to_string();
            assert!(error.contains("closed the connection"), "{part:?}: {error}");
        }
    }

    /// Catches a client that never reads and keeps a daemon from exiting.
    #[tokio::test]
    async fn the_wait_for_an_owed_reply_is_bounded() {
        let replies = Replies::default();
        let owed = replies.owe();

        assert!(!replies.finish_within(Duration::from_millis(10)).await);

        drop(owed);
        assert!(replies.finish_within(Duration::ZERO).await);
    }

    /// Catches a client that trusts whoever answers. The listener is this user's, so a client
    /// with another uid sees another user's server.
    #[tokio::test]
    async fn a_server_of_another_user_is_refused_and_named() {
        let temp = TempDir::new().unwrap();
        let socket = temp.path().join("x.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let own = nix::unistd::geteuid().as_raw();
        let client = own.wrapping_add(1);

        let Err(error) = Client::connect_as(&socket, client).await else {
            panic!("the server runs as another user");
        };

        assert!(error.is_peer_refusal(), "{error:?}");
        let expected = format!(
            "{} is served by uid {own}, and this command runs as uid {client}",
            socket.display()
        );
        assert!(error.to_string().starts_with(&expected), "{error}");
    }

    /// Catches a client failure worded as the daemon's own failure to bind.
    #[tokio::test]
    async fn a_client_failure_says_it_is_the_connection_that_failed() {
        let temp = TempDir::new().unwrap();
        let socket = temp.path().join("x.sock");

        let Err(error) = Client::connect(&socket).await else {
            panic!("nothing listens there");
        };
        let message = error.to_string();
        let expected = format!("failed to connect to {}: ", socket.display());
        assert!(message.starts_with(&expected), "{message}");

        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let mut client = Client::connect(&socket).await.unwrap();
        drop(listener.accept().unwrap());

        let message = client
            .request(&ApiRequest::Status)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            message.starts_with("socket connection failed: "),
            "{message}"
        );
    }

    #[tokio::test]
    #[ignore = "requires Unix socket permissions"]
    async fn test_client_server_communication() {
        // This test requires Unix socket creation which may be blocked by sandbox
        let test_dir = std::path::PathBuf::from("/tmp/claude/zaz-test");
        std::fs::create_dir_all(&test_dir).unwrap();
        let socket_path = test_dir.join(format!("test-{}.sock", std::process::id()));

        let (command_tx, mut command_rx) = mpsc::channel::<EngineCommand>(32);
        let (shutdown_tx, _shutdown_rx) = mpsc::channel::<()>(1);

        // Start server
        let lock = DaemonLock::acquire(&socket_path).unwrap();
        let server = Server::bind(&socket_path, &lock, command_tx, shutdown_tx)
            .await
            .unwrap();
        let server_handle = tokio::spawn(async move {
            let _ = server.run().await;
        });

        // Give the server time to start
        tokio::time::sleep(Duration::from_millis(10)).await;

        // Start a handler to respond to requests
        let handler = tokio::spawn(async move {
            if let Some(cmd) = command_rx.recv().await {
                let response = match cmd.request {
                    ApiRequest::Status => ApiResponse::ok_with_message("test status"),
                    _ => ApiResponse::error("unexpected request"),
                };
                let _ = cmd.response_tx.send(response);
            }
        });

        // Connect client and send request
        let mut client = Client::connect(&socket_path).await.unwrap();
        let response = client.request(&ApiRequest::Status).await.unwrap();

        match response {
            ApiResponse::Ok { message, .. } => {
                assert_eq!(message.as_deref(), Some("test status"));
            }
            _ => panic!("expected Ok response, got {:?}", response),
        }

        // Cleanup
        handler.abort();
        server_handle.abort();
        let _ = std::fs::remove_file(&socket_path);
    }

    /// Catches a bind that accepts clients before the socket is closed to other users. The watcher
    /// connects before it reads the mode, and the mode only ever narrows. So a loose mode after a
    /// connect proves the connect came first. A miss proves nothing, hence the many rounds.
    ///
    /// Each round has a socket path of its own. On a shared path, the watcher could connect to one
    /// server and then read the mode of the next one's socket, which nobody has connected to.
    #[tokio::test]
    async fn no_client_connects_before_the_socket_is_closed_to_others() {
        let temp = TempDir::new().unwrap();
        let path_of = {
            let dir = temp.path().to_path_buf();
            move |round: usize| dir.join(format!("{round}.sock"))
        };

        const ROUNDS: usize = 2000;
        let current = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let watcher = std::thread::spawn({
            let path_of = path_of.clone();
            let current = current.clone();

            move || {
                loop {
                    let round = current.load(std::sync::atomic::Ordering::Relaxed);
                    if round == ROUNDS {
                        break;
                    }

                    let socket_path = path_of(round);
                    if std::os::unix::net::UnixStream::connect(&socket_path).is_err() {
                        continue;
                    }

                    if let Ok(metadata) = std::fs::metadata(&socket_path) {
                        let mode = metadata.permissions().mode() & 0o777;
                        if mode != 0o600 {
                            return Some(mode);
                        }
                    }
                }

                None
            }
        });

        for round in 0..ROUNDS {
            if watcher.is_finished() {
                break;
            }

            let socket_path = path_of(round);
            let lock = DaemonLock::acquire(&socket_path).unwrap();
            current.store(round, std::sync::atomic::Ordering::Relaxed);

            let (command_tx, _command_rx) = mpsc::channel::<EngineCommand>(1);
            let (shutdown_tx, _shutdown_rx) = mpsc::channel::<()>(1);
            let server = Server::bind(&socket_path, &lock, command_tx, shutdown_tx)
                .await
                .unwrap();
            drop(server);
        }

        current.store(ROUNDS, std::sync::atomic::Ordering::Relaxed);
        let loose = watcher.join().unwrap();
        assert_eq!(
            loose.map(|mode| format!("{mode:o}")),
            None,
            "a client connected while the socket had this mode"
        );
    }

    /// Catches a server that acts on another user's request. The test cannot connect as a second
    /// user without root, so it gives the server a different owner instead.
    #[tokio::test]
    async fn a_client_of_another_user_is_refused_and_told_why() {
        let temp = TempDir::new().unwrap();
        let socket_path = temp.path().join("z.sock");
        let lock = DaemonLock::acquire(&socket_path).unwrap();
        let (command_tx, mut command_rx) = mpsc::channel::<EngineCommand>(1);
        let (shutdown_tx, mut shutdown_rx) = mpsc::channel::<()>(1);

        let mut server = Server::bind(&socket_path, &lock, command_tx, shutdown_tx)
            .await
            .unwrap();
        let own_uid = nix::unistd::geteuid().as_raw();
        let other_uid = own_uid + 1;
        server.owner_uid = other_uid;
        let server_handle = tokio::spawn(async move { server.run().await });

        let mut client = Client::connect(&socket_path).await.unwrap();
        let response = tokio::select! {
            response = client.request(&ApiRequest::Shutdown) => response.unwrap(),
            command = command_rx.recv() => {
                panic!("the engine got {:?}", command.map(|c| c.request))
            }
        };

        let ApiResponse::Error { message, .. } = response else {
            panic!("expected a refusal, got {response:?}");
        };
        assert!(message.contains(&format!("uid {other_uid}")), "{message}");
        assert!(message.contains(&format!("uid {own_uid}")), "{message}");
        assert!(command_rx.try_recv().is_err());
        assert!(shutdown_rx.try_recv().is_err());

        server_handle.abort();
    }

    #[test]
    fn test_resolve_target_explicit_socket_wins() {
        let temp = TempDir::new().unwrap();
        let config_path = temp.path().join("zaz.toml");
        std::fs::write(&config_path, "").unwrap();

        let explicit = temp.path().join("custom.sock");
        let target = resolve_target(Some(explicit.clone()), temp.path()).unwrap();

        assert_eq!(target, DaemonTarget::explicit(explicit));
        assert_eq!(target.config(), None);
    }

    #[test]
    fn test_resolve_target_uses_local_toml_config() {
        let temp = TempDir::new().unwrap();
        let config_path = temp.path().join("zaz.toml");
        std::fs::write(&config_path, "").unwrap();

        let target = resolve_target(None, temp.path()).unwrap();

        assert_eq!(target.socket(), socket_path_for_config(&config_path));
        assert_eq!(target.config(), Some(config_path.as_path()));
        assert_eq!(target.config_origin(), Some(ConfigOrigin::CurrentDir));
    }

    #[test]
    fn test_resolve_target_walks_upward_to_parent_config() {
        let temp = TempDir::new().unwrap();
        let config_path = temp.path().join("zaz.toml");
        std::fs::write(&config_path, "").unwrap();

        let nested = temp.path().join("a/b/c");
        std::fs::create_dir_all(&nested).unwrap();

        let target = resolve_target(None, &nested).unwrap();

        assert_eq!(target.socket(), socket_path_for_config(&config_path));
        assert_eq!(target.config(), Some(config_path.as_path()));
        assert_eq!(target.config_origin(), Some(ConfigOrigin::Upward));
    }

    #[test]
    fn test_resolve_target_prefers_toml_before_json() {
        let temp = TempDir::new().unwrap();
        let toml_path = temp.path().join("zaz.toml");
        let json_path = temp.path().join("zaz.json");
        std::fs::write(&toml_path, "").unwrap();
        std::fs::write(&json_path, "{}").unwrap();

        let target = resolve_target(None, temp.path()).unwrap();

        assert_eq!(target.socket(), socket_path_for_config(&toml_path));
    }

    #[test]
    fn test_resolve_target_uses_json_when_toml_absent() {
        let temp = TempDir::new().unwrap();
        let json_path = temp.path().join("zaz.json");
        std::fs::write(&json_path, "{}").unwrap();

        let target = resolve_target(None, temp.path()).unwrap();

        assert_eq!(target.socket(), socket_path_for_config(&json_path));
    }

    #[test]
    fn test_discover_config_upward_returns_the_path_alone() {
        let temp = TempDir::new().unwrap();
        let config_path = temp.path().join("zaz.toml");
        std::fs::write(&config_path, "").unwrap();

        let nested = temp.path().join("a/b/c");
        std::fs::create_dir_all(&nested).unwrap();

        assert_eq!(discover_config_upward(&nested), Some(config_path));
    }

    #[test]
    fn test_resolve_target_errors_when_no_project_config_found() {
        let temp = TempDir::new().unwrap();
        let nested = temp.path().join("a/b/c");
        std::fs::create_dir_all(&nested).unwrap();

        let err = resolve_target(None, &nested).unwrap_err();

        match &err {
            DaemonError::SocketResolution { start_dir } => assert_eq!(start_dir, &nested),
            other => panic!("expected SocketResolution error, got {:?}", other),
        }

        let message = err.to_string();
        assert!(message.contains("could not resolve daemon socket from"));
        assert_eq!(
            err.hint().as_deref(),
            Some("run this command from a zaz project directory or pass --socket <PATH>")
        );
    }

    #[test]
    fn test_resolve_workspace_socket_explicit_socket_wins() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join(".zaz")).unwrap();

        let explicit = temp.path().join("custom.sock");
        let resolved = resolve_workspace_socket(Some(explicit.clone()), temp.path()).unwrap();

        assert_eq!(resolved, explicit);
    }

    #[test]
    fn test_resolve_workspace_socket_binds_root_daemon_sock() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join(".zaz")).unwrap();

        let nested = temp.path().join("a/b");
        std::fs::create_dir_all(&nested).unwrap();

        let resolved = resolve_workspace_socket(None, &nested).unwrap();

        assert_eq!(resolved, temp.path().join(".zaz").join("daemon.sock"));
    }

    #[test]
    fn test_resolve_workspace_socket_skips_member_dir_with_config() {
        // A member directory holds both a config and its own `.zaz/`; the walk
        // must step past it and bind the workspace root above instead.
        let temp = TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join(".zaz")).unwrap();

        let member = temp.path().join("member");
        std::fs::create_dir_all(member.join(".zaz")).unwrap();
        std::fs::write(member.join("zaz.toml"), "").unwrap();

        let resolved = resolve_workspace_socket(None, &member).unwrap();

        assert_eq!(resolved, temp.path().join(".zaz").join("daemon.sock"));
    }

    #[test]
    fn test_resolve_workspace_socket_errors_when_no_root_found() {
        let temp = TempDir::new().unwrap();
        let nested = temp.path().join("a/b/c");
        std::fs::create_dir_all(&nested).unwrap();

        let err = resolve_workspace_socket(None, &nested).unwrap_err();

        match &err {
            DaemonError::WorkspaceSocketResolution { start_dir } => {
                assert_eq!(start_dir, &nested)
            }
            other => panic!("expected WorkspaceSocketResolution error, got {:?}", other),
        }

        assert!(err
            .to_string()
            .contains("could not resolve workspace socket from"));
        assert_eq!(
            err.hint().as_deref(),
            Some("create a .zaz/ workspace root above your configs or pass --socket <PATH>")
        );
    }
}
