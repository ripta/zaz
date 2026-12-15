//! The TUI's log connection against a real daemon, and against a scripted one.
//!
//! The real daemon runs a service that prints thousands of lines, and the TUI's connection
//! follows it and pages through it by number. The scripted daemon answers each read with a reply
//! the test chose, to reach what a real one rarely does on demand: a burst past the poll's
//! limit, a restarted store, a failing database, and a flood of requests.

use std::io::{BufRead, BufReader, Write};
use std::ops::RangeInclusive;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use zaz_daemon::{
    ApiRequest, ApiResponse, DaemonState, GroupState, LogLine, NumberedForm, NumberedLine,
    ProcessState,
};
use zaz_tui::{App, ClientCommand, DaemonConnection, PageKey, TuiStyle};

mod support;

use support::{get_logs_by_number, StartedDaemon};

/// How often the connection under test polls. A tick this short keeps the tests quick.
const TICK: Duration = Duration::from_millis(60);

// === A real daemon ===

struct Env {
    _temp: TempDir,
    dir: PathBuf,
    state: PathBuf,
    config_home: PathBuf,
    socket: PathBuf,
}

impl Env {
    fn new(backend: &str) -> Self {
        let temp = TempDir::new().expect("tempdir");
        let dir = temp.path().to_path_buf();
        let state = dir.join("state");
        let config_home = dir.join("config");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(config_home.join("zaz")).unwrap();
        std::fs::write(
            config_home.join("zaz").join("config.toml"),
            format!("[log_storage]\nbackend = \"{backend}\"\n"),
        )
        .unwrap();
        let socket = dir.join("daemon.sock");
        Self {
            _temp: temp,
            dir,
            state,
            config_home,
            socket,
        }
    }

    fn launch(&self, command: &str) -> StartedDaemon {
        let config = self.dir.join("zaz.toml");
        std::fs::write(
            &config,
            format!(
                "[[group]]\nname = \"g\"\npatterns = []\n\n[[group.daemon]]\nname = \"printer\"\ncommand = \"{command}\"\n"
            ),
        )
        .unwrap();
        StartedDaemon::launch_with_envs(
            &self.dir,
            &config,
            &self.socket,
            &[
                ("XDG_STATE_HOME", self.state.as_path()),
                ("XDG_CONFIG_HOME", self.config_home.as_path()),
            ],
        )
    }
}

/// An app whose daemon connection polls every `TICK`.
async fn app_connected_to(socket: &Path) -> App {
    let mut app = App::default();
    app.daemon = Some(DaemonConnection::connect_with_interval(socket, TICK).await);
    app
}

/// Poll the daemon connection until `done` holds, or panic with `what` after `timeout`.
async fn until(app: &mut App, timeout: Duration, what: &str, done: impl Fn(&App) -> bool) {
    let deadline = Instant::now() + timeout;
    loop {
        app.poll_daemon();
        if done(app) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

fn contents(app: &App, name: &str, anchor: Option<u64>, visible: usize) -> Vec<String> {
    app.logs
        .numbered_view(name, anchor, visible)
        .entries
        .into_iter()
        .flatten()
        .map(|e| e.log.content)
        .collect()
}

/// The service's own lines, as numbers.
fn printed(lines: &[String]) -> Vec<u64> {
    lines
        .iter()
        .filter_map(|c| c.strip_prefix("line-"))
        .filter_map(|n| n.parse().ok())
        .collect()
}

fn follows_a_service_past_five_hundred_lines(backend: &str) {
    let env = Env::new(backend);
    // The last line comes after a pause, long after the first 2,000 reached the daemon.
    let _daemon =
        env.launch("sh -c 'seq 1 2000 | sed s/^/line-/; sleep 2; echo line-late; sleep 600'");

    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let mut app = app_connected_to(&env.socket).await;

        until(&mut app, Duration::from_secs(20), "line-2000", |app| {
            contents(app, "*", None, 5)
                .last()
                .is_some_and(|c| c == "line-2000")
        })
        .await;

        // The newest line arrives in follow mode, past the 500 the old poll stopped at.
        until(&mut app, Duration::from_secs(20), "line-late", |app| {
            contents(app, "*", None, 5)
                .last()
                .is_some_and(|c| c == "line-late")
        })
        .await;

        // All 2,000 lines are held, in number order, once each.
        let all = contents(&app, "*", Some(0), 5000);
        assert_eq!(printed(&all), (1..=2000).collect::<Vec<_>>());
        assert_eq!(app.logs.numbered_total("*"), all.len());
    });
}

