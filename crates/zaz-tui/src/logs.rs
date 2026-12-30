//! Log buffer system for the TUI.
//!
//! Provides per-process log storage with filtering and search capabilities.

use chrono::{DateTime, Datelike, NaiveDateTime, TimeZone};
use regex::Regex;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::LazyLock;
use std::time::Instant;
use zaz_config::LogColorConfig;

use crate::ansi;
use crate::daemon::{LogLine, LogSource, NumberedLogLine, PageKey, ReadMode};
use crate::json::JsonFields;
use crate::numbered::{coverage, Incoming, NumberedLogs, NumberedView, RETRY_AFTER};
use crate::search::{Direction, Scan, Span};

/// Regex to match ANSI escape sequences that are NOT color/style codes.
/// Keeps: `\x1b[...m` (SGR color/style codes)
/// Strips: everything else that could corrupt TUI display.
static STRIP_ANSI_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        // CSI: ESC[ or 0x9B, with optional params/intermediates, final byte NOT 'm'
        // Parameter bytes: 0x30-0x3F, Intermediate bytes: 0x20-0x2F, Final: 0x40-0x7E (not m)
        r"\x1b\[[\x20-\x3f]*[\x40-\x6c\x6e-\x7e]",
        r"|\x9b[\x20-\x3f]*[\x40-\x6c\x6e-\x7e]",
        // Character set: ESC with ( ) * + - . / and designator
        r"|\x1b[()*.+\-./].",
        // nF sequences: ESC + SP ! " # $ % & followed by char (0x20-0x26)
        r"|\x1b[\x20-\x26].",
        // Fe escapes (ESC + 0x40-0x5F) - all except [ ] P X ^ _ (multi-char introducers)
        r"|\x1b[@A-OQ-WYZ\x5c]",
        // Fs escapes (ESC + 0x60-0x7E) - all lowercase except m (0x6D)
        r"|\x1b[\x60-\x6c\x6e-\x7e]",
        // Fp escapes (ESC + 0x30-0x3F) - private use, includes 7,8,=,>,etc
        r"|\x1b[\x30-\x3f]",
        // OSC: ESC] or 0x9D, terminated by BEL (0x07) or ST (ESC\ or 0x9C)
        r"|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)?",
        r"|\x9d[^\x07\x1b\x9c]*(?:\x07|\x1b\\|\x9c)?",
        // DCS, SOS, APC, PM: ESC P/X/_/^ or C1 equivalents, terminated by ST
        r"|\x1b[PX_^][^\x1b]*(?:\x1b\\)?",
        r"|[\x90\x98\x9e\x9f][^\x1b\x9c]*(?:\x1b\\|\x9c)?",
        // Other 8-bit C1 controls (0x80-0x9F)
        r"|[\x80-\x9a\x9c]",
        // C0 controls (except TAB 0x09, LF 0x0A, ESC 0x1B) and DEL
        r"|[\x00-\x08\x0b-\x0c\x0e-\x1a\x1c-\x1f\x7f]",
        // Unicode control characters that affect display
        // U+200B-U+200F: zero-width/formatting, U+2028-U+2029: line/para sep
        // U+202A-U+202E: bidi controls, U+2060-U+206F: word joiner etc, U+FEFF: BOM
        r"|[\u{200B}-\u{200F}\u{2028}-\u{2029}\u{202A}-\u{202E}\u{2060}-\u{206F}\u{FEFF}]",
    ))
    .unwrap()
});

/// Sanitize a log line by stripping terminal control sequences that would
/// corrupt the TUI display while preserving ANSI SGR color codes.
pub(crate) fn sanitize_log_content(content: &str) -> String {
    // Strip escape sequences and control characters
    let sanitized = STRIP_ANSI_REGEX.replace_all(content, "");
    // Also strip carriage returns (progress overwrites) and backspaces
    let sanitized = sanitized.replace(['\r', '\x08'], "");
    // Convert tabs to spaces to avoid terminal tab expansion misalignment
    // Use 4 spaces per tab as a reasonable default for code output
    sanitized.replace('\t', "    ")
}

/// Sanitize lines read by number into the model's form.
fn incoming(lines: Vec<NumberedLogLine>, json: Option<&JsonFields>) -> Vec<Incoming> {
    lines
        .into_iter()
        .map(|l| Incoming {
            number: l.number,
            log: StoredLog::new(&l.line, json),
            process: l.line.process,
        })
        .collect()
}

/// A stored log entry with source info.
#[derive(Debug, Clone)]
pub struct StoredLog {
    /// Timestamp in milliseconds since Unix epoch.
    pub timestamp: u64,
    /// The log content.
    pub content: String,
    /// Source of the log.
    pub source: LogSource,
    /// Whether the line goes on from an earlier one, as a piece of a long line that was split.
    pub continued: bool,
    /// Worked out once as the line is stored, since a filter reads every line on each draw.
    pub(crate) shown: Shown,
}

/// How the text on the screen differs from a line's content.
#[derive(Debug, Clone, Default)]
pub(crate) enum Shown {
    #[default]
    AsWritten,
    /// The content without what the screen hides, such as color codes.
    Uncolored(String),
    /// A JSON line, tidied. It is drawn in place of the content.
    Tidied(String),
}

impl StoredLog {
    /// Store a line as it came from the daemon. The daemon's own messages are not parsed, and
    /// their color codes are not read as colors. The rest of a split line is not parsed either,
    /// since JSON that starts in the middle of a line is no line of JSON.
    fn new(line: &LogLine, json: Option<&JsonFields>) -> Self {
        let content = sanitize_log_content(&line.content);
        let process = line.source != LogSource::Daemon;

        let tidied = json
            .filter(|_| process && !line.continued)
            .and_then(|fields| fields.tidy(&content));

        let shown = match tidied {
            Some(text) => Shown::Tidied(text),
            None if content.contains('\x1b') => {
                let text = if process {
                    ansi::strip_sgr(&content)
                } else {
                    Cow::Borrowed(content.as_str())
                };
                Shown::Uncolored(text.chars().filter(|c| !c.is_control()).collect())
            }
            None => Shown::AsWritten,
        };

        Self {
            timestamp: line.timestamp,
            content,
            source: line.source,
            continued: line.continued,
            shown,
        }
    }

    /// The estimated memory the line takes, in bytes.
    pub(crate) fn size(&self) -> usize {
        let shown = match &self.shown {
            Shown::AsWritten => 0,
            Shown::Uncolored(text) | Shown::Tidied(text) => text.len(),
        };

        std::mem::size_of::<Self>() + self.content.len() + shown
    }

    /// What stands before the line on the screen: its timestamp, or a mark at the same width for a
    /// line that goes on from an earlier one.
    pub(crate) fn time_column<Tz: TimeZone>(
        &self,
        reference_day: u64,
        full: bool,
        zone: &Tz,
    ) -> String {
        let timestamp = self.format_timestamp(reference_day, full, zone);
        if !self.continued {
            return timestamp;
        }

        let width = timestamp.chars().count();
        format!("{CONTINUED_MARK:>width$}")
    }

    /// The text of the line as it is on the screen, which search and filter match.
    pub(crate) fn shown_text(&self) -> &str {
        match &self.shown {
            Shown::AsWritten => &self.content,
            Shown::Uncolored(text) | Shown::Tidied(text) => text,
        }
    }

    /// The text to draw, with any color codes still in it.
    pub(crate) fn drawn_text(&self) -> &str {
        match &self.shown {
            Shown::Tidied(text) => text,
            Shown::AsWritten | Shown::Uncolored(_) => &self.content,
        }
    }

    /// Format the timestamp for display.
    ///
    /// - `reference_day`: The day number of the first log (for calculating +N days)
    /// - `full`: If true, show full date-time; if false, show compact time with day offset
    pub fn format_timestamp<Tz: TimeZone>(
        &self,
        reference_day: u64,
        full: bool,
        zone: &Tz,
    ) -> String {
        format_timestamp_ms(self.timestamp, reference_day, full, zone)
    }
}

/// The latest UTC millisecond count in year 9999. A later time never converts. A time at or
/// below it can still land in year 10000 in a zone east of UTC, and `local_time` rejects that
/// too, so every printed year has four digits.
const MAX_FORMATTABLE_MILLIS: u64 = 253_402_300_799_999;

/// Shown in place of a timestamp that cannot convert to a local time, at the same width.
const UNKNOWN_TIME: &str = "--:--:--";
const UNKNOWN_DATE_TIME: &str = "---------- --:--:--";

/// Format a timestamp in milliseconds for display, in `zone` at the offset in effect at that
/// instant.
///
/// - `timestamp_ms`: Unix timestamp in milliseconds
/// - `reference_day`: The day number of the first log (for calculating +N days)
/// - `full`: If true, show full date-time; if false, show compact time with day offset
pub fn format_timestamp_ms<Tz: TimeZone>(
    timestamp_ms: u64,
    reference_day: u64,
    full: bool,
    zone: &Tz,
) -> String {
    let Some(local) = local_time(timestamp_ms, zone) else {
        return if full {
            UNKNOWN_DATE_TIME
        } else {
            UNKNOWN_TIME
        }
        .to_string();
    };

    if full {
        return local.format("%Y-%m-%d %H:%M:%S").to_string();
    }

    let time = local.format("%H:%M:%S");
    let day_offset = local_day(&local).saturating_sub(reference_day);

    if day_offset == 0 {
        time.to_string()
    } else {
        format!("{time} +{day_offset}")
    }
}

/// Get the local day number for a timestamp in `zone` (for reference calculations).
///
/// A timestamp that cannot convert counts as day 0.
pub fn timestamp_to_day<Tz: TimeZone>(timestamp_ms: u64, zone: &Tz) -> u64 {
    local_time(timestamp_ms, zone)
        .map(|local| local_day(&local))
        .unwrap_or(0)
}

fn local_time<Tz: TimeZone>(timestamp_ms: u64, zone: &Tz) -> Option<NaiveDateTime> {
    if timestamp_ms > MAX_FORMATTABLE_MILLIS {
        return None;
    }

    let local = zone
        .timestamp_millis_opt(i64::try_from(timestamp_ms).ok()?)
        .single()?
        .naive_local();

    (local.year() <= 9999).then_some(local)
}

/// Days from 1970-01-01 to the local date, clamped at zero.
fn local_day(local: &NaiveDateTime) -> u64 {
    let days = (local.date() - DateTime::UNIX_EPOCH.date_naive()).num_days();

    u64::try_from(days).unwrap_or(0)
}

/// Shown in place of the timestamp of a line that goes on from an earlier one.
const CONTINUED_MARK: char = '\u{21b3}';

/// The most memory the lines held for one process take, in bytes. A line can hold 64 KiB, so the
/// line bound alone would let a process take hundreds of megabytes. Lines of usual length reach
/// the line bound long before.
pub(crate) const MAX_BYTES: usize = 32 << 20;

/// Default maximum lines per process.
pub(crate) const DEFAULT_MAX_LINES: usize = 10_000;

/// Lines per page for lazy loading.
pub const PAGE_SIZE: usize = 200;

