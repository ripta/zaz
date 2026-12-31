//! zaz - A modern file-watching task runner and process manager.

#![cfg_attr(not(test), deny(clippy::print_stdout, clippy::print_stderr))]

use anyhow::{bail, Result};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use zaz::cli::{target_flags, Cli, Commands};
use zaz_config::{
    load_user_config, read_log_format, ConfigError, LogColorConfig, LogFormat, TuiStylePreference,
    UserConfig,
};
use zaz_daemon::{
    discover_config_upward, end_console_line, resolve_control_target, resolve_target,
    resolve_workspace_socket, ApiRequest, ApiResponse, Client, ConfigOrigin, ConsoleLog,
    DaemonError, DaemonHost, DaemonLock, DaemonState, DaemonTarget, Engine, EngineCommand,
    EpochMillis, LockHolder, LockProbe, Recorder, RunRecord, Server, WriterKind,
};
use zaz_mcp::{probe_kind, DaemonKind, McpError};
use zaz_process::{CancelHandle, DaemonLauncher, LaunchHandle, KILL_GRACE, TERMINATE_GRACE};

// First, so that its macros are in scope for the modules below.
#[macro_use]
mod output;

mod env_view;
mod given_flags;
mod lifeline;
mod logfmt;
mod member_target;
mod signals;
mod startup;
mod status_view;
mod supervisor;

use given_flags::GivenFlags;
use lifeline::Lifeline;
use logfmt::{LineFormat, LogFormats, WithPid};
use member_target::resolve_member_target;
use signals::{ShutdownSignal, ShutdownSignals};
use startup::{
    busy_note, check_daemon_availability, closed_daemon, connect_to_stop, find_daemon,
    is_already_running, lock_socket, print_load_error, request_stop, shut_down_spawned,
    wait_for_first_reply, wait_for_holder_exit, wait_for_socket_release, wait_for_startup,
    wait_for_unlocked_exit, wait_for_winner, wait_on_existing, DaemonAvailability, Existing,
    FirstReply, SocketFile, StartupOutcome, StartupWait, StopWait, StuckDaemon,
    ALREADY_RUNNING_EXIT, DAEMON_READY_ATTEMPTS, DAEMON_READY_INTERVAL,
};

/// Effective TUI options after merging CLI flags with user config.
#[derive(Debug, Clone)]
pub struct TuiOptions {
    pub style: TuiStylePreference,
    pub no_autostart: bool,
    pub stop_on_exit: bool,
    pub disable_animations: bool,
    pub log_colors: LogColorConfig,
}

impl TuiOptions {
    /// Create TUI options by merging CLI flags with user config.
    /// CLI flags take precedence over user config.
    fn from_cli_and_user_config(cli: &Cli, user_config: &UserConfig) -> Self {
        let style = if cli.full {
            TuiStylePreference::Full
        } else if cli.multi_pane {
            TuiStylePreference::MultiPane
        } else {
            user_config.tui_style.unwrap_or(TuiStylePreference::Full)
        };

        Self {
            style,
            no_autostart: cli.no_autostart || user_config.no_autostart,
            stop_on_exit: cli.stop_on_exit,
            disable_animations: user_config.disable_animations,
            log_colors: user_config.log_colors.clone(),
        }
    }

    /// The user config the TUI app runs with, which holds only what the app reads.
    fn app_config(&self) -> UserConfig {
        UserConfig {
            no_autostart: self.no_autostart,
            disable_animations: self.disable_animations,
            tui_style: Some(self.style),
            log_colors: self.log_colors.clone(),
            ..UserConfig::default()
        }
    }
}

/// Initialize tracing with optional file logging.
///
/// Returns a guard that must be kept alive for the duration of the program
/// when file logging is enabled (to ensure logs are flushed).
fn init_tracing(
    debug: bool,
    is_tui_mode: bool,
    log_file: Option<&Path>,
    formats: LogFormats,
) -> Option<tracing_appender::non_blocking::WorkerGuard> {
    use std::io::IsTerminal;
    use tracing_subscriber::prelude::*;

    let filter = if debug { "debug,globset=info" } else { "info" };
    let env_filter = tracing_subscriber::EnvFilter::new(filter);

    // A console that is not a terminal is a log file, usually the one every daemon shares. Lines
    // there carry the pid and no color codes.
    let console_is_terminal = std::io::stdout().is_terminal();
    let console_color = color_for(std::io::stdout());
    let console_format = || {
        let pretty = WithPid::when(
            !console_is_terminal,
            tracing_subscriber::fmt::format().with_target(false),
        );

        LineFormat::new(formats.console, pretty, false)
    };
    let file_format = || {
        let pretty = WithPid::when(true, tracing_subscriber::fmt::format());

        LineFormat::new(formats.file, pretty, true)
    };

    match (is_tui_mode, log_file) {
        // TUI mode with file logging: log to file only
        (true, Some(path)) => {
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .expect("Failed to open log file");
            let (non_blocking, guard) = tracing_appender::non_blocking(file);
            tracing_subscriber::fmt()
                .with_ansi(false)
                .event_format(file_format())
                .with_env_filter(env_filter)
                .with_writer(non_blocking)
                .init();
            Some(guard)
        }
        // Non-TUI mode with file logging: log to both console and file
        (false, Some(path)) => {
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .expect("Failed to open log file");
            let (non_blocking, guard) = tracing_appender::non_blocking(file);

            let file_layer = tracing_subscriber::fmt::layer()
                .event_format(file_format())
                .with_writer(non_blocking)
                .with_ansi(false);

            let console_layer = tracing_subscriber::fmt::layer()
                .event_format(console_format())
                .with_writer(ConsoleLog::new)
                .with_ansi(console_color)
                .log_internal_errors(false);

            tracing_subscriber::registry()
                .with(env_filter)
                .with(console_layer)
                .with(file_layer)
                .init();
            Some(guard)
        }
        // Non-TUI mode without file logging: console only
        (false, None) => {
            tracing_subscriber::fmt()
                .with_writer(ConsoleLog::new)
                .with_ansi(console_color)
                .log_internal_errors(false)
                .event_format(console_format())
                .with_env_filter(env_filter)
                .init();
            None
        }
        // Otherwise, no logging
        (true, None) => None,
    }
}

/// Initialize tracing for `zaz mcp` mode.
///
/// The MCP server uses stdout as its JSON-RPC channel, so log output must
/// never touch it. Console logs are written to stderr; an optional file
/// receives logs alongside.
fn init_tracing_stderr(
    debug: bool,
    log_file: Option<&Path>,
) -> Option<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_subscriber::prelude::*;

    let filter = if debug { "debug,globset=info" } else { "info" };
    let env_filter = tracing_subscriber::EnvFilter::new(filter);
    let color = color_for(std::io::stderr());

    match log_file {
        Some(path) => {
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .expect("Failed to open log file");
            let (non_blocking, guard) = tracing_appender::non_blocking(file);

            let file_layer = tracing_subscriber::fmt::layer()
                .with_writer(non_blocking)
                .with_ansi(false);

            let stderr_layer = tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_ansi(color)
                .with_target(false)
                .log_internal_errors(false);

            tracing_subscriber::registry()
                .with(env_filter)
                .with(stderr_layer)
                .with(file_layer)
                .init();
            Some(guard)
        }
        None => {
            tracing_subscriber::fmt()
                .with_env_filter(env_filter)
                .with_writer(std::io::stderr)
                .with_ansi(color)
                .with_target(false)
                .log_internal_errors(false)
                .init();
            None
        }
    }
}

/// The format of a workspace process, which has no config of its own. It is the one every member
/// uses, and the default when they differ.
fn shared_log_format(configs: &[PathBuf]) -> LogFormat {
    let mut formats = configs.iter().map(|config| read_log_format(config));
    let first = formats.next().unwrap_or_default();

    if formats.all(|format| format == first) {
        first
    } else {
        LogFormat::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DebugLogKind {
    Tui,
    Daemon,
    DaemonOutput,
}

impl DebugLogKind {
    fn filename(self) -> &'static str {
        match self {
            Self::Tui => "tui-debug.log",
            Self::Daemon => "daemon-debug.log",
            Self::DaemonOutput => "daemon-output.log",
        }
    }
}

const DEBUG_LOG_ROTATE_BYTES: u64 = 10 * 1024 * 1024;
const DEBUG_LOG_ROTATE_KEEP: usize = 5;
const DEBUG_LOG_DIR_BUDGET_BYTES: u64 = 200 * 1024 * 1024;

fn ensure_log_parent_dir(path: &Path) -> Result<()> {
    zaz_daemon::secure_fallback(path, true)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    Ok(())
}

fn default_debug_log_path(kind: DebugLogKind) -> Result<PathBuf> {
    let path = zaz_daemon::log_dir().join(kind.filename());
    ensure_log_parent_dir(&path)?;
    Ok(path)
}

fn derive_daemon_log_path(path: &Path) -> PathBuf {
    match path.extension() {
        Some(ext) => {
            let mut new_ext = OsString::from("daemon.");
            new_ext.push(ext);
            path.with_extension(new_ext)
        }
        None => path.with_extension("daemon.log"),
    }
}

fn derive_daemon_output_log_path(path: &Path) -> PathBuf {
    match path.extension() {
        Some(ext) => {
            let mut new_ext = OsString::from("daemon-output.");
            new_ext.push(ext);
            path.with_extension(new_ext)
        }
        None => path.with_extension("daemon-output.log"),
    }
}

fn resolve_tui_log_file(debug: bool, log_file: Option<&Path>) -> Result<Option<PathBuf>> {
    let path = match log_file {
        Some(path) => path.to_path_buf(),
        None if debug => default_debug_log_path(DebugLogKind::Tui)?,
        None => return Ok(None),
    };
    ensure_log_parent_dir(&path)?;
    Ok(Some(path))
}

fn resolve_autostart_daemon_log_file(
    debug: bool,
    log_file: Option<&Path>,
) -> Result<Option<PathBuf>> {
    if !debug {
        return Ok(None);
    }

    let path = match log_file {
        Some(path) => derive_daemon_log_path(path),
        None => default_debug_log_path(DebugLogKind::Daemon)?,
    };
    ensure_log_parent_dir(&path)?;
    Ok(Some(path))
}

fn resolve_autostart_daemon_output_log(log_file: Option<&Path>) -> Result<PathBuf> {
    let path = match log_file {
        Some(path) => derive_daemon_output_log_path(path),
        None => default_debug_log_path(DebugLogKind::DaemonOutput)?,
    };
    ensure_log_parent_dir(&path)?;
    Ok(path)
}

fn rotated_log_path(path: &Path, generation: usize) -> PathBuf {
    let file_name = path
        .file_name()
        .expect("log path should have a file name")
        .to_string_lossy();
    path.with_file_name(format!("{file_name}.{generation}"))
}

fn rotate_log_file(path: &Path) -> Result<()> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };

    if metadata.len() < DEBUG_LOG_ROTATE_BYTES {
        return Ok(());
    }

    let oldest = rotated_log_path(path, DEBUG_LOG_ROTATE_KEEP);
    if oldest.exists() {
        std::fs::remove_file(&oldest)?;
    }

    for generation in (1..DEBUG_LOG_ROTATE_KEEP).rev() {
        let src = rotated_log_path(path, generation);
        if src.exists() {
            std::fs::rename(&src, rotated_log_path(path, generation + 1))?;
        }
    }

    std::fs::rename(path, rotated_log_path(path, 1))?;
    Ok(())
}

fn rotated_generation_for(path: &Path, active_name: &str) -> Option<usize> {
    let file_name = path.file_name()?.to_str()?;
    let suffix = file_name.strip_prefix(active_name)?.strip_prefix('.')?;
    suffix.parse().ok()
}

fn prune_debug_log_dirs_with_budget(paths: &[PathBuf], budget_bytes: u64) -> Result<()> {
    use std::collections::{BTreeMap, HashSet};
    use std::time::SystemTime;

    let mut by_dir: BTreeMap<PathBuf, HashSet<String>> = BTreeMap::new();
    for path in paths {
        // A bare file name has an empty parent, which cannot be read as a directory.
        let parent = match path.parent() {
            Some(parent) if parent.as_os_str().is_empty() => Path::new("."),
            Some(parent) => parent,
            None => continue,
        };
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        by_dir
            .entry(parent.to_path_buf())
            .or_default()
            .insert(file_name.to_string());
    }

    for (dir, active_names) in by_dir {
        let mut total_bytes = 0u64;
        let mut rotated_files = Vec::new();

        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let metadata = entry.metadata()?;
            total_bytes = total_bytes.saturating_add(metadata.len());

            if !metadata.is_file() {
                continue;
            }

            for active_name in &active_names {
                if let Some(generation) = rotated_generation_for(&path, active_name) {
                    let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                    rotated_files.push((modified, generation, metadata.len(), path.clone()));
                    break;
                }
            }
        }

        if total_bytes <= budget_bytes {
            continue;
        }

        rotated_files
            .sort_by_key(|(modified, generation, _, path)| (*modified, *generation, path.clone()));

        for (_, _, size, path) in rotated_files {
            if total_bytes <= budget_bytes {
                break;
            }
            std::fs::remove_file(&path)?;
            total_bytes = total_bytes.saturating_sub(size);
        }
    }

    Ok(())
}

fn prune_debug_log_dirs(paths: &[PathBuf]) -> Result<()> {
    prune_debug_log_dirs_with_budget(paths, DEBUG_LOG_DIR_BUDGET_BYTES)
}

fn prepare_log_files(paths: &[PathBuf]) -> Result<()> {
    for path in paths {
        ensure_log_parent_dir(path)?;
        rotate_log_file(path)?;
    }
    prune_debug_log_dirs(paths)?;
    Ok(())
}

fn main() {
    // First, since zaz may have started this process only to become the command of a service.
    zaz_process::serve_pty_helper();

    run();
}

#[tokio::main]
async fn run() {
    let cli = Cli::parse_args();
    let given = GivenFlags {
        socket: cli.socket.clone(),
        configs: cli.config.clone(),
    };
    let outcome = try_main(cli, &given).await;

    // An error is printed to stderr, which may be the same terminal.
    end_console_line();

    let mut exit_code = match outcome {
        Ok(()) => 0,
        Err(err) if err.downcast_ref::<StatusNotRunning>().is_some() => 3,
        Err(err) if is_already_running(&err) => {
            report_error(&err, &given);
            ALREADY_RUNNING_EXIT
        }
        Err(err) => match err.downcast_ref::<Interrupted>() {
            Some(Interrupted(signal)) => {
                errln!("{err}");
                signal.exit_code()
            }
            None => {
                report_error(&err, &given);
                1
            }
        },
    };

    if let Some(failure) = output::failure() {
        report_error(&anyhow::anyhow!(failure), &given);
        exit_code = output::exit_code_after_failure(exit_code);
    }

    if exit_code != 0 {
        std::process::exit(exit_code);
    }
}

/// Walk an `anyhow::Error` chain and return the first structured recovery hint
/// it carries, if any. Recognized error types: [`DaemonError`], [`McpError`],
/// [`NoDaemon`], [`StuckDaemon`], [`RestartNeedsConfigs`], [`FirstLoadFailed`], [`OldDaemon`], and
/// [`ConfigError`].
///
/// A command in a hint repeats the `given` flags, so it reaches the daemon the error is about.
fn error_hint(err: &anyhow::Error, given: &GivenFlags) -> Option<String> {
    for cause in err.chain() {
        if let Some(DaemonError::AlreadyRunning { .. }) = cause.downcast_ref::<DaemonError>() {
            return Some(given.already_running_advice());
        }
        if cause.downcast_ref::<FirstLoadFailed>().is_some() {
            return Some(format!(
                "fix the config and run {}",
                given.command("reload")
            ));
        }
        if let Some(de) = cause.downcast_ref::<DaemonError>() {
            if let Some(h) = de.hint() {
                return Some(h.to_string());
            }
        }
        if let Some(old) = cause.downcast_ref::<OldDaemon>() {
            return Some(old.advice.clone());
        }
        if let Some(McpError::DaemonTooOld { .. }) = cause.downcast_ref::<McpError>() {
            return Some(given.old_daemon_advice(None));
        }
        if let Some(me) = cause.downcast_ref::<McpError>() {
            if let Some(h) = me.hint() {
                return Some(h.to_string());
            }
        }
        if let Some(nd) = cause.downcast_ref::<NoDaemon>() {
            return Some(nd.hint());
        }
        if let Some(stuck) = cause.downcast_ref::<StuckDaemon>() {
            return Some(stuck.hint().to_string());
        }
        if let Some(restart) = cause.downcast_ref::<RestartNeedsConfigs>() {
            return Some(restart.hint().to_string());
        }
        if let Some(ce) = cause.downcast_ref::<ConfigError>() {
            if let Some(h) = ce.hint() {
                return Some(h.to_string());
            }
        }
    }
    None
}

