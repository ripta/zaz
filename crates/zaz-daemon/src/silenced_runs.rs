//! The silenced lines of task runs under `zaz run-tasks`, held apart from the log store.
//!
//! A silenced line is stored and marked, and the console shows none of them. A task that fails
//! is the exception: `zaz run-tasks` prints what the task silenced, once the task has exited. The
//! store cannot serve that. Under the memory backend it evicts by process name across groups, and
//! under SQLite it is the wrong place to look for lines that are being written. So each run keeps
//! its own buffer here, keyed by group and task, since two groups can hold tasks of one name.

use crate::api::LogLine;
use crate::console::OpenLine;
use crate::log_store::LogStore;
use std::collections::{HashMap, VecDeque};
use zaz_config::LogFormat;

/// What one run silenced.
#[derive(Debug, Default)]
pub(crate) struct HeldRun {
    /// The newest silenced lines, oldest first.
    pub(crate) lines: VecDeque<LogLine>,

    /// How many older lines were dropped to stay under the shared bound.
    pub(crate) dropped: usize,

    bytes: usize,
}

/// The silenced lines of every run in flight, under one memory bound.
///
/// The bound is shared. When the buffers together pass it, the oldest line of the biggest buffer
/// goes first, so one noisy run cannot push out a quiet run's lines before its own.
#[derive(Debug)]
pub(crate) struct SilencedRuns {
    limit: usize,
    used: usize,
    runs: HashMap<(String, String), HeldRun>,
}

impl SilencedRuns {
    /// Buffers that together hold at most `limit` bytes, counted as the log store counts a line.
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit,
            used: 0,
            runs: HashMap::new(),
        }
    }

    /// Register a run as it is spawned. Only a registered run holds lines, so a service or a hook
    /// that shares its task's name and group cannot add to it.
    pub(crate) fn begin(&mut self, group: &str, task: &str) {
        self.runs
            .insert((group.to_string(), task.to_string()), HeldRun::default());
    }

    /// Hold a silenced line for its registered run. A line of an unregistered run is dropped.
    pub(crate) fn hold(&mut self, line: LogLine) {
        let key = (line.group.clone().unwrap_or_default(), line.process.clone());
        let size = LogStore::estimate_log_size(&line);
        let Some(run) = self.runs.get_mut(&key) else {
            return;
        };

        run.bytes += size;
        run.lines.push_back(line);
        self.used += size;

        while self.used > self.limit {
            let Some(run) = self.runs.values_mut().max_by_key(|run| run.bytes) else {
                break;
            };
            let Some(evicted) = run.lines.pop_front() else {
                break;
            };

            let size = LogStore::estimate_log_size(&evicted);
            run.bytes -= size;
            run.dropped += 1;
            self.used -= size;
        }
    }

    /// Take a run's buffer and unregister the run. A run that was never registered has none.
    pub(crate) fn take(&mut self, group: &str, task: &str) -> Option<HeldRun> {
        let run = self.runs.remove(&(group.to_string(), task.to_string()))?;
        self.used -= run.bytes;

        Some(run)
    }

    /// The bytes held across every buffer.
    #[cfg(test)]
    pub(crate) fn used(&self) -> usize {
        self.used
    }
}

