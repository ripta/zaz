//! Jumping from one search match to the next.
//!
//! A jump looks through the lines of the focused log in order, from the match it is on, and starts
//! over at the other end. Lines that the TUI does not hold are read from the daemon on the way. The
//! event loop goes on meanwhile, so a jump is a job that each poll moves along.

use crate::app::App;
use crate::daemon::{NumberedLogLine, PageKey};
use crate::TuiStyle;

/// The way a jump goes through the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    /// To newer lines.
    Down,
    /// To older lines.
    Up,
}

/// A range of lines, from `lo` up to but without `hi`. A line is known by its number, or by its
/// offset against a daemon that cannot read by number. A view's anchor counts the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Span {
    pub(crate) lo: u64,
    pub(crate) hi: u64,
}

/// What a look through a span of the lines held came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Scan {
    Match(u64),
    /// No line of the span matches.
    End,
    /// The lines that come next are not held, and `key` reads the first of them.
    ReadPage {
        key: PageKey,
    },
    /// As `ReadPage`, by offset. `rest` is what is left to look through.
    ReadOffsets {
        offset: usize,
        limit: usize,
        rest: Span,
    },
    /// The lines that come next were already asked for.
    Wait {
        rest: Span,
    },
}

/// A log view: the all-process one, or a pane.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    name: String,
    pane: Option<usize>,
}

/// The match a view was last moved to.
#[derive(Debug, Clone)]
struct Hit {
    target: Target,
    at: u64,
    /// Where the jump left the view. A view that is somewhere else has been scrolled since.
    anchor: u64,
}

/// A jump that has not found its match yet.
#[derive(Debug, Clone)]
struct Job {
    target: Target,
    /// Where the view was when the jump began.
    anchor: Option<u64>,
    direction: Direction,
    span: Span,
    /// The rest of the log, to look through once `span` holds no match.
    then: Option<Span>,
    /// The page read the jump waits for.
    waiting: Option<PageKey>,
}

/// Where the search of an app stands.
#[derive(Debug, Default)]
pub(crate) struct SearchJump {
    hit: Option<Hit>,
    job: Option<Job>,
}

impl App {
    /// Search for `pattern`, and jump to the first match from the top of the focused log down.
    pub(crate) fn begin_search(&mut self, pattern: &str) -> Result<(), regex::Error> {
        self.logs.start_search(pattern)?;
        self.search_jump = SearchJump::default();
        self.jump_to_match(Direction::Down);

        Ok(())
    }

    /// Forget the search, and stop a jump that is still looking.
    pub(crate) fn end_search(&mut self) {
        self.logs.clear_search();
        self.search_jump = SearchJump::default();
    }

    /// Stop a jump that is still looking. The search stays.
    pub(crate) fn stop_jump(&mut self) {
        if self.search_jump.job.take().is_some() {
            self.clear_status();
        }
    }

    /// Move the focused log to the nearest match in `direction`, past the match it is on.
    pub(crate) fn jump_to_match(&mut self, direction: Direction) {
        self.stop_jump();
        if !self.logs.has_search() {
            return;
        }
        let Some(target) = self.focused_log() else {
            return;
        };

        let anchor = self.anchor_of(&target);
        let bottom = self.logs.log_bottom(&target.name, self.height_of(&target));
        let top = anchor.map_or(bottom, |anchor| anchor.min(bottom));
        let current = self
            .search_jump
            .hit
            .as_ref()
            .filter(|hit| hit.target == target && Some(hit.anchor) == anchor)
            .map(|hit| hit.at);

        let split = match direction {
            Direction::Down => current.map_or(top, |at| at.saturating_add(1)),
            Direction::Up => current.unwrap_or(top),
        };
        let above = Span { lo: 0, hi: split };
        let below = Span {
            lo: split,
            hi: u64::MAX,
        };
        let (span, then) = match direction {
            Direction::Down => (below, above),
            Direction::Up => (above, below),
        };

        self.search_jump.job = Some(Job {
            target,
            anchor,
            direction,
            span,
            then: Some(then),
            waiting: None,
        });
        self.continue_jump();
    }

