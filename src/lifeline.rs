//! Lets a daemon notice that the process which launched it is gone.
//!
//! The launcher keeps the write end of a pipe and hands the daemon the read end as its stdin.
//! The kernel closes the write end when the launcher exits, however it exits, and the daemon
//! then reads end-of-file. A signal handler in the launcher cannot do this job, since nothing
//! runs in a process that was killed outright.

use std::io::Read;
use tokio::sync::oneshot;

/// Resolves once the launcher is gone. Never resolves for a daemon that has no lifeline.
pub(crate) struct Lifeline {
    closed: Option<oneshot::Receiver<()>>,
}

impl Lifeline {
    /// A daemon nobody holds a lifeline to.
    pub(crate) fn none() -> Self {
        Self { closed: None }
    }

    /// Watch this process's stdin for end-of-file.
    ///
    /// The read blocks on a thread of its own. A tokio stdin read would keep the runtime from
    /// shutting down while the launcher is still alive.
    pub(crate) fn watch_stdin() -> std::io::Result<Self> {
        let (closed_tx, closed_rx) = oneshot::channel();

        std::thread::Builder::new()
            .name("lifeline".to_string())
            .spawn(move || {
                wait_for_end_of_file(std::io::stdin().lock());
                let _ = closed_tx.send(());
            })?;

        Ok(Self {
            closed: Some(closed_rx),
        })
    }

    /// Whether a launcher holds a lifeline to this daemon.
    pub(crate) fn is_watched(&self) -> bool {
        self.closed.is_some()
    }

    /// Wait until the launcher is gone.
    pub(crate) async fn closed(&mut self) {
        match self.closed.as_mut() {
            Some(closed) => {
                let _ = closed.await;
            }
            None => std::future::pending().await,
        }
    }
}

/// Read until end-of-file. The launcher never writes, and anything it did write is dropped.
///
/// A read error other than an interruption counts as the end. The pipe is the only evidence
/// that the launcher is alive, so a pipe that cannot be read is no evidence at all.
fn wait_for_end_of_file(mut source: impl Read) {
    let mut scratch = [0u8; 64];

    loop {
        match source.read(&mut scratch) {
            Ok(0) => return,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reader that answers each read with the next scripted result.
    struct Script<'a>(&'a mut Vec<std::io::Result<usize>>);

    impl Read for Script<'_> {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            self.0.remove(0)
        }
    }

    #[test]
    fn stray_bytes_and_interruptions_do_not_end_the_wait_early() {
        let mut reads = vec![Err(std::io::ErrorKind::Interrupted.into()), Ok(3), Ok(0)];

        wait_for_end_of_file(Script(&mut reads));

        assert!(reads.is_empty(), "the wait ended before end-of-file");
    }

    #[test]
    fn a_read_error_ends_the_wait() {
        let mut reads = vec![Err(std::io::ErrorKind::BrokenPipe.into()), Ok(0)];

        wait_for_end_of_file(Script(&mut reads));

        assert_eq!(reads.len(), 1, "the wait read on past the error");
    }

    #[tokio::test]
    async fn a_daemon_with_no_lifeline_never_sees_it_close() {
        let mut lifeline = Lifeline::none();

        tokio::select! {
            biased;

            _ = lifeline.closed() => panic!("a missing lifeline reported itself closed"),
            _ = std::future::ready(()) => {}
        }
    }
}