/// Walk an `anyhow::Error` chain and return the labeled lines the first
/// annotated cause wants printed between its message and its hint.
///
/// An annotation explains a value zaz derived on the operator's behalf. A value
/// the operator typed is echoed in the message and left alone.
fn error_annotations(err: &anyhow::Error) -> Vec<(&'static str, String)> {
    for cause in err.chain() {
        if let Some(nd) = cause.downcast_ref::<NoDaemon>() {
            return nd.annotations();
        }
    }
    Vec::new()
}

/// Whether output to `stream` carries color codes. Each stream is decided on its own, since stdout
/// can be a pipe while stderr is a terminal.
fn color_for(stream: impl std::io::IsTerminal) -> bool {
    color_allowed(
        stream.is_terminal(),
        std::env::var_os("NO_COLOR").as_deref(),
        std::env::var_os("TERM").as_deref(),
    )
}

/// The rule of [`color_for`]: a terminal gets color unless `NO_COLOR` is set and not empty, or `TERM`
/// is `dumb`.
fn color_allowed(is_terminal: bool, no_color: Option<&OsStr>, term: Option<&OsStr>) -> bool {
    is_terminal && no_color.is_none_or(|v| v.is_empty()) && term.is_none_or(|v| v != "dumb")
}

/// Width of the label column in an operator-facing error block.
///
/// `hint` is the label ZAZ-009 established, and every later label right-aligns
/// to the same colon so a block with three annotations reads as one paragraph.
const ERROR_LABEL_WIDTH: usize = "       hint".len();

/// Render one labeled continuation line under an error's first line.
///
/// Padding is measured by hand rather than through a format width, because a
/// painted label carries ANSI bytes that the width would count as characters.
fn labeled_line(label: &str, value: &str, colored: bool) -> String {
    use yansi::Paint;

    let pad = " ".repeat(ERROR_LABEL_WIDTH.saturating_sub(label.len()));
    if colored {
        format!("{pad}{}: {value}", label.cyan().bold())
    } else {
        format!("{pad}{label}: {value}")
    }
}

/// Print an operator-facing error to stderr in the same shape as
/// `check_config`'s validation printer: an `Error: <message>` line, any labeled
/// annotation lines the error carries, and a `       hint: <recovery>` line
/// underneath when the underlying error type provides one. Labels are styled
/// when [`color_for`] allows color on stderr, and emitted as plain
/// text otherwise so the output remains substring-searchable for scripted
/// consumers.
fn report_error(err: &anyhow::Error, given: &GivenFlags) {
    use yansi::Paint;

    let colored = color_for(std::io::stderr());
    if colored {
        errln!("{}: {}", "Error".red().bold(), err);
    } else {
        errln!("Error: {err}");
    }

    for (label, value) in error_annotations(err) {
        errln!("{}", labeled_line(label, &value, colored));
    }

    if let Some(hint) = error_hint(err, given) {
        errln!("{}", labeled_line("hint", &hint, colored));
    }
}

async fn try_main(cli: Cli, given: &GivenFlags) -> Result<()> {
    let current_dir = std::env::current_dir()?;
    let _log_guard;
    let explicit_log_paths = cli.log_file.iter().cloned().collect::<Vec<PathBuf>>();

    match cli.command {
        Some(Commands::RunTasks) => {
            prepare_log_files(&explicit_log_paths)?;
            let config = at_most_one_config(&cli.config)?;
            let config_path = find_config(&config, &current_dir)?;
            let log_format = read_log_format(&config_path);
            _log_guard = init_tracing(
                cli.debug,
                false,
                cli.log_file.as_deref(),
                LogFormats::everywhere(log_format),
            );
            run_tasks(&config_path).await
        }
        Some(Commands::RunDaemon {
            quiet,
            exit_when_stdin_closes,
        }) => {
            prepare_log_files(&explicit_log_paths)?;
            let config = at_most_one_config(&cli.config)?;
            let config_path = find_config(&config, &current_dir)?;
            let log_format = read_log_format(&config_path);
            _log_guard = init_tracing(
                cli.debug,
                false,
                cli.log_file.as_deref(),
                LogFormats::everywhere(log_format),
            );
            let target = resolve_command_target(&config, cli.socket.clone(), &current_dir)?;
            let lifeline = if exit_when_stdin_closes {
                Lifeline::watch_stdin()?
            } else {
                Lifeline::none()
            };

            run_daemon(&config_path, target.socket(), quiet, log_format, lifeline).await
        }
        Some(Commands::Start) => {
            let (launch, guard) = prepare_launch(&cli, &current_dir)?;
            _log_guard = guard;
            launch.start(given).await
        }
        Some(Commands::Supervisor { quiet }) => {
            prepare_log_files(&explicit_log_paths)?;
            _log_guard = init_tracing(
                cli.debug,
                false,
                cli.log_file.as_deref(),
                LogFormats::everywhere(shared_log_format(&cli.config)),
            );
            let socket_path = resolve_workspace_socket(cli.socket.clone(), &current_dir)?;
            supervisor::run_supervisor(&cli.config, &socket_path, cli.debug, quiet).await
        }
        Some(Commands::Status { timestamps }) => {
            prepare_log_files(&explicit_log_paths)?;
            _log_guard = init_tracing(
                cli.debug,
                false,
                cli.log_file.as_deref(),
                LogFormats::default(),
            );
            let target =
                resolve_control_command_target(&cli.config, cli.socket.clone(), &current_dir)?;
            show_status(&target, given, timestamps).await
        }
        Some(Commands::ShowEnv { group, project }) => {
            prepare_log_files(&explicit_log_paths)?;
            _log_guard = init_tracing(
                cli.debug,
                false,
                cli.log_file.as_deref(),
                LogFormats::default(),
            );
            let target =
                resolve_control_command_target(&cli.config, cli.socket.clone(), &current_dir)?;
            show_env(&target, given, group, project).await
        }
        Some(Commands::Restart { wait_timeout }) => {
            refuse_restart_without_configs(&cli, &current_dir)?;
            let (launch, guard) = prepare_launch(&cli, &current_dir)?;
            _log_guard = guard;
            restart_daemon(&launch, given, wait_timeout).await
        }
        Some(Commands::RestartGroup {
            group,
            all: _,
            project,
        }) => {
            prepare_log_files(&explicit_log_paths)?;
            _log_guard = init_tracing(
                cli.debug,
                false,
                cli.log_file.as_deref(),
                LogFormats::default(),
            );
            let target =
                resolve_control_command_target(&cli.config, cli.socket.clone(), &current_dir)?;
            restart_group(&target, given, group, project).await
        }
        Some(Commands::RestartProcess {
            group,
            process,
            project,
        }) => {
            prepare_log_files(&explicit_log_paths)?;
            _log_guard = init_tracing(
                cli.debug,
                false,
                cli.log_file.as_deref(),
                LogFormats::default(),
            );
            let target =
                resolve_control_command_target(&cli.config, cli.socket.clone(), &current_dir)?;
            restart_process(&target, given, group, process, project).await
        }
        Some(Commands::Stop { wait_timeout }) => {
            prepare_log_files(&explicit_log_paths)?;
            _log_guard = init_tracing(
                cli.debug,
                false,
                cli.log_file.as_deref(),
                LogFormats::default(),
            );
            let target =
                resolve_control_command_target(&cli.config, cli.socket.clone(), &current_dir)?;
            stop_daemon(&target, wait_timeout).await
        }
        Some(Commands::Reload) => {
            prepare_log_files(&explicit_log_paths)?;
            _log_guard = init_tracing(
                cli.debug,
                false,
                cli.log_file.as_deref(),
                LogFormats::default(),
            );
            let target =
                resolve_control_command_target(&cli.config, cli.socket.clone(), &current_dir)?;
            reload_config(&target, given).await
        }
        Some(Commands::Check { file, json }) => {
            prepare_log_files(&explicit_log_paths)?;
            _log_guard = init_tracing(
                cli.debug,
                false,
                cli.log_file.as_deref(),
                LogFormats::default(),
            );
            let config_path =
                find_config(&file.or(at_most_one_config(&cli.config)?), &current_dir)?;
            check_config(&config_path, json)
        }
        Some(Commands::ListDefaultIgnores) => {
            prepare_log_files(&explicit_log_paths)?;
            _log_guard = init_tracing(
                cli.debug,
                false,
                cli.log_file.as_deref(),
                LogFormats::default(),
            );
            show_ignores()
        }
        Some(Commands::Mcp { autostart }) => {
            let config = at_most_one_config(&cli.config)?;
            let target = resolve_command_target(&config, cli.socket.clone(), &current_dir)?;
            let socket_path = target.socket().to_path_buf();

            if autostart {
                let config_path = find_config(&config, &current_dir)?;
                let daemon_log_file =
                    resolve_autostart_daemon_log_file(cli.debug, cli.log_file.as_deref())?;
                let daemon_output_log =
                    resolve_autostart_daemon_output_log(cli.log_file.as_deref())?;

                let mut log_paths = explicit_log_paths.clone();
                if let Some(path) = &daemon_log_file {
                    log_paths.push(path.clone());
                }
                log_paths.push(daemon_output_log.clone());
                prepare_log_files(&log_paths)?;

                _log_guard = init_tracing_stderr(cli.debug, cli.log_file.as_deref());

                if find_daemon(&socket_path).await?.is_none() {
                    tracing::info!(
                        socket = %socket_path.display(),
                        daemon_output_log = %daemon_output_log.display(),
                        "auto-starting daemon for MCP session"
                    );
                    let mut handle = start_daemon_via_launcher(
                        &config_path,
                        &socket_path,
                        cli.debug,
                        daemon_log_file.as_deref(),
                        &daemon_output_log,
                    )?;

                    // The daemon stays up whatever its first load reports, so a fix to the config
                    // and a reload from the MCP tools recovers it.
                    match wait_for_first_reply(
                        &socket_path,
                        &mut handle,
                        DAEMON_READY_ATTEMPTS,
                        DAEMON_READY_INTERVAL,
                    )
                    .await?
                    {
                        FirstReply::Replied(state) => log_first_reply(&socket_path, &state, given),
                        FirstReply::Lost => {
                            let state = wait_for_winner(&socket_path).await?;
                            log_first_reply(&socket_path, &state, given);
                        }
                        FirstReply::Crashed(status) => bail!(
                            "daemon exited before becoming ready (status: {}); see {} for details",
                            status,
                            daemon_output_log.display()
                        ),
                        FirstReply::Timeout { busy } => {
                            let _ = handle.kill();
                            bail!(
                                "daemon did not become ready in time{}; see {} for details",
                                busy_note(busy),
                                daemon_output_log.display()
                            )
                        }
                    }
                }
            } else {
                prepare_log_files(&explicit_log_paths)?;
                _log_guard = init_tracing_stderr(cli.debug, cli.log_file.as_deref());
            }

            zaz_mcp::run(zaz_mcp::McpRunOptions {
                cwd: current_dir.clone(),
                socket_path,
                explicit_config: config,
            })
            .await
            .map_err(anyhow::Error::from)
        }
        Some(Commands::Completions { shell }) => {
            prepare_log_files(&explicit_log_paths)?;
            _log_guard = init_tracing(
                cli.debug,
                false,
                cli.log_file.as_deref(),
                LogFormats::default(),
            );
            generate_completions(shell)
        }
        Some(Commands::Man { command }) => {
            prepare_log_files(&explicit_log_paths)?;
            _log_guard = init_tracing(
                cli.debug,
                false,
                cli.log_file.as_deref(),
                LogFormats::default(),
            );
            generate_man(command.as_deref())
        }
        None => {
            let config = at_most_one_config(&cli.config)?;
            let config_path = find_config(&config, &current_dir)?;
            let target = resolve_command_target(&config, cli.socket.clone(), &current_dir)?;
            let tui_log_file = resolve_tui_log_file(cli.debug, cli.log_file.as_deref())?;
            let daemon_log_file =
                resolve_autostart_daemon_log_file(cli.debug, cli.log_file.as_deref())?;
            let daemon_output_log = resolve_autostart_daemon_output_log(cli.log_file.as_deref())?;
            let mut log_paths = Vec::new();
            if let Some(path) = &tui_log_file {
                log_paths.push(path.clone());
            }
            if let Some(path) = &daemon_log_file {
                log_paths.push(path.clone());
            }
            log_paths.push(daemon_output_log.clone());
            prepare_log_files(&log_paths)?;
            _log_guard = init_tracing(
                cli.debug,
                true,
                tui_log_file.as_deref(),
                LogFormats::file_only(read_log_format(&config_path)),
            );
            let user_config = load_user_config();
            let tui_options = TuiOptions::from_cli_and_user_config(&cli, &user_config);
            run_tui(
                &config_path,
                &target,
                given,
                &tui_options,
                cli.debug,
                daemon_log_file.as_deref(),
                &daemon_output_log,
            )
            .await
        }
    }
}

/// What `zaz start` launches, and where it listens.
enum Launch {
    /// One daemon, serving one config.
    Daemon {
        config: PathBuf,
        target: DaemonTarget,
        logs: LaunchLogs,
    },

    /// A workspace supervisor, over a daemon for each config.
    Workspace {
        configs: Vec<PathBuf>,
        socket: PathBuf,
        logs: LaunchLogs,
    },
}

/// Where a launched daemon logs, and how much.
struct LaunchLogs {
    debug: bool,
    daemon_log: Option<PathBuf>,
    output_log: PathBuf,
}

impl Launch {
    /// The configs the launch loads.
    fn configs(&self) -> &[PathBuf] {
        match self {
            Self::Daemon { config, .. } => std::slice::from_ref(config),
            Self::Workspace { configs, .. } => configs,
        }
    }

    /// The daemon the launch starts, which is also the one a restart stops.
    fn target(&self) -> DaemonTarget {
        match self {
            Self::Daemon { target, .. } => target.clone(),
            Self::Workspace { socket, .. } => DaemonTarget::explicit(socket.clone()),
        }
    }

    /// `given` goes into the commands suggested for a daemon found running.
    async fn start(&self, given: &GivenFlags) -> Result<()> {
        match self {
            Self::Daemon {
                config,
                target,
                logs,
            } => {
                start_daemon_command(
                    config,
                    target.socket(),
                    given,
                    logs.debug,
                    logs.daemon_log.as_deref(),
                    &logs.output_log,
                )
                .await
            }
            Self::Workspace {
                configs,
                socket,
                logs,
            } => {
                start_supervisor_command(
                    configs,
                    socket,
                    logs.debug,
                    logs.daemon_log.as_deref(),
                    &logs.output_log,
                )
                .await
            }
        }
    }
}

/// Everything `zaz start` does before it launches: prepare the log files, start logging, and
/// resolve the config and the socket. The returned guard has to live as long as the program.
fn prepare_launch(
    cli: &Cli,
    current_dir: &Path,
) -> Result<(Launch, Option<tracing_appender::non_blocking::WorkerGuard>)> {
    let daemon_log = resolve_autostart_daemon_log_file(cli.debug, cli.log_file.as_deref())?;
    let output_log = resolve_autostart_daemon_output_log(cli.log_file.as_deref())?;

    let mut log_paths = cli.log_file.iter().cloned().collect::<Vec<PathBuf>>();
    if let Some(path) = &daemon_log {
        log_paths.push(path.clone());
    }
    log_paths.push(output_log.clone());
    prepare_log_files(&log_paths)?;

    let log_format = if cli.config.len() >= 2 {
        shared_log_format(&cli.config)
    } else {
        read_log_format(&find_config(
            &at_most_one_config(&cli.config)?,
            current_dir,
        )?)
    };
    let guard = init_tracing(
        cli.debug,
        false,
        cli.log_file.as_deref(),
        LogFormats::file_only(log_format),
    );

    let logs = LaunchLogs {
        debug: cli.debug,
        daemon_log,
        output_log,
    };
    let launch = if cli.config.len() >= 2 {
        Launch::Workspace {
            configs: cli.config.clone(),
            socket: resolve_workspace_socket(cli.socket.clone(), current_dir)?,
            logs,
        }
    } else {
        let config = at_most_one_config(&cli.config)?;
        Launch::Daemon {
            config: find_config(&config, current_dir)?,
            target: resolve_command_target(&config, cli.socket.clone(), current_dir)?,
            logs,
        }
    };

    Ok((launch, guard))
}