    /// Look on for the match of a jump, until it is found or lines have to be read first. A view
    /// that was scrolled or left since is not moved any more.
    pub(crate) fn continue_jump(&mut self) {
        while let Some(mut job) = self.search_jump.job.take() {
            if !self.shows_start_of(&job) {
                self.clear_status();
                return;
            }
            if job.waiting.is_some() {
                self.search_jump.job = Some(job);
                return;
            }

            let sent = match self.logs.scan(&job.target.name, job.span, job.direction) {
                Scan::Match(at) => {
                    self.show_match(job.target, at);
                    return;
                }
                Scan::End => {
                    let Some(then) = job.then.take() else {
                        self.report_no_match();
                        return;
                    };
                    job.span = then;
                    self.search_jump.job = Some(job);
                    continue;
                }
                Scan::ReadPage { key } => {
                    job.waiting = Some(key.clone());
                    self.send_page_read(key)
                }
                Scan::ReadOffsets {
                    offset,
                    limit,
                    rest,
                } => {
                    job.span = rest;
                    self.logs.mark_offset_page(&job.target.name, offset);
                    self.send_offset_page_read(&job.target.name, offset, limit)
                }
                Scan::Wait { rest } => {
                    job.span = rest;
                    true
                }
            };

            if sent {
                self.set_status("Searching the log. Esc stops the search.");
                self.search_jump.job = Some(job);
            } else {
                self.set_error("Search stopped: not connected to the daemon");
            }
            return;
        }
    }

    /// Take the lines of a page read that a jump waits for. Gives them back when none does.
    ///
    /// The lines are looked through and dropped. Holding them would push out the pages of the view
    /// that shows while the jump goes on.
    pub(crate) fn take_search_page(
        &mut self,
        key: &PageKey,
        lines: Vec<NumberedLogLine>,
    ) -> Option<Vec<NumberedLogLine>> {
        let Some(job) = self
            .search_jump
            .job
            .as_mut()
            .filter(|job| job.waiting.as_ref() == Some(key))
        else {
            return Some(lines);
        };

        job.waiting = None;
        let (found, rest) = self.logs.scan_page(key, lines, job.span, job.direction);
        job.span = rest;

        // The page is not held, so looking on would pass over its match.
        if let Some(at) = found {
            let job = self.search_jump.job.take();
            match job.filter(|job| self.shows_start_of(job)) {
                Some(job) => self.show_match(job.target, at),
                None => self.clear_status(),
            }
        }

        None
    }

    /// End a jump whose page read failed.
    pub(crate) fn fail_search_page(&mut self, key: &PageKey, message: &str) -> bool {
        let waits = |job: &Job| job.waiting.as_ref() == Some(key);
        if !self.search_jump.job.as_ref().is_some_and(waits) {
            return false;
        }

        self.search_jump.job = None;
        self.set_error(format!("Search stopped: {message}"));

        true
    }

    /// End a jump through the log `name` when an offset page of it failed.
    pub(crate) fn fail_search_offsets(&mut self, name: &str, message: &str) {
        if self
            .search_jump
            .job
            .as_ref()
            .is_some_and(|job| job.target.name == name)
        {
            self.search_jump.job = None;
            self.set_error(format!("Search stopped: {message}"));
        }
    }

    /// Forget where the search stands, once line numbers mean other lines.
    pub(crate) fn reset_jump(&mut self) {
        self.stop_jump();
        self.search_jump.hit = None;
    }

    fn show_match(&mut self, target: Target, at: u64) {
        let bottom = self.logs.log_bottom(&target.name, self.height_of(&target));
        let anchor = at.min(bottom);

        match target.pane {
            None => {
                self.log_anchor = anchor;
                self.logs.disable_follow();
            }
            Some(pane) => {
                self.pane_anchor.insert(pane, anchor);
                self.pane_follow.insert(pane, false);
            }
        }

        // The view cannot scroll past its end, so a jump between two of the last lines moves
        // nothing. The position tells them apart.
        let view = self.logs.log_view(&target.name, Some(at), 1);
        match view.entries.first() {
            Some(Some(_)) => self.set_status(format!(
                "Match on line {} of {}",
                view.first_position + 1,
                view.total
            )),
            _ => self.clear_status(),
        }

        self.search_jump.hit = Some(Hit { target, at, anchor });
    }

    fn report_no_match(&mut self) {
        let within = if self.logs.has_filter() {
            " in the filtered lines"
        } else {
            ""
        };
        self.set_status(format!("No match{within}"));
    }

    /// The log that the keys act on.
    fn focused_log(&self) -> Option<Target> {
        match self.style {
            TuiStyle::Full => Some(Target {
                name: "*".to_string(),
                pane: None,
            }),
            TuiStyle::MultiPane => {
                let name = self.pane_names().into_iter().nth(self.selected_pane)?;
                Some(Target {
                    name,
                    pane: Some(self.selected_pane),
                })
            }
        }
    }

    /// Whether the focused log is still where a jump began.
    fn shows_start_of(&self, job: &Job) -> bool {
        self.focused_log().as_ref() == Some(&job.target)
            && self.anchor_of(&job.target) == job.anchor
    }

    fn anchor_of(&self, target: &Target) -> Option<u64> {
        match target.pane {
            None => self.full_anchor(),
            Some(pane) => self.pane_view_anchor(pane),
        }
    }

    fn height_of(&self, target: &Target) -> usize {
        match target.pane {
            None => self.log_visible_height,
            Some(pane) => self.pane_height(pane),
        }
    }
}
