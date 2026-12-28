//! Keeps the suite off the state directory of whoever runs it.

mod support;

use std::path::Path;
use std::thread;

/// Catches a test that spawns zaz with whatever state directory the runner has, where it would
/// leave logs and records behind. `zaz_command` in `support` is the one way to spawn it.
///
/// A spawn through a PTY takes its own builder, so this cannot see that one.
#[test]
fn every_test_spawns_zaz_through_the_isolating_command() {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let direct = ["Command::new(zaz", "_bin())"].concat();

    let offenders: Vec<String> = std::fs::read_dir(tests)
        .expect("read the tests directory")
        .map(|entry| entry.expect("read a directory entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "rs"))
        .filter(|path| {
            let text = std::fs::read_to_string(path).expect("read a test file");
            text.lines()
                .any(|line| line.contains(&direct) && !line.contains("CommandBuilder"))
        })
        .map(|path| path.display().to_string())
        .collect();

    assert_eq!(offenders, Vec::<String>::new());
}

/// The harness runs each test on a thread of its own, and waits for that thread to end. Catches a
/// state directory that tests share, or that outlives its test with a store in it.
#[test]
fn each_test_gets_a_state_directory_that_goes_with_it() {
    let of_one_test = || {
        thread::spawn(|| {
            let state = support::test_state_home();
            assert_eq!(state, support::test_state_home());
            std::fs::create_dir_all(state.join("zaz")).expect("write into the state directory");
            state
        })
        .join()
        .expect("the thread ends")
    };

    let (first, second) = (of_one_test(), of_one_test());

    assert_ne!(first, second);
    assert!(!first.exists(), "{} stays behind", first.display());
    assert!(!second.exists(), "{} stays behind", second.display());
}
