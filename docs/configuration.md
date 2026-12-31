# Project configuration

Reference for the project-level zaz config file (`zaz.toml` or `zaz.json`).
This page documents every field, default, and validation rule. For per-user
preferences, see [user-configuration.md](user-configuration.md).

## Overview

A project config is committed alongside the project it controls. It declares
the watch groups, tasks, services, and global settings that zaz will operate
on. TOML and JSON forms describe the same schema; the only differences are
the table syntax and a small set of singular/plural aliases listed below.

Throughout this page, fields are introduced as TOML keys
(e.g. `[settings]`, `[[group]]`); the JSON spelling is noted alongside the
relevant alias.

## File discovery

zaz walks upward from the current working directory looking for `zaz.toml`
first, then `zaz.json`, and stops at the first directory holding either. The
walk gives up at the filesystem root. So a command issued from anywhere inside
a project resolves that project's config. Override discovery with the global
`--config` flag (see [cli.md](cli.md#global-flags)); when `--config` points at
a file, the format is detected from the extension (`.toml` or `.json`).

The daemon socket is derived from whichever config that walk found, so every
subcommand agrees on both the config and the daemon it addresses. See
[Socket and config resolution](cli.md#socket-and-config-resolution).

## Schema validation policy

Project config rejects unknown keys at every level, in TOML and JSON. Each
unknown key is a validation error with the code `unknown_key` and a
did-you-mean hint. A `run_timeout` on a group or a service gets a hint that
says where the key applies instead. TOML errors carry a line and column. Every
unknown key in the file is reported in one pass. There is no `version` field;
schema evolution is backwards-compatible by policy. See the schema-evolution
rationale in `docs/architecture.md`.

Older zaz versions dropped an unknown top-level or group-level TOML key
without a word. A config with a misspelled key such as `env_flie` loaded and
ignored it. That config now fails to load until the key is fixed. Run
`zaz check` after upgrading to find any such key.

A config that uses `env_file`, `env_command`, `env_watch`, `env_passthrough`,
or `env_command_timeout` needs zaz v2026.12.1 or later. v2026.7.1 rejects these
keys in `[settings]`, on a task, or on a service. It drops them from a group in a TOML
config without an error, and starts that group's processes with no loaded
environment. Check the version before you share a config that uses them.

A config that sets `run_timeout`, on a task or in `[settings]`, needs zaz
v2026.12.1 or later. v2026.7.1 rejects the key in both places. v2026.12.1 is
also the first release to stop a task with no `run_timeout` at 4 hours. See
[Time limits](#time-limits).

This is a deliberate contrast with [user config](user-configuration.md),
which is permissive and falls back to defaults on parse failure. Project
config is shared and machine-checked; user config is local preference.

## TOML/JSON aliases

The TOML form uses singular keys for the array-of-tables blocks. The JSON
form uses plural keys for the corresponding arrays. Both forms map to the
same internal schema; either spelling is accepted in either format.

| TOML (singular) | JSON (plural) | What it holds |
|-----------------|---------------|---------------|
| `[[group]]` | `"groups"` | Watch groups. |
| `[[group.task]]` | `"tasks"` | Run-to-completion tasks within a group. |
| `[[group.service]]` | `"services"` | Long-running services within a group. |

## `[settings]`

Global settings that apply to the whole config.

| Field | Type | Default | Notes |
|-------|------|---------|-------|
| `shell` | string | unset | Shell used to run task/service commands. Falls back to `$SHELL` when unset. `env_command` falls back to `/bin/sh` instead. On macOS a shell found by a relative path, such as `./sh`, is started by its full path, so a script used as the shell sees that full path as `$0`, and the log says so once. |
| `debounce` | duration | `100ms` | File-change batching window. Alias: `debounce_ms`. |
| `log_format` | enum | `pretty` | Log output format. See [`log_format`](#log_format) below. |
| `name` | string | the config directory's name | The project's name in a [workspace](mcp.md#workspace-supervisor), as in `project/group` or [`--project`](cli.md#workspace-projects). Must be non-empty, hold no `/`, and be unique in the workspace. Only a workspace uses it. |
| `env_file` | string | unset | `KEY=VALUE` file loaded into every process. See [Environment loading](#environment-loading). |
| `env_command` | string | unset | Command whose JSON output is loaded into every process. |
| `env_watch` | array of string | empty | Files whose changes re-run `env_command`. Requires `env_command`. |
| `env_passthrough` | array of string | empty | Extra inherited variable names or `PREFIX_*` patterns that the base environment keeps. |
| `env_command_timeout` | duration | `120s` | Deadline for each `env_command`. Requires an `env_command` somewhere in the config. |
| `run_timeout` | string or duration | `"auto"` | Time limit of a task run whose task sets none. Takes `"auto"` or a duration. See [Time limits](#time-limits). |

`debounce` and `env_command_timeout` accept the forms described in
[Duration parsing](#duration-parsing). The `env_*` fields have their own
section, [Environment loading](#environment-loading). `[settings]` has no
inline `env` table.

```toml
[settings]
shell = "bash"
debounce = "200ms"
log_format = "json"
```

## `[variables]`

User-defined string variables for `${var}` substitution. Substitution applies
to task and service `command` strings, to the lifecycle hooks and
`ready_check`, and to `env_command`. It does not apply to `env`, `working_dir`,
`env_file`, or `env_watch` values. Those are always literal.

```toml
[variables]
build_dir = "./build"
test_flags = "-v --race"
```

Substitutions use `${name}` syntax. Use `\$` to write a literal `$` that
is not treated as the start of a substitution.

A name that neither `[variables]` nor a built-in below defines is a
validation error in a task or service `command`, a lifecycle hook, and
`ready_check`. `zaz check` finds it, and a config holding one does not load.

A `zaz reload` that adds, removes, or changes a variable rebuilds every group
whose config names it, so its running services restart with the new value.
Groups that never name it keep running.

### Built-in variables

In addition to user-defined variables, zaz expands the following names
automatically when a watcher fires:

| Variable | Expansion |
|----------|-----------|
| `${zaz:files}` | Space-separated, shell-quoted list of changed file paths. |
| `${zaz:dirs}` | Sorted, deduplicated parent directories of the changed files. |
| `${zaz:root}` | Path of the directory containing the loaded config file. |
| `${zaz:prefix}` | Deepest directory that is an ancestor of every changed file. |

In a group's commands, the changed files are the ones that group's own
`patterns` and `ignore` select. `${zaz:files}`, `${zaz:dirs}`, and
`${zaz:prefix}` hold only those files. A file that only another group matches
is left out, even when both were saved together.

A run that no file change started has no changed files. The three then cover
every file that the group's `patterns` and `ignore` select. That holds at
startup, in `zaz run-tasks`, and on a reload, a change to a watched environment
source, a manual restart, or a restart that a dependency causes. So
`go test ${zaz:dirs}` tests every directory with Go files at startup, and the
changed directories after a save. The exception is a rerun of a task that a
restart stopped. It keeps the [files of the stopped run](#restarting-a-running-task).

A save can join a run that the group still owed, such as a startup run that
waits for a dependency. The group's startup tasks then cover every file, and its
`on_change_only` tasks cover the save.

A task such as `gofmt -w ${zaz:files}` rewrites every matching file at startup.
Set [`on_change_only`](#tasks-grouptask) on a task that should touch only what
you save. A restart of that one task still covers every file, unless it stops a
run.

The three are empty only when no file matches. Releases up to v2026.12.1 left
them empty on every run without a change.

The system limits how long a command can be. A longer one never starts, and the
task fails with a line that gives the size of the command and of its file list.
Linux allows 128 KiB, and macOS about 1 MiB with the environment included. Use a
command that takes a whole directory instead, such as `go test ./...`. On macOS,
a command just under the limit can start and then fail to run its own program.
The shell reports that one, with `Argument list too long`.

A deleted file counts as changed, so a path in the list may no longer exist.

`${zaz:root}` errors at expansion time if the runtime context has not
recorded a config root; in normal CLI use this is always set.

`env_command` expands the same way as `command`, with two differences. The
file-context built-ins `${zaz:files}`, `${zaz:dirs}`, and `${zaz:prefix}` are
rejected, since the command runs at load and never has changed files. A name
that `[variables]` does not define is a validation error, so `zaz check` finds
it without running anything. An `env_file` is never expanded. A `${` inside
one is a parse error.

### Shell-quoting rules

Substituted values are left bare when every character matches
`[A-Za-z0-9_./-]`. Otherwise the value is wrapped in single quotes, with
embedded `'` escaped as `'\''`. The same rule is applied to each path
inside `${zaz:files}` and `${zaz:dirs}`.

```text
foo            -> foo
src/main.rs    -> src/main.rs
file with sp   -> 'file with sp'
it's mine      -> 'it'\''s mine'
```

## Groups (`[[group]]`)

A group pairs a set of file patterns with the tasks and services that
should react when those files change.

| Field | Type | Default | Notes |
|-------|------|---------|-------|
| `name` | string | required | Unique within the config; non-empty. |
| `patterns` | array of glob | empty | Globs that select files to watch. |
| `ignore` | array of glob | empty | Globs that exclude files from `patterns`, on top of the [default ignores](cli.md#zaz-list-default-ignores). |
| `depends_on` | array of string | empty | Names of other groups that must be `Ready` before this one starts or restarts. See [Dependency order](#dependency-order). |
| `working_dir` | string | unset | CWD for tasks/services; defaults to the config file's directory. A relative path resolves against the config directory. |
| `env` | table | empty | Environment variables merged into every task and service in the group. |
| `env_file` | string | unset | `KEY=VALUE` file loaded into every task and service in the group. |
| `env_command` | string | unset | Command whose JSON output is loaded into every task and service in the group. Runs in the group's working directory. |
| `env_watch` | array of string | empty | Files whose changes re-run `env_command`. Requires `env_command`. |
| `tasks` | array | empty | See [Tasks](#tasks-grouptask). TOML alias: `[[group.task]]`. |
| `services` | array | empty | See [Services](#services-groupservice). TOML alias: `[[group.service]]`. |

A group with no `patterns`, no `tasks`, and no `services` is rejected by
validation as empty.

`patterns` and `ignore` are relative to the config directory, like every
other relative path in the config. `go.mod` matches the `go.mod` beside
`zaz.toml`, and `src/**/*.go` matches Go files under its `src`. A leading
`./` names the config directory too, so `./go.mod` is the same pattern. A
glob is also tested against the file's absolute path, so an absolute pattern
for a path under the config directory matches as well. zaz watches only the
config directory, so a pattern for a file outside it never fires.

zaz does not watch through a symlink to a directory. When `web` links to
`packages/web`, a save there matches `packages/web/**` and never `web/**`. Name
the real directory in `patterns` and `ignore`. The config directory itself may
be reached through a symlink.

A deleted file counts as a change. So does each file in a directory that is
moved out of the config directory, or renamed so that the patterns no longer
match. zaz needs its first count of the watched files for that, so it misses
a move in the first moments after a start.

A group's `ignore` narrows only its own `patterns`. Another group whose
`patterns` match the file still runs.

The [default ignores](cli.md#zaz-list-default-ignores) apply to every group as well. They
cover version control directories, `node_modules/`, `target/`, and editor swap
and backup files. A pattern that names such a file still never fires. They are
tested only against the path below the config directory, so a project may itself
sit under a directory named `target`. Sources such as `env_file` and `env_watch`
are watched even when a default ignore matches them.

`working_dir` does not change what a pattern is relative to. `*` matches `/`, so `*.txt` matches a `.txt` file at
any depth. Use `**/` to say so plainly.

```toml
[[group]]
name = "backend"
patterns = ["**/*.go", "go.mod", "go.sum"]
ignore = ["**/*_test.go", "**/testdata/**"]
working_dir = "./services/api"
env = { GOFLAGS = "-mod=readonly" }
```

### Dependency order

`depends_on` orders a restart the way it orders a start. A group behind a
restarting group restarts once. It does so after every dependency of its own
that is restarting is `Ready` again. That holds for a file change, for
`zaz restart-group <group>`, and for a restart of one service. It holds with or
without tasks or a `ready_check`.

Say `b` depends on `a`, and `c` depends on both. A save restarts `a`. `b`
restarts once `a` is `Ready`. `c` restarts once, after `b` is `Ready`. A build
task in `b` does not change that order.

A dependency counts as restarting from the trigger, such as a save or a
`zaz restart-group`. So does every group behind it. A group that has not started does
not start while a group it lists is restarting.

A restart by name is different. `zaz restart-group <group>` acts at once, whatever
state the dependencies are in. So does a restart of one service, once its group
has started its services.

A restart reaches every group that has begun, whatever its status. A group has
begun once one of its tasks has run or its services have been started. A group
with neither tasks nor services begins once it reads `Ready`. A restart also
reaches a group that `zaz restart-group --all` skipped while its services
still run. A group that was skipped at startup stays skipped.

A restarted group runs its startup tasks and then restarts its services. It
does not run an idle `on_change_only` task. It does run one that is owed a
rerun, as [Restarting a running task](#restarting-a-running-task) describes. A
group that restarts because a dependency did is different when its services
have started and its last task run failed. Its services respawn on what is on
disk, no task reruns, and the group still reads `Failed`. A rerun that a manual
restart owes the group changes that. The startup tasks then run beside it, and
the services restart if they all pass. Any other group reruns its startup
tasks, even after a failed run. A group whose own task run fails restarts
nothing behind it.

Old services keep running during the wait. The log says what the restart waits
for. Each service of the waiting group logs a line such as
`restart waits for 'a' and 'b'`, and later `restart goes out`. A group without
services logs these under each task. The first line appears once the
dependency's services are signalled. A dependency without services has to pass
its tasks first. A saved change that waits is logged at once.

[`zaz status`](cli.md#zaz-status) also marks each process that is owed a
restart. A saved change that waits has no mark until the group is owed one.

A file change to a group also waits while one of its dependencies is
restarting. The whole change waits, tasks included. A task run that is already
in progress finishes, and its service restart waits. Every save during the wait
joins the change. The group then runs once. That run includes its
`on_change_only` tasks, and `${zaz:files}` names the files of every save. One
save that matches a group and a group behind it works the same way.

A dependency can fail to come back. Its tasks fail, its `ready_check` times
out, or its service cannot spawn. A group that has begun and waits for it is
not skipped, except under `zaz restart-group --all`. That command makes
dependent groups wait as at startup, so the failure marks them `Skipped`. Their
old services keep running, and their restarts stay waiting.

In both cases the restart waits for the failed dependency. The group's log reads
`restart waits for 'b', which failed`. A dependency that was itself skipped is
named with the group that failed behind it, as in
`restart waits for 'c', which was skipped because 'b' failed`. The line says
only `which was skipped` once no group behind it is failed.

The restart goes out once the dependency is `Ready` again. A save that fixes
`b`, a `zaz restart-group`, or a reload that rebuilds `b` can get it there. If
`b` reads `Failed` from a task run, its tasks have to pass. Restarting its
service is not enough.

Once no other dependency is restarting, the waiting group holds up no group
behind it. A change that was waiting runs then, and later changes run at once.

To restart a waiting group sooner, run `zaz restart-group <group>`, call the
`zaz_restart_group` MCP tool, or press `r` on the group in the TUI's Full
style. For one service, run `zaz restart-process <group> <service>`, call the
`zaz_restart_process` MCP tool, or press `r` on the process in the TUI. None of
these cancels what waits. The waiting restart and any waiting change still
follow.

The cost of this order is time. A wait lasts as long as the slowest restarting
dependency takes to be `Ready`. A long or hung task in a dependency holds the
groups behind it, and saves to them. So does a service with a `ready_check`
that keeps crashing before its restart has passed the check. A
[`restart_hold`](#holding-a-restart-during-a-boot) in a dependency adds to that
wait. A hung task is stopped at its [`run_timeout`](#time-limits). The stop
fails its group, and the rules above for a failed dependency then apply. A
[manual restart](#restarting-a-running-task) of its group stops it sooner, and
reruns it.

## Tasks (`[[group.task]]`)

Tasks run to completion. Each task lives inside a group.

| Field | Type | Default | Notes |
|-------|------|---------|-------|
| `name` | string | derived | Display name. Derived from `command` when unset; see below. Unique among the group's tasks and services. |
| `command` | string | required | Shell command to run; non-empty. |
| `on_change_only` | bool | `false` | When `true`, the task does not run on initial startup or on a group restart. A file change runs it, and so does a restart of the task itself. A [manual restart](#restarting-a-running-task) that stops a running one reruns it. |
| `run_timeout` | string or duration | inherits | Time limit of a run. Takes `"auto"` or a duration. Unset takes the `[settings]` value. See [Time limits](#time-limits). |
| `silence` | enum | `none` | Which output streams to hide from displays. Hidden lines stay in the log store, and the API returns them. `zaz run-tasks` prints them if the task fails. See [`Silence`](#silence). |
| `working_dir` | string | inherits | Overrides the group's `working_dir` for this task. A relative path resolves against the config directory. |
| `env` | table | empty | Per-task variables; merged on top of the group's `env`. |
| `env_file` | string | unset | `KEY=VALUE` file loaded into this task. |
| `env_command` | string | unset | Command whose JSON output is loaded into this task. Runs in the task's working directory. |
| `env_watch` | array of string | empty | Files whose changes re-run `env_command`. Requires `env_command`. |

When `name` is unset, zaz derives a display name from `command` by taking
words up to the first character in `-`, `$`, `|`, `>`, or `<`. So
`cargo build --release` derives to `cargo build`, while `cargo --version`
and `cargo -V` both derive to `cargo` and would collide. The
duplicate-task-name validator detects this and points at the
`name` field as a fix.

### Time limits

Every task run has a time limit. A task's own `run_timeout` sets it. A task
that sets none takes the `[settings]` `run_timeout`. With neither, the limit is
`"auto"`. A group has no `run_timeout`, and neither does a service. No value
turns the limit off.

The key takes `"auto"` or a duration, in the forms under
[Duration parsing](#duration-parsing). Zero is rejected.

```toml
[settings]
run_timeout = "1h"

[[group]]
name = "backend"
patterns = ["**/*.rs"]

[[group.task]]
name = "test"
command = "cargo test"
run_timeout = "15m"

[[group.task]]
name = "soak"
command = "./scripts/soak.sh"
run_timeout = "100y"
```

To let a task run longer than the default, give it a `run_timeout` longer than
any run, such as `"100y"`.

A bare integer is milliseconds, as for every duration key. `run_timeout = 900`
stops each run after 900 milliseconds. The log line for the stop then reads
`900ms`.

#### `"auto"`

`"auto"` is an automatic behavior built into zaz. It does not name a value.
Today the behavior is a fixed limit of 4 hours. A later zaz may change it, and
a config on `"auto"` follows with no edit. A config that wants a fixed limit
sets a duration. A task can write `"auto"` to get this behavior even when
`[settings]` holds a duration.

A run on `"auto"` that passes 30 minutes gets one warning in the task's log:

```text
warning: running for 30m, and will be stopped in 3h 30m at its limit of 4h (process group 4242). Run time counts only while the machine is awake. To change the limit for this run, set run_timeout to a duration and run `zaz reload`.
```

With notifications on, the warning also sends a
[desktop notification](user-configuration.md#notifications). A duration in force
for the task silences the warning. A healthy task on `"auto"` that runs past 30
minutes warns on every run until a duration is in force for it.

#### When a run passes its limit

zaz sends SIGTERM to the task's process group. It sends SIGKILL two seconds
later to whatever remains. Once the task's shell has exited and its output is
closed, zaz kills what is left at once. If the task's own process moved to
another process group, zaz signals that process too.

The run is `Failed`, even if the command then exits `0`. The group fails as it
does for any failed task. A rerun queued behind the run then starts. The task's
log names the limit, in place of the line that says how the process ended:

```text
failed: stopped after passing its run_timeout of 15m
```

A process can survive SIGKILL. It may be stuck in the kernel, such as on a hung
network mount, or zaz may lack permission to signal it. One second after the
SIGKILL, zaz ends the run and leaves the process running. The rerun can then
overlap it. The task's log names the process:

```text
warning: process 4242 survived SIGKILL and is left running
```

A limit that came from `"auto"` reads
`failed: stopped after passing its run_timeout of 4h ("auto")`.

A [manual restart](#restarting-a-running-task) that reaches the run during the
stop is the exception. The run is still `Failed`, but the group waits for the
restart's rerun instead of failing.

A file change never cuts a run short. It queues one rerun, which starts when
the run ends or is stopped at its limit. A
[manual restart](#restarting-a-running-task) does stop a run. Run time counts
only while the machine is awake.

[`zaz run-tasks`](cli.md#zaz-run-tasks) applies the same limits.

#### Changing the limit of a run in flight

Nothing watches the config file, so saving it changes nothing.
[`zaz reload`](cli.md#zaz-reload) applies the new limit to a run in flight,
measured from that run's start. A run already past the limit is stopped as soon
as the reload applies the config. Removing a task's `run_timeout` puts its run
under the `[settings]` value. A run that a reload moves onto `"auto"` after 30
minutes is warned at once. No run is warned twice.

The reload does more than change the limit. A change to a task's `run_timeout`
rebuilds its group, so the group's services restart and its startup tasks
rerun. A change to the `[settings]` `run_timeout`, like any `[settings]`
change, rebuilds every group, with the same restarts and reruns.

Tightening a limit can stop a healthy run in flight. The run fails, and sends a
failure notification when those are on. A reload does not rerun an
`on_change_only` task, so such a run is stopped with no rerun. There are two
exceptions. A rerun that a save had already queued still starts. A group
rebuilt while [a file change to it was waiting](#lifecycle-hooks) runs that
change, `on_change_only` tasks included.

A [manual restart](#restarting-a-running-task) that reaches the run during its
stop reruns it, whether or not it is an `on_change_only` task.

A run whose task the reload removes or renames keeps the limit it started with.

#### Use `run_timeout`, not a `timeout` wrapper

Bound a task with `run_timeout`, not with GNU `timeout` in its command. A
`timeout` that the shell does not exec moves into a process group of its own.
That happens to one in a pipe. Under some shells, such as macOS `/bin/sh`, it
also happens to one after `&&` or `;`. zaz's stop then misses the command, at a
limit and at shutdown. The run is recorded as ended while the command keeps
going, and a rerun can start beside it.

### Restarting a running task

A manual restart stops each task run it covers, and reruns that task. A file
change stops nothing. It queues one rerun behind the run.

| Restart | Task runs it stops |
|---------|--------------------|
| `zaz restart-group <group>`, `zaz_restart_group`, or `r` on the group in the TUI's Full style | Every run in that group. |
| `zaz restart-group --all`, `zaz_restart_all`, or `R` | Every run. |
| `zaz restart-process`, `zaz_restart_process`, or `r` on the task in the TUI | That task's run. |

That includes a running `on_change_only` task. An idle one still does not run
on a restart of its group or of every group. The groups behind a restarted
group restart through [`depends_on`](#dependency-order), and no task run in
them is stopped. A restart of one service stops no task run. A group restart or
a restart of every group also stops a run whose task a reload removed, and
nothing reruns it.

zaz stops the run as it does [at its limit](#when-a-run-passes-its-limit). It
sends SIGTERM to the task's process group, and SIGKILL two seconds later to
whatever remains. The task's log reads `stopped for a restart`, in place of the
line that says how the process ended.

The stopped run leaves no result, even if the command then exits `0`, and it
sends no notification. Once the stopped run ends, and until the rerun starts,
the task reads `Pending`, with the stopped run's finish time and no exit code or
duration. The group does not settle on the stopped run. It settles when the rerun completes, and its
services start or restart after that. The rerun's `${zaz:files}` names the
files of the stopped run, and of any rerun that was queued behind it.

`zaz restart-group --all`, `zaz_restart_all`, and `R` stop every run at once.
A group with a `depends_on` then waits for its dependencies, and reruns its
stopped tasks when it is released. When the group is skipped instead, such a
task stays `Pending` until it runs again. A reload that keeps the task keeps
its rerun.

A run that zaz is already stopping for its limit keeps that result. It reads
`Failed` and sends its failure notification, and it gets no second signal. A
run that had just ended keeps its result too. In both cases the group does not
settle until the rerun completes.

## Services (`[[group.service]]`)

Services are long-running processes that zaz keeps alive and restarts on
relevant file changes. They also restart when a group that their group depends
on restarts. See [Dependency order](#dependency-order). A service can hold
either restart while it boots. See
[Holding a restart during a boot](#holding-a-restart-during-a-boot).

The TOML table `[[group.daemon]]` and the JSON `daemons` key are accepted as
deprecated aliases for backwards compatibility. New configs should use
`[[group.service]]`.

| Field | Type | Default | Notes |
|-------|------|---------|-------|
| `name` | string | derived | Same derivation rule as task `name`. Unique among the group's tasks and services. |
| `command` | string | required | Shell command to run; non-empty. |
| `cleanup_command` | string | unset | Runs in the background before every spawn, including the first. Clears state a prior run left behind. |
| `ready_check` | string | unset | Reports whether the service has finished starting. Zero exit means ready. Unset means spawning counts as ready. |
| `stop_command` | string | unset | Stops the service instead of signalling its process group, on restart and on shutdown alike. Conflicts with `signal`. |
| `kill_command` | string | unset | Force kills the service instead of sending SIGKILL once `stop_timeout` elapses. |
| `signal` | enum | `SIGTERM` | Signal sent on restart. See [`Signal`](#signal). |
| `stop_timeout` | duration | `10s` | How long to wait for an exit after the stop before force killing. Also bounds `stop_command` itself. |
| `kill_timeout` | duration | `10s` | How long `kill_command` gets to end the service before SIGKILL takes over. Requires `kill_command`. |
| `ready_poll_interval` | duration | `100ms` | How long to wait between `ready_check` runs. Requires `ready_check`; must be non-zero. |
| `ready_timeout` | duration | `30s` | How long `ready_check` may keep failing before the service is treated as failed to start. Requires `ready_check`. |
| `restart_hold` | string or duration | `"off"` | Holds back a restart while the service is still booting. Takes `"off"`, `"until_ready"`, or a duration. Any value but `"off"` requires `ready_check`. See [Holding a restart during a boot](#holding-a-restart-during-a-boot). |
| `no_pty` | bool | `false` | Disable PTY allocation. PTY is on by default so tools like `tailwind --watch` work. Without a PTY, the service's stdout and stderr are logged as separate streams. |
| `silence` | enum | `none` | Which output streams to hide from displays, for the service and its hooks. Hidden lines stay in the log store, and the API returns them. See [`Silence`](#silence). |
| `delay` | duration | unset | Wait this long after preceding tasks before starting. A start that follows another start in the same apply waits for that one to spawn first, so delays add up in start order. A new trigger replaces a pending start and restarts its delay. Alias: `delay_ms`. |
| `working_dir` | string | inherits | Overrides the group's `working_dir` for this service. A relative path resolves against the config directory. |
| `env` | table | empty | Per-service variables; merged on top of the group's `env`. |
| `env_file` | string | unset | `KEY=VALUE` file loaded into this service and its hooks. |
| `env_command` | string | unset | Command whose JSON output is loaded into this service and its hooks. Runs in the service's working directory. |
| `env_watch` | array of string | empty | Files whose changes re-run `env_command`. Requires `env_command`. |

```toml
[[group.service]]
name = "server"
command = "./bin/server"
signal = "SIGUSR2"
delay = "500ms"
no_pty = true
```

### Lifecycle hooks

zaz spawns every service in its own process group and stops it by
signalling that group. A service that leaves the group — one that calls
`setsid`, a wrapper script, a `docker run` whose container belongs to the
Docker daemon — never receives those signals. `cleanup_command`,
`stop_command`, and `kill_command` replace the parts of that lifecycle that
assume a well-behaved local child. A service that sets none of them behaves
exactly as it always has.

Hook commands expand exactly what `command` expands: the `[variables]`
table and the `${zaz:*}` built-ins. The file-context built-ins
(`${zaz:files}`, `${zaz:dirs}`, `${zaz:prefix}`) are rejected in a hook, the
same as in `command`.

`cleanup_command` runs immediately before every spawn, including the very
first start of a freshly started group. There is no "restart only" mode:
zaz keeps no memory across runs, so a crashed daemon's leftover state looks
exactly like a first start.

The hook runs in the background, so a slow one never holds the daemon. The
service spawns when the hook ends. The hook has no timeout. A hook that hangs
holds its service, and every service chained after it in the same apply, until
the hook ends. The service's own log says what a held start waits on, for
example `waiting to start: 'db' in group 'app' is running its cleanup
command`. A hung hook ends when its start is replaced. `zaz restart-group <group>`
replaces the starts of every service in the group, which kills the hung hook
and runs it again. If the hook is still hung, the chain waits behind it again.
`zaz restart-process`, the `zaz_restart_process` MCP tool, and `r` on the
selected process in the TUI restart one service. That kills only that service's hook and frees the
starts chained behind it. A stop, a reload that rebuilds the group, and a
daemon shutdown also kill the hook.

`stop_command` replaces the signal everywhere a service is stopped: on
restart, on daemon shutdown, and on config reload. That is why setting
`signal` beside it is rejected rather than silently ignored.

A shutdown or reload stops only the services this daemon has spawned. A
service that never started, such as one still waiting on its dependencies,
gets no `stop_command` and no signal. A service whose process already
exited still gets its `stop_command`, since what it launched may still run.

A stop then proceeds in a fixed order:

1. The stop runs: `stop_command` if set, otherwise the configured signal.
2. `stop_timeout` starts. Nothing further happens if the service exits
   inside it.
3. When the window closes, a `stop_command` process still running is killed
   first, so it cannot outlive the stop it was supposed to perform.
4. Then the force kill: `kill_command` if set, otherwise SIGKILL to the
   service's process group.
5. A `kill_command` starts `kill_timeout`. Nothing further happens if the
   service exits inside it. When that window closes, a `kill_command`
   process still running is killed, and SIGKILL goes to the service's
   process group.

A hook may end its service and keep running. It is still killed when the
window it started under closes: `stop_timeout` for a `stop_command`, and
`kill_timeout` for a `kill_command`. A restart does not wait for it, so the
service may already be running again by then. Only the hook is killed.

A daemon shutdown waits through those steps for every service, so it exits
only once each `kill_command` has finished or run out of time.

A config reload waits the same way for each service it stops, in a group it
removes or rebuilds. A rebuilt group's services start only after the old
ones are gone. So a reload can take as long as its slowest stop:
`stop_timeout`, plus `kill_timeout` where a `kill_command` does the force
kill. The daemon answers status and log requests meanwhile, and refuses a
restart as `daemon_busy`. Status shows the reload's progress as it goes. A
service being stopped reads as running until it exits. After that it shows no
pid and the time it finished.

The reload keeps checking the groups it leaves alone. An exit there is
recorded within a poll interval, and a crashed service restarts when its
backoff falls due. A group whose checks pass reaches `Ready` and starts the
groups waiting on it. A group that depends on one being stopped does not start
during the wait. A group that has not begun waits for the rebuilt group to be
`Ready`. A group that has begun a task or a delayed start finishes it after the
reload commits. A group that already started a service carries on, and a crash
there restarts as usual. A file change is acted on once the reload returns. It
may then wait for a restarting dependency.

The reply comes once the stops are done. It does not wait for a service's
`delay` or `cleanup_command`. A rebuilt group reads `Running`, and a service
that has not spawned yet reads `Pending`, until its start falls due. A restart
request is accepted meanwhile, and it replaces the pending start. A manual
restart of a service that crashed waits out its `delay` like any other start.
The same holds when the daemon first starts its services.

A save that arrives sooner than a `delay` after the last one keeps postponing
that start, because each new trigger restarts the delay.

A rebuilt group obeys `depends_on` like a group at startup. It waits until
every group it lists is `Ready`, and starts when the last of them is. It is
skipped when one of them has failed or been skipped, and so is every group
waiting behind it. A group the reload leaves alone keeps waiting through the
reload, and starts once its dependency is `Ready`, including a dependency the
reload rebuilt. A rebuilt group that was waiting does not restart the groups
behind it, whatever their status. A restart that one of them already waited for
stays in place through the reload, and goes out once the rebuilt group is
`Ready`.

One kind of rebuilt group does restart the groups behind it. It is a group that
a reload or an environment refresh rebuilt while a file change to it was
waiting. The change waited either for that refresh or for a restarting
dependency. A change that waited for the refresh counts only while it still
matches the group's `patterns`. When the group starts, it runs the change,
`on_change_only` tasks included. The groups behind it then restart, as the file
change asks. Each restarts once, after its dependencies are `Ready` again.

Every hook is best-effort and never blocks the lifecycle step it belongs
to. A nonzero exit is reported and the start or stop proceeds anyway.

A hook whose variables fail to expand is reported and does not run.
`cleanup_command` is skipped in that case and the service starts. A stop or
kill hook falls back to the signal instead, so a typo in a variable name
cannot leave a service with nothing asking it to go down.

Each hook run reports itself in the service's own log as a header naming the
expanded command, the hook's own output, and a footer with its duration and
exit code. `silence` marks the output but not the header and footer, so a
silenced hook's failure stays visible.

zaz observes only the local process it spawned. It knows whether that
process exited within `stop_timeout`; it cannot know whether a container or
a remote job behind it is actually gone. A `stop_command` carrying its own
internal timeout keeps that timeout, independent of `stop_timeout`, and
escalation is decided purely on the local process's exit timing.

Worked configurations for both cases:
[docker-service](examples/docker-service/README.md) and
[local-service-cleanup](examples/local-service-cleanup/README.md).

### Readiness checks

A service reads `Running` the instant it spawns. Spawned is not the same as
listening on a port, or done replaying a write-ahead log, or past a JVM
warmup. `ready_check` closes that gap. zaz runs it after the spawn and
treats the service as ready only once it exits zero. A service that sets no
check counts as ready the moment it starts, exactly as before.

A check expands what `command` expands: the `[variables]` table and the
`${zaz:*}` built-ins. The file-context built-ins (`${zaz:files}`,
`${zaz:dirs}`, `${zaz:prefix}`) are rejected, the same as in `command` and
in the lifecycle hooks. Expansion happens per probe rather than once per
window.

The first probe runs immediately. A service that is already up should not
have to sit through an interval before it can say so. After that,
`ready_poll_interval` is measured from the start of each probe rather than
from its end, which makes it a floor on the gap between starts. Probes never
overlap. A check slower than its own interval simply runs back to back.

`ready_timeout` bounds the whole window. A window always runs its check at
least once, so a timeout too short to contain a poll tick, zero included,
means run the check and give up rather than give up without running it.

The daemon can go a while without running checks. A check that fell due
inside the window and did not run then still runs once before the window
closes. So a service that became ready during the pause is not marked
`Failed`. A service that became ready only after its `ready_timeout`, but
before that late check, is treated as ready too.

A service reads `Starting` while its window is open. A zero exit promotes it to
`Running`. A window that closes without one marks it `Failed` and leaves the
process alone, unless a [held restart](#holding-a-restart-during-a-boot) is
waiting for it. Stopping the process would feed it straight back into the
restart path, which would spawn it, arm a fresh window, and reach the same
timeout again. A slow-booting service is also usually still worth inspecting.

A check whose variables do not expand, or whose shell will not spawn, fails
the service immediately rather than polling to the timeout. Neither gets
better inside the window.

A group holds at `Running` until every service in it that declares a
`ready_check` has answered. Only then does it become `Ready`. Groups listing
it in `depends_on` wait on that, which is the point of the feature: a
dependent starts, or restarts, once the thing it depends on can actually take
work. A check that runs out its window makes its group `Failed` and every group
waiting behind it `Skipped`, unless an owed restart holds that result back, as
described below. A crash respawn after the group reached `Ready` is covered
below. A running group that waits to restart behind a
failed group is not skipped, except under `zaz restart-group --all`. That
command marks it `Skipped` while its old services keep running, and its restart
stays waiting.

A timeout does not fail a group whose restart is on its way because of a
dependency. That restart is on its way once the dependency's services are
signalled, or once its tasks pass when it has no services. It is on its way
earlier when the group, or one of its processes, is restarted by name while a
dependency is restarting. The timeout is then held before any signal. The boot
that timed out is about to be replaced. The service still reads `Failed`, but the
group does not. A pass before the restart goes out starts no group behind it
either, and that holds for a group with no `ready_check` too. The restart's
respawn gets a window of its own, and a timeout there fails the group.

A service restart of the group's own that waits for a dependency holds a pass
and a timeout too, such as the one that follows a passed task run. The boot that
timed out is about to be replaced. The restart's respawn gets a window of its
own, and a timeout there fails the group.

When the dependency fails instead, the earlier result stands. A pass makes the
group `Ready`, and a timeout makes it `Failed`. A restart of the group's own
that was waiting still goes out. After a pass, a group behind it starts only
once that restart is up. After a timeout, a group waiting behind it is
`Skipped`.

A [held restart](#timeouts-while-a-restart-is-held) can hold a timeout too.

With no such restart on its way and none held, a timeout fails the group and
skips the groups waiting behind it, even while a dependency restarts. A task of
the group's own that is running or queued holds a pass. Outside the cases in
[Timeouts while a restart is held](#timeouts-while-a-restart-is-held), it does
not hold a timeout. A timeout during such a run has therefore already failed
the group when that run passes. The service restart that follows still goes
out, and its respawn gets a window of its own. A group that also waits for
another dependency is skipped once that one finishes, unless the failed group
has recovered by then.

Other things hold a group's first `Ready` too. A pending start does, including
a service that waits out its `delay` or runs its `cleanup_command`. So does a
service that a restart signalled and has not respawned. So does a [held
restart](#holding-a-restart-during-a-boot), and the task run that took its
place. A dependency's restart that waits behind a failed dependency does not,
as [Timeouts while a restart is held](#timeouts-while-a-restart-is-held)
describes. A service that crash-restarts before the group's first `Ready` holds
it only when it has a `ready_check`. One without a check counts as ready the
instant it spawns, so its backoff does not hold the group. A service that
cannot start, because its command does not expand or will not spawn, fails its
group.

A restart is gated too, for the groups behind the restarting group. They wait
until its checks pass again. A group with no tasks reads `Ready` all through
its own restart, and the groups behind it still wait. A service with a
`ready_check` that crashes before that pass holds them until a respawn passes.
A crash after the pass holds no one. Neither does a crash loop in a service
without a check.

A group that has reached `Ready` keeps it while a crashed service respawns and
checks again, the same way it stays `Ready` through a restart backoff. A timeout
on that respawn fails the group, and the groups waiting behind it are skipped.
Groups that already run keep running. Their restarts then wait for the failed
group, as [Dependency order](#dependency-order) describes.

A group that fails or is skipped is gated again on its next run. A service with
a `ready_check` that crashes in such a group can end the failure too. The group
is `Ready` once the respawn passes its check, unless its last task run failed.
It also stays failed or skipped while a restart still owes one of its tasks a
[rerun](#restarting-a-running-task). The same holds for a restart of that one
service, with or without a `ready_check`. The service still respawns, and the
group's next run starts the rerun.

The service's own log names the check once per window, then carries either
the pass or the give-up. The give-up line quotes the last failing probe's
exit code and output. Individual probes stream nothing. A thirty-second
window at the default interval runs three hundred of them, and streaming
each one would bury the service's own output. `silence` has nothing to
suppress here.

Worked configurations for both cases:
[http-service-readiness](examples/http-service-readiness/README.md) and
[docker-service-readiness](examples/docker-service-readiness/README.md).

### Holding a restart during a boot

A save during a slow boot stops the process before it is ever ready. The next
save does the same to its replacement. `restart_hold` lets the boot finish
first. zaz records that a restart is owed, and sends it when the hold ends.
Several saves during one boot lead to one more restart, not one each.

```toml
[[group.service]]
command = "./bin/server"
ready_check = "curl -sf localhost:8080/health"
ready_timeout = "60s"
restart_hold = "until_ready"
```

The field takes three forms.

| Value | Effect |
|-------|--------|
| `"off"` | Restart at once. This is the default. |
| `"until_ready"` | Hold until the readiness window closes, by a passed check or by `ready_timeout`. |
| A duration, such as `"5s"` | The same, but hold for at most this long. |

A hold covers a running service whose readiness window is open. A service that
was already told to stop still reads `Starting`, and starts no hold. A service
without a hold in the same group restarts at once.

A duration counts from the first restart that is held back. In a group with
tasks, that is when the tasks pass, not when the file changed. Later saves do
not extend it, and neither does a task run that takes the held restart's place.
Only the next spawn resets it. A save that finds the duration already over
restarts at once.

The service's log says `restart held until ready` when a hold begins. Under a
duration it says `restart held until ready, for at most 5s`. Log lines and
statuses give a duration in seconds, so `"1m30s"` reads `90s`.

#### What ends a hold

| What happens | The service's log |
|--------------|-------------------|
| The `ready_check` passes. The restart goes out. | `sending the held restart: the service is ready` |
| The window closes without a pass, by `ready_timeout` or because the check cannot run. The restart goes out. | `sending the held restart: the service did not become ready` |
| The duration passes. The restart goes out. | `sending the held restart: held for 5s` |
| You restart the service, or its group when it has no startup tasks or a dependency caused the held restart. Your restart replaces the held one. | `sending the held restart: the restart you asked for replaces it` |
| A task of the group starts, for any reason. Its run takes the held restart's place. | `a newer task run takes the held restart's place` |
| The process exits by itself. The respawn is the restart a save asked for, and no second one follows. | The exit line ends with `; the respawn is the held restart` |
| A reload or an environment refresh rebuilds the group, or zaz shuts down. | No line. |

A held restart does not go out while a dependency of the group is restarting.
It goes out once that dependency is `Ready`. A save's restart also goes out
when the dependency has failed, once the hold ends.

#### When a task run takes the restart's place

A held restart would run whatever the newer build has left on disk. So zaz drops
it when a task of the group starts, and lets that run ask again.

- A run that passes restarts the service as usual. The restart is held again if
  the service is still booting and any duration has not passed.
- A run that fails restarts nothing. The service keeps the code it has, and logs
  `the task run failed; the service keeps its older code`.

A restart that a dependency caused is different. A task run does not drop it.
It goes out once no task of the group runs and the hold has ended. After a
failed run the service logs
`the task run failed; the restart for 'db' still goes out`, naming the
dependency. The restart goes out once that dependency is `Ready`. A run for
such a restart may take the place of a save's restart. When it passes, the
save's restart is owed again, and a dependency that fails later does not drop
it. When the dependency has already stopped being ready as the run ends, the log
says `the task run restarts nothing yet; the held restart still goes out`.

An exit or a restart by name does not settle a dependency's restart while that
dependency is restarting or has failed. A process that exits with only a
dependency's restart owed respawns after the usual crash backoff.

#### Which restarts skip the hold

While a hold lasts, a boot is protected from every restart except one that you
ask for by name.

| Restart | CLI | MCP tool | TUI |
|---------|-----|----------|-----|
| One group | `zaz restart-group <group>` | `zaz_restart_group` | `r` on the group, in the Full style |
| Every group | `zaz restart-group --all` | `zaz_restart_all` | `R` |
| One service | `zaz restart-process <group> <service>` | `zaz_restart_process` | `r` on the service |

In a workspace, the CLI names the project as `<project>/<group>` or with
[`--project`](cli.md#workspace-projects).

A group restart runs the group's startup tasks first, with any
[rerun it owes](#restarting-a-running-task). The service restarts once they
pass, without a hold.

These are held: a restart from a file change, a restart that a dependency
caused, and the service restart that follows a restart of one task. Restarting a
group by name does not cut short the boot of a group behind it.

A rebuild is not a restart, and nothing holds it. A `zaz reload` of a changed
config can rebuild the group during a boot. So can a change to a
[watched environment source](#watching-sources). Either one ends the boot.

#### Timeouts while a restart is held

A timeout does not fail the group while a restart is owed. The boot that timed
out is about to be replaced. The service reads `Failed` until the old process
exits, then `Backoff` until it respawns. No waiting group is skipped. A task
run that took a held restart's place keeps the same boot from failing the group
while the run is in progress.

An exit or a direct restart of the service can respawn it during that run. A
timeout of that respawn does not fail the group either. The run's pass restarts
the service again, and the run's failure fails the group.

Any other respawn gets a window of its own, and a timeout there fails the group
when no further restart is owed.

One owed restart is the exception. A dependency's restart that waits behind a
failed dependency holds nothing. When it is the only one owed, a timeout fails
the group, and a pass makes it `Ready`.

In a group with tasks, a save owes no restart until the tasks pass. A timeout
while that first run is still going fails the group, as it does without a hold.

#### What a hold costs

- A save that fixes a hung boot waits for the hold to end. Under `"until_ready"`
  that can be the whole `ready_timeout`, 30 seconds by default. A duration caps
  the wait, and a restart of the service by name skips it.
- A `ready_timeout` shorter than the boot still cuts the boot when a restart is
  owed. The window closes, the restart goes out, and the boot ends there. Set
  `ready_timeout` above the longest boot.
- The hold does not keep a service up through a burst of saves. A service that
  is saved at least once per boot is still never usefully up.
- The hold does not bring the newest code sooner. It brings it later. Take a
  20-second boot. A save at 0 seconds starts it, and a second save lands at 3
  seconds. Without a hold, the second save stops the boot, and the new code is
  ready at about 23 seconds. With `"until_ready"`, the old code is ready at
  about 20 seconds, and the new code at about 40.
- A long task run can delay an owed restart. The service keeps its older code
  for that time, and the groups behind it keep waiting. A restart of the service
  by name gets it moving, but those groups still wait for the run.
- A good build can miss the service. When a later run takes the held restart's
  place and fails, the service is not restarted for the earlier build. Any task
  of the group counts, a linter included. A restart of the service by name runs
  what is on disk.
- A save to a group behind the held service waits, tasks included. A group that
  is owed a restart counts as restarting, as in [Dependency
  order](#dependency-order). A dependency's restart that waits behind a failed
  dependency does not make its group count.

## Environment loading

Three sources can add to a process's environment, beyond the inline `env` table. All three are optional, and each
exists at `[settings]`, group, task, and service level.

- `env_file` names a `KEY=VALUE` file that zaz parses itself.
- `env_command` names a shell command that prints a JSON object of variables. `direnv export json` is the typical
  one. It replaces wrapping every `command` in `direnv exec . <command>`.
- `env_watch` lists files whose changes re-run an `env_command`.

Leave all of them unset and a process gets exactly the environment it always did: the daemon's inherited
environment, plus the inline `env` tables. Two other changes apply even to a config that sets none of the new fields.
See [Relative `working_dir`](#relative-working_dir) and [Schema validation policy](#schema-validation-policy).

The hook commands run in their service's environment. Those are `ready_check`, `stop_command`, `kill_command`, and
`cleanup_command`. They need no field of their own.

`zaz show-env` and the `zaz_env` MCP tool show which variable names the running config loaded and from which source.
They never show values. See [cli.md](cli.md#zaz-show-env) and [mcp.md](mcp.md). During a reload or a start, they show
the environment as the apply began, since the new one takes effect once it commits.

### When sources load

zaz reads every `env_file` and runs every `env_command` when it loads or reloads the config. The values become part
of the state that a reload compares, so an edit to a file plus `zaz reload` rebuilds the groups it changes.
Sources are not read again at each spawn.

A load that runs a slow `env_command` takes a while. The daemon reports `Starting` until the load finishes, and
`zaz start` waits for it. A failed first load ends differently by launcher.

- `zaz start` prints the coded error, shuts the daemon down, and exits non-zero. Fix the cause and run `zaz start`
  again.
- TUI autostart, MCP autostart, and a workspace supervisor's member attach leave the daemon up. `zaz status` and the
  TUI show the failure as a `load_error`. Fix the cause, then run `zaz reload`.

A failed reload leaves the running config in place.

`zaz check` never runs an `env_command`. It parses each `env_file` that exists, with the same parser and error codes
as load. It lists what it did not evaluate in the `--json` field `not_evaluated`. In text mode it prints one
`note: not evaluated, ...` line on stderr for each kind that has entries, up to three lines:

- `missing`: an `env_file` that does not exist.
- `not_read`: a file that is not a regular file, such as a named pipe. Check never opens one.
- `not_run`: an `env_command`.

None of these affects `valid` or the exit code.

A mistyped committed `env_file`, such as `config/dev.evn`, looks the same to check as a gitignored `.env` that a fresh
clone lacks. Both pass `zaz check` as missing. The mistyped one fails at `zaz start`. Read the `missing` list in CI
output when a path should exist.

### Precedence

A process's environment is built in order. Each source applies its sets and unsets in sequence, and a later source
wins.

1. The starting environment. This is the base environment when any level in the process's chain sets `env_command`.
   Otherwise it is the daemon's inherited environment.
2. The `[settings]` level: `env_file`, then `env_command`.
3. The group level: `env_file`, then `env_command`, then the inline `env` table.
4. The task or service level: `env_file`, then `env_command`, then the inline `env` table.

The more specific level wins, as inline `env` always did. Within one level the file goes before the command, so a
command's `null` can unset a variable that the file set. A `null` removes the variable at that point. A later source
may set it again.

Each `env_command` runs in exactly the environment its output is applied to: the starting environment plus every
source above it, including the `env_file` at its own level. This is what makes direnv's output exact, since direnv
prints a difference from the environment it ran in. A lower command sees what an upper level loaded.

An inline `env` above a level's `env_command` is input to that command. The command can override it, because direnv
reverts or reloads any variable it manages. Put a hand-written override at or below the command's level.

Hooks and the process itself get the complete result. A variable that the daemon inherited and the base environment
lacks reaches neither.

### Base environment

A process whose chain sets `env_command` starts from a fixed base instead of the daemon's inherited environment. The
base gives the same result whichever shell started the daemon. Without it, `direnv export json` run from a daemon
launched in a direnv shell prints nothing, because that shell already had the variables.

The base keeps these variables from the daemon's environment:

- `HOME`, `PATH`, `USER`, `LOGNAME`, `SHELL`, `TERM`, `LANG`, `TMPDIR`, and `TZ`.
- `LC_*` and `XDG_*`. direnv finds its allow list under `XDG_DATA_HOME`.
- `SSH_AUTH_SOCK`, `DISPLAY`, `WAYLAND_DISPLAY`, `DBUS_SESSION_BUS_ADDRESS`, and `CI`.
- `HTTP_PROXY`, `HTTPS_PROXY`, `NO_PROXY`, and `ALL_PROXY`, and their lowercase forms.
- `SSL_CERT_FILE` and `SSL_CERT_DIR`.

Every other inherited variable is dropped at a level that uses `env_command`. That includes `KUBECONFIG` and
`AWS_PROFILE` from the shell that launched the daemon. zaz logs the dropped names at info level, once per load and
per level. It never logs values. `zaz show-env` lists them too.

`env_passthrough` in `[settings]` adds names to the base. An entry is a variable name or a `PREFIX_*` pattern.

```toml
[settings]
env_passthrough = ["KUBECONFIG", "OP_SESSION_*", "DIRENV_CONFIG"]
```

An entry only adds. It never removes a fixed name, so `env_passthrough = ["OP_*"]` cannot drop `PATH`. A bare `*` is
rejected with `invalid_env_passthrough`, since a pattern needs a prefix. Use it for agent or secret-manager state that
an `env_command` needs, such as `OP_SESSION_*`, or tool settings such as `MISE_DATA_DIR`.

The `DIRENV_*` bookkeeping variables direnv exports reach processes unchanged.

A daemon that an MCP client launched may not have `direnv` on its `PATH`. The base takes `PATH` from the daemon. The
command then fails with exit 127 and says so in its error. Start the daemon from a shell that has the tool, with
`zaz start`.

A daemon launched from a direnv shell carries that shell's `PATH` additions, and `.envrc` prepends them again.
The duplicate entries are harmless. Start the daemon from a plain shell when a stale entry matters.

### Working directories

Each path has one rule, and the rules differ on purpose.

| Source | Resolves against |
|--------|------------------|
| `env_file` at any level | The config directory. |
| `env_command` | The level's effective working directory. |
| `env_watch` | The `env_command`'s working directory. |

The effective working directory of `env_command` is the config directory for `[settings]`. For a group it is the
group's `working_dir`, or the config directory when that is unset. For a task or service it is its own `working_dir`,
or its group's.

`env_file` and `env_command` at one level can therefore read different directories. A group with
`working_dir = "services/api"` and `env_file = ".env"` reads `.env` in the config directory. Its `env_command` runs in
`services/api`. Write `env_file = "services/api/.env"` to read the service's own file.

direnv, mise, and Nix find their configuration from the directory they run in. Per-directory `.envrc` files in a
monorepo therefore work with no extra config. A command that needs another directory can say so itself, as in
`cd services/api && direnv export json` or `mise env --json -C services/api`.

`env_watch = [".envrc"]` in a group with `working_dir = "services/api"` watches `services/api/.envrc`. A path may leave
the config directory, as in `"../flake.nix"`.

zaz logs each resolved `env_file` and `env_watch` path at info level, and warns about a listed path that does not
exist, so a typo shows up.

When several levels use the same command text in the same directory, they share one evaluation. It runs once per load.
The commands run one at a time, ordered by level and then by config order. Worst-case load time is the sum of every
distinct command, one timeout each.

#### Relative `working_dir`

A relative `working_dir` on a group, task, or service resolves against the config directory. It used to resolve against
the directory the daemon started in. A config that relied on that now points somewhere else. Use `zaz check`, which
prints the absolute config path, to confirm which directory applies.

A task or service whose `working_dir` does not exist fails to start. zaz checks the directory when the process starts,
so an earlier group's task may create it.

An `env_command` is the exception. It runs while the config loads, in its level's working directory. A missing directory
there fails the load, before any task can create it.

### `env_file` format

An `env_file` uses a portable subset of the dotenv format. dotenv has no specification, and its implementations
disagree on quoting, escapes, and expansion. zaz accepts only lines that mean the same thing in Docker Compose,
dotenvy, and python-dotenv. Every point where they disagree is a parse error that names the line and says how to fix
it. An error names the line and never quotes it.

- A line is blank, a full-line `#` comment, or `KEY=VALUE` with an optional `export` prefix and a space after it.
- Leading whitespace is allowed. Trailing whitespace is stripped. A trailing `\r` is stripped, so CRLF files load.
- A key matches `[A-Za-z_][A-Za-z0-9_]*`. Whitespace around `=`, a bare `KEY`, and a duplicate key are errors.
  `KEY=` sets an empty string.
- An unquoted value may not contain whitespace, `#`, quotes, `$`, or `\`. A comment after a value is an error.
  Move it to its own line.
- A single-quoted value is literal and stays on one line. It is how to write a `$`, as in `HASH='$2b$12$abc'`. A `\`
  inside single quotes is an error.
- A double-quoted value may span lines, which accepts PEM keys. Its only escapes are `\n`, `\"`, and `\\`. Any other
  escape is an error. A `$` inside double quotes is an error. Single-quote the value instead.
- The file must be UTF-8 with no NUL bytes. It may not exceed 1 MiB.
- A UTF-8 byte order mark is an error. zaz does not strip it, because the dialects disagree about it.

There is no expansion. A `.env` written for Compose with `DATABASE_URL=postgres://${DB_USER}@localhost` fails to
parse. It does not load the literal text. `${...}` inside an `env_file` is not a zaz variable.

A missing `env_file` fails load. A fresh clone without a gitignored `.env` fails until the file exists. For an optional
file, use an `env_command` such as `direnv export json` with `dotenv_if_exists .env.local` in the `.envrc`.

The daemon reads a named pipe, so a secret manager's mounted env file works. Each read has a fixed 120 second deadline.
`zaz check` does not open a pipe.

### `env_command` output

The command runs under `settings.shell` when set, else `/bin/sh`. It never reads the daemon's `$SHELL`, so the result
does not depend on which program launched the daemon. A `.zshenv` that prints to stdout would break a zsh shell
setting. The `command` and hook fields keep their own shell rule.

The command's stdout must be empty, whitespace only, or one JSON object whose values are strings or `null`.

- Empty output means no changes. direnv prints it when nothing differs.
- A string sets the variable.
- `null` unsets it.
- Anything else fails load: a non-object, a number or nested value, text that is not JSON, a duplicate key, an empty
  key, a key containing `=` or NUL, a value containing NUL, and invalid UTF-8.

zaz parses the output only after the command exits 0 and both pipes reach end of file. A timed-out or killed run is
never parsed. The error names the kind of failure and the key, and gives a position. It never echoes stdout, since
a command such as `sops -d .env` prints secrets.

`direnv export json`, `mise env --json`, and `dotenvx get --format json` all fit. `nix print-dev-env --json` does not,
because it nests each variable under a type. Reach a Nix dev shell through direnv's `use flake` instead.

The command runs in its own process group with stdin closed. A command that prompts, such as `op signin`, fails at
once. On timeout, on `Shutdown`, and when a background helper holds the output pipe past the deadline, zaz sends
SIGTERM to the group, waits two seconds, then sends SIGKILL. The default deadline is 120 seconds, sized for a cold
Nix evaluation. Set `env_command_timeout` in `[settings]` to change it. A cold evaluation that exceeds the default
needs a larger value. A command that leaves a background process holding stdout fails with `env_command_held_pipe`.
Redirect such helpers to `/dev/null`.

A non-zero exit fails load. The error carries the command's stderr. Stderr is shown verbatim, except that escape
sequences are stripped and the text is capped at 4096 bytes. A wrapper that echoes a token, or a shell with `set -x`,
would put it in the error. That error reaches CLI users and MCP clients. Keep secrets out of a command's stderr.
Stderr from a command that exits 0 is logged at a quiet level and is not an error.

For direnv, stderr is how a blocked `.envrc` is reported. The error carries direnv's own message, which names
`direnv allow`.

### Watching sources

zaz watches every `env_file` and every path in `env_watch`. A change re-evaluates the affected sources and everything
below them, then rebuilds only the groups whose environment changed. It does not re-read `zaz.toml`. Run `zaz reload`
for that. A group whose `patterns` also matched the same save runs once, after the new environment is applied. Until
then it counts as restarting, so the groups behind it wait too. A rebuilt group waits on its `depends_on` groups the
way it does after a reload.

A file system that ignores letter case or Unicode form, as macOS does by default, finds an `env_file` or `env_watch`
path under another spelling of the file's name. zaz watches that file too, and warns in the daemon log and in
`zaz check` that the same config does not find it on Linux.

```toml
[settings]
env_command = "direnv export json"
env_watch = [".envrc", "flake.nix", "flake.lock"]
```

A watched file and its directory may be missing at load. zaz finds the file when it appears. It also finds a directory
that was deleted, moved, or replaced, within about a second. That includes a link in the path, such as `current` in
`current/app.env`, that is pointed at another directory. The system can take longer to set up the watch of such a
directory. [`zaz status`](cli.md#zaz-status) says so then, and a save made meanwhile is noticed once the watch is set
up.

With `env_watch` unset, a command re-runs only on `zaz reload`. `env_watch` takes literal files and no globs, so a
directory that the command writes, such as nix-direnv's `.direnv/`, is never watched by accident. Listing it at a level
with no `env_command` is `env_watch_without_command`.

Before each evaluation zaz hashes the content of the watched files. A save that changed nothing, a `git checkout`
that rewrote the same bytes, or a bare `touch` leaves the environment alone and runs no command. The comparison after
an evaluation still covers every variable.

When a watched refresh fails, the running environment stays in place. The failure shows as `env_refresh_error` in
`zaz status`, the TUI, and `zaz show-env`, until a refresh succeeds. A save of code files in the same batch still runs
against the running environment.

### Things to know

- **`direnv allow` is not watched.** direnv blocks an `.envrc` after every edit. The watched refresh then fails with
  direnv's "is blocked" message. `direnv allow` writes a file named by a hash, which no `env_watch` entry can list.
  Run `zaz reload` after `direnv allow`.
- **Use `zaz reload`, not `direnv reload`.** `direnv reload` with unchanged content does not refresh zaz. `zaz reload`
  does, and it also applies pending `zaz.toml` edits.
- **A no-op content edit still restarts.** A comment added to `flake.nix` changes the file, so the command re-runs.
  direnv's `DIRENV_DIFF` and `DIRENV_WATCHES` can change with it, which restarts the groups below that level. An
  `.envrc` comment edit restarts them only after `direnv allow` and a reload.
- **Do not list a file the command rewrites.** A file that the command writes on every run is only safe when it
  writes identical bytes. A one-time write, such as nix updating `flake.lock`, costs one extra run and possibly one
  extra restart.
- **A shared `.direnv/` can be raced.** Each workspace member runs its own daemon, and each daemon evaluates on its
  own. Two members that share an `.envrc` can write the same `.direnv/` cache at once. So can your shell and zaz.
  zaz serializes only the evaluations inside one daemon.
- **A missing `.envrc` reads as an empty environment.** `direnv export json` in a directory with no `.envrc` exits 0
  with no output. A typo in `working_dir` therefore loads nothing. `zaz show-env` lists the source with `produced no
  keys`. That is the signal to look for.
- **An MCP reload can outlast the host's tool timeout.** `zaz_reload_config` waits for the evaluation. A cold Nix run
  can exceed a host's limit, so the agent sees a failed call for a reload that went through. `zaz_status` and `zaz_env`
  show the outcome.
- **An older zaz does not load the fields.** v2026.7.1 rejects them, except on a group in a TOML config, where it
  drops them without a word. See [Schema validation policy](#schema-validation-policy) for the minimum version.

### Error codes

Codes appear in `zaz check --json`, in a `load_error`, and in reload results.

| Code | Meaning |
|------|---------|
| `unknown_key` | A key that no config table defines. |
| `env_command_timeout_without_command` | `env_command_timeout` is set and no `env_command` exists. |
| `env_watch_without_command` | `env_watch` at a level with no `env_command`. |
| `env_command_file_builtin` | `${zaz:files}`, `${zaz:dirs}`, or `${zaz:prefix}` in an `env_command`. |
| `env_command_undefined_variable` | An `env_command` uses a name that `[variables]` lacks. |
| `undefined_variable` | A task or service command field uses a name that `[variables]` lacks. |
| `env_command_malformed_variable` | An `env_command` has a `${` with no closing brace. |
| `invalid_env_passthrough` | An `env_passthrough` entry is not a name or a `PREFIX_*` pattern. |
| `env_file_missing` | The file does not exist. |
| `env_file_permission_denied` | The file exists and the daemon cannot read it. |
| `env_file_is_directory` | The path names a directory. |
| `env_file_io` | Any other read failure. |
| `env_file_read_timeout` | A read outlasted the 120 second deadline, as with a named pipe that has no writer. |
| `env_file_too_large` | The file exceeds 1 MiB. |
| `env_file_byte_order_mark` | The file starts with a UTF-8 byte order mark. |
| `env_file_invalid_utf8` | The file is not UTF-8. |
| `env_file_nul_byte` | The file holds a NUL byte. |
| `env_file_missing_equals` | An entry has no `=`. |
| `env_file_invalid_key` | A key is not `[A-Za-z_][A-Za-z0-9_]*`. |
| `env_file_space_around_equals` | Whitespace around `=`. |
| `env_file_duplicate_key` | A key appears twice. The error names both lines. |
| `env_file_inline_comment` | A comment follows a value. |
| `env_file_unquoted_whitespace` | Whitespace in an unquoted value. |
| `env_file_unquoted_quote` | A quote character in an unquoted value. |
| `env_file_dollar_sign` | A `$` outside single quotes. |
| `env_file_backslash` | A backslash in an unquoted value. |
| `env_file_backslash_in_single_quotes` | A backslash in a single-quoted value. |
| `env_file_bad_escape` | An escape other than `\n`, `\"`, `\\` in a double-quoted value. |
| `env_file_trailing_content` | Content after a closing quote. |
| `env_file_unterminated_quote` | A quote that never closes. The error names the line where it opened. |
| `env_command_failed` | The command exited non-zero. The error carries its stderr. |
| `env_command_timeout` | The command outlasted `env_command_timeout`. |
| `env_command_held_pipe` | The command exited and a background process still held its output. |
| `env_command_stdout_too_large` | Stdout exceeded 1 MiB. |
| `env_command_stderr_too_large` | Stderr exceeded 1 MiB. |
| `env_command_malformed_output` | Stdout is not one flat JSON object. |
| `env_command_spawn_failed` | The shell could not start, such as a missing working directory. |
| `evaluation_cancelled` | `Shutdown` or Ctrl+C ended the evaluation. |
| `evaluation_panicked` | The evaluation thread panicked. |
| `evaluation_unavailable` | The evaluation thread could not start. |
| `parse_error` | `zaz.toml` could not be read or parsed. |
| `config_not_found` | The config file does not exist. |

While the daemon is `Starting`, a restart request answers `daemon_starting`. After a failed first load it answers
`first_load_failed`. While a reload waits for the services it stops, or for the file watches it needs, it answers
`daemon_busy`. A pending start does not make the daemon busy.

## Enums

### `Silence`

Controls which output streams a process hides from displays. A silenced line is
still kept in the log store with a `silenced` mark, and the API returns it. The
TUI and a foreground daemon's console leave it out. So does `zaz run-tasks`, unless
the task fails. See [Silenced lines](cli.md#silenced-lines) for how API readers
see the mark.

| Value | Effect |
|-------|--------|
| `none` | Nothing is silenced (default). |
| `stdout` | Silence stdout. |
| `stderr` | Silence stderr. |
| `all` | Silence both streams. |

`silence` covers a task's own output, a service's own output, and the output
of a service's hooks. A service that set `silence` only to quiet its hooks now
hides its own output too.

A service that runs under a PTY logs one combined stream, so only `all`
silences its output. Set `no_pty = true` to silence one stream. The header and
footer of a hook, and every line the daemon writes itself, are never silenced.

A reload that changes only `silence` applies to a running service's later
lines. A running task keeps the value it started with.

A task under `zaz run-tasks` that fails prints its silenced lines after it exits,
under a header naming the task and its group. The lines are the newest ones that
fit under [`hot_memory_limit`](user-configuration.md#log_storage), and the
header says how many older lines were dropped. A task that passes, or one stopped
because `zaz run-tasks` received a signal, prints none of its silenced lines.

With `backend = "sqlite"`, the silenced lines of a passing `zaz run-tasks` run stay
in the log store. Read them with a paginated read, one that sets `offset`,
`limit`, or `search`, from a daemon on the same config. With the default
`memory` backend they are gone when `zaz run-tasks` exits.

### `Signal`

Signal names are serialized in uppercase. The default for service restart
is `SIGTERM`.

| Value | Notes |
|-------|-------|
| `SIGTERM` | Polite termination request (default). |
| `SIGINT` | Equivalent to a Ctrl-C interrupt. |
| `SIGHUP` | Common "reload your config" convention. |
| `SIGKILL` | Cannot be caught; use sparingly. |
| `SIGQUIT` | Termination with a core dump on most systems. |
| `SIGUSR1` | User-defined; meaning is up to the program. |
| `SIGUSR2` | User-defined; meaning is up to the program. |

### `log_format`

| Value | Effect |
|-------|--------|
| `pretty` | Human-readable structured logs (default). |
| `plain` | Plain-text log lines without structured fields. |
| `json` | Newline-delimited JSON; one event per line. |

The format covers the console of `zaz run-daemon` and `zaz run-tasks`, and their
`--log-file`. It also covers the `--log-file` of the TUI and of `zaz start`.
Every other command logs as `pretty`.

zaz reads the format once, when a process starts. Restart the daemon to change
it. A reload does not. A config that cannot be parsed logs as `pretty`.

Under `json`, process output is JSON too. Each line has these keys, and leaves
out any that do not apply:

| Key | Value |
|-----|-------|
| `timestamp` | RFC 3339 time in UTC. |
| `pid` | The zaz process that wrote the line. |
| `source` | `zaz` for zaz's own lines, `process` for the output of a task or service. |
| `level` | `ERROR`, `WARN`, `INFO`, or `DEBUG`. Only on events zaz logs. |
| `target` | The zaz module that logged the event. |
| `group`, `process` | Whose output the line is, or which process it is about. |
| `stream` | `stdout`, `stderr`, or `combined` for a PTY. Only on process output. |
| `continued` | `true` for the rest of a line longer than 64 KiB, which is split. See [Long lines](cli.md#long-lines). |
| `message` | The text of the line. |
| `fields` | The structured fields of an event. |

```json
{"timestamp":"2026-12-27T23:35:21.237Z","pid":4242,"source":"process","group":"api","process":"server","stream":"stdout","message":"listening on :8080"}
```

Two outputs can still hold other text. An error that ends a command prints to
stderr as `Error: ...`. Every project's background daemon appends to one
`daemon-output.log`, so that file mixes the formats of those projects.

A [workspace supervisor](mcp.md#workspace-supervisor) has no config of its own.
It uses the format that all its members share, and `pretty` when they differ.

## Duration parsing

Duration-typed fields (`debounce`, `delay`, `stop_timeout`, `kill_timeout`,
`ready_poll_interval`, `ready_timeout`, `env_command_timeout`) accept three input forms:

- A human-readable string parsed by [`humantime`](https://docs.rs/humantime):
  `"500ms"`, `"2s"`, `"1m30s"`, `"1s 500ms"`.
- A non-negative integer, interpreted as milliseconds. Negative integers
  are rejected.
- The legacy `*_ms` alias key (`debounce_ms`, `delay_ms`), which only
  accepts integer milliseconds. The aliases exist for backwards
  compatibility; new configs should prefer the human-readable form.

`restart_hold` accepts the first two forms, beside `"off"` and `"until_ready"`.
It has no `*_ms` alias. `run_timeout` accepts the first two forms, beside
`"auto"`. It has no `*_ms` alias either.

```toml
[settings]
debounce = "200ms"   # preferred
# debounce_ms = 200  # equivalent legacy form
```

## Validation rules

All validation runs at load time and collects every error it finds before
returning. Each error carries a code (used by `zaz check --json`) and a
human message.

| Rule | Error format |
|------|--------------|
| Empty group name | `group[{i}]: name cannot be empty` |
| Duplicate group name | `group[{j}]: duplicate name '{name}' (first defined at group[{i}])` |
| Group has no patterns and no commands | `group '{name}': has no patterns and no commands` |
| Unknown dependency | `group '{g}': depends_on references unknown group '{d}'` |
| Self-dependency | `group '{name}': cannot depend on itself` |
| Dependency cycle | `dependency cycle detected: a -> b -> c -> a` |
| Invalid glob in `patterns` | `group '{name}': invalid pattern '{p}': {err}` |
| Invalid glob in `ignore` | `group '{name}': invalid ignore pattern '{p}': {err}` |
| Empty task command | `group '{g}': task '{n}' has empty command` |
| Duplicate task name | `group '{g}': duplicate task name '{n}'` |
| Empty service command field | `group '{g}': service '{n}' has empty {field}` |
| Duplicate service name | `group '{g}': duplicate service name '{n}'` |
| Task and service share a name | `group '{g}': a task and a service share the name '{n}'` |
| File-context built-in in a service command field | `group '{g}': service '{n}' {field} references ${b}, ...` |
| Undefined variable in a task or service command field | `group '{g}': {task or service} '{n}' {field} references ${name}, which [variables] does not define` |
| Conflicting stop mechanism | `group '{g}': service '{n}' sets both signal and stop_command` |
| Kill timeout without a kill command | `group '{g}': service '{n}' sets kill_timeout without a kill_command` |
| Readiness tuning without a check | `group '{g}': service '{n}' sets {field} without a ready_check` |
| Zero readiness poll interval | `group '{g}': service '{n}' has a zero ready_poll_interval` |
| Zero restart hold | `group '{g}': service '{n}' has a zero restart_hold` |
| Invalid restart hold | `group '{g}': service '{n}' has an invalid restart_hold '{value}'` |
| Zero run timeout | `{owner} has a zero run_timeout` |
| Invalid run timeout | `{owner} has an invalid run_timeout '{value}'` |
| `env_command_timeout` with no `env_command` | `settings: env_command_timeout is set but no env_command exists to time` |
| `env_watch` with no `env_command` at the same level | `{level}: env_watch is set but the same level has no env_command to re-run` |
| File-context built-in in an `env_command` | `{field} references ${b}, which is only populated for file-change triggers ...` |
| Undefined variable in an `env_command` | `{field} references ${name}, which [variables] does not define` |
| Unclosed `${` in an `env_command` | `{field} has a '${' with no closing '}'` |
| Bad `env_passthrough` entry | `settings: env_passthrough entry '{entry}': {problem}` |
| Unknown key | `unknown key '{key}' in {table}` |

Service errors report `{field}` as the name of the offending field, so a
service carrying more than one command string points at the right one.

`stop_command` replaces the restart signal outright, so a service setting both
it and `signal` is rejected rather than having its signal silently ignored.

`kill_timeout` only ever applies to a `kill_command`, so one set alone is
rejected rather than accepted and ignored.

`ready_poll_interval`, `ready_timeout`, and `restart_hold` only ever apply to a
`ready_check`, so one set alone is rejected rather than accepted and ignored. An
explicit `restart_hold = "off"` is allowed alone. A zero `ready_poll_interval`
is rejected separately, because it would run the check back to back with no
pause. A zero `ready_timeout` is allowed: it means one check, then give up.

A zero `run_timeout` is rejected, because it would stop every run at once. An
invalid one is anything but `"auto"` or a duration. In both errors, `{owner}`
is `settings` or `group '{g}': task '{n}'`, and a hint says what to write.

Unknown-dependency errors include a "did you mean '{x}'?" hint when a
group name within Levenshtein distance 2 exists, otherwise an
`available groups are: ...` hint listing up to four candidates.
Duplicate-task and duplicate-service errors append
`(use explicit 'name' field to disambiguate)` when the duplicate came
from name derivation rather than an explicit `name = "..."`.
The shared-name error appends the same hint when either name was
derived, and `(rename the task or the service)` otherwise.

## Log storage

Log storage is configured per operator, not per project. The daemon's
API-visible log stream — what `zaz_logs` and the TUI read back — is
bounded by an in-memory hot buffer in every mode and can optionally be
persisted to a SQLite database under `$XDG_STATE_HOME/zaz/logs/`. Backend
selection and retention limits live in the user config: see
[user-configuration.md#log_storage](user-configuration.md#log_storage)
for the backend selector, hot-buffer bounds, the SQLite retention
fields, and the persistence contract (database location, group rename
semantics, degraded-mode behavior, and the distinction from the
daemon's debug log files).
