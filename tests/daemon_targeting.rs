mod support;

use std::path::{Path, PathBuf};
use support::{run_zaz, stderr_string, stdout_string};
use tempfile::TempDir;

/// A project directory holding a config and a `.zaz/` directory, so the derived
/// socket stays inside the temp tree instead of the user's state directory.
struct Project {
    dir: PathBuf,
    config: PathBuf,
    socket: PathBuf,
}

/// The temp directory with symlinks resolved. On macOS `TempDir` hands back a
/// `/var/...` path while the daemon reports the `/private/var/...` it canonicalizes
/// to, so every expected path in this file is built from the resolved root.
fn root(temp: &TempDir) -> PathBuf {
    temp.path().canonicalize().unwrap()
}

fn project_with(temp: &TempDir, filename: &str, contents: &str) -> Project {
    let dir = root(temp).join("project");
    let zaz_dir = dir.join(".zaz");
    std::fs::create_dir_all(&zaz_dir).unwrap();

    let config = dir.join(filename);
    std::fs::write(&config, contents).unwrap();

    Project {
        dir,
        config,
        socket: zaz_dir.join("daemon.sock"),
    }
}

fn project(temp: &TempDir) -> Project {
    project_with(temp, "zaz.toml", "")
}

fn nested_dir(project: &Project) -> PathBuf {
    let nested = project.dir.join("a/b/c");
    std::fs::create_dir_all(&nested).unwrap();
    nested
}

fn dir_outside(temp: &TempDir) -> PathBuf {
    let outside = root(temp).join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    outside
}

fn text_of(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[test]
fn restart_group_discovers_project_socket_from_nested_directory() {
    let temp = TempDir::new().unwrap();
    let project = project(&temp);
    let nested = nested_dir(&project);

    let output = run_zaz(&nested, &["restart-group", "--all"]);
    let stderr = stderr_string(&output);

    assert_eq!(output.status.code(), Some(1));
    assert!(stderr.contains(&format!(
        "no daemon running for {}",
        text_of(&project.config)
    )));
    assert!(stderr.contains(&format!("     socket: {}", text_of(&project.socket))));
    assert!(!stderr.contains("could not resolve daemon socket"));
}

#[test]
fn restart_group_uses_explicit_socket_outside_any_project() {
    let temp = TempDir::new().unwrap();
    let current_dir = dir_outside(&temp);

    let explicit_socket = root(&temp).join("explicit.sock");
    let explicit_socket_string = text_of(&explicit_socket);
    let output = run_zaz(
        &current_dir,
        &[
            "--socket",
            &explicit_socket_string,
            "restart-group",
            "--all",
        ],
    );
    let stderr = stderr_string(&output);

    assert_eq!(output.status.code(), Some(1));
    assert!(stderr.contains(&format!("no daemon running at {explicit_socket_string}")));
    assert!(!stderr.contains("could not resolve daemon socket"));
}

#[test]
fn restart_group_errors_with_actionable_message_outside_project() {
    let temp = TempDir::new().unwrap();
    let current_dir = dir_outside(&temp);

    let output = run_zaz(&current_dir, &["restart-group", "--all"]);
    let stderr = stderr_string(&output);

    assert!(!output.status.success());
    assert!(stderr.contains("could not resolve daemon socket from"));
    assert!(stderr.contains(current_dir.to_string_lossy().as_ref()));
    assert!(stderr.contains("--socket <PATH>"));
}

#[test]
fn restart_group_discovers_json_project_when_toml_is_absent() {
    let temp = TempDir::new().unwrap();
    let project = project_with(&temp, "zaz.json", "{}");
    let nested = nested_dir(&project);

    let output = run_zaz(&nested, &["restart-group", "--all"]);
    let stderr = stderr_string(&output);

    assert_eq!(output.status.code(), Some(1));
    assert!(stderr.contains(&format!(
        "no daemon running for {}",
        text_of(&project.config)
    )));
    assert!(stderr.contains(&format!("     socket: {}", text_of(&project.socket))));
    assert!(!stderr.contains("could not resolve daemon socket"));
}

#[test]
fn no_daemon_block_explains_nothing_for_an_explicit_socket() {
    let temp = TempDir::new().unwrap();
    let current_dir = dir_outside(&temp);
    let socket = text_of(&root(&temp).join("explicit.sock"));

    let output = run_zaz(&current_dir, &["--socket", &socket, "status"]);
    let stdout = stdout_string(&output);

    assert_eq!(output.status.code(), Some(3));
    assert_eq!(
        stdout,
        format!(
            "Client version: {}\nno daemon running at {socket}\n       hint: start one with `zaz start --socket {socket}`, with a `--config` for each of its projects\n",
            env!("CARGO_PKG_VERSION")
        )
    );
}

#[test]
fn no_daemon_block_shows_the_socket_for_a_config_the_operator_named() {
    let temp = TempDir::new().unwrap();
    let project = project(&temp);
    let current_dir = dir_outside(&temp);

    let output = run_zaz(
        &current_dir,
        &["--config", &text_of(&project.config), "status"],
    );
    let stdout = stdout_string(&output);

    assert_eq!(output.status.code(), Some(3));
    assert_eq!(
        stdout,
        format!(
            "Client version: {}\nno daemon running for {}\n     socket: {}\n       hint: start one with `zaz start --config {}`\n",
            env!("CARGO_PKG_VERSION"),
            text_of(&project.config),
            text_of(&project.socket),
            text_of(&project.config)
        )
    );
}

#[test]
fn no_daemon_block_stays_quiet_about_a_config_in_the_current_directory() {
    let temp = TempDir::new().unwrap();
    let project = project(&temp);

    let output = run_zaz(&project.dir, &["status"]);
    let stdout = stdout_string(&output);

    assert_eq!(output.status.code(), Some(3));
    assert_eq!(
        stdout,
        format!(
            "Client version: {}\nno daemon running for {}\n     socket: {}\n       hint: start one with `zaz start`\n",
            env!("CARGO_PKG_VERSION"),
            text_of(&project.config),
            text_of(&project.socket)
        )
    );
}

#[test]
fn no_daemon_block_explains_a_config_found_by_the_upward_walk() {
    let temp = TempDir::new().unwrap();
    let project = project(&temp);
    let nested = nested_dir(&project);

    let output = run_zaz(&nested, &["status"]);
    let stdout = stdout_string(&output);

    assert_eq!(output.status.code(), Some(3));
    assert_eq!(
        stdout,
        format!(
            "Client version: {}\nno daemon running for {}\n     socket: {}\n     config: found by searching upward from the current directory\n       hint: start one with `zaz start`\n",
            env!("CARGO_PKG_VERSION"),
            text_of(&project.config),
            text_of(&project.socket)
        )
    );
}

#[test]
fn stop_prints_the_block_without_a_hint_and_exits_zero() {
    let temp = TempDir::new().unwrap();
    let project = project(&temp);
    let nested = nested_dir(&project);

    let output = run_zaz(&nested, &["stop"]);
    let stdout = stdout_string(&output);

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        stdout,
        format!(
            "no daemon running for {}\n     socket: {}\n     config: found by searching upward from the current directory\n",
            text_of(&project.config),
            text_of(&project.socket)
        )
    );
}

