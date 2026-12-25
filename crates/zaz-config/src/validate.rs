//! Configuration validation.

use crate::env_command::declared_env_commands;
use crate::error::{ValidationError, ValidationErrorKind, ValidationErrors};
use crate::toml_spanned::SpanInfo;
use crate::{Config, RestartHold, RunTimeout, ServiceCommand};
use std::collections::{HashMap, HashSet};
use strsim::levenshtein;

/// Maximum Levenshtein distance to consider a suggestion.
const MAX_SUGGESTION_DISTANCE: usize = 2;

/// Suggest a similar name from a list of valid options.
pub(crate) fn suggest_similar<'a>(unknown: &str, valid: &[&'a str]) -> Option<&'a str> {
    valid
        .iter()
        .filter(|&&v| {
            let dist = levenshtein(unknown, v);
            dist <= MAX_SUGGESTION_DISTANCE && dist > 0
        })
        .min_by_key(|&&v| levenshtein(unknown, v))
        .copied()
}

/// Format available options as a hint.
fn format_available_hint(available: &[&str]) -> String {
    // Filter out empty names
    let available: Vec<&str> = available
        .iter()
        .copied()
        .filter(|s| !s.is_empty())
        .collect();
    if available.is_empty() {
        "no groups are defined".to_string()
    } else if available.len() <= 5 {
        format!("available groups are: {}", available.join(", "))
    } else {
        format!(
            "available groups are: {}, and {} more",
            available[..4].join(", "),
            available.len() - 4
        )
    }
}

/// Validate a configuration and return detailed errors.
pub fn validate(config: &Config) -> Result<(), ValidationErrors> {
    validate_with_spans(config, "", None)
}

/// Validate a configuration with optional span information for line numbers.
pub fn validate_with_spans(
    config: &Config,
    source: &str,
    span_info: Option<&SpanInfo>,
) -> Result<(), ValidationErrors> {
    let mut errors = ValidationErrors::new();
    collect_errors(config, source, span_info, &mut errors);

    errors.into_result()
}

/// Run every validation pass, adding to errors already collected.
pub(crate) fn collect_errors(
    config: &Config,
    source: &str,
    span_info: Option<&SpanInfo>,
    errors: &mut ValidationErrors,
) {
    validate_groups(config, source, span_info, errors);
    validate_dependencies(config, source, span_info, errors);
    validate_patterns(config, errors);
    validate_commands(config, errors);
    validate_env_commands(config, errors);
    validate_run_timeouts(config, errors);
}

/// Validate group definitions.
fn validate_groups(
    config: &Config,
    source: &str,
    span_info: Option<&SpanInfo>,
    errors: &mut ValidationErrors,
) {
    let mut seen_names: HashMap<&str, usize> = HashMap::new();

    for (index, group) in config.groups.iter().enumerate() {
        // Get span for this group's name if available
        let name_span = span_info.and_then(|si| si.group_name_span(source, index));

        // Check for empty group names
        if group.name.is_empty() {
            let mut error = ValidationError::new(ValidationErrorKind::EmptyGroupName { index });
            if let Some(span) = name_span {
                error = error.with_span(span);
            }
            errors.push(error);
        }

        // Check for duplicate group names
        if let Some(&first_index) = seen_names.get(group.name.as_str()) {
            let mut error = ValidationError::new(ValidationErrorKind::DuplicateGroupName {
                name: group.name.clone(),
                first_index,
                second_index: index,
            });
            if let Some(span) = name_span {
                error = error.with_span(span);
            }
            errors.push(error);
        } else {
            seen_names.insert(&group.name, index);
        }

        // Check for empty patterns (warning-worthy but not an error)
        if group.patterns.is_empty() && group.tasks.is_empty() && group.services.is_empty() {
            let mut error = ValidationError::new(ValidationErrorKind::EmptyGroup {
                name: group.name.clone(),
            });
            if let Some(span) = name_span {
                error = error.with_span(span);
            }
            errors.push(error);
        }
    }
}

/// Validate dependency references and detect cycles.
fn validate_dependencies(
    config: &Config,
    source: &str,
    span_info: Option<&SpanInfo>,
    errors: &mut ValidationErrors,
) {
    let group_names: HashSet<&str> = config.groups.iter().map(|g| g.name.as_str()).collect();
    let group_names_vec: Vec<&str> = group_names.iter().copied().collect();

    // Check that all depends_on references exist
    for (group_idx, group) in config.groups.iter().enumerate() {
        for (dep_idx, dep) in group.depends_on.iter().enumerate() {
            // Get span for this dependency if available
            let dep_span = span_info.and_then(|si| si.dependency_span(source, group_idx, dep_idx));

            if !group_names.contains(dep.as_str()) {
                let mut error = ValidationError::new(ValidationErrorKind::UnknownDependency {
                    group: group.name.clone(),
                    dependency: dep.clone(),
                });

                // Add span if available
                if let Some(span) = dep_span {
                    error = error.with_span(span);
                }

                // Add hint with suggestion or available groups
                if let Some(suggestion) = suggest_similar(dep, &group_names_vec) {
                    error = error.with_hint(format!("did you mean '{}'?", suggestion));
                } else {
                    error = error.with_hint(format_available_hint(&group_names_vec));
                }

                errors.push(error);
            }

            // Check for self-dependency
            if dep == &group.name {
                let mut error = ValidationError::new(ValidationErrorKind::SelfDependency {
                    group: group.name.clone(),
                });
                if let Some(span) = dep_span {
                    error = error.with_span(span);
                }
                errors.push(error);
            }
        }
    }

    // Check for dependency cycles
    if let Some(cycle) = detect_cycle(config) {
        let cycle_str = cycle.join(" -> ");
        errors.push(
            ValidationError::new(ValidationErrorKind::DependencyCycle { cycle })
                .with_hint(format!("cycle: {}", cycle_str)),
        );
    }
}

