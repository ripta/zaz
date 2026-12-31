//! End-to-end coverage for the count of watched files that a status reply carries.
//!
//! Each test runs a real daemon and reads the reply off its socket. The daemon's own logs sit in
//! the config directory, so the patterns here never match them.

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use support::{send_raw_lines, StartedDaemon};
use tempfile::TempDir;
use zaz_daemon::{ApiRequest, ApiResponse};

const WAIT: Duration = Duration::from_secs(20);

struct Project {
    // The daemon is declared first so it stops before its directory goes away.
    daemon: Option<StartedDaemon>,
    temp: TempDir,
    dir: PathBuf,
    socket: PathBuf,
}

impl Project {
    fn new() -> Self {
        let temp = TempDir::new().unwrap();
        let dir = temp.path().canonicalize().unwrap().join("project");
        let socket = temp.path().join("daemon.sock");
        fs::create_dir(&dir).unwrap();

        Self {
            daemon: None,
            temp,
            dir,
            socket,
        }
    }

    /// A directory beside the config directory, on the same filesystem and outside it.
    fn outside(&self) -> PathBuf {
        let outside = self.temp.path().canonicalize().unwrap().join("outside");
        fs::create_dir_all(&outside).unwrap();

        outside
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn start(&mut self, config: &str) {
        let dir = self.dir.clone();
        self.start_in(&dir, config);
    }

    /// Start the daemon with the config directory spelled as `dir`.
    fn start_in(&mut self, dir: &Path, config: &str) {
        self.write("zaz.toml", config);
        self.daemon = Some(StartedDaemon::launch(
            dir,
            &dir.join("zaz.toml"),
            &self.socket,
        ));
    }

    fn count(&self) -> Option<usize> {
        let request = serde_json::to_string(&ApiRequest::Status).unwrap();
        let reply = send_raw_lines(&self.socket, &[&request]).pop().unwrap();

        match reply {
            ApiResponse::Status { state } => state.watched_file_count,
            other => panic!("expected a status reply, got {other:?}"),
        }
    }

    fn wait_for_count(&self, expected: usize) {
        let deadline = Instant::now() + WAIT;

        loop {
            let count = self.count();
            if count == Some(expected) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the count stayed {count:?}, not {expected}"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
}

fn group(name: &str, patterns: &str) -> String {
    format!("[[group]]\nname = \"{name}\"\npatterns = [{patterns}]\n")
}

/// Two groups, one of which ignores a file the other matches, so each file counts once.
#[test]
fn a_status_reply_counts_the_matching_files() {
    let mut project = Project::new();
    for name in ["a.rs", "sub/b.rs", "sub/gen.rs", "notes.txt", ".env"] {
        project.write(name, "A=1\n");
    }

    project.start(&format!(
        "[[group]]\nname = \"a\"\nenv_file = \".env\"\npatterns = [\"**/*.rs\"]\n\
         ignore = [\"sub/gen.rs\"]\n{}",
        group("b", "\"sub/*.rs\"")
    ));

    project.wait_for_count(4);
}

#[test]
fn the_count_follows_a_created_and_a_deleted_file() {
    let mut project = Project::new();
    project.write("a.rs", "x");
    project.start(&group("a", "\"**/*.rs\""));
    project.wait_for_count(1);

    project.write("b.rs", "x");
    project.wait_for_count(2);

    fs::remove_file(project.dir.join("a.rs")).unwrap();
    project.wait_for_count(1);
}

/// The whole directory arrives as one event that names no file in it.
#[test]
fn the_count_follows_a_directory_moved_in_and_out() {
    let mut project = Project::new();
    project.write("a.rs", "x");
    let outside = project.outside();
    fs::create_dir_all(outside.join("pkg/deep")).unwrap();
    fs::write(outside.join("pkg/b.rs"), "x").unwrap();
    fs::write(outside.join("pkg/deep/c.rs"), "x").unwrap();
    project.start(&group("a", "\"**/*.rs\""));
    project.wait_for_count(1);

    fs::rename(outside.join("pkg"), project.dir.join("pkg")).unwrap();
    project.wait_for_count(3);

    fs::rename(project.dir.join("pkg"), outside.join("pkg")).unwrap();
    project.wait_for_count(1);
}

/// Catches a directory that takes its files along with no group told, and a group that runs though
/// it lost no file.
#[test]
fn a_directory_moved_away_runs_the_groups_of_its_files() {
    let mut project = Project::new();
    for name in [
        "src/pkg/b.rs",
        "src/pkg/deep/c.rs",
        "src/pkg/notes.md",
        "a.txt",
    ] {
        project.write(name, "x");
    }
    let log = |file: &str| {
        format!(
            "[[group.task]]\nname = \"log\"\ncommand = 'echo ${{zaz:files}} >> {file}'\n\
             on_change_only = true\n"
        )
    };
    project.start(&format!(
        "[settings]\ndebounce = \"20ms\"\n{}{}{}{}",
        group("rust", "\"src/**/*.rs\""),
        log("rust.log"),
        group("text", "\"**/*.txt\""),
        log("text.log"),
    ));
    project.wait_for_count(3);
    let wait_for_log = |file: &str| {
        let deadline = Instant::now() + WAIT;
        loop {
            let text = fs::read_to_string(project.dir.join(file)).unwrap_or_default();
            if text.ends_with('\n') {
                return text;
            }
            assert!(Instant::now() < deadline, "{file} was never written");
            thread::sleep(Duration::from_millis(50));
        }
    };

    fs::rename(project.dir.join("src/pkg"), project.outside().join("pkg")).unwrap();
    let mut files: Vec<String> = wait_for_log("rust.log")
        .split_whitespace()
        .map(str::to_string)
        .collect();
    files.sort();
    assert_eq!(files.len(), 2, "{files:?}");
    assert!(files[0].ends_with("src/pkg/b.rs"), "{files:?}");
    assert!(files[1].ends_with("src/pkg/deep/c.rs"), "{files:?}");

    // The first run of this group names the save, so the move did not run it.
    project.write("a.txt", "y");
    let text = wait_for_log("text.log");
    assert_eq!(text.split_whitespace().count(), 1, "{text}");
    assert!(text.trim_end().ends_with("a.txt"), "{text}");
}

/// A group with no patterns still watches its sources.
#[test]
fn the_count_follows_a_source_outside_the_config_directory() {
    let mut project = Project::new();
    let env = project.outside().join("app.env");
    fs::write(&env, "A=1\n").unwrap();
    project.start(&format!(
        "[[group]]\nname = \"a\"\nenv_file = \"{}\"\n\
         [[group.task]]\nname = \"t\"\ncommand = \"true\"\n",
        env.display()
    ));
    project.wait_for_count(1);

    fs::remove_file(&env).unwrap();
    project.wait_for_count(0);

    fs::write(&env, "A=2\n").unwrap();
    project.wait_for_count(1);
}

/// Catches a walk that waits for the tree to go quiet.
#[test]
fn a_steady_writer_does_not_stop_the_count() {
    let mut project = Project::new();
    project.write("a.rs", "x");
    project.start(&group("a", "\"**/*.rs\""));
    project.wait_for_count(1);

    let done = AtomicBool::new(false);
    let scratch = project.dir.join("scratch.tmp");
    thread::scope(|scope| {
        scope.spawn(|| {
            // Bounded, so that a failed wait below does not leave the scope waiting on it.
            let deadline = Instant::now() + WAIT * 2;
            while !done.load(Ordering::Relaxed) && Instant::now() < deadline {
                let _ = fs::write(&scratch, "x");
                let _ = fs::remove_file(&scratch);
                thread::sleep(Duration::from_millis(20));
            }
        });

        for (name, expected) in [("b.rs", 2), ("c.rs", 3)] {
            fs::write(project.dir.join(name), "x").unwrap();
            project.wait_for_count(expected);
        }
        done.store(true, Ordering::Relaxed);
    });
}

/// Linux events carry the path as it was watched, and macOS ones the resolved path. An absolute
/// pattern through the link therefore fires on Linux only, and counts only there.
#[test]
fn a_pattern_through_a_link_counts_only_where_it_fires() {
    let mut project = Project::new();
    project.write("a.rs", "x");
    project.write("sub/b.rs", "x");
    let link = project.temp.path().canonicalize().unwrap().join("link");
    std::os::unix::fs::symlink(&project.dir, &link).unwrap();

    project.start_in(
        &link,
        &group("a", &format!("\"a.rs\", \"{}/sub/*.rs\"", link.display())),
    );

    project.wait_for_count(if cfg!(target_os = "linux") { 2 } else { 1 });
}

/// The walk opens every directory, which queues inotify events. Catches a walk that fills the
/// queue, so that a save made meanwhile is dropped and its group never runs.
///
/// The tree holds more directories than the kernel's default queue holds events. A queue overflows
/// only when its reader falls behind the walk, which a test cannot force. So this is a measurement
/// to run by hand after a change to the walk or to how events are read.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "cannot force a queue overflow; run by name with --ignored"]
fn a_save_during_walks_of_a_large_tree_fires() {
    const DIRS: usize = 17_000;

    let watches = fs::read_to_string("/proc/sys/fs/inotify/max_user_watches")
        .ok()
        .and_then(|limit| limit.trim().parse::<usize>().ok());
    assert!(
        !watches.is_some_and(|limit| limit < DIRS * 3),
        "this needs more inotify watches than max_user_watches allows: {watches:?}"
    );

    let mut project = Project::new();
    for i in 0..DIRS {
        fs::create_dir_all(project.dir.join(format!("tree/{}/{i}", i % 100))).unwrap();
    }
    let saved: Vec<String> = (0..40).map(|i| format!("tree/0/f{i}.rs")).collect();
    for name in &saved {
        project.write(name, "0");
    }
    project.start(&format!(
        "[settings]\ndebounce = \"20ms\"\n{}\
         [[group.task]]\nname = \"log\"\ncommand = 'echo ${{zaz:files}} >> saves.log'\n",
        group("a", "\"tree/**/*.rs\"")
    ));
    project.wait_for_count(saved.len());

    // The new files leave the count out of date for as long as the saves go on. Walks start at
    // least 1 s apart, so only some saves can fall during one. A passing run shows that every save
    // fired, and not that any particular one met a walk.
    for (i, name) in saved.iter().enumerate() {
        project.write(&format!("tree/1/new{i}.rs"), "x");
        project.write(name, "1");
        thread::sleep(Duration::from_millis(100));
    }

    let deadline = Instant::now() + WAIT;
    loop {
        let fired = fs::read_to_string(project.dir.join("saves.log")).unwrap_or_default();
        let fired: Vec<&str> = fired.split_whitespace().collect();
        let missing: Vec<&String> = saved
            .iter()
            .filter(|name| !fired.iter().any(|path| path.ends_with(name.as_str())))
            .collect();
        if missing.is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "saves never fired: {missing:?}");
        thread::sleep(Duration::from_millis(50));
    }
    project.wait_for_count(saved.len() * 2);
}
