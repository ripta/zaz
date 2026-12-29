//! Configuration schema types.

use serde::de::IntoDeserializer;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

/// A duration that can be specified as either:
/// - A human-readable string: "500ms", "2s", "1m30s"
/// - An integer (interpreted as milliseconds for backwards compatibility)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HumanDuration(Duration);

impl HumanDuration {
    /// Create a new HumanDuration from a Duration.
    pub fn new(duration: Duration) -> Self {
        Self(duration)
    }

    /// Create a new HumanDuration from milliseconds.
    pub fn from_millis(ms: u64) -> Self {
        Self(Duration::from_millis(ms))
    }

    /// Get the underlying Duration.
    pub fn as_duration(&self) -> Duration {
        self.0
    }

    /// Get the duration in milliseconds.
    pub fn as_millis(&self) -> u64 {
        self.0.as_millis() as u64
    }
}

impl Default for HumanDuration {
    fn default() -> Self {
        Self(Duration::from_millis(100))
    }
}

impl From<Duration> for HumanDuration {
    fn from(d: Duration) -> Self {
        Self(d)
    }
}

impl From<HumanDuration> for Duration {
    fn from(hd: HumanDuration) -> Self {
        hd.0
    }
}

impl Serialize for HumanDuration {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        // Serialize as a human-readable string
        let formatted = humantime::format_duration(self.0).to_string();
        serializer.serialize_str(&formatted)
    }
}

impl<'de> Deserialize<'de> for HumanDuration {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        use serde::de::{self, Visitor};

        struct HumanDurationVisitor;

        impl<'de> Visitor<'de> for HumanDurationVisitor {
            type Value = HumanDuration;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter
                    .write_str("a duration string (e.g., '500ms', '2s') or integer milliseconds")
            }

            fn visit_str<E>(self, value: &str) -> Result<HumanDuration, E>
            where
                E: de::Error,
            {
                parse_duration(value)
                    .map(HumanDuration)
                    .map_err(|e| de::Error::custom(format!("invalid duration '{}': {}", value, e)))
            }

            fn visit_u64<E>(self, value: u64) -> Result<HumanDuration, E>
            where
                E: de::Error,
            {
                Ok(HumanDuration(Duration::from_millis(value)))
            }

            fn visit_i64<E>(self, value: i64) -> Result<HumanDuration, E>
            where
                E: de::Error,
            {
                if value < 0 {
                    Err(de::Error::custom("duration cannot be negative"))
                } else {
                    Ok(HumanDuration(Duration::from_millis(value as u64)))
                }
            }
        }

        deserializer.deserialize_any(HumanDurationVisitor)
    }
}

/// Read a duration string, such as `1m30s`, reporting every value too large for a `Duration` as an
/// error.
///
/// humantime panics on some sums past the largest `Duration` rather than failing. It is given one
/// part at a time, which cannot panic, and the parts are added here with a check.
pub fn parse_duration(value: &str) -> Result<Duration, String> {
    // A part ends where humantime would add it to the sum: before a digit that follows a unit, or
    // before whatever follows a unit and a space.
    let mut starts = vec![0];
    let mut after_unit = false;
    let mut after_space = false;
    for (at, c) in value.char_indices() {
        if after_unit && !c.is_whitespace() && (after_space || c.is_ascii_digit()) {
            starts.push(at);
        }
        after_space = c.is_whitespace();
        if !after_space {
            after_unit = c.is_alphabetic();
        }
    }

    let ends = starts.iter().skip(1).copied().chain([value.len()]);
    let mut total = Duration::ZERO;
    for (start, end) in starts.iter().copied().zip(ends) {
        // humantime takes a lone `0` as a whole value. As the last of several parts it lacks a
        // unit, and the space keeps it read that way.
        let part = match &value[start..end] {
            "0" if start > 0 => "0 ",
            part => part,
        };
        let part = humantime::parse_duration(part).map_err(|e| at_offset(e, start).to_string())?;
        total = total
            .checked_add(part)
            .ok_or_else(|| "number is too large".to_string())?;
    }

    Ok(total)
}

