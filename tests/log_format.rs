//! `[settings] log_format`, read back from the streams a real `zaz` writes.

mod support;

use serde_json::Value;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use support::zaz_command;

fn project(log_format: &str, group: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let config = format!("[settings]\nlog_format = \"{log_format}\"\n\n{group}");
    std::fs::write(dir.path().join("zaz.toml"), config).unwrap();

    dir
}

fn zaz(dir: &Path, args: &[&str]) -> Command {
    let mut command = zaz_command();
    command
        .args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .stdin(Stdio::null());

    command
}

fn json_lines(text: &str) -> Vec<Value> {
    text.lines()
        .map(|line| {
            serde_json::from_str(line).unwrap_or_else(|e| panic!("not a JSON line: {line:?}: {e}"))
        })
        .collect()
}

const TASKS: &str = r#"
[[group]]
name = "g"
patterns = ["*.txt"]
[[group.task]]
name = "say"
command = "echo 'a \"quoted\" line'; echo oops >&2"
[[group.task]]
name = "bad"
command = "echo hidden; exit 3"
silence = "all"
"#;

/// Catches a console where zaz's own lines are JSON and process output, or the block of a failed
/// task's silenced lines, is not. One such line breaks a log shipper's parser.
#[test]
fn every_console_line_of_zaz_task_is_json() {
    let dir = project("json", TASKS);
    let output = zaz(dir.path(), &["task"]).output().unwrap();
    let lines = json_lines(&String::from_utf8(output.stdout).unwrap());

    for line in &lines {
        assert!(line["timestamp"].is_string(), "{line}");
        assert!(line["pid"].is_u64(), "{line}");
        assert!(line["message"].is_string(), "{line}");
    }

    let of = |message: &str| {
        lines
            .iter()
            .find(|line| line["message"] == message)
            .unwrap_or_else(|| panic!("no line {message:?} in {lines:#?}"))
    };

    let out = of("a \"quoted\" line");
    assert_eq!(out["source"], "process");
    assert_eq!(out["group"], "g");
    assert_eq!(out["process"], "say");
    assert_eq!(out["stream"], "stdout");
    assert_eq!(of("oops")["stream"], "stderr");
    assert_eq!(of("hidden")["process"], "bad");

    let own = of("running task commands");
    assert_eq!(own["source"], "zaz");
    assert_eq!(own["level"], "INFO");
    assert!(own["fields"]["config"].is_string(), "{own}");
}

/// The log file and the console of a daemon carry the same format, from the first line on.
#[test]
fn a_daemon_writes_json_to_its_console_and_its_log_file() {
    let dir = project(
        "json",
        "[[group]]\nname = \"g\"\npatterns = [\"*.txt\"]\n[[group.task]]\nname = \"t\"\ncommand = \"echo hi\"\n",
    );
    let console = dir.path().join("console.log");
    let file = dir.path().join("file.log");

    let mut daemon = zaz(
        dir.path(),
        &["--socket", "z.sock", "--log-file", "file.log", "daemon"],
    )
    .stdout(std::fs::File::create(&console).unwrap())
    .spawn()
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    while !std::fs::read_to_string(&console)
        .unwrap()
        .contains("\"message\":\"hi\"")
    {
        if Instant::now() > deadline {
            let _ = daemon.kill();
            panic!("no output:\n{}", std::fs::read_to_string(&console).unwrap());
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    let stopped = Command::new("kill")
        .arg(daemon.id().to_string())
        .status()
        .unwrap();
    assert!(stopped.success());
    assert!(daemon.wait().unwrap().success());

    for path in [&console, &file] {
        let lines = json_lines(&std::fs::read_to_string(path).unwrap());
        assert_eq!(lines[0]["message"], "starting daemon", "{}", path.display());
        assert_eq!(lines.last().unwrap()["message"], "shutdown complete");
    }
}

/// `plain` keeps the message and drops the `key=value` fields after it.
#[test]
fn plain_lines_carry_no_fields() {
    let dir = project("plain", TASKS);
    let output = zaz(dir.path(), &["task"]).output().unwrap();
    let text = String::from_utf8(output.stdout).unwrap();

    let line = text
        .lines()
        .find(|line| line.contains("running task commands"))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(line.ends_with("INFO running task commands"), "{line}");
    assert!(text.contains("[say] a \"quoted\" line\n"), "{text}");
}
