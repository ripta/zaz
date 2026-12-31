//! ANSI color code parsing for log display.
//!
//! Converts ANSI escape sequences in log content to ratatui styled spans,
//! enabling proper color rendering in the TUI.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use regex::Regex;
use std::borrow::Cow;
use std::sync::LazyLock;

/// Regex to match ANSI color/style codes (SGR sequences).
/// Matches: ESC[<params>m where params are semicolon-separated numbers. A number can hold its own
/// arguments after colons.
static ANSI_SGR_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[([0-9:;]*)m").unwrap());

/// Parse a string with ANSI codes into styled spans.
///
/// This function converts ANSI SGR (Select Graphic Rendition) escape sequences
/// into ratatui styles. Supported codes:
/// - Reset: 0
/// - Bold: 1, Dim: 2, Italic: 3, Underline: 4
/// - Foreground colors: 30-37 (standard), 90-97 (bright)
/// - Background colors: 40-47 (standard), 100-107 (bright)
/// - Default foreground: 39, Default background: 49
/// - 256-color and truecolor: 38 (foreground) and 48 (background), with `;` or `:` between numbers
///
/// An underline color, 58, is read and not drawn.
///
/// # Example
///
/// ```ignore
/// let line = parse_ansi("\x1b[31mError\x1b[0m: something failed");
/// // Returns a Line with "Error" in red and ": something failed" in default style
/// ```
pub fn parse_ansi(input: &str) -> Line<'static> {
    let mut spans = Vec::new();
    let mut current_style = Style::default();
    let mut last_end = 0;

    for cap in ANSI_SGR_REGEX.captures_iter(input) {
        let full_match = cap.get(0).unwrap();
        let match_start = full_match.start();
        let match_end = full_match.end();

        // Add text before this escape sequence
        if match_start > last_end {
            let text = &input[last_end..match_start];
            if !text.is_empty() {
                spans.push(Span::styled(text.to_string(), current_style));
            }
        }

        // Parse the escape sequence and update style
        let codes = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        current_style = apply_ansi_codes(current_style, codes);

        last_end = match_end;
    }

    // Add remaining text after the last escape sequence
    if last_end < input.len() {
        let text = &input[last_end..];
        if !text.is_empty() {
            spans.push(Span::styled(text.to_string(), current_style));
        }
    }

    // An empty input, or one that holds nothing but codes
    if spans.is_empty() {
        Line::from(strip_sgr(input).into_owned())
    } else {
        Line::from(spans)
    }
}

/// `input` without the color codes that [`parse_ansi`] turns into styles.
pub(crate) fn strip_sgr(input: &str) -> Cow<'_, str> {
    ANSI_SGR_REGEX.replace_all(input, "")
}

/// Apply ANSI SGR codes to a style.
fn apply_ansi_codes(style: Style, codes: &str) -> Style {
    // Empty codes string means reset (ESC[m is equivalent to ESC[0m)
    if codes.is_empty() {
        return Style::default();
    }

    let mut result = style;

    let mut params = codes.split(';');
    while let Some(param) = params.next() {
        if let Some((code, args)) = param.split_once(':') {
            result = apply_colon_code(result, code, args);
            continue;
        }

        let code: u8 = match param.parse() {
            Ok(c) => c,
            Err(_) => continue,
        };

        result = match code {
            38 | 48 | 58 => {
                let color = match params.next() {
                    Some("5") => indexed_color(params.next()),
                    Some("2") => rgb_color([params.next(), params.next(), params.next()]),

                    // How many of the numbers left belong to an unknown mode cannot be known.
                    _ => return result,
                };

                with_extended_color(result, code, color)
            }

            // Reset
            0 => Style::default(),

            // Text attributes
            1 => result.add_modifier(Modifier::BOLD),
            2 => result.add_modifier(Modifier::DIM),
            3 => result.add_modifier(Modifier::ITALIC),
            4 => result.add_modifier(Modifier::UNDERLINED),
            7 => result.add_modifier(Modifier::REVERSED),
            9 => result.add_modifier(Modifier::CROSSED_OUT),

            // Remove attributes
            22 => result.remove_modifier(Modifier::BOLD | Modifier::DIM),
            23 => result.remove_modifier(Modifier::ITALIC),
            24 => result.remove_modifier(Modifier::UNDERLINED),
            27 => result.remove_modifier(Modifier::REVERSED),
            29 => result.remove_modifier(Modifier::CROSSED_OUT),

            // Standard foreground colors (30-37)
            30 => result.fg(Color::Black),
            31 => result.fg(Color::Red),
            32 => result.fg(Color::Green),
            33 => result.fg(Color::Yellow),
            34 => result.fg(Color::Blue),
            35 => result.fg(Color::Magenta),
            36 => result.fg(Color::Cyan),
            37 => result.fg(Color::White),
            39 => result.fg(Color::Reset), // Default foreground

            // Standard background colors (40-47)
            40 => result.bg(Color::Black),
            41 => result.bg(Color::Red),
            42 => result.bg(Color::Green),
            43 => result.bg(Color::Yellow),
            44 => result.bg(Color::Blue),
            45 => result.bg(Color::Magenta),
            46 => result.bg(Color::Cyan),
            47 => result.bg(Color::White),
            49 => result.bg(Color::Reset), // Default background

            // Bright foreground colors (90-97)
            90 => result.fg(Color::DarkGray),
            91 => result.fg(Color::LightRed),
            92 => result.fg(Color::LightGreen),
            93 => result.fg(Color::LightYellow),
            94 => result.fg(Color::LightBlue),
            95 => result.fg(Color::LightMagenta),
            96 => result.fg(Color::LightCyan),
            97 => result.fg(Color::White),

            // Bright background colors (100-107)
            100 => result.bg(Color::DarkGray),
            101 => result.bg(Color::LightRed),
            102 => result.bg(Color::LightGreen),
            103 => result.bg(Color::LightYellow),
            104 => result.bg(Color::LightBlue),
            105 => result.bg(Color::LightMagenta),
            106 => result.bg(Color::LightCyan),
            107 => result.bg(Color::White),

            // Unhandled codes are ignored
            _ => result,
        };
    }

    result
}

