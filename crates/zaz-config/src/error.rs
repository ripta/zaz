//! Error types for configuration parsing.

use std::fmt;
use std::ops::Range;
use std::path::PathBuf;
use thiserror::Error;

/// Errors that can occur when loading or parsing configuration.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// No configuration file found by the walk upward from `start_dir`.
    ///
    /// The walk visits every directory between `start_dir` and the filesystem
    /// root, so listing the paths it probed would print near-identical lines to
    /// say one thing. The message names where the walk began instead.
    #[error(
        "no {} found in {} or any parent directory",
        format_filenames(.filenames),
        .start_dir.display()
    )]
    NotFound {
        start_dir: PathBuf,
        filenames: &'static [&'static str],
    },

    /// Failed to read configuration file.
    #[error("failed to read config file {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// Unknown configuration file format.
    #[error("unknown config format for {path} (expected .toml or .json)")]
    UnknownFormat { path: PathBuf },

    /// TOML parsing error.
    #[error("TOML parse error: {message}{}", format_span(.span))]
    Toml {
        message: String,
        span: Option<Range<usize>>,
    },

    /// JSON parsing error.
    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),

    /// Validation errors (one or more).
    #[error("{0}")]
    Validation(#[from] ValidationErrors),
}

/// Location in source file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    /// Line number (1-indexed).
    pub line: usize,
    /// Column number (1-indexed).
    pub column: usize,
}

impl Span {
    /// Create a new span.
    pub fn new(line: usize, column: usize) -> Self {
        Self { line, column }
    }

    /// Convert a byte offset to a Span (line/column position).
    ///
    /// Both line and column are 1-indexed.
    pub fn from_byte_offset(source: &str, byte_offset: usize) -> Self {
        let mut line = 1;
        let mut column = 1;

        for (i, ch) in source.char_indices() {
            if i >= byte_offset {
                break;
            }
            if ch == '\n' {
                line += 1;
                column = 1;
            } else {
                column += 1;
            }
        }

        Self { line, column }
    }
}

impl fmt::Display for Span {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.line, self.column)
    }
}

/// A single validation error.
#[derive(Debug, Clone)]
pub struct ValidationError {
    /// Location in source file (if known).
    pub span: Option<Span>,
    /// Error category with details.
    pub kind: ValidationErrorKind,
    /// Suggested fix (if available).
    pub hint: Option<String>,
}

impl ValidationError {
    /// Create a new validation error.
    pub fn new(kind: ValidationErrorKind) -> Self {
        Self {
            span: None,
            kind,
            hint: None,
        }
    }

    /// Add a span to this error.
    pub fn with_span(mut self, span: Span) -> Self {
        self.span = Some(span);
        self
    }

    /// Add a hint to this error.
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Get error code for JSON output.
    pub fn code(&self) -> &'static str {
        self.kind.code()
    }
}

impl ValidationError {
    /// The error as one line that ends in its code, with the hint on the line after.
    pub fn display_with_code(&self) -> String {
        let mut out = String::new();

        if let Some(span) = &self.span {
            out.push_str(&format!("{span}: "));
        }
        out.push_str(&format!("{} [{}]", self.kind, self.code()));

        if let Some(hint) = &self.hint {
            out.push_str(&format!("\n               hint: {hint}"));
        }

        out
    }
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Location prefix
        if let Some(span) = &self.span {
            write!(f, "{}: ", span)?;
        }

        // Error message
        write!(f, "{}", self.kind)?;

        // Hint on next line, indented
        if let Some(hint) = &self.hint {
            write!(f, "\n               hint: {}", hint)?;
        }

        Ok(())
    }
}

