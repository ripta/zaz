//! End-to-end coverage for reads by number against a real daemon.
//!
//! Each test starts the real `zaz` binary and reads its log over the raw Unix socket with
//! `ApiRequest::GetLogsByNumber`. `XDG_STATE_HOME` and `XDG_CONFIG_HOME` are overridden per test, so
//! the SQLite database and the user config come from a per-test tempdir.

mod support;

use std::path::{Path, PathBuf};
use std::time::Duration;
use support::{
    follow_until, get_logs_by_number, get_logs_by_number_with, get_logs_with, run_zaz_with_envs,
    StartedDaemon,
};
use tempfile::TempDir;
use zaz_daemon::NumberedForm;

const WAIT: Duration = Duration::from_secs(15);

struct Env {
    _temp: TempDir,
    dir: PathBuf,
    state: PathBuf,
    config_home: PathBuf,
    socket: PathBuf,
}

impl Env {
    fn new(backend: &str) -> Self {
        let temp = TempDir::new().expect("tempdir");
        let dir = temp.path().to_path_buf();
        let state = dir.join("state");
        let config_home = dir.join("config");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(config_home.join("zaz")).unwrap();
        std::fs::write(
            config_home.join("zaz").join("config.toml"),
            format!("[log_storage]\nbackend = \"{backend}\"\n"),
        )
        .unwrap();
        let socket = dir.join("daemon.sock");
        Self {
            _temp: temp,
            dir,
            state,
            config_home,
            socket,
        }
    }

    fn envs(&self) -> [(&str, &Path); 2] {
        [
            ("XDG_STATE_HOME", self.state.as_path()),
            ("XDG_CONFIG_HOME", self.config_home.as_path()),
        ]
    }

    fn write_config(&self, body: &str) -> PathBuf {
        let path = self.dir.join("zaz.toml");
        std::fs::write(&path, body).unwrap();
        path
    }

    fn launch(&self, config: &Path) -> StartedDaemon {
        StartedDaemon::launch_with_envs(&self.dir, config, &self.socket, &self.envs())
    }
}

/// A daemon that prints five numbered lines and stays up.
const FIVE_LINES: &str = r#"
[[group]]
name = "g"
patterns = []

[[group.daemon]]
name = "emitter"
command = "sh -c 'echo line-1; echo line-2; echo line-3; echo line-4; echo line-5; sleep 600'"
"#;

#[test]
fn memory_numbers_start_at_one_and_the_token_changes_when_the_daemon_restarts() {
    let env = Env::new("memory");
    let config = env.write_config(FIVE_LINES);

    let mut daemon = env.launch(&config);
    let seen = follow_until(&env.socket, None, "line-5", WAIT);
    let numbers: Vec<u64> = seen.iter().map(|l| l.number).collect();
    assert_eq!(numbers[0], 1, "the memory counter starts at 1 each run");
    assert!(
        numbers.windows(2).all(|w| w[0] < w[1]),
        "numbers increase in the order lines are stored: {numbers:?}"
    );

    let first = get_logs_by_number(&env.socket, NumberedForm::Follow, "*", None, None, 1000);
    let token = first
        .store_token
        .clone()
        .expect("a running daemon has a store");
    assert_eq!(token.len(), 32);
    assert!(first.lines.len() >= 5);
    assert_eq!(first.skipped, Some(0));
    assert_eq!(first.dropped, 0);

    daemon.stop();
    let _daemon = env.launch(&config);
    let seen = follow_until(&env.socket, None, "line-5", WAIT);
    assert_eq!(seen[0].number, 1, "numbering started over");
    let second = get_logs_by_number(&env.socket, NumberedForm::Follow, "*", None, None, 1000);
    assert_ne!(second.store_token, Some(token));
}

#[test]
fn a_follow_read_skips_the_oldest_new_lines_and_a_page_counts_the_rows_before_it() {
    let env = Env::new("memory");
    let config = env.write_config(FIVE_LINES);
    let _daemon = env.launch(&config);
    follow_until(&env.socket, None, "line-5", WAIT);

    let all = get_logs_by_number(&env.socket, NumberedForm::Follow, "*", None, None, 1000);
    let total = all.lines.len();
    assert!(total >= 5);

    let newest_two = get_logs_by_number(&env.socket, NumberedForm::Follow, "*", None, None, 2);
    assert_eq!(newest_two.numbers(), all.numbers()[total - 2..]);
    assert_eq!(newest_two.skipped, Some(total - 2));

    let last = *all.numbers().last().unwrap();
    let page = get_logs_by_number(&env.socket, NumberedForm::Page, "*", None, Some(last), 2);
    assert_eq!(page.numbers(), all.numbers()[total - 3..total - 1]);
    assert_eq!(page.rows_before, Some(total - 3));
    assert_eq!(page.skipped, None);

    let one_process = get_logs_by_number(
        &env.socket,
        NumberedForm::Page,
        "emitter",
        Some(0),
        None,
        100,
    );
    assert!(one_process.contents().contains(&"line-3"));
    assert!(one_process
        .lines
        .iter()
        .all(|l| l.line.process == "emitter"));
    assert_eq!(one_process.rows_before, Some(0));
}

