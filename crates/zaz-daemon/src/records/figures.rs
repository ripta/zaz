//! Percentiles of run durations, computed from records as they are read.
//!
//! Nothing here reads a disk. Every list of records is newest first.

use zaz_config::Config;

use super::{
    DefinitionState, Figures, LeftOut, Outcomes, RecordKind, RecordTarget, RunEnd, RunKind,
    SpawnedKind, SpawnedProcess, StoredRecord, TriggerKind, WriterKind,
};

/// The most runs a figure covers.
const WINDOW: usize = 100;

const RUN_KINDS: [RunKind; 3] = [RunKind::Daemon, RunKind::FileChange, RunKind::ZazTask];

/// What the running config says about the name a read asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Definition {
    NotLoaded,
    Absent,
    Task {
        command: String,
    },

    /// What each kind of run spawns, in the order of [`RUN_KINDS`].
    Group {
        sets: Vec<(RunKind, Vec<SpawnedProcess>)>,
    },

    Service,
}

impl Definition {
    pub(crate) fn of(
        config: &Config,
        target: RecordTarget,
        group: &str,
        name: Option<&str>,
    ) -> Self {
        let Some(group) = config.groups.iter().find(|g| g.name == group) else {
            return Self::Absent;
        };
        let name = name.unwrap_or_default();

        match target {
            RecordTarget::Task => {
                group
                    .tasks
                    .iter()
                    .find(|task| task.name() == name)
                    .map_or(Self::Absent, |task| Self::Task {
                        command: task.command.clone(),
                    })
            }
            RecordTarget::Service => {
                if group.services.iter().any(|service| service.name() == name) {
                    Self::Service
                } else {
                    Self::Absent
                }
            }
            RecordTarget::Group => Self::Group {
                sets: RUN_KINDS
                    .into_iter()
                    .map(|kind| (kind, spawned_by(group, kind)))
                    .collect(),
            },
        }
    }

    pub(super) fn state(&self) -> DefinitionState {
        match self {
            Self::NotLoaded => DefinitionState::NotLoaded,
            Self::Absent => DefinitionState::Absent,
            Self::Task { .. } | Self::Group { .. } | Self::Service => DefinitionState::Current,
        }
    }
}

/// What a run of `kind` spawns of `group`, in a fixed order.
fn spawned_by(group: &zaz_config::Group, kind: RunKind) -> Vec<SpawnedProcess> {
    let tasks = group
        .tasks
        .iter()
        .filter(|task| kind == RunKind::FileChange || !task.on_change_only)
        .map(|task| SpawnedProcess {
            kind: SpawnedKind::Task,
            name: task.name().to_string(),
            command: task.command.clone(),
        });
    // `zaz run-tasks` starts no service.
    let services = group
        .services
        .iter()
        .filter(|_| kind != RunKind::ZazTask)
        .map(|service| SpawnedProcess {
            kind: SpawnedKind::Service,
            name: service.name().to_string(),
            command: service.command.clone(),
        });

    ordered(tasks.chain(services).collect())
}

fn ordered(mut processes: Vec<SpawnedProcess>) -> Vec<SpawnedProcess> {
    processes.sort_by(|a, b| (a.kind, &a.name, &a.command).cmp(&(b.kind, &b.name, &b.command)));
    processes
}

/// Whether the run started no process. It is stored as taking about no time, which would read as a
/// duration of 0.
pub(super) fn started_nothing(record: &StoredRecord) -> bool {
    let record = &record.record;

    match record.kind {
        RecordKind::Group => record.spawned.is_empty(),
        _ => matches!(record.end, RunEnd::NeverSpawned(_)),
    }
}

/// One population of runs being measured.
struct Tally {
    figures: Figures,

    /// The durations of the newest runs that matched, at most [`WINDOW`].
    durations: Vec<u64>,
}

