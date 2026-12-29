//! Configuration parsing for zaz.
//!
//! Supports both TOML and JSON formats, auto-detected by file extension.

mod env_command;
mod env_file;
mod error;
mod schema;
mod toml_spanned;
mod unknown_keys;
pub mod user;
mod validate;

pub use env_command::{env_command_sources, env_watch_sources, EnvCommandSource, EnvWatchSource};
pub use env_file::{
    env_file_sources, parse_env_file, read_env_file, read_env_files, EnvFileError,
    EnvFileErrorKind, EnvFileLevel, EnvFileNotRead, EnvFileReads, EnvFileSource, ParseProblem,
    SpecialFiles,
};
pub use error::{ConfigError, Span, ValidationError, ValidationErrorKind, ValidationErrors};
pub use schema::{
    parse_duration, Config, Group, HumanDuration, LogFormat, RestartHold, RunTimeout,
    ServiceCommand, Settings, Signal, Silence, TaskCommand,
};
pub use toml_spanned::SpanInfo;
pub use user::{
    load_user_config, read_records_setting, user_config_path, ColorRule, LogColorConfig,
    LogStorageBackend, LogStorageConfig, NotificationConfig, RecordsSetting, SqliteStorageConfig,
    TuiStylePreference, UserConfig,
};
pub use validate::validate;

use std::path::{Path, PathBuf};

/// Default configuration file names to search for.
pub const CONFIG_FILES: &[&str] = &["zaz.toml", "zaz.json"];

