//! On macOS zaz starts a shell named by a relative path by its full path, and says so once.

#![cfg(target_os = "macos")]

mod support;

use std::os::unix::fs::PermissionsExt;

use support::{run_zaz, stderr_string, stdout_string};
use tempfile::TempDir;

/// Run two tasks and an `env_command` under `shell`, and return what the console said.
fn console(temp: &TempDir, shell: &str) -> String {
    std::fs::write(
        temp.path().join("zaz.toml"),
        format!(
            r#"
[settings]
shell = "{shell}"
env_command = "echo '{{}}'"

[[group]]
name = "g"

[[group.task]]
name = "one"
command = "true"

[[group.task]]
name = "two"
command = "true"
"#
        ),
    )
    .unwrap();

    let output = run_zaz(temp.path(), &["run-tasks"]);
    let said = stdout_string(&output);
    assert!(
        output.status.success(),
        "{said}\n{}",
        stderr_string(&output)
    );

    said
}

/// Catches a line that is missing, that names the wrong path, or that comes with every command.
#[test]
fn a_relative_shell_is_logged_once_with_the_full_path_it_starts_by() {
    let temp = TempDir::new().unwrap();
    let wrapper = temp.path().join("wrapper");
    std::fs::write(
        &wrapper,
        "#!/bin/sh\necho \"called $0\" >&2\nexec /bin/sh \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let full = temp.path().canonicalize().unwrap().join("wrapper");

    let said = console(&temp, "./wrapper");

    let lines: Vec<&str> = said
        .lines()
        .filter(|line| line.contains("starting the shell by its full path"))
        .collect();
    assert_eq!(lines.len(), 1, "{said}");
    assert!(lines[0].contains("INFO"), "{said}");
    assert!(lines[0].contains("shell=./wrapper"), "{said}");

    // The path in the line is the one the script saw.
    let seen = said
        .lines()
        .find_map(|line| line.split_once("called ").map(|(_, seen)| seen.trim()))
        .unwrap_or_else(|| panic!("the wrapper never ran: {said}"));
    assert_eq!(
        std::path::Path::new(seen).canonicalize().unwrap(),
        full,
        "{said}"
    );
    assert!(lines[0].contains(seen), "{said}");
}

/// Catches a line about a shell whose path zaz did not change.
#[test]
fn an_ordinary_shell_is_not_logged() {
    let temp = TempDir::new().unwrap();

    for shell in ["/bin/sh", "sh"] {
        let said = console(&temp, shell);

        assert!(!said.contains("full path"), "{shell}: {said}");
    }
}
