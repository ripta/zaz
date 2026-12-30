//! Golden-path coverage for the watcher-to-trigger-to-execution pipeline.
//!
//! A group's task is marked `on_change_only`, so it is skipped on initial
//! startup and only runs once the daemon's file watcher observes a matching
//! change. Seeing the task's marker output only after the watched file is
//! edited is proof the watcher, debounce, and execution path work together,
//! not that the task happened to run for some other reason.

mod support;

use std::path::PathBuf;
use std::time::Duration;
use support::{await_log_lines, get_logs, run_zaz, stderr_string, StartedDaemon};
use tempfile::TempDir;

fn write_config(temp: &TempDir) -> PathBuf {
    let config_path = temp.path().join("zaz.toml");
    std::fs::write(
        &config_path,
        r#"
[settings]
debounce = "20ms"

[[group]]
name = "watched"
patterns = ["**/watched.txt"]

[[group.task]]
name = "on-change"
command = "echo TRIGGERED-BY-WATCHER"
on_change_only = true
"#,
    )
    .unwrap();
    config_path
}

/// A pattern is relative to the config directory, so one that names a file beside the config, or
/// a path under a subdirectory, fires on a save. Catches a watcher that tests the glob against the
/// absolute event path only, where neither pattern can match. The temporary directory sits under
/// a symlink on macOS, so this also covers an event path reported through the canonical directory.
#[test]
fn patterns_without_a_leading_wildcard_trigger_on_a_save() {
    let temp = TempDir::new().unwrap();
    let config_path = temp.path().join("zaz.toml");
    std::fs::write(
        &config_path,
        r#"
[settings]
debounce = "20ms"

[[group]]
name = "root"
patterns = ["root.txt"]

[[group.task]]
name = "on-change"
command = "echo ROOT-PATTERN-FIRED"
on_change_only = true

[[group]]
name = "nested"
patterns = ["sub/*.txt"]

[[group.task]]
name = "on-change"
command = "echo NESTED-PATTERN-FIRED"
on_change_only = true
"#,
    )
    .unwrap();
    let socket_path = temp.path().join("daemon.sock");
    std::fs::create_dir(temp.path().join("sub")).unwrap();
    std::fs::write(temp.path().join("root.txt"), "initial\n").unwrap();
    std::fs::write(temp.path().join("sub/nested.txt"), "initial\n").unwrap();

    let _guard = StartedDaemon::launch(temp.path(), &config_path, &socket_path);

    std::fs::write(temp.path().join("root.txt"), "changed\n").unwrap();
    std::fs::write(temp.path().join("sub/nested.txt"), "changed\n").unwrap();

    for marker in ["ROOT-PATTERN-FIRED", "NESTED-PATTERN-FIRED"] {
        let lines = await_log_lines(&socket_path, None, "*", marker, 1, Duration::from_secs(10));
        assert!(
            lines.iter().any(|l| l.content.contains(marker)),
            "{marker} missing: {lines:?}"
        );
    }
}

/// A group's `ignore` narrows that group's patterns and no other's. Catches a watcher that drops an
/// event for every group because one of them ignores the file.
#[test]
fn a_file_one_group_ignores_still_triggers_another_group() {
    let temp = TempDir::new().unwrap();
    let config_path = temp.path().join("zaz.toml");
    std::fs::write(
        &config_path,
        r#"
[settings]
debounce = "20ms"

[[group]]
name = "all"
patterns = ["**/*.txt"]

[[group.task]]
name = "on-change"
command = "echo ALL-FIRED ${zaz:files}"
on_change_only = true

[[group]]
name = "narrow"
patterns = ["**/*.txt"]
ignore = ["**/other/**"]

[[group.task]]
name = "on-change"
command = "echo NARROW-FIRED ${zaz:files}"
on_change_only = true
"#,
    )
    .unwrap();
    let socket_path = temp.path().join("daemon.sock");
    std::fs::create_dir(temp.path().join("other")).unwrap();

    let _guard = StartedDaemon::launch(temp.path(), &config_path, &socket_path);
    let fired =
        |marker| await_log_lines(&socket_path, None, "*", marker, 1, Duration::from_secs(10));

    std::fs::write(temp.path().join("other/out.txt"), "changed\n").unwrap();
    fired("ALL-FIRED");

    // The second save proves that `narrow` runs at all. Its first run would name the ignored file
    // if the first save had reached it.
    std::fs::write(temp.path().join("top.txt"), "changed\n").unwrap();
    let lines = fired("NARROW-FIRED");

    assert!(
        lines
            .iter()
            .all(|l| l.content.contains("top.txt") && !l.content.contains("other/")),
        "a group ran for a file it ignores: {lines:?}"
    );
}

#[test]
fn file_change_triggers_on_change_only_task() {
    let temp = TempDir::new().unwrap();
    let config_path = write_config(&temp);
    let socket_path = temp.path().join("daemon.sock");
    std::fs::write(temp.path().join("watched.txt"), "initial\n").unwrap();

    let _guard = StartedDaemon::launch(temp.path(), &config_path, &socket_path);

    let startup_logs = get_logs(
        &socket_path,
        None,
        "*",
        None,
        Some(1024),
        Some("TRIGGERED-BY-WATCHER"),
    );
    assert_eq!(
        startup_logs.total_count.unwrap_or(startup_logs.lines.len()),
        0,
        "on_change_only task ran before any file change: {:?}",
        startup_logs.lines
    );

    std::fs::write(temp.path().join("watched.txt"), "changed\n").unwrap();

    let lines = await_log_lines(
        &socket_path,
        None,
        "*",
        "TRIGGERED-BY-WATCHER",
        1,
        Duration::from_secs(10),
    );
    assert!(
        lines
            .iter()
            .any(|l| l.content.contains("TRIGGERED-BY-WATCHER")),
        "watcher-triggered task output missing: {lines:?}"
    );
}

/// Catches a reload that leaves the watcher with the `debounce` it started with.
#[test]
fn a_reload_applies_a_changed_debounce() {
    let temp = TempDir::new().unwrap();
    let config_path = write_config(&temp);
    let fast = std::fs::read_to_string(&config_path).unwrap();
    let slow = fast.replace("debounce = \"20ms\"", "debounce = \"1h\"");
    assert_ne!(slow, fast);
    std::fs::write(&config_path, slow).unwrap();
    let socket_path = temp.path().join("daemon.sock");

    let _guard = StartedDaemon::launch(temp.path(), &config_path, &socket_path);

    std::fs::write(&config_path, fast).unwrap();
    let reload = run_zaz(temp.path(), &["--socket", "daemon.sock", "reload"]);
    assert!(reload.status.success(), "{}", stderr_string(&reload));

    std::fs::write(temp.path().join("watched.txt"), "changed\n").unwrap();
    await_log_lines(
        &socket_path,
        None,
        "*",
        "TRIGGERED-BY-WATCHER",
        1,
        Duration::from_secs(10),
    );
}
