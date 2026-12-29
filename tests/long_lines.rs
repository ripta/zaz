//! A line of output that is longer than zaz keeps whole, in a real `zaz`.

mod support;

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use support::{
    await_log_lines, run_bounded, send_raw_lines, stderr_string, zaz_command, StartedDaemon,
};
use tempfile::TempDir;
use zaz_daemon::{ApiResponse, LockHolder, LogLine};

const LIMIT: usize = 64 * 1024;
const PATIENCE: Duration = Duration::from_secs(20);

/// A daemon that keeps 1 MB of logs in memory, and runs `services`.
fn daemon(temp: &TempDir, services: &str) -> StartedDaemon {
    let dir = temp.path().canonicalize().unwrap();
    let user = dir.join("user");
    std::fs::create_dir_all(user.join("zaz")).unwrap();
    std::fs::write(
        user.join("zaz/config.toml"),
        "[log_storage]\nhot_memory_limit = \"1MB\"\n",
    )
    .unwrap();

    let config = dir.join("zaz.toml");
    std::fs::write(
        &config,
        format!("[[group]]\nname = \"g\"\npatterns = [\"*.never\"]\n{services}"),
    )
    .unwrap();

    StartedDaemon::launch_with_envs(
        &dir,
        &config,
        &dir.join("d.sock"),
        &[("XDG_CONFIG_HOME", &user)],
    )
}

fn service(name: &str, no_pty: bool, command: &str) -> String {
    format!("[[group.service]]\nname = \"{name}\"\nno_pty = {no_pty}\ncommand = '''{command}'''\n")
}

/// Prints `blocks` times 64 KiB without a newline.
fn endless(blocks: usize) -> String {
    format!("dd if=/dev/zero bs=65536 count={blocks} 2>/dev/null | tr '\\0' x")
}

