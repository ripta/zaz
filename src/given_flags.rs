//! The flags that chose the daemon, for the commands that zaz suggests.

use std::path::PathBuf;
use zaz::cli::target_flags;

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