#[test]
fn a_following_tui_shows_the_newest_line_of_a_service_that_printed_2000_lines_in_memory() {
    follows_a_service_past_five_hundred_lines("memory");
}

#[test]
fn a_following_tui_shows_the_newest_line_of_a_service_that_printed_2000_lines_in_sqlite() {
    follows_a_service_past_five_hundred_lines("sqlite");
}

/// Every row the daemon holds, in number order, as the daemon reports it.
fn daemon_rows(socket: &Path) -> Vec<NumberedLine> {
    get_logs_by_number(socket, NumberedForm::Follow, "*", None, None, 1_000_000).lines
}

#[test]
fn a_burst_larger_than_the_poll_leaves_a_scrollable_view_whose_positions_match_the_daemon() {
    let env = Env::new("memory");
    // More than the poll's limit of 10,000, all at once.
    let _daemon = env.launch("sh -c 'seq 1 13000 | sed s/^/line-/; sleep 600'");

    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let mut app = app_connected_to(&env.socket).await;
        app.log_visible_height = 20;
        until(&mut app, Duration::from_secs(30), "line-13000", |app| {
            contents(app, "*", None, 5)
                .last()
                .is_some_and(|c| c == "line-13000")
        })
        .await;

        // The daemon holds more rows than the TUI's tail, and the rest come from pages.
        let truth = daemon_rows(&env.socket);
        assert!(truth.len() > 13_000);

        // Leave follow mode, and scroll to the top. Pages by number fill the way.
        app.scroll_logs_to_top();
        until(&mut app, Duration::from_secs(30), "the first line", |app| {
            let view = app.logs.numbered_view("*", app.full_anchor(), 20);
            view.entries.iter().all(Option::is_some) && !view.entries.is_empty()
        })
        .await;
        let view = app.logs.numbered_view("*", app.full_anchor(), 20);
        assert_eq!(view.first_position, 0);

        // Walk down in jumps. Every window shows the rows the daemon holds at its positions.
        for _ in 0..40 {
            app.scroll_logs(250);
            until(&mut app, Duration::from_secs(30), "a full window", |app| {
                app.logs
                    .numbered_view("*", app.full_anchor(), 20)
                    .entries
                    .iter()
                    .all(Option::is_some)
            })
            .await;
            let view = app.logs.numbered_view("*", app.full_anchor(), 20);
            for (i, entry) in view.entries.iter().enumerate() {
                let entry = entry.as_ref().unwrap();
                let row = &truth[view.first_position + i];
                assert_eq!(
                    entry.log.content,
                    row.line.content,
                    "position {}",
                    view.first_position + i
                );
            }
        }
    });
}

// === A scripted daemon ===

type Handler = Box<dyn FnMut(&ApiRequest) -> ApiResponse + Send>;
type Seen = Arc<Mutex<Vec<(Instant, ApiRequest)>>>;

/// Serve `socket` on background threads until the test process ends, answering each request
/// with `handler`. Every request is recorded.
fn start_scripted_daemon(socket: &Path, handler: Handler) -> Seen {
    let listener = UnixListener::bind(socket).expect("bind scripted daemon socket");
    let seen: Seen = Arc::default();
    let handler = Arc::new(Mutex::new(handler));

    let accept_seen = seen.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let seen = accept_seen.clone();
            let handler = handler.clone();
            thread::spawn(move || serve(stream, &seen, &handler));
        }
    });
    seen
}

fn serve(stream: UnixStream, seen: &Seen, handler: &Mutex<Handler>) {
    let mut writer = stream.try_clone().expect("clone stream");
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { return };
        let Ok(request) = serde_json::from_str::<ApiRequest>(&line) else {
            return;
        };
        seen.lock().unwrap().push((Instant::now(), request.clone()));
        let response = (handler.lock().unwrap())(&request);
        let mut bytes = serde_json::to_vec(&response).expect("serialize response");
        bytes.push(b'\n');
        if writer.write_all(&bytes).is_err() {
            return;
        }
    }
}

fn numbered(process: &str, numbers: RangeInclusive<u64>) -> Vec<NumberedLine> {
    numbers
        .map(|number| NumberedLine {
            number,
            line: LogLine::process(process, format!("{process} line {number}")),
        })
        .collect()
}

