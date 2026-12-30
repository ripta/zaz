//! Which paths the pattern sets select, shared by the event filter and the walk that counts.
//!
//! A file that counts must be a file whose save fires, so both ask here.

use crate::PatternSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// One recursively watched directory, in both of the forms it is compared in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Root {
    /// The form that is passed to notify, which reports every event under the path it was given.
    /// Patterns are matched against it.
    pub(crate) reported: PathBuf,

    /// The directory with every link resolved.
    pub(crate) real: PathBuf,
}

impl Root {
    pub(crate) fn new(path: &Path) -> Self {
        let real = crate::paths::resolve_dir(path);

        // macOS watches the real path. Other platforms watch the absolute path with its links kept.
        // An absolute pattern fires only when it is spelled in the watched form.
        #[cfg(target_os = "macos")]
        let reported = real.clone();
        #[cfg(not(target_os = "macos"))]
        let reported = match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => path.to_path_buf(),
        };

        Self { reported, real }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Rule {
    pub(crate) sets: Arc<[PatternSet]>,
    pub(crate) roots: Vec<Root>,
}

impl Rule {
    /// Whether any one set's own patterns match the path and that same set's ignores do not.
    ///
    /// The sets are never merged, so the ignores of one cannot exclude what another includes.
    pub(crate) fn matches(&self, reported: &Path) -> bool {
        self.sets.iter().any(|set| set.matches(reported))
    }

    /// Whether any set could select a file under `dir`, which is in the watched form.
    pub(crate) fn could_match_under(&self, dir: &Path) -> bool {
        self.roots
            .iter()
            .any(|root| dir.starts_with(&root.reported))
            && self
                .sets
                .iter()
                .any(|set| !set.is_empty() && !set.ignores_all_under(dir))
    }

    /// Whether a matched file, by its real path, lies where patterns apply. With no root watched
    /// every path does.
    pub(crate) fn admits(&self, real: &Path) -> bool {
        self.roots.is_empty() || self.under_a_root(real)
    }

    pub(crate) fn under_a_root(&self, real: &Path) -> bool {
        self.roots.iter().any(|root| real.starts_with(&root.real))
    }

    pub(crate) fn has_patterns(&self) -> bool {
        self.sets.iter().any(|set| !set.is_empty())
    }
}
