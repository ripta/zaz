//! CLI argument definitions for the `zaz` binary.
//!
//! This module is kept separate from `main.rs` so that tooling (the
//! `xtask` crate's `docs-cli` generator) can introspect the same `clap`
//! command tree without depending on the binary's runtime wiring.

use clap::builder::NonEmptyStringValueParser;
use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{CommandFactory, Parser, Subcommand};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(name = "zaz")]
#[command(author, version, about, long_about = None)]
pub struct Cli {
    /// Configuration file path (repeatable; 2+ starts a workspace)
    #[arg(short, long, global = true)]
    pub config: Vec<PathBuf>,

    /// Enable debug logging
    #[arg(short, long, global = true)]
    pub debug: bool,

    /// Socket path for daemon communication
    #[arg(short, long, global = true)]
    pub socket: Option<PathBuf>,

    /// Use full TUI style (split panes with group tree)
    #[arg(long, conflicts_with = "multi_pane")]
    pub full: bool,

    /// Use multi-pane TUI style (one pane per task)
    #[arg(long, conflicts_with = "full")]
    pub multi_pane: bool,

    /// Don't auto-start a daemon before opening the TUI
    #[arg(long)]
    pub no_autostart: bool,

    /// Stop the connected daemon when the TUI exits
    #[arg(long)]
    pub stop_on_exit: bool,

    /// Write debug logs to a file (works in both TUI and daemon modes)
    #[arg(long, value_name = "PATH", global = true)]
    pub log_file: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

impl Cli {
    /// Parses the process arguments, and exits with a usage error when they are wrong.
    pub fn parse_args() -> Self {
        Self::try_parse_args(std::env::args_os()).unwrap_or_else(|err| err.exit())
    }

    /// Parses `args`, and rejects `--config` flags split around the subcommand.
    ///
    /// clap lets a shared flag after the subcommand replace the same flag before it. For the
    /// repeatable `--config`, that would drop a project the user named.
    pub fn try_parse_args<I, T>(args: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString>,
    {
        let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
        let cli = Self::try_parse_from(&args)
            .map_err(|err| suggest_current_names(suggest_restart_group(err, &args)))?;

        let leading = configs_before_subcommand(&args)?;
        if !leading.is_empty() && leading != cli.config {
            return Err(Self::command().error(
                ErrorKind::ArgumentConflict,
                "--config is given both before and after the subcommand; put every --config on one side",
            ));
        }

        Ok(cli)
    }
}

/// `zaz restart` takes no group. When it is given one, name the command that restarts a group.
fn suggest_restart_group(mut err: clap::Error, args: &[OsString]) -> clap::Error {
    let Some(ContextValue::String(extra)) = err.get(ContextKind::InvalidArg) else {
        return err;
    };
    if err.kind() != ErrorKind::UnknownArgument || extra.starts_with('-') {
        return err;
    }

    let restart =
        root_matches(args).is_ok_and(|matches| matches.subcommand_name() == Some("restart"));
    if restart {
        let tip = format!(
            "'zaz restart' restarts the daemon; to restart a group, run 'zaz restart-group {}'",
            shell_word(extra)
        );
        err.insert(
            ContextKind::Suggested,
            ContextValue::StyledStrs(vec![tip.into()]),
        );
    }

    err
}

/// clap's typo tip matches hidden names too. A hidden alias is an old name kept for scripts, so
/// offer the command it stands for. A hidden command is internal, so never offer it.
fn suggest_current_names(mut err: clap::Error) -> clap::Error {
    let Some(ContextValue::Strings(offered)) = err.get(ContextKind::SuggestedSubcommand) else {
        return err;
    };

    let root = Cli::command();
    let mut names: Vec<String> = Vec::new();
    for offer in offered {
        let command = root.find_subcommand(offer);
        if command.is_some_and(|sub| sub.is_hide_set()) {
            continue;
        }

        // A visible alias is offered as it is.
        let name = command
            .filter(|sub| !sub.get_visible_aliases().any(|alias| alias == offer))
            .map_or(offer.as_str(), |sub| sub.get_name())
            .to_string();
        if !names.contains(&name) {
            names.push(name);
        }
    }

    if names.is_empty() {
        err.remove(ContextKind::SuggestedSubcommand);
    } else {
        err.insert(
            ContextKind::SuggestedSubcommand,
            ContextValue::Strings(names),
        );
    }

    err
}

/// Read a `--wait-timeout`: a whole number of seconds, or a duration such as `90s` or `1m30s`.
fn parse_wait_timeout(value: &str) -> Result<Duration, String> {
    let timeout = if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        let seconds = value.parse().map_err(|_| "number is too large")?;
        Duration::from_secs(seconds)
    } else {
        zaz_config::parse_duration(value)?
    };