/// Categories of validation errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationErrorKind {
    /// Group name is empty.
    EmptyGroupName {
        /// Index of the group in the config.
        index: usize,
    },
    /// Duplicate group name.
    DuplicateGroupName {
        /// The duplicated name.
        name: String,
        /// Index of the first occurrence.
        first_index: usize,
        /// Index of the duplicate.
        second_index: usize,
    },
    /// Group has no patterns and no commands.
    EmptyGroup {
        /// Name of the empty group.
        name: String,
    },
    /// Unknown dependency reference.
    UnknownDependency {
        /// Name of the group with the bad dependency.
        group: String,
        /// Name of the unknown dependency.
        dependency: String,
    },
    /// Group depends on itself.
    SelfDependency {
        /// Name of the group.
        group: String,
    },
    /// Dependency cycle detected.
    DependencyCycle {
        /// The cycle path.
        cycle: Vec<String>,
    },
    /// Invalid glob pattern.
    InvalidPattern {
        /// Name of the group.
        group: String,
        /// The invalid pattern.
        pattern: String,
        /// Error message from the glob parser.
        error: String,
    },
    /// Invalid ignore pattern.
    InvalidIgnorePattern {
        /// Name of the group.
        group: String,
        /// The invalid pattern.
        pattern: String,
        /// Error message from the glob parser.
        error: String,
    },
    /// Task has empty command.
    EmptyTaskCommand {
        /// Name of the group.
        group: String,
        /// Name of the task.
        task: String,
    },
    /// Duplicate task name.
    DuplicateTaskName {
        /// Name of the group.
        group: String,
        /// The duplicated name.
        name: String,
    },
    /// Service has an empty command field.
    EmptyServiceCommand {
        /// Name of the group.
        group: String,
        /// Name of the service.
        service: String,
        /// The offending field, e.g. `command` or `cleanup_command`.
        field: String,
    },
    /// Duplicate service name.
    DuplicateServiceName {
        /// Name of the group.
        group: String,
        /// The duplicated name.
        name: String,
    },
    /// A task and a service in one group share a name. A restart and a log read name a process by
    /// its name alone, so the two could not be told apart.
    DuplicateProcessName {
        /// Name of the group.
        group: String,
        /// The shared name.
        name: String,
    },
    /// Service command references a file-context built-in variable
    /// (`${zaz:files}`, `${zaz:dirs}`, `${zaz:prefix}`) which is never
    /// populated for service spawns.
    ServiceCommandFileBuiltin {
        /// Name of the group.
        group: String,
        /// Name of the service.
        service: String,
        /// The offending field, e.g. `command` or `cleanup_command`.
        field: String,
        /// The offending built-in name, e.g. `zaz:files`.
        builtin: String,
    },
    /// A task or service command field references a variable that neither `[variables]` nor a
    /// built-in defines, so it could only fail when it runs.
    UndefinedVariable {
        /// Name of the group.
        group: String,
        /// The owner, such as `task 'build'` or `service 'web'`.
        owner: String,
        /// The offending field, e.g. `command` or `stop_command`.
        field: String,
        /// The undefined variable name.
        name: String,
    },
    /// Service specifies its stop mechanism twice, as both a signal and a command.
    ConflictingStopMechanism {
        /// Name of the group.
        group: String,
        /// Name of the service.
        service: String,
    },
    /// Service sets a `kill_timeout` without a `kill_command` for it to bound.
    KillTimeoutWithoutCommand {
        /// Name of the group.
        group: String,
        /// Name of the service.
        service: String,
    },
    /// Service sets a field that acts on its readiness without configuring a `ready_check`.
    ReadyTuningWithoutCheck {
        /// Name of the group.
        group: String,
        /// Name of the service.
        service: String,
        /// The offending field, `ready_poll_interval`, `ready_timeout`, or `restart_hold`.
        field: String,
    },
    /// Service sets a `ready_poll_interval` of zero, which would poll without pausing.
    ZeroReadyPollInterval {
        /// Name of the group.
        group: String,
        /// Name of the service.
        service: String,
    },
    /// Service sets a `restart_hold` of zero, which `"off"` already says.
    ZeroRestartHold {
        /// Name of the group.
        group: String,
        /// Name of the service.
        service: String,
    },
    /// Service sets a `restart_hold` that is none of its three forms.
    InvalidRestartHold {
        /// Name of the group.
        group: String,
        /// Name of the service.
        service: String,
        /// The value as written.
        value: String,
    },
    /// A task or `[settings]` sets a `run_timeout` of zero, which would stop every run at once.
    ZeroRunTimeout {
        /// What holds it, `settings` or a task such as `group 'api': task 'build'`.
        owner: String,
    },
    /// A task or `[settings]` sets a `run_timeout` that is neither of its two forms.
    InvalidRunTimeout {
        /// What holds it, `settings` or a task such as `group 'api': task 'build'`.
        owner: String,
        /// The value as written.
        value: String,
    },
    /// `env_command_timeout` is set and no level of the config sets an `env_command`.
    EnvCommandTimeoutWithoutCommand,
    /// A level lists `env_watch` paths and sets no `env_command` of its own to re-run.
    EnvWatchWithoutCommand {
        /// The level, such as `group 'api'`.
        level: String,
    },
    /// An `env_command` references a file-context built-in variable, which is never populated
    /// because the command runs at load.
    EnvCommandFileBuiltin {
        /// The declaring field, such as `group 'api' env_command`.
        field: String,
        /// The offending built-in name, e.g. `zaz:files`.
        builtin: String,
    },
    /// An `env_command` references a variable that `[variables]` does not define.
    EnvCommandUndefinedVariable {
        /// The declaring field, such as `group 'api' env_command`.
        field: String,
        /// The undefined variable name.
        name: String,
    },
    /// An `env_command` holds a `${` with no closing brace.
    EnvCommandMalformedVariable {
        /// The declaring field, such as `group 'api' env_command`.
        field: String,
    },
    /// An `env_passthrough` entry is not a variable name or a `PREFIX_*` pattern.
    InvalidEnvPassthrough {
        /// The entry as written.
        entry: String,
        /// What is wrong with it.
        problem: String,
    },
    /// A key that no config table defines.
    UnknownKey {
        /// The unrecognized key.
        key: String,
        /// The table holding the key, such as `settings` or `group[1].task[0]`. Empty for the
        /// top level.
        table: String,
    },
}

