//! The text view of the daemon state behind `zaz status`.
//!
//! The renderer takes `now` and the time zone as inputs. A test fixes both, so no output depends
//! on the clock or on `TZ`. Every age is `now` minus the time, clamped at zero, so a clock that was
//! stepped backwards or reads before the Unix epoch renders without panicking.

use crate::given_flags::GivenFlags;
use chrono::{DateTime, Datelike, TimeZone};
use std::fmt::Write as _;
use zaz_daemon::{
    DaemonState, EpochMillis, GroupState, MemberState, PendingWatch, ProcessState, ProcessStatus,
};

/// The latest UTC millisecond count in year 9999. A later time never converts. A time at or
/// below it can still land in year 10000 in a zone east of UTC, and `local` rejects that too, so
/// every printed year has four digits.
const MAX_FORMATTABLE_MILLIS: u64 = 253_402_300_799_999;

/// The line that leads the output of `zaz status`, whether or not a daemon answers.
pub(crate) fn client_version_line(version: &str) -> String {
    format!("Client version: {version}\n")
}

/// Render `state` for a terminal. With `timestamps`, each time also shows as local time with its
/// numeric offset in `zone`, converted at the instant's own offset. The commands it suggests repeat
/// the `given` flags.
pub(crate) fn render_status<Tz: TimeZone>(
    state: &DaemonState,
    now: EpochMillis,
    zone: &Tz,
    timestamps: bool,
    given: &GivenFlags,
) -> String {
    let view = View {
        now,
        zone,
        timestamps,
    };
    let mut out = String::new();

    let _ = writeln!(
        out,
        "Daemon version: {}",
        version_or_unknown(state.daemon_version.as_deref())
    );
    let _ = writeln!(out, "Daemon Status: {:?}", state.status);

    if let Some(started) = state.daemon_started_at {
        let _ = writeln!(out, "Daemon started: {}", view.when(started));
    }

    push_errors(&mut out, state, given);
    push_watches(&mut out, state, now);

    if !state.members.is_empty() {
        out.push_str("Members:\n");
        for member in &state.members {
            let _ = writeln!(out, "  {}", view.member(member));
        }
    }

    out.push_str("Groups:\n");
    for (name, group) in &state.groups {
        view.push_group(&mut out, name, group);
    }

    if let Some(changed) = state.last_change {
        let _ = writeln!(out, "Last change: {}", view.when(changed));
    }

    out
}

fn push_errors(out: &mut String, state: &DaemonState, given: &GivenFlags) {
    if let Some(error) = &state.load_error {
        let _ = writeln!(
            out,
            "Load error: [{}] first load failed, nothing is built",
            error.code
        );
        for line in error.message.lines() {
            let _ = writeln!(out, "  {line}");
        }
        if let Some(hint) = &error.hint {
            let _ = writeln!(out, "  hint: {hint}");
        }
        let _ = writeln!(out, "  {}", given.load_error_advice());
    }

    if let Some(error) = &state.env_refresh_error {
        let _ = writeln!(
            out,
            "Environment refresh error: [{}] the last refresh of a watched source failed, \
             running on the previous environment",
            error.code
        );
        for line in error.message.lines() {
            let _ = writeln!(out, "  {line}");
        }
        if let Some(hint) = &error.hint {
            let _ = writeln!(out, "  hint: {hint}");
        }
        let _ = writeln!(out, "  {}", given.refresh_error_advice());
    }

    for member in &state.member_refresh_errors {
        let _ = writeln!(
            out,
            "Member environment refresh error: {} [{}]",
            member.member, member.error.code
        );
        for line in member.error.message.lines() {
            let _ = writeln!(out, "  {line}");
        }
    }

    for member in &state.member_errors {
        let _ = writeln!(
            out,
            "Member error: {} [{}]",
            member.member, member.error.code
        );
        for line in member.error.message.lines() {
            let _ = writeln!(out, "  {line}");
        }
    }
}

/// Say what keeps saves from being noticed, or noticed at once.
fn push_watches(out: &mut String, state: &DaemonState, now: EpochMillis) {
    if let Some(error) = &state.watch_error {
        let _ = writeln!(out, "File watch error: [{}] no save is noticed", error.code);
        for line in error.message.lines() {
            let _ = writeln!(out, "  {line}");
        }
        if let Some(hint) = &error.hint {
            let _ = writeln!(out, "  hint: {hint}");
        }
    }
    for line in pending_watch_lines(&state.pending_watches, now) {
        let _ = writeln!(out, "File watch: {line}");
    }

    for member in &state.members {
        if let Some(error) = &member.watch_error {
            let _ = writeln!(
                out,
                "Member file watch error: {} [{}]",
                member.member, error.code
            );
            for line in error.message.lines() {
                let _ = writeln!(out, "  {line}");
            }
        }
        for line in pending_watch_lines(&member.pending_watches, now) {
            let _ = writeln!(out, "Member file watch: {}: {line}", member.member);
        }
    }
}

/// One line for the watches being set up, and one for those being ended. The age is that of the
/// oldest, since the system works through them in turn.
fn pending_watch_lines(pending: &[PendingWatch], now: EpochMillis) -> Vec<String> {
    let line = |is_ending: bool, doing: &str| {
        let of_kind = || {
            pending
                .iter()
                .filter(move |watch| watch.is_ending == is_ending)
        };
        let since = of_kind().map(|watch| watch.since).min()?;
        let dirs: Vec<&str> = of_kind().map(|watch| watch.dir.as_str()).collect();

        Some(format!(
            "still {doing} the watch of {} ({}): saves may be noticed late",
            dirs.join(", "),
            human_age(since.age_ms_at(now))
        ))
    };

    [line(false, "setting up"), line(true, "ending")]
        .into_iter()
        .flatten()
        .collect()
}

