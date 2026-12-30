//! The log model addressed by line number.
//!
//! The daemon gives every log line a number that increases in the order the store accepts
//! lines. This model holds what the TUI has read, and finds every line by its number. A count
//! never decides which line shows. It only places the position title.
//!
//! The model keeps three kinds of data.
//!
//! - Live lines: one buffer per process, filled by the follow read. The all-process tail is the
//!   merge of those buffers from the tail's start marker on.
//! - Segments: runs of lines fetched by page reads, or set aside when the tail restarted. Each
//!   covers a range of numbers completely.
//! - Everything else is unknown. A view fetches the unknown range it needs to show.
//!
//! The tail is always a suffix of the daemon's order. The start marker moves forward when a
//! burst makes the tail restart after a gap, and when a per-process cap evicts a line.

use crate::daemon::PageKey;
use crate::logs::{PagedLogEntry, StoredLog, MAX_BYTES, MIN_CACHED_PAGES, PAGE_SIZE};
use crate::search::{Direction, Scan, Span};
use regex::Regex;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

/// The name of the all-process view.
pub(crate) const ALL: &str = "*";

/// Most segments kept per view name. The oldest inserted goes first.
const MAX_SEGMENTS: usize = 10;

/// How long a failed page read waits before it is tried again with the view where it was.
pub(crate) const RETRY_AFTER: Duration = Duration::from_secs(2);

/// How many lines a search reads at a time. It drops them once it has looked, so a page can be larger
/// than one that a view holds.
const SEARCH_PAGE_SIZE: usize = 2_000;

/// The upper end of a range with no upper bound.
const UNBOUNDED: u64 = u64::MAX;

/// A line the model was given, with the number the daemon gave it.
#[derive(Debug, Clone)]
pub(crate) struct Incoming {
    pub number: u64,
    pub process: String,
    pub log: StoredLog,
}

/// A live line.
#[derive(Debug, Clone)]
struct Held {
    number: u64,
    log: StoredLog,
}

/// A line inside a segment.
#[derive(Debug, Clone)]
struct SegLine {
    number: u64,
    process: String,
    log: StoredLog,
}

/// A run of lines of one view name that covers `[lo, hi)` completely.
#[derive(Debug, Clone)]
struct Segment {
    lo: u64,
    hi: u64,
    /// How many rows of the same name the daemon held below the first line, when known.
    rows_before: Option<usize>,
    lines: Vec<SegLine>,
}

impl Segment {
    fn bytes(&self) -> usize {
        self.lines.iter().map(|line| line.log.size()).sum()
    }
}

/// What a clear hid.
#[derive(Debug, Clone, Copy)]
struct Cleared {
    /// The highest number the TUI had read. The view shows nothing at or below it.
    cutoff: u64,
    /// The view's row count when it was cleared, which the position title subtracts.
    rows: usize,
}

/// A page read that failed.
#[derive(Debug, Clone)]
struct Failed {
    message: String,
    at: Instant,
    /// Where the view was scrolled when the read was sent.
    anchor: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Live,
    Segment(usize),
    Unknown,
}

/// A range of numbers and where its lines come from.
#[derive(Debug, Clone, Copy)]
struct Region {
    lo: u64,
    hi: u64,
    kind: Kind,
}

/// A line as a view reads it.
#[derive(Clone, Copy)]
struct Item<'a> {
    number: u64,
    process: &'a str,
    log: &'a StoredLog,
}

impl Item<'_> {
    fn entry(&self) -> PagedLogEntry {
        PagedLogEntry {
            log: self.log.clone(),
            process: self.process.to_string(),
        }
    }

    fn matches(&self, filter: Option<&Regex>) -> bool {
        filter.is_none_or(|re| re.is_match(self.log.shown_text()))
    }
}

/// One process's slice of a merge.
struct Part<'a> {
    name: &'a str,
    lines: &'a VecDeque<Held>,
    front: usize,
    back: usize,
}

/// The lines of every process in a range of numbers, in number order from either end.
struct Merge<'a> {
    parts: Vec<Part<'a>>,
}

impl<'a> Merge<'a> {
    fn new(procs: &'a HashMap<String, VecDeque<Held>>, lo: u64, hi: u64) -> Self {
        let parts = procs
            .iter()
            .map(|(name, lines)| {
                let front = lines.partition_point(|h| h.number < lo);
                let back = lines.partition_point(|h| h.number < hi).max(front);
                Part {
                    name,
                    lines,
                    front,
                    back,
                }
            })
            .filter(|part| part.front < part.back)
            .collect();
        Self { parts }
    }
}

impl<'a> Iterator for Merge<'a> {
    type Item = Item<'a>;