    if timeout.is_zero() {
        return Err("must be longer than zero".to_string());
    }
    if Instant::now().checked_add(timeout).is_none() {
        return Err("number is too large".to_string());
    }

    Ok(timeout)
}

/// The `--socket` and `--config` flags with the values the user gave, for a command that zaz
/// suggests. Empty when neither was given.
///
/// `None` means that a path is not UTF-8, so no command can carry it. Name the flags in words then.
pub fn target_flags(socket: Option<&Path>, configs: &[PathBuf]) -> Option<String> {
    let socket = socket.map(|path| ("--socket", path));
    let configs = configs.iter().map(|path| ("--config", path.as_path()));

    let flags = socket
        .into_iter()
        .chain(configs)
        .map(|(flag, path)| {
            let value = path.to_str()?;

            // clap reads a separate value that starts with `-` as another flag.
            let separator = if value.starts_with('-') { '=' } else { ' ' };
            Some(format!("{flag}{separator}{}", shell_word(value)))
        })
        .collect::<Option<Vec<_>>>()?;

    Some(flags.join(" "))
}

/// `word` as a shell reads it back as one argument.
fn shell_word(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./:@%+=,".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        return word.to_string();
    }

    format!("'{}'", word.replace('\'', r"'\''"))
}

/// Parse the root flags alone. The parser here has the same root flags and no subcommands of its
/// own, so it takes the subcommand and everything after it as opaque.
fn root_matches(args: &[OsString]) -> Result<clap::ArgMatches, clap::Error> {
    let root = Cli::command();

    clap::Command::new("zaz")
        .args(root.get_arguments())
        .allow_external_subcommands(true)
        .try_get_matches_from(args)
}

/// The `--config` values ahead of the subcommand, which a full parse does not report apart from the
/// ones after it.
fn configs_before_subcommand(args: &[OsString]) -> Result<Vec<PathBuf>, clap::Error> {
    let matches = root_matches(args)?;

    Ok(matches
        .get_many::<PathBuf>("config")
        .unwrap_or_default()
        .cloned()
        .collect())
}

// CLI exit policy:
//
// - Query commands report state. `status` and `show-env` exit 0 when the daemon is
//   running, exit 3 for "not running" per the LSB/systemctl convention, and
//   exit 1 for operational errors.
// - Strict-mutating commands perform an action that requires a running daemon.
//   `restart-group`, `restart-process`, and `reload` exit 1 when no daemon is
//   running or when the daemon API returns an error.
// - Idempotent-mutating commands ensure a postcondition. `stop` exits 0 when
//   the daemon is already stopped. `start` exits 0 once a daemon runs with its
//   config loaded, whether it launched that daemon or found it, and waits on one
//   that is still starting. `restart` exits 0 once a new daemon runs, whether or
//   not one ran before. Each exits 1 for API/operational errors. For `start` and
//   `restart` those include a load error, a daemon that stops answering while it
//   starts, and a failed workspace member. `start` and `restart` with 2+
//   `--config` flags launch a workspace supervisor and follow the same
//   idempotent-mutating contract.
// - Standalone commands need no running daemon. `run-tasks`, `run-daemon`,
//   `check`, `list-default-ignores`, `mcp`, `completions`, and `man` exit 0 on
//   success and 1 on failure. `run-daemon` also exits 4 when another daemon
//   serves its socket, and `run-tasks` exits 128 plus the signal that stopped it.
//
// A command whose reader closes stdout or stderr drops the rest of that stream, finishes its work,
// and exits with its own status.
//
// New CLI commands must declare which category they belong to before
// implementation so their exit behavior stays predictable in scripts.
#[derive(Subcommand)]
pub enum Commands {
    /// Run task commands once and exit
    #[command(alias = "task")]
    RunTasks,

