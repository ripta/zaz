//! How launchers wait on a daemon they started or found.
//!
//! A daemon answers `Status` as soon as it is bound, which is before it has loaded its config.
//! Any reply therefore no longer means ready. Each launcher reads the reply body and applies its
//! own wait policy:
//!
//! - [`wait_for_first_reply`] returns on the first reply and leaves the daemon up. TUI autostart,
//!   MCP autostart, and supervisor member attach use it.
//! - [`wait_for_startup`] waits for the outcome. `zaz start`, `zaz start` with several configs,
//!   and the pre-checks that find a daemon still starting use it.
//!
//! A daemon that finds another daemon already serving its socket exits with
//! [`ALREADY_RUNNING_EXIT`]. Both waits report that as `Lost`, not as a crash. The launcher then
//! finds the winner with [`wait_for_winner`], and treats it as a daemon it did not spawn.
//!
//! A server too busy to take a connect is alive, and the state passes. Every wait here counts it
//! as no answer yet, and its usual limit still ends it.

use anyhow::Result;
use std::future::Future;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::ExitStatus;
use std::time::{Duration, Instant};
use zaz_daemon::{
    ApiRequest, ApiResponse, Client, DaemonError, DaemonLock, DaemonState, DaemonStatus, LoadError,
    LockHolder,
};
use zaz_process::LaunchHandle;

/// Per-daemon polling budget for the first reply. Each attempt sleeps [`DAEMON_READY_INTERVAL`]
/// before probing the socket, so the window is attempts * interval. Sized to tolerate slow
/// debug-build starts under load, where a healthy daemon can take several seconds to bind its
/// socket. Too tight a window kills or misses a legitimately-slow daemon, which surfaces as leaks
/// and flaky startup failures.
pub(crate) const DAEMON_READY_ATTEMPTS: usize = 100;
pub(crate) const DAEMON_READY_INTERVAL: Duration = Duration::from_millis(100);

/// How long a launcher whose daemon lost the socket waits for the winner to answer. The same
/// window as [`DAEMON_READY_ATTEMPTS`], since the winner is a daemon starting just as slowly.
pub(crate) const WINNER_WAIT: Duration = Duration::from_secs(10);

/// The exit code of a daemon or supervisor that found another one already serving its socket.
pub(crate) const ALREADY_RUNNING_EXIT: i32 = 4;

/// Whether `err` says another daemon already serves the socket.
pub(crate) fn is_already_running(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<DaemonError>(),
            Some(DaemonError::AlreadyRunning { .. })
        )
    })
}

/// Whether a spawned daemon exited because another one already serves its socket.
fn lost_the_socket(status: &ExitStatus) -> bool {
    status.signal().is_none() && status.code() == Some(ALREADY_RUNNING_EXIT)
}

/// What a probe of a daemon socket found.
#[derive(Debug)]
pub(crate) enum DaemonAvailability {
    /// A daemon answered `Status`. Its state says whether it has finished starting.
    Responding(Box<DaemonState>),

    /// The socket accepted a connection, but no daemon answered.
    StaleSocket,

    /// Nothing is listening.
    Unreachable,

    /// zaz refused to connect. This says nothing about whether a daemon runs, and every caller
    /// reports it instead of starting one.
    Refused(DaemonError),
}

impl DaemonAvailability {
    pub(crate) fn is_responding(&self) -> bool {
        matches!(self, Self::Responding(_))
    }

    fn is_busy(&self) -> bool {
        matches!(self, Self::Refused(e) if e.is_busy_refusal())
    }
}

/// What a launcher adds to its message when the last poll before it gave up met a busy server.
pub(crate) fn busy_note(busy: bool) -> &'static str {
    if busy {
        " (the server was too busy to accept a connection)"
    } else {
        ""
    }
}