    fn next(&mut self) -> Option<Item<'a>> {
        let index = (0..self.parts.len())
            .filter(|&i| self.parts[i].front < self.parts[i].back)
            .min_by_key(|&i| self.parts[i].lines[self.parts[i].front].number)?;
        let part = &mut self.parts[index];
        let lines: &'a VecDeque<Held> = part.lines;
        let held = &lines[part.front];
        part.front += 1;
        Some(Item {
            number: held.number,
            process: part.name,
            log: &held.log,
        })
    }
}

impl<'a> DoubleEndedIterator for Merge<'a> {
    fn next_back(&mut self) -> Option<Item<'a>> {
        let index = (0..self.parts.len())
            .filter(|&i| self.parts[i].front < self.parts[i].back)
            .max_by_key(|&i| self.parts[i].lines[self.parts[i].back - 1].number)?;
        let part = &mut self.parts[index];
        let lines: &'a VecDeque<Held> = part.lines;
        part.back -= 1;
        let held = &lines[part.back];
        Some(Item {
            number: held.number,
            process: part.name,
            log: &held.log,
        })
    }
}

/// What a view shows.
#[derive(Debug, Clone)]
pub struct NumberedView {
    /// One entry per row. `None` is a line still being fetched.
    pub entries: Vec<Option<PagedLogEntry>>,
    /// The position of the first row among the view's rows, counting from zero.
    pub first_position: usize,
    /// The number of rows in the view, as best the TUI knows.
    pub total: usize,
}

/// The lines the TUI has read, addressed by number.
#[derive(Debug)]
pub(crate) struct NumberedLogs {
    max_lines: usize,
    /// Most bytes the live lines of one process take, and the segments of one view past the first
    /// [`MIN_CACHED_PAGES`].
    pub(crate) max_bytes: usize,
    procs: HashMap<String, VecDeque<Held>>,
    /// The number from which the live lines are complete. `None` before the first read.
    live_from: Option<u64>,
    /// Per process, the first number its live buffer is complete from after the cap evicted.
    evicted: HashMap<String, u64>,
    /// The highest number applied.
    last_number: u64,
    /// How many rows the daemon holds below the tail's start marker. Exact at the first read,
    /// after a gap, and after a page read that ends at the marker. Retention can leave it high
    /// in between.
    tail_rows_before: usize,
    /// Per process, how many of its rows the daemon holds below its live start, when known.
    base: HashMap<String, usize>,
    segments: HashMap<String, Vec<Segment>>,
    cleared: HashMap<String, Cleared>,
    pending: HashMap<PageKey, Option<u64>>,
    failed: HashMap<PageKey, Failed>,
    /// Views whose counts a page read set right since follow last held them.
    calibrated: HashSet<String>,
}

impl NumberedLogs {
    pub(crate) fn new(max_lines: usize) -> Self {
        Self {
            max_lines,
            max_bytes: MAX_BYTES,
            procs: HashMap::new(),
            live_from: None,
            evicted: HashMap::new(),
            last_number: 0,
            tail_rows_before: 0,
            base: HashMap::new(),
            segments: HashMap::new(),
            cleared: HashMap::new(),
            pending: HashMap::new(),
            failed: HashMap::new(),
            calibrated: HashSet::new(),
        }
    }

    /// Drop everything. The daemon's numbering started over, so no number held matches a line.
    pub(crate) fn reset(&mut self) {
        *self = Self::new(self.max_lines);
    }

    /// The highest number the model holds.
    pub(crate) fn last_number(&self) -> u64 {
        self.last_number
    }

    // === Reads from the daemon ===

    /// Apply a follow reply: the newest lines after the last number held, and how many new lines
    /// the reply left out.
    pub(crate) fn apply_follow(&mut self, lines: Vec<Incoming>, skipped: usize) {
        let Some(first) = lines.first().map(|l| l.number) else {
            if self.live_from.is_none() {
                self.live_from = Some(0);
                self.tail_rows_before = skipped;
            }
            return;
        };

        match self.live_from {
            None => {
                self.live_from = Some(first);
                self.tail_rows_before = skipped;
            }
            Some(_) if skipped > 0 => self.restart_tail(first, skipped),
            Some(_) => {}
        }

        for line in lines {
            if line.number <= self.last_number {
                continue;
            }
            self.last_number = line.number;
            self.procs.entry(line.process).or_default().push_back(Held {
                number: line.number,
                log: line.log,
            });
        }

        self.evict();
    }

