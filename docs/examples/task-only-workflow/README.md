# Task-only workflow

A lint-and-test loop with no services. Useful as a local pre-commit check
or as the body of a CI job invoked through `zaz check` and `zaz run-tasks`.

`silence = "stdout"` hides stdout from the TUI and the console. The lines stay
in the log store, and the daemon's API returns them. Under `zaz run-tasks`, a task
that fails prints its silenced lines after it exits, so a CI log shows why it
failed. A passing task's are kept only with `backend = "sqlite"` in the user
config. To read them, start a daemon on the same config and make a paginated
read, such as `zaz_logs` with a `limit`.

## Features used

- A group with `tasks` and no `services`.
- Per-task `silence` to hide noisy output and still keep it in the log
  store.
- Tasks declared as TOML array-of-tables, which run in parallel.

## Try it

```sh
zaz check                     # validate config
zaz run-tasks                 # run every task once
zaz                           # watch mode: re-run the tasks on every change
```

## See also

- [../../configuration.md](../../configuration.md) — task fields and the
  `silence` enum.
- [../../cli.md](../../cli.md) — `zaz check`, `zaz run-tasks`, exit codes.