#[test]
fn reload_reports_the_block_on_stderr_under_the_error_prefix() {
    let temp = TempDir::new().unwrap();
    let project = project(&temp);
    let nested = nested_dir(&project);

    let output = run_zaz(&nested, &["reload"]);
    let stderr = stderr_string(&output);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr,
        format!(
            "Error: no daemon running for {}\n     socket: {}\n     config: found by searching upward from the current directory\n       hint: start one with `zaz start`\n",
            text_of(&project.config),
            text_of(&project.socket)
        )
    );
}

/// Catches a hint that drops a flag, or that prints the resolved path in place of the typed one. A
/// bare `zaz start` here would start the project in the current directory.
#[test]
fn the_start_hint_repeats_a_config_as_it_was_typed() {
    let temp = TempDir::new().unwrap();
    let current = project(&temp);
    let other = root(&temp).join("b dir");
    std::fs::create_dir_all(other.join(".zaz")).unwrap();
    std::fs::write(other.join("zaz.toml"), "").unwrap();

    let output = run_zaz(&current.dir, &["status", "--config", "../b dir/zaz.toml"]);
    let stdout = stdout_string(&output);

    assert_eq!(output.status.code(), Some(3));
    assert!(
        stdout.ends_with("       hint: start one with `zaz start --config '../b dir/zaz.toml'`\n"),
        "{stdout}"
    );
}

/// Catches a command that prints the hint without the flags it was given. `status` and `show-env`
/// print it on stdout, and the rest on stderr.
#[test]
fn every_start_hint_repeats_both_flags() {
    let temp = TempDir::new().unwrap();
    let project = project(&temp);

    for (command, code) in [
        (&["status"][..], 3),
        (&["show-env"], 3),
        (&["reload"], 1),
        (&["restart-group", "--all"], 1),
        (&["restart-process", "web", "server"], 1),
    ] {
        let flags = ["--config", "zaz.toml", "--socket", "other.sock"];
        for args in [[&flags[..], command].concat(), [command, &flags].concat()] {
            let output = run_zaz(&project.dir, &args);
            let text = stdout_string(&output) + &stderr_string(&output);

            assert_eq!(output.status.code(), Some(code), "{args:?}: {text}");
            assert!(
                text.ends_with(
                    "       hint: start one with `zaz start --socket other.sock --config zaz.toml`\n"
                ),
                "{args:?}: {text}"
            );
        }
    }
}

/// A workspace root below another project, with a member in it. The walk that looks for a config
/// alone passes the workspace and reaches the outer project.
struct NestedWorkspace {
    outer: Project,
    root: PathBuf,
    socket: PathBuf,
    member: Project,
}

