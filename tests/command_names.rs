//! The renamed commands, whose old names stay as hidden aliases. Scripts and service manager configs
//! still use the old names, so the two must not differ in exit code or output.
//!
//! `run-tasks`, `run-daemon`, and `list-default-ignores` run here under both names. `show-env` does
//! not, and only its help, man page, and completions are checked here. Its `env` alias is pinned by
//! `only_the_renamed_and_the_restart_commands_have_an_alias` in `src/cli.rs`.

mod support;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use support::{run_bounded, stderr_string, stdout_string, zaz_command, StartedDaemon};
use tempfile::TempDir;

/// Each new name with its old one.
const RENAMED: [(&str, &str); 4] = [
    ("run-tasks", "task"),
    ("run-daemon", "daemon"),
    ("list-default-ignores", "ignores"),
    ("show-env", "env"),
];

/// A project and a `HOME` of this test's own.
struct Project {
    temp: TempDir,
}

impl Project {
    fn new(command: &str) -> Self {
        let project = Self {
            temp: TempDir::new().unwrap(),
        };
        std::fs::write(
            project.config(),
            format!(
                "[[group]]\nname = \"g\"\npatterns = []\n\n\
                 [[group.task]]\nname = \"t\"\ncommand = '''{command}'''\n"
            ),
        )
        .unwrap();

        project
    }

    fn path(&self) -> &Path {
        self.temp.path()
    }

    fn config(&self) -> PathBuf {
        self.path().join("zaz.toml")
    }

    fn socket(&self) -> PathBuf {
        self.path().join("d.sock")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = zaz_command();
        command
            .args(args)
            .current_dir(self.path())
            .env("HOME", self.path())
            .env("XDG_CONFIG_HOME", self.path().join("cfg"))
            .stdin(Stdio::null());
        command
    }

    /// The exit code, stdout, and stderr of one run.
    fn run(&self, args: &[&str]) -> (Option<i32>, String, String) {
        let output = run_bounded(&mut self.command(args));

        (
            output.status.code(),
            comparable(&stdout_string(&output)),
            comparable(&stderr_string(&output)),
        )
    }

    /// Run `args` under both names, with `{}` standing for the name, and return what both gave.
    fn run_both(&self, names: (&str, &str), args: &[&str]) -> (Option<i32>, String, String) {
        let spelled = |name| -> Vec<&str> {
            args.iter()
                .map(|arg| if *arg == "{}" { name } else { *arg })
                .collect()
        };
        let new = self.run(&spelled(names.0));
        let old = self.run(&spelled(names.1));

        assert_eq!(new, old, "{names:?}: {args:?}");

        new
    }
}

/// What two runs of one command have in common, however fast the system sets up a file watch.
fn comparable(text: &str) -> String {
    let is_about_speed = |line: &&str| {
        line.contains("the system is slow to set up a file watch")
            || line.contains("the system has finished setting up the file watches")
    };

    text.split_inclusive('\n')
        .filter(|line| !is_about_speed(line))
        .map(without_numbers)
        .collect()
}

/// Blank the times, durations, and pids that differ from run to run.
fn without_numbers(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if !c.is_ascii_digit() {
            out.push(c);
        } else if !out.ends_with('#') {
            out.push('#');
        }
    }

    out
}

#[test]
fn run_tasks_and_task_pass_and_fail_alike() {
    for (command, code, marker) in [
        ("echo said-so", 0, "said-so"),
        ("echo went-wrong; exit 7", 1, "went-wrong"),
    ] {
        let project = Project::new(command);
        let config = project.config();
        let config = config.to_str().unwrap();

        for args in [["--config", config, "{}"], ["{}", "--config", config]] {
            let (status, stdout, stderr) = project.run_both(("run-tasks", "task"), &args);

            assert_eq!(status, Some(code), "{command}: {stdout}{stderr}");
            assert!(format!("{stdout}{stderr}").contains(marker), "{command}");
        }
    }
}

#[test]
fn list_default_ignores_and_ignores_print_the_same_patterns() {
    let project = Project::new("true");

    let (status, stdout, _) = project.run_both(("list-default-ignores", "ignores"), &["{}"]);

    assert_eq!(status, Some(0));
    assert!(stdout.contains("**/.git/**"), "{stdout}");
}

#[test]
fn run_daemon_and_daemon_take_the_same_flags() {
    let project = Project::new("true");
    let names = ("run-daemon", "daemon");

    let (status, help, _) = project.run_both(names, &["{}", "--help"]);
    assert_eq!(status, Some(0));
    assert!(help.contains("Run the daemon in the foreground"), "{help}");
    assert!(help.contains("--quiet"), "{help}");

    let (status, _, stderr) = project.run_both(names, &["{}", "--detach"]);
    assert_eq!(status, Some(2));
    assert!(
        stderr.contains("unexpected argument '--detach'"),
        "{stderr}"
    );
}

