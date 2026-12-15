//! End-to-end coverage for the daemon socket's request protocol.

mod support;

use support::{assert_subscribe_requests_are_rejected, StartedDaemon};
use tempfile::TempDir;

const CONFIG: &str = r#"
[[group]]
name = "g"
patterns = []

[[group.daemon]]
name = "d"
command = "sleep 600"
"#;

#[test]
fn removed_subscribe_requests_get_an_unknown_variant_error_and_the_connection_survives() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path().canonicalize().unwrap();
    let socket = dir.join("daemon.sock");
    let config = dir.join("zaz.toml");
    std::fs::write(&config, CONFIG).unwrap();

    let daemon = StartedDaemon::launch(&dir, &config, &socket);

    assert_subscribe_requests_are_rejected(daemon.socket_path());
}
