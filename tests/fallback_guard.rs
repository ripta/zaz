//! What every client of the real binary says about a `/tmp` fallback it will not use.
//!
//! Each test puts a fallback of its own under `ZAZ_TEST_TMP_DIR`, which only a debug build reads.
//! The user's real directory is never touched. A release build would ignore the variable and use
//! that directory, so these tests are left out of one.
#![cfg(debug_assertions)]

mod support;

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use support::{own_uid, reap_daemons, run_bounded, stderr_string, stdout_string, zaz_command};
use tempfile::TempDir;

const REFUSED: &str = "can be written by other users";

const CONFIG: &str =
    "[[group]]\nname = \"g\"\npatterns = []\n\n[[group.daemon]]\nname = \"d\"\ncommand = \"sleep 600\"\n";

/// The fallback's name, which comes from the uid the test runs as.
fn fallback_name() -> String {
    format!("zaz-{}", own_uid())
}

/// A project, a `HOME`, and a fallback of this test's own.
struct Fixture {
    temp: TempDir,
    fallback: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = TempDir::new().unwrap();
        // Socket paths are short of room, so the other names are short too.
        let fallback = temp.path().join(fallback_name());

        std::fs::create_dir(&fallback).unwrap();
        for dir in ["p", "h"] {
            std::fs::create_dir(temp.path().join(dir)).unwrap();
        }
        std::fs::write(temp.path().join("p/zaz.toml"), CONFIG).unwrap();

        let fixture = Self { temp, fallback };
        fixture.set_mode(0o700);
        fixture
    }

    fn set_mode(&self, mode: u32) {
        std::fs::set_permissions(&self.fallback, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn path(&self, name: &str) -> PathBuf {
        self.temp.path().join(name)
    }

    /// A `zaz` command in the project, with no `HOME` unless the caller sets one.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = zaz_command();
        command
            .args(args)
            .current_dir(self.path("p"))
            .env_remove("HOME")
            .env_remove("XDG_STATE_HOME")
            .env("XDG_CONFIG_HOME", self.path("cfg"))
            .env("ZAZ_TEST_TMP_DIR", self.temp.path())
            .stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        run_bounded(&mut self.command(args))
    }

    fn run_with_home(&self, args: &[&str]) -> Output {
        run_bounded(self.command(args).env("HOME", self.path("h")))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        reap_daemons(self.temp.path());
    }
}

/// The refusal as an error: exit 1, the directory and what to do, and no word of a daemon that is
/// not running.
fn assert_refused(what: &str, output: &Output, dir: &Path) {
    let stdout = stdout_string(output);
    let stderr = stderr_string(output);
    let context = format!("{what}: stdout={stdout} stderr={stderr}");

    assert_eq!(output.status.code(), Some(1), "{context}");
    assert!(stderr.contains(&dir.display().to_string()), "{context}");
    assert!(stderr.contains(REFUSED), "{context}");
    assert!(stderr.contains("Remove it, or set HOME"), "{context}");
    assert!(!stdout.contains("no daemon running"), "{context}");
}

const COMMANDS: &[&[&str]] = &[
    &["status"],
    &["show-env"],
    &["env"],
    &["restart"],
    &["restart-group", "--all"],
    &["restart-process", "g", "p"],
    &["reload"],
    &["stop"],
    &["start"],
    &["run-daemon"],
    &["daemon"],
    &["mcp", "--autostart"],
    &[],
];

#[test]
fn every_command_names_a_refused_fallback_and_exits_1() {
    let fixture = Fixture::new();
    fixture.set_mode(0o777);

    for args in COMMANDS {
        let output = fixture.run(args);
        assert_refused(&format!("{args:?}"), &output, &fixture.fallback);
    }
}

