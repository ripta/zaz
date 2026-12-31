//! End-to-end coverage for the workspace supervisor working-set core.
//!
//! Each test lays out a workspace root (`<temp>/ws/.zaz/`, no `zaz.toml`) with
//! member projects under it. Members carry their own `.zaz/` directory so their
//! daemon sockets resolve to `<member>/.zaz/daemon.sock` deterministically,
//! independent of `$HOME`. `HOME` is still overridden per test so nothing
//! escapes into the real user state directory.
//!
//! The supervisor is driven through the real `zaz` binary: `zaz start` with 2+
//! `--config` flags launches it, and `zaz stop --socket <ws>` tears it down.

mod support;

use std::cell::RefCell;
use std::ffi::OsStr;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant};
use support::{
    assert_subscribe_requests_are_rejected, await_log_lines, get_logs_by_number_response,
    get_logs_response, run_bounded, send_raw_lines, zaz_command,
};
use tempfile::TempDir;
use zaz_daemon::{socket_path_for_config, ApiResponse, DaemonLock, LockHolder, NumberedForm};

/// A workspace layout under a tempdir: the workspace root holds `.zaz/` but no
/// config; each member is its own project directory with a `.zaz/` and a config.
struct Workspace {
    _temp: TempDir,
    home: PathBuf,
    root: PathBuf,
    ws_socket: PathBuf,
    /// Every socket a daemon might be bound to during the test. Recorded so the
    /// `Drop` teardown can stop each one even when a test panics before its
    /// explicit cleanup runs. Interior mutability keeps the `&self` builder
    /// methods and the `let ws = ...` bindings in each test unchanged.
    sockets: RefCell<Vec<PathBuf>>,
}

impl Workspace {
    fn new() -> Self {
        let temp = TempDir::new().expect("tempdir");
        let home = temp.path().join("home");
        std::fs::create_dir_all(&home).expect("home dir");
        let root = temp.path().join("ws");
        std::fs::create_dir_all(root.join(".zaz")).expect("workspace root .zaz");
        let ws_socket = root.join(".zaz").join("daemon.sock");
        Self {
            _temp: temp,
            home,
            root,
            ws_socket,
            sockets: RefCell::new(Vec::new()),
        }
    }

    /// Create a member project directory with its own `.zaz/` and config, and
    /// return its config path.
    fn member(&self, name: &str, body: &str) -> PathBuf {
        let dir = self.root.join(name);
        std::fs::create_dir_all(dir.join(".zaz")).expect("member .zaz");
        let config = dir.join("zaz.toml");
        std::fs::write(&config, body).expect("write member config");
        self.sockets
            .borrow_mut()
            .push(socket_path_for_config(&config));
        config
    }

    fn member_socket(&self, config: &Path) -> PathBuf {
        socket_path_for_config(config)
    }

    fn run(&self, args: &[&OsStr]) -> Output {
        self.run_in(&self.root, args)
    }

    /// Run `zaz` with `dir` as the working directory, so socket resolution walks
    /// up from a member directory rather than the workspace root.
    fn run_in(&self, dir: &Path, args: &[&OsStr]) -> Output {
        self.command(dir, args).output().expect("run zaz")
    }

    fn command(&self, dir: &Path, args: &[&OsStr]) -> Command {
        let mut command = zaz_command();
        command.args(args).current_dir(dir).env("HOME", &self.home);
        command
    }

    /// Start a single-config daemon for `config` bound at an arbitrary `socket`,
    /// independent of the config's own resolved socket. Used to plant a foreign
    /// daemon at a member's socket path.
    fn start_single_at(&self, config: &Path, socket: &Path) -> Output {
        self.sockets.borrow_mut().push(socket.to_path_buf());
        self.run(&[
            OsStr::new("-c"),
            config.as_os_str(),
            OsStr::new("--socket"),
            socket.as_os_str(),
            OsStr::new("start"),
        ])
    }

    /// `zaz start` with each member config plus an explicit workspace socket.
    fn start_workspace(&self, members: &[&Path]) -> Output {
        let mut args: Vec<&OsStr> = Vec::new();
        for m in members {
            args.push(OsStr::new("-c"));
            args.push(m.as_os_str());
        }
        args.push(OsStr::new("--socket"));
        args.push(self.ws_socket.as_os_str());
        args.push(OsStr::new("start"));
        self.run(&args)
    }

    /// `zaz restart` with the flags of [`Self::start_workspace`].
    fn restart_workspace(&self, members: &[&Path]) -> Output {
        let mut args: Vec<&OsStr> = Vec::new();
        for m in members {
            args.push(OsStr::new("-c"));
            args.push(m.as_os_str());
        }
        args.push(OsStr::new("--socket"));
        args.push(self.ws_socket.as_os_str());
        args.push(OsStr::new("restart"));
        self.run(&args)
    }

    /// `zaz start` for a single member, taking the ordinary single-config path
    /// against the member's own socket.
    fn start_single(&self, config: &Path) -> Output {
        let socket = self.member_socket(config);
        self.run(&[
            OsStr::new("-c"),
            config.as_os_str(),
            OsStr::new("--socket"),
            socket.as_os_str(),
            OsStr::new("start"),
        ])
    }

    fn status(&self, socket: &Path) -> Output {
        self.run(&[
            OsStr::new("--socket"),
            socket.as_os_str(),
            OsStr::new("status"),
        ])
    }

    fn stop(&self, socket: &Path) -> Output {
        self.run(&[
            OsStr::new("--socket"),
            socket.as_os_str(),
            OsStr::new("stop"),
        ])
    }

    fn restart(&self, socket: &Path, target: Option<&str>) -> Output {
        let mut args: Vec<&OsStr> = vec![
            OsStr::new("--socket"),
            socket.as_os_str(),
            OsStr::new("restart-group"),
        ];
        args.push(OsStr::new(target.unwrap_or("--all")));
        self.run(&args)
    }

    fn reload(&self, socket: &Path) -> Output {
        self.run(&[
            OsStr::new("--socket"),
            socket.as_os_str(),
            OsStr::new("reload"),
        ])
    }

    fn status_running(&self, socket: &Path) -> bool {
        let out = self.status(socket);
        out.status.code() == Some(0)
            && String::from_utf8_lossy(&out.stdout).contains("Daemon Status: Running")
    }

    fn wait_running(&self, socket: &Path, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.status_running(socket) {
                return true;
            }
            thread::sleep(Duration::from_millis(50));
        }
        false
    }

    fn wait_socket_gone(&self, socket: &Path, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if !socket.exists() {
                return true;
            }
            thread::sleep(Duration::from_millis(25));
        }
        false
    }
}

impl Drop for Workspace {
    /// Stop every daemon this workspace may have started, so a panicking test
    /// never leaks a detached daemon. Each daemon is spawned via `setsid`, so it
    /// outlives the test process unless it receives an explicit shutdown. The
    /// struct's own drop runs before its fields, so `root` and `home` are still
    /// valid here. The supervisor is stopped first; its shutdown tears down the
    /// members it spawned. Each member socket is then stopped directly, covering
    /// members started outside the supervisor and the case where the supervisor
    /// never bound. Every stop is best-effort and idempotent.
    fn drop(&mut self) {
        let mut sockets = vec![self.ws_socket.clone()];
        sockets.extend(self.sockets.borrow().iter().cloned());

        for socket in sockets {
            let _ = zaz_command()
                .arg("--socket")
                .arg(&socket)
                .arg("stop")
                .current_dir(&self.root)
                .env("HOME", &self.home)
                .output();
        }
    }
}

/// A minimal valid config whose daemon stays alive for the duration of a test.
fn long_running_config() -> &'static str {
    r#"
[[group]]
name = "g"
patterns = []

[[group.daemon]]
name = "d"
command = "sleep 600"
"#
}

/// A group named `web/ui` beside a plain one, so a `/` in a name can be told from the separator of
/// a project.
fn slashed_group_config() -> &'static str {
    r#"
[[group]]
name = "g"
patterns = []
env = { PLAIN_KEY = "x" }

[[group.daemon]]
name = "d"
command = "sleep 600"

[[group]]
name = "web/ui"
patterns = []
env = { SLASHED_KEY = "x" }

