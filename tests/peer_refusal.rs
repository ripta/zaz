//! What every client of the real binary says about a socket it will not use, because of who serves
//! it, because the system denies the connect, or because its server is too busy.
//!
//! A test cannot run a process as another user. A debug build instead reads
//! `ZAZ_TEST_FOREIGN_SOCKET`, and treats whoever serves that one path as another user. The
//! variable only ever adds a refusal. A release build ignores it, so these tests are left out of
//! one.
#![cfg(debug_assertions)]

mod support;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use support::{own_uid, reap_daemons, run_bounded, stderr_string, stdout_string, zaz_command};
use tempfile::TempDir;
use zaz_daemon::{ApiResponse, DaemonLock};

const CONFIG: &str =
    "[[group]]\nname = \"g\"\npatterns = []\n\n[[group.daemon]]\nname = \"d\"\ncommand = \"sleep 600\"\n";

/// A project and a `HOME` of this test's own.
struct Fixture {
    /// Canonical, so a path built from it is spelled as zaz spells the sockets it derives.
    root: PathBuf,
    _temp: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let temp = TempDir::new().unwrap();
        let root = temp.path().canonicalize().unwrap();

        for dir in ["p", "h"] {
            std::fs::create_dir(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("p/zaz.toml"), CONFIG).unwrap();

        Self { root, _temp: temp }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = zaz_command();
        command
            .args(args)
            .current_dir(self.path("p"))
            .env("HOME", self.path("h"))
            .env_remove("XDG_STATE_HOME")
            .env("XDG_CONFIG_HOME", self.path("cfg"))
            .stdin(Stdio::null());
        command
    }

    /// Run `args` against `socket`.
    fn run(&self, socket: &Path, args: &[&str]) -> Output {
        run_bounded(&mut self.on_socket(socket, args))
    }

    fn on_socket(&self, socket: &Path, args: &[&str]) -> Command {
        let mut with_socket = vec!["--socket", socket.to_str().unwrap()];
        with_socket.extend_from_slice(args);

        self.command(&with_socket)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        reap_daemons(&self.root);
    }
}

/// A server that is not zaz, on a socket a command might take for a daemon's. It answers every
/// request with an error, so a client that does not refuse it still returns.
struct Listener {
    socket: PathBuf,
    inode: u64,
}

impl Listener {
    fn bind(socket: PathBuf) -> Self {
        let listener = UnixListener::bind(&socket).unwrap();
        let inode = std::fs::metadata(&socket).unwrap().ino();

        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut reply = serde_json::to_string(&ApiResponse::error("not zaz")).unwrap();
                    reply.push('\n');

                    let mut writer = stream.try_clone().unwrap();
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    while reader.read_line(&mut line).is_ok_and(|read| read > 0) {
                        if writer.write_all(reply.as_bytes()).is_err() {
                            break;
                        }
                        line.clear();
                    }
                });
            }
        });

        Self { socket, inode }
    }

    /// The socket file is the one bound here, and still answers.
    fn assert_undisturbed(&self) {
        let found = std::fs::metadata(&self.socket).expect("the socket was removed");
        assert_eq!(found.ino(), self.inode, "the socket was replaced");
        std::os::unix::net::UnixStream::connect(&self.socket).expect("the socket stopped serving");
    }
}

/// Root passes every mode check, so a test that needs one to fail has nothing to show as root.
fn is_root() -> bool {
    let root = own_uid() == 0;
    if root {
        eprintln!("skipped: root is not denied by file modes");
    }
    root
}

/// The refusal as an error: exit 1, the socket, and no word of a daemon that is not running.
fn assert_refused(what: &str, output: &Output, socket: &Path, expected: &[&str]) {
    let stdout = stdout_string(output);
    let stderr = stderr_string(output);
    let context = format!("{what}: stdout={stdout} stderr={stderr}");

    assert_eq!(output.status.code(), Some(1), "{context}");
    assert!(stderr.contains(&socket.display().to_string()), "{context}");
    for text in expected {
        assert!(stderr.contains(text), "missing {text:?}: {context}");
    }
    assert!(!stdout.contains("no daemon running"), "{context}");
}

