//! Coverage for `bin/publish-release.sh`, which a tag build runs to publish the GitHub release.
//!
//! The script talks to a fake of the Google and GitHub APIs through the real `curl`, and `gh` is a stub
//! that records its arguments. This cannot show that GitHub accepts the App's key or its permissions.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tempfile::TempDir;

const BAD_CREDENTIALS: (u16, &str) = (401, r#"{"message":"Bad credentials","status":"401"}"#);

struct Published {
    output: Output,
    /// What `gh` was run with, or `None` when the script never got that far.
    gh: Option<String>,
    compares: usize,
}

impl Published {
    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.output.stderr).into_owned()
    }
}

/// Runs the script. The comparison with main gets each answer in turn, and then the last one again.
fn publish(compare: &'static [(u16, &'static str)]) -> Published {
    let dir = TempDir::new().unwrap();
    let key = Command::new("openssl")
        .args(["genrsa", "2048"])
        .output()
        .expect("run openssl");
    assert!(key.status.success(), "openssl made no key");
    let encoded = Command::new("bash")
        .args(["-c", "printf '%s\\n' \"$0\" | openssl base64 -A"])
        .arg(String::from_utf8(key.stdout).unwrap().trim_end())
        .output()
        .expect("encode the key");
    let secret = format!(
        r#"{{"payload":{{"data":"{}"}}}}"#,
        String::from_utf8(encoded.stdout).unwrap()
    );

    let compares = Arc::new(AtomicUsize::new(0));
    let api = serve(secret, compare, Arc::clone(&compares));

    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let gh = bin.join("gh");
    std::fs::write(
        &gh,
        "#!/usr/bin/env bash\nprintf '%s\\n' \"$GH_TOKEN\" \"$@\" > \"$GH_LOG\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let gh_log = dir.path().join("gh.log");
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());

    let output = Command::new(Path::new(env!("CARGO_MANIFEST_DIR")).join("bin/publish-release.sh"))
        .args(["v1.2.3", "abc123", "zaz-linux", "zaz-macos"])
        .env("PATH", path)
        .env("GH_LOG", &gh_log)
        .env("APP_ID", "1")
        .env("PROJECT_ID", "project")
        .env("GITHUB_API", &api)
        .env("METADATA_API", &api)
        .env("SECRETS_API", &api)
        .env("RETRY_DELAY", "0")
        .env("NO_PROXY", "127.0.0.1")
        .current_dir(dir.path())
        .output()
        .expect("run publish-release.sh");

    Published {
        output,
        gh: std::fs::read_to_string(gh_log).ok(),
        compares: compares.load(Ordering::SeqCst),
    }
}

/// Serves the fake APIs until the test process ends, and returns their base URL.
fn serve(
    secret: String,
    compare: &'static [(u16, &'static str)],
    compares: Arc<AtomicUsize>,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());

    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut lines = BufReader::new(stream.try_clone().unwrap())
                .lines()
                .map(|line| line.unwrap())
                .take_while(|line| !line.is_empty());
            let request = lines.next().unwrap();
            let headers: Vec<String> = lines.collect();
            let route = request.trim_end_matches(" HTTP/1.1");

            let (status, body) = match route {
                "GET /computeMetadata/v1/instance/service-accounts/default/token" => {
                    (200, r#"{"access_token":"google"}"#)
                }
                "GET /v1/projects/project/secrets/beermaid-app-key/versions/latest:access" => {
                    (200, secret.as_str())
                }
                "GET /repos/space-armada/zaz/installation" => (200, r#"{"id":7}"#),
                "POST /app/installations/7/access_tokens" => (201, r#"{"token":"ghs_fake"}"#),
                _ if !headers.iter().any(|h| h.ends_with(" ghs_fake")) => BAD_CREDENTIALS,
                "GET /repos/space-armada/zaz/compare/main...abc123" => {
                    let nth = compares.fetch_add(1, Ordering::SeqCst);
                    compare[nth.min(compare.len() - 1)]
                }
                "GET /repos/space-armada/zaz/git/ref/tags/v1.2.3" => {
                    (200, r#"{"object":{"sha":"def456"}}"#)
                }
                "GET /repos/space-armada/zaz/git/tags/def456" => {
                    (200, r#"{"message":"2026-01-02:\n\n- Größer \"fixes\"\n"}"#)
                }
                _ => (404, r#"{"message":"Not Found"}"#),
            };
            write!(
                stream,
                "HTTP/1.1 {status} Fake\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });

    url
}

/// A release build takes over 20 minutes, so one brief failure at its end must not waste it.
#[test]
fn a_request_that_fails_once_still_publishes_the_release() {
    let published = publish(&[
        (502, "<html>Bad Gateway</html>"),
        (200, r#"{"status":"identical"}"#),
    ]);

    assert!(published.output.status.success(), "{}", published.stderr());
    assert_eq!(
        published.gh.as_deref(),
        Some(
            "ghs_fake\nrelease\ncreate\nv1.2.3\n--repo\nspace-armada/zaz\n--verify-tag\n--notes\n\
             2026-01-02:\n\n- Größer \"fixes\"\nzaz-linux\nzaz-macos\n"
        )
    );
}

/// A failed request must not read as an answer. Read as one, a refused token says that the tag is
/// not on main, which sends whoever reads the log after the wrong cause.
#[test]
fn a_failed_request_is_named_and_is_not_an_answer() {
    let published = publish(&[BAD_CREDENTIALS]);
    let stderr = published.stderr();

    assert!(!published.output.status.success(), "{stderr}");
    assert!(
        stderr.contains("/compare/main...abc123 failed, attempt 5 of 5: HTTP 401, Bad credentials"),
        "{stderr}"
    );
    assert!(!stderr.contains("not on main"), "{stderr}");
    assert!(!stderr.contains("ghs_fake"), "the log has the token");
    assert_eq!(published.compares, 5);
    assert_eq!(published.gh, None);
}

/// Tag builds skip the test suite, so a commit that main does not have was never tested.
#[test]
fn a_commit_that_is_not_on_main_is_not_released() {
    let published = publish(&[(200, r#"{"status":"diverged"}"#)]);
    let stderr = published.stderr();

    assert!(!published.output.status.success(), "{stderr}");
    assert!(stderr.contains("v1.2.3 is not on main"), "{stderr}");
    assert_eq!(published.compares, 1, "a real answer was retried");
    assert_eq!(published.gh, None);
}
