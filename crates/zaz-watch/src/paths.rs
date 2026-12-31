//! The path normal form shared by watched sources and watcher events.
//!
//! macOS reports real paths, so a project under a symlink such as `/var/folders` would never match
//! a source named through the link. Both sides are therefore compared in one form. The parent
//! directory is canonicalized through its deepest existing ancestor. The last component is kept as
//! written and never resolved, so a source that does not exist yet and a deleted source keep one
//! key across create and delete.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Put `path` in the normal form described in the module docs.
pub fn normalize(path: &Path) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());

    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => canonical_through_ancestor(parent).join(name),
        _ => path,
    }
}

/// The key of a watched source: its path as written, made absolute.
///
/// No link in it is resolved. The source stays the same one when a link to its directory is pointed
/// at another directory, and only [`normalize`] of the key then leads elsewhere.
pub fn source_key(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// [`normalize`] with the parent resolutions of one batch of paths remembered in `parents`.
///
/// A burst of events shares a handful of directories, so the canonicalize calls are made once per
/// directory.
pub fn normalize_cached(path: &Path, parents: &mut HashMap<PathBuf, PathBuf>) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());

    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => parents
            .entry(parent.to_path_buf())
            .or_insert_with(|| canonical_through_ancestor(parent))
            .join(name),
        _ => path,
    }
}

/// Resolve every component of `dir`, through its deepest existing ancestor.
pub fn resolve_dir(dir: &Path) -> PathBuf {
    let dir = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());

    canonical_through_ancestor(&dir)
}

/// Canonicalize `dir`, or its deepest existing ancestor with the missing tail appended as written.
fn canonical_through_ancestor(dir: &Path) -> PathBuf {
    let mut tail: Vec<OsString> = Vec::new();
    let mut current = dir.to_path_buf();

    loop {
        if let Ok(mut resolved) = current.canonicalize() {
            resolved.extend(tail.iter().rev());
            return resolved;
        }

        match (current.file_name(), current.parent()) {
            (Some(name), Some(parent)) => {
                tail.push(name.to_os_string());
                current = parent.to_path_buf();
            }
            _ => return dir.to_path_buf(),
        }
    }
}

/// How many links [`follow_links`] follows before it gives up on a chain.
const MAX_LINK_HOPS: usize = 40;

/// Where a path leads when it is a symlink, in normal form.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LinkChain {
    /// The links between the path and its target, in order. Repointing one moves the target.
    pub middle: Vec<PathBuf>,

    /// The file at the end, which may not exist yet. A loop of links has none.
    pub target: Option<PathBuf>,
}

/// Follow the links that start at `path`, one at a time, up to the first path that is missing or is
/// not a link. The chain is empty when `path` is not a link.
pub fn follow_links(path: &Path) -> LinkChain {
    let mut chain = LinkChain::default();
    let mut hop = path.to_path_buf();

    for _ in 0..MAX_LINK_HOPS {
        let Ok(next) = std::fs::read_link(&hop) else {
            // The file system can spell the end another way than the last link does.
            chain.target = chain.middle.pop().map(|end| match path.canonicalize() {
                Ok(real) => normalize(&real),
                Err(_) => end,
            });
            return chain;
        };
        let Some(dir) = hop.parent() else {
            return chain;
        };

        // A `..` stays in the path for the file system to resolve. Behind a linked directory it
        // does not name what removing it as text would.
        hop = normalize(&dir.join(next));

        if hop == path || chain.middle.contains(&hop) {
            return chain;
        }
        chain.middle.push(hop.clone());
    }

    chain
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_existing_parent_resolves_and_the_last_component_stays() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().canonicalize().unwrap();
        std::fs::create_dir(real.join("real")).unwrap();
        std::os::unix::fs::symlink(real.join("real"), real.join("alias")).unwrap();

        assert_eq!(
            normalize(&real.join("alias").join(".env")),
            real.join("real").join(".env")
        );
    }

    #[test]
    fn a_missing_parent_keeps_its_tail_under_the_deepest_existing_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().canonicalize().unwrap();

        assert_eq!(
            normalize(&real.join("a").join("b").join(".env")),
            real.join("a").join("b").join(".env")
        );
    }

    #[test]
    fn a_symlinked_last_component_is_not_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().canonicalize().unwrap();
        std::fs::write(real.join("target"), "x").unwrap();
        std::os::unix::fs::symlink(real.join("target"), real.join("link")).unwrap();

        assert_eq!(normalize(&real.join("link")), real.join("link"));
        assert_eq!(
            follow_links(&real.join("link")).target,
            Some(real.join("target"))
        );
        assert_eq!(follow_links(&real.join("target")).target, None);
    }

    /// A temp dir in real form, holding `links`, each a link name and what it points at.
    fn links(links: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().canonicalize().unwrap();

        for (name, points_at) in links {
            let link = real.join(name);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(points_at, link).unwrap();
        }

        (dir, real)
    }

    #[test]
    fn a_dangling_link_names_the_file_it_waits_for() {
        let (_dir, real) = links(&[("link", "missing/app.env")]);

        assert_eq!(
            follow_links(&real.join("link")).target,
            Some(real.join("missing/app.env"))
        );
    }

    /// Catches a `..` that is collapsed as text. Behind a linked directory it names the parent of
    /// the directory the link leads to.
    #[test]
    fn a_relative_dangling_link_resolves_from_the_directory_that_holds_it() {
        let (_dir, real) = links(&[
            ("near/link", "../far/app.env"),
            ("alias", "deep/inner"),
            ("through", "alias/../app.env"),
        ]);
        std::fs::create_dir_all(real.join("deep/inner")).unwrap();

        assert_eq!(
            follow_links(&real.join("near/link")).target,
            Some(real.join("far/app.env"))
        );
        assert_eq!(
            follow_links(&real.join("through")).target,
            Some(real.join("deep/app.env"))
        );
    }

    /// Catches a walk that stops after one link, or that resolves a later link from the directory
    /// of the first.
    #[test]
    fn a_dangling_chain_names_its_links_and_its_missing_end() {
        let (_dir, real) = links(&[
            ("first", "sub/second"),
            ("sub/second", "third"),
            ("sub/third", "../end/app.env"),
        ]);

        assert_eq!(
            follow_links(&real.join("first")),
            LinkChain {
                middle: vec![real.join("sub/second"), real.join("sub/third")],
                target: Some(real.join("end/app.env")),
            }
        );
    }

    /// Catches a walk that never ends, or that forgets the links of a loop. The second loop does not
    /// lead back to where the walk began.
    #[test]
    fn a_loop_of_links_has_no_target() {
        let (_dir, real) = links(&[("one", "two"), ("two", "one"), ("into", "one")]);

        for (start, middle) in [("one", vec!["two"]), ("into", vec!["one", "two"])] {
            assert_eq!(
                follow_links(&real.join(start)),
                LinkChain {
                    middle: middle.iter().map(|name| real.join(name)).collect(),
                    target: None,
                }
            );
        }
    }
}
