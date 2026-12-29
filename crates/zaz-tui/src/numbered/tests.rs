//! The number-addressed model against a stand-in for the daemon.
//!
//! `Sim` answers follow and page reads the way the daemon does, over a list of rows it holds.
//! Its rows are the truth. A view's lines and their positions must agree with them.

use super::*;
use crate::daemon::LogSource;

/// What the daemon holds, and how it answers a read by number.
struct Sim {
    rows: Vec<(u64, String)>,
    next: u64,
}

impl Sim {
    fn new() -> Self {
        Self {
            rows: Vec::new(),
            next: 1,
        }
    }

    fn push(&mut self, process: &str, count: usize) {
        for _ in 0..count {
            self.rows.push((self.next, process.to_string()));
            self.next += 1;
        }
    }

    /// Retention: drop the oldest rows.
    fn evict(&mut self, count: usize) {
        self.rows.drain(..count);
    }

    fn rows_of(&self, name: &str) -> Vec<&(u64, String)> {
        self.rows
            .iter()
            .filter(|(_, p)| name == ALL || p == name)
            .collect()
    }

    fn incoming(&self, row: &(u64, String)) -> Incoming {
        Incoming {
            number: row.0,
            process: row.1.clone(),
            log: StoredLog {
                timestamp: 1000,
                content: format!("{} {}", row.1, row.0),
                source: LogSource::Process,
                continued: false,
                shown: Default::default(),
            },
        }
    }

    /// The follow form: the newest `limit` lines after `after`, and how many it skipped.
    fn follow(&self, after: Option<u64>, limit: usize) -> (Vec<Incoming>, usize) {
        let newer: Vec<_> = self
            .rows
            .iter()
            .filter(|(n, _)| *n > after.unwrap_or(0))
            .collect();
        let take = newer.len().min(limit);
        let lines = newer[newer.len() - take..]
            .iter()
            .map(|r| self.incoming(r))
            .collect();
        (lines, newer.len() - take)
    }

    /// The page form, with the same rule as the daemon for which end of the range it takes.
    fn page(&self, key: &PageKey) -> (Vec<Incoming>, usize) {
        let in_range: Vec<_> = self
            .rows_of(&key.name)
            .into_iter()
            .filter(|(n, _)| *n > key.after.unwrap_or(0) && *n < key.before.unwrap_or(u64::MAX))
            .collect();
        let take = in_range.len().min(key.limit);
        let newest = key.after.is_none() && key.before.is_some();
        let page: Vec<_> = if newest {
            in_range[in_range.len() - take..].to_vec()
        } else {
            in_range[..take].to_vec()
        };
        let rows_before = match page.first() {
            Some((first, _)) => self
                .rows_of(&key.name)
                .iter()
                .filter(|(n, _)| n < first)
                .count(),
            None => self
                .rows_of(&key.name)
                .iter()
                .filter(|(n, _)| *n <= key.after.unwrap_or(0))
                .count(),
        };
        (page.iter().map(|r| self.incoming(r)).collect(), rows_before)
    }
}

fn now() -> Instant {
    Instant::now()
}

/// One follow read, as the daemon task makes it.
fn follow(model: &mut NumberedLogs, sim: &Sim, limit: usize) {
    let after = (model.last_number() > 0).then(|| model.last_number());
    let (lines, skipped) = sim.follow(after, limit);
    model.apply_follow(lines, skipped);
}

/// Send every page read the view wants, until it wants no more.
fn settle(model: &mut NumberedLogs, sim: &Sim, name: &str, anchor: Option<u64>, visible: usize) {
    for _ in 0..100 {
        let keys = model.plan_fetches(name, anchor, visible, false, now());
        if keys.is_empty() {
            return;
        }
        for key in keys {
            let (lines, rows_before) = sim.page(&key);
            model.apply_page(&key, lines, rows_before);
        }
    }
    panic!("the view never stopped asking for pages");
}

/// Every row the view shows is the row the daemon holds at that position.
fn assert_agrees(sim: &Sim, name: &str, view: &NumberedView) {
    let rows = sim.rows_of(name);
    for (i, entry) in view.entries.iter().enumerate() {
        let Some(entry) = entry else { continue };
        let truth = rows
            .get(view.first_position + i)
            .unwrap_or_else(|| panic!("position {} is past the rows", view.first_position + i));
        assert_eq!(
            entry.log.content,
            format!("{} {}", truth.1, truth.0),
            "row {} of {name:?}",
            view.first_position + i
        );
    }
}

