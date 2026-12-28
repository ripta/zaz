# zaz

zaz :: putting the zaz in pizzazz

A modern file-watching task runner and process manager for development
environments, heavily inspired by `modd`.

## Overview

zaz watches files, runs tasks, and supervises long-running services. A
background daemon owns process state and exposes a Unix socket API; the TUI,
control commands, and MCP tool server are all clients of that daemon. `zaz run-tasks`
runs the tasks once without a daemon.

## Install

Download the latest release for macOS on Apple Silicon:

```bash
curl -fLo zaz https://github.com/space-armada/zaz/releases/latest/download/zaz-aarch64-apple-darwin
chmod +x zaz
```

Or for Linux on x86-64:

```bash
curl -fLo zaz https://github.com/space-armada/zaz/releases/latest/download/zaz-x86_64-unknown-linux-gnu
chmod +x zaz
```

Then move `zaz` to a directory on your `PATH`. On a Linux with glibc older than 2.39, such as Debian
12, each command prints a `GLIBC_2.39` warning. zaz still works there.

For any other platform, build from a clone of this repo:

```bash
cargo install --locked --path .   # or: make install
```

Build without installing:

```bash
cargo build --release    # or: make release
```

The `Makefile` lists the common dev targets (`build`, `test`, `lint`, `fmt`,
`ci`, `watch`).

## Quick start

Create a `zaz.toml` in your project root:

```toml
[[group]]
name = "backend"
patterns = ["**/*.go"]

[[group.task]]
name = "build"
command = "go build -o ./bin/server ./cmd/server"

[[group.service]]
name = "server"
command = "./bin/server"
```

Run zaz:

```bash
zaz
```

Plain `zaz` opens the TUI. If a daemon is already running for the target
socket, the TUI reuses it; otherwise zaz autostarts one. Both `zaz.toml` and
`zaz.json` are accepted; see [docs/configuration.md](docs/configuration.md)
for the full schema.

## Core concepts

- **Groups** bind a set of file patterns to one or more commands. When a
  watched file changes, the group's tasks and services are re-run.
- **Tasks** run to completion. Use them for builds, tests, codegen, or any
  step that finishes.
- **Services** are long-running processes. zaz starts them on launch and
  signals them on change so they restart cleanly.
- **Patterns** are glob expressions over the working tree; a group can also
  list `ignore` patterns.
- **`depends_on`** orders groups so one group's tasks can complete before
  another starts (for example, build before serve).

## Lifecycle

The daemon is the source of truth for process state. Plain `zaz` autostarts a
daemon if needed and opens the TUI against it. `zaz start` launches a daemon
in the background; `zaz stop` and `zaz status` manage and inspect it. `zaz run-daemon`
runs the daemon in the foreground for direct supervision. `zaz run-tasks`
runs the configured tasks once and exits without starting a daemon. Full
command, flag, and exit-code reference lives in
[docs/cli.md](docs/cli.md).

## Documentation

- [docs/configuration.md](docs/configuration.md) — project config
  (`zaz.toml`/`zaz.json`) reference.
- [docs/user-configuration.md](docs/user-configuration.md) — per-user
  preferences, XDG paths, the optional SQLite log persistence backend
  (`[log_storage]`), and run records (`[records]`).
- [docs/cli.md](docs/cli.md) — CLI command, flag, exit-code, and log-file
  reference.
- [docs/tui.md](docs/tui.md) — TUI styles, modes, and keyboard shortcuts.
- [docs/mcp.md](docs/mcp.md) — MCP tool server (`zaz mcp`) and client
  configuration.

## License

MIT
