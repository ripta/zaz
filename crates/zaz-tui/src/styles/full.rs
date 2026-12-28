//! Full style implementation.
//!
//! The full style shows a split-pane layout with:
//! - Left: Group tree with collapsible tasks/daemons
//! - Right: Combined log view with process prefixes
//! - Bottom: Status bar
//!
//! # Navigation
//!
//! - j/k or arrows: Move selection in groups tree or scroll logs
//! - Tab: Switch focus between groups and logs
//! - g/G: Jump to top/bottom of logs
//! - PgUp/PgDn: Scroll logs by page

use super::{KeyResult, PaneLayout, SelectedProcess, StyleRenderer};
use crate::ansi;
use crate::app::{App, ConnectionStatus, Focus};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, Paragraph},
    Frame,
};

/// Full style renderer with group tree and logs pane.
pub struct FullStyle;

impl StyleRenderer for FullStyle {
    fn draw(&self, frame: &mut Frame, app: &mut App) {
        let area = frame.area();

        // Status bar height
        let status_bar_height = if area.height >= 20 && area.width >= 60 {
            5
        } else {
            3
        };

        // First split: main content + status bar
        let vertical_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(0), Constraint::Length(status_bar_height)])
            .split(area);

        // Calculate the width needed for the groups pane based on content.
        // Uses a high-water mark so the sidebar only grows, never shrinks (prevents jarring resizes).
        // Max width is 1/3 of terminal to prioritize log visibility.
        let groups_width = self.calculate_groups_width(app);
        let calculated_width = (groups_width + 4).min(area.width / 3).max(20);
        let left_width = calculated_width.max(app.sidebar_min_width);
        app.sidebar_min_width = left_width;

        // Split main content: groups on left + logs on right
        let horizontal_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(left_width), Constraint::Min(0)])
            .split(vertical_chunks[0]);

        // Update visible height for scroll calculations
        app.log_visible_height = horizontal_chunks[1].height.saturating_sub(2) as usize;

        self.draw_groups(frame, app, horizontal_chunks[0]);
        self.draw_logs(frame, app, horizontal_chunks[1]);
        self.draw_status_bar(frame, app, vertical_chunks[1]);
    }

    fn handle_key(&self, app: &mut App, key: KeyEvent) -> KeyResult {
        // Handle Ctrl+key combinations first
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('d') => {
                    // Half page down
                    app.scroll_logs((app.log_visible_height / 2) as isize);
                    return KeyResult::Handled;
                }
                KeyCode::Char('u') => {
                    // Half page up
                    app.scroll_logs(-((app.log_visible_height / 2) as isize));
                    return KeyResult::Handled;
                }
                _ => {}
            }
        }

        match key.code {
            // Navigation
            KeyCode::Char('j') | KeyCode::Down => {
                self.navigate_down(app);
                KeyResult::Handled
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.navigate_up(app);
                KeyResult::Handled
            }
            KeyCode::Tab => {
                app.focus = match app.focus {
                    Focus::Groups => Focus::Logs,
                    Focus::Logs => Focus::Groups,
                    _ => Focus::Groups,
                };
                KeyResult::Handled
            }

            // Log scrolling
            KeyCode::Char('g') => {
                app.scroll_logs_to_top();
                KeyResult::Handled
            }
            KeyCode::Char('G') => {
                app.scroll_logs_to_bottom();
                KeyResult::Handled
            }
            KeyCode::PageUp => {
                app.scroll_logs(-(app.log_visible_height as isize));
                KeyResult::Handled
            }
            KeyCode::PageDown => {
                app.scroll_logs(app.log_visible_height as isize);
                KeyResult::Handled
            }

            // Actions
            KeyCode::Char('r') => {
                if let Some(selected) = self.get_selected_process(app) {
                    KeyResult::Restart(selected)
                } else {
                    KeyResult::Handled
                }
            }
            KeyCode::Char('R') => KeyResult::RestartAll,
            KeyCode::Char('c') => {
                app.logs.clear_log_view("*");
                app.log_anchor = 0;
                app.log_loading = false;
                KeyResult::SetStatus("Logs cleared".to_string())
            }

            // Follow mode
            KeyCode::Char('F') => {
                app.toggle_logs_follow();
                let status = if app.logs.is_following() {
                    "Follow mode ON"
                } else {
                    "Follow mode OFF"
                };
                KeyResult::SetStatus(status.to_string())
            }

            // Timestamp toggle
            KeyCode::Char('t') => {
                app.show_full_timestamp = !app.show_full_timestamp;
                let status = if app.show_full_timestamp {
                    "Full timestamps"
                } else {
                    "Compact timestamps"
                };
                KeyResult::SetStatus(status.to_string())
            }

            _ => KeyResult::NotHandled,
        }
    }

    fn name(&self) -> &'static str {
        "Full"
    }

    fn calculate_layout(&self, area: Rect, _task_count: usize) -> Vec<PaneLayout> {
        let chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
            .split(area);

        vec![
            PaneLayout {
                area: chunks[0],
                process: None,
                focused: false,
            },
            PaneLayout {
                area: chunks[1],
                process: None,
                focused: false,
            },
        ]
    }

    fn get_selected_process(&self, app: &App) -> Option<SelectedProcess> {
        let (group, process) = selected_row(app)?;

        Some(SelectedProcess {
            group: group.name.clone(),
            process: process.map_or(&group.name, |p| &p.name).clone(),
            is_group: process.is_none(),
        })
    }

    fn on_activate(&self, app: &mut App) {
        app.focus = Focus::Groups;
    }

    fn log_dimensions(&self, app: &App) -> (usize, usize) {
        (app.log_visible_height, app.logs.log_total("*"))
    }
}