/// A humantime error for a part that starts at `start`, with its position counted from the start
/// of the whole value.
fn at_offset(error: humantime::DurationError, start: usize) -> humantime::DurationError {
    use humantime::DurationError;

    match error {
        DurationError::InvalidCharacter(at) => DurationError::InvalidCharacter(start + at),
        DurationError::NumberExpected(at) => DurationError::NumberExpected(start + at),
        other => other,
    }
}

/// Whether a restart of a service waits while the service is still starting.
///
/// Written as `"off"`, `"until_ready"`, or a duration in either form [`HumanDuration`] takes.
///
/// Anything else is kept as [`Invalid`](Self::Invalid) rather than failing the parse, and so is a
/// zero duration as [`AtMost`](Self::AtMost). Validation rejects both, where it can name the group
/// and the service. A config that was only parsed can still hold either one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum RestartHold {
    /// Restart at once.
    #[default]
    Off,
    /// Wait until the readiness window closes.
    UntilReady,
    /// Wait until the readiness window closes, and for at most this long.
    AtMost(Duration),
    /// A value that is none of the three forms, as written.
    Invalid(String),
}

impl RestartHold {
    /// Read a value that is neither keyword, by the rules every duration field follows.
    fn from_duration<'de, T>(value: T) -> Self
    where
        T: IntoDeserializer<'de, serde::de::value::Error> + fmt::Display + Copy,
    {
        HumanDuration::deserialize(value.into_deserializer()).map_or_else(
            |_| Self::Invalid(value.to_string()),
            |duration| Self::AtMost(duration.as_duration()),
        )
    }
}

impl fmt::Display for RestartHold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Off => f.write_str("off"),
            Self::UntilReady => f.write_str("until_ready"),
            Self::AtMost(duration) => humantime::format_duration(*duration).fmt(f),
            Self::Invalid(value) => f.write_str(value),
        }
    }
}

impl Serialize for RestartHold {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for RestartHold {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        use serde::de::{self, Visitor};

        struct RestartHoldVisitor;

        impl<'de> Visitor<'de> for RestartHoldVisitor {
            type Value = RestartHold;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("\"off\", \"until_ready\", or a duration")
            }

            fn visit_str<E>(self, value: &str) -> Result<RestartHold, E>
            where
                E: de::Error,
            {
                Ok(match value {
                    "off" => RestartHold::Off,
                    "until_ready" => RestartHold::UntilReady,
                    _ => RestartHold::from_duration(value),
                })
            }

            fn visit_u64<E>(self, value: u64) -> Result<RestartHold, E>
            where
                E: de::Error,
            {
                Ok(RestartHold::from_duration(value))
            }

            fn visit_i64<E>(self, value: i64) -> Result<RestartHold, E>
            where
                E: de::Error,
            {
                Ok(RestartHold::from_duration(value))
            }

            fn visit_f64<E>(self, value: f64) -> Result<RestartHold, E>
            where
                E: de::Error,
            {
                Ok(RestartHold::Invalid(format!("{value:?}")))
            }

            fn visit_bool<E>(self, value: bool) -> Result<RestartHold, E>
            where
                E: de::Error,
            {
                Ok(RestartHold::Invalid(value.to_string()))
            }
        }

        deserializer.deserialize_any(RestartHoldVisitor)
    }
}

/// How long a task run may take before it is stopped.
///
/// Written as `"auto"`, or a duration in either form [`HumanDuration`] takes.
///
/// Anything else is kept as [`Invalid`](Self::Invalid) rather than failing the parse, and so is a
/// zero duration as [`After`](Self::After). Validation rejects both, where it can name what holds
/// them. A config that was only parsed can still hold either one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum RunTimeout {
    /// The limit zaz chooses. A later zaz may choose it differently.
    #[default]
    Auto,
    /// Stop a run that has taken this long.
    After(Duration),
    /// A value that is neither form, as written.
    Invalid(String),
}

impl RunTimeout {
    /// Read a value that is not the keyword, by the rules every duration field follows.
    fn from_duration<'de, T>(value: T) -> Self
    where
        T: IntoDeserializer<'de, serde::de::value::Error> + fmt::Display + Copy,
    {
        HumanDuration::deserialize(value.into_deserializer()).map_or_else(
            |_| Self::Invalid(value.to_string()),
            |duration| Self::After(duration.as_duration()),
        )
    }
}

