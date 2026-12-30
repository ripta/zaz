//! Glob pattern matching.

use crate::WatchError;
use globset::{Glob, GlobSet, GlobSetBuilder};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// The patterns every [`PatternSet`] excludes, on top of its own.
const DEFAULT_IGNORES: &[&str] = &[
    "**/.git/**",
    "**/.hg/**",
    "**/.svn/**",
    "**/.DS_Store",
    "**/node_modules/**",
    "**/target/**",
    "**/*.swp",
    "**/*~",
    "**/#*#",
    "**/.#*",
];

static DEFAULT_EXCLUDE: LazyLock<GlobSet> = LazyLock::new(|| {
    let patterns: Vec<String> = DEFAULT_IGNORES.iter().map(|p| p.to_string()).collect();

    build_globset(&patterns).expect("the default ignores are valid globs")
});

/// The patterns that are ignored in every group, for version control, build output, and editor
/// files.
pub fn default_ignores() -> &'static [&'static str] {
    DEFAULT_IGNORES
}

/// A compiled set of glob patterns for matching file paths.
///
/// A pattern is written relative to a base directory, the config directory. The watcher reports
/// absolute paths, so a path under the base is tested in its relative form as well as in full. A
/// pattern that matches the absolute path, such as `/home/x/**`, keeps matching. A leading `./`
/// names the base, as it does for every other relative path in the config.
///
/// The default ignores always apply, and only to the relative form. A project that itself sits under
/// a directory named `target` would otherwise lose every file.
#[derive(Debug, Clone)]
pub struct PatternSet {
    include: GlobSet,
    exclude: GlobSet,

    /// The base as given, and its canonical form when that differs. An event can arrive through
    /// either, such as `/private/var` against `/var` on macOS.
    bases: Vec<PathBuf>,
}

impl PatternSet {
    /// Create a new pattern set from include and exclude patterns, relative to `base`.
    pub fn new(include: &[String], exclude: &[String], base: &Path) -> Result<Self, WatchError> {
        let include = build_globset(include)?;
        let exclude = build_globset(exclude)?;

        let mut bases = vec![base.to_path_buf()];
        if let Ok(canonical) = base.canonicalize() {
            if canonical != base {
                bases.push(canonical);
            }
        }

        Ok(Self {
            include,
            exclude,
            bases,
        })
    }

    /// Check if a path matches this pattern set (included and not excluded).
    ///
    /// Each set is tested against the path and, for a path under the base, its relative form. A
    /// path is excluded when either form matches an exclude pattern.
    pub fn matches(&self, path: &Path) -> bool {
        let relative = self
            .bases
            .iter()
            .find_map(|base| path.strip_prefix(base).ok());

        let hit = |set: &GlobSet| set.is_match(path) || relative.is_some_and(|r| set.is_match(r));

        let ignored_by_default = relative.is_some_and(|r| DEFAULT_EXCLUDE.is_match(r));

        hit(&self.include) && !hit(&self.exclude) && !ignored_by_default
    }

    /// Whether the default ignores cover everything under `dir`, so that no file there can match.
    pub(crate) fn ignores_all_under(&self, dir: &Path) -> bool {
        // Every default ignore that covers one plain name in a directory covers them all.
        self.bases
            .iter()
            .find_map(|base| dir.strip_prefix(base).ok())
            .is_some_and(|relative| DEFAULT_EXCLUDE.is_match(relative.join("file")))
    }

    /// Check if this pattern set has any include patterns.
    pub fn is_empty(&self) -> bool {
        self.include.is_empty()
    }
}

impl Default for PatternSet {
    fn default() -> Self {
        Self {
            include: GlobSet::empty(),
            exclude: GlobSet::empty(),
            bases: Vec::new(),
        }
    }
}

