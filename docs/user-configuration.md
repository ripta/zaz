# User configuration

Reference for the per-user zaz config file. User config is local operator
preference; project config is shared and committed. For project config, see
[configuration.md](configuration.md).

## Overview

User config controls how the local zaz session presents and stores logs,
which TUI style opens by default, whether desktop notifications fire,
whether the daemon is autostarted before the TUI, and whether runs are
recorded. Every field is
optional; the file itself is optional. zaz reads it once at startup and
falls back to defaults whenever a value is missing.

The format is TOML.

## File discovery

User config resolves in this order:

1. `$XDG_CONFIG_HOME/zaz/config.toml` when `XDG_CONFIG_HOME` is an absolute path.
2. `$HOME/.config/zaz/config.toml` otherwise, when `HOME` is an absolute path.
3. `./zaz/config.toml` as a last-resort fallback.

zaz picks the first rule that applies, and reads only that file. A
missing file is silent — zaz uses defaults without warning.

## Parsing semantics

Unlike project config, user config tolerates unknown keys. Parse failures fall back to defaults with a
warning logged at startup. This is an intentional contrast with project
config, which fails closed on invalid input. The intent is that a stale
or malformed user config should never block zaz from starting on someone
else's machine — if the file does not parse, the operator gets a warning
and a working session, not a hard error.