/// With a `HOME`, no log file goes to the fallback, so each command gets as far as its connect.
#[test]
fn every_command_refuses_a_socket_path_into_a_refused_fallback() {
    let fixture = Fixture::new();
    fixture.set_mode(0o777);
    let socket = fixture.fallback.join("x.sock");
    let socket = socket.to_str().unwrap();

    for args in COMMANDS {
        let mut with_socket = vec!["--socket", socket];
        with_socket.extend_from_slice(args);

        let output = fixture.run_with_home(&with_socket);
        assert_refused(&format!("{args:?}"), &output, &fixture.fallback);
    }
}

#[test]
fn a_socket_path_is_refused_however_it_is_spelled() {
    let fixture = Fixture::new();
    fixture.set_mode(0o777);
    std::os::unix::fs::symlink(fixture.temp.path(), fixture.path("alias")).unwrap();
    std::os::unix::fs::symlink(&fixture.fallback, fixture.path("shortcut")).unwrap();

    let name = fallback_name();
    for socket in [
        fixture.path("alias").join(&name).join("x.sock"),
        fixture.path("shortcut/x.sock"),
        fixture.path("p/..").join(&name).join("x.sock"),
        Path::new("..").join(&name).join("x.sock"),
    ] {
        let output = fixture.run_with_home(&["--socket", socket.to_str().unwrap(), "status"]);
        assert_refused(&socket.display().to_string(), &output, &fixture.fallback);
    }

    // A bare name has no parent to compare. It is in the fallback when that is where the command
    // runs.
    let output = run_bounded(
        fixture
            .command(&["--socket", "x.sock", "status"])
            .current_dir(&fixture.fallback)
            .env("HOME", fixture.path("h")),
    );
    assert_refused("x.sock", &output, &fixture.fallback);
}

#[test]
fn a_log_file_in_a_refused_fallback_is_not_written() {
    let fixture = Fixture::new();
    fixture.set_mode(0o777);
    std::os::unix::fs::symlink(fixture.temp.path(), fixture.path("alias")).unwrap();
    let log = fixture.path("alias").join(fallback_name()).join("x.log");

    let output = fixture.run_with_home(&["--log-file", log.to_str().unwrap(), "status"]);

    assert_refused("--log-file", &output, &fixture.fallback);
    assert!(!fixture.fallback.join("x.log").exists());
}

/// A group member may have left anything in it, so it is refused and not tightened.
#[test]
fn a_group_writable_fallback_of_the_users_own_is_refused() {
    let fixture = Fixture::new();
    fixture.set_mode(0o775);

    let output = fixture.run(&["status"]);

    assert_refused("0775", &output, &fixture.fallback);
    let mode = std::fs::metadata(&fixture.fallback).unwrap().permissions();
    assert_eq!(mode.mode() & 0o777, 0o775);
}

/// Catches a fallback named from `USER`. A daemon and a client that disagree about it would then
/// look in different directories.
#[test]
fn a_daemon_and_its_clients_meet_whatever_user_says() {
    let fixture = Fixture::new();
    let command = |args: &[&str], user: Option<&str>| {
        let mut command = fixture.command(args);
        match user {
            Some(user) => command.env("USER", user),
            None => command.env_remove("USER"),
        };
        run_bounded(&mut command)
    };

    let started = command(&["start"], Some("a"));
    assert!(started.status.success(), "{}", stderr_string(&started));

    for user in [Some("b"), None] {
        let status = command(&["status"], user);
        let shown = stdout_string(&status) + &stderr_string(&status);

        assert_eq!(status.status.code(), Some(0), "USER={user:?}: {shown}");
    }

    let sockets = std::fs::read_dir(&fixture.fallback)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "sock"))
        .count();
    assert_eq!(sockets, 1);

    let stopped = command(&["stop"], Some("b"));
    assert!(stopped.status.success(), "{}", stderr_string(&stopped));
}

