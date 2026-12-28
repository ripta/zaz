# Go dev server

Watch a Go service, format and test on every change, build a binary, and run
it as a service. Tasks inside a group run in parallel before the service
starts; if any task fails the service is not (re)started.

## Features used

- Parallel tasks followed by a long-running service in the same group.
- Glob `ignore` for test files and the build output directory.
- `go test ./...` to test the packages that import a changed one too. Go caches
  the results of packages a change does not affect.
- `on_change_only = true` on `test` so it skips the initial startup pass.
- `signal = "SIGTERM"` for graceful service shutdown on restart. PTY is on
  by default, which keeps colored output and any TTY-only behavior intact.

## Try it

```sh
zaz check                     # validate the config without running anything
zaz                           # default mode: TUI with the watcher attached
zaz daemon                    # foreground daemon, no TUI
zaz task                      # run the tasks once and exit
```

## See also

- [../../configuration.md](../../configuration.md) — full project config
  reference.
- [../../cli.md](../../cli.md) — every subcommand and flag.
