# Headless / PTY-less environment

For containers, systemd units, and CI runners that lack a TTY. The service
runs without PTY allocation, the migration task gets a 500ms grace period
before the worker connects, and logs come out as newline-delimited JSON
for log aggregators.

## Features used

- `no_pty = true` disables PTY allocation. Use this when the host has no
  controlling terminal, or when a process misbehaves under a PTY.
- `delay = "500ms"` waits half a second after the migration task completes
  before launching the worker service.
- Per-service `[group.service.env]` table for environment variables scoped
  to a single service.
- `[settings] log_format = "json"` so each log event is a single JSON
  object per line, friendly to log shippers.
- `signal = "SIGINT"` so the worker receives the same signal it would
  from a Ctrl-C in development.

## Try it

```sh
zaz check
zaz run-daemon                # foreground daemon, no TUI
zaz start                     # background daemon, suitable for systemd
```

## See also

- [../../configuration.md](../../configuration.md) — `no_pty`, `delay`,
  and the `Signal` and `LogFormat` enums.
- [../../cli.md](../../cli.md) — `zaz run-daemon` vs. `zaz start`.
