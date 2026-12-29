//! Workspace supervisor: owns an ad-hoc working set of single-config child
//! daemons.
//!
//! The supervisor spawns one ordinary foreground daemon per member config (ADR-0007),
//! adopting a member whose hashed socket is already live rather than killing it.
//! The single-config engine is untouched: each member keeps its own socket, so
//! member-directory commands still resolve to the member's own daemon. Control
//! verbs and log queries route to one member by project token; `Status` fans out
//! and merges every reachable member's groups under qualified names.
//!
//! A member whose config does not parse still gets a daemon, under a provisional token taken from
//! its directory name. The daemon reports its load error, and the supervisor re-resolves the real
//! token once the member loads. A member that cannot hold its token is marked failed and leaves
//! routing and the aggregate's group keys, without disturbing the rest of the set. A workspace
//! reload retries every failed member that still has a daemon.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use tokio::sync::{mpsc, oneshot};

use zaz_daemon::{
    socket_path_for_config, ApiRequest, ApiResponse, Client, DaemonError, DaemonState,
    DaemonStatus, EngineCommand, GroupState, GroupStatus, LoadError, MemberError, MemberState,
    Server, NOT_IN_WORKSPACE_MODE,
};
use zaz_process::LaunchHandle;

use crate::member_target::resolve_member_target;
use crate::signals::{ShutdownSignal, ShutdownSignals};
use crate::startup::{
    ask_spawned_to_stop, busy_note, check_daemon_availability, find_daemon, lock_socket,
    reap_spawned, request_shutdown, shut_down_spawned, wait_for_first_reply, wait_for_winner,
    DaemonAvailability, FirstReply, SpawnedStop, DAEMON_READY_ATTEMPTS, DAEMON_READY_INTERVAL,
};

/// How long the aggregate waits for one member's `Status`. Control verbs are not bounded.
const MEMBER_STATUS_BOUND: Duration = Duration::from_millis(2500);

/// The longest a relayed read of run records waits for its member.
///
/// A client that gives up is not seen until the relay answers it, so without a bound a member that
/// never answers keeps one task and one socket for every retry.
const MEMBER_RECORDS_BOUND: Duration = Duration::from_secs(10);

/// A member of the working set. `handle` is `Some` only for children the
/// supervisor spawned; an adopted member's daemon predates the supervisor and is
/// left running on teardown.
struct Member {
    config_path: PathBuf,
    socket_path: PathBuf,
    handle: Option<LaunchHandle>,
    adopted: bool,

    /// Whether the supervisor has a daemon for this member. False when attaching it failed, and
    /// after its daemon was shut down because the member lost its token.
    attached: bool,

    /// The addressing label. Empty for a member that was never attached.
    token: String,

    /// Whether `token` was taken from the directory name because the config did not parse. The
    /// supervisor re-resolves it once the member loads.
    provisional: bool,

    /// Why the member is out of the working set. A failed member is excluded from token routing
    /// and from the aggregate's group keys, and shows under its config path.
    failure: Option<LoadError>,
}

impl Member {
    fn failed_to_attach(config_path: PathBuf, socket_path: PathBuf, error: &anyhow::Error) -> Self {
        // A refused member may well be running, so it keeps the refusal's own code.
        let code = error
            .downcast_ref::<DaemonError>()
            .filter(|e| e.is_refusal())
            .map_or("workspace_attach_failed", DaemonError::code);

        Self {
            config_path,
            socket_path,
            handle: None,
            adopted: false,
            attached: false,
            token: String::new(),
            provisional: false,
            failure: Some(LoadError::new(code, format!("{error:#}"))),
        }
    }

    /// Whether requests may be routed to this member by its token.
    fn is_routed(&self) -> bool {
        self.attached && self.failure.is_none()
    }
}

/// A token from the config directory's name, when it has a usable one.
fn basename_token(config_path: &Path) -> Option<String> {
    let basename = config_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str());

    match basename {
        Some(name) if !name.is_empty() && !name.contains('/') => Some(name.to_string()),
        _ => None,
    }
}

/// Resolve a member's project token: the explicit `[settings] name` when set,
/// otherwise the config directory basename. The token is the addressing label in
/// a `project/group` qualified name, so `/` is forbidden in it.
fn resolve_token(config_path: &Path, settings_name: Option<&str>) -> Result<String> {
    if let Some(name) = settings_name {
        if name.is_empty() {
            bail!(
                "[settings] name must not be empty in {}",
                config_path.display()
            );
        }
        if name.contains('/') {
            bail!(
                "[settings] name '{}' must not contain '/' in {}",
                name,
                config_path.display()
            );
        }
        return Ok(name.to_string());
    }

    match basename_token(config_path) {
        Some(token) => Ok(token),
        None => bail!(
            "cannot derive a project token from {}; set an explicit [settings] name",
            config_path.display()
        ),
    }
}

/// The error for a member that lost a token to another member.
fn collision_error(token: &str, failed: &Path, other: &Path) -> LoadError {
    LoadError::new(
        "workspace_token_collision",
        format!(
            "member {} resolves to project token '{}', which member {} already holds; set an \
             explicit [settings] name in one of them",
            failed.display(),
            token,
            other.display()
        ),
    )
}

/// The target of a restart. A bare name can be a group given without its project, so that error
/// also says how to name the project apart. MCP clients read it too, so it names the request's
/// field beside the CLI's flag.
fn restart_target(project: Option<String>, group: String) -> Result<(String, String), String> {
    let apart = project.is_some();

    resolve_member_target(project, group).map_err(|message| {
        if apart {
            return message;
        }
        format!("{message}, or name the project apart from the group (set `project`, or pass --project)")
    })
}

/// The later of two optional timestamps, preferring whichever is present.
fn max_option<T: Ord>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (some, None) | (None, some) => some,
    }
}

/// Combine per-member outcomes of a fan-out operation into one response. `verb`
/// is the success-summary noun phrase, `failures` carries `token: message`
/// strings for members that errored or were unreachable.
fn combine_fanout(verb: &str, ok: usize, total: usize, failures: Vec<String>) -> ApiResponse {
    if total == 0 {
        return ApiResponse::error("no workspace members available");
    }
    if failures.is_empty() {
        return ApiResponse::ok_with_message(format!("{} across {} project(s)", verb, ok));
    }
    ApiResponse::error(format!(
        "{}/{} project(s) failed: {}",
        failures.len(),
        total,
        failures.join("; ")
    ))
}

/// What one member answered to a forwarded reload.
struct ReloadOutcome {
    config_path: PathBuf,
    label: String,
    result: Result<(), String>,
}

/// A fan-out of reloads that finished, waiting for the supervisor loop to settle the set.
pub(crate) struct ReloadDone {
    response_tx: oneshot::Sender<ApiResponse>,
    outcomes: Vec<ReloadOutcome>,
}

/// The members that were asked to stop.
struct Stopping {
    /// Those this supervisor spawned and has yet to wait for.
    spawned: Vec<(PathBuf, LaunchHandle, SpawnedStop)>,

    /// The latest time any of them is waited for. `None` when none is waited for.
    deadline: Option<Instant>,
}

/// Owns the working set of member daemons.
pub(crate) struct Supervisor {
    workspace_socket: PathBuf,
    debug: bool,
    members: Vec<Member>,

    /// Whether the boot attach is still running. The aggregate reports `Starting` until it ends.
    booting: bool,

    /// Set once the members have been asked to stop, after which the set is empty.
    stopping: Option<Stopping>,

    /// [`MEMBER_RECORDS_BOUND`], which a test shortens.
    records_bound: Duration,
}

impl Supervisor {
    fn new(workspace_socket: PathBuf, debug: bool) -> Self {
        Self {
            workspace_socket,
            debug,
            members: Vec::new(),
            booting: false,
            stopping: None,
            records_bound: MEMBER_RECORDS_BOUND,
        }
    }

    fn member_count(&self) -> usize {
        self.members.iter().filter(|m| m.attached).count()
    }

    fn member_by_token(&self, token: &str) -> Option<&Member> {
        self.members
            .iter()
            .find(|m| m.is_routed() && m.token == token)
    }

    /// Reject a working set in which two members resolve to the same project
    /// token: the token is the only addressing label, so a collision makes
    /// routing ambiguous. Resolvable by setting an explicit `[settings] name`.
    ///
    /// Only resolved tokens are checked. A collision that involves a provisional token fails the
    /// provisional member instead, in [`Supervisor::fail_provisional_collisions`].
    fn check_token_uniqueness(&self) -> Result<()> {
        let mut seen: HashMap<&str, &Path> = HashMap::new();
        for member in self
            .members
            .iter()
            .filter(|m| m.is_routed() && !m.provisional)
        {
            if let Some(first) = seen.insert(member.token.as_str(), &member.config_path) {
                bail!(
                    "workspace members resolve to the same project token '{}': {} and {} (set an explicit [settings] name)",
                    member.token,
                    first.display(),
                    member.config_path.display()
                );
            }
        }
        Ok(())
    }

    /// Fail every provisional member whose token another member already holds. A resolved member
    /// always keeps its token. Between two provisional members, the one later in config order
    /// fails. Nothing aborts, and the daemons stay up for a fix and a reload.
    fn fail_provisional_collisions(&mut self) {
        let mut taken: HashMap<String, PathBuf> = self
            .members
            .iter()
            .filter(|m| m.is_routed() && !m.provisional)
            .map(|m| (m.token.clone(), m.config_path.clone()))
            .collect();

        for member in self
            .members
            .iter_mut()
            .filter(|m| m.is_routed() && m.provisional)
        {
            match taken.get(&member.token) {
                Some(other) => {
                    let error = collision_error(&member.token, &member.config_path, other);
                    tracing::error!(error = %error.message, "workspace member failed");
                    member.failure = Some(error);
                }
                None => {
                    taken.insert(member.token.clone(), member.config_path.clone());
                }
            }
        }
    }

    /// Per-child output log path, derived from the member socket so concurrent
    /// children do not collide. Placed alongside the workspace socket so crash
    /// output stays discoverable.
    fn child_output_log(&self, member_socket: &Path) -> PathBuf {
        let mut hasher = DefaultHasher::new();
        member_socket.hash(&mut hasher);
        let hash = hasher.finish();
        let dir = self
            .workspace_socket
            .parent()
            .unwrap_or_else(|| Path::new("."));
        dir.join(format!("child-{:016x}.log", hash))
    }

    /// Attach a member: adopt its daemon if the hashed socket is already live,
    /// otherwise spawn one. A config that does not parse still launches, under a
    /// provisional token. A failure returns `Err` without touching the working set.
    async fn attach(&self, config_path: &Path) -> Result<Member> {
        if !config_path.exists() {
            bail!("config file not found: {}", config_path.display());
        }

        let (token, provisional) = match zaz_config::load(config_path) {
            Ok(config) => (
                resolve_token(config_path, config.settings.name.as_deref())?,
                false,
            ),
            Err(load_error) => match basename_token(config_path) {
                Some(token) => {
                    tracing::warn!(
                        config = %config_path.display(),
                        token = %token,
                        error = %load_error,
                        "member config does not load; using a provisional project token"
                    );
                    (token, true)
                }
                None => bail!(
                    "invalid config: {}: {}; no project token can be derived from its directory, \
                     so the member was not launched",
                    config_path.display(),
                    load_error
                ),
            },
        };

        let canonical = config_path
            .canonicalize()
            .unwrap_or_else(|_| config_path.to_path_buf());

        let socket = socket_path_for_config(config_path);

        if find_daemon(&socket).await?.is_some() {
            return adopt_live(config_path, canonical, socket, token, provisional).await;
        }

        let output_log = self.child_output_log(&socket);
        if let Some(parent) = output_log.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        let mut handle =
            crate::start_owned_daemon_via_launcher(config_path, &socket, self.debug, &output_log)?;

        // The member returns on its first reply and stays up whatever its first load reports.
        // Its load error shows in the aggregate, and a workspace reload retries it.
        match wait_for_first_reply(
            &socket,
            &mut handle,
            DAEMON_READY_ATTEMPTS,
            DAEMON_READY_INTERVAL,
        )
        .await?
        {
            FirstReply::Replied(_) => {
                tracing::info!(
                    config = %config_path.display(),
                    socket = %socket.display(),
                    pid = handle.id(),
                    "spawned member daemon"
                );
                Ok(Member {
                    config_path: canonical,
                    socket_path: socket,
                    handle: Some(handle),
                    adopted: false,
                    attached: true,
                    token,
                    provisional,
                    failure: None,
                })
            }
            FirstReply::Lost => {
                // Another launcher started this member's daemon first. It may still be binding.
                wait_for_winner(&socket).await?;

                adopt_live(config_path, canonical, socket, token, provisional).await
            }
            FirstReply::Crashed(status) => bail!(
                "member daemon for {} exited before becoming ready (status: {}); see {}",
                config_path.display(),
                status,
                output_log.display()
            ),
            FirstReply::Timeout { busy } => {
                let _ = handle.kill();
                bail!(
                    "member daemon for {} did not become ready in time{}; see {}",
                    config_path.display(),
                    busy_note(busy),
                    output_log.display()
                )
            }
        }
    }