#[test]
fn a_symlinked_fallback_is_refused_through_either_spelling() {
    let fixture = Fixture::new();
    std::fs::remove_dir(&fixture.fallback).unwrap();
    std::fs::create_dir(fixture.path("target")).unwrap();
    std::os::unix::fs::symlink(fixture.path("target"), &fixture.fallback).unwrap();
    std::os::unix::fs::symlink(fixture.temp.path(), fixture.path("alias")).unwrap();

    for socket in [
        fixture.fallback.join("x.sock"),
        fixture.path("alias").join(fallback_name()).join("x.sock"),
    ] {
        let output = fixture.run_with_home(&["--socket", socket.to_str().unwrap(), "status"]);
        let stderr = stderr_string(&output);

        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains("is not a directory"), "{stderr}");
    }
}

#[test]
fn a_missing_socket_is_still_no_daemon() {
    let fixture = Fixture::new();

    // With the fallback there, then with none made yet.
    for made in [true, false] {
        if !made {
            std::fs::remove_dir(&fixture.fallback).unwrap();
        }
        let socket = fixture.fallback.join("x.sock");
        let socket = socket.to_str().unwrap();

        for (command, code) in [
            (&["status"][..], 3),
            (&["stop"], 0),
            (&["restart-group", "--all"], 1),
        ] {
            let mut args = vec!["--socket", socket];
            args.extend_from_slice(command);
            let output = fixture.run_with_home(&args);
            let text = stdout_string(&output) + &stderr_string(&output);

            assert_eq!(output.status.code(), Some(code), "{command:?}: {text}");
            assert!(text.contains("no daemon running"), "{command:?}: {text}");
        }
    }
}

#[test]
fn an_mcp_tool_names_a_refused_fallback() {
    let fixture = Fixture::new();
    fixture.set_mode(0o777);

    let mut child = fixture
        .command(&["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let requests = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"zaz_status","arguments":{}}}"#,
        "\n",
    );
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(requests.as_bytes()).unwrap();

    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let reply = std::iter::from_fn(|| {
        let mut line = String::new();
        (std::io::BufRead::read_line(&mut stdout, &mut line).unwrap() > 0).then_some(line)
    })
    .find(|line| line.contains(r#""id":2"#))
    .expect("a reply to the tool call");

    drop(stdin);
    child.wait().unwrap();

    assert!(reply.contains(REFUSED), "{reply}");
    assert!(reply.contains("Remove it, or set HOME"), "{reply}");
    assert!(!reply.contains("not running"), "{reply}");
    assert!(!reply.contains("failed to bind"), "{reply}");
}

/// A launch that is refused only after its daemon was spawned. The stand-in for the daemon opens
/// the fallback to others, so the first probe after it is the one refused.
#[test]
fn a_launch_refused_while_it_waits_for_the_first_reply_exits_1() {
    let fixture = Fixture::new();
    let daemon = fixture.path("daemon.sh");
    // The stand-in ends by itself once the fixture is gone, so a launcher that fails to kill it
    // leaves nothing behind.
    let script = format!(
        "#!/bin/sh\nchmod 777 \"$ZAZ_TEST_TMP_DIR/{}\"\n\
         while [ -d \"$ZAZ_TEST_TMP_DIR\" ]; do sleep 1; done\n",
        fallback_name()
    );
    std::fs::write(&daemon, script).unwrap();
    std::fs::set_permissions(&daemon, std::fs::Permissions::from_mode(0o755)).unwrap();
    let socket = fixture.fallback.join("x.sock");
    let socket = socket.to_str().unwrap();

    for args in [&["mcp", "--autostart"][..], &[]] {
        fixture.set_mode(0o700);

        let output = run_bounded(
            fixture
                .command(&["--socket", socket])
                .args(args)
                .env("HOME", fixture.path("h"))
                .env("CARGO_BIN_EXE_zaz", &daemon),
        );

        assert_refused(&format!("{args:?}"), &output, &fixture.fallback);
    }
}

/// The log directory is made before anything connects, so its failure is the launch's error.
#[test]
fn a_fallback_that_cannot_be_made_is_not_worded_as_a_bind() {
    let fixture = Fixture::new();

    let output = run_bounded(
        fixture
            .command(&["start"])
            .env("ZAZ_TEST_TMP_DIR", fixture.path("missing")),
    );
    let stderr = stderr_string(&output);

    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("failed to use the directory"), "{stderr}");
    assert!(!stderr.contains("bind"), "{stderr}");
}

/// Two configs under one workspace socket outside the fallback. With no `HOME`, the members'
/// sockets are in it.
struct Workspace {
    fixture: Fixture,
    socket: PathBuf,
}

impl Workspace {
    fn new() -> Self {
        let fixture = Fixture::new();

        for member in ["a", "b"] {
            std::fs::create_dir(fixture.path(member)).unwrap();
            std::fs::write(fixture.path(member).join("zaz.toml"), CONFIG).unwrap();
        }
        std::fs::create_dir(fixture.path("p/.zaz")).unwrap();
        let socket = fixture.path("p/.zaz/daemon.sock");

        Self { fixture, socket }
    }

    fn run(&self, command: &str) -> Output {
        let socket = self.socket.to_str().unwrap();

        self.fixture.run(&["--socket", socket, command])
    }

    /// `zaz start` for both members. `--log-file` keeps the launcher's own logs out of the
    /// fallback, so the launch gets as far as its members.
    fn start(&self) -> Output {
        let a = self.fixture.path("a/zaz.toml");
        let b = self.fixture.path("b/zaz.toml");
        let log = self.fixture.path("ws.log");

        self.fixture.run(&[
            "-c",
            a.to_str().unwrap(),
            "-c",
            b.to_str().unwrap(),
            "--socket",
            self.socket.to_str().unwrap(),
            "--log-file",
            log.to_str().unwrap(),
            "start",
        ])
    }

    /// The pid each member daemon wrote into its lock file.
    fn member_pids(&self) -> Vec<String> {
        let mut pids: Vec<String> = std::fs::read_dir(&self.fixture.fallback)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "lock"))
            .map(|path| std::fs::read_to_string(path).unwrap())
            .collect();
        pids.sort();
        pids
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        // The members are reached through the fallback, so it has to be usable to stop them.
        self.fixture.set_mode(0o700);
        self.run("stop");
    }
}