fn contents(view: &NumberedView) -> Vec<String> {
    view.entries
        .iter()
        .flatten()
        .map(|e| e.log.content.clone())
        .collect()
}

fn numbers(view: &NumberedView) -> Vec<u64> {
    contents(view)
        .iter()
        .map(|c| c.rsplit(' ').next().unwrap().parse().unwrap())
        .collect()
}

#[test]
fn the_pages_of_a_view_are_bounded_by_their_size() {
    let mut logs = NumberedLogs::new(100);
    logs.max_bytes = 1 << 10;
    let mut sim = Sim::new();
    sim.push("p", 1);
    let (lines, skipped) = sim.follow(None, 10);
    logs.apply_follow(lines, skipped);

    for page in 0..8 {
        let mut line = sim.incoming(&(page * 10 + 2, "p".to_string()));
        line.log.content = "x".repeat(400);
        let key = PageKey {
            name: "p".to_string(),
            after: Some(page * 10),
            before: Some(page * 10 + 10),
            limit: 200,
        };
        logs.apply_page(&key, vec![line], 0);
    }

    let held: Vec<u64> = logs.segments["p"]
        .iter()
        .map(|s| s.lines[0].number)
        .collect();
    assert_eq!(held, [42, 52, 62, 72]);
}

#[test]
fn following_shows_the_newest_lines_past_five_hundred() {
    let mut sim = Sim::new();
    let mut model = NumberedLogs::new(10_000);
    sim.push("web", 2000);
    follow(&mut model, &sim, 10_000);

    let view = model.view("*", None, 20, None);

    assert_eq!(numbers(&view), (1981..=2000).collect::<Vec<_>>());
    assert_eq!(view.total, 2000);
    assert_eq!(view.first_position, 1980);

    // More lines arrive, and the view keeps up.
    sim.push("web", 700);
    follow(&mut model, &sim, 10_000);
    let view = model.view("*", None, 20, None);
    assert_eq!(numbers(&view), (2681..=2700).collect::<Vec<_>>());
    assert_agrees(&sim, "*", &view);
}

#[test]
fn lines_that_share_a_timestamp_all_arrive() {
    let mut model = NumberedLogs::new(100);
    let line = |number| Incoming {
        number,
        process: "web".to_string(),
        log: StoredLog {
            timestamp: 5,
            content: format!("web {number}"),
            source: LogSource::Process,
            continued: false,
            shown: Default::default(),
        },
    };

    model.apply_follow(vec![line(1), line(2)], 0);
    // Stamped with the same millisecond as the newest line already held.
    model.apply_follow(vec![line(3), line(4)], 0);

    let view = model.view("*", None, 10, None);
    assert_eq!(numbers(&view), vec![1, 2, 3, 4]);
}

#[test]
fn a_burst_larger_than_the_limit_restarts_the_tail_after_the_gap() {
    let mut sim = Sim::new();
    let mut model = NumberedLogs::new(10_000);
    sim.push("web", 30);
    sim.push("quiet", 5);
    follow(&mut model, &sim, 100);

    sim.push("web", 1000);
    follow(&mut model, &sim, 100);

    // The tail is the newest lines, a suffix of the daemon's order.
    let view = model.view("*", None, 100, None);
    assert_eq!(numbers(&view), (936..=1035).collect::<Vec<_>>());
    assert_eq!(model.tail_start(), Some(936));
    assert_eq!(view.total, 1035);
    assert_agrees(&sim, "*", &view);

    // The quiet process's pane keeps its lines.
    let pane = model.view("quiet", None, 10, None);
    assert_eq!(numbers(&pane), (31..=35).collect::<Vec<_>>());
}

#[test]
fn a_following_pane_of_a_quiet_process_is_not_blanked_by_a_gap() {
    let mut sim = Sim::new();
    let mut model = NumberedLogs::new(10_000);
    sim.push("quiet", 3);
    sim.push("web", 10);
    follow(&mut model, &sim, 100);
    for _ in 0..3 {
        sim.push("web", 500);
        follow(&mut model, &sim, 100);
    }

    let pane = model.view("quiet", None, 10, None);

    assert_eq!(numbers(&pane), vec![1, 2, 3]);
}