impl fmt::Display for RunTimeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::After(duration) => humantime::format_duration(*duration).fmt(f),
            Self::Invalid(value) => f.write_str(value),
        }
    }
}

impl Serialize for RunTimeout {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for RunTimeout {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        use serde::de::{self, Visitor};

        struct RunTimeoutVisitor;

        impl<'de> Visitor<'de> for RunTimeoutVisitor {
            type Value = RunTimeout;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("\"auto\" or a duration")
            }

            fn visit_str<E>(self, value: &str) -> Result<RunTimeout, E>
            where
                E: de::Error,
            {
                Ok(match value {
                    "auto" => RunTimeout::Auto,
                    _ => RunTimeout::from_duration(value),
                })
            }

            fn visit_u64<E>(self, value: u64) -> Result<RunTimeout, E>
            where
                E: de::Error,
            {
                Ok(RunTimeout::from_duration(value))
            }

            fn visit_i64<E>(self, value: i64) -> Result<RunTimeout, E>
            where
                E: de::Error,
            {
                Ok(RunTimeout::from_duration(value))
            }

            fn visit_f64<E>(self, value: f64) -> Result<RunTimeout, E>
            where
                E: de::Error,
            {
                Ok(RunTimeout::Invalid(format!("{value:?}")))
            }

            fn visit_bool<E>(self, value: bool) -> Result<RunTimeout, E>
            where
                E: de::Error,
            {
                Ok(RunTimeout::Invalid(value.to_string()))
            }
        }

        deserializer.deserialize_any(RunTimeoutVisitor)
    }
}

/// Root configuration structure.
///
/// The derived `Deserialize` impls accept unknown keys. Only the crate's entry points, which are
/// `load`, `load_unvalidated`, `parse_toml`, and `parse_json`, report them. A direct
/// `toml::from_str::<Config>` silently drops a misspelled key.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Global settings.
    pub settings: Settings,

    /// User-defined variables.
    pub variables: HashMap<String, String>,

    /// Watch groups.
    #[serde(alias = "group")]
    pub groups: Vec<Group>,
}

/// Global settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Shell to use for command execution (defaults to $SHELL).
    pub shell: Option<String>,

    /// Debounce time for file change batching.
    /// Accepts human-readable strings ("100ms", "1s") or integer milliseconds.
    #[serde(alias = "debounce_ms")]
    pub debounce: HumanDuration,

    /// Log output format.
    pub log_format: LogFormat,

    /// Optional project token for workspace addressing. When unset, the
    /// supervisor derives the token from the config directory basename.
    #[serde(default)]
    pub name: Option<String>,

    /// File of `KEY=VALUE` lines loaded into the environment of every process.
    ///
    /// A relative path resolves against the config directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_file: Option<String>,

    /// Command whose output is loaded into the environment of every process.
    ///
    /// The command prints one JSON object of string or `null` values, as `direnv export json`
    /// does. It runs in the config directory, under `shell` or `/bin/sh`, and its string
    /// expands `${...}` variables.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_command: Option<String>,

    /// Literal file paths whose changes re-run this level's `env_command`.
    ///
    /// A relative path resolves against the command's working directory. No globs. Setting this
    /// without an `env_command` at the same level is a validation error.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_watch: Vec<String>,

    /// Extra variable names, or `PREFIX_*` patterns, that `env_command` evaluation keeps from the
    /// daemon's environment, beyond the fixed base list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_passthrough: Vec<String>,

    /// How long any one `env_command` may run, from spawn to exit and end of output.
    ///
    /// Accepts human-readable strings ("30s", "5m") or integer milliseconds. Unset falls back to
    /// 120 seconds. Setting this without an `env_command` anywhere is a validation error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_command_timeout: Option<HumanDuration>,

    /// The time limit of a task run whose task sets none. Unset reads as `"auto"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_timeout: Option<RunTimeout>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            shell: None,
            debounce: HumanDuration::from_millis(100),
            log_format: LogFormat::Pretty,
            name: None,
            env_file: None,
            env_command: None,
            env_watch: Vec::new(),
            env_passthrough: Vec::new(),
            env_command_timeout: None,
            run_timeout: None,
        }
    }
}

