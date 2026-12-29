//! The start of a command in a PTY: its error when the shell cannot run, its environment, and what
//! happens without a helper.
//!
//! On macOS a command starts through a helper program, and without one through a fork. Both have
//! to look the same, so the tests go through both and count the forks. The helper and the count are
//! those of the whole process, so one test runs at a time. Elsewhere every start forks.
//!
//! These tests need a PTY, and fail where none can be opened.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Read;
use std::os::unix::ffi::OsStringExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, Once, PoisonError};

use tempfile::TempDir;
use zaz_process::{use_pty_helper, ManagedChild};

const HELPER: &str = env!("CARGO_BIN_EXE_zaz-test-pty-helper");

static FORKS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn count_fork() {
    FORKS.fetch_add(1, Ordering::SeqCst);
}

fn alone() -> MutexGuard<'static, ()> {
    static ALONE: Mutex<()> = Mutex::new(());
    static COUNTED: Once = Once::new();

    COUNTED.call_once(|| {
        // SAFETY: the handler only adds to an atomic, which is safe in any context.
        let registered = unsafe { libc::pthread_atfork(Some(count_fork), None, None) };
        assert_eq!(registered, 0);
    });

    ALONE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Write an executable script at `path`. A child does the writing, so that no other child holds the
/// script open for writing when it is to run.
fn script(path: &Path, text: &str) {
    let status = Command::new("/bin/sh")
        .args(["-c", "printf '%s\\n' \"$2\" > \"$1\" && chmod 755 \"$1\""])
        .arg("sh")
        .arg(path)
        .arg(text)
        .status()
        .unwrap();
    assert!(status.success());
}

fn path_only() -> HashMap<OsString, OsString> {
    HashMap::from([(OsString::from("PATH"), OsString::from("/usr/bin:/bin"))])
}

/// Everything a command prints.
fn said(child: &ManagedChild) -> String {
    let mut said = Vec::new();
    let _ = child.try_clone_reader().unwrap().read_to_end(&mut said);

    String::from_utf8_lossy(&said).replace("\r\n", "\n")
}

/// Catches a command that never ran and looks as if it had started.
#[test]
fn a_shell_that_cannot_be_executed_is_an_error() {
    let _alone = alone();
    let dir = TempDir::new().unwrap();
    let broken = dir.path().join("broken").display().to_string();
    script(Path::new(&broken), "#!/nonexistent/interpreter");
    let long = "x".repeat(4 * 1024 * 1024);

    for helper in [HELPER, "/nonexistent/helper"] {
        use_pty_helper(helper);

        for (shell, command, reason) in [
            (
                "/bin/sh",
                long.as_str(),
                "Argument list too long (os error 7)",
            ),
            (&broken, "true", "No such file or directory (os error 2)"),
        ] {
            let start = ManagedChild::spawn_pty_with_env(shell, command, Some("/"), &path_only());

            assert_eq!(
                start.map_or_else(|e| e.to_string(), |_| "it started".to_string()),
                format!("failed to spawn process: {reason}"),
                "{helper}"
            );
        }
    }
}

/// Catches a variable of the helper that reaches the command, one of the command that acts on the
/// helper, and one that is lost or changed on the way.
#[test]
fn a_command_gets_exactly_the_environment_it_was_given() {
    let _alone = alone();
    let dir = TempDir::new().unwrap();
    let shell = dir.path().join("printer").display().to_string();
    script(
        Path::new(&shell),
        "#!/usr/bin/perl\nprint map { \"$_=$ENV{$_}\\n\" } sort keys %ENV;",
    );

    let env: HashMap<OsString, OsString> = [
        ("EMPTY", b"".to_vec()),
        ("EQUALS", b"a=b=c".to_vec()),
        ("HOME", b"/".to_vec()),
        ("NOT_UTF8", vec![b'a', 0xff]),
        ("PATH", b"/usr/bin:/bin".to_vec()),
        ("SHELL", b"/the/users/own".to_vec()),
    ]
    .map(|(name, value)| (OsString::from(name), OsString::from_vec(value)))
    .into();
    let expected = "EMPTY=\nEQUALS=a=b=c\nHOME=/\nNOT_UTF8=a\u{fffd}\nPATH=/usr/bin:/bin\n\
                    SHELL=/the/users/own\n";

    for helper in [HELPER, "/nonexistent/helper"] {
        use_pty_helper(helper);

        let child = ManagedChild::spawn_pty_with_env(&shell, "", None, &env).unwrap();
        assert_eq!(said(&child), expected, "{helper}");
    }

    // The loader ends a program that it cannot give this library. It leaves the shells of the
    // system alone.
    let mut env = path_only();
    env.insert("DYLD_INSERT_LIBRARIES".into(), "/nonexistent.dylib".into());
    use_pty_helper(HELPER);

    let forks = FORKS.load(Ordering::SeqCst);
    let child = ManagedChild::spawn_pty_with_env("/bin/sh", "echo ran", None, &env).unwrap();
    let forked = FORKS.load(Ordering::SeqCst) - forks;

    assert_eq!(said(&child), "ran\n");
    if cfg!(target_os = "macos") {
        assert_eq!(forked, 0, "the helper did not start");
    }
}

/// Catches a command that is lost, runs twice, or shares its output with whatever stands in for a
/// helper that is gone.
#[test]
#[cfg(target_os = "macos")]
fn a_command_starts_with_a_fork_when_the_helper_cannot_be_used() {
    let _alone = alone();
    let dir = TempDir::new().unwrap();
    let helper = dir.path().join("helper");
    use_pty_helper(&helper);

    let run = || {
        let before = FORKS.load(Ordering::SeqCst);
        let child =
            ManagedChild::spawn_pty_with_env("/bin/sh", "echo ran", Some("/"), &path_only())
                .unwrap();
        let forks = FORKS.load(Ordering::SeqCst) - before;

        (said(&child), forks)
    };

    assert_eq!(run(), ("ran\n".to_string(), 1), "it is missing");

    script(
        &helper,
        "#!/bin/sh\necho \"error: unknown command $1\"\nexit 2",
    );
    assert_eq!(run(), ("ran\n".to_string(), 1), "it is another program");

    std::fs::remove_file(&helper).unwrap();
    std::fs::copy(HELPER, &helper).unwrap();
    assert_eq!(run(), ("ran\n".to_string(), 0), "it is back");
}
