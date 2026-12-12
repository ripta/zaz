//! Quitting the TUI, driven through a real pty against a fake daemon.
//!
//! The fake daemon answers every request the TUI sends while it runs, and records each
//! `Shutdown` it receives. Its reply to `Shutdown` is configurable, so a test can tell an
//! awaited stop, whose failure reaches the exit status, from a fire-and-forget one, whose
//! failure is lost.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use tempfile::TempDir;
use zaz_daemon::{ApiRequest, ApiResponse, DaemonState};

mod support;

use support::zaz_bin;

const CONFIG: &str = r#"
[[group]]
name = "svc"
patterns = ["**/*.rs"]

[[group.task]]
name = "noop"
command = "true"
"#;

#[derive(Default)]
struct Recorded {
    status_requests: AtomicUsize,
    shutdown_requests: AtomicUsize,
}

/// Serve `socket` on background threads until the test process ends.
fn start_fake_daemon(socket: &Path, shutdown_reply: ApiResponse) -> Arc<Recorded> {
    let listener = UnixListener::bind(socket).expect("failed to bind fake daemon socket");
    let recorded = Arc::new(Recorded::default());
    let shutdown_reply = Arc::new(Mutex::new(shutdown_reply));

    let accept_recorded = recorded.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let recorded = accept_recorded.clone();
            let shutdown_reply = shutdown_reply.clone();
            thread::spawn(move || serve_connection(stream, &recorded, &shutdown_reply));
        }
    });

    recorded
}

fn serve_connection(stream: UnixStream, recorded: &Recorded, shutdown_reply: &Mutex<ApiResponse>) {
    let mut writer = stream
        .try_clone()
        .expect("failed to clone fake daemon stream");
    let reader = BufReader::new(stream);

    for line in reader.lines() {
        let Ok(line) = line else { return };
        let Ok(request) = serde_json::from_str::<ApiRequest>(&line) else {
            return;
        };

        let response = match request {
            ApiRequest::Status => {
                recorded.status_requests.fetch_add(1, Ordering::SeqCst);
                ApiResponse::Status {
                    state: DaemonState::default(),
                }
            }
            ApiRequest::Shutdown => {
                recorded.shutdown_requests.fetch_add(1, Ordering::SeqCst);
                shutdown_reply.lock().unwrap().clone()
            }
            _ => ApiResponse::Ok { message: None },
        };

        let mut bytes = serde_json::to_vec(&response).expect("failed to serialize response");
        bytes.push(b'\n');
        if writer.write_all(&bytes).is_err() {
            return;
        }
    }
}

struct TuiExit {
    success: bool,
    output: String,
}

/// Open the TUI in a pty, wait until it is polling the daemon, type `keys`, and wait for it
/// to exit.
fn quit_tui(
    temp: &TempDir,
    socket: &Path,
    recorded: &Recorded,
    flags: &[&str],
    keys: &str,
) -> TuiExit {
    let config = temp.path().join("zaz.toml");
    std::fs::write(&config, CONFIG).unwrap();

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 40,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("failed to open pty");

    let mut cmd = CommandBuilder::new(zaz_bin());
    cmd.cwd(temp.path());
    cmd.env("XDG_STATE_HOME", temp.path().join("state"));
    cmd.env("XDG_CONFIG_HOME", temp.path().join("config"));
    cmd.args(["--no-autostart", "--config"]);
    cmd.arg(&config);
    cmd.arg("--socket");
    cmd.arg(socket);
    cmd.args(flags);

    let mut child = pair.slave.spawn_command(cmd).expect("failed to spawn zaz");
    drop(pair.slave);

    let output = Arc::new(Mutex::new(Vec::new()));
    let mut reader = pair.master.try_clone_reader().unwrap();
    let reader_output = output.clone();
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            reader_output.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    });

    // The first Status is the availability check before the TUI opens. A second one comes
    // from the TUI's own connection, so the event loop is running.
    let deadline = Instant::now() + Duration::from_secs(10);
    while recorded.status_requests.load(Ordering::SeqCst) < 2 {
        assert!(
            Instant::now() < deadline,
            "the TUI never polled the fake daemon"
        );
        thread::sleep(Duration::from_millis(25));
    }

    let mut writer = pair.master.take_writer().unwrap();
    writer.write_all(keys.as_bytes()).unwrap();
    writer.flush().unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            child.kill().ok();
            panic!("the TUI did not exit after {keys:?}");
        }
        thread::sleep(Duration::from_millis(25));
    };

    // Give the reader a moment to drain what the child wrote before it exited.
    thread::sleep(Duration::from_millis(100));
    let output = String::from_utf8_lossy(&output.lock().unwrap()).into_owned();

    TuiExit {
        success: status.success(),
        output,
    }
}

/// Plain `q` without `--stop-on-exit` detaches, so the daemon keeps running.
#[test]
fn q_detaches_without_stopping_the_daemon() {
    let temp = TempDir::new().unwrap();
    let socket = temp.path().join("daemon.sock");
    let recorded = start_fake_daemon(&socket, ApiResponse::Ok { message: None });

    let exit = quit_tui(&temp, &socket, &recorded, &[], "q");

    assert!(exit.success, "zaz exited with failure:\n{}", exit.output);
    assert_eq!(recorded.shutdown_requests.load(Ordering::SeqCst), 0);
}

/// With `--stop-on-exit`, the shutdown has reached the daemon by the time `zaz` exits.
#[test]
fn q_with_stop_on_exit_stops_the_daemon_before_exiting() {
    let temp = TempDir::new().unwrap();
    let socket = temp.path().join("daemon.sock");
    let recorded = start_fake_daemon(&socket, ApiResponse::Ok { message: None });

    let exit = quit_tui(&temp, &socket, &recorded, &["--stop-on-exit"], "q");

    assert!(exit.success, "zaz exited with failure:\n{}", exit.output);
    assert_eq!(recorded.shutdown_requests.load(Ordering::SeqCst), 1);
}

/// `Q` stops the daemon without `--stop-on-exit`, and the stop has reached it by the time
/// `zaz` exits.
#[test]
fn shift_q_stops_the_daemon_without_stop_on_exit() {
    let temp = TempDir::new().unwrap();
    let socket = temp.path().join("daemon.sock");
    let recorded = start_fake_daemon(&socket, ApiResponse::Ok { message: None });

    let exit = quit_tui(&temp, &socket, &recorded, &[], "Q");

    assert!(exit.success, "zaz exited with failure:\n{}", exit.output);
    assert_eq!(recorded.shutdown_requests.load(Ordering::SeqCst), 1);
}

/// The stop is awaited, so a daemon that refuses it makes `zaz` fail and say why. A stop
/// sent and forgotten would exit 0 and print nothing, whatever the daemon replied.
#[test]
fn q_with_stop_on_exit_reports_a_refused_shutdown() {
    let temp = TempDir::new().unwrap();
    let socket = temp.path().join("daemon.sock");
    let recorded = start_fake_daemon(
        &socket,
        ApiResponse::Error {
            message: "refused for the test".into(),
        },
    );

    let exit = quit_tui(&temp, &socket, &recorded, &["--stop-on-exit"], "q");

    assert!(
        !exit.success,
        "zaz exited 0 after the daemon refused the stop"
    );
    assert!(
        exit.output.contains("stop failed: refused for the test"),
        "zaz did not report the refused stop:\n{}",
        exit.output
    );
}
