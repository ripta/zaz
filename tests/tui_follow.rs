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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use zaz_daemon::{
    ApiRequest, ApiResponse, DaemonState, GroupState, LogLine, NumberedForm, NumberedLine,
    ProcessState,
};
use zaz_tui::{App, ClientCommand, DaemonConnection, LogEvent, PageKey, ReadMode, TuiStyle};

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
        .log_view(name, anchor, visible)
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

        // The newest line arrives in follow mode, past the 500 the old poll stopped at. It comes
        // whenever the service gets to it, so the wait names it and not an earlier line.
        until(&mut app, Duration::from_secs(20), "line-late", |app| {
            contents(app, "*", None, 5)
                .last()
                .is_some_and(|c| c == "line-late")
        })
        .await;

        // All 2,000 lines are held, in number order, once each.
        let all = contents(&app, "*", Some(0), 5000);
        assert_eq!(printed(&all), (1..=2000).collect::<Vec<_>>());
        assert_eq!(app.logs.log_total("*"), all.len());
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
            let view = app.logs.log_view("*", app.full_anchor(), 20);
            view.entries.iter().all(Option::is_some) && !view.entries.is_empty()
        })
        .await;
        let view = app.logs.log_view("*", app.full_anchor(), 20);
        assert_eq!(view.first_position, 0);

        // Walk down in jumps. Every window shows the rows the daemon holds at its positions.
        for _ in 0..40 {
            app.scroll_logs(250);
            until(&mut app, Duration::from_secs(30), "a full window", |app| {
                app.logs
                    .log_view("*", app.full_anchor(), 20)
                    .entries
                    .iter()
                    .all(Option::is_some)
            })
            .await;
            let view = app.logs.log_view("*", app.full_anchor(), 20);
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
type Seen = Arc<Mutex<Vec<Received>>>;

/// One request the scripted daemon read.
struct Received {
    at: Instant,
    /// The cut count when its connection was opened. It tells the connections before a cut from
    /// the ones after it.
    connection: u64,
    request: ApiRequest,
}

/// How many times the scripted daemon has dropped every connection it serves.
type Cut = Arc<AtomicU64>;

/// Serve `socket` on background threads until the test process ends, answering each request
/// with `handler`. Every request is recorded.
fn start_scripted_daemon(socket: &Path, handler: Handler) -> Seen {
    start_cuttable_daemon(socket, handler).0
}

/// Like `start_scripted_daemon`, and bumping the returned counter drops every open connection at
/// its next request. A client that reconnects reaches the same handler.
fn start_cuttable_daemon(socket: &Path, handler: Handler) -> (Seen, Cut) {
    let listener = UnixListener::bind(socket).expect("bind scripted daemon socket");
    let seen: Seen = Arc::default();
    let cut = Cut::default();
    let handler = Arc::new(Mutex::new(handler));

    let accept_seen = seen.clone();
    let accept_cut = cut.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let seen = accept_seen.clone();
            let handler = handler.clone();
            let cut = accept_cut.clone();
            thread::spawn(move || serve(stream, &seen, &handler, &cut));
        }
    });
    (seen, cut)
}