/// Apply one code that holds its arguments after colons, as in `38:5:34`.
fn apply_colon_code(style: Style, code: &str, args: &str) -> Style {
    let args: Vec<&str> = args.split(':').collect();

    match (code, args.as_slice()) {
        // The kinds of underline, such as a curly one, are all drawn as a plain one.
        ("4", ["0"]) => style.remove_modifier(Modifier::UNDERLINED),
        ("4", _) => style.add_modifier(Modifier::UNDERLINED),

        ("38" | "48", args) => {
            let color = match *args {
                ["5", index, ..] => indexed_color(Some(index)),

                // The standard puts a color space before the red, and some programs leave it out.
                ["2", red, green, blue] | ["2", _, red, green, blue, ..] => {
                    rgb_color([Some(red), Some(green), Some(blue)])
                }
                _ => None,
            };

            with_extended_color(style, if code == "38" { 38 } else { 48 }, color)
        }

        _ => style,
    }
}

/// `style` with the color of a 38 or 48 code. An underline color, 58, has no place in a style.
fn with_extended_color(style: Style, code: u8, color: Option<Color>) -> Style {
    match (code, color) {
        (38, Some(color)) => style.fg(color),
        (48, Some(color)) => style.bg(color),
        _ => style,
    }
}

fn indexed_color(index: Option<&str>) -> Option<Color> {
    color_number(index?).map(Color::Indexed)
}

fn rgb_color([red, green, blue]: [Option<&str>; 3]) -> Option<Color> {
    Some(Color::Rgb(
        color_number(red?)?,
        color_number(green?)?,
        color_number(blue?)?,
    ))
}

