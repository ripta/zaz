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
//! finds the winner with [`wait_for_winner`], and treats it as a daemon it did not spawn. A launcher
//! looks with [`find_daemon`] first, which launches nothing over a daemon that holds the lock.
//!
//! A server too busy to take a connect is alive, and the state passes. Every wait here counts it
//! as no answer yet, and its usual limit still ends it.

use anyhow::Result;
use std::fmt;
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
                    errln!(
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

/// Wait for the daemon that won the socket to answer `Status`, for up to [`WINNER_WAIT`].
///
/// The winner holds the socket's lock from before its probe, so it can still be binding when the
/// loser exits. Fails when nothing answers in time, naming the process that holds the lock, and
/// when zaz refuses to connect. A busy refusal is that error only when the time runs out on it.
pub(crate) async fn wait_for_winner(socket_path: &Path) -> Result<Box<DaemonState>> {
    let probe = || check_daemon_availability(socket_path, Duration::from_secs(1));
    if let Some(state) = winner_reply(probe, WINNER_WAIT, DAEMON_READY_INTERVAL).await? {
        return Ok(state);
    }

    match held_by(socket_path) {
        Some(pid) => Err(silent_holder(socket_path, pid)),
        None => anyhow::bail!(
            "another daemon took {} first, and exited without answering; run the command again",
            socket_path.display()
        ),
    }
}

/// Look for a daemon to use before launching one. Returns `None` when a launch can go ahead.
///
/// A held lock means a live daemon, so a launch could only lose to it. One that does not answer the
/// first probe may be starting, stopping, or stuck. It gets [`WINNER_WAIT`] to answer or to exit.
pub(crate) async fn find_daemon(socket_path: &Path) -> Result<Option<Box<DaemonState>>> {
    let deadline = Instant::now() + WINNER_WAIT;

    loop {
        match check_daemon_availability(socket_path, Duration::from_secs(1)).await {
            DaemonAvailability::Responding(state) => return Ok(Some(state)),
            DaemonAvailability::Refused(e) => return Err(e.into()),
            DaemonAvailability::StaleSocket | DaemonAvailability::Unreachable => {}
        }

        let Some(pid) = held_by(socket_path) else {
            return Ok(None);
        };
        if Instant::now() >= deadline {
            return Err(silent_holder(socket_path, pid));
        }

        tokio::time::sleep(DAEMON_READY_INTERVAL).await;
    }
}

/// Who holds the socket's lock. The inner value is `None` when a daemon holds it and its pid cannot
/// be read.
fn held_by(socket_path: &Path) -> Option<Option<u32>> {
    DaemonLock::is_held(socket_path).then(|| LockHolder::read(socket_path).map(|holder| holder.pid))
}

fn silent_holder(socket_path: &Path, pid: Option<u32>) -> anyhow::Error {
    StuckDaemon::unanswered(socket_path, pid, "a status request", WINNER_WAIT).into()
}

/// The error for a daemon that runs although nothing can connect to it. Returns `None` when no daemon
/// holds the socket's lock, so that none runs.
///
/// A daemon closes its socket before it stops its services, and holds the lock until it exits.
pub(crate) fn closed_daemon(socket_path: &Path) -> Option<anyhow::Error> {
    held_by(socket_path).map(|pid| StuckDaemon::closed(socket_path, pid).into())
}

/// Connect to a daemon to stop it. A daemon that holds the socket's lock and takes no connection is
/// waited for, since it is about to open its socket or to exit. Returns `None` once no daemon runs.
pub(crate) async fn connect_to_stop(socket_path: &Path, wait: &StopWait) -> Result<Option<Client>> {
    let mut is_announced = false;

    loop {
        match Client::connect(socket_path).await {
            Ok(client) => return Ok(Some(client)),
            Err(e) if e.is_refusal() => return Err(e.into()),
            Err(_) => {}
        }

        let Some(pid) = held_by(socket_path) else {
            return Ok(None);
        };
        if Instant::now() >= wait.deadline() {
            return Err(StuckDaemon::closed_past(socket_path, pid, wait.limit).into());
        }
        if !is_announced {
            is_announced = true;
            errln!(
                "{} takes no connections; waiting for it to exit",
                named(socket_path, pid)
            );
        }

        tokio::time::sleep(Duration::from_millis(25)).await;
    }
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
    errln!("Error: the daemon failed to load its configuration:");
    for line in error.message.lines() {
        errln!("  {line}");
    }
    if let Some(hint) = &error.hint {
        errln!("       hint: {hint}");
    }
}

/// How long a daemon gets beyond its own stop budget before its launcher kills it. It is also how
/// long the launcher waits for an answer to the shutdown request.
const SHUTDOWN_MARGIN: Duration = Duration::from_secs(5);

/// Ask a daemon to shut down over its socket. Returns how long the daemon says that may take, or
/// `None` when it cannot be reached or does not say.
///
/// The time covers the longest stop timeout among its services.
pub(crate) async fn request_shutdown(socket_path: &Path) -> Option<Duration> {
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

    tokio::time::timeout(SHUTDOWN_MARGIN, request)
        .await
        .ok()
        .flatten()
        .map(Duration::from_millis)
}

/// How a daemon this launcher spawned was asked to shut down, and how long to wait for it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SpawnedStop {
    deadline: Instant,

    /// Whether the daemon said how long it needs, so that running over it means it is stuck.
    ///
    /// Without that, it may only be waiting for a service with a long stop timeout. Killing it
    /// would cut off the escalation that stops the service, and leave the service with no owner.
    budgeted: bool,
}

