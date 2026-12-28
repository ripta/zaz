//! When to walk the watched trees to count their files again.
//!
//! The schedule reads no clock. Every time is handed to it.
//!
//! An out-of-date count starts a walk without waiting for the tree to go quiet, and walks are
//! spaced by a gap. A notice that events were lost can be caused by a walk, so it is confirmed by
//! one more walk and no further.

use std::time::{Duration, Instant};

/// The shortest gap between the end of one walk and the start of the next.
const MIN_GAP: Duration = Duration::from_secs(1);

/// A gap is at least this many times as long as the walk before it, so walking takes no more
/// than about a tenth of one core.
const GAP_PER_WALK: u32 = 10;

#[derive(Debug)]
pub(super) struct WalkSchedule {
    /// Which counting rules are current. A walk under older ones never publishes.
    generation: u64,

    /// Whether the count is out of date.
    wanted: bool,

    /// Whether the next walk confirms one during which events were lost.
    confirm: bool,

    /// The last walk that started.
    last: Option<Walk>,
}

#[derive(Debug, Clone, Copy)]
struct Walk {
    started: Instant,
    ended: Option<Instant>,
    confirming: bool,
}

impl Walk {
    fn gap(&self, ended: Instant) -> Duration {
        (ended.saturating_duration_since(self.started) * GAP_PER_WALK).max(MIN_GAP)
    }

    /// Whether `at` falls during the walk or in the gap after it.
    fn covers(&self, at: Instant) -> bool {
        at >= self.started
            && self
                .ended
                .map_or(true, |ended| at <= ended + self.gap(ended))
    }
}

impl WalkSchedule {
    /// A schedule with no count yet, so it wants a walk at once.
    pub(super) fn new() -> Self {
        Self {
            generation: 0,
            wanted: true,
            confirm: false,
            last: None,
        }
    }

    /// Something was created, deleted, or renamed at `at`.
    pub(super) fn changed(&mut self, at: Instant) {
        // A walk that started later has already seen it.
        if self.last.map_or(true, |walk| at >= walk.started) {
            self.wanted = true;
        }
    }

    /// The watcher said at `at` that it dropped events.
    pub(super) fn lost_events(&mut self, at: Instant) {
        match self.last {
            Some(walk) if at < walk.started => {}
            Some(walk) if walk.covers(at) => {
                if !walk.confirming {
                    self.wanted = true;
                    self.confirm = true;
                }
            }
            _ => self.wanted = true,
        }
    }

    /// A reload was applied.
    pub(super) fn reloaded(&mut self) {
        self.wanted = true;
    }

    /// The set of files that count changed.
    pub(super) fn rules_changed(&mut self) {
        self.generation += 1;
        self.wanted = true;
    }

    /// Start a walk as of `now` when one is due, and return the generation it walks for.
    pub(super) fn begin(&mut self, now: Instant) -> Option<u64> {
        if !self.wanted {
            return None;
        }

        if let Some(walk) = self.last {
            let ended = walk.ended?;
            if now < ended + walk.gap(ended) {
                return None;
            }
        }

        self.last = Some(Walk {
            started: now,
            ended: None,
            confirming: self.confirm,
        });
        self.wanted = false;
        self.confirm = false;

        Some(self.generation)
    }

    /// The running walk ended. True when its result still describes the current rules.
    pub(super) fn finish(&mut self, generation: u64, ended: Instant) -> bool {
        if let Some(walk) = self.last.as_mut() {
            walk.ended = Some(ended);
        }

        generation == self.generation
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);
    const SEC: Duration = Duration::from_secs(1);

    /// A schedule whose first walk started at `start` and took `took`.
    fn walked(start: Instant, took: Duration) -> WalkSchedule {
        let mut schedule = WalkSchedule::new();
        let generation = schedule
            .begin(start)
            .expect("the first walk is due at once");
        assert!(schedule.finish(generation, start + took));

        schedule
    }