/// Maximum number of cached pages per name.
const MAX_CACHED_PAGES: usize = 10;

/// How many cached pages stay per name, however much memory they take. A view shows at most a few
/// pages at once, and would fetch one it needs again and again if that page could not stay.
pub(crate) const MIN_CACHED_PAGES: usize = 4;

/// A log entry returned from paged access.
#[derive(Debug, Clone)]
pub struct PagedLogEntry {
    /// The log entry.
    pub log: StoredLog,
    /// Process name (relevant for combined "*" view).
    pub process: String,
}

/// A page of cached log lines fetched from the daemon.
#[derive(Debug, Clone)]
struct CachedPage {
    /// Lines in this page: (process_name, stored_log).
    lines: Vec<(String, StoredLog)>,
    /// When this page was fetched.
    #[allow(dead_code)]
    fetched_at: Instant,
}

/// LRU page cache for lazily-loaded historical logs.
#[derive(Debug)]
struct PageCache {
    /// Cached pages keyed by page number.
    pages: HashMap<usize, CachedPage>,
    /// LRU ordering (front = least recently inserted).
    lru_order: VecDeque<usize>,
    /// Maximum number of cached pages.
    max_pages: usize,
    /// Most bytes the pages take, past [`MIN_CACHED_PAGES`] of them.
    max_bytes: usize,
    /// Pages currently being fetched.
    pending: HashSet<usize>,
}

impl PageCache {
    fn new() -> Self {
        Self {
            pages: HashMap::new(),
            lru_order: VecDeque::new(),
            max_pages: MAX_CACHED_PAGES,
            max_bytes: MAX_BYTES,
            pending: HashSet::new(),
        }
    }

    /// Insert a page of data, evicting the oldest if at capacity.
    fn insert(&mut self, page_num: usize, lines: Vec<(String, StoredLog)>) {
        // Remove from LRU if already present
        self.lru_order.retain(|&p| p != page_num);

        // Add to back of LRU (most recently inserted)
        self.lru_order.push_back(page_num);

        self.pages.insert(
            page_num,
            CachedPage {
                lines,
                fetched_at: Instant::now(),
            },
        );

        self.pending.remove(&page_num);

        // Evict if over capacity
        while self.pages.len() > self.max_pages
            || (self.pages.len() > MIN_CACHED_PAGES && self.bytes() > self.max_bytes)
        {
            if let Some(evicted) = self.lru_order.pop_front() {
                self.pages.remove(&evicted);
            }
        }
    }

    fn bytes(&self) -> usize {
        self.pages
            .values()
            .flat_map(|page| &page.lines)
            .map(|(_, log)| log.size())
            .sum()
    }

    /// Get a line from a cached page.
    fn get_line(&self, page_num: usize, offset_in_page: usize) -> Option<&(String, StoredLog)> {
        self.pages
            .get(&page_num)
            .and_then(|p| p.lines.get(offset_in_page))
    }

    /// Check if a page is cached.
    fn has_page(&self, page_num: usize) -> bool {
        self.pages.contains_key(&page_num)
    }

    /// Check if a page is pending (being fetched).
    fn is_pending(&self, page_num: usize) -> bool {
        self.pending.contains(&page_num)
    }

    /// Mark a page as pending.
    fn mark_pending(&mut self, page_num: usize) {
        self.pending.insert(page_num);
    }

    /// Clear pending status for a page.
    fn clear_pending(&mut self, page_num: usize) {
        self.pending.remove(&page_num);
    }
}

/// Per-process log storage with filtering and search.
///
/// The TUI holds what it reads of the daemon's logs by line number. The offset-addressed model
/// stays beside it, for a daemon that cannot read by number. The mode says which one the views
/// read.
pub struct LogBuffer {
    /// The fields that lead a tidied JSON line, while JSON parsing is on.
    json: Option<JsonFields>,
    /// Which model the views read.
    mode: ReadMode,
    /// Offset pages that failed and are still wanted, by view name and page number.
    offset_failed: HashMap<(String, usize), FailedOffsetPage>,
    /// Logs keyed by process name.
    logs: HashMap<String, VecDeque<StoredLog>>,
    /// Per process, the estimated size of the lines in `logs`.
    log_bytes: HashMap<String, usize>,
    /// Per process, the timestamp of the newest line the per-process caps dropped. The merged
    /// tail is complete only above the highest of these.
    evicted_through: HashMap<String, u64>,
    /// Maximum lines to keep per process.
    max_lines: usize,
    /// Most bytes the lines kept per process take.
    max_bytes: usize,
    /// Active filter pattern (hides non-matching lines).
    filter: Option<Regex>,
    /// Active search pattern (highlights matching lines).
    search: Option<Regex>,
    /// Whether to auto-scroll on new logs.
    follow_mode: bool,
    /// Currently selected process for log viewing.
    selected_process: Option<String>,
    /// Per-name page caches for lazily-loaded historical logs.
    page_caches: HashMap<String, PageCache>,
    /// Total log counts reported by the daemon (per name).
    daemon_total_counts: HashMap<String, usize>,
    /// Total streamed log counts seen by this TUI client (per process).
    local_received_counts: HashMap<String, usize>,
    /// Total streamed log count seen by this TUI client across all processes.
    local_received_total: usize,
    /// Local clear cutoffs keyed by view name (`"*"` for combined view).
    clear_cutoffs: HashMap<String, ClearCutoff>,
    /// What the TUI has read of the daemon's logs, addressed by line number.
    numbered: NumberedLogs,
}

/// An offset page read that failed.
#[derive(Debug, Clone)]
struct FailedOffsetPage {
    message: String,
    at: Instant,
}

#[derive(Debug, Clone, Copy)]
struct ClearCutoff {
    /// Absolute daemon/log index hidden by this clear, when known.
    daemon_base: Option<usize>,
    /// Absolute locally streamed index hidden by this clear.
    local_base: usize,
}

impl Default for LogBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl LogBuffer {
    /// Create a new log buffer with default settings.
    pub fn new() -> Self {
        Self {
            json: None,
            mode: ReadMode::Numbered,
            offset_failed: HashMap::new(),
            logs: HashMap::new(),
            log_bytes: HashMap::new(),
            evicted_through: HashMap::new(),
            max_lines: DEFAULT_MAX_LINES,
            max_bytes: MAX_BYTES,
            filter: None,
            search: None,
            follow_mode: true,
            selected_process: None,
            page_caches: HashMap::new(),
            daemon_total_counts: HashMap::new(),
            local_received_counts: HashMap::new(),
            local_received_total: 0,
            clear_cutoffs: HashMap::new(),
            numbered: NumberedLogs::new(DEFAULT_MAX_LINES),
        }
    }

    /// Create a new log buffer with custom max lines.
    pub fn with_max_lines(max_lines: usize) -> Self {
        Self {
            json: None,
            mode: ReadMode::Numbered,
            offset_failed: HashMap::new(),
            logs: HashMap::new(),
            log_bytes: HashMap::new(),
            evicted_through: HashMap::new(),
            max_lines,
            max_bytes: MAX_BYTES,
            filter: None,
            search: None,
            follow_mode: true,
            selected_process: None,
            page_caches: HashMap::new(),
            daemon_total_counts: HashMap::new(),
            local_received_counts: HashMap::new(),
            local_received_total: 0,
            clear_cutoffs: HashMap::new(),
            numbered: NumberedLogs::new(max_lines),
        }
    }

    /// Show the lines stored from now on by the user's log settings.
    pub(crate) fn with_log_colors(mut self, config: &LogColorConfig) -> Self {
        self.json = JsonFields::from_config(config);
        self
    }

    /// Add a log line for a process.
    pub fn push(&mut self, log: LogLine) {
        self.local_received_total += 1;
        *self
            .local_received_counts
            .entry(log.process.clone())
            .or_default() += 1;

        let stored = StoredLog::new(&log, self.json.as_ref());
        let buffer = self.logs.entry(log.process.clone()).or_default();
        let bytes = self.log_bytes.entry(log.process.clone()).or_default();
        *bytes += stored.size();
        buffer.push_back(stored);

        let mut newest_dropped = None;
        while buffer.len() > self.max_lines || *bytes > self.max_bytes {
            let Some(dropped) = buffer.pop_front() else {
                break;
            };
            *bytes -= dropped.size();
            newest_dropped = Some(dropped.timestamp);
        }
        if let Some(dropped) = newest_dropped {
            let mark = self.evicted_through.entry(log.process).or_insert(0);
            *mark = (*mark).max(dropped);
        }
    }

    /// Add a log line with process, content, timestamp, and source directly.
    pub fn push_line(&mut self, process: &str, content: String, timestamp: u64, source: LogSource) {
        self.push(LogLine {
            timestamp,
            process: process.to_string(),
            group: None,
            content,
            source,
            continued: false,
        });
    }

    /// Clear all logs.
    pub fn clear_all(&mut self) {
        self.logs.clear();
        self.log_bytes.clear();
        self.evicted_through.clear();
        self.page_caches.clear();
        self.daemon_total_counts.clear();
        self.local_received_counts.clear();
        self.local_received_total = 0;
        self.clear_cutoffs.clear();
        self.offset_failed.clear();
        self.numbered.reset();
    }

    /// Clear logs for a specific process.
    pub fn clear_process(&mut self, process: &str) {
        if let Some(buffer) = self.logs.get_mut(process) {
            buffer.clear();
        }
        self.log_bytes.remove(process);
        self.evicted_through.remove(process);
        self.page_caches.remove(process);
        self.daemon_total_counts.remove(process);
        self.local_received_counts.remove(process);
        self.clear_cutoffs.remove(process);
        self.offset_failed.retain(|(name, _), _| name != process);
        self.numbered.clear_process(process);
    }

    /// Clear a view locally for this TUI client without mutating daemon state.
    pub fn clear_view(&mut self, name: &str) {
        let daemon_base = if name == "*" || self.daemon_total_counts.contains_key(name) {
            Some(self.raw_total_count(name))
        } else {
            None
        };

        self.clear_cutoffs.insert(
            name.to_string(),
            ClearCutoff {
                daemon_base,
                local_base: self.local_received_count(name),
            },
        );
        self.page_caches.remove(name);
    }

    /// Get all process names with logs.
    pub fn processes(&self) -> Vec<&String> {
        self.logs.keys().collect()
    }

    /// Get the number of logs for a process.
    pub fn len_for(&self, process: &str) -> usize {
        self.logs.get(process).map(|b| b.len()).unwrap_or(0)
    }

    /// Get total log count across all processes.
    pub fn total_len(&self) -> usize {
        self.logs.values().map(|b| b.len()).sum()
    }

    /// Check if there are any logs.
    pub fn is_empty(&self) -> bool {
        self.logs.is_empty() || self.logs.values().all(|b| b.is_empty())
    }

    /// Get raw logs for a process (unfiltered).
    pub fn raw_logs(&self, process: &str) -> Option<&VecDeque<StoredLog>> {
        self.logs.get(process)
    }