/// Make a config path absolute without resolving symlinks.
///
/// A bare filename such as `zaz.toml` has an empty parent, which is not a usable directory.
/// Making the path absolute once keeps every directory derived from it valid. This avoids
/// `canonicalize` so symlinks in the path are preserved.
pub fn absolute_config_path(path: &Path) -> Result<PathBuf, ConfigError> {
    std::path::absolute(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Resolve a relative `working_dir` against the config directory.
///
/// An absolute value is returned unchanged. The config directory is expected to be absolute.
pub fn resolve_against_config_dir(config_dir: &Path, dir: &str) -> PathBuf {
    config_dir.join(dir)
}

/// Load configuration from a file, auto-detecting format by extension.
pub fn load<P: AsRef<Path>>(path: P) -> Result<Config, ConfigError> {
    let path = path.as_ref();
    let contents = std::fs::read_to_string(path).map_err(|e| ConfigError::Io {
        path: path.to_path_buf(),
        source: e,
    })?;

    match path.extension().and_then(|e| e.to_str()) {
        Some("toml") => {
            let collected = unknown_keys::collect_toml(&contents)?;
            let doc = toml_edit::Document::parse(contents.as_str()).ok();
            let span_info = doc.as_ref().map(toml_spanned::SpanInfo::from_document);

            let mut errors =
                unknown_keys::unknown_key_errors(&collected.ignored, doc.as_ref(), &contents);
            validate::collect_errors(
                &collected.config,
                &contents,
                span_info.as_ref(),
                &mut errors,
            );
            errors.into_result()?;

            Ok(collected.config)
        }
        Some("json") => {
            let collected = unknown_keys::collect_json(&contents)?;

            let mut errors = unknown_keys::unknown_key_errors(&collected.ignored, None, &contents);
            validate::collect_errors(&collected.config, &contents, None, &mut errors);
            errors.into_result()?;

            Ok(collected.config)
        }
        _ => Err(ConfigError::UnknownFormat {
            path: path.to_path_buf(),
        }),
    }
}

/// Load configuration without running the semantic validation passes.
///
/// Unknown keys are still rejected. Duplicate names, dependency problems, and bad patterns are
/// not checked.
pub fn load_unvalidated<P: AsRef<Path>>(path: P) -> Result<Config, ConfigError> {
    let path = path.as_ref();
    let contents = std::fs::read_to_string(path).map_err(|e| ConfigError::Io {
        path: path.to_path_buf(),
        source: e,
    })?;

    match path.extension().and_then(|e| e.to_str()) {
        Some("toml") => parse_toml(&contents),
        Some("json") => parse_json(&contents),
        _ => Err(ConfigError::UnknownFormat {
            path: path.to_path_buf(),
        }),
    }
}

/// Read `[settings] log_format` alone, apart from the rest of the config.
///
/// Logging starts before the config loads, and it has to report a config that does not load. So an
/// error elsewhere in the file does not change the answer. A file that cannot be read or parsed, or
/// a value that is not a format, gives the default. The load that follows reports the error itself.
pub fn read_log_format(path: &Path) -> LogFormat {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return LogFormat::default();
    };

    let document: Option<serde_json::Value> = match path.extension().and_then(|e| e.to_str()) {
        Some("toml") => toml::from_str(&contents).ok(),
        Some("json") => serde_json::from_str(&contents).ok(),
        _ => None,
    };

    document
        .and_then(|document| document.get("settings")?.get("log_format").cloned())
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default()
}

/// Parse TOML configuration.
///
/// Unknown keys are reported as validation errors with their line and column.
pub fn parse_toml(contents: &str) -> Result<Config, ConfigError> {
    let collected = unknown_keys::collect_toml(contents)?;
    if collected.ignored.is_empty() {
        return Ok(collected.config);
    }

    let doc = toml_edit::Document::parse(contents).ok();
    unknown_keys::unknown_key_errors(&collected.ignored, doc.as_ref(), contents).into_result()?;

    Ok(collected.config)
}

/// Parse JSON configuration.
///
/// Unknown keys are reported as validation errors. JSON errors carry no location.
pub fn parse_json(contents: &str) -> Result<Config, ConfigError> {
    let collected = unknown_keys::collect_json(contents)?;
    unknown_keys::unknown_key_errors(&collected.ignored, None, contents).into_result()?;

    Ok(collected.config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_absolute_config_path_makes_relative_paths_absolute() {
        let cwd = std::env::current_dir().unwrap();

        for given in ["zaz.toml", "./zaz.toml"] {
            let absolute = absolute_config_path(Path::new(given)).unwrap();

            assert!(absolute.is_absolute(), "{given} -> {}", absolute.display());
            assert_eq!(absolute.parent(), Some(cwd.as_path()), "{given}");
        }

        let already = absolute_config_path(Path::new("/etc/zaz.toml")).unwrap();
        assert_eq!(already, Path::new("/etc/zaz.toml"));
    }

    #[test]
    fn test_resolve_against_config_dir() {
        let dir = Path::new("/project");

        assert_eq!(
            resolve_against_config_dir(dir, "sub/dir"),
            Path::new("/project/sub/dir")
        );
        assert_eq!(
            resolve_against_config_dir(dir, "/elsewhere"),
            Path::new("/elsewhere")
        );
    }

    #[test]
    fn test_parse_minimal_toml() {
        let config = parse_toml("").unwrap();
        assert!(config.groups.is_empty());
    }

    #[test]
    fn test_parse_minimal_json() {
        let config = parse_json("{}").unwrap();
        assert!(config.groups.is_empty());
    }

    #[test]
    fn test_parse_full_toml() {
        let toml = r#"
[settings]
shell = "bash"
debounce_ms = 200
log_format = "json"

[variables]
build_dir = "./build"

[[group]]
name = "backend"
patterns = ["**/*.go"]
ignore = ["**/vendor/**"]

[[group.task]]
name = "test"
command = "go test ./..."

[[group.daemon]]
name = "server"
command = "./server"
signal = "SIGTERM"
no_pty = false
"#;
        let config = parse_toml(toml).unwrap();
        assert_eq!(config.settings.shell, Some("bash".to_string()));
        assert_eq!(config.settings.debounce_ms(), 200);
        assert_eq!(config.settings.log_format, LogFormat::Json);
        assert_eq!(
            config.variables.get("build_dir"),
            Some(&"./build".to_string())
        );
        assert_eq!(config.groups.len(), 1);
        assert_eq!(config.groups[0].name, "backend");
        assert_eq!(config.groups[0].tasks.len(), 1);
        assert_eq!(config.groups[0].services.len(), 1);
    }

    #[test]
    fn test_parse_full_json() {
        let json = r#"{
            "settings": {
                "shell": "bash",
                "debounce_ms": 200,
                "log_format": "json"
            },
            "variables": {
                "build_dir": "./build"
            },
            "groups": [{
                "name": "backend",
                "patterns": ["**/*.go"],
                "ignore": ["**/vendor/**"],
                "tasks": [{
                    "name": "test",
                    "command": "go test ./..."
                }],
                "daemons": [{
                    "name": "server",
                    "command": "./server",
                    "signal": "SIGTERM",
                    "no_pty": false
                }]
            }]
        }"#;
        let config = parse_json(json).unwrap();
        assert_eq!(config.settings.shell, Some("bash".to_string()));
        assert_eq!(config.groups.len(), 1);
        assert_eq!(config.groups[0].name, "backend");
    }

    #[test]
    fn test_toml_group_alias() {
        // Test that [[group]] works (the alias for groups)
        let toml = r#"
[[group]]
name = "test"
patterns = ["*.txt"]
"#;
        let config = parse_toml(toml).unwrap();
        assert_eq!(config.groups.len(), 1);
    }

    #[test]
    fn test_json_daemon_alias() {
        // Test that the deprecated "daemon" key still works as an alias for "services"
        let json = r#"{
            "groups": [{
                "name": "test",
                "patterns": ["*.txt"],
                "daemon": [{
                    "name": "srv",
                    "command": "./srv"
                }]
            }]
        }"#;
        let config = parse_json(json).unwrap();
        assert_eq!(config.groups[0].services.len(), 1);
    }

    #[test]
    fn test_service_and_daemon_parse_identically() {
        let body = r#"
name = "server"
command = "./server"
signal = "SIGTERM"
delay = "500ms"
"#;
        let service_toml = format!(
            "[[group]]\nname = \"backend\"\npatterns = [\"*.rs\"]\n\n[[group.service]]{body}"
        );
        let daemon_toml = format!(
            "[[group]]\nname = \"backend\"\npatterns = [\"*.rs\"]\n\n[[group.daemon]]{body}"
        );

        let from_service = parse_toml(&service_toml).unwrap();
        let from_daemon = parse_toml(&daemon_toml).unwrap();

        assert_eq!(from_service.groups[0].services.len(), 1);
        assert_eq!(from_daemon.groups[0].services.len(), 1);
        assert_eq!(from_service, from_daemon);
    }

    #[test]
    fn test_default_values() {
        let config = parse_toml("").unwrap();
        assert_eq!(config.settings.debounce_ms(), 100);
        assert_eq!(config.settings.log_format, LogFormat::Pretty);
        assert!(config.settings.shell.is_none());
    }

    #[test]
    fn test_signal_parsing() {
        let toml = r#"
[[group]]
name = "test"
patterns = ["*.txt"]

[[group.daemon]]
name = "srv"
command = "./srv"
signal = "SIGHUP"
"#;
        let config = parse_toml(toml).unwrap();
        assert_eq!(config.groups[0].services[0].signal(), Signal::Sighup);
    }

    #[test]
    fn test_depends_on() {
        let toml = r#"
[[group]]
name = "backend"
patterns = ["**/*.go"]

[[group]]
name = "frontend"
patterns = ["**/*.ts"]
depends_on = ["backend"]
"#;
        let config = parse_toml(toml).unwrap();
        assert_eq!(config.groups[1].depends_on, vec!["backend"]);
    }

    #[test]
    fn test_invalid_toml() {
        let result = parse_toml("invalid = [");
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), ConfigError::Toml { .. }));
    }

    #[test]
    fn test_invalid_json() {
        let result = parse_json("{invalid}");
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), ConfigError::Json(_)));
    }

    #[test]
    fn test_silence_parsing() {
        use crate::Silence;

        let toml = r#"
[[group]]
name = "test"
patterns = ["*.txt"]

[[group.task]]
name = "quiet"
command = "echo hello"
silence = "all"

[[group.task]]
name = "stdout_only"
command = "echo hello"
silence = "stderr"

[[group.daemon]]
name = "srv"
command = "./srv"
silence = "stdout"
"#;
        let config = parse_toml(toml).unwrap();

        // Task with silence = "all"
        assert_eq!(config.groups[0].tasks[0].silence, Silence::All);
        // Task with silence = "stderr" (shows only stderr)
        assert_eq!(config.groups[0].tasks[1].silence, Silence::Stderr);
        // Daemon with silence = "stdout"
        assert_eq!(config.groups[0].services[0].silence, Silence::Stdout);
    }

    #[test]
    fn test_silence_default() {
        use crate::Silence;

        let toml = r#"
[[group]]
name = "test"
patterns = ["*.txt"]

[[group.task]]
name = "default"
command = "echo hello"
"#;
        let config = parse_toml(toml).unwrap();
        // Default should be None
        assert_eq!(config.groups[0].tasks[0].silence, Silence::None);
    }

    #[test]
    fn test_working_dir_parsing() {
        let toml = r#"
[[group]]
name = "monorepo"
patterns = ["**/*.ts"]
working_dir = "./packages"

[[group.task]]
name = "frontend-lint"
command = "npm run lint"
working_dir = "./packages/frontend"

[[group.task]]
name = "backend-lint"
command = "npm run lint"
working_dir = "./packages/backend"

[[group.daemon]]
name = "server"
command = "./server"
working_dir = "./packages/server"
"#;
        let config = parse_toml(toml).unwrap();

        // Group working_dir
        assert_eq!(config.groups[0].working_dir, Some("./packages".to_string()));

        // Task working_dir overrides
        assert_eq!(
            config.groups[0].tasks[0].working_dir,
            Some("./packages/frontend".to_string())
        );
        assert_eq!(
            config.groups[0].tasks[1].working_dir,
            Some("./packages/backend".to_string())
        );

        // Daemon working_dir override
        assert_eq!(
            config.groups[0].services[0].working_dir,
            Some("./packages/server".to_string())
        );
    }

    #[test]
    fn test_working_dir_default() {
        let toml = r#"
[[group]]
name = "test"
patterns = ["*.txt"]

[[group.task]]
name = "default"
command = "echo hello"

[[group.daemon]]
name = "srv"
command = "./srv"
"#;
        let config = parse_toml(toml).unwrap();
        // Default should be None
        assert!(config.groups[0].working_dir.is_none());
        assert!(config.groups[0].tasks[0].working_dir.is_none());
        assert!(config.groups[0].services[0].working_dir.is_none());
    }

    #[test]
    fn test_cleanup_command_parsing() {
        let toml = r#"
[[group]]
name = "test"
patterns = ["*.txt"]

[[group.service]]
name = "server"
command = "docker run --rm --name api img"
cleanup_command = "docker rm -f api"
"#;
        let config = parse_toml(toml).unwrap();
        assert_eq!(
            config.groups[0].services[0].cleanup_command,
            Some("docker rm -f api".to_string())
        );
    }

    #[test]
    fn test_cleanup_command_parsing_json() {
        let json = r#"{
            "groups": [{
                "name": "test",
                "patterns": ["*.txt"],
                "services": [{
                    "name": "server",
                    "command": "docker run --rm --name api img",
                    "cleanup_command": "docker rm -f api"
                }]
            }]
        }"#;
        let config = parse_json(json).unwrap();
        assert_eq!(
            config.groups[0].services[0].cleanup_command,
            Some("docker rm -f api".to_string())
        );
    }

    #[test]
    fn test_stop_and_kill_command_parsing() {
        let toml = r#"
[[group]]
name = "test"
patterns = ["*.txt"]

[[group.service]]
name = "server"
command = "docker run --rm --name api img"
stop_command = "docker stop api"
kill_command = "docker kill api"
"#;
        let config = parse_toml(toml).unwrap();
        assert_eq!(
            config.groups[0].services[0].stop_command,
            Some("docker stop api".to_string())
        );
        assert_eq!(
            config.groups[0].services[0].kill_command,
            Some("docker kill api".to_string())
        );
    }

    #[test]
    fn test_stop_and_kill_command_parsing_json() {
        let json = r#"{
            "groups": [{
                "name": "test",
                "patterns": ["*.txt"],
                "services": [{
                    "name": "server",
                    "command": "docker run --rm --name api img",
                    "stop_command": "docker stop api",
                    "kill_command": "docker kill api"
                }]
            }]
        }"#;
        let config = parse_json(json).unwrap();
        assert_eq!(
            config.groups[0].services[0].stop_command,
            Some("docker stop api".to_string())
        );
        assert_eq!(
            config.groups[0].services[0].kill_command,
            Some("docker kill api".to_string())
        );
    }

    #[test]
    fn test_stop_and_kill_command_unset_leaves_service_unchanged() {
        let toml = r#"
[[group]]
name = "test"
patterns = ["*.txt"]

[[group.service]]
name = "server"
command = "./server"
"#;
        let config = parse_toml(toml).unwrap();
        let service = &config.groups[0].services[0];

        assert_eq!(*service, ServiceCommand::new("server", "./server"));
        assert!(service.stop_command.is_none());
        assert!(service.kill_command.is_none());
    }

    #[test]
    fn test_omitted_signal_stays_omitted_through_a_round_trip() {
        let toml = r#"
[[group]]
name = "test"
patterns = ["*.txt"]

[[group.service]]
name = "server"
command = "./server"
"#;
        let config = parse_toml(toml).unwrap();
        assert!(!config.groups[0].services[0].has_explicit_signal());
        assert_eq!(config.groups[0].services[0].signal(), Signal::Sigterm);

        let reparsed = parse_toml(&toml::to_string(&config).unwrap()).unwrap();
        assert!(
            !reparsed.groups[0].services[0].has_explicit_signal(),
            "a service that never set a signal must not gain one by round-tripping"
        );
    }

    #[test]
    fn test_cleanup_command_unset_leaves_service_unchanged() {
        let toml = r#"
[[group]]
name = "test"
patterns = ["*.txt"]

[[group.service]]
name = "server"
command = "./server"
"#;
        let config = parse_toml(toml).unwrap();
        assert_eq!(
            config.groups[0].services[0],
            ServiceCommand::new("server", "./server")
        );
    }

    #[test]
    fn test_stop_timeout_parsing() {
        let toml = r#"
[[group]]
name = "test"
patterns = ["*.txt"]

[[group.service]]
name = "server"
command = "./server"
stop_timeout = "30s"
"#;
        let config = parse_toml(toml).unwrap();
        assert_eq!(config.groups[0].services[0].stop_timeout_ms(), Some(30_000));
    }

    #[test]
    fn test_stop_timeout_accepts_integer_milliseconds() {
        let toml = r#"
[[group]]
name = "test"
patterns = ["*.txt"]

[[group.service]]
name = "server"
command = "./server"
stop_timeout = 2500
"#;
        let config = parse_toml(toml).unwrap();
        assert_eq!(config.groups[0].services[0].stop_timeout_ms(), Some(2500));
    }

    #[test]
    fn test_kill_timeout_parsing() {
        let toml = r#"
[[group]]
name = "test"
patterns = ["*.txt"]

[[group.service]]
name = "server"
command = "docker run --rm --name api img"
kill_command = "docker kill api"
kill_timeout = "45s"
"#;
        let config = parse_toml(toml).unwrap();
        assert_eq!(config.groups[0].services[0].kill_timeout_ms(), Some(45_000));
    }

    #[test]
    fn test_kill_timeout_unset_leaves_service_unchanged() {
        let toml = r#"
[[group]]
name = "test"
patterns = ["*.txt"]

[[group.service]]
name = "server"
command = "docker run --rm --name api img"
kill_command = "docker kill api"
"#;
        let config = parse_toml(toml).unwrap();
        assert!(config.groups[0].services[0].kill_timeout.is_none());
    }

    #[test]
    fn test_stop_timeout_unset_leaves_service_unchanged() {
        let toml = r#"
[[group]]
name = "test"
patterns = ["*.txt"]

[[group.service]]
name = "server"
command = "./server"
"#;
        let config = parse_toml(toml).unwrap();
        assert_eq!(
            config.groups[0].services[0],
            ServiceCommand::new("server", "./server")
        );
        assert!(config.groups[0].services[0].stop_timeout.is_none());
    }

    #[test]
    fn test_ready_check_parsing() {
        let toml = r#"
[[group]]
name = "test"
patterns = ["*.txt"]

[[group.service]]
name = "server"
command = "./server"
ready_check = "curl -sf localhost:8080/healthz"
"#;
        let config = parse_toml(toml).unwrap();
        assert_eq!(
            config.groups[0].services[0].ready_check,
            Some("curl -sf localhost:8080/healthz".to_string())
        );
    }

    #[test]
    fn test_ready_check_parsing_json() {
        let json = r#"{
            "groups": [{
                "name": "test",
                "patterns": ["*.txt"],
                "services": [{
                    "name": "server",
                    "command": "./server",
                    "ready_check": "curl -sf localhost:8080/healthz"
                }]
            }]
        }"#;
        let config = parse_json(json).unwrap();
        assert_eq!(
            config.groups[0].services[0].ready_check,
            Some("curl -sf localhost:8080/healthz".to_string())
        );
    }

    #[test]
    fn test_ready_poll_interval_and_timeout_parsing() {
        let toml = r#"
[[group]]
name = "test"
patterns = ["*.txt"]

[[group.service]]
name = "server"
command = "./server"
ready_check = "./healthz"
ready_poll_interval = "250ms"
ready_timeout = "1m"
"#;
        let config = parse_toml(toml).unwrap();
        let service = &config.groups[0].services[0];

        assert_eq!(service.ready_poll_interval_ms(), Some(250));
        assert_eq!(service.ready_timeout_ms(), Some(60_000));
    }

    #[test]
    fn test_ready_durations_accept_integer_milliseconds() {
        let toml = r#"
[[group]]
name = "test"
patterns = ["*.txt"]

[[group.service]]
name = "server"
command = "./server"
ready_check = "./healthz"
ready_poll_interval = 500
ready_timeout = 45000
"#;
        let config = parse_toml(toml).unwrap();
        let service = &config.groups[0].services[0];

        assert_eq!(service.ready_poll_interval_ms(), Some(500));
        assert_eq!(service.ready_timeout_ms(), Some(45_000));
    }

    #[test]
    fn test_ready_check_unset_leaves_service_unchanged() {
        let toml = r#"
[[group]]
name = "test"
patterns = ["*.txt"]

[[group.service]]
name = "server"
command = "./server"
"#;
        let config = parse_toml(toml).unwrap();
        let service = &config.groups[0].services[0];

        assert_eq!(*service, ServiceCommand::new("server", "./server"));
        assert!(service.ready_check.is_none());
        assert!(service.ready_poll_interval.is_none());
        assert!(service.ready_timeout.is_none());
    }

    #[test]
    fn test_config_round_trips_through_toml() {
        let toml = r#"
[settings]
shell = "bash"

[[group]]
name = "test"
patterns = ["*.txt"]

[[group.task]]
name = "build"
command = "make"

[[group.service]]
name = "server"
command = "./server"
cleanup_command = "rm -f ./server.pid"
ready_check = "./server-ctl ping"
stop_command = "./server-ctl drain"
kill_command = "./server-ctl abort"
delay = "500ms"
stop_timeout = "30s"
kill_timeout = "20s"
ready_poll_interval = "250ms"
ready_timeout = "1m"
restart_hold = "until_ready"
"#;
        let config = parse_toml(toml).unwrap();
        let reserialized = toml::to_string(&config).unwrap();
        let reparsed = parse_toml(&reserialized).unwrap();
        assert_eq!(config, reparsed);
    }

    #[test]
    fn test_daemon_delay_ms() {
        let toml = r#"
[[group]]
name = "test"
patterns = ["*.txt"]

[[group.daemon]]
name = "server"
command = "./server"
delay_ms = 500

[[group.daemon]]
name = "worker"
command = "./worker"
"#;
        let config = parse_toml(toml).unwrap();

        // Daemon with delay
        assert_eq!(config.groups[0].services[0].delay_ms(), Some(500));
        // Daemon without delay (default)
        assert_eq!(config.groups[0].services[1].delay_ms(), None);
    }

    #[test]
    fn test_env_parsing() {
        let toml = r#"
[[group]]
name = "test"
patterns = ["*.go"]
env = { GO_ENV = "test" }

[[group.task]]
name = "build"
command = "go build"
env = { CGO_ENABLED = "0", GOOS = "linux" }

[[group.daemon]]
name = "server"
command = "./server"
env = { PORT = "8080" }
"#;
        let config = parse_toml(toml).unwrap();

        // Group env
        assert_eq!(
            config.groups[0].env.get("GO_ENV"),
            Some(&"test".to_string())
        );

        // Task env
        assert_eq!(
            config.groups[0].tasks[0].env.get("CGO_ENABLED"),
            Some(&"0".to_string())
        );
        assert_eq!(
            config.groups[0].tasks[0].env.get("GOOS"),
            Some(&"linux".to_string())
        );

        // Daemon env
        assert_eq!(
            config.groups[0].services[0].env.get("PORT"),
            Some(&"8080".to_string())
        );
    }

    #[test]
    fn test_human_readable_debounce() {
        // Test string format
        let toml = r#"
[settings]
debounce = "500ms"
"#;
        let config = parse_toml(toml).unwrap();
        assert_eq!(config.settings.debounce_ms(), 500);

        // Test seconds
        let toml = r#"
[settings]
debounce = "2s"
"#;
        let config = parse_toml(toml).unwrap();
        assert_eq!(config.settings.debounce_ms(), 2000);

        // Test complex duration
        let toml = r#"
[settings]
debounce = "1s 500ms"
"#;
        let config = parse_toml(toml).unwrap();
        assert_eq!(config.settings.debounce_ms(), 1500);

        // Test integer (backwards compatibility)
        let toml = r#"
[settings]
debounce = 300
"#;
        let config = parse_toml(toml).unwrap();
        assert_eq!(config.settings.debounce_ms(), 300);

        // Test debounce_ms alias (backwards compatibility)
        let toml = r#"
[settings]
debounce_ms = 250
"#;
        let config = parse_toml(toml).unwrap();
        assert_eq!(config.settings.debounce_ms(), 250);
    }

    #[test]
    fn test_human_readable_delay() {
        // Test string format
        let toml = r#"
[[group]]
name = "test"
patterns = ["*.txt"]

[[group.daemon]]
name = "server"
command = "./server"
delay = "500ms"
"#;
        let config = parse_toml(toml).unwrap();
        assert_eq!(config.groups[0].services[0].delay_ms(), Some(500));

        // Test seconds
        let toml = r#"
[[group]]
name = "test"
patterns = ["*.txt"]

[[group.daemon]]
name = "server"
command = "./server"
delay = "2s"
"#;
        let config = parse_toml(toml).unwrap();
        assert_eq!(config.groups[0].services[0].delay_ms(), Some(2000));

        // Test integer (backwards compatibility)
        let toml = r#"
[[group]]
name = "test"
patterns = ["*.txt"]

[[group.daemon]]
name = "server"
command = "./server"
delay = 750
"#;
        let config = parse_toml(toml).unwrap();
        assert_eq!(config.groups[0].services[0].delay_ms(), Some(750));

        // Test delay_ms alias (backwards compatibility)
        let toml = r#"
[[group]]
name = "test"
patterns = ["*.txt"]

[[group.daemon]]
name = "server"
command = "./server"
delay_ms = 600
"#;
        let config = parse_toml(toml).unwrap();
        assert_eq!(config.groups[0].services[0].delay_ms(), Some(600));
    }

    #[test]
    fn test_env_default() {
        let toml = r#"
[[group]]
name = "test"
patterns = ["*.txt"]

[[group.task]]
name = "default"
command = "echo hello"

[[group.daemon]]
name = "srv"
command = "./srv"
"#;
        let config = parse_toml(toml).unwrap();
        // Default should be empty
        assert!(config.groups[0].env.is_empty());
        assert!(config.groups[0].tasks[0].env.is_empty());
        assert!(config.groups[0].services[0].env.is_empty());
    }

    #[test]
    fn test_env_file_parses_at_every_level_in_toml() {
        let toml = r#"
[settings]
env_file = "root.env"

[[group]]
name = "api"
patterns = ["*.rs"]
env_file = "group.env"

[[group.task]]
name = "build"
command = "make"
env_file = "task.env"

[[group.service]]
name = "web"
command = "run"
env_file = "service.env"
"#;
        let config = parse_toml(toml).unwrap();

        assert_eq!(config.settings.env_file.as_deref(), Some("root.env"));
        assert_eq!(config.groups[0].env_file.as_deref(), Some("group.env"));
        assert_eq!(
            config.groups[0].tasks[0].env_file.as_deref(),
            Some("task.env")
        );
        assert_eq!(
            config.groups[0].services[0].env_file.as_deref(),
            Some("service.env")
        );
    }

    #[test]
    fn test_env_file_parses_at_every_level_in_json() {
        let json = r#"{
            "settings": { "env_file": "root.env" },
            "groups": [{
                "name": "api",
                "patterns": ["*.rs"],
                "env_file": "group.env",
                "tasks": [{ "command": "make", "env_file": "task.env" }],
                "services": [{ "command": "run", "env_file": "service.env" }]
            }]
        }"#;
        let config = parse_json(json).unwrap();

        assert_eq!(config.settings.env_file.as_deref(), Some("root.env"));
        assert_eq!(config.groups[0].env_file.as_deref(), Some("group.env"));
        assert_eq!(
            config.groups[0].tasks[0].env_file.as_deref(),
            Some("task.env")
        );
        assert_eq!(
            config.groups[0].services[0].env_file.as_deref(),
            Some("service.env")
        );
    }

    #[test]
    fn test_env_file_unset_is_not_serialized() {
        let config = parse_toml("[[group]]\nname = \"a\"\npatterns = [\"*\"]\n").unwrap();

        let toml = toml::to_string(&config).unwrap();
        let json = serde_json::to_string(&config).unwrap();

        assert!(!toml.contains("env_file"), "{toml}");
        assert!(!json.contains("env_file"), "{json}");
    }

    #[test]
    fn test_misspelled_group_env_file_in_toml_is_reported_with_a_hint() {
        let toml = "[[group]]\nname = \"api\"\npatterns = [\"*\"]\nenv_flie = \".env\"\n";

        let Err(ConfigError::Validation(errors)) = parse_toml(toml) else {
            panic!("expected a validation error");
        };

        let error = errors.iter().next().unwrap();
        assert_eq!(error.code(), "unknown_key");
        assert_eq!(error.span.map(|s| s.line), Some(4));
        assert_eq!(error.hint.as_deref(), Some("did you mean 'env_file'?"));
    }

    #[test]
    fn test_misspelled_env_file_is_reported_at_every_other_level() {
        for toml in [
            "[settings]\nenv_flie = \".env\"\n",
            "[[group]]\nname = \"a\"\npatterns = [\"*\"]\n[[group.task]]\ncommand = \"x\"\nenv_flie = \".env\"\n",
            "[[group]]\nname = \"a\"\npatterns = [\"*\"]\n[[group.service]]\ncommand = \"x\"\nenv_flie = \".env\"\n",
        ] {
            let Err(ConfigError::Validation(errors)) = parse_toml(toml) else {
                panic!("expected a validation error for {toml}");
            };

            let hint = errors.iter().next().unwrap().hint.clone();
            assert_eq!(hint.as_deref(), Some("did you mean 'env_file'?"), "{toml}");
        }
    }

    /// Load one service through the file entry point, which validates. `hold` and `check` are raw
    /// literals that TOML and JSON spell the same way.
    fn load_hold(
        format: &str,
        check: bool,
        hold: Option<&str>,
    ) -> Result<ServiceCommand, ConfigError> {
        let contents = if format == "toml" {
            let mut service = String::from("name = \"web\"\ncommand = \"./web\"\n");
            if check {
                service.push_str("ready_check = \"./healthz\"\n");
            }
            if let Some(hold) = hold {
                service.push_str(&format!("restart_hold = {hold}\n"));
            }
            format!(
                "[[group]]\nname = \"api\"\npatterns = [\"*.rs\"]\n\n[[group.service]]\n{service}"
            )
        } else {
            let mut service = String::from(r#""name": "web", "command": "./web""#);
            if check {
                service.push_str(r#", "ready_check": "./healthz""#);
            }
            if let Some(hold) = hold {
                service.push_str(&format!(r#", "restart_hold": {hold}"#));
            }
            format!(
                r#"{{"groups": [{{"name": "api", "patterns": ["*.rs"], "services": [{{{service}}}]}}]}}"#
            )
        };

        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join(format!("zaz.{format}"));
        std::fs::write(&path, contents).unwrap();

        load(&path).map(|mut config| config.groups.remove(0).services.remove(0))
    }

    #[test]
    fn test_restart_hold_loads_in_each_form() {
        let five_seconds = RestartHold::AtMost(std::time::Duration::from_secs(5));
        let cases = [
            (None, RestartHold::Off),
            (Some(r#""off""#), RestartHold::Off),
            (Some(r#""until_ready""#), RestartHold::UntilReady),
            (Some(r#""5s""#), five_seconds.clone()),
            (Some("5000"), five_seconds),
        ];

        for format in ["toml", "json"] {
            for (literal, expected) in &cases {
                let service = load_hold(format, true, *literal).unwrap();
                assert_eq!(service.restart_hold(), expected, "{format} {literal:?}");
            }
        }
    }

    #[test]
    fn test_restart_hold_off_and_unset_need_no_ready_check() {
        for format in ["toml", "json"] {
            for literal in [None, Some(r#""off""#)] {
                let service = load_hold(format, false, literal).unwrap();
                assert_eq!(*service.restart_hold(), RestartHold::Off);
            }
        }
    }

    /// Each rejected value must report one error that names the group, the service, and the fix.
    ///
    /// The zero and unreadable ones report the same with no `ready_check`, so that a mistyped
    /// `"off"` is not answered with a request for one.
    #[test]
    fn test_restart_hold_rejects_bad_values_and_a_hold_without_a_check() {
        let without_check = (
            "ready_tuning_without_check",
            "group 'api': service 'web' sets restart_hold without a ready_check",
            "add one or remove the field",
        );
        let zero = (
            "zero_restart_hold",
            "group 'api': service 'web' has a zero restart_hold",
            r#"use "off" to restart at once"#,
        );
        let invalid = |value: &str| {
            (
                "invalid_restart_hold",
                format!("group 'api': service 'web' has an invalid restart_hold '{value}'"),
                r#"use "off", "until_ready", or a duration such as "5s""#,
            )
        };

        let mut cases = vec![
            (false, r#""until_ready""#, owned(without_check)),
            (false, r#""5s""#, owned(without_check)),
            (false, "5000", owned(without_check)),
        ];
        for check in [true, false] {
            cases.push((check, r#""0s""#, owned(zero)));
            cases.push((check, "0", owned(zero)));
            cases.push((check, r#""auto""#, invalid("auto")));
            cases.push((check, r#""Off""#, invalid("Off")));
            cases.push((check, "-5", invalid("-5")));
            cases.push((check, "1.0", invalid("1.0")));
            cases.push((check, "true", invalid("true")));
        }

        for format in ["toml", "json"] {
            for (check, literal, (code, message, hint)) in &cases {
                let context = format!("{format} {literal} check={check}");
                let err = load_hold(format, *check, Some(literal)).unwrap_err();
                let ConfigError::Validation(errors) = err else {
                    panic!("{context}: {err}");
                };

                assert_eq!(errors.len(), 1, "{context}: {errors}");
                let error = errors.iter().next().unwrap();
                assert_eq!(error.code(), *code, "{context}");
                assert_eq!(error.kind.to_string(), *message, "{context}");
                assert!(
                    error.to_string().contains("hint: ") && error.to_string().contains(hint),
                    "{context}: {error}"
                );
            }
        }
    }

    fn owned(
        (code, message, hint): (&'static str, &str, &'static str),
    ) -> (&'static str, String, &'static str) {
        (code, message.to_string(), hint)
    }

    /// A rebuilt or re-reported config must read back as it was.
    ///
    /// That includes the values validation rejects.
    #[test]
    fn test_restart_hold_round_trips_through_serialization() {
        for literal in [
            r#""off""#,
            r#""until_ready""#,
            r#""1m30s""#,
            r#""0s""#,
            r#""auto""#,
        ] {
            let toml = format!(
                "[[group]]\nname = \"api\"\n\n[[group.service]]\ncommand = \"./web\"\n\
                 restart_hold = {literal}\n"
            );
            let config = parse_toml(&toml).unwrap();

            let from_toml = parse_toml(&toml::to_string(&config).unwrap()).unwrap();
            let from_json = parse_json(&serde_json::to_string(&config).unwrap()).unwrap();

            assert_eq!(config, from_toml, "{literal}");
            assert_eq!(config, from_json, "{literal}");
        }
    }

    /// Load one task and one `[settings]` table through the file entry point, which validates.
    /// `task` and `settings` are raw `run_timeout` literals that TOML and JSON spell the same way.
    fn load_run_timeout(
        format: &str,
        settings: Option<&str>,
        task: Option<&str>,
    ) -> Result<Config, ConfigError> {
        let contents = if format == "toml" {
            let settings = settings
                .map(|value| format!("[settings]\nrun_timeout = {value}\n"))
                .unwrap_or_default();
            let task = task
                .map(|value| format!("run_timeout = {value}\n"))
                .unwrap_or_default();
            format!(
                "{settings}[[group]]\nname = \"api\"\npatterns = [\"*.rs\"]\n\n[[group.task]]\n\
                 name = \"build\"\ncommand = \"make\"\n{task}"
            )
        } else {
            let settings = settings
                .map(|value| format!(r#""settings": {{"run_timeout": {value}}},"#))
                .unwrap_or_default();
            let task = task
                .map(|value| format!(r#", "run_timeout": {value}"#))
                .unwrap_or_default();
            format!(
                r#"{{{settings}"groups": [{{"name": "api", "patterns": ["*.rs"], "tasks": [{{"name": "build", "command": "make"{task}}}]}}]}}"#
            )
        };

        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join(format!("zaz.{format}"));
        std::fs::write(&path, contents).unwrap();

        load(&path)
    }

    /// Catches a form that loads as another value, at either level or in either format.
    #[test]
    fn test_run_timeout_loads_in_each_form_on_a_task_and_in_settings() {
        let after = |ms| RunTimeout::After(std::time::Duration::from_millis(ms));
        let cases = [
            (None, None),
            (Some(r#""auto""#), Some(RunTimeout::Auto)),
            (Some(r#""1m30s""#), Some(after(90_000))),
            (Some("900"), Some(after(900))),
            (
                Some(r#""100y""#),
                Some(RunTimeout::After(std::time::Duration::from_secs(
                    100 * 31_557_600,
                ))),
            ),
        ];

        for format in ["toml", "json"] {
            for (literal, expected) in &cases {
                let config = load_run_timeout(format, *literal, *literal).unwrap();

                assert_eq!(
                    &config.settings.run_timeout, expected,
                    "{format} {literal:?}"
                );
                assert_eq!(
                    &config.groups[0].tasks[0].run_timeout, expected,
                    "{format} {literal:?}"
                );

                let again = parse_toml(&toml::to_string(&config).unwrap()).unwrap();
                assert_eq!(again, config, "{format} {literal:?}");
            }
        }
    }

    /// Each rejected value reports one error that names what holds it and the fix.
    #[test]
    fn test_run_timeout_rejects_zero_and_unreadable_values() {
        let zero = (
            "zero_run_timeout",
            "has a zero run_timeout",
            r#"set a value longer than any run, such as "100y", to let a task run past"#,
        );
        let invalid = (
            "invalid_run_timeout",
            "has an invalid run_timeout",
            r#"use "auto" or a duration such as "15m""#,
        );
        let cases = [
            (r#""0s""#, zero),
            ("0", zero),
            (r#""off""#, invalid),
            (r#""Auto""#, invalid),
            ("-5", invalid),
            ("1.5", invalid),
            ("true", invalid),
            (r#""18446744073709551615s 1000ms""#, invalid),
            (r#""99999999999999999999s""#, invalid),
        ];

        for format in ["toml", "json"] {
            for (literal, (code, message, hint)) in &cases {
                for (settings, task, owner) in [
                    (Some(*literal), None, "settings"),
                    (None, Some(*literal), "group 'api': task 'build'"),
                ] {
                    let context = format!("{format} {literal} {owner}");
                    let err = load_run_timeout(format, settings, task).unwrap_err();
                    let ConfigError::Validation(errors) = err else {
                        panic!("{context}: {err}");
                    };

                    assert_eq!(errors.len(), 1, "{context}: {errors}");
                    let error = errors.iter().next().unwrap();
                    assert_eq!(error.code(), *code, "{context}");
                    assert!(
                        error
                            .kind
                            .to_string()
                            .starts_with(&format!("{owner} {message}")),
                        "{context}: {error}"
                    );
                    assert!(error.to_string().contains(hint), "{context}: {error}");
                }
            }
        }
    }

    /// A group or a service takes no limit, and the error says where one goes. Catches a key that
    /// is dropped, which would leave the run bounded by something other than what the user wrote.
    #[test]
    fn test_run_timeout_on_a_group_or_a_service_says_where_it_applies() {
        for toml in [
            "[[group]]\nname = \"a\"\npatterns = [\"*\"]\nrun_timeout = \"1m\"\n",
            "[[group]]\nname = \"a\"\npatterns = [\"*\"]\n[[group.service]]\ncommand = \"x\"\nrun_timeout = \"1m\"\n",
        ] {
            let Err(ConfigError::Validation(errors)) = parse_toml(toml) else {
                panic!("expected a validation error for {toml}");
            };

            assert_eq!(errors.len(), 1, "{toml}: {errors}");
            let error = errors.iter().next().unwrap();
            assert_eq!(error.code(), "unknown_key");
            assert_eq!(
                error.hint.as_deref(),
                Some("run_timeout applies to tasks and [settings] only"),
                "{toml}"
            );
        }
    }

    /// Catches a read that falls back to the default when another part of the config is wrong. The
    /// daemon would then report that error in a format its log shipper cannot parse.
    #[test]
    fn the_log_format_survives_an_error_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let read = |name: &str, contents: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, contents).unwrap();

            read_log_format(&path)
        };

        let toml = "[settings]\nlog_format = \"json\"\nno_such_key = 1\n";
        assert_eq!(read("zaz.toml", toml), LogFormat::Json);
        let json = r#"{"settings": {"log_format": "plain", "no_such_key": 1}}"#;
        assert_eq!(read("zaz.json", json), LogFormat::Plain);

        assert_eq!(read("zaz.toml", "[settings]\n"), LogFormat::Pretty);
        assert_eq!(read("zaz.toml", "not toml"), LogFormat::Pretty);
        assert_eq!(
            read("zaz.toml", "[settings]\nlog_format = \"yaml\"\n"),
            LogFormat::Pretty
        );
        assert_eq!(
            read_log_format(&dir.path().join("missing.toml")),
            LogFormat::Pretty
        );
    }
}
