# `@afkd/web-top`

A **companion** plugin: a program the daemon runs alongside itself for as long as it runs.
This one is a **relay** — `afkd top`'s wire, put in front of a browser. Every subscriber
gets its own attach to the control socket, every frame that attach reads is forwarded
verbatim as one server-sent event, and the operator's intents come back the other way as
`command` frames on that same attach.

It is python3, standard library only, one file, no build step and no toolchain on the host.
See [`docs/plugins.md`](https://afkd.sh/docs/plugins/) for the wire it speaks.

## It is not authenticated. Read this first.

The relay puts an **unauthenticated** control channel on a TCP port: anyone who can reach
that port can start, stop, restart and fire every service the daemon runs, with the
daemon's own privileges. There is no password, no token and no session.

That is why `bind` defaults to `127.0.0.1`, where the trust boundary is the machine. The
setting exists because an operator with a private network and a reason may widen it, and a
`bind` that refused anything but loopback would be a setting that lies — but widening it is
a decision, not a default. Put a reverse proxy that authenticates in front of it, or leave
it on loopback and reach it through an SSH tunnel.

## Install it, then name it

Installing a companion does not start it; the config naming it does.

```console
$ afkd install @afkd/web-top
Installed @afkd/web-top 0.1.0 (companion)
  name it in a `plugin` block and the daemon will run it
```

```conf
plugin @afkd/web-top {
  port 8771
}
```

The daemon spawns it, hands it the socket it just bound, and pumps its output into the
daemon log under its own tag:

```text
companion @afkd/web-top: started (pid=5467)
companion @afkd/web-top: out (serving http://127.0.0.1:8771)
```

An empty block is legal and comes up on the defaults; a key the manifest does not declare
fails `afkd validate` rather than being quietly ignored.

## Settings

| Key | Default | What it does |
|---|---|---|
| `port` | `8771` | the port to serve on. `0` binds an ephemeral one and prints the port it got |
| `bind` | `127.0.0.1` | the IPv4 address to listen on. Read the section above before you change it |
| `max_clients` | `8` | how many subscribers may be attached at once; the next one is a `503` |
| `runs_dir` | `<state dir>/runs` | where the daemon keeps its run corpus. Read and range-checked here, unused so far |
| `log_lines` | `2000` | how many log lines the page keeps per service. The terminal dashboard's own `LOG_RING_CAPACITY`, so a browser and a terminal watching one daemon scroll back the same distance. Carried to the page on its `stream` event — the ring it bounds lives in the browser, not here |

Every value arrives as a string — afkd lowers a scalar to a JSON string and a bare key with
no value to `true` — so the program coerces and range-checks in one place and says so in a
sentence when it fails.

## Routes

| Route | What it is |
|---|---|
| `GET /` | the page, from `index.html` beside this file |
| `GET /top.mjs` | the client shell: the connection, the clock, the cell probe and the resize |
| `GET /fold.mjs` | the **fold** — a pure, DOM-free, clock-free reducer from wire frames to the board `afkd top` draws |
| `GET /layout.mjs` | the **layout** — a pure, DOM-free function from that board to a grid of cells |
| `GET /paint.mjs` | the **painter** — those cells as DOM text, and nothing else |
| `GET /dashboard.css` | the palette and the grid's type |
| `GET /stream` | this subscriber's own attach, as an event stream |
| `POST /command` | `{"stream":"<id>","command":"fire","service":"nightly"}` → one `command` frame |

Static files are served from this directory by an **allowlist of extensions** — `.html`,
`.mjs`, `.css` — as a single path segment. A nested path, a `..`, this README, the manifest
and the program itself are each a `404`.

### The stream

```text
event: stream    data: {"id":"9f1c…","log_lines":2000}   ← this subscriber's handle, and its ring bound
event: welcome   data: {"afkd":"welcome","proto":1,"daemon":"0.2.95","auth":"none"}
data: {"type":"meta","meta":"snapshot",…}  ← from here on, one verbatim wire frame per line
data: {"type":"event","event":"fire_started","service":"nightly"}
: keepalive                                ← every 15 s of quiet
```

and four ways it ends, each with its own event: `refused` (the daemon rejected the
handshake), `closed` (the daemon closed the attach), `bye` (the daemon is shutting down)
and `error` (a wire line past the 64 KiB cap both ends hold).

`POST /command` composes the frame itself from the verb and the service, so a client cannot
smuggle a field onto the wire. A verb outside the control wire's vocabulary is a `400` and
**nothing** is written to the socket; a `stream` id that names no open attach is a `404`.

## How it behaves

- **One attach per subscriber, and no model in this process.** The daemon serves each
  connection its own `meta.snapshot`, so a second browser is a second attach rather than a
  second reader of one mid-stream. The relay holds no replay ring: a subscriber the daemon
  pruned gets `closed` and reopens, which is the honest answer rather than a buffer that
  pretends it never missed anything. The **page** keeps the model — `fold.mjs` folds each
  frame into per-service state, log rings and run trees — and this process forwards.
- **It is told where the socket is and never resolves one itself.** A companion under a
  relocated afkd home has to reach the daemon that started it.
- **Every duration on the wire is relative and daemon-measured.** The relay forwards them
  untouched; a client stamps them against its own clock. The daemon's clock is never
  subtracted from anyone else's.
- **EOF on stdin is the daemon saying stop.** The listener closes, open streams get a final
  `bye`, and the process exits **0** well inside the daemon's five-second grace — a
  `systemctl stop` must not look like a crash. It never reconnects on its own: the daemon
  restarting it and the page reopening its stream are the two moving parts.

## The fold

`fold.mjs` is the board `afkd top` draws, restated for the browser: `fold(board, frame, now)`
is a pure reducer from the wire's `meta.snapshot` + `event` / `log` / `trace` / `meta`
stream to per-service state — the state word and its badge, the trigger and queue metadata,
the four countdown anchors, the run and usage tallies, a bounded log ring and a bounded run
tree — plus `queues(board)`, the lane rollup the layout reads, and `groups(board)`, its flat
bucketing of the same (the *transitive* group fold belongs with the paint, and lives in
`layout.mjs`). The tui's
own arms are mirrored one for one, and each cites the file it was read off, because the two
can drift and the citation is what makes that findable.

Two properties it holds on purpose:

- **It imports nothing and reads no clock.** `now` is an argument, exactly the way afkd's own
  core takes timestamps as data, so the module runs under `node --test` as readily as in a
  tab. Every duration on the wire is relative and daemon-measured, so each is converted once
  to an anchor in the caller's own monotonic domain — the daemon's clock is never a term in a
  subtraction.
- **Unknown is ignored, never fatal.** An unknown frame type, event tag, meta tag or field
  folds to nothing and the connection stays up. A newer daemon must not break this page.

Its suite is `fold.test.mjs`, driven by JSONL captured off a real daemon under
`fixtures/` — see [`fixtures/README.md`](fixtures/README.md) for how each file was
recorded and what it holds. Run it with `node --test plugins/@afkd/web-top/fold.test.mjs`;
`cargo test` runs it too, and skips loudly on a host with no `node`.

## The layout

`layout.mjs` is the second half of the same idea: `layout(board, {cols, rows, selected,
filter, now, version})` returns one array of `{text, fg, bg, dim, bold, width}` cells per
screen row — the title bar and its shed ladder, the host-load strip and its four trend lanes,
the five columns and *their* shed ladder, the service and group rows with their icons,
badges, markers, cadences, ages and countdowns, the `Queues` section, and the footer legend
laid out as the terminal's own column grid. It is `crates/tui/src/layout.rs`, `legend.rs` and
`shell.rs`'s width family, restated the way the fold restates `model.rs`, with the same
per-arm citations.

Three properties, and the reason for each:

- **Cells, never pixels.** A `width` is a count of *terminal* cells — a wide grapheme carries
  `2` — and every row sums to exactly `cols`. So the painter sizes a row in cells rather than
  trusting the browser's font metrics, and "nothing wraps into a broken row" is a property
  rather than a hope.
- **Roles, never hexes.** A cell names a palette role; `dashboard.css` is the only file that
  turns one into a colour.
- **DOM-free.** It names neither `document` nor `window`; `paint.mjs` does the DOM work and
  makes no layout decision. That split is what lets the whole dashboard be rendered to text
  and diffed against the committed golden screens under `goldens/`.

**The page measures its own cell.** On load, on resize and once the font is ready it probes a
hundred-character span for the monospace advance and the line height, derives `(cols, rows)`
from the viewport, and re-lays out. The terminal sheds against whatever pane it has; this
does the same against the browser window.

Its suite is `layout.test.mjs`, fixture-driven the same way and gated by the same `cargo
test` bridge. A golden holds the screen as **three planes** — what it says, the palette role
each cell says it in, and its weight-or-band, one letter per cell so the planes read under the
text in any terminal. A cell's look is half its meaning here (the gated footer hints, the
trend lanes' recession, the bold column header, the selection bar), and a text-only golden
would pass over a page painted flat. They are regenerated deliberately — `node
plugins/@afkd/web-top/layout.test.mjs --write-goldens` — never by the test run.
`paint.test.mjs` covers the other side against a **stub** DOM: a painter that makes no layout
decision should need no layout engine to test, and the stub is the sharpest way to say so.

## What the page deliberately does not do

- **No keys.** Height therefore **clips** rather than scrolling: a viewport shorter than the
  board shows fewer services, which is what a terminal with no cursor does too.
- **No info view, no run view, no overlay.** The fold keeps the log rings and the run trees;
  nothing paints them yet.
- **The keymap is the stock one, and no `keys { … }` rebind is mirrored.** The keymap is not
  on the control wire, so `layout.mjs` ships a frozen mirror of afkd's `DEFAULT_KEYS` for the
  three overview scopes. What that *does* buy is the rule it has to keep: an action with no
  chord renders **no hint at all** — including every operator verb while the daemon is
  draining, which the input side refuses — because a footer must never advertise an
  unpressable key. What it costs is that an operator who rebinds `x` sees `x` here and a
  different key in their terminal.
- **One row cell has no twin in `afkd top`.** The confinement marker: the terminal spells
  confinement on its info view (`Sandbox scoped`) and reserves nothing for it on a list row,
  where this page draws the run tree's own 🔒 hard against the name, on the reconcile markers'
  terms — nothing reserved unless the row has one.
- **No TCP, no password, on the daemon side.** It attaches to the local unix socket, where
  `auth` is `none`. The `challenge`/password leg of the handshake is not implemented.
- **No reconnect.** A stream that ends is ended. The page says which way it went and waits
  for a reload.
