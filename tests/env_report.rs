//! End-to-end coverage for `zaz show-env`.
//!
//! The command reads the loaded environment of a running daemon. Every value in these configs
//! carries the marker `zz-val`, so a test can prove that no value reaches the output.

mod support;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};
use support::{run_zaz, stderr_string, stdout_string, StartedDaemon};
use tempfile::TempDir;
use zaz_daemon::{ApiResponse, NOT_IN_WORKSPACE_MODE};

const CONFIG: &str = r#"
[settings]
debounce = "20ms"
env_file = "base.env"

[[group]]
name = "api"
patterns = []
env_command = "cat group.json"
env = { INLINE_KEY = "zz-val-inline" }

[[group.task]]
name = "build"
command = "true"
env_file = "task.env"

[[group.service]]
name = "web"
command = "sleep 60"
env_command = "printf ''"

[[group]]
name = "web/ui"
patterns = []
env = { SLASHED_KEY = "zz-val-slashed" }

[[group.task]]
name = "noop"
command = "true"

[[group]]
name = "plain"
patterns = []

[[group.task]]
name = "noop"
command = "true"
"#;

struct Project {
    _daemon: StartedDaemon,
    _temp: TempDir,
    dir: PathBuf,
    socket: PathBuf,
}

impl Project {
    fn start() -> Self {
        let temp = TempDir::new().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let socket = temp.path().join("daemon.sock");

        std::fs::write(dir.join("base.env"), "BASE_KEY=zz-val-base\n").unwrap();
        std::fs::write(dir.join("task.env"), "TASK_KEY=zz-val-task\n").unwrap();
        std::fs::write(
            dir.join("group.json"),
            r#"{"GROUP_KEY":"zz-val-group","BASE_KEY":null}"#,
        )
        .unwrap();
        std::fs::write(dir.join("zaz.toml"), CONFIG).unwrap();

        let daemon = StartedDaemon::launch(&dir, &dir.join("zaz.toml"), &socket);

        Self {
            _daemon: daemon,
            _temp: temp,
            dir,
            socket,
        }
    }

    fn env(&self, extra: &[&str]) -> std::process::Output {
        let mut args = vec!["--socket", self.socket.to_str().unwrap(), "show-env"];
        args.extend_from_slice(extra);

        run_zaz(&self.dir, &args)
    }
}

#[test]
fn env_lists_key_names_and_sources_and_never_a_value() {
    let project = Project::start();

    let output = project.env(&[]);
    let stdout = stdout_string(&output);

    assert_eq!(output.status.code(), Some(0), "{}", stderr_string(&output));
    assert!(!stdout.contains("zz-val"), "{stdout}");
    assert!(stdout.starts_with("Loaded environment of the running config"));
    assert!(stdout.contains("group api (starts from the base environment)"));
    assert!(stdout.contains("settings env_file (base.env): sets BASE_KEY"));
    assert!(stdout
        .contains("group 'api' env_command (`cat group.json`): sets GROUP_KEY; unsets BASE_KEY"));
    assert!(stdout.contains("group 'api' env: sets INLINE_KEY"));
    assert!(stdout.contains("group 'api' task 'build' env_file (task.env): sets TASK_KEY"));
    assert!(
        stdout.contains("group 'api' service 'web' env_command (`printf ''`): produced no keys")
    );
    assert!(stdout.contains("group plain (starts from the daemon's environment)"));
}

