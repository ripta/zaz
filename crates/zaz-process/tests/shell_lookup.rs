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

/// The kernel names a script by the path it was started with. On macOS that is the full path, since
/// a relative one cannot be combined with a working directory there without a fork.
#[tokio::test]
async fn a_script_used_as_the_shell_by_a_relative_path_sees_its_full_path_on_macos() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path().canonicalize().unwrap();
    script(&dir.join("sh"), "#!/bin/sh\necho \"$0\"");
    script(&dir.join("rel/plain"), "echo \"$0\"");
    let seen = |relative: &str, full: &str| {
        Ok(if cfg!(target_os = "macos") {
            dir.join(full).display().to_string()
        } else {
            relative.to_string()
        })
    };

    let by_path = run("./sh", &dir, "/bin", "true").await;
    assert_eq!(by_path, seen("./sh", "sh"));

    let by_name = run("plain", &dir, "rel", "true").await;
    assert_eq!(by_name, seen("rel/plain", "rel/plain"));
}

/// A binary is told the name as configured, however it was found.
#[tokio::test]
async fn a_binary_used_as_the_shell_by_a_relative_path_is_called_as_configured() {
    let dir = TempDir::new().unwrap();
    std::os::unix::fs::symlink("/bin/sh", dir.path().join("mysh")).unwrap();

    for shell in ["./mysh", ".//mysh", ".././mysh"] {
        let working_dir = match shell {
            ".././mysh" => dir.path().join("sub"),
            _ => dir.path().to_path_buf(),
        };
        std::fs::create_dir_all(&working_dir).unwrap();

        let said = run(shell, &working_dir, "/bin", "echo \"$0\"").await;

        assert_eq!(said, Ok(shell.to_string()));
    }
}

/// An empty entry of `PATH` is the command's directory.
#[tokio::test]
async fn an_empty_entry_of_the_path_is_the_working_directory() {
    let dir = TempDir::new().unwrap();
    script(&dir.path().join("myshell"), "#!/bin/sh\necho here");

    for path in ["", ":/bin", "/nonexistent::/bin", "/nonexistent:"] {
        let said = run("myshell", dir.path(), path, "true").await;

        assert_eq!(said, Ok("here".to_string()), "{path:?}");
    }
}

/// Catches a search that reports the last thing it met in place of the file it was refused.
#[tokio::test]
async fn a_refused_file_outranks_a_name_not_found_later() {
    let dir = TempDir::new().unwrap();
    let at = |name: &str| dir.path().join(name).display().to_string();
    std::fs::create_dir_all(at("plain")).unwrap();
    std::fs::write(at("plain/myshell"), "").unwrap();
    script(
        &dir.path().join("broken/myshell"),
        "#!/nonexistent/interpreter",
    );

    let both = format!("{}:{}:/nonexistent", at("plain"), at("broken"));
    assert_eq!(
        run("myshell", dir.path(), &both, "true").await,
        Err(ErrorKind::PermissionDenied)
    );
    assert_eq!(
        run("myshell", dir.path(), &at("broken"), "true").await,
        Err(ErrorKind::NotFound)
    );
}

/// What a failed start says, on pipes and in a PTY. The PTY needs a terminal, so that half fails
/// where none can be opened.
#[tokio::test]
async fn a_start_that_fails_says_why() {
    let dir = TempDir::new().unwrap();
    let at = |name: &str| dir.path().join(name).display().to_string();
    std::fs::write(at("refused"), "").unwrap();
    let long = "x".repeat(4 * 1024 * 1024);
    let message = |shell: &str, working_dir: &str, command: &str, use_pty: bool| {
        Executor::new(Some(shell.to_string()))
            .with_working_dir(working_dir.to_string())
            .with_env(env("/usr/bin:/bin"))
            .spawn(command, use_pty)
            .map_or_else(|e| e.to_string(), |_| "it started".to_string())
    };
    let here = dir.path().to_str().unwrap();

    let missing = "failed to spawn process: No such file or directory (os error 2)";
    let refused = "failed to spawn process: Permission denied (os error 13)";
    let no_dir = format!(
        "failed to spawn process: working directory {} is not a directory",
        at("gone")
    );
    let nul = "failed to spawn process: nul byte found in provided data";
    let too_long = "failed to spawn process: Argument list too long (os error 7)";
    for (shell, working_dir, command, said) in [
        ("no-such-shell", here, "true", missing),
        ("./no-such-shell", here, "true", missing),
        (&at("no-such-shell"), here, "true", missing),
        ("./refused", here, "true", refused),
        (&at("refused"), here, "true", refused),
        ("sh", &at("gone"), "true", &no_dir),
        ("./refused", &at("gone"), "true", &no_dir),
        ("sh", here, "a\0b", nul),
        ("s\0h", here, "true", nul),
        ("sh", here, &long, too_long),
    ] {
        assert_eq!(message(shell, working_dir, command, false), said, "{shell}");
    }

    let nul = "failed to allocate PTY: nul byte found in provided data";
    for (shell, working_dir, command, said) in [
        ("sh", at("gone").as_str(), "true", no_dir.as_str()),
        ("/bin/sh", here, "a\0b", nul),
    ] {
        assert_eq!(message(shell, working_dir, command, true), said, "{shell}");
    }
    for (shell, reason) in [
        ("no-such-shell", "No viable candidates found in PATH"),
        ("./no-such-shell", "because it does not exist"),
        (
            &at("no-such-shell"),
            "because it doesn't exist on the filesystem",
        ),
        ("./refused", "because it is not executable"),
        (&at("refused"), "because it is not executable"),
        (here, "because it is a directory"),
    ] {
        let said = message(shell, here, "true", true);
        assert!(
            said.starts_with("failed to allocate PTY: Unable to spawn ") && said.contains(reason),
            "{shell}: {said}"
        );
    }
}