fn build_globset(patterns: &[String]) -> Result<GlobSet, WatchError> {
    let mut builder = GlobSetBuilder::new();

    for pattern in patterns {
        let mut relative = pattern.as_str();
        while let Some(rest) = relative.strip_prefix("./") {
            relative = rest;
        }

        let glob = Glob::new(relative).map_err(|e| WatchError::InvalidPattern {
            pattern: pattern.clone(),
            source: e,
        })?;
        builder.add(glob);
    }

    builder.build().map_err(|e| WatchError::InvalidPattern {
        pattern: "<combined>".to_string(),
        source: e,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The watcher reports absolute paths, and a pattern is written relative to the config
    /// directory. Catches a matcher that tests only the absolute path, where a glob that does not
    /// start with `*` can never match, and a relative `ignore` never excludes. Patterns that
    /// match the absolute path today must keep matching.
    #[test]
    fn test_patterns_match_relative_to_the_base_or_absolute() {
        let cases: &[(&[&str], &[&str], &str, bool)] = &[
            (&["a.txt"], &[], "/proj/a.txt", true),
            (&["a*.txt"], &[], "/proj/abc.txt", true),
            (&["src/**/*.go"], &[], "/proj/src/cmd/main.go", true),
            (&["./go.mod"], &[], "/proj/go.mod", true),
            (&["a.txt"], &[], "/proj/sub/a.txt", false),
            (&["a.txt"], &[], "/other/a.txt", false),
            (&["/proj/**"], &[], "/proj/a.txt", true),
            (&["**/*.go"], &["build/**"], "/proj/build/main.go", false),
            (&["**/*.go"], &["./build/**"], "/proj/build/main.go", false),
            (
                &["**/*.go"],
                &["/proj/build/**"],
                "/proj/build/main.go",
                false,
            ),
            (&["**/*.go"], &["build/**"], "/proj/src/main.go", true),
        ];

        for (include, exclude, path, expected) in cases {
            let include: Vec<String> = include.iter().map(|p| p.to_string()).collect();
            let exclude: Vec<String> = exclude.iter().map(|p| p.to_string()).collect();
            let set = PatternSet::new(&include, &exclude, Path::new("/proj")).unwrap();

            assert_eq!(
                set.matches(Path::new(path)),
                *expected,
                "patterns {include:?}, ignore {exclude:?}, path {path}"
            );
        }
    }

    /// The watcher can report a path through the canonical directory while the config directory
    /// was given through a symlink, such as `/private/var` against `/var` on macOS. A relative
    /// pattern still matches.
    #[test]
    fn test_a_relative_pattern_matches_through_a_symlinked_base() {
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("real");
        let link = temp.path().join("link");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let set = PatternSet::new(&["a.txt".to_string()], &[], &link).unwrap();
        let canonical = real.canonicalize().unwrap().join("a.txt");

        assert!(set.matches(&canonical), "{canonical:?}");
        assert!(set.matches(&link.join("a.txt")));
    }

    #[test]
    fn test_pattern_matching() {
        let patterns = PatternSet::new(
            &["**/*.rs".to_string()],
            &["**/target/**".to_string()],
            Path::new("/proj"),
        )
        .unwrap();

        assert!(patterns.matches(Path::new("src/main.rs")));
        assert!(patterns.matches(Path::new("crates/foo/src/lib.rs")));
        assert!(!patterns.matches(Path::new("target/debug/main.rs")));
        assert!(!patterns.matches(Path::new("README.md")));
    }

    /// Catches the default ignores being listed and never applied, and a project that itself sits
    /// under a directory named like one of them losing every file.
    #[test]
    fn the_default_ignores_apply_below_the_base_alone() {
        let cases = [
            ("src/main.rs", true),
            ("target/debug/out.txt", false),
            ("web/node_modules/left-pad/index.js", false),
            (".git/HEAD", false),
            ("src/.main.rs.swp", false),
            ("src/main.rs~", false),
            ("src/targets/a.rs", true),
        ];

        for base in ["/proj", "/home/target/proj", "/home/node_modules/proj"] {
            let set = PatternSet::new(&["**/*".to_string()], &[], Path::new(base)).unwrap();

            for (path, expected) in cases {
                let path = Path::new(base).join(path);
                assert_eq!(set.matches(&path), expected, "{}", path.display());
            }
        }
    }
}