/// Detect dependency cycles using DFS.
fn detect_cycle(config: &Config) -> Option<Vec<String>> {
    let mut visiting = HashSet::new();
    let mut visited = HashSet::new();
    let mut path = Vec::new();

    // Build adjacency map
    let deps: HashMap<&str, Vec<&str>> = config
        .groups
        .iter()
        .map(|g| {
            (
                g.name.as_str(),
                g.depends_on.iter().map(|s| s.as_str()).collect(),
            )
        })
        .collect();

    for group in &config.groups {
        if !visited.contains(group.name.as_str()) {
            if let Some(cycle) =
                dfs_cycle(&group.name, &deps, &mut visiting, &mut visited, &mut path)
            {
                return Some(cycle);
            }
        }
    }

    None
}

fn dfs_cycle<'a>(
    node: &'a str,
    deps: &HashMap<&'a str, Vec<&'a str>>,
    visiting: &mut HashSet<&'a str>,
    visited: &mut HashSet<&'a str>,
    path: &mut Vec<String>,
) -> Option<Vec<String>> {
    if visiting.contains(node) {
        // Found a cycle - extract it from the path
        path.push(node.to_string());
        let cycle_start = path.iter().position(|n| n == node).unwrap();
        return Some(path[cycle_start..].to_vec());
    }

    if visited.contains(node) {
        return None;
    }

    visiting.insert(node);
    path.push(node.to_string());

    if let Some(neighbors) = deps.get(node) {
        for &neighbor in neighbors {
            if let Some(cycle) = dfs_cycle(neighbor, deps, visiting, visited, path) {
                return Some(cycle);
            }
        }
    }

    path.pop();
    visiting.remove(node);
    visited.insert(node);
    None
}

/// Validate glob patterns.
fn validate_patterns(config: &Config, errors: &mut ValidationErrors) {
    for group in &config.groups {
        for pattern in &group.patterns {
            if let Err(e) = globset::Glob::new(pattern) {
                errors.push(ValidationError::new(ValidationErrorKind::InvalidPattern {
                    group: group.name.clone(),
                    pattern: pattern.clone(),
                    error: e.to_string(),
                }));
            }
        }

        for pattern in &group.ignore {
            if let Err(e) = globset::Glob::new(pattern) {
                errors.push(ValidationError::new(
                    ValidationErrorKind::InvalidIgnorePattern {
                        group: group.name.clone(),
                        pattern: pattern.clone(),
                        error: e.to_string(),
                    },
                ));
            }
        }
    }
}

/// Validate command definitions.
fn validate_commands(config: &Config, errors: &mut ValidationErrors) {
    for group in &config.groups {
        // Check task commands
        let mut task_names: HashSet<&str> = HashSet::new();
        for task in &group.tasks {
            let name = task.name();
            if task.command.is_empty() {
                errors.push(ValidationError::new(
                    ValidationErrorKind::EmptyTaskCommand {
                        group: group.name.clone(),
                        task: name.to_string(),
                    },
                ));
            }
            validate_variable_references(
                &group.name,
                &format!("task '{name}'"),
                "command",
                &task.command,
                &config.variables,
                errors,
            );
            if task_names.contains(name) {
                let mut error = ValidationError::new(ValidationErrorKind::DuplicateTaskName {
                    group: group.name.clone(),
                    name: name.to_string(),
                });
                if !task.has_explicit_name() {
                    error = error.with_hint("use explicit 'name' field to disambiguate");
                }
                errors.push(error);
            }
            task_names.insert(name);
        }

        // Check service commands
        let mut service_names: HashSet<&str> = HashSet::new();
        for service in &group.services {
            let name = service.name();

            let variables = &config.variables;
            validate_service_command_field(
                &group.name,
                name,
                "command",
                &service.command,
                variables,
                errors,
            );
            if let Some(cleanup) = &service.cleanup_command {
                validate_service_command_field(
                    &group.name,
                    name,
                    "cleanup_command",
                    cleanup,
                    variables,
                    errors,
                );
            }
            if let Some(ready) = &service.ready_check {
                validate_service_command_field(
                    &group.name,
                    name,
                    "ready_check",
                    ready,
                    variables,
                    errors,
                );
            }
            if let Some(stop) = &service.stop_command {
                validate_service_command_field(
                    &group.name,
                    name,
                    "stop_command",
                    stop,
                    variables,
                    errors,
                );
            }
            if let Some(kill) = &service.kill_command {
                validate_service_command_field(
                    &group.name,
                    name,
                    "kill_command",
                    kill,
                    variables,
                    errors,
                );
            }

            validate_service_stop_mechanism(&group.name, service, errors);
            validate_service_kill_timeout(&group.name, service, errors);
            validate_service_readiness(&group.name, service, errors);

            // Reported once per name. A repeat of the service name is the duplicate service
            // error's to report.
            if task_names.contains(name) && !service_names.contains(name) {
                let derived = !service.has_explicit_name()
                    || group
                        .tasks
                        .iter()
                        .any(|task| task.name() == name && !task.has_explicit_name());
                let hint = if derived {
                    "use explicit 'name' field to disambiguate"
                } else {
                    "rename the task or the service"
                };

                errors.push(
                    ValidationError::new(ValidationErrorKind::DuplicateProcessName {
                        group: group.name.clone(),
                        name: name.to_string(),
                    })
                    .with_hint(hint),
                );
            }

            if service_names.contains(name) {
                let mut error = ValidationError::new(ValidationErrorKind::DuplicateServiceName {
                    group: group.name.clone(),
                    name: name.to_string(),
                });
                if !service.has_explicit_name() {
                    error = error.with_hint("use explicit 'name' field to disambiguate");
                }
                errors.push(error);
            }
            service_names.insert(name);
        }
    }
}