    /// Attach a member at boot. A failure is recorded as a failed member, so the aggregate names
    /// it, and the rest of the set is undisturbed.
    async fn boot_attach(&mut self, config_path: &Path) {
        let canonical = config_path
            .canonicalize()
            .unwrap_or_else(|_| config_path.to_path_buf());
        if self.members.iter().any(|m| m.config_path == canonical) {
            tracing::error!(
                config = %config_path.display(),
                "config already attached"
            );
            return;
        }

        match self.attach(config_path).await {
            Ok(member) => self.members.push(member),
            Err(e) => {
                tracing::error!(
                    config = %config_path.display(),
                    error = %e,
                    "failed to attach workspace member"
                );
                self.members.push(Member::failed_to_attach(
                    canonical,
                    socket_path_for_config(config_path),
                    &e,
                ));
            }
        }
    }

    /// Mark a member failed. With `shutdown_daemon`, also stop its daemon, which has already
    /// loaded and started services. A daemon the supervisor adopted is left running.
    async fn fail_member(&mut self, index: usize, error: LoadError, shutdown_daemon: bool) {
        tracing::error!(
            member = %self.members[index].config_path.display(),
            error = %error.message,
            "workspace member failed"
        );

        let member = &mut self.members[index];
        member.failure = Some(error);

        if !shutdown_daemon || !member.attached || member.adopted {
            return;
        }

        let socket = member.socket_path.clone();
        match member.handle.take() {
            Some(mut handle) => {
                shut_down_spawned(&socket, &mut handle).await;
            }
            None => {
                request_shutdown(&socket).await;
            }
        }

        self.members[index].attached = false;
    }

    /// Ask every spawned child to stop; adopted members are dropped without stopping.
    /// A spawned child is stopped cleanly; an adopted member's daemon is left
    /// running, honoring adopt's "don't kill" intent.
    ///
    /// The members are asked all at once, so they stop side by side and one that does not answer
    /// delays the rest by nothing. Only the first call asks. Every call returns how long waiting for
    /// the members may still take.
    async fn ask_members_to_stop(&mut self) -> Duration {
        if self.stopping.is_none() {
            let asks: Vec<_> = std::mem::take(&mut self.members)
                .into_iter()
                .filter(|member| !member.adopted && member.attached)
                .map(|member| {
                    tokio::spawn(async move {
                        let Some(mut handle) = member.handle else {
                            request_shutdown(&member.socket_path).await;
                            return None;
                        };

                        let stop = ask_spawned_to_stop(&member.socket_path, &mut handle).await;
                        Some((member.socket_path, handle, stop))
                    })
                })
                .collect();

            let mut spawned = Vec::new();
            for ask in asks {
                if let Ok(Some(asked)) = ask.await {
                    spawned.push(asked);
                }
            }

            let deadline = spawned.iter().map(|(_, _, stop)| stop.deadline()).max();
            self.stopping = Some(Stopping { spawned, deadline });
        }

        self.stopping
            .as_ref()
            .and_then(|stopping| stopping.deadline)
            .map_or(Duration::ZERO, |deadline| {
                deadline.saturating_duration_since(Instant::now())
            })
    }

    /// Wait for every child that was asked to stop.
    ///
    /// Each is given the time it asked for, and is killed only once that has run out. A member that
    /// named no time is never killed. It finishes stopping after this supervisor exits.
    async fn reap_members(&mut self) {
        let Some(stopping) = &mut self.stopping else {
            return;
        };

        for (socket_path, mut handle, stop) in std::mem::take(&mut stopping.spawned) {
            reap_spawned(&socket_path, &mut handle, stop).await;
        }
    }

    /// Ask the members to stop, and answer with how long the supervisor may then take to exit.
    async fn answer_shutdown(&mut self) -> ApiResponse {
        let budget = self.ask_members_to_stop().await;

        ApiResponse::Ok {
            message: Some("shutting down workspace".to_string()),
            stop_budget_ms: Some(u64::try_from(budget.as_millis()).unwrap_or(u64::MAX)),
        }
    }

    /// Log children that have exited so a crashed member is visible without
    /// taking down the rest of the set.
    fn reap_children(&mut self) {
        for member in &mut self.members {
            if let Some(handle) = member.handle.as_mut() {
                if let Ok(Some(status)) = handle.try_wait() {
                    tracing::warn!(
                        config = %member.config_path.display(),
                        %status,
                        "member daemon exited"
                    );
                    member.handle = None;
                }
            }
        }
    }

    /// Give a member its real token once its daemon has loaded. A member that cannot hold the
    /// token it resolves to is failed, and its daemon is shut down when the supervisor spawned it.
    ///
    /// A provisional member is always tried. With `retry_failed`, so is any attached member that
    /// carries a failure. That is how a daemon the supervisor adopted, and so left running, gets
    /// back into the set once its config names a free token. The periodic pass leaves failed
    /// members alone, since they would only fail again every tick.
    async fn reresolve_tokens(&mut self, retry_failed: bool) {
        for index in 0..self.members.len() {
            let member = &self.members[index];
            let wanted = member.provisional || (retry_failed && member.failure.is_some());
            if !wanted || !member.attached {
                continue;
            }

            let socket = member.socket_path.clone();
            let loaded = matches!(
                check_daemon_availability(&socket, Duration::from_secs(1)).await,
                DaemonAvailability::Responding(state)
                    if state.load_error.is_none() && state.status == DaemonStatus::Running
            );
            if !loaded {
                continue;
            }

            let config_path = self.members[index].config_path.clone();
            let Ok(config) = zaz_config::load(&config_path) else {
                continue;
            };

            match resolve_token(&config_path, config.settings.name.as_deref()) {
                Ok(token) => {
                    tracing::info!(
                        config = %config_path.display(),
                        token = %token,
                        "re-resolved the provisional project token"
                    );

                    let member = &mut self.members[index];
                    member.token = token;
                    member.provisional = false;
                    member.failure = None;

                    self.settle_token(index).await;
                }
                Err(e) => {
                    let error = LoadError::new("workspace_token_invalid", format!("{e:#}"));
                    self.fail_member(index, error, true).await;
                }
            }
        }
    }

    /// Decide whether member `index`, whose token was just resolved, may keep it. A resolved
    /// holder of the same token wins, and the member fails. A provisional holder fails instead.
    async fn settle_token(&mut self, index: usize) {
        let token = self.members[index].token.clone();
        let config_path = self.members[index].config_path.clone();

        let holders: Vec<usize> = (0..self.members.len())
            .filter(|&other| {
                other != index
                    && self.members[other].is_routed()
                    && self.members[other].token == token
            })
            .collect();

        for other in holders {
            let other_path = self.members[other].config_path.clone();

            if self.members[other].provisional {
                let error = collision_error(&token, &other_path, &config_path);
                self.fail_member(other, error, false).await;
            } else {
                let error = collision_error(&token, &config_path, &other_path);
                self.fail_member(index, error, true).await;
                return;
            }
        }
    }

    /// Attach again every member whose daemon is not running, in place so config order holds.
    ///
    /// Returns the outcome for each member it tried.
    async fn reattach_down_members(&mut self) -> Vec<(PathBuf, Result<(), String>)> {
        let mut tried = Vec::new();

        for index in 0..self.members.len() {
            let member = &self.members[index];
            if member.attached {
                match check_daemon_availability(&member.socket_path, Duration::from_secs(1)).await {
                    DaemonAvailability::Responding(_) => continue,
                    // The daemon may well be running. Its handle is kept, and nothing is started
                    // over it.
                    DaemonAvailability::Refused(e) => {
                        tried.push((member.config_path.clone(), Err(e.to_string())));
                        continue;
                    }
                    DaemonAvailability::StaleSocket | DaemonAvailability::Unreachable => {}
                }
            }

            let config_path = self.members[index].config_path.clone();
            let member = &mut self.members[index];
            if let Some(handle) = member.handle.as_mut() {
                // Its services must stop before another daemon starts them again.
                if !shut_down_spawned(&member.socket_path, handle).await {
                    let error = format!(
                        "its daemon (pid {}) does not answer, and is still running after SIGTERM",
                        handle.id()
                    );
                    tried.push((config_path, Err(error)));
                    continue;
                }
                member.handle = None;
            }

            match self.attach(&config_path).await {
                Ok(member) => {
                    self.members[index] = member;
                    self.settle_token(index).await;
                    tried.push((config_path, Ok(())));
                }
                Err(e) => {
                    let socket = self.members[index].socket_path.clone();
                    self.members[index] = Member::failed_to_attach(config_path.clone(), socket, &e);
                    tried.push((config_path, Err(format!("{e:#}"))));
                }
            }
        }

        self.fail_provisional_collisions();
        tried
    }

    /// Map an API request to a response.
    /// Mutations and log queries select a member by project token, carried in the
    /// structured `project` field or, when absent, parsed from a `project/group`
    /// string so the CLI shorthand keeps working. `RestartAll` fans out across the
    /// set, and `Status` merges every reachable member's groups under qualified
    /// names. A reload is not handled here, since it runs off the supervisor loop. A shutdown is not
    /// either, since it changes the set.
    async fn handle_request(&self, request: ApiRequest) -> ApiResponse {
        match request {
            ApiRequest::Status | ApiRequest::ListGroups => self.aggregate_status().await,
            ApiRequest::Shutdown => {
                ApiResponse::error("shutdown is handled by the supervisor loop")
            }
            ApiRequest::RestartGroup { name, project } => {
                self.route_restart_group(project, name).await
            }
            ApiRequest::RestartProcess {
                group,
                process,
                project,
            } => self.route_restart_process(project, group, process).await,
            ApiRequest::RestartAll => {
                self.fan_out("restart initiated for all groups", ApiRequest::RestartAll)
                    .await
            }
            ApiRequest::ReloadConfig => {
                ApiResponse::error("reload is handled by the supervisor loop")
            }
            ApiRequest::GetLogs {
                name,
                project,
                lines,
                offset,
                limit,
                search,
                exclude_silenced,
            } => {
                self.route_logs(
                    project,
                    name,
                    lines,
                    offset,
                    limit,
                    search,
                    exclude_silenced,
                )
                .await
            }
            ApiRequest::GetEnv { project } => self.route_env(project).await,
            ApiRequest::GetRecords { .. } => {
                ApiResponse::error("run records are relayed by the supervisor loop")
            }
            ApiRequest::Identify | ApiRequest::GetLogsByNumber { .. } => {
                ApiResponse::error(NOT_IN_WORKSPACE_MODE)
            }
        }
    }

