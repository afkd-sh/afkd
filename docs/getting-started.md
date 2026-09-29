# Getting started

From a bare Linux box to a supervised service: install afkd, watch the `welcome`
service it seeds for you, and find out where it keeps its files.

afkd is a supervisor. You describe *what* should happen — triggers, workflows,
agents, sandboxes — in one config file, and afkd runs it: on a clock, on a file
change, on a webhook, or on a card landing in a work tracker. This page gets the
first one running. [Concepts](concepts.md) explains the pieces, the
[configuration reference](configuration.md) is the full vocabulary, and the
[CLI reference](cli.md) covers the commands used below.

---

## Before you start

afkd is **Linux-only** and is built from source — pre-1.0, with no release and no
published crate. Three things have to be in place first:

| You need | Why |
|---|---|
| **Linux** | the supervisor and its confinement backend are Linux-only |
| **A Rust toolchain** (`cargo`) | afkd is a Cargo workspace you build yourself |
| **`git`** | to clone the repo (and later, for the `in_worktree` step) |

Everything else is **per-feature, not up front**. You need the `claude` CLI only
when a workflow actually runs an agent, and Bubblewrap (`bwrap`) only when a step
enters an `in_sandbox` region. A workflow that just runs shell commands needs
neither, and neither does the `welcome` service you are about to run.
`afkd doctor` (below) reports which of them *your* config wants, so you never have
to guess.

---

## Install

```sh
git clone https://github.com/afkd-sh/afkd afkd
cd afkd
# provides the `afkd` command
cargo install --path crates/cli
# seeds ~/.config/afkd/daemon.afkd, then supervises
afkd
```

That last line is the whole first run. With no config in place, afkd writes one
for you and immediately starts supervising it; `Ctrl-C` stops it again, draining
any work still in flight.

---

## What the first run did

**It seeded a config.** `~/.config/afkd/daemon.afkd` did not exist, so afkd wrote it
from its built-in template and loaded that. Open it — the file is a walkthrough of
the whole language, with one live service at the top and a densely commented tour
of every construct beneath it, all commented out so a fresh install does nothing
surprising. Nothing in the active part carries a placeholder: it runs with zero
edits.

**It armed one service, called `welcome`.** The service is deliberately inert: it
works in `/tmp`, writes no files, needs no credentials, and cannot fail. Its `init`
body echoes one line at startup, and an `interval` trigger echoes a heartbeat every
hour after that. It exists to prove the supervisor is alive on a fresh box — once
you have seen it, replace it with your own.

