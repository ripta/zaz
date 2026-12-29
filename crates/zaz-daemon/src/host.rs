//! What the daemon's event loop owns: a typed unloaded-or-loaded state, and the reload queue.
//!
//! The daemon binds its socket knowing only its config path. Loading and evaluating the config
//! runs on a separate thread, so the loop keeps answering requests however long a source takes.
//! A config that fails to load leaves the host unloaded, with the failure recorded, rather than
//! half-built. Recovery runs the whole engine constructor on a fresh load.
//!
//! At most one load is in flight and at most one is pending. A reload that arrives while one is
//! in flight joins the pending run. Each waiter gets the result of the run it joined, and runs
//! apply in the order they started. Nothing is cancelled except by shutdown.
//!
//! A change to a watched source asks for a partial run, which reads the sources and never
//! `zaz.toml`. Partial requests that join one pending run union their changed paths. A reload that
//! joins it widens it to a full run. The host keeps the evaluation nodes between runs, so a
//! partial run reuses whatever the change leaves clean.
//!
//! The first load also starts the file watches on that thread, and stays in flight until they are
//! live. A reload is applied at once, and is answered once the watches it asked for are live. The
//! engine keeps running meanwhile, and restarts are refused as busy.
//!
//! A run that outlasts its deadline is abandoned. The thread stuck in a read cannot be killed, so
//! it is left behind and its result is dropped. The run fails with its own error, and the pending
//! run, if there is one, starts.

use crate::api::{ApiRequest, ApiResponse, EngineCommand};
use crate::detached;
use crate::engine::{answer_log_request, BusySnapshot, Engine, Watching};
use crate::env_report::EnvReport;
use crate::evaluate::{self, EvalCache, Prepared, Scope};
use crate::log_store::SharedLogStore;
use crate::records::{self, Definition, Recorder, RecordsQuery};
use crate::state::{DaemonState, DaemonStatus, LoadError};
use crate::time::{system_clock, EpochMillis, SharedClock};
use crate::DaemonError;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use zaz_config::{Config, LogFormat};
use zaz_process::{CancelHandle, TERMINATE_GRACE};
use zaz_watch::WatchTicket;

type Waiter = oneshot::Sender<ApiResponse>;

/// How long a shutdown waits for a command that an abandoned load was running.
const ABANDONED_WAIT: Duration = Duration::from_secs(TERMINATE_GRACE.as_secs() + 1);

enum Slot {
    /// No engine is built. `error` is why the first load failed, once one has.
    Unloaded {
        error: Option<LoadError>,
    },

    Loaded(Box<Engine>),
}

struct InFlight {
    id: u64,
    scope: Scope,

    /// Whether a watched source change started this run or joined it. A failed full run that
    /// absorbed one still records the failure as a refresh error, since nothing else would.
    from_watcher: bool,

    /// The nodes of a full run. They replace the kept ones when the run succeeds.
    fresh: Option<Arc<Mutex<EvalCache>>>,
    waiters: Vec<Waiter>,
    cancel: CancelHandle,
}

struct Pending {
    scope: Scope,
    from_watcher: bool,
    waiters: Vec<Waiter>,
}

/// An applied reload whose file watches are not live yet.
struct AwaitedWatches {
    ticket: WatchTicket,
    waiters: Vec<Waiter>,
    response: ApiResponse,
}

/// The result of one load and evaluation, on its way back to the event loop.
pub struct RunOutcome {
    id: u64,

    /// An error here means the evaluation thread panicked or never started.
    result: Result<Prepared, DaemonError>,

    /// The file watches of a first load that succeeded, already live.
    watching: Option<Watching>,
}

/// The daemon's event-loop state.
pub struct DaemonHost {
    config_path: PathBuf,
    verbose_output: bool,
    log_format: LogFormat,
    slot: Slot,
    in_flight: Option<InFlight>,
    pending: Option<Pending>,

    /// The reloads to answer once their watches are live, oldest first.
    awaited_watches: Vec<AwaitedWatches>,
    next_run: u64,
    outcomes_tx: mpsc::UnboundedSender<RunOutcome>,
    read_deadline: Duration,
    shutting_down: bool,
    abandoned: Vec<CancelHandle>,

    /// What the last evaluation of the running config left behind, for the next partial run.
    cache: Arc<Mutex<EvalCache>>,
    refresh_tx: mpsc::UnboundedSender<BTreeSet<PathBuf>>,
    refresh_rx: mpsc::UnboundedReceiver<BTreeSet<PathBuf>>,

    /// When the daemon process started, stamped once when the host was made. Every answer
    /// reports it, whether or not an engine is built yet.
    started_at: EpochMillis,

    /// The clock the engine is built with.
    clock: SharedClock,

    /// Where the engine mirrors the record of the process groups it spawns.
    run_record: Option<PathBuf>,

    /// Where the record of each run goes. The default keeps none.
    recorder: Recorder,
}

impl DaemonHost {
    /// Create a host for the config at `config_path`.
    ///
    /// `log_format` is the format the caller's own log lines use, and echoed output follows it.
    ///
    /// Nothing is read. The returned receiver yields each run's outcome, and the event loop passes
    /// every one to [`DaemonHost::finish_run`]. Call [`DaemonHost::begin_first_load`] once the
    /// socket is bound.
    pub fn new(
        config_path: &Path,
        verbose_output: bool,
        log_format: LogFormat,
    ) -> Result<(Self, mpsc::UnboundedReceiver<RunOutcome>), DaemonError> {
        Self::with_clock(config_path, verbose_output, log_format, system_clock())
    }

    /// Create a host that reads its time from `clock`, so a test can fix the daemon start.
    pub(crate) fn with_clock(
        config_path: &Path,
        verbose_output: bool,
        log_format: LogFormat,
        clock: SharedClock,
    ) -> Result<(Self, mpsc::UnboundedReceiver<RunOutcome>), DaemonError> {
        let config_path =
            zaz_config::absolute_config_path(config_path).map_err(DaemonError::Config)?;
        let (outcomes_tx, outcomes_rx) = mpsc::unbounded_channel();
        let (refresh_tx, refresh_rx) = mpsc::unbounded_channel();

        let host = Self {
            config_path,
            verbose_output,
            log_format,
            slot: Slot::Unloaded { error: None },
            in_flight: None,
            pending: None,
            awaited_watches: Vec::new(),
            next_run: 0,
            outcomes_tx,
            read_deadline: evaluate::ENV_FILE_READ_DEADLINE,
            shutting_down: false,
            abandoned: Vec::new(),
            cache: Arc::default(),
            refresh_tx,
            refresh_rx,
            started_at: clock.now(),
            clock,
            run_record: None,
            recorder: Recorder::default(),
        };

        Ok((host, outcomes_rx))
    }

    /// Shorten the per-read deadline so a test does not wait out the real one.
    #[cfg(test)]
    fn with_read_deadline(mut self, deadline: Duration) -> Self {
        self.read_deadline = deadline;
        self
    }

    /// Keep a record of this run's process groups at `path`, once the engine is built.
    ///
    /// The record is removed by a shutdown that leaves nothing running. One that is still there
    /// at the next start says this run was killed, crashed, or left something behind.
    pub fn record_run_at(&mut self, path: PathBuf) {
        self.run_record = Some(path);
    }

    /// Keep a record of each run of the engines this host loads. The host writes out what is left
    /// when it shuts down.
    pub fn record_runs(&mut self, recorder: Recorder) {
        self.recorder = recorder;
    }

    /// Start the first load. The first load is the first run, so a reload that arrives before it
    /// finishes joins the pending run.
    pub fn begin_first_load(&mut self) {
        tracing::info!(config = %self.config_path.display(), "loading configuration");
        self.request_run(Scope::Full, None);
    }

    /// Whether the config loaded and the engine is built.
    pub fn is_loaded(&self) -> bool {
        matches!(self.slot, Slot::Loaded(_))
    }

    /// The state a status request reports.
    pub fn state(&mut self) -> DaemonState {
        match &mut self.slot {
            Slot::Loaded(engine) => engine.status_snapshot(),
            Slot::Unloaded { error } => DaemonState {
                status: DaemonStatus::Starting,
                load_error: error.clone(),
                daemon_version: Some(crate::VERSION.to_string()),
                daemon_started_at: Some(self.started_at),
                ..Default::default()
            },
        }
    }

    /// Answer one API request.
    ///
    /// A reload is answered when its run finishes and its file watches are live, and a read of run
    /// records when its query does.
    /// Everything else is answered at once.
    pub async fn handle_command(&mut self, command: EngineCommand) {
        let EngineCommand {
            request,
            response_tx,
        } = command;

        match request {
            ApiRequest::ReloadConfig => self.request_reload(response_tx),
            ApiRequest::Shutdown => {
                let response = self.begin_shutdown(self.engine_stop_budget());
                let _ = response_tx.send(response);
            }
            request @ ApiRequest::GetRecords { .. } => {
                let config = match &self.slot {
                    Slot::Loaded(engine) => Some(engine.config()),
                    Slot::Unloaded { .. } => None,
                };
                self.begin_records(request, config, response_tx);
            }
            ApiRequest::RestartGroup { .. }
            | ApiRequest::RestartProcess { .. }
            | ApiRequest::RestartAll
                if !self.awaited_watches.is_empty() =>
            {
                let _ = response_tx.send(ApiResponse::error(
                    "daemon busy [daemon_busy]: it is still setting up the file watches of a reload",
                ));
            }
            other => {
                let response = self.answer(other).await;
                let _ = response_tx.send(response);
            }
        }
    }

    /// Read run records on a thread of their own, and answer from there.
    ///
    /// The host answers this and never the engine, so it works with no config loaded, and while
    /// the engine is busy. `config` is what the daemon runs, when it has loaded one.
    fn begin_records(&self, request: ApiRequest, config: Option<&Config>, response_tx: Waiter) {
        let ApiRequest::GetRecords {
            kind,
            group,
            name,
            project: _,
            limit,
            before,
            outcomes,
        } = request
        else {
            return;
        };

        let query = match RecordsQuery::new(kind, group, name, limit, before, outcomes) {
            Ok(query) => query,
            Err(message) => {
                let _ = response_tx.send(ApiResponse::error(message));
                return;
            }
        };
        let definition = config.map_or(Definition::NotLoaded, |config| {
            Definition::of(config, query.target, &query.group, query.name.as_deref())
        });
        let reader = self.recorder.reader();

        detached::run(
            "zaz-records-read",
            move || records::answer(&query, reader, &definition),
            move |result| {
                let response = result.unwrap_or_else(|e| {
                    ApiResponse::error(format!(
                        "cannot read the run records [records_unreadable]: the query failed: {e:?}"
                    ))
                });
                let _ = response_tx.send(response);
            },
        );
    }