impl SpawnedStop {
    /// When the launcher stops waiting for the daemon.
    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
    }
}

/// Ask a daemon this launcher spawned to shut down. One that does not answer on its socket gets
/// SIGTERM, which starts the same shutdown.
pub(crate) async fn ask_spawned_to_stop(
    socket_path: &Path,
    handle: &mut LaunchHandle,
) -> SpawnedStop {
    if let Some(budget) = request_shutdown(socket_path).await {
        return SpawnedStop {
            deadline: Instant::now() + budget + SHUTDOWN_MARGIN,
            budgeted: true,
        };
    }

    if let Err(e) = handle.terminate() {
        tracing::warn!(pid = handle.id(), error = %e, "cannot send the daemon SIGTERM");
    }

    SpawnedStop {
        deadline: Instant::now() + STOP_WAIT,
        budgeted: false,
    }
}

/// How long a stop waits for the daemon, unless the user or the daemon names another time.
const STOP_WAIT: Duration = Duration::from_secs(30);

/// How long a stop waits for a daemon, counted from when the stop began.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StopWait {
    begun: Instant,
    limit: Duration,

    /// Whether the user chose the limit, so that nothing extends it.
    chosen: bool,
}

impl StopWait {
    /// Start waiting, for as long as the user `asked` or for [`STOP_WAIT`].
    pub(crate) fn begin(asked: Option<Duration>) -> Self {
        Self {
            begun: Instant::now(),
            limit: asked.unwrap_or(STOP_WAIT),
            chosen: asked.is_some(),
        }
    }

    /// Give the daemon the `budget` it asked for, and a margin. A limit the user chose stays.
    pub(crate) fn allow(&mut self, budget: Duration) {
        if !self.chosen {
            self.limit = self
                .limit
                .max(self.begun.elapsed() + budget + SHUTDOWN_MARGIN);
        }
    }

    fn deadline(&self) -> Instant {
        self.begun + self.limit
    }

    /// When to send SIGTERM to a daemon that has not answered by then.
    fn signal_at(&self) -> Instant {
        self.begun + self.limit / 2
    }
}

/// A daemon that runs and does not do what a command waits for.
#[derive(Debug)]
pub(crate) struct StuckDaemon {
    message: String,
    hint: String,
}

