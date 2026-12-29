//! What the engine notifies about beyond a single task run: a service that crashes, and the moment
//! every group has settled.

use super::*;
use crate::notify::NotifyEvent;

/// The crash notification a service's exit deserves, noted so that a crash loop sends only one.
///
/// Call it before the exit is recorded, while the lifetime still says who stopped the process. An
/// exit zaz asked for is no crash, and neither is a clean one.
pub(super) fn crash_event(
    group: &mut ManagedGroup,
    group_name: &str,
    idx: usize,
    exit: &zaz_process::ServiceExitInfo,
) -> Option<NotifyEvent> {
    if lifetimes::was_stopped(group, idx) || exit.exit_code == Some(0) {
        return None;
    }

    let told = std::mem::replace(&mut group.crash_told[idx], true);
    if told && !exit.ran_long() {
        return None;
    }

    Some(NotifyEvent::service_crashed(
        group.services[idx].name(),
        group_name,
        exit.exit_code,
        exit.signal,
    ))
}

impl Engine {
    /// Owe the "all ready" notification while work that a start, a change, or a restart asked for
    /// is under way. A crash respawn alone owes none.
    pub(super) fn note_work(&mut self) {
        let planned = |group: &ManagedGroup| {
            let mut starts = group.pending_starts.iter().flatten();

            starts.any(|start| start.cause == starts::StartCause::Planned)
        };

        if !self.running_tasks.is_empty() || self.groups.values().any(planned) {
            self.ready_notice_owed = true;
        }
    }

    /// Send the owed "all ready" notification once nothing is left to happen.
    ///
    /// A group that failed or was skipped drops the debt, since its failure had a notification of
    /// its own. The work that fixes it owes a new one.
    pub(super) fn notify_when_settled(&mut self) {
        if !self.ready_notice_owed || self.interrupted || !self.at_rest() {
            return;
        }

        self.ready_notice_owed = false;

        let all_ready = self.groups.values().all(|group| {
            let mut services = group.state.services.iter();

            group.state.status == GroupStatus::Ready
                && services.all(|service| service.status != ProcessStatus::Failed)
        });

        if all_ready {
            let groups = self.groups.keys().cloned().collect();
            self.notifier.send(NotifyEvent::all_ready(groups));
        }
    }

    /// Whether every group has settled, with no run, start, restart, or crash loop outstanding.
    fn at_rest(&self) -> bool {
        let queued = !self.running_tasks.is_empty()
            || !self.pending_tasks.is_empty()
            || !self.owed_service_actions.is_empty()
            || !self.deferred_completions.is_empty()
            || !self.held.is_empty()
            || !self.stale_groups.is_empty();

        !queued && !self.groups.is_empty() && self.groups.values().all(group_at_rest)
    }
}

