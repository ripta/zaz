//! Help overlay for the TUI.
//!
//! Displays keyboard shortcuts and usage information in a modal overlay.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    buffer::Buffer,
    layout::{Alignment, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Widget, Wrap},
    Frame,
};

/// Help text sections.
const HELP_SECTIONS: &[(&str, &[(&str, &str)])] = &[
    (
        "Navigation",
        &[
            ("j/k, ↓/↑", "Move down/up"),
            ("h/l, ←/→", "Move left/right"),
            ("Tab", "Switch focus/pane"),
            ("Shift+Tab", "Previous pane (Multi Pane)"),
            ("g/G", "Go to top/bottom of logs"),
            ("PgUp/PgDn", "Scroll logs by page"),
            ("Ctrl+u", "Scroll logs up half a page"),
            ("Ctrl+d", "Scroll logs down half a page"),
        ],
    ),
    (
        "Actions",
        &[
            ("r", "Restart selected group/process"),
            ("R", "Restart all groups"),
            ("c", "Clear logs"),
            ("F", "Toggle follow mode"),
            ("t", "Toggle full timestamps"),
        ],
    ),
    (
        "Search & Filter",
        &[
            ("/", "Start search"),
            ("f", "Start filter"),
            ("n/N", "Next/previous match"),
            ("Esc", "Clear search/filter"),
        ],
    ),
    (
        "Style",
        &[
            ("F1", "Switch to Full style"),
            ("F2", "Switch to Multi Pane style"),
            ("+/-", "Add/remove panes per page"),
            ("[/]", "Previous/next page"),
        ],
    ),
    (
        "General",
        &[
            ("q", "Quit, leave the daemon running"),
            ("Q", "Quit and stop the daemon"),
            ("Ctrl+C", "Quit, even while typing"),
            ("?", "Toggle this help"),
        ],
    ),
];

/// The width that shows every shortcut on one row, borders included.
const FULL_WIDTH: u16 = 50;

/// How far the help overlay is scrolled.
#[derive(Debug, Clone, Copy, Default)]
pub struct HelpScroll {
    /// The first row shown. The next draw moves an offset past the end back to it.
    offset: u16,
    /// How many rows the last draw had room for.
    page: u16,
}

impl HelpScroll {
    /// Scroll with the keys that scroll the logs. Any other key does nothing.
    pub(crate) fn handle_key(&mut self, key: &KeyEvent) {
        let half = (self.page / 2).max(1);
        let is_ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        self.offset = match key.code {
            KeyCode::Char('d') if is_ctrl => self.offset.saturating_add(half),
            KeyCode::Char('u') if is_ctrl => self.offset.saturating_sub(half),
            KeyCode::Char('j') | KeyCode::Down => self.offset.saturating_add(1),
            KeyCode::Char('k') | KeyCode::Up => self.offset.saturating_sub(1),
            KeyCode::PageDown => self.offset.saturating_add(self.page),
            KeyCode::PageUp => self.offset.saturating_sub(self.page),
            KeyCode::Char('g') => 0,
            KeyCode::Char('G') => u16::MAX,
            _ => self.offset,
        };
    }
}

/// Draw the help overlay, as tall as its content where the screen has room for it.
pub fn draw_help(frame: &mut Frame, scroll: &mut HelpScroll) {
    let area = frame.area();
    let content = Paragraph::new(help_lines()).wrap(Wrap { trim: false });

    let width = (area.width * 80 / 100).clamp(FULL_WIDTH, 80);
    let rows = rows_of(&content, width.min(area.width).saturating_sub(2));
    let overlay_area = centered_rect(width, rows + 2, area);

    scroll.page = overlay_area.height.saturating_sub(2);
    let last_offset = rows.saturating_sub(scroll.page);
    scroll.offset = scroll.offset.min(last_offset);

    // In the border, so that it shows however far the content is scrolled.
    let hint = if last_offset > 0 {
        " ?/Esc: close  j/k: scroll "
    } else {
        " ?/Esc: close "
    };
    let block = Block::default()
        .title(" Help ")
        .title_alignment(Alignment::Center)
        .title_bottom(hint)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));

    frame.render_widget(Clear, overlay_area);
    frame.render_widget(
        content.scroll((scroll.offset, 0)).block(block),
        overlay_area,
    );
}

/// How many rows `content` fills once it is wrapped to `width`.
fn rows_of(content: &Paragraph, width: u16) -> u16 {
    /// Enough for the content on a screen a few cells wide.
    const MOST_ROWS: u16 = 500;

    if width == 0 {
        return 0;
    }

    let area = Rect::new(0, 0, width, MOST_ROWS);
    let mut buffer = Buffer::empty(area);
    content.render(area, &mut buffer);

    (0..MOST_ROWS)
        .rev()
        .find(|&y| (0..width).any(|x| buffer[(x, y)].symbol() != " "))
        .map_or(0, |last| last + 1)
}