#[test]
fn a_pane_fetches_the_hole_a_skip_left() {
    let mut sim = Sim::new();
    let mut model = NumberedLogs::new(10_000);
    sim.push("pane", 5);
    sim.push("web", 20);
    follow(&mut model, &sim, 100);

    // A burst with the pane's lines inside it, past the limit.
    for round in 0..300 {
        sim.push("web", 3);
        if round % 10 == 0 {
            sim.push("pane", 1);
        }
    }
    follow(&mut model, &sim, 100);
    sim.push("pane", 2);
    follow(&mut model, &sim, 100);

    // Scroll the pane from its top to its bottom. Every line it holds shows, in order, at the
    // position the daemon gives it, including the ones the skip left out.
    let visible = 8;
    let mut anchor = 0;
    let mut seen: Vec<u64> = Vec::new();
    for _ in 0..200 {
        settle(&mut model, &sim, "pane", Some(anchor), visible);
        let view = model.view("pane", Some(anchor), visible, None);
        assert_agrees(&sim, "pane", &view);
        for n in numbers(&view) {
            if !seen.contains(&n) {
                seen.push(n);
            }
        }
        let next = model.step("pane", Some(anchor), 3, visible, None);
        if next == anchor {
            break;
        }
        anchor = next;
    }

    let truth: Vec<u64> = sim.rows_of("pane").iter().map(|(n, _)| *n).collect();
    assert_eq!(seen, truth);
}

#[test]
fn one_process_past_the_cap_with_another_quiet_keeps_every_line_at_its_position() {
    let mut sim = Sim::new();
    let cap = 50;
    let mut model = NumberedLogs::new(cap);
    sim.push("quiet", 10);
    for _ in 0..12 {
        sim.push("busy", 60);
        follow(&mut model, &sim, 10_000);
    }

    // The tail is a suffix of the daemon's order. The quiet lines are far below it.
    let view = model.view("*", None, 20, None);
    assert!(
        numbers(&view).iter().all(|n| *n > 10),
        "a quiet line showed among the newest: {:?}",
        numbers(&view)
    );
    assert_eq!(model.total("*", None), sim.rows.len());
    assert_agrees(&sim, "*", &view);

    // Scrolling up to the top, page by page, every shown line is where the daemon puts it.
    let visible = 20;
    let mut anchor = model.bottom_anchor("*", visible, None);
    let mut top_reached = false;
    for _ in 0..400 {
        settle(&mut model, &sim, "*", Some(anchor), visible);
        let view = model.view("*", Some(anchor), visible, None);
        assert_agrees(&sim, "*", &view);
        assert!(view.entries.iter().all(Option::is_some));
        let next = model.step("*", Some(anchor), -7, visible, None);
        if next == anchor {
            top_reached = true;
            assert_eq!(view.first_position, 0);
            assert_eq!(numbers(&view)[0], 1);
            break;
        }
        anchor = next;
    }
    assert!(top_reached);
}

#[test]
fn a_quiet_processs_old_lines_never_sit_among_a_busy_processs_newer_ones() {
    // The daemon holds three lines of `quiet`, then thirteen of `busy`. `busy` passes the cap,
    // and the TUI still holds `quiet`'s three lines, which are older than every `busy` line it
    // kept.
    let mut sim = Sim::new();
    let mut model = NumberedLogs::new(5);
    sim.push("quiet", 3);
    sim.push("busy", 13);
    follow(&mut model, &sim, 100);

    // The tail holds the five kept `busy` lines, a suffix of the daemon's order.
    let view = model.view("*", None, 5, None);
    assert_eq!(numbers(&view), (12..=16).collect::<Vec<_>>());
    assert_eq!(model.tail_start(), Some(12));

    // A window of eight reads the lines below the tail from a page.
    settle(&mut model, &sim, "*", None, 8);
    let view = model.view("*", None, 8, None);
    assert_eq!(numbers(&view), (9..=16).collect::<Vec<_>>());
    assert_eq!(view.first_position, 8);
    assert_agrees(&sim, "*", &view);

    // The quiet lines are where the daemon puts them, below the tail.
    settle(&mut model, &sim, "*", Some(1), 8);
    let top = model.view("*", Some(1), 8, None);
    assert_eq!(numbers(&top), (1..=8).collect::<Vec<_>>());
    assert_agrees(&sim, "*", &top);
}

