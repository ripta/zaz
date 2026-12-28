# Multi-group with dependencies

A monorepo split into a Go `backend` and a TypeScript `frontend`. The
frontend group declares `depends_on = ["backend"]`, so its tasks and
service do not start until the backend group's tasks have completed and
its service is running.

## Features used

- Two groups, each with its own patterns, ignores, tasks, and service.
- Per-group `working_dir` so commands stay short and each group operates
  inside its own subtree. It does not move `patterns` or `ignore`. Those are
  relative to the directory that holds `zaz.toml`, so they start with
  `backend/` or `frontend/`.
- Cross-group ordering via `depends_on`.
- Independent file-watch scopes per group; backend changes do not retrigger
  frontend tasks unless the dependency chain requires it.

## Layout this example assumes

```text
.
├── backend/      # Go module rooted here
│   └── cmd/server
└── frontend/     # Node project rooted here
    └── src/
```

## Try it

```sh
zaz check
zaz                           # TUI shows both groups side by side
zaz status                    # snapshot of every group, task, and service
zaz reload                    # re-read this config without dropping services
```

## See also

- [../../configuration.md](../../configuration.md) — `depends_on`,
  `working_dir`, and validation rules for cycles and unknown dependencies.
- [../../cli.md](../../cli.md) — `zaz status`, `zaz restart-group`, `zaz reload`.
