# zaz MCP tool server

`zaz mcp` runs a [Model Context Protocol](https://modelcontextprotocol.io)
tool server over stdio. It is a thin client of the daemon's Unix socket API,
so an AI assistant configured with the server can ask the running daemon for
state, read process logs, and trigger restarts without the operator having
to switch to a terminal and copy output back.

## Running the server

```bash
zaz mcp                          # talk to the daemon resolved from CWD
zaz mcp --autostart              # spawn a background daemon if none is running
zaz mcp --socket /path/to.sock   # explicit socket override
zaz mcp --config ./zaz.toml      # explicit config override (derives the socket)
```

The daemon must already be running, or `--autostart` must be passed; otherwise
tool calls return an actionable error telling the user to start one. The
global `--debug`, `--log-file`, `--socket`, and `--config` flags work the same
way as on every other `zaz` subcommand.

The MCP server uses stdout as its JSON-RPC channel, so logs are always
written to stderr or to `--log-file`. Never redirect stdout when invoking
`zaz mcp` from a client.

## Tools

| Tool | Args | Purpose |
|------|------|---------|
| `zaz_status` | (none) | Daemon state, all groups and processes (pid, exit code, duration), with when each last started and finished. A process owed a restart has `restart_owed`. See [Freshness](#freshness). `watched_files` is the count of [watched files](#watched-files). |
| `zaz_list_groups` | (none) | Slim group listing: name, status, task and service counts. |
| `zaz_logs` | `name?`, `offset?`, `limit?`, `search?` | Paginated log lines for one process, or `*` for all. Includes silenced lines, marked by `silenced`. |
| `zaz_env` | `project?`, `group?` | Environment variable names the running config loaded, and the source of each. Never values. |
| `zaz_config` | (none) | Parsed config: settings, variables, groups, tasks, services. |
| `zaz_restart_group` | `name` | Restart one group. An idle `on_change_only` task does not run. |
| `zaz_restart_process` | `group`, `process` | Restart a single task or service. |
| `zaz_restart_all` | (none) | Restart every group, respecting `depends_on`. |
| `zaz_reload_config` | (none) | Re-read `zaz.toml`/`zaz.json` from disk and apply diffs. |

The three restart tools stop each running task they cover, and rerun it. A run stopped this way
sends no notification. A file change queues a rerun behind the run, so an agent need not restart
after editing a watched file. See
[Restarting a running task](configuration.md#restarting-a-running-task).

`zaz_env` reports key names, never values, because MCP clients are language models and a value
would reach model context. The error of a failed source is reported as it is, so it can carry the
failed command's stderr, capped and stripped of escape sequences.

For each group, task, and service it lists the sources in the order they are applied:
an `env_file`, an `env_command`, then the inline `env` table. Each source shows the names it set and
unset, and a source that set and unset nothing is flagged with `produced_no_keys`. The report also
carries the inherited names the base environment dropped and the last source-refresh failure. It
describes the running config, so it differs from `zaz_config`, which reads the config from disk and
shows each source as written. A daemon started by an older zaz answers with an error that says the
daemon is too old. Restart it to get the report.

### Watched files

`watched_files` in `zaz_status` is the number of files the daemon watches. These are the files under
the config directory that some group's `patterns` match and that neither that group's `ignore` nor a
[default ignore](cli.md#zaz-ignores) matches, plus the
`env_file` and `env_watch` sources that exist and are watched. Each file counts once.

It is `null` when the count is unknown, which is not the same as 0:

- before the first count ends
- while no config is loaded
- after a reload that changes patterns, ignores, or sources, until the new count ends
- after a count that failed, until a later one succeeds
- from a daemon too old to report it

The count follows a change shortly after, not at once. It can lag for a directory that Linux is not
watching.

A number does not prove that saves are seen. A file can count while a save of it fires nothing, such
as a file in a directory past the Linux watch limit.

### Freshness

`zaz_status` says how old each part of the state is, so an agent can tell a fresh result from a stale
one.

Every time is an RFC 3339 UTC string with millisecond precision, such as `2026-12-12T18:00:00.000Z`.
Each carries an age in milliseconds, named after it with `_age_ms`. The report's top-level `now` is
the time the age was counted from. It is stamped by `zaz mcp` right after the daemon replies, so an
age is as of `now`. It goes stale as soon as it is read, so use the time and `now` when reasoning
about it later. An age whose time is later than `now`, as after a backward clock step, is `0`. An
unknown time and its age are `null`.

A process reports these fields:

- `last_started_at` and `last_started_age_ms` give the start of its current or latest run. A service
  reports the moment it spawned, which is not the moment it became ready.
- `last_finished_at` and `last_finished_age_ms` give the finish of its last finished run. A running
  task shows its current start beside the finish of its previous run.
- `last_finish_carried` is `true` when that run started before the process's current definition was
  built. A reload, an environment refresh, or a setting change rebuilds a group and carries each
  process's last finished run across by name. The marker covers the finish, the exit code, and the
  duration. The result can describe the previous definition until the process finishes a new run.
- `restart_owed` says in words what an owed restart waits for, such as
  `waits until the service is ready`. A process with no owed restart leaves the key out, unlike an
  unknown time, which is `null`. See [`zaz status`](cli.md#zaz-status) for every text.

`duration_ms` counts only the time the machine was awake, so it can be shorter than the gap between
the start and the finish.

A group has no time of its own. Its freshness is its processes' times. `last_change_ms` stays as it
was, and `last_change_at` with `last_change_age_ms` gives the same moment in the new form.
`daemon_started_at` and `daemon_started_age_ms` give the start of the daemon process.

Every time is held in daemon memory, so a daemon restart resets them all. An agent then sees `null`
for a task that passed before the restart, and `daemon_started_at` says when that happened. An
`on_change_only` task stays unknown until the next file change, or a `zaz_restart_process` of it.

To find a past finish after a restart, query `zaz_logs` for the task's name. Each completion writes
a log line. The lines survive a restart only with the SQLite backend. The default `memory` backend
loses them on exit. Even then only recent lines remain, since the store caps the lines it keeps per
process. The caps are `max_lines_per_process` and `max_size`, and the hot buffer has its own cap,
`hot_max_lines_per_process`. See
[user-configuration.md#log_storage](user-configuration.md#log_storage).

`zaz_shutdown` is intentionally not exposed: shutting down the process
manager is qualitatively different from the reversible operations above and
has a weak agent use case.

When the daemon refuses an operation — unknown group name, parse error on
reload, and so on — its error message is returned verbatim so the agent can
surface it to the user without paraphrase.

A `zaz_logs` call that sets `offset`, `limit`, or `search` reads persistent
history when the daemon runs with the SQLite backend (`backend = "sqlite"` in
user config), so pre-restart lines remain queryable after the daemon has been
restarted. A call that sets none of them reads the in-memory buffer only. Under
the default `memory` backend every call serves whatever is in the in-memory
buffer at the moment of the request. The request shape
(`name`, `offset`, `limit`, `search`) and the response fields are
identical across both modes. See
[user-configuration.md#log_storage](user-configuration.md#log_storage)
for backend selection and the retention contract.

A service's log also says when `restart_hold` holds a restart, and why the hold
ended. See [What ends a hold](configuration.md#what-ends-a-hold).

Each entry reports `silenced` beside `output_kind`. It is true when the
process's `silence` setting hides the line from displays. `zaz_logs` still
returns silenced lines, and its counts include them. A `silenced` of false can
also mean unknown, because a daemon that predates the mark reports false for
every line. Lines stored before the upgrade, or written by an older build, also
report false.

## Client configuration

### Claude Code

Add an entry to `.mcp.json` at the project root (project-scoped) or to
`~/.claude.json` (user-scoped):

```json
{
  "mcpServers": {
    "zaz": {
      "command": "zaz",
      "args": ["mcp"]
    }
  }
}
```

Or use the CLI form, which writes the same shape:

```bash
claude mcp add zaz -- zaz mcp
```

To autostart a daemon on first tool call, change `args` to
`["mcp", "--autostart"]`.

### Cursor

Add the same `mcpServers` block to `.cursor/mcp.json` at the project root or
`~/.cursor/mcp.json` for a global registration:

```json
{
  "mcpServers": {
    "zaz": {
      "command": "zaz",
      "args": ["mcp"]
    }
  }
}
```

### Generic stdio clients

`zaz mcp` reads JSON-RPC requests from stdin and writes responses to stdout,
following the MCP stdio transport. Any client that can spawn a child process
and exchange newline-delimited JSON-RPC frames works: spawn `zaz mcp`, send
the standard `initialize` handshake, then call tools by name.

## Socket discovery and overrides

`zaz mcp` resolves the daemon socket the same way every other zaz command
does: it walks up from the spawned process's working directory looking for
a `zaz.toml` or `zaz.json`, then derives the socket path from that config.
Most MCP clients spawn servers with the project root as cwd, so a single
`.mcp.json` at the project root just works.

When that is not desirable — for example a globally registered server that
needs to target a specific project — pass `--socket` or `--config` in
`args`:

```json
{
  "mcpServers": {
    "zaz-backend": {
      "command": "zaz",
      "args": ["mcp", "--config", "/abs/path/to/backend/zaz.toml"]
    }
  }
}
```

`--socket` wins over `--config` when both are passed.

### Workspace supervisor

A workspace covers the handful of zaz projects you are touching in a monorepo
under one registration. Start it with two or more `--config` flags:

```sh
zaz start -c backend/zaz.toml -c frontend/zaz.toml
```

This launches a supervisor that owns one child daemon per member and binds a
single workspace socket at `<workspace-root>/.zaz/daemon.sock`, where the
workspace root is the nearest ancestor directory holding a `.zaz/` directory
but no `zaz.toml` or `zaz.json`. Pin that socket once and a single MCP
registration reaches the whole set:

```json
{
  "mcpServers": {
    "zaz-workspace": {
      "command": "zaz",
      "args": ["mcp", "--socket", "/abs/path/to/workspace/.zaz/daemon.sock"]
    }
  }
}
```

`zaz_status` against the supervisor merges every member's groups under
`project/group` keys. Each process keeps the times its member recorded. The supervisor has no
daemon start of its own, so the top-level `daemon_started_at` is `null`. A `members` list gives
each member's `daemon_started_at` and `daemon_started_age_ms`, keyed by the project token, or by
the config path for a member that failed to load. A member that failed to attach or collided, did not
reply, or predates the field has `null`. A member's start explains why its process times were
reset.

The supervisor's `watched_files` is the plain sum of its members' counts, so a file under two
overlapping members counts twice. It is `null` while any member's count is unknown, and while members
are still attaching. Each `members` entry has that member's own `watched_files`, so one unknown
member does not hide what the others count.

`zaz_logs`, `zaz_env`, `zaz_restart_group`, and `zaz_restart_process`
take a structured `project` parameter to target one member; a log query without
a `project` is rejected rather than fanned out, since each member keeps its own
log database. A `zaz_env` query without a `project` is rejected for the same reason: each member
loads its own environment, and merging them would put one project's key names beside another's.
