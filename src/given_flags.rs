//! The flags that chose the daemon, for the commands that zaz suggests.

use std::path::PathBuf;
use zaz::cli::target_flags;
use zaz_mcp::DaemonKind;

/// The `--socket` and `--config` the user gave, which a suggested command has to repeat to reach the
/// same daemon. It never holds a path that zaz resolved.
#[derive(Debug, Clone, Default)]
pub(crate) struct GivenFlags {
    pub(crate) socket: Option<PathBuf>,
    pub(crate) configs: Vec<PathBuf>,
}

impl GivenFlags {
    /// `command` with the given flags, in backticks, to put in a sentence. An empty `command` is
    /// `zaz` on its own.
    ///
    /// A path that is not UTF-8 cannot be printed as a command, so the flags are then named in words.
    pub(crate) fn command(&self, command: &str) -> String {
        let flags = target_flags(self.socket.as_deref(), &self.configs);
        let words = ["zaz", command, flags.as_deref().unwrap_or_default()];
        let line = words
            .into_iter()
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .join(" ");

        match flags {
            Some(_) => format!("`{line}`"),
            None => {
                format!("`{line}` with the `--socket` or `--config` that this command was given")
            }
        }
    }

    /// The command that replaces a daemon with one of this version, to put in a sentence. `daemon` is
    /// what the daemon says it is, when it can.
    ///
    /// `zaz restart` looks for its config from the current directory unless it is given one, whatever
    /// the socket. So a socket alone would replace the daemon with one that serves another config.
    pub(crate) fn restart_command(&self, daemon: Option<&DaemonKind>) -> String {
        let command = self.command("restart");
        if !self.configs.is_empty() {
            return command;
        }

        match daemon {
            Some(DaemonKind::Supervisor) => {
                format!("{command} with a `--config` for each of its projects")
            }
            _ if self.socket.is_none() => command,
            Some(DaemonKind::Single { config_path }) => Self {
                socket: self.socket.clone(),
                configs: vec![PathBuf::from(config_path)],
            }
            .command("restart"),
            None => format!("{command} with the `--config` of its project"),
        }
    }

    /// What to do about a daemon older than this zaz.
    pub(crate) fn old_daemon_advice(&self, daemon: Option<&DaemonKind>) -> String {
        format!(
            "to replace it with this version of zaz, run {}",
            self.restart_command(daemon)
        )
    }

    /// What to do about a daemon whose first load failed.
    pub(crate) fn load_error_advice(&self) -> String {
        format!(
            "fix the config and run {}, or run {}",
            self.command("reload"),
            self.command("stop")
        )
    }

    /// What to do about a watched source that failed to refresh.
    pub(crate) fn refresh_error_advice(&self) -> String {
        format!(
            "fix the source, or run {} to evaluate everything again",
            self.command("reload")
        )
    }

    /// What to do when another daemon already serves the socket.
    pub(crate) fn already_running_advice(&self) -> String {
        // Two or more configs name a workspace, and these commands take one at most. Its supervisor
        // is always launched with `--socket`, which is enough to reach it.
        let configs = match self.configs.as_slice() {
            [one] => vec![one.clone()],
            _ => Vec::new(),
        };
        let given = Self {
            socket: self.socket.clone(),
            configs,
        };

        format!(
            "attach with {} or {}, or run {} before starting another",
            given.command(""),
            given.command("status"),
            given.command("stop")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn given(socket: Option<&str>, configs: &[&str]) -> GivenFlags {
        GivenFlags {
            socket: socket.map(PathBuf::from),
            configs: configs.iter().map(PathBuf::from).collect(),
        }
    }

    #[test]
    fn a_command_carries_only_the_flags_that_were_given() {
        assert_eq!(GivenFlags::default().command("reload"), "`zaz reload`");
        assert_eq!(GivenFlags::default().command(""), "`zaz`");
        assert_eq!(
            given(None, &["../b dir/zaz.toml"]).command("stop"),
            "`zaz stop --config '../b dir/zaz.toml'`"
        );
    }

    /// Catches a lossy path in a command, which would name another file.
    #[cfg(unix)]
    #[test]
    fn a_path_that_is_not_utf_8_is_named_in_words() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let given = GivenFlags {
            socket: Some(PathBuf::from(OsString::from_vec(
                b"/tmp/\xff.sock".to_vec(),
            ))),
            configs: Vec::new(),
        };

        assert_eq!(
            given.command("reload"),
            "`zaz reload` with the `--socket` or `--config` that this command was given"
        );
    }

    /// Catches advice that `zaz stop` refuses, since it takes one `--config` at most.
    #[test]
    fn the_advice_about_a_running_workspace_names_its_socket_alone() {
        let advice = given(Some("ws.sock"), &["a.toml", "b.toml"]).already_running_advice();

        assert_eq!(
            advice,
            "attach with `zaz --socket ws.sock` or `zaz status --socket ws.sock`, or run \
             `zaz stop --socket ws.sock` before starting another"
        );
    }

    /// Catches a config that is added where the plain command finds the same daemon, and a workspace
    /// whose root `zaz restart` refuses.
    #[test]
    fn a_restart_names_a_config_only_where_it_has_to() {
        let single = DaemonKind::Single {
            config_path: "/b/zaz.toml".to_string(),
        };
        let bare = GivenFlags::default();

        assert_eq!(bare.restart_command(Some(&single)), "`zaz restart`");
        assert_eq!(bare.restart_command(None), "`zaz restart`");
        assert_eq!(
            bare.restart_command(Some(&DaemonKind::Supervisor)),
            "`zaz restart` with a `--config` for each of its projects"
        );
        assert_eq!(
            given(None, &["b.toml"]).restart_command(Some(&single)),
            "`zaz restart --config b.toml`"
        );
    }

    /// The views print this on the previous environment, which no test daemon can be left in
    /// without a watched source that breaks.
    #[test]
    fn the_refresh_advice_repeats_the_flags() {
        assert_eq!(
            given(None, &["b.toml"]).refresh_error_advice(),
            "fix the source, or run `zaz reload --config b.toml` to evaluate everything again"
        );
    }
}