impl FullStyle {
    /// Calculate the width needed for the groups pane content.
    fn calculate_groups_width(&self, app: &App) -> u16 {
        let mut max_width: usize = 0;

        for group in app.state.groups.values() {
            // Group line: " ● group_name (status)"
            let group_width = 4 + group.name.len() + 10;
            max_width = max_width.max(group_width);

            // Task/daemon lines: "   ├─ [✓] name (suffix)"
            for task in &group.tasks {
                let suffix_len = task_suffix(task).chars().count() + owed_mark(task).len();
                let task_width = 10 + task.name.len() + suffix_len;
                max_width = max_width.max(task_width);
            }

            for service in &group.services {
                let suffix_len = service_suffix(service).chars().count() + owed_mark(service).len();
                let service_width = 10 + service.name.len() + suffix_len;
                max_width = max_width.max(service_width);
            }
        }

        max_width as u16
    }

    fn navigate_down(&self, app: &mut App) {
        match app.focus {
            Focus::Groups => {
                let total = self.groups_item_count(app);
                if total > 0 {
                    app.selected_item = (app.selected_item + 1) % total;
                }
            }
            Focus::Logs => app.scroll_logs(1),
            _ => {}
        }
    }

    fn navigate_up(&self, app: &mut App) {
        match app.focus {
            Focus::Groups => {
                let total = self.groups_item_count(app);
                if total > 0 {
                    app.selected_item = app
                        .selected_item
                        .checked_sub(1)
                        .unwrap_or(total.saturating_sub(1));
                }
            }
            Focus::Logs => app.scroll_logs(-1),
            _ => {}
        }
    }

    fn groups_item_count(&self, app: &App) -> usize {
        app.state
            .groups
            .values()
            .map(|g| 1 + g.tasks.len() + g.services.len())
            .sum()
    }