[`[records]`](#records) is the exception. When zaz cannot tell what that
setting says, it records nothing. An unknown key in `[records]` is one such
case. See [When recording is unavailable](#when-recording-is-unavailable).

## Top-level fields

| Field | Type | Default | Notes |
|-------|------|---------|-------|
| `no_autostart` | bool | `false` | When `true`, zaz does not autostart a daemon before opening the TUI. |
| `disable_animations` | bool | `false` | When `true`, blinking and animated effects in the TUI are skipped. |
| `tui_style` | enum | unset | Preferred TUI style; see below. |

`tui_style` accepts `"full"`, `"multi_pane"`, or the legacy alias
`"minimal"` (treated as `"multi_pane"`).

```toml
no_autostart = true
disable_animations = true
tui_style = "multi_pane"
```

## `[log_colors]`

Controls how log lines are colorized in the TUI.

| Field | Type | Default | Notes |
|-------|------|---------|-------|
| `preserve_ansi` | bool | `true` | Keep the colors a command prints. Disable to rely on `rules` alone. |
| `rules` | array of `{ pattern, color }` | four built-ins (below) | Pattern-to-color rules, applied in order. See [How rules apply](#how-rules-apply). |
| `parse_json` | bool | `false` | Show a line that is a JSON object tidied. See [JSON lines](#json-lines). |
| `json_level_field` | string | `"level"` | The field shown first on a tidied line. |
| `json_message_field` | string | `"msg"` | The field shown after the level. A line without it shows as it is. |

Setting `rules` in user config **replaces** the built-in defaults. To
keep the defaults and add your own, copy the four entries below into your
config and append.

### How rules apply

- A rule colors only the text its pattern matches. To color a whole line, match
  the whole line, as in `^.*fatal.*$`.
- Where two rules match the same text, the earlier rule wins.
- Text that a command colored itself keeps its color, unless `preserve_ansi` is
  `false`.
- zaz's own `[zaz]` lines are never recolored.
- A rule with an invalid pattern or an unknown color is skipped. The warning goes
  to the TUI's `--log-file`.

The TUI reads this table when it starts.

### Default rules

| Pattern | Color |
|---------|-------|
| `(?i)\berror\b` | `red` |
| `(?i)\bwarn(ing)?\b` | `yellow` |
| `(?i)\binfo\b` | `green` |
| `(?i)\bdebug\b` | `gray` |

Recognized color names: `red`, `green`, `yellow`, `blue`, `magenta`,
`cyan`, `white`, `gray`.

```toml
[log_colors]
preserve_ansi = false

[[log_colors.rules]]
pattern = "(?i)\\bfatal\\b"
color = "magenta"
```

### JSON lines

With `parse_json = true`, the TUI shows a line that is a JSON object as its
level, its message, and then every other field as `key=value`, in the order of
the line.

```toml
[log_colors]
parse_json = true
json_message_field = "message"
```

With that config, this line:

```json
{"level":"error","message":"disk full","path":"/var"}
```

shows as:

```text
error disk full path=/var
```

- A key or value is shown in JSON quotes when it is empty, or holds a space, a
  quote, an `=`, or a control character. A level or message is shown bare.
- Numbers, `true`, `false`, and `null` show as written. An object or array
  inside the line shows as compact JSON.
- A newline in a level or message shows as `\n`. Color codes and other escape
  sequences inside the strings are removed.
- A repeated level or message field leads with its last value. The earlier ones
  show as `key=value`.
- A line with no level field starts at the message.
- A line that is not one JSON object, or has no message field, shows as it is.
  So does a JSON object with color codes around it, and one longer than 64 KiB,
  which is [split](cli.md#long-lines).
- The rules color the tidied text, and search and filter match it.

Only the TUI tidies lines. The stored logs, and what MCP clients read, stay as
the command printed them.

## `[notifications]`

Desktop notification preferences. `enabled` is the master switch: when
`false`, nothing fires regardless of the other flags.

| Field | Type | Default | Notes |
|-------|------|---------|-------|
| `enabled` | bool | `false` | Master switch for desktop notifications. |
| `on_failure` | bool | `true` | Notify when a task or service exits with a failure, and when a task runs long. |
| `on_success` | bool | `false` | Notify when a task completes successfully. |
| `on_group_complete` | bool | `true` | Notify when every group has reached a steady state. |

```toml
[notifications]
enabled = true
on_failure = true
on_success = false
on_group_complete = true
```

`on_failure` also covers a long task run. A run on the
[`"auto"` limit](configuration.md#time-limits) that passes 30 minutes notifies
once, while it is still running. For a task `test` in a group `backend`:

- Title: `zaz: test still running`
- Body: `Task test in backend has run for 30m, and will be stopped at 4h`

A run stopped at its `run_timeout` notifies as a failure, and names the limit:

- Title: `zaz: test failed`
- Body: `Task test in backend was stopped after passing its run_timeout of 15m`

A run that a [manual restart](configuration.md#restarting-a-running-task) stops
sends no notification.

A service that exits by itself with a failure notifies on its first crash. For a
service `server` in a group `api`:

- Title: `zaz: server crashed`
- Body: `Service server in api exited with code 1, and zaz is restarting it`

A crash loop sends nothing more. The next notification needs a run of more than
8 seconds first, which also resets the restart backoff. An exit that a stop, a
restart, or a reload caused never notifies.

`on_group_complete` sends one notification, not one per group. It goes out when
every group is ready and nothing is left to run, start, or restart. Each start,
file change, or restart that runs something can send one more. A service that
restarts by itself after a crash does not. Nothing is sent while a group is
failed or skipped, or while a service is in a crash loop. `on_failure` covers
those.

## `[log_storage]`

Controls how the daemon stores the API-visible log stream. Two backends
are available. `memory` keeps every retained line in a bounded in-process
buffer and loses history when the daemon exits. `sqlite` keeps the same
hot buffer for recent-tail reads, but routes historical pagination, search,
and total counts through a persistent SQLite database so `zaz_logs` and
the daemon API return pre-restart lines. The query shape (`name`,
`offset`, `limit`, `search`) is identical across both modes.

The hot buffer is always present. Under `sqlite`, the hot buffer covers
the recent tail served by `get(name, limit)`; SQLite serves everything
else, including the reads by number that the TUI follows and pages with.

| Field | Type | Default | Notes |
|-------|------|---------|-------|
| `backend` | enum | `"memory"` | Storage backend: `"memory"` or `"sqlite"`. The SQLite backend is opt-in. |
| `hot_memory_limit` | size string | `"100MB"` | Total in-memory budget across all process logs. When it is approached, the oldest lines of the process that takes the most memory are evicted. Accepts the legacy alias `memory_limit`. |
| `hot_max_lines_per_process` | integer | `100000` | Hard cap on lines retained in the hot buffer per process. Accepts the legacy alias `max_lines_per_process`. |

Size strings accept case-insensitive `B`, `KB`, `MB`, and `GB`
suffixes — all 1024-based — as well as fractional values like `"1.5MB"`.
A bare integer is interpreted as a byte count. Whitespace between the
number and the suffix is allowed (`"100 MB"`). Unparseable values fall
back to the documented default.

The hot-buffer defaults do not shrink when SQLite is enabled; they bound
RAM in both modes. The SQLite limits bound disk independently.

A line of output longer than 64 KiB is [stored in pieces](cli.md#long-lines), and
each piece counts as one line. The size is fixed.

```toml
[log_storage]
backend = "memory"
hot_memory_limit = "200MB"
hot_max_lines_per_process = 50000
```

### `[log_storage.sqlite]`

Persistent retention bounds for the SQLite backend. These fields are
honored when `backend = "sqlite"`; they are parsed but ignored under
`backend = "memory"`.

| Field | Type | Default | Notes |
|-------|------|---------|-------|
| `max_size` | size string | `"512MB"` | Maximum on-disk database size; oldest rows pruned when approached. |
| `max_lines_per_process` | integer | `250000` | Hard cap on persisted lines per process. |

```toml
[log_storage]
backend = "sqlite"

[log_storage.sqlite]
max_size = "1GB"
max_lines_per_process = 500000
```

#### Database location

The database lands under
`$XDG_STATE_HOME/zaz/logs/<config-hash>.sqlite3`, falling back to
`~/.local/state/zaz/logs/<config-hash>.sqlite3` when `XDG_STATE_HOME`
is unset. The hash is keyed by the canonicalized project config path,
so unrelated projects never share log history. The directory tree is
created with `0o700` permissions on first use.

Only an absolute path counts as a state directory. An empty or relative
`XDG_STATE_HOME` is passed over for `HOME`, and an empty or relative
`HOME` is passed over too. With no state directory, the daemon logs one
warning and keeps logs in memory for that run, as under
`backend = "memory"`. It never writes the database under its working
directory.

The database does not follow the socket's `.zaz/` directory fork even
when the socket is forced into a project tree; persistent log state
always lives under XDG state alongside the existing daemon debug logs.
This keeps SQLite WAL/SHM siblings out of project directories and out
of network-mounted source trees.

#### Persistent retention

The SQLite backend enforces two limits: the on-disk database size from
`max_size` and the lines-per-process cap from `max_lines_per_process`.
Both run twice: once immediately after every successful batch write so
fast writers settle near their budget, and again on a bounded periodic
cadence so processes that have stopped emitting still get trimmed.
Pruning issues plain `DELETE` statements; no `VACUUM` or
`wal_checkpoint` runs on every sweep, so freed pages are reused by
subsequent inserts and ingestion latency stays bounded. Age-based
retention is not implemented in this release.

`PRAGMA wal_checkpoint(TRUNCATE)` runs once on clean shutdown so the
`.sqlite3` file is self-contained for backup and reopen-startup cost
stays predictable.

#### Group rename semantics

`group_name` is a write-time snapshot: each row records the group the
process belonged to when the line was written. Renaming a group in
`zaz.toml` does not rewrite historical rows. A query filtered by the
new group name returns only rows written after the rename, and vice
versa. To inspect logs from before a rename, query by process name or
by the original group name.

#### Degraded mode

When SQLite fails after startup — a corrupt page, a held lock, a write
that hits a constraint — the failure surfaces as a
`LogStorageError` through the trait. Query errors reach the API as
`log query failed: …`. The daemon does not exit. The hot
buffer remains authoritative for the live path, so recent-tail
`get(name, limit)` keeps working while persistence is degraded.

A batch whose write fails is not lost. It waits in an ordered backlog,
and newer batches queue behind it. The daemon retries the backlog on its
tick, with a growing wait between tries, so a retry needs no new output.
The backlog is retried up to a cap of 100,000 lines, and up to the log
memory limit in bytes. Past either, the oldest pending lines are dropped
and counted. A line that SQLite rejects
on its own content is dropped and counted too, so the lines behind it
still land. Drained lines are stored in the order the daemon accepted
them. The daemon logs how many lines it could not write when it shuts
down.

Reads by number (see [cli.md](cli.md#reads-by-number)) answer from
SQLite. While queries fail, or while the backlog is not empty, they fail
with an error that names the storage failure or the backlog. Once the
underlying issue clears, the next write or read succeeds with no operator
restart needed.

The TUI reads by number, so it shows that failure. It keeps the lines it
already holds, shows the error at the bottom of the log view, and keeps
polling. When SQLite and the backlog recover, the error goes and the view
follows the new lines again, including the lines that waited in the backlog.
A page read that fails shows its error in the scrolled view, and is tried
again when the view moves or after a short wait. A daemon older than the TUI
cannot read by number, and the TUI then shows no error for a SQLite write
failure. See [Reduced mode against an older
daemon](tui.md#reduced-mode-against-an-older-daemon).

#### Distinction from debug log files

Persistent API logs are separate from the daemon's debug log files
(`daemon-output.log`, `daemon-debug.log`, `tui-debug.log`) described
in [cli.md](cli.md#log-files-and-rotation). The debug files capture
unstructured operator output and panics; the SQLite database holds
the structured, queryable per-process log stream that `zaz_logs`, the
TUI, and the daemon API consume.

## `[records]`

zaz keeps a record of each run, so you can tell how long a task usually
takes or how often a service restarts. Recording is on by default. Read the
records with the [`zaz_records` MCP tool](mcp.md#run-records). `zaz status`
shows no history.

| Field | Type | Default | Notes |
|-------|------|---------|-------|
| `enabled` | bool | `true` | When `false`, zaz records nothing and reads no records. |

```toml
[records]
enabled = false
```

zaz reads `enabled` when a daemon starts, not on `zaz reload`. To apply a
change to a running daemon, run `zaz restart`. `zaz run-tasks` reads it on each run.

Turning recording off deletes nothing. See
[Where records are stored](#where-records-are-stored) to remove what is
already recorded.

### What is recorded

zaz writes a record when each of these ends:

- a task run
- a service process, from its spawn to its exit. Each restart starts a new
  one.
- a group run, from its first spawn until the group is ready or has failed,
  or until the run is cut short

`zaz run-tasks` records its runs too, in the same store as a daemon on the same
config. Hooks leave no record. That covers `stop_command`, `kill_command`,
`cleanup_command`, `ready_check` probes, and `env_command`.

A task or service record holds its group, name, and command as written in
the config. It also holds the start and finish times, the duration, how the
run ended, why zaz stopped it, and the resources it used. A group record
lists the processes the run spawned. The duration counts only the time the
machine was awake.

A record holds no command output. It does hold the command as written, so a
secret typed into a command is stored too.

A run that fails to start leaves a record. A run that is cancelled before it
starts leaves none. A daemon that is killed leaves no record of the runs it
had not finished.

### Resource usage

A task record and a service record can hold CPU time, peak memory, page
faults, and block I/O. A group record holds none. Usage that is left out was
not measured, which is not zero.

The peak memory, or peak RSS, is that of the largest single process, not of
all of the run's processes together. `make -j8` reports the peak of one
compiler. On Linux, a small command can report the size of zaz itself.

Usage counts the shell and each process that was waited for on the way up to
it. A background process that nobody waited for is not counted.

zaz signals a run's whole process group, so the shell can die before it
waits for its command. A service stopped by a signal, or a task stopped by a
limit, a restart, a shutdown, or an interrupt, then counts only what its
shell had already waited for. To count the command too, have the shell
`exec` it:

```toml
name = "./server"
command = "exec ./server"
```

A task or service with no `name` is named after its command, so adding `exec`
would rename it. Its history would stay under the old name. Before you add
`exec`, set `name` to the name it has now.

### Where records are stored

Each config has its own SQLite database, at
`$XDG_STATE_HOME/zaz/records/<hash>.db`, or else
`~/.local/state/zaz/records/<hash>.db`. As for the
[log database](#database-location), only an absolute path counts.

The hash is the SHA-256 of the config file's resolved path, so a moved config
starts a new store. To find the name for a config, run this beside it, with
`sha256sum` in place of `shasum -a 256` on Linux:

```sh
printf %s "$(realpath zaz.toml)" | shasum -a 256
```

SQLite keeps `-wal` and `-shm` files beside the database, and zaz keeps a
`<hash>.lock` file. The directory has mode `0700`.

To delete records, first stop each daemon that records there with
`zaz stop`. Then remove the `records` directory. To remove one config's
records, delete its `.db`, `.db-wal`, `.db-shm`, and `.lock` files together.

### Retention

| Bound | Value |
|-------|-------|
| Records for each task, service, or group | 10,000 |
| Crash restarts of each service, counted apart | 1,000 |
| Size of one config's store | 64 MB |

The bounds are fixed. zaz applies them when it opens a store, and about once
a minute while it runs. When a store passes the size bound, the task,
service, or group whose records take the most space loses its oldest records
first. Deleting records frees space for new ones, but does not shrink the
file.

Records do not expire with age while their config file exists. zaz deletes a
whole store once its config file is gone and its newest record is more than
90 days old. Another zaz process that records in the same directory does the
deleting.

### When recording is unavailable

zaz records nothing, and logs a warning, when:

- it cannot read the setting. The file cannot be read or is not valid TOML,
  or `[records]` holds an unknown key or a value of the wrong type. An error
  elsewhere in a valid TOML file changes nothing.
- it has no state directory.

Recording never fails a run. When the store cannot be opened or written, as
on a full disk, records wait in memory and zaz tries again. Records that do
not fit there are dropped and counted. An exit waits at most 2 seconds for
the rest.

A newer zaz can change a store's format so that an older one refuses to read
or write it. Use the newer zaz, or delete the store.

[`zaz_records`](mcp.md#run-records) reports whether recording is on, and why
not.
