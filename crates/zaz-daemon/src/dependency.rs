//! Dependency graph management for group orchestration.
//!
//! The `DependencyResolver` holds the graph of `depends_on` edges and nothing else. Which groups
//! wait, which are ready, and which must be skipped are worked out on demand from a view of the
//! groups' standing, so the resolver never keeps a second copy of group state that could drift
//! from the engine's.

use std::collections::{HashMap, HashSet};

/// How one group reads to the groups that depend on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// The group reached `Ready` in this instance and has not failed since.
    Ready,

    /// The group failed or was skipped, so a dependent cannot run.
    Blocked,

    /// The group waits for its own dependencies and has no start queued.
    Waiting,

    /// Anything else: not yet run, running, queued to start, stopping, or not in the config.
    Unresolved,
}

impl Standing {
    /// Whether a dependent has nothing more to wait for on a group of this standing.
    fn is_resolved(self) -> bool {
        matches!(self, Standing::Ready | Standing::Blocked)
    }
}

/// The groups an apply is stopping, which no cascade may reach until the commit.
///
/// It is a parameter of every route a poll can cascade through, never a mode of the engine, so
/// each route chooses what to do with a group in it. A group's standing says how it reads to its
/// dependents. This set says what may be done to the group itself.
#[derive(Debug, Clone, Copy)]
pub struct Stopping<'a>(&'a [String]);

impl<'a> Stopping<'a> {
    /// No group is being stopped.
    pub const NONE: Stopping<'static> = Stopping(&[]);

    /// The groups an apply is stopping.
    pub fn new(groups: &'a [String]) -> Self {
        Self(groups)
    }

    /// Whether an apply is stopping `group`.
    pub fn contains(&self, group: &str) -> bool {
        self.0.iter().any(|name| name == group)
    }
}

/// What a group about to start must do, given the standing of its dependencies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    /// Every dependency is ready.
    Run,

    /// These dependencies are not resolved yet.
    Wait(Vec<String>),

    /// A dependency failed or was skipped.
    Skip,
}

/// The waiting groups a dependency's new standing releases.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Released {
    /// Groups whose dependencies are all ready.
    pub start: Vec<String>,

    /// Groups whose dependencies are all resolved, with at least one failed or skipped.
    pub skip: Vec<String>,
}

/// What one group is doing that bears on whether it counts as restarting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Activity {
    /// A run, a planned start, or the readiness window of the group's own is in progress.
    pub running: bool,

    /// That run restarts the groups behind it. A reload's run does not.
    pub cascades: bool,

    /// A dependency restarted and the group has yet to.
    pub owed: bool,

    /// The group's services failed to come up, and no start of them is planned.
    pub failed_boot: bool,
}

impl Default for Activity {
    fn default() -> Self {
        Self {
            running: false,
            cascades: true,
            owed: false,
            failed_boot: false,
        }
    }
}

/// The groups that count as restarting, as one walk of the graph found them.
#[derive(Debug, Clone, Default)]
pub struct Restarting {
    groups: HashSet<String>,

    /// The ones whose dependents count as restarting too.
    holding: HashSet<String>,
}

impl Restarting {
    /// Whether `group` counts as restarting.
    pub fn counts(&self, group: &str) -> bool {
        self.groups.contains(group)
    }

    /// Whether the groups that depend on `group` have to wait for it.
    pub fn holds(&self, group: &str) -> bool {
        self.holding.contains(group)
    }

    /// How `group` reads to its dependents, given how it reads by its own state.
    ///
    /// A group that counts as restarting is neither ready nor failed yet.
    pub fn standing(&self, group: &str, standing: Standing) -> Standing {
        if standing.is_resolved() && self.counts(group) {
            Standing::Unresolved
        } else {
            standing
        }
    }
}

/// The `depends_on` graph of a config.
///
/// Its functions are pure. They read a `standing` view and return what the engine should do.
#[derive(Debug, Clone, Default)]
pub struct DependencyResolver {
    /// Reverse dependency map: group -> groups that depend on it.
    dependents: HashMap<String, Vec<String>>,

    /// Forward dependency map: group -> groups it depends on.
    dependencies: HashMap<String, Vec<String>>,
}

impl DependencyResolver {
    /// Create a new empty dependency resolver.
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a dependency resolver from (group name, dependencies) pairs.
    pub fn from_groups<'a, I>(groups: I) -> Self
    where
        I: IntoIterator<Item = (&'a str, &'a [String])>,
    {
        let mut resolver = Self::new();

        for (name, deps) in groups {
            resolver.add_group(name, deps);
        }

        resolver
    }

