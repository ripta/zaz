//! What `zaz` itself writes to stdout and stderr.
//!
//! `println!` panics when its write fails, and a reader that closes a pipe makes it fail. Such a
//! write is dropped here, with the rest of that stream, and the command goes on. A write that fails
//! for any other reason, such as a full disk, also ends its stream. That one is kept, for the exit
//! to report.

use std::io::{self, ErrorKind, Write};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// What has become of the writes to one stream.
#[derive(Debug)]
enum Stream {
    Open,

    /// Its reader closed the pipe.
    Closed,

    /// A write failed, and not for want of a reader.
    Failed(io::Error),
}

static STDOUT: Mutex<Stream> = Mutex::new(Stream::Open);
static STDERR: Mutex<Stream> = Mutex::new(Stream::Open);

fn lock(stream: &Mutex<Stream>) -> MutexGuard<'_, Stream> {
    stream.lock().unwrap_or_else(PoisonError::into_inner)
}

fn write(stream: &Mutex<Stream>, mut out: impl Write, bytes: &[u8]) {
    let mut stream = lock(stream);
    if !matches!(*stream, Stream::Open) {
        return;
    }

    if let Err(e) = out.write_all(bytes).and_then(|()| out.flush()) {
        *stream = match e.kind() {
            ErrorKind::BrokenPipe => Stream::Closed,
            _ => Stream::Failed(e),
        };
    }
}

pub(crate) fn stdout(bytes: &[u8]) {
    write(&STDOUT, io::stdout().lock(), bytes);
}

pub(crate) fn stderr(bytes: &[u8]) {
    write(&STDERR, io::stderr().lock(), bytes);
}

/// The first write that failed for a reason other than a closed pipe, described for the user.
pub(crate) fn failure() -> Option<String> {
    [("stdout", &STDOUT), ("stderr", &STDERR)]
        .into_iter()
        .find_map(|(name, stream)| match &*lock(stream) {
            Stream::Failed(e) => Some(format!("could not write to {name}: {e}")),
            Stream::Open | Stream::Closed => None,
        })
}

/// The exit code of a command that lost output to a [`failure`].
///
/// A success, or the 3 of a query that found no daemon, becomes 1. Any other code already reports a
/// failure that a caller may depend on, such as the one for a daemon that is already running.
pub(crate) fn exit_code_after_failure(exit_code: i32) -> i32 {
    match exit_code {
        0 | 3 => 1,
        other => other,
    }
}

/// `print!`, for a stream that may have no reader.
macro_rules! out {
    ($($arg:tt)*) => {
        $crate::output::stdout(format!($($arg)*).as_bytes())
    };
}

/// `println!`, for a stream that may have no reader.
macro_rules! outln {
    ($($arg:tt)*) => {
        $crate::output::stdout(format!("{}\n", format_args!($($arg)*)).as_bytes())
    };
}

/// `eprint!`, for a stream that may have no reader.
macro_rules! err {
    ($($arg:tt)*) => {
        $crate::output::stderr(format!($($arg)*).as_bytes())
    };
}

/// `eprintln!`, for a stream that may have no reader.
macro_rules! errln {
    () => {
        $crate::output::stderr(b"\n")
    };
    ($($arg:tt)*) => {
        $crate::output::stderr(format!("{}\n", format_args!($($arg)*)).as_bytes())
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Failing(ErrorKind);

    impl Write for Failing {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(self.0.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Catches a closed pipe that gets reported, another error that gets swallowed, and a stream
    /// that is written to again after it failed.
    #[test]
    fn a_failed_write_ends_its_stream() {
        for (kind, reported) in [
            (ErrorKind::BrokenPipe, false),
            (ErrorKind::StorageFull, true),
        ] {
            let stream = Mutex::new(Stream::Open);
            write(&stream, Failing(kind), b"first");

            let mut later = Vec::new();
            write(&stream, &mut later, b"second");

            assert_eq!(matches!(*lock(&stream), Stream::Failed(_)), reported);
            assert!(later.is_empty());
        }
    }

    /// Catches a lost write that replaces the code a launcher reads, such as that of a daemon that
    /// is already running.
    #[test]
    fn a_lost_write_keeps_a_code_that_reports_a_failure() {
        for (before, after) in [(0, 1), (3, 1), (1, 1), (4, 4), (130, 130)] {
            assert_eq!(exit_code_after_failure(before), after, "{before}");
        }
    }
}