    fn draw_groups(&self, frame: &mut Frame, app: &App, area: Rect) {
        let border_style = if app.focus == Focus::Groups {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default()
        };

        let mut items: Vec<ListItem> = Vec::new();
        let mut flat_idx: usize = 0;

        for group in app.state.groups.values() {
            let status_icon = match group.status {
                zaz_daemon::GroupStatus::Pending => "○",
                zaz_daemon::GroupStatus::Waiting => "◌",
                zaz_daemon::GroupStatus::Running => {
                    if app.blink_on() {
                        "●"
                    } else {
                        "○"
                    }
                }
                zaz_daemon::GroupStatus::Ready => "✓",
                zaz_daemon::GroupStatus::Failed => "✗",
                zaz_daemon::GroupStatus::Skipped => "⊘",
            };

            let status_color = match group.status {
                zaz_daemon::GroupStatus::Pending => Color::White,
                zaz_daemon::GroupStatus::Waiting => Color::Cyan,
                zaz_daemon::GroupStatus::Running => Color::Yellow,
                zaz_daemon::GroupStatus::Ready => Color::Green,
                zaz_daemon::GroupStatus::Failed => Color::Red,
                zaz_daemon::GroupStatus::Skipped => Color::DarkGray,
            };

            let is_selected = flat_idx == app.selected_item;
            flat_idx += 1;

            let style = if is_selected {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };

            let group_status_text = match group.status {
                zaz_daemon::GroupStatus::Pending => "pending",
                zaz_daemon::GroupStatus::Waiting => "waiting",
                zaz_daemon::GroupStatus::Running => "running",
                zaz_daemon::GroupStatus::Ready => "ready",
                zaz_daemon::GroupStatus::Failed => "failed",
                zaz_daemon::GroupStatus::Skipped => "skipped",
            };

            items.push(ListItem::new(Line::from(vec![
                Span::styled(
                    format!(" {} ", status_icon),
                    Style::default().fg(status_color),
                ),
                Span::styled(&group.name, style),
                Span::styled(
                    format!(" ({})", group_status_text),
                    Style::default().fg(Color::DarkGray),
                ),
            ])));

            // Tasks and services
            let total_children = group.tasks.len() + group.services.len();
            let mut child_idx = 0;

            for task in &group.tasks {
                child_idx += 1;
                let is_last = child_idx == total_children;
                let tree_branch = if is_last { "└─" } else { "├─" };
                let is_selected = flat_idx == app.selected_item;
                flat_idx += 1;

                let task_icon = match task.status {
                    zaz_daemon::ProcessStatus::Pending => "○",
                    zaz_daemon::ProcessStatus::Starting => "◐",
                    zaz_daemon::ProcessStatus::Running => {
                        if app.blink_on() {
                            "●"
                        } else {
                            "○"
                        }
                    }
                    zaz_daemon::ProcessStatus::Success => "✓",
                    zaz_daemon::ProcessStatus::Failed => "✗",
                    zaz_daemon::ProcessStatus::Backoff => "⟳",
                };

                let task_color = match task.status {
                    zaz_daemon::ProcessStatus::Pending => Color::DarkGray,
                    zaz_daemon::ProcessStatus::Starting => Color::Cyan,
                    zaz_daemon::ProcessStatus::Running => Color::Yellow,
                    zaz_daemon::ProcessStatus::Success => Color::Green,
                    zaz_daemon::ProcessStatus::Failed => Color::Red,
                    zaz_daemon::ProcessStatus::Backoff => Color::Yellow,
                };

                let suffix = task_suffix(task);

                let name_style = if is_selected {
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::White)
                };

                items.push(ListItem::new(Line::from(vec![
                    Span::styled(
                        format!("   {} ", tree_branch),
                        Style::default().fg(Color::DarkGray),
                    ),
                    Span::styled(format!("[{}] ", task_icon), Style::default().fg(task_color)),
                    Span::styled(&task.name, name_style),
                    Span::styled(suffix, Style::default().fg(Color::DarkGray)),
                    Span::styled(owed_mark(task), Style::default().fg(Color::Yellow)),
                ])));
            }

            for service in &group.services {
                child_idx += 1;
                let is_last = child_idx == total_children;
                let tree_branch = if is_last { "└─" } else { "├─" };
                let is_selected = flat_idx == app.selected_item;
                flat_idx += 1;

                let service_icon = match service.status {
                    zaz_daemon::ProcessStatus::Pending => "○",
                    zaz_daemon::ProcessStatus::Starting => "◐",
                    zaz_daemon::ProcessStatus::Running => {
                        if app.blink_on() {
                            "●"
                        } else {
                            "○"
                        }
                    }
                    zaz_daemon::ProcessStatus::Success => "✓",
                    zaz_daemon::ProcessStatus::Failed => "✗",
                    zaz_daemon::ProcessStatus::Backoff => "⟳",
                };

                let service_color = match service.status {
                    zaz_daemon::ProcessStatus::Pending => Color::DarkGray,
                    zaz_daemon::ProcessStatus::Starting => Color::Cyan,
                    zaz_daemon::ProcessStatus::Running => Color::Yellow,
                    zaz_daemon::ProcessStatus::Success => Color::Green,
                    zaz_daemon::ProcessStatus::Failed => Color::Red,
                    zaz_daemon::ProcessStatus::Backoff => Color::Yellow,
                };

                let suffix = service_suffix(service);

                let name_style = if is_selected {
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::White)
                };

                items.push(ListItem::new(Line::from(vec![
                    Span::styled(
                        format!("   {} ", tree_branch),
                        Style::default().fg(Color::DarkGray),
                    ),
                    Span::styled(
                        format!("[{}] ", service_icon),
                        Style::default().fg(service_color),
                    ),
                    Span::styled(&service.name, name_style),
                    Span::styled(suffix, Style::default().fg(Color::DarkGray)),
                    Span::styled(owed_mark(service), Style::default().fg(Color::Yellow)),
                ])));
            }
        }

        let title = if app.focus == Focus::Groups {
            " Groups* "
        } else {
            " Groups "
        };

        let list = List::new(items)
            .block(
                Block::default()
                    .title(title)
                    .borders(Borders::ALL)
                    .border_style(border_style),
            )
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED));

        frame.render_widget(list, area);
    }

    fn draw_logs(&self, frame: &mut Frame, app: &App, area: Rect) {
        use crate::logs::timestamp_to_day;

        let border_style = if app.focus == Focus::Logs {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default()
        };

        let visible_height = area.height.saturating_sub(2) as usize;

        let view = app.logs.log_view("*", app.full_anchor(), visible_height);
        let total_lines = view.total;
        let scroll_offset = view.first_position;
        let display_lines = view.entries;

        let reference_day = display_lines
            .iter()
            .find_map(|l| l.as_ref())
            .map(|l| timestamp_to_day(l.log.timestamp, &chrono::Local))
            .unwrap_or(0);

        let items: Vec<ListItem> = display_lines
            .iter()
            .map(|entry| match entry {
                Some(paged) => {
                    let is_match = app.logs.is_search_match(&paged.log.content);
                    let is_daemon_log = paged.log.source == crate::daemon::LogSource::Daemon;

                    let timestamp = paged.log.format_timestamp(
                        reference_day,
                        app.show_full_timestamp,
                        &chrono::Local,
                    );

                    // Build prefix spans (timestamp and process name)
                    let prefix_spans = vec![
                        Span::styled(
                            format!("{} ", timestamp),
                            Style::default().fg(Color::DarkGray),
                        ),
                        Span::styled(
                            format!("[{}] ", paged.process),
                            Style::default().fg(Color::DarkGray),
                        ),
                    ];

                    // Build the log line with ANSI color parsing
                    let line = if is_daemon_log {
                        let mut spans = prefix_spans;
                        spans.push(Span::styled(
                            format!("[zaz] {}", paged.log.content),
                            Style::default()
                                .fg(Color::Magenta)
                                .add_modifier(Modifier::DIM),
                        ));
                        Line::from(spans)
                    } else if app.user_config.log_colors.preserve_ansi {
                        ansi::parse_ansi_with_prefix(prefix_spans, &paged.log.content)
                    } else {
                        let mut spans = prefix_spans;
                        spans.push(Span::raw(paged.log.content.clone()));
                        Line::from(spans)
                    };

                    if is_match {
                        ListItem::new(line).style(Style::default().add_modifier(Modifier::REVERSED))
                    } else {
                        ListItem::new(line)
                    }
                }
                None => {
                    // Loading placeholder for uncached lines
                    ListItem::new(Line::from(vec![Span::styled(
                        "  Loading...",
                        Style::default()
                            .fg(Color::DarkGray)
                            .add_modifier(Modifier::DIM),
                    )]))
                }
            })
            .collect();

        let focus_indicator = if app.focus == Focus::Logs { "*" } else { "" };
        let loading_indicator = if app.log_loading { " loading" } else { "" };
        // Ahead of the line range, since a title is clipped at its end.
        let owed = selected_row(app)
            .and_then(|(_, process)| process)
            .and_then(|process| {
                let wait = process.restart_owed.as_deref()?;

                Some(format!(" {} restart owed: {wait}", process.name))
            })
            .unwrap_or_default();
        let title = if total_lines > 0 {
            format!(
                " Logs{}{} ({}-{}/{}{}) ",
                focus_indicator,
                owed,
                scroll_offset + 1,
                (scroll_offset + items.len()).min(total_lines),
                total_lines,
                loading_indicator,
            )
        } else {
            format!(" Logs{}{} (empty) ", focus_indicator, owed)
        };

        let mut block = Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(border_style);
        if let Some(error) = app.log_view_error("*") {
            block = block.title_bottom(Line::from(Span::styled(
                format!(" {error} "),
                Style::default().fg(Color::Red),
            )));
        }
        let list = List::new(items).block(block);

        frame.render_widget(list, area);
    }

    fn draw_status_bar(&self, frame: &mut Frame, app: &App, area: Rect) {
        let connection_status = if app.is_connected() {
            Span::styled("●", Style::default().fg(Color::Green))
        } else {
            Span::styled("○", Style::default().fg(Color::Red))
        };

        let last_change_text = if let Some(last_change) = app.state.last_change {
            let elapsed_secs = last_change.age_ms_at(zaz_daemon::EpochMillis::now()) / 1000;
            if elapsed_secs < 60 {
                format!("{}s since last change", elapsed_secs)
            } else if elapsed_secs < 3600 {
                format!("{}m since last change", elapsed_secs / 60)
            } else {
                format!("{}h since last change", elapsed_secs / 3600)
            }
        } else {
            "no changes".to_string()
        };

        let follow_icon = if app.logs.is_following() {
            "✓"
        } else {
            "○"
        };

        let filter_status = if app.logs.has_filter() {
            format!(" [filter: {}]", app.logs.filter_pattern().unwrap_or(""))
        } else {
            String::new()
        };

        let use_multi_line = area.height >= 5 && area.width >= 60;

        // Build connection status text based on state
        let connection_text_spans: Vec<Span> = match app.connection_status {
            ConnectionStatus::Loaded => vec![
                Span::raw(" Loaded "),
                Span::styled(
                    &app.config_name,
                    Style::default().add_modifier(Modifier::BOLD),
                ),
            ],
            ConnectionStatus::Disconnected => {
                vec![Span::styled(
                    " Disconnected",
                    Style::default().fg(Color::Red),
                )]
            }
            ConnectionStatus::Reconnected => {
                vec![Span::styled(
                    " Reconnected",
                    Style::default().fg(Color::Yellow),
                )]
            }
            ConnectionStatus::Refused => {
                vec![Span::styled(" Refused", Style::default().fg(Color::Red))]
            }
            ConnectionStatus::Initial => {
                vec![Span::styled(
                    " Connecting...",
                    Style::default().fg(Color::DarkGray),
                )]
            }
        };

        let mut lines = if use_multi_line {
            let mut first_line_spans = vec![Span::raw(" "), connection_status.clone()];
            first_line_spans.extend(connection_text_spans);
            first_line_spans.extend(vec![
                Span::raw(" │ Follow "),
                Span::styled(
                    follow_icon,
                    if app.logs.is_following() {
                        Style::default().fg(Color::Green)
                    } else {
                        Style::default().fg(Color::DarkGray)
                    },
                ),
                Span::raw(" │ "),
                Span::raw(&last_change_text),
                Span::raw(&filter_status),
            ]);
            first_line_spans.extend(dropped_spans(app));
            vec![
                Line::from(first_line_spans),
                Line::from(vec![
                    Span::raw(" "),
                    Span::styled("[f]", Style::default().fg(Color::Cyan)),
                    Span::raw("ilter "),
                    Span::styled("[/]", Style::default().fg(Color::Cyan)),
                    Span::raw("search "),
                    Span::styled("[q]", Style::default().fg(Color::Cyan)),
                    Span::raw("uit "),
                    Span::styled("[r]", Style::default().fg(Color::Cyan)),
                    Span::raw("estart "),
                    Span::styled("[?]", Style::default().fg(Color::Cyan)),
                    Span::raw("help"),
                ]),
            ]
        } else {
            // Compact single-line status for small terminals
            let compact_text = match app.connection_status {
                ConnectionStatus::Loaded => app.config_name.clone(),
                ConnectionStatus::Disconnected => "Disconnected".to_string(),
                ConnectionStatus::Reconnected => "Reconnected".to_string(),
                ConnectionStatus::Initial => "Connecting...".to_string(),
                ConnectionStatus::Refused => "Refused".to_string(),
            };
            let text_style = match app.connection_status {
                ConnectionStatus::Loaded => Style::default(),
                ConnectionStatus::Disconnected | ConnectionStatus::Refused => {
                    Style::default().fg(Color::Red)
                }
                ConnectionStatus::Reconnected => Style::default().fg(Color::Yellow),
                ConnectionStatus::Initial => Style::default().fg(Color::DarkGray),
            };
            let mut spans = vec![
                Span::raw(" "),
                connection_status,
                Span::raw(" "),
                Span::styled(compact_text, text_style),
            ];
            spans.extend(dropped_spans(app));
            spans.extend([
                Span::raw(" "),
                Span::styled("[?]", Style::default().fg(Color::Cyan)),
                Span::raw(" help"),
            ]);
            vec![Line::from(spans)]
        };

        if let Some(msg) = app.active_transient_message() {
            let style = if msg.is_error {
                Style::default().fg(Color::Red)
            } else {
                Style::default().fg(Color::Green)
            };
            lines.push(Line::from(vec![
                Span::raw(" "),
                Span::styled("→ ", style),
                Span::styled(&msg.text, style),
            ]));
        }

        let paragraph =
            Paragraph::new(lines).block(Block::default().title(" Status ").borders(Borders::ALL));

        frame.render_widget(paragraph, area);
    }
}