fn is_alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// A supervisor that reads a refusal as no daemon starts members over it, and each one then dies
/// of the same refusal.
#[test]
fn a_workspace_start_names_a_refused_fallback_and_spawns_no_member() {
    let workspace = Workspace::new();
    workspace.fixture.set_mode(0o777);

    let output = workspace.start();
    let stderr = stderr_string(&output);

    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains(REFUSED), "{stderr}");
    assert!(!stderr.contains("exited before becoming ready"), "{stderr}");
}

/// A refusal says nothing about whether a member runs. Reading it as down kills the handle of a
/// healthy daemon.
#[test]
fn a_workspace_reload_keeps_members_it_is_refused_from() {
    let workspace = Workspace::new();
    let started = workspace.start();
    assert!(started.status.success(), "{}", stderr_string(&started));
    let pids = workspace.member_pids();
    assert_eq!(pids.len(), 2);

    workspace.fixture.set_mode(0o777);
    let reload = workspace.run("reload");
    let stderr = stderr_string(&reload);
    let status = workspace.run("status");
    let shown = stdout_string(&status);

    for pid in &pids {
        assert!(is_alive(pid), "member {pid} was killed: {stderr}");
    }
    assert_eq!(reload.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains(REFUSED), "{stderr}");
    assert!(!stderr.contains("unreachable"), "{stderr}");
    assert!(shown.contains(REFUSED), "{shown}");
    assert_eq!(shown.matches("[fallback_refused]").count(), 2, "{shown}");

    workspace.fixture.set_mode(0o700);
    let reload = workspace.run("reload");
    assert!(reload.status.success(), "{}", stderr_string(&reload));
    assert_eq!(workspace.member_pids(), pids);
}