impl ValidationErrorKind {
    /// Get error code for JSON output.
    pub fn code(&self) -> &'static str {
        match self {
            Self::EmptyGroupName { .. } => "empty_group_name",
            Self::DuplicateGroupName { .. } => "duplicate_group_name",
            Self::EmptyGroup { .. } => "empty_group",
            Self::UnknownDependency { .. } => "unknown_dependency",
            Self::SelfDependency { .. } => "self_dependency",
            Self::DependencyCycle { .. } => "dependency_cycle",
            Self::InvalidPattern { .. } => "invalid_pattern",
            Self::InvalidIgnorePattern { .. } => "invalid_ignore_pattern",
            Self::EmptyTaskCommand { .. } => "empty_task_command",
            Self::DuplicateTaskName { .. } => "duplicate_task_name",
            Self::EmptyServiceCommand { .. } => "empty_service_command",
            Self::DuplicateServiceName { .. } => "duplicate_service_name",
            Self::DuplicateProcessName { .. } => "duplicate_process_name",
            Self::ServiceCommandFileBuiltin { .. } => "service_command_file_builtin",
            Self::UndefinedVariable { .. } => "undefined_variable",
            Self::ConflictingStopMechanism { .. } => "conflicting_stop_mechanism",
            Self::KillTimeoutWithoutCommand { .. } => "kill_timeout_without_command",
            Self::ReadyTuningWithoutCheck { .. } => "ready_tuning_without_check",
            Self::ZeroReadyPollInterval { .. } => "zero_ready_poll_interval",
            Self::ZeroRestartHold { .. } => "zero_restart_hold",
            Self::InvalidRestartHold { .. } => "invalid_restart_hold",
            Self::ZeroRunTimeout { .. } => "zero_run_timeout",
            Self::InvalidRunTimeout { .. } => "invalid_run_timeout",
            Self::EnvCommandTimeoutWithoutCommand => "env_command_timeout_without_command",
            Self::EnvWatchWithoutCommand { .. } => "env_watch_without_command",
            Self::EnvCommandFileBuiltin { .. } => "env_command_file_builtin",
            Self::EnvCommandUndefinedVariable { .. } => "env_command_undefined_variable",
            Self::EnvCommandMalformedVariable { .. } => "env_command_malformed_variable",
            Self::InvalidEnvPassthrough { .. } => "invalid_env_passthrough",
            Self::UnknownKey { .. } => "unknown_key",
        }
    }
}