/// The status bar's notes on the log: that it reads in reduced mode, and the lines the daemon
/// dropped, when either holds.
fn dropped_spans(app: &App) -> Vec<Span<'static>> {
    let notices = app
        .reduced_mode_notice()
        .map(str::to_string)
        .into_iter()
        .chain(app.dropped_notice());
    notices
        .flat_map(|notice| {
            [
                Span::raw(" │ "),
                Span::styled(notice, Style::default().fg(Color::Yellow)),
            ]
        })
        .collect()
}

/// The duration after a task's name. It shows only once the task finished, since a rebuilt group
/// carries the last finished run's duration beside a pending or running task.
fn task_suffix(task: &zaz_daemon::ProcessState) -> String {
    match task.status {
        zaz_daemon::ProcessStatus::Success | zaz_daemon::ProcessStatus::Failed => task
            .duration_ms
            .map(|d| {
                if d >= 1000 {
                    format!(" ({:.1}s)", d as f64 / 1000.0)
                } else {
                    format!(" ({}ms)", d)
                }
            })
            .unwrap_or_default(),
        _ => String::new(),
    }
}

/// The pid after a service's name. It shows only while the service starts or runs.
fn service_suffix(service: &zaz_daemon::ProcessState) -> String {
    match service.status {
        zaz_daemon::ProcessStatus::Starting | zaz_daemon::ProcessStatus::Running => service
            .pid
            .map(|p| format!(" (pid {})", p))
            .unwrap_or_default(),
        _ => String::new(),
    }
}

