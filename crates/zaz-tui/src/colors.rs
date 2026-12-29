//! How a log line is colored, from the user config's `[log_colors]`.

use crate::ansi;
use crate::daemon::LogSource;
use crate::logs::StoredLog;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use regex::Regex;
use zaz_config::LogColorConfig;

/// The color settings, with every rule compiled once.
#[derive(Debug)]
pub(crate) struct LogColors {
    preserve_ansi: bool,
    rules: Vec<(Regex, Color)>,
}

impl LogColors {
    /// Compile the settings. A rule with a bad pattern or an unknown color is skipped with a
    /// warning, since a user config never blocks startup.
    pub(crate) fn new(config: &LogColorConfig) -> Self {
        let rules = config
            .rules
            .iter()
            .filter_map(|rule| {
                let Some(color) = color_named(&rule.color) else {
                    tracing::warn!(
                        pattern = %rule.pattern,
                        color = %rule.color,
                        "skipping a log color rule with an unknown color"
                    );
                    return None;
                };

                match Regex::new(&rule.pattern) {
                    Ok(regex) => Some((regex, color)),
                    Err(e) => {
                        tracing::warn!(error = %e, "skipping a log color rule with a bad pattern");
                        None
                    }
                }
            })
            .collect();

        Self {
            preserve_ansi: config.preserve_ansi,
            rules,
        }
    }

    /// The line to draw for `log`, after `prefix`.
    pub(crate) fn line(&self, mut prefix: Vec<Span<'static>>, log: &StoredLog) -> Line<'static> {
        if log.source == LogSource::Daemon {
            prefix.push(Span::styled(
                format!("[zaz] {}", log.content),
                Style::default()
                    .fg(Color::Magenta)
                    .add_modifier(Modifier::DIM),
            ));
        } else {
            prefix.extend(self.spans(log.drawn_text()));
        }

        Line::from(prefix)
    }

    /// Text the command colored itself keeps that color. A rule colors only the text it matches,
    /// and where two rules match the same text, the earlier one wins.
    fn spans(&self, content: &str) -> Vec<Span<'static>> {
        let mut spans = ansi::parse_ansi(content).spans;
        if !self.preserve_ansi {
            for span in &mut spans {
                span.style = Style::default();
            }
        }

        // The rules see the text without its escape codes, so a code inside a word hides nothing.
        let text: String = spans.iter().map(|span| span.content.as_ref()).collect();
        let mut colors: Vec<Option<Color>> = vec![None; text.len()];
        let mut matched = false;
        for (regex, color) in &self.rules {
            for found in regex.find_iter(&text) {
                matched = true;
                for slot in &mut colors[found.range()] {
                    slot.get_or_insert(*color);
                }
            }
        }
        if !matched {
            return spans;
        }

        let mut painted = Vec::new();
        let mut start = 0;
        for span in spans {
            let colors = &colors[start..start + span.content.len()];
            start += span.content.len();

            if !matches!(span.style.fg, None | Some(Color::Reset)) {
                painted.push(span);
                continue;
            }

            let mut from = 0;
            for run in colors.chunk_by(|a, b| a == b) {
                let part = span.content[from..from + run.len()].to_string();
                from += run.len();

                let style = match run[0] {
                    Some(color) => span.style.fg(color),
                    None => span.style,
                };
                painted.push(Span::styled(part, style));
            }
        }

        painted
    }
}

fn color_named(name: &str) -> Option<Color> {
    Some(match name.to_ascii_lowercase().as_str() {
        "red" => Color::Red,
        "green" => Color::Green,
        "yellow" => Color::Yellow,
        "blue" => Color::Blue,
        "magenta" => Color::Magenta,
        "cyan" => Color::Cyan,
        "white" => Color::White,
        "gray" => Color::DarkGray,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use zaz_config::ColorRule;

    fn painted(rules: &[(&str, &str)], content: &str) -> Vec<(String, Option<Color>)> {
        let config = LogColorConfig {
            rules: rules
                .iter()
                .map(|(pattern, color)| ColorRule {
                    pattern: pattern.to_string(),
                    color: color.to_string(),
                })
                .collect(),
            ..Default::default()
        };

        LogColors::new(&config)
            .spans(content)
            .into_iter()
            .map(|span| (span.content.to_string(), span.style.fg))
            .collect()
    }

    fn parts(expected: &[(&str, Option<Color>)]) -> Vec<(String, Option<Color>)> {
        expected
            .iter()
            .map(|(text, color)| (text.to_string(), *color))
            .collect()
    }

    /// Catches a split at a byte that is not a character boundary, which would panic the TUI.
    #[test]
    fn a_match_beside_multibyte_text_is_colored_alone() {
        assert_eq!(
            painted(&[("é+", "red")], "→ éé ✓"),
            parts(&[("→ ", None), ("éé", Some(Color::Red)), (" ✓", None)])
        );
    }

    #[test]
    fn the_earlier_rule_wins_where_two_overlap() {
        assert_eq!(
            painted(&[("error", "red"), ("error: disk", "blue")], "error: disk"),
            parts(&[("error", Some(Color::Red)), (": disk", Some(Color::Blue))])
        );
    }

    /// The command colors half of the word, and the rule matches all of it.
    #[test]
    fn a_rule_leaves_the_commands_own_color() {
        assert_eq!(
            painted(&[("error", "red")], "\x1b[34merr\x1b[0mor"),
            parts(&[("err", Some(Color::Blue)), ("or", Some(Color::Red))])
        );
    }

    #[test]
    fn a_bad_rule_is_skipped_and_the_rest_apply() {
        let rules = [("(", "red"), ("ok", "mauve"), ("ok", "green")];

        assert_eq!(painted(&rules, "ok"), parts(&[("ok", Some(Color::Green))]));
    }

    #[test]
    fn an_empty_line_stays_empty() {
        let text: String = painted(&[(".*", "red")], "")
            .into_iter()
            .map(|(text, _)| text)
            .collect();

        assert_eq!(text, "");
    }
}