fn numbered_reply(
    token: Option<&str>,
    lines: Vec<NumberedLine>,
    skipped: Option<usize>,
    rows_before: Option<usize>,
) -> ApiResponse {
    ApiResponse::NumberedLogs {
        lines,
        store_token: token.map(str::to_string),
        skipped,
        rows_before,
        dropped: 0,
    }
}

fn follow_reply(token: &str, lines: Vec<NumberedLine>, skipped: usize) -> ApiResponse {
    numbered_reply(Some(token), lines, Some(skipped), None)
}

fn page_reply(token: &str, lines: Vec<NumberedLine>, rows_before: usize) -> ApiResponse {
    numbered_reply(Some(token), lines, None, Some(rows_before))
}

fn status_reply() -> ApiResponse {
    ApiResponse::Status {
        state: DaemonState::default(),
    }
}

/// A scripted daemon that answers each follow read from `follows` in turn, and then with an
/// empty reply. Pages go to `pages`.
fn scripted(
    socket: &Path,
    token: &'static str,
    state: DaemonState,
    follows: Vec<ApiResponse>,
    mut pages: impl FnMut(&PageKey) -> ApiResponse + Send + 'static,
) -> Seen {
    let mut follows: std::collections::VecDeque<ApiResponse> = follows.into();
    start_scripted_daemon(
        socket,
        Box::new(move |request| match request {
            ApiRequest::Status => ApiResponse::Status {
                state: state.clone(),
            },
            ApiRequest::GetLogsByNumber {
                form: NumberedForm::Follow,
                ..
            } => follows
                .pop_front()
                .unwrap_or_else(|| follow_reply(token, Vec::new(), 0)),
            ApiRequest::GetLogsByNumber {
                form: NumberedForm::Page,
                name,
                after,
                before,
                limit,
            } => pages(&PageKey {
                name: name.clone(),
                after: *after,
                before: *before,
                limit: *limit,
            }),
            _ => ApiResponse::ok(),
        }),
    )
}

/// The `after` of each follow read the scripted daemon saw, in order.
fn follow_cursors(seen: &Seen) -> Vec<Option<u64>> {
    seen.lock()
        .unwrap()
        .iter()
        .filter_map(|(_, r)| match r {
            ApiRequest::GetLogsByNumber {
                form: NumberedForm::Follow,
                after,
                ..
            } => Some(*after),
            _ => None,
        })
        .collect()
}

/// The page form over `rows`, as the daemon answers it.
fn page_of(rows: &[(u64, &str)], key: &PageKey) -> ApiResponse {
    let of_name = |(_, p): &&(u64, &str)| key.name == "*" || *p == key.name;
    let in_range: Vec<&(u64, &str)> = rows
        .iter()
        .filter(of_name)
        .filter(|(n, _)| *n > key.after.unwrap_or(0) && *n < key.before.unwrap_or(u64::MAX))
        .collect();
    let take = in_range.len().min(key.limit);
    let page = if key.after.is_none() && key.before.is_some() {
        &in_range[in_range.len() - take..]
    } else {
        &in_range[..take]
    };
    let rows_before = rows
        .iter()
        .filter(of_name)
        .filter(|(n, _)| match page.first() {
            Some((first, _)) => n < first,
            None => *n <= key.after.unwrap_or(0),
        })
        .count();
    let lines = page
        .iter()
        .map(|(number, process)| NumberedLine {
            number: *number,
            line: LogLine::process(*process, format!("{process} line {number}")),
        })
        .collect();
    page_reply("a", lines, rows_before)
}

