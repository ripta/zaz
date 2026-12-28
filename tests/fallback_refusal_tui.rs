//! The TUI's connection against a `/tmp` fallback it will not use.
//!
//! The connection runs in this process, so the fallback is named by an environment variable of
//! this process. Keep this file to one test, so no other test reads the environment beside it.
//!
//! Only a debug build reads that variable. A release build would use the user's real directory, so
//! the test is left out of one.
#![cfg(debug_assertions)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use zaz_tui::DaemonConnection;

fn set_mode(dir: &Path, mode: u32) {
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
}

async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Catches a refusal that reads as no daemon, and a connection that gives up on a directory the
/// user can still fix.
#[tokio::test]
async fn a_connection_says_why_it_is_refused_until_the_directory_is_fixed() {
    let temp = TempDir::new().unwrap();
    let uid = std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(temp.path()).unwrap());
    let dir = temp.path().join(format!("zaz-{uid}"));
    std::fs::create_dir(&dir).unwrap();
    set_mode(&dir, 0o777);
    std::env::set_var("ZAZ_TEST_TMP_DIR", temp.path());

    let connection = DaemonConnection::connect(&dir.join("x.sock")).await;

    wait_until("the refusal", || connection.refusal().is_some()).await;
    let reason = connection.refusal().unwrap();
    assert!(reason.contains(&dir.display().to_string()), "{reason}");
    assert!(reason.contains("Remove it, or set HOME"), "{reason}");

    set_mode(&dir, 0o700);

    // Nothing listens on the socket, which is not a refusal.
    wait_until("the refusal to clear", || connection.refusal().is_none()).await;
    assert!(!connection.is_connected());
}
