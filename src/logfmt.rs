//! Log line format and panic reporting for a process whose output outlives its terminal.
//!
//! Every daemon and supervisor on the machine appends to one output log. A line there has to say
//! which process wrote it, or a shutdown cannot be matched to the daemon that shut down.

use std::fmt;
use tracing::{Event, Subscriber};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::registry::LookupSpan;

/// Prefixes every line of another format with this process's pid, as `[1234] `.
pub struct WithPid<F> {
    inner: F,
    pid: Option<u32>,
}

impl<F> WithPid<F> {
    /// Prefix `inner` with the pid when `enabled`, and leave it as it is otherwise.
    pub fn when(enabled: bool, inner: F) -> Self {
        Self {
            inner,
            pid: enabled.then(std::process::id),
        }
    }
}

impl<S, N, F> FormatEvent<S, N> for WithPid<F>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
    F: FormatEvent<S, N>,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        if let Some(pid) = self.pid {
            write!(writer, "[{pid}] ")?;
        }

        self.inner.format_event(ctx, writer, event)
    }
}

/// Log a panic before the default hook prints it.
///
/// The default hook writes to stderr, in a shape that carries no pid and no timestamp. A daemon
/// that dies of a panic otherwise leaves nothing in its log that says so.
pub fn install_panic_hook() {
    let default = std::panic::take_hook();

    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map(|location| location.to_string())
            .unwrap_or_else(|| "an unknown location".to_string());
        let payload = info.payload();
        let message = payload
            .downcast_ref::<&str>()
            .map(|message| (*message).to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "no message".to_string());

        tracing::error!(%location, %message, "panicked");
        default(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::fmt::MakeWriter;
    use tracing_subscriber::prelude::*;

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Captured {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for Captured {
        type Writer = Captured;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    fn logged(with_pid: bool) -> String {
        let captured = Captured::default();
        let layer = tracing_subscriber::fmt::layer()
            .event_format(WithPid::when(
                with_pid,
                tracing_subscriber::fmt::format().without_time(),
            ))
            .with_writer(captured.clone())
            .with_ansi(false);

        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), || {
            tracing::info!("first");
            tracing::warn!("second");
        });

        captured.text()
    }

    /// Catches a format that drops the prefix from some lines, which would leave them
    /// unattributable in the shared log.
    #[test]
    fn every_line_starts_with_the_pid() {
        let prefix = format!("[{}] ", std::process::id());
        let text = logged(true);

        assert_eq!(text.lines().count(), 2);
        for line in text.lines() {
            assert!(line.starts_with(&prefix), "no pid prefix on {line:?}");
        }
    }

    #[test]
    fn a_disabled_prefix_leaves_the_line_alone() {
        for line in logged(false).lines() {
            assert!(!line.starts_with('['), "unexpected prefix on {line:?}");
        }
    }
}