[[group.daemon]]
name = "d"
command = "sleep 600"
"#
}

/// A long-running config that pins an explicit `[settings] name` project token.
fn named_config(name: &str) -> String {
    format!(
        r#"
[settings]
name = "{name}"

[[group]]
name = "g"
patterns = []

[[group.daemon]]
name = "d"
command = "sleep 600"
"#
    )
}

/// A config that fails to load because `bogus_field` is an unknown key, so attaching its member
/// must fail.
fn invalid_config() -> &'static str {
    r#"
[[group]]
name = "g"
patterns = []
bogus_field = true
"#
}

/// Best-effort teardown: stopping an already-stopped socket is idempotent.
fn cleanup(ws: &Workspace, sockets: &[&Path]) {
    for socket in sockets {
        let _ = ws.stop(socket);
    }
}

/// The supervisor's pid, as `zaz start` prints it.
fn supervisor_pid(start: &Output) -> String {
    let stdout = String::from_utf8_lossy(&start.stdout);
    let (_, rest) = stdout
        .split_once("(pid ")
        .unwrap_or_else(|| panic!("no supervisor pid in: {stdout}"));

    rest.chars().take_while(char::is_ascii_digit).collect()
}

fn signal(pid: &str, name: &str) {
    let status = Command::new("kill")
        .arg(format!("-{name}"))
        .arg(pid)
        .status()
        .expect("run kill");
    assert!(status.success(), "kill -{name} {pid} failed");
}

