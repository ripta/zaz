//! The files a config's environment is read from, and which levels each one feeds.
//!
//! The evaluation step hashes and matches these paths, and the engine registers them with the
//! watcher. Both need the same answer to "which paths belong to which level", so it lives here.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use zaz_config::{Config, EnvFileLevel};

/// The `env_watch` paths of every level that declares an `env_command`.
///
/// Levels whose commands are textually the same and run in the same directory share one
/// evaluation, so each of them gets the union of their lists. A change to any listed file then
/// refreshes every level that shares the command.
pub(crate) fn command_watch_paths(
    config: &Config,
    config_dir: &Path,
) -> HashMap<EnvFileLevel, Vec<PathBuf>> {
    let commands = zaz_config::env_command_sources(config, config_dir);
    let watches = zaz_config::env_watch_sources(config, config_dir);
    let mut by_level = HashMap::new();

    for command in &commands {
        let mut paths: Vec<PathBuf> = Vec::new();

        for watch in &watches {
            let shares = commands.iter().any(|other| {
                other.level == watch.level
                    && other.command == command.command
                    && other.working_dir == command.working_dir
            });

            if shares && !paths.contains(&watch.path) {
                paths.push(watch.path.clone());
            }
        }

        by_level.insert(command.level, paths);
    }

    by_level
}

/// Every watched source of a config, keyed by its path in the watcher's normal form.
#[derive(Debug, Clone, Default)]
pub(crate) struct SourceIndex {
    by_key: BTreeMap<PathBuf, Vec<EnvFileLevel>>,
    paths: Vec<PathBuf>,
    listed: Vec<ListedPath>,
    declared: Vec<Declared>,
}

/// One `env_file` or `env_watch` entry, with what is needed to compare its spelling to the disk.
#[derive(Debug, Clone)]
struct Declared {
    field: String,
    path: PathBuf,
    configured: String,
    key: PathBuf,
}

/// A configured source whose file the file system names differently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MisspelledSource {
    /// Every field that declares the path, such as `group 'api' env_file`.
    pub field: String,
    /// The path as the config spells it, resolved.
    pub path: PathBuf,
    /// The path as the file system names it.
    pub file: PathBuf,
    only_unicode_form: bool,
}

impl MisspelledSource {
    /// How the two spellings differ, and where that keeps the config from working.
    pub fn difference(&self) -> (&'static str, &'static str) {
        if self.only_unicode_form {
            (
                "another Unicode form",
                "Linux or another file system that tells Unicode forms apart",
            )
        } else {
            (
                "another letter case",
                "Linux or another case-sensitive file system",
            )
        }
    }
}

impl fmt::Display for MisspelledSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (form, elsewhere) = self.difference();

        write!(
            f,
            "{} {} is spelled in {form} than its file, {}. The same config does not find the file \
             on {elsewhere}.",
            self.field,
            self.path.display(),
            self.file.display()
        )
    }
}

/// Every source of a config whose file the file system names differently. A missing file has no
/// spelling to compare.
///
/// `config_dir` must be absolute. No file is opened.
pub fn misspelled_sources(config: &Config, config_dir: &Path) -> Vec<MisspelledSource> {
    SourceIndex::build(config, config_dir).misspelled(None)
}

/// One path an `env_watch` list names, kept for the load-time log.
#[derive(Debug, Clone)]
pub(crate) struct ListedPath {
    pub(crate) field: String,
    pub(crate) path: PathBuf,
}

impl SourceIndex {
    pub(crate) fn build(config: &Config, config_dir: &Path) -> Self {
        let mut index = Self::default();

        for source in zaz_config::env_file_sources(config, config_dir) {
            index.declare(&source.field, &source.path, source.configured);
            index.add(source.level, source.path);
        }

        let shared = command_watch_paths(config, config_dir);
        for (level, paths) in &shared {
            for path in paths {
                index.add(*level, path.clone());
            }
        }

        for source in zaz_config::env_watch_sources(config, config_dir) {
            index.declare(&source.field, &source.path, source.configured);
            index.listed.push(ListedPath {
                field: source.field,
                path: source.path,
            });
        }

        index
    }

    fn declare(&mut self, field: &str, path: &Path, configured: String) {
        self.declared.push(Declared {
            field: field.to_string(),
            path: path.to_path_buf(),
            configured,
            key: zaz_watch::normalize(path),
        });
    }

