//! UI rendering.
//!
//! This module provides the main UI drawing function that delegates to
//! style-specific renderers. It also handles overlays like input prompts
//! and help screens.

use crate::app::{App, InputMode};
use crate::styles::get_renderer;
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Padding, Paragraph},
    Frame,
};
use zaz_daemon::{DaemonState, DaemonStatus, MemberState};

/// Draw the main UI.
///
/// This function:
/// 1. Delegates to the active style's renderer for the main UI
/// 2. Draws input overlays (filter/search) if in input mode
/// 3. Draws the help overlay if showing
pub fn draw(frame: &mut Frame, app: &mut App) {
    // Delegate to the active style's renderer
    let renderer = get_renderer(app.style);
    renderer.draw(frame, app);

    // The default state reads as starting, so only a daemon that has actually reported gets one.
    if app.is_connected() {
        if let Some(banner) = daemon_banner(&app.state, &app.commands.reload) {
            draw_daemon_banner(frame, &banner);
        }
    }

    if let Some(reason) = &app.refusal {
        draw_refusal(frame, reason);
    }

    // Draw input overlay if in input mode
    match app.input_mode {
        InputMode::Filter => draw_input_overlay(frame, "Filter: ", &app.filter_input),
        InputMode::Search => draw_input_overlay(frame, "Search: ", &app.search_input),
        InputMode::Normal => {}
    }

    // Draw help overlay if showing
    if app.show_help {
        crate::help::draw_help(frame, &mut app.help_scroll);
    }
}

/// A line the TUI shows while the daemon has not finished loading its config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonBanner {
    pub text: String,
    pub is_error: bool,
}

/// The banner for a daemon that is still starting, whose first load failed, that watches no file,
/// whose last environment refresh failed, or that waits for the system to set up a file watch.
///
/// A daemon that is running cleanly, or one that is shutting down, needs none. `reload_command` is
/// [`SuggestedCommands::reload`](crate::SuggestedCommands::reload).
pub fn daemon_banner(state: &DaemonState, reload_command: &str) -> Option<DaemonBanner> {
    if let Some(error) = &state.load_error {
        let first_line = error.message.lines().next().unwrap_or_default();

        return Some(DaemonBanner {
            text: format!(
                "Config failed to load [{}]: {} Fix it and run {reload_command}.",
                error.code, first_line
            ),
            is_error: true,
        });
    }

    if state.status == DaemonStatus::Starting {
        return Some(DaemonBanner {
            text: "Daemon is loading its configuration...".to_string(),
            is_error: false,
        });
    }

    watch_error_banner(state)
        .or_else(|| refresh_error_banner(state))
        .or_else(|| pending_watch_banner(state))
}

fn watch_error_banner(state: &DaemonState) -> Option<DaemonBanner> {
    let (name, error) = own_or_member(state, state.watch_error.as_ref(), |member| {
        member.watch_error.as_ref()
    })?;
    let first_line = error.message.lines().next().unwrap_or_default();

    Some(DaemonBanner {
        text: format!("No save is noticed: {name}{first_line} Still trying to watch files again."),
        is_error: true,
    })
}

fn pending_watch_banner(state: &DaemonState) -> Option<DaemonBanner> {
    let (name, pending) = own_or_member(state, state.pending_watches.first(), |member| {
        member.pending_watches.first()
    })?;
    let doing = if pending.is_ending {
        "ending"
    } else {
        "setting up"
    };

    Some(DaemonBanner {
        text: format!(
            "{name}Still {doing} the file watch of {}. Saves may be noticed late.",
            pending.dir
        ),
        is_error: false,
    })
}

/// What the daemon itself reports, or the first member of a workspace that reports it, with the
/// member's name to put in front.
fn own_or_member<'a, T>(
    state: &'a DaemonState,
    own: Option<&'a T>,
    of_member: impl Fn(&'a MemberState) -> Option<&'a T>,
) -> Option<(String, &'a T)> {
    own.map(|found| (String::new(), found)).or_else(|| {
        state
            .members
            .iter()
            .find_map(|member| Some((format!("{}: ", member.member), of_member(member)?)))
    })
}

fn refresh_error_banner(state: &DaemonState) -> Option<DaemonBanner> {
    state.env_refresh_error.as_ref().map(|error| {
        let first_line = error.message.lines().next().unwrap_or_default();
        let others: Vec<String> = state
            .member_refresh_errors
            .iter()
            .map(|m| format!("{} [{}]", m.member, m.error.code))
            .collect();
        let detail = if others.len() > 1 {
            format!(" Failing members: {}.", others.join(", "))
        } else {
            String::new()
        };

        DaemonBanner {
            text: format!(
                "Environment refresh failed [{}]: {}{} Still running on the previous environment.",
                error.code, first_line, detail
            ),
            is_error: true,
        }
    })
}

