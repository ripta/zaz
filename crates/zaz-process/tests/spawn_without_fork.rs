//! On macOS a command killed between `fork` and `exec` looks like a failed command. So a task, a
//! service on pipes, and a captured command start through `posix_spawn`, which forks nothing.
//!
//! The count of forks is one for the whole process, so this file holds one test.

#![cfg(target_os = "macos")]

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use zaz_process::{capture, CancelHandle, CaptureSpec, Executor};

static FORKS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn count_fork() {
    FORKS.fetch_add(1, Ordering::SeqCst);
}

#[tokio::test]
async fn no_command_on_pipes_forks_whether_the_shell_is_a_path_or_a_bare_name() {
    // SAFETY: the handler only adds to an atomic, which is safe in any context.
    let registered = unsafe { libc::pthread_atfork(Some(count_fork), None, None) };
    assert_eq!(registered, 0);

    let dir = tempfile::TempDir::new().unwrap();
    let mut forked = Vec::new();

    for shell in ["/bin/sh", "sh"] {
        let executor = Executor::new(Some(shell.to_string()))
            .with_working_dir(dir.path().display().to_string());

        let before = FORKS.load(Ordering::SeqCst);
        let output = executor.run("true").await.unwrap();
        assert_eq!(output.end.exit_code, Some(0));
        if FORKS.load(Ordering::SeqCst) != before {
            forked.push(format!("a task under {shell}"));
        }

        let before = FORKS.load(Ordering::SeqCst);
        let _service = executor.spawn("true", false).unwrap();
        if FORKS.load(Ordering::SeqCst) != before {
            forked.push(format!("a service under {shell}"));
        }

        let before = FORKS.load(Ordering::SeqCst);
        let captured = capture(
            &CaptureSpec {
                shell,
                command: "true",
                working_dir: Path::new(dir.path()),
                env: executor.env(),
                timeout: Duration::from_secs(10),
                max_stdout: 1024,
                max_stderr: 1024,
            },
            &CancelHandle::new(),
        )
        .unwrap();
        assert!(captured.status.success());
        if FORKS.load(Ordering::SeqCst) != before {
            forked.push(format!("a captured command under {shell}"));
        }
    }

    assert_eq!(forked, Vec::<String>::new());
}