/// The words after a process that is owed a restart. The reason is left to the logs title, so it
/// cannot widen the sidebar.
fn owed_mark(process: &zaz_daemon::ProcessState) -> &'static str {
    if process.restart_owed.is_some() {
        " restart owed"
    } else {
        ""
    }
}

/// The sidebar row that is selected: its group, and its process unless the row is the header.
fn selected_row(app: &App) -> Option<(&zaz_daemon::GroupState, Option<&zaz_daemon::ProcessState>)> {
    let mut idx = app.selected_item;

    for group in app.state.groups.values() {
        let Some(child) = idx.checked_sub(1) else {
            return Some((group, None));
        };

        let children = group.tasks.len() + group.services.len();
        if child < children {
            return Some((group, group.tasks.iter().chain(&group.services).nth(child)));
        }

        idx = child - children;
    }

    None
}

#[cfg(test)]
mod tests {
    use super::super::testing::{owing, screen};
    use super::*;

    fn task(
        status: zaz_daemon::ProcessStatus,
        duration_ms: Option<u64>,
    ) -> zaz_daemon::ProcessState {
        zaz_daemon::ProcessState {
            name: "test".to_string(),
            status,
            duration_ms,
            ..Default::default()
        }
    }

    #[test]
    fn a_task_suffix_shows_only_a_finished_duration() {
        use zaz_daemon::ProcessStatus::*;

        assert_eq!(task_suffix(&task(Success, Some(1234))), " (1.2s)");
        assert_eq!(task_suffix(&task(Failed, Some(80))), " (80ms)");
        assert_eq!(task_suffix(&task(Pending, Some(1234))), "");
        assert_eq!(task_suffix(&task(Running, Some(1234))), "");
        assert_eq!(task_suffix(&task(Success, None)), "");
    }

