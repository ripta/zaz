//! The TUI's connection against a socket that another user serves.
//!
//! The connection runs in this process, and a debug build reads `ZAZ_TEST_FOREIGN_SOCKET` from
//! this process's environment. Keep this file to one test, so no other test reads the environment
//! beside it. A release build ignores the variable, so the test is left out of one.
#![cfg(debug_assertions)]

use std::io::ErrorKind;
use std::os::unix::net::UnixListener;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use zaz_tui::DaemonConnection;

/// How many connects are waiting on the listener, taking them off it.
fn connects(listener: &UnixListener) -> usize {
    std::iter::from_fn(|| match listener.accept() {
        Ok(_) => Some(()),
        Err(e) if e.kind() == ErrorKind::ConnectionAborted => Some(()),
        Err(e) => {
            assert_eq!(e.kind(), ErrorKind::WouldBlock, "accept: {e}");
            None
        }
    })
    .count()
}

/// Catches a connection that keeps retrying another user's socket, and one that takes the path up
/// again once something else serves it.
#[tokio::test]
async fn a_connection_stops_at_a_socket_another_user_serves() {
    let temp = TempDir::new().unwrap();
    let socket = temp.path().join("x.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    std::env::set_var("ZAZ_TEST_FOREIGN_SOCKET", &socket);

    let connection = DaemonConnection::connect(&socket).await;

    let deadline = Instant::now() + Duration::from_secs(10);
    while connection.refusal().is_none() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the refusal"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let reason = connection.refusal().unwrap();
    assert!(reason.contains(&socket.display().to_string()), "{reason}");
    assert!(reason.contains("served by uid"), "{reason}");
    assert_eq!(connects(&listener), 1);

    // The path now passes every check, so only a connection that gave up stays away. Showing that
    // nothing happens takes real time. A retrying task would come back after 100, 200, and 400 ms.
    std::env::remove_var("ZAZ_TEST_FOREIGN_SOCKET");
    tokio::time::sleep(Duration::from_millis(900)).await;

    assert_eq!(connects(&listener), 0);
    assert!(!connection.is_connected());
    assert_eq!(connection.refusal(), Some(reason));
    connection
        .refresh_status()
        .expect("commands are still taken");
}
