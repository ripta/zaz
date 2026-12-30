//! The names of the watched files, for when a directory takes its files along.
//!
//! The system tells of a directory that is moved away, and not of the files in it. By then they
//! cannot be listed, so their names have to be known from before.

use std::collections::{BTreeSet, HashSet};
use std::ops::Bound;
use std::path::{Path, PathBuf};

/// The files a walk found, each named as its events name it.
#[derive(Debug, Default)]
pub struct WalkedFiles(pub(crate) BTreeSet<PathBuf>);

/// The watched files, as of the last walk and the events since.
#[derive(Debug, Default)]
pub(crate) struct KnownFiles {
    files: BTreeSet<PathBuf>,

    /// Files that the last walk no longer found, and that no event has told of. The event of the move
    /// that took them can still be on its way. The next walk drops them.
    unexplained: BTreeSet<PathBuf>,

    /// Files that came or went since the walk under way began. It may have passed them before.
    touched: HashSet<PathBuf>,
}

impl KnownFiles {
    /// A walk begins now. [`Self::replace`] takes what it finds.
    pub(crate) fn begin_walk(&mut self) {
        self.touched.clear();
    }

    pub(crate) fn replace(&mut self, WalkedFiles(mut found): WalkedFiles) {
        for path in self.touched.drain() {
            if self.files.contains(&path) {
                found.insert(path);
            } else {
                found.remove(&path);
            }
        }

        let mut before = std::mem::replace(&mut self.files, found);
        before.retain(|path| !self.files.contains(path));
        self.unexplained = before;
    }

    /// Look at `path` again, which an event names and a pattern selects.
    pub(crate) fn note(&mut self, path: &Path) {
        let is_file = std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file());

        if !is_file {
            self.files.remove(path);
            self.unexplained.remove(path);
            self.touched.insert(path.to_path_buf());
        } else if self.files.insert(path.to_path_buf()) {
            self.touched.insert(path.to_path_buf());
        }
    }

    /// The files known under `dir` that are not there now.
    pub(crate) fn gone_from(&self, dir: &Path) -> Vec<PathBuf> {
        // Paths sort by component, so all that is under a directory follows it directly.
        let under = |files: &BTreeSet<PathBuf>| -> Vec<PathBuf> {
            files
                .range::<Path, _>((Bound::Excluded(dir), Bound::Unbounded))
                .take_while(|path| path.starts_with(dir))
                .filter(|path| std::fs::symlink_metadata(path).is_err())
                .cloned()
                .collect()
        };

        let mut gone = under(&self.files);
        gone.extend(under(&self.unexplained));
        gone
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn walked(paths: &[&Path]) -> WalkedFiles {
        WalkedFiles(paths.iter().map(|path| path.to_path_buf()).collect())
    }

    /// Catches a neighbor whose name starts the same, and a file that is still there.
    #[test]
    fn only_the_files_that_left_the_directory_are_gone_from_it() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("src");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("kept.rs"), "").unwrap();
        let mut known = KnownFiles::default();
        known.replace(walked(&[
            &dir.join("kept.rs"),
            &dir.join("deep/left.rs"),
            &temp.path().join("src-other/a.rs"),
            &temp.path().join("src.rs"),
        ]));

        assert_eq!(known.gone_from(&dir), [dir.join("deep/left.rs")]);
    }

    /// Catches a walk that ends between a move and its event, and takes the names away.
    #[test]
    fn a_file_that_vanished_unexplained_is_known_until_the_walk_after_next() {
        let temp = tempfile::tempdir().unwrap();
        let left = temp.path().join("src/left.rs");
        let mut known = KnownFiles::default();
        known.replace(walked(&[&left]));

        known.begin_walk();
        known.replace(walked(&[]));
        assert_eq!(known.gone_from(temp.path()), std::slice::from_ref(&left));

        known.note(&left);
        assert!(known.gone_from(temp.path()).is_empty(), "an event told");

        known.replace(walked(&[&left]));
        known.replace(walked(&[]));
        known.replace(walked(&[]));
        assert!(known.gone_from(temp.path()).is_empty(), "two walks later");
    }

    /// Catches a walk that undoes what events told of while it ran.
    #[test]
    fn what_events_tell_of_during_a_walk_outlives_it() {
        let temp = tempfile::tempdir().unwrap();
        let (made, deleted) = (temp.path().join("made.rs"), temp.path().join("deleted.rs"));
        let mut known = KnownFiles::default();

        known.begin_walk();
        std::fs::write(&made, "").unwrap();
        known.note(&made);
        known.note(&deleted);
        known.replace(walked(&[&deleted]));
        std::fs::remove_file(&made).unwrap();

        assert_eq!(known.gone_from(temp.path()), [made]);
    }
}