impl Settings {
    /// Get debounce time in milliseconds (for backwards compatibility).
    pub fn debounce_ms(&self) -> u64 {
        self.debounce.as_millis()
    }
}

/// Log output format.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    #[default]
    Pretty,
    Plain,
    Json,
}

/// Which output streams of a task or service are hidden from displays.
///
/// A silenced line is still kept in the log store, marked, and the API returns it. The TUI and the
/// console leave it out.
///
/// `zaz run-tasks` prints a failing task's silenced lines after it exits.
///
/// A passing task's are kept only under the `sqlite` backend. A paginated read from a daemon on
/// the same config returns them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Silence {
    /// Hide nothing (default).
    #[default]
    None,
    /// Hide stdout only.
    Stdout,
    /// Hide stderr only.
    Stderr,
    /// Hide all output. Only this hides a PTY service's output, since a PTY merges the streams.
    All,
}

/// A watch group that pairs file patterns with commands.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Group {
    /// Unique name for this group.
    pub name: String,

    /// Glob patterns to watch.
    pub patterns: Vec<String>,

    /// Glob patterns to ignore.
    pub ignore: Vec<String>,

    /// Groups that must be `Ready` before this one starts or restarts.
    pub depends_on: Vec<String>,

    /// Working directory for commands (defaults to config file directory).
    pub working_dir: Option<String>,

    /// File of `KEY=VALUE` lines loaded into the environment of all commands in this group.
    ///
    /// A relative path resolves against the config directory. Inline `env` wins over the file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env_file: Option<String>,

    /// Command whose output is loaded into the environment of all commands in this group.
    ///
    /// It runs in the group's working directory, after `env_file` and before inline `env`. See
    /// the `env_command` setting.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env_command: Option<String>,

    /// Literal file paths whose changes re-run this level's `env_command`.
    ///
    /// A relative path resolves against the command's working directory. No globs. Setting this
    /// without an `env_command` at the same level is a validation error.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_watch: Vec<String>,

    /// Environment variables for all commands in this group.
    /// These are merged with task/daemon-specific env vars.
    pub env: HashMap<String, String>,

    /// Task commands (run to completion).
    #[serde(alias = "task")]
    pub tasks: Vec<TaskCommand>,

    /// Service commands (long-running).
    #[serde(alias = "service", alias = "daemon", alias = "daemons")]
    pub services: Vec<ServiceCommand>,
}

/// A task command that runs to completion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskCommand {
    /// Display name for this command (derived from command if not set).
    #[serde(default)]
    name: Option<String>,

    /// Shell command to execute.
    pub command: String,

    /// Only run on file changes, not on initial startup.
    #[serde(default)]
    pub on_change_only: bool,

    /// How long a run of this task may take before it is stopped. Unset falls back to the
    /// `[settings]` value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_timeout: Option<RunTimeout>,

    /// Which output streams to hide from displays.
    #[serde(default)]
    pub silence: Silence,

    /// Working directory for this command (overrides group working_dir).
    #[serde(default)]
    pub working_dir: Option<String>,

    /// File of `KEY=VALUE` lines loaded into this task's environment.
    ///
    /// A relative path resolves against the config directory. Inline `env` wins over the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_file: Option<String>,

    /// Command whose output is loaded into this task's environment.
    ///
    /// It runs in the task's working directory, after `env_file` and before inline `env`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_command: Option<String>,

    /// Literal file paths whose changes re-run this level's `env_command`.
    ///
    /// A relative path resolves against the command's working directory. No globs. Setting this
    /// without an `env_command` at the same level is a validation error.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_watch: Vec<String>,

    /// Environment variables for this task (merged with group env).
    #[serde(default)]
    pub env: HashMap<String, String>,
}