    /// Apply the outcome of a run, then start the pending run if there is one.
    ///
    /// An outcome that arrives after shutdown, or from a run that is no longer in flight, is
    /// discarded.
    ///
    /// An apply can take as long as the stops it waits on. Start delays and cleanup hooks do not
    /// count, since the services they hold start from the tick. The loop's own `commands` keep
    /// being answered meanwhile, from the state as it stood when the apply began, so a launcher
    /// never sees silence from a daemon that is working.
    pub async fn finish_run(
        &mut self,
        outcome: RunOutcome,
        commands: &mut mpsc::Receiver<EngineCommand>,
    ) {
        if self.shutting_down {
            tracing::debug!("discarding a load that finished after shutdown");
            return;
        }

        // The run stays in flight while it is applied, so a reload that arrives meanwhile joins
        // the pending run instead of starting an evaluation of its own.
        let (waiters, scope, from_watcher, fresh) = match self.in_flight.as_mut() {
            Some(in_flight) if in_flight.id == outcome.id => (
                std::mem::take(&mut in_flight.waiters),
                in_flight.scope.clone(),
                in_flight.from_watcher,
                in_flight.fresh.take(),
            ),
            _ => return,
        };

        let evaluated = outcome.result.is_ok();
        let response = self
            .apply(
                outcome.result,
                outcome.watching,
                &scope,
                from_watcher,
                commands,
            )
            .await;

        // A full run's nodes replace the kept ones only once the config they belong to is
        // running. A failed run, or an apply that fails, drops them. A partial run edits the kept
        // nodes in place.
        if let Some(fresh) = fresh {
            if evaluated && !matches!(response, ApiResponse::Error { .. }) {
                self.cache = fresh;
            }
        }

        self.release_held_when_idle(commands).await;
        self.in_flight = None;

        let response = if self.shutting_down {
            ApiResponse::refused_shutting_down()
        } else {
            response
        };
        self.answer_when_watching(&scope, waiters, response);

        if self.shutting_down {
            return;
        }

        if let Some(pending) = self.pending.take() {
            self.start_run(pending.scope, pending.from_watcher, pending.waiters);
        }
    }

    /// Answer the waiters of a run, or leave them for [`DaemonHost::answer_watched`] while a reload
    /// that succeeded waits for its file watches.
    fn answer_when_watching(&mut self, scope: &Scope, waiters: Vec<Waiter>, response: ApiResponse) {
        let is_applied = *scope == Scope::Full && !matches!(response, ApiResponse::Error { .. });
        let ticket = match &self.slot {
            Slot::Loaded(engine) if is_applied => engine.watch_ticket(),
            _ => None,
        };

        match ticket {
            Some(ticket) => self.awaited_watches.push(AwaitedWatches {
                ticket,
                waiters,
                response,
            }),
            None => answer_all(waiters, &response),
        }
    }

    /// Answer each reload whose file watches are live by now.
    fn answer_watched(&mut self) {
        let Slot::Loaded(engine) = &self.slot else {
            return;
        };

        let (live, waiting) = std::mem::take(&mut self.awaited_watches)
            .into_iter()
            .partition(|awaited| engine.is_watching(awaited.ticket));
        self.awaited_watches = waiting;

        for awaited in live {
            answer_all(awaited.waiters, &awaited.response);
        }
    }

    /// Run the file changes that waited for a refresh, once no run is queued behind this one.
    ///
    /// This looks at the queue after the apply, since a reload that arrived during it joined the
    /// pending run, and that run is about to replace the environment.
    async fn release_held_when_idle(&mut self, commands: &mut mpsc::Receiver<EngineCommand>) {
        if self.pending.is_some() || self.shutting_down || !self.is_loaded() {
            return;
        }

        let Slot::Loaded(mut engine) =
            std::mem::replace(&mut self.slot, Slot::Unloaded { error: None })
        else {
            return;
        };

        let snapshot = engine.busy_snapshot();
        let logs = engine.log_handle();
        self.while_answering(engine.release_held(), &snapshot, &logs, commands)
            .await;
        self.slot = Slot::Loaded(engine);
    }

    /// Do one pass of background work: drain process output, poll for file changes, and check
    /// services. There is nothing to do until the config loads.
    pub async fn tick(&mut self) {
        let Slot::Loaded(engine) = &mut self.slot else {
            return;
        };

        if let Err(e) = engine.process_incoming_logs() {
            tracing::error!(error = %e, "log drain error");
        }
        if let Err(e) = engine.maybe_enforce_log_retention() {
            tracing::error!(error = %e, "log retention error");
        }
        if let Err(e) = engine.poll().await {
            tracing::error!(error = %e, "poll error");
        }
        if let Err(e) = engine.check_services().await {
            tracing::error!(error = %e, "service check error");
        }

        self.answer_watched();

        while let Ok(changed) = self.refresh_rx.try_recv() {
            if !self.shutting_down {
                self.request_run(Scope::Partial(changed), None);
            }
        }
    }

    /// Stop every process the engine started. A load still in flight is abandoned.
    ///
    /// A command the load is running is signalled, and this waits for its group to be terminated
    /// before it returns. The evaluation thread dies with the daemon, so a command that ignores
    /// SIGTERM would otherwise outlive it.
    pub async fn shutdown(&mut self) -> Result<(), DaemonError> {
        self.shutting_down = true;

        if let Some(in_flight) = &self.in_flight {
            self.abandon(in_flight.cancel.clone());
        }

        let result = match &mut self.slot {
            Slot::Loaded(engine) => engine.shutdown().await,
            Slot::Unloaded { .. } => Ok(()),
        };

        self.wait_for_abandoned().await;
        self.recorder.close().await;

        result
    }

    fn abandon(&mut self, cancel: CancelHandle) {
        cancel.cancel();
        self.abandoned.push(cancel);
    }