/// A failed member, or a daemon that predates the field, reports no version.
fn version_or_unknown(version: Option<&str>) -> &str {
    version.unwrap_or("unknown")
}

struct View<'a, Tz: TimeZone> {
    now: EpochMillis,
    zone: &'a Tz,
    timestamps: bool,
}

impl<Tz: TimeZone> View<'_, Tz> {
    /// A time as its age, or as local time and its age under `timestamps`.
    ///
    /// A time that cannot convert to a local date shows as its age alone.
    fn when(&self, time: EpochMillis) -> String {
        let age = format!("{} ago", human_age(time.age_ms_at(self.now)));

        if !self.timestamps {
            return age;
        }

        match self.local(time) {
            Some(local) => format!("{local}; {age}"),
            None => age,
        }
    }

    fn local(&self, time: EpochMillis) -> Option<String> {
        let millis = time.as_millis();
        if millis > MAX_FORMATTABLE_MILLIS {
            return None;
        }

        let instant = self.zone.timestamp_millis_opt(i64::try_from(millis).ok()?);
        let local: DateTime<Tz> = instant.single()?;
        if local.year() > 9999 {
            return None;
        }

        Some(
            local
                .fixed_offset()
                .format("%Y-%m-%d %H:%M:%S %:z")
                .to_string(),
        )
    }

    fn member(&self, member: &MemberState) -> String {
        let version = version_or_unknown(member.daemon_version.as_deref());
        let start = match member.daemon_started_at {
            Some(started) => format!("started {}", self.when(started)),
            None => "start unknown".to_string(),
        };

        format!("{}: version {version}, {start}", member.member)
    }

    fn push_group(&self, out: &mut String, name: &str, group: &GroupState) {
        let _ = writeln!(out, "  {} ({:?})", name, group.status);

        for task in &group.tasks {
            let _ = writeln!(out, "    [task] {}", self.process_line(task, true));
        }
        for service in &group.services {
            let _ = writeln!(out, "    [service] {}", self.process_line(service, false));
        }
    }

    /// One process, as `name - Status (details), clause, restart owed: reason`.
    ///
    /// A duration belongs to a finished run, so it shows only for a task that succeeded or
    /// failed. The clause is the age that fits the status: since start while it runs, since
    /// spawn while it waits for readiness, and since finish once it has exited.
    fn process_line(&self, process: &ProcessState, is_task: bool) -> String {
        let mut line = format!("{} - {:?}", process.name, process.status);

        let finish_shown = matches!(
            process.status,
            ProcessStatus::Success
                | ProcessStatus::Failed
                | ProcessStatus::Backoff
                | ProcessStatus::Pending
        ) && process.last_finished_at.is_some();

        let mut details = Vec::new();
        if is_task {
            let finished = matches!(
                process.status,
                ProcessStatus::Success | ProcessStatus::Failed
            );
            if let (true, Some(duration)) = (finished, process.duration_ms) {
                details.push(format!("{duration}ms"));
            }
        } else if let Some(pid) = process.pid {
            details.push(format!("pid {pid}"));
        }
        if finish_shown && process.last_finish_carried {
            details.push("carried".to_string());
        }
        if !details.is_empty() {
            let _ = write!(line, " ({})", details.join(", "));
        }

        if let Some(clause) = self.clause(process) {
            let _ = write!(line, ", {clause}");
        }

        if let Some(wait) = &process.restart_owed {
            let _ = write!(line, ", restart owed: {wait}");
        }

        line
    }

    fn clause(&self, process: &ProcessState) -> Option<String> {
        match process.status {
            ProcessStatus::Running => {
                let started = process.last_started_at?;
                let verb = if self.timestamps { "since" } else { "started" };
                Some(format!("{verb} {}", self.when(started)))
            }
            ProcessStatus::Starting => {
                let spawned = process.last_started_at?;
                Some(format!("spawned {}", self.when(spawned)))
            }
            ProcessStatus::Success | ProcessStatus::Failed | ProcessStatus::Backoff => {
                let finished = process.last_finished_at?;
                Some(format!("finished {}", self.when(finished)))
            }
            ProcessStatus::Pending => {
                let finished = process.last_finished_at?;
                Some(format!("last finished {}", self.when(finished)))
            }
        }
    }
}