impl TaskCommand {
    /// Create a new task command with explicit name.
    pub fn new(name: impl Into<String>, command: impl Into<String>) -> Self {
        Self {
            name: Some(name.into()),
            command: command.into(),
            on_change_only: false,
            run_timeout: None,
            silence: Silence::None,
            working_dir: None,
            env_file: None,
            env_command: None,
            env_watch: Vec::new(),
            env: HashMap::new(),
        }
    }

    /// Create a task command where name is derived from command.
    pub fn from_command(command: impl Into<String>) -> Self {
        Self {
            name: None,
            command: command.into(),
            on_change_only: false,
            run_timeout: None,
            silence: Silence::None,
            working_dir: None,
            env_file: None,
            env_command: None,
            env_watch: Vec::new(),
            env: HashMap::new(),
        }
    }

    /// Get the display name, deriving from command if not explicitly set.
    ///
    /// For commands like "cargo build", derives "cargo build".
    /// The name ends at the first `-`, so "cargo build --release" also derives "cargo build".
    pub fn name(&self) -> &str {
        self.name
            .as_deref()
            .unwrap_or_else(|| derive_name(&self.command))
    }

    /// Returns true if this task has an explicitly set name.
    pub fn has_explicit_name(&self) -> bool {
        self.name.is_some()
    }
}

/// Derive a display name from a command string.
///
/// Takes words up to the first `-`, `$`, `|`, `>`, or `<`, wherever it falls. A hyphen inside a
/// word ends the name too, so "./build-all.sh" derives "./build". The user docs state this rule.
fn derive_name(command: &str) -> &str {
    let mut end = 0;
    for (i, c) in command.char_indices() {
        if c == '-' || c == '$' || c == '|' || c == '>' || c == '<' {
            break;
        }
        if !c.is_whitespace() {
            end = i + c.len_utf8();
        }
    }
    command[..end].trim()
}

/// A service command that runs continuously.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceCommand {
    /// Display name for this service (derived from command if not set).
    #[serde(default)]
    name: Option<String>,

    /// Shell command to execute.
    pub command: String,

    /// Command run immediately before every spawn of this service, including the first
    /// start of a freshly-started group.
    ///
    /// Clears state a prior run left behind, such as a stale container, lockfile, or PID
    /// file. A failure is logged and the spawn proceeds.
    #[serde(default)]
    pub cleanup_command: Option<String>,

    /// Command that reports whether this service has finished starting. A zero exit means
    /// ready; any nonzero exit means not yet.
    ///
    /// Unset means a service counts as ready the moment it spawns, which is how every service
    /// behaved before this field existed.
    #[serde(default)]
    pub ready_check: Option<String>,

    /// Command that stops this service, replacing the signal sent to its process group.
    ///
    /// Lets a service that wraps an external system stop what it wraps rather than only its
    /// local process. A failure is logged and the stop proceeds.
    #[serde(default)]
    pub stop_command: Option<String>,

    /// Command that force kills this service, replacing the SIGKILL sent to its process
    /// group once `stop_timeout` elapses.
    #[serde(default)]
    pub kill_command: Option<String>,

    /// Signal to send when restarting.
    ///
    /// Unset falls back to SIGTERM. The distinction between unset and an explicit SIGTERM
    /// matters: setting a signal alongside `stop_command`, which replaces the signal
    /// outright, is a validation error.
    #[serde(default)]
    signal: Option<Signal>,

    /// Disable PTY allocation for this process.
    /// By default, PTY is enabled (no_pty = false).
    #[serde(default)]
    pub no_pty: bool,

    /// Which output streams to hide from displays.
    #[serde(default)]
    pub silence: Silence,

    /// Working directory for this service (overrides group working_dir).
    #[serde(default)]
    pub working_dir: Option<String>,

    /// Delay before starting the service (after tasks complete).
    /// Accepts human-readable strings ("500ms", "2s") or integer milliseconds.
    /// This is different from `debounce` which controls file change batching.
    #[serde(default, alias = "delay_ms")]
    pub delay: Option<HumanDuration>,

    /// How long to wait for the service to exit after its stop signal before escalating to
    /// SIGKILL. Applies to every restart and to daemon shutdown.
    ///
    /// Accepts human-readable strings ("30s", "2m") or integer milliseconds. Unset falls
    /// back to a 10-second default.
    #[serde(default)]
    pub stop_timeout: Option<HumanDuration>,

    /// How long `kill_command` gets to end the service, counted from when it starts.
    ///
    /// When it passes, a kill command still running is killed, and SIGKILL goes to the
    /// service's process group. Accepts human-readable strings ("30s", "2m") or integer
    /// milliseconds. Unset falls back to a 10-second default. Setting this without
    /// `kill_command` is a validation error.
    #[serde(default)]
    pub kill_timeout: Option<HumanDuration>,

    /// How long to wait between `ready_check` runs.
    ///
    /// Accepts human-readable strings ("250ms", "1s") or integer milliseconds. Unset falls
    /// back to a 100-millisecond default. Setting this without `ready_check` is a validation
    /// error.
    #[serde(default)]
    pub ready_poll_interval: Option<HumanDuration>,

    /// How long `ready_check` may keep failing before the service is treated as failed to
    /// start.
    ///
    /// Accepts human-readable strings ("30s", "2m") or integer milliseconds. Unset falls back
    /// to a 30-second default, which is longer than the stop timeout because legitimate
    /// startup times vary far more widely than shutdowns do. Setting this without
    /// `ready_check` is a validation error.
    #[serde(default)]
    pub ready_timeout: Option<HumanDuration>,

    /// Whether a restart waits while the service is still starting.
    ///
    /// Unset reads as off. Any other hold without `ready_check` is a validation error.
    #[serde(default)]
    restart_hold: Option<RestartHold>,

    /// File of `KEY=VALUE` lines loaded into this service's environment.
    ///
    /// A relative path resolves against the config directory. Inline `env` wins over the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_file: Option<String>,

    /// Command whose output is loaded into this service's environment.
    ///
    /// It runs in the service's working directory, after `env_file` and before inline `env`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_command: Option<String>,

    /// Literal file paths whose changes re-run this level's `env_command`.
    ///
    /// A relative path resolves against the command's working directory. No globs. Setting this
    /// without an `env_command` at the same level is a validation error.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_watch: Vec<String>,

    /// Environment variables for this service (merged with group env).
    #[serde(default)]
    pub env: HashMap<String, String>,
}