fn resident_bytes(pid: u32) -> usize {
    let output = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let kib: usize = String::from_utf8(output.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    kib << 10
}

fn lines(socket: &Path, name: &str) -> Vec<LogLine> {
    let request = format!(r#"{{"type":"get_logs","name":"{name}"}}"#);
    match send_raw_lines(socket, &[&request]).remove(0) {
        ApiResponse::Logs { lines, .. } => lines,
        other => panic!("{other:?}"),
    }
}

/// The command is still running, and its line is still open.
///
/// Catches a reader that shows nothing until the newline, and one that holds the line in memory.
/// The history kept is small, so the memory that grows is the reader's.
#[test]
fn a_service_line_without_an_end_shows_as_it_comes_and_takes_little_memory() {
    for no_pty in [true, false] {
        let temp = TempDir::new().unwrap();
        let go = temp.path().join("go");
        let command = format!(
            "echo ready; until [ -e '{}' ]; do sleep 0.05; done; {}; printf DONE; {}; sleep 600",
            go.display(),
            endless(128),
            endless(2),
        );
        let daemon = daemon(&temp, &service("s", no_pty, &command));
        let socket = daemon.socket_path();

        await_log_lines(socket, None, "s", "ready", 1, PATIENCE);
        let pid = LockHolder::read(socket).unwrap().pid;
        let before = resident_bytes(pid);
        std::fs::write(&go, "").unwrap();

        let piece = await_log_lines(socket, None, "s", "DONE", 1, PATIENCE).remove(0);
        let grown = resident_bytes(pid).saturating_sub(before);

        assert!(piece.content.len() <= LIMIT, "{}", piece.content.len());
        assert!(
            serde_json::to_string(&piece)
                .unwrap()
                .contains(r#""continued":true"#),
            "no_pty = {no_pty}: a piece is not marked"
        );
        assert!(
            grown < 6 << 20,
            "no_pty = {no_pty}: {} KiB more",
            grown >> 10
        );
    }
}

/// Catches a PTY reader that ends at a byte that is not UTF-8, after which nothing is logged.
#[test]
fn a_pty_service_that_prints_a_byte_that_is_not_utf8_keeps_its_later_lines() {
    let temp = TempDir::new().unwrap();
    let command = r"printf 'before\n\377\nafter\n'; sleep 600";
    let daemon = daemon(&temp, &service("s", false, command));

    await_log_lines(daemon.socket_path(), None, "s", "after", 1, PATIENCE);

    let printed: Vec<String> = lines(daemon.socket_path(), "s")
        .into_iter()
        .map(|line| line.content)
        .collect();
    let printed: Vec<&str> = printed.iter().map(String::as_str).collect();
    assert!(
        printed.ends_with(&["before", "\u{fffd}", "after"]),
        "{printed:?}"
    );
}

/// Catches pieces printed as lines of their own, which breaks a long JSON value, and a newline that
/// the command did not print.
#[test]
fn run_tasks_prints_a_long_line_as_the_command_printed_it() {
    let temp = TempDir::new().unwrap();
    let digits: String = (0..40_000).map(|n| format!("{n:05}")).collect();
    std::fs::write(temp.path().join("long.txt"), format!("{digits}\nshort\n")).unwrap();
    std::fs::write(temp.path().join("open.txt"), &digits).unwrap();
    std::fs::write(
        temp.path().join("zaz.toml"),
        r#"
[[group]]
name = "g"
patterns = ["*.never"]
[[group.task]]
name = "t"
command = "cat long.txt"

[[group]]
name = "h"
patterns = ["*.never"]
depends_on = ["g"]
[[group.task]]
name = "u"
command = "cat open.txt"
"#,
    )
    .unwrap();

    let output = run_bounded(zaz_command().current_dir(temp.path()).arg("run-tasks"));

    assert!(output.status.success(), "{}", stderr_string(&output));
    let text = String::from_utf8(output.stdout).unwrap();
    // The rest are events that zaz logs. None comes while a line is open here, since the lines are
    // printed at once.
    let printed: String = text
        .split_inclusive('\n')
        .filter(|line| line.starts_with("[t]") || line.starts_with("[u]"))
        .collect();
    assert!(
        printed == format!("[t] {digits}\n[t] short\n[u] {digits}\n"),
        "{} bytes in {} lines",
        printed.len(),
        printed.lines().count()
    );
}

/// Catches an event that zaz logs joined to a line that is still open. The end of the task `other` is
/// one. The test lets each command go on once it has seen what has to come before, or after 10
/// seconds.
#[test]
fn an_event_logged_while_a_line_is_open_starts_on_a_line_of_its_own() {
    let temp = TempDir::new().unwrap();
    std::fs::write(
        temp.path().join("zaz.toml"),
        r#"
[[group]]
name = "g"
patterns = ["*.never"]
[[group.task]]
name = "long"
command = "printf '%070000d' 7; n=0; until [ -e long.go ] || [ $((n += 1)) -gt 200 ]; do sleep 0.05; done; printf '%070000d' 8"
[[group.task]]
name = "other"
command = "n=0; until [ -e other.go ] || [ $((n += 1)) -gt 200 ]; do sleep 0.05; done"
"#,
    )
    .unwrap();

    let mut zaz = zaz_command()
        .current_dir(temp.path())
        .arg("run-tasks")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = zaz.stdout.take().unwrap();
    let mut printed = Vec::new();
    let mut read_until = |wanted: &str| {
        let mut chunk = [0; 8192];
        loop {
            let read = stdout.read(&mut chunk).unwrap();
            printed.extend_from_slice(&chunk[..read]);

            let text = String::from_utf8(printed.clone()).unwrap();
            if read == 0 || text.contains(wanted) {
                return text;
            }
        }
    };

    let first = format!("[long] {}", "0".repeat(LIMIT));
    assert!(
        read_until(&first).ends_with(&first),
        "the first piece is late"
    );
    std::fs::write(temp.path().join("other.go"), "").unwrap();
    read_until("task execution completed");
    std::fs::write(temp.path().join("long.go"), "").unwrap();
    let text = read_until("no such text, so to the end");
    assert!(zaz.wait().unwrap().success());

    let lines: Vec<&str> = text.lines().collect();
    let long: Vec<&str> = lines
        .iter()
        .filter_map(|line| line.strip_prefix("[long] "))
        .collect();
    assert_eq!(long.len(), 2);
    assert!(long.concat() == format!("{zeros}7{zeros}8", zeros = "0".repeat(69_999)));
}