    /// Pick the member a read of run records goes to, and the group to ask it for.
    ///
    /// Like a log query, it is scoped to one member. With a `project` the group is taken as
    /// written, so a group name that holds a `/` can be read.
    fn route_records(
        &self,
        project: Option<String>,
        group: String,
    ) -> Result<(String, PathBuf, String), String> {
        let tokens: Vec<&str> = self
            .members
            .iter()
            .filter(|m| m.is_routed())
            .map(|m| m.token.as_str())
            .collect();
        let mut projects = if tokens.is_empty() {
            "no project is attached".to_string()
        } else {
            format!("projects: {}", tokens.join(", "))
        };
        if self.booting {
            projects.push_str("; the workspace is still starting");
        }

        let (project, group) = resolve_member_target(project, group).map_err(|_| {
            format!(
                "workspace run record query requires a project (set `project`, or use \
                 'project/group' as the group); {projects}"
            )
        })?;
        let member = self
            .member_by_token(&project)
            .ok_or_else(|| format!("unknown project '{project}'; {projects}"))?;

        Ok((project, member.socket_path.clone(), group))
    }

    /// Answer one command that is not a reload, and say whether to shut down.
    ///
    /// A read of run records is relayed off the supervisor loop, since a member can take as long
    /// as its disk does, and every other request would wait behind it.
    async fn answer_command(&mut self, command: EngineCommand) -> bool {
        let EngineCommand {
            request,
            response_tx,
        } = command;

        if matches!(request, ApiRequest::Shutdown) {
            let response = self.answer_shutdown().await;
            let _ = response_tx.send(response);
            return true;
        }

        let ApiRequest::GetRecords {
            kind,
            group,
            name,
            project,
            limit,
            before,
            outcomes,
        } = request
        else {
            let response = self.handle_request(request).await;
            let _ = response_tx.send(response);
            return false;
        };

        match self.route_records(project, group) {
            Ok((project, socket, group)) => {
                let forwarded = ApiRequest::GetRecords {
                    kind,
                    group,
                    name,
                    project: None,
                    limit,
                    before,
                    outcomes,
                };
                let bound = self.records_bound;
                tokio::spawn(async move {
                    let response = relay_records(&socket, project, &forwarded, bound).await;
                    let _ = response_tx.send(response);
                });
            }
            Err(message) => {
                let _ = response_tx.send(ApiResponse::error(message));
            }
        }

        false
    }

    /// Fan `Status` out across the working set and merge each reachable member's
    /// groups under `project/group` keys. An unreachable member surfaces as a
    /// single `Failed` group named after its project, so a crashed child is
    /// visible without taking the aggregate down.
    ///
    /// The aggregate is `Starting` while the boot attach runs and while any member is, so a
    /// launcher can wait on it. A member whose first load failed is not starting. It carries its
    /// error. A failed member is left out of the group keys and shows under its config path.
    ///
    /// Each member's groups move into the merged state whole, so process times stay as the
    /// member recorded them. The merged state carries one `MemberState` per member, keyed as its
    /// `MemberError` is, with the start and the file count the member reported. The supervisor
    /// stamps no time of its own, so the top-level daemon start stays unset.
    ///
    /// The file count is the plain sum of the members' counts, so a file under two members counts
    /// twice. It is unknown while any member's count is, and while the boot attach runs.
    async fn aggregate_status(&self) -> ApiResponse {
        let mut merged = DaemonState {
            daemon_version: Some(zaz_daemon::VERSION.to_string()),
            ..Default::default()
        };
        let mut starting = self.booting;

        // Ask every member at once, each under a bound, so one stuck member cannot hold the
        // aggregate past a launcher's hang budget. A member that misses the bound reads as
        // unreachable.
        let mut probes: Vec<_> = self
            .members
            .iter()
            .map(|member| {
                if member.failure.is_some() {
                    return None;
                }

                let socket = member.socket_path.clone();
                Some(tokio::spawn(async move {
                    match tokio::time::timeout(
                        MEMBER_STATUS_BOUND,
                        forward(&socket, &ApiRequest::Status),
                    )
                    .await
                    {
                        Ok(reply) => reply,
                        Err(_) => Err(unreachable_member(format!(
                            "member daemon did not answer within {}s",
                            MEMBER_STATUS_BOUND.as_secs_f32()
                        ))),
                    }
                }))
            })
            .collect();

        for (member, probe) in self.members.iter().zip(probes.iter_mut()) {
            if let Some(failure) = &member.failure {
                let path = member.config_path.display().to_string();
                merged.members.push(MemberState {
                    member: path.clone(),
                    ..Default::default()
                });
                merged.groups.insert(
                    path.clone(),
                    GroupState {
                        name: path.clone(),
                        status: GroupStatus::Failed,
                        tasks: Vec::new(),
                        services: Vec::new(),
                    },
                );
                merged.member_errors.push(MemberError {
                    member: path,
                    error: failure.clone(),
                });
                continue;
            }

            let reply = match probe.take() {
                Some(probe) => probe.await.unwrap_or_else(|e| {
                    Err(unreachable_member(format!(
                        "member status probe failed: {e}"
                    )))
                }),
                None => Err(unreachable_member(
                    "member status was not requested".to_string(),
                )),
            };

            match reply {
                Ok(ApiResponse::Status { state }) => {
                    merged.last_change = max_option(merged.last_change, state.last_change);
                    merged.members.push(MemberState {
                        member: member.token.clone(),
                        daemon_version: state.daemon_version,
                        daemon_started_at: state.daemon_started_at,
                        watched_file_count: state.watched_file_count,
                        pending_watches: state.pending_watches,
                        watch_error: state.watch_error,
                    });

                    if let Some(error) = state.load_error {
                        merged.groups.insert(
                            member.token.clone(),
                            GroupState {
                                name: member.token.clone(),
                                status: GroupStatus::Failed,
                                tasks: Vec::new(),
                                services: Vec::new(),
                            },
                        );
                        merged.member_errors.push(MemberError {
                            member: member.token.clone(),
                            error,
                        });
                        continue;
                    }

                    if let Some(error) = state.env_refresh_error {
                        record_refresh_error(&mut merged, &member.token, error);
                    }

                    starting |= state.status == DaemonStatus::Starting;

                    for (group_name, mut group) in state.groups {
                        let qualified = format!("{}/{}", member.token, group_name);
                        group.name = qualified.clone();
                        merged.groups.insert(qualified, group);
                    }
                }
                other => {
                    let error = match other {
                        Err(e) => e,
                        Ok(_) => {
                            unreachable_member("member daemon sent an unexpected reply".to_string())
                        }
                    };
                    merged.members.push(MemberState {
                        member: member.token.clone(),
                        ..Default::default()
                    });
                    let marker = GroupState {
                        name: member.token.clone(),
                        status: GroupStatus::Failed,
                        tasks: Vec::new(),
                        services: Vec::new(),
                    };
                    merged.groups.insert(member.token.clone(), marker);
                    merged.member_errors.push(MemberError {
                        member: member.token.clone(),
                        error,
                    });
                }
            }
        }

        // The members listed during the boot attach are only those attached so far.
        let total = if self.booting {
            None
        } else {
            merged.members.iter().map(|m| m.watched_file_count).sum()
        };
        merged.set_watched_file_count(total);

        merged.status = if starting {
            DaemonStatus::Starting
        } else {
            DaemonStatus::Running
        };

        ApiResponse::Status { state: merged }
    }

    /// Route a group restart to the owning member, returning a response that
    /// re-qualifies the child's bare-name acknowledgement.
    async fn route_restart_group(&self, project: Option<String>, group: String) -> ApiResponse {
        let (project, group) = match restart_target(project, group) {
            Ok(parts) => parts,
            Err(message) => return ApiResponse::error(message),
        };
        let member = match self.member_by_token(&project) {
            Some(member) => member,
            None => return ApiResponse::error(format!("unknown project '{}'", project)),
        };

        let forwarded = ApiRequest::RestartGroup {
            name: group.clone(),
            project: None,
        };
        match forward(&member.socket_path, &forwarded).await {
            Ok(ApiResponse::Ok { .. }) => ApiResponse::ok_with_message(format!(
                "restart initiated for group '{}/{}'",
                project, group
            )),
            Ok(ApiResponse::Error { message }) => {
                ApiResponse::error(format!("project '{}': {}", project, message))
            }
            Ok(other) => other,
            Err(e) => ApiResponse::error(format!("project '{}': {}", project, e.message)),
        }
    }

    /// Route a process restart to the owning member. The project is taken from the
    /// structured field or parsed off the `group` string for the CLI shorthand.
    async fn route_restart_process(
        &self,
        project: Option<String>,
        group: String,
        process: String,
    ) -> ApiResponse {
        let (project, group) = match restart_target(project, group) {
            Ok(parts) => parts,
            Err(message) => return ApiResponse::error(message),
        };
        let member = match self.member_by_token(&project) {
            Some(member) => member,
            None => return ApiResponse::error(format!("unknown project '{}'", project)),
        };

        let forwarded = ApiRequest::RestartProcess {
            group: group.clone(),
            process: process.clone(),
            project: None,
        };
        match forward(&member.socket_path, &forwarded).await {
            Ok(ApiResponse::Ok { .. }) => ApiResponse::ok_with_message(format!(
                "restarted '{}' in group '{}/{}'",
                process, project, group
            )),
            Ok(ApiResponse::Error { message }) => {
                ApiResponse::error(format!("project '{}': {}", project, message))
            }
            Ok(other) => other,
            Err(e) => ApiResponse::error(format!("project '{}': {}", project, e.message)),
        }
    }

    /// Route a log query to one member daemon. Scoping to a single member is what
    /// keeps a query inside that member's own ZAZ-012 database; rows from another
    /// member are unreachable by construction. A query with no project (and no
    /// `project/name` shorthand) is rejected so a bare `*` cannot fan out.
    #[allow(clippy::too_many_arguments)]
    async fn route_logs(
        &self,
        project: Option<String>,
        name: String,
        lines: Option<usize>,
        offset: Option<usize>,
        limit: Option<usize>,
        search: Option<String>,
        exclude_silenced: Option<bool>,
    ) -> ApiResponse {
        let (project, name) =
            match resolve_member_target(project, name) {
                Ok(parts) => parts,
                Err(_) => return ApiResponse::error(
                    "workspace log query requires a project (set `project` or use 'project/name')",
                ),
            };
        let member = match self.member_by_token(&project) {
            Some(member) => member,
            None => return ApiResponse::error(format!("unknown project '{}'", project)),
        };

        let forwarded = ApiRequest::GetLogs {
            name: name.clone(),
            project: None,
            lines,
            offset,
            limit,
            search,
            exclude_silenced,
        };
        match forward(&member.socket_path, &forwarded).await {
            Ok(ApiResponse::Logs {
                lines,
                total_count,
                has_more,
                offset,
                ..
            }) => ApiResponse::Logs {
                name: format!("{}/{}", project, name),
                lines,
                total_count,
                has_more,
                offset,
            },
            Ok(ApiResponse::Error { message }) => {
                ApiResponse::error(format!("project '{}': {}", project, message))
            }
            Ok(other) => other,
            Err(e) => ApiResponse::error(format!("project '{}': {}", project, e.message)),
        }
    }

    /// Route a loaded-environment query to one member daemon.
    ///
    /// Like a log query, it is scoped to one member and needs a project. Merging every member
    /// would put one project's key names next to another's.
    async fn route_env(&self, project: Option<String>) -> ApiResponse {
        let project = match project {
            Some(project) if !project.is_empty() => project,
            _ => {
                return ApiResponse::error(
                    "workspace environment query requires a project (set `project`, or pass --project or `project/group` to `zaz show-env`)",
                )
            }
        };
        let member = match self.member_by_token(&project) {
            Some(member) => member,
            None => return ApiResponse::error(format!("unknown project '{}'", project)),
        };

        let forwarded = ApiRequest::GetEnv { project: None };
        match forward(&member.socket_path, &forwarded).await {
            Ok(ApiResponse::Env { mut report }) => {
                report.project = Some(project);
                ApiResponse::Env { report }
            }
            Ok(ApiResponse::Error { message }) => {
                ApiResponse::error(format!("project '{}': {}", project, message))
            }
            Ok(other) => other,
            Err(e) => ApiResponse::error(format!("project '{}': {}", project, e.message)),
        }
    }