#[test]
fn with_sqlite_the_token_changes_on_restart_and_numbers_keep_rising() {
    let env = Env::new("sqlite");
    let config = env.write_config(FIVE_LINES);

    let mut daemon = env.launch(&config);
    let seen = follow_until(&env.socket, None, "line-5", WAIT);
    let last_before = seen.last().unwrap().number;
    let before = get_logs_by_number(&env.socket, NumberedForm::Follow, "*", None, None, 1000);
    let token = before
        .store_token
        .clone()
        .expect("a running daemon has a store");

    daemon.stop();
    let _daemon = env.launch(&config);
    let after = get_logs_by_number(&env.socket, NumberedForm::Follow, "*", None, None, 1000);

    assert_ne!(
        after.store_token,
        Some(token),
        "the token is made fresh each run"
    );
    // The old run's rows are still there, and the new run's lines take ids above them.
    let numbers = after.numbers();
    assert!(numbers.contains(&last_before), "{numbers:?}");
    assert!(numbers.windows(2).all(|w| w[0] < w[1]), "{numbers:?}");
}

/// A daemon that keeps writing, and a task that prints ten numbered lines.
const BUSY_DAEMON_AND_TASK: &str = r#"
[[group]]
name = "g"
patterns = []

[[group.task]]
name = "burst"
command = "sh -c 'for i in 1 2 3 4 5 6 7 8 9 10; do echo burst-$i; done'"

[[group.daemon]]
name = "ticker"
command = "sh -c 'while true; do echo tick; sleep 0.02; done'"
"#;