#[test]
fn a_line_the_cap_evicted_moves_the_start_marker_and_the_rows_before_it() {
    let mut sim = Sim::new();
    let mut model = NumberedLogs::new(5);
    sim.push("a", 3);
    sim.push("b", 3);
    follow(&mut model, &sim, 100);
    assert_eq!(model.tail_start(), Some(1));
    assert_eq!(model.tail_rows_before(), 0);

    // `a` passes its cap of 5 while `b` stays quiet.
    sim.push("a", 4);
    follow(&mut model, &sim, 100);

    // `a` lost its numbers 1 and 2. The tail starts after them, and `b`'s lines, which are
    // older than a kept `a` line, left the tail with them.
    let marker = model.tail_start().unwrap();
    assert_eq!(marker, 3);
    // Ten lines fit in a window of twenty, so the follow window reads the two before the tail.
    settle(&mut model, &sim, "*", None, 20);
    let view = model.view("*", None, 20, None);
    assert_eq!(numbers(&view), (1..=10).collect::<Vec<_>>());
    assert_eq!(view.total, 10);
    assert_agrees(&sim, "*", &view);

    // A window of four holds only lines from the tail.
    let view = model.view("*", None, 4, None);
    assert!(numbers(&view).iter().all(|n| *n >= marker));
    assert_eq!(view.first_position, 6);
}

#[test]
fn a_cleared_view_stays_cleared_across_a_tail_restart() {
    let mut sim = Sim::new();
    let mut model = NumberedLogs::new(10_000);
    sim.push("web", 50);
    follow(&mut model, &sim, 20);
    model.clear_view("*");
    assert_eq!(model.total("*", None), 0);

    // A burst past the limit restarts the tail.
    sim.push("web", 100);
    follow(&mut model, &sim, 20);

    let view = model.view("*", None, 10, None);
    assert_eq!(numbers(&view), (141..=150).collect::<Vec<_>>());
    assert_eq!(view.total, 100);

    // Scrolled to the top, the cleared lines stay hidden.
    settle(&mut model, &sim, "*", Some(0), 10);
    let view = model.view("*", Some(0), 10, None);
    assert_eq!(numbers(&view)[0], 51);
    assert_eq!(view.first_position, 0);
}

#[test]
fn a_cleared_view_shows_new_lines_while_retention_holds_the_count_flat() {
    let mut sim = Sim::new();
    let mut model = NumberedLogs::new(10_000);
    sim.push("web", 100);
    follow(&mut model, &sim, 1000);
    model.clear_view("*");

    // Retention drops as many rows as arrive, so the daemon's count stays at 100.
    for _ in 0..5 {
        sim.push("web", 10);
        sim.evict(10);
        follow(&mut model, &sim, 1000);
    }

    let view = model.view("*", None, 100, None);
    assert_eq!(numbers(&view), (101..=150).collect::<Vec<_>>());
}

#[test]
fn a_clear_of_one_pane_leaves_the_others() {
    let mut sim = Sim::new();
    let mut model = NumberedLogs::new(100);
    sim.push("a", 5);
    sim.push("b", 5);
    follow(&mut model, &sim, 100);

    model.clear_view("a");

    assert!(model.view("a", None, 10, None).entries.is_empty());
    assert_eq!(numbers(&model.view("b", None, 10, None)).len(), 5);
    assert_eq!(numbers(&model.view("*", None, 20, None)).len(), 10);
}

#[test]
fn a_reset_drops_the_tail_the_pages_and_the_cutoff() {
    let mut sim = Sim::new();
    let mut model = NumberedLogs::new(100);
    sim.push("web", 400);
    follow(&mut model, &sim, 50);
    settle(&mut model, &sim, "*", Some(0), 10);
    model.clear_view("web");

    model.reset();

    assert_eq!(model.last_number(), 0);
    assert!(model.view("*", None, 10, None).entries.is_empty());
    assert!(model.view("web", None, 10, None).entries.is_empty());
    assert!(model.cleared.is_empty());
    assert!(model.segments.is_empty());
    assert!(model.pending.is_empty());
    assert_eq!(model.total("*", None), 0);
}

