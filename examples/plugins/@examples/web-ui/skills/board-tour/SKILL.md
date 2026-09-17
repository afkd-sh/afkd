---
name: board-tour
description: Read the @examples/web-ui companion's service board over HTTP and report what each service is doing. Use when an agent needs the daemon's live state — which services are armed, which are busy, and what fired last — without attaching to the control socket itself.
---

# board-tour

The `@examples/web-ui` companion serves the daemon's whole model as JSON at
`GET /state`, on the port its `plugin @examples/web-ui { port … }` block names
(`8770` by default). That endpoint is the testable contract; the HTML page is
just one reader of it.

## Read the board

```sh
curl -sS http://127.0.0.1:8770/state
```

The reply is one object with three fields:

| Field | What it holds |
|---|---|
| `seeded` | whether the daemon's first snapshot has landed — `false` means the board below is empty, not that nothing is running |
| `revision` | a counter the companion bumps on every change, so two reads that agree really saw the same board |
| `services` | one entry per service, sorted by name |

Each entry in `services` carries the whole row the page draws:

| Field | What it holds |
|---|---|
| `name` | the service's fully-qualified name, namespace included |
| `group` | the namespace alone, or empty for an ungrouped service |
| `icon` | the glyph the config gave it, or empty |
| `state` | the coarse word below |
| `trigger_label` | what fires it, as `afkd top` spells it |
| `queue` | the queue cell — empty when nothing is waiting |
| `confined` | whether the service runs in a sandbox |
| `busy_ms` | how long the current fire has been running, or `null` when it is not firing |
| `next_ms` | how long until the next scheduled fire, or `null` for a service with no schedule |
| `step` | the breadcrumb of the step the current fire is on, empty between fires |
| `outcome` | a sentence about how the last fire ended, empty until one does |
| `usage` | the last agent's `turns`, `tokens` and `cost`, an object that stays empty until one reports |
| `log` | that service's last log lines, newest last |

The two durations are relative and the companion advances them between
snapshots, so read them as "about", not as a clock.

A service's `state` is the daemon's own coarse word, the same one `afkd top`
badges: `starting`, `armed`, `busy`, `queued`, `checking`, `stopping`,
`stopped` or `crashed`. Report the states you were asked about and nothing
else; the board is a read surface, and this skill does not drive the daemon.

## When it does not answer

`curl` exiting non-zero means the companion is not up on that port. Say so
plainly rather than guessing at the daemon's state: the config may name a
different `port`, the daemon may not be running, or the block may not be in the
config at all. Do not start a daemon to make the endpoint answer.