impl ServiceCommand {
    /// Create a new service command with explicit name.
    pub fn new(name: impl Into<String>, command: impl Into<String>) -> Self {
        Self {
            name: Some(name.into()),
            command: command.into(),
            cleanup_command: None,
            ready_check: None,
            stop_command: None,
            kill_command: None,
            signal: None,
            no_pty: false,
            silence: Silence::None,
            working_dir: None,
            delay: None,
            stop_timeout: None,
            kill_timeout: None,
            ready_poll_interval: None,
            ready_timeout: None,
            restart_hold: None,
            env_file: None,
            env_command: None,
            env_watch: Vec::new(),
            env: HashMap::new(),
        }
    }

    /// Create a service command where name is derived from command.
    pub fn from_command(command: impl Into<String>) -> Self {
        Self {
            name: None,
            command: command.into(),
            cleanup_command: None,
            ready_check: None,
            stop_command: None,
            kill_command: None,
            signal: None,
            no_pty: false,
            silence: Silence::None,
            working_dir: None,
            delay: None,
            stop_timeout: None,
            kill_timeout: None,
            ready_poll_interval: None,
            ready_timeout: None,
            restart_hold: None,
            env_file: None,
            env_command: None,
            env_watch: Vec::new(),
            env: HashMap::new(),
        }
    }

    /// Get the display name, deriving from command if not explicitly set.
    pub fn name(&self) -> &str {
        self.name
            .as_deref()
            .unwrap_or_else(|| derive_name(&self.command))
    }

    /// Returns true if this service has an explicitly set name.
    pub fn has_explicit_name(&self) -> bool {
        self.name.is_some()
    }

    /// Set the restart signal explicitly.
    pub fn with_signal(mut self, signal: Signal) -> Self {
        self.signal = Some(signal);
        self
    }

    /// Get the restart signal, falling back to SIGTERM when unset.
    pub fn signal(&self) -> Signal {
        self.signal.unwrap_or_default()
    }

