//! Counting the files a watcher watches, by walking its trees.

use crate::known::WalkedFiles;
use crate::rule::{Root, Rule};
use crate::spelling;
use crate::watcher::Source;
use crate::{PatternSet, WalkError};
use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use walkdir::WalkDir;

/// What a count needs from a watcher, owned so that it can run on another thread.
#[derive(Debug, Clone)]
pub struct WalkPlan {
    pub(crate) rule: Rule,
    pub(crate) sources: Vec<Source>,
    pub(crate) source_dirs: HashSet<PathBuf>,
}

impl WalkPlan {
    /// The number of files the watcher watches, each counted once.
    ///
    /// That is every regular file under a watched tree that the patterns select, and every source
    /// that is a file in a watched directory. No link inside a tree is followed.
    ///
    /// A directory below a root that cannot be read is left out, as is one that vanishes during the
    /// walk. Any other failure fails the whole count, so it is never partial.
    pub fn count(&self, cancel: &AtomicBool) -> Result<usize, WalkError> {
        let mut count = 0;
        self.visit(cancel, &mut |_| count += 1)?;

        Ok(count)
    }

    /// What [`WalkPlan::count`] counts, and the names for [`Watcher::remember`](crate::Watcher::remember).
    pub fn walk(&self, cancel: &AtomicBool) -> Result<(usize, WalkedFiles), WalkError> {
        let mut count = 0;
        let mut files = WalkedFiles::default();
        self.visit(cancel, &mut |file| {
            count += 1;
            files.0.insert(file.to_path_buf());
        })?;

        Ok((count, files))
    }

    /// The same trees, with `set` as the only thing that selects a file in them.
    pub fn selecting(mut self, set: PatternSet) -> Self {
        self.rule.sets = [set].into();
        self.sources.clear();
        self
    }

    /// The files [`WalkPlan::count`] counts, sorted, each named as its events name it.
    pub fn files(&self, cancel: &AtomicBool) -> Result<Vec<PathBuf>, WalkError> {
        let mut files = Vec::new();
        self.visit(cancel, &mut |file| files.push(file.to_path_buf()))?;
        files.sort();

        Ok(files)
    }

    /// Hand each counted file to `on_file`. A file the trees select is named as its events name it.
    pub(crate) fn visit(
        &self,
        cancel: &AtomicBool,
        on_file: &mut dyn FnMut(&Path),
    ) -> Result<(), WalkError> {
        // The sources the trees have not counted yet, by the file each one resolves to.
        let mut sources: HashSet<PathBuf> = self
            .sources
            .iter()
            .filter_map(|source| self.source_file(source))
            .collect();

        if self.rule.has_patterns() {
            for root in self.outermost_roots() {
                self.visit_tree(root, cancel, &mut |reported, real| {
                    sources.remove(real);
                    on_file(reported);
                })?;
            }
        }

        check_cancelled(cancel)?;
        sources.iter().for_each(|file| on_file(file));

        Ok(())
    }

    fn visit_tree(
        &self,
        root: &Root,
        cancel: &AtomicBool,
        on_file: &mut dyn FnMut(&Path, &Path),
    ) -> Result<(), WalkError> {
        for entry in WalkDir::new(&root.reported).follow_links(false) {
            check_cancelled(cancel)?;

            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    let path = error.path().unwrap_or(&root.reported).to_path_buf();
                    let is_root = error.path() == Some(root.reported.as_path());

                    // The original error keeps its raw code and does not name the path again.
                    // Converting the walk's error would wrap it and lose both. Only a link loop
                    // has no original, and no link is followed.
                    let source = error
                        .into_io_error()
                        .unwrap_or_else(|| std::io::Error::other("file system loop"));

                    if !is_root && is_skippable(&source) {
                        continue;
                    }

                    return Err(WalkError::Io { path, source });
                }
            };

            if !entry.file_type().is_file() || !self.rule.matches(entry.path()) {
                continue;
            }

            let Ok(relative) = entry.path().strip_prefix(&root.reported) else {
                continue;
            };
            let real = root.real.join(relative);

