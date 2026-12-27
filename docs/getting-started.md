# Getting started

From a bare Linux box to a service of your own: install afkd, watch the `welcome`
service it seeds for you, find out where it keeps its files, and add a second
service.

afkd is a supervisor. You describe *what* should happen — triggers, procs,
agents, jails — in a config, and afkd carries it out: on a clock, on a file
change, on a webhook, or on a card landing in a work tracker. This page gets the
first one running. [Concepts](concepts.md) explains the pieces, the
[language guide](language/guide.md) teaches the language and the
[configuration reference](configuration.md) lists every setting, and the
[CLI reference](cli.md) covers the commands used below.

---

## Before you start

afkd is pre-1.0, and every way of installing it needs one thing:

| You need | Why |
|---|---|
| **Linux** | the supervisor and its confinement backend are Linux-only |

Everything else is **per-feature, not up front**. You need the `claude` CLI only
when your config actually calls an agent, and Bubblewrap (`bwrap`) only
when code runs under a jail, a `jailed` block or a service's `jail` setting. A
config that just runs shell commands needs neither, and neither does the `welcome`
service you are about to run.
`afk doctor` (below) reports which of them *your* config wants, so you never have
to guess. A config that uses `with git.worktree(…)` needs `git` too.

---

## Install

```sh
curl -fsSL https://afkd.sh/install.sh | sh
```

That downloads the newest release of `afk` and `afkd` for an x86_64 or aarch64 machine,
checks each against the release's checksums and puts both in `~/.local/bin`. It needs
`curl` or `wget`, and `sha256sum`, but no Rust toolchain and no sudo. If that directory
is not on your `PATH`, it prints the line to add.

If no stable release is published yet, the script says so. Install the newest nightly
instead:

```sh
curl -fsSL https://afkd.sh/install.sh | AFKD_VERSION=nightly sh
```

`AFKD_VERSION=v0.3.0` pins a release, and `AFKD_INSTALL_DIR` names another directory to
install in; set either before `sh`, as above. Running the line again updates both
binaries, and so does `afk self-update`.

Then start the daemon:

```sh
afkd
```

That is the whole first run. With no config in place, afkd writes one for you and
immediately starts supervising it; `Ctrl-C` stops it again, draining any work still in
flight.

### Build from source

Building afkd yourself needs a Rust toolchain (`cargo`) and `git`.

```sh
git clone https://github.com/afkd-sh/afkd afkd
cd afkd
# Install the `afk` and `afkd` commands.
cargo install --path crates/cli
# Seed ~/.config/afkd/daemon.afk, then supervise its services.
afkd
```

`afk self-update` does not replace a source build: pull the checkout and install it
again.

---

## What the first run did

**It seeded a config.** `~/.config/afkd/daemon.afk` did not exist, so afkd wrote it
from its built-in template and loaded that. Open it — the file is a walkthrough of
the whole language, with one live service at the top and a densely commented tour
of every construct beneath it, all commented out so a fresh install does nothing
surprising. Nothing in the active part carries a placeholder: it runs with zero
edits.