    /// Run the daemon in the foreground until it stops (`zaz start` runs it in the background)
    #[command(alias = "daemon")]
    RunDaemon {
        /// Suppress process output logging
        #[arg(short, long)]
        quiet: bool,

        /// Shut down when stdin reaches end-of-file (internal; set by a workspace supervisor,
        /// which holds the other end of the pipe for as long as it lives)
        #[arg(long, hide = true)]
        exit_when_stdin_closes: bool,
    },

    /// Start a background daemon and exit once its config loads (`zaz run-daemon` stays in the foreground)
    Start,

    /// Run a workspace supervisor in the foreground (internal; launched by `start` and `restart`)
    #[command(hide = true)]
    Supervisor {
        /// Suppress process output logging
        #[arg(short, long)]
        quiet: bool,
    },

    /// Show status of running daemon
    Status {
        /// Show each time as local time with its UTC offset, beside its relative age
        #[arg(long)]
        timestamps: bool,
    },

    /// Show the environment key names the running config loaded, not their values
    #[command(alias = "env")]
    ShowEnv {
        /// Group to show (omit for all)
        group: Option<String>,

        /// Workspace project to show. A workspace supervisor needs one, given here or as
        /// `project/group`
        #[arg(long, value_name = "PROJECT", value_parser = NonEmptyStringValueParser::new())]
        project: Option<String>,
    },

    /// Check the config, then stop the running daemon and start a new one
    Restart {
        /// How long to wait for the old daemon to exit, such as `10`, `10s`, or `1m`. The default is
        /// 30s, or longer when the daemon says its services need it
        #[arg(long, value_name = "DURATION", value_parser = parse_wait_timeout)]
        wait_timeout: Option<Duration>,
    },

