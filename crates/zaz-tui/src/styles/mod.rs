//! Extensible style system for the TUI.
//!
//! This module provides a trait-based architecture for rendering different
//! TUI styles. New styles can be added by implementing the `StyleRenderer` trait.
//!
//! # Architecture
//!
//! Each style is responsible for:
//! - Drawing the UI (`draw`)
//! - Handling all keyboard input (`handle_key`)
//! - Managing its own state (scroll positions, selection, etc.)
//!
//! The `App` struct delegates input handling to the active style via the
//! `handle_key` method, allowing each style to have completely different
//! behavior for the same keys.

mod full;
mod multi_pane;

pub use full::FullStyle;
pub use multi_pane::MultiPaneStyle;

use crate::app::App;
use crate::daemon::ClientCommand;
use crossterm::event::KeyEvent;
use ratatui::{layout::Rect, Frame};

/// Layout information for a single pane in the TUI.
#[derive(Debug, Clone)]
pub struct PaneLayout {
    /// The rectangular area for this pane.
    pub area: Rect,
    /// The process name associated with this pane (if any).
    pub process: Option<String>,
    /// Whether this pane is currently focused.
    pub focused: bool,
}

/// Information about the currently selected process.
#[derive(Debug, Clone)]
pub struct SelectedProcess {
    /// The group name containing this process.
    pub group: String,
    /// The process name.
    pub process: String,
    /// Whether this is a group (vs individual task/daemon).
    pub is_group: bool,
}

/// Result of handling a key event.
#[derive(Debug, Clone)]
pub enum KeyResult {
    /// Key was handled, no further action needed.
    Handled,
    /// Key was not handled, try default handlers.
    NotHandled,
    /// Request to restart the selected process.
    Restart(SelectedProcess),
    /// Request to restart all groups.
    RestartAll,
    /// Request to send a command to the daemon.
    Command(ClientCommand),
    /// Request to set a status message.
    SetStatus(String),
    /// Request to set an error message.
    SetError(String),
}

/// Trait for rendering a TUI style.
///
/// Implement this trait to add a new display style to the TUI.
/// Each style is responsible for:
/// - Drawing the complete UI
/// - Handling all keyboard input (navigation, actions, etc.)
/// - Managing scroll state for its panes
///
/// # Required Methods
///
/// - `draw`: Render the UI for this style
/// - `handle_key`: Process keyboard input
/// - `name`: Return the style name for display
///
/// # State Management
///
/// Styles should use `App` fields for state:
/// - `selected_item`: Selection index for Full style's groups tree
/// - `selected_pane`: Selection index for Multi Pane style's panes
/// - `pane_anchor`: Per-pane number of the top line for Multi Pane style
/// - `log_anchor`: Number of the top line of the combined log for Full style
/// - `focus`: Which element is focused
pub trait StyleRenderer: Send + Sync {
    /// Draw the complete UI for this style.
    ///
    /// This method should render all UI elements including:
    /// - Main content area (groups tree, panes, logs)
    /// - Status bar
    /// - Any style-specific overlays
    fn draw(&self, frame: &mut Frame, app: &mut App);

    /// Handle a key press.
    ///
    /// This is the main entry point for all keyboard input when this style
    /// is active. The style should handle:
    /// - Navigation (j/k, arrows, Tab, etc.)
    /// - Actions (r for restart, c for clear, etc.)
    /// - Scrolling (g/G, PgUp/PgDn, Ctrl+d/u)
    /// - Mode switching (handled by App, but style can request it)
    ///
    /// Returns `KeyResult` indicating what happened:
    /// - `Handled`: Key was processed, no further action
    /// - `NotHandled`: Key was not recognized, try default handlers
    /// - `Restart(process)`: Request to restart a process
    /// - `Command(cmd)`: Send a command to the daemon
    fn handle_key(&self, app: &mut App, key: KeyEvent) -> KeyResult;

    /// Get the display name of this style.
    fn name(&self) -> &'static str;

    /// Calculate the layout of panes for the given area and task count.
    ///
    /// Returns a list of `PaneLayout` structs describing each pane's position.
    /// This is primarily used for testing and introspection.
    fn calculate_layout(&self, area: Rect, task_count: usize) -> Vec<PaneLayout>;

    /// Get information about the currently selected process.
    ///
    /// Returns `None` if nothing is selected or the selection is invalid.
    fn get_selected_process(&self, app: &App) -> Option<SelectedProcess>;