#[test]
fn env_narrows_to_a_group_and_rejects_an_unknown_one() {
    let project = Project::start();

    let narrowed = stdout_string(&project.env(&["plain"]));
    assert!(narrowed.contains("group plain"));
    assert!(!narrowed.contains("group api"));

    let output = project.env(&["nope"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr_string(&output).contains("no group named 'nope'"));
}

/// Outside a workspace a `/` is part of a group's name. Catches a client that splits a name before
/// it knows what daemon it talks to.
#[test]
fn env_shows_a_group_whose_name_holds_a_slash() {
    let project = Project::start();

    let output = project.env(&["web/ui"]);
    let stdout = stdout_string(&output);

    assert_eq!(output.status.code(), Some(0), "{}", stderr_string(&output));
    assert!(stdout.contains("group web/ui"), "{stdout}");
    assert!(stdout.contains("SLASHED_KEY"), "{stdout}");
    assert!(!stdout.contains("group api"), "{stdout}");
}

#[test]
fn env_shows_a_refresh_failure_and_the_environment_still_running() {
    let project = Project::start();

    std::fs::write(project.dir.join("base.env"), "not a valid line\n").unwrap();

    let deadline = Instant::now() + Duration::from_secs(20);
    let stdout = loop {
        let stdout = stdout_string(&project.env(&[]));
        if stdout.contains("Environment refresh error") {
            break stdout;
        }
        assert!(
            Instant::now() < deadline,
            "no refresh error shown: {stdout}"
        );
        thread::sleep(Duration::from_millis(50));
    };

    assert!(stdout.contains("running on the previous environment"));
    assert!(stdout.contains("settings env_file (base.env): sets BASE_KEY"));
    assert!(!stdout.contains("zz-val"));
}

#[test]
fn env_without_a_daemon_exits_3_on_stdout() {
    let temp = TempDir::new().unwrap();
    let socket = temp.path().join("none.sock");

    let output = run_zaz(
        temp.path(),
        &["--socket", socket.to_str().unwrap(), "show-env"],
    );

    assert_eq!(output.status.code(), Some(3));
    assert!(stdout_string(&output).contains("no daemon running"));
}

/// Answer each request to `socket` as a daemon that predates `get_env`, and `identify` with
/// `identity`.
fn serve_old_daemon(socket: &Path, identity: ApiResponse) {
    let listener = UnixListener::bind(socket).unwrap();
    thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            let mut writer = stream.try_clone().unwrap();
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                let reply = if line.contains("identify") {
                    identity.clone()
                } else {
                    ApiResponse::error("invalid request: unknown variant `get_env`")
                };
                let reply = serde_json::to_string(&reply).unwrap();
                if writeln!(writer, "{reply}").is_err() {
                    break;
                }
            }
        }
    });
}

/// Catches advice that replaces the wrong daemon. `zaz restart` takes its config from the current
/// directory unless it is given one, so a `--socket` alone would load the config found there.
#[test]
fn the_advice_to_replace_an_older_daemon_names_its_socket_and_its_config() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path().canonicalize().unwrap();
    std::fs::write(dir.join("zaz.toml"), "").unwrap();
    std::fs::write(dir.join("other.toml"), "").unwrap();

    let single = ApiResponse::Identity {
        config_path: "/b dir/zaz.toml".to_string(),
    };
    let supervisor = ApiResponse::error(NOT_IN_WORKSPACE_MODE);
    let unknown = ApiResponse::error("invalid request: unknown variant `identify`");
    let socket_and = |config: &str| format!("run `zaz restart --socket old.sock {config}`");

    for (name, identity, flags, advice) in [
        (
            "single",
            &single,
            &["--socket"][..],
            socket_and("--config '/b dir/zaz.toml'"),
        ),
        (
            "given",
            &single,
            &["--config", "other.toml", "--socket"],
            socket_and("--config other.toml"),
        ),
        (
            "unknown",
            &unknown,
            &["--socket"],
            "run `zaz restart --socket old.sock` with the `--config` of its project".to_string(),
        ),
        (
            "supervisor",
            &supervisor,
            &["--socket"],
            "run `zaz restart --socket old.sock` with a `--config` for each of its projects"
                .to_string(),
        ),
    ] {
        let run_dir = dir.join(name);
        std::fs::create_dir(&run_dir).unwrap();
        std::fs::write(run_dir.join("other.toml"), "").unwrap();
        serve_old_daemon(&run_dir.join("old.sock"), identity.clone());

        let output = run_zaz(&run_dir, &[flags, &["old.sock", "show-env"]].concat());
        let stderr = stderr_string(&output);

        assert_eq!(output.status.code(), Some(1), "{name}: {stderr}");
        assert!(stderr.contains("too old"), "{name}: {stderr}");
        assert!(stderr.trim_end().ends_with(&advice), "{name}: {stderr}");
    }
}
