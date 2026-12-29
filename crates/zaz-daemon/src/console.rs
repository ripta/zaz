//! What zaz prints to its console: the output of processes, line by line.
//!
//! A line that was split is printed joined, as the command printed it. Its pieces can arrive long
//! after each other, so the console may hold a line that has no newline yet. Whoever prints next
//! ends that line first, so that no text is joined to a line it does not belong to. That includes
//! the events zaz logs, which reach the same stdout through [`ConsoleLog`].

use crate::api::LogLine;
use crate::json_line::JsonLine;
use std::io::{self, Write};
use std::num::NonZeroU64;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use zaz_config::LogFormat;

static STDOUT: LazyLock<Arc<Mutex<Screen>>> = LazyLock::new(|| Screen::shared(io::stdout()));

struct Screen {
    out: Box<dyn Write + Send>,
    open: OpenLine,
}

impl Screen {
    fn shared(out: impl Write + Send + 'static) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            out: Box::new(out),
            open: OpenLine::default(),
        }))
    }
}

fn lock(screen: &Mutex<Screen>) -> MutexGuard<'_, Screen> {
    screen.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A place to print the lines of processes, in one format.
#[derive(Clone)]
pub(crate) struct Console {
    screen: Arc<Mutex<Screen>>,
    format: LogFormat,
}

impl Console {
    #[cfg(test)]
    pub(crate) fn new(out: Box<dyn Write + Send>, format: LogFormat) -> Self {
        Self {
            screen: Screen::shared(out),
            format,
        }
    }

    /// The process's stdout, which every such console shares.
    pub(crate) fn stdout(format: LogFormat) -> Self {
        Self {
            screen: STDOUT.clone(),
            format,
        }
    }

    /// Print a line, unless it is silenced.
    pub(crate) fn print(&self, log: &LogLine) {
        let Screen { out, open } = &mut *lock(&self.screen);

        if !log.silenced {
            open.print(out, self.format, log);
        } else if open.goes_on_with(log) {
            open.end(out);
        }
    }

    /// Print a block that is no process's line.
    pub(crate) fn print_block(&self, write: impl FnOnce(&mut dyn Write, LogFormat)) {
        let Screen { out, open } = &mut *lock(&self.screen);

        open.end(out);
        write(out, self.format);
    }
}

/// The split line that an output ends with, while its newline is still owed.
///
/// A failed write is dropped, such as one to the closed stdout of `zaz run-tasks | head`. A line
/// can be printed on a reader's thread, where a panic would end the reader and block its child.
#[derive(Debug, Default)]
pub(crate) struct OpenLine(Option<NonZeroU64>);

impl OpenLine {
    fn goes_on_with(&self, log: &LogLine) -> bool {
        self.0.is_some() && self.0 == log.split.map(|split| split.line)
    }

    /// Print a line, or the next piece of the line that is open.
    pub(crate) fn print(
        &mut self,
        out: &mut (impl Write + ?Sized),
        format: LogFormat,
        log: &LogLine,
    ) {
        if format == LogFormat::Json {
            let _ = writeln!(out, "{}", JsonLine::log(log).render());
            return;
        }

        let joined = self.goes_on_with(log);
        if !joined {
            self.end(out);
        }

        let (process, content) = (&log.process, &log.content);
        match log.split.filter(|split| !split.last) {
            None if joined => {
                let _ = writeln!(out, "{content}");
                self.0 = None;
            }
            None => {
                let _ = writeln!(out, "[{process}] {content}");
            }
            Some(split) => {
                let _ = if joined {
                    write!(out, "{content}")
                } else {
                    write!(out, "[{process}] {content}")
                };
                let _ = out.flush();
                self.0 = Some(split.line);
            }
        }
    }

    /// Print the newline that an open line is owed.
    pub(crate) fn end(&mut self, out: &mut (impl Write + ?Sized)) {
        if self.0.take().is_some() {
            let _ = writeln!(out);
        }
    }
}

/// Writes the events zaz logs to stdout, each on a line of its own.
#[derive(Debug, Default)]
pub struct ConsoleLog;

impl ConsoleLog {
    /// A writer for one event.
    pub fn new() -> Self {
        Self
    }
}

impl Write for ConsoleLog {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let Screen { out, open } = &mut *lock(&STDOUT);

        open.end(out);
        out.write(bytes)
    }

    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        let Screen { out, open } = &mut *lock(&STDOUT);

        open.end(out);
        out.write_all(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        lock(&STDOUT).out.flush()
    }
}

/// End the line that the console still has open. Call it before zaz exits, and before it prints to
/// the terminal by another way.
pub fn end_console_line() {
    let Screen { out, open } = &mut *lock(&STDOUT);

    open.end(out);
}

#[cfg(test)]
mod tests {
    use super::*;
    use zaz_process::{LineAssembler, LinePiece, MAX_LINE_BYTES};

    #[derive(Clone, Default)]
    struct Printed(Arc<Mutex<Vec<u8>>>);