            if self.rule.admits(&real) {
                on_file(entry.path(), &real);
            }
        }

        Ok(())
    }

    /// The roots that no other root holds, so a nested one is not walked twice.
    fn outermost_roots(&self) -> impl Iterator<Item = &Root> {
        self.rule.roots.iter().filter(|root| {
            !self
                .rule
                .roots
                .iter()
                .any(|other| other.real != root.real && root.real.starts_with(&other.real))
        })
    }

    /// The file a source counts as, when a save of it would be seen.
    ///
    /// That needs a file that still resolves to where it did when its watches were made. A dangling
    /// link has none, and neither does a link that was repointed since.
    fn source_file(&self, source: &Source) -> Option<PathBuf> {
        let registered = source.target.as_ref().unwrap_or(&source.real);
        let file = source.key.canonicalize().ok()?;

        // The same file under another spelling of the same name still fires.
        let is_registered = file == *registered
            || (spelling::fold(file.as_os_str()) == spelling::fold(registered.as_os_str())
                && spelling::entry_id(&file) == spelling::entry_id(registered));

        if !is_registered || !file.metadata().is_ok_and(|meta| meta.is_file()) {
            return None;
        }

        // The trees name a file as the disk does, and it must count once beside them.
        let file = spelling::on_disk(&file).unwrap_or(file);

        let is_watched = |path: &PathBuf| {
            path.parent()
                .is_some_and(|dir| self.rule.under_a_root(dir) || self.source_dirs.contains(dir))
        };

        (is_watched(&source.real) && is_watched(registered)).then_some(file)
    }
}

fn check_cancelled(cancel: &AtomicBool) -> Result<(), WalkError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(WalkError::Cancelled);
    }

    Ok(())
}

