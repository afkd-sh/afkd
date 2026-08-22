# CLI reference

Every command the `afkd` binary answers to, what each one prints, where it keeps
its files, and the exit code it returns.

Running is the **default action**: a bare `afkd` supervises, and there is no `run`
subcommand. Everything else is a named command word, and help is the ordinary
`-h` / `--help` flag rather than a command. The first bare word decides: a word
afkd recognises is the command, and anything else is a config path for the
implicit run — so `afkd ./validate` runs a file called `validate` rather than
validating.

New here? [Getting started](getting-started.md) walks the install and the first
run; this page is the reference.

---

## The commands

| Invocation | Takes | What it does |
|---|---|---|
| `afkd [PATH]` | an optional config path | Supervises the services, headlessly. The default action, and the only mode that seeds a missing config. |
| `afkd validate [PATH]` | an optional config path | Loads and constructs the config offline, then reports. No network, no daemon, no agents. |
| `afkd doctor [PATH]` | an optional config path | `validate`, plus a host-readiness probe: can *this* box run what the config asks for? |
| `afkd status` | nothing | Reports a running daemon's liveness and per-service state, from the on-disk snapshot. |
| `afkd top [<host[:port]>]` | an optional TCP endpoint | Attaches the live dashboard to a running daemon — the local socket, or the given endpoint. |
| `afkd unpack-skills` | nothing | Writes a copy of every bundled skill into your config directory, to read or override. |
| `afkd trace [PATH]` | a run to render | Re-renders a completed run's tree from its persisted trace, offline. |

Where a command takes an optional `PATH` and none is given, afkd uses the default
config (`~/.config/afkd/afkd.conf`). At most one positional argument is accepted:
a second one is a usage error, and so is any positional at all after `status` or
`unpack-skills`, which act on the whole directory rather than one file.

### `afkd [PATH]` — supervise

The working mode. It loads the config, prints one plan line per service, arms
every trigger and stays in the foreground narrating what happens. On a fresh
machine with no config it seeds one first. Abridged, and with the `welcome`
service's one long echo elided at `…`:

```text
welcome - interval trigger, in /tmp
260822 16:55:27.740 socket bound: path=/home/you/.local/state/afkd/sock
afkd: supervising 1 service(s) - Ctrl-C to stop
260822 16:55:27.741 [welcome] [OK] run_cmd: echo 'afkd is installed and running. …' (exit 0, 0ms)
260822 16:55:27.741 service welcome: armed
```

An interrupt (`Ctrl-C`, or `SIGTERM` under a service manager) begins a graceful
drain: in-flight work finishes, then the process exits `0`. A **second** interrupt
forces the quit instead and exits `130`. `SIGHUP` hot-reloads the config in place.

This is the only mode that writes: the run lock, the control socket, the daemon
log, and one directory per run.

### `afkd validate [PATH]` — check a config offline

Loads and constructs the config through both layers and discards the result. A
clean config prints a one-line verdict, and — when the config pulls in other files
— the closure it actually covered:

```text
✓ /home/you/.config/afkd/afkd.conf: valid
```

A broken one prints an aligned card, one row per fault, naming the file, the line,
the problem and a one-line fix, followed by a counted verdict:

```text
✗ /home/you/.config/afkd/afkd.conf:4  `autostart` `mabye` is not a boolean  → Use yes/no/true/false
✗ /home/you/.config/afkd/afkd.conf: invalid — 1 error, 0 warnings
```

Findings go to stderr and the verdict to stdout, so a script can keep the two
apart. Unknown keys are rejected with a "did you mean …?" hint rather than
silently ignored. Exit `0` when valid, `1` when not.

### `afkd doctor [PATH]` — check the host

Everything `validate` does, plus one readiness row per thing the config actually
needs: a worker CLI that must be on `PATH`, a sandbox policy that must be
confinable, a skill that must resolve. A config that needs nothing gets an honest
`0 of 0`.

```text
✓ claude   2.1.223 (Claude Code)
✓ sandbox  repo_only  → confinable on this host

✓ ready — 2 of 2 checks passed
```

```text
✗ claude   `claude` was not found on PATH
✗ sandbox  repo_only  → no confinement backend on this host

✗ not ready — 0 of 2 checks passed (2 failed: claude, sandbox/repo_only)
```

An invalid config still exits `1` here — `doctor` never reports on a config it
could not build. A *valid* config on an unready host exits `3`, deliberately
distinct, so automation can route "fix your config" and "provision your box" to
different people.

### `afkd status` — is a daemon running?

A one-shot read of the per-home status snapshot and the run lock. It loads no
config and starts nothing.

```text
afkd: running (pid 1019044, up 1s) · 0 tok · $0.00
  build_docs           idle      fires 0  fail 0
```

With no daemon on this state directory it says so — and exits `1`, so
`afkd status && …` gates on liveness:

```text
afkd: not running (last seen 5s ago) · 0 tok · $0.00
  welcome              stopped   fires 0  fail 0
```

### `afkd top [<host[:port]>]` — the live dashboard

Attaches a full-screen TUI to a running daemon and drives it: one row per service
with its state, trigger, last activity and next run, plus a per-service run view
with the log and the collapsible run tree.

```text
afkd 0.1.509 · ● Running 6s · 1 up                                                     0 tok · $0.00

Service      State                 Trigger            Last Activity   Next Run
🔹 welcome   ● Idle                Every 1h                            59m 53s

s start  t trigger    o output  Enter peek    g/G first/last  / find    Ctrl+R reload  q quit
x stop   r restart    i info                  v grouped                 ? help
```