#[derive(Debug)]
struct StatusNotRunning;

impl fmt::Display for StatusNotRunning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("daemon not running")
    }
}

impl std::error::Error for StatusNotRunning {}

/// Operator-facing error raised when a daemon-API verb cannot reach the daemon
/// because no socket is listening. Carries the target that was tried and exposes
/// a structured recovery hint for the top-level error printer.
#[derive(Debug, Clone)]
struct NoDaemon {
    target: DaemonTarget,
    given: GivenFlags,
}

impl NoDaemon {
    fn new(target: &DaemonTarget, given: &GivenFlags) -> Self {
        Self {
            target: target.clone(),
            given: given.clone(),
        }
    }

    /// The labeled lines explaining the values zaz derived.
    ///
    /// An operator who passed `--socket` derived nothing, so there is nothing to
    /// explain. A config sitting in the directory they are standing in explains
    /// itself, because the printed path already ends there.
    fn annotations(&self) -> Vec<(&'static str, String)> {
        let mut lines = Vec::new();

        if !matches!(self.target, DaemonTarget::Explicit { .. }) {
            lines.push(("socket", self.target.socket().display().to_string()));
        }

        let found_upward = match &self.target {
            DaemonTarget::ForConfig {
                origin: ConfigOrigin::Upward,
                ..
            } => Some("config"),
            DaemonTarget::Workspace {
                origin: ConfigOrigin::Upward,
                ..
            } => Some("workspace"),
            _ => None,
        };
        if let Some(label) = found_upward {
            lines.push((
                label,
                "found by searching upward from the current directory".to_string(),
            ));
        }

        lines
    }

    /// The command that starts the daemon this one looked for.
    fn hint(&self) -> String {
        const EACH_PROJECT: &str = ", with a `--config` for each of its projects";
        let GivenFlags { socket, configs } = &self.given;

        match target_flags(socket.as_deref(), configs) {
            None => "start one with `zaz start`, adding any `--socket` or `--config` that this \
                     command was given"
                .to_string(),
            Some(flags) if flags.is_empty() => {
                let projects = match self.target {
                    DaemonTarget::Workspace { .. } => EACH_PROJECT,
                    _ => "",
                };
                format!("start one with `zaz start`{projects}")
            }
            Some(flags) => {
                // A socket does not say which projects its daemon serves.
                let projects = if configs.is_empty() { EACH_PROJECT } else { "" };
                format!("start one with `zaz start {flags}`{projects}")
            }
        }
    }
}

impl fmt::Display for NoDaemon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.target {
            DaemonTarget::Explicit { socket } => {
                write!(f, "no daemon running at {}", socket.display())
            }
            DaemonTarget::ForConfig { config, .. } => {
                write!(f, "no daemon running for {}", config.display())
            }
            DaemonTarget::Workspace { root, .. } => {
                write!(
                    f,
                    "no daemon running for the workspace at {}",
                    root.display()
                )
            }
        }
    }
}

impl std::error::Error for NoDaemon {}

/// Whether a no-daemon block printed on stdout ends with the recovery hint.
enum NoDaemonHint {
    Show,
    Omit,
}

/// Print a no-daemon block on stdout.
///
/// `status` and `stop` both report an absent daemon as an outcome rather than a
/// failure, so their block bypasses the stderr error printer while keeping its
/// shape. `stop` omits the hint: an operator who asked to stop a daemon has no
/// use for a suggestion to start one.
fn print_no_daemon(no_daemon: &NoDaemon, hint: NoDaemonHint) {
    let colored = color_for(std::io::stdout());
    outln!("{no_daemon}");

    for (label, value) in no_daemon.annotations() {
        outln!("{}", labeled_line(label, &value, colored));
    }

    if matches!(hint, NoDaemonHint::Show) {
        outln!("{}", labeled_line("hint", &no_daemon.hint(), colored));
    }
}

/// Connect to the daemon `target` addresses. On connection failure, returns a
/// `NoDaemon` error wrapped via `anyhow::Error` so the top-level printer can
/// surface its recovery hint. A refusal is returned as itself, and so is a daemon that runs and
/// takes no connections.
async fn connect_or_no_daemon(target: &DaemonTarget, given: &GivenFlags) -> Result<Client> {
    Client::connect(target.socket()).await.map_err(|e| {
        if e.is_refusal() {
            anyhow::Error::from(e)
        } else {
            closed_daemon(target.socket()).unwrap_or_else(|| NoDaemon::new(target, given).into())
        }
    })
}

/// Render the daemon's response to a control-plane verb: print the success
/// message on the `Ok` arm, fail with `"{verb} failed: {message}"` on the
/// `Error` arm, and fail with `"{verb} returned unexpected response"` for any
/// other shape. `default_ok` is used when `ApiResponse::Ok` carries no message.
fn handle_daemon_response(response: ApiResponse, verb: &str, default_ok: &str) -> Result<()> {
    match response {
        ApiResponse::Ok { message, .. } => {
            outln!("{}", message.unwrap_or_else(|| default_ok.to_string()));
            Ok(())
        }
        ApiResponse::Error { message } => {
            bail!("{verb} failed: {message}");
        }
        _ => {
            bail!("{verb} returned unexpected response");
        }
    }
}

/// Collapse the repeatable `--config` flag down to the single-config shape every
/// subcommand except `start`/`restart`/`supervisor` expects. Zero flags discovers a config
/// as before; one flag is the explicit path; 2+ is a workspace invocation that
/// only `start`, `restart`, and the internal `supervisor` accept.
fn at_most_one_config(configs: &[PathBuf]) -> Result<Option<PathBuf>> {
    match configs {
        [] => Ok(None),
        [one] => Ok(Some(one.clone())),
        _ => bail!("multiple --config flags are only supported by `zaz start` and `zaz restart`"),
    }
}

/// Find the configuration file a subcommand operates on.
///
/// An explicit `--config` is echoed back after an existence check. Otherwise the
/// search starts at `start_dir` and walks upward, the same route `resolve_target`
/// takes to address a daemon. Sharing that walk is what lets a subdirectory of a
/// project resolve the project. Without it a recovery hint can name a command
/// that then refuses from the directory it was suggested in.
fn find_config(explicit: &Option<PathBuf>, start_dir: &Path) -> Result<PathBuf> {
    if let Some(path) = explicit {
        if path.exists() {
            return Ok(path.clone());
        }
        anyhow::bail!("config file not found: {}", path.display());
    }

    discover_config_upward(start_dir).ok_or_else(|| {
        anyhow::Error::from(ConfigError::NotFound {
            start_dir: start_dir.to_path_buf(),
            filenames: zaz_config::CONFIG_FILES,
        })
    })
}

/// Resolve the daemon a command invocation addresses, keeping the provenance of
/// every path so operator-facing messages can annotate what zaz derived and echo
/// what the operator typed.
fn resolve_command_target(
    explicit_config: &Option<PathBuf>,
    explicit_socket: Option<PathBuf>,
    start_dir: &Path,
) -> Result<DaemonTarget> {
    if let Some(socket_path) = explicit_socket {
        return Ok(DaemonTarget::explicit(socket_path));
    }

    if explicit_config.is_some() {
        let config_path = find_config(explicit_config, start_dir)?;
        return Ok(DaemonTarget::for_config(
            config_path,
            ConfigOrigin::Explicit,
        ));
    }

    Ok(resolve_target(None, start_dir)?)
}

/// Resolve what a control command addresses: a project's daemon, or a workspace's supervisor.
///
/// The TUI and `zaz mcp` use [`resolve_command_target`] instead. They serve one project, and reach a
/// supervisor only through `--socket`.
fn resolve_control_command_target(
    configs: &[PathBuf],
    explicit_socket: Option<PathBuf>,
    start_dir: &Path,
) -> Result<DaemonTarget> {
    let config = at_most_one_config(configs)?;
    if explicit_socket.is_some() || config.is_some() {
        return resolve_command_target(&config, explicit_socket, start_dir);
    }

    Ok(resolve_control_target(start_dir)?)
}

/// Refuse a `zaz restart` that names no config when a workspace root is the nearest match.
///
/// The search for a config would pass the workspace, and the restart would then replace the daemon
/// of an unrelated project above it. `--socket` does not change where the config comes from.
fn refuse_restart_without_configs(cli: &Cli, start_dir: &Path) -> Result<()> {
    if !cli.config.is_empty() {
        return Ok(());
    }

    match resolve_control_target(start_dir) {
        Ok(DaemonTarget::Workspace { root, .. }) => Err(RestartNeedsConfigs { root }.into()),
        _ => Ok(()),
    }
}

/// `zaz restart` ran in a workspace, and was not told which configs to start again.
#[derive(Debug)]
struct RestartNeedsConfigs {
    root: PathBuf,
}

impl RestartNeedsConfigs {
    fn hint(&self) -> &'static str {
        "pass a `--config` for each project, or run this command from a project directory"
    }
}

impl fmt::Display for RestartNeedsConfigs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} is a workspace root, and `zaz restart` does not know its projects",
            self.root.display()
        )
    }
}

impl std::error::Error for RestartNeedsConfigs {}

/// Note what the first reply from an autostarted daemon said. The daemon stays up either way.
fn log_first_reply(socket_path: &Path, state: &DaemonState, given: &GivenFlags) {
    match &state.load_error {
        Some(error) => tracing::warn!(
            socket = %socket_path.display(),
            code = %error.code,
            "auto-started daemon failed to load its configuration; fix it and run {}",
            given.command("reload")
        ),
        None if state.status == zaz_daemon::DaemonStatus::Starting => tracing::info!(
            socket = %socket_path.display(),
            "auto-started daemon is still loading its configuration"
        ),
        None => tracing::debug!(
            socket = %socket_path.display(),
            "auto-started daemon became responsive"
        ),
    }
}

/// `zaz run-tasks` was stopped by a shutdown signal. The process exits with the code a shell
/// reports for a death by that signal, which is 130 for Ctrl+C.
#[derive(Debug)]
struct Interrupted(ShutdownSignal);

impl fmt::Display for Interrupted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            ShutdownSignal::Interrupt => f.write_str("interrupted"),
            signal => write!(f, "interrupted by {signal}"),
        }
    }
}

impl std::error::Error for Interrupted {}

/// Shut the engine down, giving up when another shutdown signal arrives. Returns the signal it
/// gave up on.
async fn shutdown_or_interrupt(
    engine: &mut Engine,
    signals: &mut ShutdownSignals,
) -> Result<Option<ShutdownSignal>, DaemonError> {
    tokio::select! {
        result = engine.shutdown() => result.map(|()| None),
        signal = signals.recv() => Ok(Some(signal)),
    }
}

/// Write out the run records, giving up when a shutdown signal arrives. The exit code is that of
/// the run, whatever becomes of its records.
async fn flush_or_interrupt(recorder: &Recorder, signals: &mut ShutdownSignals) {
    tokio::select! {
        () = recorder.close() => {}
        _ = signals.recv() => recorder.warn_cut_off(),
    }
}

/// Run the task commands once and exit.
///
/// Ctrl+C, SIGTERM, and SIGHUP are handled for the whole run. A tokio signal handler never
/// restores the default disposition, and a terminal's SIGINT reaches neither a command's nor a
/// task's process group, since each runs in its own. During evaluation the evaluation's group is
/// signalled. During tasks the tasks' groups are, and a task released after the signal does not
/// start. Either way the run then ends with [`Interrupted`].
async fn run_tasks(config_path: &Path) -> Result<()> {
    logfmt::install_panic_hook();
    tracing::info!(
        pid = std::process::id(),
        parent_pid = std::os::unix::process::parent_id(),
        version = env!("CARGO_PKG_VERSION"),
        config = %config_path.display(),
        "running task commands"
    );

    let mut signals = ShutdownSignals::install()?;
    let cancel = CancelHandle::new();

    let load = Engine::load_task_only(config_path, cancel.clone());
    tokio::pin!(load);

    let mut engine = tokio::select! {
        loaded = &mut load => loaded?,
        signal = signals.recv() => {
            cancel.cancel();
            let unwind = TERMINATE_GRACE + Duration::from_secs(1);
            let _ = tokio::time::timeout(unwind, &mut load).await;

            return Err(Interrupted(signal).into());
        }
    };

    let recorder = Recorder::start(config_path, WriterKind::Task);
    engine.set_recorder(recorder.clone());
    let task_groups = engine.task_groups();

    let outcome = tokio::select! {
        outcome = async {
            engine.startup().await?;
            Ok::<bool, DaemonError>(engine.wait_for_tasks().await)
        } => Ok(outcome),
        signal = signals.recv() => Err(signal),
    };

    let success = match outcome {
        Ok(Ok(success)) => success,
        Ok(Err(e)) => {
            flush_or_interrupt(&recorder, &mut signals).await;

            return Err(e.into());
        }
        Err(signal) => {
            tracing::info!(%signal, "received shutdown signal");
            engine.mark_interrupted();
            task_groups.terminate();

            if tokio::time::timeout(TERMINATE_GRACE, engine.wait_for_tasks())
                .await
                .is_err()
            {
                task_groups.kill();
                let _ = tokio::time::timeout(KILL_GRACE, engine.wait_for_tasks()).await;
            }

            match shutdown_or_interrupt(&mut engine, &mut signals).await {
                Ok(Some(_)) => recorder.warn_cut_off(),
                _ => flush_or_interrupt(&recorder, &mut signals).await,
            }

            return Err(Interrupted(signal).into());
        }
    };

    // Shutdown still performs normal cleanup, even though task-only mode never starts daemons.
    // The signal handlers are still installed, so a second signal has to end the wait itself.
    let stopped = shutdown_or_interrupt(&mut engine, &mut signals).await;
    if let Ok(Some(signal)) = stopped {
        task_groups.kill();
        recorder.warn_cut_off();

        return Err(Interrupted(signal).into());
    }
    flush_or_interrupt(&recorder, &mut signals).await;
    stopped?;

    if !success {
        bail!("one or more tasks failed");
    }

    tracing::info!("all tasks completed");
    Ok(())
}

