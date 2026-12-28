//! A run's output passes through zaz on its way to the log, and is not kept by the run.
//!
//! The peak memory is that of the whole test process, so this file holds one test.

use std::time::Duration;

use zaz_process::{output_channel, Executor};

const LINES: usize = 400_000;

fn peak_memory() -> usize {
    // SAFETY: `rusage` is plain integers, for which all zeroes is a value.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };

    // SAFETY: `usage` is valid and writable for the whole call.
    let read = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    assert_eq!(read, 0);

    // macOS counts bytes, and Linux counts KiB.
    let unit = if cfg!(target_os = "macos") { 1 } else { 1024 };
    usage.ru_maxrss as usize * unit
}

/// Catches a run that keeps the lines it has handed on, and one that queues lines without end for a
/// reader slower than the command. Also catches a full queue that drops lines.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_holds_little_of_a_long_output() {
    let run = Executor::new(Some("/bin/sh".to_string()))
        .spawn_streaming(&format!("yes {} | head -n {LINES}", "y".repeat(100)))
        .unwrap();
    let (tx, mut rx) = output_channel();

    let before = peak_memory();
    let driver = tokio::spawn(run.stream(tx));

    // Time for the command to run far ahead of its reader.
    tokio::time::sleep(Duration::from_millis(500)).await;

    let mut seen = 0;
    while rx.recv().await.is_some() {
        seen += 1;
    }
    driver.await.unwrap().unwrap();
    let grown = peak_memory() - before;

    assert_eq!(seen, LINES);
    assert!(
        grown < 16 << 20,
        "{} MiB more for {} MiB of output",
        grown >> 20,
        (LINES * 101) >> 20
    );
}