impl StuckDaemon {
    /// A daemon that did not answer. Without a `pid`, nothing says which process it is.
    fn unanswered(socket_path: &Path, pid: Option<u32>, asked: &str, waited: Duration) -> Self {
        let hint = match pid {
            Some(pid) => format!(
                "if it does not recover, end it with `kill -9 {pid}`, then check for services it \
                 left running"
            ),
            None => format!(
                "find the process that serves {}, and end it if it does not recover",
                socket_path.display()
            ),
        };

        Self {
            message: format!(
                "{} is running, but did not answer {asked} within {}",
                named(socket_path, pid),
                seconds(waited)
            ),
            hint,
        }
    }

    /// A daemon that holds its lock and cannot be connected to. It has not opened its socket yet, or
    /// has closed it to stop what it runs.
    fn closed(socket_path: &Path, pid: Option<u32>) -> Self {
        Self {
            message: format!(
                "{} is running, but takes no connections",
                named(socket_path, pid)
            ),
            hint: "it is starting, or still stopping its services; run this again in a moment"
                .to_string(),
        }
    }

    /// A daemon that [`Self::closed`] describes, and that has not exited in the time of a stop.
    fn closed_past(socket_path: &Path, pid: Option<u32>, waited: Duration) -> Self {
        let end = match pid {
            Some(pid) => format!("; if it is stuck, `kill {pid}` asks it to stop"),
            None => String::new(),
        };

        Self {
            message: format!(
                "{} is still running after {}, and takes no connections",
                named(socket_path, pid),
                seconds(waited)
            ),
            hint: format!(
                "it may still be stopping its services; a longer --wait-timeout gives it more \
                 time{end}"
            ),
        }
    }

    /// A daemon that took the request to stop, and has not exited.
    fn still_stopping(socket_path: &Path, pid: Option<u32>, waited: Duration) -> Self {
        Self {
            message: format!(
                "{} is still running {} after it was asked to stop",
                named(socket_path, pid),
                seconds(waited)
            ),
            hint:
                "it may still be stopping its services; a longer --wait-timeout gives it more time"
                    .to_string(),
        }
    }

    pub(crate) fn hint(&self) -> &str {
        &self.hint
    }
}

impl fmt::Display for StuckDaemon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StuckDaemon {}

fn named(socket_path: &Path, pid: Option<u32>) -> String {
    match pid {
        Some(pid) => format!("the daemon (pid {pid})"),
        None => format!("the daemon at {}", socket_path.display()),
    }
}

/// `waited` in seconds, with a fraction only when there is one.
fn seconds(waited: Duration) -> String {
    format!("{}s", waited.as_millis() as f64 / 1000.0)
}

/// Ask a daemon to stop, and wait for its answer.
///
/// `holder` is the daemon that held the socket's lock when the client connected. Halfway through the
/// wait it is sent SIGTERM, which asks for the same clean shutdown by a way that does not need the
/// socket. Nothing is ever sent SIGKILL, since that would leave the daemon's services running.
///
/// Returns `None` when the daemon was signalled and then closed the connection, or refused the
/// request because it was already stopping.
pub(crate) async fn request_stop(
    client: &mut Client,
    socket_path: &Path,
    holder: Option<LockHolder>,
    wait: &StopWait,
) -> Result<Option<ApiResponse>> {
    let pid = client.server_pid();
    let mut answer = std::pin::pin!(client.request(&ApiRequest::Shutdown));

    if let Ok(answer) = tokio::time::timeout_at(wait.signal_at().into(), &mut answer).await {
        return Ok(Some(answer?));
    }

    let signalled = holder.is_some_and(|holder| holder.terminate(socket_path, pid));
    if signalled {
        errln!(
            "{} did not answer within {}; sent it SIGTERM",
            named(socket_path, pid),
            seconds(wait.limit / 2)
        );
    }

    match tokio::time::timeout_at(wait.deadline().into(), &mut answer).await {
        Ok(Ok(ok @ ApiResponse::Ok { .. })) => Ok(Some(ok)),
        Ok(_) if signalled => Ok(None),
        Ok(answer) => Ok(Some(answer?)),
        Err(_) => {
            Err(StuckDaemon::unanswered(socket_path, pid, "a request to stop", wait.limit).into())
        }
    }
}

