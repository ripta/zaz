//! Where the daemon keeps the files it writes for itself.
//!
//! The log database and the run record are rewritten while the daemon runs. Both stay out of the
//! project, where a write could match a group's patterns and rerun the group that caused it. So
//! they live under the user's state directory, and a daemon with no state directory writes
//! neither.

use std::ffi::OsString;
use std::path::PathBuf;

/// The user's state directory: `$XDG_STATE_HOME`, or `$HOME/.local/state`.
///
/// `None` when neither variable holds an absolute path. A relative path would resolve against the
/// daemon's working directory, which can sit inside a watched tree, so it never counts. The XDG
/// Base Directory specification says the same of a relative `XDG_STATE_HOME`: it is invalid, and
/// the default applies.
///
/// See: <https://specifications.freedesktop.org/basedir-spec/latest/>
pub(crate) fn state_dir_base() -> Option<PathBuf> {
    resolve(std::env::var_os("XDG_STATE_HOME"), std::env::var_os("HOME"))
}

fn resolve(xdg_state_home: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let absolute = |value: Option<OsString>| value.map(PathBuf::from).filter(|p| p.is_absolute());

    absolute(xdg_state_home).or_else(|| absolute(home).map(|home| home.join(".local/state")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolved(xdg_state_home: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
        resolve(xdg_state_home.map(OsString::from), home.map(OsString::from))
    }

    /// Catches a state directory that could resolve against the working directory, and a usable
    /// variable that gets passed over. The daemon-level test owns what happens to the files.
    #[test]
    fn only_an_absolute_path_is_a_state_directory() {
        let cases = [
            (Some("/xdg"), Some("/home/u"), Some("/xdg")),
            (Some("/xdg"), None, Some("/xdg")),
            (None, Some("/home/u"), Some("/home/u/.local/state")),
            (Some(""), Some("/home/u"), Some("/home/u/.local/state")),
            (
                Some("relative"),
                Some("/home/u"),
                Some("/home/u/.local/state"),
            ),
            (
                Some("./relative"),
                Some("/home/u"),
                Some("/home/u/.local/state"),
            ),
            (None, None, None),
            (Some(""), None, None),
            (Some("relative"), None, None),
            (None, Some(""), None),
            (None, Some("relative"), None),
            (Some("relative"), Some("relative"), None),
        ];

        for (xdg_state_home, home, expected) in cases {
            assert_eq!(
                resolved(xdg_state_home, home),
                expected.map(PathBuf::from),
                "XDG_STATE_HOME={xdg_state_home:?} HOME={home:?}"
            );
        }
    }
}
