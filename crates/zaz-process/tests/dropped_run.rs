//! A run dropped before it ends leaves its process to zaz's reaper alone.
//!
//! The list of dropped processes is one for the whole process, and any test beside this one could
//! reap from it. So this file holds one test.

use std::time::Duration;

use nix::errno::Errno;
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use zaz_process::{reap_abandoned, Executor, StreamingRun};

fn spawn(executor: &Executor) -> (StreamingRun, Pid) {
    let run = executor.spawn_streaming("sleep 30").unwrap();
    let pid = Pid::from_raw(run.pgid().unwrap() as i32);

    (run, pid)
}

/// Kill the dropped run, give anything else that waits on children its turn, and then reap.
async fn only_zaz_reaps(executor: &Executor, pid: Pid, how: &str) {
    kill(pid, Signal::SIGKILL).unwrap();

    // A child that exits while the runtime runs is what makes it look at the ones it holds.
    executor.run("true").await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    // A zombie still takes a signal, so this holds only while nothing has reaped it.
    assert_eq!(kill(pid, None), Ok(()), "{how}: something else reaped it");

    for _ in 0..500 {
        reap_abandoned();
        if kill(pid, None) == Err(Errno::ESRCH) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    panic!("{how}: the process stayed a zombie");
}

/// Catches a dropped run's process being handed to the runtime's own reaper, which could then take
/// the status of whatever reused the pid, and catches one nothing reaps at all.
#[tokio::test]
async fn a_dropped_run_is_reaped_by_zaz_and_by_nothing_else() {
    let executor = Executor::new(Some("/bin/sh".to_string()));

    let (run, pid) = spawn(&executor);
    drop(run);
    only_zaz_reaps(&executor, pid, "dropped before it was driven").await;

    let (run, pid) = spawn(&executor);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let driver = tokio::spawn(run.stream(tx));
    tokio::time::sleep(Duration::from_millis(50)).await;
    driver.abort();
    assert!(driver.await.unwrap_err().is_cancelled());
    only_zaz_reaps(&executor, pid, "aborted while it was driven").await;
}