impl fmt::Display for ValidationErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyGroupName { index } => {
                write!(f, "group[{}]: name cannot be empty", index)
            }
            Self::DuplicateGroupName {
                name,
                first_index,
                second_index,
            } => {
                write!(
                    f,
                    "group[{}]: duplicate name '{}' (first defined at group[{}])",
                    second_index, name, first_index
                )
            }
            Self::EmptyGroup { name } => {
                write!(f, "group '{}': has no patterns and no commands", name)
            }
            Self::UnknownDependency { group, dependency } => {
                write!(
                    f,
                    "group '{}': depends_on references unknown group '{}'",
                    group, dependency
                )
            }
            Self::SelfDependency { group } => {
                write!(f, "group '{}': cannot depend on itself", group)
            }
            Self::DependencyCycle { cycle } => {
                write!(f, "dependency cycle detected: {}", cycle.join(" -> "))
            }
            Self::InvalidPattern {
                group,
                pattern,
                error,
            } => {
                write!(
                    f,
                    "group '{}': invalid pattern '{}': {}",
                    group, pattern, error
                )
            }
            Self::InvalidIgnorePattern {
                group,
                pattern,
                error,
            } => {
                write!(
                    f,
                    "group '{}': invalid ignore pattern '{}': {}",
                    group, pattern, error
                )
            }
            Self::EmptyTaskCommand { group, task } => {
                write!(f, "group '{}': task '{}' has empty command", group, task)
            }
            Self::DuplicateTaskName { group, name } => {
                write!(f, "group '{}': duplicate task name '{}'", group, name)
            }
            Self::EmptyServiceCommand {
                group,
                service,
                field,
            } => {
                write!(
                    f,
                    "group '{}': service '{}' has empty {}",
                    group, service, field
                )
            }
            Self::DuplicateServiceName { group, name } => {
                write!(f, "group '{}': duplicate service name '{}'", group, name)
            }
            Self::DuplicateProcessName { group, name } => {
                write!(
                    f,
                    "group '{}': a task and a service share the name '{}'",
                    group, name
                )
            }
            Self::ServiceCommandFileBuiltin {
                group,
                service,
                field,
                builtin,
            } => {
                write!(
                    f,
                    "group '{}': service '{}' {} references ${{{}}}, which is only \
                     populated for file-change triggers and is unavailable to services",
                    group, service, field, builtin
                )
            }
            Self::UndefinedVariable {
                group,
                owner,
                field,
                name,
            } => {
                write!(
                    f,
                    "group '{group}': {owner} {field} references ${{{name}}}, which [variables] \
                     does not define"
                )
            }
            Self::ConflictingStopMechanism { group, service } => {
                write!(
                    f,
                    "group '{}': service '{}' sets both signal and stop_command",
                    group, service
                )
            }
            Self::KillTimeoutWithoutCommand { group, service } => {
                write!(
                    f,
                    "group '{}': service '{}' sets kill_timeout without a kill_command",
                    group, service
                )
            }
            Self::ReadyTuningWithoutCheck {
                group,
                service,
                field,
            } => {
                write!(
                    f,
                    "group '{}': service '{}' sets {} without a ready_check",
                    group, service, field
                )
            }
            Self::ZeroReadyPollInterval { group, service } => {
                write!(
                    f,
                    "group '{}': service '{}' has a zero ready_poll_interval",
                    group, service
                )
            }
            Self::ZeroRestartHold { group, service } => {
                write!(
                    f,
                    "group '{group}': service '{service}' has a zero restart_hold"
                )
            }
            Self::InvalidRestartHold {
                group,
                service,
                value,
            } => {
                write!(
                    f,
                    "group '{group}': service '{service}' has an invalid restart_hold '{value}'"
                )
            }
            Self::ZeroRunTimeout { owner } => write!(f, "{owner} has a zero run_timeout"),
            Self::InvalidRunTimeout { owner, value } => {
                write!(f, "{owner} has an invalid run_timeout '{value}'")
            }
            Self::EnvCommandTimeoutWithoutCommand => {
                write!(
                    f,
                    "settings: env_command_timeout is set but no env_command exists to time"
                )
            }
            Self::EnvWatchWithoutCommand { level } => {
                write!(
                    f,
                    "{level}: env_watch is set but the same level has no env_command to re-run"
                )
            }
            Self::EnvCommandFileBuiltin { field, builtin } => {
                write!(
                    f,
                    "{field} references ${{{builtin}}}, which is only populated for file-change \
                     triggers and is unavailable to a command that runs at load"
                )
            }
            Self::EnvCommandUndefinedVariable { field, name } => {
                write!(
                    f,
                    "{field} references ${{{name}}}, which [variables] does not define"
                )
            }
            Self::EnvCommandMalformedVariable { field } => {
                write!(f, "{field} has a '${{' with no closing '}}'")
            }
            Self::InvalidEnvPassthrough { entry, problem } => {
                write!(f, "settings: env_passthrough entry '{entry}': {problem}")
            }
            Self::UnknownKey { key, table } if table.is_empty() => {
                write!(f, "unknown key '{}' at the top level", key)
            }
            Self::UnknownKey { key, table } => {
                write!(f, "unknown key '{}' in {}", key, table)
            }
        }
    }
}

