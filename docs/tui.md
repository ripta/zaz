# TUI reference

Reference for the zaz TUI: styles, modes, and keyboard shortcuts. The TUI is
launched by the bare `zaz` invocation; for the launch flags `--full`,
`--multi-pane`, `--no-autostart`, and `--stop-on-exit`, see
[cli.md](cli.md#zaz-default-tui-mode).

## Overview

The TUI connects to a running daemon over the resolved Unix socket and shows
group, task, and service state plus per-process logs. It autostarts a daemon
when one is not already running unless `--no-autostart` is passed. The
default style and other operator preferences are read from the user config
documented in [user-configuration.md](user-configuration.md); CLI flags
override those preferences.

## Styles

Two styles ship today:

| Style | Layout | Best for |
|-------|--------|----------|
| Full | Two panes — group tree on the left, combined logs on the right | Browsing groups, reading interleaved logs across all processes |
| Multi-Pane | A grid of per-process panes | Watching a small number of processes side by side |

`F1` switches to Full at runtime; `F2` switches to Multi-Pane. The TUI
remembers focus state per style; switching does not lose your filter or
search.

The two styles differ in their focus model:

- **Full** has two focus targets, *Groups* and *Logs*. `Tab` toggles between
  them. `j`/`k` and the arrow keys navigate the focused pane.
- **Multi-Pane** focuses one pane at a time. `Tab` cycles forward, `Shift+Tab`
  cycles backward, and arrow keys (or `h`/`l`) move within the grid. `j`/`k`
  scroll the focused pane's logs by a single line.

## Owed restarts

A process can be owed a restart that has not happened yet, such as one that
[`restart_hold`](configuration.md#holding-a-restart-during-a-boot) holds.
Both styles say so in words.

- **Full** adds `restart owed` to the process's row in the group tree. When that
  process is selected, the logs title reads `<name> restart owed:` and what the
  restart waits for.
- **Multi-Pane** puts `restart owed:` and what it waits for in the pane title,
  after the process name.

[`zaz status`](cli.md#zaz-status) lists the texts. A long title is cut at its
end.

## Status bar

Both styles carry a connection indicator: a green `●` while the daemon
connection is live, a red `○` while it is not. Beside it sits the connection
state:

| Text | Color | Meaning |
|------|-------|---------|
| `Connecting...` | dark gray | No daemon has answered yet since launch. |
| the config name, prefixed `Loaded` in the Full style | default | Connected, state received. |
| `Disconnected` | red | A live connection dropped. |
| `Reconnected` | yellow | Reconnected, waiting for state to resync. |
| `Refused` | red | zaz will not connect. A box over the screen says why. |

`Refused` is not a missing daemon. The socket is in a
[`/tmp` fallback](cli.md#the-tmp-fallback) that zaz will not use, or it is a
[refused socket](cli.md#who-can-connect). The box says why and what to do.

The TUI keeps retrying, so both clear once the cause is fixed. There is one
exception. The TUI stops retrying when its connect succeeds and another user
turns out to serve the socket. Restart it then, once the path is yours. Another
user's zaz daemon usually denies the connect instead, and the TUI keeps retrying.
A TUI that is refused at launch does not open. It prints the reason and exits
`1`.

The status bar is the only place a missing daemon shows up. The TUI never
fails to open because one is absent. It connects in the background and retries
with exponential backoff capped at five seconds, so the bar advances on its own
the moment a daemon appears.

The distinction between the first and third rows is worth knowing. A daemon
that has never answered leaves the bar on `Connecting...`; `Disconnected`
means one was there and went away. So launching with `--no-autostart` against
nothing shows `Connecting...` indefinitely, paired with the red `○`. Run
`zaz status` to see the config and socket it is waiting on.

Narrow or short terminals collapse the bar to the state text alone.

## Log views

Each log view reads the daemon's log by line number. The daemon numbers every
line in the order it stores them (see [cli.md](cli.md#reads-by-number)), and
the TUI finds a line by its number, never by how many lines come before it.
A daemon that predates reads by number is the exception. See
[Reduced mode against an older daemon](#reduced-mode-against-an-older-daemon).

The title of a log view reads `Logs (a-b/N)`: the position of the first and
last row shown, out of the rows the TUI counts. The daemon gives the TUI its
count when the TUI first reads the log, after a gap, and with every page read
that ends where the lines held begin. Between those reads the TUI adds the
lines it receives. While the view follows, lines the daemon drops to stay
within its retention leave the total higher than the daemon's, until the next
such read. Leaving follow mode makes that read. A count that is off never
changes which lines show.

- **Follow mode** reads the newest lines after the last one received, up to
  10,000 lines each poll, one follow read a poll. A service that prints more than
  that between two polls leaves a gap. The all-process view then restarts at
  the first line after the gap, and the lines before it come from pages.
  Panes of quiet processes keep the lines they held.
- **Scrolling** fetches pages of 200 lines by number, for the all-process view
  and for each pane alike. A line that has not arrived yet shows as
  `Loading...`. A pane fetches the lines a gap left out when scrolled to them.
- **A long line** of more than 64 KiB shows as several rows, since the daemon
  [stores it in pieces](cli.md#long-lines). Each row after the first has `↳` in
  place of its timestamp. Rows of other processes can come in between.
- **Memory** is bounded. The TUI holds up to 10,000 lines of each process, and up
  to 32 MB of them. It fetches older lines again when you scroll to them.
- **A log read that fails** keeps the lines on screen and shows the error at the
  bottom of the log view. The error stays until a read succeeds, and the view
  then resumes following. A page that fails, or is lost to a dropped
  connection, shows its error in the scrolled view, and is tried again when
  the view moves or after two seconds. This is
  what the SQLite backend's [degraded mode](user-configuration.md#degraded-mode)
  looks like in the TUI.
- **Dropped lines** show in the status bar, in both styles, as `N log lines
  dropped`. The daemon counts the lines it dropped since its log store started,
  because SQLite refused them: lines past the cap on lines waiting for SQLite,
  and lines SQLite rejected on their own. The TUI shows the count while it is
  not zero, so a follow that sees no gap and no error is not read as having
  missed nothing. A restarted daemon starts its own count.
- **A restarted daemon** starts its numbering over. The TUI drops the lines it
  held, its pages, its scroll position, its dropped-line count, and any clear, and follows the new
  numbering from the newest lines.

### Reduced mode against an older daemon

Quitting the TUI leaves the daemon running, and autostart reuses it, so a TUI
that was upgraded can meet a daemon that was not. Such a daemon cannot read by
number. On each connection the TUI sends the numbered read first. A daemon that
does not know the request answers with an unknown-request error, and the TUI
reads in reduced mode for the rest of that connection. Any other error is shown
as a failed read, as above, and the next poll asks by number again.

In reduced mode the log views read as they did before reads by number:

- **Follow mode** reads the row count and then the last 500 rows by offset, from
  the same store, so each poll makes two reads. This differs from the one follow
  read a poll of the numbered mode. Offset pages and the tail come from one
  order, so they line up. The TUI shows the rows that are newer than the
  newest timestamp it has seen.
- **Scrolling** fetches pages of 200 lines by offset. A page that fails shows its
  error in the scrolled view, and is tried again after two seconds. A failed
  read of the tail shows its error at the bottom of the log view, until a read
  succeeds.

The TUI shows a notice once on each connection that reads in reduced mode, as
an error in the status bar. A reconnect to the same older daemon shows it
again. The notice expires after a few seconds. While reduced mode holds, the
status bar of both styles also shows `reduced log mode: older daemon`, beside
the dropped-line count, so a follow that shows no error is not read as one that
missed nothing. The marker goes when the mode changes. The status bar cuts a
long line short, so the full text of the notice is here:

> The log view can miss log lines, because the running daemon is older than this
> zaz. To replace it, run `zaz restart`. That stops the running services. See
> "Reduced mode against an older daemon" in docs/tui.md. The reduced mode can
> miss a line with the same timestamp as the newest one shown, a line that
> reaches the store after a later-stamped one, and a burst of more than 500
> lines between two polls. A SQLite write failure leaves the view still, with no
> error. A cleared view shows no new lines once retention holds the count flat.

The command in the notice carries the `--socket` and `--config` that the TUI was
given. With `--socket` alone, it also names the config that the daemon serves,
since [`zaz restart`](cli.md#zaz-restart) would otherwise load the one it finds
from the current directory. A daemon too old to say leaves that to you.

What reduced mode can miss:

- A line stamped with the same millisecond as the newest line already shown.
- A line that reaches the store after a line stamped later than it.
- Lines past 500 that arrive between two polls.
- A SQLite write failure. The older daemon never stores the line and answers
  without an error, so the view stays still. A read that fails shows its error.
- New lines in a cleared view, once the daemon's retention holds the row count
  flat.

[`zaz restart`](cli.md#zaz-restart) replaces the daemon with this version. It stops the services
the daemon runs.

A reconnect that changes the mode, to a daemon that reads by number or to one
that does not, drops the lines held, the pages, the scroll position, and any
clear, as a restarted daemon does.

## Keyboard shortcuts

Style-specific bindings are marked **Full** or **Multi-Pane**; rows without
a marker apply to both.

### Navigation

| Key | Action | Style |
|-----|--------|-------|
| `j`, `↓` | Move down (group tree when focused; otherwise scroll one line) | Full |
| `k`, `↑` | Move up (group tree when focused; otherwise scroll one line) | Full |
| `j` | Scroll focused pane down one line | Multi-Pane |
| `k` | Scroll focused pane up one line | Multi-Pane |
| `↓` / `↑` | Move to the pane below / above in the grid | Multi-Pane |
| `h`, `←` | Move to the pane on the left | Multi-Pane |
| `l`, `→` | Move to the pane on the right | Multi-Pane |
| `Tab` | Toggle focus between Groups and Logs | Full |
| `Tab` | Cycle to the next pane | Multi-Pane |
| `Shift+Tab` | Cycle to the previous pane | Multi-Pane |
| `g` | Jump to the top of the focused logs / pane | |
| `G` | Jump to the bottom and re-enable follow mode | |
| `Page Up` | Scroll the focused logs / pane up by one screen | |
| `Page Down` | Scroll the focused logs / pane down by one screen | |
| `Ctrl+u` | Scroll up by half a screen | |
| `Ctrl+d` | Scroll down by half a screen | |

Manual scrolling disables follow mode for the affected logs / pane until
`G` or `F` re-enables it.

### Actions

| Key | Action |
|-----|--------|
| `r` | Restart the selected group, task, or service |
| `R` | Restart all groups |
| `c` | Clear the focused logs / pane (client-local view cutoff at the newest line received; daemon retains the full log) |
| `F` | Toggle follow mode for the focused logs / pane |
| `t` | Toggle between compact and full timestamps |

`R` is `Shift+r`; the lowercase `r` only restarts the current selection.
Clearing logs is a per-client view cutoff — the
daemon's stored log is unchanged, and switching processes or relaunching
the TUI shows previously cleared lines again. The cutoff is a line number, so
a cleared view stays cleared when the daemon drops old lines or a burst
restarts the view, and it shows every line that arrives after the clear.

`r` and `R` stop each running task that they cover, and rerun it. See
[Restarting a running task](configuration.md#restarting-a-running-task).

### Search and filter

Filter and search both accept Rust regular expressions. They match the text of a
line as it is on the screen, without its timestamp, process name, or `[zaz]`
mark. Color codes are not part of that text. With
[`parse_json`](user-configuration.md#json-lines) on, a JSON line is matched in
its tidied form. Patterns are case-sensitive by default; prefix with `(?i)` for
case-insensitive matching. Invalid regexes do not enter filter / search
state; the TUI sets a status-bar error instead.

A line longer than 64 KiB is matched one row at a time. A match that runs from
one row into the next is missed, and `^` and `$` match at the ends of each row.

| Key | Action |
|-----|--------|
| `f` | Enter filter mode |
| `/` | Enter search mode |
| `Enter` | Apply the typed regex (filter or search). A search jumps to its first match |
| `Backspace` | Delete the last character of the input |
| `Esc` | Cancel input and discard the typed regex |
| `n` | Jump to the next search match |
| `N` | Jump to the previous search match |

A search looks through the focused log or pane. `Enter` jumps to the first match
from the top of the view down. `n` goes on to newer lines and `N` to older ones,
and each starts over at the other end of the log. A jump leaves follow mode, as
scrolling does. The status bar shows the line it reached, or `No match`.

A jump also finds lines that the TUI has not loaded. It reads them from the
daemon, which can take a while in a very long log. `Esc` stops it and clears the
search. Scrolling stops it too.

While a filter is active, lazy log loading from the daemon is disabled; only
already-loaded lines are matched, by a search too. Clearing the filter (see Esc table below)
re-enables lazy loading.

### Style and pane controls

| Key | Action | Style |
|-----|--------|-------|
| `F1` | Switch to Full | |
| `F2` | Switch to Multi-Pane | |
| `[` | Previous page of panes | Multi-Pane |
| `]` | Next page of panes | Multi-Pane |
| `+`, `=` | Increase panes per page (max 6) | Multi-Pane |
| `-`, `_` | Decrease panes per page (min 1) | Multi-Pane |

### General

| Key | Action |
|-----|--------|
| `q` | Quit the TUI and leave the daemon running |
| `Q` | Quit the TUI and stop the daemon |
| `Ctrl+C` | Quit the TUI (alternative to `q`) |
| `?` | Open the help overlay |

`q` only quits when no modifier is held. While typing a filter or search, `q`
and `Q` are typed into the input, and only `Ctrl+C` quits.

`Q` always stops the connected daemon. With `--stop-on-exit`, `q` and `Ctrl+C`
stop it too. The stop runs after the terminal is restored, the same way
`zaz stop` does. If the daemon refuses it, zaz prints the error and exits
nonzero.

## Esc behavior

`Esc` is overloaded across modes. The exact effect depends on what is
showing:

| When | Effect |
|------|--------|
| Help overlay is open | Close the overlay |
| Filter input is active (`f` mode) | Cancel input; return to Normal mode without applying |
| Search input is active (`/` mode) | Cancel input; return to Normal mode without applying |
| Normal mode with an applied filter or search | Clear both the filter and the search; reset status |

Clearing in Normal mode does not exit the TUI; only `q` and `Ctrl+C` do
that.

## Help overlay

`?` opens a modal help overlay, and `?` or `Esc` closes it. When the terminal
is too short for all of it, the overlay scrolls with the keys that scroll the
logs: `j` and `k`, the arrows, `Page Up` and `Page Down`, `Ctrl+u` and `Ctrl+d`,
and `g` and `G`. Every other key is ignored while it is showing. The
overlay's content groups bindings into the same five categories as this
page: Navigation, Actions, Search & Filter, Style, and General.