    /// Add a group with its dependencies.
    pub fn add_group(&mut self, name: &str, dependencies: &[String]) {
        self.dependencies
            .insert(name.to_string(), dependencies.to_vec());

        for dep in dependencies {
            self.dependents
                .entry(dep.clone())
                .or_default()
                .push(name.to_string());
        }
    }

    /// Get the dependencies for a group.
    pub fn get_dependencies(&self, group: &str) -> Vec<String> {
        self.dependencies.get(group).cloned().unwrap_or_default()
    }

    /// Get the dependents (reverse dependencies) for a group.
    pub fn get_dependents(&self, group: &str) -> Vec<String> {
        self.dependents.get(group).cloned().unwrap_or_default()
    }

    /// Work out which of `groups` count as restarting.
    ///
    /// A group counts while its own run is in progress, while it is owed a restart, or while a
    /// dependency holds it. An owed group behind a failed dependency does not count, since its
    /// restart has no end in sight.
    ///
    /// A failed boot does not count either, so it reads as failed although a task or a queued
    /// action of the group's own is in progress. The exception is an owed restart that is still on
    /// its way, which replaces the boot.
    ///
    /// A boot that times out behind an action already queued is held, and is not a failed boot yet.
    ///
    /// The result is worked out from the graph and the two views on every call, so no copy of it
    /// can go stale.
    pub fn restarting<'a>(
        &self,
        groups: impl IntoIterator<Item = &'a str>,
        standing: &impl Fn(&str) -> Standing,
        activity: &impl Fn(&str) -> Activity,
    ) -> Restarting {
        let mut found = Restarting::default();
        let mut seen = HashSet::new();

        for group in groups {
            self.visit_restarting(group, standing, activity, &mut seen, &mut found);
        }

        found
    }

    /// Settle one group of [`DependencyResolver::restarting`], after the ones it depends on.
    fn visit_restarting(
        &self,
        group: &str,
        standing: &impl Fn(&str) -> Standing,
        activity: &impl Fn(&str) -> Activity,
        seen: &mut HashSet<String>,
        found: &mut Restarting,
    ) {
        if !seen.insert(group.to_string()) {
            return;
        }

        let dependencies = self.get_dependencies(group);
        for dependency in &dependencies {
            self.visit_restarting(dependency, standing, activity, seen, found);
        }

        let held = dependencies.iter().any(|dep| found.holds(dep));
        let failed = dependencies
            .iter()
            .any(|dep| found.standing(dep, standing(dep)) == Standing::Blocked);
        let own = activity(group);

        let owed_on_its_way = own.owed && (held || !failed);
        let failure_stands = own.failed_boot && !owed_on_its_way;
        let counts = !failure_stands && (own.running || held || owed_on_its_way);

        if counts {
            found.groups.insert(group.to_string());
        }

        if held || (counts && own.cascades) {
            found.holding.insert(group.to_string());
        }
    }

    /// The dependencies of `group` that are neither ready nor blocked.
    fn unresolved(&self, group: &str, standing: &impl Fn(&str) -> Standing) -> Vec<String> {
        self.get_dependencies(group)
            .into_iter()
            .filter(|dep| !standing(dep).is_resolved())
            .collect()
    }

    /// Whether any dependency of `group` is blocked.
    fn any_blocked(&self, group: &str, standing: &impl Fn(&str) -> Standing) -> bool {
        self.get_dependencies(group)
            .iter()
            .any(|dep| standing(dep) == Standing::Blocked)
    }

    /// Decide what a group about to start does.
    ///
    /// A blocked dependency skips the group at once, even while another dependency is unresolved.
    /// That holds for a group that was rebuilt and has no history of waiting.
    pub fn gate(&self, group: &str, standing: &impl Fn(&str) -> Standing) -> Gate {
        if self.any_blocked(group, standing) {
            return Gate::Skip;
        }

        let unresolved = self.unresolved(group, standing);

        if unresolved.is_empty() {
            Gate::Run
        } else {
            Gate::Wait(unresolved)
        }
    }

    /// The waiting dependents of `group` that have nothing left to wait for.
    ///
    /// A dependent with another dependency still unresolved stays waiting. One whose dependencies
    /// are all resolved is skipped when any of them is blocked, and started otherwise.
    pub fn released_by(&self, group: &str, standing: &impl Fn(&str) -> Standing) -> Released {
        let mut released = Released::default();

        for dependent in self.get_dependents(group) {
            if standing(&dependent) != Standing::Waiting {
                continue;
            }

            if !self.unresolved(&dependent, standing).is_empty() {
                continue;
            }

            if self.any_blocked(&dependent, standing) {
                released.skip.push(dependent);
            } else {
                released.start.push(dependent);
            }
        }

        released
    }

    /// The groups to skip, transitively, now that `group` is blocked.
    ///
    /// `standing` must already read `group` as blocked. A waiting dependent is skipped once none
    /// of its dependencies is unresolved, and a group skipped here counts as blocked for the
    /// groups behind it.
    ///
    /// A group in `stopping` is neither skipped nor walked through, so the groups behind it keep
    /// waiting for the group the apply rebuilds.
    pub fn skip_walk(
        &self,
        group: &str,
        standing: &impl Fn(&str) -> Standing,
        stopping: Stopping<'_>,
    ) -> Vec<String> {
        let mut skipped: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut pending = vec![group.to_string()];

        while let Some(current) = pending.pop() {
            for dependent in self.get_dependents(&current) {
                if seen.contains(&dependent) || stopping.contains(&dependent) {
                    continue;
                }

                let view = |name: &str| {
                    if seen.contains(name) {
                        Standing::Blocked
                    } else {
                        standing(name)
                    }
                };

                if view(&dependent) != Standing::Waiting
                    || !self.unresolved(&dependent, &view).is_empty()
                {
                    continue;
                }

                seen.insert(dependent.clone());
                skipped.push(dependent.clone());
                pending.push(dependent);
            }
        }

        skipped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A standing view over a fixed table. A name the table lacks is unresolved.
    fn view<'a>(table: &'a [(&'a str, Standing)]) -> impl Fn(&str) -> Standing + 'a {
        move |name| {
            table
                .iter()
                .find(|(group, _)| *group == name)
                .map_or(Standing::Unresolved, |(_, standing)| *standing)
        }
    }

    fn resolver(groups: &[(&str, &[&str])]) -> DependencyResolver {
        let mut resolver = DependencyResolver::new();

        for (name, deps) in groups {
            let deps: Vec<String> = deps.iter().map(|d| d.to_string()).collect();
            resolver.add_group(name, &deps);
        }

        resolver
    }

    fn names(groups: &[&str]) -> Vec<String> {
        groups.iter().map(|g| g.to_string()).collect()
    }

    #[test]
    fn the_graph_answers_both_directions() {
        let resolver = resolver(&[("d", &[]), ("b", &["d"]), ("c", &["d"]), ("a", &["b", "c"])]);

        assert_eq!(resolver.get_dependencies("a"), names(&["b", "c"]));
        assert_eq!(resolver.get_dependents("d"), names(&["b", "c"]));
        assert!(resolver.get_dependencies("missing").is_empty());
        assert!(resolver.get_dependents("missing").is_empty());
    }

    #[test]
    fn from_groups_builds_the_same_graph() {
        let deps_a = names(&["b"]);
        let deps_b: Vec<String> = Vec::new();

        let resolver =
            DependencyResolver::from_groups([("a", deps_a.as_slice()), ("b", deps_b.as_slice())]);

        assert_eq!(resolver.get_dependencies("a"), names(&["b"]));
        assert_eq!(resolver.get_dependents("b"), names(&["a"]));
    }

    #[test]
    fn gate_runs_a_group_whose_dependencies_are_all_ready() {
        let resolver = resolver(&[("b", &[]), ("c", &[]), ("a", &["b", "c"])]);
        let standing = view(&[("b", Standing::Ready), ("c", Standing::Ready)]);

        assert_eq!(resolver.gate("a", &standing), Gate::Run);
        assert_eq!(resolver.gate("b", &standing), Gate::Run);
    }

    #[test]
    fn gate_waits_on_every_dependency_that_is_not_resolved() {
        let resolver = resolver(&[("b", &[]), ("c", &[]), ("a", &["b", "c"])]);
        let standing = view(&[("b", Standing::Ready), ("c", Standing::Waiting)]);

        assert_eq!(resolver.gate("a", &standing), Gate::Wait(names(&["c"])));
    }

    #[test]
    fn gate_skips_at_once_on_a_blocked_dependency() {
        let resolver = resolver(&[("b", &[]), ("c", &[]), ("a", &["b", "c"])]);
        let standing = view(&[("b", Standing::Blocked), ("c", Standing::Unresolved)]);

        assert_eq!(resolver.gate("a", &standing), Gate::Skip);
    }

    #[test]
    fn a_dependency_that_is_not_in_the_view_is_unresolved() {
        let resolver = resolver(&[("a", &["gone"])]);

        assert_eq!(resolver.gate("a", &view(&[])), Gate::Wait(names(&["gone"])));
    }

    #[test]
    fn released_by_starts_a_waiter_whose_last_dependency_resolved() {
        let resolver = resolver(&[("a", &[]), ("b", &["a"]), ("c", &["a"])]);
        let standing = view(&[
            ("a", Standing::Ready),
            ("b", Standing::Waiting),
            ("c", Standing::Waiting),
        ]);

        let released = resolver.released_by("a", &standing);

        assert_eq!(released.start, names(&["b", "c"]));
        assert!(released.skip.is_empty());
    }

    #[test]
    fn released_by_leaves_a_waiter_with_another_dependency_unresolved() {
        let resolver = resolver(&[("a", &[]), ("x", &[]), ("b", &["a", "x"])]);
        let standing = view(&[
            ("a", Standing::Ready),
            ("x", Standing::Unresolved),
            ("b", Standing::Waiting),
        ]);

        assert_eq!(resolver.released_by("a", &standing), Released::default());
    }

    #[test]
    fn released_by_ignores_groups_that_are_not_waiting() {
        let resolver = resolver(&[("a", &[]), ("ready", &["a"]), ("queued", &["a"])]);
        let standing = view(&[
            ("a", Standing::Ready),
            ("ready", Standing::Ready),
            ("queued", Standing::Unresolved),
        ]);

        assert_eq!(resolver.released_by("a", &standing), Released::default());
    }

    #[test]
    fn released_by_skips_a_waiter_once_every_dependency_resolved_and_one_is_blocked() {
        let resolver = resolver(&[("a", &[]), ("x", &[]), ("b", &["a", "x"])]);
        let standing = view(&[
            ("a", Standing::Ready),
            ("x", Standing::Blocked),
            ("b", Standing::Waiting),
        ]);

        let released = resolver.released_by("a", &standing);

        assert!(released.start.is_empty());
        assert_eq!(released.skip, names(&["b"]));
    }

    #[test]
    fn skip_walk_follows_a_chain() {
        let resolver = resolver(&[("a", &[]), ("b", &["a"]), ("c", &["b"])]);
        let standing = view(&[
            ("a", Standing::Blocked),
            ("b", Standing::Waiting),
            ("c", Standing::Waiting),
        ]);

        assert_eq!(
            resolver.skip_walk("a", &standing, Stopping::NONE),
            names(&["b", "c"])
        );
    }

    #[test]
    fn skip_walk_reaches_both_sides_of_a_diamond_once() {
        let resolver = resolver(&[("a", &[]), ("b", &["a"]), ("c", &["a"]), ("d", &["b", "c"])]);
        let standing = view(&[
            ("a", Standing::Blocked),
            ("b", Standing::Waiting),
            ("c", Standing::Waiting),
            ("d", Standing::Waiting),
        ]);

        let mut skipped = resolver.skip_walk("a", &standing, Stopping::NONE);
        skipped.sort();

        assert_eq!(skipped, names(&["b", "c", "d"]));
    }

    #[test]
    fn skip_walk_leaves_a_waiter_that_still_has_an_unresolved_dependency() {
        let resolver = resolver(&[("a", &[]), ("x", &[]), ("b", &["a", "x"]), ("c", &["b"])]);
        let standing = view(&[
            ("a", Standing::Blocked),
            ("x", Standing::Unresolved),
            ("b", Standing::Waiting),
            ("c", Standing::Waiting),
        ]);

        assert!(resolver
            .skip_walk("a", &standing, Stopping::NONE)
            .is_empty());
    }

    #[test]
    fn skip_walk_passes_over_groups_that_are_not_waiting() {
        let resolver = resolver(&[("a", &[]), ("b", &["a"]), ("c", &["b"])]);
        let standing = view(&[
            ("a", Standing::Blocked),
            ("b", Standing::Ready),
            ("c", Standing::Waiting),
        ]);

        assert!(resolver
            .skip_walk("a", &standing, Stopping::NONE)
            .is_empty());
    }

    /// A stopping group is neither skipped nor walked through, even when the view reads it as
    /// waiting. Catches a walk that marks `s` or carries on to `c` behind it.
    #[test]
    fn skip_walk_does_not_mark_or_cross_a_stopping_group() {
        let resolver = resolver(&[("a", &[]), ("s", &["a"]), ("c", &["s"]), ("d", &["a"])]);
        let standing = view(&[
            ("a", Standing::Blocked),
            ("s", Standing::Waiting),
            ("c", Standing::Waiting),
            ("d", Standing::Waiting),
        ]);
        let names_stopping = names(&["s"]);

        let skipped = resolver.skip_walk("a", &standing, Stopping::new(&names_stopping));

        assert_eq!(skipped, names(&["d"]));
    }

    /// The groups of `resolver` that count, given the few that are doing something.
    fn walk(
        resolver: &DependencyResolver,
        groups: &[&str],
        table: &[(&str, Standing)],
        busy: &[(&str, Activity)],
    ) -> Restarting {
        let activity = |name: &str| {
            busy.iter()
                .find(|(group, _)| *group == name)
                .map_or_else(Activity::default, |(_, activity)| *activity)
        };

        resolver.restarting(groups.iter().copied(), &view(table), &activity)
    }

    fn counted(found: &Restarting, groups: &[&str]) -> Vec<String> {
        groups
            .iter()
            .filter(|group| found.counts(group))
            .map(|group| group.to_string())
            .collect()
    }

    const RUNNING: Activity = Activity {
        running: true,
        cascades: true,
        owed: false,
        failed_boot: false,
    };

    const OWED: Activity = Activity {
        running: false,
        cascades: true,
        owed: true,
        failed_boot: false,
    };

    /// Everything behind a running group counts, listed in any order. Catches a walk that stops
    /// at direct dependents.
    #[test]
    fn a_running_group_counts_with_everything_behind_it() {
        let resolver = resolver(&[("a", &[]), ("x", &["a"]), ("c", &["x"]), ("other", &[])]);
        let groups = ["c", "other", "x", "a"];

        let found = walk(&resolver, &groups, &[], &[("a", RUNNING)]);

        assert_eq!(counted(&found, &groups), names(&["c", "x", "a"]));
    }

    /// A reload's run counts for its own group and for nothing behind it.
    #[test]
    fn a_run_that_does_not_cascade_counts_only_for_itself() {
        let resolver = resolver(&[("a", &[]), ("b", &["a"])]);
        let reload = Activity {
            running: true,
            cascades: false,
            owed: false,
            failed_boot: false,
        };

        let found = walk(&resolver, &["a", "b"], &[], &[("a", reload)]);

        assert_eq!(counted(&found, &["a", "b"]), names(&["a"]));
        assert!(!found.holds("a"));
    }

    /// An owed group behind only failed dependencies stops counting, so it holds up no one.
    #[test]
    fn an_owed_group_behind_a_failed_dependency_does_not_count() {
        let resolver = resolver(&[("a", &[]), ("b", &["a"]), ("c", &["b"])]);
        let standing = [("a", Standing::Blocked), ("b", Standing::Ready)];

        let found = walk(&resolver, &["a", "b", "c"], &standing, &[("b", OWED)]);

        assert_eq!(counted(&found, &["a", "b", "c"]), names(&[]));
    }

    /// With one failed and one restarting dependency the group still counts.
    #[test]
    fn one_restarting_dependency_outweighs_a_failed_one() {
        let resolver = resolver(&[("a", &[]), ("x", &[]), ("b", &["a", "x"])]);
        let standing = [("a", Standing::Blocked)];

        let found = walk(
            &resolver,
            &["a", "x", "b"],
            &standing,
            &[("x", RUNNING), ("b", OWED)],
        );

        assert!(found.counts("b"));
    }

    /// A failed group that is still owed a restart is not failed yet, so a skip walk and a gate
    /// read it as unresolved.
    #[test]
    fn a_restarting_group_is_neither_ready_nor_failed() {
        let resolver = resolver(&[("a", &[]), ("c", &["a"])]);
        let standing = [("c", Standing::Blocked)];

        let found = walk(&resolver, &["a", "c"], &standing, &[("c", OWED)]);

        assert_eq!(found.standing("c", Standing::Blocked), Standing::Unresolved);
        assert_eq!(found.standing("c", Standing::Ready), Standing::Unresolved);
        assert_eq!(found.standing("c", Standing::Waiting), Standing::Waiting);
    }
}
