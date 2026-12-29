//! A program that can only be the helper that starts a command in a PTY.

fn main() {
    zaz_process::serve_pty_helper();

    std::process::exit(2);
}