#[test]
fn which_lines_show_never_depends_on_the_count() {
    let mut sim = Sim::new();
    let mut model = NumberedLogs::new(100);
    sim.push("a", 30);
    sim.push("b", 30);
    follow(&mut model, &sim, 100);

    let honest = model.view("*", None, 10, None);
    let honest_scrolled = model.view("*", Some(20), 10, None);
    model.set_tail_rows_before(1_000_000);
    let skewed = model.view("*", None, 10, None);
    let skewed_scrolled = model.view("*", Some(20), 10, None);

    assert_eq!(contents(&honest), contents(&skewed));
    assert_eq!(contents(&honest_scrolled), contents(&skewed_scrolled));
    assert_ne!(honest.total, skewed.total);
}

#[test]
fn the_position_is_exact_after_a_page_read_and_within_a_page_of_it_while_following() {
    let mut sim = Sim::new();
    let mut model = NumberedLogs::new(10_000);
    sim.push("web", 3000);
    // The tail is the newest 500 lines, with 2500 rows below it.
    follow(&mut model, &sim, 500);
    assert_eq!(model.tail_rows_before(), 2500);

    // Retention drops fewer rows than a page below the tail while the view follows.
    sim.evict(100);
    sim.push("web", 20);
    follow(&mut model, &sim, 500);
    let view = model.view("*", None, 20, None);
    let truth = sim.rows.len() - 20;
    assert!(view.first_position.abs_diff(truth) < PAGE_SIZE);

    // Retention drops far more than a page, then the user leaves follow mode.
    sim.evict(2000);
    sim.push("web", 20);
    follow(&mut model, &sim, 500);
    let drifted = model.view("*", None, 20, None);
    assert!(drifted.first_position.abs_diff(sim.rows.len() - 20) > PAGE_SIZE);

    let anchor = model.bottom_anchor("*", 20, None);
    settle(&mut model, &sim, "*", Some(anchor), 20);
    let view = model.view("*", Some(anchor), 20, None);
    assert_eq!(view.first_position, sim.rows.len() - 20);
    assert_eq!(view.total, sim.rows.len());
    assert_agrees(&sim, "*", &view);
}

#[test]
fn a_cached_page_is_placed_right_after_retention_removed_rows_while_following() {
    let mut sim = Sim::new();
    let mut model = NumberedLogs::new(10_000);
    sim.push("web", 3000);
    // The tail is the newest 500 lines.
    follow(&mut model, &sim, 500);

    // Scroll up, so two pages below the tail are cached, each with the rows before it.
    settle(&mut model, &sim, "*", Some(2400), 20);
    assert!(model.segments["*"].len() >= 2);

    // The view follows again. Retention removes a thousand rows below the tail, far more than a
    // page.
    settle(&mut model, &sim, "*", None, 20);
    sim.evict(1000);
    sim.push("web", 10);
    follow(&mut model, &sim, 500);

    // Scrolled up again, the cached lines sit where the daemon holds them now.
    let anchor = model.bottom_anchor("*", 20, None);
    settle(&mut model, &sim, "*", Some(anchor), 20);
    let view = model.view("*", Some(2300), 20, None);
    assert_eq!(numbers(&view)[0], 2300);
    assert!(
        view.first_position.abs_diff(2300 - 1001) < PAGE_SIZE,
        "position {}",
        view.first_position
    );
    assert_agrees(&sim, "*", &view);
}

#[test]
fn leaving_follow_asks_once_for_the_page_that_sets_the_count_right() {
    let mut sim = Sim::new();
    let mut model = NumberedLogs::new(10_000);
    sim.push("web", 500);
    follow(&mut model, &sim, 100);

    // Following asks for nothing, since the window is full.
    assert!(model.plan_fetches("*", None, 20, false, now()).is_empty());

    let anchor = model.bottom_anchor("*", 20, None);
    let keys = model.plan_fetches("*", Some(anchor), 20, false, now());
    assert!(keys.iter().any(|k| k.before == model.tail_start()));
    // Not again while it is in flight.
    assert!(model
        .plan_fetches("*", Some(anchor), 20, false, now())
        .is_empty());
}