/// An age in one unit, rounded down: seconds under a minute, then minutes, hours, and days.
fn human_age(age_ms: u64) -> String {
    let seconds = age_ms / 1000;

    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h", seconds / 3600)
    } else {
        format!("{}d", seconds / 86_400)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, MappedLocalTime, NaiveDate, NaiveDateTime, Utc};
    use std::path::PathBuf;
    use zaz_daemon::{GroupStatus, LoadError, MemberError};

    fn at(year: i32, month: u32, day: u32, hour: u32, minute: u32, second: u32) -> EpochMillis {
        let utc = Utc
            .with_ymd_and_hms(year, month, day, hour, minute, second)
            .single()
            .unwrap();

        EpochMillis::from_millis(u64::try_from(utc.timestamp_millis()).unwrap())
    }

    fn ago(now: EpochMillis, millis: u64) -> EpochMillis {
        EpochMillis::from_millis(now.as_millis() - millis)
    }

    fn west8() -> FixedOffset {
        FixedOffset::west_opt(8 * 3600).unwrap()
    }

    /// A zone that is UTC-7 before 2026-11-01T09:00Z and UTC-8 from then on, so one state can
    /// hold a time on each side of a fall-back change without reading `TZ`.
    #[derive(Debug, Clone, Copy)]
    struct FakeDst;

    impl FakeDst {
        fn change() -> NaiveDateTime {
            NaiveDate::from_ymd_opt(2026, 11, 1)
                .unwrap()
                .and_hms_opt(9, 0, 0)
                .unwrap()
        }

        fn summer() -> FixedOffset {
            FixedOffset::west_opt(7 * 3600).unwrap()
        }

        fn winter() -> FixedOffset {
            FixedOffset::west_opt(8 * 3600).unwrap()
        }
    }

    impl TimeZone for FakeDst {
        type Offset = FixedOffset;

        fn from_offset(_: &FixedOffset) -> Self {
            FakeDst
        }

        fn offset_from_local_date(&self, local: &NaiveDate) -> MappedLocalTime<FixedOffset> {
            self.offset_from_local_datetime(&local.and_hms_opt(12, 0, 0).unwrap())
        }

        fn offset_from_local_datetime(
            &self,
            local: &NaiveDateTime,
        ) -> MappedLocalTime<FixedOffset> {
            let ambiguous_from = Self::change() - chrono::Duration::hours(8);
            let ambiguous_to = ambiguous_from + chrono::Duration::hours(1);

            if *local < ambiguous_from {
                MappedLocalTime::Single(Self::summer())
            } else if *local < ambiguous_to {
                MappedLocalTime::Ambiguous(Self::summer(), Self::winter())
            } else {
                MappedLocalTime::Single(Self::winter())
            }
        }

        fn offset_from_utc_date(&self, utc: &NaiveDate) -> FixedOffset {
            self.offset_from_utc_datetime(&utc.and_hms_opt(12, 0, 0).unwrap())
        }

        fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> FixedOffset {
            if *utc < Self::change() {
                Self::summer()
            } else {
                Self::winter()
            }
        }
    }

    fn proc(name: &str, status: ProcessStatus) -> ProcessState {
        ProcessState {
            name: name.to_string(),
            status,
            ..Default::default()
        }
    }

    fn group(
        name: &str,
        status: GroupStatus,
        tasks: Vec<ProcessState>,
        services: Vec<ProcessState>,
    ) -> GroupState {
        GroupState {
            name: name.to_string(),
            status,
            tasks,
            services,
        }
    }

    fn state_with(groups: Vec<GroupState>) -> DaemonState {
        let mut state = DaemonState {
            status: zaz_daemon::DaemonStatus::Running,
            daemon_version: Some("1.2.3".to_string()),
            ..Default::default()
        };
        for group in groups {
            state.groups.insert(group.name.clone(), group);
        }
        state
    }

    fn render_plain(state: &DaemonState, now: EpochMillis) -> String {
        render_status(state, now, &west8(), false, &GivenFlags::default())
    }

    fn line_with<'a>(text: &'a str, needle: &str) -> &'a str {
        text.lines()
            .find(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("no line with {needle:?} in:\n{text}"))
    }

    #[test]
    fn human_age_rounds_down_to_one_unit() {
        let cases = [
            (0, "0s"),
            (999, "0s"),
            (1_000, "1s"),
            (59_999, "59s"),
            (60_000, "1m"),
            (3_599_999, "59m"),
            (3_600_000, "1h"),
            (86_399_999, "23h"),
            (86_400_000, "1d"),
            (90 * 86_400_000, "90d"),
            (u64::MAX, "213503982334d"),
        ];

        for (millis, expected) in cases {
            assert_eq!(human_age(millis), expected, "age of {millis}ms");
        }
    }

    #[test]
    fn a_running_task_shows_since_start_and_no_duration() {
        let now = at(2026, 12, 12, 18, 0, 0);
        let task = ProcessState {
            duration_ms: Some(900),
            last_started_at: Some(ago(now, 5_000)),
            last_finished_at: Some(ago(now, 3_600_000)),
            last_finish_carried: false,
            ..proc("build", ProcessStatus::Running)
        };
        let state = state_with(vec![group("app", GroupStatus::Running, vec![task], vec![])]);

        let out = render_plain(&state, now);

        assert_eq!(
            line_with(&out, "[task] build"),
            "    [task] build - Running, started 5s ago"
        );
    }

    #[test]
    fn a_pending_task_never_shows_a_duration() {
        let now = at(2026, 12, 12, 18, 0, 0);
        let task = ProcessState {
            duration_ms: Some(900),
            ..proc("test", ProcessStatus::Pending)
        };
        let state = state_with(vec![group("app", GroupStatus::Pending, vec![task], vec![])]);

        let out = render_plain(&state, now);

        assert_eq!(line_with(&out, "[task] test"), "    [task] test - Pending");
        assert!(!out.contains("ms"));
    }

    #[test]
    fn a_finished_task_shows_its_duration_and_since_finish() {
        let now = at(2026, 12, 12, 18, 0, 0);
        let ok = ProcessState {
            duration_ms: Some(1234),
            last_finished_at: Some(ago(now, 180_000)),
            ..proc("test", ProcessStatus::Success)
        };
        let bad = ProcessState {
            duration_ms: Some(800),
            last_finished_at: Some(ago(now, 20_000)),
            ..proc("lint", ProcessStatus::Failed)
        };
        let state = state_with(vec![group(
            "app",
            GroupStatus::Failed,
            vec![ok, bad],
            vec![],
        )]);

        let out = render_plain(&state, now);

        assert_eq!(
            line_with(&out, "[task] test"),
            "    [task] test - Success (1234ms), finished 3m ago"
        );
        assert_eq!(
            line_with(&out, "[task] lint"),
            "    [task] lint - Failed (800ms), finished 20s ago"
        );
    }

    #[test]
    fn a_starting_service_shows_spawned_and_never_running() {
        let now = at(2026, 12, 12, 18, 0, 0);
        let service = ProcessState {
            pid: Some(99),
            last_started_at: Some(ago(now, 5_000)),
            ..proc("db", ProcessStatus::Starting)
        };
        let state = state_with(vec![group(
            "app",
            GroupStatus::Running,
            vec![],
            vec![service],
        )]);

        let out = render_plain(&state, now);

        let line = line_with(&out, "[service] db");
        assert_eq!(line, "    [service] db - Starting (pid 99), spawned 5s ago");
        assert!(!line.contains("Running"));
        assert!(!line.contains("started"));
    }

    /// The words for an owed restart come ahead of its reason, after everything else.
    #[test]
    fn an_owed_restart_shows_in_words_ahead_of_its_reason() {
        let now = at(2026, 12, 12, 18, 0, 0);
        let service = ProcessState {
            pid: Some(99),
            last_started_at: Some(ago(now, 5_000)),
            restart_owed: Some("waits until the service is ready".to_string()),
            ..proc("db", ProcessStatus::Starting)
        };
        let task = ProcessState {
            restart_owed: Some("waits for 'db'".to_string()),
            ..proc("build", ProcessStatus::Pending)
        };
        let state = state_with(vec![
            group("app", GroupStatus::Running, vec![], vec![service]),
            group("web", GroupStatus::Ready, vec![task], vec![]),
        ]);

        let out = render_plain(&state, now);

        assert_eq!(
            line_with(&out, "[service] db"),
            "    [service] db - Starting (pid 99), spawned 5s ago, \
             restart owed: waits until the service is ready"
        );
        assert_eq!(
            line_with(&out, "[task] build"),
            "    [task] build - Pending, restart owed: waits for 'db'"
        );
    }

    #[test]
    fn a_running_service_shows_since_start() {
        let now = at(2026, 12, 12, 18, 0, 0);
        let service = ProcessState {
            pid: Some(4242),
            last_started_at: Some(ago(now, 7_200_000)),
            ..proc("server", ProcessStatus::Running)
        };
        let state = state_with(vec![group(
            "app",
            GroupStatus::Ready,
            vec![],
            vec![service],
        )]);

        let out = render_plain(&state, now);

        assert_eq!(
            line_with(&out, "[service] server"),
            "    [service] server - Running (pid 4242), started 2h ago"
        );
    }

    #[test]
    fn a_carried_finish_is_marked_where_a_finish_shows() {
        let now = at(2026, 12, 12, 18, 0, 0);
        let finished = ProcessState {
            duration_ms: Some(50),
            last_finished_at: Some(ago(now, 60_000)),
            last_finish_carried: true,
            ..proc("test", ProcessStatus::Success)
        };
        let pending = ProcessState {
            last_finished_at: Some(ago(now, 120_000)),
            last_finish_carried: true,
            ..proc("lint", ProcessStatus::Pending)
        };
        let running = ProcessState {
            last_started_at: Some(ago(now, 1_000)),
            last_finished_at: Some(ago(now, 120_000)),
            last_finish_carried: true,
            ..proc("build", ProcessStatus::Running)
        };
        let state = state_with(vec![group(
            "app",
            GroupStatus::Running,
            vec![finished, pending, running],
            vec![],
        )]);

        let out = render_plain(&state, now);

        assert_eq!(
            line_with(&out, "[task] test"),
            "    [task] test - Success (50ms, carried), finished 1m ago"
        );
        assert_eq!(
            line_with(&out, "[task] lint"),
            "    [task] lint - Pending (carried), last finished 2m ago"
        );
        assert_eq!(
            line_with(&out, "[task] build"),
            "    [task] build - Running, started 1s ago"
        );
    }

    #[test]
    fn a_backoff_service_shows_since_finish() {
        let now = at(2026, 12, 12, 18, 0, 0);
        let service = ProcessState {
            last_finished_at: Some(ago(now, 10_000)),
            ..proc("worker", ProcessStatus::Backoff)
        };
        let state = state_with(vec![group(
            "app",
            GroupStatus::Ready,
            vec![],
            vec![service],
        )]);

        let out = render_plain(&state, now);

        assert_eq!(
            line_with(&out, "[service] worker"),
            "    [service] worker - Backoff, finished 10s ago"
        );
    }

    #[test]
    fn each_daemon_version_and_start_shows() {
        let now = at(2026, 12, 12, 18, 0, 0);
        let mut state = state_with(vec![]);
        state.daemon_started_at = Some(ago(now, 9 * 3_600_000));
        state.members = vec![
            MemberState {
                member: "api".to_string(),
                daemon_version: Some("1.2.2".to_string()),
                daemon_started_at: Some(ago(now, 90_000)),
                watched_file_count: None,
                ..Default::default()
            },
            MemberState {
                member: "/repo/web/zaz.toml".to_string(),
                daemon_version: None,
                daemon_started_at: None,
                watched_file_count: None,
                ..Default::default()
            },
        ];

        let out = render_plain(&state, now);

        assert!(out.contains("Daemon started: 9h ago\n"));
        assert!(
            out.contains(
                "Members:\n  api: version 1.2.2, started 1m ago\n  \
                 /repo/web/zaz.toml: version unknown, start unknown\n"
            ),
            "{out}"
        );
        assert!(out.find("Members:").unwrap() < out.find("Groups:").unwrap());

        state.daemon_started_at = None;
        state.members.clear();
        let out = render_plain(&state, now);
        assert!(!out.contains("Daemon started"));
        assert!(!out.contains("Members:"));
    }

    #[test]
    fn a_watch_that_is_not_set_up_yet_shows_as_one_line_with_the_oldest_age() {
        let now = at(2026, 12, 12, 18, 0, 0);
        let pending = |dir: &str, age: u64, is_ending: bool| PendingWatch {
            dir: dir.to_string(),
            since: ago(now, age),
            is_ending,
        };
        let mut state = state_with(vec![]);
        assert!(!render_plain(&state, now).contains("ile watch"));

        state.pending_watches = vec![
            pending("/run/old", 13_000, true),
            pending("/run/a", 12_000, false),
            pending("/run/b", 11_000, false),
        ];
        let out = render_plain(&state, now);
        assert!(
            out.contains(
                "File watch: still setting up the watch of /run/a, /run/b (12s): saves may be \
                 noticed late\n\
                 File watch: still ending the watch of /run/old (13s): saves may be noticed late\n"
            ),
            "{out}"
        );

        let mut state = state_with(vec![]);
        state.members = vec![MemberState {
            member: "api".to_string(),
            pending_watches: vec![pending("/run/a", 12_000, false)],
            ..Default::default()
        }];
        let out = render_plain(&state, now);
        assert!(
            out.contains(
                "Member file watch: api: still setting up the watch of /run/a (12s): saves may be \
                 noticed late\n"
            ),
            "{out}"
        );
    }

    #[test]
    fn a_daemon_that_watches_nothing_says_so() {
        let now = at(2026, 12, 12, 18, 0, 0);
        let error = Box::new(
            LoadError::new("watch_stopped", "it stopped [watch_stopped]").with_hint("wait"),
        );
        let mut state = state_with(vec![]);
        state.watch_error = Some(error.clone());
        state.members = vec![MemberState {
            member: "api".to_string(),
            watch_error: Some(error),
            ..Default::default()
        }];

        let out = render_plain(&state, now);
        assert!(
            out.contains(
                "File watch error: [watch_stopped] no save is noticed\n  \
                 it stopped [watch_stopped]\n  hint: wait\n\
                 Member file watch error: api [watch_stopped]\n  it stopped [watch_stopped]\n"
            ),
            "{out}"
        );
    }

    #[test]
    fn the_last_change_is_a_human_scaled_age() {
        let now = at(2026, 12, 12, 18, 0, 0);
        let mut state = state_with(vec![]);
        state.last_change = Some(ago(now, 3 * 86_400_000));

        let out = render_plain(&state, now);

        assert!(out.ends_with("Last change: 3d ago\n"), "{out}");
        assert!(!out.contains(" ms ago"));
    }

    #[test]
    fn a_time_later_than_now_renders_as_zero_age() {
        let now = at(2026, 12, 12, 18, 0, 0);
        let future = EpochMillis::from_millis(now.as_millis() + 3_600_000);
        let task = ProcessState {
            last_finished_at: Some(future),
            ..proc("test", ProcessStatus::Success)
        };
        let mut state = state_with(vec![group("app", GroupStatus::Ready, vec![task], vec![])]);
        state.last_change = Some(EpochMillis::from_millis(u64::MAX));
        state.daemon_started_at = Some(future);

        let plain = render_plain(&state, now);
        assert!(plain.contains("test - Success, finished 0s ago"));
        assert!(plain.contains("Last change: 0s ago"));
        assert!(plain.contains("Daemon started: 0s ago"));

        let stamped = render_status(&state, now, &west8(), true, &GivenFlags::default());
        assert!(stamped.contains("finished 2026-12-12 11:00:00 -08:00; 0s ago"));
        assert!(stamped.contains("Last change: 0s ago"));
    }

    #[test]
    fn a_clock_before_the_epoch_renders_both_forms() {
        let zero = EpochMillis::from_millis(0);
        let task = ProcessState {
            duration_ms: Some(5),
            last_started_at: Some(zero),
            last_finished_at: Some(zero),
            ..proc("test", ProcessStatus::Success)
        };
        let mut state = state_with(vec![group("app", GroupStatus::Ready, vec![task], vec![])]);
        state.last_change = Some(zero);
        state.daemon_started_at = Some(zero);

        let plain = render_plain(&state, zero);
        assert!(plain.contains("test - Success (5ms), finished 0s ago"));

        let stamped = render_status(&state, zero, &west8(), true, &GivenFlags::default());
        assert!(stamped.contains("Daemon started: 1969-12-31 16:00:00 -08:00; 0s ago"));
    }

    #[test]
    fn a_time_too_large_to_convert_falls_back_to_its_age() {
        let now = EpochMillis::from_millis(u64::MAX);
        let mut state = state_with(vec![]);
        state.last_change = Some(EpochMillis::from_millis(MAX_FORMATTABLE_MILLIS + 1));
        state.daemon_started_at = Some(EpochMillis::from_millis(u64::MAX));

        let out = render_status(&state, now, &west8(), true, &GivenFlags::default());

        let age = human_age(u64::MAX - (MAX_FORMATTABLE_MILLIS + 1));
        assert!(out.contains(&format!("Last change: {age} ago\n")), "{out}");
        assert!(!out.contains("; "), "{out}");
        assert!(out.contains("Daemon started: 0s ago"));
    }

    #[test]
    fn a_local_year_past_9999_falls_back_to_the_age_alone() {
        let mut state = state_with(vec![]);
        state.last_change = Some(EpochMillis::from_millis(MAX_FORMATTABLE_MILLIS));
        let now = EpochMillis::from_millis(MAX_FORMATTABLE_MILLIS);

        let west = render_status(&state, now, &west8(), true, &GivenFlags::default());
        assert!(
            west.contains("Last change: 9999-12-31 15:59:59 -08:00; 0s ago"),
            "{west}"
        );

        let east = FixedOffset::east_opt(9 * 3600).unwrap();
        let out = render_status(&state, now, &east, true, &GivenFlags::default());
        assert!(out.contains("Last change: 0s ago\n"), "{out}");
    }

    #[test]
    fn the_host_zone_renders_without_panicking_at_the_ceiling() {
        let mut state = state_with(vec![]);
        state.last_change = Some(EpochMillis::from_millis(MAX_FORMATTABLE_MILLIS));
        let now = EpochMillis::from_millis(MAX_FORMATTABLE_MILLIS);

        let out = render_status(&state, now, &chrono::Local, true, &GivenFlags::default());

        let line = line_with(&out, "Last change: ");
        assert!(line.ends_with("0s ago"), "{out}");
    }

    #[test]
    fn each_time_shows_the_offset_it_had_then() {
        let now = at(2026, 11, 2, 18, 0, 0);
        let before = ProcessState {
            last_finished_at: Some(at(2026, 10, 31, 20, 0, 0)),
            ..proc("test", ProcessStatus::Success)
        };
        let mut state = state_with(vec![group("app", GroupStatus::Ready, vec![before], vec![])]);
        state.daemon_started_at = Some(at(2026, 11, 2, 9, 0, 0));

        let out = render_status(&state, now, &FakeDst, true, &GivenFlags::default());

        assert!(
            out.contains("Daemon started: 2026-11-02 01:00:00 -08:00; 9h ago"),
            "{out}"
        );
        assert!(
            out.contains("finished 2026-10-31 13:00:00 -07:00; 1d ago"),
            "{out}"
        );
    }

    #[test]
    fn timestamps_use_the_since_form_for_a_running_process() {
        let now = at(2026, 12, 12, 18, 0, 0);
        let service = ProcessState {
            pid: Some(1),
            last_started_at: Some(at(2026, 12, 12, 17, 57, 0)),
            ..proc("server", ProcessStatus::Running)
        };
        let state = state_with(vec![group(
            "app",
            GroupStatus::Ready,
            vec![],
            vec![service],
        )]);

        let out = render_status(&state, now, &west8(), true, &GivenFlags::default());

        assert_eq!(
            line_with(&out, "[service] server"),
            "    [service] server - Running (pid 1), since 2026-12-12 09:57:00 -08:00; 3m ago"
        );
    }

    #[test]
    fn the_errors_keep_their_blocks() {
        let now = at(2026, 12, 12, 18, 0, 0);
        let mut state = state_with(vec![]);
        state.load_error = Some(LoadError::new("E1", "bad thing [E1]").with_hint("do it"));
        state.member_errors = vec![MemberError {
            member: "web".to_string(),
            error: LoadError::new("E2", "broken [E2]"),
        }];

        let out = render_plain(&state, now);

        assert!(out.starts_with("Daemon version: 1.2.3\nDaemon Status: Running\n"));
        assert!(out.contains("Load error: [E1] first load failed, nothing is built\n  bad thing [E1]\n  hint: do it\n"));
        assert!(out.contains("Member error: web [E2]\n  broken [E2]\n"));
    }

    const GOLDEN_CASES: &[&str] = &[
        "single_daemon",
        "single_daemon_timestamps",
        "workspace",
        "workspace_timestamps",
        "dst_timestamps",
        "clock_stepped_back",
        "clock_stepped_back_timestamps",
        "pre_epoch_clock",
        "pre_epoch_clock_timestamps",
        "older_daemon",
        "load_error",
        "restart_owed",
        "restart_owed_timestamps",
    ];

    fn golden_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/status")
    }

    fn assert_golden(name: &str, actual: &str) {
        let path = golden_dir().join(format!("{name}.stdout.golden"));

        if std::env::var_os("UPDATE_GOLDEN").is_some() {
            assert!(
                !actual.contains("FAIL:"),
                "{name} would write a failure marker"
            );
            std::fs::create_dir_all(golden_dir()).unwrap();
            std::fs::write(&path, actual).unwrap();
            return;
        }

        let expected = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("{}: {e}; run `make update-golden`", path.display()));

        assert!(!expected.contains("FAIL:"), "{name} holds a failure marker");
        assert_eq!(
            actual, expected,
            "{name} differs; run `make update-golden` to review"
        );
    }

    fn golden_now() -> EpochMillis {
        at(2026, 12, 12, 18, 0, 0)
    }

    fn busy_state(now: EpochMillis) -> DaemonState {
        let tasks = vec![
            ProcessState {
                duration_ms: Some(1234),
                last_started_at: Some(ago(now, 183_000)),
                last_finished_at: Some(ago(now, 180_000)),
                ..proc("test", ProcessStatus::Success)
            },
            ProcessState {
                duration_ms: Some(800),
                last_started_at: Some(ago(now, 21_000)),
                last_finished_at: Some(ago(now, 20_000)),
                last_finish_carried: true,
                ..proc("lint", ProcessStatus::Failed)
            },
            ProcessState {
                duration_ms: Some(900),
                last_started_at: Some(ago(now, 5_000)),
                last_finished_at: Some(ago(now, 3_600_000)),
                ..proc("build", ProcessStatus::Running)
            },
            proc("docs", ProcessStatus::Pending),
        ];
        let services = vec![
            ProcessState {
                pid: Some(4242),
                last_started_at: Some(ago(now, 7_200_000)),
                ..proc("server", ProcessStatus::Running)
            },
            ProcessState {
                pid: Some(99),
                last_started_at: Some(ago(now, 5_000)),
                ..proc("db", ProcessStatus::Starting)
            },
            ProcessState {
                last_started_at: Some(ago(now, 90_000)),
                last_finished_at: Some(ago(now, 10_000)),
                ..proc("worker", ProcessStatus::Backoff)
            },
            ProcessState {
                last_finished_at: Some(ago(now, 2 * 86_400_000)),
                last_finish_carried: true,
                ..proc("cache", ProcessStatus::Pending)
            },
        ];

        let mut state = state_with(vec![group("app", GroupStatus::Running, tasks, services)]);
        state.daemon_started_at = Some(ago(now, 9 * 3_600_000));
        state.last_change = Some(ago(now, 45_000));
        state
    }

    fn workspace_state(now: EpochMillis) -> DaemonState {
        let task = ProcessState {
            duration_ms: Some(300),
            last_finished_at: Some(ago(now, 600_000)),
            ..proc("test", ProcessStatus::Success)
        };
        let mut state = state_with(vec![
            group("api", GroupStatus::Ready, vec![task], vec![]),
            group(
                "web",
                GroupStatus::Pending,
                vec![proc("build", ProcessStatus::Pending)],
                vec![],
            ),
        ]);
        state.members = vec![
            MemberState {
                member: "api".to_string(),
                daemon_version: Some("1.2.2".to_string()),
                daemon_started_at: Some(ago(now, 4 * 3_600_000)),
                watched_file_count: None,
                ..Default::default()
            },
            MemberState {
                member: "web".to_string(),
                daemon_version: None,
                daemon_started_at: None,
                watched_file_count: None,
                ..Default::default()
            },
            MemberState {
                member: "/repo/jobs/zaz.toml".to_string(),
                daemon_version: None,
                daemon_started_at: None,
                watched_file_count: None,
                ..Default::default()
            },
        ];
        state.member_errors = vec![MemberError {
            member: "/repo/jobs/zaz.toml".to_string(),
            error: LoadError::new("config_invalid", "unknown key [config_invalid]"),
        }];
        state.last_change = Some(ago(now, 2 * 60_000));
        state
    }

    fn dst_state() -> DaemonState {
        let task = ProcessState {
            duration_ms: Some(2000),
            last_started_at: Some(at(2026, 10, 31, 20, 0, 0)),
            last_finished_at: Some(at(2026, 10, 31, 20, 0, 2)),
            ..proc("test", ProcessStatus::Success)
        };
        let service = ProcessState {
            pid: Some(7),
            last_started_at: Some(at(2026, 11, 2, 9, 0, 0)),
            ..proc("server", ProcessStatus::Running)
        };
        let mut state = state_with(vec![group(
            "app",
            GroupStatus::Ready,
            vec![task],
            vec![service],
        )]);
        state.daemon_started_at = Some(at(2026, 10, 30, 12, 0, 0));
        state.last_change = Some(at(2026, 11, 2, 17, 59, 0));
        state
    }

    fn stepped_back_state(now: EpochMillis) -> DaemonState {
        let later = |millis: u64| EpochMillis::from_millis(now.as_millis() + millis);
        let task = ProcessState {
            duration_ms: Some(10),
            last_finished_at: Some(later(3_600_000)),
            ..proc("test", ProcessStatus::Success)
        };
        let mut state = state_with(vec![group("app", GroupStatus::Ready, vec![task], vec![])]);
        state.daemon_started_at = Some(later(60_000));
        state.last_change = Some(later(5_000));
        state
    }

    fn pre_epoch_state() -> DaemonState {
        let zero = EpochMillis::from_millis(0);
        let task = ProcessState {
            duration_ms: Some(10),
            last_started_at: Some(zero),
            last_finished_at: Some(zero),
            ..proc("test", ProcessStatus::Success)
        };
        let service = ProcessState {
            pid: Some(3),
            last_started_at: Some(zero),
            ..proc("server", ProcessStatus::Running)
        };
        let mut state = state_with(vec![group(
            "app",
            GroupStatus::Ready,
            vec![task],
            vec![service],
        )]);
        state.daemon_started_at = Some(zero);
        state.last_change = Some(zero);
        state
    }

    fn older_daemon_state() -> DaemonState {
        let json = r#"{"status":"running","groups":{"app":{"name":"app","status":"ready","tasks":[{"name":"test","status":"success","pid":null,"exit_code":0,"duration_ms":120}],"services":[{"name":"server","status":"running","pid":4242,"exit_code":null,"duration_ms":null}]}},"watched_files":0,"last_change":null}"#;

        serde_json::from_str(json).unwrap()
    }

    /// A held service, one whose signal is out, and the tasks of a group without services.
    fn owed_state(now: EpochMillis) -> DaemonState {
        let owed = |wait: &str, process: ProcessState| ProcessState {
            restart_owed: Some(wait.to_string()),
            ..process
        };
        let services = vec![
            owed(
                "waits until the service is ready, for at most 5s",
                ProcessState {
                    pid: Some(99),
                    last_started_at: Some(ago(now, 2_000)),
                    ..proc("db", ProcessStatus::Starting)
                },
            ),
            owed(
                "waits for the old process to exit",
                ProcessState {
                    pid: Some(4242),
                    last_started_at: Some(ago(now, 60_000)),
                    ..proc("server", ProcessStatus::Running)
                },
            ),
        ];
        let tasks = vec![
            owed(
                "waits for 'app' and 'web', which failed",
                ProcessState {
                    duration_ms: Some(300),
                    last_finished_at: Some(ago(now, 90_000)),
                    ..proc("seed", ProcessStatus::Success)
                },
            ),
            proc("lint", ProcessStatus::Pending),
        ];

        state_with(vec![
            group("app", GroupStatus::Running, vec![], services),
            group("jobs", GroupStatus::Ready, tasks, vec![]),
        ])
    }

    fn load_error_state(now: EpochMillis) -> DaemonState {
        let mut state = DaemonState {
            status: zaz_daemon::DaemonStatus::Starting,
            daemon_version: Some("1.2.3".to_string()),
            load_error: Some(
                LoadError::new("config_parse", "zaz.toml: expected a table [config_parse]")
                    .with_hint("check the section header"),
            ),
            ..Default::default()
        };
        state.daemon_started_at = Some(ago(now, 15_000));
        state
    }

    #[test]
    fn goldens_match() {
        let now = golden_now();
        let zone = west8();
        let before_epoch_now = EpochMillis::from_millis(0);
        let stepped_now = at(2026, 12, 12, 18, 0, 0);
        let dst_now = at(2026, 11, 2, 18, 0, 0);

        let single = busy_state(now);
        let workspace = workspace_state(now);
        let dst = dst_state();
        let stepped = stepped_back_state(stepped_now);
        let pre_epoch = pre_epoch_state();
        let older = older_daemon_state();
        let load_error = load_error_state(now);

        assert_golden(
            "single_daemon",
            &render_status(&single, now, &zone, false, &GivenFlags::default()),
        );
        assert_golden(
            "single_daemon_timestamps",
            &render_status(&single, now, &zone, true, &GivenFlags::default()),
        );
        assert_golden(
            "workspace",
            &render_status(&workspace, now, &zone, false, &GivenFlags::default()),
        );
        assert_golden(
            "workspace_timestamps",
            &render_status(&workspace, now, &zone, true, &GivenFlags::default()),
        );
        assert_golden(
            "dst_timestamps",
            &render_status(&dst, dst_now, &FakeDst, true, &GivenFlags::default()),
        );
        assert_golden(
            "clock_stepped_back",
            &render_status(&stepped, stepped_now, &zone, false, &GivenFlags::default()),
        );
        assert_golden(
            "clock_stepped_back_timestamps",
            &render_status(&stepped, stepped_now, &zone, true, &GivenFlags::default()),
        );
        assert_golden(
            "pre_epoch_clock",
            &render_status(
                &pre_epoch,
                before_epoch_now,
                &zone,
                false,
                &GivenFlags::default(),
            ),
        );
        assert_golden(
            "pre_epoch_clock_timestamps",
            &render_status(
                &pre_epoch,
                before_epoch_now,
                &zone,
                true,
                &GivenFlags::default(),
            ),
        );
        assert_golden(
            "older_daemon",
            &render_status(&older, now, &zone, false, &GivenFlags::default()),
        );
        assert_golden(
            "load_error",
            &render_status(&load_error, now, &zone, false, &GivenFlags::default()),
        );

        let owed = owed_state(now);
        assert_golden(
            "restart_owed",
            &render_status(&owed, now, &zone, false, &GivenFlags::default()),
        );
        assert_golden(
            "restart_owed_timestamps",
            &render_status(&owed, now, &zone, true, &GivenFlags::default()),
        );
    }

    #[test]
    fn every_golden_file_has_a_case() {
        if std::env::var_os("UPDATE_GOLDEN").is_some() {
            return;
        }

        let mut found = Vec::new();
        for entry in std::fs::read_dir(golden_dir()).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            let stem = name
                .strip_suffix(".stdout.golden")
                .unwrap_or_else(|| panic!("unexpected file {name} in the golden directory"));
            found.push(stem.to_string());
        }
        found.sort();

        let mut expected: Vec<String> = GOLDEN_CASES.iter().map(|c| c.to_string()).collect();
        expected.sort();

        assert_eq!(found, expected);
    }
}