/// Whether a failure below a root only means that there is nothing there to watch: no permission,
/// gone, or no longer a directory.
fn is_skippable(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::PermissionDenied | ErrorKind::NotFound
    ) || error.raw_os_error() == Some(libc::ENOTDIR)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Watcher, WatcherConfig};
    use std::collections::BTreeSet;
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::time::{Duration, Instant};

    fn set(patterns: &[&str], ignore: &[&str], base: &Path) -> PatternSet {
        let owned = |list: &[&str]| list.iter().map(|p| p.to_string()).collect::<Vec<_>>();

        PatternSet::new(&owned(patterns), &owned(ignore), base).unwrap()
    }

    fn watching(root: &Path, sets: Vec<PatternSet>) -> Watcher {
        let mut watcher = Watcher::new(WatcherConfig {
            debounce: Duration::from_millis(30),
            ..Default::default()
        })
        .unwrap();
        watcher.watch(root).unwrap();
        watcher.set_patterns(sets);

        watcher
    }

    fn write(root: &Path, name: &str) -> PathBuf {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "x").unwrap();

        path
    }

    fn count(watcher: &Watcher) -> Result<usize, WalkError> {
        watcher.walk_plan().count(&AtomicBool::new(false))
    }

    fn counted(watcher: &Watcher) -> BTreeSet<PathBuf> {
        let mut files = BTreeSet::new();
        watcher
            .walk_plan()
            .visit(&AtomicBool::new(false), &mut |file| {
                files.insert(file.canonicalize().unwrap());
            })
            .unwrap();

        files
    }

    /// Every file a batch names, resolved, until `sentinel` has been seen and the watcher stays
    /// quiet.
    fn fired(watcher: &mut Watcher, sentinel: &Path) -> BTreeSet<PathBuf> {
        let deadline = Instant::now() + Duration::from_secs(15);
        let sentinel = sentinel.canonicalize().unwrap();
        let mut files = BTreeSet::new();
        let mut quiet_since = Instant::now();

        while Instant::now() < deadline {
            if let Some(events) = watcher.poll() {
                for event in events {
                    let file = event.source.unwrap_or(event.path);
                    if let Ok(file) = file.canonicalize() {
                        if file.is_file() {
                            files.insert(file);
                        }
                    }
                }
                quiet_since = Instant::now();
            }

            if files.contains(&sentinel) && quiet_since.elapsed() > Duration::from_millis(500) {
                return files;
            }

            std::thread::sleep(Duration::from_millis(25));
        }

        panic!("the sentinel never fired: {files:?}");
    }

    fn settle(watcher: &mut Watcher) {
        let quiet_until = Instant::now() + Duration::from_millis(700);

        while Instant::now() < quiet_until {
            watcher.poll();
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// A directory and a link to it are one directory to Linux, which reports a save under a single
    /// name. Catches a save that arrives under the link, so the patterns of the real directory miss
    /// it and those of the link fire for a file that does not count.
    ///
    /// The link moves in with its directory once the tree is watched, so its name is always the
    /// last one that Linux learns.
    #[test]
    fn a_save_fires_under_the_real_name_of_a_linked_directory() {
        for (pattern, fires) in [("packages/**", true), ("linked/**", false)] {
            let tree = tempfile::tempdir().unwrap();
            let staging = tempfile::tempdir().unwrap();
            let root = tree.path().canonicalize().unwrap();
            let file = write(&root, "packages/a/x.ts");

            let sets = vec![set(&[pattern], &[], &root), set(&["*.txt"], &[], &root)];
            let mut watcher = watching(&root, sets);
            settle(&mut watcher);

            let linked = staging.path().join("linked");
            fs::create_dir(&linked).unwrap();
            symlink(root.join("packages/a"), linked.join("a")).unwrap();
            fs::rename(&linked, root.join("linked")).unwrap();
            settle(&mut watcher);

            let expected = BTreeSet::from_iter(fires.then(|| file.clone()));
            assert_eq!(counted(&watcher), expected, "{pattern}");

            fs::write(&file, "changed").unwrap();
            let sentinel = write(&root, "sentinel.txt");

            let mut fired = fired(&mut watcher, &sentinel);
            fired.remove(&sentinel);
            assert_eq!(fired, expected, "{pattern}");
        }
    }

    /// Catches a count and an event filter that use different rules, so that a file counts and
    /// never fires, or fires and is not counted. Every file in and around the tree is saved, and
    /// the files that fired are compared with the files that count.
    #[test]
    fn every_counted_file_fires_and_no_other_does() {
        let tree = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = tree.path().canonicalize().unwrap();
        let outside = outside.path().canonicalize().unwrap();

        let files = [
            write(&root, "a.rs"),
            write(&root, "deep/er/b.rs"),
            write(&root, "notes.txt"),
            write(&root, "skipped/c.rs"),
            write(&root, "skipped/d.txt"),
            write(&root, ".env"),
            write(&outside, "out.env"),
            write(&outside, "out.rs"),
        ];
        symlink(&outside, root.join("linked_dir")).unwrap();
        symlink(outside.join("out.rs"), root.join("linked.rs")).unwrap();

        let sets = vec![
            set(&["**/*.rs"], &["skipped/**", "linked.rs"], &root),
            set(&["skipped/*.txt"], &[], &root),
        ];
        let mut watcher = watching(&root, sets);
        assert!(watcher
            .set_sources(&[root.join(".env"), outside.join("out.env")])
            .is_empty());
        watcher.settle();
        settle(&mut watcher);

        let expected: BTreeSet<PathBuf> =
            [0, 1, 4, 5, 6].iter().map(|&i| files[i].clone()).collect();
        assert_eq!(counted(&watcher), expected);
        assert_eq!(count(&watcher).unwrap(), expected.len());

        for file in &files {
            fs::write(file, "changed").unwrap();
        }
        let sentinel = write(&root, "sentinel.rs");

        let mut fired = fired(&mut watcher, &sentinel);
        fired.remove(&sentinel.canonicalize().unwrap());
        assert_eq!(fired, expected);
    }

    /// Catches a walk over the other path form, where an absolute pattern or a relative one stops
    /// matching once the config directory is reached through a link.
    #[test]
    fn a_linked_root_counts_as_its_real_path() {
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().canonicalize().unwrap().join("real");
        let link = temp.path().canonicalize().unwrap().join("link");
        write(&real, "a.rs");
        write(&real, "sub/b.rs");
        symlink(&real, &link).unwrap();

        for base in [&real, &link] {
            let watcher = watching(base, vec![set(&["**/*.rs"], &[], base)]);
            assert_eq!(count(&watcher).unwrap(), 2, "{base:?}");

            let watcher = watching(base, vec![set(&["sub/*.rs"], &[], base)]);
            assert_eq!(count(&watcher).unwrap(), 1, "{base:?}");
        }
    }

    /// An absolute pattern is matched against the path an event carries, which through a linked
    /// config directory differs between the platforms. Catches a walk that counts by the other
    /// form.
    #[test]
    fn an_absolute_pattern_counts_only_what_fires() {
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().canonicalize().unwrap().join("real");
        let link = temp.path().canonicalize().unwrap().join("link");
        let file = write(&real, "a.rs");
        symlink(&real, &link).unwrap();

        for spelling in [&real, &link] {
            let pattern = format!("{}/*.rs", spelling.display());
            // The sentinel's pattern is relative, so it fires on either platform.
            let sets = vec![set(&[&pattern], &[], &link), set(&["*.txt"], &[], &link)];
            let mut watcher = watching(&link, sets);
            settle(&mut watcher);

            let counted = counted(&watcher);
            fs::write(&file, "changed").unwrap();
            let sentinel = write(&real, "sentinel.txt");

            let mut fired = fired(&mut watcher, &sentinel);
            fired.remove(&sentinel);

            let counted: BTreeSet<PathBuf> =
                counted.into_iter().filter(|f| f != &sentinel).collect();
            assert_eq!(counted, fired, "{pattern}");

            fs::remove_file(&sentinel).unwrap();
        }
    }

    /// Catches a count that fails on a directory the daemon may not read, or that counts into it.
    #[test]
    fn an_unreadable_directory_is_left_out() {
        let tree = tempfile::tempdir().unwrap();
        write(tree.path(), "a.rs");
        write(tree.path(), "locked/b.rs");
        let locked = tree.path().join("locked");
        let watcher = watching(tree.path(), vec![set(&["**/*.rs"], &[], tree.path())]);

        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads any directory, so there is nothing to test there.
        let denied = fs::read_dir(&locked).is_err();
        let found = count(&watcher);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

        if denied {
            assert_eq!(found.unwrap(), 1);
        }
    }

    /// Counts three sibling directories of one file each. Once the first file is seen, `lose` is
    /// run on the two directories not yet read, so the race with their reads is forced. Returns
    /// the number of files seen.
    fn count_while_losing_directories(lose: impl Fn(&Path)) -> usize {
        let tree = tempfile::tempdir().unwrap();
        for dir in ["one", "two", "three"] {
            write(tree.path(), &format!("{dir}/a.rs"));
        }
        let watcher = watching(tree.path(), vec![set(&["**/*.rs"], &[], tree.path())]);
        let mut seen = 0;

        watcher
            .walk_plan()
            .visit(&AtomicBool::new(false), &mut |file| {
                seen += 1;
                let keep = file.parent().unwrap().file_name().unwrap().to_owned();
                for dir in ["one", "two", "three"] {
                    if keep != *dir {
                        lose(&tree.path().join(dir));
                    }
                }
            })
            .unwrap();

        seen
    }

    /// Catches a count that fails because a directory was removed between its listing and its
    /// read.
    #[test]
    fn a_directory_that_vanishes_is_not_a_failure() {
        let seen = count_while_losing_directories(|dir| fs::remove_dir_all(dir).unwrap());

        assert_eq!(seen, 1);
    }

    /// Catches a count that fails because a file took a directory's place between its listing and
    /// its read.
    #[test]
    fn a_directory_replaced_by_a_file_is_not_a_failure() {
        let seen = count_while_losing_directories(|dir| {
            fs::remove_dir_all(dir).unwrap();
            fs::write(dir, "x").unwrap();
        });

        assert_eq!(seen, 1);
    }

    /// Catches a partial or zero count reported for a tree that could not be read.
    #[test]
    fn a_root_that_cannot_be_read_fails_the_count() {
        let tree = tempfile::tempdir().unwrap();
        let root = tree.path().join("root");
        write(&root, "a.rs");
        let watcher = watching(&root, vec![set(&["**/*.rs"], &[], &root)]);

        fs::remove_dir_all(&root).unwrap();
        let error = count(&watcher).unwrap_err();
        assert!(matches!(error, WalkError::Io { .. }), "{error:?}");
        let message = error.to_string();
        assert_eq!(
            message.matches(&root.display().to_string()).count(),
            1,
            "{message}"
        );

        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o000)).unwrap();
        let denied = fs::read_dir(&root).is_err();
        let found = count(&watcher);
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();

        if denied {
            assert!(matches!(found, Err(WalkError::Io { .. })), "{found:?}");
        }
    }

    #[test]
    fn a_cancelled_count_has_no_result() {
        let tree = tempfile::tempdir().unwrap();
        write(tree.path(), "a.rs");
        let watcher = watching(tree.path(), vec![set(&["**/*.rs"], &[], tree.path())]);

        let found = watcher.walk_plan().count(&AtomicBool::new(true));

        assert!(matches!(found, Err(WalkError::Cancelled)), "{found:?}");
    }

    /// Catches a source link that is counted beside the file it points at.
    #[test]
    fn a_linked_source_counts_once_beside_its_matched_target() {
        let tree = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = tree.path().canonicalize().unwrap();
        let target = write(&root, "real.env");
        symlink(&target, root.join("one.env")).unwrap();
        symlink(&target, outside.path().join("two.env")).unwrap();

        let mut watcher = watching(&root, vec![set(&["real.env"], &[], &root)]);
        assert!(watcher
            .set_sources(&[root.join("one.env"), outside.path().join("two.env")])
            .is_empty());
        watcher.settle();

        assert_eq!(count(&watcher).unwrap(), 1);
    }

    /// A source counts only as a regular file that the watches made for it will report. Catches a
    /// count of a dangling link, of a link repointed since it was registered, and of a directory.
    #[test]
    fn a_source_that_cannot_fire_is_not_counted() {
        let tree = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let root = tree.path().canonicalize().unwrap();
        let outside = outside.path().canonicalize().unwrap();
        symlink(outside.join("missing"), outside.join("dangling.env")).unwrap();
        let first = write(&outside, "first.env");
        let second = write(elsewhere.path(), "second.env");
        symlink(&first, outside.join("moving.env")).unwrap();
        fs::create_dir(outside.join("dir.env")).unwrap();

        let mut watcher = watching(&root, Vec::new());
        assert!(watcher
            .set_sources(&[
                outside.join("dangling.env"),
                outside.join("moving.env"),
                outside.join("dir.env"),
                outside.join("absent.env"),
            ])
            .is_empty());
        watcher.settle();
        assert_eq!(count(&watcher).unwrap(), 1);

        fs::remove_file(outside.join("moving.env")).unwrap();
        symlink(&second, outside.join("moving.env")).unwrap();

        assert_eq!(count(&watcher).unwrap(), 0);
    }

    /// A source name that differs from the file's only by case opens on a volume that ignores
    /// case, and a save of the file fires it. Catches a count that leaves such a source out, or that
    /// counts it beside the file the tree selects.
    #[test]
    fn a_source_spelled_in_another_case_counts_as_its_file() {
        let tree = tempfile::tempdir().unwrap();
        let root = tree.path().canonicalize().unwrap();
        if !crate::volume::ignores_case(&root) {
            return;
        }
        write(&root, "app.env");

        for sets in [Vec::new(), vec![set(&["*.env"], &[], &root)]] {
            let mut watcher = watching(&root, sets);
            assert!(watcher
                .set_sources(&[root.join("APP.env"), root.join("App.env")])
                .is_empty());

            assert_eq!(count(&watcher).unwrap(), 1);
        }
    }

    #[test]
    fn a_nested_root_is_walked_once() {
        let tree = tempfile::tempdir().unwrap();
        write(tree.path(), "sub/a.rs");
        let mut watcher = watching(tree.path(), vec![set(&["**/*.rs"], &[], tree.path())]);
        watcher.watch(&tree.path().join("sub")).unwrap();

        assert_eq!(count(&watcher).unwrap(), 1);
    }

    /// Catches a listing that hands one group the files or sources of another, or that names a file
    /// in another form than its events do.
    #[test]
    fn a_listing_holds_only_what_its_own_set_selects() {
        let tree = tempfile::tempdir().unwrap();
        let root = tree.path().canonicalize().unwrap();
        let expected = [write(&root, "a/x.go"), write(&root, "b.go")];
        write(&root, "gen/y.go");
        write(&root, "node_modules/z.go");
        write(&root, "notes.txt");
        let env = write(&root, ".env");

        let mut watcher = watching(tree.path(), vec![set(&["*.txt"], &[], &root)]);
        watcher.set_sources(&[env]);

        let go = set(&["**/*.go"], &["gen/**"], &root);
        let listed = watcher
            .walk_plan()
            .selecting(go)
            .files(&AtomicBool::new(false));

        assert_eq!(listed.unwrap(), expected);
    }
}
