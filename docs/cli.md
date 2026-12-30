# CLI reference

Reference for every `zaz` subcommand and its flags. The TUI keyboard reference
lives in [tui.md](tui.md). The MCP tool server is documented in
[mcp.md](mcp.md). For the project config and user config schemas, see
[configuration.md](configuration.md) and
[user-configuration.md](user-configuration.md).

This file is the canonical operator reference. Shell completions (`zaz
completions <shell>`) and man pages (`zaz man [COMMAND]`) derive from the same
`clap` definition; see [Generated surfaces](#generated-surfaces) for the sync
model and the error-message contract.

## Overview

`zaz` is the single binary for every workflow: it can launch a TUI, run the
daemon directly in the foreground, start it in the background, query or manage
a running daemon, validate config, and serve as an MCP tool over stdio. With no
subcommand, `zaz` opens the TUI and autostarts a daemon when one is not already
running.

Every subcommand falls into one of four exit-policy categories:

- **Query** — `status`, `show-env`. Report state; `0` means running, `3` means not
  running, `1` means an operational error.
- **Strict-mutating** — `restart-group`, `restart-process`, `reload`. Require
  a running daemon; `1` on absence or API failure.
- **Idempotent-mutating** — `start`, `stop`, `restart`. Ensure a
  postcondition; `0` once it holds, whether or not a daemon ran before. A daemon
  that runs can still fail [`zaz start`](#zaz-start) or
  [`zaz restart`](#zaz-restart).
- **Standalone** — `run-tasks`, `run-daemon`, `check`, `list-default-ignores`,
  `mcp`, `completions`, `man`. Need no running daemon; `0` on success, `1` on
  failure. [`zaz run-daemon`](#zaz-run-daemon) also exits `4` when another daemon
  serves its socket, and [`zaz run-tasks`](#zaz-run-tasks) exits `129`, `130`, or
  `143` when a signal stops it.

A command whose reader closes stdout or stderr, as `zaz status | true` does,
drops the rest of that stream, finishes its work, and exits with its own status.

## Generated surfaces

The single source of truth for every operator-facing CLI artifact is the `clap`
command tree exported by `Cli::command()` in `src/cli.rs`. Three distinct
surfaces derive from it; each is regenerated, never hand-edited:

- **This reference's flag and argument tables.** The `<!-- BEGIN: zaz <name> -->` /
  `<!-- END: zaz <name> -->` blocks inside every subcommand section below are
  emitted by the `xtask` walker at `crates/xtask/src/docs_cli.rs`. Run
  `make docs-cli` to regenerate; `make docs-check` runs the same walker in
  drift-detection mode and is wired into `make ci`. Hand-written prose
  outside the markers is preserved across regenerations.
- **Shell completions.** `zaz completions <shell>` writes a completion
  script to stdout via `clap_complete::generate`. The supported shells are
  whatever `clap_complete::Shell` exposes — bash, zsh, fish, elvish, and
  powershell — without a wrapper enum, so new shells added upstream become
  available without code changes here.
- **Man pages.** `zaz man [COMMAND]` writes a roff document to stdout via
  `clap_mangen::Man`. With no argument the page covers the root `zaz`
  binary; passing a subcommand name renders that subcommand's page with the
  conventional `ZAZ-<NAME>(1)` header. Unknown subcommand names exit
  non-zero with `unknown subcommand: <name>` rather than silently rendering
  the root page.

Richer per-subcommand prose lives in this file rather than in clap's
`long_about` / `after_help` attributes, which are intentionally unset. Keeping
prose in one location avoids the drift risk of two parallel content streams;
completions and man pages stay accurate because they derive from the structural
attributes (flag names, types, short help) that are already the source of every
table in this file.

### Error-message contract

Operator-facing error wording follows a fixed shape. The shape exists so
scripted consumers can parse `zaz` output without regexing free-form prose, and
so operators always know where the recovery suggestion lives.

- **Recovery hints are structured.** Error types whose recovery prose is
  fixed per variant — `DaemonError` in `crates/zaz-daemon/src/error.rs`,
  `McpError` in `crates/zaz-mcp/src/error.rs`, and `ConfigError` in
  `crates/zaz-config/src/error.rs` — expose a
  `pub fn hint(&self) -> Option<&'static str>` accessor. `ValidationError`
  in `crates/zaz-config/src/error.rs` carries an instance-level
  `hint: Option<String>` field instead, because the disambiguation text
  depends on construction-site context.
- **A message explains only what zaz derived.** A path the operator typed
  is echoed back with no commentary. A path zaz picked on their behalf
  gets a labeled line saying where it came from. This rule decides which
  lines a block carries. Two invocations of the same subcommand can print
  different numbers of lines.
- **Annotations and hints share a label column.** The binary's
  `report_error` printer in `src/main.rs` walks the `anyhow` error chain
  and emits an `Error: <message>` line, then any labeled annotation lines
  the error carries, then a `hint: <recovery>` line when a variant in the
  chain exposes one. Every label right-aligns to the same colon, so a
  block with three annotations reads as one paragraph. ANSI coloring needs
  stderr to be a terminal, `NO_COLOR` to be unset or empty, and `TERM` not to
  be `dumb`. So non-TTY consumers see plain text, and substring matchers stay
  stable. A block printed on stdout follows the same rule for stdout.
  `zaz check`'s validation printer does too, deciding for each stream it writes.
  It also puts the message first and `hint:` on its own line beneath, but at its
  own indent rather than in this column.
- **Daemon-API verbs share wording.** The verbs that talk to a running
  daemon (`status`, `show-env`, `restart-group`, `restart-process`, `stop`,
  `reload`) render the daemon's reply through `handle_daemon_response` in
  `src/main.rs`. `restart` renders it too, through the stop it runs. An API
  error reads `<verb> failed: <message>`, and any other response shape
  reads `<verb> returned unexpected response`. The inner `Error:` prefix
  that earlier versions of zaz emitted is gone; the top-level
  `report_error` printer is the only source of that prefix. An absent
  daemon splits two ways: the strict-mutating verbs raise it through
  `connect_or_no_daemon`, while `status` and `stop` call `print_no_daemon`
  themselves so the same block reaches stdout. A refused
  [`/tmp` fallback](#the-tmp-fallback) is not an absent daemon, and neither is
  a [refused socket](#who-can-connect). All of them raise it as an error.

The absent-daemon block carries the most annotation:

```text
no daemon running for /Users/ripta/projects/foo/zaz.toml
     socket: /Users/ripta/.local/state/zaz/224a65439e7efcfa.sock
     config: found by searching upward from the current directory
       hint: start one with `zaz start`
```

A daemon that is starting or stopping is not an absent one. It holds the lock
beside its socket, and nothing can connect to it. Every verb that connects then
exits `1` and names its process ID:

```text
Error: the daemon (pid 86724) is running, but takes no connections
 hint: it is starting, or still stopping its services; run this again in a moment
```

`stop` and `restart` wait for such a daemon instead. The rest of this section is
about a daemon that does not run.

The first line names the config, because that is the artifact the operator
wrote and can open. The socket is a derived address, so it moves to a labeled
line where it reads as evidence rather than as a mystery. Which lines appear
depends on what the operator supplied:

| Operator passed | First line | `socket:` | `config:` |
|-----------------|------------|-----------|-----------|
| `--socket <PATH>` | `no daemon running at <socket>` | omitted | omitted |
| `--config <PATH>` | `no daemon running for <config>` | shown | omitted |
| nothing, config in CWD | `no daemon running for <config>` | shown | omitted |
| nothing, config found above | `no daemon running for <config>` | shown | shown |

An explicit `--socket` derives nothing, so nothing is explained. A config
sitting in the directory the operator is standing in explains itself, because
the printed path already ends there.

The `hint:` line repeats the `--socket` and `--config` flags that the operator
gave, so the suggested `zaz start` reaches the same daemon. Paths stay as typed.
A config or socket that zaz worked out is never added.

| Operator passed | Suggested command | Asks for each project's `--config` |
|-----------------|-------------------|------------------------------------|
| `--config <PATH>` | `zaz start --config <PATH>` | no |
| both flags | `zaz start --socket <SOCKET> --config <PATH>` | no |
| `--socket <SOCKET>` alone | `zaz start --socket <SOCKET>` | yes |
| nothing | `zaz start` | no |
| nothing, at or below a workspace root | `zaz start` | yes |

A hint that asks for them ends with "with a `--config` for each of its
projects".

Each value is quoted for the shell where it needs it. A value that starts with
`-` is written as `--config=<PATH>`. A path that is not UTF-8 cannot be printed
as a command, so the hint names the flags in words.

The advice about a daemon that runs repeats the given flags the same way. It
covers a load error, a failed environment refresh, and a daemon that already
runs. So a suggested `zaz stop --config <PATH>` never stops the daemon of the
project in the current directory instead.

Where the block lands follows the exit-policy categories:

- `status` and `stop` print it on stdout. An absent daemon is their
  outcome, not their failure. `status` prints its `Client version:` line
  above the block. `stop` also drops the `hint:` line: an
  operator who asked to stop a daemon has no use for a suggestion to start
  one.
- The strict-mutating verbs raise it, so it reaches stderr under the `Error:`
  prefix with the hint intact.

`DaemonError::SocketResolution` suggests `--socket <PATH>`, which the no-daemon
hint never does unless the operator gave it. It fires when no config exists
anywhere above the current directory. That is the one case where the flag
genuinely is the recovery.

A missing config file is a separate error. It reads
`no zaz.toml or zaz.json found in <dir> or any parent directory`, with
`hint: create one, or pass --config <PATH>`.

Adding a new error variant with a recovery action means adding it to
`hint()` (or, for context-bearing variants, attaching a `hint` at the
construction site); adding a new daemon-talking verb means routing through
the two helpers above so the wording stays in lockstep.

## Global flags

The flags below apply to every subcommand. They work before or after it, so
`zaz --socket X stop` and `zaz stop --socket X` are the same:

- `-c`, `--config <CONFIG>` — path to the project config file. Overrides
  upward discovery (see [Socket and config resolution](#socket-and-config-resolution)).
  Put every `--config` on the same side of the subcommand. `zaz -c a start -c b`
  is a usage error. The `FILE` argument of `zaz check` wins over `--config`.
- `-s`, `--socket <SOCKET>` — explicit daemon socket path. Takes precedence
  over the socket derived from `--config`.
- `-d`, `--debug` — verbose logging. In TUI mode this also enables
  per-process debug log files; see [Log files and rotation](#log-files-and-rotation).
- `--log-file <PATH>` — write debug logs to the given file. Works in both
  TUI and daemon modes.

The TUI-only flags `--full`, `--multi-pane`, `--no-autostart`, and
`--stop-on-exit` apply to the default `zaz` invocation and are documented
under [zaz (default, TUI mode)](#zaz-default-tui-mode). A subcommand ignores them.

## Socket and config resolution

Every subcommand resolves a project the same way, whether it loads the config or
only addresses a daemon:

1. If `--config <PATH>` is passed, that file is the config. If
   `--socket <PATH>` is passed, that path is the socket verbatim. Explicit
   always wins, and `--socket` wins over `--config` when both are given.
2. Otherwise, discover the project config by walking upward from CWD, taking
   the first `zaz.toml` or `zaz.json` found. `zaz.toml` wins over `zaz.json`
   within a directory. The walk gives up at the filesystem root.
3. The socket is derived from that config's directory: if the directory
   contains a `.zaz/` directory, the socket is `<dir>/.zaz/daemon.sock`;
   otherwise it is derived deterministically from the canonical config path
   via a hash (`~/.local/state/zaz/<hash>.sock`), so two different project
   directories never share a socket by accident. When `HOME` is unset, empty,
   or relative, the socket is `/tmp/zaz-<uid>/<hash>.sock`, where `<uid>` is
   your numeric user id. See [The `/tmp` fallback](#the-tmp-fallback).
4. If no config is found and no `--socket` is given, the command errors with
   an actionable message rather than falling back to a global default.

The upward walk is what lets a command run from anywhere inside a project and
still reach that project. `zaz`, `zaz run-tasks`, `zaz run-daemon`, `zaz start`,
`zaz restart`, `zaz check`, `zaz mcp`, and the daemon-API verbs all share it. A recovery
hint printed from a subdirectory therefore names a command that works from that
same subdirectory.

A workspace supervisor follows the same `.zaz/` convention one level up: it
binds `<workspace-root>/.zaz/daemon.sock`, where the workspace root is the
nearest ancestor directory that holds a `.zaz/` directory but no `zaz.toml`
or `zaz.json` of its own.

`zaz status`, `zaz stop`, `zaz reload`, `zaz show-env`, `zaz restart-group`, and
`zaz restart-process` look for a workspace root in the same walk as the config.
The nearest match wins:

- A directory with a config is a project, and the command addresses its daemon.
  A command run inside a member's directory reaches that member.
- A directory with a `.zaz/` directory and no config is a workspace root, and
  the command addresses its supervisor. When none is running, the command says
  so. It never goes on to a project above the workspace.

Every other command looks only for a config, and passes over a workspace root.
`zaz mcp` reaches a supervisor only through `--socket`.

`docs/mcp.md` defers to this section; the `--socket` and `--config` flags
behave the same way for `zaz mcp`.

### Who can connect

A daemon answers only clients that run as the same user. Its socket has mode
`0600`, and the daemon also checks the user of each connection. It refuses any
other user with an error that names both uids, and it ignores the request. Root
gets no exception, so `sudo zaz stop` does not stop your daemon. Changing the
socket's mode does not let another user in. A workspace supervisor follows the
same rule.

A client checks the other end too. After every connect it asks the system which
user serves the socket, and it refuses any user but its own, root included.
That holds for every socket: a `--socket` path, a project's
`.zaz/daemon.sock`, and a supervisor's connects to its members. It checks the
process, not the path. The command exits `1`:

```text
Error: /srv/proj/.zaz/daemon.sock is served by uid 502, and this command runs as uid 501, so zaz will not use it. Stop that server first, then remove it to take the path over, or pass another path with --socket
```

The advice depends on what you can do. Where you cannot remove the socket, it
says to pass another path. Where the other user's daemon left a lock file beside
the socket, it names that file too, since a start fails on it. Stop that server
before you remove anything. A daemon removes its socket path as it exits, and
that can take your new socket with it. Under `sudo`, the other user is often you,
with your own daemon still running.

A connect that the system denies is refused in the same way. The error names the
socket file's owner when it can, or says that a directory above it cannot be
searched. So is a socket whose server the system will not name.

A server whose queue of pending connections is full is refused too. zaz leaves
the socket alone and says to run the command again.

A daemon that starts replaces only a socket that no process has open. It refuses
a socket whose server does not answer, and a path that is not a socket. Stop the
process that has the socket open, or pass another path.

A command that is waiting for a daemon to start is the exception. A busy server
is alive, so the command counts it as no answer yet and keeps waiting within its
usual limit. If that limit ends while the server is still busy, the error says
so. The check that runs before a daemon starts still refuses a busy server.

No refusal reads as `no daemon running`. `zaz start` and `zaz run-daemon` leave a
refused socket in place and exit `1`. `zaz stop` exits `1` too.

One case exits `4` in place of `1`. A `zaz run-daemon` or `zaz supervisor` that finds
the socket's lock held, and its server busy, reports it as
[already running](#exit-codes).

### Workspace projects

`zaz show-env`, `zaz restart-group`, and `zaz restart-process` act on one project
of a [workspace](mcp.md#workspace-supervisor). Name it in either of two ways:

- `<project>/<group>`, such as `api/web`. The name splits at the first `/`.
- `--project <project>` beside the group, such as `--project api web`. The group
  is then taken as written, so `--project api web/ui` names the group `web/ui`.
  `api/web/ui` names the same group.

A daemon outside a workspace serves one project. There `web/ui` is a group of
that name, and `--project` is an error. The command asks the daemon which kind it
is before it sends anything else, so a refused `--project` restarts nothing.

## Exit codes

zaz follows the LSB / `systemctl` convention:

- `0` — success or idempotent no-op.
- `1` — operational error (failed to start, API call failed, validation
  failed, I/O error, etc.).
- `2` — usage error: an unknown command or flag, a wrong set of arguments, or an
  empty `--project`. Nothing was done. A second `--config` on a command that
  takes one config exits `1`, not `2`.
- `3` — "not running" (queried daemon is absent).
- `4` — "already running": `zaz run-daemon` found another daemon serving its
  socket. A launcher reads this as a concurrent start, not a crash, and
  attaches to the daemon that won.

Mapping to subcommands:

| Subcommand | `0` | `1` | `3` |
|------------|-----|-----|-----|
| `status` | running | operational error | not running |
| `show-env` | report printed | operational error | not running |
| `restart` | a new daemon is running | config check, stop, or start failed, or a workspace member failed | — |
| `restart-group` | restart succeeded | no daemon, unknown group or project, `--project` outside a workspace, or API error | — |
| `restart-process` | restart succeeded | no daemon, unknown project, group, or process, a group that has not started its services, `--project` outside a workspace, or API error | — |
| `reload` | reload succeeded | no daemon, or API error | — |
| `start` | running with its config loaded (already or just started) | start or config load failed, the daemon stopped answering while loading, or a workspace member failed | — |
| `stop` | stopped (already or just stopped) | stop failed | — |
| `run-tasks` | all tasks finished cleanly | any task failed | — |
| `run-daemon` | stopped when asked to | the daemon could not start, or failed | — |
| `check` | config is valid | config invalid or unreadable | — |
| `list-default-ignores` | patterns printed | — | — |
| `mcp` | the client closed the connection | the server could not start, or failed | — |
| `completions` | script printed | — | — |
| `man` | page printed | unknown subcommand name | — |

`zaz run-daemon` exits `4` when another daemon already serves its socket.

## Log files and rotation

zaz writes daemon log files under `$XDG_STATE_HOME/zaz/` when set, otherwise
`~/.local/state/zaz/`. Only an absolute path counts: an empty or relative
`XDG_STATE_HOME` is passed over for `HOME`. With neither, the files go to
`/tmp/zaz-<uid>/`. See [The `/tmp` fallback](#the-tmp-fallback). The default
file set:

- `daemon-output.log` — always written for daemons launched via TUI
  autostart or `zaz start`; captures panics and pre-init errors.
- `tui-debug.log` and `daemon-debug.log` — written when `--debug` is passed
  in TUI mode.
- A user-provided `--log-file <PATH>` overrides the TUI debug file; the
  autostarted daemon uses a sibling `*.daemon.log` file derived from that
  path.

Rotation parameters:

| Parameter | Value |
|-----------|-------|
| Per-file size cap | 10 MB |
| Generations kept | 5 |
| Total budget across rotations | 200 MB |

Oldest rotated files are pruned first when the budget is exceeded.

### The `/tmp` fallback

A process with no usable `HOME` keeps its socket and its log files in
`/tmp/zaz-<uid>/`, where `<uid>` is your numeric user id, as `id -u` prints it.
`USER` plays no part, so a daemon and a client with different values of it use
the same socket. Everyone can write to `/tmp`, so zaz uses that directory
only when it is a real directory that you own and nobody else can write. zaz
creates it with mode `0700`, and sets that mode on one it finds more open.

zaz refuses a symlink, a directory another user owns, and one that group or
others can write. It also refuses one it cannot check. The command then exits
`1` with an error that names the directory and says what to do:

```text
Error: /tmp/zaz-501 can be written by other users, so zaz will not use it. Remove it, or set HOME to an absolute path
```

You cannot remove another user's directory from `/tmp`, so for that reason the
error says to set `HOME`.

A refusal is never reported as `no daemon running`. That holds for every
command, `status` and `stop` included, and nothing starts a daemon after one. A
socket that is merely missing still reads as `no daemon running`.

- The TUI does not open. One already running shows the reason when it has to
  reconnect, and keeps trying until the directory is fixed.
- A `zaz mcp` tool returns the error.
- A workspace supervisor names the member it is refused from. It leaves that
  member's daemon running, and starts no other in its place. The same holds for
  a [refused socket](#who-can-connect).

The check follows the path, not its spelling. A `--socket` or `--log-file` path
that reaches the directory is checked too. It may get there through a symlinked
parent such as macOS `/private/tmp`, a relative path, `..`, or a symlink that
points into it. A path that reaches any other directory is used as given.

#### A daemon left by an older zaz

Older builds named the directory `/tmp/zaz-<user>/`, from `USER`, or
`/tmp/zaz-unknown/` with no `USER`. A newer client does not look there, and an
older client does not look in `/tmp/zaz-<uid>/`. So a daemon that keeps running
across the upgrade is not found, and `zaz start` starts a second one for the
same config.

Stop the older daemon with the older build, or with the newer one:

```sh
ls /tmp/zaz-<user>/*.sock
zaz --socket /tmp/zaz-<user>/<hash>.sock stop
```

The file name is a hash of the config's path. It is usually the same file name
as in the `socket:` line that `zaz status` prints now when nothing runs. With
several sockets and no match, `zaz --socket <path> status` lists each daemon's
groups.

zaz no longer treats the old directory as its fallback, so a `--socket` path
into it works whatever its mode. The directory and its log files stay until you
remove them.

### Shutdown diagnostics

Every daemon and supervisor shares `daemon-output.log`, so each line starts
with the pid of the process that wrote it, as `[4821]`. These lines trace one
daemon's life:

| Line | Meaning |
|------|---------|
| `starting daemon` | Carries the pid, the parent pid, the config, and the socket. |
| `spawned process group` | One per task, service, or hook command, with its `pgid`, owner, and command line. Environment commands are not listed. |
| `shutting down: ...` | Says what caused the shutdown: a signal, a client, or a supervisor that is gone. |
| `service stopped` | A service exited after it was asked to stop. |
| `no task is running` | Every running task exited, or none was running. |
| `tasks ignored SIGTERM; sending SIGKILL` | Names the task groups that were force killed. |
| `service outlived its stop timeout; killing it` | A service was force killed. |
| `every process group this daemon spawned is gone` | The shutdown left nothing running. |
| `a process group outlived the shutdown and is left running` | Names a group that was still alive when the daemon exited. |
| `waiting for clients to read their replies` | A client had not read its whole reply. The daemon waits up to 2 s for it, then exits. |
| `shutdown complete` | The last line of a shutdown. A daemon with no such line was killed or crashed. |
| `panicked` | The daemon crashed, with the location and message. |

Each daemon also keeps a crash record under `runs/` in the same state
directory, in a file named by a hash of its socket path. It holds the daemon's pid, its start
time, and every process group it spawned that is still alive. A shutdown that
leaves nothing running removes the file. A daemon that is killed, or that
crashes, leaves it behind. It is not one of the [run records](#run-records).

The crash record needs an absolute path in `XDG_STATE_HOME` or `HOME`. With
neither, the daemon logs `no state directory for the crash record` once and
keeps no crash record.

The next daemon to start on that socket reads the crash record, logs what it finds,
and removes it. It logs `the previous daemon run did not shut down cleanly`,
then one `a process group from the previous run is still alive` line per
survivor. Each of those lines carries the group's `pgid`, its owner, its
command, and the start time `ps` reports for its leader. zaz never signals a
group it finds this way. A process group ID can be reused, so compare the
leader's start time with the recorded `spawned_at` before killing one by
hand with `kill -- -<pgid>`.

## API log persistence

The structured per-process log stream that `zaz_logs`, the TUI, and the
daemon API read back is a separate surface from the debug log files
described above. By default it lives in a bounded in-memory buffer that
is lost when the daemon exits. With `backend = "sqlite"` in user config
the same stream is also written to
`$XDG_STATE_HOME/zaz/logs/<config-hash>.sqlite3` (falling back to
`~/.local/state/zaz/logs/`), so historical queries return rows written
before the most recent restart. The query shape and exit codes are
unchanged across modes. With no absolute path in either variable, the
daemon warns once and keeps the stream in memory. See
[user-configuration.md#database-location](user-configuration.md#database-location).

See [user-configuration.md#log_storage](user-configuration.md#log_storage)
for backend selection, retention limits, the database location
convention, and the degraded-mode contract.

Two behaviors are worth flagging for scripted consumers:

- **Offset pagination under concurrent retention.** Pagination uses
  `offset` and `limit`. When the daemon prunes rows mid-read — which
  happens after every batch write and on a bounded periodic cadence —
  the page after the one you just received may have shifted underneath
  you. [Reads by number](#reads-by-number) do not shift. The MCP and socket
  request shape stays offset-based.
- **Group rename semantics.** `group_name` on each row is a write-time
  snapshot, so renaming a group in `zaz.toml` does not retroactively
  retag historical rows. Filter by process name or by the original
  group name to reach logs written before the rename.

### Silenced lines

The daemon socket's `get_logs` request returns every stored line, including
the ones [`silence`](configuration.md#silence) hides from displays. Each line
carries `silenced`, which is `true` for a hidden line.

Set `exclude_silenced` to `true` to leave those lines out. The filter applies
before `lines`, `offset`, and `limit`. In a paginated read, one that sets
`offset`, `limit`, or `search`, `total_count` and `has_more` then count only
the lines that stay. An older daemon ignores the field.

A line with no `silenced` field is unmarked or unknown, because an older daemon
does not send it. Lines stored before the upgrade, or written by an older
build, are unmarked even if `silence` covered them.

`get_logs_by_number` takes the same field. `zaz_logs` reports `silenced` but
does not take `exclude_silenced`.

### Long lines

A line of output longer than 64 KiB is split into pieces, each stored as a line
of its own. Each piece after the first carries `continued`, which is `true`. The
field is absent from every other line. A line with no end is stored one piece at
a time, as it is printed.

The pieces put back to back are the line as the command printed it. The piece
before a continued one is the closest earlier line with the same `process`,
`group`, `source`, and `output_kind`. Lines of other processes, and of the
process's other stream, can come in between. So can a line of a hook, which
shares its service's name. The oldest pieces may be gone, as any old line may.

Each piece counts as one line in every limit and count. A `search` looks at one
piece at a time, so it misses a match that a split runs through. A split never
falls inside a character, or inside a color code. Lines stored by an older build
are whole, however long they are.

### Reads by number

A client that follows the log, or pages through it, can read lines by
number instead of by offset. The daemon socket takes one request for it,
`get_logs_by_number`, and answers with a `numbered_logs` reply. The
request has two forms, chosen by its `form` field:

- `follow` returns the newest lines after the number in `after`, up to
  `limit`. It reads `*` only, and takes no `before`. With no `after` it
  returns the newest `limit` lines.
- `page` returns up to `limit` lines after one number, before another, or
  both. It reads `*` or one process. With only `before`, the page holds
  the lines nearest `before`. Otherwise it holds the lines nearest
  `after`.

Both forms take an optional `exclude_silenced`. When it is `true`, the
reply leaves out every line that `silence` marked, and every count in the
reply covers only the lines that stay. `limit` then returns up to `limit`
unmarked lines. Unset, the field is not sent, and marked lines come back
with their `silenced` mark. See [Silenced lines](#silenced-lines).

Each line in a reply carries a `number` beside the line's own fields. A
number increases in the order lines are stored, so a client resumes after
the last number it holds. A gap in the numbers of an all-process `follow`
read marks a line the store evicted. With `exclude_silenced`, a gap also
marks the silenced lines the reply left out, so a gap alone does not mean
an eviction.

A reply also carries:

- `store_token` names one run of the log store. A token that differs from
  the one a client holds means numbering started over, so every number the
  client holds matches nothing. The client drops its position and starts
  from the newest lines. A reply with no `store_token` means the daemon has
  no store yet, such as while it loads its config. It says nothing about
  the numbers a client holds, so it resets nothing.
- `skipped`, in a `follow` reply, counts the new lines the reply left out
  because more than `limit` were new. They are the oldest of the new lines.
  With no `after`, it counts every row before the lines returned.
- `rows_before`, in a `page` reply, counts the rows the same store holds
  before the page, for the same process filter. With `exclude_silenced`,
  it counts only unmarked rows.
- `scanned_to`, in a `follow` reply to a read with `exclude_silenced`, is
  the highest number the daemon scanned when that is past the last line
  returned. A client moves its position there, so the next read does not
  scan the silenced lines again. Absent, the position is the last line
  returned.
- `dropped` counts the lines the store dropped since the token was made,
  past the cap on lines waiting for SQLite, past the log memory limit in
  bytes, or because SQLite rejected them on their own.

## Run records

Every daemon and `zaz run-tasks` keeps a record of each run, unless recording is
off. The records survive a daemon restart. Read them with the
[`zaz_records` MCP tool](mcp.md#run-records). No subcommand prints them. See
[user-configuration.md#records](user-configuration.md#records) for what is
recorded, where it is stored, for how long, and how to turn it off.

The daemon socket's `get_records` request returns the same records and figures.
Its times are milliseconds since the Unix epoch. A record that `zaz run-tasks` wrote
has a `writer` of `task`, where the MCP tool says `zaz_task`.

## Subcommands

### zaz (default, TUI mode)

Launches the interactive TUI. Autostarts a background daemon when one is not
already running, unless `--no-autostart` is passed. Connects to the daemon
over the resolved socket.

The TUI is documented in [tui.md](tui.md), including styles, keyboard
shortcuts, and filter/search semantics. `--full` and `--multi-pane` choose a
style at launch and override any user-config preference.

Before autostarting, `zaz` loads and validates the config. An invalid config
fails the launch with the config's path and its error, and the TUI does not
open. An
autostarted daemon that exits before it answers also fails the launch, naming
the daemon output log. Neither check runs when a daemon is already answering
on the socket.

Past those checks, the TUI has no connect-failure message. It opens whether
or not a daemon answers, and connects in the background with a retry loop. An
absent daemon surfaces only in the status bar, which holds a red `○` and
`Connecting...` until one appears; see [Status bar](tui.md#status-bar). Run `zaz status` for
the full no-daemon block naming the config and the socket it is waiting on.

Examples:

```sh
zaz                    # open TUI in user-preferred style; autostart daemon
zaz --full             # force the Full style for this run
zaz --multi-pane       # force the Multi-Pane style
zaz --no-autostart     # start no daemon; the TUI waits for one to appear
zaz --stop-on-exit     # stop the daemon when the TUI exits
```

<!-- BEGIN: zaz -->
**Flags**

| Flag | Default | Description |
|------|---------|-------------|
| `-c`, `--config` `<CONFIG>` | — | Configuration file path (repeatable; 2+ starts a workspace) |
| `-d`, `--debug` | `false` | Enable debug logging |
| `-s`, `--socket` `<SOCKET>` | — | Socket path for daemon communication |
| `--full` | `false` | Use full TUI style (split panes with group tree) |
| `--multi-pane` | `false` | Use multi-pane TUI style (one pane per task) |
| `--no-autostart` | `false` | Don't auto-start a daemon before opening the TUI |
| `--stop-on-exit` | `false` | Stop the connected daemon when the TUI exits |
| `--log-file` `<PATH>` | — | Write debug logs to a file (works in both TUI and daemon modes) |

<!-- END: zaz -->

### zaz run-tasks

Runs every group's tasks once and exits, except tasks with
`on_change_only = true`. Tasks are run-to-completion units (as opposed to
long-running services). Useful for one-shot builds, lints, or test runs from a
script without the TUI or a persistent daemon.

No service starts, and no service hook runs, not even `stop_command` at exit.
A group's dependents count it as done once its tasks pass.

Tasks in one group run in parallel. A group with `depends_on` waits for the
groups it names, and groups that wait for nothing start together. When a task
fails, the other tasks keep running. Only the groups that depend on the failed
group, directly or through another group, are skipped.

Exits `0` only if every task in every group exits cleanly within its limit;
`1` if any task fails.

A run that passes its [`run_timeout`](configuration.md#time-limits) is stopped,
and its task fails. That holds even if the command then exits `0`. `zaz run-tasks`
takes no limit flag, and uses the limits in the config. The console prints the
reason, after the task's silenced lines when it has any:

```text
[test] failed: stopped after passing its run_timeout of 15m
```

A run on `"auto"` that passes 30 minutes prints one warning to the console.
`zaz run-tasks` serves no socket for a `zaz reload` to reach, so the warning ends
differently: `To bound later runs, set run_timeout to a duration. Press Ctrl-C
to stop this run.`

The console leaves out lines hidden by [`silence`](configuration.md#silence).
A line longer than 64 KiB prints as the command printed it, though it is
[stored in pieces](#long-lines). When a line of another task, or an event that
zaz logs, comes in the middle of such a line, the rest of the line goes on under
its prefix again.

When a task fails, its silenced lines print after it exits, under a header:

```text
--- task 'test' in group 'checks' failed. Its silenced output follows ---
```

The silenced lines held for all running tasks together stay under
[`hot_memory_limit`](user-configuration.md#log_storage). Past it, the oldest
lines of the largest run are dropped. Each header says how many lines were
dropped from its own run. A task that passes prints none of its silenced lines.
See [`Silence`](configuration.md#silence) for where they are kept.

SIGINT, SIGTERM, and SIGHUP stop the running tasks, then exit with 130, 143,
or 129. A task stopped this way prints none of its silenced lines. A task
that had not started yet, such as a dependent released while the others
stop, does not start.

`zaz run-tasks` runs are recorded as a daemon's runs are. See
[Run records](#run-records). A failure to record never changes the exit code.

<!-- BEGIN: zaz run-tasks -->
This subcommand takes no arguments or flags.

<!-- END: zaz run-tasks -->

### zaz run-daemon

Runs the daemon in the foreground. Exits when the user interrupts it
(Ctrl+C) or the daemon is asked to stop over its socket. This mode never
daemonizes; use `zaz start` to launch a background daemon.

SIGTERM and SIGHUP shut the daemon down the same way Ctrl+C does. It stops
every service, through its `stop_command` where one is set. Everything a
`stop_command` printed is kept: the daemon waits while the output is still
arriving, for up to 5 s. It sends SIGTERM to
every running task, and SIGKILL two seconds later to any that remain. Both
signals go to the task's whole process group, so they reach what the task
started. Once the task's own shell has exited and its output is closed, zaz
kills whatever is left in the group at once, without waiting out the two
seconds. A task
that was about to start does not start. A workspace supervisor does the same,
and waits for each member daemon to finish stopping. A member daemon also shuts
down when its supervisor dies, however the supervisor died.

SIGKILL cannot be handled. A daemon that is killed outright stops nothing,
so services without a PTY and running tasks stay behind. The next daemon
on the same socket reports them; see [Shutdown diagnostics](#shutdown-diagnostics).

Only one daemon serves a socket. A daemon holds an exclusive lock on a file
beside its socket, named after it with `.lock` appended, for as long as it
runs. A second daemon on the same socket exits `4` with "daemon already
running", however slowly the first one answers. The lock file stays behind
after the daemon exits, and the next daemon reuses it.

`--quiet` suppresses per-process stdout/stderr from the daemon's own log
output; per-process logs are still recorded for the TUI and the API to read
back. Lines hidden by [`silence`](configuration.md#silence) stay out of the
console. A [long line](#long-lines) prints joined, as in `zaz run-tasks`.

<!-- BEGIN: zaz run-daemon -->
**Flags**

| Flag | Default | Description |
|------|---------|-------------|
| `-q`, `--quiet` | `false` | Suppress process output logging |

<!-- END: zaz run-daemon -->

### zaz start

Idempotent-mutating: ensures a daemon is running for the resolved config and
exits. The newly started daemon writes `daemon-output.log`; see
[Log files and rotation](#log-files-and-rotation). To run the daemon in the
foreground, use [`zaz run-daemon`](#zaz-run-daemon).

A daemon that `start` launches and that fails to load its config is shut down,
and `start` exits `1`.

A daemon already answering on the resolved socket is never shut down, and no
second one starts. What `start` does depends on that daemon:

- With its config loaded, `start` exits `0`.
- While it is still loading its config, `start` waits for it, however long the
  load takes.
- With a load error, `start` prints the error and exits `1`. Fix the config and
  run `zaz reload`, or run `zaz stop`, with the flags that `start` was given.
- When it stops answering for 10 s while loading, `start` exits `1`.

A daemon can also run without answering at all, because it is stuck or is still
stopping. `start` gives it 10 s to answer or to exit. When it exits, `start`
launches a new one. When it does neither, `start` launches nothing, exits `1`,
and names its process ID. `zaz` and `zaz mcp --autostart` do the same.

With two or more `--config` flags, `zaz start` launches a workspace supervisor
instead, with one daemon per config. When a member fails to start, `start` exits
`1`, whether it launched the supervisor or found it running. The supervisor and
the healthy members stay running. Of the other public subcommands, only
[`zaz restart`](#zaz-restart) accepts more than one `--config`. See
[Workspace supervisor](mcp.md#workspace-supervisor).

<!-- BEGIN: zaz start -->
This subcommand takes no arguments or flags.

<!-- END: zaz start -->

### zaz stop

Idempotent-mutating: ensures no daemon is running for the resolved socket.
Exits `0` whether the daemon was running and was stopped, or was already
absent. Operational errors (socket I/O failure, API error during shutdown)
still exit `1`.

The daemon stops every service and task it started. A workspace supervisor does
the same for the member daemons it spawned. A member daemon that was already
running when the supervisor adopted it keeps running, with its services and
tasks. So does one that you started yourself after a member's daemon crashed.

A supervisor sends SIGTERM to a member that it cannot reach on its socket, or
that does not answer. The member then stops its services as usual. When it is
still running 30 s later, the supervisor logs its process ID and exits without
it.

`stop` returns once the daemon has stopped its services and released its
socket, so a `zaz start` right after it finds the socket free. A daemon from
v2026.7.1 or earlier is the exception: `stop` returns once it agrees to stop.

`--wait-timeout` sets how long `stop` waits in all. A bare number is seconds, so
`10` and `10s` are the same. Units combine, as in `1m30s`. The default is 30 s,
or longer when the daemon says its services need more time to stop. A value you
give is never extended.

A daemon can be stuck, and take the request without answering it:

1. Halfway through the wait, `stop` sends the daemon SIGTERM and prints its
   process ID. SIGTERM asks for the same clean shutdown, so it is safe for a
   daemon that is only slow. `stop` sends it only when the system and the
   daemon's lock file agree on the process ID.
2. When the wait ends, `stop` exits `1` and names the process ID again.

`stop` never sends SIGKILL, since that leaves the daemon's services running. To
end a daemon that does not recover, run `kill -9` on the process ID. Then check
for services it left behind.

A daemon that answered, and is still stopping its services when the wait ends,
also makes `stop` exit `1`. It goes on stopping. Another `stop` then waits for
the same daemon to exit, within its own limit. So does `restart`.

When no daemon was running, `stop` prints the no-daemon block on stdout with
the `hint:` line omitted; see
[Error-message contract](#error-message-contract). Naming the config and
showing the derived socket is what tells an operator whether they stopped the
daemon they meant to.

<!-- BEGIN: zaz stop -->
**Flags**

| Flag | Default | Description |
|------|---------|-------------|
| `--wait-timeout` `<DURATION>` | — | How long to wait for the daemon to exit, such as `10`, `10s`, or `1m`. The default is 30s, or longer when the daemon says its services need it |

<!-- END: zaz stop -->

### zaz status

Query: reports whether a daemon is running on the resolved socket and a
short summary of running groups when it is.

| Exit | Meaning |
|------|---------|
| `0` | daemon running |
| `1` | operational error (e.g. socket unreadable), or the daemon is starting or stopping and takes no connections |
| `3` | daemon not running |

The `3` exit is the LSB / `systemctl` "not running" convention; scripts can
distinguish "absent" from "broken" without parsing stderr. The `3` case
prints the full no-daemon block on stdout, hint included; see
[Error-message contract](#error-message-contract).

The output leads with the version of zaz on each side:

```text
Client version: 2026.12.1
Daemon version: 2026.7.1
Daemon Status: Running
```

`Client version:` is the `zaz` that runs the command. It also prints above the no-daemon block, and
is then the only version shown. `Daemon version:` is the daemon that answered. The two differ when
the daemon started before zaz was upgraded, since a running daemon keeps its version until it
restarts. A daemon too old to report its version shows `unknown`.

In a workspace, `Daemon version:` is the supervisor's. Each line of the `Members:` list shows that
member's own version, or `version unknown` for a member that failed to attach, did not reply, or is
too old to report one.

Each process line shows a relative age that fits its status:

- A running process shows `started <age> ago`, counted from its start.
- A service waiting for its `ready_check` shows `spawned <age> ago`, counted from its spawn. It reads
  `Starting`, never `Running`.
- A process that exited shows `finished <age> ago`, counted from its finish. A service waiting to
  restart after a failure shows it too.
- A pending process shows `last finished <age> ago` when an earlier run is known, and nothing
  otherwise.

A task shows its duration only once it succeeded or failed, so a pending or running task never
shows the duration of an earlier run. `carried` beside a finish means the last finished run started
before the process's current definition was built, as after a reload. It covers the finish, the
duration, and the exit code.

An age is one unit, rounded down: seconds under a minute, then minutes, hours, and days. It counts
elapsed wall-clock time on the machine's clock, sleep included. A time later than now, as after a
backward clock step, shows `0s ago`.

`Daemon started:` follows the status line. In a workspace the supervisor has no start of its own,
so a `Members:` list shows each member's daemon start, or `start unknown` for a member that failed
to attach, did not reply, or is too old to report one. `Last change:` shows the age of the last file
change.

`--timestamps` adds each time as local time with its UTC offset, in the systemd form, such as
`since 2026-12-12 09:57:00 -08:00; 3m ago`. Each time shows the offset it had then, so a time before
a daylight saving change shows the earlier offset. A time that cannot be converted, or whose local
year passes 9999, shows its age alone. The flag belongs to `status` and no other command accepts it.

Every time is in daemon memory, so a daemon restart resets them. A process that has not run since the
restart shows no age, and `Daemon started:` says when the reset happened. Exit codes do not change.
[Run records](#run-records) survive a restart, but `zaz status` does not show them.

A process that is owed a restart ends its line with `restart owed:` and what the restart waits for:

```text
[service] web - Starting (pid 86724), spawned 1s ago, restart owed: waits until the service is ready
```

A restart is owed when [`restart_hold`](configuration.md#holding-a-restart-during-a-boot) holds it,
or when it waits for a [dependency](configuration.md#dependency-order). Services carry the clause.
In a group without services, each startup task carries it. So does an `on_change_only` task that is
owed a [rerun](configuration.md#restarting-a-running-task). The clause stays until the respawn, or
until the run of a group without services begins. It also goes when a task run takes the place of a
save's restart. A dependency's restart stays marked through a respawn while that dependency is
restarting or has failed.

| Text | The restart waits for |
|------|-----------------------|
| `waits until the service is ready` | The hold to end. Under a duration it adds `, for at most 5s`. |
| `waits for 'db'` | A dependency to be `Ready`. Several names are joined with `and`. |
| `waits for 'db', which failed` | A failed dependency to recover. |
| `waits for 'api', which was skipped because 'db' failed` | A skipped dependency to be `Ready`. The group to fix is `db`. |
| `waits for 'api', which was skipped` | A skipped dependency to be `Ready`. No group behind it is failed now, so restart `api`. |
| `waits for the group's task run` | A task of the group that is running or queued. |
| `waits for the run to start` | The run of a group without services, which has not begun yet. |
| `waits for the old process to exit` | The process that was told to stop. |
| `waits for the respawn` | The new process. The restart is on its way. |

zaz asks the system to report file changes, and the system can take its time over it. On macOS that
happens while its file event service is busy. A daemon that waits for it keeps running and answers
requests. After 2 seconds a line says so:

```text
File watch: still setting up the watch of /home/me/secrets (12s): saves may be noticed late
```

The line reads `still ending the watch of` for a directory that no longer needs one. A save that the
system did not report yet is noticed once the watch is set up. The daemon log warns once per wait
after 5 seconds, and says when it is over. A daemon that is still starting reads `Starting` until its
first watches are set up, and shows no such line.

The system can also stop reporting changes altogether. The daemon then notices no save. It tries
again after 1 second, and doubles the pause up to 1 minute:

```text
File watch error: [watch_stopped] no save is noticed
  the system stopped watching files: Failed to start watching. [watch_stopped]
  hint: zaz keeps trying to watch them again. Until then, run a group with `zaz restart-group`
```

In a workspace the lines start with `Member file watch:` and `Member file watch error:`, and name the
member.

The log of each service says when a restart is held, and why the hold ended. See
[What ends a hold](configuration.md#what-ends-a-hold). A wait on a dependency is logged as
[Dependency order](configuration.md#dependency-order) describes.

<!-- BEGIN: zaz status -->
**Flags**

| Flag | Default | Description |
|------|---------|-------------|
| `--timestamps` | `false` | Show each time as local time with its UTC offset, beside its relative age |

<!-- END: zaz status -->

### zaz show-env

Query: shows the environment variable names the running config loaded, and which source each came
from. The view is labeled as the running config. It shows key names and never a value. When a
source failed, the error it shows carries the failed command's stderr, capped and stripped of
escape sequences, so check that text before pasting it.

Each group lists the sources that apply to it, in the order they are applied: an `env_file`, an
`env_command`, then the inline `env` table, from the `[settings]` level down. Each task and service
lists the sources it adds. A source shows the names it set and the names it unset. A source that
set and unset nothing says `produced no keys`. That is the signal for an `env_command` such as
`direnv export json` that printed nothing, for example because the directory has no `.envrc` or the group's
`working_dir` is wrong. A blocked `.envrc` is not this case. direnv exits non-zero then, and the load fails with its
message.

The view also lists the inherited variable names the base environment dropped, when a level sets an `env_command`.

The keys come from the running config, not from the files on disk. An edit that the daemon has not
loaded is not shown. When the last refresh of a watched source failed, the view shows the failure
above the environment the daemon is still running on. Name a group to show only that group.

Against a workspace supervisor, name one member, as `--project <project>` or as
`<project>/<group>`. See [Workspace projects](#workspace-projects). A query is always scoped to one
member.

A daemon started by an older zaz does not know this query. The command exits `1` and says the
daemon is too old. Replace it with [`zaz restart`](#zaz-restart). The hint repeats the flags you
gave. With `--socket` alone, it also names the config that the daemon serves, when the daemon can
say.

| Exit | Meaning |
|------|---------|
| `0` | report printed |
| `1` | operational error (e.g. unknown group or project, workspace with no project named, `--project` outside a workspace, daemon too old) |
| `3` | daemon not running |

<!-- BEGIN: zaz show-env -->
**Positional arguments**

| Argument | Required | Description |
|----------|----------|-------------|
| `GROUP` | no | Group to show (omit for all) |

**Flags**

| Flag | Default | Description |
|------|---------|-------------|
| `--project` `<PROJECT>` | — | Workspace project to show. A workspace supervisor needs one, given here or as `project/group` |

<!-- END: zaz show-env -->

### zaz restart

Idempotent-mutating: stops the running daemon and starts a new one. It does what
[`zaz stop`](#zaz-stop) followed by [`zaz start`](#zaz-start) does, with the
same flags, and finds the config and the socket as they do. When no daemon runs,
it starts one. Use it to replace a daemon, such as one left running by an older
zaz. To restart groups and leave the daemon running, use
[`zaz restart-group`](#zaz-restart-group).

`restart` takes no group. `zaz restart web` exits `2`, restarts nothing, and
names `zaz restart-group web`.

Before it stops anything, `restart` runs the check of
[`zaz check`](#zaz-check) on every `--config`. A config that fails prints the
same errors and leaves the old daemon running. A config can pass the check and
still fail to load, for example when an `env_file` is missing. The old daemon is
gone by then.

`restart` differs from typing the two commands in these ways:

- It checks every config before it stops anything.
- It waits for a daemon from v2026.7.1 or earlier to exit too.
- With two or more `--config` flags, it stops the workspace supervisor.
  `zaz stop` takes one `--config` at most.
- It refuses to run without `--config` when the nearest match is a
  [workspace root](#socket-and-config-resolution). It does not know which
  projects to start again.

The new daemon, and each service it runs, takes the environment of the shell
that ran `zaz restart`, as it does after `zaz start`. That shell can be an
agent's or an SSH session's.

The stop loses the logs the old daemon held in memory and its status times, and
disconnects its clients.

`--wait-timeout` sets how long the stop may take, as it does for
[`zaz stop`](#zaz-stop). When the old daemon has not exited by then, `restart`
exits `1`, names its process ID, and starts nothing. A daemon from v2026.7.1 or
earlier does not say how long its services need. Give a longer `--wait-timeout`
when one of them takes over 30 s to stop.

With two or more `--config` flags, `restart` replaces the
[workspace supervisor](mcp.md#workspace-supervisor) at the socket `zaz start`
would use. A member daemon that the old supervisor adopted keeps running, as it
does after [`zaz stop`](#zaz-stop). The new supervisor adopts it again, so
`restart` does not replace that daemon.

Exits `1` when a config fails the check, when the stop fails, or when the new
daemon does not start. A failed stop starts no new daemon. When a failed start
leaves nothing running, the error says that no daemon is running.

A workspace member that fails to start also makes `restart` exit `1`, as it does
[`zaz start`](#zaz-start). The new supervisor and the healthy members stay
running.

<!-- BEGIN: zaz restart -->
**Flags**

| Flag | Default | Description |
|------|---------|-------------|
| `--wait-timeout` `<DURATION>` | — | How long to wait for the old daemon to exit, such as `10`, `10s`, or `1m`. The default is 30s, or longer when the daemon says its services need it |

<!-- END: zaz restart -->

### zaz restart-group

Strict-mutating: tells a running daemon to restart one group, or every group
with `--all`. Exactly one of the two is required, and anything else is a usage
error that exits `2`. The daemon executes the same startup hook chain it ran at
boot, so `restart-group` is the supported way to re-run prep tasks without
bouncing the daemon itself.

Restarting one group also restarts the groups behind it through `depends_on`.
Each restarts once, after every dependency of its own that is restarting is
`Ready` again. See
[Dependency order](configuration.md#dependency-order).

A restart by name skips
[`restart_hold`](configuration.md#which-restarts-skip-the-hold) for the group
it names, and `--all` names every group. The restart of a group behind a named
group can still be held.

A running task in the named group, or in any group with `--all`, is stopped and
rerun. It gets SIGTERM, and SIGKILL two seconds later if anything remains. That
includes a running `on_change_only` task, while an idle one still does not run.
The task's log reads `stopped for a restart`. A file change, by contrast, queues
a rerun behind the run. See
[Restarting a running task](configuration.md#restarting-a-running-task).

Against a workspace supervisor, name the group as `<project>/<group>` or with
`--project`. See [Workspace projects](#workspace-projects). `--all` restarts
every group of every project, so it takes no `--project`.

Exits `1` when no daemon is running on the resolved socket, when the named
group or project does not exist, when `--project` is given outside a workspace,
or when the daemon API returns an error.

<!-- BEGIN: zaz restart-group -->
Alias: `rg`

**Positional arguments**

| Argument | Required | Description |
|----------|----------|-------------|
| `GROUP` | no | Group to restart |

**Flags**

| Flag | Default | Description |
|------|---------|-------------|
| `--all` | `false` | Restart every group |
| `--project` `<PROJECT>` | — | Workspace project the group is in. Without it, a workspace supervisor takes the group as `project/group` |

<!-- END: zaz restart-group -->

### zaz restart-process

Strict-mutating: tells a running daemon to restart one task or service of a
group. A restarted task reruns, and a run of it that is still going is stopped
first. The services of its group restart once the rerun passes. A restarted
service restarts without the others of its group, and skips its
[`restart_hold`](configuration.md#which-restarts-skip-the-hold). Either one also
restarts the groups behind its group through
[`depends_on`](configuration.md#dependency-order).

Against a workspace supervisor, name the group as `<project>/<group>` or with
`--project`. See [Workspace projects](#workspace-projects).

A service whose group has not started its services yet is refused, and nothing
restarts. That is a group that waits for its [`depends_on`
groups](configuration.md#dependency-order), was skipped because one of them
failed, or whose own tasks have not passed. The error says which. To start the
services anyway, run [`zaz restart-group`](#zaz-restart-group) on the group.

Exits `1` when no daemon is running on the resolved socket, when the project,
group, or process does not exist, when the group has not started its services,
when `--project` is given outside a workspace, or when the daemon API returns an
error.

<!-- BEGIN: zaz restart-process -->
Alias: `rp`

**Positional arguments**

| Argument | Required | Description |
|----------|----------|-------------|
| `GROUP` | yes | Group the process is in |
| `PROCESS` | yes | Task or service to restart |

**Flags**

| Flag | Default | Description |
|------|---------|-------------|
| `--project` `<PROJECT>` | — | Workspace project the group is in. Without it, a workspace supervisor takes the group as `project/group` |

<!-- END: zaz restart-process -->

### zaz reload

Strict-mutating: tells a running daemon to reread its config file, validate
it, and apply diffs. Reload preserves the daemon process and its socket.

A group keeps running when its definition, its environment, and the variables it
names are unchanged. A changed group is rebuilt, so all of its services restart.
A removed group's services stop. A change to any `[settings]` key rebuilds every
group. A reload does not stop a task that is already running, even in a changed
or removed group, unless a lowered `run_timeout` applies to it. Reload runs the
startup tasks of each group it adds or rebuilds. Use `zaz restart-group` to rerun
those of the other groups.

Reload returns once the services it stopped are gone. A service that ignores
its stop holds the reload until its `stop_timeout` force kills it. The reply
does not wait for a rebuilt service's `delay` or `cleanup_command`. Those
start in the background.

Reload also waits until the system has set up the file watches that the new
config needs, however long that takes. So a save made after the reply is noticed.
The daemon keeps running meanwhile, and refuses a restart as `daemon_busy`. A
directory that cannot be watched is a warning in the daemon log, and does not
fail the reload.

Reload applies a changed `run_timeout` to task runs in flight, and can stop one
at once. See
[Changing the limit of a run in flight](configuration.md#changing-the-limit-of-a-run-in-flight).

Exits `1` when no daemon is running on the resolved socket or when the new
config fails validation; the running daemon keeps its previous config in
that case.

<!-- BEGIN: zaz reload -->
This subcommand takes no arguments or flags.

<!-- END: zaz reload -->

### zaz check

Validates a project config file without starting a daemon. With no argument,
checks the result of [Socket and config resolution](#socket-and-config-resolution),
which is the nearest `zaz.toml` or `zaz.json` at or above the current
directory. Exits `0` on success and `1` when validation or parsing fails.

`--json` emits a single JSON object on stdout. Schema:

```json
{
  "valid": false,
  "path": "zaz.toml",
  "errors": [
    {
      "line": 12,
      "column": 3,
      "message": "group[1]: name cannot be empty",
      "hint": "set a non-empty name on this group",
      "code": "empty_group_name"
    }
  ]
}
```

Field semantics:

| Field | Type | Notes |
|-------|------|-------|
| `valid` | bool | `true` only if the config parses and validates. |
| `path` | string | The config path that was checked. |
| `errors` | array | Empty when `valid` is `true`. |
| `errors[].line` / `.column` | integer (optional) | Source location when known. |
| `errors[].message` | string | The same message printed in non-JSON mode. |
| `errors[].hint` | string (optional) | Suggested fix when one is available. |
| `errors[].code` | string | Stable machine-readable code from the table below. |
| `not_evaluated` | object (optional) | Environment sources that check did not evaluate. Left out when the config fails to parse or validate. |
| `not_evaluated.missing` | array | Each `env_file` that does not exist, with its `field` and `path`. |
| `not_evaluated.not_read` | array | Each `env_file` that is not a regular file, with its `field`, `path`, and `reason`. |
| `not_evaluated.not_run` | array | Each `env_command`, with its `field` and `command`. |
| `misspelled` | array (optional) | Each `env_file` or `env_watch` path spelled differently from its file, with its `field`, `path`, `file`, and `reason`. Left out like `not_evaluated`. |

Nothing in `not_evaluated` affects `valid` or the exit code. See
[When sources load](configuration.md#when-sources-load).

Validation error codes (from `crates/zaz-config/src/error.rs`):

| Code | Meaning |
|------|---------|
| `empty_group_name` | Group has no name. |
| `duplicate_group_name` | Two groups share a name. |
| `empty_group` | Group has no patterns and no commands. |
| `unknown_dependency` | `depends_on` references a missing group. |
| `self_dependency` | Group lists itself in `depends_on`. |
| `dependency_cycle` | Cycle detected across `depends_on` edges. |
| `invalid_pattern` | A `patterns` entry failed glob parsing. |
| `invalid_ignore_pattern` | An `ignore` entry failed glob parsing. |
| `empty_task_command` | Task has an empty `command`. |
| `duplicate_task_name` | Two tasks in the same group share an explicit name. |
| `empty_service_command` | Service has an empty command field. |
| `duplicate_service_name` | Two services in the same group share an explicit name. |
| `duplicate_process_name` | A task and a service in the same group share a name. |
| `service_command_file_builtin` | A service command field references a file-context built-in. |
| `undefined_variable` | A task or service command field uses a name that `[variables]` lacks. |
| `conflicting_stop_mechanism` | Service sets both `signal` and `stop_command`. |
| `kill_timeout_without_command` | Service sets `kill_timeout` without a `kill_command`. |
| `ready_tuning_without_check` | Service sets `ready_poll_interval`, `ready_timeout`, or a `restart_hold` other than `"off"` without a `ready_check`. |
| `zero_restart_hold` | Service sets a `restart_hold` of zero. |
| `invalid_restart_hold` | Service sets a `restart_hold` that is not `"off"`, `"until_ready"`, or a duration. |
| `zero_ready_poll_interval` | Service sets a `ready_poll_interval` of zero. |
| `zero_run_timeout` | A task or `[settings]` sets a `run_timeout` of zero. |
| `invalid_run_timeout` | A task or `[settings]` sets a `run_timeout` that is not `"auto"` or a duration. |
| `env_command_timeout_without_command` | `env_command_timeout` is set and no `env_command` exists. |
| `env_watch_without_command` | `env_watch` at a level with no `env_command`. |
| `env_command_file_builtin` | An `env_command` references a file-context built-in. |
| `env_command_undefined_variable` | An `env_command` uses a name that `[variables]` lacks. |
| `env_command_malformed_variable` | An `env_command` has a `${` with no closing brace. |
| `invalid_env_passthrough` | An `env_passthrough` entry is not a name or a `PREFIX_*` pattern. |
| `unknown_key` | A key that no config table defines. |

Parse-level failures, such as TOML or JSON syntax errors and I/O errors, are
reported as a single error with code `parse_error`.

An `env_file` that cannot be loaded reports an `env_file_*` code. Those are listed under
[Error codes](configuration.md#error-codes) in the configuration reference.

<!-- BEGIN: zaz check -->
**Positional arguments**

| Argument | Required | Description |
|----------|----------|-------------|
| `FILE` | no | Configuration file to check (defaults to zaz.toml or zaz.json) |

**Flags**

| Flag | Default | Description |
|------|---------|-------------|
| `--json` | `false` | Output as JSON for tooling integration |

<!-- END: zaz check -->

### zaz mcp

Runs the MCP tool server over stdio for use with Claude Code, Cursor, and
other MCP-aware clients. See [mcp.md](mcp.md) for the full tool list and
client configuration snippets. Socket and config resolution match the
[Socket and config resolution](#socket-and-config-resolution) section above.

`--autostart` spawns a background daemon at MCP startup if one is not
already running. Without this flag, MCP tools that require a running daemon
return an error that says the daemon is not running, and how to start it.

<!-- BEGIN: zaz mcp -->
**Flags**

| Flag | Default | Description |
|------|---------|-------------|
| `--autostart` | `false` | Spawn a background daemon at startup if one is not already running |

<!-- END: zaz mcp -->

### zaz list-default-ignores

Prints the default ignore patterns. They are compiled into zaz, and they apply
to every group on top of its own `ignore` list. Common SCM, editor, and build
directories therefore never trigger a rebuild. No setting turns them off.

Current defaults:

- `**/.git/**`
- `**/.hg/**`
- `**/.svn/**`
- `**/.DS_Store`
- `**/node_modules/**`
- `**/target/**`
- `**/*.swp`
- `**/*~`
- `**/#*#`
- `**/.#*`

<!-- BEGIN: zaz list-default-ignores -->
This subcommand takes no arguments or flags.

<!-- END: zaz list-default-ignores -->

### zaz completions

Print a shell completion script to stdout for the requested shell. Pipe the
output into the appropriate completion location for your shell.

<!-- BEGIN: zaz completions -->
**Positional arguments**

| Argument | Required | Description |
|----------|----------|-------------|
| `SHELL` | yes | Shell to generate completions for |

<!-- END: zaz completions -->

### zaz man

Print a roff-formatted man page to stdout. Without arguments, the page covers
the root `zaz` command; pass a subcommand name to render that subcommand's
page (header `ZAZ-<NAME>(1)`). Pipe the output to a file or to `man -l -` to
preview.

<!-- BEGIN: zaz man -->
**Positional arguments**

| Argument | Required | Description |
|----------|----------|-------------|
| `COMMAND` | no | Subcommand to render (omit for the root `zaz` page) |

<!-- END: zaz man -->
