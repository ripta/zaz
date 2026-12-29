//! The JSON form of a log line, for `log_format = "json"`.
//!
//! zaz's own events and process output share one stream, so they share this shape. A log shipper
//! can then parse every line without knowing which part of zaz wrote it.

use crate::api::{LogLine, LogSource, OutputKind};
use crate::time::EpochMillis;
use serde::Serialize;
use serde_json::{Map, Value};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// One line of newline-delimited JSON. A key that does not apply is left out.
#[derive(Debug, Serialize)]
pub struct JsonLine<'a> {
    timestamp: String,

    /// The zaz process that wrote the line, not the process whose output it carries.
    pid: u32,

    #[serde(skip_serializing_if = "Option::is_none")]
    level: Option<&'a str>,
    source: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    group: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    process: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<OutputKind>,

    /// The line goes on from an earlier one of the same process and stream.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    continued: bool,
    message: &'a str,
    #[serde(skip_serializing_if = "Map::is_empty")]
    fields: Map<String, Value>,
}

impl<'a> JsonLine<'a> {
    /// An event zaz logged. Its structured fields sit under `fields`, so none can replace a key of
    /// the line itself.
    pub fn event(
        level: &'a str,
        target: &'a str,
        message: &'a str,
        fields: Map<String, Value>,
    ) -> Self {
        Self {
            timestamp: rfc3339(EpochMillis::now()),
            pid: std::process::id(),
            level: Some(level),
            source: "zaz",
            target: Some(target),
            group: None,
            process: None,
            stream: None,
            continued: false,
            message,
            fields,
        }
    }

    /// A line of process output, or a line zaz wrote about a process.
    pub(crate) fn log(log: &'a LogLine) -> Self {
        let is_output = log.source == LogSource::Process;

        Self {
            timestamp: rfc3339(EpochMillis::from_millis(log.timestamp)),
            pid: std::process::id(),
            level: None,
            source: if is_output { "process" } else { "zaz" },
            target: None,
            group: log.group.as_deref(),
            process: Some(&log.process),
            stream: is_output.then_some(log.output_kind),
            continued: log.continued,
            message: &log.content,
            fields: Map::new(),
        }
    }

    /// The line's text, without a newline. Every newline inside a value is escaped.
    pub fn render(&self) -> String {
        serde_json::to_string(self).expect("a JSON line holds only string keys")
    }
}

/// A time as an RFC 3339 UTC string. A time past the last year the format holds reads as that
/// year's start, since a log line must never panic.
fn rfc3339(time: EpochMillis) -> String {
    const LAST: u64 = 253_370_764_800_000;

    let at: SystemTime = UNIX_EPOCH + Duration::from_millis(time.as_millis().min(LAST));
    humantime::format_rfc3339_millis(at).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Catches a time that `humantime` refuses to format, which would panic inside a log drain.
    #[test]
    fn a_time_out_of_range_still_formats() {
        assert_eq!(
            rfc3339(EpochMillis::from_millis(u64::MAX)),
            "9999-01-01T00:00:00.000Z"
        );
        assert_eq!(
            rfc3339(EpochMillis::from_millis(1_700_000_000_123)),
            "2023-11-14T22:13:20.123Z"
        );
    }

    /// Output that holds quotes, newlines, or color codes must stay on one parseable line.
    #[test]
    fn output_is_escaped_onto_one_line() {
        let content = "a \"b\"\n\u{1b}[31mred\u{1b}[0m";
        let log = LogLine::stderr("p", content).with_group("g");
        let text = JsonLine::log(&log).render();

        assert_eq!(text.lines().count(), 1);
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["message"], content);
        assert_eq!(value["stream"], "stderr");
        assert!(value.get("level").is_none(), "{text}");
    }
}