    /// Start the all-process tail again at `first`, after a burst left `skipped` lines out.
    ///
    /// The lines held move into segments of their processes, so a following pane of a quiet
    /// process keeps them.
    fn restart_tail(&mut self, first: u64, skipped: usize) {
        let rows_through = self.tail_rows_before + self.live_len(ALL);
        let hi = self.last_number.saturating_add(1);

        let names: Vec<String> = self.procs.keys().cloned().collect();
        for name in names {
            let lo = self.process_start(&name).unwrap_or(0);
            let Some(buffer) = self.procs.get_mut(&name) else {
                continue;
            };
            if buffer.is_empty() {
                continue;
            }
            let lines: Vec<SegLine> = buffer
                .drain(..)
                .map(|held| SegLine {
                    number: held.number,
                    process: name.clone(),
                    log: held.log,
                })
                .collect();
            let rows_before = self.base.get(&name).copied();
            self.push_segment(
                &name,
                Segment {
                    lo,
                    hi,
                    rows_before,
                    lines,
                },
            );
        }

        self.base.clear();
        self.calibrated.clear();
        self.live_from = Some(first);
        self.tail_rows_before = rows_through + skipped;
    }

    /// Drop each process's oldest lines past the caps on lines and bytes, and move the start marker
    /// past them.
    fn evict(&mut self) {
        let size = |lines: &VecDeque<Held>| lines.iter().map(|h| h.log.size()).sum::<usize>();
        let fits = |b: &VecDeque<Held>| b.len() <= self.max_lines && size(b) <= self.max_bytes;
        if self.procs.values().all(fits) {
            return;
        }

        let before = self.live_len(ALL);
        let max_lines = self.max_lines;
        let max_bytes = self.max_bytes;
        for (name, buffer) in self.procs.iter_mut() {
            let mut popped = 0;
            let mut newest_popped = None;
            let mut bytes = size(buffer);
            while buffer.len() > max_lines || bytes > max_bytes {
                let Some(held) = buffer.pop_front() else {
                    break;
                };
                bytes -= held.log.size();
                newest_popped = Some(held.number);
                popped += 1;
            }
            if let Some(number) = newest_popped {
                let mark = number.saturating_add(1);
                let entry = self.evicted.entry(name.clone()).or_insert(0);
                *entry = (*entry).max(mark);
                if let Some(base) = self.base.get_mut(name) {
                    *base += popped;
                }
            }
        }
        let after = self.live_len(ALL);
        self.tail_rows_before += before.saturating_sub(after);
    }

    /// Apply a page reply.
    pub(crate) fn apply_page(&mut self, key: &PageKey, lines: Vec<Incoming>, rows_before: usize) {
        self.pending.remove(key);
        self.failed.remove(key);
        if self.live_from.is_none() {
            return;
        }

        let count = lines.len();
        let (lo, hi) = coverage(key, &lines);
        let segment = Segment {
            lo,
            hi,
            rows_before: Some(rows_before),
            lines: lines
                .into_iter()
                .map(|l| SegLine {
                    number: l.number,
                    process: l.process,
                    log: l.log,
                })
                .collect(),
        };

        // A page that ends at the live start, with nothing between, counts every row below it.
        let reaches_before = key.after.is_none() || count < key.limit;
        if reaches_before && key.before.is_some() && key.before == self.live_start(&key.name) {
            let rows = rows_before + count;
            let believed = self.rows_below_live(&key.name);
            if key.name == ALL {
                self.tail_rows_before = rows;
            } else {
                self.base.insert(key.name.clone(), rows);
            }
            self.calibrated.insert(key.name.clone());

            // Retention removes the oldest rows, so each cached page held its rows-before
            // count as of its own read. The difference between what the model believed and what
            // the daemon says now is what retention removed since, and every older page lost
            // the same rows from before it.
            if let Some(believed) = believed {
                let removed = believed as i64 - rows as i64;
                if removed != 0 {
                    self.shift_segments(&key.name, removed);
                }
            }
        }

        self.push_segment(&key.name, segment);
    }

    /// Lower the rows-before count of every cached page of a view by `removed`.
    fn shift_segments(&mut self, name: &str, removed: i64) {
        for segment in self.segments.get_mut(name).into_iter().flatten() {
            if let Some(rows) = segment.rows_before.as_mut() {
                *rows = (*rows as i64 - removed).max(0) as usize;
            }
        }
    }

    /// Record a failed page read.
    pub(crate) fn fail_page(&mut self, key: &PageKey, message: String, now: Instant) {
        let anchor = self.pending.remove(key).flatten();
        self.failed.insert(
            key.clone(),
            Failed {
                message,
                at: now,
                anchor,
            },
        );
    }

    /// Forget a read that was marked pending but never sent.
    pub(crate) fn unsent(&mut self, key: &PageKey) {
        self.pending.remove(key);
    }