/// A number left out counts as 0, as it does in a terminal.
fn color_number(number: &str) -> Option<u8> {
    if number.is_empty() {
        return Some(0);
    }

    number.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_plain_text() {
        let line = parse_ansi("hello world");
        assert_eq!(line.spans.len(), 1);
        assert_eq!(line.spans[0].content, "hello world");
    }

    #[test]
    fn test_parse_simple_color() {
        let line = parse_ansi("\x1b[31mError\x1b[0m");
        assert_eq!(line.spans.len(), 1);
        assert_eq!(line.spans[0].content, "Error");
        assert_eq!(line.spans[0].style.fg, Some(Color::Red));
    }

    #[test]
    fn test_parse_color_with_text_after() {
        let line = parse_ansi("\x1b[31mError\x1b[0m: something failed");
        assert_eq!(line.spans.len(), 2);
        assert_eq!(line.spans[0].content, "Error");
        assert_eq!(line.spans[0].style.fg, Some(Color::Red));
        assert_eq!(line.spans[1].content, ": something failed");
        assert_eq!(line.spans[1].style.fg, None); // Reset
    }

    #[test]
    fn test_parse_multiple_colors() {
        let line = parse_ansi("\x1b[32mOK\x1b[0m \x1b[33mWARN\x1b[0m \x1b[31mERR\x1b[0m");
        assert_eq!(line.spans.len(), 5); // OK, space, WARN, space, ERR
        assert_eq!(line.spans[0].style.fg, Some(Color::Green));
        assert_eq!(line.spans[2].style.fg, Some(Color::Yellow));
        assert_eq!(line.spans[4].style.fg, Some(Color::Red));
    }

    #[test]
    fn test_parse_bold() {
        let line = parse_ansi("\x1b[1mBold\x1b[0m");
        assert_eq!(line.spans[0].content, "Bold");
        assert!(line.spans[0].style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn test_parse_combined_codes() {
        // Bold red: ESC[1;31m
        let line = parse_ansi("\x1b[1;31mBold Red\x1b[0m");
        assert_eq!(line.spans[0].content, "Bold Red");
        assert_eq!(line.spans[0].style.fg, Some(Color::Red));
        assert!(line.spans[0].style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn test_parse_bright_colors() {
        let line = parse_ansi("\x1b[91mBright Red\x1b[0m");
        assert_eq!(line.spans[0].style.fg, Some(Color::LightRed));
    }

    #[test]
    fn test_parse_background_color() {
        let line = parse_ansi("\x1b[44mBlue BG\x1b[0m");
        assert_eq!(line.spans[0].style.bg, Some(Color::Blue));
    }

    #[test]
    fn test_parse_empty_reset() {
        // ESC[m is equivalent to ESC[0m (reset)
        let line = parse_ansi("\x1b[31mRed\x1b[mNormal");
        assert_eq!(line.spans.len(), 2);
        assert_eq!(line.spans[0].style.fg, Some(Color::Red));
        assert_eq!(line.spans[1].style.fg, None);
    }

    #[test]
    fn test_dim_modifier() {
        let line = parse_ansi("\x1b[2mDim text\x1b[0m");
        assert!(line.spans[0].style.add_modifier.contains(Modifier::DIM));
    }

    #[test]
    fn test_underline() {
        let line = parse_ansi("\x1b[4mUnderlined\x1b[0m");
        assert!(line.spans[0]
            .style
            .add_modifier
            .contains(Modifier::UNDERLINED));
    }

    /// Catches codes that show as text, such as `[31m`, on a line that holds nothing else.
    #[test]
    fn a_line_of_codes_alone_is_empty() {
        assert_eq!(parse_ansi("\x1b[31m\x1b[0m").to_string(), "");
    }

    fn style_of(codes: &str) -> Style {
        parse_ansi(&format!("\x1b[{codes}mtext")).spans[0].style
    }

    /// Catches an argument of an extended color that is read as a code of its own. A `34` there
    /// would turn the text blue, and a `2` would dim it.
    #[test]
    fn an_extended_color_takes_the_numbers_after_it() {
        let plain = Style::default();
        let green = Color::Rgb(10, 200, 10);

        for (codes, expected) in [
            ("38;5;34", plain.fg(Color::Indexed(34))),
            ("48;5;34", plain.bg(Color::Indexed(34))),
            ("38;2;10;200;10", plain.fg(green)),
            ("48;2;10;200;10", plain.bg(green)),
            (
                "1;38;5;34;48;2;10;200;10;4",
                plain
                    .fg(Color::Indexed(34))
                    .bg(green)
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            ),
        ] {
            assert_eq!(style_of(codes), expected, "{codes}");
        }
    }

    /// Catches a code with colons that shows as text, such as `[38:5:34m`.
    #[test]
    fn a_code_with_colons_is_read_as_one_code() {
        let plain = Style::default();
        let green = Color::Rgb(10, 200, 10);

        for (codes, expected) in [
            ("38:5:34", plain.fg(Color::Indexed(34))),
            ("48:2::10:200:10", plain.bg(green)),
            ("38:2:10:200:10", plain.fg(green)),
            (
                "38:5:34;1",
                plain.fg(Color::Indexed(34)).add_modifier(Modifier::BOLD),
            ),
            ("4:3", plain.add_modifier(Modifier::UNDERLINED)),
            ("4;4:0", plain.remove_modifier(Modifier::UNDERLINED)),
        ] {
            let line = parse_ansi(&format!("\x1b[{codes}mtext"));

            assert_eq!(line.to_string(), "text", "{codes}");
            assert_eq!(line.spans[0].style, expected, "{codes}");
        }
    }

    /// Catches the numbers of a color that cannot be drawn being read as other codes.
    #[test]
    fn a_color_that_cannot_be_drawn_changes_nothing() {
        for codes in [
            "38",
            "38;5",
            "38;2;10;4",
            "38;5;300",
            "38;2;1;300;4",
            "38;9;34;1",
            "58;5;34",
            "58;2;10;200;10",
            "38:5",
            "38:2:1:4",
            "38:9:34",
            "58:5:34",
        ] {
            let line = parse_ansi(&format!("\x1b[31;{codes}mtext"));

            assert_eq!(line.to_string(), "text", "{codes}");
            assert_eq!(
                line.spans[0].style,
                Style::default().fg(Color::Red),
                "{codes}"
            );
        }

        let after = style_of("58;5;34;1");
        assert_eq!(after, Style::default().add_modifier(Modifier::BOLD));
    }

    #[test]
    fn test_no_ansi_returns_single_span() {
        let line = parse_ansi("Plain text without any escape codes");
        assert_eq!(line.spans.len(), 1);
        assert_eq!(line.spans[0].content, "Plain text without any escape codes");
    }
}
