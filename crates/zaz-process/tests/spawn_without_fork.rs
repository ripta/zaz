//! On macOS a command killed between `fork` and `exec` looks like a failed command. So a task, a
//! service, a captured command, and a launched daemon start through `posix_spawn`, which forks
//! nothing. A service in a PTY starts through a helper.
//!
//! The count of forks is one for the whole process, so this file holds one test.

#![cfg(target_os = "macos")]

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tempfile::TempDir;
use zaz_process::{capture, use_pty_helper, CancelHandle, CaptureSpec, DaemonLauncher, Executor};

static FORKS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn count_fork() {
    FORKS.fetch_add(1, Ordering::SeqCst);
}

/// The starts that forked, by name.
#[derive(Default)]
struct Forked(Vec<String>);

impl Forked {
    /// Run `start`, and note `what` when it forked.
    fn note<T>(&mut self, what: String, start: impl FnOnce() -> T) -> T {
        let before = FORKS.load(Ordering::SeqCst);
        let started = start();
        if FORKS.load(Ordering::SeqCst) != before {
            self.0.push(what);
        }

        started
    }
}

/// Write an executable script at `path`.
fn script(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;

    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Start `shell` as a task, as a service on pipes, and as a captured command. Each has to start
/// exactly when `starts` says so.
async fn on_pipes(
    forked: &mut Forked,
    case: &str,
    shell: &str,
    dir: &Path,
    env: &HashMap<OsString, OsString>,
    starts: bool,
) {
    let executor = Executor::new(Some(shell.to_string()))
        .with_working_dir(dir.display().to_string())
        .with_env(env.clone());

    let task = forked.note(format!("a task under {case}"), || {
        executor.spawn_streaming("true")
    });
    match task {
        Ok(run) => {
            let output = run.collect().await.unwrap();
            assert!(starts, "a task started under {case}");
            assert_eq!(output.end.exit_code, Some(0), "{case}: {output:?}");
        }
        Err(e) => assert!(!starts, "a task under {case}: {e}"),
    }

    let service = forked.note(format!("a service under {case}"), || {
        executor.spawn("true", false)
    });
    assert_eq!(service.is_ok(), starts, "a service under {case}");

    let captured = forked.note(format!("a captured command under {case}"), || {
        capture(
            &CaptureSpec {
                shell,
                command: "true",
                working_dir: dir,
                env,
                timeout: Duration::from_secs(10),
                max_stdout: 1024,
                max_stderr: 1024,
            },
            &CancelHandle::new(),
        )
    });
    assert_eq!(
        captured.is_ok_and(|captured| captured.status.success()),
        starts,
        "a captured command under {case}"
    );
}

/// Start `shell` as a service in a PTY, which needs a terminal to be had.
fn in_a_pty(
    forked: &mut Forked,
    case: &str,
    shell: &str,
    dir: &Path,
    env: &HashMap<OsString, OsString>,
    starts: bool,
) {
    let executor = Executor::new(Some(shell.to_string()))
        .with_working_dir(dir.display().to_string())
        .with_env(env.clone());
    let service = forked.note(format!("a service in a PTY under {case}"), || {
        executor.spawn("echo ran", true)
    });

    match service {
        Ok(child) => {
            let mut said = String::new();
            let mut reader = child.try_clone_reader().unwrap();
            let _ = reader.read_to_string(&mut said);
            assert!(starts, "a service in a PTY started under {case}");
            assert_eq!(said, "ran\r\n", "{case}");
        }
        Err(e) => assert!(!starts, "a service in a PTY under {case}: {e}"),
    }
}

#[tokio::test]
async fn nothing_forks_whatever_the_shell_and_path_are() {
    // SAFETY: the handler only adds to an atomic, which is safe in any context.
    let registered = unsafe { libc::pthread_atfork(Some(count_fork), None, None) };
    assert_eq!(registered, 0);

    let temp = TempDir::new().unwrap();
    let dir = temp.path().canonicalize().unwrap();
    script(&dir.join("mysh"), "#!/bin/sh\nexec /bin/sh \"$@\"\n");
    script(&dir.join("rel/mysh"), "#!/bin/sh\nexec /bin/sh \"$@\"\n");
    script(&dir.join("plain/mysh"), "exec /bin/sh \"$@\"\n");
    script(&dir.join("broken/mysh"), "#!/nonexistent/interpreter\n");

    let env = |path: &str| HashMap::from([(OsString::from("PATH"), OsString::from(path))]);
    let at = |name: &str| dir.join(name).display().to_string();
    let usual = env("/usr/bin:/bin");
    let mut forked = Forked::default();

    for (case, shell, env, starts) in [
        ("a path", "/bin/sh", usual.clone(), true),
        ("a bare name", "sh", usual.clone(), true),
        ("a relative path", "./mysh", usual.clone(), true),
        ("a relative entry of PATH", "mysh", env("rel:/bin"), true),
        ("an empty entry of PATH", "mysh", env(":/bin"), true),
        (
            "a relative entry before the match",
            "sh",
            env("no:/bin"),
            true,
        ),
        ("no PATH", "sh", HashMap::new(), true),
        ("a name found nowhere", "mysh", usual.clone(), false),
        ("an empty name", "", usual.clone(), false),
        (
            "a first match that cannot start",
            "mysh",
            { env(&format!("{}:{}", at("broken"), at("rel"))) },
            true,
        ),
        (
            "only a match that cannot start",
            "mysh",
            env(&at("broken")),
            false,
        ),
        ("a script with no #! line", "mysh", env(&at("plain")), true),
    ] {
        on_pipes(&mut forked, case, shell, &dir, &env, starts).await;
    }

    for lifeline in [false, true] {
        let mut launcher = DaemonLauncher::new("/bin/sh", dir.join("output.log"));
        launcher.args(["-c", "true"]);
        if lifeline {
            launcher.lifeline();
        }

        let mut daemon = forked
            .note(format!("a daemon, lifeline {lifeline}"), || {
                launcher.launch()
            })
            .unwrap();
        daemon.kill().unwrap();
    }

    // The rules for the shell of a PTY differ. It passes over no file that it can execute.
    use_pty_helper(env!("CARGO_BIN_EXE_zaz-test-pty-helper"));
    for (case, shell, env, starts) in [
        ("a path", "/bin/sh", usual.clone(), true),
        ("a bare name", "sh", usual.clone(), true),
        ("a relative path", "./mysh", usual.clone(), true),
        ("a relative entry of PATH", "mysh", env("rel:/bin"), true),
        ("an empty entry of PATH", "mysh", env(":/bin"), true),
        ("no PATH", "sh", HashMap::new(), false),
        ("a name found nowhere", "mysh", usual.clone(), false),
        (
            "a first match that cannot start",
            "mysh",
            env(&format!("{}:{}", at("broken"), at("rel"))),
            false,
        ),
        ("a script with no #! line", "mysh", env(&at("plain")), true),
    ] {
        in_a_pty(&mut forked, case, shell, &dir, &env, starts);
    }

    assert_eq!(forked.0, Vec::<String>::new());
}