async fn run_daemon(
    config_path: &Path,
    socket_path: &Path,
    quiet: bool,
    log_format: LogFormat,
    lifeline: Lifeline,
) -> Result<()> {
    // Held for the daemon's life. A live daemon holds it however slowly it answers, so a second
    // one on this socket stops here.
    let lock = lock_socket(socket_path).await?;

    // A daemon from a zaz that takes no lock can still be live on the socket. An answer says so.
    // The bind refuses a socket whose server is there and does not answer.
    let check_timeout = Duration::from_secs(1);
    match tokio::time::timeout(check_timeout, Client::connect(socket_path)).await {
        Ok(Ok(mut client)) => {
            match tokio::time::timeout(check_timeout, client.request(&ApiRequest::Status)).await {
                Ok(Ok(_)) => {
                    return Err(DaemonError::AlreadyRunning {
                        socket: socket_path.to_path_buf(),
                    }
                    .into());
                }
                Ok(Err(e)) => {
                    tracing::debug!(error = %e, "socket did not answer (request failed)");
                }
                Err(_) => {
                    tracing::debug!("socket did not answer (request timed out)");
                }
            }
        }
        Ok(Err(e)) if e.is_refusal() => return Err(e.into()),
        Ok(Err(e)) => {
            tracing::debug!(error = %e, "no existing daemon (connect failed)");
        }
        Err(_) => {
            tracing::debug!("no existing daemon (connect timed out)");
        }
    }

    logfmt::install_panic_hook();
    tracing::info!(
        pid = std::process::id(),
        parent_pid = std::os::unix::process::parent_id(),
        version = env!("CARGO_PKG_VERSION"),
        config = %config_path.display(),
        socket = %socket_path.display(),
        supervised = lifeline.is_watched(),
        "starting daemon"
    );

    // Installed before anything is spawned, so a signal during the first load is held until the
    // forwarder below reads it.
    let signals = ShutdownSignals::install()?;

    // The daemon binds knowing only its config path. The config loads and evaluates off the loop,
    // so launchers get a `Starting` reply however long that takes, and a config that fails to load
    // leaves the daemon up for a fix and a reload.
    let (mut host, mut outcomes) = DaemonHost::new(config_path, !quiet, log_format)?;
    let (command_tx, mut command_rx) = mpsc::channel::<EngineCommand>(32);
    let (shutdown_tx, mut shutdown_rx) = mpsc::channel::<()>(1);
    let (triggered_tx, mut triggered_rx) = mpsc::channel::<()>(1);

    let triggers = tokio::spawn(forward_shutdown_triggers(
        signals,
        lifeline,
        command_tx.clone(),
        triggered_tx,
    ));

    // Start API server
    let server = Server::bind(socket_path, &lock, command_tx, shutdown_tx).await?;
    let replies = server.replies();
    let server_handle = tokio::spawn(async move {
        if let Err(e) = server.run().await {
            tracing::error!(error = %e, "server error");
        }
    });

    // The socket is this daemon's from here, so the record kept for it belongs to a run that is
    // over. A record is only ever left by a run that did not end cleanly.
    match RunRecord::path_for_socket(socket_path) {
        Some(run_record) => {
            if let Some(previous) = RunRecord::take(&run_record) {
                previous.report();
            }
            host.record_run_at(run_record);
        }
        None => tracing::warn!(
            "no state directory for the crash record: set XDG_STATE_HOME or HOME to an absolute \
             path. This daemon keeps no crash record"
        ),
    }

    host.record_runs(Recorder::start(config_path, WriterKind::Daemon));
    host.begin_first_load();

    tracing::info!("watching for file changes...");
    loop {
        tokio::select! {
            // A signal or the loss of the supervisor, once the host has answered its shutdown
            _ = triggered_rx.recv() => break,

            // Handle API commands
            Some(cmd) = command_rx.recv() => {
                host.handle_command(cmd).await;
            }

            // A load or reload finished evaluating
            Some(outcome) = outcomes.recv() => {
                host.finish_run(outcome, &mut command_rx).await;
            }

            // Tear down once a Shutdown response has been written to its client
            _ = shutdown_rx.recv() => {
                tracing::info!("shutting down: a client asked over the socket");
                break;
            }

            // Poll for file changes and check daemons
            _ = async {
                host.tick().await;
                tokio::time::sleep(Duration::from_millis(50)).await;
            } => {}
        }
    }

    // Cleanup
    server_handle.abort();
    triggers.abort();
    host.refuse_queued(&mut command_rx);
    let stopped = host.shutdown().await;
    replies.finish().await;
    stopped?;

    tracing::info!("shutdown complete");

    Ok(())
}

/// Turn the first shutdown signal, or the loss of the supervisor, into a shutdown request.
///
/// The request goes through the host's command channel, so a start or reload that is applying
/// answers it the way it answers a socket `Shutdown`, and stops waiting. The main loop may be
/// awaiting that apply, so it cannot watch the signals itself.
///
/// `triggered` fires only once the host has answered the request. The main loop then breaks with
/// the host already shutting down, whether it was idle or applying.
async fn forward_shutdown_triggers(
    mut signals: ShutdownSignals,
    mut lifeline: Lifeline,
    commands: mpsc::Sender<EngineCommand>,
    triggered: mpsc::Sender<()>,
) {
    tokio::select! {
        signal = signals.recv() => {
            tracing::info!(%signal, "shutting down: received a signal");
        }
        _ = lifeline.closed() => {
            tracing::warn!("shutting down: the supervisor that launched this daemon is gone");
        }
    }

    let (response_tx, response_rx) = oneshot::channel();
    let request = EngineCommand {
        request: ApiRequest::Shutdown,
        response_tx,
    };
    if commands.send(request).await.is_ok() {
        let _ = response_rx.await;
    }

    let _ = triggered.send(()).await;
}

async fn start_daemon_command(
    config_path: &Path,
    socket_path: &Path,
    given: &GivenFlags,
    debug: bool,
    daemon_log_file: Option<&Path>,
    daemon_output_log: &Path,
) -> Result<()> {
    let wait = StartupWait::default();
    if let Some(state) = find_daemon(socket_path).await? {
        return report_existing_daemon(socket_path, state, given, &wait).await;
    }

    tracing::info!(
        config = %config_path.display(),
        socket = %socket_path.display(),
        daemon_output_log = %daemon_output_log.display(),
        "starting daemon in background"
    );

    let mut handle = start_daemon_via_launcher(
        config_path,
        socket_path,
        debug,
        daemon_log_file,
        daemon_output_log,
    )?;

    // The wait has no fixed bound while the daemon answers `Starting`, so Ctrl+C is the way out.
    let outcome = tokio::select! {
        outcome = wait_for_startup(socket_path, Some(&mut handle), &wait) => outcome?,
        _ = tokio::signal::ctrl_c() => {
            if shut_down_spawned(socket_path, &mut handle).await {
                bail!("interrupted while the daemon was starting; it was shut down");
            }
            bail!(
                "interrupted while the daemon was starting; it was sent SIGTERM and is still running \
                 (pid {})",
                handle.id()
            );
        }
    };

    match outcome {
        StartupOutcome::Ready(_) => {
            outln!("daemon started (pid {})", handle.id());
            Ok(())
        }
        StartupOutcome::LoadFailed(error) => {
            print_load_error(&error);

            // A daemon whose first load failed has nothing useful running.
            shut_down_spawned(socket_path, &mut handle).await;
            bail!("daemon failed to load its configuration [{}]", error.code)
        }
        // A concurrent launch won the socket. Its daemon is reported like one found running.
        StartupOutcome::Lost => {
            let state = wait_for_winner(socket_path).await?;
            report_existing_daemon(socket_path, state, given, &wait).await
        }
        StartupOutcome::Crashed(status) => bail!(
            "daemon exited before becoming ready (status: {}); see {} for details",
            status,
            daemon_output_log.display()
        ),
        StartupOutcome::Hung { busy } => {
            let _ = handle.kill();
            bail!(
                "daemon did not become ready: it stopped answering for {}s{}; see {} for details",
                wait.hang_after.as_secs(),
                busy_note(busy),
                daemon_output_log.display()
            )
        }
    }
}

/// Report on a daemon the pre-check found already answering, waiting for it if it is starting.
/// This never shuts down a daemon it did not spawn.
async fn report_existing_daemon(
    socket_path: &Path,
    state: Box<DaemonState>,
    given: &GivenFlags,
    wait: &StartupWait,
) -> Result<()> {
    match wait_on_existing(socket_path, state, wait).await? {
        Existing::Settled(_) => {
            outln!("daemon already running (socket {})", socket_path.display());
            Ok(())
        }
        Existing::LoadFailed(error) => {
            print_load_error(&error);
            bail!(
                "daemon at {} failed to load its configuration [{}]; {}",
                socket_path.display(),
                error.code,
                given.load_error_advice()
            )
        }
        Existing::Hung { busy } => bail!(
            "daemon at {} stopped answering for {}s while starting{}",
            socket_path.display(),
            wait.hang_after.as_secs(),
            busy_note(busy)
        ),
    }
}

/// Fail naming each workspace member that did not start. The supervisor and the healthy members
/// stay running.
fn report_member_errors(state: &DaemonState) -> Result<()> {
    if state.member_errors.is_empty() {
        return Ok(());
    }

    for member in &state.member_errors {
        errln!("member {}: [{}]", member.member, member.error.code);
        for line in member.error.message.lines() {
            errln!("  {line}");
        }
    }

    let names: Vec<&str> = state
        .member_errors
        .iter()
        .map(|m| m.member.as_str())
        .collect();
    bail!(
        "{} workspace member(s) failed to start: {}; the supervisor and the healthy members are \
         still running",
        names.len(),
        names.join(", ")
    )
}

/// Build the argv that launches `zaz supervisor` for the workspace working set.
/// Mirrors [`build_daemon_args`] but forwards every member config so the
/// supervisor's boot loop can attach each one.
fn build_supervisor_args(
    config_paths: &[PathBuf],
    socket_path: &Path,
    debug: bool,
    log_file: Option<&Path>,
) -> Result<Vec<OsString>> {
    let mut args: Vec<OsString> = Vec::new();

    for config_path in config_paths {
        args.push(OsString::from("--config"));
        args.push(OsString::from(config_path.to_str().ok_or_else(|| {
            anyhow::anyhow!("config path is not valid utf-8")
        })?));
    }

    args.push(OsString::from("--socket"));
    args.push(OsString::from(socket_path.to_str().ok_or_else(|| {
        anyhow::anyhow!("socket path is not valid utf-8")
    })?));

    if debug {
        args.push(OsString::from("--debug"));
    }

    if let Some(path) = log_file {
        args.push(OsString::from("--log-file"));
        args.push(OsString::from(path.to_str().ok_or_else(|| {
            anyhow::anyhow!("log file path is not valid utf-8")
        })?));
    }

    args.push(OsString::from("supervisor"));
    args.push(OsString::from("--quiet"));

    Ok(args)
}

/// Report on a workspace supervisor found running, waiting for it if it is starting. This never
/// shuts down a supervisor it did not spawn.
async fn report_existing_supervisor(
    socket_path: &Path,
    state: Box<DaemonState>,
    wait: &StartupWait,
) -> Result<()> {
    match wait_on_existing(socket_path, state, wait).await? {
        Existing::Settled(state) => {
            outln!(
                "workspace supervisor already running (socket {})",
                socket_path.display()
            );
            report_member_errors(&state)
        }
        Existing::LoadFailed(error) => {
            print_load_error(&error);
            bail!("workspace supervisor failed to start [{}]", error.code)
        }
        Existing::Hung { busy } => bail!(
            "workspace supervisor at {} stopped answering for {}s while starting{}",
            socket_path.display(),
            wait.hang_after.as_secs(),
            busy_note(busy)
        ),
    }
}

/// Launch a workspace supervisor in the background, mirroring
/// [`start_daemon_command`]. The supervisor's own readiness is probed against
/// the workspace socket; member children come up under it.
async fn start_supervisor_command(
    config_paths: &[PathBuf],
    socket_path: &Path,
    debug: bool,
    daemon_log_file: Option<&Path>,
    daemon_output_log: &Path,
) -> Result<()> {
    let wait = StartupWait::default();
    if let Some(state) = find_daemon(socket_path).await? {
        return report_existing_supervisor(socket_path, state, &wait).await;
    }

    tracing::info!(
        members = config_paths.len(),
        socket = %socket_path.display(),
        daemon_output_log = %daemon_output_log.display(),
        "starting workspace supervisor in background"
    );

    let exe = resolve_autostart_executable()?;
    let args = build_supervisor_args(config_paths, socket_path, debug, daemon_log_file)?;
    let mut launcher = daemon_launcher(exe, daemon_output_log);
    launcher.args(args);
    let mut handle = launcher.launch()?;

    // The supervisor binds its control socket before it attaches any member, and its aggregate
    // status is `Starting` until every member has settled. The wait follows the same rule as
    // `zaz start`: no fixed bound while the supervisor keeps answering `Starting`.
    let outcome = tokio::select! {
        outcome = wait_for_startup(socket_path, Some(&mut handle), &wait) => outcome?,
        _ = tokio::signal::ctrl_c() => {
            if shut_down_spawned(socket_path, &mut handle).await {
                bail!("interrupted while the workspace was starting; it was shut down");
            }
            bail!(
                "interrupted while the workspace was starting; it was sent SIGTERM and is still running \
                 (pid {})",
                handle.id()
            );
        }
    };

    match outcome {
        StartupOutcome::Ready(state) => {
            outln!("workspace supervisor started (pid {})", handle.id());
            report_member_errors(&state)
        }
        StartupOutcome::LoadFailed(error) => {
            print_load_error(&error);
            shut_down_spawned(socket_path, &mut handle).await;
            bail!("workspace supervisor failed to start [{}]", error.code)
        }
        // A concurrent launch won the socket. Its supervisor is reported like one found running.
        StartupOutcome::Lost => {
            let state = wait_for_winner(socket_path).await?;
            report_existing_supervisor(socket_path, state, &wait).await
        }
        StartupOutcome::Crashed(status) => bail!(
            "supervisor exited before becoming ready (status: {}); see {} for details",
            status,
            daemon_output_log.display()
        ),
        StartupOutcome::Hung { busy } => {
            // NOTE: nothing reaps the member daemons the wedged supervisor already spawned.
            // Each one shuts itself down once the supervisor is gone, since the kill closes the
            // pipe it watches.
            let _ = handle.kill();
            bail!(
                "supervisor did not become ready: it stopped answering for {}s{}; see {} for details",
                wait.hang_after.as_secs(),
                busy_note(busy),
                daemon_output_log.display()
            )
        }
    }
}

/// Connect for a query command. A missing daemon prints on stdout and exits 3, since "not
/// running" is an answer to a query and not a failure. `preamble` prints before that block.
async fn connect_for_query(
    target: &DaemonTarget,
    given: &GivenFlags,
    preamble: &str,
) -> Result<Client> {
    match Client::connect(target.socket()).await {
        Ok(client) => Ok(client),
        Err(e) if e.is_refusal() => Err(e.into()),
        Err(_) => {
            if let Some(closed) = closed_daemon(target.socket()) {
                return Err(closed);
            }

            // The "no daemon" path lands on stdout per ZAZ-005 query-command semantics, and the
            // process exits 3 via `StatusNotRunning`.
            out!("{preamble}");
            print_no_daemon(&NoDaemon::new(target, given), NoDaemonHint::Show);
            Err(StatusNotRunning.into())
        }
    }
}

async fn show_status(target: &DaemonTarget, given: &GivenFlags, timestamps: bool) -> Result<()> {
    let client_version = status_view::client_version_line(zaz_daemon::VERSION);
    let mut client = connect_for_query(target, given, &client_version).await?;

    let response = client.request(&ApiRequest::Status).await?;
    match response {
        ApiResponse::Status { state } => {
            // Stamped after the reply so a slow daemon does not age its own answer.
            let now = EpochMillis::now();
            out!(
                "{client_version}{}",
                status_view::render_status(&state, now, &chrono::Local, timestamps, given)
            );
            Ok(())
        }
        other => handle_daemon_response(other, "status request", ""),
    }
}

/// Print the key names the running config loaded, never values.
async fn show_env(
    target: &DaemonTarget,
    given: &GivenFlags,
    group: Option<String>,
    project: Option<String>,
) -> Result<()> {
    const VERB: &str = "show-env request";

    let mut client = connect_for_query(target, given, "").await?;

    // Only these two forms read differently in a workspace. Any other is sent as typed, so a daemon
    // too old to say what it is still answers it.
    let slashed = group.as_deref().is_some_and(|name| name.contains('/'));
    let (project, group) = if project.is_some() || slashed {
        match probe_kind(&mut client).await? {
            DaemonKind::Single { config_path } => {
                if project.is_some() {
                    return Err(project_outside_workspace(target, &config_path, VERB));
                }
                (None, group)
            }
            DaemonKind::Supervisor => match group {
                Some(name) => {
                    let (project, name) = resolve_member_target(project, name)
                        .map_err(|message| anyhow::anyhow!("{VERB} failed: {message}"))?;
                    (Some(project), Some(name))
                }
                None => (project, None),
            },
        }
    } else {
        (project, group)
    };

    match client.request(&ApiRequest::GetEnv { project }).await? {
        ApiResponse::Env { report } => {
            out!("{}", env_view::render(&report, group.as_deref(), given)?);
            Ok(())
        }
        ApiResponse::Error { message }
            if zaz_daemon::is_unknown_request_error(&message, "get_env") =>
        {
            // The advice needs the config only when none was given.
            let daemon = if given.configs.is_empty() {
                probe_kind(&mut client).await.ok()
            } else {
                None
            };

            Err(OldDaemon {
                cause: McpError::DaemonTooOld {
                    feature: "the loaded environment report",
                },
                advice: given.old_daemon_advice(daemon.as_ref()),
            }
            .into())
        }
        other => handle_daemon_response(other, VERB, ""),
    }
}

/// A daemon that predates a request, with how to replace it.
#[derive(Debug)]
struct OldDaemon {
    cause: McpError,
    advice: String,
}

impl fmt::Display for OldDaemon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.cause.fmt(f)
    }
}

impl std::error::Error for OldDaemon {}

/// The command that would replace the daemon at `socket_path`, for a TUI that finds it too old.
///
/// The daemon is asked for its config only when a socket was given alone.
async fn restart_command_for(socket_path: &Path, given: &GivenFlags) -> String {
    let is_asked = given.socket.is_some() && given.configs.is_empty();
    let ask = async {
        let mut client = Client::connect(socket_path).await.ok()?;
        probe_kind(&mut client).await.ok()
    };
    let daemon = if is_asked {
        let answer = tokio::time::timeout(Duration::from_secs(1), ask).await;
        answer.ok().flatten()
    } else {
        None
    };

    given.restart_command(daemon.as_ref())
}

