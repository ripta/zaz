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

/// An interrupted `cargo clean` deletes `CACHEDIR.TAG` before the build output, and later builds never
/// write it again. The script must still clean a workspace's own target directory then. Otherwise one
/// interrupted clean turns the limits off for good.
#[test]
fn a_workspaces_own_target_is_cleaned_without_its_tag() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = TempDir::new().unwrap();
    std::fs::write(
        workspace.path().join("Cargo.toml"),
        "[package]\nname = \"cleaned\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(workspace.path().join("src")).unwrap();
    std::fs::write(workspace.path().join("src/lib.rs"), "").unwrap();
    let target = workspace.path().join("target");
    std::fs::create_dir_all(target.join("debug")).unwrap();
    std::fs::write(target.join("debug/stale.o"), "stale").unwrap();

    // `make clean-over CARGO_TARGET_DIR=<dir>` exports the variable to the script as well.
    let output = Command::new(root.join("bin/clean-over.sh"))
        .arg(&target)
        .args(["0", "0"])
        .env("CARGO_TARGET_DIR", &target)
        .current_dir(root)
        .output()
        .expect("run clean-over.sh");
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(output.status.success(), "{stderr}");
    assert!(!target.exists(), "the target directory is still there");
}