    /// Returns true if this service has an explicitly set restart signal.
    pub fn has_explicit_signal(&self) -> bool {
        self.signal.is_some()
    }

    /// Set the restart hold explicitly.
    pub fn with_restart_hold(mut self, hold: RestartHold) -> Self {
        self.restart_hold = Some(hold);
        self
    }

    /// Get the restart hold, reading unset as off.
    pub fn restart_hold(&self) -> &RestartHold {
        self.restart_hold.as_ref().unwrap_or(&RestartHold::Off)
    }

    /// Get delay in milliseconds (for backwards compatibility).
    pub fn delay_ms(&self) -> Option<u64> {
        self.delay.map(|d| d.as_millis())
    }

    /// Get the configured stop timeout in milliseconds.
    ///
    /// Returns None when unset, leaving the default to the process layer.
    pub fn stop_timeout_ms(&self) -> Option<u64> {
        self.stop_timeout.map(|t| t.as_millis())
    }

    /// Get the configured kill timeout in milliseconds.
    ///
    /// Returns None when unset, leaving the default to the process layer.
    pub fn kill_timeout_ms(&self) -> Option<u64> {
        self.kill_timeout.map(|t| t.as_millis())
    }

    /// Get the configured readiness poll interval in milliseconds.
    ///
    /// Returns None when unset, leaving the default to the readiness poller.
    pub fn ready_poll_interval_ms(&self) -> Option<u64> {
        self.ready_poll_interval.map(|t| t.as_millis())
    }

    /// Get the configured readiness timeout in milliseconds.
    ///
    /// Returns None when unset, leaving the default to the readiness poller.
    pub fn ready_timeout_ms(&self) -> Option<u64> {
        self.ready_timeout.map(|t| t.as_millis())
    }
}

/// Unix signals for daemon control.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Signal {
    #[default]
    Sigterm,
    Sigint,
    Sighup,
    Sigkill,
    Sigquit,
    Sigusr1,
    Sigusr2,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(value: &str) -> Result<HumanDuration, serde::de::value::Error> {
        HumanDuration::deserialize(
            IntoDeserializer::<serde::de::value::Error>::into_deserializer(value),
        )
    }

    /// A sum past the largest `Duration` is a load error. Catches a parser panic, which takes the
    /// daemon down on a config it should reject.
    #[test]
    fn a_duration_that_overflows_while_adding_is_an_error_not_a_panic() {
        for value in [
            "18446744073709551615s 1000ms",
            "18446744073709551615s1000ms",
            "18446744073709551615 s 500ms 500 ms",
            "18446744073709551615s 1000ms soon",
            "18446744073709551615s 1s",
        ] {
            let message = read(value).unwrap_err().to_string();

            assert!(message.contains(value), "{message}");
            assert!(message.contains("too large"), "{message}");
        }
    }

    /// Catches the overflow check refusing what fits, or reading a sum as another value.
    #[test]
    fn a_duration_of_several_parts_that_fits_loads_as_their_sum() {
        let cases = [
            ("0", Duration::ZERO),
            ("1m30s", Duration::from_secs(90)),
            ("1h 2m 3s 4ms", Duration::from_millis(3_723_004)),
            (" 1 m 30 s ", Duration::from_secs(90)),
            ("1.5h", Duration::from_secs(5_400)),
            (
                "18446744073709551615s 999999999ns",
                Duration::new(u64::MAX, 999_999_999),
            ),
        ];

        for (value, expected) in cases {
            assert_eq!(read(value).unwrap().0, expected, "{value}");
        }
    }

    /// Reading a part at a time must reject what humantime rejects whole, for the same reason.
    /// Catches a split that accepts a fragment, or reports a position within a part.
    #[test]
    fn a_bad_duration_of_several_parts_reports_what_humantime_reports_of_the_whole() {
        for value in [
            "", " ", "1m 0", "1s0", "1m sec", "1m !", "1m30x", "1m30s!", "1m 2..s",
        ] {
            let expected = humantime::parse_duration(value).unwrap_err().to_string();

            let message = read(value).unwrap_err().to_string();

            assert!(message.contains(&expected), "{value:?}: {message}");
        }
    }
}