pub(crate) async fn check_daemon_availability(
    socket_path: &Path,
    timeout: Duration,
) -> DaemonAvailability {
    match tokio::time::timeout(timeout, Client::connect(socket_path)).await {
        Ok(Ok(mut client)) => {
            match tokio::time::timeout(timeout, client.request(&ApiRequest::Status)).await {
                Ok(Ok(ApiResponse::Status { state })) => {
                    DaemonAvailability::Responding(Box::new(state))
                }
                // Anything else is a daemon that is not serving. One that is tearing down answers
                // "engine unavailable" to requests already in flight, and must not read as ready.
                Ok(Ok(other)) => {
                    tracing::debug!(
                        socket = %socket_path.display(),
                        response = ?other,
                        "daemon answered a status request with something other than its state"
                    );
                    DaemonAvailability::StaleSocket
                }
                Ok(Err(e)) => {
                    tracing::debug!(
                        socket = %socket_path.display(),
                        error = %e,
                        "socket accepted connection but daemon status request failed"
                    );
                    DaemonAvailability::StaleSocket
                }
                Err(_) => {
                    tracing::debug!(
                        socket = %socket_path.display(),
                        timeout_ms = timeout.as_millis(),
                        "socket accepted connection but daemon status request timed out"
                    );
                    DaemonAvailability::StaleSocket
                }
            }
        }
        Ok(Err(e)) if e.is_refusal() => DaemonAvailability::Refused(e),
        Ok(Err(e)) => {
            tracing::debug!(
                socket = %socket_path.display(),
                error = %e,
                "failed to connect to daemon socket"
            );
            DaemonAvailability::Unreachable
        }
        Err(_) => {
            tracing::debug!(
                socket = %socket_path.display(),
                timeout_ms = timeout.as_millis(),
                "timed out connecting to daemon socket"
            );
            DaemonAvailability::Unreachable
        }
    }
}

/// Take `socket_path`'s lock.
///
/// A lock that another user's daemon holds cannot be opened. So a failure is reported as the
/// socket's refusal when a connect is refused, and as itself otherwise.
///
/// A held lock is the exception to that. A busy refusal does not replace it, so a start that loses
/// the race to a daemon with a full accept queue still exits as already running.
pub(crate) async fn lock_socket(socket_path: &Path) -> Result<DaemonLock, DaemonError> {
    let failed = match DaemonLock::acquire(socket_path) {
        Ok(lock) => return Ok(lock),
        Err(e) => e,
    };

    match tokio::time::timeout(Duration::from_secs(1), Client::connect(socket_path)).await {
        Ok(Err(e)) if e.is_refusal() => Err(lock_failure(failed, e)),
        _ => Err(failed),
    }
}

/// The error to report when the lock failed with `failed` and the connect was then `refused`.
fn lock_failure(failed: DaemonError, refused: DaemonError) -> DaemonError {
    match failed {
        DaemonError::AlreadyRunning { .. } if refused.is_busy_refusal() => failed,
        _ => refused,
    }
}

#[cfg(test)]
pub(crate) async fn is_daemon_responsive(socket_path: &Path, timeout: Duration) -> bool {
    check_daemon_availability(socket_path, timeout)
        .await
        .is_responding()
}

#[derive(Debug)]
pub(crate) enum FirstReply {
    Replied(Box<DaemonState>),
    /// The spawned daemon exited because another daemon already serves the socket.
    Lost,
    Crashed(ExitStatus),
    /// The attempts ran out. `busy` says the last one met a server too busy to take the connect.
    Timeout {
        busy: bool,
    },
}

/// Wait for a daemon this launcher spawned to answer `Status` once, whatever the answer says.
pub(crate) async fn wait_for_first_reply(
    socket_path: &Path,
    handle: &mut LaunchHandle,
    attempts: usize,
    delay: Duration,
) -> Result<FirstReply> {
    let probe = || check_daemon_availability(socket_path, Duration::from_secs(1));
    first_reply(probe, handle, attempts, delay).await
}