/// A `group` of `None` stands for `--all`. clap requires exactly one of the two, and takes no
/// `project` with `--all`.
async fn restart_group(
    target: &DaemonTarget,
    given: &GivenFlags,
    group: Option<String>,
    project: Option<String>,
) -> Result<()> {
    let scoped = project.is_some();
    let request = group_restart_request(group, project);
    send_restart(target, given, request, scoped, "restart-group").await
}

async fn restart_process(
    target: &DaemonTarget,
    given: &GivenFlags,
    group: String,
    process: String,
    project: Option<String>,
) -> Result<()> {
    let scoped = project.is_some();
    let request = ApiRequest::RestartProcess {
        group,
        process,
        project,
    };
    send_restart(target, given, request, scoped, "restart-process").await
}

/// The request that restarts `group`, or every group when there is none.
fn group_restart_request(group: Option<String>, project: Option<String>) -> ApiRequest {
    match group {
        Some(name) => ApiRequest::RestartGroup { name, project },
        None => ApiRequest::RestartAll,
    }
}

/// `scoped` says that `request` names a project. A daemon outside a workspace ignores that field
/// and would restart its own group of the same name, so such a request is refused before it is sent.
async fn send_restart(
    target: &DaemonTarget,
    given: &GivenFlags,
    request: ApiRequest,
    scoped: bool,
    verb: &str,
) -> Result<()> {
    let mut client = connect_or_no_daemon(target, given).await?;
    if scoped {
        if let DaemonKind::Single { config_path } = probe_kind(&mut client).await? {
            return Err(project_outside_workspace(target, &config_path, verb));
        }
    }

    let response = client.request(&request).await?;
    if let ApiResponse::Error { message } = &response {
        if message.contains("[first_load_failed]") {
            return Err(FirstLoadFailed(format!("{verb} failed: {message}")).into());
        }
    }
    handle_daemon_response(response, verb, "OK")
}

/// A daemon refused a restart because its first load failed, so it has nothing to restart. The
/// daemon does not know which flags reach it, so [`error_hint`] adds the command that does.
#[derive(Debug)]
struct FirstLoadFailed(String);

impl fmt::Display for FirstLoadFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FirstLoadFailed {}

fn project_outside_workspace(
    target: &DaemonTarget,
    config_path: &str,
    verb: &str,
) -> anyhow::Error {
    anyhow::anyhow!(
        "{verb} failed: --project names a project of a workspace, and the daemon at {} serves only \
         {config_path}; pass the workspace's socket with --socket. Without --project, this command \
         acts on {config_path}",
        target.socket().display()
    )
}

/// What a stop found at a socket.
enum StopOutcome {
    /// No daemon runs there. One that was already stopping has exited.
    NotRunning,

    /// A daemon agreed to stop. One that held its lock has exited.
    Stopped(StoppedDaemon),
}

/// A daemon that agreed to stop.
struct StoppedDaemon {
    /// What its socket's lock read while it still answered.
    lock: LockProbe,

    /// The connection it agreed on, which it closes as it exits.
    client: Client,

    wait: StopWait,
}

async fn stop_daemon(target: &DaemonTarget, wait_timeout: Option<Duration>) -> Result<()> {
    if matches!(
        stop_running(target, wait_timeout).await?,
        StopOutcome::NotRunning
    ) {
        // Idempotent: a stop that finds no daemon exits 0.
        let no_daemon = NoDaemon::new(target, &GivenFlags::default());
        print_no_daemon(&no_daemon, NoDaemonHint::Omit);
    }

    Ok(())
}

/// Ask the daemon at `target` to shut down, and wait for one that holds its lock to exit.
async fn stop_running(
    target: &DaemonTarget,
    wait_timeout: Option<Duration>,
) -> Result<StopOutcome> {
    let mut wait = StopWait::begin(wait_timeout);
    let Some(mut client) = connect_to_stop(target.socket(), &wait).await? else {
        return Ok(StopOutcome::NotRunning);
    };

    // A daemon that answers while its lock is free takes none.
    let lock = DaemonLock::probe(target.socket());

    // Read before the request. Once the daemon exits, the next one may already hold the lock.
    let holder = LockHolder::read(target.socket()).filter(|_| lock == LockProbe::Held);

    match request_stop(&mut client, target.socket(), holder, &wait).await? {
        Some(response) => {
            // A daemon or supervisor from an older zaz may name no budget, and gets the plain wait.
            if let ApiResponse::Ok {
                stop_budget_ms: Some(budget),
                ..
            } = &response
            {
                wait.allow(Duration::from_millis(*budget));
            }
            handle_daemon_response(response, "stop", "Shutdown initiated")?;
        }
        None => outln!("shutting down"),
    }

    // The daemon holds its socket's lock until it exits, so a start right after a stop has to
    // wait that long anyway. Waiting here makes the stop mean the daemon is gone.
    if let Some(holder) = holder {
        wait_for_holder_exit(target.socket(), holder, &wait).await?;
    }

    Ok(StopOutcome::Stopped(StoppedDaemon { lock, client, wait }))
}

/// A restart that failed, with what it left behind. It keeps the chain of its cause, so the error
/// printer still finds that error's hint.
#[derive(Debug)]
struct RestartFailed {
    cause: anyhow::Error,
    outcome: &'static str,
}

impl fmt::Display for RestartFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}; {}", self.cause, self.outcome)
    }
}

impl std::error::Error for RestartFailed {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.cause.as_ref())
    }
}

/// `zaz restart`: `zaz stop` followed by `zaz start`, with these differences.
///
/// - Every config has to pass `zaz check` before anything stops.
/// - A stopped daemon that holds no lock has to exit in time too, or nothing starts.
/// - With two or more configs it stops the workspace socket, where `zaz stop` takes one config.
async fn restart_daemon(
    launch: &Launch,
    given: &GivenFlags,
    wait_timeout: Option<Duration>,
) -> Result<()> {
    check_before_restart(launch.configs())?;

    stop_for_restart(&launch.target(), wait_timeout)
        .await
        .map_err(|cause| RestartFailed {
            cause,
            outcome: "no new daemon was started",
        })?;

    if let Err(cause) = launch.start(given).await {
        if !confirm_no_daemon(launch.target().socket()).await {
            return Err(cause);
        }

        return Err(RestartFailed {
            cause,
            outcome: "no daemon is running",
        }
        .into());
    }

    Ok(())
}

/// Run the check of `zaz check` on every config, and report each one that fails it.
fn check_before_restart(configs: &[PathBuf]) -> Result<()> {
    let mut failed = false;
    for config in configs {
        let check = ConfigCheck::run(config)?;
        if !check.is_valid() {
            check.print_text();
            failed = true;
        }
    }

    if failed {
        bail!("configuration validation failed; no daemon was stopped or started");
    }

    Ok(())
}

/// Stop the daemon a restart replaces, if one runs, and leave its socket free for the next one.
async fn stop_for_restart(target: &DaemonTarget, wait_timeout: Option<Duration>) -> Result<()> {
    // Found before the request, so a file that replaces it reads as a new one.
    let old_socket = SocketFile::find(target.socket());

    let StopOutcome::Stopped(mut stopped) = stop_running(target, wait_timeout).await? else {
        return Ok(());
    };

    // The stop has already waited for a daemon that holds its lock.
    if stopped.lock != LockProbe::Held {
        wait_for_unlocked_exit(&mut stopped.client, target.socket(), &stopped.wait).await?;

        if let Some(old_socket) = old_socket? {
            wait_for_socket_release(target.socket(), old_socket).await?;
        }
    }

    Ok(())
}

/// Whether nothing serves `socket_path` and no daemon holds its lock. A start that failed has often
/// just killed its daemon, which takes a moment to exit, so this looks for up to a second.
async fn confirm_no_daemon(socket_path: &Path) -> bool {
    for _ in 0..40 {
        let unserved = matches!(Client::connect(socket_path).await, Err(e) if !e.is_refusal());
        if unserved && DaemonLock::probe(socket_path) == LockProbe::Free {
            return true;
        }

        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    false
}

async fn reload_config(target: &DaemonTarget, given: &GivenFlags) -> Result<()> {
    let mut client = connect_or_no_daemon(target, given).await?;
    let response = client.request(&ApiRequest::ReloadConfig).await?;
    handle_daemon_response(response, "reload", "Configuration reloaded")
}

/// What `zaz check` found in one config file.
struct ConfigCheck {
    /// The config's absolute path, which every message names.
    path: PathBuf,
    loaded: Result<LoadedCheck, ConfigError>,
}

/// What `zaz check` looked at beyond the load of a config that loads.
struct LoadedCheck {
    env_files: EnvFileCheck,

    /// The sources whose files the file system names differently.
    misspelled: Vec<zaz_daemon::MisspelledSource>,

    /// The `env_command`s the config declares, which check never runs.
    not_run: Vec<zaz_config::EnvCommandSource>,
}

impl ConfigCheck {
    fn run(config_path: &Path) -> Result<Self> {
        let path = zaz_config::absolute_config_path(config_path)?;
        let loaded = zaz_config::load(&path).map(|config| LoadedCheck {
            env_files: check_env_files(&config, &path),
            misspelled: zaz_daemon::misspelled_sources(
                &config,
                path.parent().unwrap_or(Path::new(".")),
            ),
            not_run: zaz_config::env_command_sources(
                &config,
                path.parent().unwrap_or(Path::new(".")),
            ),
        });

        Ok(Self { path, loaded })
    }

    fn is_valid(&self) -> bool {
        matches!(&self.loaded, Ok(loaded) if loaded.env_files.errors.is_empty())
    }

    /// The error a failed check ends with.
    fn failure(&self) -> &'static str {
        match &self.loaded {
            Ok(_) | Err(ConfigError::Validation(_)) => "configuration validation failed",
            Err(_) => "configuration parse failed",
        }
    }

    /// Print the findings for a reader: `OK` or each error, then what was not evaluated.
    fn print_text(&self) {
        use yansi::{Condition, Paint};

        let config_path = &self.path;
        let valid = self.is_valid();

        // `OK` goes to stdout and every error to stderr, so each has its own condition.
        let out = Condition::cached(color_for(std::io::stdout()));
        let err = Condition::cached(color_for(std::io::stderr()));

        match &self.loaded {
            Ok(LoadedCheck {
                env_files,
                misspelled,
                not_run,
            }) => {
                if valid {
                    outln!(
                        "{}: {}",
                        config_path.display(),
                        "OK".green().bold().whenever(out)
                    );
                } else {
                    for error in &env_files.errors {
                        errln!(
                            "{}: {}: {}",
                            config_path.display().bold().whenever(err),
                            "error".red().bold().whenever(err),
                            error.message()
                        );

                        if let Some(hint) = error.hint() {
                            errln!(
                                "               {}: {}",
                                "hint".cyan().bold().whenever(err),
                                hint
                            );
                        }
                        errln!();
                    }

                    let count = env_files.errors.len();
                    let plural = if count == 1 { "error" } else { "errors" };
                    errln!(
                        "{} {} {} in {}",
                        "Found".red().bold().whenever(err),
                        count.red().bold().whenever(err),
                        plural.red().bold().whenever(err),
                        config_path.display().bold().whenever(err)
                    );
                }

                for source in misspelled {
                    errln!("note: {source}");
                }

                if !env_files.missing.is_empty() {
                    let missing: Vec<String> = env_files
                        .missing
                        .iter()
                        .map(|e| format!("{} {}", e.field, e.path.display()))
                        .collect();
                    errln!("note: not evaluated, file missing: {}", missing.join(", "));
                }

                if !env_files.not_read.is_empty() {
                    let not_read: Vec<String> = env_files
                        .not_read
                        .iter()
                        .map(|n| format!("{} {} ({})", n.field, n.path.display(), n.reason))
                        .collect();
                    errln!("note: not evaluated, not read: {}", not_read.join(", "));
                }

                if !not_run.is_empty() {
                    let not_run: Vec<String> = not_run
                        .iter()
                        .map(|source| format!("{} `{}`", source.field, source.command))
                        .collect();
                    errln!("note: not evaluated, not run: {}", not_run.join(", "));
                }
            }

            Err(ConfigError::Validation(validation_errors)) => {
                let error_count = validation_errors.len();

                // Pretty print each error with colors
                for error in validation_errors.iter() {
                    // Format: "path:line:column: error: message" or "path: error: message"
                    if let Some(span) = &error.span {
                        err!(
                            "{}:{}:{}: ",
                            config_path.display().bold().whenever(err),
                            span.line.cyan().whenever(err),
                            span.column.cyan().whenever(err)
                        );
                    } else {
                        err!("{}: ", config_path.display().bold().whenever(err));
                    }
                    errln!("{}: {}", "error".red().bold().whenever(err), error.kind);

                    if let Some(hint) = &error.hint {
                        errln!(
                            "               {}: {}",
                            "hint".cyan().bold().whenever(err),
                            hint
                        );
                    }
                    errln!();
                }

                let plural = if error_count == 1 { "error" } else { "errors" };
                errln!(
                    "{} {} {} in {}",
                    "Found".red().bold().whenever(err),
                    error_count.red().bold().whenever(err),
                    plural.red().bold().whenever(err),
                    config_path.display().bold().whenever(err)
                );
            }

            Err(e) => {
                // Non-validation errors (parse errors, IO errors, etc.)
                errln!(
                    "{}: {}: {}",
                    config_path.display().bold().whenever(err),
                    "error".red().bold().whenever(err),
                    e
                );
                errln!(
                    "\n{} in {}",
                    "Found 1 error".red().bold().whenever(err),
                    config_path.display().bold().whenever(err)
                );
            }
        }
    }

    /// Print the findings as one JSON object, for tooling.
    fn print_json(&self) -> Result<()> {
        use serde::Serialize;
        use zaz_config::ValidationErrors;

        #[derive(Serialize)]
        struct CheckResult {
            valid: bool,
            path: String,
            errors: Vec<CheckError>,
            /// Sources check did not evaluate. They are never errors.
            #[serde(skip_serializing_if = "Option::is_none")]
            not_evaluated: Option<NotEvaluated>,
            /// Sources that are found here and not on a file system that tells their two
            /// spellings apart. They are never errors.
            #[serde(skip_serializing_if = "Option::is_none")]
            misspelled: Option<Vec<Misspelled>>,
        }

        #[derive(Serialize)]
        struct Misspelled {
            field: String,
            path: String,
            file: String,
            reason: String,
        }

        #[derive(Serialize)]
        struct NotEvaluated {
            /// `env_file`s that do not exist, which check cannot tell from a mistyped path.
            missing: Vec<MissingSource>,
            /// `env_file`s that check leaves unopened, since opening them has side effects.
            not_read: Vec<NotReadSource>,
            /// `env_command`s that check never runs, since running them has side effects.
            not_run: Vec<NotRunSource>,
        }

        #[derive(Serialize)]
        struct NotRunSource {
            field: String,
            command: String,
        }

        #[derive(Serialize)]
        struct MissingSource {
            field: String,
            path: String,
        }

        #[derive(Serialize)]
        struct NotReadSource {
            field: String,
            path: String,
            reason: String,
        }

        #[derive(Serialize)]
        struct CheckError {
            #[serde(skip_serializing_if = "Option::is_none")]
            line: Option<usize>,
            #[serde(skip_serializing_if = "Option::is_none")]
            column: Option<usize>,
            message: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            hint: Option<String>,
            code: String,
        }

        // Helper to convert validation errors to CheckErrors
        fn validation_errors_to_check_errors(errors: &ValidationErrors) -> Vec<CheckError> {
            errors
                .iter()
                .map(|e| CheckError {
                    line: e.span.as_ref().map(|s| s.line),
                    column: e.span.as_ref().map(|s| s.column),
                    message: e.kind.to_string(),
                    hint: e.hint.clone(),
                    code: e.code().to_string(),
                })
                .collect()
        }

        let path = self.path.display().to_string();
        let result = match &self.loaded {
            Ok(LoadedCheck {
                env_files,
                misspelled,
                not_run,
            }) => CheckResult {
                valid: self.is_valid(),
                path,
                errors: env_files
                    .errors
                    .iter()
                    .map(|e| CheckError {
                        line: None,
                        column: None,
                        message: e.message(),
                        hint: e.hint().map(str::to_string),
                        code: e.code().to_string(),
                    })
                    .collect(),
                not_evaluated: Some(NotEvaluated {
                    missing: env_files
                        .missing
                        .iter()
                        .map(|e| MissingSource {
                            field: e.field.clone(),
                            path: e.path.display().to_string(),
                        })
                        .collect(),
                    not_read: env_files
                        .not_read
                        .iter()
                        .map(|n| NotReadSource {
                            field: n.field.clone(),
                            path: n.path.display().to_string(),
                            reason: n.reason.to_string(),
                        })
                        .collect(),
                    not_run: not_run
                        .iter()
                        .map(|source| NotRunSource {
                            field: source.field.clone(),
                            command: source.command.clone(),
                        })
                        .collect(),
                }),
                misspelled: Some(
                    misspelled
                        .iter()
                        .map(|source| {
                            let (form, elsewhere) = source.difference();

                            Misspelled {
                                field: source.field.clone(),
                                path: source.path.display().to_string(),
                                file: source.file.display().to_string(),
                                reason: format!(
                                    "spelled in {form} than the file, so it is not found on \
                                     {elsewhere}"
                                ),
                            }
                        })
                        .collect(),
                ),
            },
            Err(ConfigError::Validation(validation_errors)) => CheckResult {
                valid: false,
                path,
                errors: validation_errors_to_check_errors(validation_errors),
                not_evaluated: None,
                misspelled: None,
            },
            Err(e) => CheckResult {
                valid: false,
                path,
                errors: vec![CheckError {
                    line: None,
                    column: None,
                    message: e.to_string(),
                    hint: None,
                    code: e.code().to_string(),
                }],
                not_evaluated: None,
                misspelled: None,
            },
        };

        outln!("{}", serde_json::to_string(&result)?);
        Ok(())
    }
}