    /// Get filtered logs for a process.
    ///
    /// If a filter is active, only matching lines are returned.
    /// Returns (line_index, StoredLog) pairs for scroll position tracking.
    pub fn filtered_logs(&self, process: &str) -> Vec<(usize, &StoredLog)> {
        let Some(buffer) = self.logs.get(process) else {
            return Vec::new();
        };

        let local_start = self.local_buffer_start(process, buffer.len());
        let cutoff = self
            .clear_cutoffs
            .get(process)
            .map(|c| c.local_base)
            .unwrap_or(0);

        match &self.filter {
            Some(regex) => buffer
                .iter()
                .enumerate()
                .filter(|(idx, log)| {
                    local_start + *idx >= cutoff && regex.is_match(log.shown_text())
                })
                .collect(),
            None => buffer
                .iter()
                .enumerate()
                .filter(|(idx, _)| local_start + *idx >= cutoff)
                .collect(),
        }
    }

    /// Get all logs combined (for full style) with process prefix.
    ///
    /// Returns (process, line_index, StoredLog) tuples sorted by timestamp.
    pub fn all_logs_combined(&self) -> Vec<(&str, usize, &StoredLog)> {
        let local_start = self.local_received_total.saturating_sub(self.total_len());
        let cutoff = self
            .clear_cutoffs
            .get("*")
            .map(|c| c.local_base)
            .unwrap_or(0);
        let mut result = self.all_logs_combined_raw();
        result.sort_by_key(|(_, _, log)| log.timestamp);
        result
            .into_iter()
            .enumerate()
            .filter_map(|(idx, (process, _raw_idx, log))| {
                let filtered = match &self.filter {
                    Some(regex) => regex.is_match(log.shown_text()),
                    None => true,
                };
                let absolute_idx = local_start + idx;
                if filtered && absolute_idx >= cutoff {
                    Some((process, absolute_idx, log))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Set a filter pattern.
    ///
    /// Returns an error if the pattern is invalid.
    pub fn set_filter(&mut self, pattern: &str) -> Result<(), regex::Error> {
        if pattern.is_empty() {
            self.filter = None;
        } else {
            self.filter = Some(Regex::new(pattern)?);
        }
        Ok(())
    }

    /// Clear the active filter.
    pub fn clear_filter(&mut self) {
        self.filter = None;
    }

    /// Check if a filter is active.
    pub fn has_filter(&self) -> bool {
        self.filter.is_some()
    }

    /// Get the current filter pattern (if any).
    pub fn filter_pattern(&self) -> Option<&str> {
        self.filter.as_ref().map(|r| r.as_str())
    }

    /// Start a search with the given pattern.
    ///
    /// Returns an error if the pattern is invalid.
    pub fn start_search(&mut self, pattern: &str) -> Result<(), regex::Error> {
        if pattern.is_empty() {
            self.search = None;
        } else {
            self.search = Some(Regex::new(pattern)?);
        }
        Ok(())
    }

    /// Clear the active search.
    pub fn clear_search(&mut self) {
        self.search = None;
    }

    /// Check if a search is active.
    pub fn has_search(&self) -> bool {
        self.search.is_some()
    }

    /// Check if a line matches the current search pattern.
    pub fn is_search_match(&self, line: &str) -> bool {
        self.search
            .as_ref()
            .map(|pattern| pattern.is_match(line))
            .unwrap_or(false)
    }

    /// Look through a span of a view's lines for the first search match in `direction`.
    ///
    /// Only the lines a filter leaves count. It looks at the lines held, and stops at the first
    /// one that has to be read.
    pub(crate) fn scan(&self, name: &str, span: Span, direction: Direction) -> Scan {
        let Some(pattern) = &self.search else {
            return Scan::End;
        };

        match self.mode {
            ReadMode::Numbered => {
                self.numbered
                    .scan(name, span, direction, pattern, self.filter.as_ref())
            }
            ReadMode::Legacy => self.scan_offsets(name, span, direction, pattern),
        }
    }

    /// Look through the lines of a page that [`Scan::ReadPage`] asked for. Returns the first match,
    /// and what the page leaves of `span`.
    pub(crate) fn scan_page(
        &self,
        key: &PageKey,
        lines: Vec<NumberedLogLine>,
        span: Span,
        direction: Direction,
    ) -> (Option<u64>, Span) {
        let lines = incoming(lines, self.json.as_ref());
        let (lo, hi) = coverage(key, &lines);
        let rest = match direction {
            Direction::Down => Span { lo: hi, ..span },
            Direction::Up => Span { hi: lo, ..span },
        };

        let mut matches = lines
            .iter()
            .filter(|line| (span.lo..span.hi).contains(&line.number))
            .filter(|line| self.is_search_match(line.log.shown_text()))
            .map(|line| line.number);
        let found = match direction {
            Direction::Down => matches.next(),
            Direction::Up => matches.next_back(),
        };

        (found, rest)
    }

    fn scan_offsets(&self, name: &str, span: Span, direction: Direction, pattern: &Regex) -> Scan {
        /// Most rows looked at in one go, since each is copied.
        const ROWS: usize = 2_000;

        let total = self.total_count(name);
        let clamp = |offset: u64| usize::try_from(offset).unwrap_or(total).min(total);
        let (mut lo, mut hi) = (clamp(span.lo), clamp(span.hi));

        while lo < hi {
            let count = ROWS.min(hi - lo);
            let start = match direction {
                Direction::Down => lo,
                Direction::Up => hi - count,
            };
            let entries = self.get_display_lines(name, start, count);
            let mut rows = entries.iter().enumerate();

            while let Some((row, entry)) = match direction {
                Direction::Down => rows.next(),
                Direction::Up => rows.next_back(),
            } {
                let offset = start + row;
                if let Some(entry) = entry {
                    if pattern.is_match(entry.log.shown_text()) {
                        return Scan::Match(offset as u64);
                    }
                    continue;
                }

                let rest = match direction {
                    Direction::Down => Span {
                        lo: offset as u64,
                        ..span
                    },
                    Direction::Up => Span {
                        hi: offset as u64 + 1,
                        ..span
                    },
                };
                let page = self
                    .visible_to_daemon_offset(name, offset)
                    .map(|offset| offset / PAGE_SIZE);
                let cache = self.page_caches.get(name);
                if page.is_some_and(|page| cache.is_some_and(|cache| cache.is_pending(page))) {
                    return Scan::Wait { rest };
                }
                if let Some(&(offset, limit)) = self.needs_fetch(name, offset, offset + 1).first() {
                    return Scan::ReadOffsets {
                        offset,
                        limit,
                        rest,
                    };
                }
                // The daemon was asked for this row and no longer has it.
            }

            match direction {
                Direction::Down => lo += count,
                Direction::Up => hi -= count,
            }
        }

        Scan::End
    }

    /// Mark the offset page that starts at `offset` as asked for.
    pub(crate) fn mark_offset_page(&mut self, name: &str, offset: usize) {
        self.mark_pending(name, offset / PAGE_SIZE);
    }

    /// Check if follow mode is enabled.
    pub fn is_following(&self) -> bool {
        self.follow_mode
    }

    /// Enable follow mode (auto-scroll on new logs).
    pub fn enable_follow(&mut self) {
        self.follow_mode = true;
    }

    /// Disable follow mode.
    pub fn disable_follow(&mut self) {
        self.follow_mode = false;
    }

    /// Toggle follow mode.
    pub fn toggle_follow(&mut self) {
        self.follow_mode = !self.follow_mode;
    }

    /// Get the selected process.
    pub fn selected_process(&self) -> Option<&str> {
        self.selected_process.as_deref()
    }

    /// Set the selected process.
    pub fn select_process(&mut self, process: Option<String>) {
        self.selected_process = process;
    }

    // === Numbered model ===

    /// Apply a follow reply: the newest lines after the last number held, and how many new
    /// lines the reply left out.
    pub fn apply_follow(&mut self, lines: Vec<NumberedLogLine>, skipped: usize) {
        self.numbered
            .apply_follow(incoming(lines, self.json.as_ref()), skipped);
    }

    /// Apply a page reply.
    pub fn apply_page(&mut self, key: &PageKey, lines: Vec<NumberedLogLine>, rows_before: usize) {
        self.numbered
            .apply_page(key, incoming(lines, self.json.as_ref()), rows_before);
    }

    /// Record a failed page read.
    pub fn fail_page(&mut self, key: &PageKey, message: String, now: Instant) {
        self.numbered.fail_page(key, message, now);
    }

    /// Forget a page read that was planned but never sent.
    pub fn unsent_page(&mut self, key: &PageKey) {
        self.numbered.unsent(key);
    }

    /// The highest line number held.
    pub fn last_number(&self) -> u64 {
        self.numbered.last_number()
    }

    /// How the views read the daemon's logs.
    pub fn mode(&self) -> ReadMode {
        self.mode
    }

    /// Switch which model the views read. Lines and pages held from the other mode stay until
    /// [`LogBuffer::clear_all`] drops them.
    pub fn set_mode(&mut self, mode: ReadMode) {
        self.mode = mode;
    }

    /// The rows of a view. With no anchor the view follows and shows the newest lines.
    ///
    /// By number, an anchor is the number of the first line shown, which is the first line
    /// numbered at or above it. By offset, an anchor is the offset of the first row. Which lines
    /// show by number depends only on line numbers. The count only places the position.
    pub fn log_view(&self, name: &str, anchor: Option<u64>, visible: usize) -> NumberedView {
        match self.mode {
            ReadMode::Numbered => self
                .numbered
                .view(name, anchor, visible, self.filter.as_ref()),
            ReadMode::Legacy => {
                let total = self.total_count(name);
                let first = self.offset_top(total, anchor, visible);
                NumberedView {
                    entries: self.get_display_lines(name, first, visible),
                    first_position: first,
                    total,
                }
            }
        }
    }

    /// The number of rows in a view, as best the TUI knows.
    pub fn log_total(&self, name: &str) -> usize {
        match self.mode {
            ReadMode::Numbered => self.numbered.total(name, self.filter.as_ref()),
            ReadMode::Legacy => self.total_count(name),
        }
    }

    /// The anchor that moves a view's top line by `delta` lines. With no `from`, it starts at
    /// the newest window.
    pub fn log_step(&self, name: &str, from: Option<u64>, delta: isize, visible: usize) -> u64 {
        match self.mode {
            ReadMode::Numbered => {
                self.numbered
                    .step(name, from, delta, visible, self.filter.as_ref())
            }
            ReadMode::Legacy => {
                let total = self.total_count(name);
                let top = self.offset_top(total, from, visible);
                let max = total.saturating_sub(visible);
                top.saturating_add_signed(delta).min(max) as u64
            }
        }
    }

    /// The anchor of the newest window of `visible` rows.
    pub fn log_bottom(&self, name: &str, visible: usize) -> u64 {
        match self.mode {
            ReadMode::Numbered => self
                .numbered
                .bottom_anchor(name, visible, self.filter.as_ref()),
            ReadMode::Legacy => self.total_count(name).saturating_sub(visible) as u64,
        }
    }

    /// The offset of the first row of an offset-addressed window, kept inside the rows there are.
    fn offset_top(&self, total: usize, anchor: Option<u64>, visible: usize) -> usize {
        let max = total.saturating_sub(visible);
        match anchor {
            None => max,
            Some(anchor) => usize::try_from(anchor).unwrap_or(usize::MAX).min(max),
        }
    }

    /// The page reads a view needs, marked as pending. Send each one, and call
    /// `unsent_page` for any that cannot be sent.
    ///
    /// Only for reads by number.
    pub fn plan_page_fetches(
        &mut self,
        name: &str,
        anchor: Option<u64>,
        visible: usize,
        now: Instant,
    ) -> Vec<PageKey> {
        let filtered = self.filter.is_some();
        self.numbered
            .plan_fetches(name, anchor, visible, filtered, now)
    }

    /// The `(offset, limit)` page reads a scrolled view needs in legacy mode, marked as pending.
    /// A following view reads none. Send each one, and call `unsent_offset_page` for any that
    /// cannot be sent.
    ///
    /// A page that failed is asked again after a wait.
    pub fn plan_offset_fetches(
        &mut self,
        name: &str,
        anchor: Option<u64>,
        visible: usize,
        now: Instant,
    ) -> Vec<(usize, usize)> {
        let Some(anchor) = anchor else {
            self.offset_failed.retain(|(failed, _), _| failed != name);
            return Vec::new();
        };

        let total = self.total_count(name);
        let scroll = self.offset_top(total, Some(anchor), visible);
        let start = scroll.saturating_sub(PAGE_SIZE);
        let end = (scroll + visible + PAGE_SIZE).min(total);

        // A failure the view has moved away from is not wanted any more.
        let wanted = start / PAGE_SIZE..=end.saturating_sub(1) / PAGE_SIZE;
        self.offset_failed
            .retain(|(failed, page), _| failed != name || wanted.contains(page));

        let mut reads = Vec::new();
        for (offset, limit) in self.needs_fetch(name, start, end) {
            let page = offset / PAGE_SIZE;
            let key = (name.to_string(), page);
            if let Some(failed) = self.offset_failed.get(&key) {
                if now.saturating_duration_since(failed.at) < RETRY_AFTER {
                    continue;
                }
            }
            self.mark_pending(name, page);
            reads.push((offset, limit));
        }
        reads
    }

    /// Forget an offset page read that was planned but never sent.
    pub fn unsent_offset_page(&mut self, name: &str, offset: usize) {
        self.clear_pending(name, offset / PAGE_SIZE);
    }

    /// Record an offset page read that failed. The view shows the error until the page arrives.
    pub fn fail_offset_page(&mut self, name: &str, offset: usize, message: String, now: Instant) {
        let page = offset / PAGE_SIZE;
        self.clear_pending(name, page);
        self.offset_failed.insert(
            (name.to_string(), page),
            FailedOffsetPage { message, at: now },
        );
    }

    /// Whether a page read for a view is in flight.
    pub fn has_pending_pages(&self, name: &str) -> bool {
        match self.mode {
            ReadMode::Numbered => self.numbered.has_pending(name),
            ReadMode::Legacy => self
                .page_caches
                .get(name)
                .is_some_and(|cache| !cache.pending.is_empty()),
        }
    }

    /// The error of a page read that failed for a view and is still wanted.
    pub fn page_error(&self, name: &str) -> Option<&str> {
        match self.mode {
            ReadMode::Numbered => self.numbered.page_error(name),
            ReadMode::Legacy => self
                .offset_failed
                .iter()
                .filter(|((failed, _), _)| failed == name)
                .min_by_key(|((_, page), _)| *page)
                .map(|(_, failed)| failed.message.as_str()),
        }
    }

    /// Clear a view for this TUI client, without changing daemon state.
    ///
    /// By number, the view shows only lines numbered above the highest read so far, even after
    /// the tail restarts or retention holds the count flat. By offset, it hides the rows the
    /// daemon holds now, and shows no new line once retention holds the count flat.
    pub fn clear_log_view(&mut self, name: &str) {
        match self.mode {
            ReadMode::Numbered => self.numbered.clear_view(name),
            ReadMode::Legacy => self.clear_view(name),
        }
    }

    // === Page cache methods ===

    /// Update the total log count from the daemon for a given name.
    pub fn set_total_count(&mut self, name: &str, count: usize) {
        self.daemon_total_counts.insert(name.to_string(), count);
    }

    /// Get the total log count for a name.
    ///
    /// When no filter is active, returns the maximum of the daemon's reported
    /// count and the local buffer length. When a filter is active, returns
    /// the filtered local count (lazy loading is disabled with filters).
    pub fn total_count(&self, name: &str) -> usize {
        if self.filter.is_some() {
            // With filter active, only local data
            if name == "*" {
                self.all_logs_combined().len()
            } else {
                self.filtered_logs(name).len()
            }
        } else {
            let clear = self.clear_cutoffs.get(name);
            if let Some(clear) = clear {
                if let Some(daemon_base) = clear.daemon_base {
                    self.raw_total_count(name).saturating_sub(daemon_base)
                } else {
                    self.local_received_count(name)
                        .saturating_sub(clear.local_base)
                }
            } else {
                self.raw_total_count(name)
            }
        }
    }

    /// Get lines for display using paginated access.
    ///
    /// Returns a vector of entries for offsets `[start, start+count)`.
    /// Each entry is `Some(PagedLogEntry)` if the line is available, or `None`
    /// if it needs to be fetched from the daemon.
    ///
    /// When a filter is active, falls back to existing local-only behavior.
    pub fn get_display_lines(
        &self,
        name: &str,
        start: usize,
        count: usize,
    ) -> Vec<Option<PagedLogEntry>> {
        if self.filter.is_some() {
            return self.get_filtered_display_lines(name, start, count);
        }

        let Some(daemon_start) = self.visible_to_daemon_offset(name, start) else {
            return self.get_local_only_display_lines(name, start, count);
        };

        let total = self.total_count(name);
        let raw_total = self.raw_total_count(name);
        let cache = self.page_caches.get(name);

        // Compute tail data
        let tail_data: Vec<(&str, &StoredLog)> = if name == "*" {
            self.offset_tail()
        } else {
            self.logs
                .get(name)
                .map(|buf| buf.iter().map(|log| (name, log)).collect())
                .unwrap_or_default()
        };
        let tail_len = tail_data.len();
        let tail_start = raw_total.saturating_sub(tail_len);

        let mut result = Vec::with_capacity(count);

        for visible_offset in start..start + count {
            if visible_offset >= total {
                break;
            }

            let offset = daemon_start + (visible_offset - start);

            if offset >= tail_start {
                // In tail range — serve from local buffer
                let tail_idx = offset - tail_start;
                if let Some(&(proc_name, log)) = tail_data.get(tail_idx) {
                    result.push(Some(PagedLogEntry {
                        log: log.clone(),
                        process: proc_name.to_string(),
                    }));
                } else {
                    result.push(None);
                }
            } else {
                // In page cache range
                let page_num = offset / PAGE_SIZE;
                let offset_in_page = offset % PAGE_SIZE;

                if let Some(c) = cache {
                    if let Some((proc_name, log)) = c.get_line(page_num, offset_in_page) {
                        result.push(Some(PagedLogEntry {
                            log: log.clone(),
                            process: proc_name.clone(),
                        }));
                    } else {
                        result.push(None);
                    }
                } else {
                    result.push(None);
                }
            }
        }

        result
    }

    /// Fallback for `get_display_lines` when a filter is active.
    fn get_filtered_display_lines(
        &self,
        name: &str,
        start: usize,
        count: usize,
    ) -> Vec<Option<PagedLogEntry>> {
        if name == "*" {
            self.all_logs_combined()
                .into_iter()
                .skip(start)
                .take(count)
                .map(|(proc, _idx, log)| {
                    Some(PagedLogEntry {
                        log: log.clone(),
                        process: proc.to_string(),
                    })
                })
                .collect()
        } else {
            self.filtered_logs(name)
                .into_iter()
                .skip(start)
                .take(count)
                .map(|(_idx, log)| {
                    Some(PagedLogEntry {
                        log: log.clone(),
                        process: name.to_string(),
                    })
                })
                .collect()
        }
    }

    fn get_local_only_display_lines(
        &self,
        name: &str,
        start: usize,
        count: usize,
    ) -> Vec<Option<PagedLogEntry>> {
        if name == "*" {
            self.all_logs_combined()
                .into_iter()
                .skip(start)
                .take(count)
                .map(|(proc, _idx, log)| {
                    Some(PagedLogEntry {
                        log: log.clone(),
                        process: proc.to_string(),
                    })
                })
                .collect()
        } else {
            let Some(buffer) = self.logs.get(name) else {
                return Vec::new();
            };
            let local_start = self.local_buffer_start(name, buffer.len());
            let cutoff = self
                .clear_cutoffs
                .get(name)
                .map(|c| c.local_base)
                .unwrap_or(0);

            buffer
                .iter()
                .enumerate()
                .filter(|(idx, _)| local_start + *idx >= cutoff)
                .skip(start)
                .take(count)
                .map(|(_, log)| {
                    Some(PagedLogEntry {
                        log: log.clone(),
                        process: name.to_string(),
                    })
                })
                .collect()
        }
    }

    /// Insert a fetched page of log lines into the cache.
    pub fn insert_page(
        &mut self,
        name: &str,
        offset: usize,
        lines: Vec<LogLine>,
        total_count: usize,
    ) {
        self.daemon_total_counts
            .insert(name.to_string(), total_count);

        let page_num = offset / PAGE_SIZE;
        self.offset_failed.remove(&(name.to_string(), page_num));
        let cached_lines: Vec<(String, StoredLog)> = lines
            .into_iter()
            .map(|l| {
                let stored = StoredLog::new(&l, self.json.as_ref());
                (l.process, stored)
            })
            .collect();

        let cache = self
            .page_caches
            .entry(name.to_string())
            .or_insert_with(PageCache::new);
        cache.insert(page_num, cached_lines);
    }

    /// Determine which page ranges need to be fetched for the given offset range.
    ///
    /// Returns `(offset, limit)` pairs for pages that are not cached,
    /// not pending, and not covered by the tail buffer.
    pub fn needs_fetch(&self, name: &str, start: usize, end: usize) -> Vec<(usize, usize)> {
        if self.filter.is_some() || end == 0 {
            return vec![];
        }

        let Some(actual_start) = self.visible_to_daemon_offset(name, start) else {
            return vec![];
        };
        let Some(actual_end) = self.visible_to_daemon_offset(name, end) else {
            return vec![];
        };

        let total = self.raw_total_count(name);
        let tail_len = if name == "*" {
            self.offset_tail().len()
        } else {
            self.len_for(name)
        };
        let tail_start = total.saturating_sub(tail_len);

        let cache = self.page_caches.get(name);

        let first_page = actual_start / PAGE_SIZE;
        let last_page = (actual_end.saturating_sub(1)) / PAGE_SIZE;

        let mut fetches = Vec::new();

        for page_num in first_page..=last_page {
            let page_start = page_num * PAGE_SIZE;

            // Skip if entirely covered by the tail buffer
            if page_start >= tail_start {
                continue;
            }

            // Skip if already cached or pending
            if let Some(c) = cache {
                if c.has_page(page_num) || c.is_pending(page_num) {
                    continue;
                }
            }

            let page_end = ((page_num + 1) * PAGE_SIZE).min(total);
            fetches.push((page_start, page_end - page_start));
        }

        fetches
    }

    /// Mark a page as pending (being fetched).
    pub fn mark_pending(&mut self, name: &str, page: usize) {
        let cache = self
            .page_caches
            .entry(name.to_string())
            .or_insert_with(PageCache::new);
        cache.mark_pending(page);
    }

    /// Clear pending status for a page.
    pub fn clear_pending(&mut self, name: &str, page: usize) {
        if let Some(cache) = self.page_caches.get_mut(name) {
            cache.clear_pending(page);
        }
    }

    fn raw_total_count(&self, name: &str) -> usize {
        let local_len = if name == "*" {
            self.total_len()
        } else {
            self.len_for(name)
        };
        let daemon_count = self.daemon_total_counts.get(name).copied().unwrap_or(0);
        daemon_count.max(local_len)
    }

    fn local_received_count(&self, name: &str) -> usize {
        if name == "*" {
            self.local_received_total
        } else {
            self.local_received_counts.get(name).copied().unwrap_or(0)
        }
    }

    fn local_buffer_start(&self, name: &str, len: usize) -> usize {
        self.local_received_count(name).saturating_sub(len)
    }

    fn visible_to_daemon_offset(&self, name: &str, visible_offset: usize) -> Option<usize> {
        match self.clear_cutoffs.get(name) {
            Some(cutoff) => cutoff.daemon_base.map(|base| base + visible_offset),
            None => Some(visible_offset),
        }
    }

    /// The merged lines that stand for the end of the daemon's offset order.
    ///
    /// The cap trims each process on its own, so a quiet process keeps lines far older than a
    /// noisy one's oldest. Below the newest line the cap dropped, the merge has holes. Only the
    /// lines above it are a run of the daemon's newest rows. A line that ties the dropped one may
    /// sit on either side of it, so it is left to the offset pages too.
    fn offset_tail(&self) -> Vec<(&str, &StoredLog)> {
        let through = self.evicted_through.values().copied().max();
        self.all_logs_combined_raw()
            .into_iter()
            .filter(|(_, _, log)| through.is_none_or(|t| log.timestamp > t))
            .map(|(process, _, log)| (process, log))
            .collect()
    }

    fn all_logs_combined_raw(&self) -> Vec<(&str, usize, &StoredLog)> {
        let mut result = Vec::new();

        for (process, buffer) in &self.logs {
            for (idx, log) in buffer.iter().enumerate() {
                result.push((process.as_str(), idx, log));
            }
        }

        result.sort_by_key(|(_, _, log)| log.timestamp);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    #[test]
    fn test_new_log_buffer() {
        let buffer = LogBuffer::new();
        assert!(buffer.is_empty());
        assert_eq!(buffer.max_lines, DEFAULT_MAX_LINES);
    }

    #[test]
    fn test_push_logs() {
        let mut buffer = LogBuffer::new();
        buffer.push_line(
            "server",
            "Started on :8080".to_string(),
            1000,
            LogSource::Process,
        );
        buffer.push_line(
            "server",
            "Connection accepted".to_string(),
            2000,
            LogSource::Process,
        );
        buffer.push_line(
            "worker",
            "Processing job 1".to_string(),
            3000,
            LogSource::Process,
        );

        assert!(!buffer.is_empty());
        assert_eq!(buffer.len_for("server"), 2);
        assert_eq!(buffer.len_for("worker"), 1);
        assert_eq!(buffer.total_len(), 3);
    }

    /// Catches a line bound that lets pieces of 64 KiB add up to hundreds of megabytes, in the live
    /// lines or in the pages fetched. The bounds are lowered to keep the test small.
    #[test]
    fn huge_lines_are_bounded_by_their_size_in_both_read_modes() {
        const SIZE: usize = 32 << 10;
        const BOUND: usize = 11 * SIZE;

        let huge = |n: u64| LogLine {
            timestamp: n,
            process: "noisy".to_string(),
            group: None,
            content: format!("{n} ") + &"x".repeat(SIZE),
            source: LogSource::Process,
            continued: n > 2,
        };
        let numbered = |line: LogLine| NumberedLogLine {
            number: line.timestamp,
            line,
        };
        let small = LogLine {
            process: "quiet".to_string(),
            content: "small".to_string(),
            ..huge(1)
        };

        let mut legacy = LogBuffer::new();
        let mut by_number = LogBuffer::new();
        assert_eq!(legacy.max_bytes, MAX_BYTES);
        assert_eq!(by_number.numbered.max_bytes, MAX_BYTES);
        legacy.max_bytes = BOUND;
        by_number.numbered.max_bytes = BOUND;

        legacy.push(small.clone());
        by_number.apply_follow(vec![numbered(small)], 0);
        for n in 2..=40 {
            legacy.push(huge(n));
            by_number.apply_follow(vec![numbered(huge(n))], 0);
        }

        assert_eq!(legacy.len_for("noisy"), 10);
        assert_eq!(legacy.len_for("quiet"), 1);
        let newest = legacy.raw_logs("noisy").unwrap().back().unwrap();
        assert!(newest.content.starts_with("40 "));

        // The daemon still holds what was evicted, so the total stays.
        assert_eq!(by_number.log_total("*"), 40);
        by_number.set_filter(".").unwrap();
        let held = ["noisy", "quiet"].map(|name| by_number.log_total(name));
        assert_eq!(held, [10, 1], "a filter reads the live lines alone");

        let mut cache = PageCache::new();
        assert_eq!(cache.max_bytes, MAX_BYTES);
        cache.max_bytes = BOUND;
        for page in 0..8 {
            let line = |n| ("noisy".to_string(), StoredLog::new(&huge(n), None));
            cache.insert(page, (0..6).map(line).collect());
        }
        assert_eq!(cache.pages.len(), MIN_CACHED_PAGES);
        assert!(cache.has_page(7) && !cache.has_page(3));
    }

    #[test]
    fn test_max_lines_enforced() {
        let mut buffer = LogBuffer::with_max_lines(3);

        for i in 0..5 {
            buffer.push_line(
                "test",
                format!("Line {}", i),
                i as u64 * 1000,
                LogSource::Process,
            );
        }

        assert_eq!(buffer.len_for("test"), 3);

        let logs = buffer.raw_logs("test").unwrap();
        let lines: Vec<&str> = logs.iter().map(|s| s.content.as_str()).collect();
        assert_eq!(lines, vec!["Line 2", "Line 3", "Line 4"]);
    }

    #[test]
    fn test_filter() {
        let mut buffer = LogBuffer::new();
        buffer.push_line(
            "server",
            "INFO: Started".to_string(),
            1000,
            LogSource::Process,
        );
        buffer.push_line(
            "server",
            "DEBUG: Details".to_string(),
            2000,
            LogSource::Process,
        );
        buffer.push_line(
            "server",
            "ERROR: Failed".to_string(),
            3000,
            LogSource::Process,
        );
        buffer.push_line(
            "server",
            "INFO: Running".to_string(),
            4000,
            LogSource::Process,
        );

        // No filter
        let logs = buffer.filtered_logs("server");
        assert_eq!(logs.len(), 4);

        // Set filter
        buffer.set_filter("INFO").unwrap();
        assert!(buffer.has_filter());

        let logs = buffer.filtered_logs("server");
        assert_eq!(logs.len(), 2);
        assert!(logs.iter().all(|(_, log)| log.content.contains("INFO")));

        // Clear filter
        buffer.clear_filter();
        assert!(!buffer.has_filter());
        let logs = buffer.filtered_logs("server");
        assert_eq!(logs.len(), 4);
    }

    #[test]
    fn test_invalid_filter() {
        let mut buffer = LogBuffer::new();
        let result = buffer.set_filter("[invalid");
        assert!(result.is_err());
        assert!(!buffer.has_filter());
    }

    #[test]
    fn test_search() {
        let mut buffer = LogBuffer::new();
        buffer.push_line("server", "Line 1".to_string(), 1000, LogSource::Process);
        buffer.push_line("server", "match here".to_string(), 2000, LogSource::Process);
        buffer.push_line("server", "Line 3".to_string(), 3000, LogSource::Process);
        buffer.push_line(
            "server",
            "Another match".to_string(),
            4000,
            LogSource::Process,
        );

        buffer.start_search("match").unwrap();
        assert!(buffer.has_search());

        // Check if lines match
        assert!(!buffer.is_search_match("Line 1"));
        assert!(buffer.is_search_match("match here"));
        assert!(buffer.is_search_match("Another match"));

        buffer.clear_search();
        assert!(!buffer.has_search());
    }

    #[test]
    fn test_search_case_insensitive() {
        let mut buffer = LogBuffer::new();
        buffer.push_line("server", "Match here".to_string(), 1000, LogSource::Process);

        // Case-insensitive search with regex
        buffer.start_search("(?i)match").unwrap();
        assert!(buffer.is_search_match("Match here"));
        assert!(buffer.is_search_match("MATCH"));
        assert!(buffer.is_search_match("match"));
    }

    #[test]
    fn test_follow_mode() {
        let mut buffer = LogBuffer::new();
        assert!(buffer.is_following()); // Default on

        buffer.disable_follow();
        assert!(!buffer.is_following());

        buffer.toggle_follow();
        assert!(buffer.is_following());

        buffer.toggle_follow();
        assert!(!buffer.is_following());
    }

    #[test]
    fn test_clear() {
        let mut buffer = LogBuffer::new();
        buffer.push_line("server", "Line 1".to_string(), 1000, LogSource::Process);
        buffer.push_line("worker", "Line 2".to_string(), 2000, LogSource::Process);

        buffer.clear_process("server");
        assert_eq!(buffer.len_for("server"), 0);
        assert_eq!(buffer.len_for("worker"), 1);

        buffer.clear_all();
        assert!(buffer.is_empty());
    }

    #[test]
    fn test_clear_view_combined_hides_old_logs_and_accepts_new_ones() {
        let mut buffer = LogBuffer::new();
        buffer.push_line("server", "old 1".to_string(), 1000, LogSource::Process);
        buffer.push_line("worker", "old 2".to_string(), 2000, LogSource::Process);
        buffer.set_total_count("*", 1000);

        buffer.clear_view("*");

        assert_eq!(buffer.total_count("*"), 0);
        assert!(buffer.get_display_lines("*", 0, 5).is_empty());
        assert!(buffer.needs_fetch("*", 0, 5).is_empty());

        buffer.push_line("server", "new 1".to_string(), 3000, LogSource::Process);
        buffer.push_line("worker", "new 2".to_string(), 4000, LogSource::Process);
        buffer.set_total_count("*", 1002);

        let lines = buffer.get_display_lines("*", 0, 5);
        assert_eq!(buffer.total_count("*"), 2);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].as_ref().unwrap().log.content, "new 1");
        assert_eq!(lines[1].as_ref().unwrap().log.content, "new 2");
        assert!(buffer.needs_fetch("*", 0, 2).is_empty());
    }

    #[test]
    fn test_clear_view_process_hides_old_logs_without_daemon_total() {
        let mut buffer = LogBuffer::new();
        buffer.push_line("server", "old 1".to_string(), 1000, LogSource::Process);
        buffer.push_line("server", "old 2".to_string(), 2000, LogSource::Process);
        buffer.push_line("worker", "worker old".to_string(), 3000, LogSource::Process);

        buffer.clear_view("server");

        assert_eq!(buffer.total_count("server"), 0);
        assert!(buffer.get_display_lines("server", 0, 5).is_empty());
        assert!(buffer.needs_fetch("server", 0, 5).is_empty());
        assert_eq!(buffer.total_count("worker"), 1);

        buffer.push_line("server", "new 1".to_string(), 4000, LogSource::Process);
        buffer.push_line("server", "new 2".to_string(), 5000, LogSource::Process);

        let lines = buffer.get_display_lines("server", 0, 5);
        assert_eq!(buffer.total_count("server"), 2);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].as_ref().unwrap().log.content, "new 1");
        assert_eq!(lines[1].as_ref().unwrap().log.content, "new 2");
    }

    #[test]
    fn test_clear_view_combined_filter_uses_post_clear_subset() {
        let mut buffer = LogBuffer::new();
        buffer.push_line("server", "INFO old".to_string(), 1000, LogSource::Process);
        buffer.push_line(
            "worker",
            "INFO old worker".to_string(),
            2000,
            LogSource::Process,
        );
        buffer.clear_view("*");
        buffer.push_line("server", "INFO new".to_string(), 3000, LogSource::Process);
        buffer.push_line("worker", "DEBUG new".to_string(), 4000, LogSource::Process);

        buffer.set_filter("INFO").unwrap();

        let combined = buffer.all_logs_combined();
        assert_eq!(combined.len(), 1);
        assert_eq!(combined[0].2.content, "INFO new");
        assert_eq!(buffer.total_count("*"), 1);
    }

    #[test]
    fn test_all_logs_combined() {
        let mut buffer = LogBuffer::new();
        buffer.push_line(
            "server",
            "Server line 1".to_string(),
            1000,
            LogSource::Process,
        );
        buffer.push_line(
            "worker",
            "Worker line 1".to_string(),
            2000,
            LogSource::Process,
        );
        buffer.push_line(
            "server",
            "Server line 2".to_string(),
            3000,
            LogSource::Process,
        );

        let combined = buffer.all_logs_combined();
        assert_eq!(combined.len(), 3);
    }

    #[test]
    fn test_selected_process() {
        let mut buffer = LogBuffer::new();
        assert!(buffer.selected_process().is_none());

        buffer.select_process(Some("server".to_string()));
        assert_eq!(buffer.selected_process(), Some("server"));

        buffer.select_process(None);
        assert!(buffer.selected_process().is_none());
    }

    #[test]
    fn test_push_log_line_struct() {
        use crate::daemon::LogSource;

        let mut buffer = LogBuffer::new();
        buffer.push(LogLine {
            timestamp: 0,
            process: "server".to_string(),
            group: None,
            content: "Started".to_string(),
            source: LogSource::Process,
            continued: false,
        });

        assert_eq!(buffer.len_for("server"), 1);
    }

    #[test]
    fn test_sanitize_log_content() {
        // Cursor movement codes should be stripped
        let input = "Building \x1b[2K\x1b[1Gcrate v1.0";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "Building crate v1.0");

        // Color codes should be preserved
        let input = "\x1b[31mError\x1b[0m: something failed";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "\x1b[31mError\x1b[0m: something failed");