    /// The declared sources spelled differently from their files, one for each path. With `keys`,
    /// only the sources that have one of them are looked at.
    pub(crate) fn misspelled(&self, keys: Option<&HashSet<PathBuf>>) -> Vec<MisspelledSource> {
        let mut found: Vec<MisspelledSource> = Vec::new();

        for declared in &self.declared {
            if keys.is_some_and(|keys| !keys.contains(&declared.key)) {
                continue;
            }

            if let Some(source) = found.iter_mut().find(|s| s.path == declared.path) {
                source.field = format!("{}, {}", source.field, declared.field);
                continue;
            }

            let configured = Path::new(&declared.configured);
            if let Some(spelled) = zaz_watch::misspelling(&declared.path, configured) {
                found.push(MisspelledSource {
                    field: declared.field.clone(),
                    path: declared.path.clone(),
                    file: spelled.actual,
                    only_unicode_form: spelled.only_unicode_form,
                });
            }
        }

        found
    }

    /// Whether some field still declares `path`.
    pub(crate) fn declares(&self, path: &Path) -> bool {
        self.declared.iter().any(|declared| declared.path == path)
    }

    fn add(&mut self, level: EnvFileLevel, path: PathBuf) {
        let key = zaz_watch::normalize(&path);
        let levels = self.by_key.entry(key).or_default();

        if !levels.contains(&level) {
            levels.push(level);
        }
        if !self.paths.contains(&path) {
            self.paths.push(path);
        }
    }

    /// The paths to register with the watcher, as configured.
    pub(crate) fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    /// The paths an `env_watch` list names, with the field that named each.
    pub(crate) fn listed(&self) -> &[ListedPath] {
        &self.listed
    }

    /// The levels that read the source with this key.
    pub(crate) fn levels(&self, key: &Path) -> &[EnvFileLevel] {
        self.by_key.get(key).map(Vec::as_slice).unwrap_or(&[])
    }
}

/// The names of the groups whose environment the given levels feed.
///
/// A settings level feeds every group. Any other level feeds the group it sits in.
pub(crate) fn groups_fed_by(config: &Config, levels: &[EnvFileLevel]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();

    for level in levels {
        let index = match *level {
            EnvFileLevel::Settings => {
                names.extend(config.groups.iter().map(|g| g.name.clone()));
                continue;
            }
            EnvFileLevel::Group { group }
            | EnvFileLevel::Task { group, .. }
            | EnvFileLevel::Service { group, .. } => group,
        };

        if let Some(group) = config.groups.get(index) {
            names.push(group.name.clone());
        }
    }

    names.sort();
    names.dedup();
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(toml: &str) -> Config {
        zaz_config::parse_toml(toml).unwrap()
    }

    #[test]
    fn levels_that_share_a_command_share_its_watch_paths() {
        let config = config(
            "[[group]]\nname = \"a\"\nenv_command = \"direnv export json\"\nenv_watch = [\".envrc\"]\n\n\
             [[group]]\nname = \"b\"\nenv_command = \"direnv export json\"\nenv_watch = [\"flake.nix\"]\n\n\
             [[group]]\nname = \"c\"\nenv_command = \"other\"\nenv_watch = [\"c.lock\"]\n",
        );
        let paths = command_watch_paths(&config, Path::new("/cfg"));

        let a = &paths[&EnvFileLevel::Group { group: 0 }];
        assert_eq!(
            a,
            &[
                PathBuf::from("/cfg/.envrc"),
                PathBuf::from("/cfg/flake.nix")
            ]
        );
        assert_eq!(paths[&EnvFileLevel::Group { group: 1 }], *a);
        assert_eq!(
            paths[&EnvFileLevel::Group { group: 2 }],
            [PathBuf::from("/cfg/c.lock")]
        );
    }

    #[test]
    fn a_settings_source_feeds_every_group_and_a_group_source_only_its_own() {
        let config = config(
            "[[group]]\nname = \"a\"\n\n[[group.task]]\ncommand = \"t\"\n\n[[group]]\nname = \"b\"\n",
        );

        assert_eq!(
            groups_fed_by(&config, &[EnvFileLevel::Settings]),
            ["a", "b"]
        );
        assert_eq!(
            groups_fed_by(&config, &[EnvFileLevel::Task { group: 0, task: 0 }]),
            ["a"]
        );
    }
}