    #[test]
    fn the_groups_width_reserves_the_suffix_it_renders_and_nothing_else() {
        use zaz_daemon::ProcessStatus::*;

        let measure = |status, duration_ms| {
            let mut app = App::default();
            let group = zaz_daemon::GroupState {
                name: "g".to_string(),
                tasks: vec![task(status, duration_ms)],
                ..Default::default()
            };
            app.state.groups.insert("g".to_string(), group);

            FullStyle.calculate_groups_width(&app)
        };

        assert_eq!(measure(Success, Some(1234)), 21);
        assert_eq!(measure(Pending, Some(1234)), 15);
        assert_eq!(measure(Running, Some(1234)), 15);
    }

    #[test]
    fn the_groups_width_reserves_a_service_pid_only_where_it_draws_it() {
        use zaz_daemon::ProcessStatus::*;

        let measure = |status| {
            let mut app = App::default();
            let service = zaz_daemon::ProcessState {
                pid: Some(4242),
                ..task(status, None)
            };
            let group = zaz_daemon::GroupState {
                name: "g".to_string(),
                services: vec![service],
                ..Default::default()
            };
            app.state.groups.insert("g".to_string(), group);

            FullStyle.calculate_groups_width(&app)
        };

        assert_eq!(measure(Running), 25);
        assert_eq!(measure(Starting), 25);

        // A service that missed its readiness window keeps its process and reads `Failed`.
        assert_eq!(measure(Failed), 15);
    }