    /// Run the walk that is due at `at`, taking `took`.
    fn walk(schedule: &mut WalkSchedule, at: Instant, took: Duration) {
        let generation = schedule.begin(at).expect("a walk is due");
        schedule.finish(generation, at + took);
    }

    /// Catches a gap that does not grow with the walk, which lets walking take a whole core, and a
    /// gap of zero, which spins on a small tree.
    #[test]
    fn the_gap_is_a_second_or_ten_walks() {
        let start = Instant::now();

        for (took, gap) in [(10 * MS, SEC), (100 * MS, SEC), (2 * SEC, 20 * SEC)] {
            let mut schedule = walked(start, took);
            let ended = start + took;
            schedule.changed(ended);

            assert_eq!(schedule.begin(ended + gap - MS), None, "{took:?}");
            assert!(schedule.begin(ended + gap).is_some(), "{took:?}");
        }
    }

    #[test]
    fn a_change_during_a_walk_or_its_gap_causes_one_more_walk() {
        let start = Instant::now();
        let mut schedule = WalkSchedule::new();
        let generation = schedule.begin(start).unwrap();

        schedule.changed(start + MS);
        schedule.changed(start + 2 * MS);
        assert_eq!(schedule.begin(start + 60 * SEC), None, "one walk at a time");
        schedule.finish(generation, start + 3 * MS);
        walk(&mut schedule, start + 2 * SEC, MS);
        assert_eq!(schedule.begin(start + 60 * SEC), None);

        schedule.changed(start + 2 * SEC + 500 * MS);
        walk(&mut schedule, start + 4 * SEC, MS);
        assert_eq!(schedule.begin(start + 60 * SEC), None);
    }

    /// Catches a schedule that waits for quiet, which a steady writer puts off for good.
    #[test]
    fn steady_changes_do_not_hold_off_walks() {
        let start = Instant::now();
        let mut schedule = walked(start, 10 * MS);
        let mut walks = 0;

        for tick in 1..100u32 {
            let now = start + tick * 100 * MS;
            schedule.changed(now);

            if let Some(generation) = schedule.begin(now) {
                schedule.finish(generation, now + 10 * MS);
                walks += 1;
            }
        }

        assert!((8..=10).contains(&walks), "{walks}");
    }

    #[test]
    fn a_change_from_before_the_walk_started_causes_none() {
        let start = Instant::now();
        let mut schedule = walked(start, MS);

        schedule.changed(start - MS);
        schedule.lost_events(start - MS);

        assert_eq!(schedule.begin(start + 60 * SEC), None);
    }

    /// Catches a walk that causes a lost-events notice and so repeats forever.
    #[test]
    fn notices_from_a_walk_cause_one_confirming_walk() {
        let start = Instant::now();
        let mut schedule = walked(start, MS);
        schedule.lost_events(start);
        walk(&mut schedule, start + 2 * SEC, MS);

        schedule.lost_events(start + 2 * SEC);
        schedule.lost_events(start + 2 * SEC + 500 * MS);
        assert_eq!(schedule.begin(start + 60 * SEC), None);

        schedule.lost_events(start + 30 * SEC);
        walk(&mut schedule, start + 60 * SEC, MS);
        schedule.lost_events(start + 60 * SEC);
        assert!(
            schedule.begin(start + 90 * SEC).is_some(),
            "a notice after the gap starts over"
        );
    }

    #[test]
    fn a_walk_under_old_rules_is_not_current_and_still_spaces_the_next() {
        let start = Instant::now();
        let mut schedule = WalkSchedule::new();
        let old = schedule.begin(start).unwrap();

        schedule.rules_changed();

        assert!(!schedule.finish(old, start + 2 * SEC));
        assert_eq!(schedule.begin(start + 21 * SEC), None);
        let new = schedule.begin(start + 22 * SEC).unwrap();
        assert!(schedule.finish(new, start + 23 * SEC));
    }

    #[test]
    fn a_reload_wants_a_walk() {
        let start = Instant::now();
        let mut schedule = walked(start, MS);

        schedule.reloaded();

        assert!(schedule.begin(start + 2 * SEC).is_some());
    }
}
