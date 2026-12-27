//! Log line format and panic reporting for a process whose output outlives its terminal.
//!
//! Every daemon and supervisor on the machine appends to one output log. A line there has to say
//! which process wrote it, or a shutdown cannot be matched to the daemon that shut down.
//!
//! `[settings] log_format` picks the shape of a line.

use serde_json::{Map, Value};
use std::fmt;
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::{FormatTime, SystemTime};
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::registry::LookupSpan;
use zaz_config::LogFormat;
use zaz_daemon::JsonLine;

/// The formats of the two places a zaz process logs to.
#[derive(Debug, Clone, Copy, Default)]
pub struct LogFormats {
    pub console: LogFormat,
    pub file: LogFormat,
}

impl LogFormats {
    /// For a process that runs the config, whose console is a log.
    pub fn everywhere(format: LogFormat) -> Self {
        Self {
            console: format,
            file: format,
        }
    }

    /// For a command whose console is read by the person who typed it.
    pub fn file_only(format: LogFormat) -> Self {
        Self {
            console: LogFormat::default(),
            file: format,
        }
    }
}

/// Writes each event as `log_format` says.
pub struct LineFormat<F> {
    format: LogFormat,
    pretty: WithPid<F>,
    show_target: bool,
}

impl<F> LineFormat<F> {
    /// `pretty` writes the default format. `show_target` applies to `plain`, and JSON always
    /// carries the target.
    pub fn new(format: LogFormat, pretty: WithPid<F>, show_target: bool) -> Self {
        Self {
            format,
            pretty,
            show_target,
        }
    }
}

impl<S, N, F> FormatEvent<S, N> for LineFormat<F>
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
        if self.format == LogFormat::Pretty {
            return self.pretty.format_event(ctx, writer, event);
        }

        let mut parts = EventParts::default();
        event.record(&mut parts);
        let message = parts.message.unwrap_or_default();
        let meta = event.metadata();

        if self.format == LogFormat::Json {
            let line =
                JsonLine::event(meta.level().as_str(), meta.target(), &message, parts.fields);

            return writeln!(writer, "{}", line.render());
        }

        if let Some(pid) = self.pretty.pid {
            write!(writer, "[{pid}] ")?;
        }
        SystemTime.format_time(&mut writer)?;
        write!(writer, " {:>5} ", meta.level().as_str())?;
        if self.show_target {
            write!(writer, "{}: ", meta.target())?;
        }

        writeln!(writer, "{message}")
    }
}

/// An event's message, apart from its other fields.
#[derive(Default)]
struct EventParts {
    message: Option<String>,
    fields: Map<String, Value>,
}

impl EventParts {
    /// The macros record the message first. A later field that is also named `message`, such as a
    /// panic's, is kept as a field.
    fn text(&mut self, field: &Field, text: String) {
        if field.name() == "message" && self.message.is_none() {
            self.message = Some(text);
        } else {
            self.value(field, text.into());
        }
    }

    fn value(&mut self, field: &Field, value: Value) {
        self.fields.insert(field.name().to_string(), value);
    }
}

impl Visit for EventParts {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.text(field, format!("{value:?}"));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.text(field, value.to_string());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.value(field, value.into());
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.value(field, value.into());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.value(field, value.into());
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.value(field, value.into());
    }
}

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

    fn formatted(format: LogFormat, log: impl FnOnce()) -> String {
        let captured = Captured::default();
        let pretty = WithPid::when(true, tracing_subscriber::fmt::format());
        let layer = tracing_subscriber::fmt::layer()
            .event_format(LineFormat::new(format, pretty, true))
            .with_writer(captured.clone())
            .with_ansi(false);

        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), log);

        captured.text()
    }

    /// Catches a panic's own text replacing the event's message, and numbers turned into strings.
    #[test]
    fn a_json_event_keeps_its_message_and_typed_fields() {
        let message = "index out of bounds\nat 3";
        let text = formatted(
            LogFormat::Json,
            || tracing::error!(count = 3u64, ok = true, %message, "panicked"),
        );

        assert_eq!(text.lines().count(), 1);
        let line: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(line["message"], "panicked");
        assert_eq!(line["level"], "ERROR");
        assert_eq!(line["pid"], std::process::id());
        assert_eq!(line["fields"]["message"], message);
        assert_eq!(line["fields"]["count"], 3);
        assert_eq!(line["fields"]["ok"], true);
    }

    #[test]
    fn a_plain_event_is_its_message_alone() {
        let text = formatted(LogFormat::Plain, || tracing::warn!(count = 3, "careful"));

        assert!(
            text.starts_with(&format!("[{}] ", std::process::id())),
            "{text}"
        );
        assert!(
            text.ends_with(&format!("  WARN {}: careful\n", module_path!())),
            "{text}"
        );
    }
}