/// Reject a `run_timeout` that is zero or unreadable, in `[settings]` or on a task.
fn validate_run_timeouts(config: &Config, errors: &mut ValidationErrors) {
    let settings = std::iter::once(("settings".to_string(), config.settings.run_timeout.as_ref()));
    let tasks = config.groups.iter().flat_map(|group| {
        group.tasks.iter().map(|task| {
            (
                format!("group '{}': task '{}'", group.name, task.name()),
                task.run_timeout.as_ref(),
            )
        })
    });

    for (owner, timeout) in settings.chain(tasks) {
        match timeout {
            Some(RunTimeout::After(duration)) if duration.is_zero() => errors.push(
                ValidationError::new(ValidationErrorKind::ZeroRunTimeout { owner }).with_hint(
                    "set a value longer than any run, such as \"100y\", to let a task run past \
                     the default",
                ),
            ),
            Some(RunTimeout::Invalid(value)) => errors.push(
                ValidationError::new(ValidationErrorKind::InvalidRunTimeout {
                    owner,
                    value: value.clone(),
                })
                .with_hint("use \"auto\" or a duration such as \"15m\""),
            ),
            _ => {}
        }
    }
}

/// Validate the `env_command` fields and the settings that tune them.
///
/// The command runs only at load, so a file-context built-in could never mean anything in it. An
/// undefined variable is found against `[variables]` here, so `zaz check` catches it without
/// running anything, as it is for task and service commands.
fn validate_env_commands(config: &Config, errors: &mut ValidationErrors) {
    let declared = declared_env_commands(config);

    if config.settings.env_command_timeout.is_some() && declared.is_empty() {
        errors.push(
            ValidationError::new(ValidationErrorKind::EnvCommandTimeoutWithoutCommand)
                .with_hint("this only applies to an env_command; add one or remove the field"),
        );
    }

    for level in levels_with_env_watch_and_no_command(config) {
        errors.push(
            ValidationError::new(ValidationErrorKind::EnvWatchWithoutCommand { level }).with_hint(
                "env_watch re-runs the same level's env_command; add one or remove the field",
            ),
        );
    }

    for entry in &config.settings.env_passthrough {
        if let Some(problem) = passthrough_problem(entry) {
            errors.push(
                ValidationError::new(ValidationErrorKind::InvalidEnvPassthrough {
                    entry: entry.clone(),
                    problem: problem.to_string(),
                })
                .with_hint(
                    "list a variable name such as 'AWS_PROFILE', or a prefix such as 'OP_*'",
                ),
            );
        }
    }

    for source in declared {
        for name in zaz_vars::references(source.command) {
            if zaz_vars::FILE_CONTEXT_BUILTINS.contains(&name) {
                errors.push(
                    ValidationError::new(ValidationErrorKind::EnvCommandFileBuiltin {
                        field: source.field.clone(),
                        builtin: name.to_string(),
                    })
                    .with_hint("only ${zaz:root} and [variables] are available to env_command"),
                );
            } else if name != "zaz:root" && !config.variables.contains_key(name) {
                errors.push(
                    ValidationError::new(ValidationErrorKind::EnvCommandUndefinedVariable {
                        field: source.field.clone(),
                        name: name.to_string(),
                    })
                    .with_hint(
                        "define it under [variables], or escape the dollar sign as \\${...}",
                    ),
                );
            }
        }

        if has_unterminated_reference(source.command) {
            errors.push(
                ValidationError::new(ValidationErrorKind::EnvCommandMalformedVariable {
                    field: source.field.clone(),
                })
                .with_hint("close the reference, or escape the dollar sign as \\${"),
            );
        }
    }
}

/// The levels that list `env_watch` paths and set no `env_command` of their own.
fn levels_with_env_watch_and_no_command(config: &Config) -> Vec<String> {
    let mut levels = Vec::new();

    if !config.settings.env_watch.is_empty() && config.settings.env_command.is_none() {
        levels.push("settings".to_string());
    }

    for group in &config.groups {
        if !group.env_watch.is_empty() && group.env_command.is_none() {
            levels.push(format!("group '{}'", group.name));
        }

        for task in &group.tasks {
            if !task.env_watch.is_empty() && task.env_command.is_none() {
                levels.push(format!("group '{}' task '{}'", group.name, task.name()));
            }
        }

        for service in &group.services {
            if !service.env_watch.is_empty() && service.env_command.is_none() {
                levels.push(format!(
                    "group '{}' service '{}'",
                    group.name,
                    service.name()
                ));
            }
        }
    }

    levels
}

/// Whether `command` holds a `${` that the expander would reject for lacking a closing brace.
fn has_unterminated_reference(command: &str) -> bool {
    let context = zaz_vars::Context::new().with_root(std::path::PathBuf::from("/"));

    matches!(
        zaz_vars::Expander::new(&context).expand(command),
        Err(zaz_vars::VarError::Malformed(_))
    )
}

/// What is wrong with an `env_passthrough` entry, when anything is.
///
/// An entry is a variable name, or a prefix followed by one trailing `*`.
fn passthrough_problem(entry: &str) -> Option<&'static str> {
    let prefix = entry.strip_suffix('*').unwrap_or(entry);

    if entry.is_empty() {
        return Some("the entry is empty");
    }

    if entry.ends_with('*') && prefix.is_empty() {
        return Some("a pattern needs a prefix before the '*'");
    }

    if prefix.contains('*') {
        return Some("'*' is only allowed as the last character");
    }

    if !prefix
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Some("names hold only letters, digits, and underscores");
    }

    None
}

/// Validate one command-carrying field of a service.
///
/// Every service field that becomes a shell command shares these rules, so `command` and
/// the lifecycle hooks run the same checks rather than each growing its own copy.
fn validate_service_command_field(
    group: &str,
    service: &str,
    field: &str,
    command: &str,
    variables: &HashMap<String, String>,
    errors: &mut ValidationErrors,
) {
    if command.is_empty() {
        errors.push(ValidationError::new(
            ValidationErrorKind::EmptyServiceCommand {
                group: group.to_string(),
                service: service.to_string(),
                field: field.to_string(),
            },
        ));
    }

    // Services run wholesale, not per-file. References to file-context
    // built-ins would silently expand to empty strings at spawn time.
    for var_name in zaz_vars::references(command) {
        if zaz_vars::FILE_CONTEXT_BUILTINS.contains(&var_name) {
            errors.push(
                ValidationError::new(ValidationErrorKind::ServiceCommandFileBuiltin {
                    group: group.to_string(),
                    service: service.to_string(),
                    field: field.to_string(),
                    builtin: var_name.to_string(),
                })
                .with_hint("move this expansion into a [[group.task]] that runs on file changes"),
            );
        }
    }

    validate_variable_references(
        group,
        &format!("service '{service}'"),
        field,
        command,
        variables,
        errors,
    );
}