        // Carriage returns should be stripped
        let input = "Progress: 50%\r";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "Progress: 50%");

        // Mix of both
        let input = "\x1b[2K\x1b[1G\x1b[32mDone\x1b[0m\r";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "\x1b[32mDone\x1b[0m");

        // Hide/show cursor should be stripped
        let input = "\x1b[?25lBuilding...\x1b[?25h";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "Building...");

        // Delete/insert characters should be stripped
        let input = "Test\x1b[2P\x1b[3@output";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "Testoutput");

        // Backspaces should be stripped
        let input = "abc\x08\x08xy";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "abcxy");

        // Insert/delete lines should be stripped
        let input = "\x1b[2L\x1b[1MContent";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "Content");

        // Scrolling region should be stripped
        let input = "\x1b[1;24rScrolled content";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "Scrolled content");

        // OSC sequences with BEL terminator should be stripped
        let input = "\x1b]0;Window Title\x07Some content";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "Some content");

        // OSC sequences with ST terminator should be stripped
        let input = "\x1b]0;Window Title\x1b\\Some content";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "Some content");

        // Hyperlink OSC sequences should be stripped
        let input = "\x1b]8;;https://example.com\x07Link Text\x1b]8;;\x07 more text";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "Link Text more text");

        // ESC SP sequences are stripped (7/8-bit control mode switches)
        let input = "\x1b Psome device control\x1b\\Content";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "some device controlContent");

        // Actual DCS sequence
        let input = "\x1bPsome;data\x1b\\Content";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "Content");

        // APC sequences should be stripped
        let input = "\x1b_application program command\x1b\\Content";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "Content");

        // PM sequences should be stripped
        let input = "\x1b^privacy message\x1b\\Content";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "Content");

        // Mix of OSC and color codes - colors preserved
        let input = "\x1b]8;;url\x07\x1b[31mRed Link\x1b[0m\x1b]8;;\x07";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "\x1b[31mRed Link\x1b[0m");

        // VPA (line position absolute) - \x1b[nd
        let input = "Start\x1b[5dMiddle";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "StartMiddle");

        // HPR (character position relative) - \x1b[na
        let input = "Start\x1b[10aMiddle";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "StartMiddle");

        // REP (repeat previous character) - \x1b[nb
        let input = "X\x1b[5bY";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "XY");

        // CHA (cursor horizontal absolute) - \x1b[nG
        let input = "Start\x1b[20GEnd";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "StartEnd");

        // Non-CSI escape sequences: IND, NEL, RI, HTS
        let input = "Line1\x1bDLine2"; // IND (index)
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "Line1Line2");

        let input = "Line1\x1bELine2"; // NEL (next line)
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "Line1Line2");

        let input = "Line1\x1bMLine2"; // RI (reverse index)
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "Line1Line2");

        let input = "Tab\x1bHhere"; // HTS (horizontal tab set)
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "Tabhere");

        // CBT (cursor backward tabulation) - \x1b[nZ
        let input = "Start\x1b[2ZEnd";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "StartEnd");

        // CHT (cursor forward tabulation) - \x1b[nI
        let input = "Start\x1b[3IEnd";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "StartEnd");

        // Window manipulation - \x1b[nt
        let input = "\x1b[22tContent\x1b[23t";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "Content");

        // Keypad modes - \x1b= and \x1b>
        let input = "\x1b=Content\x1b>";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "Content");

        // RIS (full reset) - \x1bc
        let input = "\x1bcContent";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "Content");

        // C0 controls (NUL, etc.) should be stripped
        let input = "A\x00\x01\x02B";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "AB");

        // DEL (0x7F) should be stripped
        let input = "A\x7fB";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "AB");

        // Tab (0x09) should be converted to spaces
        let input = "A\tB";
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "A    B");

        // Character set designation variants
        let input = "\x1b)0\x1b*B\x1b+AContent"; // G1, G2, G3 sets
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "Content");

        // Hash sequences (DECALN, etc.)
        let input = "\x1b#8Content"; // DECALN screen alignment test
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "Content");

        // Percent sequences (character set switching)
        let input = "\x1b%@Content\x1b%G"; // Switch to/from UTF-8
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "Content");

        // CSI with intermediate bytes
        let input = "Start\x1b[0$xEnd"; // DECSCA with $ intermediate
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "StartEnd");

        // Fe escapes (ESC + uppercase)
        let input = "\x1b@\x1bA\x1bBContent"; // Various Fe sequences
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "Content");

        // Fp escapes (ESC + digits/symbols 0x30-0x3F)
        let input = "\x1b0\x1b1\x1b<Content"; // Private use escapes
        let sanitized = sanitize_log_content(input);
        assert_eq!(sanitized, "Content");
    }

    #[test]
    fn test_push_sanitizes_content() {
        let mut buffer = LogBuffer::new();
        buffer.push_line(
            "test",
            "Building \x1b[2K\x1b[1Gcrate".to_string(),
            1000,
            LogSource::Process,
        );

        let logs = buffer.raw_logs("test").unwrap();
        assert_eq!(logs[0].content, "Building crate");
    }

    // === PageCache tests ===

    #[test]
    fn test_page_cache_insert_and_get() {
        let mut cache = PageCache::new();
        let lines = vec![
            (
                "proc".to_string(),
                StoredLog {
                    timestamp: 1000,
                    content: "line 0".to_string(),
                    source: LogSource::Process,
                    continued: false,
                    shown: Default::default(),
                },
            ),
            (
                "proc".to_string(),
                StoredLog {
                    timestamp: 2000,
                    content: "line 1".to_string(),
                    source: LogSource::Process,
                    continued: false,
                    shown: Default::default(),
                },
            ),
        ];

        cache.insert(0, lines);
        assert!(cache.has_page(0));
        assert!(!cache.has_page(1));

        let line = cache.get_line(0, 0).unwrap();
        assert_eq!(line.1.content, "line 0");

        let line = cache.get_line(0, 1).unwrap();
        assert_eq!(line.1.content, "line 1");

        assert!(cache.get_line(0, 2).is_none());
        assert!(cache.get_line(1, 0).is_none());
    }

    #[test]
    fn test_page_cache_eviction() {
        let mut cache = PageCache::new();
        // max_pages defaults to MAX_CACHED_PAGES (10)

        // Insert 11 pages — first should be evicted
        for i in 0..11 {
            cache.insert(
                i,
                vec![(
                    format!("proc_{}", i),
                    StoredLog {
                        timestamp: i as u64 * 1000,
                        content: format!("page {}", i),
                        source: LogSource::Process,
                        continued: false,
                        shown: Default::default(),
                    },
                )],
            );
        }

        // Page 0 should be evicted (first inserted)
        assert!(!cache.has_page(0));
        // Pages 1-10 should still be present
        for i in 1..11 {
            assert!(cache.has_page(i), "page {} should exist", i);
        }
    }

    #[test]
    fn test_page_cache_pending() {
        let mut cache = PageCache::new();

        assert!(!cache.is_pending(5));
        cache.mark_pending(5);
        assert!(cache.is_pending(5));

        cache.clear_pending(5);
        assert!(!cache.is_pending(5));

        // Insert clears pending automatically
        cache.mark_pending(3);
        cache.insert(3, vec![]);
        assert!(!cache.is_pending(3));
    }

    #[test]
    fn test_total_count_no_daemon() {
        let mut buffer = LogBuffer::new();
        // No daemon total set, should return local len
        assert_eq!(buffer.total_count("server"), 0);

        buffer.push_line("server", "line 1".to_string(), 1000, LogSource::Process);
        assert_eq!(buffer.total_count("server"), 1);
    }

    #[test]
    fn test_total_count_with_daemon() {
        let mut buffer = LogBuffer::new();
        buffer.push_line("server", "line 1".to_string(), 1000, LogSource::Process);

        // Daemon reports more than local
        buffer.set_total_count("server", 5000);
        assert_eq!(buffer.total_count("server"), 5000);

        // Daemon reports less than local (shouldn't happen, but max handles it)
        buffer.set_total_count("server", 0);
        assert_eq!(buffer.total_count("server"), 1);
    }

    #[test]
    fn test_total_count_combined() {
        let mut buffer = LogBuffer::new();
        buffer.push_line("server", "line 1".to_string(), 1000, LogSource::Process);
        buffer.push_line("worker", "line 2".to_string(), 2000, LogSource::Process);

        buffer.set_total_count("*", 10000);
        assert_eq!(buffer.total_count("*"), 10000);
    }

    #[test]
    fn test_total_count_with_filter() {
        let mut buffer = LogBuffer::new();
        buffer.push_line(
            "server",
            "INFO: started".to_string(),
            1000,
            LogSource::Process,
        );
        buffer.push_line(
            "server",
            "DEBUG: details".to_string(),
            2000,
            LogSource::Process,
        );
        buffer.push_line(
            "server",
            "INFO: running".to_string(),
            3000,
            LogSource::Process,
        );

        buffer.set_total_count("server", 10000);

        // Without filter, returns daemon total
        assert_eq!(buffer.total_count("server"), 10000);

        // With filter, returns filtered local count
        buffer.set_filter("INFO").unwrap();
        assert_eq!(buffer.total_count("server"), 2);
    }

    #[test]
    fn test_get_display_lines_tail_only() {
        let mut buffer = LogBuffer::new();
        buffer.push_line("server", "line 0".to_string(), 1000, LogSource::Process);
        buffer.push_line("server", "line 1".to_string(), 2000, LogSource::Process);
        buffer.push_line("server", "line 2".to_string(), 3000, LogSource::Process);

        // No daemon total set — total = local len = 3
        let lines = buffer.get_display_lines("server", 0, 3);
        assert_eq!(lines.len(), 3);
        assert!(lines.iter().all(|l| l.is_some()));
        assert_eq!(lines[0].as_ref().unwrap().log.content, "line 0");
        assert_eq!(lines[2].as_ref().unwrap().log.content, "line 2");
    }

    #[test]
    fn test_get_display_lines_with_gaps() {
        let mut buffer = LogBuffer::new();
        buffer.push_line("server", "tail line".to_string(), 5000, LogSource::Process);

        // Daemon has 1000 total lines, but we only have 1 locally
        buffer.set_total_count("server", 1000);

        // Request lines from the beginning — should have gaps
        let lines = buffer.get_display_lines("server", 0, 5);
        assert_eq!(lines.len(), 5);
        // Lines 0-4 are all before the tail (tail_start = 999)
        assert!(lines.iter().all(|l| l.is_none()));

        // Request the last line — should be from the tail
        let lines = buffer.get_display_lines("server", 999, 1);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].is_some());
        assert_eq!(lines[0].as_ref().unwrap().log.content, "tail line");
    }

    #[test]
    fn test_get_display_lines_with_cached_page() {
        let mut buffer = LogBuffer::new();
        buffer.push_line("server", "tail".to_string(), 5000, LogSource::Process);
        buffer.set_total_count("server", 1000);

        // Insert a page at offset 0
        let page_lines = vec![
            LogLine {
                timestamp: 100,
                process: "server".to_string(),
                group: None,
                content: "old line 0".to_string(),
                source: LogSource::Process,
                continued: false,
            },
            LogLine {
                timestamp: 200,
                process: "server".to_string(),
                group: None,
                content: "old line 1".to_string(),
                source: LogSource::Process,
                continued: false,
            },
        ];
        buffer.insert_page("server", 0, page_lines, 1000);

        // Request from the cached page
        let lines = buffer.get_display_lines("server", 0, 2);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].as_ref().unwrap().log.content, "old line 0");
        assert_eq!(lines[1].as_ref().unwrap().log.content, "old line 1");
    }

    #[test]
    fn test_get_display_lines_combined() {
        let mut buffer = LogBuffer::new();
        buffer.push_line(
            "server",
            "server line".to_string(),
            1000,
            LogSource::Process,
        );
        buffer.push_line(
            "worker",
            "worker line".to_string(),
            2000,
            LogSource::Process,
        );

        let lines = buffer.get_display_lines("*", 0, 2);
        assert_eq!(lines.len(), 2);
        // Should be sorted by timestamp
        assert_eq!(lines[0].as_ref().unwrap().process, "server");
        assert_eq!(lines[1].as_ref().unwrap().process, "worker");
    }

    #[test]
    fn test_needs_fetch_tail_range() {
        let mut buffer = LogBuffer::new();
        for i in 0..10 {
            buffer.push_line(
                "server",
                format!("line {}", i),
                i as u64 * 1000,
                LogSource::Process,
            );
        }
        // total = local = 10, tail covers all
        let fetches = buffer.needs_fetch("server", 0, 10);
        assert!(fetches.is_empty());
    }

    #[test]
    fn test_needs_fetch_history() {
        let mut buffer = LogBuffer::new();
        buffer.push_line("server", "tail".to_string(), 5000, LogSource::Process);
        buffer.set_total_count("server", 1000);

        // Request lines 0-200 (page 0) — should need fetching
        let fetches = buffer.needs_fetch("server", 0, 200);
        assert_eq!(fetches.len(), 1);
        assert_eq!(fetches[0], (0, 200));
    }

    #[test]
    fn test_needs_fetch_skips_cached() {
        let mut buffer = LogBuffer::new();
        buffer.push_line("server", "tail".to_string(), 5000, LogSource::Process);
        buffer.set_total_count("server", 1000);

        // Cache page 0
        buffer.insert_page("server", 0, vec![], 1000);

        let fetches = buffer.needs_fetch("server", 0, 200);
        assert!(fetches.is_empty());
    }

    #[test]
    fn test_needs_fetch_skips_pending() {
        let mut buffer = LogBuffer::new();
        buffer.push_line("server", "tail".to_string(), 5000, LogSource::Process);
        buffer.set_total_count("server", 1000);

        // Mark page 0 as pending
        buffer.mark_pending("server", 0);

        let fetches = buffer.needs_fetch("server", 0, 200);
        assert!(fetches.is_empty());
    }

    #[test]
    fn test_needs_fetch_no_fetch_with_filter() {
        let mut buffer = LogBuffer::new();
        buffer.push_line("server", "tail".to_string(), 5000, LogSource::Process);
        buffer.set_total_count("server", 1000);
        buffer.set_filter("tail").unwrap();

        // With filter active, never fetch pages
        let fetches = buffer.needs_fetch("server", 0, 200);
        assert!(fetches.is_empty());
    }

    #[test]
    fn test_clear_all_resets_page_cache() {
        let mut buffer = LogBuffer::new();
        buffer.push_line("server", "line".to_string(), 1000, LogSource::Process);
        buffer.set_total_count("server", 5000);
        buffer.insert_page("server", 0, vec![], 5000);

        buffer.clear_all();

        assert_eq!(buffer.total_count("server"), 0);
        assert!(buffer.is_empty());
    }

    #[test]
    fn test_clear_process_resets_page_cache() {
        let mut buffer = LogBuffer::new();
        buffer.push_line("server", "line".to_string(), 1000, LogSource::Process);
        buffer.push_line("worker", "line".to_string(), 2000, LogSource::Process);
        buffer.set_total_count("server", 5000);
        buffer.set_total_count("worker", 3000);

        buffer.clear_process("server");

        assert_eq!(buffer.total_count("server"), 0);
        assert_eq!(buffer.total_count("worker"), 3000);
    }

    #[test]
    fn test_follow_mode_no_page_fetches() {
        let mut buffer = LogBuffer::new();
        for i in 0..100 {
            buffer.push_line(
                "server",
                format!("line {}", i),
                i as u64 * 100,
                LogSource::Process,
            );
        }
        buffer.set_total_count("server", 10000);

        // In follow mode, the last visible_height lines are from the tail
        // Request lines from the end (follow mode position)
        let start = 10000 - 20; // visible_height = 20
        let lines = buffer.get_display_lines("server", start, 20);
        // tail_start = 10000 - 100 = 9900, start = 9980 >= 9900
        // All should be from the tail
        assert_eq!(lines.len(), 20);
        assert!(lines.iter().all(|l| l.is_some()));
    }

    /// A zone that is UTC-7 before 2026-11-01T09:00Z and UTC-8 from then on, so lines on both
    /// sides of a fall-back change can be formatted without reading `TZ`.
    #[derive(Debug, Clone, Copy)]
    struct FakeDst;

    impl FakeDst {
        fn change() -> chrono::NaiveDateTime {
            chrono::NaiveDate::from_ymd_opt(2026, 11, 1)
                .unwrap()
                .and_hms_opt(9, 0, 0)
                .unwrap()
        }

        fn summer() -> chrono::FixedOffset {
            chrono::FixedOffset::west_opt(7 * 3600).unwrap()
        }

        fn winter() -> chrono::FixedOffset {
            chrono::FixedOffset::west_opt(8 * 3600).unwrap()
        }
    }

    impl TimeZone for FakeDst {
        type Offset = chrono::FixedOffset;

        fn from_offset(_: &chrono::FixedOffset) -> Self {
            FakeDst
        }

        fn offset_from_local_date(
            &self,
            local: &chrono::NaiveDate,
        ) -> chrono::MappedLocalTime<chrono::FixedOffset> {
            self.offset_from_local_datetime(&local.and_hms_opt(12, 0, 0).unwrap())
        }

        fn offset_from_local_datetime(
            &self,
            local: &chrono::NaiveDateTime,
        ) -> chrono::MappedLocalTime<chrono::FixedOffset> {
            let ambiguous_from = Self::change() - chrono::Duration::hours(8);
            let ambiguous_to = ambiguous_from + chrono::Duration::hours(1);

            if *local < ambiguous_from {
                chrono::MappedLocalTime::Single(Self::summer())
            } else if *local < ambiguous_to {
                chrono::MappedLocalTime::Ambiguous(Self::summer(), Self::winter())
            } else {
                chrono::MappedLocalTime::Single(Self::winter())
            }
        }

        fn offset_from_utc_date(&self, utc: &chrono::NaiveDate) -> chrono::FixedOffset {
            self.offset_from_utc_datetime(&utc.and_hms_opt(12, 0, 0).unwrap())
        }

        fn offset_from_utc_datetime(&self, utc: &chrono::NaiveDateTime) -> chrono::FixedOffset {
            if *utc < Self::change() {
                Self::summer()
            } else {
                Self::winter()
            }
        }
    }

    fn utc_ms(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> u64 {
        let utc = Utc
            .with_ymd_and_hms(year, month, day, hour, minute, 0)
            .single()
            .unwrap();

        u64::try_from(utc.timestamp_millis()).unwrap()
    }

    /// Each line converts at the offset in effect when it was stamped, not the offset in effect
    /// now. One summer and one winter line are checked, so applying today's offset to both
    /// fails in either season.
    #[test]
    fn each_timestamp_uses_the_offset_in_effect_at_that_instant() {
        let summer = utc_ms(2026, 7, 1, 12, 0);
        let winter = utc_ms(2026, 12, 1, 12, 0);

        assert_eq!(
            format_timestamp_ms(summer, 0, true, &FakeDst),
            "2026-07-01 05:00:00"
        );
        assert_eq!(
            format_timestamp_ms(winter, 0, true, &FakeDst),
            "2026-12-01 04:00:00"
        );
    }

    /// The day counter follows the local date at each line's own offset. 07:30Z on July 1 is
    /// 00:30 on July 1 at UTC-7, but 23:30 on June 30 at the winter offset.
    #[test]
    fn the_day_counter_uses_each_lines_own_offset() {
        let reference_day = timestamp_to_day(utc_ms(2026, 6, 30, 12, 0), &FakeDst);
        let after_midnight = utc_ms(2026, 7, 1, 7, 30);

        assert_eq!(
            format_timestamp_ms(after_midnight, reference_day, false, &FakeDst),
            "00:30:00 +1"
        );

        let winter_reference = timestamp_to_day(utc_ms(2026, 11, 30, 12, 0), &FakeDst);
        let winter_after_midnight = utc_ms(2026, 12, 1, 8, 30);

        assert_eq!(
            format_timestamp_ms(winter_after_midnight, winter_reference, false, &FakeDst),
            "00:30:00 +1"
        );
    }

    /// A timestamp past year 9999 has no four-digit local time. It shows as a placeholder of the
    /// same width instead of a clamped or wrapped date.
    #[test]
    fn a_timestamp_past_year_9999_shows_a_same_width_placeholder() {
        let full = format_timestamp_ms(u64::MAX, 0, true, &FakeDst);
        let compact = format_timestamp_ms(u64::MAX, 0, false, &FakeDst);

        assert_eq!(full, UNKNOWN_DATE_TIME);
        assert_eq!(full.len(), "2026-07-01 05:00:00".len());
        assert_eq!(compact, UNKNOWN_TIME);
        assert_eq!(compact.len(), "05:00:00".len());
        assert_eq!(timestamp_to_day(u64::MAX, &FakeDst), 0);
    }

    // === Legacy mode: reading by offset ===

    /// The rows an older daemon holds: row `i` is stamped `i * 10`, so no two share a time.
    fn legacy_rows(count: usize) -> Vec<LogLine> {
        (0..count)
            .map(|i| LogLine {
                timestamp: i as u64 * 10,
                process: "web".to_string(),
                group: None,
                content: format!("row {i}"),
                source: LogSource::Process,
                continued: false,
            })
            .collect()
    }

    /// A buffer that read the last `tail` of `rows` as the legacy follow does.
    fn legacy_buffer(rows: &[LogLine], tail: usize) -> LogBuffer {
        let mut buffer = LogBuffer::new();
        buffer.set_mode(ReadMode::Legacy);
        for row in &rows[rows.len() - tail..] {
            buffer.push(row.clone());
        }
        buffer.set_total_count("*", rows.len());
        buffer
    }

    /// Answer every offset page the view wants from `rows`, as the daemon would.
    fn answer_offset_pages(
        buffer: &mut LogBuffer,
        rows: &[LogLine],
        anchor: Option<u64>,
        visible: usize,
    ) {
        for (offset, limit) in buffer.plan_offset_fetches("*", anchor, visible, Instant::now()) {
            let end = (offset + limit).min(rows.len());
            buffer.insert_page("*", offset, rows[offset..end].to_vec(), rows.len());
        }
    }

    #[test]
    fn a_following_legacy_view_shows_the_end_of_the_tail() {
        let rows = legacy_rows(1000);
        let buffer = legacy_buffer(&rows, 500);

        let view = buffer.log_view("*", None, 20);

        assert_eq!(view.first_position, 980);
        assert_eq!(view.total, 1000);
        let shown: Vec<_> = view
            .entries
            .iter()
            .map(|e| e.as_ref().unwrap().log.content.clone())
            .collect();
        assert_eq!(shown.first().unwrap(), "row 980");
        assert_eq!(shown.last().unwrap(), "row 999");
    }

    #[test]
    fn legacy_offset_pages_line_up_with_the_tail_paged_from_the_end() {
        let rows = legacy_rows(1000);
        // The tail holds rows 500 to 999. Pages by offset fill what lies below it.
        let mut buffer = legacy_buffer(&rows, 500);

        let mut anchor = 0u64;
        loop {
            answer_offset_pages(&mut buffer, &rows, Some(anchor), 20);
            let view = buffer.log_view("*", Some(anchor), 20);
            assert_eq!(view.total, 1000);
            for (i, entry) in view.entries.iter().enumerate() {
                let position = view.first_position + i;
                let entry = entry
                    .as_ref()
                    .unwrap_or_else(|| panic!("row {position} not loaded"));
                assert_eq!(entry.log.content, format!("row {position}"));
            }
            let next = buffer.log_step("*", Some(anchor), 10, 20);
            if next == anchor {
                break;
            }
            anchor = next;
        }

        // The walk crossed the seam at row 500 and ended at the newest window.
        assert_eq!(anchor, buffer.log_bottom("*", 20));
        assert_eq!(anchor, 980);
    }

    /// The local cap trims a noisy process's buffer while a quiet process keeps its oldest lines.
    /// The tail the view serves must still be the daemon's newest rows, so a quiet process's
    /// old line never shows among the newest rows.
    #[test]
    fn a_legacy_tail_trimmed_per_process_still_lines_up_with_the_daemon() {
        let line = |i: u64, process: &str| LogLine {
            timestamp: i * 10,
            process: process.to_string(),
            group: None,
            content: format!("{process} {i}"),
            source: LogSource::Process,
            continued: false,
        };
        let mut rows: Vec<LogLine> = (0..3).map(|i| line(i, "quiet")).collect();
        rows.extend((3..203).map(|i| line(i, "noisy")));

        let mut buffer = LogBuffer::with_max_lines(50);
        buffer.set_mode(ReadMode::Legacy);
        for row in &rows {
            buffer.push(row.clone());
        }
        buffer.set_total_count("*", rows.len());

        let anchor = Some(140);
        answer_offset_pages(&mut buffer, &rows, anchor, 20);
        let view = buffer.log_view("*", anchor, 20);

        assert_eq!(view.first_position, 140);
        for (i, entry) in view.entries.iter().enumerate() {
            let position = view.first_position + i;
            let entry = entry
                .as_ref()
                .unwrap_or_else(|| panic!("row {position} not loaded"));
            assert_eq!(entry.log.content, rows[position].content, "row {position}");
        }
    }

    #[test]
    fn a_legacy_view_steps_by_rows_and_stops_at_both_ends() {
        let rows = legacy_rows(100);
        let buffer = legacy_buffer(&rows, 100);

        assert_eq!(buffer.log_bottom("*", 20), 80);
        assert_eq!(buffer.log_step("*", None, -5, 20), 75);
        assert_eq!(buffer.log_step("*", Some(10), -50, 20), 0);
        assert_eq!(buffer.log_step("*", Some(70), 50, 20), 80);
        assert_eq!(buffer.log_total("*"), 100);
    }

    #[test]
    fn a_following_legacy_view_reads_no_pages() {
        let rows = legacy_rows(1000);
        let mut buffer = legacy_buffer(&rows, 500);

        assert!(buffer
            .plan_offset_fetches("*", None, 20, Instant::now())
            .is_empty());
    }

    #[test]
    fn a_legacy_page_that_fails_shows_its_error_and_is_asked_again_after_a_wait() {
        let rows = legacy_rows(1000);
        let mut buffer = legacy_buffer(&rows, 500);
        let start = Instant::now();

        let reads = buffer.plan_offset_fetches("*", Some(0), 20, start);
        assert!(!reads.is_empty());
        assert!(buffer.has_pending_pages("*"));
        for (offset, _) in &reads {
            buffer.fail_offset_page("*", *offset, "log query failed: busy".to_string(), start);
        }

        assert!(!buffer.has_pending_pages("*"));
        assert_eq!(buffer.page_error("*"), Some("log query failed: busy"));
        let soon = start + std::time::Duration::from_millis(500);
        assert!(buffer
            .plan_offset_fetches("*", Some(0), 20, soon)
            .is_empty());

        let later = start + RETRY_AFTER;
        let again = buffer.plan_offset_fetches("*", Some(0), 20, later);
        assert_eq!(again, reads);

        // The page arrives, and the error goes.
        for (offset, limit) in again {
            let lines = rows[offset..offset + limit].to_vec();
            buffer.insert_page("*", offset, lines, rows.len());
        }
        assert_eq!(buffer.page_error("*"), None);
        assert!(!buffer.has_pending_pages("*"));
    }

    #[test]
    fn a_legacy_page_error_is_dropped_when_the_view_moves_away() {
        let rows = legacy_rows(2000);
        let mut buffer = legacy_buffer(&rows, 500);
        let start = Instant::now();
        let reads = buffer.plan_offset_fetches("*", Some(0), 20, start);
        for (offset, _) in &reads {
            buffer.fail_offset_page("*", *offset, "busy".to_string(), start);
        }
        assert!(buffer.page_error("*").is_some());

        // The view moved to the newest window, which the tail serves.
        buffer.plan_offset_fetches("*", Some(1500), 20, start);

        assert_eq!(buffer.page_error("*"), None);
    }

    #[test]
    fn clearing_everything_drops_the_legacy_model_and_keeps_the_mode() {
        let rows = legacy_rows(1000);
        let mut buffer = legacy_buffer(&rows, 500);
        answer_offset_pages(&mut buffer, &rows, Some(0), 20);
        buffer.clear_log_view("*");
        buffer.plan_offset_fetches("*", Some(0), 20, Instant::now());
        buffer.fail_offset_page("*", 0, "busy".to_string(), Instant::now());

        buffer.clear_all();

        assert_eq!(buffer.mode(), ReadMode::Legacy);
        assert_eq!(buffer.log_total("*"), 0);
        assert!(buffer.log_view("*", Some(0), 20).entries.is_empty());
        assert_eq!(buffer.page_error("*"), None);
        assert!(!buffer.has_pending_pages("*"));

        // A fresh read shows whole, with no cutoff left from before.
        buffer.push(rows[0].clone());
        buffer.set_total_count("*", 1);
        assert_eq!(buffer.log_view("*", None, 20).entries.len(), 1);
    }
}