async fn first_reply<P: Future<Output = DaemonAvailability>>(
    mut probe: impl FnMut() -> P,
    handle: &mut LaunchHandle,
    attempts: usize,
    delay: Duration,
) -> Result<FirstReply> {
    let mut busy = false;
    for _ in 0..attempts {
        tokio::time::sleep(delay).await;
        if let Some(status) = handle.try_wait()? {
            if lost_the_socket(&status) {
                return Ok(FirstReply::Lost);
            }

            return Ok(FirstReply::Crashed(status));
        }
        let found = probe().await;
        busy = found.is_busy();
        match found {
            DaemonAvailability::Responding(state) => return Ok(FirstReply::Replied(state)),
            DaemonAvailability::Refused(e) if !e.is_busy_refusal() => {
                // A refusal that lasts leaves this launcher unable to use the daemon, so it does
                // not stay up.
                let _ = handle.kill();
                return Err(e.into());
            }
            DaemonAvailability::Refused(_)
            | DaemonAvailability::StaleSocket
            | DaemonAvailability::Unreachable => {}
        }
    }

    Ok(FirstReply::Timeout { busy })
}

/// How a wait for the outcome of a startup ended.
#[derive(Debug)]
pub(crate) enum StartupOutcome {
    /// The daemon left `Starting`. The state is its last reply.
    Ready(Box<DaemonState>),

    /// The daemon reported that its first load failed.
    LoadFailed(LoadError),

    /// The process this launcher spawned exited because another daemon already serves the
    /// socket.
    Lost,

    /// The process this launcher spawned exited.
    Crashed(ExitStatus),

    /// The daemon stopped answering for the hang budget. `busy` says the last probe met a server
    /// too busy to take the connect.
    Hung { busy: bool },
}

/// Timing of a wait for the outcome of a startup.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StartupWait {
    /// Pause between probes.
    pub interval: Duration,

    /// How long requests may go unanswered before the daemon counts as hung. A daemon that
    /// answers `Starting` is never hung, however long the evaluation behind it takes.
    pub hang_after: Duration,

    /// How often to print a progress line while the daemon reports `Starting`.
    pub progress_every: Duration,
}

impl Default for StartupWait {
    fn default() -> Self {
        Self {
            interval: DAEMON_READY_INTERVAL,
            hang_after: Duration::from_secs(10),
            progress_every: Duration::from_secs(2),
        }
    }
}

/// Wait for a daemon to finish starting, with no fixed bound while it keeps answering `Starting`.
///
/// `handle` is the process this launcher spawned, when it spawned one. Its exit is a crash. A
/// daemon found already running has no handle.
pub(crate) async fn wait_for_startup(
    socket_path: &Path,
    handle: Option<&mut LaunchHandle>,
    wait: &StartupWait,
) -> Result<StartupOutcome> {
    let probe = || check_daemon_availability(socket_path, Duration::from_secs(1));
    startup_outcome(probe, handle, wait).await
}

async fn startup_outcome<P: Future<Output = DaemonAvailability>>(
    mut probe: impl FnMut() -> P,
    mut handle: Option<&mut LaunchHandle>,
    wait: &StartupWait,
) -> Result<StartupOutcome> {
    let begun = Instant::now();
    let mut last_reply = Instant::now();
    let mut last_progress = Instant::now();

    loop {
        tokio::time::sleep(wait.interval).await;

        if let Some(handle) = handle.as_mut() {
            if let Some(status) = handle.try_wait()? {
                if lost_the_socket(&status) {
                    return Ok(StartupOutcome::Lost);
                }

                return Ok(StartupOutcome::Crashed(status));
            }
        }

        let found = probe().await;
        let busy = found.is_busy();
        match found {
            DaemonAvailability::Responding(state) => {
                last_reply = Instant::now();

                if let Some(error) = state.load_error {
                    return Ok(StartupOutcome::LoadFailed(error));
                }
                if state.status != DaemonStatus::Starting {
                    return Ok(StartupOutcome::Ready(state));
                }

                if last_progress.elapsed() >= wait.progress_every {
                    last_progress = Instant::now();
                    eprintln!(
                        "waiting for the daemon to finish loading its configuration ({}s)",
                        begun.elapsed().as_secs()
                    );
                }
            }
            DaemonAvailability::Refused(e) if !e.is_busy_refusal() => {
                if let Some(handle) = handle.as_mut() {
                    let _ = handle.kill();
                }

                return Err(e.into());
            }
            _ if last_reply.elapsed() >= wait.hang_after => {
                return Ok(StartupOutcome::Hung { busy });
            }
            _ => {}
        }
    }
}

