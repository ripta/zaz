//! A log line that is a JSON object, tidied for the screen: `error disk full path=/var`.
//!
//! The fields are cut out of the line as written rather than read into a map. A map would sort
//! them or merge a repeated key, and a number would be rounded on its way through a float.

use serde::de::IgnoredAny;
use zaz_config::LogColorConfig;

use crate::ansi;
use crate::logs::sanitize_log_content;

/// The fields that lead a tidied line.
#[derive(Debug, Clone)]
pub(crate) struct JsonFields {
    level: Option<String>,
    message: String,
}

impl JsonFields {
    /// `None` when the settings leave every line as written.
    pub(crate) fn from_config(config: &LogColorConfig) -> Option<Self> {
        if !config.parse_json {
            return None;
        }

        Some(Self {
            level: config.json_level_field.clone(),
            message: config.json_message_field.clone()?,
        })
    }

    /// The level, the message, then every other field in the order of the line. `None` for a
    /// line that is not a JSON object or has no message field. A repeated level or message field
    /// leads with its last value, and the earlier ones stay among the other fields.
    pub(crate) fn tidy(&self, line: &str) -> Option<String> {
        let fields = object_fields(line)?;
        let last = |name: &str| fields.iter().rposition(|(key, _)| key == name);

        let message = last(&self.message)?;
        let level = self
            .level
            .as_deref()
            .and_then(last)
            .filter(|&level| level != message);

        let mut parts = Vec::with_capacity(fields.len());
        for index in level.into_iter().chain([message]) {
            let value = fields[index].1;
            parts.push(match value.chars().next()? {
                '"' => leading(&decode(value)?),
                _ => as_written(value),
            });
        }

        for (index, (key, value)) in fields.iter().enumerate() {
            if index == message || Some(index) == level {
                continue;
            }

            let value = match value.chars().next()? {
                '"' => unambiguous(&decode(value)?),
                _ => as_written(value),
            };
            parts.push(format!("{}={value}", unambiguous(key)));
        }

        Some(parts.join(" "))
    }
}

/// Each key of a line that is one JSON object, with the text of its value.
fn object_fields(line: &str) -> Option<Vec<(String, &str)>> {
    let mut rest = skip_space(skip_space(line).strip_prefix('{')?);
    let mut fields = Vec::new();

    if let Some(after) = rest.strip_prefix('}') {
        return skip_space(after).is_empty().then_some(fields);
    }

    loop {
        let (key, after) = first_value(rest)?;
        let after = skip_space(after).strip_prefix(':')?;
        let (value, after) = first_value(skip_space(after))?;
        fields.push((decode(key)?, value));

        let after = skip_space(after);
        match after.strip_prefix(',') {
            Some(next) => rest = skip_space(next),
            None => {
                let end = after.strip_prefix('}')?;
                return skip_space(end).is_empty().then_some(fields);
            }
        }
    }
}

/// Split `text` after the JSON value it starts with.
fn first_value(text: &str) -> Option<(&str, &str)> {
    let mut values = serde_json::Deserializer::from_str(text).into_iter::<IgnoredAny>();
    values.next()?.ok()?;

    Some(text.split_at(values.byte_offset()))
}

fn skip_space(text: &str) -> &str {
    text.trim_start_matches([' ', '\t', '\n', '\r'])
}

fn decode(string: &str) -> Option<String> {
    serde_json::from_str(string).ok()
}

/// A level or message, which is shown bare. A newline shows as `\n`, and no other control
/// character or escape sequence is left.
fn leading(text: &str) -> String {
    let text = ansi::strip_sgr(&sanitize_log_content(text)).replace('\n', "\\n");

    or_quotes(text.chars().filter(|c| !c.is_control()).collect())
}

/// A key or string value beside other fields. It is quoted where its ends or its `=` would be
/// unclear, which also spells out its control characters.
fn unambiguous(text: &str) -> String {
    let unclear = |c: char| c.is_whitespace() || c.is_control() || matches!(c, '"' | '=');

    let text = if text.is_empty() || text.contains(unclear) {
        serde_json::Value::from(text).to_string()
    } else {
        text.to_string()
    };

    or_quotes(sanitize_log_content(&text))
}

fn or_quotes(text: String) -> String {
    if text.is_empty() {
        "\"\"".to_string()
    } else {
        text
    }
}

/// A number, boolean, null, object or array, with the space outside its strings removed.
fn as_written(value: &str) -> String {
    let mut compact = String::with_capacity(value.len());
    let mut in_string = false;
    let mut escaped = false;

    for c in value.chars() {
        if in_string {
            in_string = escaped || c != '"';
            escaped = !escaped && c == '\\';
        } else if c == '"' {
            in_string = true;
        } else if matches!(c, ' ' | '\t' | '\n' | '\r') {
            continue;
        }

        compact.push(c);
    }

    sanitize_log_content(&compact)
}