    async fn wait_for_abandoned(&self) {
        let deadline = tokio::time::Instant::now() + ABANDONED_WAIT;

        while self.abandoned.iter().any(|cancel| !cancel.is_idle()) {
            if tokio::time::Instant::now() >= deadline {
                tracing::warn!("an env_command was still running when the shutdown wait ended");
                return;
            }

            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn request_reload(&mut self, waiter: Waiter) {
        if self.shutting_down {
            let _ = waiter.send(ApiResponse::refused_shutting_down());
            return;
        }

        self.request_run(Scope::Full, Some(waiter));
    }

    /// Run now when nothing is in flight, otherwise join the pending run.
    fn request_run(&mut self, scope: Scope, waiter: Option<Waiter>) {
        if self.in_flight.is_none() {
            let from_watcher = matches!(scope, Scope::Partial(_));
            self.start_run(scope, from_watcher, waiter.into_iter().collect());
            return;
        }

        match self.pending.as_mut() {
            Some(pending) => {
                pending.from_watcher |= matches!(scope, Scope::Partial(_));
                let joined = std::mem::replace(&mut pending.scope, Scope::Full);
                pending.scope = joined.merge(scope);
                pending.waiters.extend(waiter);
            }
            None => {
                self.pending = Some(Pending {
                    from_watcher: matches!(scope, Scope::Partial(_)),
                    scope,
                    waiters: waiter.into_iter().collect(),
                });
            }
        }
    }

    /// Start a run. Whether it is full or partial is decided here, from everything that joined.
    ///
    /// A partial run needs a running config to evaluate, so one asked for while nothing is built
    /// runs as a full one.
    fn start_run(&mut self, scope: Scope, from_watcher: bool, waiters: Vec<Waiter>) {
        let id = self.next_run;
        self.next_run += 1;

        let (scope, config) = match (&scope, &self.slot) {
            (Scope::Partial(_), Slot::Loaded(engine)) => (scope, Some(engine.config_snapshot())),
            _ => (Scope::Full, None),
        };
        let (cache, fresh) = match scope {
            Scope::Full => {
                let fresh = Arc::new(Mutex::new(EvalCache::default()));
                (Arc::clone(&fresh), Some(fresh))
            }
            Scope::Partial(_) => (Arc::clone(&self.cache), None),
        };

        tracing::debug!(run = id, scope = ?scope, "starting a load");
        let cancel = CancelHandle::new();
        self.in_flight = Some(InFlight {
            id,
            scope: scope.clone(),
            from_watcher,
            fresh,
            waiters,
            cancel: cancel.clone(),
        });

        let outcomes_tx = self.outcomes_tx.clone();
        let config_path = self.config_path.clone();
        let read_deadline = self.read_deadline;
        let is_first = !self.is_loaded();

        evaluate::run_detached(
            move || {
                let prepared = evaluate::prepare_scoped(
                    &config_path,
                    read_deadline,
                    &cancel,
                    &scope,
                    config,
                    &cache,
                )?;

                let watching = is_first
                    .then(|| Watching::start(&prepared.config, &config_path))
                    .transpose()?;

                Ok((prepared, watching))
            },
            move |result| {
                let (result, watching) = match result {
                    Ok((prepared, watching)) => (Ok(prepared), watching),
                    Err(e) => (Err(e), None),
                };
                let _ = outcomes_tx.send(RunOutcome {
                    id,
                    result,
                    watching,
                });
            },
        );
    }

    /// Answer every waiter with a shutting-down result, and drop the load in flight.
    ///
    /// A command the load is running is signalled before the daemon exits, since the daemon runs
    /// under `setsid` and nothing else would reach the command's process group.
    ///
    /// The answer carries how long [`DaemonHost::shutdown`] may take: `engine_stop`, then the
    /// wait for a command an abandoned load was running. The caller passes `engine_stop`, since
    /// the slot holds no engine while an apply has it.
    fn begin_shutdown(&mut self, engine_stop: Duration) -> ApiResponse {
        self.shutting_down = true;

        if let Some(cancel) = self.in_flight.as_ref().map(|f| f.cancel.clone()) {
            self.abandon(cancel);
        }

        let in_flight = self.in_flight.take().into_iter().flat_map(|f| f.waiters);
        let pending = self.pending.take().into_iter().flat_map(|p| p.waiters);
        let awaited = std::mem::take(&mut self.awaited_watches);
        let awaited = awaited.into_iter().flat_map(|a| a.waiters);
        let waiters = in_flight.chain(pending).chain(awaited).collect();
        answer_all(waiters, &ApiResponse::refused_shutting_down());

        ApiResponse::shutting_down(engine_stop + ABANDONED_WAIT + self.recorder.flush_bound())
    }

    /// Answer every request that is still queued once the daemon has stopped taking them, and take no
    /// more.
    pub fn refuse_queued(&mut self, commands: &mut mpsc::Receiver<EngineCommand>) {
        commands.close();

        while let Ok(command) = commands.try_recv() {
            let response = match command.request {
                ApiRequest::Shutdown => self.begin_shutdown(self.engine_stop_budget()),
                _ => ApiResponse::refused_shutting_down(),
            };
            let _ = command.response_tx.send(response);
        }
    }

    /// How long the engine in the slot may take to stop. Only an idle host may ask: an apply
    /// empties the slot, and answers from its busy snapshot instead.
    fn engine_stop_budget(&self) -> Duration {
        match &self.slot {
            Slot::Loaded(engine) => engine.stop_budget(),
            Slot::Unloaded { .. } => Duration::ZERO,
        }
    }

    /// Apply a finished run to whatever the host holds, and say how it went.
    ///
    /// A failed refresh keeps the running environment and is recorded apart from `load_error`.
    /// A failed full run that absorbed a watcher change is recorded the same way, since the
    /// change would otherwise be lost with no trace.
    async fn apply(
        &mut self,
        result: Result<Prepared, DaemonError>,
        watching: Option<Watching>,
        scope: &Scope,
        from_watcher: bool,
        commands: &mut mpsc::Receiver<EngineCommand>,
    ) -> ApiResponse {
        match (
            std::mem::replace(&mut self.slot, Slot::Unloaded { error: None }),
            result,
        ) {
            (Slot::Loaded(mut engine), Ok(prepared)) => {
                let mut snapshot = engine.busy_snapshot();
                snapshot.stop_budget = engine.stop_budget_through(&prepared.config);
                let logs = engine.log_handle();
                let applied = match scope {
                    Scope::Full => {
                        self.while_answering(
                            engine.apply_prepared(prepared),
                            &snapshot,
                            &logs,
                            commands,
                        )
                        .await
                    }
                    Scope::Partial(_) => {
                        self.while_answering(
                            engine.apply_refresh(prepared.evaluated),
                            &snapshot,
                            &logs,
                            commands,
                        )
                        .await
                    }
                };
                self.slot = Slot::Loaded(engine);

                match applied {
                    Some(result) => Engine::reload_response(result),
                    None => ApiResponse::refused_shutting_down(),
                }
            }
            (Slot::Loaded(mut engine), Err(e)) => {
                if matches!(scope, Scope::Partial(_)) || from_watcher {
                    engine.refresh_failed(&e);
                }
                self.slot = Slot::Loaded(engine);

                Engine::reload_response(Engine::prepare_failure(&e))
            }
            (Slot::Unloaded { .. }, Ok(prepared)) => {
                let watching =
                    watching.expect("a run started with nothing built starts the watches");

                self.load_first(prepared, watching, commands).await
            }
            (Slot::Unloaded { .. }, Err(e)) => {
                tracing::error!(error = %e, "failed to load configuration");
                self.slot = Slot::Unloaded {
                    error: Some(e.to_load_error()),
                };

                ApiResponse::error(format!("reload failed: {}", e))
            }
        }
    }

    /// Drive `work` to the end while the loop's `commands` keep being answered.
    ///
    /// `work` holds the engine, so requests are answered from `snapshot` and from the `logs`
    /// handle rather than from it. A shutdown request ends the wait early. `work` is then dropped
    /// where it stands, and the engine's own shutdown stops whatever it had started. Returns
    /// `None` in that case.
    async fn while_answering<T>(
        &mut self,
        work: impl std::future::Future<Output = T>,
        snapshot: &BusySnapshot,
        logs: &SharedLogStore,
        commands: &mut mpsc::Receiver<EngineCommand>,
    ) -> Option<T> {
        tokio::pin!(work);

        loop {
            tokio::select! {
                output = &mut work => return Some(output),
                Some(command) = commands.recv() => {
                    self.answer_busy(command, snapshot, logs);

                    if self.shutting_down {
                        return None;
                    }
                }
            }
        }
    }

    /// Answer a request while the engine is busy starting or reloading services.
    ///
    /// The state is the newest one the engine published, so it follows the apply's own stops and
    /// starts. It reads `Running` from the moment the groups are built, which is what the readiness
    /// contract promises. Only a reload's stop wait keeps the engine busy. A service start that
    /// waits out a `delay` is not part of the apply, so a request in that window finds the engine
    /// free.
    ///
    /// Log requests read the shared log store, so they answer in full during an apply. The loaded
    /// environment answers from the snapshot taken before the apply began, since an apply swaps
    /// the environment only once it commits. Restarts are refused, since the engine that would
    /// run them is busy.
    fn answer_busy(
        &mut self,
        command: EngineCommand,
        snapshot: &BusySnapshot,
        logs: &SharedLogStore,
    ) {
        let EngineCommand {
            request,
            response_tx,
        } = command;

        let response = match request {
            ApiRequest::ReloadConfig => return self.request_reload(response_tx),
            ApiRequest::Shutdown => self.begin_shutdown(snapshot.stop_budget),
            ApiRequest::Status | ApiRequest::ListGroups => ApiResponse::Status {
                state: snapshot.state.borrow().clone(),
            },
            ApiRequest::RestartGroup { .. }
            | ApiRequest::RestartProcess { .. }
            | ApiRequest::RestartAll => ApiResponse::error(
                "daemon busy [daemon_busy]: it is still starting or reloading its services",
            ),
            ApiRequest::GetEnv { .. } => ApiResponse::Env {
                report: snapshot.env.clone(),
            },
            request @ ApiRequest::GetRecords { .. } => {
                return self.begin_records(request, Some(&snapshot.config), response_tx)
            }
            request @ (ApiRequest::GetLogs { .. } | ApiRequest::GetLogsByNumber { .. }) => {
                if let Err(e) = logs.drain() {
                    tracing::error!(error = %e, "log drain error");
                }

                answer_log_request(logs, request)
            }
            other => answer_unloaded(other, None, &self.config_path, self.started_at),
        };

        let _ = response_tx.send(response);
    }

    /// Build the engine from the first successful load, through the whole constructor.
    async fn load_first(
        &mut self,
        prepared: Prepared,
        watching: Watching,
        commands: &mut mpsc::Receiver<EngineCommand>,
    ) -> ApiResponse {
        let built = Engine::from_watching(
            prepared,
            watching,
            self.config_path.clone(),
            self.verbose_output,
            self.log_format,
            false,
        );

        let mut engine = match built {
            Ok(engine) => engine,
            Err(e) => {
                tracing::error!(error = %e, "failed to build the engine");
                self.slot = Slot::Unloaded {
                    error: Some(e.to_load_error()),
                };

                return ApiResponse::error(format!("reload failed: {}", e));
            }
        };

        // The groups are built, so the daemon is `Running` from here, however long the service
        // starts take.
        engine.set_refresh_sender(self.refresh_tx.clone());
        engine.set_clock(self.clock.clone());
        engine.set_daemon_started_at(self.started_at);
        if let Some(path) = &self.run_record {
            engine.record_run_at(path.clone(), self.started_at);
        }
        engine.set_recorder(self.recorder.clone());

        engine.mark_running();
        let snapshot = engine.busy_snapshot();
        let groups = snapshot.state.borrow().groups.len();

        // A failed startup keeps the daemon up, as it always has.
        let logs = engine.log_handle();
        let started = self
            .while_answering(engine.startup(), &snapshot, &logs, commands)
            .await;
        if let Some(Err(e)) = &started {
            tracing::error!(error = %e, "initial startup failed, waiting for file changes to retry");
        }

        self.slot = Slot::Loaded(Box::new(engine));
        if started.is_none() {
            return ApiResponse::refused_shutting_down();
        }

        ApiResponse::ok_with_message(format!(
            "config reloaded: {} added, 0 removed, 0 modified",
            groups
        ))
    }

    async fn answer(&mut self, request: ApiRequest) -> ApiResponse {
        match &mut self.slot {
            Slot::Loaded(engine) => {
                // Drain output first so a log query sees fresh data.
                if let Err(e) = engine.process_incoming_logs() {
                    tracing::error!(error = %e, "log drain error");
                }

                engine.handle_request(request).await
            }
            Slot::Unloaded { error } => {
                answer_unloaded(request, error.as_ref(), &self.config_path, self.started_at)
            }
        }
    }
}

fn answer_all(waiters: Vec<Waiter>, response: &ApiResponse) {
    for waiter in waiters {
        let _ = waiter.send(response.clone());
    }
}

/// Answer a request while no engine is built. Requests that read state answer with what there
/// is, and requests that act on groups say why they cannot.
fn answer_unloaded(
    request: ApiRequest,
    error: Option<&LoadError>,
    config_path: &Path,
    started_at: EpochMillis,
) -> ApiResponse {
    match request {
        ApiRequest::Status | ApiRequest::ListGroups => ApiResponse::Status {
            state: DaemonState {
                status: DaemonStatus::Starting,
                load_error: error.cloned(),
                daemon_version: Some(crate::VERSION.to_string()),
                daemon_started_at: Some(started_at),
                ..Default::default()
            },
        },
        ApiRequest::GetLogs { name, .. } => ApiResponse::Logs {
            name,
            lines: Vec::new(),
            total_count: None,
            has_more: None,
            offset: None,
        },
        request @ ApiRequest::GetLogsByNumber { .. } => {
            crate::engine::numbered_answer_without_store(&request)
        }
        ApiRequest::GetEnv { .. } => ApiResponse::Env {
            report: EnvReport {
                status: DaemonStatus::Starting,
                load_error: error.cloned(),
                ..Default::default()
            },
        },
        ApiRequest::Identify => {
            let config_path = config_path
                .canonicalize()
                .unwrap_or_else(|_| config_path.to_path_buf());

            ApiResponse::Identity {
                config_path: config_path.display().to_string(),
            }
        }
        ApiRequest::RestartGroup { .. }
        | ApiRequest::RestartProcess { .. }
        | ApiRequest::RestartAll => match error {
            Some(error) => ApiResponse::error(format!(
                "first load failed [first_load_failed], fix the config and run `zaz reload`: {}",
                error.message
            )),
            None => ApiResponse::error(
                "daemon starting [daemon_starting]: the daemon is still loading its configuration",
            ),
        },
        ApiRequest::ReloadConfig | ApiRequest::Shutdown | ApiRequest::GetRecords { .. } => {
            ApiResponse::error("request is handled by the daemon host")
        }
    }
}

#[cfg(test)]
mod slow_watch_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::NumberedForm;
    use crate::records::{
        DefinitionState, Record, RecordKind, RecordTarget, RecordsReport, RunEnd, FLUSH_BOUND,
    };
    use crate::state::ProcessStatus;
    use crate::time::testing::ManualClock;
    use std::path::PathBuf;
    use std::time::Duration;

    const CONFIG: &str = "[[group]]\nname = \"app\"\nenv_file = \"slow.env\"\n\n\
                          [[group.task]]\nname = \"noop\"\ncommand = \"true\"\n";

    struct Fixture {
        dir: tempfile::TempDir,
        host: DaemonHost,
        outcomes: mpsc::UnboundedReceiver<RunOutcome>,
        commands: mpsc::Receiver<EngineCommand>,
    }

    impl Fixture {
        /// A config whose env_file is a named pipe, so a load blocks until the test feeds it.
        fn with_fifo() -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("zaz.toml"), CONFIG).unwrap();

            let status = std::process::Command::new("mkfifo")
                .arg(dir.path().join("slow.env"))
                .status()
                .unwrap();
            assert!(status.success(), "mkfifo is required for these tests");

            Self::at(dir)
        }