/// Collection of validation errors.
#[derive(Debug, Clone, Default)]
pub struct ValidationErrors {
    errors: Vec<ValidationError>,
}

impl ValidationErrors {
    /// Create a new empty collection.
    pub fn new() -> Self {
        Self { errors: Vec::new() }
    }

    /// Check if there are no errors.
    pub fn is_empty(&self) -> bool {
        self.errors.is_empty()
    }

    /// Get the number of errors.
    pub fn len(&self) -> usize {
        self.errors.len()
    }

    /// Add an error to the collection.
    pub fn push(&mut self, error: ValidationError) {
        self.errors.push(error);
    }

    /// Add every error from another collection.
    pub fn extend(&mut self, other: ValidationErrors) {
        self.errors.extend(other.errors);
    }

    /// Get an iterator over the errors.
    pub fn iter(&self) -> impl Iterator<Item = &ValidationError> {
        self.errors.iter()
    }

    /// A header, then each error through [`ValidationError::display_with_code`].
    pub fn display_with_codes(&self) -> String {
        let mut out = String::from("configuration validation failed:");

        for error in &self.errors {
            out.push('\n');
            out.push_str(&error.display_with_code());
        }

        out
    }

    /// Convert to a Result, returning Ok if empty.
    pub fn into_result(self) -> Result<(), Self> {
        if self.is_empty() {
            Ok(())
        } else {
            Err(self)
        }
    }
}

impl fmt::Display for ValidationErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "configuration validation failed:")?;
        for error in &self.errors {
            write!(f, "\n{}", error)?;
        }
        Ok(())
    }
}

impl std::error::Error for ValidationErrors {}

impl IntoIterator for ValidationErrors {
    type Item = ValidationError;
    type IntoIter = std::vec::IntoIter<ValidationError>;

    fn into_iter(self) -> Self::IntoIter {
        self.errors.into_iter()
    }
}

impl<'a> IntoIterator for &'a ValidationErrors {
    type Item = &'a ValidationError;
    type IntoIter = std::slice::Iter<'a, ValidationError>;

    fn into_iter(self) -> Self::IntoIter {
        self.errors.iter()
    }
}

fn format_filenames(filenames: &[&str]) -> String {
    filenames.join(" or ")
}

fn format_span(span: &Option<Range<usize>>) -> String {
    match span {
        Some(range) => format!(" at bytes {}..{}", range.start, range.end),
        None => String::new(),
    }
}

