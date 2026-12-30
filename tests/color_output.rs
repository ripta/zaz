//! Color in the text output of `zaz`, decided for each stream on its own.
//!
//! A stream carries color codes only when it is a terminal, `NO_COLOR` is unset or empty, and
//! `TERM` is not `dumb`. The terminal cases run `zaz` on a real pty.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use tempfile::TempDir;

mod support;

use support::{stderr_string, stdout_string, test_state_home, zaz_bin, zaz_command};

const ESC: char = '\x1b';

/// One outcome of `zaz check`, with text that only uncolored output holds in one piece.
struct Outcome {
    name: &'static str,
    config: &'static str,
    env_file: Option<&'static str>,
    exit_code: i32,
    stdout: &'static [&'static str],
    stderr: &'static [&'static str],
}

const VALID: Outcome = Outcome {
    name: "valid",
    config: "[[group]]\nname = \"app\"\n\n[[group.task]]\ncommand = \"true\"\n",
    env_file: None,
    exit_code: 0,
    stdout: &["zaz.toml: OK"],
    stderr: &[],
};

const ENV_FILE_ERROR: Outcome = Outcome {
    name: "env_file error",
    config: "[[group]]\nname = \"app\"\nenv_file = \".env\"\n\n\
             [[group.task]]\ncommand = \"true\"\n",
    env_file: Some("TOKEN=two words\n"),
    exit_code: 1,
    stdout: &[],
    stderr: &[
        "zaz.toml: error: ",
        "hint: ",
        "Found 1 error in ",
        "Error: configuration validation failed",
    ],
};

/// The misspelled key gives the error both a span and a hint.
const VALIDATION_ERROR: Outcome = Outcome {
    name: "validation error",
    config: "[[group]]\nname = \"app\"\nenv_flie = \".env\"\n\n\
             [[group.task]]\ncommand = \"true\"\n",
    env_file: None,
    exit_code: 1,
    stdout: &[],
    stderr: &[
        "zaz.toml:3:1: error: ",
        "hint: ",
        "Found 1 error in ",
        "Error: configuration validation failed",
    ],
};

const PARSE_ERROR: Outcome = Outcome {
    name: "parse error",
    config: "[[group]\n",
    env_file: None,
    exit_code: 1,
    stdout: &[],
    stderr: &[
        "zaz.toml: error: ",
        "Found 1 error in ",
        "Error: configuration parse failed",
    ],
};

const OUTCOMES: [&Outcome; 4] = [&VALID, &ENV_FILE_ERROR, &VALIDATION_ERROR, &PARSE_ERROR];

struct Project {
    _temp: TempDir,
    dir: PathBuf,
}

fn project(outcome: &Outcome) -> Project {
    let temp = TempDir::new().unwrap();
    let dir = temp.path().canonicalize().unwrap();

    std::fs::write(dir.join("zaz.toml"), outcome.config).unwrap();
    if let Some(env_file) = outcome.env_file {
        std::fs::write(dir.join(".env"), env_file).unwrap();
    }

    Project { _temp: temp, dir }
}

fn assert_plain(context: &str, output: &str, expected: &[&str]) {
    assert!(
        !output.contains(ESC),
        "{context}: color codes in {output:?}"
    );

    for text in expected {
        assert!(
            output.contains(text),
            "{context}: {text:?} is missing from {output:?}"
        );
    }
}

struct PtyRun {
    exit_code: i32,
    output: String,
}

/// Run `zaz` with `args` on a new pty, through a shell that applies `redirect` to it.
fn run_on_pty(project: &Project, no_color: Option<&str>, args: &[&str], redirect: &str) -> PtyRun {
    run_on_pty_of(Some("xterm"), project, no_color, args, redirect)
}

/// [`run_on_pty`], with `TERM` set to `term`.
fn run_on_pty_of(
    term: Option<&str>,
    project: &Project,
    no_color: Option<&str>,
    args: &[&str],
    redirect: &str,
) -> PtyRun {
    const EXIT_MARK: &str = "zaz-exit=";

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 40,
            cols: 200,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("failed to open pty");

    // macOS can drop what a pty holds once its last writer is gone, so the reader starts before the
    // child does, and the slave stays open until the child has exited.
    let mut reader = pair.master.try_clone_reader().unwrap();
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 || sender.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let mut cmd = CommandBuilder::new("sh");
    cmd.arg("-c");
    cmd.arg(format!(
        "\"$0\" \"$@\" {redirect}; printf '{EXIT_MARK}%s\\n' \"$?\""
    ));
    cmd.arg(zaz_bin());
    cmd.args(args);
    cmd.cwd(&project.dir);
    match term {
        Some(term) => cmd.env("TERM", term),
        None => cmd.env_remove("TERM"),
    }
    cmd.env("XDG_STATE_HOME", test_state_home());
    cmd.env("XDG_CONFIG_HOME", project.dir.join("config"));
    match no_color {
        Some(value) => cmd.env("NO_COLOR", value),
        None => cmd.env_remove("NO_COLOR"),
    }

    let mut child = pair.slave.spawn_command(cmd).expect("failed to spawn sh");

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut bytes = Vec::new();
    let (output, exit_code) = loop {
        let text = String::from_utf8_lossy(&bytes);
        if let Some((output, rest)) = text.split_once(EXIT_MARK) {
            if let Some((code, _)) = rest.split_once('\n') {
                break (output.to_string(), code.trim().parse().unwrap());
            }
        }

        match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(chunk) => bytes.extend(chunk),
            Err(e) => {
                child.kill().ok();
                panic!("zaz {args:?} never finished on the pty ({e}): {text:?}");
            }
        }
    };

    child.wait().unwrap();
    drop(pair.slave);

    PtyRun { exit_code, output }
}