With no argument it attaches over the local control socket (or whatever the
config's `top` block names). Given a `host:port` it attaches over TCP instead —
the port defaults to `8788`, and the daemon must have been configured to listen
with a `bind` block:

```sh
afkd top 10.0.0.4:8787
```

`q` detaches and leaves the daemon running. Every binding shown in the footer is
rebindable through a [`keys` block](configuration.md#keybindings-the-keys-block).
Exits `1` if no daemon is reachable.

### `afkd unpack-skills` — copy the bundled skills out

The skills afkd ships are compiled into the binary and used from there. This
writes a copy of the whole set into your config directory so you can read or
override them:

```text
Unpacked 5 bundled skills into /home/you/.config/afkd/skills
```

It has clone semantics, not merge semantics: it refuses rather than overwrite when
that directory already holds skills. Takes no arguments.

### `afkd trace [PATH]` — re-render a past run

Every fire persists a `trace.jsonl` beside its `run.log`. This reads one back and
prints the run tree, with no daemon and no socket involved — the same tree the
dashboard's run view draws, for a run that finished days ago.

```sh
afkd trace build_docs/260822-165218   # <service>/<run>
afkd trace path/to/run                # a run directory
afkd trace path/to/run/trace.jsonl    # the file itself
```

```text
⊟ ⊘︎ test ! -f done.marker                                                                    0.0s  ✓︎
├─ ⚙︎ mkdir -p out                                                                    0 ln    0.0s  ✓︎
├─ ⊟ ∥︎ in_parallel                                                                           0.0s  ✓︎
│  ├─ ⚙︎ echo one > out/a.txt                                                         0 ln    0.0s  ✓︎
│  └─ ⚙︎ echo two > out/b.txt                                                         0 ln    0.0s  ✓︎
├─ ⊟ 🌀 times 2/2                                                                            0.0s  ✓︎
│  ├─ ⚙︎ echo tick                                                                    1 ln    0.0s  ✓︎
│  └─ ⚙︎ echo tick                                                                    1 ln    0.0s  ✓︎
└─ ⚙︎ touch done.marker                                                               0 ln    0.0s  ✓︎
```

The tree lays out to a **fixed 100 columns** rather than the terminal's width, so
the `OUT` / `TOOK` rail on the right is always there and two dumps of the same run
are byte-identical. It is an offline inspector, not a reflowing live view — for
that, open the same run in `afkd top`.

Given no argument at all it prints a usage line and exits `2` — it has to be told
which run. A target that resolves to nothing exits `1`.

---

## Options

| Option | Where | What it does |
|---|---|---|
| `--log-format console\|json` | the bare run only | Format for afkd's **own** records — the console stream and the daemon log. `console` is the default; `json` emits one object per line, for a journal. Child output is passed through unchanged either way, so a run log is unaffected. |
| `--managed` | the bare run only | Marks the daemon as running under a process manager, which lets it sweep its own control group at exit. The packaged systemd unit sets it; never type it by hand. |
| `-h`, `--help` | anywhere | Prints the usage screen and exits `0`. |
| `-V`, `--version` | anywhere | Prints the bare version string and exits `0`. |

The two run-only options are exactly that: given alongside a command word they are
unrecognised input, refused by name. Any unknown switch is refused the same way,
even when the rest of the invocation is valid:

```text
afkd: refusing unrecognized input: --bogus
```

---

## Where afkd keeps its files

afkd splits its files across two XDG base directories:

| Family | Directory | Holds |
|---|---|---|
| **config** | `$XDG_CONFIG_HOME/afkd`, else `~/.config/afkd` | `afkd.conf`, any fragments it `include`s, and your own `skills/` |
| **state** | `$XDG_STATE_HOME/afkd`, else `~/.local/state/afkd` | the run lock, the control socket, `status.json`, `claims.json`, `due.json`, `codex-sessions.json`, `daemon.log`, and the run corpus under `runs/<service>/<run>/` |

The run corpus is transcript history, which is what the XDG spec files under
state. To put it on another disk on its own, point
[`runs_dir`](configuration.md#top-level-shape) at one.

Setting **`$AFKD_HOME`** to an absolute path collapses both families into that one
directory, used verbatim — it names afkd's own directory, not a `$HOME` stand-in —
and wins over both the `$XDG_*` variables and `$HOME`. That is the knob the
packaged unit uses, and the one a test suite running several daemons under one
user reaches for. A relative or blank value of any of these counts as unset.

Only one daemon may own a given **state** directory at a time, whatever config it
loads: a second one refuses on the lock.

---

## Exit codes

| Code | Meaning |
|---|---|
| `0` | Success — a clean validate, a ready host, a reachable daemon, or a run that drained gracefully. |
| `1` | Failure — the config did not load or construct, a daemon could not be reached, a trace could not be read, or an unexpected fault escaped. |
| `2` | Usage error — an unknown switch, a surplus positional, a run-only option behind a command word, or a `trace` with nothing to render. |
| `3` | Host not ready — `doctor` only: the config is valid, but a readiness probe failed or could not be determined. |
| `130` | Forced quit — a second interrupt during the drain. |

---

## See also

- [Getting started](getting-started.md) — install, first run, and where to go next.
- [Concepts](concepts.md) — service, trigger, run, agent, sandbox, daemon.
- [Configuration / DSL reference](configuration.md) — the config vocabulary.
- [Glossary](glossary.md) — one canonical word per concept.