#[test]
fn every_command_refuses_a_socket_another_user_serves_and_leaves_it() {
    let fixture = Fixture::new();
    let listener = Listener::bind(fixture.path("s.sock"));
    let peer = format!("served by uid {}", own_uid().wrapping_add(1));
    let own = format!("runs as uid {}", own_uid());
    let commands: &[&[&str]] = &[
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

    for args in commands {
        let output = run_bounded(
            fixture
                .on_socket(&listener.socket, args)
                .env("ZAZ_TEST_FOREIGN_SOCKET", &listener.socket),
        );

        assert_refused(
            &format!("{args:?}"),
            &output,
            &listener.socket,
            &[&peer, &own, "Stop that server first, then remove it"],
        );
        listener.assert_undisturbed();
    }
}

/// Listen on `socket` and fill the queue of waiting connections. Nothing accepts them.
async fn serve_with_a_full_queue(
    socket: &Path,
) -> (tokio::net::UnixListener, Vec<tokio::net::UnixStream>) {
    let unbound = tokio::net::UnixSocket::new_stream().unwrap();
    unbound.bind(socket).unwrap();
    let listener = unbound.listen(1).unwrap();
    let mut pending = Vec::new();

    while let Ok(stream) = tokio::net::UnixStream::connect(socket).await {
        pending.push(stream);
        assert!(pending.len() < 100, "the queue never filled");
    }

    (listener, pending)
}

/// A daemon that starts takes a socket path over only from a server that is gone. Catches a start
/// that reads a live server it cannot talk to as a stale socket, which leaves that server running
/// where no client can reach it.
#[tokio::test]
async fn a_daemon_leaves_a_live_server_that_does_not_answer() {
    let fixture = Fixture::new();
    let full = fixture.path("full.sock");
    let _full = serve_with_a_full_queue(&full).await;
    let silent = fixture.path("silent.sock");
    let _silent = UnixListener::bind(&silent).unwrap();
    let datagram = fixture.path("datagram.sock");
    let _datagram = std::os::unix::net::UnixDatagram::bind(&datagram).unwrap();

    let mut replaced = Vec::new();
    for socket in [&full, &silent, &datagram] {
        let inode = std::fs::metadata(socket).unwrap().ino();
        let output = fixture.run(socket, &["run-daemon"]);

        if !std::fs::metadata(socket).is_ok_and(|found| found.ino() == inode) {
            replaced.push(socket.file_name().unwrap().to_owned());
            continue;
        }
        assert_refused("run-daemon", &output, socket, &["pass another path"]);
    }

    assert!(replaced.is_empty(), "taken over: {replaced:?}");
}

/// Catches a start that deletes a file a mistyped `--socket` names.
#[test]
fn a_daemon_leaves_a_file_that_is_not_a_socket() {
    let fixture = Fixture::new();
    let notes = fixture.path("notes.txt");
    std::fs::write(&notes, "keep me").unwrap();

    for command in ["start", "run-daemon"] {
        let output = fixture.run(&notes, &[command]);

        assert!(!output.status.success(), "{command}");
        let kept = std::fs::read_to_string(&notes);
        assert_eq!(kept.ok().as_deref(), Some("keep me"), "{command}");
        if command == "run-daemon" {
            assert_refused(command, &output, &notes, &["is not a socket"]);
        }
    }
}

/// A server with a full backlog is alive, and no command may remove its socket. macOS refuses the
/// connect as it does for a socket nobody listens on, so the two have to be told apart.
#[tokio::test]
async fn every_command_leaves_a_server_too_busy_to_accept() {
    let fixture = Fixture::new();
    let socket = fixture.path("s.sock");
    let _server = serve_with_a_full_queue(&socket).await;
    let inode = std::fs::metadata(&socket).unwrap().ino();
    let commands: &[&[&str]] = &[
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

    for args in commands {
        let output = fixture.run(&socket, args);

        assert_refused(&format!("{args:?}"), &output, &socket, &["too busy"]);
        let found = std::fs::metadata(&socket).expect("the socket was removed");
        assert_eq!(found.ino(), inode, "{args:?}");
    }
}

/// A start that loses the race for the lock exits as already running, even when the winner's queue
/// is full, so its launcher goes on to find the winner. The test holds the winner's lock itself.
#[tokio::test]
async fn a_start_that_meets_a_held_lock_and_a_busy_server_is_already_running() {
    let fixture = Fixture::new();
    let socket = fixture.path("s.sock");
    let _lock = DaemonLock::acquire(&socket).unwrap();
    let _server = serve_with_a_full_queue(&socket).await;
    let config = fixture.path("p/zaz.toml");
    let config = config.to_str().unwrap();

    for args in [&["daemon"][..], &["--config", config, "supervisor"]] {
        let output = fixture.run(&socket, args);

        let stderr = stderr_string(&output);
        assert_eq!(output.status.code(), Some(4), "{args:?}: {stderr}");
        assert!(stderr.contains("already running"), "{args:?}: {stderr}");
    }
}

/// A held lock says a daemon runs, but not that this user can use it. A refusal that will not pass
/// is still what gets said.
#[test]
fn a_held_lock_does_not_hide_a_refusal_that_lasts() {
    let fixture = Fixture::new();
    let listener = Listener::bind(fixture.path("s.sock"));
    let _lock = DaemonLock::acquire(&listener.socket).unwrap();
    let config = fixture.path("p/zaz.toml");
    let config = config.to_str().unwrap();
    let starts = [&["daemon"][..], &["--config", config, "supervisor"]];

    for args in starts {
        let output = run_bounded(
            fixture
                .on_socket(&listener.socket, args)
                .env("ZAZ_TEST_FOREIGN_SOCKET", &listener.socket),
        );

        assert_refused(
            &format!("{args:?}"),
            &output,
            &listener.socket,
            &["served by uid"],
        );
        listener.assert_undisturbed();
    }

    if is_root() {
        return;
    }
    std::fs::set_permissions(&listener.socket, std::fs::Permissions::from_mode(0o000)).unwrap();

    for args in starts {
        let output = fixture.run(&listener.socket, args);

        assert_refused(
            &format!("{args:?}"),
            &output,
            &listener.socket,
            &["denied the connect"],
        );
    }
}

#[test]
fn a_socket_the_system_denies_is_refused() {
    if is_root() {
        return;
    }

    let fixture = Fixture::new();
    let listener = Listener::bind(fixture.path("s.sock"));
    std::fs::set_permissions(&listener.socket, std::fs::Permissions::from_mode(0o000)).unwrap();
    let owner = format!("a socket file uid {} owns", own_uid());

    for args in [
        &["status"][..],
        &["stop"],
        &["restart"],
        &["restart-group", "--all"],
        &["restart-process", "g", "p"],
        &["start"],
        &["run-daemon"],
        &["daemon"],
    ] {
        let output = fixture.run(&listener.socket, args);

        assert_refused(
            &format!("{args:?}"),
            &output,
            &listener.socket,
            &["denied the connect", &owner, "Check its mode"],
        );
        let found = std::fs::metadata(&listener.socket).unwrap();
        assert_eq!(found.ino(), listener.inode, "{args:?}");
    }
}

#[test]
fn a_socket_behind_a_directory_that_cannot_be_searched_is_refused() {
    if is_root() {
        return;
    }

    let fixture = Fixture::new();
    let locked = fixture.path("locked");
    std::fs::create_dir(&locked).unwrap();
    let listener = Listener::bind(locked.join("s.sock"));
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

    let outputs: Vec<_> = ["status", "stop", "start"]
        .into_iter()
        .map(|command| (command, fixture.run(&listener.socket, &[command])))
        .collect();
    // Before any assertion, so the temporary directory can still be removed.
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();

    for (command, output) in &outputs {
        assert_refused(
            command,
            output,
            &listener.socket,
            &["denied the connect", "cannot be searched"],
        );
    }
    listener.assert_undisturbed();
}

/// Another user's daemon leaves a lock file that this user cannot open. Taking the lock then fails
/// before anything connects, and the refusal still has to be what is said.
#[test]
fn a_daemon_that_cannot_open_the_lock_still_names_the_refusal() {
    if is_root() {
        return;
    }

    let fixture = Fixture::new();
    let listener = Listener::bind(fixture.path("s.sock"));
    let lock = fixture.path("s.sock.lock");
    std::fs::write(&lock, "1").unwrap();
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o000)).unwrap();
    let config = fixture.path("p/zaz.toml");
    let config = config.to_str().unwrap();

    for args in [&["daemon"][..], &["--config", config, "supervisor"]] {
        let output = run_bounded(
            fixture
                .on_socket(&listener.socket, args)
                .env("ZAZ_TEST_FOREIGN_SOCKET", &listener.socket),
        );

        assert_refused(
            &format!("{args:?}"),
            &output,
            &listener.socket,
            &["served by uid"],
        );
        listener.assert_undisturbed();
    }
}