fn serve(stream: UnixStream, seen: &Seen, handler: &Mutex<Handler>, cut: &Cut) {
    let generation = cut.load(Ordering::SeqCst);
    let mut writer = stream.try_clone().expect("clone stream");
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { return };
        if cut.load(Ordering::SeqCst) != generation {
            return;
        }
        let Ok(request) = serde_json::from_str::<ApiRequest>(&line) else {
            return;
        };
        seen.lock().unwrap().push(Received {
            at: Instant::now(),
            connection: generation,
            request: request.clone(),
        });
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
        scanned_to: None,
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
                ..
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
        .filter_map(|r| match &r.request {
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
    assert_eq!(app.logs.log_total("*"), 6020);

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
        .filter_map(|r| match &r.request {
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
        .find_map(|r| match &r.request {
            ApiRequest::GetLogsByNumber {
                form: NumberedForm::Page,
                name,
                after,
                before,
                limit,
                ..
            } => Some((name.clone(), *after, *before, *limit)),
            _ => None,
        })
        .expect("a page read");
    assert_eq!(page, ("*".to_string(), None, Some(901), 200));

    // The follow read and the page read both leave silenced lines out.
    assert!(assert_every_log_read_excludes_silenced(&seen) >= 2);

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
    let view = app.logs.log_view("*", app.full_anchor(), 20);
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

    let view = app.logs.log_view("quiet", app.pane_view_anchor(0), 10);
    assert_eq!(view.first_position, 0);
    assert_eq!(view.total, 253);
    let asked = seen.lock().unwrap().iter().any(|r| {
        matches!(
            &r.request,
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
        .filter(|r| {
            matches!(
                r.request,
                ApiRequest::GetLogsByNumber {
                    form: NumberedForm::Follow,
                    ..
                }
            )
        })
        .map(|r| r.at)
        .collect();
    let statuses = seen
        .iter()
        .filter(|r| matches!(r.request, ApiRequest::Status))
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
        .find(|r| matches!(r.request, ApiRequest::RestartAll))
        .map(|r| r.at)
        .expect("the command reached the daemon");
    assert!(
        ran.duration_since(sent) < tick * 2 + Duration::from_millis(100),
        "the command waited {:?}",
        ran.duration_since(sent)
    );
}

// === A scripted daemon that predates reads by number ===

/// What a daemon that predates the numbered request answers, in the server's own words.
const UNKNOWN_NUMBERED: &str = "invalid request: unknown variant `get_logs_by_number`, expected \
                                one of `status`, `get_logs`, `restart_all`";

/// The rows an older daemon holds. Row `i` is stamped `10 * (i + 1)` ms, so no two share a time.
type Rows = Arc<Mutex<Vec<LogLine>>>;

fn old_rows(range: std::ops::Range<usize>) -> Vec<LogLine> {
    range
        .map(|i| {
            let mut line = LogLine::process("web", format!("row {i}"));
            line.timestamp = 10 * (i as u64 + 1);
            line
        })
        .collect()
}

/// An older daemon's answer to a read by offset, from `rows`.
fn old_daemon_answer(rows: &Rows, request: &ApiRequest) -> ApiResponse {
    match request {
        ApiRequest::Status => status_reply(),
        ApiRequest::GetLogsByNumber { .. } => ApiResponse::error(UNKNOWN_NUMBERED),
        ApiRequest::GetLogs {
            name,
            offset,
            limit,
            ..
        } => {
            let rows = rows.lock().unwrap();
            let held: Vec<&LogLine> = rows
                .iter()
                .filter(|l| name == "*" || l.process == *name)
                .collect();
            let offset = offset.unwrap_or(0);
            let take = limit.unwrap_or(usize::MAX);
            let page: Vec<LogLine> = held
                .iter()
                .skip(offset)
                .take(take)
                .map(|l| (*l).clone())
                .collect();
            ApiResponse::Logs {
                name: name.clone(),
                has_more: Some(offset + page.len() < held.len()),
                lines: page,
                total_count: Some(held.len()),
                offset: Some(offset),
            }
        }
        _ => ApiResponse::ok(),
    }
}

fn old_daemon(socket: &Path, rows: &Rows) -> (Seen, Cut) {
    let rows = rows.clone();
    start_cuttable_daemon(
        socket,
        Box::new(move |request| old_daemon_answer(&rows, request)),
    )
}

/// The `GetLogs` reads an older daemon saw, as `(name, offset, limit)`.
fn offset_reads(seen: &Seen) -> Vec<(String, Option<usize>, Option<usize>)> {
    seen.lock()
        .unwrap()
        .iter()
        .filter_map(|r| match &r.request {
            ApiRequest::GetLogs {
                name,
                offset,
                limit,
                ..
            } => Some((name.clone(), *offset, *limit)),
            _ => None,
        })
        .collect()
}

fn numbered_requests(seen: &Seen) -> usize {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|r| matches!(r.request, ApiRequest::GetLogsByNumber { .. }))
        .count()
}

/// The numbered requests that came in on `connection`.
fn numbered_requests_on(seen: &Seen, connection: u64) -> usize {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|r| r.connection == connection)
        .filter(|r| matches!(r.request, ApiRequest::GetLogsByNumber { .. }))
        .count()
}

/// Every log read the TUI sent leaves silenced lines out, so the counts and offsets it works
/// from match the lines it shows. Returns how many reads it checked.
fn assert_every_log_read_excludes_silenced(seen: &Seen) -> usize {
    let seen = seen.lock().unwrap();
    let mut checked = 0;
    for Received { request, .. } in seen.iter() {
        match request {
            ApiRequest::GetLogs {
                exclude_silenced, ..
            }
            | ApiRequest::GetLogsByNumber {
                exclude_silenced, ..
            } => {
                assert_eq!(*exclude_silenced, Some(true), "{request:?}");
                checked += 1;
            }
            _ => {}
        }
    }
    checked
}

fn newest_is(app: &App, content: &str) -> bool {
    contents(app, "*", None, 5)
        .last()
        .is_some_and(|c| c == content)
}

#[tokio::test(flavor = "multi_thread")]
async fn against_an_older_daemon_the_tui_follows_by_paging_from_the_end_past_500_lines() {
    let temp = TempDir::new().unwrap();
    let socket = temp.path().join("old.sock");
    let rows: Rows = Arc::new(Mutex::new(old_rows(0..2000)));
    let (seen, _cut) = old_daemon(&socket, &rows);
    let mut app = app_connected_to(&socket).await;

    until(&mut app, Duration::from_secs(10), "row 1999", |app| {
        newest_is(app, "row 1999")
    })
    .await;
    assert_eq!(app.logs.mode(), ReadMode::Legacy);
    assert_eq!(app.logs.log_total("*"), 2000);

    // The daemon prints on. The newest line shows each time, past the 500 the old poll stopped at.
    rows.lock().unwrap().extend(old_rows(2000..2300));
    until(&mut app, Duration::from_secs(10), "row 2299", |app| {
        newest_is(app, "row 2299")
    })
    .await;
    assert_eq!(app.logs.log_total("*"), 2300);

    // Each tick reads the count, then the last 500 rows by offset, from the same store.
    let reads = offset_reads(&seen);
    let first = reads
        .iter()
        .position(|r| r.1.is_none())
        .expect("a count read");
    assert_eq!(reads[first], ("*".to_string(), None, Some(0)));
    assert_eq!(reads[first + 1], ("*".to_string(), Some(1500), Some(500)));
    let later = reads
        .iter()
        .position(|r| *r == ("*".to_string(), Some(1800), Some(500)))
        .expect("the tail read after the daemon grew");
    assert!(reads[..later].iter().any(|r| r.1.is_none()));

    // The numbered request went out once, and its error was the latch.
    assert_eq!(numbered_requests(&seen), 1);

    // The numbered request and the count and tail reads all leave silenced lines out.
    assert!(assert_every_log_read_excludes_silenced(&seen) >= 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn against_an_older_daemon_that_grows_between_the_reads_the_tail_and_the_total_agree() {
    let temp = TempDir::new().unwrap();
    let socket = temp.path().join("old.sock");
    let rows: Rows = Arc::new(Mutex::new(old_rows(0..600)));
    // A chatty service: ten rows arrive after every count read, before the tail read.
    let growing = rows.clone();
    let mut next = 600usize;
    start_cuttable_daemon(
        &socket,
        Box::new(move |request| {
            let answer = old_daemon_answer(&growing, request);
            if matches!(request, ApiRequest::GetLogs { limit: Some(0), .. }) {
                growing.lock().unwrap().extend(old_rows(next..next + 10));
                next += 10;
            }
            answer
        }),
    );
    let mut app = app_connected_to(&socket).await;
    app.log_visible_height = 20;

    // Several polls in, every row of the window sits at the position the daemon gives it.
    until(&mut app, Duration::from_secs(10), "a chatty tail", |app| {
        app.logs.log_total("*") >= 700
    })
    .await;
    for _ in 0..5 {
        let view = app.logs.log_view("*", None, 20);
        for (i, entry) in view.entries.iter().enumerate() {
            let position = view.first_position + i;
            assert_eq!(
                entry.as_ref().unwrap().log.content,
                format!("row {position}"),
                "position {position}"
            );
        }
        let before = app.logs.log_total("*");
        until(&mut app, Duration::from_secs(10), "another poll", |app| {
            app.logs.log_total("*") > before
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn against_an_older_daemon_offset_pages_line_up_with_the_tail_paged_from_the_end() {
    let temp = TempDir::new().unwrap();
    let socket = temp.path().join("old.sock");
    let rows: Rows = Arc::new(Mutex::new(old_rows(0..1000)));
    let (seen, _cut) = old_daemon(&socket, &rows);
    let mut app = app_connected_to(&socket).await;
    app.log_visible_height = 20;
    until(&mut app, Duration::from_secs(10), "row 999", |app| {
        newest_is(app, "row 999")
    })
    .await;

    // The tail holds the last 500 rows. Scroll past it, to the top, and walk back down.
    app.scroll_logs_to_top();
    for _ in 0..50 {
        until(&mut app, Duration::from_secs(10), "a full window", |app| {
            let view = app.logs.log_view("*", app.full_anchor(), 20);
            !view.entries.is_empty() && view.entries.iter().all(Option::is_some)
        })
        .await;
        let view = app.logs.log_view("*", app.full_anchor(), 20);
        assert_eq!(view.total, 1000);
        for (i, entry) in view.entries.iter().enumerate() {
            let position = view.first_position + i;
            assert_eq!(
                entry.as_ref().unwrap().log.content,
                format!("row {position}"),
                "position {position}"
            );
        }
        app.scroll_logs(20);
    }

    // The window crossed the seam at row 500, and every page was an offset page.
    assert_eq!(app.log_anchor, 980);
    let pages: Vec<_> = offset_reads(&seen)
        .into_iter()
        .filter(|(_, offset, limit)| {
            matches!(offset, Some(o) if o % 200 == 0) && matches!(limit, Some(l) if *l <= 200)
        })
        .collect();
    assert!(pages.iter().any(|(_, offset, _)| *offset == Some(400)));

    // The offset pages leave silenced lines out too.
    assert!(assert_every_log_read_excludes_silenced(&seen) > pages.len());
}

/// The legacy-mode events a connection sent, with the connection's other events dropped.
fn drain_modes(connection: &mut DaemonConnection) -> Vec<(ReadMode, bool)> {
    let mut modes = Vec::new();
    while let Some(event) = connection.try_recv_log_event() {
        if let LogEvent::ReadMode { mode, reset } = event {
            modes.push((mode, reset));
        }
    }
    modes
}

#[tokio::test(flavor = "multi_thread")]
async fn the_notice_event_comes_once_a_connection_and_again_after_a_reconnect() {
    let temp = TempDir::new().unwrap();
    let socket = temp.path().join("old.sock");
    let rows: Rows = Arc::new(Mutex::new(old_rows(0..10)));
    let (seen, cut) = old_daemon(&socket, &rows);
    let mut connection = DaemonConnection::connect_with_interval(&socket, TICK).await;

    // Many polls on one connection settle it once.
    let mut modes = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while offset_reads(&seen).len() < 12 {
        assert!(Instant::now() < deadline, "timed out waiting for polls");
        modes.extend(drain_modes(&mut connection));
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    modes.extend(drain_modes(&mut connection));
    assert_eq!(modes, vec![(ReadMode::Legacy, true)]);

    // The connection drops, and the next one meets the same old daemon. It shows the notice
    // again, and resets nothing, since the mode did not change.
    cut.fetch_add(1, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(10);
    while modes.len() < 2 {
        assert!(Instant::now() < deadline, "no second notice");
        modes.extend(drain_modes(&mut connection));
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    // Many polls on the second connection send nothing more.
    let more_polls = offset_reads(&seen).len() + 8;
    let deadline = Instant::now() + Duration::from_secs(10);
    while offset_reads(&seen).len() < more_polls {
        assert!(Instant::now() < deadline, "timed out waiting for polls");
        modes.extend(drain_modes(&mut connection));
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    modes.extend(drain_modes(&mut connection));
    assert_eq!(
        modes,
        vec![(ReadMode::Legacy, true), (ReadMode::Legacy, false)]
    );
    assert_eq!(numbered_requests(&seen), 2, "one numbered request each");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_notice_shows_in_the_app_and_again_after_a_reconnect() {
    let temp = TempDir::new().unwrap();
    let socket = temp.path().join("old.sock");
    let rows: Rows = Arc::new(Mutex::new(old_rows(0..10)));
    let (_seen, cut) = old_daemon(&socket, &rows);
    let mut app = app_connected_to(&socket).await;

    let notice = |app: &App| {
        app.active_transient_message()
            .is_some_and(|m| m.is_error && m.text.contains("older than this zaz"))
    };
    until(&mut app, Duration::from_secs(10), "the notice", notice).await;

    app.clear_status();
    cut.fetch_add(1, Ordering::SeqCst);
    until(
        &mut app,
        Duration::from_secs(10),
        "the notice again",
        notice,
    )
    .await;
    // What the connection held stays.
    assert!(newest_is(&app, "row 9"));
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_unknown_variant_error_for_the_numbered_request_latches_legacy_mode() {
    let errors = [
        "log read failed: database is locked",
        "invalid request: unknown variant `get_env`, expected one of `status`",
    ];
    for (index, message) in errors.into_iter().enumerate() {
        let temp = TempDir::new().unwrap();
        let socket = temp.path().join(format!("fake-{index}.sock"));
        let seen = start_scripted_daemon(
            &socket,
            Box::new(move |request| match request {
                ApiRequest::Status => status_reply(),
                ApiRequest::GetLogsByNumber { .. } => ApiResponse::error(message),
                _ => ApiResponse::ok(),
            }),
        );
        let mut app = app_connected_to(&socket).await;

        until(&mut app, Duration::from_secs(10), "the error", |app| {
            app.follow_error.as_deref() == Some(message)
        })
        .await;
        // It keeps reading by number, and never falls back to offset reads.
        until(&mut app, Duration::from_secs(10), "more polls", |_| {
            numbered_requests(&seen) >= 4
        })
        .await;

        assert_eq!(app.logs.mode(), ReadMode::Numbered, "{message}");
        assert!(offset_reads(&seen).is_empty(), "{message}");
        assert_eq!(app.follow_error.as_deref(), Some(message));
        assert!(app.active_transient_message().is_none(), "{message}");
    }
}

/// Which way a switchable scripted daemon answers.
#[derive(Clone, Copy, PartialEq)]
enum Version {
    Old,
    New,
}

/// A daemon that answers as an older one or a newer one, whichever the test last chose.
fn switchable_daemon(socket: &Path, rows: &Rows, version: &Arc<Mutex<Version>>) -> (Seen, Cut) {
    let rows = rows.clone();
    let version = version.clone();
    start_cuttable_daemon(
        socket,
        Box::new(move |request| {
            if *version.lock().unwrap() == Version::Old {
                return old_daemon_answer(&rows, request);
            }
            match request {
                ApiRequest::Status => status_reply(),
                ApiRequest::GetLogsByNumber {
                    form: NumberedForm::Follow,
                    after: None,
                    ..
                } => follow_reply("new", numbered("new", 1..=3), 0),
                ApiRequest::GetLogsByNumber {
                    form: NumberedForm::Follow,
                    ..
                } => follow_reply("new", Vec::new(), 0),
                ApiRequest::GetLogsByNumber { .. } => page_reply("new", Vec::new(), 0),
                _ => ApiResponse::ok(),
            }
        }),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reconnect_to_a_newer_daemon_resets_everything_read_by_offset() {
    let temp = TempDir::new().unwrap();
    let socket = temp.path().join("switch.sock");
    let rows: Rows = Arc::new(Mutex::new(old_rows(0..600)));
    let version = Arc::new(Mutex::new(Version::Old));
    let (seen, cut) = switchable_daemon(&socket, &rows, &version);
    let mut app = app_connected_to(&socket).await;
    app.log_visible_height = 20;
    until(&mut app, Duration::from_secs(10), "row 599", |app| {
        newest_is(app, "row 599")
    })
    .await;

    // Leave state in every place the reset must reach: the scroll anchor, a page, and a clear.
    app.scroll_logs_to_top();
    until(&mut app, Duration::from_secs(10), "the first page", |app| {
        contents(app, "*", app.full_anchor(), 5)
            .first()
            .is_some_and(|c| c == "row 0")
    })
    .await;
    app.scroll_logs(5);
    assert_eq!(app.log_anchor, 5);
    app.pane_anchor.insert(0, 3);
    app.logs.clear_log_view("web");

    // The daemon is replaced by a newer one.
    *version.lock().unwrap() = Version::New;
    cut.fetch_add(1, Ordering::SeqCst);
    until(&mut app, Duration::from_secs(10), "the new store", |app| {
        app.logs.mode() == ReadMode::Numbered && app.logs.last_number() == 3
    })
    .await;

    assert_eq!(
        contents(&app, "*", None, 10),
        vec!["new line 1", "new line 2", "new line 3"],
        "nothing of the old tail or cache is left, and no clear hides the new lines"
    );
    assert_eq!(app.log_anchor, 0);
    assert!(app.pane_anchor.is_empty());

    // The reply that settled the mode is not appended, so the next read starts with no cursor.
    until(&mut app, Duration::from_secs(10), "the cursor", |_| {
        follow_cursors(&seen).contains(&Some(3))
    })
    .await;
    let cursors = follow_cursors(&seen);
    assert_eq!(cursors[..3], [None, None, None], "{cursors:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reconnect_to_an_older_daemon_resets_everything_read_by_number() {
    let temp = TempDir::new().unwrap();
    let socket = temp.path().join("switch.sock");
    let rows: Rows = Arc::new(Mutex::new(old_rows(0..30)));
    let version = Arc::new(Mutex::new(Version::New));
    let (seen, cut) = switchable_daemon(&socket, &rows, &version);
    let mut app = app_connected_to(&socket).await;
    until(&mut app, Duration::from_secs(10), "the new store", |app| {
        app.logs.last_number() == 3
    })
    .await;
    // A newer daemon is rightly read by number on every tick. Wait for a second read, so the first
    // connection has made more than one before it goes.
    until(&mut app, Duration::from_secs(10), "the cursor", |_| {
        follow_cursors(&seen).contains(&Some(3))
    })
    .await;
    app.log_anchor = 2;
    app.pane_anchor.insert(0, 1);
    app.logs.clear_log_view("web");

    // The daemon is replaced by an older one.
    *version.lock().unwrap() = Version::Old;
    cut.fetch_add(1, Ordering::SeqCst);
    until(&mut app, Duration::from_secs(10), "the old daemon", |app| {
        app.logs.mode() == ReadMode::Legacy && newest_is(app, "row 29")
    })
    .await;

    // The numbered lines are gone. The tail shows whole.
    let shown = contents(&app, "*", None, 100);
    assert_eq!(shown.len(), 30, "{shown:?}");
    assert!(shown.iter().all(|c| c.starts_with("row ")));
    assert_eq!(app.log_anchor, 0);
    assert!(app.pane_anchor.is_empty());
    assert_eq!(app.logs.last_number(), 0);

    // Many polls on the connection after the cut ask by number only once.
    let more_polls = offset_reads(&seen).len() + 8;
    until(&mut app, Duration::from_secs(10), "more polls", |_| {
        offset_reads(&seen).len() >= more_polls
    })
    .await;
    assert_eq!(numbered_requests_on(&seen, 1), 1);
}

// === Search ===

/// Type a search and press Enter, or press the keys of a jump.
fn press(app: &mut App, keys: &str) {
    use zaz_tui::{KeyCode, KeyEvent, KeyModifiers};

    for key in keys.chars() {
        let code = match key {
            '\n' => KeyCode::Enter,
            '\x1b' => KeyCode::Esc,
            key => KeyCode::Char(key),
        };
        app.handle_event(zaz_tui::Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }
}

fn status(app: &App) -> &str {
    app.active_transient_message()
        .map_or("", |message| message.text.as_str())
}

/// The first row on the screen, once it has arrived.
fn top_row(app: &App) -> Option<String> {
    let view = app.logs.log_view("*", app.full_anchor(), 20);

    Some(view.entries.first()?.as_ref()?.log.content.clone())
}

/// Catches a jump that stops at the lines the TUI holds. The daemon holds 13,000, and the TUI
/// follows the newest 10,000.
#[test]
fn a_search_jumps_to_lines_that_are_not_loaded() {
    let env = Env::new("memory");
    let _daemon = env.launch("sh -c 'seq 1 13000 | sed s/^/line-/; sleep 600'");

    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let wait = Duration::from_secs(30);
        let mut app = app_connected_to(&env.socket).await;
        app.log_visible_height = 20;
        until(&mut app, wait, "line-13000", |app| {
            newest_is(app, "line-13000")
        })
        .await;

        // The matches are 500, 2500, and 12500, and only the last is loaded.
        press(&mut app, "/^line-(5|25|125)00$\n");
        for (keys, expected) in [
            ("", "line-500"),
            ("n", "line-2500"),
            ("n", "line-12500"),
            ("n", "line-500"),
            ("N", "line-12500"),
            ("N", "line-2500"),
            ("N", "line-500"),
        ] {
            press(&mut app, keys);
            until(&mut app, wait, expected, |app| {
                top_row(app).as_deref() == Some(expected)
            })
            .await;
        }

        press(&mut app, "/no such line\n");
        until(&mut app, wait, "the end of the search", |app| {
            status(app) == "No match"
        })
        .await;
        assert_eq!(top_row(&app).as_deref(), Some("line-500"));
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn against_an_older_daemon_a_search_jumps_to_lines_that_are_not_loaded() {
    let temp = TempDir::new().unwrap();
    let socket = temp.path().join("old.sock");
    let rows: Rows = Arc::new(Mutex::new(old_rows(0..5000)));
    let _daemon = old_daemon(&socket, &rows);
    let wait = Duration::from_secs(20);
    let mut app = app_connected_to(&socket).await;
    app.log_visible_height = 20;
    until(&mut app, wait, "row 4999", |app| newest_is(app, "row 4999")).await;

    press(&mut app, "/^row (30|2750|4800)$\n");
    for (keys, expected) in [
        ("", "row 30"),
        ("n", "row 2750"),
        ("n", "row 4800"),
        ("N", "row 2750"),
        ("N", "row 30"),
        ("N", "row 4800"),
    ] {
        press(&mut app, keys);
        until(&mut app, wait, expected, |app| {
            top_row(app).as_deref() == Some(expected)
        })
        .await;
    }

    press(&mut app, "/no such line\n");
    until(&mut app, wait, "the end of the search", |app| {
        status(app) == "No match"
    })
    .await;
}

/// A daemon that holds lines 1 to 10,000 of `web`, and sends the newest 100 to a follow read. It
/// answers the page reads of a search with `page`.
async fn app_searching(
    socket: &Path,
    mut page: impl FnMut(&PageKey) -> ApiResponse + Send + 'static,
) -> App {
    let follows = vec![follow_reply("a", numbered("web", 9_901..=10_000), 9_900)];
    scripted(
        socket,
        "a",
        DaemonState::default(),
        follows,
        move |key| match key.limit {
            200 => page_of(&[], key),
            _ => page(key),
        },
    );

    let mut app = app_connected_to(socket).await;
    app.log_visible_height = 20;
    until(&mut app, Duration::from_secs(10), "the tail", |app| {
        newest_is(app, "web line 10000")
    })
    .await;

    app
}

/// Catches a jump that moves the view after its user stopped the search or scrolled away, and one
/// that goes on after a failed read.
#[tokio::test(flavor = "multi_thread")]
async fn a_search_that_reads_pages_can_be_stopped_and_reports_a_failed_read() {
    let wait = Duration::from_secs(10);
    let temp = TempDir::new().unwrap();

    // Each page is full and holds no match, so the search goes on for 10,000 lines.
    let endless = |key: &PageKey| {
        let first = key.after.unwrap_or(0) + 1;
        let last = (first + key.limit as u64 - 1).min(9_900);
        page_reply("a", numbered("web", first..=last), 0)
    };
    for (name, keys) in [("esc", "\x1b"), ("scroll", "g")] {
        let socket = temp.path().join(format!("{name}.sock"));
        let mut app = app_searching(&socket, endless).await;
        app.focus = zaz_tui::Focus::Logs;

        press(&mut app, "/line 9000$\n");
        assert!(status(&app).starts_with("Searching"), "{}", status(&app));
        press(&mut app, keys);
        let stopped_at = app.full_anchor();

        for _ in 0..20 {
            app.poll_daemon();
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(app.full_anchor(), stopped_at, "{name}");
        assert_eq!(status(&app), "", "{name}");
    }

    let socket = temp.path().join("failing.sock");
    let mut app = app_searching(&socket, |_| ApiResponse::error("disk full")).await;
    press(&mut app, "/line 9000$\n");
    until(&mut app, wait, "the error", |app| {
        status(app).contains("disk full")
    })
    .await;
    assert_eq!(app.full_anchor(), None, "the view still follows");
}
