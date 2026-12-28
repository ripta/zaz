//! End-to-end coverage for the order in which saved files restart dependent groups.
//!
//! The daemon is real and so is the watcher. The engine tests hand a change to the engine
//! themselves. They cannot show the order in which processes start when the change is a file that
//! the watcher of the real binary reports. Each service and task appends its name to one trace file,
//! so the file holds that order.

mod support;

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};
use support::{await_log_lines, get_logs, StartedDaemon};
use tempfile::TempDir;

const WAIT: Duration = Duration::from_secs(20);

fn wait_for_lines(trace: &Path, count: usize) -> Vec<String> {
    let deadline = Instant::now() + WAIT;

    loop {
        let lines: Vec<String> = std::fs::read_to_string(trace)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect();

        if lines.len() >= count {
            return lines;
        }

        assert!(Instant::now() < deadline, "only saw {lines:?}");
        thread::sleep(Duration::from_millis(25));
    }
}

/// `c` depends on `a` and `b`, and `b` on `a`, with a task that ends only when the test lets it. A
/// save of `a` starts `c` once, after the new `b`. The second save shows that no further start of
/// `c` followed the first one.
/// Catches a cascade that signals `c` for `a` and again for `b`.
#[test]
fn a_save_restarts_the_shared_dependent_once_after_its_other_dependency() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path().canonicalize().unwrap();
    let socket = temp.path().join("daemon.sock");
    let trace = dir.join("trace");
    std::fs::create_dir(dir.join("src")).unwrap();

    // `b` reads ready only once its new process has written its line, since the old one removes
    // the marker as it stops.
    let config = r#"
[[group]]
name = "a"
patterns = ["src/*.a"]

[[group.service]]
name = "a"
command = "echo a >> trace; exec sleep 30"
no_pty = true

[[group]]
name = "b"
patterns = ["src/*.b"]
depends_on = ["a"]

[[group.task]]
name = "build"
command = "while [ -f zaz.toml ] && [ ! -f go ]; do sleep 0.02; done; rm go; echo build >> trace"

[[group.service]]
name = "b"
command = "trap 'rm -f b.up; exit 0' TERM; echo b >> trace; touch b.up; while true; do sleep 0.05; done"
ready_check = "test -f b.up"
ready_poll_interval = "20ms"
no_pty = true

[[group]]
name = "c"
patterns = ["src/*.c"]
depends_on = ["a", "b"]

[[group.service]]
name = "c"
command = "echo c >> trace; exec sleep 30"
no_pty = true
"#;
    let config_path = dir.join("zaz.toml");
    std::fs::write(&config_path, config).unwrap();
    let go = dir.join("go");
    let _daemon = StartedDaemon::launch(&dir, &config_path, &socket);

    // `a` reads ready once it is spawned, which can be before its shell has written its line.
    wait_for_lines(&trace, 1);
    std::fs::write(&go, "").unwrap();

    let round = ["a", "build", "b", "c"];
    assert_eq!(wait_for_lines(&trace, 4), round);

    for (save, seen) in [("one.a", 8), ("two.a", 12)] {
        let before = get_logs(
            &socket,
            None,
            "c",
            None,
            Some(1024),
            Some("restart waits for"),
        );
        let next = before.total_count.unwrap_or(before.lines.len()) + 1;
        std::fs::write(dir.join("src").join(save), "changed").unwrap();

        // The build stays shut until the new `a` has started and the daemon says `c` waits, so a
        // `c` that did not wait has had its chance to start first.
        wait_for_lines(&trace, seen - 3);
        await_log_lines(&socket, None, "c", "restart waits for", next, WAIT);
        std::fs::write(&go, "").unwrap();

        let lines = wait_for_lines(&trace, seen);
        assert_eq!(lines[seen - 4..], round, "{lines:?}");
    }
}