/// Draw why zaz will not connect, in a box over the middle of the screen. The whole reason has to
/// show, since its end says what to do.
fn draw_refusal(frame: &mut Frame, reason: &str) {
    let screen = frame.area();
    let width = screen.width.min(72);
    let text = wrap_words(reason, usize::from(width.saturating_sub(4)));
    let height = screen.height.min(text.len() as u16 + 2);

    let area = Rect {
        x: screen.x + (screen.width - width) / 2,
        y: screen.y + (screen.height - height) / 2,
        width,
        height,
    };
    let block = Block::default()
        .title(" Not connected ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Red))
        .padding(Padding::horizontal(1));
    let lines: Vec<Line> = text.into_iter().map(Line::from).collect();

    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

/// Break `text` into lines of at most `width` characters, at spaces where it can. A word longer
/// than a line, such as a deep path, is cut.
fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();

    for word in text.split_whitespace() {
        let mut rest: Vec<char> = word.chars().collect();

        if !line.is_empty() && line.chars().count() + 1 + rest.len() > width {
            lines.push(std::mem::take(&mut line));
        }
        while rest.len() > width {
            lines.push(rest.drain(..width).collect());
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.extend(rest);
    }

    if !line.is_empty() {
        lines.push(line);
    }

    lines
}

/// Draw the daemon banner on the bottom row.
fn draw_daemon_banner(frame: &mut Frame, banner: &DaemonBanner) {
    let area = frame.area();
    if area.height == 0 {
        return;
    }

    let row = Rect {
        x: area.x,
        y: area.y + area.height - 1,
        width: area.width,
        height: 1,
    };
    let color = if banner.is_error {
        Color::Red
    } else {
        Color::Yellow
    };

    frame.render_widget(Clear, row);
    frame.render_widget(
        Paragraph::new(Span::styled(
            banner.text.clone(),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )),
        row,
    );
}

/// Draw the input overlay for filter/search mode.
fn draw_input_overlay(frame: &mut Frame, prompt: &str, input: &str) {
    let area = frame.area();
    let input_area = Rect {
        x: area.x + 1,
        y: area.height.saturating_sub(3),
        width: area.width.saturating_sub(2),
        height: 3,
    };

    let paragraph = Paragraph::new(format!("{}{}_", prompt, input)).block(
        Block::default()
            .title(" Input (Enter=confirm, Esc=cancel) ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Yellow)),
    );

    frame.render_widget(paragraph, input_area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use zaz_daemon::LoadError;

    #[test]
    fn a_starting_daemon_gets_a_progress_banner() {
        let banner = daemon_banner(&DaemonState::default(), "`zaz reload`")
            .expect("starting shows a banner");

        assert!(!banner.is_error);
        assert!(banner.text.contains("loading"));
    }

    #[test]
    fn a_failed_first_load_gets_an_error_banner_with_the_code_and_the_next_step() {
        let state = DaemonState {
            load_error: Some(LoadError::new(
                "env_file_missing",
                "env_file not found [env_file_missing]\nsecond line",
            )),
            ..Default::default()
        };

        let banner = daemon_banner(&state, "`zaz reload --config b.toml`")
            .expect("a load error shows a banner");

        assert!(banner.is_error);
        assert!(banner.text.contains("env_file_missing"));
        assert!(banner
            .text
            .ends_with("Fix it and run `zaz reload --config b.toml`."));
        assert!(!banner.text.contains("second line"));
    }

    #[test]
    fn a_running_daemon_with_a_failed_refresh_gets_an_error_banner() {
        let state = DaemonState {
            status: DaemonStatus::Running,
            env_refresh_error: Some(LoadError::new(
                "env_command_failed",
                "group 'a' env_command failed [env_command_failed]\nsecond line",
            )),
            ..Default::default()
        };

        let banner =
            daemon_banner(&state, "`zaz reload`").expect("a failed refresh shows a banner");

        assert!(banner.is_error);
        assert!(banner.text.contains("env_command_failed"));
        assert!(banner.text.contains("previous environment"));
        assert!(!banner.text.contains("second line"));
    }

    #[test]
    fn the_banner_lists_every_failing_member() {
        let state = DaemonState {
            status: DaemonStatus::Running,
            env_refresh_error: Some(LoadError::new("env_command_failed", "member 'api': broke")),
            member_refresh_errors: vec![
                zaz_daemon::MemberError {
                    member: "api".to_string(),
                    error: LoadError::new("env_command_failed", "broke"),
                },
                zaz_daemon::MemberError {
                    member: "web".to_string(),
                    error: LoadError::new("env_file_missing", "gone"),
                },
            ],
            ..Default::default()
        };

        let banner =
            daemon_banner(&state, "`zaz reload`").expect("a failed refresh shows a banner");

        assert!(banner.text.contains("api [env_command_failed]"));
        assert!(banner.text.contains("web [env_file_missing]"));
    }

    #[test]
    fn the_banner_says_when_saves_go_unnoticed_or_are_noticed_late() {
        let mut state = DaemonState {
            status: DaemonStatus::Running,
            pending_watches: vec![zaz_daemon::PendingWatch {
                dir: "/run/a".to_string(),
                since: zaz_daemon::EpochMillis::now(),
                is_ending: false,
            }],
            ..Default::default()
        };
        let banner = daemon_banner(&state, "`zaz reload`").expect("a pending watch shows a banner");
        assert!(!banner.is_error);
        assert!(banner.text.contains("/run/a"), "{}", banner.text);

        state.members = vec![MemberState {
            member: "api".to_string(),
            watch_error: Some(Box::new(LoadError::new("watch_stopped", "it stopped"))),
            ..Default::default()
        }];
        let banner = daemon_banner(&state, "`zaz reload`").expect("a lost watch shows a banner");
        assert!(banner.is_error);
        assert!(banner.text.contains("api: it stopped"), "{}", banner.text);
    }

    #[test]
    fn a_running_daemon_needs_no_banner() {
        let state = DaemonState {
            status: DaemonStatus::Running,
            ..Default::default()
        };

        assert_eq!(daemon_banner(&state, "`zaz reload`"), None);
    }
}