/// Wait for the daemon that won the socket to answer `Status`, for up to `timeout`.
///
/// The winner holds the socket's lock from before its probe, so it can still be binding when the
/// loser exits. Returns `None` when nothing answers in time, and an error when zaz refuses to
/// connect. A busy refusal is that error only when the time runs out on it.
pub(crate) async fn wait_for_winner(
    socket_path: &Path,
    timeout: Duration,
) -> Result<Option<Box<DaemonState>>, DaemonError> {
    let probe = || check_daemon_availability(socket_path, Duration::from_secs(1));
    winner_reply(probe, timeout, DAEMON_READY_INTERVAL).await
}

async fn winner_reply<P: Future<Output = DaemonAvailability>>(
    mut probe: impl FnMut() -> P,
    timeout: Duration,
    interval: Duration,
) -> Result<Option<Box<DaemonState>>, DaemonError> {
    let deadline = Instant::now() + timeout;

    loop {
        let busy = match probe().await {
            DaemonAvailability::Responding(state) => return Ok(Some(state)),
            DaemonAvailability::Refused(e) if e.is_busy_refusal() => Some(e),
            DaemonAvailability::Refused(e) => return Err(e),
            DaemonAvailability::StaleSocket | DaemonAvailability::Unreachable => None,
        };
        if Instant::now() >= deadline {
            return busy.map_or(Ok(None), Err);
        }

        tokio::time::sleep(interval).await;
    }
}

/// Print a daemon's coded load error to stderr.
pub(crate) fn print_load_error(error: &LoadError) {
    eprintln!("Error: the daemon failed to load its configuration:");
    for line in error.message.lines() {
        eprintln!("  {line}");
    }
    if let Some(hint) = &error.hint {
        eprintln!("       hint: {hint}");
    }
}

/// How long a daemon gets beyond its own stop budget before its launcher kills it. A daemon
/// that does not answer the shutdown request gets this long in all.
const SHUTDOWN_MARGIN: Duration = Duration::from_secs(5);

/// Ask a daemon to shut down. Returns when its launcher may stop waiting for it to exit.
///
/// The daemon answers with how long its shutdown may take, which covers the longest stop timeout
/// among its services. Killing it sooner would cut off the escalation that stops a service which
/// ignores its stop signal, and leave that service running with no owner.
pub(crate) async fn request_shutdown(socket_path: &Path) -> Instant {
    let request = async {
        let mut client = match Client::connect(socket_path).await {
            Ok(client) => client,
            Err(e) => {
                if e.is_refusal() {
                    tracing::warn!(
                        socket = %socket_path.display(),
                        error = %e,
                        "cannot ask the daemon to shut down"
                    );
                }

                return None;
            }
        };

        match client.request(&ApiRequest::Shutdown).await.ok()? {
            ApiResponse::Ok { stop_budget_ms, .. } => stop_budget_ms,
            _ => None,
        }
    };

    let budget = tokio::time::timeout(SHUTDOWN_MARGIN, request)
        .await
        .ok()
        .flatten()
        .map(Duration::from_millis)
        .unwrap_or(Duration::ZERO);

    Instant::now() + budget + SHUTDOWN_MARGIN
}

/// Wait for the daemon that held a socket's lock to exit, for its stop budget and a margin.
///
/// The daemon is gone once the lock is free, or once a newer daemon has taken it. A pid check
/// would not do: a daemon that exited stays a zombie until its parent reaps it. The daemon is not
/// this process's child, so nothing is killed on overrun. It is reported, with its pid.
pub(crate) async fn wait_for_holder_exit(
    socket_path: &Path,
    holder: LockHolder,
    budget: Duration,
) -> Result<()> {
    let deadline = Instant::now() + budget + SHUTDOWN_MARGIN;

    while DaemonLock::is_held(socket_path) && LockHolder::read(socket_path) == Some(holder) {
        if Instant::now() >= deadline {
            anyhow::bail!(
                "the daemon (pid {}) is still running {}s after it was asked to stop",
                holder.pid,
                (budget + SHUTDOWN_MARGIN).as_secs()
            );
        }

        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    Ok(())
}

/// The file at a socket's path, which a new daemon replaces with another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SocketFile {
    device: u64,
    inode: u64,
}

