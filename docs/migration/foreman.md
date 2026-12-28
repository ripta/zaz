# Workflow mapping: foreman, overmind, Procfile

zaz is not a Procfile runner. The overlap with foreman, overmind, and the
broader Procfile ecosystem is narrow: "run a named set of long-running
processes from one config." Everything else — formation control, `$PORT`
allocation, `Procfile.export` to systemd/upstart — is out of scope. `.env`
loading maps to `env_file`. This page documents the part that does map.

If your motivation for using foreman or overmind was file-watching with a
restart, see [modd.md](modd.md) instead. zaz's services restart on file
changes per group; Procfile runners do not.

## Procfile to zaz

A Procfile is a list of `name: command` lines. Each line becomes a
`[[group.service]]` inside a single group whose `patterns = []` so it
runs on startup and stays up:

```text
# Procfile
web: bundle exec puma -p 3000
worker: bundle exec sidekiq
clock: bundle exec clockwork config/clock.rb
```

```toml
# zaz.toml
[[group]]
name = "procfile"
patterns = []

  [[group.service]]
  name = "web"
  command = "bundle exec puma -p 3000"

  [[group.service]]
  name = "worker"
  command = "bundle exec sidekiq"

  [[group.service]]
  name = "clock"
  command = "bundle exec clockwork config/clock.rb"
```

`patterns = []` is the standalone-service pattern: no file watching, the
services start with the rest of the service set and stay up until zaz
exits. The validator rejects empty groups, so the services are required.

## Command mapping

| foreman / overmind | zaz |
|--------------------|-----|
| `foreman start` | `zaz run-daemon` (foreground) or `zaz start` (background) |
| `foreman start NAME` | not directly supported; run `zaz` and start with one group via `depends_on` separation |
| `foreman run CMD` | `zaz run-tasks` if the command is one of the configured tasks; otherwise run it directly |
| `foreman check Procfile` | `zaz check` |
| `overmind start` | `zaz run-daemon` |
| `overmind restart NAME` | `zaz restart-process GROUP NAME` for one service, or `zaz restart-group GROUP` for its group |
| `overmind connect NAME` | not supported; zaz does not expose a per-service TTY connect surface |

`zaz restart-process` restarts one service and leaves the rest of its group
running. A file change still restarts a whole group. Split processes that
need independent restart cycles on file changes into separate groups with
no `depends_on` between them.

## Environment variables

foreman loads a `.env` file by default. zaz loads one when you name it with
`env_file`. zaz does not allocate `$PORT` across processes. Use the explicit
`[variables]` and `env` tables described in
[../configuration.md](../configuration.md):

```toml
[variables]
port = "3000"

[[group]]
name = "procfile"
patterns = []
env_file = ".env"

  [group.env]
  RACK_ENV = "development"

  [[group.service]]
  name = "web"
  command = "bundle exec puma -p ${port}"
```

`env_file` takes one path. A relative path resolves against the directory that
holds `zaz.toml`. Put it in `[settings]` to load it into every process, on a
group to load it into that group, or on a single task or service.

A missing `.env` fails config load, so a fresh clone without one fails until
the file exists. `zaz check` lists a missing file and still passes. See
[Environment loading](../configuration.md#environment-loading).

zaz parses a portable subset of the dotenv format. Values in a foreman `.env`
usually fit. These do not:

- A `$` or `${VAR}` outside single quotes. zaz does no expansion, and a `$` in
  an unquoted or double-quoted value is a parse error. Single-quote a literal
  `$`.
- A comment after a value on the same line. Move it to its own line.
- Whitespace around `=`, or whitespace in an unquoted value.

Every error names the line and says how to fix it. Edits to the file reload
the groups that use it, without `zaz reload`.

For a `.env` that a tool must evaluate, use `env_command` instead. The
[direnv example](../examples/direnv/README.md) shows how.

## What zaz does not provide

- **Process replica counts.** `foreman start -m web=2,worker=3` has no
  zaz equivalent. Each `[[group.service]]` is exactly one process.
- **`$PORT` macro.** zaz does not allocate ports across services.
- **`Procfile.export` to systemd / upstart.** zaz expects to be the
  long-running process; for service-manager integration, run
  `zaz start` from a systemd unit (the `pty-less-environment` example
  shows the relevant config flags).
- **Per-process attach / connect.** overmind's `overmind connect NAME`
  attaches to a tmux pane; zaz does not start a tmux session per
  service. Use the TUI ([../tui.md](../tui.md)) for live log viewing.

## See also

- [modd.md](modd.md) — full migration guide for users who actually want
  file-watching restarts.
- [../examples/pty-less-environment/](../examples/pty-less-environment/README.md)
  — the closest existing example to a service-manager-friendly service
  set.
- [../configuration.md](../configuration.md) — `[variables]`, `env`,
  `env_file`, `signal`, and `delay` reference.