fn group_at_rest(group: &ManagedGroup) -> bool {
    let settled = matches!(
        group.state.status,
        GroupStatus::Ready | GroupStatus::Failed | GroupStatus::Skipped
    );
    let owes = group.pending_ready.is_some()
        || group.queued_start.is_some()
        || group.left_to_batch
        || group.restart.owed.is_some()
        || group.holds.iter().any(Hold::is_owed);
    let starting = group.pending_starts.iter().any(Option::is_some)
        || group.services.iter().any(|s| s.awaiting_readiness());

    settled && !owes && !starting && !group.crash_told.contains(&true)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        create_test_engine, create_test_task_only_engine, test_group_with_command,
        test_service_group, KillOnDrop,
    };
    use crate::notify::{Notifier, Shown};
    use std::time::{Duration, Instant};
    use zaz_config::{Group, NotificationConfig};

    /// A service without a PTY, which a sandbox can refuse.
    fn piped_service(name: &str, command: &str) -> Group {
        let mut group = test_service_group(name, command);
        group.services[0].no_pty = true;

        group
    }

    fn watch(engine: &mut KillOnDrop) -> Shown {
        let (notifier, shown) = Notifier::recording(NotificationConfig {
            enabled: true,
            on_failure: true,
            on_success: false,
            on_group_complete: true,
        });
        engine.notifier = notifier;

        shown
    }

    fn titles(shown: &Shown) -> Vec<String> {
        shown.lock().unwrap().iter().map(|s| s.0.clone()).collect()
    }

    /// Tick the engine as the daemon does until `done` holds.
    async fn tick_until(engine: &mut KillOnDrop, what: &str, done: impl Fn(&KillOnDrop) -> bool) {
        for _ in 0..400 {
            engine.process_task_completions().await;
            engine.check_services().await.unwrap();
            if done(engine) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never saw {what}");
    }

    async fn tick(engine: &mut KillOnDrop, times: usize) {
        for _ in 0..times {
            engine.process_task_completions().await;
            engine.check_services().await.unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn slow_and_quick() -> Vec<Group> {
        vec![
            test_group_with_command("quick", &["t"], "true"),
            test_group_with_command("slow", &["t"], "sleep 0.3"),
            piped_service("svc", "sleep 60"),
        ]
    }

    /// Catches one notification per group, and one sent while another group still runs.
    #[tokio::test]
    async fn one_notification_goes_out_once_every_group_has_settled() {
        let mut engine = create_test_engine(slow_and_quick());
        let shown = watch(&mut engine);

        engine.startup().await.unwrap();
        tick_until(&mut engine, "the quick task end", |e| {
            !e.running_tasks.contains("quick:t")
        })
        .await;
        assert!(engine.running_tasks.contains("slow:t"));
        assert_eq!(titles(&shown), [""; 0]);

        tick_until(&mut engine, "the slow task end", |e| {
            e.running_tasks.is_empty()
        })
        .await;
        tick(&mut engine, 10).await;
        assert_eq!(
            *shown.lock().unwrap(),
            [(
                "zaz: Ready".to_string(),
                "All 3 groups are ready".to_string()
            )]
        );

        // New work owes one more.
        engine.restart_group("quick").await.unwrap();
        tick_until(&mut engine, "the rerun end", |e| e.running_tasks.is_empty()).await;
        tick(&mut engine, 10).await;
        assert_eq!(titles(&shown), ["zaz: Ready"; 2]);

        engine.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_group_holds_the_ready_notification_back_until_it_passes() {
        let dir = tempfile::tempdir().unwrap();
        let flag = dir.path().join("fixed");
        let mut engine = create_test_engine(vec![
            test_group_with_command("ok", &["t"], "true"),
            test_group_with_command("bad", &["t"], &format!("test -e '{}'", flag.display())),
        ]);
        let shown = watch(&mut engine);

        engine.startup().await.unwrap();
        tick_until(&mut engine, "both ends", |e| e.running_tasks.is_empty()).await;
        tick(&mut engine, 10).await;
        assert!(
            !titles(&shown).contains(&"zaz: Ready".to_string()),
            "{shown:?}"
        );
        assert!(
            titles(&shown).contains(&"zaz: t failed".to_string()),
            "{shown:?}"
        );

        std::fs::write(&flag, "").unwrap();
        shown.lock().unwrap().clear();
        engine.restart_group("bad").await.unwrap();
        tick_until(&mut engine, "the rerun end", |e| e.running_tasks.is_empty()).await;
        tick(&mut engine, 10).await;
        assert_eq!(titles(&shown), ["zaz: Ready"]);
    }

    /// `zaz run-tasks` has no tick, so the wait for its tasks has to send it.
    #[tokio::test]
    async fn a_task_only_run_sends_one_ready_notification() {
        let mut engine = create_test_task_only_engine(slow_and_quick());
        let shown = watch(&mut engine);

        engine.startup().await.unwrap();
        assert!(engine.wait_for_tasks().await);

        assert_eq!(titles(&shown), ["zaz: Ready"]);
    }

    /// Catches a group whose tasks all wait for a change holding the notification back for good.
    #[tokio::test]
    async fn a_group_with_nothing_to_run_at_startup_does_not_hold_it_back() {
        let mut idle = test_group_with_command("idle", &["t"], "true");
        idle.tasks[0].on_change_only = true;
        let mut engine =
            create_test_engine(vec![idle, test_group_with_command("g", &["t"], "true")]);
        let shown = watch(&mut engine);

        engine.startup().await.unwrap();
        tick_until(&mut engine, "the task end", |e| e.running_tasks.is_empty()).await;
        tick(&mut engine, 10).await;

        assert_eq!(titles(&shown), ["zaz: Ready"]);
    }

    /// A crash loop notifies once. A crash after a long healthy run is news again.
    #[tokio::test]
    async fn a_crash_loop_notifies_once_until_the_service_has_run_long() {
        let dir = tempfile::tempdir().unwrap();
        let steady = dir.path().join("steady");
        let command = format!("test -e '{}' && exec sleep 60; exit 7", steady.display());
        let mut engine = create_test_engine(vec![piped_service("svc", &command)]);
        let shown = watch(&mut engine);
        let crashes = |shown: &Shown| {
            let shown = shown.lock().unwrap();
            shown
                .iter()
                .filter(|s| s.0 == "zaz: service crashed")
                .count()
        };

        engine.startup().await.unwrap();
        let first_backoff = engine.groups["svc"].services[0].restart_delay();
        tick_until(&mut engine, "three crashes", |e| {
            e.groups["svc"].services[0].restart_delay() >= first_backoff * 4
        })
        .await;
        assert_eq!(crashes(&shown), 1, "{shown:?}");
        assert!(
            shown.lock().unwrap().contains(&(
                "zaz: service crashed".to_string(),
                "Service service in svc exited with code 7, and zaz is restarting it".to_string()
            )),
            "{shown:?}"
        );

        std::fs::write(&steady, "").unwrap();
        let pid = |e: &KillOnDrop| e.groups["svc"].state.services[0].pid;
        tick_until(&mut engine, "the steady run", |e| pid(e).is_some()).await;
        let later = Instant::now() + Duration::from_secs(9);
        engine.check_services_at(later).await.unwrap();

        let steady_pid = nix::unistd::Pid::from_raw(pid(&engine).unwrap() as i32);
        nix::sys::signal::kill(steady_pid, nix::sys::signal::Signal::SIGKILL).unwrap();
        tick_until(&mut engine, "the kill", |e| pid(e).is_none()).await;
        assert_eq!(crashes(&shown), 2, "{shown:?}");

        engine.shutdown().await.unwrap();
    }

    /// Catches a restart or a stop that zaz asked for being reported as a crash.
    #[tokio::test]
    async fn an_exit_zaz_asked_for_never_notifies() {
        let mut engine = create_test_engine(vec![piped_service("svc", "sleep 60")]);
        let shown = watch(&mut engine);
        let pid = |e: &KillOnDrop| e.groups["svc"].state.services[0].pid;

        engine.startup().await.unwrap();
        tick_until(&mut engine, "the start", |e| pid(e).is_some()).await;
        let first = pid(&engine);
        engine.restart_group("svc").await.unwrap();
        tick_until(&mut engine, "the respawn", |e| {
            pid(e).is_some() && pid(e) != first
        })
        .await;
        engine.shutdown().await.unwrap();

        assert!(
            titles(&shown).iter().all(|title| title == "zaz: Ready"),
            "{shown:?}"
        );
    }
}
