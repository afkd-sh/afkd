# `@examples/web_ui`

A **companion** plugin: a program the daemon runs alongside itself for as long as it runs.
This one attaches to the control socket as an ordinary client, folds the daemon's frames
into a model, and serves that model on `127.0.0.1` — a page listing every service with its
state and cadence, a live event stream, and buttons that post `start` / `stop` / `restart` /
`run` / `reload` straight back onto the wire.

It is the worked example for [`docs/plugins.md`](../../../../docs/plugins.md): python3,
standard library only, one file, no build step and no toolchain on the host.

## Install it

One step: installing a companion is its opt-in. Under a config in afkd's config language
(`daemon.afkd`), every installed companion runs at startup and on every reload, and
uninstalling it is how to stop it.

```console
$ afkd install ./examples/plugins/@examples/web_ui
Installed @examples/web_ui 0.2.0 (companion) from /home/you/src/afkd/examples/plugins/@examples/web_ui
  name it in a `plugin` block and the daemon will run it
```

The hint on the last line is for a v1 `afkd.conf`, which runs a companion only once a
`plugin @examples/web_ui { … }` block names it.

Its settings live in their own file, named by its install name and sitting beside its
install directory, so `afkd update` never replaces it:

```conf
// ~/.config/afkd/plugins/@examples/web_ui.afkd
port 8770
```

The daemon spawns it, hands it the socket it just bound, and pumps its output into the
daemon log under its own tag:

```text
companion @examples/web_ui: started (pid=5467)
companion @examples/web_ui: out (serving http://127.0.0.1:8770)
```

No file means the manifest's defaults; a key the manifest does not declare fails
`afkd validate` rather than being quietly ignored.

## The skill it ships

The plugin also carries one skill, `skills/board-tour/`, which teaches an agent to read the
board over `GET /state` rather than attaching to the control socket itself. A plugin's
skills are named by the plugin, then the skill, so a config reaches this one as:

```conf
watcher :: agent(claude) {
  skills [ "@examples/web_ui/board-tour" ]
}
```

Nothing auto-attaches: installing the plugin does not hand the skill to any agent — the
`skills` list above does. A copy at `~/.config/afkd/skills/@examples/web_ui/board-tour/`
shadows this one, exactly as it would shadow a skill afkd ships. See
[Shipping a skill](../../../../docs/plugins.md#shipping-a-skill).

## Settings

Its manifest is a proto 2 one ([manifest v2](../../../../docs/plugins.md#manifest-v2)),
declaring each setting as a typed `[[config.setting]]`:

| Key | Default | What it does |
|---|---|---|
| `port` | `8770` | the port to serve on. `0` binds an ephemeral one and prints the port it got |
| `log_lines` | `200` | how many log lines to keep per service |

From a settings file a value arrives typed by that declaration, an `int` as a JSON number.
A v1 `plugin` block delivers every value as a string (and a bare key with no value as
`true`), so the program coerces both in one place and says so in a sentence when the
coercion fails.

## Routes

| Route | What it is |
|---|---|
| `GET /` | one self-contained HTML page — no CDN, no bundler, no build step |
| `GET /state` | the whole model as JSON; the testable contract, and what the page falls back to |
| `GET /events` | an event stream pushing the model on every change, plus a 15 s keepalive |
| `POST /command` | `{"command":"run","service":"nightly"}` → one `command` frame on the wire |

## How it behaves

- **It is told where the socket is and never resolves one itself.** A companion under a
  relocated afkd home has to reach the daemon that started it, and the only way to be sure
  of that is to take the path out of the `hello`.
- **Unknown frames are ignored, not fatal.** An unknown frame type, an unknown event tag and
  an unknown field on a frame it does know all fold to nothing, which is the forward-
  compatibility rule the wire is built on. The daemon's once-a-second host-load frame is the
  everyday case.
- **Every duration on the wire is relative and daemon-measured.** They are stamped against
  this process's own monotonic clock at receipt and ticked from there, and the page does the
  same with its own — the daemon's clock is never subtracted from anyone else's.
- **Two ends, and they are different.** EOF on stdin is the daemon saying stop: the listener
  closes, open streams get a final `shutting-down` event, and the process exits **0** well
  inside the daemon's five-second grace. The control socket closing is the daemon going away
  underneath it: one sentence on stderr and exit **1**, so the daemon's restart policy puts
  the companion back when the daemon is the thing that came back. It never reconnects on its
  own. The two cannot be confused: a socket that ends after the stop has begun is part of
  the stop, and is read as one.

## What it deliberately does not do

- **It is not published.** There is no entry in the plugin index: an index entry's `source`
  must be a git or tarball URL, and a local path is refused — listing this would mean first
  publishing the tree somewhere of its own. The tree is shaped to be pushable as-is if that
  ever happens.
- **No TCP, no password.** It attaches to the local unix socket, where `auth` is `none` and
  the trust boundary is the filesystem. The `challenge`/password leg of the handshake is not
  implemented.
- **No LAN.** The listener binds `127.0.0.1` and there is no `host` setting, so there is no
  way to put an unauthenticated daemon-driving page on a network by mistake.
- **No run trees.** `trace` frames are read and ignored: no tree rendering, no `afkd top`
  parity.
- **No `abandon`, no `status`.** The wire carries both and the page offers neither. `abandon`
  abandons a wedged service and leaks its thread, which wants a confirmation this page is not
  going to grow; `status` is a read the page already has a better answer for. Posting either
  is a `400` and nothing reaches the socket.