impl SocketFile {
    /// The file at `path`, or `None` when there is none.
    pub(crate) fn find(path: &Path) -> std::io::Result<Option<Self>> {
        match std::fs::metadata(path) {
            Ok(found) => Ok(Some(Self {
                device: found.dev(),
                inode: found.ino(),
            })),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// Wait for a daemon that was asked to stop to give up its socket, when its lock cannot say that it
/// has exited.
///
/// A v2026.7.1 daemon takes no lock. It replies to `Shutdown` before it removes its socket, and it
/// removes whatever is at that path by then. A daemon started too soon would be taken for the old
/// one, or would lose its new socket. `old` is the file found before the daemon was asked to stop.
pub(crate) async fn wait_for_socket_release(socket_path: &Path, old: SocketFile) -> Result<()> {
    socket_release(socket_path, old, SHUTDOWN_MARGIN).await
}

async fn socket_release(socket_path: &Path, old: SocketFile, limit: Duration) -> Result<()> {
    let deadline = Instant::now() + limit;

    loop {
        if matches!(SocketFile::find(socket_path), Ok(found) if found != Some(old)) {
            return Ok(());
        }

        // A daemon that died without removing its socket leaves a file that nothing serves.
        if let Err(DaemonError::Connect { source, .. }) = Client::connect(socket_path).await {
            if source.kind() == std::io::ErrorKind::ConnectionRefused {
                return Ok(());
            }
        }

        if Instant::now() >= deadline {
            anyhow::bail!(
                "the old daemon still serves {} {}s after it was asked to stop",
                socket_path.display(),
                limit.as_secs()
            );
        }

        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Wait until `deadline` for a daemon this launcher spawned to exit, then kill it.
///
/// A kill here means the daemon overran the time it asked for. Whatever it had not stopped yet
/// is left running, so the kill is logged with the daemon's pid.
pub(crate) async fn reap_spawned(socket_path: &Path, handle: &mut LaunchHandle, deadline: Instant) {
    loop {
        if matches!(handle.try_wait(), Ok(Some(_))) {
            return;
        }
        if Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    tracing::warn!(
        pid = handle.id(),
        socket = %socket_path.display(),
        "daemon did not exit within its stop budget; killing it, and any process it had not \
         stopped is left running"
    );
    let _ = handle.kill();
}

/// Shut down a daemon this launcher spawned, and make sure its process is gone.
pub(crate) async fn shut_down_spawned(socket_path: &Path, handle: &mut LaunchHandle) {
    let deadline = request_shutdown(socket_path).await;
    reap_spawned(socket_path, handle, deadline).await;
}

/// What a pre-check found when it waited on a daemon it did not spawn.
#[derive(Debug)]
pub(crate) enum Existing {
    Settled(Box<DaemonState>),
    LoadFailed(LoadError),
    Hung { busy: bool },
}

/// Wait on a daemon a pre-check found, which may still be starting. Never shuts it down.
pub(crate) async fn wait_on_existing(
    socket_path: &Path,
    state: Box<DaemonState>,
    wait: &StartupWait,
) -> Result<Existing> {
    if let Some(error) = state.load_error {
        return Ok(Existing::LoadFailed(error));
    }
    if state.status != DaemonStatus::Starting {
        return Ok(Existing::Settled(state));
    }

    Ok(match wait_for_startup(socket_path, None, wait).await? {
        StartupOutcome::Ready(state) => Existing::Settled(state),
        StartupOutcome::LoadFailed(error) => Existing::LoadFailed(error),
        StartupOutcome::Hung { busy } => Existing::Hung { busy },
        StartupOutcome::Lost | StartupOutcome::Crashed(_) => Existing::Hung { busy: false },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::future::{ready, Ready};
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;
    use zaz_daemon::SocketReason;
    use zaz_process::DaemonLauncher;

    fn quick() -> StartupWait {
        StartupWait {
            interval: Duration::from_millis(10),
            hang_after: Duration::from_millis(400),
            progress_every: Duration::from_secs(60),
        }
    }

    fn status(status: DaemonStatus, load_error: Option<LoadError>) -> ApiResponse {
        ApiResponse::Status {
            state: DaemonState {
                status,
                load_error,
                ..Default::default()
            },
        }
    }

    /// A daemon that answers each `Status` with the next scripted reply, and repeats the last.
    /// A script of `None` never answers.
    fn fake_daemon(socket: &Path, script: Option<Vec<ApiResponse>>) -> tokio::task::JoinHandle<()> {
        let listener = UnixListener::bind(socket).unwrap();
        let script = Arc::new(Mutex::new(script.map(VecDeque::from)));

        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let script = Arc::clone(&script);

                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();

                    while let Ok(Some(_)) = lines.next_line().await {
                        let reply = {
                            let mut guard = script.lock().unwrap();
                            match guard.as_mut() {
                                None => None,
                                Some(queue) if queue.len() > 1 => queue.pop_front(),
                                Some(queue) => queue.front().cloned(),
                            }
                        };

                        let Some(reply) = reply else {
                            std::future::pending::<()>().await;
                            return;
                        };
                        let body = serde_json::to_string(&reply).unwrap();
                        let _ = writer.write_all(body.as_bytes()).await;
                        let _ = writer.write_all(b"\n").await;
                    }
                });
            }
        })
    }

    #[tokio::test]
    async fn a_starting_daemon_is_waited_on_until_it_runs() {
        let temp = TempDir::new().unwrap();
        let socket = temp.path().join("d.sock");
        let _daemon = fake_daemon(
            &socket,
            Some(vec![
                status(DaemonStatus::Starting, None),
                status(DaemonStatus::Starting, None),
                status(DaemonStatus::Running, None),
            ]),
        );

        let outcome = wait_for_startup(&socket, None, &quick()).await.unwrap();

        assert!(
            matches!(outcome, StartupOutcome::Ready(state) if state.status == DaemonStatus::Running)
        );
    }

    #[tokio::test]
    async fn a_daemon_that_keeps_answering_starting_is_not_hung() {
        let temp = TempDir::new().unwrap();
        let socket = temp.path().join("d.sock");
        let _daemon = fake_daemon(&socket, Some(vec![status(DaemonStatus::Starting, None)]));

        let waited = tokio::time::timeout(
            Duration::from_millis(1200),
            wait_for_startup(&socket, None, &quick()),
        )
        .await;

        assert!(
            waited.is_err(),
            "the wait outlasts the hang budget while replies keep coming"
        );
    }

    #[tokio::test]
    async fn a_load_error_ends_the_wait_with_the_coded_error() {
        let temp = TempDir::new().unwrap();
        let socket = temp.path().join("d.sock");
        let error = LoadError::new("env_file_missing", "no such file");
        let _daemon = fake_daemon(
            &socket,
            Some(vec![
                status(DaemonStatus::Starting, None),
                status(DaemonStatus::Starting, Some(error.clone())),
            ]),
        );

        let outcome = wait_for_startup(&socket, None, &quick()).await.unwrap();

        assert!(matches!(outcome, StartupOutcome::LoadFailed(found) if found == error));
    }

    #[tokio::test]
    async fn unanswered_requests_for_the_budget_are_a_hang() {
        let temp = TempDir::new().unwrap();
        let socket = temp.path().join("d.sock");
        let _daemon = fake_daemon(&socket, None);

        let outcome = wait_for_startup(&socket, None, &quick()).await.unwrap();

        assert!(matches!(outcome, StartupOutcome::Hung { busy: false }));
    }

    #[tokio::test]
    async fn a_pre_check_waits_on_a_starting_daemon_without_shutting_it_down() {
        let temp = TempDir::new().unwrap();
        let socket = temp.path().join("d.sock");
        let _daemon = fake_daemon(
            &socket,
            Some(vec![
                status(DaemonStatus::Starting, None),
                status(DaemonStatus::Running, None),
            ]),
        );
        let state = Box::new(DaemonState::default());

        let existing = wait_on_existing(&socket, state, &quick()).await.unwrap();

        assert!(
            matches!(existing, Existing::Settled(state) if state.status == DaemonStatus::Running)
        );
    }

    #[tokio::test]
    async fn a_pre_check_that_finds_a_load_error_does_not_wait() {
        let temp = TempDir::new().unwrap();
        let socket = temp.path().join("never-bound.sock");
        let error = LoadError::new("parse_error", "bad toml");
        let state = Box::new(DaemonState {
            load_error: Some(error.clone()),
            ..Default::default()
        });

        let existing = wait_on_existing(&socket, state, &quick()).await.unwrap();

        assert!(matches!(existing, Existing::LoadFailed(found) if found == error));
    }

    #[tokio::test]
    async fn a_reply_that_is_not_a_state_does_not_read_as_ready() {
        let temp = TempDir::new().unwrap();
        let socket = temp.path().join("d.sock");
        let _daemon = fake_daemon(
            &socket,
            Some(vec![ApiResponse::error("engine unavailable")]),
        );

        let found = check_daemon_availability(&socket, Duration::from_secs(1)).await;

        assert!(
            matches!(found, DaemonAvailability::StaleSocket),
            "{found:?}"
        );
    }

    #[tokio::test]
    async fn the_probe_reads_the_state_body() {
        let temp = TempDir::new().unwrap();
        let socket = temp.path().join("d.sock");
        let _daemon = fake_daemon(&socket, Some(vec![status(DaemonStatus::Starting, None)]));

        let found = check_daemon_availability(&socket, Duration::from_secs(1)).await;

        assert!(
            matches!(found, DaemonAvailability::Responding(state) if state.status == DaemonStatus::Starting)
        );
    }

    fn busy_reply() -> DaemonAvailability {
        DaemonAvailability::Refused(DaemonError::SocketRefused {
            socket: "busy.sock".into(),
            reason: SocketReason::Busy,
            advice: "Run the command again".to_string(),
        })
    }

    fn running_reply() -> DaemonAvailability {
        DaemonAvailability::Responding(Box::new(DaemonState {
            status: DaemonStatus::Running,
            ..Default::default()
        }))
    }

    /// A probe that finds a busy server once, and a running daemon after that.
    fn busy_once() -> impl FnMut() -> Ready<DaemonAvailability> {
        let mut replies = VecDeque::from([busy_reply()]);
        move || ready(replies.pop_front().unwrap_or_else(running_reply))
    }

    /// A process that stands for a spawned daemon, alive until it is killed.
    fn spawned_daemon(temp: &TempDir) -> LaunchHandle {
        let mut launcher = DaemonLauncher::new("/bin/sleep", temp.path().join("output.log"));
        launcher.args(["30"]);
        launcher.launch().unwrap()
    }

    /// Catches a launcher that kills its own healthy daemon on one busy connect.
    #[tokio::test]
    async fn a_busy_reply_does_not_end_a_wait_for_the_first_reply() {
        let temp = TempDir::new().unwrap();
        let mut handle = spawned_daemon(&temp);

        let reply = first_reply(busy_once(), &mut handle, 2, Duration::ZERO).await;

        let alive = handle.try_wait().unwrap().is_none();
        let _ = handle.kill();
        assert!(matches!(reply, Ok(FirstReply::Replied(_))), "{reply:?}");
        assert!(alive);
    }

    /// The same for the wait on the outcome, with a spawned daemon and with one found running.
    #[tokio::test]
    async fn a_busy_reply_does_not_end_a_wait_for_the_outcome() {
        let temp = TempDir::new().unwrap();
        let mut handle = spawned_daemon(&temp);
        let wait = StartupWait {
            interval: Duration::ZERO,
            ..StartupWait::default()
        };

        let spawned = startup_outcome(busy_once(), Some(&mut handle), &wait).await;
        let found = startup_outcome(busy_once(), None, &wait).await;

        let alive = handle.try_wait().unwrap().is_none();
        let _ = handle.kill();
        assert!(
            matches!(spawned, Ok(StartupOutcome::Ready(_))),
            "{spawned:?}"
        );
        assert!(matches!(found, Ok(StartupOutcome::Ready(_))), "{found:?}");
        assert!(alive);
    }

    /// Catches a start that loses the race to a daemon with a full accept queue, and exits as a
    /// crash in place of naming the winner.
    #[test]
    fn a_held_lock_outranks_a_busy_refusal() {
        let held = DaemonError::AlreadyRunning {
            socket: "busy.sock".into(),
        };
        let DaemonAvailability::Refused(busy) = busy_reply() else {
            unreachable!("a busy reply is a refusal");
        };

        let reported = lock_failure(held, busy);

        assert!(
            matches!(reported, DaemonError::AlreadyRunning { .. }),
            "{reported:?}"
        );
    }

    /// Catches a lock failure that hides a refusal which will not pass, or a lock that could not
    /// be opened hiding that a server listens.
    #[test]
    fn a_refusal_outranks_any_other_lock_failure() {
        let refused = |reason| DaemonError::SocketRefused {
            socket: "s.sock".into(),
            reason,
            advice: String::new(),
        };
        let held = || DaemonError::AlreadyRunning {
            socket: "s.sock".into(),
        };
        let unopened =
            || DaemonError::Bind(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        let other_user = SocketReason::OtherUser {
            peer_uid: 502,
            own_uid: 501,
        };

        let lasting = [
            lock_failure(held(), refused(other_user)),
            lock_failure(held(), refused(SocketReason::Denied { owner: None })),
            lock_failure(unopened(), refused(SocketReason::Busy)),
        ];

        for reported in lasting {
            assert!(
                matches!(reported, DaemonError::SocketRefused { .. }),
                "{reported:?}"
            );
        }
    }

    /// Catches a wait that ends while the old daemon still serves, and one that does not end once
    /// the socket is removed, replaced, or left behind by a daemon that died.
    #[tokio::test]
    async fn a_socket_is_released_once_it_is_removed_replaced_or_unserved() {
        let temp = TempDir::new().unwrap();
        let socket = temp.path().join("d.sock");
        let limit = Duration::from_millis(100);
        let bind = || std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let old = || SocketFile::find(&socket).unwrap().unwrap();

        let serving = bind();
        let first = old();
        let held = socket_release(&socket, first, limit).await.unwrap_err();
        assert!(held.to_string().contains("still serves"), "{held}");

        // The first file keeps its inode, so the new one cannot reuse it.
        std::fs::rename(&socket, temp.path().join("kept.sock")).unwrap();
        let _replacement = bind();
        socket_release(&socket, first, limit).await.unwrap();

        std::fs::remove_file(&socket).unwrap();
        socket_release(&socket, first, limit).await.unwrap();

        let _ = std::fs::remove_file(temp.path().join("kept.sock"));
        drop(serving);
        let dead = bind();
        let left = old();
        drop(dead);
        socket_release(&socket, left, limit).await.unwrap();
    }

    #[tokio::test]
    async fn a_busy_reply_does_not_end_a_wait_for_the_winner() {
        let reply = winner_reply(busy_once(), Duration::from_secs(10), Duration::ZERO).await;

        assert!(matches!(reply, Ok(Some(_))), "{reply:?}");
    }

    /// Catches a wait that runs out on a busy server and does not say so, and one that no longer
    /// ends on it.
    #[tokio::test]
    async fn a_wait_that_runs_out_on_a_busy_server_says_so() {
        let temp = TempDir::new().unwrap();
        let mut handle = spawned_daemon(&temp);
        let busy = || ready(busy_reply());
        let wait = StartupWait {
            interval: Duration::ZERO,
            hang_after: Duration::ZERO,
            ..StartupWait::default()
        };

        let first = first_reply(busy, &mut handle, 2, Duration::ZERO).await;
        let outcome = startup_outcome(busy, Some(&mut handle), &wait).await;
        let winner = winner_reply(busy, Duration::ZERO, Duration::ZERO).await;

        let _ = handle.kill();
        assert!(
            matches!(first, Ok(FirstReply::Timeout { busy: true })),
            "{first:?}"
        );
        assert!(
            matches!(outcome, Ok(StartupOutcome::Hung { busy: true })),
            "{outcome:?}"
        );
        assert!(
            matches!(&winner, Err(e) if e.is_busy_refusal()),
            "{winner:?}"
        );
    }
}