    /// Forward `request` to every routed member, combining the outcomes into one
    /// response. Used by the unqualified `RestartAll` verb.
    async fn fan_out(&self, verb: &str, request: ApiRequest) -> ApiResponse {
        let mut ok = 0usize;
        let mut failures: Vec<String> = Vec::new();
        let mut total = 0usize;
        for member in self.members.iter().filter(|m| m.is_routed()) {
            total += 1;
            match forward(&member.socket_path, &request).await {
                Ok(ApiResponse::Ok { .. }) => ok += 1,
                Ok(ApiResponse::Error { message }) => {
                    failures.push(format!("{}: {}", member.token, message))
                }
                Ok(_) => failures.push(format!("{}: unexpected response", member.token)),
                Err(e) => failures.push(format!("{}: {}", member.token, e.message)),
            }
        }
        combine_fanout(verb, ok, total, failures)
    }

    /// Forward a reload to every attached member at once, off the supervisor loop.
    ///
    /// A member evaluating a slow source answers its reload only when the evaluation ends, so
    /// forwarding one member at a time inline would hold up the supervisor's own `Status` for the
    /// sum of them all. The answer goes to `done` once every member has replied, and the loop then
    /// settles the set.
    fn begin_reload(
        &self,
        response_tx: oneshot::Sender<ApiResponse>,
        done: &mpsc::UnboundedSender<ReloadDone>,
    ) {
        let targets: Vec<(PathBuf, String, PathBuf)> = self
            .members
            .iter()
            .filter(|m| m.attached)
            .map(|m| {
                let label = if m.token.is_empty() {
                    m.config_path.display().to_string()
                } else {
                    m.token.clone()
                };
                (m.config_path.clone(), label, m.socket_path.clone())
            })
            .collect();
        let done = done.clone();

        tokio::spawn(async move {
            let forwards: Vec<_> = targets
                .into_iter()
                .map(|(config_path, label, socket)| {
                    tokio::spawn(async move {
                        let result = match forward(&socket, &ApiRequest::ReloadConfig).await {
                            Ok(ApiResponse::Ok { .. }) => Ok(()),
                            Ok(ApiResponse::Error { message }) => Err(message),
                            Ok(_) => Err("unexpected response".to_string()),
                            Err(e) => Err(e.message),
                        };

                        ReloadOutcome {
                            config_path,
                            label,
                            result,
                        }
                    })
                })
                .collect();

            let mut outcomes = Vec::new();
            for forward in forwards {
                if let Ok(outcome) = forward.await {
                    outcomes.push(outcome);
                }
            }

            let reload = ReloadDone {
                response_tx,
                outcomes,
            };
            if let Err(stopped) = done.send(reload) {
                let refusal = ApiResponse::refused_shutting_down();
                let _ = stopped.0.response_tx.send(refusal);
            }
        });
    }

    /// Settle the set after a reload fan-out: attach again every member whose daemon is not
    /// running, and re-resolve the tokens of members that have loaded. Returns the reload answer.
    async fn finish_reload(&mut self, outcomes: Vec<ReloadOutcome>) -> ApiResponse {
        let tried = self.reattach_down_members().await;
        self.reresolve_tokens(true).await;

        let mut ok = 0usize;
        let mut total = 0usize;
        let mut failures: Vec<String> = Vec::new();

        for outcome in &outcomes {
            total += 1;
            let reattached = tried
                .iter()
                .any(|(path, result)| *path == outcome.config_path && result.is_ok());

            match &outcome.result {
                Ok(()) => ok += 1,
                // A fresh daemon loaded the current config, so the failed forward no longer counts.
                Err(_) if reattached => ok += 1,
                Err(e) => failures.push(format!("{}: {}", outcome.label, e)),
            }
        }

        for (path, result) in &tried {
            if outcomes.iter().any(|o| o.config_path == *path) {
                continue;
            }

            total += 1;
            match result {
                Ok(()) => ok += 1,
                Err(e) => failures.push(format!("{}: {}", path.display(), e)),
            }
        }

        // A member that loaded but lost its token to another member did reload, and is now out of
        // the set. The caller needs to hear that.
        for member in &self.members {
            let Some(failure) = &member.failure else {
                continue;
            };
            let counted_ok = outcomes
                .iter()
                .any(|o| o.config_path == member.config_path && o.result.is_ok())
                || tried
                    .iter()
                    .any(|(path, result)| *path == member.config_path && result.is_ok());

            // A member with no token never attached, and its failure is already listed.
            if counted_ok && !member.token.is_empty() {
                ok = ok.saturating_sub(1);
                failures.push(format!(
                    "{}: [{}] {}",
                    member.config_path.display(),
                    failure.code,
                    failure.message
                ));
            }
        }

        combine_fanout("config reloaded", ok, total, failures)
    }
}

/// Connect to a child daemon socket and issue one request. A failure carries the code the
/// aggregate reports for the member, and a message the caller re-qualifies.
async fn forward(socket: &Path, request: &ApiRequest) -> Result<ApiResponse, LoadError> {
    let mut client = Client::connect(socket).await.map_err(|e| {
        // A refused member may well be reachable, so it keeps the refusal's own code.
        if e.is_refusal() {
            LoadError::new(e.code(), e.to_string())
        } else {
            unreachable_member(format!("member daemon unreachable: {}", e))
        }
    })?;
    client
        .request(request)
        .await
        .map_err(|e| unreachable_member(format!("member request failed: {}", e)))
}

fn unreachable_member(reason: String) -> LoadError {
    LoadError::new("member_unreachable", reason)
}

/// Ask the member on `socket` for its run records, and name its project in the answer.
async fn relay_records(
    socket: &Path,
    project: String,
    request: &ApiRequest,
    bound: Duration,
) -> ApiResponse {
    let reply = match tokio::time::timeout(bound, forward(socket, request)).await {
        Ok(reply) => reply,
        Err(_) => Err(unreachable_member(format!(
            "member daemon did not answer within {}s",
            bound.as_secs_f32()
        ))),
    };

    match reply {
        Ok(ApiResponse::Records { mut report }) => {
            report.project = Some(project);
            ApiResponse::Records { report }
        }
        Ok(ApiResponse::Error { message }) => {
            ApiResponse::error(format!("project '{}': {}", project, message))
        }
        Ok(other) => other,
        Err(e) => ApiResponse::error(format!("project '{}': {}", project, e.message)),
    }
}

/// Adopt the live daemon on a member's socket, if it serves the member's own config.
///
/// A daemon serving anything else means the socket is bound elsewhere, and adopting it would
/// double-manage a config across workspaces. That is refused, so this member is skipped while the
/// rest of the set and the foreign daemon are left undisturbed.
async fn adopt_live(
    config_path: &Path,
    canonical: PathBuf,
    socket: PathBuf,
    token: String,
    provisional: bool,
) -> Result<Member> {
    match identify_daemon(&socket).await? {
        Some(reported) if same_config(&canonical, &reported) => {
            tracing::info!(
                config = %config_path.display(),
                socket = %socket.display(),
                "adopting live member daemon"
            );
            Ok(Member {
                config_path: canonical,
                socket_path: socket,
                handle: None,
                adopted: true,
                attached: true,
                token,
                provisional,
                failure: None,
            })
        }
        Some(reported) => bail!(
            "member socket {} is bound by a daemon serving {}; refusing to double-manage {}",
            socket.display(),
            reported.display(),
            config_path.display()
        ),
        None => bail!(
            "member socket {} is bound by an unidentifiable daemon; refusing to adopt {}",
            socket.display(),
            config_path.display()
        ),
    }
}

/// Ask the daemon bound at `socket` which config it serves, for adopt-time
/// identity verification. Returns the reported config path, or `None` if the
/// socket is unreachable, the request fails, or the response is not `Identity`.
/// A refused connect is an error.
async fn identify_daemon(socket: &Path) -> Result<Option<PathBuf>, DaemonError> {
    let mut client = match Client::connect(socket).await {
        Ok(client) => client,
        Err(e) if e.is_refusal() => return Err(e),
        Err(_) => return Ok(None),
    };

    Ok(match client.request(&ApiRequest::Identify).await {
        Ok(ApiResponse::Identity { config_path }) => Some(PathBuf::from(config_path)),
        _ => None,
    })
}

/// Whether a daemon reporting `reported` serves the same config as the member at
/// `member`. Both sides are canonicalized so symlinks and relative paths do not
/// produce a false mismatch.
fn same_config(member: &Path, reported: &Path) -> bool {
    let lhs = member
        .canonicalize()
        .unwrap_or_else(|_| member.to_path_buf());
    let rhs = reported
        .canonicalize()
        .unwrap_or_else(|_| reported.to_path_buf());
    lhs == rhs
}

/// Answer every request already queued, without waiting for more. Returns whether one of them
/// was a shutdown.
///
/// The boot attach runs between awaits that cannot be interrupted, so it calls this between
/// members to keep `Status` answering while the set comes up.
async fn answer_queued_requests(
    supervisor: &mut Supervisor,
    command_rx: &mut mpsc::Receiver<EngineCommand>,
) -> bool {
    while let Ok(command) = command_rx.try_recv() {
        if matches!(command.request, ApiRequest::ReloadConfig) {
            let _ = command.response_tx.send(ApiResponse::error(
                "workspace is still starting [daemon_starting]: retry the reload shortly",
            ));
            continue;
        }

        if supervisor.answer_command(command).await {
            return true;
        }
    }

    false
}

/// Answer every request that is still queued once the supervisor has stopped taking them, and take no
/// more.
async fn refuse_queued(
    supervisor: &mut Supervisor,
    command_rx: &mut mpsc::Receiver<EngineCommand>,
) {
    command_rx.close();

    while let Ok(command) = command_rx.try_recv() {
        if matches!(command.request, ApiRequest::Shutdown) {
            supervisor.answer_command(command).await;
            continue;
        }

        let refusal = ApiResponse::refused_shutting_down();
        let _ = command.response_tx.send(refusal);
    }
}

/// Answer requests and look after the members until a client or `signalled` asks for a shutdown.
///
/// A shutdown request ends this as soon as the members have been asked to stop. Anything handled
/// after that, such as a reload that just finished, could start a daemon for a stopping member.
async fn serve(
    supervisor: &mut Supervisor,
    command_rx: &mut mpsc::Receiver<EngineCommand>,
    reload_tx: &mpsc::UnboundedSender<ReloadDone>,
    reload_rx: &mut mpsc::UnboundedReceiver<ReloadDone>,
    signalled: impl Future<Output = ShutdownSignal>,
) {
    let mut signalled = std::pin::pin!(signalled);
    let mut tick = tokio::time::interval(Duration::from_millis(200));

    loop {
        tokio::select! {
            signal = &mut signalled => {
                tracing::info!(%signal, "shutting down: received a signal");
                break;
            }

            Some(cmd) = command_rx.recv() => {
                match cmd.request {
                    ApiRequest::ReloadConfig => supervisor.begin_reload(cmd.response_tx, reload_tx),
                    request => {
                        let command = EngineCommand { request, response_tx: cmd.response_tx };
                        if supervisor.answer_command(command).await {
                            tracing::info!("shutting down: a client asked over the socket");
                            break;
                        }
                    }
                }
            }

            Some(done) = reload_rx.recv() => {
                let response = supervisor.finish_reload(done.outcomes).await;
                let _ = done.response_tx.send(response);
            }

            _ = tick.tick() => {
                supervisor.reap_children();
                supervisor.reresolve_tokens(false).await;
            }
        }
    }
}