fn workspace_below_a_project(temp: &TempDir) -> NestedWorkspace {
    let outer = project(temp);
    let root = outer.dir.join("ws");
    let zaz_dir = root.join(".zaz");
    std::fs::create_dir_all(&zaz_dir).unwrap();

    let dir = root.join("api");
    let member_zaz_dir = dir.join(".zaz");
    std::fs::create_dir_all(&member_zaz_dir).unwrap();
    let config = dir.join("zaz.toml");
    std::fs::write(&config, "").unwrap();

    NestedWorkspace {
        outer,
        root,
        socket: zaz_dir.join("daemon.sock"),
        member: Project {
            dir,
            config,
            socket: member_zaz_dir.join("daemon.sock"),
        },
    }
}

/// Catches a control command that passes a workspace root and acts on the project above it, such as
/// a `stop` that stops another project's daemon.
#[test]
fn every_control_command_at_a_workspace_root_addresses_its_supervisor() {
    let temp = TempDir::new().unwrap();
    let ws = workspace_below_a_project(&temp);

    for (args, code) in [
        (&["status"][..], 3),
        (&["stop"], 0),
        (&["reload"], 1),
        (&["show-env", "api/web"], 3),
        (&["restart-group", "--all"], 1),
        (&["restart-process", "api/web", "server"], 1),
    ] {
        let output = run_zaz(&ws.root, args);
        let text = stdout_string(&output) + &stderr_string(&output);

        assert_eq!(output.status.code(), Some(code), "{args:?}: {text}");
        assert!(
            text.contains(&format!(
                "no daemon running for the workspace at {}\n     socket: {}\n",
                text_of(&ws.root),
                text_of(&ws.socket)
            )),
            "{args:?}: {text}"
        );
        assert!(
            !text.contains(&text_of(&ws.outer.config)),
            "{args:?}: {text}"
        );
    }
}

#[test]
fn no_daemon_block_explains_a_workspace_found_by_the_upward_walk() {
    let temp = TempDir::new().unwrap();
    let ws = workspace_below_a_project(&temp);
    let nested = ws.root.join("notes/today");
    std::fs::create_dir_all(&nested).unwrap();

    let output = run_zaz(&nested, &["status"]);

    assert_eq!(output.status.code(), Some(3));
    assert_eq!(
        stdout_string(&output),
        format!(
            "Client version: {}\nno daemon running for the workspace at {}\n     socket: {}\n  workspace: found by searching upward from the current directory\n       hint: start one with `zaz start`, with a `--config` for each of its projects\n",
            env!("CARGO_PKG_VERSION"),
            text_of(&ws.root),
            text_of(&ws.socket)
        )
    );
}

/// Catches a walk that prefers a workspace to a nearer config.
#[test]
fn a_command_below_a_workspace_member_addresses_the_member() {
    let temp = TempDir::new().unwrap();
    let ws = workspace_below_a_project(&temp);
    let nested = nested_dir(&ws.member);

    let output = run_zaz(&nested, &["status"]);
    let stdout = stdout_string(&output);

    assert_eq!(output.status.code(), Some(3));
    assert!(
        stdout.contains(&format!(
            "no daemon running for {}\n     socket: {}\n",
            text_of(&ws.member.config),
            text_of(&ws.member.socket)
        )),
        "{stdout}"
    );
}

/// Catches a restart that replaces the daemon of the project above a workspace. An explicit socket
/// does not help, since the config would still come from that project.
#[test]
fn restart_at_a_workspace_root_asks_for_the_configs() {
    let temp = TempDir::new().unwrap();
    let ws = workspace_below_a_project(&temp);
    let socket = text_of(&ws.socket);

    for args in [&["restart"][..], &["--socket", &socket, "restart"]] {
        let output = run_zaz(&ws.root, args);

        // A restart that went ahead has started a daemon, which would outlive a failed assertion.
        let started = ws.outer.socket.exists() || ws.socket.exists();
        for socket in [&ws.outer.socket, &ws.socket] {
            run_zaz(&ws.root, &["--socket", &text_of(socket), "stop"]);
        }

        assert!(!started, "{args:?} started a daemon");
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert_eq!(
            stderr_string(&output),
            format!(
                "Error: {} is a workspace root, and `zaz restart` does not know its projects\n       hint: pass a `--config` for each project, or run this command from a project directory\n",
                text_of(&ws.root)
            ),
            "{args:?}"
        );
    }
}

/// `zaz mcp` serves one project unless it is given a socket. Catches one that picks up a supervisor
/// from the walk.
#[test]
fn mcp_at_a_workspace_root_does_not_pick_up_its_supervisor() {
    let temp = TempDir::new().unwrap();
    let root = root(&temp).join("ws");
    std::fs::create_dir_all(root.join(".zaz")).unwrap();

    let output = run_zaz(&root, &["mcp"]);
    let stderr = stderr_string(&output);

    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("could not resolve daemon socket from"),
        "{stderr}"
    );
}