    fn push_segment(&mut self, name: &str, segment: Segment) {
        let max_bytes = self.max_bytes;
        let segments = self.segments.entry(name.to_string()).or_default();
        segments.retain(|s| !(s.lo == segment.lo && s.hi == segment.hi));
        segments.push(segment);

        let mut bytes: usize = segments.iter().map(Segment::bytes).sum();
        while segments.len() > MAX_SEGMENTS
            || (segments.len() > MIN_CACHED_PAGES && bytes > max_bytes)
        {
            bytes -= segments.remove(0).bytes();
        }
    }

    // === Clearing ===

    /// Hide every line read so far from a view. Lines numbered above stay out of the cutoff.
    pub(crate) fn clear_view(&mut self, name: &str) {
        let rows = self.rows_total(name);
        self.cleared.insert(
            name.to_string(),
            Cleared {
                cutoff: self.last_number,
                rows,
            },
        );
        self.segments.remove(name);
    }

    /// Drop everything held for one process. Its view starts empty.
    pub(crate) fn clear_process(&mut self, name: &str) {
        self.procs.remove(name);
        self.segments.remove(name);
        self.cleared.remove(name);
        self.base.remove(name);
        self.evicted.remove(name);
        self.calibrated.remove(name);
        self.pending.retain(|k, _| k.name != name);
        self.failed.retain(|k, _| k.name != name);
    }

    // === Markers ===

    /// The first number the all-process tail holds.
    fn tail_start(&self) -> Option<u64> {
        let from = self.live_from?;
        Some(self.evicted.values().copied().fold(from, u64::max))
    }

    /// The first number one process's live buffer is complete from.
    fn process_start(&self, name: &str) -> Option<u64> {
        let from = self.live_from?;
        Some(from.max(self.evicted.get(name).copied().unwrap_or(0)))
    }

    fn live_start(&self, name: &str) -> Option<u64> {
        if name == ALL {
            self.tail_start()
        } else {
            self.process_start(name)
        }
    }

    /// The lowest number a view can show. Numbers start at 1, and a clear hides every number up
    /// to its cutoff.
    fn floor(&self, name: &str) -> u64 {
        self.cleared
            .get(name)
            .map_or(1, |c| c.cutoff.saturating_add(1).max(1))
    }

    /// How many rows the daemon holds below the live start, when the model knows.
    fn rows_below_live(&self, name: &str) -> Option<usize> {
        if name == ALL {
            self.live_from.map(|_| self.tail_rows_before)
        } else {
            self.base.get(name).copied()
        }
    }

    /// Whether the daemon holds no row below the live start.
    fn nothing_below_live(&self, name: &str) -> bool {
        self.rows_below_live(name) == Some(0)
    }

    // === Counts ===

    /// How many live lines a view holds.
    fn live_len(&self, name: &str) -> usize {
        let Some(start) = self.live_start(name) else {
            return 0;
        };
        if name == ALL {
            self.procs
                .values()
                .map(|b| b.len() - b.partition_point(|h| h.number < start))
                .sum()
        } else {
            self.procs
                .get(name)
                .map_or(0, |b| b.len() - b.partition_point(|h| h.number < start))
        }
    }

    /// The rows the daemon holds for a view, as best the model knows, before any clear.
    fn rows_total(&self, name: &str) -> usize {
        self.rows_below_live(name).unwrap_or(0) + self.live_len(name)
    }

    /// The number of rows a view has.
    pub(crate) fn total(&self, name: &str, filter: Option<&Regex>) -> usize {
        if filter.is_some() {
            let regions = self.regions(name, true);
            return regions
                .iter()
                .map(|r| self.items(name, r).filter(|i| i.matches(filter)).count())
                .sum();
        }
        let rows = self.cleared.get(name).map_or(0, |c| c.rows);
        self.rows_total(name).saturating_sub(rows)
    }

    // === Regions ===