fn help_lines() -> Vec<Line<'static>> {
    let mut lines: Vec<Line> = vec![];

    // Title
    lines.push(Line::from(vec![Span::styled(
        "Keyboard Shortcuts",
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )]));
    lines.push(Line::from(""));

    for (section_title, shortcuts) in HELP_SECTIONS {
        // Section header
        lines.push(Line::from(vec![Span::styled(
            format!("  {}", section_title),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )]));

        for (key, description) in *shortcuts {
            lines.push(Line::from(vec![
                Span::styled(format!("    {:12}", key), Style::default().fg(Color::Green)),
                Span::raw(*description),
            ]));
        }

        lines.push(Line::from(""));
    }

    lines
}

/// Create a centered rect within the given area.
fn centered_rect(width: u16, height: u16, area: Rect) -> Rect {
    let x = (area.width.saturating_sub(width)) / 2;
    let y = (area.height.saturating_sub(height)) / 2;

    Rect {
        x: area.x + x,
        y: area.y + y,
        width: width.min(area.width),
        height: height.min(area.height),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{App, Event};

    #[test]
    fn test_centered_rect() {
        let area = Rect::new(0, 0, 100, 50);
        let centered = centered_rect(40, 20, area);

        assert_eq!(centered.x, 30);
        assert_eq!(centered.y, 15);
        assert_eq!(centered.width, 40);
        assert_eq!(centered.height, 20);
    }

    #[test]
    fn test_centered_rect_too_large() {
        let area = Rect::new(0, 0, 40, 20);
        let centered = centered_rect(80, 40, area);

        // Should be clamped to area size
        assert_eq!(centered.width, 40);
        assert_eq!(centered.height, 20);
    }

    fn press(app: &mut App, code: KeyCode) {
        app.handle_event(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }

    fn screen(app: &mut App, width: u16, height: u16) -> String {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|frame| crate::ui::draw(frame, app)).unwrap();
        let buffer = terminal.backend().buffer();

        (0..height)
            .map(|y| {
                let row: String = (0..width).map(|x| buffer[(x, y)].symbol()).collect();
                row + "\n"
            })
            .collect()
    }

    /// Catches a key that is documented and that the help leaves out.
    #[test]
    fn the_help_lists_every_documented_key() {
        /// Keys for typing a pattern, and second keys for `+` and `-` that need no Shift.
        const LEFT_OUT: [&str; 4] = ["Enter", "Backspace", "=", "_"];

        let docs = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/tui.md");
        let docs = std::fs::read_to_string(docs).unwrap();
        let (_, tables) = docs.split_once("\n## Keyboard shortcuts\n").unwrap();
        let (tables, _) = tables.split_once("\n## ").unwrap();
        let documented: Vec<String> = tables
            .lines()
            .filter_map(|line| line.strip_prefix("| `")?.split(" | ").next())
            .flat_map(|cell| cell.split('`').step_by(2))
            .map(|key| key.replace("Page Down", "PgDn").replace("Page Up", "PgUp"))
            .collect();
        assert!(documented.len() > 30, "{documented:?}");

        let listed: Vec<&str> = HELP_SECTIONS
            .iter()
            .flat_map(|(_, shortcuts)| *shortcuts)
            .flat_map(|(key, _)| match *key {
                "/" => vec!["/"],
                keys => keys.split(['/', ',', ' ']).collect(),
            })
            .collect();
        let missing: Vec<&String> = documented
            .iter()
            .filter(|key| !listed.contains(&key.as_str()) && !LEFT_OUT.contains(&key.as_str()))
            .collect();

        assert!(missing.is_empty(), "not in the help: {missing:?}");
    }

    /// Catches a scroll that runs past the end, where the first keys back up would do nothing.
    #[test]
    fn the_help_scrolls_from_end_to_end_with_the_log_keys() {
        let mut app = App::default();
        press(&mut app, KeyCode::Char('?'));
        let top = screen(&mut app, 80, 24);

        press(&mut app, KeyCode::Char('G'));
        let bottom = screen(&mut app, 80, 24);
        assert!(bottom.contains("Toggle this help"), "{bottom}");
        press(&mut app, KeyCode::PageDown);
        assert_eq!(screen(&mut app, 80, 24), bottom);

        press(&mut app, KeyCode::Char('k'));
        assert_ne!(screen(&mut app, 80, 24), bottom);
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(screen(&mut app, 80, 24), top);

        press(&mut app, KeyCode::Char('G'));
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('?'));
        assert_eq!(screen(&mut app, 80, 24), top, "opened again");
    }

    /// Catches help that a short or narrow terminal cuts off, and one that does not say how to
    /// leave it.
    #[test]
    fn every_shortcut_can_be_reached_on_any_screen() {
        for (width, height) in [(80, 24), (80, 43), (80, 44), (200, 60), (50, 12), (30, 24)] {
            let mut app = App::default();
            press(&mut app, KeyCode::Char('?'));

            let mut seen = String::new();
            for _ in 0..100 {
                let shown = screen(&mut app, width, height);
                assert!(shown.contains("Esc"), "{width}x{height}:\n{shown}");
                seen += &shown;
                press(&mut app, KeyCode::Char('j'));
            }

            for (section, shortcuts) in HELP_SECTIONS {
                assert!(seen.contains(section), "{width}x{height}: {section}");
                for (key, _) in *shortcuts {
                    let entry = format!("    {key} ");
                    assert!(seen.contains(&entry), "{width}x{height}: {key}");
                }
            }
        }
    }
}