/// A service manager and a launcher both read exit 4 as a daemon that already serves the socket.
#[test]
fn run_daemon_and_daemon_exit_4_beside_a_running_daemon() {
    let project = Project::new("true");
    let socket = project.socket();
    let _running = StartedDaemon::launch(project.path(), &project.config(), &socket);

    let (status, stdout, stderr) = project.run_both(
        ("run-daemon", "daemon"),
        &["--socket", socket.to_str().unwrap(), "{}"],
    );

    assert_eq!(status, Some(4), "{stdout}{stderr}");
}

struct Foreground(Child);

impl Drop for Foreground {
    /// Sends SIGTERM, so the daemon stops what it started, then reaps it. A daemon whose shutdown
    /// is stuck is killed, so the drop of a failed test cannot hang.
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(Some(_))) {
            return;
        }

        let _ = Command::new("kill").arg(self.0.id().to_string()).status();
        let deadline = Instant::now() + Duration::from_secs(10);
        while matches!(self.0.try_wait(), Ok(None)) {
            if Instant::now() >= deadline {
                let _ = self.0.kill();
                let _ = self.0.wait();
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// The loud run shows that the line reaches the console, so its absence under `--quiet` means
/// something.
#[test]
fn run_daemon_and_daemon_honor_quiet_and_stop_when_stdin_closes() {
    for (name, quiet) in [
        ("run-daemon", true),
        ("daemon", true),
        ("run-daemon", false),
        ("daemon", false),
    ] {
        // The command text is logged, so it must not hold the line it prints.
        let project = Project::new("printf 'shown-%s\\n' when-loud; touch ran");
        let socket = project.socket();
        let log = project.path().join("out.log");
        let out = std::fs::File::create(&log).unwrap();

        let mut args = vec![
            "--socket",
            socket.to_str().unwrap(),
            name,
            "--exit-when-stdin-closes",
        ];
        if quiet {
            args.push("--quiet");
        }
        let child = project
            .command(&args)
            .stdin(Stdio::piped())
            .stdout(out.try_clone().unwrap())
            .stderr(out)
            .spawn()
            .unwrap();
        let mut daemon = Foreground(child);
        let output = || std::fs::read_to_string(&log).unwrap();
        eventually("the task to run", || project.path().join("ran").exists());
        if !quiet {
            eventually("the task's line", || output().contains("shown-when-loud"));
        }

        drop(daemon.0.stdin.take());
        let mut status = None;
        eventually("the daemon to exit", || {
            status = daemon.0.try_wait().unwrap();
            status.is_some()
        });

        let output = output();
        assert_eq!(status.and_then(|s| s.code()), Some(0), "{name}: {output}");
        assert_eq!(
            output.contains("shown-when-loud"),
            !quiet,
            "{name}: {output}"
        );
    }
}

#[test]
fn an_old_name_gets_the_help_and_man_page_of_the_new_one() {
    let project = Project::new("true");

    for names in RENAMED {
        for args in [["help", "{}"], ["man", "{}"]] {
            let (status, _, stderr) = project.run_both(names, &args);

            assert_eq!(status, Some(0), "{names:?}: {stderr}");
        }

        let (_, page, _) = project.run(&["man", names.1]);
        let title = format!(".TH ZAZ-{} ", names.0.to_uppercase());
        assert!(page.contains(&title), "{names:?}: {page}");
    }
}

/// The old names work, but nothing offers them.
#[test]
fn root_help_and_completions_offer_only_the_new_names() {
    let project = Project::new("true");
    let (_, help, _) = project.run(&["--help"]);
    let listed: Vec<&str> = help
        .lines()
        .skip_while(|line| *line != "Commands:")
        .skip(1)
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    for (new, old) in RENAMED {
        assert!(listed.contains(&new), "{new}: {help}");
        assert!(!listed.contains(&old), "{old}: {help}");
    }

    // How each shell's script writes a command it offers, with `{}` for the name.
    for (shell, entry) in [
        ("bash", "zaz,{})"),
        ("zsh", "'{}:"),
        ("fish", "-a \"{}\""),
        ("elvish", "cand {} '"),
        ("powershell", "'{}', '{}',"),
    ] {
        let output = run_bounded(&mut project.command(&["completions", shell]));
        let script = stdout_string(&output);

        for (new, old) in RENAMED {
            assert!(script.contains(&entry.replace("{}", new)), "{shell}: {new}");
            assert!(
                !script.contains(&entry.replace("{}", old)),
                "{shell}: {old}"
            );
        }
    }
}