#[test]
fn a_failed_page_is_asked_again_when_the_view_moves_or_after_a_wait() {
    let mut sim = Sim::new();
    let mut model = NumberedLogs::new(10_000);
    sim.push("web", 1000);
    follow(&mut model, &sim, 100);
    let start = now();

    let keys = model.plan_fetches("*", Some(950), 20, false, start);
    assert!(!keys.is_empty());
    for key in &keys {
        model.fail_page(key, "log read failed: busy".to_string(), start);
    }
    assert_eq!(model.page_error("*"), Some("log read failed: busy"));

    // The same place, soon after: not again.
    let soon = start + Duration::from_millis(500);
    assert!(model
        .plan_fetches("*", Some(950), 20, false, soon)
        .is_empty());
    assert!(model.page_error("*").is_some());

    // The same place, after the wait.
    let later = start + RETRY_AFTER + Duration::from_millis(1);
    let retry = model.plan_fetches("*", Some(950), 20, false, later);
    assert_eq!(retry.len(), keys.len());
    for key in &retry {
        model.fail_page(key, "log read failed: busy".to_string(), later);
    }

    // The view moves, and asks at once.
    let moved = model.plan_fetches("*", Some(940), 20, false, later);
    assert!(!moved.is_empty());
}

#[test]
fn planning_one_view_leaves_another_views_failed_page_and_its_wait_alone() {
    let mut sim = Sim::new();
    let mut model = NumberedLogs::new(10_000);
    for _ in 0..200 {
        sim.push("a", 1);
        sim.push("b", 1);
    }
    follow(&mut model, &sim, 100);
    let start = now();

    // Both panes follow, and each wants a read to learn its base.
    let a_keys = model.plan_fetches("a", None, 20, false, start);
    let b_keys = model.plan_fetches("b", None, 20, false, start);
    assert!(!a_keys.is_empty() && !b_keys.is_empty());
    for key in &a_keys {
        model.fail_page(key, "log read failed: busy".to_string(), start);
    }

    // Planning pane b, as the app does each tick, must not forget pane a's failure.
    let soon = start + Duration::from_millis(500);
    model.plan_fetches("b", None, 20, false, soon);
    assert_eq!(model.page_error("a"), Some("log read failed: busy"));
    assert!(model.plan_fetches("a", None, 20, false, soon).is_empty());

    // After the wait, pane a asks again.
    let later = start + RETRY_AFTER + Duration::from_millis(1);
    assert_eq!(model.plan_fetches("a", None, 20, false, later), a_keys);
}

#[test]
fn a_failed_page_that_succeeds_on_retry_clears_its_error() {
    let mut sim = Sim::new();
    let mut model = NumberedLogs::new(10_000);
    sim.push("web", 1000);
    follow(&mut model, &sim, 100);
    let start = now();

    let keys = model.plan_fetches("*", Some(950), 20, false, start);
    for key in &keys {
        model.fail_page(key, "busy".to_string(), start);
    }
    let later = start + RETRY_AFTER + Duration::from_millis(1);
    for key in model.plan_fetches("*", Some(950), 20, false, later) {
        let (lines, rows_before) = sim.page(&key);
        model.apply_page(&key, lines, rows_before);
    }

    assert_eq!(model.page_error("*"), None);
}

#[test]
fn a_view_with_a_filter_reads_live_lines_only_and_asks_for_nothing() {
    let mut sim = Sim::new();
    let mut model = NumberedLogs::new(10_000);
    sim.push("web", 500);
    follow(&mut model, &sim, 50);
    let filter = Regex::new("web 4[0-9]5$").unwrap();

    let view = model.view("*", None, 20, Some(&filter));

    // Only the lines held locally, among them the ones that match.
    assert!(view.entries.iter().all(Option::is_some));
    assert!(model.plan_fetches("*", None, 20, true, now()).is_empty());
    assert_eq!(model.total("*", Some(&filter)), numbers(&view).len());
}