fn empty_pages(_: &PageKey) -> ApiResponse {
    page_reply("a", Vec::new(), 0)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_burst_past_the_limit_restarts_the_tail_and_quiet_panes_keep_their_lines() {
    let temp = TempDir::new().unwrap();
    let socket = temp.path().join("fake.sock");
    let mut first = numbered("quiet", 1..=3);
    first.extend(numbered("web", 4..=10));
    let seen = scripted(
        &socket,
        "a",
        DaemonState::default(),
        vec![
            follow_reply("a", first, 0),
            // 6,000 lines arrived since the last read, and the reply holds the newest 10.
            follow_reply("a", numbered("web", 6011..=6020), 6000),
        ],
        empty_pages,
    );
    let mut app = app_connected_to(&socket).await;

    until(&mut app, Duration::from_secs(10), "the burst", |app| {
        app.logs.last_number() == 6020
    })
    .await;

    // The all-process tail restarts after the gap.
    let tail = contents(&app, "*", None, 50);
    assert_eq!(tail.len(), 10, "{tail:?}");
    assert_eq!(tail[0], "web line 6011");
    assert_eq!(app.logs.numbered_total("*"), 6020);

    // The pane of the quiet process keeps what it held.
    assert_eq!(
        contents(&app, "quiet", None, 10),
        vec!["quiet line 1", "quiet line 2", "quiet line 3"]
    );

    // The poll asks for the newest lines that fit the TUI's own tail.
    let reads: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .filter_map(|(_, r)| match r {
            ApiRequest::GetLogsByNumber {
                form: NumberedForm::Follow,
                after,
                limit,
                ..
            } => Some((*after, *limit)),
            _ => None,
        })
        .collect();
    assert_eq!(reads[0], (None, 10_000));
    assert_eq!(reads[1], (Some(10), 10_000));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_with_a_new_token_is_not_appended_and_the_next_read_starts_over() {
    let temp = TempDir::new().unwrap();
    let socket = temp.path().join("fake.sock");
    let seen = scripted(
        &socket,
        "b",
        DaemonState::default(),
        vec![
            follow_reply("a", numbered("old", 1..=5), 0),
            // The daemon restarted. Its numbering started over.
            follow_reply("b", numbered("new", 1..=2), 0),
            follow_reply("b", numbered("new", 1..=2), 0),
            // A daemon with no store yet says nothing about the numbers held.
            numbered_reply(None, Vec::new(), Some(0), None),
            follow_reply("b", numbered("new", 3..=4), 0),
        ],
        empty_pages,
    );
    let mut app = app_connected_to(&socket).await;

    until(&mut app, Duration::from_secs(10), "the new store", |app| {
        app.logs.last_number() == 4
    })
    .await;

    assert_eq!(
        contents(&app, "*", None, 10),
        vec!["new line 1", "new line 2", "new line 3", "new line 4"],
        "the old store's lines and the reply that carried the new token are gone"
    );
    // After the new token no cursor is asked after. The reply with no token moved nothing.
    assert_eq!(
        follow_cursors(&seen)[..5],
        [None, Some(5), None, Some(2), Some(2)]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_database_keeps_the_view_and_following_resumes_when_it_recovers() {
    let temp = TempDir::new().unwrap();
    let socket = temp.path().join("fake.sock");
    let failing = || ApiResponse::error("log read failed: database is locked");
    let seen = scripted(
        &socket,
        "a",
        DaemonState::default(),
        vec![
            follow_reply("a", numbered("web", 1..=3), 0),
            failing(),
            failing(),
            failing(),
            follow_reply("a", numbered("web", 4..=5), 0),
        ],
        empty_pages,
    );
    let mut app = app_connected_to(&socket).await;

    until(&mut app, Duration::from_secs(10), "the error", |app| {
        app.follow_error.is_some()
    })
    .await;
    // The lines held stay on screen.
    assert_eq!(contents(&app, "*", None, 10).len(), 3);
    assert!(app
        .follow_error
        .as_deref()
        .unwrap()
        .contains("database is locked"));

    until(&mut app, Duration::from_secs(10), "recovery", |app| {
        app.logs.last_number() == 5
    })
    .await;
    assert!(app.follow_error.is_none());
    assert_eq!(contents(&app, "*", None, 10).len(), 5);
    // Every read during the failure asked after the same number.
    assert_eq!(
        follow_cursors(&seen)[..5],
        [None, Some(3), Some(3), Some(3), Some(3)]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scrolled_view_fetches_pages_by_number_and_shows_a_failed_page() {
    let temp = TempDir::new().unwrap();
    let socket = temp.path().join("fake.sock");
    let fail_pages = Arc::new(Mutex::new(true));
    let seen = scripted(
        &socket,
        "a",
        DaemonState::default(),
        vec![follow_reply("a", numbered("web", 901..=1000), 900)],
        {
            let fail_pages = fail_pages.clone();
            move |key| {
                if *fail_pages.lock().unwrap() {
                    return ApiResponse::error("log read failed: database is locked");
                }
                // Rows 1 to 900 sit below the tail, with 700 rows before the page.
                let lines = numbered("web", 701..=900);
                assert_eq!(key.name, "*");
                page_reply("a", lines, 700)
            }
        },
    );
    let mut app = app_connected_to(&socket).await;
    app.log_visible_height = 20;
    until(&mut app, Duration::from_secs(10), "the first read", |app| {
        app.logs.last_number() == 1000
    })
    .await;

    // Scroll up past the tail. The page read fails, and the view says so.
    app.scroll_logs(-100);
    app.scroll_logs(-100);
    until(&mut app, Duration::from_secs(10), "the page error", |app| {
        app.log_view_error("*").is_some()
    })
    .await;
    assert!(app
        .log_view_error("*")
        .unwrap()
        .contains("database is locked"));

    // It asks by number, for the lines nearest below the tail.
    let page = seen
        .lock()
        .unwrap()
        .iter()
        .find_map(|(_, r)| match r {
            ApiRequest::GetLogsByNumber {
                form: NumberedForm::Page,
                name,
                after,
                before,
                limit,
            } => Some((name.clone(), *after, *before, *limit)),
            _ => None,
        })
        .expect("a page read");
    assert_eq!(page, ("*".to_string(), None, Some(901), 200));

    // The database recovers. A view that moves asks again at once, and the error goes.
    *fail_pages.lock().unwrap() = false;
    app.scroll_logs(1);
    until(&mut app, Duration::from_secs(10), "the page", |app| {
        app.log_view_error("*").is_none() && !app.logs.has_pending_pages("*")
    })
    .await;

    // The lines of the page are reachable, at the positions the page gave them.
    app.scroll_logs(-50);
    assert_eq!(app.log_anchor, 852);
    let view = app.logs.numbered_view("*", app.full_anchor(), 20);
    assert_eq!(view.first_position, 851);
    assert_eq!(
        contents(&app, "*", app.full_anchor(), 3),
        vec!["web line 852", "web line 853", "web line 854"]
    );
}

fn state_with_panes(names: &[&str]) -> DaemonState {
    let mut state = DaemonState::default();
    state.groups.insert(
        "g".to_string(),
        GroupState {
            name: "g".to_string(),
            tasks: names
                .iter()
                .map(|name| ProcessState {
                    name: name.to_string(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        },
    );
    state
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pane_fetches_the_hole_a_skip_left_by_number() {
    let temp = TempDir::new().unwrap();
    let socket = temp.path().join("fake.sock");
    let mut first = numbered("quiet", 1..=3);
    first.extend(numbered("web", 4..=10));
    let seen = scripted(
        &socket,
        "a",
        state_with_panes(&["quiet", "web"]),
        vec![
            follow_reply("a", first, 0),
            // The quiet process printed 250 lines inside the burst.
            follow_reply("a", numbered("web", 5011..=5020), 5000),
        ],
        {
            // What the daemon holds, which the pages answer from.
            let mut rows: Vec<(u64, &str)> = Vec::new();
            rows.extend((1..=3).map(|n| (n, "quiet")));
            rows.extend((4..=10).map(|n| (n, "web")));
            rows.extend((3000..=3249).map(|n| (n, "quiet")));
            rows.extend((5011..=5020).map(|n| (n, "web")));
            move |key| page_of(&rows, key)
        },
    );
    let mut app = app_connected_to(&socket).await;
    app.style = TuiStyle::MultiPane;
    app.panes_per_page = 2;
    app.pane_visible_height.insert(0, 10);
    app.pane_visible_height.insert(1, 10);
    until(&mut app, Duration::from_secs(10), "the burst", |app| {
        app.logs.last_number() == 5020
    })
    .await;

    // A following pane shows what it held, whatever the skip left out.
    assert_eq!(
        contents(&app, "quiet", None, 10).last().map(String::as_str),
        Some("quiet line 3")
    );

    // Scrolled to its top, the pane reads the hole, and shows the lines in number order.
    app.scroll_pane_to_top(0);
    let wanted: Vec<String> = [1, 2, 3, 3000, 3001, 3002, 3003, 3004, 3005, 3006]
        .iter()
        .map(|n| format!("quiet line {n}"))
        .collect();
    until(&mut app, Duration::from_secs(10), "the hole", |app| {
        contents(app, "quiet", app.pane_view_anchor(0), 10) == wanted
    })
    .await;

    let view = app.logs.numbered_view("quiet", app.pane_view_anchor(0), 10);
    assert_eq!(view.first_position, 0);
    assert_eq!(view.total, 253);
    let asked = seen.lock().unwrap().iter().any(|(_, r)| {
        matches!(
            r,
            ApiRequest::GetLogsByNumber {
                form: NumberedForm::Page,
                name,
                after: Some(10),
                before: Some(_),
                ..
            } if name == "quiet"
        )
    });
    assert!(asked, "no page read for the hole");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_flooded_tui_sends_one_log_read_a_tick_and_runs_a_queued_command_within_a_tick() {
    let temp = TempDir::new().unwrap();
    let socket = temp.path().join("fake.sock");
    let tick = Duration::from_millis(100);

    // Every follow read finds a burst past the limit, and every page read answers at once.
    let mut next = 1u64;
    let seen = start_scripted_daemon(
        &socket,
        Box::new(move |request| match request {
            ApiRequest::Status => status_reply(),
            ApiRequest::GetLogsByNumber {
                form: NumberedForm::Follow,
                ..
            } => {
                let lines = numbered("web", next..=next + 9);
                next += 1010;
                follow_reply("a", lines, 1000)
            }
            ApiRequest::GetLogsByNumber { .. } => page_reply("a", Vec::new(), 0),
            _ => ApiResponse::ok(),
        }),
    );
    let before_connect = Instant::now();
    let mut connection = DaemonConnection::connect_with_interval(&socket, tick).await;

    let start = Instant::now();
    let mut command_sent = None;
    while start.elapsed() < Duration::from_millis(1500) {
        while connection.try_recv_log_event().is_some() {}
        while connection.try_recv_state().is_some() {}
        let elapsed = start.elapsed();
        if command_sent.is_none() && elapsed > Duration::from_millis(350) {
            connection.restart_all().unwrap();
            command_sent = Some(Instant::now());
        }
        // A stream of page reads, which must not starve the poll.
        if elapsed > Duration::from_millis(600) && elapsed < Duration::from_millis(1100) {
            let key = PageKey {
                name: "*".to_string(),
                after: None,
                before: Some(5),
                limit: 10,
            };
            let _ = connection.send_command(ClientCommand::FetchPage { key, epoch: 0 });
        }
        tokio::time::sleep(Duration::from_millis(8)).await;
    }

    let seen = seen.lock().unwrap();
    let follow_times: Vec<Instant> = seen
        .iter()
        .filter(|(_, r)| {
            matches!(
                r,
                ApiRequest::GetLogsByNumber {
                    form: NumberedForm::Follow,
                    ..
                }
            )
        })
        .map(|(t, _)| *t)
        .collect();
    let statuses = seen
        .iter()
        .filter(|(_, r)| matches!(r, ApiRequest::Status))
        .count();

    // At most one log read per tick. The task starts a tick at least one interval after the
    // last, so n reads need at least (n - 1) intervals from the first possible tick. This counts
    // reads against elapsed time, and does not depend on how long a status round trip takes
    // before each read. Two reads a tick would count about twice as many.
    assert!(follow_times.len() >= 5, "{} reads", follow_times.len());
    let last = *follow_times.last().unwrap();
    let ticks_elapsed = last.duration_since(before_connect).as_millis() / tick.as_millis();
    assert!(
        (follow_times.len() as u128) <= ticks_elapsed + 1,
        "{} reads in {:?}",
        follow_times.len(),
        last.duration_since(before_connect)
    );
    // And never more than the status polls that start each tick.
    assert!(
        follow_times.len() <= statuses,
        "{} reads, {} status polls",
        follow_times.len(),
        statuses
    );

    // The stream of page reads did not starve the poll.
    let during_pages = follow_times
        .iter()
        .filter(|t| {
            let at = t.duration_since(start);
            at > Duration::from_millis(650) && at < Duration::from_millis(1100)
        })
        .count();
    assert!(
        during_pages >= 2,
        "{during_pages} follow reads during the page stream"
    );

    // The queued command ran within the next tick.
    let sent = command_sent.expect("the command was sent");
    let ran = seen
        .iter()
        .find(|(_, r)| matches!(r, ApiRequest::RestartAll))
        .map(|(t, _)| *t)
        .expect("the command reached the daemon");
    assert!(
        ran.duration_since(sent) < tick * 2 + Duration::from_millis(100),
        "the command waited {:?}",
        ran.duration_since(sent)
    );
}
