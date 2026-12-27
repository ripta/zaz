//! Desktop notification support.
//!
//! Sends desktop notifications for task completion events using the system's
//! native notification mechanism (D-Bus on Linux, Notification Center on macOS).

use std::sync::Arc;
use std::time::Duration;
use zaz_config::NotificationConfig;

/// Notification event types.
#[derive(Debug, Clone)]
pub enum NotifyEvent {
    /// A task completed successfully.
    TaskSuccess {
        task: String,
        group: String,
        duration_ms: u64,
    },
    /// A task failed.
    TaskFailed {
        task: String,
        group: String,
        exit_code: Option<i32>,
        /// The limit the run passed, when zaz stopped it for one.
        run_timeout: Option<Duration>,
    },
    /// A task is still running long enough to be warned about.
    TaskOverdue {
        task: String,
        group: String,
        elapsed: Duration,
        limit: Duration,
    },
    /// A service exited with a failure that zaz did not ask for.
    ServiceCrashed {
        service: String,
        group: String,
        exit_code: Option<i32>,
        signal: Option<i32>,
    },
    /// Every group is ready, and nothing is left to run.
    AllReady { groups: Vec<String> },
    /// A group has failed tasks.
    GroupFailed { group: String },
}

impl NotifyEvent {
    /// Create a task success event.
    pub fn task_success(
        task: impl Into<String>,
        group: impl Into<String>,
        duration_ms: u64,
    ) -> Self {
        Self::TaskSuccess {
            task: task.into(),
            group: group.into(),
            duration_ms,
        }
    }

    /// Create a task failed event.
    pub fn task_failed(
        task: impl Into<String>,
        group: impl Into<String>,
        exit_code: Option<i32>,
    ) -> Self {
        Self::TaskFailed {
            task: task.into(),
            group: group.into(),
            exit_code,
            run_timeout: None,
        }
    }

    /// Name the limit a failed task passed. Other events are returned as they are.
    pub fn with_run_timeout(mut self, limit: Duration) -> Self {
        if let Self::TaskFailed { run_timeout, .. } = &mut self {
            *run_timeout = Some(limit);
        }

        self
    }

    /// Create a warning event for a task that is still running.
    pub fn task_overdue(
        task: impl Into<String>,
        group: impl Into<String>,
        elapsed: Duration,
        limit: Duration,
    ) -> Self {
        Self::TaskOverdue {
            task: task.into(),
            group: group.into(),
            elapsed,
            limit,
        }
    }

    /// Create a service crash event.
    pub fn service_crashed(
        service: impl Into<String>,
        group: impl Into<String>,
        exit_code: Option<i32>,
        signal: Option<i32>,
    ) -> Self {
        Self::ServiceCrashed {
            service: service.into(),
            group: group.into(),
            exit_code,
            signal,
        }
    }

    /// Create an event for every group being ready.
    pub fn all_ready(groups: Vec<String>) -> Self {
        Self::AllReady { groups }
    }

    /// Create a group failed event.
    pub fn group_failed(group: impl Into<String>) -> Self {
        Self::GroupFailed {
            group: group.into(),
        }
    }
}

/// The title and body to show for `event`, or None when the configuration asks for no
/// notification of it.
fn render(config: &NotificationConfig, event: NotifyEvent) -> Option<(String, String)> {
    if !config.enabled {
        return None;
    }

    match event {
        NotifyEvent::TaskFailed {
            task,
            group,
            exit_code,
            run_timeout,
        } => {
            if !config.on_failure {
                return None;
            }
            let body = match (run_timeout, exit_code) {
                (Some(limit), _) => format!(
                    "Task {} in {} was stopped after passing its run_timeout of {}",
                    task,
                    group,
                    humantime::format_duration(limit)
                ),
                (None, Some(code)) => {
                    format!("Task {} in {} failed with exit code {}", task, group, code)
                }
                (None, None) => format!("Task {} in {} failed", task, group),
            };
            Some((format!("zaz: {} failed", task), body))
        }

        NotifyEvent::TaskOverdue {
            task,
            group,
            elapsed,
            limit,
        } => {
            if !config.on_failure {
                return None;
            }
            Some((
                format!("zaz: {} still running", task),
                format!(
                    "Task {} in {} has run for {}, and will be stopped at {}",
                    task,
                    group,
                    humantime::format_duration(elapsed),
                    humantime::format_duration(limit)
                ),
            ))
        }

        NotifyEvent::TaskSuccess {
            task,
            group,
            duration_ms,
        } => {
            if !config.on_success {
                return None;
            }
            let duration_secs = duration_ms as f64 / 1000.0;
            Some((
                format!("zaz: {} complete", task),
                format!(
                    "Task {} in {} completed in {:.1}s",
                    task, group, duration_secs
                ),
            ))
        }

        NotifyEvent::ServiceCrashed {
            service,
            group,
            exit_code,
            signal,
        } => {
            if !config.on_failure {
                return None;
            }
            let how = match (exit_code, signal) {
                (Some(code), _) => format!("exited with code {code}"),
                (None, Some(signal)) => format!("was killed by signal {signal}"),
                (None, None) => "ended without an exit status".to_string(),
            };
            Some((
                format!("zaz: {service} crashed"),
                format!("Service {service} in {group} {how}, and zaz is restarting it"),
            ))
        }

        NotifyEvent::AllReady { groups } => {
            if !config.on_group_complete {
                return None;
            }
            let body = match groups.as_slice() {
                [group] => format!("Group {group} is ready"),
                groups => format!("All {} groups are ready", groups.len()),
            };
            Some(("zaz: Ready".to_string(), body))
        }

        NotifyEvent::GroupFailed { group } => {
            if !config.on_failure {
                return None;
            }
            Some((
                "zaz: Group Failed".to_string(),
                format!("Group {} has failed tasks", group),
            ))
        }
    }
}

