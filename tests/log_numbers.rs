//! End-to-end coverage for reads by number against a real daemon.
//!
//! Each test starts the real `zaz` binary and reads its log over the raw Unix socket with
//! `ApiRequest::GetLogsByNumber`. `XDG_STATE_HOME` and `XDG_CONFIG_HOME` are overridden per test, so
//! the SQLite database and the user config come from a per-test tempdir.

mod support;

use std::path::{Path, PathBuf};
use std::time::Duration;
use support::{follow_until, get_logs_by_number, run_zaz_with_envs, StartedDaemon};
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
    assert!(output.status.success(), "zaz task failed: {output:?}");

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