/// Reject a `${name}` in a task or service command field that nothing defines.
///
/// The expander knows only `[variables]` and the `zaz:` built-ins, so such a reference can never
/// expand, and its command fails each time it runs. A group that rarely fires would otherwise
/// hide the mistake. A file-context built-in in a service field is reported by its own check.
fn validate_variable_references(
    group: &str,
    owner: &str,
    field: &str,
    command: &str,
    variables: &HashMap<String, String>,
    errors: &mut ValidationErrors,
) {
    for name in zaz_vars::references(command) {
        let built_in = name == "zaz:root" || zaz_vars::FILE_CONTEXT_BUILTINS.contains(&name);
        if built_in || variables.contains_key(name) {
            continue;
        }

        errors.push(
            ValidationError::new(ValidationErrorKind::UndefinedVariable {
                group: group.to_string(),
                owner: owner.to_string(),
                field: field.to_string(),
                name: name.to_string(),
            })
            .with_hint("define it under [variables], or escape the dollar sign as \\${...}"),
        );
    }
}

/// Reject a service whose stop mechanism is specified twice.
///
/// `stop_command` replaces the signal outright, so a `signal` set alongside it is silently
/// ignored at runtime. Rejecting the pair at load time keeps that from reading as working.
fn validate_service_stop_mechanism(
    group: &str,
    service: &ServiceCommand,
    errors: &mut ValidationErrors,
) {
    if service.has_explicit_signal() && service.stop_command.is_some() {
        errors.push(
            ValidationError::new(ValidationErrorKind::ConflictingStopMechanism {
                group: group.to_string(),
                service: service.name().to_string(),
            })
            .with_hint("stop_command replaces the restart signal; remove one"),
        );
    }
}

/// Reject a `kill_timeout` with no `kill_command` to bound.
///
/// The timeout only ever applies to a kill command. Set alone it would read as a bound on the
/// SIGKILL, which needs none.
fn validate_service_kill_timeout(
    group: &str,
    service: &ServiceCommand,
    errors: &mut ValidationErrors,
) {
    if service.kill_timeout.is_some() && service.kill_command.is_none() {
        errors.push(
            ValidationError::new(ValidationErrorKind::KillTimeoutWithoutCommand {
                group: group.to_string(),
                service: service.name().to_string(),
            })
            .with_hint("this only applies to a kill_command; add one or remove the field"),
        );
    }
}