#[test]
fn an_mcp_tool_names_a_refused_socket() {
    let fixture = Fixture::new();
    let listener = Listener::bind(fixture.path("s.sock"));

    let mut child = fixture
        .on_socket(&listener.socket, &["mcp"])
        .env("ZAZ_TEST_FOREIGN_SOCKET", &listener.socket)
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

    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let reply = std::iter::from_fn(|| {
        let mut line = String::new();
        (stdout.read_line(&mut line).unwrap() > 0).then_some(line)
    })
    .find(|line| line.contains(r#""id":2"#))
    .expect("a reply to the tool call");

    drop(stdin);
    child.wait().unwrap();

    assert!(reply.contains("served by uid"), "{reply}");
    assert!(!reply.contains("not running"), "{reply}");
}

/// A supervisor that reads the refusal as no daemon would start a member over another user's
/// socket.
#[test]
fn a_workspace_names_a_refused_member_and_starts_nothing_over_it() {
    let fixture = Fixture::new();
    for member in ["a", "b"] {
        std::fs::create_dir(fixture.path(member)).unwrap();
        std::fs::write(fixture.path(member).join("zaz.toml"), CONFIG).unwrap();
    }
    // A socket under `HOME` would be too long a path here.
    for dir in ["a/.zaz", "b/.zaz", "p/.zaz"] {
        std::fs::create_dir(fixture.path(dir)).unwrap();
    }
    let listener = Listener::bind(fixture.path("a/.zaz/daemon.sock"));
    let workspace = fixture.path("p/.zaz/daemon.sock");
    let a = fixture.path("a/zaz.toml");
    let b = fixture.path("b/zaz.toml");

    let run = |args: &[&str]| {
        run_bounded(
            fixture
                .on_socket(&workspace, args)
                .env("ZAZ_TEST_FOREIGN_SOCKET", &listener.socket),
        )
    };
    run(&[
        "-c",
        a.to_str().unwrap(),
        "-c",
        b.to_str().unwrap(),
        "start",
    ]);

    for what in ["at boot", "after a reload"] {
        let status = run(&["status"]);
        let shown = stdout_string(&status);

        assert!(shown.contains("[socket_refused]"), "{what}: {shown}");
        assert!(shown.contains("served by uid"), "{what}: {shown}");
        assert!(shown.contains("b/g"), "{what}: {shown}");
        assert!(
            !fixture.path("a/.zaz/daemon.sock.lock").exists(),
            "{what}: a daemon was started over the refused socket"
        );
        listener.assert_undisturbed();

        let reload = run(&["reload"]);
        assert_eq!(reload.status.code(), Some(1), "{}", stderr_string(&reload));
    }

    let stopped = run(&["stop"]);
    assert!(stopped.status.success(), "{}", stderr_string(&stopped));
}