/// Print a failed run's silenced lines under a header that names the task and its group.
///
/// A run that held no lines and dropped none prints nothing, since a header with no lines under it
/// says nothing. A closed stdout, such as `zaz run-tasks | head`, drops the output.
pub(crate) fn write_failed_run(
    out: &mut (impl std::io::Write + ?Sized),
    format: LogFormat,
    group: &str,
    task: &str,
    run: &HeldRun,
) {
    if run.lines.is_empty() && run.dropped == 0 {
        return;
    }

    let dropped = match run.dropped {
        0 => String::new(),
        1 => ", the oldest line was dropped".to_string(),
        n => format!(", the oldest {n} lines were dropped"),
    };
    let header =
        format!("task '{task}' in group '{group}' failed. Its silenced output follows{dropped}");

    let mut open = OpenLine::default();

    if format == LogFormat::Json {
        let header = LogLine::daemon(task, header).with_group(group);
        open.print(out, format, &header);
    } else {
        let _ = writeln!(out, "--- {header} ---");
    }

    for line in &run.lines {
        open.print(out, format, line);
    }
    open.end(out);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(group: &str, task: &str, content: &str) -> LogLine {
        LogLine::stdout(task, content)
            .with_group(group)
            .with_silenced(true)
    }

    #[test]
    fn two_groups_with_a_task_of_one_name_keep_their_own_lines() {
        let mut runs = SilencedRuns::new(1 << 20);
        runs.begin("a", "build");
        runs.begin("b", "build");
        runs.hold(line("a", "build", "from a"));
        runs.hold(line("b", "build", "from b"));

        let a = runs.take("a", "build").expect("a's run");
        let b = runs.take("b", "build").expect("b's run");

        assert_eq!(a.lines.len(), 1);
        assert_eq!(a.lines[0].content, "from a");
        assert_eq!(b.lines.len(), 1);
        assert_eq!(b.lines[0].content, "from b");
        assert!(runs.take("a", "build").is_none());
        assert_eq!(runs.used(), 0);
    }

    #[test]
    fn buffers_together_stay_under_the_bound_and_keep_the_newest_lines() {
        let one = LogStore::estimate_log_size(&line("g", "noisy", "0000"));
        let mut runs = SilencedRuns::new(one * 5);
        runs.begin("g", "noisy");
        runs.begin("g", "quiet");

        for n in 0..10 {
            runs.hold(line("g", "noisy", &format!("{n:04}")));
            runs.hold(line("g", "quiet", &format!("{n:04}")));
            assert!(runs.used() <= one * 5, "after round {n}");
        }

        let noisy = runs.take("g", "noisy").unwrap();
        let quiet = runs.take("g", "quiet").unwrap();
        assert_eq!(noisy.lines.len() + quiet.lines.len(), 5);
        assert_eq!(noisy.dropped + quiet.dropped, 15);
        assert_eq!(noisy.lines.back().unwrap().content, "0009");
        assert_eq!(quiet.lines.back().unwrap().content, "0009");
    }

    /// A line whose run was never registered, such as a service's, adds nothing, and takes no
    /// share of the bound from a registered run.
    #[test]
    fn a_line_of_an_unregistered_run_is_not_held_and_never_evicts_a_registered_one() {
        let one = LogStore::estimate_log_size(&line("g", "t", "0000"));
        let mut runs = SilencedRuns::new(one * 3);
        runs.begin("g", "t");
        runs.hold(line("g", "t", "0001"));

        for n in 0..50 {
            runs.hold(line("g", "service", &format!("{n:04}")));
        }

        assert_eq!(runs.used(), one);
        assert!(runs.take("g", "service").is_none());
        let run = runs.take("g", "t").unwrap();
        assert_eq!(run.lines.len(), 1);
        assert_eq!(run.dropped, 0);
    }

    #[test]
    fn the_header_names_the_task_and_group_and_counts_dropped_lines() {
        let mut run = HeldRun::default();
        run.lines.push_back(line("g", "t", "kept"));
        run.dropped = 12;

        let mut out = Vec::new();
        write_failed_run(&mut out, LogFormat::Pretty, "g", "t", &run);
        let text = String::from_utf8(out).unwrap();

        assert_eq!(
            text,
            "--- task 't' in group 'g' failed. Its silenced output follows, the oldest 12 lines were dropped ---\n[t] kept\n"
        );
    }

    /// The bound may have dropped the start of a split line, so its rest gets a prefix too.
    #[test]
    fn a_long_silenced_line_prints_joined_and_ends_with_a_newline() {
        let printed = "x".repeat(2 * zaz_process::MAX_LINE_BYTES + 3);
        let mut assembler = zaz_process::LineAssembler::new();
        let mut rest = printed.as_bytes();
        let mut run = HeldRun::default();
        while !rest.is_empty() {
            let (taken, piece) = assembler.take(rest);
            rest = &rest[taken..];
            run.lines
                .extend(piece.map(|piece| line("g", "t", "").with_piece(piece)));
        }

        for (dropped, length) in [(0, 2 * zaz_process::MAX_LINE_BYTES), (1, 64 * 1024)] {
            let mut out = Vec::new();
            write_failed_run(&mut out, LogFormat::Pretty, "g", "t", &run);
            let text = String::from_utf8(out).unwrap();

            let block = text.split_once(" ---\n").unwrap().1;
            assert!(
                block == format!("[t] {}\n", &printed[..length]),
                "{dropped}"
            );
            run.lines.pop_front();
        }
    }

    #[test]
    fn a_run_that_silenced_nothing_prints_no_header() {
        let mut out = Vec::new();
        write_failed_run(&mut out, LogFormat::Pretty, "g", "t", &HeldRun::default());

        assert!(out.is_empty(), "{}", String::from_utf8_lossy(&out));
    }

    #[test]
    fn a_run_that_dropped_every_line_still_prints_its_header() {
        let run = HeldRun {
            dropped: 3,
            ..HeldRun::default()
        };

        let mut out = Vec::new();
        write_failed_run(&mut out, LogFormat::Pretty, "g", "t", &run);

        assert_eq!(
            String::from_utf8(out).unwrap(),
            "--- task 't' in group 'g' failed. Its silenced output follows, the oldest 3 lines were dropped ---\n"
        );
    }

    /// Catches the plain-text header landing in a JSON stream, where no parser can read it.
    #[test]
    fn a_json_block_is_json_from_its_header_on() {
        let mut run = HeldRun::default();
        run.lines.push_back(line("g", "t", "kept"));

        let mut out = Vec::new();
        write_failed_run(&mut out, LogFormat::Json, "g", "t", &run);
        let lines: Vec<serde_json::Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();

        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["source"], "zaz");
        assert_eq!(
            lines[0]["message"],
            "task 't' in group 'g' failed. Its silenced output follows"
        );
        assert_eq!(lines[1]["message"], "kept");
    }
}