impl Tally {
    fn new(outcomes: Outcomes) -> Self {
        Self {
            figures: Figures {
                last: WINDOW,
                outcomes,
                command: None,
                runs: Vec::new(),
                processes: Vec::new(),
                p50_ms: None,
                p95_ms: None,
                max_ms: None,
                matched: 0,
                measured: 0,
                left_out: LeftOut::default(),
            },
            durations: Vec::new(),
        }
    }

    /// Count one run under the first filter that leaves it out, or else measure it.
    fn count(&mut self, record: &StoredRecord, of_definition: bool, succeeded: bool) {
        let left_out = &mut self.figures.left_out;

        if !of_definition {
            left_out.other_definition += 1;
        } else if !succeeded && self.figures.outcomes == Outcomes::Successes {
            left_out.outcome += 1;
        } else if started_nothing(record) {
            left_out.no_duration += 1;
        } else {
            self.figures.matched += 1;
            if self.durations.len() < WINDOW {
                let duration = record.record.duration.as_millis();
                self.durations
                    .push(u64::try_from(duration).unwrap_or(u64::MAX));
            }
        }
    }

    fn finish(mut self) -> Figures {
        self.durations.sort_unstable();

        self.figures.measured = self.durations.len() as u64;
        self.figures.p50_ms = nearest_rank(&self.durations, 50);
        self.figures.p95_ms = nearest_rank(&self.durations, 95);
        self.figures.max_ms = self.durations.last().copied();

        self.figures
    }
}

/// The smallest of the sorted durations that at least `percent` of them do not exceed.
fn nearest_rank(sorted: &[u64], percent: usize) -> Option<u64> {
    let rank = (percent * sorted.len()).div_ceil(100);

    sorted.get(rank.checked_sub(1)?).copied()
}

/// A run counts as a success only when it is known to be one: any end or stop reason this build
/// does not know is not.
fn task_succeeded(record: &StoredRecord) -> bool {
    record.record.end == RunEnd::Exited(0) && record.record.stopper.is_none()
}

fn group_succeeded(record: &StoredRecord) -> bool {
    record.record.end == RunEnd::Ready && record.record.stopper.is_none()
}

/// The figures of one task. Without a current definition, they cover the command of the newest
/// record.
pub(super) fn task_figures(
    records: &[StoredRecord],
    definition: &Definition,
    outcomes: Outcomes,
) -> Figures {
    let command = match definition {
        Definition::Task { command } => Some(command.clone()),
        _ => records.first().and_then(|r| r.record.command.clone()),
    };

    let mut tally = Tally::new(outcomes);
    for record in records {
        let of_definition = record.record.command == command;
        tally.count(record, of_definition, task_succeeded(record));
    }
    tally.figures.command = command;

    tally.finish()
}

/// The kind of run a record is of, from who wrote it and what started it. None when a newer zaz
/// wrote either.
fn run_kind(record: &StoredRecord) -> Option<RunKind> {
    let trigger = match record.record.trigger {
        None | Some(TriggerKind::Unknown) => return None,
        Some(trigger) => trigger,
    };

    match record.writer {
        WriterKind::Task => Some(RunKind::ZazTask),
        WriterKind::Daemon if trigger == TriggerKind::FileChange => Some(RunKind::FileChange),
        WriterKind::Daemon => Some(RunKind::Daemon),
        WriterKind::Unknown => None,
    }
}

/// Whether what a run spawned is what a run of `set` spawns.
///
/// Every task of a run is listed at once, and each service only when it spawns. A run that did not
/// reach `Ready` may then list fewer services than its set has.
fn fits(record: &StoredRecord, set: &[SpawnedProcess]) -> bool {
    let spawned = ordered(record.record.spawned.clone());

    if record.record.end == RunEnd::Ready {
        return spawned == set;
    }

    of_kind(&spawned, SpawnedKind::Task).eq(of_kind(set, SpawnedKind::Task))
        && spawned.iter().all(|process| set.contains(process))
}