    /// Restart a group, or every group, and the groups that depend on it
    #[command(
        visible_alias = "rg",
        group(clap::ArgGroup::new("target").required(true).args(["group", "all"]))
    )]
    RestartGroup {
        /// Group to restart
        group: Option<String>,

        /// Restart every group
        #[arg(long)]
        all: bool,

        /// Workspace project the group is in. Without it, a workspace supervisor takes the group as
        /// `project/group`
        #[arg(
            long,
            value_name = "PROJECT",
            conflicts_with = "all",
            value_parser = NonEmptyStringValueParser::new()
        )]
        project: Option<String>,
    },

    /// Restart one task or service. A task also restarts its group's services. Dependent groups follow.
    #[command(visible_alias = "rp")]
    RestartProcess {
        /// Group the process is in
        group: String,

        /// Task or service to restart
        process: String,

        /// Workspace project the group is in. Without it, a workspace supervisor takes the group as
        /// `project/group`
        #[arg(long, value_name = "PROJECT", value_parser = NonEmptyStringValueParser::new())]
        project: Option<String>,
    },

    /// Stop the running daemon and every service and task it started
    Stop {
        /// How long to wait for the daemon to exit, such as `10`, `10s`, or `1m`. The default is 30s,
        /// or longer when the daemon says its services need it
        #[arg(long, value_name = "DURATION", value_parser = parse_wait_timeout)]
        wait_timeout: Option<Duration>,
    },

    /// Reread the config, restart the groups it changes, and leave the rest running
    Reload,

    /// Validate configuration file without starting daemon
    Check {
        /// Configuration file to check (defaults to zaz.toml or zaz.json)
        #[arg(value_name = "FILE")]
        file: Option<PathBuf>,

        /// Output as JSON for tooling integration
        #[arg(long)]
        json: bool,
    },

    /// List the built-in ignore patterns, not the project's own
    #[command(alias = "ignores")]
    ListDefaultIgnores,

    /// Run the MCP tool server over stdio
    Mcp {
        /// Spawn a background daemon at startup if one is not already running
        #[arg(long)]
        autostart: bool,
    },

    /// Print a shell completion script to stdout
    Completions {
        /// Shell to generate completions for
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },

    /// Print a roff-formatted man page to stdout
    Man {
        /// Subcommand to render (omit for the root `zaz` page)
        #[arg(value_name = "COMMAND")]
        command: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> Result<Cli, clap::Error> {
        Cli::try_parse_args(line.split(' '))
    }

    fn configs(line: &str) -> Vec<PathBuf> {
        parse(line).unwrap_or_else(|e| panic!("{line}: {e}")).config
    }

    /// Catches an old name dropped from its command, and an alias added to a command that keeps its
    /// name, such as `status` or `mcp`.
    #[test]
    fn only_the_renamed_and_the_restart_commands_have_an_alias() {
        let command = Cli::command();
        let aliased: Vec<(&str, Vec<&str>)> = command
            .get_subcommands()
            .filter(|sub| sub.get_all_aliases().next().is_some())
            .map(|sub| (sub.get_name(), sub.get_all_aliases().collect()))
            .collect();

        assert_eq!(
            aliased,
            [
                ("run-tasks", vec!["task"]),
                ("run-daemon", vec!["daemon"]),
                ("show-env", vec!["env"]),
                ("restart-group", vec!["rg"]),
                ("restart-process", vec!["rp"]),
                ("list-default-ignores", vec!["ignores"]),
            ]
        );
    }

    /// Catches a suggested command that the shell splits, or that clap refuses. A value that starts
    /// with `-` is read as a flag unless it is joined to its own.
    #[test]
    fn repeated_flags_are_quoted_and_join_a_value_that_starts_with_a_dash() {
        let flags = target_flags(
            Some(Path::new("-x.sock")),
            &[PathBuf::from("-a b.toml"), PathBuf::from("it's.toml")],
        )
        .unwrap();

        assert_eq!(
            flags,
            r"--socket=-x.sock --config='-a b.toml' --config 'it'\''s.toml'"
        );

        // `zaz` reads the joined form back as the value.
        let cli = parse("zaz start --socket=-x.sock --config=-a.toml").unwrap();
        assert_eq!(cli.socket, Some(PathBuf::from("-x.sock")));
        assert_eq!(cli.config, [PathBuf::from("-a.toml")]);
    }

    /// Catches a lossy path printed as a command.
    #[cfg(unix)]
    #[test]
    fn a_path_that_is_not_utf8_is_not_repeated() {
        use std::os::unix::ffi::OsStringExt;

        let path = PathBuf::from(OsString::from_vec(b"z\xff".to_vec()));
        assert_eq!(target_flags(Some(&path), &[]), None);
        assert_eq!(target_flags(None, &[PathBuf::from("zaz.toml"), path]), None);
    }

    /// A bare number is seconds here, and milliseconds in a config file. Catches the two being
    /// confused, and a value that would panic or never wait.
    #[test]
    fn a_wait_timeout_is_whole_seconds_or_a_duration() {
        let waits = |value: &str| {
            ["stop", "restart"].map(|command| {
                parse(&format!("zaz {command} --wait-timeout {value}")).map(|cli| {
                    match cli.command {
                        Some(
                            Commands::Stop { wait_timeout } | Commands::Restart { wait_timeout },
                        ) => wait_timeout,
                        _ => None,
                    }
                })
            })
        };

        for (value, seconds) in [("10", 10), ("10s", 10), ("1m", 60), ("1m30s", 90)] {
            for wait in waits(value) {
                assert_eq!(wait.unwrap(), Some(Duration::from_secs(seconds)), "{value}");
            }
        }

        let most = u64::MAX.to_string();
        let over = format!("{most}0");
        for value in ["0", "0s", "soon", "10x", "1.5", &most, &over] {
            for wait in waits(value) {
                assert_eq!(wait.unwrap_err().exit_code(), 2, "{value}");
            }
        }

        assert!(matches!(
            parse("zaz stop").unwrap().command,
            Some(Commands::Stop { wait_timeout: None })
        ));
    }

    #[test]
    fn clap_accepts_the_command_tree() {
        Cli::command().debug_assert();
    }

    #[test]
    fn shared_flags_work_on_either_side_of_every_subcommand() {
        for command in [
            "run-tasks",
            "task",
            "run-daemon",
            "daemon",
            "start",
            "supervisor",
            "status",
            "show-env",
            "env",
            "restart",
            "restart-group g",
            "rg --all",
            "restart-process g p",
            "rp g p",
            "stop",
            "reload",
            "check",
            "list-default-ignores",
            "ignores",
            "mcp",
            "completions zsh",
            "man",
        ] {
            for line in [
                format!("zaz -c C -s S -d --log-file L {command}"),
                format!("zaz {command} -c C -s S -d --log-file L"),
                format!("zaz -s S -d {command} --config C --log-file L"),
            ] {
                let cli = parse(&line).unwrap_or_else(|e| panic!("{line}: {e}"));

                assert_eq!(cli.config, [PathBuf::from("C")], "{line}");
                assert_eq!(cli.socket, Some(PathBuf::from("S")), "{line}");
                assert_eq!(cli.log_file, Some(PathBuf::from("L")), "{line}");
                assert!(cli.debug, "{line}");
            }
        }
    }

    #[test]
    fn repeated_config_flags_keep_their_order_on_either_side() {
        let both = [PathBuf::from("a"), PathBuf::from("b")];

        assert_eq!(configs("zaz -c a -c b start"), both);
        assert_eq!(configs("zaz start -c a -c b"), both);
    }

    /// clap keeps only the flags after the subcommand, so a split would start fewer projects than
    /// the user named.
    #[test]
    fn config_flags_on_both_sides_are_rejected() {
        for line in [
            "zaz -c a start -c b",
            "zaz -c a -c b start -c c",
            "zaz -s S -c a task -c b",
        ] {
            let Err(err) = parse(line) else {
                panic!("{line} was accepted");
            };

            assert_eq!(err.exit_code(), 2, "{line}");
            assert!(err.to_string().contains("--config"), "{line}: {err}");
        }
    }

    /// Catches a suggestion lost to the place of the flags, or one that runs a second command when
    /// pasted into a shell.
    #[test]
    fn restart_with_a_group_suggests_restart_group_wherever_the_flags_are() {
        for args in [
            &["zaz", "restart", "web"][..],
            &["zaz", "-c", "x", "restart", "web"],
            &["zaz", "restart", "-c", "x", "web"],
            &["zaz", "restart", "web", "-c", "x"],
        ] {
            let Err(err) = Cli::try_parse_args(args) else {
                panic!("{args:?} was accepted");
            };

            assert_eq!(err.exit_code(), 2, "{args:?}");
            assert!(
                err.to_string().contains("'zaz restart-group web'"),
                "{args:?}: {err}"
            );
        }

        for (group, quoted) in [("a b", "'a b'"), ("x;y", "'x;y'"), ("it's", r"'it'\''s'")] {
            let Err(err) = Cli::try_parse_args(["zaz", "restart", group]) else {
                panic!("{group} was accepted");
            };
            let command = format!("zaz restart-group {quoted}");

            assert!(err.to_string().contains(&command), "{group}: {err}");
        }
    }

    /// Only a stray word after `restart` is a group.
    #[test]
    fn only_a_group_given_to_restart_suggests_restart_group() {
        for line in [
            "zaz restart --bogus",
            "zaz stop web",
            "zaz -c restart stop web",
        ] {
            let Err(err) = parse(line) else {
                panic!("{line} was accepted");
            };

            assert!(!err.to_string().contains("restart-group"), "{line}: {err}");
        }
    }

    /// clap's typo tip matches hidden aliases too. Catches a tip that offers an old name, or one
    /// that offers a command twice.
    #[test]
    fn a_mistyped_command_is_offered_the_new_names_only() {
        for (typed, offered) in [
            ("deamon", &["run-daemon"][..]),
            ("daemn", &["run-daemon"]),
            ("ignore", &["list-default-ignores"]),
            ("envs", &["show-env"]),
            ("tasks", &["run-tasks", "status"]),
        ] {
            let Err(err) = parse(&format!("zaz {typed}")) else {
                panic!("{typed} was accepted");
            };
            let Some(ContextValue::Strings(names)) = err.get(ContextKind::SuggestedSubcommand)
            else {
                panic!("{typed}: {err}");
            };
            let mut names = names.clone();
            names.sort();

            assert_eq!(err.exit_code(), 2, "{typed}");
            assert_eq!(names, offered, "{typed}");
        }
    }

    /// clap's typo tip matches hidden commands too. Catches a tip that offers an internal command, or
    /// one left with nothing to offer.
    #[test]
    fn a_mistyped_hidden_command_gets_no_tip() {
        for typed in ["superviso", "supervisr"] {
            let Err(err) = parse(&format!("zaz {typed}")) else {
                panic!("{typed} was accepted");
            };
            let message = err.to_string();

            assert_eq!(err.exit_code(), 2, "{typed}");
            assert!(
                err.get(ContextKind::SuggestedSubcommand).is_none(),
                "{message}"
            );
            assert!(!message.contains("tip:"), "{message}");
            assert!(!message.contains("'supervisor'"), "{message}");
        }
    }

    #[test]
    fn check_reads_its_file_argument_apart_from_the_config_flag() {
        let cli = parse("zaz -c A check B").unwrap();

        assert_eq!(cli.config, [PathBuf::from("A")]);
        assert!(matches!(
            cli.command,
            Some(Commands::Check { file: Some(file), .. }) if file.as_os_str() == "B"
        ));

        let cli = parse("zaz -c A check").unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Check { file: None, .. })
        ));
    }

    fn about(command: &clap::Command) -> String {
        command
            .get_about()
            .unwrap_or_else(|| panic!("{} has no help", command.get_name()))
            .to_string()
    }

    /// Catches a help text that drops an effect of its command, such as `stop` no longer saying
    /// that services stop. The terms prove only that a fact is mentioned, not that the sentence
    /// around them is right.
    #[test]
    fn command_help_states_what_the_command_does() {
        let command = Cli::command();
        for (name, terms) in [
            ("stop", &["service", "task"][..]),
            ("reload", &["reread", "restart", "rest running"]),
            ("run-daemon", &["foreground", "zaz start"]),
            ("start", &["background", "zaz run-daemon"]),
            ("list-default-ignores", &["built-in", "not the project's"]),
            ("restart-process", &["group's services", "dependent groups"]),
            ("supervisor", &["`start`", "`restart`"]),
        ] {
            let sub = command
                .find_subcommand(name)
                .unwrap_or_else(|| panic!("no command {name}"));
            let help = about(sub).to_lowercase();

            for term in terms {
                assert!(help.contains(term), "{name}: {term:?} is not in {help:?}");
            }
        }
    }

    /// Catches a help text that sends the user to a renamed or hidden command.
    #[test]
    fn command_help_names_only_visible_commands() {
        let command = Cli::command();
        for sub in command.get_subcommands() {
            let help = about(sub);
            for named in help.split("`zaz ").skip(1) {
                let named = named.split(['`', ' ']).next().unwrap_or_default();
                let visible = command
                    .get_subcommands()
                    .any(|other| other.get_name() == named && !other.is_hide_set());

                assert!(visible, "{}: {help:?} names {named:?}", sub.get_name());
            }
        }
    }

    /// Every help line is one short sentence. A second paragraph in a doc comment becomes
    /// `long_about`, which `docs/cli.md` says is left unset.
    #[test]
    fn command_help_is_one_short_line() {
        let command = Cli::command();
        for sub in command.get_subcommands().filter(|sub| !sub.is_hide_set()) {
            let help = about(sub);

            assert!(sub.get_long_about().is_none(), "{}", sub.get_name());
            assert!(help.chars().count() <= 100, "{}: {help:?}", sub.get_name());
        }
    }
}
