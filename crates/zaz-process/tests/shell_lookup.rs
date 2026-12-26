//! Which binary a shell's name runs, and what it is told, for a task, a service on pipes, and a
//! captured command.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use tempfile::TempDir;
use tokio::io::AsyncReadExt;
use zaz_process::{capture, CancelHandle, CaptureSpec, Executor, ProcessError};

/// Write an executable script at `path`.
///
/// A child does the writing. A descriptor open for writing in this process could be carried into
/// another test's child, and the script could then not be executed.
fn script(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let status = Command::new("/bin/sh")
        .args(["-c", "printf '%s\\n' \"$2\" > \"$1\" && chmod 755 \"$1\""])
        .arg("sh")
        .arg(path)
        .arg(text)
        .status()
        .unwrap();
    assert!(status.success());
}

fn env(path: &str) -> HashMap<OsString, OsString> {
    HashMap::from([(OsString::from("PATH"), OsString::from(path))])
}

/// What `command` prints under `shell`, the same through all three ways of running it.
async fn run(
    shell: &str,
    working_dir: &Path,
    path: &str,
    command: &str,
) -> Result<String, ErrorKind> {
    let executor = Executor::new(Some(shell.to_string()))
        .with_working_dir(working_dir.display().to_string())
        .with_env(env(path));
    let kind = |e: ProcessError| match e {
        ProcessError::Spawn(e) => e.kind(),
        other => panic!("not a spawn error: {other}"),
    };

    let task = executor
        .run(command)
        .await
        .map(|output| output.stdout.join("\n"))
        .map_err(kind);

    let service = match executor.spawn(command, false) {
        Ok(mut child) => {
            let mut said = String::new();
            let mut stdout = child.take_pipes().unwrap().stdout.unwrap();
            stdout.read_to_string(&mut said).await.unwrap();
            Ok(said.trim_end().to_string())
        }
        Err(e) => Err(kind(e)),
    };

    let captured = capture(
        &CaptureSpec {
            shell,
            command,
            working_dir,
            env: executor.env(),
            timeout: Duration::from_secs(30),
            max_stdout: 4096,
            max_stderr: 4096,
        },
        &CancelHandle::new(),
    )
    .map(|captured| {
        String::from_utf8_lossy(&captured.stdout)
            .trim_end()
            .to_string()
    })
    .map_err(|e| match e {
        zaz_process::CaptureError::Spawn(e) => e.kind(),
        other => panic!("not a spawn error: {other}"),
    });

    assert_eq!(service, task, "a service and a task differ");
    assert_eq!(captured, task, "a captured command and a task differ");

    task
}

/// The shell is told its bare name as `$0`, whatever file that name was found at.
#[tokio::test]
async fn a_bare_name_is_what_the_shell_is_called() {
    let dir = TempDir::new().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::os::unix::fs::symlink("/bin/sh", bin.join("myshell")).unwrap();

    let said = run(
        "myshell",
        dir.path(),
        &bin.display().to_string(),
        "echo \"$0\"",
    )
    .await;

    assert_eq!(said, Ok("myshell".to_string()));
}

/// Catches a lookup that takes the first file of the name, whether or not it can be executed.
#[tokio::test]
async fn a_name_is_taken_from_the_first_entry_of_the_path_that_can_run_it() {
    let dir = TempDir::new().unwrap();
    let at = |name: &str| dir.path().join(name);
    std::fs::create_dir_all(at("plain")).unwrap();
    std::fs::write(at("plain/myshell"), "").unwrap();
    std::fs::create_dir_all(at("directory/myshell")).unwrap();
    script(
        &at("broken/myshell"),
        "#!/nonexistent/interpreter\necho broken",
    );
    script(&at("good/myshell"), "#!/bin/sh\necho good");
    script(&at("later/myshell"), "#!/bin/sh\necho later");
    let path = ["absent", "plain", "directory", "broken", "good", "later"]
        .map(|entry| at(entry).display().to_string())
        .join(":");

    let said = run("myshell", dir.path(), &path, "true").await;

    assert_eq!(said, Ok("good".to_string()));
}

/// A relative entry is relative to the command's directory, not to zaz's.
#[tokio::test]
async fn a_relative_entry_of_the_path_is_searched_from_the_working_directory() {
    let dir = TempDir::new().unwrap();
    script(&dir.path().join("rel/myshell"), "#!/bin/sh\necho relative");
    script(&dir.path().join("abs/myshell"), "#!/bin/sh\necho absolute");
    let path = format!("rel:{}", dir.path().join("abs").display());

    let said = run("myshell", dir.path(), &path, "true").await;

    assert_eq!(said, Ok("relative".to_string()));
}

/// A wrapper with no `#!` line is run by `/bin/sh`, named by its path or found on `PATH`. Catches
/// a start that hands it to the kernel alone, which refuses it.
#[tokio::test]
async fn a_shell_that_is_a_script_without_an_interpreter_line_still_runs() {
    let dir = TempDir::new().unwrap();
    let wrapper = dir.path().join("myshell");
    script(&wrapper, "echo wrapped \"$2\"");

    for shell in [wrapper.to_str().unwrap(), "myshell"] {
        let said = run(shell, dir.path(), &dir.path().display().to_string(), "cmd").await;

        assert_eq!(said, Ok("wrapped cmd".to_string()), "{shell}");
    }
}

/// Catches a lookup that passes over the file and reports the name as not found.
#[tokio::test]
async fn a_name_found_only_as_a_file_that_cannot_be_run_is_refused() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("myshell"), "echo no\n").unwrap();

    let said = run(
        "myshell",
        dir.path(),
        &dir.path().display().to_string(),
        "true",
    )
    .await;

    assert_eq!(said, Err(ErrorKind::PermissionDenied));
}

#[tokio::test]
async fn a_name_found_nowhere_is_not_found() {
    let dir = TempDir::new().unwrap();

    let said = run(
        "no-such-shell",
        dir.path(),
        &dir.path().display().to_string(),
        "true",
    )
    .await;

    assert_eq!(said, Err(ErrorKind::NotFound));
}