    /// The ranges of a view, in number order, from the clear cutoff to the end. Every range is
    /// live, a segment, or unknown. A live range wins over a segment that overlaps it.
    ///
    /// With `live_only`, only the live range stays. A filter looks at live lines alone.
    fn regions(&self, name: &str, live_only: bool) -> Vec<Region> {
        let floor = self.floor(name);
        let live = self.live_start(name).map(|start| {
            if self.nothing_below_live(name) {
                floor
            } else {
                start.max(floor)
            }
        });

        let mut pieces: Vec<(u64, u64, Kind)> = Vec::new();
        if let Some(lo) = live {
            pieces.push((lo, UNBOUNDED, Kind::Live));
        }
        if !live_only {
            for (index, segment) in self.segments.get(name).into_iter().flatten().enumerate() {
                let lo = segment.lo.max(floor);
                let hi = live.map_or(segment.hi, |l| segment.hi.min(l));
                if lo < hi {
                    pieces.push((lo, hi, Kind::Segment(index)));
                }
            }
        }
        pieces.sort_by_key(|p| p.0);

        let mut regions = Vec::new();
        let mut cursor = floor;
        for (lo, hi, kind) in pieces {
            let lo = lo.max(cursor);
            if lo >= hi {
                continue;
            }
            if !live_only && lo > cursor {
                regions.push(Region {
                    lo: cursor,
                    hi: lo,
                    kind: Kind::Unknown,
                });
            }
            regions.push(Region { lo, hi, kind });
            cursor = hi;
            if hi == UNBOUNDED {
                break;
            }
        }
        if !live_only && cursor < UNBOUNDED {
            regions.push(Region {
                lo: cursor,
                hi: UNBOUNDED,
                kind: Kind::Unknown,
            });
        }
        regions
    }