        fn at(dir: tempfile::TempDir) -> Self {
            Self::at_with_clock(dir, system_clock())
        }

        fn at_with_clock(dir: tempfile::TempDir, clock: SharedClock) -> Self {
            let (host, outcomes) = DaemonHost::with_clock(
                &dir.path().join("zaz.toml"),
                false,
                LogFormat::Pretty,
                clock,
            )
            .unwrap();

            let (_commands_tx, commands) = mpsc::channel(8);

            Self {
                dir,
                host,
                outcomes,
                commands,
            }
        }

        fn with_deadline(mut self, deadline: Duration) -> Self {
            self.host = self.host.with_read_deadline(deadline);
            self
        }

        /// Let the load that is blocked on the pipe read `text`.
        fn feed(&self, text: &'static str) {
            let path = self.dir.path().join("slow.env");

            std::thread::spawn(move || {
                let _ = std::fs::write(path, text);
            });
        }

        async fn next_outcome(&mut self) {
            let outcome = tokio::time::timeout(Duration::from_secs(10), self.outcomes.recv())
                .await
                .expect("a load should finish")
                .expect("the outcome channel stays open");

            self.host.finish_run(outcome, &mut self.commands).await;
        }

        async fn request(&mut self, request: ApiRequest) -> ApiResponse {
            let (response_tx, response_rx) = oneshot::channel();
            self.host
                .handle_command(EngineCommand {
                    request,
                    response_tx,
                })
                .await;

            response_rx.await.unwrap()
        }