/// Validate a service's readiness configuration.
///
/// `ready_poll_interval`, `ready_timeout`, and a `restart_hold` only ever apply to a
/// `ready_check`, so one set alone does nothing at runtime. Rejecting the pairing keeps a config
/// that gates nothing from reading as if it does. An explicit `"off"` is legal alone, since it
/// states what already happens.
///
/// A zero or unreadable `restart_hold` reports only that. A mistyped `"off"` must not be answered
/// with a request for a `ready_check`.
///
/// A zero poll interval is rejected separately: it would run the check back to back with no
/// pause, spinning until the timeout rather than polling.
fn validate_service_readiness(
    group: &str,
    service: &ServiceCommand,
    errors: &mut ValidationErrors,
) {
    let hold = service.restart_hold();
    let holds = match hold {
        RestartHold::UntilReady => true,
        RestartHold::AtMost(duration) => !duration.is_zero(),
        RestartHold::Off | RestartHold::Invalid(_) => false,
    };

    if service.ready_check.is_none() {
        for (field, set) in [
            ("ready_poll_interval", service.ready_poll_interval.is_some()),
            ("ready_timeout", service.ready_timeout.is_some()),
            ("restart_hold", holds),
        ] {
            if !set {
                continue;
            }

            errors.push(
                ValidationError::new(ValidationErrorKind::ReadyTuningWithoutCheck {
                    group: group.to_string(),
                    service: service.name().to_string(),
                    field: field.to_string(),
                })
                .with_hint("this only applies to a ready_check; add one or remove the field"),
            );
        }
    }

    if service.ready_poll_interval_ms() == Some(0) {
        errors.push(
            ValidationError::new(ValidationErrorKind::ZeroReadyPollInterval {
                group: group.to_string(),
                service: service.name().to_string(),
            })
            .with_hint("use a positive interval, or leave it unset for the 100ms default"),
        );
    }

    match hold {
        RestartHold::AtMost(duration) if duration.is_zero() => errors.push(
            ValidationError::new(ValidationErrorKind::ZeroRestartHold {
                group: group.to_string(),
                service: service.name().to_string(),
            })
            .with_hint("use \"off\" to restart at once, or a positive duration"),
        ),
        RestartHold::Invalid(value) => errors.push(
            ValidationError::new(ValidationErrorKind::InvalidRestartHold {
                group: group.to_string(),
                service: service.name().to_string(),
                value: value.clone(),
            })
            .with_hint("use \"off\", \"until_ready\", or a duration such as \"5s\""),
        ),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Group, HumanDuration, ServiceCommand, Signal, TaskCommand};

    fn make_group(name: &str) -> Group {
        Group {
            name: name.to_string(),
            patterns: vec!["**/*.rs".to_string()],
            ..Default::default()
        }
    }

    #[test]
    fn test_valid_config() {
        let config = Config {
            groups: vec![make_group("backend"), make_group("frontend")],
            ..Default::default()
        };
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn test_duplicate_group_names() {
        let config = Config {
            groups: vec![make_group("backend"), make_group("backend")],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        assert!(err.to_string().contains("duplicate name"));
    }

    #[test]
    fn test_empty_group_name() {
        let config = Config {
            groups: vec![make_group("")],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        assert!(err.to_string().contains("name cannot be empty"));
    }

    #[test]
    fn test_unknown_dependency() {
        let mut group = make_group("frontend");
        group.depends_on = vec!["nonexistent".to_string()];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        assert!(err.to_string().contains("unknown group"));
    }

    #[test]
    fn test_self_dependency() {
        let mut group = make_group("backend");
        group.depends_on = vec!["backend".to_string()];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        assert!(err.to_string().contains("cannot depend on itself"));
    }

    #[test]
    fn test_dependency_cycle() {
        let mut a = make_group("a");
        a.depends_on = vec!["b".to_string()];
        let mut b = make_group("b");
        b.depends_on = vec!["c".to_string()];
        let mut c = make_group("c");
        c.depends_on = vec!["a".to_string()];

        let config = Config {
            groups: vec![a, b, c],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        assert!(err.to_string().contains("cycle detected"));
    }

    #[test]
    fn test_invalid_pattern() {
        let mut group = make_group("backend");
        group.patterns = vec!["[invalid".to_string()];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        assert!(err.to_string().contains("invalid pattern"));
    }

    #[test]
    fn test_empty_task_command() {
        let mut group = make_group("backend");
        group.tasks = vec![TaskCommand::new("test", "")];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        assert!(err.to_string().contains("empty command"));
    }

    #[test]
    fn test_duplicate_task_names_explicit() {
        // Explicit duplicate names should error without hint
        let mut group = make_group("backend");
        group.tasks = vec![
            TaskCommand::new("test", "echo 1"),
            TaskCommand::new("test", "echo 2"),
        ];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("duplicate task name 'test'"));
        // Explicit names should NOT get the hint
        assert!(!msg.contains("use explicit 'name' field"));
    }

    #[test]
    fn test_duplicate_task_names_derived() {
        // Derived duplicate names should error with hint
        // Both commands derive to "cargo" (flags stop the derivation)
        let mut group = make_group("backend");
        group.tasks = vec![
            TaskCommand::from_command("cargo --version"),
            TaskCommand::from_command("cargo -V"),
        ];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("duplicate task name 'cargo'"));
        assert!(msg.contains("use explicit 'name' field to disambiguate"));
    }

    /// A restart and a log read name a process by its name alone. A task and a service that share
    /// one cannot be told apart there, so the load refuses the pair.
    #[test]
    fn test_task_and_service_sharing_an_explicit_name() {
        let mut group = make_group("backend");
        group.tasks = vec![TaskCommand::new("web", "echo 1")];
        group.services = vec![ServiceCommand::new("web", "sleep 600")];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };

        let err = validate(&config).unwrap_err();
        let codes: Vec<_> = err.iter().map(|error| error.code()).collect();
        assert_eq!(codes, ["duplicate_process_name"]);

        let msg = err.to_string();
        assert!(
            msg.contains("group 'backend': a task and a service share the name 'web'"),
            "{msg}"
        );
        assert!(msg.contains("rename the task or the service"), "{msg}");
    }

    #[test]
    fn test_task_and_service_sharing_a_derived_name() {
        let mut group = make_group("backend");
        group.tasks = vec![TaskCommand::from_command("cargo run --release")];
        group.services = vec![ServiceCommand::new("cargo run", "cargo run -p server")];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };

        let msg = validate(&config).unwrap_err().to_string();
        assert!(
            msg.contains("a task and a service share the name 'cargo run'"),
            "{msg}"
        );
        assert!(
            msg.contains("use explicit 'name' field to disambiguate"),
            "{msg}"
        );
    }

    #[test]
    fn test_task_sharing_a_name_with_a_derived_service() {
        let mut group = make_group("backend");
        group.tasks = vec![TaskCommand::new("cargo run", "cargo run --release")];
        group.services = vec![ServiceCommand::from_command("cargo run -p server")];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };

        let msg = validate(&config).unwrap_err().to_string();
        assert!(
            msg.contains("a task and a service share the name 'cargo run'"),
            "{msg}"
        );
        assert!(
            msg.contains("use explicit 'name' field to disambiguate"),
            "{msg}"
        );
    }

    /// A name that two services and a task share is one shared name and one duplicate service.
    #[test]
    fn test_shared_name_is_reported_once_beside_a_duplicate_service() {
        let mut group = make_group("backend");
        group.tasks = vec![TaskCommand::new("web", "echo 1")];
        group.services = vec![
            ServiceCommand::new("web", "sleep 600"),
            ServiceCommand::new("web", "sleep 601"),
        ];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };

        let err = validate(&config).unwrap_err();
        let codes: Vec<_> = err.iter().map(|error| error.code()).collect();
        assert_eq!(codes, ["duplicate_process_name", "duplicate_service_name"]);
    }

    #[test]
    fn test_explicit_names_disambiguate() {
        // Explicit names should allow same-prefix commands
        let mut group = make_group("backend");
        group.tasks = vec![
            TaskCommand::new("build", "cargo build"),
            TaskCommand::new("test", "cargo test"),
        ];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn test_derived_names_unique() {
        // Different derived names should be valid
        let mut group = make_group("backend");
        group.tasks = vec![
            TaskCommand::from_command("cargo build"),
            TaskCommand::from_command("npm test"),
        ];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn test_mixed_explicit_and_derived_names() {
        // Mix of explicit and derived names that don't conflict
        let mut group = make_group("backend");
        group.tasks = vec![
            TaskCommand::new("build", "cargo build --release"),
            TaskCommand::from_command("npm install"),
        ];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn test_derived_name_conflicts_with_explicit() {
        // Derived name that conflicts with an explicit name
        // "cargo --help" derives to "cargo" which conflicts with explicit "cargo"
        let mut group = make_group("backend");
        group.tasks = vec![
            TaskCommand::new("cargo", "echo explicit"),
            TaskCommand::from_command("cargo --help"),
        ];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("duplicate task name 'cargo'"));
        // The derived one should get the hint
        assert!(msg.contains("use explicit 'name' field to disambiguate"));
    }

    #[test]
    fn test_suggest_similar_basic() {
        // Test the suggest_similar helper function
        let valid = vec!["backend", "frontend", "protobuf"];
        assert_eq!(suggest_similar("bacend", &valid), Some("backend")); // 1 char diff
        assert_eq!(suggest_similar("frontent", &valid), Some("frontend")); // 1 char diff
        assert_eq!(suggest_similar("protobufs", &valid), Some("protobuf")); // 1 char diff
        assert_eq!(suggest_similar("totally_different", &valid), None); // too different
    }

    #[test]
    fn test_unknown_dependency_with_typo_hint() {
        // Typo in dependency name should suggest the correct name
        let mut frontend = make_group("frontend");
        frontend.depends_on = vec!["bacend".to_string()]; // typo: should be "backend"
        let config = Config {
            groups: vec![make_group("backend"), frontend],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("unknown group 'bacend'"));
        assert!(msg.contains("did you mean 'backend'?"));
    }

    #[test]
    fn test_unknown_dependency_lists_available() {
        // No close match should list available groups
        let mut frontend = make_group("frontend");
        frontend.depends_on = vec!["totally_different".to_string()];
        let config = Config {
            groups: vec![make_group("backend"), make_group("protobuf"), frontend],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("unknown group 'totally_different'"));
        assert!(msg.contains("available groups are:"));
        assert!(msg.contains("backend"));
        assert!(msg.contains("protobuf"));
    }

    #[test]
    fn test_dependency_cycle_hint() {
        // Cycle detection should include the cycle path in hint
        let mut a = make_group("a");
        a.depends_on = vec!["b".to_string()];
        let mut b = make_group("b");
        b.depends_on = vec!["c".to_string()];
        let mut c = make_group("c");
        c.depends_on = vec!["a".to_string()];

        let config = Config {
            groups: vec![a, b, c],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("cycle detected"));
        assert!(msg.contains("hint: cycle:"));
    }

    #[test]
    fn test_service_command_rejects_file_context_builtins() {
        let mut group = make_group("server");
        group.services = vec![ServiceCommand::new(
            "watcher",
            "./bin/handler --files ${zaz:files}",
        )];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("references ${zaz:files}"),
            "expected error mentioning ${{zaz:files}}, got: {}",
            msg
        );
        assert!(
            msg.contains("service 'watcher'"),
            "expected service name in error, got: {}",
            msg
        );
        assert!(
            msg.contains("hint:"),
            "expected hint pointing at task workaround, got: {}",
            msg
        );
    }

    #[test]
    fn test_service_command_allows_user_variables_and_root() {
        let mut group = make_group("server");
        group.services = vec![ServiceCommand::new(
            "watcher",
            "./bin/handler --root ${zaz:root} --lexicon ${lexicon}",
        )];
        let config = Config {
            groups: vec![group],
            variables: HashMap::from([("lexicon".to_string(), "en".to_string())]),
            ..Default::default()
        };
        validate(&config).expect("user vars and ${zaz:root} must be allowed in service commands");
    }

    #[test]
    fn test_service_command_allows_escaped_file_builtin() {
        let mut group = make_group("server");
        group.services = vec![ServiceCommand::new(
            "watcher",
            r"./bin/handler --files \${zaz:files}",
        )];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        validate(&config).expect("escaped ${zaz:files} must be allowed in service commands");
    }

    #[test]
    fn test_service_command_file_builtin_names_the_field() {
        let mut group = make_group("server");
        group.services = vec![ServiceCommand::new("watcher", "./bin/handler ${zaz:files}")];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("service 'watcher' command references"),
            "expected the offending field named in the error, got: {}",
            msg
        );
    }

    #[test]
    fn test_cleanup_command_rejects_file_context_builtins() {
        let mut group = make_group("server");
        let mut service = ServiceCommand::new("watcher", "./bin/handler");
        service.cleanup_command = Some("rm -f ${zaz:files}".to_string());
        group.services = vec![service];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("service 'watcher' cleanup_command references ${zaz:files}"),
            "expected cleanup_command named in error, got: {}",
            msg
        );
        assert!(
            msg.contains("hint:"),
            "expected hint pointing at task workaround, got: {}",
            msg
        );
    }

    #[test]
    fn test_cleanup_command_allows_user_variables_and_root() {
        let mut group = make_group("server");
        let mut service = ServiceCommand::new("watcher", "./bin/handler");
        service.cleanup_command = Some("rm -f ${zaz:root}/${lexicon}.pid".to_string());
        group.services = vec![service];
        let config = Config {
            groups: vec![group],
            variables: HashMap::from([("lexicon".to_string(), "en".to_string())]),
            ..Default::default()
        };
        validate(&config).expect("user vars and ${zaz:root} must be allowed in cleanup_command");
    }

    #[test]
    fn test_empty_cleanup_command_rejected() {
        let mut group = make_group("server");
        let mut service = ServiceCommand::new("watcher", "./bin/handler");
        service.cleanup_command = Some(String::new());
        group.services = vec![service];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("service 'watcher' has empty cleanup_command"),
            "expected empty cleanup_command error, got: {}",
            msg
        );
    }

    #[test]
    fn test_unset_cleanup_command_validates() {
        let mut group = make_group("server");
        group.services = vec![ServiceCommand::new("watcher", "./bin/handler")];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        validate(&config).expect("an unset cleanup_command must not affect validation");
    }

    #[test]
    fn test_stop_and_kill_commands_reject_file_context_builtins() {
        let mut group = make_group("server");
        let mut service = ServiceCommand::new("watcher", "./bin/handler");
        service.stop_command = Some("./ctl drain ${zaz:files}".to_string());
        service.kill_command = Some("./ctl abort ${zaz:dirs}".to_string());
        group.services = vec![service];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("service 'watcher' stop_command references ${zaz:files}"),
            "expected stop_command named in error, got: {}",
            msg
        );
        assert!(
            msg.contains("service 'watcher' kill_command references ${zaz:dirs}"),
            "expected kill_command named in error, got: {}",
            msg
        );
    }

    #[test]
    fn test_empty_stop_and_kill_commands_rejected() {
        let mut group = make_group("server");
        let mut service = ServiceCommand::new("watcher", "./bin/handler");
        service.stop_command = Some(String::new());
        service.kill_command = Some(String::new());
        group.services = vec![service];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("service 'watcher' has empty stop_command"),
            "expected empty stop_command error, got: {}",
            msg
        );
        assert!(
            msg.contains("service 'watcher' has empty kill_command"),
            "expected empty kill_command error, got: {}",
            msg
        );
    }

    #[test]
    fn test_unset_stop_and_kill_commands_validate() {
        let mut group = make_group("server");
        group.services = vec![ServiceCommand::new("watcher", "./bin/handler")];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        validate(&config).expect("unset stop_command and kill_command must not affect validation");
    }

    #[test]
    fn test_stop_command_without_a_signal_validates() {
        let mut group = make_group("server");
        let mut service = ServiceCommand::new("watcher", "./bin/handler");
        service.stop_command = Some("./ctl drain".to_string());
        service.kill_command = Some("./ctl abort".to_string());
        group.services = vec![service];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        validate(&config).expect("stop_command alone must validate");
    }

    #[test]
    fn test_signal_alongside_stop_command_rejected() {
        let mut group = make_group("server");
        let mut service =
            ServiceCommand::new("watcher", "./bin/handler").with_signal(Signal::Sigint);
        service.stop_command = Some("./ctl drain".to_string());
        group.services = vec![service];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("service 'watcher' sets both signal and stop_command"),
            "expected conflicting stop mechanism error, got: {}",
            msg
        );
        assert!(
            msg.contains("hint:"),
            "expected hint pointing at the redundant field, got: {}",
            msg
        );
    }

    #[test]
    fn test_explicit_default_signal_alongside_stop_command_rejected() {
        let mut group = make_group("server");
        let mut service =
            ServiceCommand::new("watcher", "./bin/handler").with_signal(Signal::Sigterm);
        service.stop_command = Some("./ctl drain".to_string());
        group.services = vec![service];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        assert!(
            err.iter()
                .any(|e| e.kind.code() == "conflicting_stop_mechanism"),
            "an explicit SIGTERM is still a signal the stop_command would silence"
        );
    }

    #[test]
    fn test_signal_without_a_stop_command_validates() {
        let mut group = make_group("server");
        group.services =
            vec![ServiceCommand::new("watcher", "./bin/handler").with_signal(Signal::Sigint)];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        validate(&config).expect("a signal without a stop_command must validate");
    }

    #[test]
    fn test_ready_check_rejects_file_context_builtins() {
        let mut group = make_group("server");
        let mut service = ServiceCommand::new("watcher", "./bin/handler");
        service.ready_check = Some("./probe ${zaz:files}".to_string());
        group.services = vec![service];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("service 'watcher' ready_check references ${zaz:files}"),
            "expected ready_check named in error, got: {}",
            msg
        );
    }

    #[test]
    fn test_empty_ready_check_rejected() {
        let mut group = make_group("server");
        let mut service = ServiceCommand::new("watcher", "./bin/handler");
        service.ready_check = Some(String::new());
        group.services = vec![service];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("service 'watcher' has empty ready_check"),
            "expected empty ready_check error, got: {}",
            msg
        );
    }

    #[test]
    fn test_unset_ready_check_validates() {
        let mut group = make_group("server");
        group.services = vec![ServiceCommand::new("watcher", "./bin/handler")];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        validate(&config).expect("an unset ready_check must not affect validation");
    }

    #[test]
    fn test_kill_timeout_without_a_kill_command_rejected() {
        let mut group = make_group("server");
        let mut service = ServiceCommand::new("watcher", "./bin/handler");
        service.kill_timeout = Some(HumanDuration::from_millis(5_000));
        group.services = vec![service];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("service 'watcher' sets kill_timeout without a kill_command"),
            "expected the lone kill_timeout reported, got: {}",
            msg
        );
        assert!(
            err.iter()
                .any(|e| e.kind.code() == "kill_timeout_without_command"),
            "expected the kill_timeout_without_command code, got: {}",
            msg
        );
    }

    #[test]
    fn test_kill_timeout_alongside_a_kill_command_validates() {
        let mut group = make_group("server");
        let mut service = ServiceCommand::new("watcher", "./bin/handler");
        service.kill_command = Some("./ctl abort".to_string());
        service.kill_timeout = Some(HumanDuration::from_millis(5_000));
        group.services = vec![service];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        validate(&config).expect("bounding a configured kill_command must validate");
    }

    #[test]
    fn test_ready_tuning_without_a_ready_check_rejected() {
        let mut group = make_group("server");
        let mut service = ServiceCommand::new("watcher", "./bin/handler");
        service.ready_poll_interval = Some(HumanDuration::from_millis(250));
        service.ready_timeout = Some(HumanDuration::from_millis(60_000));
        group.services = vec![service];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("service 'watcher' sets ready_poll_interval without a ready_check"),
            "expected ready_poll_interval reported on its own, got: {}",
            msg
        );
        assert!(
            msg.contains("service 'watcher' sets ready_timeout without a ready_check"),
            "expected ready_timeout reported on its own, got: {}",
            msg
        );
        assert!(
            msg.contains("hint:"),
            "expected hint pointing at the missing ready_check, got: {}",
            msg
        );
    }

    #[test]
    fn test_ready_tuning_alongside_a_ready_check_validates() {
        let mut group = make_group("server");
        let mut service = ServiceCommand::new("watcher", "./bin/handler");
        service.ready_check = Some("./probe".to_string());
        service.ready_poll_interval = Some(HumanDuration::from_millis(250));
        service.ready_timeout = Some(HumanDuration::from_millis(60_000));
        group.services = vec![service];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        validate(&config).expect("tuning a configured ready_check must validate");
    }

    #[test]
    fn test_zero_ready_poll_interval_rejected() {
        let mut group = make_group("server");
        let mut service = ServiceCommand::new("watcher", "./bin/handler");
        service.ready_check = Some("./probe".to_string());
        service.ready_poll_interval = Some(HumanDuration::from_millis(0));
        group.services = vec![service];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        assert!(
            err.iter()
                .any(|e| e.kind.code() == "zero_ready_poll_interval"),
            "a zero interval would run the check back to back until the timeout"
        );
    }

    #[test]
    fn test_zero_ready_timeout_validates() {
        let mut group = make_group("server");
        let mut service = ServiceCommand::new("watcher", "./bin/handler");
        service.ready_check = Some("./probe".to_string());
        service.ready_timeout = Some(HumanDuration::from_millis(0));
        group.services = vec![service];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        validate(&config).expect("a zero timeout means one check then give up, which is coherent");
    }

    #[test]
    fn test_empty_service_command_rejected() {
        let mut group = make_group("server");
        group.services = vec![ServiceCommand::new("watcher", "")];
        let config = Config {
            groups: vec![group],
            ..Default::default()
        };
        let err = validate(&config).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("service 'watcher' has empty command"),
            "expected empty command error, got: {}",
            msg
        );
    }

    fn codes(config: &Config) -> Vec<&'static str> {
        match validate(config) {
            Ok(()) => Vec::new(),
            Err(errors) => errors.iter().map(|e| e.kind.code()).collect(),
        }
    }

    fn env_command_config(toml: &str) -> Config {
        crate::parse_toml(toml).unwrap()
    }

    #[test]
    fn test_env_command_timeout_without_a_command_rejected() {
        let config = env_command_config(
            "[settings]\nenv_command_timeout = \"5s\"\n\n[[group]]\nname = \"a\"\npatterns = [\"*\"]\n",
        );

        assert_eq!(codes(&config), vec!["env_command_timeout_without_command"]);
    }

    #[test]
    fn test_env_command_timeout_with_a_command_at_any_level_validates() {
        let config = env_command_config(
            "[settings]\nenv_command_timeout = \"5s\"\n\n\
             [[group]]\nname = \"a\"\npatterns = [\"*\"]\n\n\
             [[group.service]]\ncommand = \"x\"\nenv_command = \"true\"\n",
        );

        assert!(codes(&config).is_empty());
    }

    #[test]
    fn test_env_watch_without_a_command_at_its_own_level_rejected() {
        let config = env_command_config(
            "[settings]\nenv_command = \"true\"\nenv_watch = [\".envrc\"]\n\n\
             [[group]]\nname = \"a\"\npatterns = [\"*\"]\nenv_watch = [\"x\"]\n\n\
             [[group.task]]\ncommand = \"t\"\nenv_watch = [\"y\"]\n\n\
             [[group.service]]\ncommand = \"s\"\nenv_command = \"true\"\nenv_watch = [\"z\"]\n",
        );

        assert_eq!(
            codes(&config),
            vec!["env_watch_without_command", "env_watch_without_command"]
        );
    }

    #[test]
    fn test_env_command_rejects_file_builtins_and_undefined_names() {
        let config = env_command_config(
            "[variables]\nknown = \"1\"\n\n\
             [settings]\nenv_command = \"echo ${known} ${zaz:root} \\\\${escaped}\"\n\n\
             [[group]]\nname = \"a\"\npatterns = [\"*\"]\nenv_command = \"x ${zaz:files} ${nope}\"\n",
        );

        assert_eq!(
            codes(&config),
            vec!["env_command_file_builtin", "env_command_undefined_variable"]
        );
    }

    /// A command that names a variable nothing defines can only fail when it runs, and a group
    /// that rarely fires hides it. Catches a loader that checks only `env_command`.
    #[test]
    fn test_commands_reject_undefined_variables() {
        let config = env_command_config(
            "[variables]\nknown = \"1\"\n\n\
             [[group]]\nname = \"a\"\npatterns = [\"*\"]\n\n\
             [[group.task]]\nname = \"t\"\ncommand = \"echo ${known} ${zaz:files} ${zaz:root} \\\\${escaped} ${task_nope}\"\n\n\
             [[group.service]]\nname = \"s\"\ncommand = \"echo ${known} ${zaz:root} ${svc_nope}\"\n\
             cleanup_command = \"echo ${cleanup_nope}\"\nready_check = \"test ${ready_nope}\"\n\
             stop_command = \"kill ${stop_nope}\"\nkill_command = \"kill ${kill_nope}\"\n",
        );

        let errors = validate(&config).err().unwrap_or_default();
        let undefined: Vec<String> = errors
            .iter()
            .filter(|error| error.kind.code() == "undefined_variable")
            .map(|error| error.kind.to_string())
            .collect();

        assert_eq!(
            undefined,
            vec![
                "group 'a': task 't' command references ${task_nope}, which [variables] does not define",
                "group 'a': service 's' command references ${svc_nope}, which [variables] does not define",
                "group 'a': service 's' cleanup_command references ${cleanup_nope}, which [variables] does not define",
                "group 'a': service 's' ready_check references ${ready_nope}, which [variables] does not define",
                "group 'a': service 's' stop_command references ${stop_nope}, which [variables] does not define",
                "group 'a': service 's' kill_command references ${kill_nope}, which [variables] does not define",
            ]
        );
    }

    #[test]
    fn test_env_command_rejects_an_unterminated_reference() {
        let config = env_command_config(
            "[settings]\nenv_command = \"echo ${oops\"\n\n[[group]]\nname = \"a\"\npatterns = [\"*\"]\n",
        );

        assert_eq!(codes(&config), vec!["env_command_malformed_variable"]);
    }

    #[test]
    fn test_env_passthrough_entries_are_names_or_prefixes() {
        for good in ["HOME", "OP_*", "A1_b"] {
            assert_eq!(passthrough_problem(good), None, "{good}");
        }

        for bad in ["", "*", "A*B", "A**", "A-B", "A B", "A=B"] {
            assert!(passthrough_problem(bad).is_some(), "{bad:?}");
        }
    }

    #[test]
    fn test_invalid_env_passthrough_is_a_coded_error() {
        let mut config = Config::default();
        config.settings.env_passthrough = vec!["OK".to_string(), "bad name".to_string()];

        assert_eq!(codes(&config), vec!["invalid_env_passthrough"]);
    }

    #[test]
    fn test_format_available_hint() {
        assert_eq!(format_available_hint(&[]), "no groups are defined");
        assert_eq!(
            format_available_hint(&["a", "b"]),
            "available groups are: a, b"
        );
        assert_eq!(
            format_available_hint(&["a", "b", "c", "d", "e", "f"]),
            "available groups are: a, b, c, d, and 2 more"
        );
    }
}