    /// The sidebar marks an owed restart in words, on tasks and services, and the logs title says
    /// what the selected one waits for.
    #[test]
    fn an_owed_restart_shows_in_the_sidebar_and_its_reason_for_the_selected_process() {
        let mut app = owing("waits for 'a'");
        app.selected_item = 2;

        let drawn = screen(&FullStyle, &mut app);

        assert!(drawn.contains("seed restart owed"), "{drawn}");
        assert!(drawn.contains("db (pid 99) restart owed"), "{drawn}");
        assert!(drawn.contains("db restart owed: waits for 'a'"), "{drawn}");

        app.selected_item = 0;
        let drawn = screen(&FullStyle, &mut app);
        assert!(!drawn.contains("waits for"), "{drawn}");
    }

    /// The width holds the fixed words only, so a long reason cannot widen the sidebar for good.
    #[test]
    fn the_groups_width_reserves_the_words_of_an_owed_restart_and_not_its_reason() {
        let short = FullStyle.calculate_groups_width(&owing("waits for 'a'"));
        let long = FullStyle.calculate_groups_width(&owing(&"waits for 'a' and ".repeat(9)));

        assert_eq!(short, long);
        assert_eq!(short, 10 + "db (pid 99) restart owed".len() as u16);
    }

    #[test]
    fn test_full_style_name() {
        let style = FullStyle;
        assert_eq!(style.name(), "Full");
    }

    #[test]
    fn test_full_style_layout() {
        let style = FullStyle;
        let area = Rect::new(0, 0, 100, 50);
        let layouts = style.calculate_layout(area, 4);

        assert_eq!(layouts.len(), 2);
        assert!(layouts[0].area.width < 50);
        assert!(layouts[1].area.width > 50);
    }
}