**It created two directories.** afkd splits its files across two XDG base
directories: your **config** (`~/.config/afkd`, or `$XDG_CONFIG_HOME/afkd`) holds
`daemon.afkd` and its packages (or a v1 `afkd.conf` and anything it `include`s), and your
own `skills/`; its **state**
(`~/.local/state/afkd`, or `$XDG_STATE_HOME/afkd`) holds the run lock, the control
socket, the daemon log, and one directory per run under `runs/`. The
[CLI reference](cli.md#where-afkd-keeps-its-files) has the full table.

---

## Watch it work

A bare `afkd` narrates itself to the console: a `yymmdd hh:mm:ss.sss` stamp, the
service in `[brackets]`, then the event. Here is a first run, start to `Ctrl-C`
(the `welcome` service echoes one long sentence, elided below with `…`):

```text
welcome - interval trigger, in /tmp
260822 16:55:27.740 socket bound: path=/home/you/.local/state/afkd/sock
afkd: supervising 1 service(s) - Ctrl-C to stop
260822 16:55:27.740 started: version=0.2.0 pid=1019740 config=/home/you/.config/afkd/daemon.afkd
260822 16:55:27.740 loaded: armed=welcome parked=(none)
260822 16:55:27.740 [welcome] [RUN] run_cmd: echo 'afkd is installed and running. …'
260822 16:55:27.741 [welcome] [OK] run_cmd: echo 'afkd is installed and running. …' (exit 0, 0ms)
260822 16:55:27.741 service welcome: armed
260822 16:55:35.392 signal: SIGINT
Interrupt received: stopping after current work. Press interrupt again to force quit.
260822 16:55:35.393 service welcome: stopped
260822 16:55:35.395 exited: reason=graceful code=0
```

The first line is the plan — one per configured service, naming its trigger kind
and where it works. Every `[RUN]`/`[OK]` pair after it is one step: what started,
and what it cost. `armed` means the trigger is now watching; `graceful` means the
interrupt drained the in-flight work rather than killing it.

### The dashboard

Leave that daemon running and open a second terminal. `afkd top` attaches a live
board to it — one row per service, with its state, its trigger, how long since it
last spoke and when it fires next:

```text
afkd 0.2.0 · ● Running 6s · 1 up                                                       0 tok · $0.00
CPU ▂▂▂▂▃▃▃▄▃▃▃▄▃  34% · Mem ▄▄▄▄▄▄▄▄▄▄▄▄▄ 5.9G/16G · Net ↓▁▁▁▂▃▅▆▆▆▆▅▆ 1.4M/s ↑▁▁▁▁▂▃▃▃▃▃▃▃ 620k/s

Service      State                 Trigger            Last Activity   Next Run
🔹 welcome   ● Idle                Every 1h                            59m 53s

s start    r restart    o output      g/G first/last  / find    Ctrl+R reload
x stop     + widen      i info        v grouped                 ? help
t run now  - narrow     Enter peek    b busy ○                  q quit
```

`Last Activity` is blank because this service has not fired yet — the `interval`
is the gap *between* runs, so the first heartbeat is an hour away. The header
counts tokens and dollars across every agent the daemon has run.

`q` detaches; the daemon keeps running. The footer is the whole keyboard: `s`/`x`
start and stop a service, `t` fires one now, `o` opens its run view (the log and
the collapsible run tree), and `?` lists the rest. Every binding is rebindable
through a [`keys` block](configuration.md#keybindings-the-keys-block).

The board does not have to be on this machine: a daemon configured to listen is
named by an `@host[:port]` target, so `afkd @orion top` watches the one on
`orion` ([CLI reference](cli.md#options)).

### Check an edit before you trust it

Now edit the config — uncomment a block, or add a service of your own — and check
it **offline**, with no network and no daemon:

```sh
afkd validate                        # does it load and construct?
afkd doctor                          # …and can this host actually run it?
```

`validate` answers with a verdict and, when something is wrong, an aligned card
naming the file, the line, and a one-line fix:

```text
✗ /home/you/.config/afkd/afkd.conf:4  `autostart` `mabye` is not a boolean  → Use yes/no/true/false
✗ /home/you/.config/afkd/afkd.conf: invalid — 1 error, 0 warnings
```

`doctor` adds the host half: one row per thing your config actually needs. The
seeded `welcome` service needs nothing, so it reports `✓ ready — 0 of 0 checks
passed`. Add an agent and a sandbox policy and the rows appear:

```text
✓ claude   2.1.223 (Claude Code)
✓ sandbox  repo_only  → confinable on this host

✓ ready — 2 of 2 checks passed
```

On a box that has neither, the same config reports the gap instead — and exits
`3`, not `1`, because the config is fine and the *host* is not provisioned:

```text
✗ claude   `claude` was not found on PATH
✗ sandbox  repo_only  → no confinement backend on this host

✗ not ready — 0 of 2 checks passed (2 failed: claude, sandbox/repo_only)
```

Neither command starts the supervisor, so both are safe to run from an editor
hook or a pre-commit script.

---

## Where next

- **[Concepts](concepts.md)** — what a service, a trigger, a run, an agent and a
  sandbox actually are, and how they fit together. Read this before the grammar.
- **[Configuration / DSL reference](configuration.md)** — every key, trigger kind,
  workflow step, sandbox axis and skill, with the defaults afkd assumes.
- **[CLI reference](cli.md)** — the six commands, their arguments, the options,
  where afkd keeps its files, and the exit codes.
- **[Glossary](glossary.md)** — one canonical word per concept, and the
  deliberate overloads to not confuse them with.

Then copy a working config out of the gallery — each one is a single lesson:

- [`02-interval-job.conf`](../examples/gallery/02-interval-job.conf) — the
  simplest possible scheduled service.
- [`05-watch-rebuild.conf`](../examples/gallery/05-watch-rebuild.conf) — an
  `fswatch` trigger: rebuild the moment a file changes.
- [`06-sandbox.conf`](../examples/gallery/06-sandbox.conf) — one confinement
  policy, applied to a region and to a whole service.
- [Issue trackers](configuration.md#issue-trackers) — a card on a board becomes a
  run: install a tracker plugin.
