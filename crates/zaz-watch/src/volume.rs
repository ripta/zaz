//! What the volume under a test directory tells apart, asked of the volume itself.

use std::io::Write;
use std::path::Path;

/// Whether `dir`'s volume takes `written` and `asked` for one name. A `false` is reported past the
/// test harness's capture, so that a skipped test shows in its output.
fn takes_as_one(dir: &Path, written: &str, asked: &str, skipped: &str) -> bool {
    let probe = tempfile::tempdir_in(dir).unwrap();
    std::fs::write(probe.path().join(written), "x").unwrap();
    let one = probe.path().join(asked).exists();

    if !one {
        let _ = writeln!(
            std::io::stderr(),
            "SKIPPED: the volume tells {skipped} apart"
        );
    }

    one
}

pub(crate) fn ignores_case(dir: &Path) -> bool {
    takes_as_one(dir, "probe", "PROBE", "letter cases")
}

pub(crate) fn ignores_unicode_form(dir: &Path) -> bool {
    takes_as_one(dir, "e\u{301}", "\u{e9}", "Unicode forms")
}