#[test]
fn stepping_stops_at_a_range_that_is_not_fetched_yet() {
    let mut sim = Sim::new();
    let mut model = NumberedLogs::new(10_000);
    sim.push("web", 1000);
    follow(&mut model, &sim, 100);

    // The tail starts at 901. Nothing below it is held.
    let top = model.step("*", None, -500, 20, None);
    assert_eq!(top, 901);
    assert_eq!(model.step("*", Some(901), -1, 20, None), 901);

    settle(&mut model, &sim, "*", Some(901), 20);
    assert!(model.step("*", Some(901), -50, 20, None) < 901);
}

#[test]
fn stepping_down_never_passes_the_newest_window() {
    let mut sim = Sim::new();
    let mut model = NumberedLogs::new(10_000);
    sim.push("web", 100);
    follow(&mut model, &sim, 1000);

    let bottom = model.bottom_anchor("*", 20, None);

    assert_eq!(bottom, 81);
    assert_eq!(model.step("*", Some(70), 500, 20, None), bottom);
    assert_eq!(model.step("*", Some(90), 1, 20, None), bottom);
    assert_eq!(model.step("*", None, 1, 20, None), bottom);
    assert_eq!(model.step("*", None, -3, 20, None), 78);
}

#[test]
fn the_merge_reads_from_either_end_in_number_order() {
    let mut procs: HashMap<String, VecDeque<Held>> = HashMap::new();
    let held = |number| Held {
        number,
        log: StoredLog {
            timestamp: 0,
            content: String::new(),
            source: LogSource::Process,
            continued: false,
            shown: Default::default(),
        },
    };
    procs.insert(
        "a".to_string(),
        [1, 4, 5, 9].into_iter().map(held).collect(),
    );
    procs.insert("b".to_string(), [2, 3, 8].into_iter().map(held).collect());

    let forward: Vec<u64> = Merge::new(&procs, 2, 9).map(|i| i.number).collect();
    let backward: Vec<u64> = Merge::new(&procs, 2, 9).rev().map(|i| i.number).collect();

    assert_eq!(forward, vec![2, 3, 4, 5, 8]);
    assert_eq!(backward, vec![8, 5, 4, 3, 2]);

    let mut both = Merge::new(&procs, 1, 10);
    assert_eq!(both.next().map(|i| i.number), Some(1));
    assert_eq!(both.next_back().map(|i| i.number), Some(9));
    assert_eq!(both.next().map(|i| i.number), Some(2));
    assert_eq!(both.next_back().map(|i| i.number), Some(8));
    assert_eq!(both.count(), 3);
}

#[test]
fn a_gap_in_the_numbers_inside_the_follow_read_is_not_a_hole() {
    // The store evicted numbers 3 and 4 between two reads. The lines held are contiguous in what
    // the daemon still has, so nothing is fetched for them.
    let mut model = NumberedLogs::new(100);
    let line = |number| Incoming {
        number,
        process: "web".to_string(),
        log: StoredLog {
            timestamp: 1,
            content: format!("web {number}"),
            source: LogSource::Process,
            continued: false,
            shown: Default::default(),
        },
    };
    model.apply_follow(vec![line(1), line(2)], 0);
    model.apply_follow(vec![line(5), line(6)], 0);

    let view = model.view("*", None, 10, None);

    assert_eq!(numbers(&view), vec![1, 2, 5, 6]);
    assert!(model.plan_fetches("*", None, 10, false, now()).is_empty());
}

#[test]
fn an_empty_daemon_shows_an_empty_view_and_asks_for_nothing() {
    let mut model = NumberedLogs::new(100);
    model.apply_follow(Vec::new(), 0);

    let view = model.view("*", None, 10, None);

    assert!(view.entries.is_empty());
    assert_eq!(view.total, 0);
    assert!(model.plan_fetches("*", None, 10, false, now()).is_empty());
}

#[test]
fn a_page_for_a_reset_model_is_ignored() {
    let mut sim = Sim::new();
    let mut model = NumberedLogs::new(100);
    sim.push("web", 50);
    follow(&mut model, &sim, 10);
    let keys = model.plan_fetches("*", Some(0), 10, false, now());
    model.reset();

    for key in keys {
        let (lines, rows_before) = sim.page(&key);
        model.apply_page(&key, lines, rows_before);
    }

    assert!(model.segments.is_empty());
}
