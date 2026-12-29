//! Names that one file answers to on a volume that ignores letter case or Unicode form.
//!
//! Folding a name only narrows down what to ask about. Whether two names are one file is always
//! asked of the file system, by device and inode, since a volume can tell them apart.

use std::ffi::{OsStr, OsString};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

/// A form of `name` that is equal for every two names a file system may take for one.
pub(crate) fn fold(name: &OsStr) -> OsString {
    match name.to_str() {
        // Upper case first, so that letters with several lower case forms come out equal.
        Some(text) => text
            .nfd()
            .flat_map(char::to_uppercase)
            .flat_map(char::to_lowercase)
            .nfd()
            .collect::<String>()
            .into(),
        None => name.to_os_string(),
    }
}

/// The device and inode of a directory entry itself, so a link is not its target.
pub(crate) fn entry_id(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::symlink_metadata(path).ok()?;

    Some((meta.dev(), meta.ino()))
}

/// The name `dir` lists for the entry that `name` opens, when it is another one than `name`.
fn listed_as(dir: &Path, name: &OsStr) -> Option<OsString> {
    let id = entry_id(&dir.join(name))?;
    let folded = fold(name);
    let mut other = None;

    for entry in std::fs::read_dir(dir).ok()? {
        let listed = entry.ok()?.file_name();
        if listed == name {
            return None;
        }

        if other.is_none() && fold(&listed) == folded && entry_id(&dir.join(&listed)) == Some(id) {
            other = Some(listed);
        }
    }

    other
}

/// `path` with its last component as the file system names it, when that differs from `path`. A
/// missing file has no name to differ from.
pub(crate) fn on_disk(path: &Path) -> Option<PathBuf> {
    let parent = path.parent()?;
    let name = listed_as(parent, path.file_name()?)?;

    Some(crate::paths::resolve_dir(parent).join(name))
}

/// A configured path that opens a file the file system names differently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Misspelling {
    /// The path as the file system names it.
    pub actual: PathBuf,

    /// Whether the names differ in Unicode form alone, and not in letter case.
    pub only_unicode_form: bool,
}

/// How the file system spells `path`, where `configured` is the trailing part of it that a config
/// wrote. Only that part is compared.
///
/// It is `None` when the spelling matches, and while there is no file at the path.
pub fn misspelling(path: &Path, configured: &Path) -> Option<Misspelling> {
    entry_id(path)?;

    let written = configured
        .components()
        .filter(|part| matches!(part, Component::Normal(_) | Component::ParentDir))
        .count();
    let parts: Vec<Component> = path.components().collect();
    let (base, checked) = parts.split_at(parts.len().checked_sub(written)?);

    let mut actual: PathBuf = base.iter().collect();
    let mut differs = false;
    let mut only_unicode_form = true;

    for part in checked {
        let name = part.as_os_str();
        let listed = match part {
            Component::Normal(_) => listed_as(&actual, name),
            _ => None,
        };

        match listed {
            Some(listed) => {
                differs = true;
                only_unicode_form &= nfd(&listed) == nfd(name);
                actual.push(listed);
            }
            None => actual.push(name),
        }
    }

    differs.then_some(Misspelling {
        actual,
        only_unicode_form,
    })
}

fn nfd(name: &OsStr) -> Option<String> {
    name.to_str().map(|text| text.nfd().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::volume;

    fn tree(files: &[&str]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();

        for file in files {
            let file = root.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "x").unwrap();
        }

        (dir, root)
    }

    fn of(root: &Path, configured: &str) -> Option<Misspelling> {
        misspelling(&root.join(configured), Path::new(configured))
    }

    /// Catches a check of the last component alone, and one that reaches into the directory the
    /// config sits in.
    #[test]
    fn every_configured_component_is_compared_and_no_other() {
        let (_dir, root) = tree(&["conf/sub/app.env"]);
        if !volume::ignores_case(&root) {
            return;
        }

        let expected = Some(Misspelling {
            actual: root.join("conf/sub/app.env"),
            only_unicode_form: false,
        });
        assert_eq!(of(&root, "Conf/sub/APP.env"), expected);
        assert_eq!(
            misspelling(&root.join("CONF/sub/app.env"), Path::new("sub/app.env")),
            None
        );
        assert_eq!(of(&root, "conf/sub/app.env"), None);
        assert_eq!(of(&root, "conf/../conf/sub/app.env"), None);
        assert_eq!(of(&root, "Conf/missing.env"), None);

        let absolute = root.join("conf/SUB/app.env");
        assert_eq!(
            misspelling(&absolute, &absolute).map(|found| found.actual),
            Some(root.join("conf/sub/app.env"))
        );
    }

    #[test]
    fn a_difference_in_unicode_form_alone_is_told_from_one_in_case() {
        let (_dir, root) = tree(&["e\u{301}.env"]);
        if !volume::ignores_unicode_form(&root) {
            return;
        }

        let form_only = |configured| of(&root, configured).map(|found| found.only_unicode_form);
        assert_eq!(form_only("\u{e9}.env"), Some(true));

        if volume::ignores_case(&root) {
            assert_eq!(form_only("\u{c9}.env"), Some(false));
        }
    }
}