#[test]
fn a_daemon_and_a_zaz_task_writing_one_database_lose_no_batch() {
    let env = Env::new("sqlite");
    let config = env.write_config(BUSY_DAEMON_AND_TASK);
    let _daemon = env.launch(&config);

    // The daemon ran the task once at startup. Note where the log stands before the second run.
    let seen = follow_until(&env.socket, None, "burst-10", WAIT);
    let cursor = seen.last().unwrap().number;

    let output = run_zaz_with_envs(
        &env.dir,
        env.envs(),
        ["--config", config.to_str().unwrap(), "task"],
    );
    assert!(output.status.success(), "zaz run-tasks failed: {output:?}");

    // Every one of the task's ten lines reaches the daemon's follow read, in `id` order.
    let deadline = std::time::Instant::now() + WAIT;
    let mut cursor = Some(cursor);
    let mut burst: Vec<(u64, String)> = Vec::new();
    let mut all_numbers: Vec<u64> = Vec::new();
    while burst.len() < 10 {
        assert!(
            std::time::Instant::now() < deadline,
            "only {} of the task's lines arrived: {burst:?}",
            burst.len()
        );
        let reply = get_logs_by_number(&env.socket, NumberedForm::Follow, "*", cursor, None, 1000);
        if let Some(last) = reply.lines.last() {
            cursor = Some(last.number);
        }
        for line in &reply.lines {
            all_numbers.push(line.number);
            if line.line.content.starts_with("burst-") {
                burst.push((line.number, line.line.content.clone()));
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let contents: Vec<&str> = burst.iter().map(|(_, c)| c.as_str()).collect();
    let expected: Vec<String> = (1..=10).map(|i| format!("burst-{i}")).collect();
    assert_eq!(contents, expected);
    assert!(
        all_numbers.windows(2).all(|w| w[0] < w[1]),
        "numbers rise across both writers: {all_numbers:?}"
    );
}

/// A silenced task and a service that prints three lines of its own, one of them silenced.
const SILENCED_LINES: &str = r#"
[[group]]
name = "g"
patterns = []

[[group.task]]
name = "hush"
command = "sh -c 'echo hushed-1; echo hushed-2 >&2; echo hushed-3'"
silence = "all"

[[group.task]]
name = "plain"
command = "sh -c 'echo plain-1'"

[[group.service]]
name = "emitter"
command = "sh -c 'echo shown-1; echo shown-2 >&2; sleep 600'"
no_pty = true
silence = "stderr"
"#;

/// Over the real socket, every read returns silenced lines with their mark unless it asks to
/// leave them out. Counts and offsets then describe the lines that stay.
fn assert_silenced_lines_are_kept_marked_and_hidden_on_request(backend: &str) {
    let env = Env::new(backend);
    let config = env.write_config(SILENCED_LINES);
    let _daemon = env.launch(&config);

    // The two streams of the service have separate readers, so either can land first. Wait for
    // every line before reading the counts.
    let mut seen = Vec::new();
    for needle in [
        "shown-1", "shown-2", "plain-1", "hushed-1", "hushed-2", "hushed-3",
    ] {
        let after = seen.last().map(|l: &zaz_daemon::NumberedLine| l.number);
        if !seen.iter().any(|l| l.line.content.contains(needle)) {
            seen.extend(follow_until(&env.socket, after, needle, WAIT));
        }
    }
    let marked = |content: &str| {
        seen.iter()
            .find(|l| l.line.content == content)
            .unwrap_or_else(|| panic!("{backend}: {content:?} was not stored"))
            .line
            .silenced
    };
    for content in ["hushed-1", "hushed-2", "hushed-3", "shown-2"] {
        assert!(marked(content), "{backend}: {content} should be marked");
    }
    for content in ["plain-1", "shown-1"] {
        assert!(
            !marked(content),
            "{backend}: {content} should not be marked"
        );
    }
    let shown = seen.iter().filter(|l| !l.line.silenced).count();
    assert!(shown >= 2, "{backend}: lifecycle and plain lines show");

    let all = get_logs_with(&env.socket, None, "*", Some(0), Some(1000), None, None);
    let filtered = get_logs_with(
        &env.socket,
        None,
        "*",
        Some(0),
        Some(1000),
        None,
        Some(true),
    );
    assert_eq!(all.total_count, Some(seen.len()), "{backend}");
    assert_eq!(filtered.total_count, Some(shown), "{backend}");
    assert_eq!(filtered.has_more, Some(false), "{backend}");
    assert!(filtered.lines.iter().all(|l| !l.silenced), "{backend}");
    assert!(all.lines.iter().any(|l| l.silenced), "{backend}");

    let paged = get_logs_with(&env.socket, None, "*", Some(1), Some(1), None, Some(true));
    assert_eq!(paged.total_count, Some(shown), "{backend}");
    assert_eq!(paged.has_more, Some(shown > 2), "{backend}");
    assert_eq!(paged.lines.len(), 1, "{backend}");

    let follow = get_logs_by_number_with(
        &env.socket,
        NumberedForm::Follow,
        "*",
        None,
        None,
        1000,
        Some(true),
    );
    assert_eq!(follow.lines.len(), shown, "{backend}");
    assert!(follow.lines.iter().all(|l| !l.line.silenced), "{backend}");

    let last = seen.last().unwrap().number;
    let beyond = get_logs_by_number_with(
        &env.socket,
        NumberedForm::Follow,
        "*",
        follow.lines.last().map(|l| l.number),
        None,
        1000,
        Some(true),
    );
    assert!(beyond.lines.is_empty(), "{backend}");
    assert!(beyond.skipped == Some(0), "{backend}");
    assert!(
        beyond.scanned_to.is_none_or(|n| n <= last),
        "{backend}: scanned_to went past the store"
    );

    let page = get_logs_by_number_with(
        &env.socket,
        NumberedForm::Page,
        "*",
        None,
        Some(last + 1),
        2,
        Some(true),
    );
    assert_eq!(page.lines.len(), 2, "{backend}");
    assert_eq!(page.rows_before, Some(shown - 2), "{backend}");

    let page_unfiltered = get_logs_by_number(
        &env.socket,
        NumberedForm::Page,
        "*",
        None,
        Some(last + 1),
        2,
    );
    assert_eq!(
        page_unfiltered.rows_before,
        Some(seen.len() - 2),
        "{backend}"
    );
}

#[test]
fn over_the_socket_silenced_lines_are_marked_and_hidden_on_request_with_memory_logs() {
    assert_silenced_lines_are_kept_marked_and_hidden_on_request("memory");
}

#[test]
fn over_the_socket_silenced_lines_are_marked_and_hidden_on_request_with_sqlite_logs() {
    assert_silenced_lines_are_kept_marked_and_hidden_on_request("sqlite");
}