/// Run a workspace supervisor in the foreground. Mirrors `run_daemon`: refuse a
/// live workspace socket, bind, attach the members, then serve a control surface
/// (`Status` for readiness, reloads, restarts, and `Shutdown` to tear the set down).
pub(crate) async fn run_supervisor(
    config_paths: &[PathBuf],
    socket_path: &Path,
    debug: bool,
    quiet: bool,
) -> Result<()> {
    // Held for the supervisor's life, as a daemon holds its own. A live supervisor holds it however
    // slowly it answers.
    let lock = match lock_socket(socket_path).await {
        Ok(lock) => lock,
        Err(e @ DaemonError::AlreadyRunning { .. }) => {
            return Err(e).context("workspace supervisor already running")
        }
        Err(e) => return Err(e.into()),
    };

    // A supervisor from a zaz that takes no lock can still be live on the socket.
    let check_timeout = Duration::from_secs(1);
    match check_daemon_availability(socket_path, check_timeout).await {
        DaemonAvailability::Responding(_) => {
            return Err(DaemonError::AlreadyRunning {
                socket: socket_path.to_path_buf(),
            })
            .context("workspace supervisor already running");
        }
        DaemonAvailability::Refused(e) => return Err(e.into()),
        DaemonAvailability::StaleSocket | DaemonAvailability::Unreachable => {}
    }

    crate::logfmt::install_panic_hook();
    tracing::info!(
        pid = std::process::id(),
        parent_pid = std::os::unix::process::parent_id(),
        version = env!("CARGO_PKG_VERSION"),
        members = config_paths.len(),
        socket = %socket_path.display(),
        quiet,
        "starting workspace supervisor"
    );

    if let Some(parent) = socket_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    // Installed before any member is spawned, so a signal during the boot attach is held until
    // the loop below reads it. Dying of it there would leave the members already spawned.
    let mut signals = ShutdownSignals::install()?;

    let mut supervisor = Supervisor::new(socket_path.to_path_buf(), debug);
    supervisor.booting = true;

    // Bind before the members attach, so a launcher gets `Starting` for as long as the set takes.
    let (command_tx, mut command_rx) = mpsc::channel::<EngineCommand>(32);
    // The server reports here once it has written the reply to a shutdown. Nothing listens, since the
    // request itself ends the serving, and `replies.finish` waits for the write.
    let (shutdown_tx, _) = mpsc::channel::<()>(1);
    let server = Server::bind(socket_path, &lock, command_tx, shutdown_tx).await?;
    let replies = server.replies();
    let server_handle = tokio::spawn(async move {
        if let Err(e) = server.run().await {
            tracing::error!(error = %e, "server error");
        }
    });

    // Boot attach loop. A failed member is recorded and the rest of the set is undisturbed.
    let mut shutdown_requested = false;
    for config_path in config_paths {
        if answer_queued_requests(&mut supervisor, &mut command_rx).await {
            shutdown_requested = true;
            break;
        }

        supervisor.boot_attach(config_path).await;
    }
    let (reload_tx, mut reload_rx) = mpsc::unbounded_channel::<ReloadDone>();

    if !shutdown_requested {
        tracing::info!(
            attached = supervisor.member_count(),
            "workspace boot attach loop complete"
        );

        // Cross-member token uniqueness. A collision between resolved tokens aborts startup. Stop
        // the children we just spawned first so the failed boot does not leak daemons. A collision
        // that involves a provisional token fails that member instead.
        if let Err(e) = supervisor.check_token_uniqueness() {
            supervisor.ask_members_to_stop().await;
            server_handle.abort();
            refuse_queued(&mut supervisor, &mut command_rx).await;
            supervisor.reap_members().await;
            replies.finish().await;
            return Err(e);
        }

        supervisor.fail_provisional_collisions();
        supervisor.booting = false;

        serve(
            &mut supervisor,
            &mut command_rx,
            &reload_tx,
            &mut reload_rx,
            signals.recv(),
        )
        .await;
    }

    supervisor.ask_members_to_stop().await;
    server_handle.abort();
    refuse_queued(&mut supervisor, &mut command_rx).await;
    reload_rx.close();
    while let Ok(done) = reload_rx.try_recv() {
        let refusal = ApiResponse::refused_shutting_down();
        let _ = done.response_tx.send(refusal);
    }

    supervisor.reap_members().await;
    replies.finish().await;

    tracing::info!("workspace shutdown complete");

    Ok(())
}