    /// The lines of a region, in number order from either end.
    fn items<'a>(
        &'a self,
        name: &str,
        region: &Region,
    ) -> Box<dyn DoubleEndedIterator<Item = Item<'a>> + 'a> {
        match region.kind {
            Kind::Unknown => Box::new(std::iter::empty()),
            Kind::Live if name == ALL => Box::new(Merge::new(&self.procs, region.lo, region.hi)),
            Kind::Live => match self.procs.get_key_value(name) {
                Some((process, lines)) => {
                    let front = lines.partition_point(|h| h.number < region.lo);
                    let back = lines.partition_point(|h| h.number < region.hi).max(front);
                    Box::new(lines.range(front..back).map(move |h| Item {
                        number: h.number,
                        process,
                        log: &h.log,
                    }))
                }
                None => Box::new(std::iter::empty()),
            },
            Kind::Segment(index) => {
                let Some(segment) = self.segments.get(name).and_then(|s| s.get(index)) else {
                    return Box::new(std::iter::empty());
                };
                let front = segment.lines.partition_point(|l| l.number < region.lo);
                let back = segment
                    .lines
                    .partition_point(|l| l.number < region.hi)
                    .max(front);
                Box::new(segment.lines[front..back].iter().map(|l| Item {
                    number: l.number,
                    process: &l.process,
                    log: &l.log,
                }))
            }
        }
    }

    /// How many lines a region holds.
    fn count_in(&self, name: &str, region: &Region) -> usize {
        match region.kind {
            Kind::Unknown => 0,
            Kind::Live if name == ALL => self
                .procs
                .values()
                .map(|b| {
                    let front = b.partition_point(|h| h.number < region.lo);
                    b.partition_point(|h| h.number < region.hi)
                        .saturating_sub(front)
                })
                .sum(),
            Kind::Live => self.procs.get(name).map_or(0, |b| {
                let front = b.partition_point(|h| h.number < region.lo);
                b.partition_point(|h| h.number < region.hi)
                    .saturating_sub(front)
            }),
            Kind::Segment(index) => {
                self.segments
                    .get(name)
                    .and_then(|s| s.get(index))
                    .map_or(0, |s| {
                        let front = s.lines.partition_point(|l| l.number < region.lo);
                        s.lines
                            .partition_point(|l| l.number < region.hi)
                            .saturating_sub(front)
                    })
            }
        }
    }

    /// Every known line, newest first, passing over unknown ranges.
    fn known_rev<'a>(
        &'a self,
        name: &'a str,
        regions: &'a [Region],
        filter: Option<&'a Regex>,
    ) -> impl Iterator<Item = Item<'a>> + 'a {
        regions
            .iter()
            .rev()
            .filter(|r| r.kind != Kind::Unknown)
            .flat_map(move |r| self.items(name, r).rev())
            .filter(move |i| i.matches(filter))
    }

    /// The number of the first line a following view shows, with `visible` rows.
    fn bottom_top(
        &self,
        name: &str,
        regions: &[Region],
        visible: usize,
        filter: Option<&Regex>,
    ) -> u64 {
        self.known_rev(name, regions, filter)
            .take(visible.max(1))
            .last()
            .map_or_else(|| self.floor(name), |item| item.number)
    }

    // === Search ===

    /// Look through the lines numbered in `span` for the first one in `direction` that matches
    /// `pattern`. It stops at the first unknown range.
    pub(crate) fn scan(
        &self,
        name: &str,
        span: Span,
        direction: Direction,
        pattern: &Regex,
        filter: Option<&Regex>,
    ) -> Scan {
        if self.live_from.is_none() {
            return Scan::End;
        }

        let mut regions = self.regions(name, filter.is_some());
        if direction == Direction::Up {
            regions.reverse();
        }

        for region in regions {
            let region = Region {
                lo: region.lo.max(span.lo),
                hi: region.hi.min(span.hi),
                ..region
            };
            if region.lo >= region.hi {
                continue;
            }
            if region.kind == Kind::Unknown {
                let key = match direction {
                    Direction::Down => forward_key(name, region.lo, region.hi),
                    Direction::Up => backward_key(name, region.hi),
                };
                return Scan::ReadPage {
                    key: PageKey {
                        limit: SEARCH_PAGE_SIZE,
                        ..key
                    },
                };
            }

            let mut matches = self
                .items(name, &region)
                .filter(|item| item.matches(filter) && item.matches(Some(pattern)));
            let found = match direction {
                Direction::Down => matches.next(),
                Direction::Up => matches.next_back(),
            };
            if let Some(item) = found {
                return Scan::Match(item.number);
            }
        }

        Scan::End
    }

    // === Views ===

    /// The rows of a view. With no anchor the view follows: it shows the newest lines. With an
    /// anchor it starts at the first line numbered at or above it.
    pub(crate) fn view(
        &self,
        name: &str,
        anchor: Option<u64>,
        visible: usize,
        filter: Option<&Regex>,
    ) -> NumberedView {
        let total = self.total(name, filter);
        if visible == 0 || self.live_from.is_none() {
            return NumberedView {
                entries: Vec::new(),
                first_position: 0,
                total,
            };
        }

        let regions = self.regions(name, filter.is_some());
        let bottom = self.bottom_top(name, &regions, visible, filter);
        let top = anchor.map_or(bottom, |a| a.min(bottom));

        let (entries, numbers) = match anchor {
            None => self.window_from_end(name, &regions, visible, filter),
            Some(_) => self.window_from(name, &regions, top, visible, filter),
        };

        // The first row is the first line less the rows missing above it.
        let first_position = match numbers.iter().position(Option::is_some) {
            Some(row) => {
                let number = numbers[row].unwrap_or(0);
                self.position_of(name, &regions, number, filter, total)
                    .saturating_sub(row)
            }
            None => self.fallback_position(name, &regions, top, total),
        };

        // A count that has drifted can put the first row past the rows there are. The title
        // then still reads as a range inside the total.
        let first_position = first_position.min(total.saturating_sub(entries.len()));
        NumberedView {
            entries,
            first_position,
            total,
        }
    }

    /// The newest `visible` lines. An unfetched range below everything known shows as missing
    /// rows, and a hole between known ranges is passed over.
    fn window_from_end(
        &self,
        name: &str,
        regions: &[Region],
        visible: usize,
        filter: Option<&Regex>,
    ) -> (Vec<Option<PagedLogEntry>>, Vec<Option<u64>>) {
        let mut entries: Vec<Option<PagedLogEntry>> = Vec::with_capacity(visible);
        let mut numbers: Vec<Option<u64>> = Vec::with_capacity(visible);
        for item in self.known_rev(name, regions, filter).take(visible) {
            entries.push(Some(item.entry()));
            numbers.push(Some(item.number));
        }
        if entries.len() < visible
            && filter.is_none()
            && regions.first().is_some_and(|r| r.kind == Kind::Unknown)
        {
            while entries.len() < visible {
                entries.push(None);
                numbers.push(None);
            }
        }
        entries.reverse();
        numbers.reverse();
        (entries, numbers)
    }

    /// `visible` rows from the first line at or above `from`. A range not fetched yet shows as
    /// missing rows to the end of the window.
    fn window_from(
        &self,
        name: &str,
        regions: &[Region],
        from: u64,
        visible: usize,
        filter: Option<&Regex>,
    ) -> (Vec<Option<PagedLogEntry>>, Vec<Option<u64>>) {
        let mut entries: Vec<Option<PagedLogEntry>> = Vec::with_capacity(visible);
        let mut numbers: Vec<Option<u64>> = Vec::with_capacity(visible);
        for region in regions.iter().filter(|r| r.hi > from) {
            if entries.len() >= visible {
                break;
            }
            if region.kind == Kind::Unknown {
                while entries.len() < visible {
                    entries.push(None);
                    numbers.push(None);
                }
                break;
            }
            for item in self
                .items(name, region)
                .filter(|i| i.number >= from && i.matches(filter))
            {
                entries.push(Some(item.entry()));
                numbers.push(Some(item.number));
                if entries.len() >= visible {
                    break;
                }
            }
        }
        (entries, numbers)
    }

    /// Where a line sits among the view's rows, counting from zero.
    fn position_of(
        &self,
        name: &str,
        regions: &[Region],
        number: u64,
        filter: Option<&Regex>,
        total: usize,
    ) -> usize {
        if filter.is_some() {
            return regions
                .iter()
                .flat_map(|r| self.items(name, r))
                .filter(|i| i.matches(filter) && i.number < number)
                .count();
        }

        let cleared = self.cleared.get(name).map_or(0, |c| c.rows);
        let exact = regions
            .iter()
            .find(|r| r.lo <= number && number < r.hi)
            .and_then(|region| match region.kind {
                Kind::Unknown => None,
                Kind::Live => self.rows_below_live(name).map(|rows| {
                    let start = self.live_start(name).unwrap_or(0);
                    rows + self.count_in(
                        name,
                        &Region {
                            lo: start,
                            hi: number,
                            kind: Kind::Live,
                        },
                    )
                }),
                Kind::Segment(index) => {
                    let segment = self.segments.get(name)?.get(index)?;
                    let idx = segment.lines.partition_point(|l| l.number < number);
                    segment.rows_before.map(|rows| rows + idx)
                }
            });
        match exact {
            Some(position) => position.saturating_sub(cleared),
            None => self.fallback_position(name, regions, number, total),
        }
    }

    /// A position from the end, for a line whose rows-before count is not known. It counts the
    /// known lines from `number` on, and subtracts them from the total.
    fn fallback_position(
        &self,
        name: &str,
        regions: &[Region],
        number: u64,
        total: usize,
    ) -> usize {
        total.saturating_sub(self.known_from(name, regions, number))
    }

    /// Move a view's top line by `delta` lines, never into a range not fetched yet. The result
    /// is never below the first known line or past the line that starts the newest window.
    pub(crate) fn step(
        &self,
        name: &str,
        from: Option<u64>,
        delta: isize,
        visible: usize,
        filter: Option<&Regex>,
    ) -> u64 {
        let regions = self.regions(name, filter.is_some());
        let bottom = self.bottom_top(name, &regions, visible, filter);
        let top = from.map_or(bottom, |f| f.min(bottom));
        let steps = delta.unsigned_abs();
        if steps == 0 {
            return top;
        }

        if delta > 0 {
            let mut reached = None;
            'regions: for region in regions.iter().filter(|r| r.hi > top) {
                if region.kind == Kind::Unknown {
                    break;
                }
                for item in self
                    .items(name, region)
                    .filter(|i| i.number >= top && i.matches(filter))
                {
                    let index = reached.map_or(0, |(i, _)| i + 1);
                    reached = Some((index, item.number));
                    if index == steps {
                        break 'regions;
                    }
                }
            }
            reached.map_or(top, |(_, number)| number).min(bottom)
        } else {
            let mut reached = None;
            'regions: for region in regions.iter().rev().filter(|r| r.lo < top) {
                if region.kind == Kind::Unknown {
                    break;
                }
                for item in self
                    .items(name, region)
                    .rev()
                    .filter(|i| i.number < top && i.matches(filter))
                {
                    let index = reached.map_or(1, |(i, _)| i + 1);
                    reached = Some((index, item.number));
                    if index == steps {
                        break 'regions;
                    }
                }
            }
            reached.map_or(top, |(_, number)| number)
        }
    }

    /// The anchor of the newest window of `visible` rows.
    pub(crate) fn bottom_anchor(&self, name: &str, visible: usize, filter: Option<&Regex>) -> u64 {
        let regions = self.regions(name, filter.is_some());
        self.bottom_top(name, &regions, visible, filter)
    }

    // === Fetching ===

    /// The page reads a view needs, marked as pending.
    ///
    /// A following view needs only what fills its window. A scrolled view needs a page of lines
    /// beyond each end of its window. A view whose counts no page read has set right needs one
    /// read that ends at its live start. A read that failed is tried again once the view moves,
    /// or after a wait.
    pub(crate) fn plan_fetches(
        &mut self,
        name: &str,
        anchor: Option<u64>,
        visible: usize,
        filtered: bool,
        now: Instant,
    ) -> Vec<PageKey> {
        let mut wanted: Vec<PageKey> = Vec::new();
        let following = anchor.is_none();
        if following {
            self.calibrated.remove(name);
        }

        if !filtered && visible > 0 && self.live_from.is_some() {
            let regions = self.regions(name, false);
            let bottom = self.bottom_top(name, &regions, visible, None);
            let top = anchor.map_or(bottom, |a| a.min(bottom));

            if !following {
                let want = visible + PAGE_SIZE;
                let mut have = 0;
                for region in regions.iter().filter(|r| r.hi > top) {
                    if region.kind == Kind::Unknown {
                        wanted.push(forward_key(name, region.lo.max(top), region.hi));
                        break;
                    }
                    let from = Region {
                        lo: region.lo.max(top),
                        ..*region
                    };
                    have += self.count_in(name, &from);
                    if have >= want {
                        break;
                    }
                }
            }

            let shown = self.known_from(name, &regions, top);
            let want = if following {
                if self.nothing_below_live(name) {
                    0
                } else {
                    visible.saturating_sub(shown)
                }
            } else {
                PAGE_SIZE
            };
            if want > 0 {
                let mut have = 0;
                for region in regions.iter().rev().filter(|r| r.lo < top) {
                    if region.kind == Kind::Unknown {
                        wanted.push(backward_key(name, region.hi.min(top)));
                        break;
                    }
                    let below = Region {
                        hi: region.hi.min(top),
                        ..*region
                    };
                    have += self.count_in(name, &below);
                    if have >= want {
                        break;
                    }
                }
            }

            if let Some(start) = self.live_start(name) {
                let uncalibrated = if name == ALL {
                    !following && !self.calibrated.contains(name)
                } else {
                    !self.base.contains_key(name) || (!following && !self.calibrated.contains(name))
                };
                if uncalibrated {
                    // Numbers start at 1, so nothing sits below the first one.
                    if start <= 1 {
                        if name == ALL {
                            self.tail_rows_before = 0;
                        } else {
                            self.base.insert(name.to_string(), 0);
                        }
                        self.calibrated.insert(name.to_string());
                    } else {
                        wanted.push(backward_key(name, start));
                    }
                }
            }
        }

        let mut seen = HashSet::new();
        wanted.retain(|k| seen.insert(k.clone()));
        // Only this view's failures. Another view's planning keeps its own.
        self.failed
            .retain(|k, _| k.name != name || wanted.contains(k));

        let mut send = Vec::new();
        for key in wanted {
            if self.pending.contains_key(&key) {
                continue;
            }
            if let Some(failed) = self.failed.get(&key) {
                if now.saturating_duration_since(failed.at) < RETRY_AFTER && failed.anchor == anchor
                {
                    continue;
                }
            }
            self.pending.insert(key.clone(), anchor);
            send.push(key);
        }
        send
    }

    /// How many known lines sit at or above `number`.
    fn known_from(&self, name: &str, regions: &[Region], number: u64) -> usize {
        regions
            .iter()
            .filter(|r| r.hi > number)
            .map(|r| {
                self.count_in(
                    name,
                    &Region {
                        lo: r.lo.max(number),
                        ..*r
                    },
                )
            })
            .sum()
    }

    /// Whether a page read for a view is in flight.
    pub(crate) fn has_pending(&self, name: &str) -> bool {
        self.pending.keys().any(|k| k.name == name)
    }

    /// The message of a page read that failed for a view and is still wanted.
    pub(crate) fn page_error(&self, name: &str) -> Option<&str> {
        self.failed
            .iter()
            .find(|(k, _)| k.name == name)
            .map(|(_, f)| f.message.as_str())
    }

    #[cfg(test)]
    pub(crate) fn tail_rows_before(&self) -> usize {
        self.tail_rows_before
    }

    #[cfg(test)]
    pub(crate) fn set_tail_rows_before(&mut self, rows: usize) {
        self.tail_rows_before = rows;
    }
}