fn check_config(config_path: &Path, json_output: bool) -> Result<()> {
    let check = ConfigCheck::run(config_path)?;
    if json_output {
        check.print_json()?;
    } else {
        check.print_text();
    }

    if !check.is_valid() {
        bail!(check.failure());
    }

    Ok(())
}

/// What `zaz check` found in the `env_file`s a config declares.
struct EnvFileCheck {
    /// Files that exist and failed to load, with the same codes the daemon reports.
    errors: Vec<zaz_config::EnvFileError>,
    /// Files that do not exist. Check cannot tell a gitignored `.env` from a mistyped path.
    missing: Vec<zaz_config::EnvFileError>,
    /// Files check left unopened. Opening a named pipe blocks, and draining a one-shot pipe uses
    /// up what the daemon needs.
    not_read: Vec<zaz_config::EnvFileNotRead>,
}

/// Parse every `env_file` of a config that exists, with the reader the daemon uses.
///
/// Check has no side effects, so a file that is not a regular file is never opened.
/// `config_path` must be absolute, as it is for the daemon.
fn check_env_files(config: &zaz_config::Config, config_path: &Path) -> EnvFileCheck {
    let reads = zaz_config::read_env_files(
        config,
        config_path,
        zaz_config::SpecialFiles::Skip,
        None,
        |_, _| {},
    );

    let (missing, errors) = reads
        .errors
        .into_iter()
        .partition(|e| matches!(e.kind, zaz_config::EnvFileErrorKind::Missing));

    EnvFileCheck {
        errors,
        missing,
        not_read: reads.not_read,
    }
}

fn show_ignores() -> Result<()> {
    outln!("Default ignore patterns:");
    for pattern in zaz_watch::default_ignores() {
        outln!("  {}", pattern);
    }

    Ok(())
}

fn generate_completions(shell: clap_complete::Shell) -> Result<()> {
    use clap::CommandFactory;

    let mut cmd = Cli::command();
    let bin_name = cmd.get_name().to_string();
    // `generate` panics on a failed write, so it gets a buffer.
    let mut script = Vec::new();
    clap_complete::generate(shell, &mut cmd, bin_name, &mut script);
    output::stdout(&script);
    Ok(())
}

fn generate_man(command: Option<&str>) -> Result<()> {
    use clap::CommandFactory;

    let root = Cli::command();
    let bin_name = root.get_name().to_string();
    let (cmd, title) = match command {
        None => (root, bin_name),
        Some(name) => {
            let Some(sub) = root.find_subcommand(name) else {
                bail!("unknown subcommand: {name}");
            };
            // `name` may be an alias. The page is titled for the command itself.
            let title = format!("{bin_name}-{}", sub.get_name());
            (sub.clone(), title)
        }
    };

    let mut page = Vec::new();
    clap_mangen::Man::new(cmd)
        .title(title.to_uppercase())
        .render(&mut page)?;
    output::stdout(&page);
    Ok(())
}

pub(crate) fn resolve_autostart_executable() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("CARGO_BIN_EXE_zaz") {
        return Ok(PathBuf::from(path));
    }

    Ok(autostart_executable_for(std::env::current_exe()?))
}

/// A binary named `zaz` launches itself. Any other name is a Cargo unit-test binary, such as
/// `zaz-<hash>`, which must launch the `zaz` binary Cargo built in the same profile directory.
///
/// Cargo's layout for test binaries is not stable: it was `<profile>/deps/`, and since 1.100 it is
/// `<profile>/build/<pkg>/<hash>/out/`. The nearest ancestor holding a `zaz` file is the profile
/// directory in both, so the lookup does not encode either layout.
fn autostart_executable_for(current_exe: PathBuf) -> PathBuf {
    let name = env!("CARGO_PKG_NAME");
    if current_exe.file_stem().and_then(|stem| stem.to_str()) == Some(name) {
        return current_exe;
    }

    current_exe
        .ancestors()
        .skip(1)
        .map(|dir| {
            dir.join(name)
                .with_extension(std::env::consts::EXE_EXTENSION)
        })
        .find(|candidate| candidate.is_file())
        .unwrap_or(current_exe)
}

pub(crate) fn build_daemon_args(
    config_path: &Path,
    socket_path: &Path,
    debug: bool,
    log_file: Option<&Path>,
) -> Result<Vec<OsString>> {
    let mut args: Vec<OsString> = Vec::new();

    args.push(OsString::from("--config"));
    args.push(OsString::from(config_path.to_str().ok_or_else(|| {
        anyhow::anyhow!("config path is not valid utf-8")
    })?));
    args.push(OsString::from("--socket"));
    args.push(OsString::from(socket_path.to_str().ok_or_else(|| {
        anyhow::anyhow!("socket path is not valid utf-8")
    })?));

    if debug {
        args.push(OsString::from("--debug"));
    }

    if let Some(path) = log_file {
        args.push(OsString::from("--log-file"));
        args.push(OsString::from(path.to_str().ok_or_else(|| {
            anyhow::anyhow!("log file path is not valid utf-8")
        })?));
    }

    // The old name of `run-daemon`. A supervisor or client can launch a binary of another version
    // than its own, in either direction, and every version knows this one.
    args.push(OsString::from("daemon"));
    args.push(OsString::from("--quiet"));

    Ok(args)
}

fn daemon_launcher(exe: PathBuf, output_log: &Path) -> DaemonLauncher {
    let mut launcher = DaemonLauncher::new(exe, output_log);
    for (key, value) in launch_envs(output_log) {
        launcher.env(key, value);
    }

    launcher
}

/// What a launched daemon gets over the environment it inherits.
#[cfg(not(test))]
fn launch_envs(_output_log: &Path) -> Vec<(&'static str, PathBuf)> {
    Vec::new()
}

/// A daemon that a unit test launches takes its state and user config from beside its output log,
/// which is in the test's own temporary directory. It would otherwise read and write those of
/// whoever runs the suite.
#[cfg(test)]
fn launch_envs(output_log: &Path) -> Vec<(&'static str, PathBuf)> {
    let dir = output_log.parent().unwrap_or(output_log);

    vec![
        ("XDG_STATE_HOME", dir.join("state")),
        ("XDG_CONFIG_HOME", dir.join("config")),
    ]
}

pub(crate) fn start_daemon_via_launcher(
    config_path: &Path,
    socket_path: &Path,
    debug: bool,
    log_file: Option<&Path>,
    output_log: &Path,
) -> Result<LaunchHandle> {
    let exe = resolve_autostart_executable()?;
    let args = build_daemon_args(config_path, socket_path, debug, log_file)?;
    let mut launcher = daemon_launcher(exe, output_log);
    launcher.args(args);
    Ok(launcher.launch()?)
}

/// Launch a daemon that lives only as long as the returned handle's owner does.
///
/// The daemon shuts itself down once the handle is dropped or this process exits, however it
/// exits. A workspace supervisor launches its members this way, so a supervisor that is killed
/// outright does not leave them running.
pub(crate) fn start_owned_daemon_via_launcher(
    config_path: &Path,
    socket_path: &Path,
    debug: bool,
    output_log: &Path,
) -> Result<LaunchHandle> {
    let exe = resolve_autostart_executable()?;
    let mut args = build_daemon_args(config_path, socket_path, debug, None)?;
    args.push(OsString::from("--exit-when-stdin-closes"));

    let mut launcher = daemon_launcher(exe, output_log);
    launcher.lifeline().args(args);
    Ok(launcher.launch()?)
}

