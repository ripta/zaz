//! A task can leave a process behind that keeps its output open and goes on printing. Nobody reads
//! those lines once the run is over, so they must cost zaz next to nothing.
//!
//! The CPU time is measured for the whole test process, so this file holds one test.

use std::time::Duration;

use nix::sys::signal::Signal;
use zaz_process::{Executor, SignalHandler};

/// Kills the process a run left behind, however the test ends.
struct LeftBehind(i32);

impl Drop for LeftBehind {
    fn drop(&mut self) {
        let _ = SignalHandler::send(self.0, Signal::SIGKILL);
    }
}

fn cpu_time() -> Duration {
    // SAFETY: `rusage` is plain integers, for which all zeroes is a value.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };

    // SAFETY: `usage` is valid and writable for the whole call.
    let read = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    assert_eq!(read, 0);

    let time = |value: libc::timeval| {
        Duration::from_secs(value.tv_sec as u64) + Duration::from_micros(value.tv_usec as u64)
    };

    time(usage.ru_utime) + time(usage.ru_stime)
}

/// The process without a newline catches a reader that looks for the end of its run only between
/// lines. Such a reader never looks, and holds everything it reads. Also catches a reader that
/// closes the pipe instead, which kills the process at its next write.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_process_left_behind_prints_on_at_almost_no_cost() {
    let executor = Executor::new(Some("/bin/sh".to_string()));

    for printed in ["y", "y\\n"] {
        let output = executor
            .run(&format!(
                "perl -e 'sleep 1; $out = \"{printed}\" x 1000; print $out while 1' & echo $!"
            ))
            .await
            .unwrap();
        let left_behind = LeftBehind(output.stdout[0].parse().unwrap());

        // Past the process's own wait, which keeps its flood out of the run.
        tokio::time::sleep(Duration::from_millis(1500)).await;

        let before = cpu_time();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let spent = cpu_time() - before;

        assert!(
            spent < Duration::from_millis(250),
            "{printed:?} cost {spent:?} of CPU time in 1s"
        );
        assert!(
            SignalHandler::is_alive(left_behind.0),
            "the process that printed {printed:?} was killed"
        );
    }
}