/// Record a member's failed environment refresh in the aggregate.
///
/// Every member's failure is kept in `member_refresh_errors`. The top-level field carries the
/// first one, tagged with its member, for clients that read only it. The member keeps running, so
/// its groups are not marked failed.
fn record_refresh_error(merged: &mut DaemonState, member: &str, error: LoadError) {
    if merged.env_refresh_error.is_none() {
        let mut tagged = error.clone();
        tagged.message = format!("member '{member}': {}", error.message);
        merged.env_refresh_error = Some(tagged);
    }

    merged.member_refresh_errors.push(MemberError {
        member: member.to_string(),
        error,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use zaz_daemon::{EpochMillis, Outcomes, ProcessState, ProcessStatus, RecordTarget};

    fn test_supervisor() -> Supervisor {
        Supervisor::new(PathBuf::from("/tmp/zaz-ws/.zaz/daemon.sock"), false)
    }

    fn member(token: &str, config: &str) -> Member {
        Member {
            config_path: PathBuf::from(config),
            socket_path: PathBuf::from(format!("/tmp/{}.sock", token)),
            handle: None,
            adopted: true,
            attached: true,
            token: token.to_string(),
            provisional: false,
            failure: None,
        }
    }

    fn provisional(token: &str, config: &str) -> Member {
        Member {
            provisional: true,
            ..member(token, config)
        }
    }

    #[test]
    fn resolve_token_prefers_explicit_name() {
        let token = resolve_token(Path::new("/repo/api/zaz.toml"), Some("frontend")).unwrap();
        assert_eq!(token, "frontend");
    }

    #[test]
    fn resolve_token_falls_back_to_basename() {
        let token = resolve_token(Path::new("/repo/api/zaz.toml"), None).unwrap();
        assert_eq!(token, "api");
    }

    #[test]
    fn resolve_token_rejects_empty_and_slashed_name() {
        assert!(resolve_token(Path::new("/repo/api/zaz.toml"), Some("")).is_err());
        assert!(resolve_token(Path::new("/repo/api/zaz.toml"), Some("a/b")).is_err());
    }

    #[test]
    fn basename_token_needs_a_directory_name() {
        assert_eq!(
            basename_token(Path::new("/repo/api/zaz.toml")),
            Some("api".to_string())
        );
        assert_eq!(basename_token(Path::new("zaz.toml")), None);
        assert_eq!(basename_token(Path::new("/zaz.toml")), None);
    }

    #[test]
    fn check_token_uniqueness_passes_for_distinct_tokens() {
        let mut sup = test_supervisor();
        sup.members.push(member("api", "/repo/api/zaz.toml"));
        sup.members.push(member("web", "/repo/web/zaz.toml"));
        assert!(sup.check_token_uniqueness().is_ok());
    }

    #[test]
    fn check_token_uniqueness_reports_collision_with_both_paths() {
        let mut sup = test_supervisor();
        sup.members.push(member("dup", "/repo/a/zaz.toml"));
        sup.members.push(member("dup", "/repo/b/zaz.toml"));
        let err = sup.check_token_uniqueness().unwrap_err().to_string();
        assert!(err.contains("dup"));
        assert!(err.contains("/repo/a/zaz.toml"));
        assert!(err.contains("/repo/b/zaz.toml"));
    }

    #[test]
    fn check_token_uniqueness_ignores_provisional_and_failed_members() {
        let mut sup = test_supervisor();
        sup.members.push(member("dup", "/repo/a/zaz.toml"));
        sup.members.push(provisional("dup", "/repo/b/zaz.toml"));
        assert!(sup.check_token_uniqueness().is_ok());
    }

    #[test]
    fn a_provisional_member_that_collides_with_a_resolved_one_fails() {
        let mut sup = test_supervisor();
        sup.members
            .push(provisional("api", "/repo/broken/api/zaz.toml"));
        sup.members.push(member("api", "/repo/api/zaz.toml"));

        sup.fail_provisional_collisions();

        let failed = sup.members[0].failure.as_ref().expect("provisional fails");
        assert_eq!(failed.code, "workspace_token_collision");
        assert!(failed.message.contains("/repo/broken/api/zaz.toml"));
        assert!(failed.message.contains("/repo/api/zaz.toml"));
        assert!(sup.members[1].failure.is_none());
    }

    #[test]
    fn between_two_provisional_members_the_later_one_fails() {
        let mut sup = test_supervisor();
        sup.members.push(provisional("dup", "/repo/a/dup/zaz.toml"));
        sup.members.push(provisional("dup", "/repo/b/dup/zaz.toml"));

        sup.fail_provisional_collisions();

        assert!(sup.members[0].failure.is_none());
        let failed = sup.members[1].failure.as_ref().expect("later member fails");
        assert!(failed.message.contains("/repo/b/dup/zaz.toml"));
        assert!(failed.message.contains("/repo/a/dup/zaz.toml"));
    }

    #[test]
    fn a_failed_member_is_excluded_from_token_routing() {
        let mut sup = test_supervisor();
        let mut failed = provisional("api", "/repo/broken/api/zaz.toml");
        failed.failure = Some(LoadError::new("workspace_token_collision", "taken"));
        sup.members.push(failed);
        sup.members.push(member("api", "/repo/api/zaz.toml"));

        let routed = sup
            .member_by_token("api")
            .expect("the healthy member routes");

        assert_eq!(routed.config_path, PathBuf::from("/repo/api/zaz.toml"));
    }

    #[tokio::test]
    async fn re_resolving_onto_a_resolved_token_fails_the_member() {
        let mut sup = test_supervisor();
        sup.members.push(member("api", "/repo/api/zaz.toml"));
        sup.members.push(member("api", "/repo/renamed/zaz.toml"));

        sup.settle_token(1).await;

        assert!(sup.members[0].failure.is_none());
        let failed = sup.members[1].failure.as_ref().expect("the newcomer fails");
        assert_eq!(failed.code, "workspace_token_collision");
    }

    #[tokio::test]
    async fn re_resolving_onto_a_provisional_token_fails_the_provisional_member() {
        let mut sup = test_supervisor();
        sup.members
            .push(provisional("api", "/repo/broken/api/zaz.toml"));
        sup.members.push(member("api", "/repo/renamed/zaz.toml"));

        sup.settle_token(1).await;

        assert!(sup.members[0].failure.is_some());
        assert!(sup.members[1].failure.is_none());
    }

    #[test]
    fn member_by_token_finds_and_misses() {
        let mut sup = test_supervisor();
        sup.members.push(member("api", "/repo/api/zaz.toml"));
        assert!(sup.member_by_token("api").is_some());
        assert!(sup.member_by_token("web").is_none());
    }

    #[test]
    fn combine_fanout_all_success() {
        let response = combine_fanout("config reloaded", 2, 2, Vec::new());
        match response {
            ApiResponse::Ok { message, .. } => {
                assert_eq!(
                    message.as_deref(),
                    Some("config reloaded across 2 project(s)")
                );
            }
            other => panic!("expected Ok, got {:?}", other),
        }
    }

    #[test]
    fn combine_fanout_partial_failure_is_error() {
        let response = combine_fanout(
            "restart initiated for all groups",
            1,
            2,
            vec!["web: boom".to_string()],
        );
        match response {
            ApiResponse::Error { message } => {
                assert!(message.contains("1/2 project(s) failed"));
                assert!(message.contains("web: boom"));
            }
            other => panic!("expected Error, got {:?}", other),
        }
    }

    #[test]
    fn combine_fanout_zero_members_is_error() {
        let response = combine_fanout("config reloaded", 0, 0, Vec::new());
        assert!(matches!(response, ApiResponse::Error { .. }));
    }

    #[test]
    fn same_config_matches_identical_and_rejects_distinct_paths() {
        // Non-existent paths fall back to literal comparison.
        assert!(same_config(
            Path::new("/repo/a/zaz.toml"),
            Path::new("/repo/a/zaz.toml")
        ));
        assert!(!same_config(
            Path::new("/repo/a/zaz.toml"),
            Path::new("/repo/b/zaz.toml")
        ));
    }

    #[test]
    fn same_config_canonicalizes_before_comparing() {
        let dir = std::env::temp_dir().join("zaz-supervisor-same-config-test");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("zaz.toml");
        std::fs::write(&file, "").unwrap();

        // A path with a redundant `.` component canonicalizes to the same file.
        let indirect = dir.join(".").join("zaz.toml");
        assert!(same_config(&file, &indirect));
        // A sibling that does not exist is not the same config.
        assert!(!same_config(&file, &dir.join("other.toml")));
    }

    #[test]
    fn child_output_log_is_deterministic_and_distinct() {
        let sup = test_supervisor();
        let a = sup.child_output_log(Path::new("/tmp/a.sock"));
        let b = sup.child_output_log(Path::new("/tmp/b.sock"));

        assert_eq!(a, sup.child_output_log(Path::new("/tmp/a.sock")));
        assert_ne!(a, b);
        assert_eq!(a.parent().unwrap(), Path::new("/tmp/zaz-ws/.zaz"));
        assert!(a
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("child-"));
    }

    #[tokio::test]
    async fn status_request_answers_running() {
        let sup = test_supervisor();
        let response = sup.handle_request(ApiRequest::Status).await;
        match response {
            ApiResponse::Status { state } => assert_eq!(state.status, DaemonStatus::Running),
            other => panic!("expected Status response, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn status_reports_starting_while_the_boot_attach_runs() {
        let mut sup = test_supervisor();
        sup.booting = true;

        let response = sup.handle_request(ApiRequest::Status).await;
        match response {
            ApiResponse::Status { state } => assert_eq!(state.status, DaemonStatus::Starting),
            other => panic!("expected Status response, got {:?}", other),
        }
    }

    /// Send `sup` a shutdown request, and return the stop budget it answers with.
    async fn ask_to_shut_down(sup: &mut Supervisor) -> Option<u64> {
        let (response_tx, response) = oneshot::channel();
        let command = EngineCommand {
            request: ApiRequest::Shutdown,
            response_tx,
        };
        assert!(sup.answer_command(command).await);

        match response.await.unwrap() {
            ApiResponse::Ok { stop_budget_ms, .. } => stop_budget_ms,
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    /// A process that stands for a spawned member daemon. Dropping its handle ends nothing, so the
    /// test reaps it.
    fn spawned_process(dir: &Path) -> LaunchHandle {
        let mut launcher = zaz_process::DaemonLauncher::new("/bin/sleep", dir.join("output.log"));
        launcher.args(["30"]);
        launcher.launch().unwrap()
    }

    /// A member daemon that answers each shutdown request with a budget of 60s, once `gate` lets it.
    /// Returns a count of the requests it has read.
    fn stopping_member<F, Fut>(socket: &Path, gate: F) -> Arc<AtomicUsize>
    where
        F: Fn() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        let asked = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&asked);
        let reply = serde_json::to_string(&ApiResponse::shutting_down(Duration::from_secs(60)))
            .unwrap()
            + "\n";

        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (read, mut write) = stream.into_split();
                let mut line = String::new();
                if BufReader::new(read).read_line(&mut line).await.is_ok() {
                    count.fetch_add(1, Ordering::SeqCst);
                    gate().await;
                    let _ = write.write_all(reply.as_bytes()).await;
                }
            }
        });

        asked
    }

    /// Kill the processes standing in for the members `sup` asked to stop.
    fn kill_stopping(sup: &mut Supervisor) {
        for (_, handle, _) in &mut sup.stopping.as_mut().unwrap().spawned {
            handle.kill().unwrap();
        }
    }

    /// An adopted member is left running, so there is nothing to wait for. Catches a supervisor
    /// that names no time then, or counts a member it does not stop.
    #[tokio::test]
    async fn a_shutdown_with_only_adopted_members_reports_no_wait() {
        let mut sup = test_supervisor();
        sup.members.push(member("api", "/repo/api/zaz.toml"));

        assert_eq!(ask_to_shut_down(&mut sup).await, Some(0));
    }

    /// A second request gets the time that is left, and the member is asked only once. Catches a
    /// later request that asks the members again, or answers as if nothing were being waited for.
    #[tokio::test]
    async fn a_second_shutdown_request_gets_the_time_left_without_asking_again() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("api.sock");
        let asked = stopping_member(&socket, || std::future::ready(()));

        let mut sup = test_supervisor();
        let mut api = member("api", "/repo/api/zaz.toml");
        api.socket_path = socket;
        api.adopted = false;
        api.handle = Some(spawned_process(temp.path()));
        sup.members.push(api);

        let first = ask_to_shut_down(&mut sup).await.unwrap();
        let second = ask_to_shut_down(&mut sup).await.unwrap();
        kill_stopping(&mut sup);

        assert!(first > 60_000 && first <= 65_000, "{first}");
        assert!(second > 60_000 && second <= first, "{second} after {first}");
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    /// Neither member answers until both have been asked. Catches members asked one after another,
    /// where each one that does not answer holds back the reply by another ask bound.
    #[tokio::test]
    async fn members_are_asked_to_stop_at_the_same_time() {
        let temp = tempfile::tempdir().unwrap();
        let both_asked = Arc::new(tokio::sync::Barrier::new(2));
        let mut sup = test_supervisor();

        for token in ["api", "web"] {
            let socket = temp.path().join(format!("{token}.sock"));
            let barrier = Arc::clone(&both_asked);
            stopping_member(&socket, move || {
                let barrier = Arc::clone(&barrier);
                async move {
                    barrier.wait().await;
                }
            });

            let mut spawned = member(token, "/repo/zaz.toml");
            spawned.socket_path = socket;
            spawned.adopted = false;
            spawned.handle = Some(spawned_process(temp.path()));
            sup.members.push(spawned);
        }

        ask_to_shut_down(&mut sup).await;

        // A member that was not answered in time is waited for less than its own 60s.
        let asked = &sup.stopping.as_ref().unwrap().spawned;
        let answered = asked
            .iter()
            .filter(|(_, _, stop)| stop.deadline() > Instant::now() + Duration::from_secs(60))
            .count();
        kill_stopping(&mut sup);

        assert_eq!(answered, 2);
    }

    /// A reload finishes while the member is being asked to stop. Catches a supervisor that goes on
    /// to settle it, which starts a daemon again for a member that was just told to stop. The member
    /// has no handle, so it is asked and nothing is waited for.
    #[tokio::test]
    async fn a_reload_that_finishes_after_a_shutdown_request_is_not_settled() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("api.sock");
        let (reload_tx, mut reload_rx) = mpsc::unbounded_channel::<ReloadDone>();
        let (reload_response_tx, _reload_response) = oneshot::channel();
        let done = Mutex::new(Some(ReloadDone {
            response_tx: reload_response_tx,
            outcomes: Vec::new(),
        }));
        let finished = reload_tx.clone();
        let asked = stopping_member(&socket, move || {
            if let Some(done) = done.lock().unwrap().take() {
                assert!(finished.send(done).is_ok());
            }
            std::future::ready(())
        });

        let mut sup = test_supervisor();
        let mut api = member("api", "/repo/api/zaz.toml");
        api.socket_path = socket;
        api.adopted = false;
        sup.members.push(api);

        let (command_tx, mut command_rx) = mpsc::channel(1);
        let (response_tx, response) = oneshot::channel();
        command_tx
            .send(EngineCommand {
                request: ApiRequest::Shutdown,
                response_tx,
            })
            .await
            .unwrap();

        tokio::time::timeout(
            Duration::from_secs(10),
            serve(
                &mut sup,
                &mut command_rx,
                &reload_tx,
                &mut reload_rx,
                std::future::pending(),
            ),
        )
        .await
        .expect("a shutdown request ends the serving");

        assert!(matches!(
            response.await.unwrap(),
            ApiResponse::Ok {
                stop_budget_ms: Some(0),
                ..
            }
        ));
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        assert!(reload_rx.try_recv().is_ok(), "the reload was settled");
    }

    #[tokio::test]
    async fn log_request_without_a_project_is_rejected() {
        let sup = test_supervisor();
        let response = sup
            .handle_request(ApiRequest::GetLogs {
                name: "*".to_string(),
                project: None,
                lines: None,
                offset: None,
                limit: None,
                search: None,
                exclude_silenced: None,
            })
            .await;
        match response {
            ApiResponse::Error { message } => assert!(message.contains("requires a project")),
            other => panic!("expected Error, got {:?}", other),
        }
    }

    /// The member gets the field the reader set, and the reply it sends keeps each line's mark.
    /// Catches a router that rebuilds the request without the field, or a reply that loses the
    /// mark on the way back.
    #[tokio::test]
    async fn a_log_read_forwards_the_silenced_filter_and_keeps_each_lines_mark() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("api.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let reply = serde_json::to_string(&ApiResponse::Logs {
            name: "*".to_string(),
            lines: vec![
                zaz_daemon::LogLine::process("t", "kept"),
                zaz_daemon::LogLine::process("t", "hidden").with_silenced(true),
            ],
            total_count: Some(2),
            has_more: Some(false),
            offset: Some(0),
        })
        .unwrap();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (read, mut write) = stream.into_split();
                let mut line = String::new();
                if BufReader::new(read).read_line(&mut line).await.is_ok() {
                    let _ = seen_tx.send(line);
                    let _ = write.write_all(format!("{reply}\n").as_bytes()).await;
                }
            }
        });

        let mut sup = test_supervisor();
        let mut api = member("api", "/repo/api/zaz.toml");
        api.socket_path = socket;
        sup.members.push(api);

        for (field, expected) in [(Some(true), Some(true)), (None, None)] {
            let response = sup
                .handle_request(ApiRequest::GetLogs {
                    name: "*".to_string(),
                    project: Some("api".to_string()),
                    lines: None,
                    offset: None,
                    limit: None,
                    search: None,
                    exclude_silenced: field,
                })
                .await;

            let sent: serde_json::Value =
                serde_json::from_str(&seen_rx.recv().await.unwrap()).unwrap();
            assert_eq!(
                sent.get("exclude_silenced").and_then(|v| v.as_bool()),
                expected
            );

            match response {
                ApiResponse::Logs { lines, .. } => {
                    let marks: Vec<bool> = lines.iter().map(|l| l.silenced).collect();
                    assert_eq!(marks, [false, true]);
                }
                other => panic!("expected Logs, got {other:?}"),
            }
        }

        server.abort();
    }

    #[tokio::test]
    async fn a_read_by_number_is_not_supported_in_workspace_mode_yet() {
        let mut sup = test_supervisor();
        sup.members.push(member("api", "/repo/api/zaz.toml"));

        for form in [
            zaz_daemon::NumberedForm::Follow,
            zaz_daemon::NumberedForm::Page,
        ] {
            let response = sup
                .handle_request(ApiRequest::GetLogsByNumber {
                    form,
                    name: "*".to_string(),
                    after: None,
                    before: None,
                    limit: 10,
                    exclude_silenced: None,
                })
                .await;
            match response {
                ApiResponse::Error { message } => {
                    assert_eq!(message, "not supported in workspace mode yet")
                }
                other => panic!("expected Error, got {:?}", other),
            }
        }
    }

    /// A client tells a supervisor from a single daemon by this exact reply. Every release has sent
    /// it, so its text must not change.
    #[tokio::test]
    async fn identify_is_answered_as_not_supported_booting_or_not() {
        let mut sup = test_supervisor();

        for booting in [true, false] {
            sup.booting = booting;
            let response = sup.handle_request(ApiRequest::Identify).await;

            match response {
                ApiResponse::Error { message } => {
                    assert_eq!(message, "not supported in workspace mode yet")
                }
                other => panic!("expected Error, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn env_request_needs_a_known_project() {
        let mut sup = test_supervisor();
        sup.members.push(member("api", "/repo/api/zaz.toml"));

        for project in [None, Some(String::new())] {
            let response = sup.handle_request(ApiRequest::GetEnv { project }).await;
            match response {
                ApiResponse::Error { message } => assert!(message.contains("requires a project")),
                other => panic!("expected Error, got {:?}", other),
            }
        }

        let unknown = sup
            .handle_request(ApiRequest::GetEnv {
                project: Some("nope".to_string()),
            })
            .await;
        match unknown {
            ApiResponse::Error { message } => assert!(message.contains("unknown project 'nope'")),
            other => panic!("expected Error, got {:?}", other),
        }

        let unreachable = sup
            .handle_request(ApiRequest::GetEnv {
                project: Some("api".to_string()),
            })
            .await;
        match unreachable {
            ApiResponse::Error { message } => assert!(message.starts_with("project 'api': ")),
            other => panic!("expected Error, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn restart_group_rejects_malformed_and_unknown() {
        let mut sup = test_supervisor();
        sup.members.push(member("api", "/repo/api/zaz.toml"));

        let malformed = sup
            .handle_request(ApiRequest::RestartGroup {
                name: "bareword".to_string(),
                project: None,
            })
            .await;
        match malformed {
            ApiResponse::Error { message } => assert!(message.contains("malformed qualified name")),
            other => panic!("expected Error, got {:?}", other),
        }

        let unknown = sup
            .handle_request(ApiRequest::RestartGroup {
                name: "nope/g".to_string(),
                project: None,
            })
            .await;
        match unknown {
            ApiResponse::Error { message } => assert!(message.contains("unknown project 'nope'")),
            other => panic!("expected Error, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn aggregate_status_marks_unreachable_members_failed() {
        let mut sup = test_supervisor();
        // Members whose sockets are not bound: each fans out to nothing and
        // surfaces as a Failed marker named after its token.
        sup.members
            .push(member("api", "/tmp/zaz-agg-test/api/zaz.toml"));
        sup.members
            .push(member("web", "/tmp/zaz-agg-test/web/zaz.toml"));

        let response = sup.handle_request(ApiRequest::Status).await;
        match response {
            ApiResponse::Status { state } => {
                assert_eq!(state.status, DaemonStatus::Running);
                assert_eq!(state.groups.len(), 2);
                for token in ["api", "web"] {
                    let group = state.groups.get(token).expect("marker for token");
                    assert_eq!(group.name, token);
                    assert_eq!(group.status, GroupStatus::Failed);
                    assert!(group.tasks.is_empty() && group.services.is_empty());
                }
                assert_eq!(state.member_errors.len(), 2);
                assert_eq!(state.member_errors[0].error.code, "member_unreachable");
            }
            other => panic!("expected Status, got {:?}", other),
        }
    }

    /// Binds a member socket that answers every request line with `reply`, one JSON line each.
    fn answering_member(
        dir: &Path,
        token: &str,
        reply: String,
    ) -> (Member, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let socket = dir.join(format!("{token}.sock"));
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let reply = reply.clone();
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut line = String::new();
                    if BufReader::new(read).read_line(&mut line).await.is_ok() {
                        let _ = write.write_all(format!("{reply}\n").as_bytes()).await;
                    }
                });
            }
        });

        let mut answering = member(token, &format!("/repo/{token}/zaz.toml"));
        answering.socket_path = socket;

        (answering, task)
    }

    fn status_reply(state: &DaemonState) -> String {
        serde_json::to_string(&ApiResponse::Status {
            state: state.clone(),
        })
        .unwrap()
    }

    fn timed_group(name: &str) -> GroupState {
        GroupState {
            name: name.to_string(),
            status: GroupStatus::Ready,
            tasks: vec![ProcessState {
                name: "test".to_string(),
                status: ProcessStatus::Success,
                exit_code: Some(0),
                duration_ms: Some(120),
                last_started_at: Some(EpochMillis::from_millis(1_000)),
                last_finished_at: Some(EpochMillis::from_millis(2_000)),
                last_finish_carried: true,
                restart_owed: Some("waits for 'db'".to_string()),
                ..Default::default()
            }],
            services: Vec::new(),
        }
    }

    #[tokio::test]
    async fn aggregate_status_passes_each_members_process_times_through_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let mut reply = DaemonState {
            status: DaemonStatus::Running,
            daemon_started_at: Some(EpochMillis::from_millis(500)),
            ..Default::default()
        };
        reply.groups.insert("g".to_string(), timed_group("g"));

        let (api, task) = answering_member(temp.path(), "api", status_reply(&reply));
        let mut sup = test_supervisor();
        sup.members.push(api);

        let response = sup.handle_request(ApiRequest::Status).await;
        task.abort();

        let ApiResponse::Status { state } = response else {
            panic!("expected Status");
        };
        let process = &state.groups["api/g"].tasks[0];
        assert_eq!(
            process.last_started_at,
            Some(EpochMillis::from_millis(1_000))
        );
        assert_eq!(
            process.last_finished_at,
            Some(EpochMillis::from_millis(2_000))
        );
        assert!(process.last_finish_carried);
        assert_eq!(process.duration_ms, Some(120));
        assert_eq!(process.restart_owed.as_deref(), Some("waits for 'db'"));

        assert_eq!(state.daemon_started_at, None);
        let json = serde_json::to_value(&state).unwrap();
        assert!(json.get("now").is_none());
    }

    #[tokio::test]
    async fn aggregate_status_lists_every_member_with_its_daemon_version_and_start() {
        let temp = tempfile::tempdir().unwrap();

        let mut healthy = DaemonState {
            status: DaemonStatus::Running,
            daemon_version: Some("1.2.3".to_string()),
            daemon_started_at: Some(EpochMillis::from_millis(111)),
            ..Default::default()
        };
        healthy.set_watched_file_count(Some(12));
        let (healthy, t1) = answering_member(temp.path(), "healthy", status_reply(&healthy));

        // An older member sends state with no time fields, and a count that is not to be believed.
        let old = r#"{"type":"status","state":{"status":"running","groups":{},"watched_files":7,"last_change":null}}"#;
        let (old, t2) = answering_member(temp.path(), "old", old.to_string());

        let broken = DaemonState {
            status: DaemonStatus::Starting,
            daemon_version: Some("1.2.4".to_string()),
            daemon_started_at: Some(EpochMillis::from_millis(333)),
            load_error: Some(LoadError::new("config_invalid", "bad config")),
            ..Default::default()
        };
        let (broken, t3) = answering_member(temp.path(), "broken", status_reply(&broken));

        let gone = member("gone", "/repo/gone/zaz.toml");

        let mut collided = provisional("dup", "/repo/dup/zaz.toml");
        collided.failure = Some(collision_error(
            "dup",
            Path::new("/repo/dup/zaz.toml"),
            Path::new("/repo/healthy/zaz.toml"),
        ));

        let mut sup = test_supervisor();
        sup.members.extend([healthy, old, broken, gone, collided]);

        let response = sup.handle_request(ApiRequest::Status).await;
        for task in [t1, t2, t3] {
            task.abort();
        }

        let ApiResponse::Status { state } = response else {
            panic!("expected Status");
        };

        let listed: Vec<_> = state
            .members
            .iter()
            .map(|m| {
                (
                    m.member.as_str(),
                    m.daemon_version.as_deref(),
                    m.daemon_started_at.map(EpochMillis::as_millis),
                    m.watched_file_count,
                )
            })
            .collect();
        assert_eq!(
            listed,
            [
                ("healthy", Some("1.2.3"), Some(111), Some(12)),
                ("old", None, None, None),
                ("broken", Some("1.2.4"), Some(333), None),
                ("gone", None, None, None),
                ("/repo/dup/zaz.toml", None, None, None),
            ]
        );
        assert_eq!(
            state.daemon_version.as_deref(),
            Some(env!("CARGO_PKG_VERSION")),
            "the supervisor reports its own version"
        );
        assert_eq!(state.watched_file_count, None);
        assert_eq!(state.watched_files_for_older_clients, 0);

        for error in &state.member_errors {
            assert!(
                state.members.iter().any(|m| m.member == error.member),
                "{} has an error and no member record",
                error.member
            );
        }
        assert_eq!(state.daemon_started_at, None);
    }

    /// A member's reply with a finished count.
    fn counting_reply(count: usize) -> String {
        let mut state = DaemonState {
            status: DaemonStatus::Running,
            ..Default::default()
        };
        state.set_watched_file_count(Some(count));

        status_reply(&state)
    }

    /// Catches a workspace that hides a member whose saves go unnoticed.
    #[tokio::test]
    async fn aggregate_status_passes_on_the_watches_of_each_member() {
        let temp = tempfile::tempdir().unwrap();
        let pending = vec![zaz_daemon::PendingWatch {
            dir: "/run/a".to_string(),
            since: EpochMillis::from_millis(5),
            is_ending: false,
        }];
        let error = Box::new(LoadError::new("watch_stopped", "it stopped"));
        let affected = status_reply(&DaemonState {
            status: DaemonStatus::Running,
            pending_watches: pending.clone(),
            watch_error: Some(error.clone()),
            ..Default::default()
        });
        let (affected, t1) = answering_member(temp.path(), "api", affected);
        let (healthy, t2) = answering_member(temp.path(), "web", counting_reply(1));
        let mut sup = test_supervisor();
        sup.members.extend([affected, healthy]);

        let state = aggregated(&sup).await;
        for task in [t1, t2] {
            task.abort();
        }

        assert_eq!(state.status, DaemonStatus::Running);
        assert_eq!(state.members[0].pending_watches, pending);
        assert_eq!(state.members[0].watch_error, Some(error));
        assert!(state.members[1].pending_watches.is_empty());
        assert_eq!(state.members[1].watch_error, None);
    }

    async fn aggregated(sup: &Supervisor) -> DaemonState {
        let response = sup.handle_request(ApiRequest::Status).await;
        let ApiResponse::Status { state } = response else {
            panic!("expected Status");
        };

        state
    }

    #[tokio::test]
    async fn aggregate_status_adds_up_its_members_counts() {
        let temp = tempfile::tempdir().unwrap();
        let mut sup = test_supervisor();
        let mut tasks = Vec::new();
        for (token, count) in [("a", 12), ("b", 0), ("c", 5)] {
            let (answering, task) = answering_member(temp.path(), token, counting_reply(count));
            sup.members.push(answering);
            tasks.push(task);
        }

        let state = aggregated(&sup).await;
        for task in tasks {
            task.abort();
        }

        assert_eq!(state.watched_file_count, Some(17));
        assert_eq!(state.watched_files_for_older_clients, 17);
    }

    /// Catches a total that leaves one unknown member out. Each kind of unknown member is paired
    /// with a known one, so no other member can hide it.
    #[tokio::test]
    async fn one_unknown_member_makes_the_total_unknown() {
        let temp = tempfile::tempdir().unwrap();
        let (known, known_task) = answering_member(temp.path(), "known", counting_reply(3));

        let uncounted = status_reply(&DaemonState::default());
        let older = r#"{"type":"status","state":{"status":"running","groups":{},"watched_files":7,"last_change":null}}"#;
        let (uncounted, t1) = answering_member(temp.path(), "uncounted", uncounted);
        let (older, t2) = answering_member(temp.path(), "older", older.to_string());
        let (odd, t3) = answering_member(temp.path(), "odd", "{}".to_string());
        let mut collided = provisional("dup", "/repo/dup/zaz.toml");
        collided.failure = Some(LoadError::new("workspace_token_collision", "taken"));
        let unknown = [
            uncounted,
            older,
            odd,
            member("gone", "/repo/gone/zaz.toml"),
            collided,
        ];

        let mut sup = test_supervisor();
        sup.members.push(known);
        for other in unknown {
            let token = other.token.clone();
            sup.members.push(other);

            let state = aggregated(&sup).await;
            assert_eq!(state.watched_file_count, None, "{token}");
            assert_eq!(state.watched_files_for_older_clients, 0, "{token}");
            assert_eq!(state.members[0].watched_file_count, Some(3), "{token}");
            assert_eq!(state.members[1].watched_file_count, None, "{token}");

            sup.members.pop();
        }

        for task in [known_task, t1, t2, t3] {
            task.abort();
        }
    }

    /// The members listed during the boot attach are only those attached so far, so their sum is
    /// not the workspace's count.
    #[tokio::test]
    async fn aggregate_count_is_unknown_while_members_attach() {
        let temp = tempfile::tempdir().unwrap();
        let (known, task) = answering_member(temp.path(), "known", counting_reply(3));
        let mut sup = test_supervisor();
        sup.members.push(known);

        sup.booting = true;
        let state = aggregated(&sup).await;
        assert_eq!(state.watched_file_count, None);
        assert_eq!(state.members[0].watched_file_count, Some(3));

        sup.booting = false;
        let state = aggregated(&sup).await;
        task.abort();
        assert_eq!(state.watched_file_count, Some(3));
    }

    #[tokio::test]
    async fn one_stuck_member_does_not_stall_the_aggregate() {
        let temp = tempfile::tempdir().unwrap();
        let mut sup = test_supervisor();

        // Two sockets that accept and never answer. Asked one at a time they would take twice
        // the bound.
        let mut held = Vec::new();
        for token in ["slow-a", "slow-b"] {
            let socket = temp.path().join(format!("{token}.sock"));
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            held.push(tokio::spawn(async move {
                let mut streams = Vec::new();
                while let Ok((stream, _)) = listener.accept().await {
                    streams.push(stream);
                }
            }));

            let mut stuck = member(token, &format!("/repo/{token}/zaz.toml"));
            stuck.socket_path = socket;
            sup.members.push(stuck);
        }

        let begun = std::time::Instant::now();
        let response = sup.handle_request(ApiRequest::Status).await;
        let took = begun.elapsed();

        let ApiResponse::Status { state } = response else {
            panic!("expected Status");
        };
        assert!(took < Duration::from_millis(4500), "{took:?}");
        assert_eq!(state.member_errors.len(), 2);
        assert_eq!(state.member_errors[0].error.code, "member_unreachable");
        assert!(state.member_errors[0]
            .error
            .message
            .contains("did not answer"));

        for task in held {
            task.abort();
        }
    }

    #[tokio::test]
    async fn aggregate_status_shows_a_failed_member_under_its_config_path() {
        let mut sup = test_supervisor();
        let mut failed = provisional("api", "/repo/broken/api/zaz.toml");
        failed.failure = Some(collision_error(
            "api",
            Path::new("/repo/broken/api/zaz.toml"),
            Path::new("/repo/api/zaz.toml"),
        ));
        sup.members.push(failed);
        sup.members.push(Member::failed_to_attach(
            PathBuf::from("/repo/missing/zaz.toml"),
            PathBuf::from("/tmp/missing.sock"),
            &anyhow::anyhow!("config file not found: /repo/missing/zaz.toml"),
        ));

        let response = sup.handle_request(ApiRequest::Status).await;
        let ApiResponse::Status { state } = response else {
            panic!("expected Status");
        };

        assert_eq!(state.status, DaemonStatus::Running);
        assert!(!state.groups.contains_key("api"));
        assert_eq!(
            state.groups["/repo/broken/api/zaz.toml"].status,
            GroupStatus::Failed
        );
        assert_eq!(state.member_errors.len(), 2);
        assert_eq!(state.member_errors[0].member, "/repo/broken/api/zaz.toml");
        assert_eq!(
            state.member_errors[0].error.code,
            "workspace_token_collision"
        );
        assert_eq!(state.member_errors[1].error.code, "workspace_attach_failed");
    }

    #[test]
    fn every_members_refresh_failure_reaches_the_aggregate() {
        let mut merged = DaemonState::default();

        record_refresh_error(
            &mut merged,
            "api",
            LoadError::new("env_command_failed", "api broke"),
        );
        record_refresh_error(
            &mut merged,
            "web",
            LoadError::new("env_file_missing", "web broke"),
        );

        let top = merged
            .env_refresh_error
            .expect("the first failure is kept at the top");
        assert_eq!(top.code, "env_command_failed");
        assert_eq!(top.message, "member 'api': api broke");

        let members: Vec<_> = merged
            .member_refresh_errors
            .iter()
            .map(|m| (m.member.as_str(), m.error.code.as_str()))
            .collect();
        assert_eq!(
            members,
            [("api", "env_command_failed"), ("web", "env_file_missing")]
        );
        assert!(merged.groups.is_empty());
    }

    fn records_request(project: Option<&str>, group: &str) -> ApiRequest {
        ApiRequest::GetRecords {
            kind: RecordTarget::Group,
            group: group.to_string(),
            name: None,
            project: project.map(str::to_string),
            limit: None,
            before: None,
            outcomes: None,
        }
    }

    /// Ask `sup` for records, and return the channel its answer arrives on.
    async fn ask_records(sup: &mut Supervisor, project: &str) -> oneshot::Receiver<ApiResponse> {
        let (response_tx, response) = oneshot::channel();
        let command = EngineCommand {
            request: records_request(Some(project), "g"),
            response_tx,
        };
        assert!(!sup.answer_command(command).await);

        response
    }

    #[test]
    fn a_records_read_is_routed_by_its_project_or_says_which_it_could_name() {
        let mut sup = test_supervisor();
        let route = |sup: &Supervisor, project: Option<&str>, group: &str| {
            sup.route_records(project.map(str::to_string), group.to_string())
        };
        let routed = |project: &str, group: &str| {
            Ok((
                project.to_string(),
                PathBuf::from(format!("/tmp/{project}.sock")),
                group.to_string(),
            ))
        };

        assert_eq!(
            route(&sup, Some("api"), "g"),
            Err("unknown project 'api'; no project is attached".to_string())
        );

        sup.members.push(member("api", "/repo/api/zaz.toml"));
        sup.members.push(member("web", "/repo/web/zaz.toml"));
        assert_eq!(route(&sup, Some("web"), "g"), routed("web", "g"));
        assert_eq!(route(&sup, None, "api/g"), routed("api", "g"));
        // With a project, the group is taken as written.
        assert_eq!(route(&sup, Some("api"), "a/b"), routed("api", "a/b"));

        for (project, group) in [(None, "g"), (None, "/g"), (Some("db"), "g")] {
            let message = route(&sup, project, group).unwrap_err();
            assert!(message.contains("projects: api, web"), "{message}");
        }
        assert!(route(&sup, None, "g")
            .unwrap_err()
            .contains("requires a project"));

        sup.booting = true;
        assert!(route(&sup, Some("db"), "g")
            .unwrap_err()
            .contains("still starting"));
    }

    /// The member accepts and never replies. Catches the relay being awaited on the supervisor's
    /// loop, where every other request would wait behind it.
    #[tokio::test]
    async fn a_member_that_never_answers_a_records_read_holds_no_other_request() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("stuck.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let _held = tokio::spawn(async move {
            let mut streams = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                streams.push(stream);
            }
        });
        let mut sup = test_supervisor();
        let mut stuck = member("stuck", "/repo/stuck/zaz.toml");
        stuck.socket_path = socket;
        sup.members.push(stuck);

        let mut response =
            tokio::time::timeout(Duration::from_secs(5), ask_records(&mut sup, "stuck"))
                .await
                .expect("the loop should not wait for the member");

        assert!(response.try_recv().is_err());
    }

    /// Catches a relay that waits for good, keeping its task and its socket.
    #[tokio::test]
    async fn a_relay_to_a_silent_member_gives_up_and_closes_its_connection() {
        use tokio::io::AsyncReadExt;

        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("silent.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let member_side = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut received = Vec::new();
            // Returns once the supervisor hangs up.
            stream.read_to_end(&mut received).await.unwrap();
        });
        let mut sup = test_supervisor();
        sup.records_bound = Duration::from_millis(100);
        let mut silent = member("silent", "/repo/silent/zaz.toml");
        silent.socket_path = socket;
        sup.members.push(silent);

        let response = tokio::time::timeout(
            Duration::from_secs(5),
            ask_records(&mut sup, "silent").await,
        )
        .await
        .expect("the relay should give up")
        .unwrap();

        let ApiResponse::Error { message } = response else {
            panic!("expected an error");
        };
        assert!(message.starts_with("project 'silent': "), "{message}");
        assert!(message.contains("did not answer"), "{message}");
        tokio::time::timeout(Duration::from_secs(5), member_side)
            .await
            .expect("the connection should be closed")
            .unwrap();
    }

    /// Catches a relay that drops part of what was asked for.
    #[tokio::test]
    async fn a_relayed_records_read_forwards_what_was_asked_for() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("member.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let received = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(stream).read_line(&mut line).await.unwrap();
            serde_json::from_str::<ApiRequest>(&line).unwrap()
        });
        let mut sup = test_supervisor();
        let mut recording = member("api", "/repo/api/zaz.toml");
        recording.socket_path = socket;
        sup.members.push(recording);

        let (response_tx, _response) = oneshot::channel();
        let request = ApiRequest::GetRecords {
            kind: RecordTarget::Task,
            group: "api/g".to_string(),
            name: Some("t".to_string()),
            project: None,
            limit: Some(3),
            before: Some(42),
            outcomes: Some(Outcomes::All),
        };
        sup.answer_command(EngineCommand {
            request,
            response_tx,
        })
        .await;

        let forwarded = tokio::time::timeout(Duration::from_secs(5), received)
            .await
            .expect("the member should be asked")
            .unwrap();
        let ApiRequest::GetRecords {
            group,
            name,
            project,
            limit,
            before,
            outcomes,
            ..
        } = forwarded
        else {
            panic!("expected a records request, got {forwarded:?}");
        };
        assert_eq!((group.as_str(), name.as_deref()), ("g", Some("t")));
        assert_eq!(project, None);
        assert_eq!(
            (limit, before, outcomes),
            (Some(3), Some(42), Some(Outcomes::All))
        );
    }

    #[tokio::test]
    async fn a_relayed_records_read_names_the_project_that_answered_or_failed() {
        let temp = tempfile::tempdir().unwrap();
        let mut sup = test_supervisor();
        let records = concat!(
            r#"{"type":"records","report":{"kind":"group","group":"g","dropped":0,"#,
            r#""waiting":0,"records":[],"figures":[]}}"#,
        );
        let older = concat!(
            r#"{"type":"error","message":"#,
            r#""invalid request: unknown variant `get_records`, expected `status`"}"#,
        );
        let mut tasks = Vec::new();
        for (token, reply) in [("new", records), ("old", older)] {
            let (answering, task) = answering_member(temp.path(), token, reply.to_string());
            sup.members.push(answering);
            tasks.push(task);
        }

        match ask_records(&mut sup, "new").await.await.unwrap() {
            ApiResponse::Records { report } => assert_eq!(report.project.as_deref(), Some("new")),
            other => panic!("expected records, got {other:?}"),
        }
        match ask_records(&mut sup, "old").await.await.unwrap() {
            ApiResponse::Error { message } => {
                assert!(message.starts_with("project 'old': "), "{message}");
                assert!(
                    zaz_daemon::is_unknown_request_error(&message, "get_records"),
                    "{message}"
                );
            }
            other => panic!("expected an error, got {other:?}"),
        }
    }
}