/// The range of numbers a page read's reply covers completely.
pub(crate) fn coverage(key: &PageKey, lines: &[Incoming]) -> (u64, u64) {
    let full = lines.len() >= key.limit;
    if key.after.is_none() && key.before.is_some() {
        let hi = key.before.unwrap_or(UNBOUNDED);
        let lo = if full {
            lines.first().map_or(0, |l| l.number)
        } else {
            0
        };
        (lo, hi)
    } else {
        let lo = key.after.map_or(0, |a| a.saturating_add(1));
        let hi = if full {
            lines
                .last()
                .map_or(UNBOUNDED, |l| l.number.saturating_add(1))
        } else {
            key.before.unwrap_or(UNBOUNDED)
        };
        (lo, hi)
    }
}

/// A read of the lines nearest after `lo`, up to the unknown range's end.
fn forward_key(name: &str, lo: u64, hi: u64) -> PageKey {
    PageKey {
        name: name.to_string(),
        after: Some(lo.saturating_sub(1)),
        before: (hi != UNBOUNDED).then_some(hi),
        limit: PAGE_SIZE,
    }
}

/// A read of the lines nearest below `before`.
fn backward_key(name: &str, before: u64) -> PageKey {
    PageKey {
        name: name.to_string(),
        after: None,
        before: Some(before),
        limit: PAGE_SIZE,
    }
}

#[cfg(test)]
mod tests;