/// Wait for the daemon that held a socket's lock to exit.
///
/// The daemon is gone once the lock is free, or once a newer daemon has taken it. A pid check
/// would not do: a daemon that exited stays a zombie until its parent reaps it. The daemon is not
/// this process's child, so nothing is killed on overrun. It is reported, with its pid.
pub(crate) async fn wait_for_holder_exit(
    socket_path: &Path,
    holder: LockHolder,
    wait: &StopWait,
) -> Result<()> {
    while DaemonLock::is_held(socket_path) && LockHolder::read(socket_path) == Some(holder) {
        if Instant::now() >= wait.deadline() {
            return Err(
                StuckDaemon::still_stopping(socket_path, Some(holder.pid), wait.limit).into(),
            );
        }

        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    Ok(())
}

/// Wait for a daemon that was asked to stop over `client` to exit, when its lock cannot say so.
///
/// A v2026.7.1 daemon takes no lock. A supervisor from that version gives up its socket first, and
/// then stops its members one at a time. A supervisor started in between would adopt members that
/// the old one is about to stop. So this waits for the process itself, which closes the connection
/// as it exits.
pub(crate) async fn wait_for_unlocked_exit(
    client: &mut Client,
    socket_path: &Path,
    wait: &StopWait,
) -> Result<()> {
    let pid = client.server_pid();

    tokio::time::timeout_at(wait.deadline().into(), client.closed())
        .await
        .map_err(|_| StuckDaemon::still_stopping(socket_path, pid, wait.limit).into())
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

/// Wait for a daemon that closed its connection to give up its socket, when its lock cannot say that
/// it has exited.
///
/// A daemon that closed the connection for another reason than its exit still serves, and removes
/// whatever is at that path later. A daemon started too soon would be taken for the old one, or
/// would lose its new socket. `old` is the file found before the daemon was asked to stop.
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

/// Wait for a daemon this launcher spawned to exit. Returns whether it is gone.
///
/// A daemon that overran the time it asked for is killed. Whatever it had not stopped yet is left
/// running, so the kill is logged with the daemon's pid. A daemon that named no time is never
/// killed. It is left to finish on its own.
pub(crate) async fn reap_spawned(
    socket_path: &Path,
    handle: &mut LaunchHandle,
    stop: SpawnedStop,
) -> bool {
    loop {
        if matches!(handle.try_wait(), Ok(Some(_))) {
            return true;
        }
        if Instant::now() >= stop.deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    if !stop.budgeted {
        tracing::warn!(
            pid = handle.id(),
            socket = %socket_path.display(),
            "daemon is still running after SIGTERM; leaving it to stop its services. If it is \
             stuck, stop it by its pid"
        );
        return false;
    }

    tracing::warn!(
        pid = handle.id(),
        socket = %socket_path.display(),
        "daemon did not exit within its stop budget; killing it, and any process it had not \
         stopped is left running"
    );
    let _ = handle.kill();
    true
}

/// Shut down a daemon this launcher spawned. Returns whether its process is gone.
pub(crate) async fn shut_down_spawned(socket_path: &Path, handle: &mut LaunchHandle) -> bool {
    let stop = ask_spawned_to_stop(socket_path, handle).await;
    reap_spawned(socket_path, handle, stop).await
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

    /// A daemon that named the time it needs is killed once it overruns it, and one that named none is
    /// left alone. Catches a kill of a daemon that may still be stopping its services.
    #[tokio::test]
    async fn only_a_daemon_that_overran_its_own_budget_is_killed() {
        let temp = TempDir::new().unwrap();

        for budgeted in [false, true] {
            let mut launcher = DaemonLauncher::new("/bin/sh", temp.path().join("out.log"));
            launcher.args(["-c", "exec sleep 30"]);
            let mut handle = launcher.launch().unwrap();
            let stop = SpawnedStop {
                deadline: Instant::now(),
                budgeted,
            };

            let gone = reap_spawned(&temp.path().join("d.sock"), &mut handle, stop).await;
            let exited = handle.try_wait().unwrap().is_some();
            handle.kill().unwrap();

            assert_eq!(gone, budgeted);
            assert_eq!(exited, budgeted);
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