    impl Printed {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl Write for Printed {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn console(format: LogFormat) -> (Console, Printed) {
        let printed = Printed::default();

        (Console::new(Box::new(printed.clone()), format), printed)
    }

    /// The pieces of a line of `length` bytes, all of them `fill`.
    fn pieces(fill: char, length: usize) -> Vec<LinePiece> {
        let text = fill.to_string().repeat(length) + "\n";
        let mut assembler = LineAssembler::new();
        let mut rest = text.as_bytes();
        let mut pieces = Vec::new();

        while !rest.is_empty() {
            let (taken, piece) = assembler.take(rest);
            pieces.extend(piece);
            rest = &rest[taken..];
        }

        pieces
    }

    fn stdout(piece: &LinePiece) -> LogLine {
        LogLine::stdout("p", "").with_piece(piece.clone())
    }

    fn stderr(piece: &LinePiece) -> LogLine {
        LogLine::stderr("p", "").with_piece(piece.clone())
    }

    fn x(length: usize) -> String {
        "x".repeat(length)
    }

    #[test]
    fn the_pieces_of_a_line_print_as_the_command_printed_it() {
        let (console, printed) = console(LogFormat::Pretty);
        let length = 2 * MAX_LINE_BYTES + 7;

        for piece in pieces('x', length) {
            console.print(&stdout(&piece));
        }
        console.print(&LogLine::stdout("p", "next"));

        assert!(printed.text() == format!("[p] {}\n[p] next\n", x(length)));
    }

    /// Catches a piece held back until its line ends, which hides a line that never does.
    #[test]
    fn a_piece_prints_before_its_line_ends() {
        let (console, printed) = console(LogFormat::Pretty);

        console.print(&stdout(&pieces('x', MAX_LINE_BYTES + 1)[0]));

        assert!(printed.text() == format!("[p] {}", x(MAX_LINE_BYTES)));
    }

    /// Catches a stranger's line joined to an open one. The other stream of the same process, and
    /// a hook that shares the process's name and stream, are strangers too.
    #[test]
    fn a_line_that_comes_in_between_starts_on_its_own_line() {
        let line = pieces('x', MAX_LINE_BYTES + 3);
        let other = pieces('y', MAX_LINE_BYTES + 2);
        let (first, last) = (x(MAX_LINE_BYTES), x(3));
        let y = "y".repeat(MAX_LINE_BYTES);

        for (stranger, shown) in [
            (LogLine::stdout("q", "hi"), "[q] hi\n".to_string()),
            (LogLine::stderr("p", "hi"), "[p] hi\n".to_string()),
            (LogLine::stdout("p", "hi"), "[p] hi\n".to_string()),
            (stderr(&other[0]), format!("[p] {y}\n")),
            (stdout(&other[1]), "[p] yy\n".to_string()),
        ] {
            let (console, printed) = console(LogFormat::Plain);

            console.print(&stdout(&line[0]));
            console.print(&stranger);
            console.print(&stdout(&line[1]));

            assert!(
                printed.text() == format!("[p] {first}\n{shown}[p] {last}\n"),
                "{}",
                printed.text().replace(&first, "X").replace(&y, "Y")
            );
        }
    }

    /// `silence` can change while a line is printed, so a hidden piece may be the last one.
    #[test]
    fn a_silenced_piece_is_not_printed_and_ends_its_line() {
        let line = pieces('x', 2 * MAX_LINE_BYTES + 3);
        let (console, printed) = console(LogFormat::Pretty);
        let first = x(MAX_LINE_BYTES);

        console.print(&stdout(&line[0]));
        console.print(&LogLine::stdout("q", "hidden").with_silenced(true));
        assert!(printed.text() == format!("[p] {first}"), "a stranger's");

        console.print(&stdout(&line[1]).with_silenced(true));
        assert!(printed.text() == format!("[p] {first}\n"));

        console.print(&stdout(&line[2]));
        assert!(printed.text() == format!("[p] {first}\n[p] xxx\n"));
    }

    #[test]
    fn a_block_ends_the_open_line_first() {
        let (console, printed) = console(LogFormat::Pretty);

        console.print(&stdout(&pieces('x', MAX_LINE_BYTES + 1)[0]));
        console.print_block(|out, _| {
            let _ = writeln!(out, "--- block ---");
        });

        assert!(printed.text() == format!("[p] {}\n--- block ---\n", x(MAX_LINE_BYTES)));
    }

    /// Catches pieces joined under `json`, where each line has to be one JSON object.
    #[test]
    fn a_json_console_prints_each_piece_as_a_marked_line() {
        let (console, printed) = console(LogFormat::Json);

        for piece in pieces('x', MAX_LINE_BYTES + 3) {
            console.print(&stdout(&piece));
        }
        console.print(&LogLine::stdout("p", "whole"));

        let lines: Vec<serde_json::Value> = printed
            .text()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let marks: Vec<_> = lines.iter().map(|line| line.get("continued")).collect();
        assert_eq!(marks, [None, Some(&true.into()), None]);
        assert_eq!(lines[1]["message"], "xxx");
    }
}