**It armed one service, called `welcome`.** The service is deliberately inert: it
works in `/tmp`, writes no files, needs no credentials, and cannot fail. Its `on_start`
slot echoes one line at startup, and an `interval` trigger runs its `on_run`, a
heartbeat echo, every hour after that. It exists to prove the supervisor is alive on a fresh box — once
you have seen it, add [a service of your own](#add-a-service-of-your-own).

**It created two directories.** afkd splits its files across two XDG base
directories: your **config** (`~/.config/afkd`, or `$XDG_CONFIG_HOME/afkd`) holds
`daemon.afk` and its packages, and your own `skills/`; its **state**
(`~/.local/state/afkd`, or `$XDG_STATE_HOME/afkd`) holds the run lock, the control
socket, the daemon log, and one directory per run under `runs/`. The
[CLI reference](cli.md#where-afkd-keeps-its-files) has the full table.

---

## Watch it work

A bare `afkd` narrates itself to the console: a `yymmdd hh:mm:ss.sss` stamp, the
service in `[brackets]`, then the event; a run's steps are lines indented under the
run's own. Here is a first run, start to `Ctrl-C` (the `welcome` service echoes one
long sentence, elided below with `…`):

```text
welcome - interval trigger, in /tmp
260822 16:55:27.740 socket bound: path=/home/you/.local/state/afkd/sock
afkd: supervising 1 service(s) - Ctrl-C to stop
260822 16:55:27.740 started: version=0.2.0 pid=1019740 config=/home/you/.config/afkd/daemon.afk
260822 16:55:27.740 loaded: armed=welcome parked=(none)
260822 16:55:27.740 [welcome] on_run
260822 16:55:27.740 [welcome]   $ echo 'afkd is installed and running. …'
260822 16:55:27.741 service welcome: armed
260822 16:55:35.392 signal: SIGINT
Interrupt received: stopping after current work. Press interrupt again to force quit.
260822 16:55:35.393 service welcome: stopped
260822 16:55:35.395 exited: reason=graceful code=0
```

The first line is the plan — one per configured service, naming its trigger kind
and where it works. A run is its own line, `on_run`, and every line indented under it
is one step: what started, with its failure beneath it if it failed. `armed` means the
trigger is now watching; `graceful` means the interrupt drained the in-flight work
rather than killing it.

### The dashboard

Leave that daemon running and open a second terminal. `afk top` attaches a live
board to it — one row per service, with its state, its trigger, how long since it
last spoke and when it runs next:

```text
afkd 0.2.0 · ● Running 6s · 1 up                                                       0 tok · $0.00
CPU ▁▁▁▂▂▂▃▃▃▃▃▃▃  34% · Mem ▃▃▃▃▃▃▃▃▃▃▃▃▃ 5.9G/16G · Net ↓▁▁▁▁▂▅▅▆▆▆▅▆ 1.4M/s ↑▁▁▁▁▁▂▂▂▂▂▂▂ 620k/s

Service      State                 Trigger            Last Activity   Next Run
◇ welcome    ● Idle                Every 1h                            59m 53s

 t  run now    o  output    Enter  peek    x  stop    ?  help
```

`Last Activity` is blank because this service has not run yet — the `interval`
is the gap *between* runs, so the first heartbeat is an hour away. The header
counts tokens and dollars across every agent the daemon has run.

`q` detaches; the daemon keeps running. The footer shows the five keys reached for
most: `t` runs the selected service now, `o` opens its run view (the log and the
collapsible run tree), `Enter` peeks at it, `x` stops it, and `?` lists every key,
among them `s`, which starts it again.

The board does not have to be on this machine: a daemon configured to listen is
named by an `@host[:port]` target, so `afk @orion top` watches the one on
`orion` ([CLI reference](cli.md#options)).

### Check an edit before you trust it

Check every edit to the config **offline**, with no network and no daemon:

```sh
afk validate                         # does it load and construct?
afk doctor                           # …and can this host actually run it?
```

`validate` answers with a verdict and, when something is wrong, one card per fault
naming the file, line and column, the line itself, and a hint:

```text
daemon.afk:49:13: error: unknown name "yes"
  autostart yes
            ^^^
  hint: did you mean "true"?
✗ /home/you/.config/afkd/daemon.afk: invalid — 1 error
```

`doctor` adds the host half: one row per thing your config actually needs, and a
last `memory` row saying what each run is capped at. The seeded `welcome` service
needs nothing else, so it reports `✓ ready — 1 of 1 checks passed`. Add an agent
and a jail policy and the rows appear:

```text
✓ claude  2.1.223 (Claude Code)
✓ jail    repo_only  → confinable on this host
✓ memory  each run capped at 15.6G of memory and 4G of swap by default

✓ ready — 3 of 3 checks passed
```

On a box that has neither, the same config reports the gap instead — and exits
`3`, not `1`, because the config is fine and the *host* is not provisioned:

```text
✗ claude  `claude` was not found on PATH
✗ jail    repo_only  → no confinement backend on this host
✓ memory  runs are not capped: afkd is not running in a systemd unit (/)

✗ not ready — 1 of 3 checks passed (2 failed: claude, jail/repo_only)
```

Neither command starts the supervisor, so both are safe to run from an editor
hook or a pre-commit script.

---

## Add a service of your own

Leave `afkd` running, or start it again, and work in a second terminal. Add this at
the end of `~/.config/afkd/daemon.afk`, whose top already imports `svc:interval`:

<!-- validate: decl -->
```afk
clock :: service(interval) {
  every 1m

  on_run proc(_run) {
    $ date +%T >> ~/clock.txt
  }
}
```

Every minute, this service adds the time to `clock.txt` in your home directory.

Check the edit:

```sh
afk validate
```

```text
✓ /home/you/.config/afkd/daemon.afk: valid
```

Load it into the running daemon:

```sh
afk reload
```

```text
Config reloaded · 1 added
```

Run it at once, without waiting out the minute:

```sh
afk run clock
```

```text
clock: run started
```

The daemon's terminal shows the run:

```text
261227 17:02:11.482 [clock]   on_run
261227 17:02:11.482 [clock]     $ date +%T >> ~/clock.txt
```

Then read what it wrote:

```sh
cat ~/clock.txt
```

```text
17:02:11
```

The service now also runs by itself, a minute after each run ends, for as long as the
daemon runs, so the file keeps growing.

---

## Where next

- **[Concepts](concepts.md)** — what a service, a trigger, a run, an agent and a
  jail actually are, and how they fit together. Read this before the grammar.
- **[Language guide](language/guide.md)** — write a service and grow it:
  triggers, commands, agents, procs, structs, jails, parallel work, failures,
  packages, plugins and a tracker pipeline, and the conventions, one complete config per
  chapter, then scripts.
- **[Configuration reference](configuration.md)** — every key, trigger kind,
  jail axis and skill, with the defaults afkd assumes.
- **[CLI reference](cli.md)** — the six commands, their arguments, the options,
  where afkd keeps its files, and the exit codes.
- **[Glossary](glossary.md)** — one canonical word per concept, and the
  deliberate overloads to not confuse them with.

Then copy a working config out of the gallery — each one is a single lesson:

- [`02-interval-job`](../examples/gallery/02-interval-job/) — the
  simplest possible scheduled service.
- [`05-watch-rebuild`](../examples/gallery/05-watch-rebuild/) — an
  `fswatch` trigger: rebuild the moment a file changes.
- [`06-jail`](../examples/gallery/06-jail/) — one confinement
  policy, applied to a `jailed` block and to a whole service.
- [Issue trackers](configuration.md#issue-trackers) — a card on a board becomes a
  run: install a tracker plugin.