fn of_kind(
    processes: &[SpawnedProcess],
    kind: SpawnedKind,
) -> impl Iterator<Item = &SpawnedProcess> {
    processes.iter().filter(move |process| process.kind == kind)
}

/// What each kind of run spawned last, for a group with no current definition.
///
/// The newest run of a kind stands for it. One that did not reach `Ready` may have ended before its
/// services spawned, so the newest `Ready` run with the same tasks and all of its services stands
/// in for it.
fn recorded_sets(records: &[StoredRecord]) -> Vec<(RunKind, Vec<SpawnedProcess>)> {
    RUN_KINDS
        .into_iter()
        .filter_map(|kind| {
            let mut of_this_kind = records.iter().filter(|r| run_kind(r) == Some(kind));
            let newest = of_this_kind.next()?;
            let own = ordered(newest.record.spawned.clone());
            if group_succeeded(newest) {
                return Some((kind, own));
            }

            let set = of_this_kind
                .filter(|r| group_succeeded(r))
                .map(|r| ordered(r.record.spawned.clone()))
                .find(|set| fits(newest, set))
                .unwrap_or(own);

            Some((kind, set))
        })
        .collect()
}

/// The figures of each set of one group, and the number of runs that belong to none.
pub(super) fn group_figures(
    records: &[StoredRecord],
    definition: &Definition,
    outcomes: Outcomes,
) -> (Vec<Figures>, u64) {
    let sets = match definition {
        Definition::Group { sets } => sets.clone(),
        _ => recorded_sets(records),
    };

    let mut tallies: Vec<Tally> = Vec::new();
    for (kind, set) in sets {
        match tallies.iter_mut().find(|t| t.figures.processes == set) {
            Some(tally) => tally.figures.runs.push(kind),
            None => {
                let mut tally = Tally::new(outcomes);
                tally.figures.runs.push(kind);
                tally.figures.processes = set;
                tallies.push(tally);
            }
        }
    }

    let mut unplaced = 0;
    for record in records {
        let tally = run_kind(record)
            .and_then(|kind| tallies.iter_mut().find(|t| t.figures.runs.contains(&kind)));
        let Some(tally) = tally else {
            unplaced += 1;
            continue;
        };

        let of_definition = fits(record, &tally.figures.processes);
        tally.count(record, of_definition, group_succeeded(record));
    }

    (tallies.into_iter().map(Tally::finish).collect(), unplaced)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use zaz_config::{ServiceCommand, TaskCommand};

    use super::*;
    use crate::records::{Record, Stopper};
    use crate::time::EpochMillis;

    fn stored(kind: RecordKind, end: RunEnd, millis: u64) -> StoredRecord {
        StoredRecord {
            id: 0,
            record: Record {
                kind,
                group: "g".to_string(),
                name: String::new(),
                command: None,
                started: EpochMillis::from_millis(0),
                finished: EpochMillis::from_millis(millis),
                duration: Duration::from_millis(millis),
                ready: None,
                usage: None,
                end,
                stopper: None,
                trigger: None,
                spawned: Vec::new(),
            },
            writer: WriterKind::Daemon,
            version: "0".to_string(),
        }
    }

    fn task(command: &str, end: RunEnd, millis: u64) -> StoredRecord {
        let mut record = stored(RecordKind::Task, end, millis);
        record.record.command = Some(command.to_string());
        record
    }

    fn ok(millis: u64) -> StoredRecord {
        task("B", RunEnd::Exited(0), millis)
    }

    fn failed(millis: u64) -> StoredRecord {
        task("B", RunEnd::Exited(1), millis)
    }

    fn stopped(mut record: StoredRecord, by: Stopper) -> StoredRecord {
        record.record.stopper = Some(by);
        record
    }

    fn current() -> Definition {
        Definition::Task {
            command: "B".to_string(),
        }
    }

    /// The p50, p95, and max.
    type Three = (u64, u64, u64);

    fn three(figures: &Figures) -> Option<Three> {
        match (figures.p50_ms, figures.p95_ms, figures.max_ms) {
            (Some(p50), Some(p95), Some(max)) => Some((p50, p95, max)),
            (None, None, None) => None,
            partial => panic!("figures are absent together: {partial:?}"),
        }
    }

    /// The matched count, then the three left out: other definition, outcome, no duration.
    fn counts(figures: &Figures) -> (u64, u64, u64, u64) {
        let left = &figures.left_out;
        (
            figures.matched,
            left.other_definition,
            left.outcome,
            left.no_duration,
        )
    }

    /// The figures of a task, after checking that every record was counted once.
    fn of_task(records: &[StoredRecord], outcomes: Outcomes) -> Figures {
        let figures = task_figures(records, &current(), outcomes);
        let (matched, other, outcome, no_duration) = counts(&figures);
        assert_eq!(
            matched + other + outcome + no_duration,
            records.len() as u64
        );
        assert_eq!((figures.last, figures.outcomes), (100, outcomes));
        assert_eq!(figures.command.as_deref(), Some("B"));
        assert_eq!(figures.measured, matched.min(100));
        figures
    }

    /// Catches a rank that is off by one, or that interpolates between two durations.
    #[test]
    fn each_figure_is_an_observed_duration_by_nearest_rank() {
        let upto = |n: u64| (1..=n).collect::<Vec<_>>();
        let cases: [(Vec<u64>, Option<Three>); 9] = [
            (vec![], None),
            (vec![10], Some((10, 10, 10))),
            (vec![10, 20], Some((10, 20, 20))),
            (vec![30, 10, 20], Some((20, 30, 30))),
            (vec![10, 20, 30, 40], Some((20, 40, 40))),
            (upto(19), Some((10, 19, 19))),
            (upto(20), Some((10, 19, 20))),
            (upto(21), Some((11, 20, 21))),
            (upto(100), Some((50, 95, 100))),
        ];

        for (durations, expected) in cases {
            let records: Vec<_> = durations.iter().map(|&ms| ok(ms)).collect();
            let figures = of_task(&records, Outcomes::Successes);
            assert_eq!(three(&figures), expected, "{durations:?}");
        }
    }

    /// Catches a window over the newest 100 records rather than the newest 100 that matched, and a
    /// max taken over more runs than the percentiles.
    #[test]
    fn the_window_is_the_newest_hundred_that_pass_the_filters() {
        let newest_first = |range: std::ops::RangeInclusive<u64>| {
            range.rev().map(ok).collect::<Vec<StoredRecord>>()
        };

        let figures = of_task(&newest_first(1..=101), Outcomes::Successes);
        assert_eq!(three(&figures), Some((51, 96, 101)));

        let mut records = newest_first(1..=100);
        records.push(ok(9_999));
        let figures = of_task(&records, Outcomes::Successes);
        assert_eq!(three(&figures), Some((50, 95, 100)));
        assert_eq!((figures.matched, figures.measured), (101, 100));

        let mut records: Vec<_> = (0..100).map(|_| failed(60_000)).collect();
        records.extend(newest_first(1..=100));
        let figures = of_task(&records, Outcomes::Successes);
        assert_eq!(three(&figures), Some((50, 95, 100)));
        assert_eq!(counts(&figures), (100, 0, 100, 0));
    }

    #[test]
    fn each_run_is_left_out_under_one_filter() {
        let mixed = [
            ok(30),
            task("A", RunEnd::Exited(0), 500),
            failed(5),
            ok(10),
            task("A", RunEnd::Exited(1), 900),
        ];
        let figures = of_task(&mixed, Outcomes::Successes);
        assert_eq!(counts(&figures), (2, 2, 1, 0));
        assert_eq!(three(&figures), Some((10, 30, 30)));
        let figures = of_task(&mixed, Outcomes::All);
        assert_eq!(counts(&figures), (3, 2, 0, 0));
        assert_eq!(three(&figures), Some((10, 30, 30)));
    }

    /// Catches a stopped run, or an end or a reason a newer zaz wrote, counting as a success.
    #[test]
    fn only_a_run_known_to_have_succeeded_is_a_success() {
        let records = [
            stopped(ok(7), Stopper::Restart),
            stopped(ok(8), Stopper::Unknown),
            stopped(task("B", RunEnd::Signaled(15), 60_000), Stopper::Limit),
            task("B", RunEnd::Unknown, 9),
            ok(10),
        ];

        let figures = of_task(&records, Outcomes::Successes);
        assert_eq!(counts(&figures), (1, 0, 4, 0));
        assert_eq!(three(&figures), Some((10, 10, 10)));

        let figures = of_task(&records, Outcomes::All);
        assert_eq!(counts(&figures), (5, 0, 0, 0));
        assert_eq!(three(&figures), Some((9, 60_000, 60_000)));
    }

    #[test]
    fn no_matching_run_gives_absent_figures_and_says_why() {
        let figures = of_task(&[failed(5), failed(6)], Outcomes::Successes);
        assert_eq!(counts(&figures), (0, 0, 2, 0));
        assert_eq!(three(&figures), None);
        let json = serde_json::to_string(&figures).unwrap();
        for absent in ["p50_ms", "p95_ms", "max_ms"] {
            assert!(!json.contains(absent), "{json}");
        }

        let figures = of_task(&[], Outcomes::Successes);
        assert_eq!(counts(&figures), (0, 0, 0, 0));
        assert_eq!(three(&figures), None);
    }

    /// Catches a run that started no process counting as one that took no time.
    #[test]
    fn a_run_that_started_no_process_has_no_duration() {
        let records = [
            task("B", RunEnd::NeverSpawned("no shell".to_string()), 0),
            failed(40),
        ];

        let figures = of_task(&records, Outcomes::All);
        assert_eq!(counts(&figures), (1, 0, 0, 1));
        assert_eq!(three(&figures), Some((40, 40, 40)));

        let figures = of_task(&records, Outcomes::Successes);
        assert_eq!(counts(&figures), (0, 0, 2, 0));
    }

    #[test]
    fn with_no_current_definition_the_newest_command_is_measured() {
        let records = [failed(5), ok(20), task("A", RunEnd::Exited(0), 500)];

        for definition in [Definition::Absent, Definition::NotLoaded] {
            let figures = task_figures(&records, &definition, Outcomes::Successes);
            assert_eq!(figures.command.as_deref(), Some("B"));
            assert_eq!(counts(&figures), (1, 1, 1, 0));
            assert_eq!(three(&figures), Some((20, 20, 20)));
        }
    }

    fn group(tasks: &[(&str, bool)], services: &[(&str, &str)]) -> Config {
        let mut group = zaz_config::Group {
            name: "g".to_string(),
            ..Default::default()
        };
        for (name, on_change_only) in tasks {
            let mut task = TaskCommand::new(*name, *name);
            task.on_change_only = *on_change_only;
            group.tasks.push(task);
        }
        for (name, command) in services {
            group.services.push(ServiceCommand::new(*name, *command));
        }

        Config {
            groups: vec![group],
            ..Default::default()
        }
    }

    fn defined(config: &Config) -> Definition {
        Definition::of(config, RecordTarget::Group, "g", None)
    }

    /// A group run that spawned `processes`, each a name whose command is the name, except `web'`,
    /// which is `web` under another command. `web` and `db` are services.
    fn ran(
        writer: WriterKind,
        trigger: TriggerKind,
        end: RunEnd,
        processes: &[&str],
        millis: u64,
    ) -> StoredRecord {
        let mut record = stored(RecordKind::Group, end, millis);
        record.writer = writer;
        record.record.trigger = Some(trigger);
        record.record.spawned = processes
            .iter()
            .map(|process| {
                let name = process.trim_end_matches('\'');
                SpawnedProcess {
                    kind: if ["web", "db"].contains(&name) {
                        SpawnedKind::Service
                    } else {
                        SpawnedKind::Task
                    },
                    name: name.to_string(),
                    command: process.to_string(),
                }
            })
            .collect();
        record
    }

    fn daemon(trigger: TriggerKind, end: RunEnd, processes: &[&str], millis: u64) -> StoredRecord {
        ran(WriterKind::Daemon, trigger, end, processes, millis)
    }

    fn zaz_task(end: RunEnd, processes: &[&str], millis: u64) -> StoredRecord {
        ran(
            WriterKind::Task,
            TriggerKind::Startup,
            end,
            processes,
            millis,
        )
    }

    /// The names a set holds.
    fn names(figures: &Figures) -> Vec<&str> {
        figures.processes.iter().map(|p| p.name.as_str()).collect()
    }

    /// The figures of a group, after checking that every record was counted once.
    fn of_group(
        records: &[StoredRecord],
        definition: &Definition,
        outcomes: Outcomes,
    ) -> (Vec<Figures>, u64) {
        let (figures, unplaced) = group_figures(records, definition, outcomes);
        let counted: u64 = figures
            .iter()
            .map(|f| {
                let (matched, other, outcome, no_duration) = counts(f);
                matched + other + outcome + no_duration
            })
            .sum();
        assert_eq!(counted + unplaced, records.len() as u64);

        (figures, unplaced)
    }

    /// Task `build`, `on_change_only` task `lint`, and service `web`.
    fn full_group() -> Config {
        group(&[("build", false), ("lint", true)], &[("web", "web")])
    }

    fn mixed_runs() -> Vec<StoredRecord> {
        use RunEnd::{Cut, Failed, Ready};
        use TriggerKind as T;

        let mut cut = daemon(T::DependencyReady, Cut, &["build", "web"], 70);
        cut.record.stopper = Some(Stopper::Shutdown);
        vec![
            daemon(T::Startup, Ready, &["build", "web"], 400),
            daemon(T::FileChange, Ready, &["build", "lint", "web"], 900),
            zaz_task(Ready, &["build"], 100),
            daemon(T::Startup, Failed, &["build"], 50),
            daemon(T::ManualRestart, Ready, &["build", "web'"], 5_000),
            cut,
            daemon(T::Startup, Ready, &["web", "build"], 200),
            zaz_task(Failed, &["build"], 30),
            daemon(T::ServiceRestart, Ready, &["build", "lint", "web"], 800),
            daemon(T::Unknown, Ready, &[], 1),
        ]
    }

    /// Catches runs of different sets pooled, a record placed by what it spawned rather than by
    /// its trigger, and an early failure counted as a run of another set.
    #[test]
    fn each_kind_of_run_joins_its_own_set_by_its_trigger() {
        let definition = defined(&full_group());
        let records = mixed_runs();

        let (figures, unplaced) = of_group(&records, &definition, Outcomes::Successes);
        assert_eq!(unplaced, 1);
        let [daemon_set, change_set, task_set] = figures.as_slice() else {
            panic!("expected three sets: {figures:?}");
        };

        assert_eq!(daemon_set.runs, [RunKind::Daemon]);
        assert_eq!(names(daemon_set), ["build", "web"]);
        assert_eq!(counts(daemon_set), (2, 2, 2, 0));
        assert_eq!(three(daemon_set), Some((200, 400, 400)));

        assert_eq!(change_set.runs, [RunKind::FileChange]);
        assert_eq!(names(change_set), ["build", "lint", "web"]);
        assert_eq!(counts(change_set), (1, 0, 0, 0));
        assert_eq!(three(change_set), Some((900, 900, 900)));

        assert_eq!(task_set.runs, [RunKind::ZazTask]);
        assert_eq!(names(task_set), ["build"]);
        assert_eq!(counts(task_set), (1, 0, 1, 0));
        assert_eq!(three(task_set), Some((100, 100, 100)));

        let (figures, _) = of_group(&records, &definition, Outcomes::All);
        assert_eq!(counts(&figures[0]), (4, 2, 0, 0));
        assert_eq!(three(&figures[0]), Some((70, 400, 400)));
    }

    #[test]
    fn equal_sets_merge_and_a_set_with_no_run_says_so() {
        let runs_of = |config: &Config| -> Vec<Vec<RunKind>> {
            let (figures, _) = of_group(&[], &defined(config), Outcomes::Successes);
            for set in &figures {
                assert_eq!(counts(set), (0, 0, 0, 0));
                assert_eq!(three(set), None);
            }
            figures.into_iter().map(|f| f.runs).collect()
        };
        use RunKind::{Daemon, FileChange, ZazTask};

        assert_eq!(
            runs_of(&group(&[("build", false)], &[("web", "web")])),
            [vec![Daemon, FileChange], vec![ZazTask]]
        );
        assert_eq!(
            runs_of(&group(&[("build", false)], &[])),
            [vec![Daemon, FileChange, ZazTask]]
        );
    }

    /// A group of services spawns nothing under `zaz run-tasks`.
    #[test]
    fn a_run_that_spawned_nothing_has_no_duration() {
        let config = group(&[], &[("web", "web")]);
        let records = [zaz_task(RunEnd::Ready, &[], 0)];

        let (figures, _) = of_group(&records, &defined(&config), Outcomes::Successes);

        let task_set = figures
            .iter()
            .find(|f| f.runs == [RunKind::ZazTask])
            .unwrap();
        assert!(task_set.processes.is_empty());
        assert_eq!(counts(task_set), (0, 0, 0, 1));
        assert_eq!(three(task_set), None);
    }

    /// The newest daemon run failed before its service spawned. Catches its own shorter set
    /// standing for the daemon runs, which would then merge with the `zaz run-tasks` set.
    #[test]
    fn with_no_current_definition_each_kind_takes_its_newest_whole_set() {
        use RunEnd::{Failed, Ready};
        let records = [
            daemon(TriggerKind::Startup, Failed, &["build'"], 40),
            daemon(TriggerKind::Startup, Ready, &["build'", "web"], 300),
            zaz_task(Ready, &["build'"], 90),
            daemon(TriggerKind::Startup, Ready, &["build", "web"], 999),
        ];

        let (figures, unplaced) = of_group(&records, &Definition::Absent, Outcomes::Successes);

        assert_eq!(unplaced, 0);
        let [daemon_set, task_set] = figures.as_slice() else {
            panic!("expected two sets: {figures:?}");
        };
        assert_eq!(daemon_set.runs, [RunKind::Daemon]);
        assert_eq!(names(daemon_set), ["build", "web"]);
        assert_eq!(counts(daemon_set), (1, 1, 1, 0));
        assert_eq!(three(daemon_set), Some((300, 300, 300)));
        assert_eq!(task_set.runs, [RunKind::ZazTask]);
        assert_eq!(counts(task_set), (1, 0, 0, 0));
        assert_eq!(three(task_set), Some((90, 90, 90)));

        // With no whole run to stand in, the newest run's own set does.
        let (figures, _) = of_group(&records[..1], &Definition::NotLoaded, Outcomes::Successes);
        assert_eq!(names(&figures[0]), ["build"]);
        assert_eq!(counts(&figures[0]), (0, 0, 1, 0));
    }

    #[test]
    fn a_name_the_config_does_not_hold_is_absent() {
        let config = full_group();

        for (target, group, name) in [
            (RecordTarget::Task, "g", Some("web")),
            (RecordTarget::Service, "g", Some("build")),
            (RecordTarget::Group, "other", None),
        ] {
            assert_eq!(
                Definition::of(&config, target, group, name),
                Definition::Absent
            );
        }
    }
}
