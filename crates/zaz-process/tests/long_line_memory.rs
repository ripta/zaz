//! A line that never ends passes through zaz as it is printed, and is not held in full.
//!
//! The peak memory is that of the whole test process, so this file holds one test.

use zaz_process::{output_channel, Executor, OutputLine};

const PRINTED: usize = 8 << 20;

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

/// Catches a reader that collects a line until its newline, however long it gets. Also catches a
/// queue that fills up with long pieces, since nothing reads it until the command has printed far
/// more than it may hold.
#[tokio::test]
async fn a_line_without_an_end_takes_little_memory() {
    let run = Executor::new(Some("/bin/sh".to_string()))
        .spawn_streaming(&format!(
            "dd if=/dev/zero bs=65536 count={} 2>/dev/null | tr '\\0' x",
            PRINTED / 65536
        ))
        .unwrap();
    let (tx, mut rx) = output_channel();

    let before = peak_memory();
    let driver = tokio::spawn(run.stream(tx));

    // Until the queue takes no more, or the command is done.
    let mut turns = 0;
    while turns < 200 && !driver.is_finished() {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        turns += 1;
    }

    let mut seen = 0;
    while let Some(line) = rx.recv().await {
        let (OutputLine::Stdout(piece) | OutputLine::Stderr(piece)) = line;
        seen += piece.text.len();
    }
    driver.await.unwrap().unwrap();
    let grown = peak_memory() - before;

    assert_eq!(seen, PRINTED);
    assert!(
        grown < 4 << 20,
        "{} KiB more for a line of {} KiB",
        grown >> 10,
        PRINTED >> 10
    );
}