impl ConfigError {
    /// Recovery suggestion for variants where a concrete next step exists.
    /// Returns `None` for terminal errors with no actionable recovery.
    pub fn hint(&self) -> Option<&'static str> {
        match self {
            Self::NotFound { .. } => Some("create one, or pass --config <PATH>"),
            _ => None,
        }
    }

    /// A stable code for a failure that is not a single validation error.
    ///
    /// `zaz check --json` and the daemon's `load_error` both report this code. Every read, format,
    /// and parse failure is `parse_error`. A validation failure reports the code of its first
    /// error, since each of its errors carries its own.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound { .. } => "config_not_found",
            Self::Io { .. } | Self::UnknownFormat { .. } | Self::Toml { .. } | Self::Json(_) => {
                "parse_error"
            }
            Self::Validation(errors) => errors
                .iter()
                .next()
                .map_or("config_invalid", ValidationError::code),
        }
    }

    /// Check if this is a "not found" error.
    pub fn is_not_found(&self) -> bool {
        matches!(self, ConfigError::NotFound { .. })
    }

    /// Check if this is a validation error.
    pub fn is_validation(&self) -> bool {
        matches!(self, ConfigError::Validation(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_not_found_error_display() {
        let err = ConfigError::NotFound {
            start_dir: PathBuf::from("/tmp/project/crates"),
            filenames: &["zaz.toml", "zaz.json"],
        };

        assert_eq!(
            err.to_string(),
            "no zaz.toml or zaz.json found in /tmp/project/crates or any parent directory"
        );
    }

    #[test]
    fn test_not_found_error_hint() {
        let err = ConfigError::NotFound {
            start_dir: PathBuf::from("/tmp/project/crates"),
            filenames: &["zaz.toml", "zaz.json"],
        };

        assert_eq!(err.hint(), Some("create one, or pass --config <PATH>"));
        assert_eq!(
            ConfigError::UnknownFormat {
                path: PathBuf::from("zaz.yaml")
            }
            .hint(),
            None
        );
    }

    #[test]
    fn test_toml_error_with_span() {
        let err = ConfigError::Toml {
            message: "expected value".to_string(),
            span: Some(10..15),
        };
        let msg = err.to_string();
        assert!(msg.contains("expected value"));
        assert!(msg.contains("bytes 10..15"));
    }

    #[test]
    fn test_validation_error() {
        let mut errors = ValidationErrors::new();
        errors.push(ValidationError::new(
            ValidationErrorKind::DuplicateGroupName {
                name: "foo".to_string(),
                first_index: 0,
                second_index: 1,
            },
        ));
        let err = ConfigError::Validation(errors);
        assert!(err.is_validation());
        assert!(err.to_string().contains("duplicate name"));
    }

    #[test]
    fn test_validation_error_with_span_and_hint() {
        let error = ValidationError::new(ValidationErrorKind::UnknownDependency {
            group: "frontend".to_string(),
            dependency: "star".to_string(),
        })
        .with_span(Span::new(23, 1))
        .with_hint("Available groups are: backend, protobuf");

        let msg = error.to_string();
        assert!(msg.contains("23:1"));
        assert!(msg.contains("unknown group 'star'"));
        assert!(msg.contains("hint: Available groups are"));
    }

    #[test]
    fn test_validation_error_codes() {
        assert_eq!(
            ValidationErrorKind::EmptyGroupName { index: 0 }.code(),
            "empty_group_name"
        );
        assert_eq!(
            ValidationErrorKind::DependencyCycle {
                cycle: vec!["a".to_string()]
            }
            .code(),
            "dependency_cycle"
        );
    }

    /// Every code a validation error can report has a row in the CLI reference.
    ///
    /// `zaz check --json` readers look the codes up there. They are read from `code()` in this
    /// file, so a new variant needs no second list. Rows are not checked for what they say.
    #[test]
    fn test_every_validation_code_is_in_the_cli_reference() {
        let source = include_str!("error.rs");
        let (_, arms) = source
            .split_once("impl ValidationErrorKind {")
            .expect("the impl that holds code()");
        let (arms, _) = arms
            .split_once("impl fmt::Display for ValidationErrorKind")
            .expect("the Display impl after it");
        let codes: Vec<&str> = arms
            .lines()
            .filter_map(|line| line.split_once("=> \""))
            .filter_map(|(_, rest)| rest.split('"').next())
            .collect();
        assert_eq!(
            codes.len(),
            arms.matches("=>").count(),
            "an arm of code() does not hold its code on the line of its arrow: {codes:?}"
        );

        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/cli.md");
        let reference = std::fs::read_to_string(path).unwrap();
        let missing: Vec<&str> = codes
            .into_iter()
            .filter(|code| !reference.contains(&format!("\n| `{code}` |")))
            .collect();

        assert!(missing.is_empty(), "no row in docs/cli.md for {missing:?}");
    }

    #[test]
    fn test_validation_errors_collection() {
        let mut errors = ValidationErrors::new();
        assert!(errors.is_empty());
        assert_eq!(errors.len(), 0);

        errors.push(ValidationError::new(ValidationErrorKind::EmptyGroupName {
            index: 0,
        }));
        errors.push(ValidationError::new(ValidationErrorKind::EmptyGroupName {
            index: 1,
        }));

        assert!(!errors.is_empty());
        assert_eq!(errors.len(), 2);
        assert_eq!(errors.iter().count(), 2);

        // Test into_result
        let result = errors.into_result();
        assert!(result.is_err());
    }
}