/// Shows a notification with this title and body.
type Show = dyn Fn(&str, &str) + Send + Sync;

/// Sends the notifications the user config asks for.
#[derive(Clone)]
pub struct Notifier {
    config: NotificationConfig,
    show: Arc<Show>,
}

impl Notifier {
    /// A notifier that shows desktop notifications.
    pub fn new(config: NotificationConfig) -> Self {
        Self {
            config,
            show: Arc::new(show_on_desktop),
        }
    }

    /// A notifier that keeps what it would show, for a test to read.
    #[cfg(test)]
    pub(crate) fn recording(config: NotificationConfig) -> (Self, Shown) {
        let shown = Shown::default();
        let kept = shown.clone();
        let notifier = Self {
            config,
            show: Arc::new(move |title, body| {
                kept.lock()
                    .unwrap()
                    .push((title.to_string(), body.to_string()));
            }),
        };

        (notifier, shown)
    }

    /// Show a notification of `event`, unless the user config turns it off.
    pub fn send(&self, event: NotifyEvent) {
        if let Some((title, body)) = render(&self.config, event) {
            (self.show)(&title, &body);
        }
    }
}

/// The title and body of each notification a test's notifier was asked to show.
#[cfg(test)]
pub(crate) type Shown = Arc<std::sync::Mutex<Vec<(String, String)>>>;

/// Show a notification through the system's own mechanism. A failure is only logged.
fn show_on_desktop(title: &str, body: &str) {
    let result = notify_rust::Notification::new()
        .summary(title)
        .body(body)
        .appname("zaz")
        .show();

    if let Err(e) = result {
        tracing::debug!(error = %e, "failed to show desktop notification");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_notify_event_constructors() {
        let event = NotifyEvent::task_success("build", "backend", 1500);
        match event {
            NotifyEvent::TaskSuccess {
                task,
                group,
                duration_ms,
            } => {
                assert_eq!(task, "build");
                assert_eq!(group, "backend");
                assert_eq!(duration_ms, 1500);
            }
            _ => panic!("wrong variant"),
        }

        let event = NotifyEvent::task_failed("test", "backend", Some(1));
        match event {
            NotifyEvent::TaskFailed {
                task,
                group,
                exit_code,
                run_timeout,
            } => {
                assert_eq!(run_timeout, None);
                assert_eq!(task, "test");
                assert_eq!(group, "backend");
                assert_eq!(exit_code, Some(1));
            }
            _ => panic!("wrong variant"),
        }
    }

    /// Catches a setting that is read for the wrong event, or not read at all.
    #[test]
    fn a_notifier_sends_only_what_the_config_asks_for() {
        let sent = |enabled, on_failure, on_success| {
            let (notifier, shown) = Notifier::recording(NotificationConfig {
                enabled,
                on_failure,
                on_success,
                on_group_complete: true,
            });
            notifier.send(NotifyEvent::task_success("ok", "g", 100));
            notifier.send(NotifyEvent::task_failed("bad", "g", Some(1)));

            let titles: Vec<String> = shown.lock().unwrap().iter().map(|s| s.0.clone()).collect();
            titles
        };

        assert!(sent(false, true, true).is_empty());
        assert_eq!(sent(true, true, false), ["zaz: bad failed"]);
        assert_eq!(sent(true, false, true), ["zaz: ok complete"]);
    }

    fn on_failure(enabled: bool, on_failure: bool) -> NotificationConfig {
        NotificationConfig {
            enabled,
            on_failure,
            on_success: false,
            on_group_complete: false,
        }
    }

    /// The warning and a limit stop's failure both ride on `on_failure`, and the failure names
    /// the limit instead of an exit code.
    #[test]
    fn a_long_run_and_a_limit_stop_notify_under_on_failure() {
        let overdue = || {
            NotifyEvent::task_overdue(
                "test",
                "api",
                Duration::from_secs(30 * 60),
                Duration::from_secs(4 * 60 * 60),
            )
        };
        let stopped = || {
            NotifyEvent::task_failed("test", "api", Some(0))
                .with_run_timeout(Duration::from_millis(600))
        };

        assert_eq!(
            render(&on_failure(true, true), overdue()),
            Some((
                "zaz: test still running".to_string(),
                "Task test in api has run for 30m, and will be stopped at 4h".to_string()
            ))
        );
        assert_eq!(
            render(&on_failure(true, true), stopped()),
            Some((
                "zaz: test failed".to_string(),
                "Task test in api was stopped after passing its run_timeout of 600ms".to_string()
            ))
        );

        for config in [on_failure(false, true), on_failure(true, false)] {
            assert_eq!(render(&config, overdue()), None, "{config:?}");
            assert_eq!(render(&config, stopped()), None, "{config:?}");
        }
    }
}
