//! What a command in a PTY is started with: its terminal, its signals, its descriptors, its
//! directory, and `SHELL`.
//!
//! The shells here are not `sh` on purpose. bash, which is `/bin/sh` on macOS, opens its terminal
//! again when it has no controlling one, and so hides that it was started without.
//!
//! The test changes the signals and descriptors of its own process, which a child started beside
//! it would inherit. So this file holds one test. It needs a PTY, and fails where none can be
//! opened.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use nix::sys::signal::{SigSet, SigmaskHow, Signal};
use tempfile::TempDir;
use zaz_process::ManagedChild;

/// A shell that prints what it was started with, one `name=value` per line. The kernel starts
/// perl itself for it, so no other shell can change the signals on the way.
const REPORT: &str = r#"#!/usr/bin/perl
use POSIX;

print "tty=", (open(my $tty, "+<", "/dev/tty") ? "opens" : "$!"), "\n";
print "leads=", ($$ == getpgrp() ? "yes" : "no"), "\n";
print "foreground=", (POSIX::tcgetpgrp(0) == $$ ? "yes" : "no"), "\n";
print "stdio=", (-t STDIN && -t STDOUT && -t STDERR ? "tty" : "other"), "\n";

for my $name (qw(PIPE CHLD HUP INT QUIT TERM ALRM)) {
    my $old = POSIX::SigAction->new();
    POSIX::sigaction(POSIX->can("SIG$name")->(), undef, $old);
    print "$name=", $old->handler, "\n";
}

my $mask = POSIX::SigSet->new();
sigprocmask(SIG_BLOCK, POSIX::SigSet->new(), $mask);
print "blocked=", join(",", grep { $mask->ismember($_) } 1 .. 31), "\n";

# perl holds this script open on a low descriptor of its own.
print "open=", join(",", grep { my @found = POSIX::fstat($_); scalar @found } 10 .. 255), "\n";
print "dir=", getcwd(), "\n";
print "shell=", (defined $ENV{SHELL} ? $ENV{SHELL} : "unset"), "\n";
print "args=", join("|", @ARGV), "\n";
"#;

fn script(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Everything `shell` prints in a PTY.
fn said(shell: &str, dir: Option<&str>, env: &HashMap<OsString, OsString>) -> String {
    let child = ManagedChild::spawn_pty_with_env(shell, "the command", dir, env)
        .expect("this test needs a PTY");
    let mut said = Vec::new();
    let mut reader = child.try_clone_reader().unwrap();
    let _ = reader.read_to_end(&mut said);

    String::from_utf8(said).unwrap().replace("\r\n", "\n")
}

fn report(shell: &str, dir: Option<&str>, env: &HashMap<OsString, OsString>) -> Vec<String> {
    said(shell, dir, env).lines().map(str::to_string).collect()
}

/// Catches a start that leaves the command without its terminal, in the background of it, with
/// zaz's own signal settings, or holding zaz's descriptors.
#[test]
fn a_command_in_a_pty_starts_with_its_own_terminal_and_nothing_of_zaz() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let sub = home.join("sub");
    std::fs::create_dir(&sub).unwrap();
    script(&home.join("report"), REPORT);
    script(&home.join("plain"), "echo wrapped \"$2\"\n");

    let reporter = home.join("report").display().to_string();
    let home_only = HashMap::from([(OsString::from("HOME"), home.clone().into_os_string())]);

    // A descriptor that every child inherits.
    let file = std::fs::File::open(home.join("report")).unwrap();
    // SAFETY: 100 names no descriptor of this process that anything else uses.
    let leaked = unsafe { libc::dup2(file.as_raw_fd(), 100) };
    assert_eq!(leaked, 100);

    let ignored = [
        Signal::SIGPIPE,
        Signal::SIGCHLD,
        Signal::SIGHUP,
        Signal::SIGINT,
        Signal::SIGQUIT,
        Signal::SIGTERM,
        Signal::SIGALRM,
    ];
    for signal in ignored {
        // SAFETY: ignoring a signal runs no handler, and this test is alone in its process.
        unsafe { nix::sys::signal::signal(signal, nix::sys::signal::SigHandler::SigIgn) }.unwrap();
    }
    let blocked = SigSet::from_iter([Signal::SIGTERM, Signal::SIGUSR1]);
    nix::sys::signal::pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&blocked), None).unwrap();

    let expected = |dir: &Path, shell: &str| {
        let mut lines: Vec<String> = ["tty=opens", "leads=yes", "foreground=yes", "stdio=tty"]
            .map(str::to_string)
            .into();
        lines.extend(
            ["PIPE", "CHLD", "HUP", "INT", "QUIT", "TERM", "ALRM"]
                .map(|name| format!("{name}=DEFAULT")),
        );
        lines.extend([
            "blocked=".to_string(),
            "open=".to_string(),
            format!("dir={}", dir.display()),
            format!("shell={shell}"),
            "args=-c|the command".to_string(),
        ]);
        lines
    };

    // The login shell of the user, which `SHELL` names when the environment has none.
    let login = {
        let mut builder = portable_pty::CommandBuilder::new_default_prog();
        builder.env_clear();
        builder.get_shell()
    };
    assert_eq!(report(&reporter, None, &home_only), expected(&home, &login));

    let mut with_shell = home_only.clone();
    with_shell.insert("SHELL".into(), "/the/users/own".into());
    assert_eq!(
        report(&reporter, sub.to_str(), &with_shell),
        expected(&sub, "/the/users/own")
    );

    let plain = home.join("plain").display().to_string();
    assert_eq!(said(&plain, None, &home_only), "wrapped the command\n");
}