/// Start a two-member workspace and return the supervisor's pid with both member sockets.
fn start_two_members(ws: &Workspace) -> (String, PathBuf, PathBuf) {
    let a = ws.member("a", long_running_config());
    let b = ws.member("b", long_running_config());
    let a_sock = ws.member_socket(&a);
    let b_sock = ws.member_socket(&b);

    let start = ws.start_workspace(&[&a, &b]);
    assert!(
        start.status.success(),
        "start failed: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    assert!(ws.wait_running(&a_sock, Duration::from_secs(10)));
    assert!(ws.wait_running(&b_sock, Duration::from_secs(10)));

    (supervisor_pid(&start), a_sock, b_sock)
}

/// A supervisor asked to terminate stops the members it spawned. Catches a supervisor that dies
/// of the signal, which leaves every member daemon running with no owner.
#[test]
fn workspace_supervisor_stops_its_members_on_sigterm() {
    let ws = Workspace::new();
    let (supervisor, a_sock, b_sock) = start_two_members(&ws);

    signal(&supervisor, "TERM");

    assert!(
        ws.wait_socket_gone(&a_sock, Duration::from_secs(10)),
        "member a outlived the supervisor"
    );
    assert!(
        ws.wait_socket_gone(&b_sock, Duration::from_secs(10)),
        "member b outlived the supervisor"
    );
}

/// A supervisor killed outright takes the members it spawned down with it, and leaves a member
/// it adopted alone. Catches a member that cannot tell its supervisor is gone, which then runs
/// on with every service and no owner.
#[test]
fn workspace_members_shut_down_when_the_supervisor_is_killed() {
    let ws = Workspace::new();
    let a = ws.member("a", long_running_config());
    let b = ws.member("b", long_running_config());
    let a_sock = ws.member_socket(&a);
    let b_sock = ws.member_socket(&b);

    // a is pre-started and adopted; b is spawned by the supervisor.
    assert!(ws.start_single(&a).status.success());
    assert!(ws.wait_running(&a_sock, Duration::from_secs(10)));

    let start = ws.start_workspace(&[&a, &b]);
    assert!(start.status.success());
    assert!(ws.wait_running(&b_sock, Duration::from_secs(10)));

    signal(&supervisor_pid(&start), "KILL");

    assert!(
        ws.wait_socket_gone(&b_sock, Duration::from_secs(10)),
        "spawned member b outlived the supervisor"
    );
    assert!(
        ws.status_running(&a_sock),
        "adopted member a should be left running"
    );
}

/// A member config whose service ignores SIGTERM, so only its daemon's escalation stops it.
fn stubborn_service_config(pid_file: &Path) -> String {
    format!(
        r#"
[[group]]
name = "g"
patterns = []

[[group.service]]
name = "stubborn"
command = "trap '' TERM; echo $$ > '{pid}'; while true; do sleep 1; done"
no_pty = true
stop_timeout = "1s"
"#,
        pid = pid_file.display()
    )
}

fn wait_for_pid(path: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);

    loop {
        if let Ok(text) = std::fs::read_to_string(path) {
            if !text.trim().is_empty() {
                return text.trim().to_string();
            }
        }
        assert!(
            Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn is_alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .stderr(std::process::Stdio::null())
        .status()
        .expect("run kill")
        .success()
}

/// Kill a process a failed assertion would otherwise leave running.
struct Reap(String);

impl Drop for Reap {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .args(["-KILL", &self.0])
            .stderr(std::process::Stdio::null())
            .status();
    }
}

fn wait_dead(pid: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;

    while is_alive(pid) {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }

    true
}

/// A workspace stop lets each member finish stopping its own services. Catches a supervisor
/// that kills a member before the member's stop timeout has escalated, which leaves a service
/// that ignores SIGTERM running for good.
#[test]
fn workspace_stop_waits_for_a_member_to_stop_its_services() {
    let ws = Workspace::new();
    let pid_file = ws.root.join("stubborn.pid");
    let a = ws.member("a", &stubborn_service_config(&pid_file));
    let b = ws.member("b", long_running_config());

    assert!(ws.start_workspace(&[&a, &b]).status.success());
    let service = wait_for_pid(&pid_file);
    let _reap = Reap(service.clone());

    let stop = ws.stop(&ws.ws_socket);
    assert!(stop.status.success(), "workspace stop failed");

    assert!(
        wait_dead(&service, Duration::from_secs(10)),
        "service {service} outlived its member daemon"
    );
}

/// A workspace answers a shutdown request with the time its members may take to stop. Catches a
/// supervisor that names no time, so `zaz stop` reports a failure on a member that stops slowly.
#[test]
fn workspace_shutdown_reports_how_long_its_members_may_take() {
    let ws = Workspace::new();
    let a = ws.member(
        "a",
        r#"
[[group]]
name = "g"
patterns = []

[[group.service]]
name = "patient"
command = "sleep 600"
no_pty = true
stop_timeout = "60s"
"#,
    );
    let b = ws.member("b", long_running_config());

    assert!(ws.start_workspace(&[&a, &b]).status.success());

    let replies = send_raw_lines(&ws.ws_socket, &[r#"{"type":"shutdown"}"#]);

    let ApiResponse::Ok { stop_budget_ms, .. } = &replies[0] else {
        panic!("{:?}", replies[0]);
    };
    assert!(
        stop_budget_ms.is_some_and(|budget| budget >= 60_000),
        "{stop_budget_ms:?}"
    );

    assert!(ws.wait_socket_gone(&ws.member_socket(&a), Duration::from_secs(10)));
    assert!(ws.wait_socket_gone(&ws.ws_socket, Duration::from_secs(10)));
}

/// A member whose socket is gone still stops with its services when the workspace stops. Catches a
/// supervisor that can only ask over the socket, and so kills a member it cannot connect to. That
/// leaves the member's services running with no owner.
#[test]
fn workspace_stop_reaches_a_member_whose_socket_is_gone() {
    let ws = Workspace::new();
    let pid_file = ws.root.join("stubborn.pid");
    let a = ws.member("a", &stubborn_service_config(&pid_file));
    let b = ws.member("b", long_running_config());

    assert!(ws.start_workspace(&[&a, &b]).status.success());
    let service = wait_for_pid(&pid_file);
    let _reap = Reap(service.clone());
    std::fs::remove_file(ws.member_socket(&a)).expect("remove the member's socket");

    let stop = ws.stop(&ws.ws_socket);
    assert!(stop.status.success(), "{}", stderr_of(&stop));

    assert!(
        wait_dead(&service, Duration::from_secs(10)),
        "service {service} outlived its member daemon"
    );
}

/// A reload replaces a member it cannot connect to, and the old daemon stops its services first.
/// Catches a reload that kills the old daemon, which leaves its service running beside the new one.
#[test]
fn workspace_reload_replaces_a_member_whose_socket_is_gone() {
    let ws = Workspace::new();
    let pid_file = ws.root.join("stubborn.pid");
    let a = ws.member("a", &stubborn_service_config(&pid_file));
    let b = ws.member("b", long_running_config());

    assert!(ws.start_workspace(&[&a, &b]).status.success());
    let old = wait_for_pid(&pid_file);
    let _reap_old = Reap(old.clone());
    std::fs::remove_file(&pid_file).expect("remove the pid file");
    std::fs::remove_file(ws.member_socket(&a)).expect("remove the member's socket");

    let reload = ws.reload(&ws.ws_socket);

    assert!(reload.status.success(), "{}", stderr_of(&reload));
    assert!(!is_alive(&old), "service {old} outlived its member daemon");
    let new = wait_for_pid(&pid_file);
    let _reap_new = Reap(new.clone());
    assert_ne!(new, old);
    assert!(ws.wait_running(&ws.member_socket(&a), Duration::from_secs(10)));

    cleanup(&ws, &[&ws.ws_socket]);
}

#[test]
fn workspace_boot_attach_loop_spawns_member_daemons() {
    let ws = Workspace::new();
    let a = ws.member("a", long_running_config());
    let b = ws.member("b", long_running_config());
    let a_sock = ws.member_socket(&a);
    let b_sock = ws.member_socket(&b);

    let out = ws.start_workspace(&[&a, &b]);
    assert!(
        out.status.success(),
        "start failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("workspace supervisor started"));

    assert!(
        ws.wait_running(&ws.ws_socket, Duration::from_secs(10)),
        "supervisor socket not responsive"
    );
    assert!(
        ws.wait_running(&a_sock, Duration::from_secs(10)),
        "member a not spawned"
    );
    assert!(
        ws.wait_running(&b_sock, Duration::from_secs(10)),
        "member b not spawned"
    );

    cleanup(&ws, &[&ws.ws_socket, &a_sock, &b_sock]);
}

#[test]
fn workspace_adopts_live_member_without_killing_it() {
    let ws = Workspace::new();
    let a = ws.member("a", long_running_config());
    let b = ws.member("b", long_running_config());
    let a_sock = ws.member_socket(&a);
    let b_sock = ws.member_socket(&b);

    // Pre-start member a as its own single-config daemon.
    let out = ws.start_single(&a);
    assert!(out.status.success(), "single start failed");
    assert!(ws.wait_running(&a_sock, Duration::from_secs(10)));
    let a_inode_before = std::fs::metadata(&a_sock).expect("a socket metadata").ino();

    // Workspace start over a (already live) and b (new). a must be adopted, not
    // killed and replaced: its socket file is left untouched.
    let out = ws.start_workspace(&[&a, &b]);
    assert!(out.status.success(), "workspace start failed");
    assert!(ws.wait_running(&ws.ws_socket, Duration::from_secs(10)));
    assert!(
        ws.wait_running(&b_sock, Duration::from_secs(10)),
        "b not spawned"
    );

    assert!(ws.status_running(&a_sock), "adopted member a went down");
    let a_inode_after = std::fs::metadata(&a_sock).expect("a socket metadata").ino();
    assert_eq!(
        a_inode_before, a_inode_after,
        "adopted member socket was recreated (killed and replaced)"
    );

    // The identity check permits the legitimate same-config adopt, so the
    // adopted member is addressable through the supervisor.
    let routed = ws.restart(&ws.ws_socket, Some("a/g"));
    assert!(
        routed.status.success(),
        "adopted member should be routable: {}",
        String::from_utf8_lossy(&routed.stderr)
    );

    cleanup(&ws, &[&ws.ws_socket, &a_sock, &b_sock]);
}

#[test]
fn workspace_refuses_member_socket_bound_elsewhere() {
    let ws = Workspace::new();
    let a = ws.member("a", long_running_config());
    let b = ws.member("b", long_running_config());
    let foreign = ws.member("foreign", long_running_config());
    let a_sock = ws.member_socket(&a);
    let b_sock = ws.member_socket(&b);

    // Plant a daemon serving `foreign` at member a's socket path. Attaching a
    // would otherwise adopt this foreign daemon and double-manage a config.
    assert!(ws.start_single_at(&foreign, &a_sock).status.success());
    assert!(ws.wait_running(&a_sock, Duration::from_secs(10)));
    let a_inode_before = std::fs::metadata(&a_sock).expect("a socket metadata").ino();

    // The refused member is a failed member, so the start names it and fails, and the supervisor
    // and member b keep running.
    let out = ws.start_workspace(&[&a, &b]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "start should name the refused member"
    );
    assert!(
        stderr.contains("refusing to double-manage"),
        "start should explain the refusal: {stderr}"
    );
    assert!(
        ws.wait_running(&ws.ws_socket, Duration::from_secs(10)),
        "supervisor not responsive"
    );
    assert!(
        ws.wait_running(&b_sock, Duration::from_secs(10)),
        "member b not spawned"
    );

    // The foreign daemon is left untouched: never killed, never replaced.
    assert!(ws.status_running(&a_sock), "foreign daemon was taken down");
    let a_inode_after = std::fs::metadata(&a_sock).expect("a socket metadata").ino();
    assert_eq!(
        a_inode_before, a_inode_after,
        "foreign daemon socket was recreated"
    );

    // Member a was refused, not adopted, so the supervisor cannot address it.
    let miss = ws.restart(&ws.ws_socket, Some("a/g"));
    assert!(!miss.status.success(), "refused member should not route");
    assert!(
        String::from_utf8_lossy(&miss.stderr).contains("unknown project"),
        "error should report the refused member as unknown: {}",
        String::from_utf8_lossy(&miss.stderr)
    );

    cleanup(&ws, &[&ws.ws_socket, &a_sock, &b_sock]);
}

#[test]
fn member_dir_command_reaches_member_daemon() {
    let ws = Workspace::new();
    let a = ws.member("a", long_running_config());
    let b = ws.member("b", long_running_config());
    let a_sock = ws.member_socket(&a);
    let b_sock = ws.member_socket(&b);
    let a_dir = a.parent().expect("member dir").to_path_buf();

    assert!(ws.start_workspace(&[&a, &b]).status.success());
    assert!(ws.wait_running(&ws.ws_socket, Duration::from_secs(10)));
    assert!(ws.wait_running(&a_sock, Duration::from_secs(10)));

    // From inside member a's directory, with no --socket, resolution must land on
    // a's own child daemon, not the supervisor. The member engine reports its
    // configured group and daemon; the supervisor's status would not.
    let status = ws.run_in(&a_dir, &[OsStr::new("status")]);
    assert!(status.status.success(), "member-dir status failed");
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(
        stdout.contains("[service] d"),
        "member-dir status should report the member engine state, got: {stdout}"
    );

    // A bare, unqualified group name restarts only against the member daemon; the
    // supervisor would reject it as malformed, so success proves member targeting.
    let restart = ws.run_in(&a_dir, &[OsStr::new("restart-group"), OsStr::new("g")]);
    assert!(
        restart.status.success(),
        "bare-name restart from member dir failed: {}",
        String::from_utf8_lossy(&restart.stderr)
    );

    cleanup(&ws, &[&ws.ws_socket, &a_sock, &b_sock]);
}

#[test]
fn workspace_attach_failure_leaves_running_set_undisturbed() {
    let ws = Workspace::new();
    let good = ws.member("good", long_running_config());
    let bad = ws.member("bad", invalid_config());
    let good_sock = ws.member_socket(&good);
    let bad_sock = ws.member_socket(&bad);

    let check = ws.run_in(
        bad.parent().unwrap(),
        &[OsStr::new("check"), bad.as_os_str()],
    );
    assert!(!check.status.success(), "invalid member should fail check");
    assert!(
        String::from_utf8_lossy(&check.stderr).contains("unknown key 'bogus_field'"),
        "invalid member should fail on its unknown key: {}",
        String::from_utf8_lossy(&check.stderr)
    );

    // The member with the bad config is launched anyway, under a provisional token. Its daemon
    // reports the load error, so the start names it and fails, and leaves the rest running.
    let out = ws.start_workspace(&[&good, &bad]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "start should fail naming the member");
    assert!(
        stderr.contains("member bad:"),
        "start should name the failed member: {stderr}"
    );
    assert!(stderr.contains("unknown_key"), "{stderr}");

    assert!(
        ws.wait_running(&ws.ws_socket, Duration::from_secs(10)),
        "supervisor not responsive"
    );
    assert!(
        ws.wait_running(&good_sock, Duration::from_secs(10)),
        "valid member not attached"
    );
    assert!(
        !ws.status_running(&bad_sock),
        "invalid member should not be running"
    );

    let member_status = ws.status(&bad_sock);
    assert!(
        String::from_utf8_lossy(&member_status.stdout).contains("Daemon Status: Starting"),
        "the invalid member's own daemon should report its failed first load"
    );

    cleanup(&ws, &[&ws.ws_socket, &good_sock, &bad_sock]);
}

#[test]
fn workspace_shutdown_stops_spawned_leaves_adopted() {
    let ws = Workspace::new();
    let a = ws.member("a", long_running_config());
    let b = ws.member("b", long_running_config());
    let a_sock = ws.member_socket(&a);
    let b_sock = ws.member_socket(&b);

    // a is pre-started and adopted; b is spawned by the supervisor.
    assert!(ws.start_single(&a).status.success());
    assert!(ws.wait_running(&a_sock, Duration::from_secs(10)));

    assert!(ws.start_workspace(&[&a, &b]).status.success());
    assert!(ws.wait_running(&ws.ws_socket, Duration::from_secs(10)));
    assert!(ws.wait_running(&b_sock, Duration::from_secs(10)));

    let stop = ws.stop(&ws.ws_socket);
    assert!(stop.status.success(), "workspace stop failed");

    assert!(
        ws.wait_socket_gone(&b_sock, Duration::from_secs(10)),
        "spawned member b was not stopped"
    );
    assert!(
        ws.status_running(&a_sock),
        "adopted member a should be left running"
    );

    cleanup(&ws, &[&ws.ws_socket, &a_sock, &b_sock]);
}

/// Catches a supervisor that takes whatever answers on a crashed member's socket for the daemon it
/// spawned, and so stops one that the user started since.
#[test]
fn workspace_shutdown_leaves_a_daemon_started_by_hand_after_a_crash() {
    let ws = Workspace::new();
    let (_, a_sock, b_sock) = start_two_members(&ws);
    let spawned = LockHolder::read(&a_sock).expect("member a runs").pid;

    signal(&spawned.to_string(), "KILL");
    let restarted = ws.start_single(&ws.root.join("a/zaz.toml"));
    assert!(restarted.status.success(), "{}", stderr_of(&restarted));
    let by_hand = LockHolder::read(&a_sock);
    assert_ne!(by_hand, Some(LockHolder { pid: spawned }));

    let stop = ws.stop(&ws.ws_socket);
    assert!(stop.status.success(), "{}", stderr_of(&stop));

    assert!(
        ws.wait_socket_gone(&b_sock, Duration::from_secs(10)),
        "spawned member b was not stopped"
    );
    assert!(
        ws.status_running(&a_sock),
        "the daemon started by hand was stopped"
    );
    assert_eq!(LockHolder::read(&a_sock), by_hand);

    cleanup(&ws, &[&ws.ws_socket, &a_sock, &b_sock]);
}

#[test]
fn workspace_socket_resolves_via_zaz_root_walk() {
    let ws = Workspace::new();
    let a = ws.member("a", long_running_config());
    let b = ws.member("b", long_running_config());
    let a_sock = ws.member_socket(&a);
    let b_sock = ws.member_socket(&b);

    // No --socket: resolution must walk up to the `.zaz/` workspace root and
    // bind `<root>/.zaz/daemon.sock`.
    let out = ws.run(&[
        OsStr::new("-c"),
        a.as_os_str(),
        OsStr::new("-c"),
        b.as_os_str(),
        OsStr::new("start"),
    ]);
    assert!(
        out.status.success(),
        "start failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    assert!(
        ws.wait_running(&ws.ws_socket, Duration::from_secs(10)),
        "supervisor not bound at the workspace root socket"
    );

    // The control commands make the same walk, also from a directory that is no member.
    let nested = ws.root.join("notes");
    std::fs::create_dir_all(&nested).expect("nested dir");
    let status = ws.run_in(&nested, &[OsStr::new("status")]);
    let stdout = stdout_of(&status);
    assert_eq!(status.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains("Members:"), "{stdout}");

    let stop = ws.run_in(&nested, &[OsStr::new("stop")]);
    assert!(stop.status.success(), "{}", stderr_of(&stop));
    assert!(
        ws.wait_socket_gone(&ws.ws_socket, Duration::from_secs(10)),
        "stop did not reach the supervisor"
    );

    cleanup(&ws, &[&a_sock, &b_sock]);
}

#[test]
fn single_config_start_is_unchanged() {
    let ws = Workspace::new();
    let a = ws.member("solo", long_running_config());
    let a_sock = ws.member_socket(&a);

    // One --config takes the ordinary single-config path: an engine daemon, not
    // a supervisor. Its status reports the configured group.
    let out = ws.start_single(&a);
    assert!(out.status.success(), "single start failed");
    assert!(String::from_utf8_lossy(&out.stdout).contains("daemon started"));
    assert!(ws.wait_running(&a_sock, Duration::from_secs(10)));

    let status = ws.status(&a_sock);
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(
        stdout.contains("g") && stdout.contains("Groups:"),
        "single-config daemon should report its engine group state: {stdout}"
    );

    cleanup(&ws, &[&a_sock]);
}

#[test]
fn workspace_restart_group_routes_to_member() {
    let ws = Workspace::new();
    let a = ws.member("a", long_running_config());
    let b = ws.member("b", long_running_config());
    let a_sock = ws.member_socket(&a);
    let b_sock = ws.member_socket(&b);

    assert!(ws.start_workspace(&[&a, &b]).status.success());
    assert!(ws.wait_running(&ws.ws_socket, Duration::from_secs(10)));
    assert!(ws.wait_running(&a_sock, Duration::from_secs(10)));
    assert!(ws.wait_running(&b_sock, Duration::from_secs(10)));

    let out = ws.restart(&ws.ws_socket, Some("a/g"));
    assert!(
        out.status.success(),
        "qualified restart failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("a/g"),
        "response should re-qualify the group name: {}",
        String::from_utf8_lossy(&out.stdout)
    );

    // Routing to a must not disturb b.
    assert!(
        ws.status_running(&a_sock),
        "member a went down after restart"
    );
    assert!(
        ws.status_running(&b_sock),
        "member b disturbed by restart of a"
    );

    cleanup(&ws, &[&ws.ws_socket, &a_sock, &b_sock]);
}

/// The supervisor routes `restart-group` and `restart-process` by `project/group` and by
/// `--project`. Beside `--project` the group is taken as written. Catches a form that one command
/// takes and another does not, and a `/` in a group name read as the project's separator.
#[test]
fn workspace_restart_group_and_process_commands_reach_the_members() {
    let ws = Workspace::new();
    let a = ws.member("a", slashed_group_config());
    let b = ws.member("b", long_running_config());
    assert!(ws.start_workspace(&[&a, &b]).status.success());

    let cases: &[(&[&str], i32, &str)] = &[
        (
            &["restart-group", "a/g"],
            0,
            "restart initiated for group 'a/g'",
        ),
        (
            &["restart-group", "g", "--project", "a"],
            0,
            "restart initiated for group 'a/g'",
        ),
        (
            &["restart-group", "a/web/ui"],
            0,
            "restart initiated for group 'a/web/ui'",
        ),
        (
            &["rg", "--project", "a", "web/ui"],
            0,
            "restart initiated for group 'a/web/ui'",
        ),
        (
            &["restart-process", "a/g", "d"],
            0,
            "restarted 'd' in group 'a/g'",
        ),
        (
            &["restart-process", "g", "d", "--project", "a"],
            0,
            "restarted 'd' in group 'a/g'",
        ),
        (
            &["rp", "--project", "a", "web/ui", "d"],
            0,
            "restarted 'd' in group 'a/web/ui'",
        ),
        (
            &["restart-group", "--all"],
            0,
            "restart initiated for all groups across 2 project(s)",
        ),
        (
            &["restart-process", "a/web/ui", "d"],
            0,
            "restarted 'd' in group 'a/web/ui'",
        ),
        (
            &["restart-group", "g"],
            1,
            "expected 'project/group', or name the project apart from the group (set `project`, or pass \
             --project)",
        ),
        (
            &["restart-process", "g", "d"],
            1,
            "expected 'project/group', or name the project apart from the group (set `project`, or pass \
             --project)",
        ),
        (
            &["restart-group", "g", "--project", "nope"],
            1,
            "unknown project 'nope'",
        ),
        (
            &["restart-process", "g", "d", "--project", "nope"],
            1,
            "unknown project 'nope'",
        ),
    ];

    for (args, code, expected) in cases {
        let mut full = vec![OsStr::new("--socket"), ws.ws_socket.as_os_str()];
        full.extend(args.iter().map(OsStr::new));
        let out = ws.run(&full);
        let text = stdout_of(&out) + &stderr_of(&out);

        assert_eq!(out.status.code(), Some(*code), "{args:?}: {text}");
        assert!(text.contains(expected), "{args:?}: {text}");
    }

    cleanup(&ws, &[&ws.ws_socket]);
}

/// `show-env` takes the two forms of a workspace project that the restart commands take. Catches a
/// `project/group` that the supervisor never sees as one.
#[test]
fn workspace_show_env_takes_both_forms_of_a_project() {
    let ws = Workspace::new();
    let a = ws.member("a", slashed_group_config());
    let b = ws.member("b", long_running_config());
    assert!(ws.start_workspace(&[&a, &b]).status.success());
    assert!(ws.wait_running(&ws.member_socket(&a), Duration::from_secs(10)));

    let show = |args: &[&str]| {
        let mut full = vec![
            OsStr::new("--socket"),
            ws.ws_socket.as_os_str(),
            OsStr::new("show-env"),
        ];
        full.extend(args.iter().map(OsStr::new));
        let out = ws.run(&full);

        (out.status.code(), stdout_of(&out), stderr_of(&out))
    };

    for (flag, qualified, shown, hidden) in [
        (&["--project", "a", "g"], "a/g", "PLAIN_KEY", "SLASHED_KEY"),
        (
            &["--project", "a", "web/ui"],
            "a/web/ui",
            "SLASHED_KEY",
            "PLAIN_KEY",
        ),
    ] {
        let by_flag = show(flag);
        let (code, stdout, stderr) = &by_flag;

        assert_eq!(*code, Some(0), "{flag:?}: {stderr}");
        assert!(stdout.contains("Project: a"), "{flag:?}: {stdout}");
        assert!(stdout.contains(shown), "{flag:?}: {stdout}");
        assert!(!stdout.contains(hidden), "{flag:?}: {stdout}");
        assert_eq!(show(&[qualified]), by_flag, "{qualified}");
    }

    // A request that names no project is refused, and the error names the command by its own name.
    let (code, _, stderr) = show(&[]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("`zaz show-env`"), "{stderr}");

    let (code, stdout, stderr) = show(&["--project", "a"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains("PLAIN_KEY"), "{stdout}");
    assert!(stdout.contains("SLASHED_KEY"), "{stdout}");

    for (args, expected) in [
        (&["g"][..], "`project/group`"),
        (&["a"], "`project/group`"),
        (&["nope/g"], "unknown project 'nope'"),
        (&["--project", "nope"], "unknown project 'nope'"),
        (&["a/"], "expected 'project/group'"),
        (&["a/nope"], "no group named 'nope'"),
    ] {
        let (code, _, stderr) = show(args);

        assert_eq!(code, Some(1), "{args:?}: {stderr}");
        assert!(stderr.contains(expected), "{args:?}: {stderr}");
    }

    cleanup(&ws, &[&ws.ws_socket]);
}

/// `zaz restart` with the flags that started a workspace replaces its supervisor and members.
/// Catches a restart that stops another socket than the one `start` uses, and one that leaves the
/// old supervisor running.
#[test]
fn workspace_restart_replaces_the_supervisor() {
    let ws = Workspace::new();
    let (old, a_sock, b_sock) = start_two_members(&ws);

    let restart = ws.restart_workspace(&[&ws.root.join("a/zaz.toml"), &ws.root.join("b/zaz.toml")]);

    let stderr = String::from_utf8_lossy(&restart.stderr);
    assert!(restart.status.success(), "{stderr}");
    assert_ne!(supervisor_pid(&restart), old, "{stderr}");
    assert!(ws.wait_running(&a_sock, Duration::from_secs(10)));
    assert!(ws.wait_running(&b_sock, Duration::from_secs(10)));

    cleanup(&ws, &[&ws.ws_socket]);
}

/// Catches a restart that derives another socket for the supervisor than `start` does. Neither
/// command passes `--socket`, and `HOME` is the fixture's own.
#[test]
fn workspace_restart_without_a_socket_flag_replaces_the_supervisor() {
    let ws = Workspace::new();
    let a = ws.member("a", long_running_config());
    let b = ws.member("b", long_running_config());
    let run = |command: &str| {
        ws.run(&[
            OsStr::new("-c"),
            a.as_os_str(),
            OsStr::new("-c"),
            b.as_os_str(),
            OsStr::new(command),
        ])
    };
    let holder = || {
        assert!(DaemonLock::is_held(&ws.ws_socket), "no lock is held");
        LockHolder::read(&ws.ws_socket).expect("a holder").pid
    };

    let start = run("start");
    let stderr = String::from_utf8_lossy(&start.stderr);
    assert!(start.status.success(), "{stderr}");
    let old = holder();

    let restart = run("restart");

    let stderr = String::from_utf8_lossy(&restart.stderr);
    assert!(restart.status.success(), "{stderr}");
    assert_ne!(holder(), old, "{stderr}");
    assert!(ws.wait_running(&ws.member_socket(&a), Duration::from_secs(10)));
    assert!(ws.wait_running(&ws.member_socket(&b), Duration::from_secs(10)));

    cleanup(&ws, &[&ws.ws_socket]);
}

/// A member whose load fails leaves the supervisor and the other member running, and `start` and
/// `restart` both exit 1. A missing `env_file` passes the check, so the restart goes on to replace
/// the supervisor. Catches an exit 0 over a failed member, a restart that keeps the old supervisor,
/// and one that says no daemon is running while the new supervisor is.
#[test]
fn workspace_start_and_restart_exit_1_on_a_failed_member() {
    let ws = Workspace::new();
    let healthy = ws.member("healthy", &named_config("healthy"));
    let failing = ws.member("failing", &env_file_config("failing"));
    let run = |args: &[&str]| {
        let mut full = vec![OsStr::new("--socket"), ws.ws_socket.as_os_str()];
        full.extend(args.iter().map(OsStr::new));
        run_bounded(&mut ws.command(&ws.root, &full))
    };
    let launch = |command: &str| {
        let out = run(&[
            "-c",
            healthy.to_str().unwrap(),
            "-c",
            failing.to_str().unwrap(),
            command,
        ]);

        assert_eq!(out.status.code(), Some(1), "{command}: {}", stderr_of(&out));
        assert!(
            stderr_of(&out).contains("member failing:"),
            "{command}: {}",
            stderr_of(&out)
        );
        out
    };

    let old = supervisor_pid(&launch("start"));

    let again = launch("start");
    assert!(
        stdout_of(&again).contains("workspace supervisor already running"),
        "{}",
        stdout_of(&again)
    );

    let restart = launch("restart");

    let stderr = stderr_of(&restart);
    assert_ne!(supervisor_pid(&restart), old, "{stderr}");
    assert!(!stderr.contains("no daemon is running"), "{stderr}");

    let status = run(&["status"]);
    assert_eq!(status.status.code(), Some(0), "{}", stderr_of(&status));
    assert!(
        stdout_of(&status).contains("healthy/g"),
        "{}",
        stdout_of(&status)
    );

    cleanup(&ws, &[&ws.ws_socket]);
}

/// Every `--config` is checked before anything stops. Catches a restart that checks the first one
/// alone.
#[test]
fn workspace_restart_with_a_bad_second_config_keeps_the_supervisor() {
    let ws = Workspace::new();
    let (supervisor, a_sock, b_sock) = start_two_members(&ws);
    let a = ws.root.join("a/zaz.toml");
    let b = ws.root.join("b/zaz.toml");
    std::fs::write(&b, invalid_config()).expect("write member config");

    let restart = ws.restart_workspace(&[&a, &b]);

    let stderr = String::from_utf8_lossy(&restart.stderr);
    assert_eq!(restart.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("b/zaz.toml"), "{stderr}");
    assert!(!stderr.contains("a/zaz.toml"), "{stderr}");
    assert!(ws.status_running(&ws.ws_socket), "{stderr}");
    assert!(ws.status_running(&a_sock) && ws.status_running(&b_sock));
    signal(&supervisor, "0");

    cleanup(&ws, &[&ws.ws_socket]);
}

#[test]
fn workspace_restart_all_fans_out() {
    let ws = Workspace::new();
    let a = ws.member("a", long_running_config());
    let b = ws.member("b", long_running_config());
    let a_sock = ws.member_socket(&a);
    let b_sock = ws.member_socket(&b);

    assert!(ws.start_workspace(&[&a, &b]).status.success());
    assert!(ws.wait_running(&ws.ws_socket, Duration::from_secs(10)));
    assert!(ws.wait_running(&a_sock, Duration::from_secs(10)));
    assert!(ws.wait_running(&b_sock, Duration::from_secs(10)));

    let out = ws.restart(&ws.ws_socket, None);
    assert!(
        out.status.success(),
        "restart-all fan-out failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("2 project(s)"),
        "fan-out summary should mention project count: {}",
        String::from_utf8_lossy(&out.stdout)
    );

    cleanup(&ws, &[&ws.ws_socket, &a_sock, &b_sock]);
}

#[test]
fn workspace_reload_fans_out() {
    let ws = Workspace::new();
    let a = ws.member("a", long_running_config());
    let b = ws.member("b", long_running_config());
    let a_sock = ws.member_socket(&a);
    let b_sock = ws.member_socket(&b);

    assert!(ws.start_workspace(&[&a, &b]).status.success());
    assert!(ws.wait_running(&ws.ws_socket, Duration::from_secs(10)));
    assert!(ws.wait_running(&a_sock, Duration::from_secs(10)));
    assert!(ws.wait_running(&b_sock, Duration::from_secs(10)));

    let out = ws.reload(&ws.ws_socket);
    assert!(
        out.status.success(),
        "reload fan-out failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("config reloaded"),
        "reload summary should mention config reloaded: {}",
        String::from_utf8_lossy(&out.stdout)
    );

    cleanup(&ws, &[&ws.ws_socket, &a_sock, &b_sock]);
}

#[test]
fn workspace_unknown_project_errors() {
    let ws = Workspace::new();
    let a = ws.member("a", long_running_config());
    let b = ws.member("b", long_running_config());
    let a_sock = ws.member_socket(&a);
    let b_sock = ws.member_socket(&b);

    assert!(ws.start_workspace(&[&a, &b]).status.success());
    assert!(ws.wait_running(&ws.ws_socket, Duration::from_secs(10)));

    let out = ws.restart(&ws.ws_socket, Some("nope/g"));
    assert!(!out.status.success(), "unknown project should fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("nope"),
        "error should name the unknown project: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    cleanup(&ws, &[&ws.ws_socket, &a_sock, &b_sock]);
}

#[test]
fn workspace_malformed_name_errors() {
    let ws = Workspace::new();
    let a = ws.member("a", long_running_config());
    let b = ws.member("b", long_running_config());
    let a_sock = ws.member_socket(&a);
    let b_sock = ws.member_socket(&b);

    assert!(ws.start_workspace(&[&a, &b]).status.success());
    assert!(ws.wait_running(&ws.ws_socket, Duration::from_secs(10)));

    let out = ws.restart(&ws.ws_socket, Some("bareword"));
    assert!(!out.status.success(), "unqualified name should fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("project/group"),
        "error should name the expected format: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    cleanup(&ws, &[&ws.ws_socket, &a_sock, &b_sock]);
}

#[test]
fn workspace_explicit_name_overrides_basename() {
    let ws = Workspace::new();
    let a = ws.member("a", &named_config("frontend"));
    let b = ws.member("b", long_running_config());
    let a_sock = ws.member_socket(&a);
    let b_sock = ws.member_socket(&b);

    assert!(ws.start_workspace(&[&a, &b]).status.success());
    assert!(ws.wait_running(&ws.ws_socket, Duration::from_secs(10)));
    assert!(ws.wait_running(&a_sock, Duration::from_secs(10)));

    // The explicit token addresses the member; the directory basename does not.
    let ok = ws.restart(&ws.ws_socket, Some("frontend/g"));
    assert!(
        ok.status.success(),
        "explicit-name restart failed: {}",
        String::from_utf8_lossy(&ok.stderr)
    );

    let miss = ws.restart(&ws.ws_socket, Some("a/g"));
    assert!(
        !miss.status.success(),
        "basename should not address a member with an explicit name"
    );

    cleanup(&ws, &[&ws.ws_socket, &a_sock, &b_sock]);
}

/// A daemon that emits one marker line and then stays alive, so its captured
/// output is queryable. `echo` avoids TOML escape processing in the command.
fn emitter_config(marker: &str) -> String {
    format!(
        r#"
[[group]]
name = "g"
patterns = []

[[group.daemon]]
name = "emitter"
command = "echo {marker}; sleep 600"
"#
    )
}

#[test]
fn workspace_status_merges_members_under_qualified_names() {
    let ws = Workspace::new();
    let a = ws.member("a", long_running_config());
    let b = ws.member("b", long_running_config());
    let a_sock = ws.member_socket(&a);
    let b_sock = ws.member_socket(&b);

    assert!(ws.start_workspace(&[&a, &b]).status.success());
    assert!(ws.wait_running(&ws.ws_socket, Duration::from_secs(10)));
    assert!(ws.wait_running(&a_sock, Duration::from_secs(10)));
    assert!(ws.wait_running(&b_sock, Duration::from_secs(10)));

    let status = ws.status(&ws.ws_socket);
    assert!(status.status.success(), "aggregate status failed");
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(
        stdout.contains("a/g") && stdout.contains("b/g"),
        "status should merge groups under project/group: {stdout}"
    );
    assert!(
        stdout.contains("[service] d"),
        "merged status should carry each member's processes: {stdout}"
    );

    cleanup(&ws, &[&ws.ws_socket, &a_sock, &b_sock]);
}

#[test]
fn workspace_status_marks_unreachable_member_failed() {
    let ws = Workspace::new();
    let a = ws.member("a", long_running_config());
    let b = ws.member("b", long_running_config());
    let a_sock = ws.member_socket(&a);
    let b_sock = ws.member_socket(&b);

    assert!(ws.start_workspace(&[&a, &b]).status.success());
    assert!(ws.wait_running(&ws.ws_socket, Duration::from_secs(10)));
    assert!(ws.wait_running(&a_sock, Duration::from_secs(10)));
    assert!(ws.wait_running(&b_sock, Duration::from_secs(10)));

    // Take member a's child daemon down; the supervisor keeps it in the set.
    assert!(ws.stop(&a_sock).status.success());
    assert!(ws.wait_socket_gone(&a_sock, Duration::from_secs(10)));

    let status = ws.status(&ws.ws_socket);
    assert!(
        status.status.success(),
        "aggregate status should still succeed with one member down"
    );
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(
        stdout.contains("a (Failed)"),
        "unreachable member should surface as a Failed marker: {stdout}"
    );
    assert!(
        stdout.contains("b/g"),
        "the surviving member should still render: {stdout}"
    );

    cleanup(&ws, &[&ws.ws_socket, &a_sock, &b_sock]);
}

#[test]
fn workspace_logs_scope_to_one_member() {
    let ws = Workspace::new();
    let a = ws.member("a", &emitter_config("MARK-A"));
    let b = ws.member("b", &emitter_config("MARK-B"));
    let a_sock = ws.member_socket(&a);
    let b_sock = ws.member_socket(&b);

    assert!(ws.start_workspace(&[&a, &b]).status.success());
    assert!(ws.wait_running(&ws.ws_socket, Duration::from_secs(10)));
    assert!(ws.wait_running(&a_sock, Duration::from_secs(10)));
    assert!(ws.wait_running(&b_sock, Duration::from_secs(10)));

    let a_lines = await_log_lines(
        &ws.ws_socket,
        Some("a"),
        "*",
        "MARK-A",
        1,
        Duration::from_secs(10),
    );
    assert!(
        a_lines.iter().any(|l| l.content.contains("MARK-A")),
        "project a should return its own line"
    );
    assert!(
        !a_lines.iter().any(|l| l.content.contains("MARK-B")),
        "project a must not surface b's rows"
    );

    let b_lines = await_log_lines(
        &ws.ws_socket,
        Some("b"),
        "*",
        "MARK-B",
        1,
        Duration::from_secs(10),
    );
    assert!(
        b_lines.iter().any(|l| l.content.contains("MARK-B")),
        "project b should return its own line"
    );
    assert!(
        !b_lines.iter().any(|l| l.content.contains("MARK-A")),
        "project b must not surface a's rows"
    );

    cleanup(&ws, &[&ws.ws_socket, &a_sock, &b_sock]);
}

#[test]
fn workspace_logs_without_project_are_rejected() {
    let ws = Workspace::new();
    let a = ws.member("a", long_running_config());
    let b = ws.member("b", long_running_config());
    let a_sock = ws.member_socket(&a);
    let b_sock = ws.member_socket(&b);

    assert!(ws.start_workspace(&[&a, &b]).status.success());
    assert!(ws.wait_running(&ws.ws_socket, Duration::from_secs(10)));

    let response = get_logs_response(&ws.ws_socket, None, "*", None, Some(1024), None);
    match response {
        ApiResponse::Error { message } => assert!(
            message.contains("requires a project"),
            "error should explain the project requirement: {message}"
        ),
        other => panic!("bare-* log query should error, got {other:?}"),
    }

    cleanup(&ws, &[&ws.ws_socket, &a_sock, &b_sock]);
}

#[test]
fn workspace_answers_reads_by_number_with_not_supported_yet() {
    let ws = Workspace::new();
    let a = ws.member("a", long_running_config());
    let b = ws.member("b", long_running_config());
    let a_sock = ws.member_socket(&a);
    let b_sock = ws.member_socket(&b);

    assert!(ws.start_workspace(&[&a, &b]).status.success());
    assert!(ws.wait_running(&ws.ws_socket, Duration::from_secs(10)));

    for form in [NumberedForm::Follow, NumberedForm::Page] {
        let response = get_logs_by_number_response(&ws.ws_socket, form, "*", None, None, 10);
        match response {
            ApiResponse::Error { message } => {
                assert_eq!(message, "not supported in workspace mode yet")
            }
            other => panic!("a read by number should be refused, got {other:?}"),
        }
    }

    cleanup(&ws, &[&ws.ws_socket, &a_sock, &b_sock]);
}

#[test]
fn workspace_rejects_removed_subscribe_requests_and_keeps_the_connection() {
    let ws = Workspace::new();
    let a = ws.member("a", long_running_config());
    let b = ws.member("b", long_running_config());
    let a_sock = ws.member_socket(&a);
    let b_sock = ws.member_socket(&b);

    assert!(ws.start_workspace(&[&a, &b]).status.success());
    assert!(ws.wait_running(&ws.ws_socket, Duration::from_secs(10)));

    assert_subscribe_requests_are_rejected(&ws.ws_socket);

    cleanup(&ws, &[&ws.ws_socket, &a_sock, &b_sock]);
}

#[test]
fn workspace_duplicate_token_aborts_startup() {
    let ws = Workspace::new();
    // Distinct directories, but both pin the same explicit token.
    let a = ws.member("a", &named_config("dup"));
    let b = ws.member("b", &named_config("dup"));
    let a_sock = ws.member_socket(&a);
    let b_sock = ws.member_socket(&b);

    let out = ws.start_workspace(&[&a, &b]);
    assert!(
        !out.status.success(),
        "duplicate project token should abort startup: stdout: {}\nstderr: {}",
        stdout_of(&out),
        stderr_of(&out)
    );

    // The supervisor exits without serving, and the children it spawned during
    // the boot loop are torn down rather than orphaned.
    assert!(
        !ws.status_running(&ws.ws_socket),
        "supervisor should not be running after a collision abort"
    );
    assert!(
        ws.wait_socket_gone(&a_sock, Duration::from_secs(10)),
        "spawned child a leaked after collision abort"
    );
    assert!(
        ws.wait_socket_gone(&b_sock, Duration::from_secs(10)),
        "spawned child b leaked after collision abort"
    );

    cleanup(&ws, &[&ws.ws_socket, &a_sock, &b_sock]);
}

/// A long-running member that names its token and loads `slow.env` from its own directory.
fn env_file_config(name: &str) -> String {
    format!(
        r#"
[settings]
name = "{name}"

[[group]]
name = "g"
patterns = []
env_file = "slow.env"

[[group.daemon]]
name = "d"
command = "sleep 600"
"#
    )
}

fn make_fifo(path: &Path) {
    let status = Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("run mkfifo");
    assert!(status.success(), "mkfifo is required for these tests");
}

/// Let a load blocked on the pipe at `path` read `text`.
fn feed_fifo(path: &Path, text: &'static str) {
    let path = path.to_path_buf();

    thread::spawn(move || {
        let _ = std::fs::write(path, text);
    });
}

fn stderr_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn stdout_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn workspace_provisional_member_that_collides_with_a_healthy_one_is_failed() {
    let ws = Workspace::new();
    let healthy = ws.member("a", &named_config("dup"));
    // The directory name is the broken member's provisional token.
    let broken = ws.member("nested/dup", invalid_config());
    let healthy_sock = ws.member_socket(&healthy);
    let broken_sock = ws.member_socket(&broken);

    let out = ws.start_workspace(&[&healthy, &broken]);
    let stderr = stderr_of(&out);
    assert!(
        !out.status.success(),
        "start should fail naming the failed member"
    );
    assert!(stderr.contains("workspace_token_collision"), "{stderr}");
    assert!(stderr.contains("nested/dup/zaz.toml"), "{stderr}");
    assert!(stderr.contains("a/zaz.toml"), "{stderr}");

    // Boot never aborts, and the healthy member keeps running and routing.
    assert!(ws.wait_running(&ws.ws_socket, Duration::from_secs(10)));
    assert!(ws.wait_running(&healthy_sock, Duration::from_secs(10)));

    let status = stdout_of(&ws.status(&ws.ws_socket));
    assert!(status.contains("dup/g"), "{status}");
    assert!(
        status.contains("nested/dup/zaz.toml (Failed)"),
        "the failed member shows under its config path: {status}"
    );
    assert!(status.contains("Member error:"), "{status}");

    let restart = ws.restart(&ws.ws_socket, Some("dup/g"));
    assert!(
        restart.status.success(),
        "routing to the healthy member is unaffected: {}",
        stderr_of(&restart)
    );

    // The failed member's daemon is left up, reporting its own load error, for a fix.
    let member_status = stdout_of(&ws.status(&broken_sock));
    assert!(member_status.contains("Load error:"), "{member_status}");

    cleanup(&ws, &[&ws.ws_socket, &healthy_sock, &broken_sock]);
}

#[test]
fn workspace_re_resolve_collision_then_rename_and_reload_brings_the_member_back() {
    let ws = Workspace::new();
    let good = ws.member("a", &named_config("good"));
    let moving = ws.member("m", invalid_config());
    let good_sock = ws.member_socket(&good);
    let moving_sock = ws.member_socket(&moving);

    // The member starts with a config that does not parse, under its provisional token "m".
    let out = ws.start_workspace(&[&good, &moving]);
    assert!(
        !out.status.success(),
        "the unparseable member fails the start"
    );
    assert!(ws.wait_running(&ws.ws_socket, Duration::from_secs(10)));

    // Its config now loads, but names a token another member holds.
    std::fs::write(&moving, named_config("good")).unwrap();
    let reload = ws.reload(&ws.ws_socket);
    assert!(!reload.status.success(), "the collision fails the reload");
    assert!(
        stderr_of(&reload).contains("workspace_token_collision"),
        "{}",
        stderr_of(&reload)
    );

    // A member that failed at re-resolve has already loaded, so its daemon is shut down.
    assert!(
        ws.wait_socket_gone(&moving_sock, Duration::from_secs(10)),
        "the failed member's daemon should be shut down"
    );
    let status = stdout_of(&ws.status(&ws.ws_socket));
    assert!(status.contains("good/g"), "{status}");
    assert!(status.contains("m/zaz.toml (Failed)"), "{status}");

    // Rename it and reload. The workspace reload attaches it again and re-resolves its token.
    std::fs::write(&moving, named_config("renamed")).unwrap();
    let reload = ws.reload(&ws.ws_socket);
    assert!(
        reload.status.success(),
        "the rename should bring the member back: {}",
        stderr_of(&reload)
    );
    assert!(ws.wait_running(&moving_sock, Duration::from_secs(10)));

    let status = stdout_of(&ws.status(&ws.ws_socket));
    assert!(status.contains("renamed/g"), "{status}");
    assert!(status.contains("good/g"), "{status}");
    assert!(!status.contains("Member error:"), "{status}");

    cleanup(&ws, &[&ws.ws_socket, &good_sock, &moving_sock]);
}

#[test]
fn workspace_adopted_member_that_loses_its_token_recovers_after_a_rename_and_reload() {
    let ws = Workspace::new();
    let good = ws.member("a", &named_config("good"));
    let adopted = ws.member("m", invalid_config());
    let good_sock = ws.member_socket(&good);
    let adopted_sock = ws.member_socket(&adopted);

    // A daemon the user started, with a config that does not parse. The supervisor adopts it.
    let mut daemon = zaz_command()
        .arg("-c")
        .arg(&adopted)
        .arg("--socket")
        .arg(&adopted_sock)
        .args(["daemon", "--quiet"])
        .current_dir(&ws.root)
        .env("HOME", &ws.home)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn zaz run-daemon");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !String::from_utf8_lossy(&ws.status(&adopted_sock).stdout).contains("Load error:") {
        assert!(
            Instant::now() < deadline,
            "the member daemon never reported"
        );
        thread::sleep(Duration::from_millis(50));
    }

    let out = ws.start_workspace(&[&good, &adopted]);
    assert!(
        !out.status.success(),
        "the unparseable member fails the start"
    );
    assert!(ws.wait_running(&ws.ws_socket, Duration::from_secs(10)));

    // Its config now loads, but names a token another member holds.
    std::fs::write(&adopted, named_config("good")).unwrap();
    let reload = ws.reload(&ws.ws_socket);
    assert!(!reload.status.success(), "the collision fails the reload");
    assert!(stderr_of(&reload).contains("workspace_token_collision"));

    // The supervisor did not start this daemon, so it stays up and the member stays failed.
    assert!(
        ws.status_running(&adopted_sock),
        "an adopted daemon is never shut down"
    );
    let status = stdout_of(&ws.status(&ws.ws_socket));
    assert!(status.contains("m/zaz.toml (Failed)"), "{status}");

    // A rename and a workspace reload put it back, though it is neither provisional nor down.
    std::fs::write(&adopted, named_config("renamed")).unwrap();
    let reload = ws.reload(&ws.ws_socket);
    assert!(
        reload.status.success(),
        "the rename should bring the adopted member back: {}",
        stderr_of(&reload)
    );

    let status = stdout_of(&ws.status(&ws.ws_socket));
    assert!(status.contains("renamed/g"), "{status}");
    assert!(!status.contains("Member error:"), "{status}");

    cleanup(&ws, &[&ws.ws_socket, &good_sock, &adopted_sock]);
    let _ = daemon.wait();
}

#[test]
fn workspace_start_waits_on_a_slow_member_and_follows_the_start_rule() {
    let ws = Workspace::new();
    let fast = ws.member("fast", &named_config("fast"));
    let slow = ws.member("slow", &env_file_config("slow"));
    let fast_sock = ws.member_socket(&fast);
    let slow_sock = ws.member_socket(&slow);
    let pipe = slow.parent().unwrap().join("slow.env");
    make_fifo(&pipe);

    let mut start = zaz_command();
    for member in [&fast, &slow] {
        start.arg("-c").arg(member);
    }
    let start = start
        .arg("--socket")
        .arg(&ws.ws_socket)
        .arg("start")
        .current_dir(&ws.root)
        .env("HOME", &ws.home)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn zaz start");

    // The aggregate answers `Starting` for as long as the slow member evaluates.
    let deadline = Instant::now() + Duration::from_secs(10);
    let starting = loop {
        let status = stdout_of(&ws.status(&ws.ws_socket));
        if status.contains("Daemon Status: Starting") {
            break status;
        }
        assert!(Instant::now() < deadline, "never saw Starting: {status}");
        thread::sleep(Duration::from_millis(50));
    };
    assert!(!starting.contains("Member error:"), "{starting}");
    thread::sleep(Duration::from_millis(1500));

    feed_fifo(&pipe, "A=1\n");
    let output = start.wait_with_output().expect("wait for zaz start");
    assert!(
        output.status.success(),
        "start should succeed once the member settles: {}",
        stderr_of(&output)
    );
    assert!(stdout_of(&output).contains("workspace supervisor started"));
    assert!(ws.wait_running(&ws.ws_socket, Duration::from_secs(10)));

    cleanup(&ws, &[&ws.ws_socket, &fast_sock, &slow_sock]);
}

#[test]
fn workspace_member_whose_source_fails_is_named_and_recovers_on_reload() {
    let ws = Workspace::new();
    let healthy = ws.member("healthy", &named_config("healthy"));
    let failing = ws.member("failing", &env_file_config("failing"));
    let healthy_sock = ws.member_socket(&healthy);
    let failing_sock = ws.member_socket(&failing);

    let out = ws.start_workspace(&[&healthy, &failing]);
    let stderr = stderr_of(&out);
    assert!(!out.status.success());
    assert!(stderr.contains("member failing:"), "{stderr}");
    assert!(stderr.contains("env_file_missing"), "{stderr}");

    // The supervisor and the healthy member are left running.
    assert!(ws.wait_running(&ws.ws_socket, Duration::from_secs(10)));
    assert!(ws.wait_running(&healthy_sock, Duration::from_secs(10)));

    // The failed member stays attached, so a workspace reload retries it.
    std::fs::write(failing.parent().unwrap().join("slow.env"), "A=1\n").unwrap();
    let reload = ws.reload(&ws.ws_socket);
    assert!(
        reload.status.success(),
        "reload should recover the member: {}",
        stderr_of(&reload)
    );
    assert!(ws.wait_running(&failing_sock, Duration::from_secs(10)));

    let status = stdout_of(&ws.status(&ws.ws_socket));
    assert!(status.contains("failing/g"), "{status}");
    assert!(!status.contains("Member error:"), "{status}");

    cleanup(&ws, &[&ws.ws_socket, &healthy_sock, &failing_sock]);
}

/// The supervisor holds no records, so a read names a project and that member answers.
#[test]
fn run_records_are_read_from_the_member_the_request_names() {
    let ws = Workspace::new();
    let (_, a_sock, b_sock) = start_two_members(&ws);
    let read = |fields: &str| {
        let request = format!(r#"{{"type":"get_records","kind":"service",{fields}}}"#);
        send_raw_lines(&ws.ws_socket, &[&request]).remove(0)
    };

    for fields in [
        r#""project":"b","group":"g","name":"d""#,
        r#""group":"b/g","name":"d""#,
    ] {
        match read(fields) {
            ApiResponse::Records { report } => {
                assert_eq!(report.project.as_deref(), Some("b"), "{fields}");
                assert_eq!(report.group, "g", "{fields}");
            }
            other => panic!("{fields}: expected records, got {other:?}"),
        }
    }

    match read(r#""group":"g","name":"d""#) {
        ApiResponse::Error { message } => {
            assert!(message.contains("requires a project"), "{message}");
            assert!(message.contains("projects: a, b"), "{message}");
        }
        other => panic!("expected an error, got {other:?}"),
    }

    cleanup(&ws, &[&ws.ws_socket, &a_sock, &b_sock]);
}