    /// Called when the style becomes active.
    ///
    /// Use this to initialize style-specific state.
    fn on_activate(&self, _app: &mut App) {}

    /// Get the total number of log lines visible in the current view.
    ///
    /// Used for calculating scroll limits. Returns (visible_height, total_lines).
    fn log_dimensions(&self, app: &App) -> (usize, usize) {
        (20, app.logs.log_total("*")) // Default: 20 visible lines
    }
}

/// Get a renderer for the specified style.
pub fn get_renderer(style: crate::app::TuiStyle) -> Box<dyn StyleRenderer> {
    match style {
        crate::app::TuiStyle::Full => Box::new(FullStyle),
        crate::app::TuiStyle::MultiPane => Box::new(MultiPaneStyle),
    }
}

/// Fixtures the render tests of the styles share.
#[cfg(test)]
mod testing {
    use super::StyleRenderer;
    use crate::app::App;

    /// The screen a style draws, one string for each row.
    pub(super) fn screen(style: &(impl StyleRenderer + ?Sized), app: &mut App) -> String {
        let backend = ratatui::backend::TestBackend::new(150, 20);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|frame| style.draw(frame, app)).unwrap();

        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// A group whose task and service are both owed a restart.
    pub(super) fn owing(reason: &str) -> App {
        let mut app = App::default();
        let service = zaz_daemon::ProcessState {
            name: "db".to_string(),
            status: zaz_daemon::ProcessStatus::Starting,
            pid: Some(99),
            restart_owed: Some(reason.to_string()),
            ..Default::default()
        };
        let task = zaz_daemon::ProcessState {
            name: "seed".to_string(),
            restart_owed: Some(reason.to_string()),
            ..Default::default()
        };
        let group = zaz_daemon::GroupState {
            name: "g".to_string(),
            tasks: vec![task],
            services: vec![service],
            ..Default::default()
        };
        app.state.groups.insert("g".to_string(), group);

        app
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::TuiStyle;
    use crate::daemon::{NumberedLogLine, ReadMode};
    use ratatui::style::Color;

    #[test]
    fn test_get_renderer_full() {
        let renderer = get_renderer(TuiStyle::Full);
        assert_eq!(renderer.name(), "Full");
    }

    #[test]
    fn test_get_renderer_multi_pane() {
        let renderer = get_renderer(TuiStyle::MultiPane);
        assert_eq!(renderer.name(), "Multi Pane");
    }

    #[test]
    fn test_pane_layout() {
        let layout = PaneLayout {
            area: Rect::new(0, 0, 80, 24),
            process: Some("server".to_string()),
            focused: true,
        };
        assert!(layout.focused);
        assert_eq!(layout.process, Some("server".to_string()));
    }

    #[test]
    fn test_selected_process() {
        let selected = SelectedProcess {
            group: "backend".to_string(),
            process: "server".to_string(),
            is_group: false,
        };
        assert_eq!(selected.group, "backend");
        assert_eq!(selected.process, "server");
        assert!(!selected.is_group);
    }

    /// The foreground color of the first cell of `text` on the screen a style draws.
    fn color_of(style: TuiStyle, log_colors: zaz_config::LogColorConfig, text: &str) -> Color {
        let user_config = zaz_config::UserConfig {
            log_colors,
            ..Default::default()
        };
        let mut app = App::new(
            style,
            user_config,
            "zaz.toml".to_string(),
            crate::SuggestedCommands::default(),
        );
        app.state.groups.insert(
            "g".to_string(),
            zaz_daemon::GroupState {
                name: "g".to_string(),
                services: vec![zaz_daemon::ProcessState {
                    name: "p".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let line = zaz_daemon::LogLine::stdout("p", "\x1b[34mBLUE\x1b[0m then ERROR here");
        let numbered = crate::daemon::NumberedLogLine {
            number: 1,
            line: line.into(),
        };
        app.logs.apply_follow(vec![numbered], 0);

        let backend = ratatui::backend::TestBackend::new(150, 20);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| get_renderer(style).draw(frame, &mut app))
            .unwrap();
        let buffer = terminal.backend().buffer();

        (0..buffer.area.height)
            .find_map(|y| {
                let row: Vec<&str> = (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect();
                let x = (0..row.len()).find(|&x| row[x..].concat().starts_with(text))?;

                Some(buffer[(x as u16, y)].fg)
            })
            .unwrap_or_else(|| panic!("{text:?} is not on the {style:?} screen"))
    }

    /// Catches a style that skips the rules or the ANSI setting, which each style once read for
    /// itself.
    #[test]
    fn every_style_follows_the_log_colors() {
        for style in [TuiStyle::Full, TuiStyle::MultiPane] {
            let defaults = zaz_config::LogColorConfig::default;
            let no_ansi = || zaz_config::LogColorConfig {
                preserve_ansi: false,
                ..defaults()
            };

            assert_eq!(
                color_of(style, defaults(), "BLUE"),
                Color::Blue,
                "{style:?}"
            );
            assert_eq!(
                color_of(style, defaults(), "ERROR"),
                Color::Red,
                "{style:?}"
            );
            assert_eq!(
                color_of(style, defaults(), "here"),
                Color::Reset,
                "{style:?}"
            );
            assert_eq!(
                color_of(style, no_ansi(), "BLUE"),
                Color::Reset,
                "{style:?}"
            );
            assert_eq!(color_of(style, no_ansi(), "ERROR"), Color::Red, "{style:?}");
        }
    }

    /// One log line as a style draws it.
    #[derive(Debug)]
    struct Row {
        text: String,
        color: Color,
        highlighted: bool,
    }

    fn json_colors(level: &str, message: &str) -> zaz_config::LogColorConfig {
        zaz_config::LogColorConfig {
            parse_json: true,
            json_level_field: Some(level.to_string()),
            json_message_field: Some(message.to_string()),
            ..Default::default()
        }
    }

    /// An app with one process `p`, holding `lines` as they come from the daemon in `mode`.
    fn app_with(
        style: TuiStyle,
        log_colors: zaz_config::LogColorConfig,
        mode: ReadMode,
        lines: &[&str],
    ) -> App {
        let user_config = zaz_config::UserConfig {
            log_colors,
            ..Default::default()
        };
        let mut app = App::new(
            style,
            user_config,
            "zaz.toml".to_string(),
            crate::SuggestedCommands::default(),
        );
        app.state.groups.insert(
            "g".to_string(),
            zaz_daemon::GroupState {
                name: "g".to_string(),
                services: vec![zaz_daemon::ProcessState {
                    name: "p".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        app.logs.set_mode(mode);

        let lines = lines.iter().map(|l| zaz_daemon::LogLine::stdout("p", *l));
        match mode {
            ReadMode::Numbered => {
                let numbered = lines
                    .zip(1..)
                    .map(|(line, number)| NumberedLogLine {
                        number,
                        line: line.into(),
                    })
                    .collect();
                app.logs.apply_follow(numbered, 0);
            }
            ReadMode::Legacy => lines.for_each(|line| app.logs.push(line.into())),
        }

        app
    }

    /// The log lines on the screen, without their timestamp and process name.
    fn rows(app: &mut App) -> Vec<Row> {
        let style = app.style;
        let backend = ratatui::backend::TestBackend::new(200, 30);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| get_renderer(style).draw(frame, app))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let timestamp = regex::Regex::new(r"\d\d:\d\d:\d\d (\[p\] )?").unwrap();

        (0..buffer.area.height)
            .filter_map(|y| {
                let row: String = (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect();
                let start = timestamp.find(&row)?.end();
                let text = row[start..].split('│').next().unwrap().trim_end();
                // Every cell before the text holds one character.
                let cell = &buffer[(row[..start].chars().count() as u16, y)];

                Some(Row {
                    text: text.to_string(),
                    color: cell.fg,
                    highlighted: cell.modifier.contains(ratatui::style::Modifier::REVERSED),
                })
            })
            .collect()
    }

    fn texts(app: &mut App) -> Vec<String> {
        rows(app).into_iter().map(|row| row.text).collect()
    }

    const STYLES: [TuiStyle; 2] = [TuiStyle::Full, TuiStyle::MultiPane];
    const MODES: [ReadMode; 2] = [ReadMode::Numbered, ReadMode::Legacy];

    const DISK_FULL: &str = r#"{"level":"error","message":"disk full","path":"/var"}"#;

    /// Catches a style or a read mode that draws the line as written while JSON parsing is on.
    #[test]
    fn a_json_line_is_drawn_tidied() {
        for style in STYLES {
            for mode in MODES {
                let colors = json_colors("level", "message");
                let mut app = app_with(style, colors, mode, &[DISK_FULL]);

                assert_eq!(
                    texts(&mut app),
                    ["error disk full path=/var"],
                    "{style:?} {mode:?}"
                );
            }
        }
    }

    /// Catches a page read, which stores its lines apart from the follow read, skipping the
    /// parsing.
    #[test]
    fn a_json_line_from_an_offset_page_is_drawn_tidied() {
        let colors = json_colors("level", "message");
        let mut app = app_with(TuiStyle::Full, colors, ReadMode::Legacy, &[]);
        let line = zaz_daemon::LogLine::stdout("p", DISK_FULL);
        app.logs.insert_page("*", 0, vec![line.into()], 1);

        assert_eq!(texts(&mut app), ["error disk full path=/var"]);
    }

    #[test]
    fn the_level_and_message_come_from_the_configured_fields() {
        let line = r#"{"text":"boot","msg":"other","severity":"info"}"#;
        let colors = json_colors("severity", "text");
        let mut app = app_with(TuiStyle::Full, colors, ReadMode::Numbered, &[line]);

        assert_eq!(texts(&mut app), ["info boot msg=other"]);
    }

    /// Catches a line that loses text because it only looks like a JSON log.
    #[test]
    fn a_line_without_an_object_or_a_message_shows_as_it_is() {
        let lines = [
            "plain text",
            r#"["msg","an array"]"#,
            r#"{"level":"info","other":1}"#,
            r#"{"msg":"x"} trailing"#,
            r#"{"msg":"cut off""#,
            r#"{"msg":"a","k":01}"#,
            r#"{"msg":"no level","a":1}"#,
        ];
        let colors = json_colors("level", "msg");
        let mut app = app_with(TuiStyle::Full, colors, ReadMode::Numbered, &lines);

        let mut expected = lines.map(str::to_string);
        expected[6] = "no level a=1".to_string();
        assert_eq!(texts(&mut app), expected);
    }

    #[test]
    fn a_json_line_is_drawn_as_written_while_parsing_is_off() {
        let mut app = app_with(
            TuiStyle::Full,
            zaz_config::LogColorConfig::default(),
            ReadMode::Numbered,
            &[DISK_FULL],
        );

        assert_eq!(texts(&mut app), [DISK_FULL]);
    }

    /// Catches a value that reads as two fields, or as none.
    #[test]
    fn an_ambiguous_key_or_value_is_quoted() {
        let line = r#"{"msg":"","sp":"a b","q":"say\"hi","eq":"k=v","empty":"","n":null,"t":true,"s":"plain","my key":1}"#;
        let colors = json_colors("level", "msg");
        let mut app = app_with(TuiStyle::Full, colors, ReadMode::Numbered, &[line]);

        assert_eq!(
            texts(&mut app),
            [r#""" sp="a b" q="say\"hi" eq="k=v" empty="" n=null t=true s=plain "my key"=1"#]
        );
    }

    /// Catches fields that are sorted, merged by key, or rounded through a float.
    #[test]
    fn fields_keep_their_order_their_duplicates_and_their_numbers() {
        let line = r#"{"z":12345678901234567890123,"msg":"m","obj": {"b": [1, 2.50, "x \" y"], "a": {}},"a":1e400,"a":-0.0}"#;
        let colors = json_colors("level", "msg");
        let mut app = app_with(TuiStyle::Full, colors, ReadMode::Numbered, &[line]);

        assert_eq!(
            texts(&mut app),
            [r#"m z=12345678901234567890123 obj={"b":[1,2.50,"x \" y"],"a":{}} a=1e400 a=-0.0"#]
        );
    }

    /// Catches a decoded string that moves the cursor, recolors the screen, or breaks the row.
    #[test]
    fn control_characters_in_a_json_string_stay_off_the_terminal() {
        let line = r#"{"msg":"one\ntwo\u001b[2J\u001b[31mred\u001b","k":"a\nb","bell":"x\u0007","bidi":"a\u202eb"}"#;
        let colors = json_colors("level", "msg");
        let mut app = app_with(TuiStyle::Full, colors, ReadMode::Numbered, &[line]);

        let rows = rows(&mut app);
        assert_eq!(
            rows[0].text,
            r#"one\ntwored k="a\nb" bell="x\u0007" bidi=ab"#
        );
        assert_eq!(rows[0].color, Color::Reset);
    }

    #[test]
    fn a_rule_colors_the_tidied_text() {
        let colors = zaz_config::LogColorConfig {
            rules: vec![zaz_config::ColorRule {
                pattern: "^error disk".to_string(),
                color: "blue".to_string(),
            }],
            ..json_colors("level", "message")
        };

        for style in STYLES {
            let mut app = app_with(style, colors.clone(), ReadMode::Numbered, &[DISK_FULL]);

            assert_eq!(rows(&mut app)[0].color, Color::Blue, "{style:?}");
        }
    }

    /// An app that holds `lines` of the process `p`, each with whether it is continued.
    fn app_with_pieces(style: TuiStyle, mode: ReadMode, lines: &[(&str, bool)]) -> App {
        let mut app = app_with(style, json_colors("level", "message"), mode, &[]);
        let lines = lines
            .iter()
            .map(|(text, continued)| {
                zaz_daemon::LogLine::stdout("p", *text).with_continued(*continued)
            })
            .map(crate::daemon::LogLine::from);

        match mode {
            ReadMode::Numbered => {
                let numbered = lines
                    .zip(1..)
                    .map(|(line, number)| NumberedLogLine { number, line })
                    .collect();
                app.logs.apply_follow(numbered, 0);
            }
            ReadMode::Legacy => lines.for_each(|line| app.logs.push(line)),
        }

        app
    }

    /// Catches a piece that looks like a line of its own, or whose text moves off the column of the
    /// other lines. The mark is a character, so it does not depend on color.
    #[test]
    fn a_continued_piece_has_a_mark_in_place_of_its_timestamp() {
        let pieces = [("start", false), ("rest", true), ("next", false)];
        let time = regex::Regex::new(r"\d\d:\d\d:\d\d").unwrap();
        let date = regex::Regex::new(r"\d{4}-\d\d-\d\d").unwrap();

        for style in STYLES {
            for mode in MODES {
                for full in [false, true] {
                    let mut app = app_with_pieces(style, mode, &pieces);
                    app.show_full_timestamp = full;

                    let screen = super::testing::screen(&*get_renderer(style), &mut app);
                    let row = |text: &str| screen.lines().find(|row| row.contains(text)).unwrap();
                    let column = |text: &str| {
                        let row = row(text);
                        row[..row.find(text).unwrap()].chars().count()
                    };

                    let name = if style == TuiStyle::Full { "[p] " } else { "" };
                    let context = format!("{style:?} {mode:?} {full}\n{screen}");
                    assert!(
                        row("rest").contains(&format!(" \u{21b3} {name}rest")),
                        "{context}"
                    );
                    assert!(!time.is_match(row("rest")), "{context}");
                    assert!(!date.is_match(row("rest")), "{context}");
                    assert!(time.is_match(row("next")), "{context}");
                    assert_eq!(date.is_match(row("next")), full, "{context}");
                    assert_eq!(screen.matches('\u{21b3}').count(), 1, "{context}");
                    assert_eq!(column("rest"), column("start"), "{context}");
                    assert!(screen.contains("(1-3/3)"), "{context}");
                }
            }
        }
    }

    /// Search and filter look at one piece at a time, so a match across a cut is missed.
    #[test]
    fn a_filter_and_a_search_look_at_each_piece_alone() {
        let pieces = [("one tw", false), ("o three", true)];

        for style in STYLES {
            for mode in MODES {
                let mut app = app_with_pieces(style, mode, &pieces);
                let name = if style == TuiStyle::Full { "*" } else { "p" };

                for (pattern, matches) in [("one", 1), ("three", 1), ("^o", 2), ("two", 0)] {
                    app.logs.set_filter(pattern).unwrap();
                    assert_eq!(app.logs.log_total(name), matches, "{mode:?} {pattern}");
                }
            }
        }
    }

    /// Catches the rest of a line that is tidied because it happens to be JSON of its own.
    #[test]
    fn a_continued_piece_is_not_read_as_json() {
        for mode in MODES {
            let pieces = [("cut [1,", false), (DISK_FULL, true), (DISK_FULL, false)];
            let mut app = app_with_pieces(TuiStyle::Full, mode, &pieces);

            let screen = super::testing::screen(&FullStyle, &mut app);

            assert!(
                screen.contains(&format!("[p] {DISK_FULL}")),
                "{mode:?}\n{screen}"
            );
            assert!(
                screen.contains("[p] error disk full path=/var"),
                "{mode:?}\n{screen}"
            );
        }
    }

    const MIXED: [&str; 3] = [DISK_FULL, "\x1b[31merror\x1b[0m: net down", "plain ok"];

    /// Catches a filter that looks at the line as written and not at the text on the screen.
    #[test]
    fn a_filter_matches_the_text_on_the_screen() {
        let cases: [(&str, &[&str]); 5] = [
            ("^error disk", &["error disk full path=/var"]),
            ("error: net", &["error: net down"]),
            ("^error", &["error disk full path=/var", "error: net down"]),
            (r#"\{""#, &[]),
            ("31", &[]),
        ];

        for style in STYLES {
            for mode in MODES {
                let colors = json_colors("level", "message");
                let mut app = app_with(style, colors, mode, &MIXED);

                for (pattern, expected) in cases {
                    app.logs.set_filter(pattern).unwrap();

                    assert_eq!(texts(&mut app), expected, "{style:?} {mode:?} {pattern}");

                    let name = if style == TuiStyle::Full { "*" } else { "p" };
                    assert_eq!(app.logs.log_total(name), expected.len());
                }
            }
        }
    }

    #[test]
    fn a_search_highlights_the_text_on_the_screen() {
        let cases: [(&str, [bool; 3]); 4] = [
            ("^error", [true, true, false]),
            ("error: net", [false, true, false]),
            (r#"\{""#, [false; 3]),
            ("31", [false; 3]),
        ];

        for style in STYLES {
            for mode in MODES {
                let colors = json_colors("level", "message");
                let mut app = app_with(style, colors, mode, &MIXED);

                for (pattern, expected) in cases {
                    app.logs.start_search(pattern).unwrap();

                    let highlighted: Vec<bool> =
                        rows(&mut app).iter().map(|row| row.highlighted).collect();
                    assert_eq!(highlighted, expected, "{style:?} {mode:?} {pattern}");
                }
            }
        }
    }

    /// Press each key of `keys`, with `\n` for Enter.
    fn press(app: &mut App, keys: &str) {
        use crate::events::Event;
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        for key in keys.chars() {
            let code = match key {
                '\n' => KeyCode::Enter,
                key => KeyCode::Char(key),
            };
            app.handle_event(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
        }
    }

    /// Catches a search that only highlights, and leaves the view where it is.
    #[test]
    fn the_search_keys_jump_from_match_to_match() {
        let mut lines: Vec<String> = (0..100).map(|n| format!("line {n}")).collect();
        lines[3] = "needle one".to_string();
        lines[50] = "needle two".to_string();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();

        for style in STYLES {
            for mode in MODES {
                let defaults = zaz_config::LogColorConfig::default();
                let mut app = app_with(style, defaults, mode, &lines);
                assert!(!texts(&mut app).iter().any(|row| row.contains("needle")));

                for (keys, top) in [
                    ("/needle\n", "needle one"),
                    ("n", "needle two"),
                    ("n", "needle one"),
                    ("N", "needle two"),
                    ("N", "needle one"),
                ] {
                    press(&mut app, keys);
                    assert_eq!(texts(&mut app)[0], top, "{style:?} {mode:?} {keys:?}");
                }
            }
        }
    }

    /// Catches a filter or a search that sees the color codes the screen hides, with every
    /// setting at its default.
    #[test]
    fn color_codes_are_hidden_from_filter_and_search() {
        let line = "\x1b[31merror\x1b[0m: disk full";
        let cases = [("error: disk", true), ("^error", true), ("31", false)];

        for style in STYLES {
            for mode in MODES {
                let defaults = zaz_config::LogColorConfig::default();
                let mut app = app_with(style, defaults, mode, &[line]);

                for (pattern, matches) in cases {
                    app.logs.start_search(pattern).unwrap();
                    assert_eq!(
                        rows(&mut app)[0].highlighted,
                        matches,
                        "search {style:?} {mode:?} {pattern}"
                    );
                    app.logs.clear_search();

                    app.logs.set_filter(pattern).unwrap();
                    assert_eq!(
                        !texts(&mut app).is_empty(),
                        matches,
                        "filter {style:?} {mode:?} {pattern}"
                    );
                    app.logs.clear_filter();
                }
            }
        }
    }
}
