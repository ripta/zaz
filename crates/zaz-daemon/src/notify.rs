//! Desktop notification support.
//!
//! Sends desktop notifications for task completion events using the system's
//! native notification mechanism (D-Bus on Linux, Notification Center on macOS).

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
    /// All tasks in a group completed successfully.
    GroupComplete { group: String },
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

    /// Create a group complete event.
    pub fn group_complete(group: impl Into<String>) -> Self {
        Self::GroupComplete {
            group: group.into(),
        }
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

        NotifyEvent::GroupComplete { group } => {
            if !config.on_group_complete {
                return None;
            }
            Some((
                "zaz: Ready".to_string(),
                format!("Group {} is ready", group),
            ))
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

/// Send a desktop notification based on configuration and event.
///
/// This function checks the notification configuration to determine if the
/// notification should be shown, then sends it via the system's native
/// notification mechanism.
///
/// Returns silently if notifications are disabled or if sending fails.
pub fn send_notification(config: &NotificationConfig, event: NotifyEvent) {
    let Some((title, body)) = render(config, event) else {
        return;
    };

    // Send the notification
    let result = notify_rust::Notification::new()
        .summary(&title)
        .body(&body)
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

    #[test]
    fn test_notifications_disabled() {
        let config = NotificationConfig::default(); // enabled = false by default
                                                    // This should not panic or error - it just returns early
        send_notification(&config, NotifyEvent::task_success("test", "group", 100));
    }

    #[test]
    fn test_on_failure_disabled() {
        let config = NotificationConfig {
            enabled: true,
            on_failure: false,
            on_success: true,
            on_group_complete: true,
        };
        // This should not send (on_failure is false)
        send_notification(&config, NotifyEvent::task_failed("test", "group", Some(1)));
    }

    #[test]
    fn test_on_success_disabled() {
        let config = NotificationConfig {
            enabled: true,
            on_failure: true,
            on_success: false, // This is the default
            on_group_complete: true,
        };
        // This should not send (on_success is false)
        send_notification(&config, NotifyEvent::task_success("test", "group", 100));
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