        /// Send a reload without waiting for its answer.
        async fn reload(&mut self) -> oneshot::Receiver<ApiResponse> {
            let (response_tx, response_rx) = oneshot::channel();
            self.host
                .handle_command(EngineCommand {
                    request: ApiRequest::ReloadConfig,
                    response_tx,
                })
                .await;

            response_rx
        }
    }

    fn message(response: &ApiResponse) -> &str {
        match response {
            ApiResponse::Ok { message, .. } => message.as_deref().unwrap_or(""),
            ApiResponse::Error { message } => message,
            other => panic!("expected a message, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_host_answers_status_while_the_first_load_is_slow() {
        let mut fixture = Fixture::with_fifo();
        fixture.host.begin_first_load();

        let response = fixture.request(ApiRequest::Status).await;
        let ApiResponse::Status { state } = response else {
            panic!("expected a status");
        };
        assert_eq!(state.status, DaemonStatus::Starting);
        assert!(state.load_error.is_none());
        assert!(state.groups.is_empty());

        fixture.feed("A=1\n");
        fixture.next_outcome().await;

        let ApiResponse::Status { state } = fixture.request(ApiRequest::Status).await else {
            panic!("expected a status");
        };
        assert_eq!(state.status, DaemonStatus::Running);
        assert!(state.groups.contains_key("app"));

        fixture.host.shutdown().await.unwrap();
    }

    /// The daemon start is stamped once, when the host is made. The clock moves on afterwards,
    /// and every answer still reports the first reading.
    #[tokio::test]
    async fn every_answer_reports_the_version_and_the_start_stamped_at_construction() {
        let clock = ManualClock::at(1_234);
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("zaz.toml"), CONFIG).unwrap();
        std::fs::write(dir.path().join("slow.env"), "A=1\n").unwrap();
        let mut fixture = Fixture::at_with_clock(dir, clock.clone());
        clock.set(99_999);

        let expected = Some(EpochMillis::from_millis(1_234));
        let version = Some(env!("CARGO_PKG_VERSION").to_string());
        assert_eq!(fixture.host.state().daemon_started_at, expected);
        assert_eq!(fixture.host.state().daemon_version, version);

        let ApiResponse::Status { state } = fixture.request(ApiRequest::Status).await else {
            panic!("expected a status");
        };
        assert_eq!(state.daemon_started_at, expected, "unloaded");
        assert_eq!(state.daemon_version, version, "unloaded");

        std::fs::remove_file(fixture.dir.path().join("slow.env")).unwrap();
        fixture.host.begin_first_load();
        fixture.next_outcome().await;
        let ApiResponse::Status { state } = fixture.request(ApiRequest::Status).await else {
            panic!("expected a status");
        };
        assert!(state.load_error.is_some());
        assert_eq!(state.daemon_started_at, expected, "load_error");
        assert_eq!(state.daemon_version, version, "load_error");

        std::fs::write(fixture.dir.path().join("slow.env"), "A=1\n").unwrap();
        let response = fixture.reload().await;
        fixture.next_outcome().await;
        response.await.unwrap();

        let ApiResponse::Status { state } = fixture.request(ApiRequest::Status).await else {
            panic!("expected a status");
        };
        assert_eq!(state.status, DaemonStatus::Running);
        assert_eq!(state.daemon_started_at, expected, "loaded");
        assert_eq!(state.daemon_version, version, "loaded");
        assert_eq!(fixture.host.state().daemon_started_at, expected);

        fixture.host.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn requests_during_starting_answer_or_say_why_not() {
        let mut fixture = Fixture::with_fifo();
        fixture.host.begin_first_load();

        let identify = fixture.request(ApiRequest::Identify).await;
        assert!(matches!(identify, ApiResponse::Identity { .. }));

        let logs = fixture
            .request(ApiRequest::GetLogs {
                name: "*".to_string(),
                project: None,
                lines: None,
                offset: None,
                limit: None,
                search: None,
                exclude_silenced: None,
            })
            .await;
        assert!(matches!(logs, ApiResponse::Logs { ref lines, .. } if lines.is_empty()));

        let ApiResponse::Env { report } =
            fixture.request(ApiRequest::GetEnv { project: None }).await
        else {
            panic!("expected an env report");
        };
        assert_eq!(report.status, DaemonStatus::Starting);
        assert!(report.groups.is_empty());
        assert!(report.load_error.is_none());

        for request in [
            ApiRequest::RestartAll,
            ApiRequest::RestartGroup {
                name: "app".to_string(),
                project: None,
            },
            ApiRequest::RestartProcess {
                group: "app".to_string(),
                process: "noop".to_string(),
                project: None,
            },
        ] {
            let response = fixture.request(request).await;
            assert!(matches!(response, ApiResponse::Error { .. }));
            assert!(
                message(&response).contains("daemon_starting"),
                "{response:?}"
            );
        }

        fixture.host.shutdown().await.unwrap();
    }

    fn numbered(form: NumberedForm) -> ApiRequest {
        ApiRequest::GetLogsByNumber {
            form,
            name: "*".to_string(),
            after: Some(10),
            before: None,
            limit: 50,
            exclude_silenced: None,
        }
    }

    /// A numbered reply with no lines and no token: the daemon has no store yet.
    fn assert_no_store(response: &ApiResponse) {
        let ApiResponse::NumberedLogs {
            lines,
            store_token,
            dropped,
            ..
        } = response
        else {
            panic!("expected a numbered reply, got {response:?}");
        };
        assert!(lines.is_empty(), "{response:?}");
        assert_eq!(store_token, &None, "{response:?}");
        assert_eq!(*dropped, 0);
    }

    #[tokio::test]
    async fn a_daemon_that_is_starting_answers_both_numbered_forms_with_no_lines_and_no_token() {
        let mut fixture = Fixture::with_fifo();
        fixture.host.begin_first_load();

        let follow = fixture.request(numbered(NumberedForm::Follow)).await;
        assert_no_store(&follow);
        assert!(matches!(
            follow,
            ApiResponse::NumberedLogs {
                skipped: Some(0),
                rows_before: None,
                ..
            }
        ));

        let page = fixture.request(numbered(NumberedForm::Page)).await;
        assert_no_store(&page);
        assert!(matches!(
            page,
            ApiResponse::NumberedLogs {
                skipped: None,
                rows_before: Some(0),
                ..
            }
        ));

        // A malformed read is refused whether or not a store exists.
        let malformed = fixture
            .request(ApiRequest::GetLogsByNumber {
                form: NumberedForm::Follow,
                name: "web".to_string(),
                after: None,
                before: None,
                limit: 5,
                exclude_silenced: None,
            })
            .await;
        assert!(message(&malformed).contains("follow form"), "{malformed:?}");

        fixture.feed("A=1\n");
        fixture.host.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_daemon_in_load_error_answers_numbered_reads_with_no_lines_and_no_token() {
        let mut fixture = Fixture::with_fifo();
        std::fs::remove_file(fixture.dir.path().join("slow.env")).unwrap();
        fixture.host.begin_first_load();
        fixture.next_outcome().await;
        assert!(fixture.host.state().load_error.is_some());

        assert_no_store(&fixture.request(numbered(NumberedForm::Follow)).await);
        assert_no_store(&fixture.request(numbered(NumberedForm::Page)).await);
    }

    #[tokio::test]
    async fn a_failed_first_load_records_a_load_error_and_recovers_on_reload() {
        let mut fixture = Fixture::with_fifo();
        std::fs::remove_file(fixture.dir.path().join("slow.env")).unwrap();
        fixture.host.begin_first_load();
        fixture.next_outcome().await;

        let ApiResponse::Status { state } = fixture.request(ApiRequest::Status).await else {
            panic!("expected a status");
        };
        assert_eq!(state.status, DaemonStatus::Starting);
        assert_eq!(state.load_error.unwrap().code, "env_file_missing");

        let restart = fixture.request(ApiRequest::RestartAll).await;
        assert!(
            message(&restart).contains("first_load_failed"),
            "{restart:?}"
        );

        let ApiResponse::Env { report } =
            fixture.request(ApiRequest::GetEnv { project: None }).await
        else {
            panic!("expected an env report");
        };
        assert_eq!(report.status, DaemonStatus::Starting);
        assert_eq!(report.load_error.unwrap().code, "env_file_missing");
        assert!(report.groups.is_empty());

        std::fs::write(fixture.dir.path().join("slow.env"), "A=1\n").unwrap();
        let response = fixture.reload().await;
        fixture.next_outcome().await;

        let response = response.await.unwrap();
        assert_eq!(
            message(&response),
            "config reloaded: 1 added, 0 removed, 0 modified"
        );

        let ApiResponse::Status { state } = fixture.request(ApiRequest::Status).await else {
            panic!("expected a status");
        };
        assert_eq!(state.status, DaemonStatus::Running);
        assert!(state.load_error.is_none());

        fixture.host.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn recovery_reads_zaz_toml_again_and_runs_the_whole_constructor() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("zaz.toml"), "[[group\nname = ").unwrap();
        let mut fixture = Fixture::at(dir);
        fixture.host.begin_first_load();
        fixture.next_outcome().await;

        let ApiResponse::Status { state } = fixture.request(ApiRequest::Status).await else {
            panic!("expected a status");
        };
        let error = state.load_error.expect("a parse failure is a load error");
        assert_eq!(error.code, "parse_error");

        std::fs::write(
            fixture.dir.path().join("zaz.toml"),
            "[[group]]\nname = \"edited\"\npatterns = [\"*.txt\"]\n\n\
             [[group.task]]\nname = \"noop\"\ncommand = \"true\"\n",
        )
        .unwrap();
        let response = fixture.reload().await;
        fixture.next_outcome().await;
        assert!(message(&response.await.unwrap()).starts_with("config reloaded"));

        let ApiResponse::Status { state } = fixture.request(ApiRequest::Status).await else {
            panic!("expected a status");
        };
        assert!(state.load_error.is_none());
        assert!(state.groups.contains_key("edited"));

        fixture.host.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_reload_failure_never_sets_load_error() {
        let mut fixture = Fixture::with_fifo();
        fixture.host.begin_first_load();
        fixture.feed("A=1\n");
        fixture.next_outcome().await;
        assert!(fixture.host.is_loaded());

        std::fs::remove_file(fixture.dir.path().join("slow.env")).unwrap();
        let response = fixture.reload().await;
        fixture.next_outcome().await;

        let response = response.await.unwrap();
        assert!(matches!(response, ApiResponse::Error { .. }));
        assert!(
            message(&response).contains("env_file_missing"),
            "{response:?}"
        );

        let state = fixture.host.state();
        assert_eq!(state.status, DaemonStatus::Running);
        assert!(state.load_error.is_none());
        assert!(state.groups.contains_key("app"));

        fixture.host.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn overlapping_reloads_coalesce_into_one_pending_run() {
        let mut fixture = Fixture::with_fifo();
        fixture.host.begin_first_load();

        let first = fixture.reload().await;
        let second = fixture.reload().await;
        let third = fixture.reload().await;

        fixture.feed("A=1\n");
        fixture.next_outcome().await;
        assert!(fixture.host.is_loaded());

        fixture.feed("A=2\n");
        fixture.next_outcome().await;

        let first = first.await.unwrap();
        assert_eq!(
            message(&first),
            "config reloaded: 0 added, 0 removed, 1 modified"
        );
        assert_eq!(message(&second.await.unwrap()), message(&first));
        assert_eq!(message(&third.await.unwrap()), message(&first));

        // Two loads ran for the three requests, so there is no third to wait for.
        assert!(fixture.outcomes.try_recv().is_err());
        assert!(fixture.host.pending.is_none());
        assert!(fixture.host.in_flight.is_none());

        fixture.host.shutdown().await.unwrap();
    }

    fn paths(names: &[&str]) -> BTreeSet<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    #[tokio::test]
    async fn partial_requests_union_and_a_reload_widens_the_pending_run() {
        let mut fixture = Fixture::with_fifo();
        fixture.host.begin_first_load();
        assert_eq!(fixture.host.in_flight.as_ref().unwrap().scope, Scope::Full);

        fixture
            .host
            .request_run(Scope::Partial(paths(&["/a"])), None);
        fixture
            .host
            .request_run(Scope::Partial(paths(&["/b"])), None);
        assert_eq!(
            fixture.host.pending.as_ref().unwrap().scope,
            Scope::Partial(paths(&["/a", "/b"]))
        );

        let waiter = fixture.reload().await;
        assert_eq!(fixture.host.pending.as_ref().unwrap().scope, Scope::Full);

        fixture
            .host
            .request_run(Scope::Partial(paths(&["/c"])), None);
        assert_eq!(fixture.host.pending.as_ref().unwrap().scope, Scope::Full);
        drop(waiter);

        fixture.feed("A=1\n");
        fixture.host.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_partial_request_with_nothing_built_runs_as_a_full_run() {
        let mut fixture = Fixture::with_fifo();

        fixture
            .host
            .request_run(Scope::Partial(paths(&["/a"])), None);

        assert_eq!(fixture.host.in_flight.as_ref().unwrap().scope, Scope::Full);

        fixture.feed("A=1\n");
        fixture.host.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_reload_after_a_run_started_gets_the_next_runs_result() {
        let mut fixture = Fixture::with_fifo();
        fixture.host.begin_first_load();
        fixture.feed("A=1\n");
        fixture.next_outcome().await;

        let before = fixture.reload().await;
        let during = fixture.reload().await;

        fixture.feed("A=1\n");
        fixture.next_outcome().await;
        assert_eq!(
            message(&before.await.unwrap()),
            "config reloaded: 0 added, 0 removed, 0 modified"
        );
        assert!(fixture.host.pending.is_none());
        assert!(fixture.host.in_flight.is_some());

        fixture.feed("A=2\n");
        fixture.next_outcome().await;
        assert_eq!(
            message(&during.await.unwrap()),
            "config reloaded: 0 added, 0 removed, 1 modified"
        );

        fixture.host.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_answers_every_waiter_and_discards_the_late_result() {
        let mut fixture = Fixture::with_fifo();
        fixture.host.begin_first_load();

        let in_flight_waiter = fixture.reload().await;
        let pending_waiter = fixture.reload().await;

        let response = fixture.request(ApiRequest::Shutdown).await;
        assert_eq!(message(&response), "shutting down");

        for waiter in [in_flight_waiter, pending_waiter] {
            let response = waiter.await.unwrap();
            assert!(message(&response).contains("shutting_down"), "{response:?}");
        }

        let late = fixture.reload().await.await.unwrap();
        assert!(message(&late).contains("shutting_down"), "{late:?}");

        fixture.feed("A=1\n");
        fixture.next_outcome().await;
        assert!(!fixture.host.is_loaded());
    }

    /// Requests that arrive as the daemon stops are answered. Catches one dropped with its queue, and a
    /// second stop that is told of an error, or of no time that the daemon needs.
    #[tokio::test]
    async fn requests_queued_when_the_daemon_stops_are_answered() {
        let mut fixture = Fixture::with_fifo();
        let (commands_tx, mut commands) = mpsc::channel(8);
        let mut answers = Vec::new();
        for request in [ApiRequest::Status, ApiRequest::Shutdown] {
            let (response_tx, response_rx) = oneshot::channel();
            let command = EngineCommand {
                request,
                response_tx,
            };
            commands_tx.send(command).await.unwrap();
            answers.push(response_rx);
        }

        fixture.host.refuse_queued(&mut commands);

        let stop = answers.pop().unwrap().await.unwrap();
        assert!(!stop_budget(&stop).is_zero());
        let status = answers.pop().unwrap().await.unwrap();
        assert!(message(&status).contains("shutting_down"), "{status:?}");
        assert!(commands_tx.is_closed());
    }

    /// A delay far longer than any bound a test asserts, for tests that must end the wait early.
    const LONG_DELAYED_CONFIG: &str = "[[group]]\nname = \"svc\"\n\n\
                                       [[group.service]]\nname = \"s\"\ncommand = \"sleep 60\"\ndelay = \"30s\"\n";

    /// Send `request` on `commands_tx` after `wait`, and report when and how it was answered.
    async fn probe(
        commands_tx: &mpsc::Sender<EngineCommand>,
        wait: Duration,
        request: ApiRequest,
    ) -> (Duration, ApiResponse) {
        let begun = std::time::Instant::now();
        tokio::time::sleep(wait).await;

        let (response_tx, response_rx) = oneshot::channel();
        commands_tx
            .send(EngineCommand {
                request,
                response_tx,
            })
            .await
            .unwrap();

        let response = response_rx.await.unwrap();
        (begun.elapsed(), response)
    }

    /// A reload's apply returns while a service waits out its delay, and status shows that service
    /// pending in a group that already reads Running. Catches an apply that sleeps through the
    /// delay, which keeps the daemon busy for as long as the delay lasts.
    #[tokio::test]
    async fn an_apply_returns_while_a_service_start_delay_is_pending() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("zaz.toml"), LONG_DELAYED_CONFIG).unwrap();
        let mut fixture = Fixture::at_with_clock(dir, ManualClock::at(1_234));
        fixture.host.begin_first_load();

        let begun = std::time::Instant::now();
        fixture.next_outcome().await;
        assert!(
            begun.elapsed() < Duration::from_secs(10),
            "the apply waited out the delay: {:?}",
            begun.elapsed()
        );

        let reply = fixture.request(ApiRequest::Status).await;
        let ApiResponse::Status { state } = reply else {
            panic!("expected a status, got {reply:?}");
        };
        assert_eq!(state.status, DaemonStatus::Running);
        assert_eq!(state.groups["svc"].status, crate::GroupStatus::Running);
        assert_eq!(
            state.groups["svc"].services[0].status,
            ProcessStatus::Pending
        );
        assert_eq!(state.groups["svc"].services[0].pid, None);
        assert_eq!(
            state.daemon_started_at,
            Some(EpochMillis::from_millis(1_234)),
        );
        assert!(fixture.host.is_loaded());

        fixture.host.shutdown().await.unwrap();
    }

    /// A restart is accepted while a service waits out its delay, and replaces the pending start.
    /// Catches a busy refusal that outlives the apply, and a restart that leaves the old start.
    #[tokio::test]
    async fn a_restart_is_accepted_while_a_service_start_delay_is_pending() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("zaz.toml"), LONG_DELAYED_CONFIG).unwrap();
        let mut fixture = Fixture::at(dir);
        fixture.host.begin_first_load();
        fixture.next_outcome().await;

        let pending = |fixture: &Fixture| match &fixture.host.slot {
            Slot::Loaded(engine) => engine.pending_start_id("svc", 0),
            Slot::Unloaded { .. } => panic!("expected a loaded engine"),
        };
        let before = pending(&fixture);
        assert!(before.is_some(), "the delayed start is pending");

        let reply = fixture.request(ApiRequest::RestartAll).await;
        assert!(
            matches!(reply, ApiResponse::Ok { .. }),
            "a restart during a delayed start is accepted: {reply:?}"
        );

        let after = pending(&fixture);
        assert!(after.is_some(), "the restart left a start pending");
        assert_ne!(before, after, "the restart replaced the pending start");

        fixture.host.shutdown().await.unwrap();
    }

    /// A stopped service that holds the stop wait, in a group the next config drops.
    ///
    /// The service touches `trapping` once its trap is in place. It ends on its own after 30s, so
    /// a failing test cannot leave it behind.
    fn hold_group(dir: &Path) -> String {
        format!(
            "[[group]]\nname = \"hold\"\npatterns = [\"*.never\"]\n\n\
             [[group.service]]\nname = \"stubborn\"\nno_pty = true\nstop_timeout = \"2s\"\n\
             command = \"trap '' TERM; : > '{}/trapping'; i=0; while [ $i -lt 30 ]; do sleep 1; i=$((i+1)); done\"\n\n",
            dir.display()
        )
    }

    /// Load `base` plus the holding group, and wait for the holding service to be trapped.
    ///
    /// A reload to `base` alone then holds its apply open for the stop wait.
    async fn held_fixture(base: &str) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("slow.env"), "A=1\n").unwrap();
        let base = base.replace("{DIR}", &dir.path().display().to_string());
        let config = format!("{base}\n{}", hold_group(dir.path()));
        std::fs::write(dir.path().join("zaz.toml"), config).unwrap();

        let mut fixture = Fixture::at(dir);
        fixture.host.begin_first_load();
        fixture.next_outcome().await;
        assert!(fixture.host.is_loaded());

        for _ in 0..200 {
            if fixture.dir.path().join("trapping").exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(fixture.dir.path().join("trapping").exists());

        fixture
    }

    /// A restart during a reload's stop wait is refused as busy, because the stop wait still holds
    /// the engine.
    #[tokio::test]
    async fn restarts_during_a_reloads_stop_wait_are_refused_as_busy() {
        let mut fixture = held_fixture(CONFIG).await;
        std::fs::write(fixture.dir.path().join("zaz.toml"), CONFIG).unwrap();
        let _waiter = fixture.reload().await;
        let outcome = fixture.outcomes.recv().await.unwrap();

        let (commands_tx, mut commands) = mpsc::channel(8);
        let ((), (_, reply)) = tokio::join!(
            fixture.host.finish_run(outcome, &mut commands),
            probe(
                &commands_tx,
                Duration::from_millis(300),
                ApiRequest::RestartAll
            ),
        );

        assert!(message(&reply).contains("daemon_busy"), "{reply:?}");

        fixture.host.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn the_env_report_answers_while_a_service_start_delay_is_pending() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("zaz.toml"), LONG_DELAYED_CONFIG).unwrap();
        let mut fixture = Fixture::at(dir);
        fixture.host.begin_first_load();
        fixture.next_outcome().await;

        let reply = fixture.request(ApiRequest::GetEnv { project: None }).await;
        let ApiResponse::Env { report } = reply else {
            panic!("expected an env report, got {reply:?}");
        };
        assert_eq!(report.status, DaemonStatus::Running);
        assert_eq!(report.groups[0].name, "svc");
        assert_eq!(report.groups[0].services[0].name, "s");

        fixture.host.shutdown().await.unwrap();
    }

    /// A group whose first service starts at once and whose second waits out a long delay.
    const TWO_SERVICE_CONFIG: &str = "[[group]]\nname = \"svc\"\n\n\
                                      [[group.service]]\nname = \"first\"\ncommand = \"sleep 60\"\n\n\
                                      [[group.service]]\nname = \"second\"\ncommand = \"sleep 60\"\ndelay = \"30s\"\n";

    /// Status after a first start shows the services that have started so far, and the one still
    /// waiting out its delay as pending.
    #[tokio::test]
    async fn status_after_a_first_start_shows_the_services_started_so_far() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("zaz.toml"), TWO_SERVICE_CONFIG).unwrap();
        let mut fixture = Fixture::at(dir);
        fixture.host.begin_first_load();
        fixture.next_outcome().await;

        let reply = fixture.request(ApiRequest::Status).await;
        let ApiResponse::Status { state } = reply else {
            panic!("expected a status, got {reply:?}");
        };
        assert_eq!(state.status, DaemonStatus::Running);
        assert!(state.groups["svc"].services[0].pid.is_some());
        assert_eq!(state.groups["svc"].services[1].pid, None);
        assert_eq!(
            state.groups["svc"].services[1].status,
            ProcessStatus::Pending
        );

        fixture.host.shutdown().await.unwrap();
    }

    /// Catches a budget that leaves no time for the records to be written, which would have `zaz
    /// stop` give up on a daemon that is still flushing.
    #[tokio::test]
    async fn the_stop_budget_covers_the_flush_of_run_records() {
        let mut budgets = Vec::new();
        for records in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("zaz.toml"), CONFIG).unwrap();
            std::fs::write(dir.path().join("slow.env"), "A=1\n").unwrap();
            let path = dir.path().to_path_buf();
            let mut fixture = Fixture::at(dir);
            if records {
                let recorder = Recorder::at(path.join("records.db"), &path.join("zaz.toml"));
                fixture.host.record_runs(recorder);
            }
            fixture.host.begin_first_load();
            fixture.next_outcome().await;

            budgets.push(stop_budget(&fixture.request(ApiRequest::Shutdown).await));
            fixture.host.shutdown().await.unwrap();
        }

        assert_eq!(budgets[1], budgets[0] + FLUSH_BOUND);
    }

    /// A shutdown while a service waits out its delay stops the engine at once and carries the
    /// stop budget. Catches a shutdown that waits for the delay.
    #[tokio::test]
    async fn shutdown_during_a_delayed_start_stops_the_engine_at_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("zaz.toml"), LONG_DELAYED_CONFIG).unwrap();
        let mut fixture = Fixture::at(dir);
        fixture.host.begin_first_load();
        fixture.next_outcome().await;

        let sent = std::time::Instant::now();
        let reply = fixture.request(ApiRequest::Shutdown).await;

        assert_eq!(message(&reply), "shutting down");
        assert!(
            sent.elapsed() < Duration::from_millis(2500),
            "took {:?}",
            sent.elapsed()
        );
        assert!(fixture.host.is_loaded());

        let budget = stop_budget(&reply);
        assert!(
            budget >= Duration::from_secs(10),
            "the budget should cover the default stop timeout, got {budget:?}"
        );

        fixture.host.shutdown().await.unwrap();
    }

    /// Ask for `request` on `commands_tx` and wait for the answer.
    async fn ask(commands_tx: &mpsc::Sender<EngineCommand>, request: ApiRequest) -> ApiResponse {
        probe(commands_tx, Duration::ZERO, request).await.1
    }

    /// Poll `Status` until `ready` accepts the state, and return it with the answers to
    /// `ListGroups` and `GetEnv` that follow.
    async fn watch_status(
        commands_tx: &mpsc::Sender<EngineCommand>,
        ready: impl Fn(&DaemonState) -> bool,
    ) -> (DaemonState, ApiResponse, ApiResponse) {
        let watching = async {
            loop {
                let ApiResponse::Status { state } = ask(commands_tx, ApiRequest::Status).await
                else {
                    panic!("expected a status");
                };

                if ready(&state) {
                    let listed = ask(commands_tx, ApiRequest::ListGroups).await;
                    let env = ask(commands_tx, ApiRequest::GetEnv { project: None }).await;

                    return (state, listed, env);
                }

                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };

        tokio::time::timeout(Duration::from_secs(15), watching)
            .await
            .expect("status never showed the state the test waits for")
    }

    /// A group of two services, one that stops on SIGTERM and one that holds the stop wait.
    ///
    /// The second touches `trapping` once its trap is in place. It ends on its own after 30s, so
    /// a failing test cannot leave it behind.
    fn stubborn_pair_config(dir: &Path) -> String {
        format!(
            "[[group]]\nname = \"svc\"\npatterns = [\"*.never\"]\n\n\
             [[group.service]]\nname = \"quick\"\ncommand = \"sleep 60\"\nno_pty = true\n\n\
             [[group.service]]\nname = \"stubborn\"\nno_pty = true\nstop_timeout = \"2s\"\n\
             command = \"trap '' TERM; : > '{}/trapping'; i=0; while [ $i -lt 30 ]; do sleep 1; i=$((i+1)); done\"\n",
            dir.display()
        )
    }

    /// The same group with its services replaced, plus a second group, as a reload would bring.
    fn replaced_pair_config() -> &'static str {
        "[[group]]\nname = \"svc\"\npatterns = [\"*.changed\"]\n\n\
         [[group.service]]\nname = \"quick\"\ncommand = \"sleep 60\"\nno_pty = true\n\n\
         [[group.service]]\nname = \"stubborn\"\ncommand = \"sleep 60\"\nno_pty = true\n\n\
         [[group]]\nname = \"added\"\n\n\
         [[group.service]]\nname = \"extra\"\ncommand = \"sleep 60\"\nno_pty = true\n"
    }

    /// Status and `ListGroups` during a reload's stop wait follow the stops, and `GetEnv` stays
    /// the environment the apply began with. Catches a host that answers from a copy taken before
    /// the apply, which shows the stopped service running until the reload returns.
    #[tokio::test]
    async fn status_during_a_reload_follows_the_stops_and_the_env_stays_as_it_began() {
        let dir = tempfile::tempdir().unwrap();
        let first = stubborn_pair_config(dir.path());
        std::fs::write(dir.path().join("zaz.toml"), first).unwrap();
        let mut fixture = Fixture::at(dir);
        fixture.host.begin_first_load();
        fixture.next_outcome().await;
        assert!(fixture.host.is_loaded());

        for _ in 0..200 {
            if fixture.dir.path().join("trapping").exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(fixture.dir.path().join("trapping").exists());

        std::fs::write(fixture.dir.path().join("zaz.toml"), replaced_pair_config()).unwrap();
        let waiter = fixture.reload().await;
        let outcome = fixture.outcomes.recv().await.unwrap();

        let (commands_tx, mut commands) = mpsc::channel(8);
        let ((), (state, listed, env)) = tokio::join!(
            fixture.host.finish_run(outcome, &mut commands),
            watch_status(&commands_tx, |state| {
                let Some(group) = state.groups.get("svc") else {
                    return false;
                };

                group.services[0].status == ProcessStatus::Pending
                    && group.services[0].pid.is_none()
                    && group.services[1].status == ProcessStatus::Running
                    && group.services[1].pid.is_some()
            }),
        );

        let quick = &state.groups["svc"].services[0];
        assert!(quick.last_finished_at.is_some());
        assert_eq!(quick.exit_code, None);
        assert_eq!(state.groups["svc"].services[1].last_finished_at, None);
        assert!(!state.groups.contains_key("added"));

        let ApiResponse::Status { state: listed } = listed else {
            panic!("expected a status");
        };
        assert_eq!(listed.groups["svc"].services[0].pid, None);

        let ApiResponse::Env { report } = env else {
            panic!("expected an env report");
        };
        let names: Vec<&str> = report.groups.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(
            names,
            ["svc"],
            "the report is the environment as the apply began"
        );
        assert!(message(&waiter.await.unwrap()).contains("1 added"));

        let ApiResponse::Env { report } =
            fixture.request(ApiRequest::GetEnv { project: None }).await
        else {
            panic!("expected an env report");
        };
        assert_eq!(report.groups.len(), 2, "the report follows the commit");

        fixture.host.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_reload_during_a_stop_wait_joins_the_pending_run() {
        let mut fixture = held_fixture(CONFIG).await;
        std::fs::write(fixture.dir.path().join("zaz.toml"), CONFIG).unwrap();
        let waiter = fixture.reload().await;
        let outcome = fixture.outcomes.recv().await.unwrap();

        let (commands_tx, mut commands) = mpsc::channel(8);
        let ((), (answered_after, reply)) = tokio::join!(
            fixture.host.finish_run(outcome, &mut commands),
            probe(&commands_tx, Duration::from_millis(300), ApiRequest::Status),
        );

        assert!(
            answered_after < Duration::from_millis(1500),
            "{answered_after:?}"
        );
        assert!(matches!(reply, ApiResponse::Status { .. }));
        assert!(message(&waiter.await.unwrap()).contains("1 removed"));

        fixture.host.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_reload_that_absorbed_a_watcher_change_records_a_refresh_error() {
        let mut fixture = Fixture::with_fifo();
        fixture.host.begin_first_load();
        fixture.feed("A=1\n");
        fixture.next_outcome().await;

        let _running = fixture.reload().await;
        fixture
            .host
            .request_run(Scope::Partial(paths(&["/a"])), None);
        let joined = fixture.reload().await;
        assert_eq!(fixture.host.pending.as_ref().unwrap().scope, Scope::Full);

        fixture.feed("A=2\n");
        fixture.next_outcome().await;
        assert!(fixture.host.state().env_refresh_error.is_none());

        fixture.feed("not valid\n");
        fixture.next_outcome().await;

        let response = joined.await.unwrap();
        assert!(
            matches!(response, ApiResponse::Error { .. }),
            "{response:?}"
        );
        let state = fixture.host.state();
        assert!(state.env_refresh_error.is_some());
        assert!(state.load_error.is_none());

        let ApiResponse::Env { report } =
            fixture.request(ApiRequest::GetEnv { project: None }).await
        else {
            panic!("expected an env report");
        };
        assert_eq!(report.status, DaemonStatus::Running);
        assert_eq!(report.refresh_error, state.env_refresh_error);
        assert_eq!(report.groups[0].name, "app");
        assert_eq!(report.groups[0].sources[0].set, ["A"]);

        fixture.host.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_reload_with_no_watcher_change_records_no_refresh_error() {
        let mut fixture = Fixture::with_fifo();
        fixture.host.begin_first_load();
        fixture.feed("A=1\n");
        fixture.next_outcome().await;

        let failed = fixture.reload().await;
        fixture.feed("not valid\n");
        fixture.next_outcome().await;

        assert!(matches!(failed.await.unwrap(), ApiResponse::Error { .. }));
        assert!(fixture.host.state().env_refresh_error.is_none());

        fixture.host.shutdown().await.unwrap();
    }

    fn held_batches(host: &DaemonHost) -> usize {
        match &host.slot {
            Slot::Loaded(engine) => engine.held_count(),
            Slot::Unloaded { .. } => panic!("expected a loaded engine"),
        }
    }

    #[tokio::test]
    async fn held_batches_wait_while_a_reload_is_queued_and_run_when_the_chain_drains() {
        let mut fixture = held_fixture(CONFIG).await;
        match &mut fixture.host.slot {
            Slot::Loaded(engine) => engine.hold_batch_for_test("app"),
            Slot::Unloaded { .. } => panic!("expected a loaded engine"),
        }

        // Dropping the holding group makes the reload's apply wait out its stop. A reload that
        // arrives meanwhile joins the pending run.
        std::fs::write(fixture.dir.path().join("zaz.toml"), CONFIG).unwrap();
        let _first = fixture.reload().await;
        let outcome = fixture.outcomes.recv().await.unwrap();

        let (commands_tx, mut commands) = mpsc::channel(8);
        let (response_tx, _queued) = oneshot::channel();
        let queue_a_reload = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            commands_tx
                .send(EngineCommand {
                    request: ApiRequest::ReloadConfig,
                    response_tx,
                })
                .await
                .unwrap();
        };
        let ((), ()) = tokio::join!(
            fixture.host.finish_run(outcome, &mut commands),
            queue_a_reload
        );

        assert!(
            fixture.host.in_flight.is_some(),
            "the queued reload started"
        );
        assert_eq!(
            held_batches(&fixture.host),
            1,
            "released into a changing environment"
        );

        fixture.next_outcome().await;
        assert_eq!(held_batches(&fixture.host), 0);

        fixture.host.shutdown().await.unwrap();
    }

    /// A loaded fixture with a plain `env_file`, so a reload evaluates without blocking.
    async fn loaded_fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("zaz.toml"), CONFIG).unwrap();
        std::fs::write(dir.path().join("slow.env"), "A=1\n").unwrap();
        let mut fixture = Fixture::at(dir);
        fixture.host.begin_first_load();
        fixture.next_outcome().await;
        assert!(fixture.host.is_loaded());

        fixture
    }

    #[tokio::test]
    async fn a_successful_full_run_replaces_the_node_cache() {
        let mut fixture = loaded_fixture().await;
        let before = Arc::clone(&fixture.host.cache);

        let _reply = fixture.reload().await;
        fixture.next_outcome().await;

        assert!(!Arc::ptr_eq(&before, &fixture.host.cache));

        fixture.host.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_full_run_whose_apply_fails_keeps_the_previous_node_cache() {
        let mut fixture = loaded_fixture().await;
        let before = Arc::clone(&fixture.host.cache);

        let reply = fixture.reload().await;
        let mut outcome = fixture.outcomes.recv().await.unwrap();
        assert!(outcome.result.is_ok());

        // Validation rejects a cycle at load, so the evaluated config is swapped for one that
        // only the apply can refuse.
        std::fs::write(
            fixture.dir.path().join("cycle.toml"),
            "[[group]]\nname = \"a\"\ndepends_on = [\"b\"]\n\n\
             [[group]]\nname = \"b\"\ndepends_on = [\"a\"]\n",
        )
        .unwrap();
        outcome.result = Ok(Prepared {
            config: zaz_config::load_unvalidated(fixture.dir.path().join("cycle.toml")).unwrap(),
            evaluated: Default::default(),
        });

        fixture
            .host
            .finish_run(outcome, &mut fixture.commands)
            .await;

        let response = reply.await.unwrap();
        assert!(
            message(&response).contains("dependency error"),
            "{response:?}"
        );
        assert!(Arc::ptr_eq(&before, &fixture.host.cache));

        fixture.host.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_shutdown_during_the_apply_keeps_the_previous_node_cache() {
        let mut fixture = held_fixture(CONFIG).await;
        let before = Arc::clone(&fixture.host.cache);

        std::fs::write(fixture.dir.path().join("zaz.toml"), CONFIG).unwrap();
        let _reply = fixture.reload().await;
        let outcome = fixture.outcomes.recv().await.unwrap();

        let (commands_tx, mut commands) = mpsc::channel(8);
        let ((), _) = tokio::join!(
            fixture.host.finish_run(outcome, &mut commands),
            probe(
                &commands_tx,
                Duration::from_millis(300),
                ApiRequest::Shutdown
            ),
        );

        assert!(Arc::ptr_eq(&before, &fixture.host.cache));

        fixture.host.shutdown().await.unwrap();
    }

    const SLOW_STOP_CONFIG: &str = "[[group]]\nname = \"slow\"\n\n\
                                    [[group.service]]\nname = \"stubborn\"\ncommand = \"sleep 60\"\nstop_timeout = \"30s\"\n\n";

    /// The same service with no `stop_timeout`, so it stops within the 10s default.
    const DEFAULT_STOP_CONFIG: &str = "[[group]]\nname = \"slow\"\n\n\
                                       [[group.service]]\nname = \"stubborn\"\ncommand = \"sleep 60\"\n\n";

    /// The budget a shutdown answer carries.
    fn stop_budget(reply: &ApiResponse) -> Duration {
        let ApiResponse::Ok { stop_budget_ms, .. } = reply else {
            panic!("expected the shutdown to be accepted, got {reply:?}");
        };

        Duration::from_millis(stop_budget_ms.expect("a shutdown reports its budget"))
    }

    /// Load `running` beside a group that holds the stop wait, reload into `incoming` without it,
    /// and shut down while the reload applies. Returns the budget the shutdown answered with.
    async fn stop_budget_of_a_shutdown_during_a_reload(running: &str, incoming: &str) -> Duration {
        let mut fixture = held_fixture(running).await;

        std::fs::write(fixture.dir.path().join("zaz.toml"), incoming).unwrap();
        let _reply = fixture.reload().await;
        let outcome = fixture.outcomes.recv().await.unwrap();

        let (commands_tx, mut commands) = mpsc::channel(8);
        let ((), (_, reply)) = tokio::join!(
            fixture.host.finish_run(outcome, &mut commands),
            probe(
                &commands_tx,
                Duration::from_millis(300),
                ApiRequest::Shutdown
            ),
        );

        fixture.host.shutdown().await.unwrap();

        stop_budget(&reply)
    }

    /// A launcher kills the daemon once the budget it was told runs out. Catches a budget that
    /// leaves out the services a reload was holding when the shutdown arrived, which would let
    /// the launcher cut off their stop. It cannot show the launcher's side of that kill.
    #[tokio::test]
    async fn a_shutdown_during_a_reload_reports_a_budget_that_covers_the_running_services() {
        let budget =
            stop_budget_of_a_shutdown_during_a_reload(SLOW_STOP_CONFIG, SLOW_STOP_CONFIG).await;

        assert!(
            budget >= Duration::from_secs(30),
            "the budget should cover the 30s stop_timeout, got {budget:?}"
        );
    }

    /// The shutdown can land after the apply swapped the configs, when the incoming services
    /// are the ones running. Catches a budget taken from the running config alone.
    #[tokio::test]
    async fn a_shutdown_during_a_reload_reports_a_budget_that_covers_the_incoming_services() {
        let budget =
            stop_budget_of_a_shutdown_during_a_reload(DEFAULT_STOP_CONFIG, SLOW_STOP_CONFIG).await;

        assert!(
            budget >= Duration::from_secs(30),
            "the budget should cover the incoming 30s stop_timeout, got {budget:?}"
        );
    }

    #[tokio::test]
    async fn a_first_load_that_outlasts_the_deadline_is_a_load_error_and_frees_the_queue() {
        let mut fixture = Fixture::with_fifo().with_deadline(Duration::from_millis(300));
        fixture.host.begin_first_load();
        let pending = fixture.reload().await;

        fixture.next_outcome().await;

        let state = fixture.host.state();
        assert_eq!(state.status, DaemonStatus::Starting);
        let error = state.load_error.expect("a timeout is a load error");
        assert_eq!(error.code, "env_file_read_timeout");
        assert!(error.message.contains("group 'app' env_file"), "{error:?}");
        assert!(error.message.contains("slow.env"), "{error:?}");
        assert!(error.message.contains("did not finish within"), "{error:?}");
        assert!(error.hint.unwrap().contains("named pipe"));

        // The pending reload started when the stuck read was abandoned. It reads the same pipe, so
        // it times out too and answers its waiter.
        assert!(fixture.host.in_flight.is_some());
        assert!(fixture.host.pending.is_none());

        fixture.next_outcome().await;

        let response = pending.await.unwrap();
        assert!(
            matches!(response, ApiResponse::Error { .. }),
            "{response:?}"
        );
        assert!(
            message(&response).contains("env_file_read_timeout"),
            "{response:?}"
        );
        assert!(fixture.host.in_flight.is_none());

        // Both timeouts are observed, so the swap cannot race a read opening the pipe. The
        // abandoned threads stay behind on the old pipe.
        let env_path = fixture.dir.path().join("slow.env");
        std::fs::remove_file(&env_path).unwrap();
        std::fs::write(&env_path, "A=1\n").unwrap();

        let recovered = fixture.reload().await;
        fixture.next_outcome().await;

        let response = recovered.await.unwrap();
        assert!(
            message(&response).starts_with("config reloaded"),
            "{response:?}"
        );
        assert!(fixture.host.is_loaded());

        fixture.host.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_reload_that_outlasts_the_deadline_keeps_the_running_config() {
        let mut fixture = Fixture::with_fifo().with_deadline(Duration::from_millis(400));
        fixture.host.begin_first_load();
        fixture.feed("A=1\n");
        fixture.next_outcome().await;
        assert!(fixture.host.is_loaded());

        let waiter = fixture.reload().await;
        fixture.next_outcome().await;

        let response = waiter.await.unwrap();
        assert!(matches!(response, ApiResponse::Error { .. }));
        assert!(
            message(&response).contains("env_file_read_timeout"),
            "{response:?}"
        );

        let state = fixture.host.state();
        assert_eq!(state.status, DaemonStatus::Running);
        assert!(state.load_error.is_none());
        assert!(state.groups.contains_key("app"));
        assert!(fixture.host.in_flight.is_none());

        fixture.feed("A=1\n");
        fixture.host.shutdown().await.unwrap();
    }

    /// A kept service that prints once `go` exists, beside a task that has already printed.
    const TALKER_CONFIG: &str = "[[group]]\nname = \"talker\"\npatterns = [\"*.never\"]\n\n\
        [[group.service]]\nname = \"s\"\nno_pty = true\n\
        command = \"i=0; while [ ! -f '{DIR}/go' ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done; echo kept-line-from-service; sleep 30\"\n";

    /// Hold a reload's stop wait, let the kept service print inside it, and ask `request` until
    /// `found` accepts the answer. Returns whether it did while the apply was still running.
    async fn answered_in_full_during_a_stop_wait(
        request: fn() -> ApiRequest,
        found: fn(&ApiResponse) -> bool,
    ) -> bool {
        let mut fixture = held_fixture(&format!("{CONFIG}\n{TALKER_CONFIG}")).await;
        let kept = format!("{CONFIG}\n{TALKER_CONFIG}")
            .replace("{DIR}", &fixture.dir.path().display().to_string());
        std::fs::write(fixture.dir.path().join("zaz.toml"), kept).unwrap();
        let _waiter = fixture.reload().await;
        let outcome = fixture.outcomes.recv().await.unwrap();
        let go = fixture.dir.path().join("go");

        let (commands_tx, mut commands) = mpsc::channel(8);
        let ((), seen) = tokio::join!(fixture.host.finish_run(outcome, &mut commands), async {
            std::fs::write(&go, "").unwrap();
            for _ in 0..12 {
                let (_, reply) = probe(&commands_tx, Duration::from_millis(100), request()).await;
                if found(&reply) {
                    return true;
                }
            }

            false
        });

        fixture.host.shutdown().await.unwrap();

        seen
    }

    fn task_records_request() -> ApiRequest {
        ApiRequest::GetRecords {
            kind: RecordTarget::Task,
            group: "app".to_string(),
            name: Some("noop".to_string()),
            project: None,
            limit: None,
            before: None,
            outcomes: None,
        }
    }

    fn report(response: ApiResponse) -> RecordsReport {
        match response {
            ApiResponse::Records { report } => report,
            other => panic!("expected records, got {other:?}"),
        }
    }

    /// A store in `dir` that holds one run of `app`'s task, and the config it is for.
    async fn seeded_store(dir: &std::path::Path) -> (PathBuf, PathBuf) {
        let (store, config) = (dir.join("records.db"), dir.join("zaz.toml"));
        let writer = Recorder::at(store.clone(), &config);
        writer.record(Record {
            kind: RecordKind::Task,
            group: "app".to_string(),
            name: "noop".to_string(),
            command: Some("true".to_string()),
            started: EpochMillis::from_millis(1),
            finished: EpochMillis::from_millis(2),
            duration: Duration::from_millis(1),
            ready: None,
            usage: None,
            end: RunEnd::Exited(0),
            stopper: None,
            trigger: None,
            spawned: Vec::new(),
        });
        writer.close().await;

        (store, config)
    }

    #[tokio::test]
    async fn run_records_are_read_while_the_daemon_is_starting_and_in_load_error() {
        let mut fixture = Fixture::with_fifo();
        let (store, config) = seeded_store(fixture.dir.path()).await;
        fixture.host.record_runs(Recorder::at(store, &config));
        fixture.host.begin_first_load();

        let starting = report(fixture.request(task_records_request()).await);

        fixture.feed("not an env file line\n");
        fixture.next_outcome().await;
        assert!(!fixture.host.is_loaded());
        let load_error = report(fixture.request(task_records_request()).await);

        for report in [starting, load_error] {
            assert_eq!(report.records.len(), 1);
            assert_eq!(report.definition, DefinitionState::NotLoaded);
            assert_eq!(report.figures[0].matched, 1);
        }
        fixture.host.shutdown().await.unwrap();
    }

    /// The store's lock is held, so the query waits on it. Catches the wait holding the host's
    /// loop, where every other request would wait behind it.
    #[tokio::test]
    async fn a_query_that_waits_on_the_store_holds_no_other_request() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("zaz.toml"), CONFIG).unwrap();
        let mut fixture = Fixture::at(dir);
        let (store, config) = seeded_store(fixture.dir.path()).await;

        // A recorder keeps the lock shared while it has the store open, so this comes before it.
        let lock = crate::records::hold_lock(&store);
        fixture.host.record_runs(Recorder::at(store, &config));

        let (response_tx, mut records) = oneshot::channel();
        fixture
            .host
            .handle_command(EngineCommand {
                request: task_records_request(),
                response_tx,
            })
            .await;

        let status = fixture.request(ApiRequest::Status).await;
        assert!(matches!(status, ApiResponse::Status { .. }));
        assert!(records.try_recv().is_err(), "the query answered already");

        drop(lock);
        assert_eq!(report(records.await.unwrap()).records.len(), 1);
    }

    #[tokio::test]
    async fn run_records_are_read_while_a_reload_waits_for_a_stop() {
        let seen = answered_in_full_during_a_stop_wait(task_records_request, |reply| {
            matches!(reply, ApiResponse::Records { report }
                if report.definition == DefinitionState::Current)
        })
        .await;

        assert!(
            seen,
            "records should be read, against the running config, during the stop wait"
        );
    }

    #[tokio::test]
    async fn logs_answer_in_full_while_a_reload_waits_for_a_stop() {
        let seen = answered_in_full_during_a_stop_wait(
            || ApiRequest::GetLogs {
                name: "*".to_string(),
                project: None,
                lines: None,
                offset: None,
                limit: None,
                search: None,
                exclude_silenced: None,
            },
            |reply| {
                matches!(reply, ApiResponse::Logs { lines, .. }
                    if lines.iter().any(|l| l.content.contains("kept-line-from-service")))
            },
        )
        .await;

        assert!(
            seen,
            "a kept service's line should be readable during the stop wait"
        );
    }

    #[tokio::test]
    async fn numbered_reads_answer_in_full_while_a_reload_waits_for_a_stop() {
        let seen = answered_in_full_during_a_stop_wait(
            || ApiRequest::GetLogsByNumber {
                form: NumberedForm::Follow,
                name: "*".to_string(),
                after: None,
                before: None,
                limit: 100,
                exclude_silenced: None,
            },
            |reply| {
                matches!(reply, ApiResponse::NumberedLogs { lines, store_token: Some(_), .. }
                    if lines.iter().any(|l| l.line.content.contains("kept-line-from-service")))
            },
        )
        .await;

        assert!(
            seen,
            "a kept service's line should be readable by number during the stop wait"
        );
    }

    #[tokio::test]
    async fn a_panic_during_evaluation_is_a_load_error() {
        let mut fixture = Fixture::with_fifo();
        fixture.host.begin_first_load();
        let id = fixture.host.in_flight.as_ref().unwrap().id;

        let (tx, rx) = oneshot::channel();
        evaluate::run_detached::<Prepared, _, _>(
            || panic!("evaluation exploded"),
            move |result| {
                let _ = tx.send(result);
            },
        );
        let result = rx.await.unwrap();
        assert!(matches!(result, Err(DaemonError::EvaluationPanicked)));

        fixture
            .host
            .finish_run(
                RunOutcome {
                    id,
                    result: result.map(|_| unreachable!()),
                    watching: None,
                },
                &mut fixture.commands,
            )
            .await;

        let state = fixture.host.state();
        assert_eq!(state.status, DaemonStatus::Starting);
        assert_eq!(state.load_error.unwrap().code, "evaluation_panicked");
        assert!(fixture.host.in_flight.is_none());
    }
}