#[test]
fn check_writes_no_color_to_a_pipe() {
    for outcome in OUTCOMES {
        let project = project(outcome);

        let output = zaz_command()
            .current_dir(&project.dir)
            .env_remove("NO_COLOR")
            .args(["check", "zaz.toml"])
            .output()
            .unwrap();

        assert_eq!(
            output.status.code(),
            Some(outcome.exit_code),
            "{}",
            outcome.name
        );
        assert_plain(outcome.name, &stdout_string(&output), outcome.stdout);
        assert_plain(outcome.name, &stderr_string(&output), outcome.stderr);
    }
}

#[test]
fn check_on_a_terminal_honors_no_color() {
    for outcome in OUTCOMES {
        let project = project(outcome);
        let args = ["check", "zaz.toml"];

        let colored = run_on_pty(&project, None, &args, "");
        assert_eq!(colored.exit_code, outcome.exit_code, "{}", outcome.name);
        assert!(
            colored.output.contains(ESC),
            "{}: no color on a terminal: {:?}",
            outcome.name,
            colored.output
        );

        let plain = run_on_pty(&project, Some("1"), &args, "");
        assert_eq!(plain.exit_code, outcome.exit_code, "{}", outcome.name);
        assert_plain(outcome.name, &plain.output, outcome.stdout);
        assert_plain(outcome.name, &plain.output, outcome.stderr);
    }
}

#[test]
fn check_writes_no_color_to_a_file_while_the_other_stream_is_a_terminal() {
    for outcome in OUTCOMES {
        let project = project(outcome);
        let args = ["check", "zaz.toml"];

        for (redirect, expected) in [
            ("1>stream.txt", outcome.stdout),
            ("2>stream.txt", outcome.stderr),
        ] {
            let context = format!("{} {redirect}", outcome.name);

            let run = run_on_pty(&project, None, &args, redirect);
            assert_eq!(run.exit_code, outcome.exit_code, "{context}");

            let file = std::fs::read_to_string(project.dir.join("stream.txt")).unwrap();
            assert_plain(&context, &file, expected);
        }
    }
}

#[test]
fn status_with_no_daemon_on_a_terminal_honors_no_color() {
    let project = project(&VALID);
    let args = ["--config", "zaz.toml", "--socket", "daemon.sock", "status"];

    let colored = run_on_pty(&project, None, &args, "");
    assert_eq!(colored.exit_code, 3, "{:?}", colored.output);
    assert!(
        colored.output.contains(ESC),
        "no color on a terminal: {:?}",
        colored.output
    );

    let plain = run_on_pty(&project, Some("1"), &args, "");
    assert_eq!(plain.exit_code, 3, "{:?}", plain.output);
    assert_plain("status", &plain.output, &["hint: "]);
}

/// Catches a command that decides on color without asking what the terminal can show. `run-tasks`
/// logs to the console, which has its own setup.
#[test]
fn a_dumb_terminal_gets_no_color() {
    let project = project(&VALID);

    for (args, expected) in [
        (&["check", "zaz.toml"][..], "zaz.toml: OK"),
        (&["--socket", "daemon.sock", "status"], "hint: "),
        (&["--socket", "daemon.sock", "reload"], "hint: "),
        (&["run-tasks"], "INFO"),
    ] {
        let dumb = run_on_pty_of(Some("dumb"), &project, None, args, "");
        assert_plain(&format!("{args:?}"), &dumb.output, &[expected]);

        let unset = run_on_pty_of(None, &project, None, args, "");
        assert!(
            unset.output.contains(ESC),
            "{args:?}: no color with TERM unset: {:?}",
            unset.output
        );
    }
}

/// Catches color codes in the log that an MCP client keeps of the server's stderr. The server logs
/// in color only once a client has connected, so each run has to send a request.
#[test]
fn mcp_writes_no_color_to_a_piped_stderr() {
    const INITIALIZE: &str = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","#,
        r#""capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#,
        "\n"
    );

    for log_file in [&[][..], &["--log-file", "mcp.log"]] {
        let project = project(&VALID);

        let mut server = zaz_command()
            .current_dir(&project.dir)
            .env_remove("NO_COLOR")
            .args(["--config", "zaz.toml", "--socket", "daemon.sock"])
            .args(log_file)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        server
            .stdin
            .take()
            .unwrap()
            .write_all(INITIALIZE.as_bytes())
            .unwrap();
        let output = server.wait_with_output().unwrap();

        assert_plain(&format!("{log_file:?}"), &stderr_string(&output), &["INFO"]);
    }
}
