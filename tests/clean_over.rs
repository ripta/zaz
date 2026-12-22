//! Coverage for `bin/clean-over.sh`, which `make clean-over` runs to keep the build cache in check.

use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

/// Cargo refuses to clean a directory that has no `CACHEDIR.TAG`, so that it never deletes
/// unrelated files. The script must then say so, and leave the directory alone. A script that
/// exits non-zero with nothing printed gives no way to tell why the cache is still over its limits.
///
/// This cannot show what a successful clean prints. That needs a target directory cargo built.
#[test]
fn a_refused_clean_says_why_and_removes_nothing() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let target = TempDir::new().unwrap();
    let kept = target.path().join("kept.txt");
    std::fs::write(&kept, "not build output").unwrap();

    let output = Command::new(root.join("bin/clean-over.sh"))
        .arg(target.path())
        .args(["0", "0"])
        .current_dir(root)
        .output()
        .expect("run clean-over.sh");
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(!output.status.success(), "the refused clean passed");
    assert!(
        stderr.contains("clean-over: cargo clean failed"),
        "{stderr}"
    );
    assert!(stderr.contains("CACHEDIR.TAG"), "{stderr}");
    assert!(stderr.contains("remove it by hand"), "{stderr}");
    assert!(kept.exists(), "the script removed a file cargo refused to");
}