async fn run_tui(
    config_path: &Path,
    target: &DaemonTarget,
    given: &GivenFlags,
    options: &TuiOptions,
    debug: bool,
    daemon_log_file: Option<&Path>,
    daemon_output_log: &Path,
) -> Result<()> {
    let socket_path = target.socket();
    tracing::info!(
        config = %config_path.display(),
        style = ?options.style,
        "starting TUI"
    );
    tracing::debug!(
        config = %config_path.display(),
        socket = %socket_path.display(),
        no_autostart = options.no_autostart,
        stop_on_exit = options.stop_on_exit,
        disable_animations = options.disable_animations,
        daemon_log_file = daemon_log_file.map(|path| path.display().to_string()),
        daemon_output_log = %daemon_output_log.display(),
        "resolved TUI startup options"
    );

    // A TUI that will not launch a daemon opens whatever it finds, and shows the connection's state.
    // One that would launch fails on a daemon that is stuck, since the launch could only lose to it.
    //
    // A TUI that opened on a refusal could only show it, and a daemon started for it would be
    // refused too.
    let daemon_running = if options.no_autostart {
        match check_daemon_availability(socket_path, Duration::from_secs(1)).await {
            DaemonAvailability::Refused(e) => return Err(e.into()),
            availability => availability.is_responding(),
        }
    } else {
        find_daemon(socket_path).await?.is_some()
    };
    tracing::debug!(
        socket = %socket_path.display(),
        daemon_running,
        "looked for a daemon on the resolved socket"
    );

    if !daemon_running && !options.no_autostart {
        // The daemon about to launch would die on an invalid config, and the TUI would then sit at
        // `Connecting...` with the cause buried in the daemon's output log. Surface it here.
        //
        // An already-running daemon is attached to without this check. A config that is broken
        // mid-edit is reported by that daemon's reload instead.
        // `report_error` prints only the outermost message, so it repeats the cause after the path.
        // The `ConfigError` stays in the chain for `error_hint`.
        if let Err(e) = zaz_config::load(config_path) {
            let message = format!("invalid config {}: {e}", config_path.display());
            return Err(anyhow::Error::new(e).context(message));
        }

        tracing::info!(
            socket = %socket_path.display(),
            daemon_log_file = daemon_log_file.map(|path| path.display().to_string()),
            daemon_output_log = %daemon_output_log.display(),
            "auto-starting daemon in background"
        );

        match start_daemon_via_launcher(
            config_path,
            socket_path,
            debug,
            daemon_log_file,
            daemon_output_log,
        ) {
            Ok(mut handle) => {
                tracing::debug!(
                    socket = %socket_path.display(),
                    pid = handle.id(),
                    "daemon subprocess spawned, waiting for readiness"
                );
                // The TUI renders whatever the daemon reports, `Starting` and a load error
                // included, so it returns on the first reply and leaves the daemon up.
                match wait_for_first_reply(socket_path, &mut handle, 20, Duration::from_millis(100))
                    .await
                {
                    Ok(FirstReply::Replied(state)) => log_first_reply(socket_path, &state, given),
                    // A concurrent `zaz` or `zaz start` won the socket. Attach to the winner.
                    Ok(FirstReply::Lost) => {
                        wait_for_winner(socket_path).await?;

                        tracing::debug!(
                            socket = %socket_path.display(),
                            "auto-started daemon lost the socket to another daemon; attaching"
                        );
                    }
                    Ok(FirstReply::Crashed(status)) => bail!(
                        "daemon exited before becoming ready (status: {}); see {} for details",
                        status,
                        daemon_output_log.display()
                    ),
                    Ok(FirstReply::Timeout { busy }) => {
                        tracing::warn!(
                            server_busy = busy,
                            socket = %socket_path.display(),
                            output_log = %daemon_output_log.display(),
                            "auto-started daemon may not be ready after 2s"
                        );
                    }
                    Err(e)
                        if e.downcast_ref::<DaemonError>()
                            .is_some_and(DaemonError::is_refusal) =>
                    {
                        return Err(e);
                    }
                    Err(e) => {
                        tracing::warn!(
                            socket = %socket_path.display(),
                            error = %e,
                            "error while waiting for auto-started daemon"
                        );
                    }
                }
            }
            Err(e) => {
                tracing::warn!(
                    socket = %socket_path.display(),
                    error = %e,
                    "failed to auto-start daemon"
                );
            }
        }
    } else if !daemon_running {
        tracing::debug!(
            socket = %socket_path.display(),
            "daemon autostart skipped because no_autostart is enabled"
        );
    }

    // Create TUI app
    use zaz_tui::{App, QuitAction, SuggestedCommands, TuiStyle};
    let style = TuiStyle::from(options.style);
    let user_config = options.app_config();

    let config_name = config_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "zaz.toml".to_string());

    let commands = SuggestedCommands {
        reload: given.command("reload"),
        restart: restart_command_for(socket_path, given).await,
    };

    let mut app = App::new(style, user_config, config_name, commands);
    app.stop_on_exit = options.stop_on_exit;

    // Connect to daemon
    tracing::debug!(socket = %socket_path.display(), "connecting TUI app to daemon");
    app.connect(socket_path).await;

    // Run TUI
    let result = app.run();
    match &result {
        Ok(action) => tracing::debug!(?action, "TUI exited cleanly"),
        Err(e) => tracing::debug!(error = %e, "TUI exited with error"),
    }

    // The stop runs on the restored terminal and is awaited like `zaz stop`, so the process
    // cannot exit before the daemon has the request, and a refused stop is reported.
    match result? {
        QuitAction::Detach => Ok(()),
        QuitAction::StopDaemon => stop_daemon(target, None).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use clap::Parser;
    use std::path::PathBuf;
    use std::time::Duration;
    use tempfile::TempDir;
    use zaz_daemon::{socket_path_for_config, ApiRequest, ApiResponse, Client, DaemonError};

    use crate::startup::is_daemon_responsive;

    fn parse_cli(args: &[&str]) -> Cli {
        Cli::parse_from(args)
    }

    /// Catches a notice in the TUI that names the socket and not the config.
    #[tokio::test]
    async fn the_restart_command_of_a_tui_names_the_config_that_the_daemon_serves() {
        let temp = TempDir::new().unwrap();
        let socket = temp.path().join("old.sock");
        let given = GivenFlags {
            socket: Some(PathBuf::from("old.sock")),
            configs: Vec::new(),
        };

        assert_eq!(
            restart_command_for(&socket, &given).await,
            "`zaz restart --socket old.sock` with the `--config` of its project"
        );

        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        std::thread::spawn(move || {
            use std::io::{BufRead, BufReader, Write};

            let (mut stream, _) = listener.accept().unwrap();
            let mut request = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut request)
                .unwrap();
            let identity = ApiResponse::Identity {
                config_path: "/b/zaz.toml".to_string(),
            };
            writeln!(stream, "{}", serde_json::to_string(&identity).unwrap()).unwrap();
        });

        assert_eq!(
            restart_command_for(&socket, &given).await,
            "`zaz restart --socket old.sock --config /b/zaz.toml`"
        );
    }

    /// Catches a change to who gets color, such as an empty `NO_COLOR` turning it off.
    #[test]
    fn color_is_for_a_terminal_unless_no_color_has_a_value_or_the_terminal_is_dumb() {
        for (is_terminal, no_color, term, expected) in [
            (true, None, Some("xterm"), true),
            (true, None, None, true),
            (true, None, Some(""), true),
            (true, None, Some("dumb"), false),
            (true, Some(""), Some("dumb"), false),
            (true, Some(""), Some("xterm"), true),
            (true, Some("1"), Some("xterm"), false),
            (true, Some("0"), Some("xterm"), false),
            (false, None, Some("xterm"), false),
            (false, Some(""), Some("xterm"), false),
            (false, Some("1"), Some("xterm"), false),
        ] {
            assert_eq!(
                color_allowed(is_terminal, no_color.map(OsStr::new), term.map(OsStr::new)),
                expected,
                "is_terminal={is_terminal} NO_COLOR={no_color:?} TERM={term:?}"
            );
        }
    }

    #[test]
    fn status_accepts_timestamps_and_the_root_and_other_commands_do_not() {
        let cli = parse_cli(&["zaz", "status"]);
        assert!(matches!(
            cli.command,
            Some(Commands::Status { timestamps: false })
        ));

        let cli = parse_cli(&["zaz", "status", "--timestamps"]);
        assert!(matches!(
            cli.command,
            Some(Commands::Status { timestamps: true })
        ));

        assert!(Cli::try_parse_from(["zaz", "--timestamps"]).is_err());
        assert!(Cli::try_parse_from(["zaz", "start", "--timestamps"]).is_err());
    }

    /// Catches a `[log_colors]` table that is parsed and then dropped on the way to the TUI.
    #[test]
    fn the_users_log_colors_reach_the_app() {
        let mut user_config = UserConfig::default();
        user_config.log_colors.preserve_ansi = false;
        user_config.log_colors.rules.clear();
        let options = TuiOptions::from_cli_and_user_config(&parse_cli(&["zaz"]), &user_config);

        let log_colors = options.app_config().log_colors;

        assert!(!log_colors.preserve_ansi);
        assert!(log_colors.rules.is_empty());
    }

    #[test]
    fn tui_options_stop_on_exit_defaults_false() {
        let cli = parse_cli(&["zaz"]);
        let options = TuiOptions::from_cli_and_user_config(&cli, &UserConfig::default());

        assert!(!options.stop_on_exit);
        assert!(!options.no_autostart);
    }

    #[test]
    fn at_most_one_config_collapses_zero_and_one() {
        assert_eq!(at_most_one_config(&[]).unwrap(), None);
        let one = PathBuf::from("a/zaz.toml");
        assert_eq!(
            at_most_one_config(std::slice::from_ref(&one)).unwrap(),
            Some(one)
        );
    }

    #[test]
    fn at_most_one_config_rejects_multiple() {
        let configs = vec![PathBuf::from("a/zaz.toml"), PathBuf::from("b/zaz.toml")];
        let err = at_most_one_config(&configs).unwrap_err();
        assert!(err
            .to_string()
            .contains("only supported by `zaz start` and `zaz restart`"));
    }

    #[test]
    fn cli_config_flag_is_repeatable() {
        let cli = parse_cli(&["zaz", "-c", "a/zaz.toml", "-c", "b/zaz.toml", "start"]);
        assert_eq!(cli.config.len(), 2);
    }

    /// What `--socket /tmp/zaz.sock` and no daemon there produce.
    fn explicit_socket_no_daemon() -> NoDaemon {
        let socket = PathBuf::from("/tmp/zaz.sock");
        let given = GivenFlags {
            socket: Some(socket.clone()),
            configs: Vec::new(),
        };

        NoDaemon::new(&DaemonTarget::explicit(socket), &given)
    }

    #[test]
    fn no_daemon_display_echoes_an_explicit_socket() {
        let nd = explicit_socket_no_daemon();
        assert_eq!(nd.to_string(), "no daemon running at /tmp/zaz.sock");
    }

    #[test]
    fn no_daemon_display_names_the_config_the_socket_came_from() {
        let target = DaemonTarget::for_config(
            PathBuf::from("/tmp/project/zaz.toml"),
            ConfigOrigin::CurrentDir,
        );
        let nd = NoDaemon::new(&target, &GivenFlags::default());
        assert_eq!(
            nd.to_string(),
            "no daemon running for /tmp/project/zaz.toml"
        );
    }

    #[test]
    fn no_daemon_explains_nothing_for_an_explicit_socket() {
        let nd = explicit_socket_no_daemon();
        assert!(nd.annotations().is_empty());
    }

    #[test]
    fn no_daemon_shows_the_socket_for_a_config_the_operator_named() {
        let config = PathBuf::from("/tmp/project/zaz.toml");
        let target = DaemonTarget::for_config(config.clone(), ConfigOrigin::Explicit);
        let nd = NoDaemon::new(&target, &GivenFlags::default());

        assert_eq!(
            nd.annotations(),
            vec![(
                "socket",
                socket_path_for_config(&config).display().to_string()
            )]
        );
    }

    #[test]
    fn no_daemon_shows_the_socket_for_a_config_in_the_current_directory() {
        let config = PathBuf::from("/tmp/project/zaz.toml");
        let target = DaemonTarget::for_config(config.clone(), ConfigOrigin::CurrentDir);
        let nd = NoDaemon::new(&target, &GivenFlags::default());

        assert_eq!(
            nd.annotations(),
            vec![(
                "socket",
                socket_path_for_config(&config).display().to_string()
            )]
        );
    }

    #[test]
    fn no_daemon_explains_a_config_found_by_the_upward_walk() {
        let config = PathBuf::from("/tmp/project/zaz.toml");
        let target = DaemonTarget::for_config(config.clone(), ConfigOrigin::Upward);
        let nd = NoDaemon::new(&target, &GivenFlags::default());

        assert_eq!(
            nd.annotations(),
            vec![
                (
                    "socket",
                    socket_path_for_config(&config).display().to_string()
                ),
                (
                    "config",
                    "found by searching upward from the current directory".to_string()
                ),
            ]
        );
    }

    /// Catches a socket hint that loses the flag, or that offers a start with no project named.
    #[test]
    fn no_daemon_hint_points_at_zaz_start() {
        let nd = explicit_socket_no_daemon();
        assert_eq!(
            nd.hint(),
            "start one with `zaz start --socket /tmp/zaz.sock`, with a `--config` for each of its \
             projects"
        );
    }

    /// Catches a lossy path printed as a command, which would name another file.
    #[cfg(unix)]
    #[test]
    fn no_daemon_hint_names_the_flags_in_words_for_a_path_that_is_not_utf8() {
        use std::os::unix::ffi::OsStringExt;

        let path = PathBuf::from(OsString::from_vec(b"/tmp/z\xff.sock".to_vec()));
        let given = GivenFlags {
            socket: Some(path.clone()),
            configs: vec![PathBuf::from("zaz.toml")],
        };
        let nd = NoDaemon::new(&DaemonTarget::explicit(path), &given);

        assert_eq!(
            nd.hint(),
            "start one with `zaz start`, adding any `--socket` or `--config` that this command was \
             given"
        );
    }

    #[test]
    fn labeled_lines_share_the_hint_column() {
        let socket = labeled_line("socket", "/tmp/zaz.sock", false);
        let config = labeled_line("config", "found by searching upward", false);
        let hint = labeled_line("hint", "start one with `zaz start`", false);

        assert_eq!(socket.find(':'), Some(ERROR_LABEL_WIDTH));
        assert_eq!(config.find(':'), Some(ERROR_LABEL_WIDTH));
        assert_eq!(hint.find(':'), Some(ERROR_LABEL_WIDTH));
        assert!(socket.starts_with("     socket: "));
        assert!(hint.starts_with("       hint: "));
    }

    #[test]
    fn error_hint_surfaces_daemon_error_recovery() {
        let err: anyhow::Error = DaemonError::SocketResolution {
            start_dir: PathBuf::from("/tmp/outside"),
        }
        .into();
        assert_eq!(
            error_hint(&err, &GivenFlags::default()).as_deref(),
            Some("run this command from a zaz project directory or pass --socket <PATH>")
        );
    }

    #[test]
    fn error_hint_surfaces_no_daemon_recovery() {
        let err: anyhow::Error = explicit_socket_no_daemon().into();
        assert_eq!(
            error_hint(&err, &GivenFlags::default()).as_deref(),
            Some(
                "start one with `zaz start --socket /tmp/zaz.sock`, with a `--config` for each of \
                 its projects"
            )
        );
    }

    #[test]
    fn error_annotations_surface_no_daemon_provenance() {
        let target =
            DaemonTarget::for_config(PathBuf::from("/tmp/project/zaz.toml"), ConfigOrigin::Upward);
        let err: anyhow::Error = NoDaemon::new(&target, &GivenFlags::default()).into();
        let labels: Vec<&str> = error_annotations(&err)
            .iter()
            .map(|(label, _)| *label)
            .collect();

        assert_eq!(labels, vec!["socket", "config"]);
    }

    #[test]
    fn error_annotations_are_empty_when_no_annotated_error_in_chain() {
        let err = anyhow::anyhow!("some plain error");
        assert!(error_annotations(&err).is_empty());
    }

    #[test]
    fn error_hint_returns_none_when_no_structured_error_in_chain() {
        let err = anyhow::anyhow!("some plain error");
        assert_eq!(error_hint(&err, &GivenFlags::default()), None);
    }

    #[test]
    fn handle_daemon_response_ok_prints_message_and_succeeds() {
        let result = handle_daemon_response(ApiResponse::ok_with_message("done"), "restart", "OK");
        assert!(result.is_ok());
    }

    #[test]
    fn handle_daemon_response_error_uses_verb_failed_template() {
        let result = handle_daemon_response(
            ApiResponse::Error {
                message: "group 'foo' not found".into(),
            },
            "restart",
            "OK",
        );
        let err = result.expect_err("error arm should bail");
        assert_eq!(err.to_string(), "restart failed: group 'foo' not found");
    }

    #[test]
    fn handle_daemon_response_unexpected_uses_verb_returned_unexpected_template() {
        let identity = ApiResponse::Identity {
            config_path: "/tmp/zaz.toml".into(),
        };
        let result = handle_daemon_response(identity, "reload", "Configuration reloaded");
        let err = result.expect_err("unexpected arm should bail");
        assert_eq!(err.to_string(), "reload returned unexpected response");
    }

    #[test]
    fn tui_options_include_cli_stop_on_exit_flag() {
        let cli = parse_cli(&["zaz", "--stop-on-exit"]);
        let options = TuiOptions::from_cli_and_user_config(&cli, &UserConfig::default());

        assert!(options.stop_on_exit);
    }

    #[test]
    fn derive_daemon_log_path_keeps_log_alongside_explicit_tui_log() {
        let path = Path::new("/tmp/zaz.log");
        assert_eq!(
            derive_daemon_log_path(path),
            PathBuf::from("/tmp/zaz.daemon.log")
        );
    }

    #[test]
    fn default_debug_log_path_uses_state_dir_filenames() -> Result<()> {
        let tui_path = default_debug_log_path(DebugLogKind::Tui)?;
        let daemon_path = default_debug_log_path(DebugLogKind::Daemon)?;
        let daemon_output_path = default_debug_log_path(DebugLogKind::DaemonOutput)?;

        assert!(tui_path.ends_with("zaz/tui-debug.log"));
        assert!(daemon_path.ends_with("zaz/daemon-debug.log"));
        assert!(daemon_output_path.ends_with("zaz/daemon-output.log"));
        Ok(())
    }

    #[test]
    fn resolve_tui_log_file_defaults_in_debug_tui_mode() -> Result<()> {
        let path = resolve_tui_log_file(true, None)?.expect("debug log path");
        assert!(path.ends_with("tui-debug.log"));
        Ok(())
    }

    #[test]
    fn resolve_tui_log_file_keeps_explicit_path_without_debug() -> Result<()> {
        let path = resolve_tui_log_file(false, Some(Path::new("/tmp/custom.log")))?
            .expect("explicit log path");
        assert_eq!(path, PathBuf::from("/tmp/custom.log"));
        Ok(())
    }

    #[test]
    fn resolve_autostart_daemon_log_file_uses_sibling_of_explicit_path() -> Result<()> {
        let path = resolve_autostart_daemon_log_file(true, Some(Path::new("/tmp/custom.log")))?
            .expect("daemon log path");
        assert_eq!(path, PathBuf::from("/tmp/custom.daemon.log"));
        Ok(())
    }

    #[test]
    fn derive_daemon_output_log_path_uses_sibling_of_explicit_path() {
        assert_eq!(
            derive_daemon_output_log_path(Path::new("/tmp/zaz.log")),
            PathBuf::from("/tmp/zaz.daemon-output.log")
        );
        assert_eq!(
            derive_daemon_output_log_path(Path::new("/tmp/zaz")),
            PathBuf::from("/tmp/zaz.daemon-output.log")
        );
    }

    /// A unit-test binary must autostart the `zaz` binary built beside it, never itself. Cargo
    /// placed test binaries in `<profile>/deps/` and, since 1.100, in
    /// `<profile>/build/<pkg>/<hash>/out/`. Both must find `<profile>/zaz`. This cannot prove
    /// layouts that a future Cargo invents.
    #[test]
    fn autostart_executable_finds_the_built_binary_from_a_test_binary() -> Result<()> {
        let temp = TempDir::new()?;
        let profile = temp.path().join("debug");
        let built = profile.join("zaz");
        std::fs::create_dir_all(&profile)?;
        std::fs::write(&built, "")?;

        let layouts = [
            profile.join("deps"),
            profile
                .join("build")
                .join("zaz")
                .join("0123abcd")
                .join("out"),
        ];
        for dir in layouts {
            std::fs::create_dir_all(&dir)?;
            let test_exe = dir.join("zaz-0123abcd");
            std::fs::write(&test_exe, "")?;

            assert_eq!(
                autostart_executable_for(test_exe),
                built,
                "from {}",
                dir.display()
            );
        }
        Ok(())
    }

    /// An installed `zaz` launches itself, even when another `zaz` sits higher up its path.
    #[test]
    fn autostart_executable_keeps_an_installed_binary() -> Result<()> {
        let temp = TempDir::new()?;
        std::fs::write(temp.path().join("zaz"), "")?;
        let bin = temp.path().join("bin");
        std::fs::create_dir_all(&bin)?;
        let installed = bin.join("zaz");
        std::fs::write(&installed, "")?;

        assert_eq!(autostart_executable_for(installed.clone()), installed);
        Ok(())
    }

    #[test]
    fn rotate_log_file_shifts_generations() -> Result<()> {
        let temp = TempDir::new()?;
        let path = temp.path().join("tui-debug.log");
        std::fs::write(&path, vec![b'x'; DEBUG_LOG_ROTATE_BYTES as usize])?;
        std::fs::write(rotated_log_path(&path, 1), "old-1")?;
        std::fs::write(rotated_log_path(&path, 2), "old-2")?;

        rotate_log_file(&path)?;

        assert!(!path.exists());
        assert_eq!(
            std::fs::metadata(rotated_log_path(&path, 1))?.len(),
            DEBUG_LOG_ROTATE_BYTES
        );
        assert_eq!(
            std::fs::read_to_string(rotated_log_path(&path, 2))?,
            "old-1"
        );
        assert_eq!(
            std::fs::read_to_string(rotated_log_path(&path, 3))?,
            "old-2"
        );
        Ok(())
    }

    #[test]
    fn prune_debug_log_dirs_deletes_oldest_rotated_files_first() -> Result<()> {
        let temp = TempDir::new()?;
        let active = temp.path().join("tui-debug.log");
        let rotated_old = rotated_log_path(&active, 1);
        let rotated_new = rotated_log_path(&active, 2);

        std::fs::write(&active, "active")?;
        std::fs::write(&rotated_old, vec![b'a'; 120])?;
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&rotated_new, vec![b'b'; 120])?;

        prune_debug_log_dirs_with_budget(std::slice::from_ref(&active), 200)?;

        assert!(!rotated_old.exists());
        assert!(rotated_new.exists());
        assert!(active.exists());
        Ok(())
    }

    #[test]
    fn build_daemon_args_propagates_debug_only_when_enabled() -> Result<()> {
        let temp = TempDir::new()?;
        let config_path = temp.path().join("zaz.toml");
        let socket_path = temp.path().join("daemon.sock");
        let log_path = temp.path().join("daemon.log");
        std::fs::write(&config_path, "")?;

        let args = build_daemon_args(&config_path, &socket_path, true, Some(&log_path))?;
        let args = args
            .iter()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect::<Vec<_>>();
        assert!(args.contains(&"--debug".to_string()));
        let log_path_string = log_path.to_string_lossy().to_string();
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--log-file" && pair[1] == log_path_string));
        assert!(args.windows(2).any(|pair| pair == ["daemon", "--quiet"]));

        let args = build_daemon_args(&config_path, &socket_path, false, None)?;
        let args = args
            .iter()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect::<Vec<_>>();
        assert!(!args.contains(&"--debug".to_string()));
        assert!(!args.contains(&"--log-file".to_string()));
        Ok(())
    }

    #[test]
    fn command_target_uses_explicit_socket() -> Result<()> {
        let temp = TempDir::new()?;
        let config_path = temp.path().join("zaz.toml");
        std::fs::write(&config_path, "")?;

        let explicit_socket = temp.path().join("explicit.sock");
        let target = resolve_command_target(
            &Some(config_path),
            Some(explicit_socket.clone()),
            temp.path(),
        )?;

        assert_eq!(target, DaemonTarget::explicit(explicit_socket));
        assert_eq!(target.config(), None);
        Ok(())
    }

    #[test]
    fn command_target_uses_explicit_config() -> Result<()> {
        let temp = TempDir::new()?;
        let project_dir = temp.path().join("project");
        let elsewhere = temp.path().join("elsewhere");
        std::fs::create_dir_all(&project_dir)?;
        std::fs::create_dir_all(&elsewhere)?;

        let config_path = project_dir.join("zaz.toml");
        std::fs::write(&config_path, "")?;

        let target = resolve_command_target(&Some(config_path.clone()), None, &elsewhere)?;

        assert_eq!(target.socket(), socket_path_for_config(&config_path));
        assert_eq!(target.config(), Some(config_path.as_path()));
        assert_eq!(target.config_origin(), Some(ConfigOrigin::Explicit));
        Ok(())
    }

    #[test]
    fn command_target_finds_config_in_start_dir() -> Result<()> {
        let temp = TempDir::new()?;
        let config_path = temp.path().join("zaz.toml");
        std::fs::write(&config_path, "")?;

        let target = resolve_command_target(&None, None, temp.path())?;

        assert_eq!(target.socket(), socket_path_for_config(&config_path));
        assert_eq!(target.config(), Some(config_path.as_path()));
        assert_eq!(target.config_origin(), Some(ConfigOrigin::CurrentDir));
        Ok(())
    }

    #[test]
    fn command_target_discovers_project_above_start_dir() -> Result<()> {
        let temp = TempDir::new()?;
        let config_path = temp.path().join("zaz.toml");
        std::fs::write(&config_path, "")?;

        let nested = temp.path().join("a/b/c");
        std::fs::create_dir_all(&nested)?;

        let target = resolve_command_target(&None, None, &nested)?;

        assert_eq!(target.socket(), socket_path_for_config(&config_path));
        assert_eq!(target.config(), Some(config_path.as_path()));
        assert_eq!(target.config_origin(), Some(ConfigOrigin::Upward));
        Ok(())
    }

    #[test]
    fn command_target_errors_outside_project_without_socket() -> Result<()> {
        let temp = TempDir::new()?;
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&outside)?;

        let err = resolve_command_target(&None, None, &outside).unwrap_err();
        let daemon_err = err.downcast_ref::<DaemonError>().expect("daemon error");

        match daemon_err {
            DaemonError::SocketResolution { start_dir } => {
                assert_eq!(start_dir, &PathBuf::from(&outside));
            }
            other => panic!("expected socket resolution error, got {:?}", other),
        }

        let message = err.to_string();
        assert!(message.contains("could not resolve daemon socket from"));
        assert_eq!(
            daemon_err.hint().as_deref(),
            Some("run this command from a zaz project directory or pass --socket <PATH>")
        );
        Ok(())
    }

    /// `zaz`, `zaz run-tasks`, `zaz run-daemon`, `zaz start`, `zaz check`, and
    /// `zaz mcp --autostart` all route their config through this one call.
    ///
    /// Bare `zaz` opens a TUI and never terminates on its own, so this is the
    /// only coverage it gets. The rest are also asserted end to end.
    #[test]
    fn find_config_discovers_project_above_start_dir() -> Result<()> {
        let temp = TempDir::new()?;
        let config_path = temp.path().join("zaz.toml");
        std::fs::write(&config_path, "")?;

        let nested = temp.path().join("a/b/c");
        std::fs::create_dir_all(&nested)?;

        assert_eq!(find_config(&None, &nested)?, config_path);
        Ok(())
    }

    #[test]
    fn find_config_prefers_the_config_in_the_start_dir() -> Result<()> {
        let temp = TempDir::new()?;
        std::fs::write(temp.path().join("zaz.toml"), "")?;

        let nested = temp.path().join("nested");
        std::fs::create_dir_all(&nested)?;
        let nested_config = nested.join("zaz.toml");
        std::fs::write(&nested_config, "")?;

        assert_eq!(find_config(&None, &nested)?, nested_config);
        Ok(())
    }

    #[test]
    fn find_config_names_the_start_dir_and_filenames_when_nothing_is_found() -> Result<()> {
        let temp = TempDir::new()?;
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&outside)?;

        let err = find_config(&None, &outside).unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "no zaz.toml or zaz.json found in {} or any parent directory",
                outside.display()
            )
        );
        assert_eq!(
            error_hint(&err, &GivenFlags::default()).as_deref(),
            Some("create one, or pass --config <PATH>")
        );
        Ok(())
    }

    #[tokio::test]
    async fn daemon_responsive_reports_false_for_missing_socket() {
        let temp = TempDir::new().unwrap();
        let socket_path = temp.path().join("missing.sock");

        assert!(!is_daemon_responsive(&socket_path, Duration::from_millis(100)).await);
    }

    #[tokio::test]
    async fn start_daemon_via_launcher_starts_reachable_daemon() {
        let temp = TempDir::new().unwrap();
        let config_path = temp.path().join("zaz.toml");
        let socket_path = temp.path().join("daemon.sock");
        let output_log = temp.path().join("daemon-output.log");

        std::fs::write(
            &config_path,
            r#"
[[group]]
name = "backend"
patterns = ["**/*.rs"]

[[group.task]]
name = "noop"
command = "true"
"#,
        )
        .unwrap();

        let mut handle =
            start_daemon_via_launcher(&config_path, &socket_path, false, None, &output_log)
                .unwrap();
        assert!(handle.id() > 0);

        let outcome =
            wait_for_first_reply(&socket_path, &mut handle, 50, Duration::from_millis(100))
                .await
                .unwrap();
        match outcome {
            FirstReply::Replied(_) => {}
            other => {
                let log_contents = std::fs::read_to_string(&output_log).unwrap_or_default();
                panic!(
                    "expected Ready, got {:?}; daemon-output.log: {}",
                    other, log_contents
                );
            }
        }
        assert!(is_daemon_responsive(&socket_path, Duration::from_secs(1)).await);

        shut_down(&socket_path).await;
    }

    #[tokio::test]
    async fn wait_for_first_reply_reports_crash_when_daemon_exits_immediately() {
        let temp = TempDir::new().unwrap();
        let socket_path = temp.path().join("never-bound.sock");
        let output_log = temp.path().join("daemon-output.log");

        let mut launcher = DaemonLauncher::new("/bin/sh", &output_log);
        launcher.args(["-c", "exit 1"]);
        let mut handle = launcher.launch().unwrap();

        let outcome =
            wait_for_first_reply(&socket_path, &mut handle, 50, Duration::from_millis(20))
                .await
                .unwrap();
        match outcome {
            FirstReply::Crashed(status) => assert!(!status.success()),
            other => panic!("expected crash outcome, got {:?}", other),
        }
    }

    /// A daemon that found another one on its socket did not crash. Catches a launcher that
    /// reports a concurrent start as a failure instead of attaching to the winner.
    #[tokio::test]
    async fn both_waits_report_a_lost_socket_on_the_already_running_exit() {
        let temp = TempDir::new().unwrap();
        let socket_path = temp.path().join("never-bound.sock");
        let output_log = temp.path().join("daemon-output.log");
        let exit = format!("exit {ALREADY_RUNNING_EXIT}");

        let mut launcher = DaemonLauncher::new("/bin/sh", &output_log);
        launcher.args(["-c", exit.as_str()]);
        let mut handle = launcher.launch().unwrap();
        let outcome =
            wait_for_first_reply(&socket_path, &mut handle, 50, Duration::from_millis(20))
                .await
                .unwrap();
        assert!(matches!(outcome, FirstReply::Lost), "{outcome:?}");

        let mut launcher = DaemonLauncher::new("/bin/sh", &output_log);
        launcher.args(["-c", exit.as_str()]);
        let mut handle = launcher.launch().unwrap();
        let wait = StartupWait {
            interval: Duration::from_millis(20),
            ..StartupWait::default()
        };
        let outcome = wait_for_startup(&socket_path, Some(&mut handle), &wait)
            .await
            .unwrap();
        assert!(matches!(outcome, StartupOutcome::Lost), "{outcome:?}");
    }

    /// Catches a launched daemon that reads the user config of whoever runs the suite, where
    /// `enabled = false` would fail the test of its record store.
    #[tokio::test]
    async fn a_launched_daemon_reads_the_user_config_of_the_test() {
        let temp = TempDir::new().unwrap();
        let config_path = temp.path().join("zaz.toml");
        let socket_path = temp.path().join("daemon.sock");
        let output_log = temp.path().join("daemon-output.log");
        std::fs::write(&config_path, "").unwrap();
        std::fs::create_dir_all(temp.path().join("config/zaz")).unwrap();
        std::fs::write(temp.path().join("config/zaz/config.toml"), "[records\n").unwrap();

        start_daemon_command(
            &config_path,
            &socket_path,
            &GivenFlags::default(),
            false,
            None,
            &output_log,
        )
        .await
        .unwrap();
        shut_down(&socket_path).await;

        let log = std::fs::read_to_string(&output_log).unwrap();
        assert!(log.contains("whether run records are enabled"), "{log}");
    }

    /// Stop the daemon at `socket_path`, and wait for it to exit as `zaz stop` does, so that it
    /// writes nothing into a temporary directory that is being removed.
    async fn shut_down(socket_path: &Path) {
        let holder = LockHolder::read(socket_path).expect("a daemon holds the socket");
        let mut client = Client::connect(socket_path).await.unwrap();
        let response = client.request(&ApiRequest::Shutdown).await.unwrap();
        let ApiResponse::Ok { stop_budget_ms, .. } = response else {
            panic!("{response:?}");
        };
        let mut wait = StopWait::begin(None);
        wait.allow(Duration::from_millis(stop_budget_ms.unwrap_or(0)));
        wait_for_holder_exit(socket_path, holder, &wait)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn start_daemon_command_launches_responsive_daemon() {
        let temp = TempDir::new().unwrap();
        let config_path = temp.path().join("zaz.toml");
        let socket_path = temp.path().join("daemon.sock");
        let output_log = temp.path().join("daemon-output.log");

        std::fs::write(
            &config_path,
            r#"
[[group]]
name = "backend"
patterns = ["**/*.rs"]

[[group.task]]
name = "noop"
command = "true"
"#,
        )
        .unwrap();

        start_daemon_command(
            &config_path,
            &socket_path,
            &GivenFlags::default(),
            false,
            None,
            &output_log,
        )
        .await
        .unwrap_or_else(|e| {
            let log_contents = std::fs::read_to_string(&output_log).unwrap_or_default();
            panic!("start_daemon_command failed: {e}; daemon-output.log: {log_contents}");
        });

        assert!(is_daemon_responsive(&socket_path, Duration::from_secs(1)).await);

        // Catches a daemon that records into the state directory of whoever runs the suite.
        let store = zaz_daemon::store_path(
            &temp.path().join("state"),
            &config_path.canonicalize().unwrap(),
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !store.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "no store at {}",
                store.display()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        shut_down(&socket_path).await;
    }

    #[tokio::test]
    async fn start_daemon_command_returns_ok_when_daemon_already_running() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixListener;
        use zaz_daemon::DaemonState;

        let temp = TempDir::new().unwrap();
        let config_path = temp.path().join("zaz.toml");
        let socket_path = temp.path().join("daemon.sock");
        let output_log = temp.path().join("daemon-output.log");

        // Config exists but is otherwise unused — the early-return path must
        // never spawn a child or touch the daemon binary.
        std::fs::write(&config_path, "").unwrap();

        let listener = UnixListener::bind(&socket_path).unwrap();
        let handler = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut reader = BufReader::new(reader);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();

            let request: ApiRequest = serde_json::from_str(&line).unwrap();
            assert!(matches!(request, ApiRequest::Status));

            let response = ApiResponse::Status {
                state: DaemonState {
                    status: zaz_daemon::DaemonStatus::Running,
                    ..Default::default()
                },
            };
            let body = serde_json::to_string(&response).unwrap();
            writer.write_all(body.as_bytes()).await.unwrap();
            writer.write_all(b"\n").await.unwrap();
        });

        start_daemon_command(
            &config_path,
            &socket_path,
            &GivenFlags::default(),
            false,
            None,
            &output_log,
        )
        .await
        .expect("start_daemon_command should report success when daemon already running");

        handler.await.unwrap();

        // No daemon was launched, so the output log should never have been
        // written to.
        assert!(!output_log.exists());
    }

    /// TUI autostart and MCP autostart both spawn a daemon and call `wait_for_first_reply`. The
    /// policy is that a daemon whose first load failed still counts, and is left up for a fix and
    /// a reload. A full TUI cannot run in a test, so this drives the policy function itself.
    #[tokio::test]
    async fn first_reply_policy_leaves_a_daemon_with_a_broken_config_up_for_a_reload() {
        use zaz_daemon::DaemonStatus;

        let temp = TempDir::new().unwrap();
        let config_path = temp.path().join("zaz.toml");
        let socket_path = temp.path().join("daemon.sock");
        let output_log = temp.path().join("daemon-output.log");
        std::fs::write(&config_path, "[[group\nname = ").unwrap();

        let mut handle =
            start_daemon_via_launcher(&config_path, &socket_path, false, None, &output_log)
                .unwrap();
        let reply = wait_for_first_reply(&socket_path, &mut handle, 20, Duration::from_millis(100))
            .await
            .unwrap();
        let FirstReply::Replied(state) = reply else {
            panic!("expected a reply, got {reply:?}");
        };
        assert_eq!(state.status, DaemonStatus::Starting);

        // The first reply may predate the failed load. Wait for it to be recorded.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let state = loop {
            let found = check_daemon_availability(&socket_path, Duration::from_secs(1)).await;
            if let DaemonAvailability::Responding(state) = found {
                if state.load_error.is_some() {
                    break state;
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no load error reported"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert_eq!(state.load_error.unwrap().code, "parse_error");
        assert!(handle.try_wait().unwrap().is_none(), "the daemon stays up");

        std::fs::write(
            &config_path,
            "[[group]]\nname = \"fixed\"\n\n[[group.task]]\nname = \"t\"\ncommand = \"true\"\n",
        )
        .unwrap();
        let mut client = Client::connect(&socket_path).await.unwrap();
        let response = client.request(&ApiRequest::ReloadConfig).await.unwrap();
        assert!(matches!(response, ApiResponse::Ok { .. }), "{response:?}");

        let DaemonAvailability::Responding(state) =
            check_daemon_availability(&socket_path, Duration::from_secs(1)).await
        else {
            panic!("the daemon should answer");
        };
        assert_eq!(state.status, DaemonStatus::Running);
        assert!(state.groups.contains_key("fixed"));

        shut_down(&socket_path).await;
    }

    #[test]
    fn report_member_errors_names_every_failed_member() {
        use zaz_daemon::{LoadError, MemberError};

        let state = DaemonState {
            member_errors: vec![
                MemberError {
                    member: "/repo/a/zaz.toml".to_string(),
                    error: LoadError::new("workspace_token_collision", "taken"),
                },
                MemberError {
                    member: "web".to_string(),
                    error: LoadError::new("env_file_missing", "no file"),
                },
            ],
            ..Default::default()
        };

        let err = report_member_errors(&state).unwrap_err().to_string();

        assert!(err.contains("2 workspace member(s)"), "{err}");
        assert!(err.contains("/repo/a/zaz.toml"), "{err}");
        assert!(err.contains("web"), "{err}");
        assert!(err.contains("still running"), "{err}");

        assert!(report_member_errors(&DaemonState::default()).is_ok());
    }
}
