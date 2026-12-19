# CLI reference

Every command the `afk` and `afkd` binaries answer to, what each one prints, where
afkd keeps its files, and the exit code each returns. `afk` takes every command a person
types: the verbs, scripts, `--install` and the `@host` target. `afkd` takes the daemon's
own words alone: `afkd [PATH]` with `--log-format`, and the helpers it starts itself.

Supervising is the daemon's **default action**: a bare `afkd` supervises, and `afk run
SERVICE` runs one service once on a daemon that already is. Everything `afk` takes is a
named command word, and help is the ordinary `-h` / `--help` flag rather than a
command. The first bare word decides: a word
afk recognises is the command, and anything else is a file, so `afk ./validate` runs a
file called `validate` rather than validating. When that first word names a script, a
file with a `main` proc, afk runs it once and hands it every word after it. A config
path is the daemon's: `afkd [PATH]`.

New here? [Getting started](getting-started.md) walks the install and the first
run; this page is the reference.

---

## afk and afkd

Two binaries are built from the one source tree and installed side by side, so a person
types `afk` and the machine runs `afkd`:

| Binary | Takes | Is for |
|---|---|---|
| `afk` | every command, script, `--install` and `@host` target | what a person types: `afk validate`, `afk top`, `afk @orion stop web`, `afk build.afk` |
| `afkd` | `afkd [PATH]`, `--log-format`, `tool-proxy` and the `jail-*` helpers | the daemon, and the helpers it starts itself: not run by hand |

- **afk is the command line.** Every verb in this page, a script's path and its
  arguments, `--install FILE` and the `@host[:port]` target are afk's, as is a script's
  `#!/usr/bin/env afk` line.
- **afkd is the daemon.** `afkd [PATH]` supervises the config headlessly, and
  `--log-format` sets the format of its own records. `tool-proxy` and the `jail-*`
  helpers are programs it starts for an agent's tools and a jail, not commands.
- **afkd refuses an afk word.** A verb, `--install` or an `@host` target typed to afkd
  exits `2` and names the afk command to type instead, as `afk <word>`: a refusal and
  not an alias, so a script that types the wrong binary fails loudly rather than
  working by accident.
- **The pair is one product.** A release ships both binaries and an
  `afkd-<arch>-linux.tar.gz` archive holding both, and `afk self-update`,
  `cargo xtask install`, `afk self-uninstall` and the systemd unit handle the two together,
  at one version. Building the `crates/cli` package from source yields both.

---

## The commands

| Invocation | Takes | What it does |
|---|---|---|
| `afkd [PATH]` | an optional config path | Supervises the services, headlessly. The default action, and the only mode that seeds a missing config. |
| `afk FILE [ARGS...]` | a script, then its arguments | Runs a script once, in the foreground, with no daemon: a `.afk` file with a `main` proc. Stdout is what the script prints and stderr only what went wrong; `-v` before the path adds afk's narration. Any service it declares is skipped, and `afk lint` names it. |
| `afk --install FILE` | one `.afk` file | Copies the file into the daemon's config folder, validates the config with it there, reloads a running daemon, whose reload starts the file's services, and prints each one's arm. |
| `afk validate [PATH]` | an optional config path | Loads and constructs the config offline, then reports. No agents. With an `@host` target, asks that daemon whether the config on *its* disk still loads — the dry run a reload is not. |
| `afk doctor [PATH]` | an optional config path | `validate`, plus a host-readiness probe: can this box run what the config asks for? With an `@host` target, can *that* daemon's box still run *its* config? |
| `afk lint [PATH]` | an optional config path | `validate`, then the lint rules over the config and every file it loads. Local files only. |
| `afk test [PATH] [NAME…]` | an optional config path, then optional test names | Runs the tests of the config's packages, its `test "name" { … }` blocks and `_test.afk` files, or those whose name holds a `NAME`. Prints a line a test, then the totals; with `--update`, also writes each `inspect`'s missing or changed `want` into its file. Local files only. |
| `afk doc [PATH] PACKAGE [NAME]` | an optional config path, a package, an optional name | Shows what a package declares, one entry for each name, or one name in full: the std packages, the installed plugins and the config's own packages. Local only. |
| `afk status` | nothing | Reports a daemon's liveness and per-service state — the local on-disk snapshot, or the daemon an `@host` target names. |
| `afk runs [SERVICE]` | an optional service | Lists which runs are on a daemon's disk and how each went, newest first — the pair to hand `afk trace`. |
| `afk top` | nothing | Attaches the live dashboard to a running daemon — the local socket, or the daemon an `@host` target names. |
| `afk plugins` | nothing | Lists the plugins installed under your config directory — name, version, shape, the kinds each provides, and where it came from. |
| `afk install SOURCE` | a name, a path or a URL | Fetches a plugin from a local path, a git URL, a tarball URL, or a name — flat or scoped `@scope/leaf` — looked up in afkd's published index, validates it, and places it under your config directory. |
| `afk update [NAME]` | an optional plugin name | Re-resolves installed plugins' recorded sources and advances them — one named plugin, or every one of them. Updates your *plugins*, not afkd itself: that is `afk self-update`. |
| `afk uninstall NAME` | one plugin name | Removes an installed plugin: its directory under the plugins root, and its state directory. |
| `afk self-uninstall` | nothing | Removes everything afkd left on this machine, asking per item, and keeps your configuration unless told otherwise. |
| `afk self-update` | nothing | Replaces this `afk` and the `afkd` beside it, as a pair at one version, with the newest release binaries of their channel, nightly or stable, after checking each checksum. `--nightly` or `--stable` moves them to that channel. |
| `afk trace RUN` | a run or a service to render | Re-renders a run's tree from its trace, offline, whether it has ended or is still running. |
| `afkd tool-proxy SOCKET` | the socket of a tool server | The bridge afkd starts for an agent given procs as tools: its CLI runs it as an MCP server. Not one you run by hand. |
| `afkd jail-net NETWORK -- PROGRAM…` | a jail's network and what it runs | The launcher every jail starts through: it raises the network walls and runs the program behind them. Not one you run by hand. |
| `afkd jail-connect HOST PORT` | a listed name and port | The bridge a confined `ssh` reaches a listed name through, as its `ProxyCommand`. Not one you run by hand. |
| `afkd jail-eval SETUP…` | a jail's setup | The process a jail's code runs in: the daemon starts it under the jail's confinement and sends it the block over a socket. Not one you run by hand. |
| `afk start SERVICE` | one service name | Re-arms a stopped service on a running daemon, and reports what happened. |
| `afk stop SERVICE` | one service name | Parks a service, draining whatever it has in flight. |
| `afk restart SERVICE` | one service name | Drains a service and re-arms it, in one command. |
| `afk run SERVICE` | one service name | Runs an armed service now, once. |
| `afk stop --abandon SERVICE` | one service name | Abandons a service wedged in a stop. |
| `afk reload` | nothing | Asks a daemon to re-read *its own* config and apply it, then reports whether it went live. |
| `afk queue [LANE] [CAPACITY]` | an optional lane, an optional capacity | Lists a daemon's queue lanes, reads one lane's capacity, or sets it for as long as the daemon lives. |
| `afk fmt [PATH...]` | files, directories, or `-` | Rewrites `.afk` files in the one canonical style, in place; with `--check`, only lists the ones that would change. |
| `afk cloud` | nothing | Says which organization on app.afkd.sh this machine is joined to, as which machine and in which configurations, and what its daemon runs, or that it runs its own files. |
| `afk cloud join [--key KEY]` | an optional join key | Joins this machine to an organization, by a link a person opens or with the organization's join key. |
| `afk cloud leave` | nothing | Takes this machine out of its organization and deletes its credential. |

Where a command takes an optional `PATH` and none is given, afkd uses the default
config (`~/.config/afkd/daemon.afk`), `doc` apart. At most one positional argument is accepted:
a second one is a usage error, and so is any positional at all after `status`,
`top`, `plugins`, `reload`, `self-uninstall` or `self-update`, which act on the whole directory or on
a named daemon rather than on one file. `runs` takes one optional positional too, but a
*service* rather than a file — omit it and every service with runs is listed. The
five *service* control verbs take one positional too, but a **required** one — the
service to act on, spelled the way the daemon knows it (`package.service` for one in a
package other than `main`) — and omitting it is a usage error.
`reload` is the odd one out: it acts on the config the daemon already holds, so it
names neither a service nor a file.
`queue` takes **two** positionals, both optional — a lane
and the capacity to set it to — and a third value there is a usage error like
any other surplus. `fmt`, `test` and `doc` are the other exceptions. `fmt` takes **any
number** of paths, and none at all means the current directory. `test` takes an optional
path, its first word when that ends in `.afk`, then **any number** of test names. `doc` takes an
optional path, then a package, then an optional name: its first word is the path only when
it looks like one, as [`afk doc`](#afk-doc-path-package-name--look-a-name-up) says, and a
word past the name is a usage error. Unlike the other commands, `doc` with no path reads the
**current directory**, not the default config.
The three plugin verbs take the one positional too, and theirs is neither a config
file nor a service: `install` takes a **required**
source, `uninstall` a **required** plugin name, and `update` an optional one — omit it
and every installed plugin is swept. `trace` takes one **required** positional, the run
or the service to render. `tool-proxy` takes one **required** positional, the
socket of the tool server afkd opened for an agent. `cloud` takes one optional positional,
an action word, `join` or `leave`, and nothing beyond it; omit it and `cloud` says which
organization the machine is in.

Every command word is reserved, so a config file that happens to share one of
their names is spelled with a path: `afk ./stop` runs a file called `stop`,
exactly as `afk ./validate` runs one called `validate`.

One argument belongs to the invocation rather than to a command: a value written
`@host[:port]` is the **target**, the daemon to aim at. It can go anywhere in the
line — see [Options](#options) below. One kind of `@…` word is **not** a target: one
holding a `/` is a scoped plugin name (`@scope/leaf`), which a host address never is,
so it is an ordinary argument — and unlike a target it has to come *after* its command
word.

### `afkd [PATH]` — supervise

The working mode. It loads the config, prints one plan line per service, arms
every trigger and stays in the foreground narrating what happens. On a fresh
machine with no config it seeds one first. Abridged, and with the `welcome`
service's one long echo elided at `…`:

```text
welcome - interval trigger, in /tmp
260822 16:55:27.740 socket bound: path=/home/you/.local/state/afkd/sock
afkd: supervising 1 service(s) - Ctrl-C to stop
260822 16:55:27.741 [welcome] on_run
260822 16:55:27.741 [welcome]   $ echo 'afkd is installed and running. …'
260822 16:55:27.741 service welcome: armed
```

A busier run, abridged: an agent works inside a jail and a command fails. `afk top`
renders these very lines, indentation and all.

```text
260701 14:32:01.007 [backlog] on_run(ENG-12)
260701 14:32:01.007 [backlog]   fix_tests()
260701 14:32:01.010 [backlog]     fixer  Make cargo test pass…
260701 14:32:09.380 [backlog]       Read  src/main.rs
260701 14:32:31.742 [backlog]       Bash  cargo test
260701 14:32:41.915 [backlog]       The test fails on the empty case, so I am fixing it.
260701 14:34:50.220 [backlog]     fixer  done in 2m49s, 14 turns, 31.2k tokens, $0.83
260701 14:34:50.221 [backlog]     $ cargo test
260701 14:35:00.930 [backlog]       ✗ cargo test failed: exit status 101
```

Each step of a run is one line, under the proc or scope it ran in, the time and
`[service]` label of the log written once in front: a proc as it was called, a `$` line
as `$ <command>`, an agent as its name and the prompt's first line (an `…` when the
prompt goes on), what it said and the tools it called beneath it, then its end line
with the figures its reply confirmed (`2m49s`, `14 turns`, `31.2k tokens`, `$0.83`). A
step that failed has a `✗ <step> failed: <why>` line beneath it. A line wider than 120
columns ends in `…`.

An interrupt (`Ctrl-C`, or `SIGTERM` under a service manager) begins a graceful
quit: the services stop in bands by their typical run time, slowest first, each band
stopped the way `afk stop` stops one service and waited for before the next, so a
service in a later band keeps working until its band is reached and no run in flight is
cut. A service that keeps a detached process alive stops last, then the process exits
`0`. Each band is named on stderr as it begins (`quit: stopping 30m to 2h - …`). A
**second** interrupt forces the quit instead and exits `130`. `SIGHUP` hot-reloads the
config in place.

This is the only mode that writes: the run lock, the control socket, the daemon
log, and one directory per run.

### `afk FILE [ARGS...]` — run a script

A script is a `.afk` file that declares a `main` proc. When the first word on the
command line names one, after `-v` or `--log-format` if either is given, afkd loads that file alone and runs its `main` once, in the
foreground, in the current directory, then exits. A file that also declares services
still runs this way: each service is skipped, and nothing is printed about it: `afk lint`
reports each one as `skipped-service`. Loaded by the daemon or by `afk validate`, the same file is a daemon config, and its `main` is
never called. There is no daemon, no
lock and no config tree: the folder around the script is never read.

```afk
#!/usr/bin/env afk
import "ai:claude"
import "std:git"

reviewer :: agent(claude) { model "opus" }

main :: proc(args: list[str]) {
  if len(args) == 0 { fail("usage: do_something.afk <branch>") }
  // Run the review on the host, with no jail.
  jailed unconfined {
    with git.worktree(args[0] ?? "HEAD") {
      match ask reviewer("Review this branch and summarise the risks.") {
        Ok(review) => $ echo #{review} > "$AFKD_SCRATCH_DIR/review.md"
        Err(e) => fail("reviewer: #{e.message}")
      }
    }
  }
}
```

```sh
afk ~/Desktop/do_something.afk feature/x     # or ./do_something.afk feature/x
```

- **Arguments.** Every word after the path reaches `main`'s `args` verbatim, including
  words afkd would otherwise read as its own options or a target, `-v` among them. So
  only the script's own options, `-v` and `--log-format`, may come before the path: with
  any other word before it, the line is the supervising mode's, which refuses a script
  with exit `2` and the line to type instead. A script whose `main` takes nothing,
  `main :: proc()`, refuses any word after its path: it exits `1` before its first line
  with `afk: <file> takes no arguments, given <n>`.
- **The `#!` line.** Executing the file runs `afk FILE ARGS...`, so a script with
  `#!/usr/bin/env afk` as its first line and its execute bit set runs on its own.
- **Output.** The commands write to the terminal as from a shell, so stdout holds only
  what the script prints. On stderr afkd writes only what went wrong: each failed step
  with the lines above it, `main`, the procs it ran in and the step itself, then its
  `✗ <step> failed: <why>` line, or for an agent that did not finish its end line,
  `<agent>  failed after 12s: <why>`, which also names a deadline it ran past; an agent's
  own stderr when it did not finish; and the error a failed run ends with. `-v`
  (`--verbose`) adds afkd's narration, every step the run takes as the tree of lines the
  supervising mode writes, with no time and no `[service]` label, cut at the terminal's
  width, and an agent's own lines that are not events.
  `--log-format json` writes each of those lines as one JSON object,
  `{"ts","service","stream","message"}`, with the script's name as its `service` and the
  line, indentation and all, as its `message`; the closing `afk:` lines stay plain text.

  ```text
  $ afk -v test.afk
  main
    add(1, 10)
      ag  Respond with the sum of 1 + 10…
      ag  done in 3.9s, 2 turns, 16.5k tokens, $0.13
  ```
- **The scratch directory.** Each run gets a fresh one under the system's temp
  directory, `afkd/scripts/<script name>/<run id>`, which every command and agent sees
  as `$AFKD_SCRATCH_DIR`. It is removed when the script returns, and kept when it
  fails, its path printed last.
- **Exit codes.** `0` when `main` returns; `1` when the run fails, when it is given
  arguments its `main` does not take, or when the file does not load, which prints
  what `afk validate` prints for it, all of it on stderr, its verdict line too; `130`
  on `Ctrl-C`, after the running command is stopped and every open `with` scope has
  torn down.

Run with no branch, the script above fails at its first line:

```text
$ afk do_something.afk
afk: do_something.afk:11: usage: do_something.afk <branch>
afk: the run's scratch dir is kept: /tmp/afkd/scripts/do_something/261023-113340
```

The language's rules for a script are its own chapter: [Scripts](language/reference.md#18-scripts).

### `afk --install FILE` — hand a file's services to the daemon

Copies `FILE` into the daemon's config folder (`~/.config/afkd`), beside `daemon.afk`,
so its services run in the daemon by their own names. The option comes before the file,
since every word after a script's path is the script's own.

```text
$ afk --install update.afk
installed update.afk as /home/you/.config/afkd/update.afk
Config reloaded · 1 added
update: armed
```

- **Validated in place.** The config is validated with the file there, exactly as
  `afk validate` would. A config that does not validate prints that card, then
  `afk --install: the config does not validate with it, so it was not copied`, and the
  file is taken back out.
- **Never overwrites.** A file of that name already in the folder is refused, and so are
  `daemon.afk` and anything not named `.afk`. Nothing is copied.
- **Reload and start.** A running daemon reloads, and the reload starts each of the file's
  services as it adds it, as the daemon starts them when it boots. `afk --install` waits
  for each one's arm and prints it as `afk start` would, so `afk run update` works at
  once. A service written `autostart false` stays stopped, with a line saying `afk start`
  arms it. With no daemon running, it says so: the services start with the daemon.
- **Its own `main`.** The file joins package main, where each file's `main` is local to
  it, so files that each declare one install side by side.
- **Exit codes.** `0` once the file is in place and the daemon took it; `1` for a refusal,
  or when the reload or a start fails, which keeps the file; `2` with no file.

### `afk validate [PATH]` — check a config offline

Loads and constructs the config through both layers and discards the result. A
clean config prints a one-line verdict, and — when the config pulls in other files
— the closure it actually covered:

```text
✓ /home/you/.config/afkd/daemon.afk: valid
```

A broken one prints one card per fault — the file, line and column, the problem, the
line itself with the fault marked, and a hint — followed by a counted verdict:

```text
daemon.afk:49:13: error: unknown name "yes"
  autostart yes
            ^^^
  hint: did you mean "true"?
✗ /home/you/.config/afkd/daemon.afk: invalid — 1 error
```

Every fault is reported in one pass, not only the first.

`validate` reports only what keeps a config from running. Something that loads and runs
but may be a mistake, such as a model afkd does not know or `day 31`, is a guess, and
[`afk lint`](#afk-lint-path--hold-a-config-to-its-lint-rules) makes it: `validate`,
`doctor`, the daemon's load and a script run print no warning, and none changes their exit
code.

Findings go to stderr and the verdict to stdout, so a script can keep the two
apart. A script run that does not load prints the same card all on stderr, since its
stdout is what the script prints. Unknown keys are rejected with a "did you mean …?"
hint rather than silently ignored. Exit `0` when valid, `1` when not.

Name a daemon with an `@host[:port]` target and the check runs against *that*
machine's disk, over the control wire `afk top` attaches to — so "is the config
sitting on orion right now actually loadable?" is answerable without a shell on
orion:

```sh
afk @orion validate
afk validate @orion:9000    # the target is position-free
```

Nothing is applied: this is the dry run a reload is not. The daemon re-reads its
own file and answers; its running config is untouched whatever the card says. The
card and the verdict are the ones above, byte for byte — one renderer, both
transports — and the exit codes are the same `0` / `1`. A daemon that could not be
reached, or that refused the query, exits `1` with the reason on stderr and prints
no verdict at all, so a script can never read "could not ask" as "invalid".

Two things are deliberately asymmetric with the local check:

- **It answers for the daemon's own config**, never one you name, so
  `afk @orion validate some.afk` is a usage refusal — the client cannot read a
  file on orion, and a served command must not become a file reader for anyone who
  can open the port. The `[PATH]` is the local check's alone.
- **Nothing crosses but the card.** The daemon composes the findings and sends
  those, so its config file itself is never shipped anywhere.

Each query is one bounded read of a small file — no programs run, nothing is
written — so, unlike `doctor`, repeating it needs no cache, no gate and no
concurrency limit. The answer describes the config as it stands **now**, which is
also what a reload would load, and may differ from what the running daemon booted
on.

### `afk doctor [PATH]` — check the host

Everything `validate` does, plus one readiness row per thing the config actually
needs: a worker CLI that must be on `PATH`, a jail policy that must be
confinable, a skill that must resolve. The last row, `memory`, says what each
run is capped at, or why runs are not capped (see [Running under a service
manager](#running-under-a-service-manager)). It never fails the pass. A config
that needs nothing gets just the memory row: `1 of 1`.

```text
✓ claude  2.1.223 (Claude Code)
✓ jail    repo_only  → confinable on this host
✓ memory  each run capped at 15.6G of memory and 4G of swap by default

✓ ready — 3 of 3 checks passed
```

```text
✗ claude  `claude` was not found on PATH
✗ jail    repo_only  → no confinement backend on this host
✓ memory  runs are not capped: afkd is not running in a systemd unit (/)

✗ not ready — 1 of 3 checks passed (2 failed: claude, jail/repo_only)
```

A service of `instances on({…})` gets an `instances` row too, not ready, on a daemon that is
not joined to afkd.sh: `on` places copies by the machine's name in its organization, so a
daemon of its own files runs none of them.

```text
✗ instances  pacer  → on places copies by the machine's name on afkd.sh, and this daemon is not joined, so it runs none of them
```

A jail that sets a `memory` or `swap` ceiling also needs afkd to make a systemd
scope for each run, so its row fails where afkd cannot. A local `afk doctor` is never the
daemon its unit starts, so it cannot tell whether that daemon can. It marks
the row as not determined and points at `afk @host doctor`, which asks the
running daemon.

An invalid config still exits `1` here — `doctor` never reports on a config it
could not build. A *valid* config on an unready host exits `3`, deliberately
distinct, so automation can route "fix your config" and "provision your box" to
different people.

Name a daemon with an `@host[:port]` target and the pass runs on *that* machine,
against the config that daemon loaded, over the control wire `afk top` attaches
to — so "can orion still run its config?" is answerable without a shell on orion:

```sh
afk @orion doctor
afk doctor @orion:9000    # the target is position-free
```

The report is the one above, byte for byte — one renderer, both transports — and
the exit codes are the same `0` / `3`. A daemon that could not be reached, or
that refused the pass, exits `1` with the reason on stderr and prints no report:
"could not ask" and "not ready" are different answers.

Three things are deliberately asymmetric with the local pass:

- **It answers for the daemon's own config**, never one you name, so
  `afk @orion doctor some.afk` is a usage refusal — the client cannot read a
  file on orion. The `[PATH]` is the local pass's alone.
- **The endpoint must be authenticated.** A readiness pass runs real programs, so
  a daemon whose `daemon` block opted out with `password nil` refuses it — while
  still answering `status`, `runs` and `queue` as before. Give the endpoint a real
  `password` in that block and the pass runs.
- **The memory row answers for the process running the pass.** The daemon
  reports whether it can make a scope for each run, found at start, and
  judges each jail's ceiling against that. A local pass makes none, so its
  memory row reads `runs are not capped: only the daemon gives each run a scope of its
  own`, and a jail's ceiling is not determined.

The daemon runs at most one pass at a time and re-reads its config file for each
one, so a query arriving while another is in flight is refused rather than
queued, and the answer describes the config as it stands **now** — which is also
what a reload would load, and may differ from what the running daemon booted on.

### `afk lint [PATH]` — hold a config to its lint rules

Some things a config should keep are not faults: the config loads and runs all the
same, so `afk validate` passes it. `afk lint` checks them. It runs everything
`validate` does first, in the same process. A config `validate` refuses gets
`validate`'s card and its verdict, exits `1`, and no rule runs on it. On a config
that loads, every rule runs: `line-length`, `fmt-marker` and `digit-grouping` over
every file `validate` checked, the main file and every package file it reaches, and
the rest over what the load found in them. `skipped-service` reads the entry file as
`afk FILE` would run it by hand, and `unknown-model` reads each agent of the loaded
config.

| Rule | What it checks |
|---|---|
| `line-length` | No line is longer than 100 characters. |
| `fmt-marker` | Every `// fmt: off` and `// fmt: on` sits where `afk fmt` reads it, and each `// fmt: on` ends a `// fmt: off`. |
| `digit-grouping` | A number of five or more digits before any `.` groups them with `_`, as in `20_000`. |
| `struct-constant-body` | A top-level constant of a struct is written as a settings body, not a struct literal. |
| `unused-value` | A call's value, other than a result, is used, or dropped on purpose with `_ =`. |
| `never-runs` | No statement follows one that ends every path. |
| `needless-return` | No proc ends its body, or a branch or arm that ends it, on a return that afk fmt takes out. |
| `sh-duplicates-std` | No `sh` or `exec` command does what a std call does. |
| `split-duplicates-lines` | No `str.split` cuts a text at a literal `"\n"` or `"\r\n"`, which `str.lines` does. |
| `push-loop` | No list is built by `list.push` in a `for` where one `list.map` or `list.filter` call gives it. |
| `rebuilt-arm` | No `match` arm takes a member apart only to build the same value again, where a last `<name> => <name>` arm gives it back. |
| `sh-interpolation` | No `sh` command holds a `#{…}` of a value not known from the source to be safe, written in the call or given to a local the call runs. |
| `redundant-as` | No `as` renames an import to the name it binds without it. |
| `too-many-positionals` | A proc declares at most three positional parameters; the rest are named-only. |
| `too-many-returns` | A proc returns at most two values; more are one struct. |
| `too-many-lines` | A proc body is at most 100 lines, blank and comment lines not counted. |
| `unused-mut` | Every name declared `mut` is changed in its scope. |
| `unused-parameter` | Every parameter of a proc, a slot and `main` is read in its body. |
| `unused-declaration` | Every constant, proc, struct, enum, type alias, jail and queue is named outside its own body. |
| `unused-import` | Every import is named in its file, or loads a package that declares a service. |
| `proc-reads-no-locals` | A proc written inline after `:=` reads a local or parameter of the code around it. |
| `proc-description` | A described proc has an item for each parameter and a Returns paragraph when it returns a value, in order. |
| `scratch-dir-bound` | No jail lists the run's scratch dir, which every jail binds. |
| `work-dir-unbound` | A jailed service's `work_dir` is under a path its jail binds. |
| `paused-queue` | No queue is declared at capacity 0, which pauses it. |
| `instances-pool` | An `instances` pool of more than one copy is on a service that claims work, on a lane that admits more than one run. |
| `monthly-day` | No `monthly` day is one some months lack: a day past 28 or a fifth weekday. |
| `short-webhook-secret` | Every webhook `secret` is at least 32 characters long. |
| `password-nil` | No `daemon` block binds its TCP endpoint unauthenticated with `password nil`. |
| `unknown-skill` | Every skill an agent names is provided by an installed plugin. |
| `unread-file` | Every plugin config file is read by an installed plugin with a config schema. |
| `skipped-service` | A file with a `main` proc declares no service, which running it by hand skips. |
| `unknown-model` | Every agent's `model` is one its worker knows, for a worker whose models afkd lists. |

A line is counted in characters, not bytes, and without its line ending, so a line
of 100 `å` passes and a CRLF file counts as an LF one. Code, strings, prose blocks
and comments count alike.

A local, a loop variable or a name a `match` arm binds that nothing reads is no lint
finding but a load error, as a call's `result` that nothing reads is: `afk validate`
refuses the config. `unused-parameter` is the warning `afk validate` prints too. Each
names the unread name and hints `rename it _x if it is unread on purpose`, and a
name that starts with `_` is never reported. A `~` named-only parameter is exempt, since
its name is part of its proc's type, and a `mut` parameter the proc writes or passes on
with `mut` counts as read. A script's `main` that never reads `args` is hinted to drop
it: `main :: proc()`.

`unused-declaration` reads the whole loaded config: a name counts as named when any file
the load reached, a test file included, writes it bare in its own package or qualified
from another, in code, a type, a service setting, a default value or another declaration,
and a use only inside a declaration's own body, a proc that calls itself, does not count.
Its finding hints `remove it, or name it where it is meant to be used`. A service, a
`main` proc, the `daemon` block, an agent and what a conf pack declares are never
reported.

`unused-import` reads one file at a time, since imports are per file: an import counts as
used only by the file that holds it, by its `as` name when it is renamed, so a file that
imports `std:fs` for nothing is reported though another file of its package calls
`fs.write_file`. The finding names the import as its file would use it, `fs is imported
but never used`, and hints at the line: `remove the line import "std:fs"`. The site's
checker and a doc block's check show it too, as they show `unused-value`. An import of a package or conf
pack that declares a service, or whose own imports reach one, is never reported, since
importing loads its services.

`too-many-lines` counts the lines between the braces of a declared proc or a slot
written in place that hold code: a blank line and a line of nothing but a comment are not
counted, and a string counts as the one line it opens on, however many it runs over. A
proc declared inside another counts toward the outer one and is held to 100 on its own.

Each finding is a warning in the same form `validate` prints an error: the file, the
line and the column, the line itself and a caret under what it is about, then any
`note:` and `hint:` lines. For `line-length` the column is the first character past
the limit. The rule's name leads the message. A finding outside the files `validate`
checked, such as a plugin config file nothing reads, prints after them. A verdict follows:

```text
daemon.afk:7:101: warning: line-length: line is 104 characters long, over the limit of 100
    $ rsync --archive --delete --exclude .cache --exclude node_modules ~/projects/ /mnt/backup/projects/
                                                                                                    ^
✗ /home/you/.config/afkd/daemon.afk: 1 finding — 33 rules over 1 file
```

A clean config prints `✓ /home/you/.config/afkd/daemon.afk: no findings — 33
rules over 1 file`. Findings go to stderr and the verdict to stdout, as for `validate`.
Under `--log-format json` each finding is one JSON object per line on stderr, with
the keys `validate` writes. Exit `0` with no finding, `1` when the config does not
load or any rule found something, and `2` for a usage error.

Lint reads this host's files only, so an `@host` target is a usage refusal that
tells you to run it on that host instead. It reads the `_test.afk` files and the test
blocks of the config, which `validate` does not, holds them to the same rules, and
runs none of them.

### `afk test [PATH] [NAME…]` — run a config's tests

A configuration's procs are tested beside the code they test: a `test "rejects a full
stop" { … }` block in any package file, or in a `_test.afk` file next to it, such as
`commits_test.afk` beside `commits.afk`. Every other command skips both, so a test
adds nothing to the configuration and a test file that does not load never breaks
it. `afk test` loads the config at `PATH`, `daemon.afk` by default, with the test
files of every package it loads, and runs every test, or only those whose name holds
one of the `NAME`s. The first word is the `PATH` only when it ends in `.afk`; every
other word is a `NAME`.

A test runs as a proc a constant calls runs at load, so it calls the config's procs,
its constants and the std functions that run at load, and nothing that does more:
a test that calls `sh` or `exec`, or holds a `$` line, an agent or a `with`, is a load
error at the call, naming the test, unless it fakes the commands (below), which makes
`sh`, `exec` and `$` lines its own. A test passes when its body ends, and fails at
its first `fail(…)` or fault.

Each test prints a line, the package column as wide as the widest shown and `main`
for the entry's package, and the totals follow, all on stdout:

```text
ok   main    passes in the daemon file
ok   shared  accepts a multi-line message
FAIL shared  rejects a full stop: a full stop ends the subject (commits_test.afk:12)
2 passed, 1 failed
```

A failure names the file and line of the statement that stopped the test, relative to
its package's directory when it is in it. Exit `0` when every selected test passes,
none selected included, and `1` when a test fails or the config does not load: a
config that does not load gets `validate`'s card and its verdict, and no test runs.
`2` is a usage error. Tests read this host's files only, so an `@host` target and
`--log-format` are usage refusals.

A test compares a value with what it should be by writing the value out as source,
`inspect(x, want="…")`. `inspect` writes `x` as afk source on one line, `[ "a", "b" ]`, or
`Commit_Message{ subject: "fix: x", body: "" }` for a struct, its fields in the order the
struct declares them and its name as the test's package writes it, and the test fails
when that text is not `want`, showing both:

```text
FAIL shared  rejects a full stop: inspect got [ "a" ], want [ "a", "b" ] (commits_test.afk:12)
```

An `inspect` with no `want` fails its test, `inspect has no want yet, run afk test
--update`. Only a test may call `inspect`, directly in its own body: anywhere else it is a
load error, `inspect is only for tests`.

`--update` writes the wants in. Each `inspect` of a passing test whose `want` is missing
or is not what it wrote has that `want` written into its file in place, and its test
passes. After the totals, one line a file says how many wants it took, and the exit
codes are the run's: `0` when every selected test passes, `1` when one fails, and `1`
when a file cannot be written.

```text
ok   shared  rejects a full stop
1 passed, 0 failed
updated shared/commits_test.afk: 1 want(s)
```

A test that fails, or stops before its end, writes nothing, and neither does a config
that does not load. A call reached twice, in a loop, must write the same text each time,
or its test fails. When the statement that holds the call stands alone on its
lines, with no comment on them, those lines are laid out as `afk fmt` prints them;
otherwise only the `want`'s text changes, or `want="…"` is added after the call's last
argument. Nothing else in the file changes. Run `afk fmt --check` afterwards, as for
any file.

A fenced block written ```` ```afk test ```` in the `///` description of a top-level
declaration is a test of its package too, named for the declaration and the line of its
opening fence, `check_conventional_commit (commits.afk:62)`. It sees what a test in that
file sees, and `afk test` runs it with the rest. A failure names the line of the comment
that failed, and `--update` fills in its `inspect`s there, changing only the `want`'s
text: a line in a comment is never laid out again. A block left open ends with its comment.
Other fenced blocks in a description are shown and not run.

A test that calls `test.fake_sh(command, answer)`, after `import "std:test"`, is a faked
test: the `sh`, `exec` and `$` lines it reaches, in its body and in the procs it calls,
run nothing and are answered by its fakes. In `command` a `*` is any text, `/` and spaces
included, and every other character is itself; the whole command must match, and the
last fake set that matches answers. `sh` and a `$` line match their text after
interpolation, and `exec` its words joined by single spaces. An `Ok("text")` answers a
command that printed `text` and exited `0`; an `Err({ code: 2, message: "no rule" })`
one that failed, whose `code` is `1`, `message` `exit status <code>` and output `""`
unless the literal says. A command no fake answers fails the test at the line that ran
it, and a `$` line that gets an `Err` fails it as a run would.

`test.fake_http(url, answer)` fakes the network the same way: the `net.http_get`,
`net.http_post` and `net.http_request` calls a faked test reaches, in its body and in the
procs it calls, send nothing and are answered by the last fake whose `url` matches the
whole URL, whatever the call's method, with `*` as in a command. An
`Ok({ status: 200, body: "v2" })` answers with that response, its `headers` `{ }` unless
the literal says, and an `Err({ message: "refused" })` with a `net.Http_Error`. A URL no
fake answers fails the test at the call:

```text
FAIL main  fetches the log: no test.fake_sh answers git status (daemon.afk:14)
FAIL main  stamps: command failed: touch 'marker' (exit status 3) (daemon.afk:9)
FAIL main  reads the latest: no test.fake_http answers https://other.example.com/v2 (daemon.afk:21)
```

`test.fake_fs(files)` gives a faked test a file system of its own, in memory, so the
code it reaches reads and writes no file of the disk. It is a tree rooted at `/`, which is
the current directory, with `/home/test` made, fresh for each test and gone when it ends,
and `files`, a map of paths to text, is written into it in the byte-wise order of the
paths, each file with the directories above it that are missing. Every `fs` call but
`fs.temp_dir` and `fs.lock`, and `path.abs` and `path.home`, which is `/home/test`,
reads and writes it, in the test's body and in the procs it calls, and gives the `Ok`
values and the `fs.Error` messages a real call gives. A logical clock stamps each write,
from 2000-01-01T00:00:00Z, one second a write. A file `files` cannot write fails the
test, `test.fake_fs could not write /d/f: Not a directory (os error 20)`. The three fakes
together, for an `upgrade` that reads the latest version over the network, globs
`/apps/*`, restarts what is behind and rewrites its `VERSION`:

```afk fragment
import "std:fs"
import "std:list"
import "std:net"
import "std:path"
import "std:str"
import "std:test"

upgrade :: proc() -> list[str] {
  mut upgraded: list[str] = []
  mut latest := ""
  if Ok(r) := net.http_get("https://releases.example.com/latest") {
    latest = r.body |> str.trim
  }
  if Ok(apps) := fs.glob("/apps/*") {
    for app in apps {
      file := path.join([app, "VERSION"])
      current := (fs.read_file(file) |> ok ?? "") |> str.trim
      if current != latest {
        name := path.base(app)
        $ systemctl restart app-#{name}
        _ = fs.write_file(file, "#{latest}\n")
        upgraded = upgraded |> list.concat([name])
      }
    }
  }
  upgraded
}

test "an app that is behind is restarted and its version rewritten" {
  test.fake_fs({ "/apps/api/VERSION": "1.2.0\n", "/apps/web/VERSION": "1.3.0\n" })
  test.fake_http("https://releases.example.com/*", Ok({ status: 200, body: "1.3.0" }))
  test.fake_sh("systemctl restart *", Ok(""))
  inspect(fs.glob("/apps/*") |> ok, want="[ \"/apps/api\", \"/apps/web\" ]")
  inspect(upgrade(), want="[ \"api\" ]")
}
```

`afk test -h` prints a screen of its own, the usage, `--update` and the fakes, where
`afk -h` prints the main one; `test.fake_sh`, `test.fake_http` and `test.fake_fs`
anywhere but a test block are a load error, `test.fake_sh is only for tests`,
`test.fake_http is only for tests` and `test.fake_fs is only for tests`.

### `afk doc [PATH] PACKAGE [NAME]` — look a name up

`afk doc` shows what a package offers, so a config is written from what the package
declares rather than from a guess at its name or its arguments. It covers the std packages
(`afkd`, `std:*`, `svc:*` and `ai:*`), the plugins installed on this machine and the config's
own packages, and its text is the reference's and the standard library lexicon's: what
`afk doc list` prints for `list.map` is what §14.24 says of it.

A package is named by its **whole name**, the one it is imported by: `std:list`,
`svc:manual`, `ai:claude`, `@afkd/linear`, a conf pack's install name, a package of the
config by its path, `harbor/webapp`, `main` for the entry's package, and `afkd` for the
runtime's own. It may be named by its **short name**, the part after the `:` or the last `/`,
when no other package has it: `list`, `manual`, `linear`. A whole name is tried first. A short
name two packages share is an error that lists both whole names.

The first word after `doc` is the `PATH` of the config only when it looks like one: it ends in
`.afk`, is `.` or `..`, or starts with `./`, `../` or `/`. A package's import path never does.
`PATH` is a file, or a directory, whose `daemon.afk` is read, and is the current directory by
default, unlike the other commands. A directory without a `daemon.afk` has no config packages,
so `afk doc list` works anywhere, and a config that does not load still has the names it
declares shown.

With a package alone, `afk doc` prints one entry for each name the package declares, in the
order the reference gives them: its signature as it is written in code, then the first line of
its doc, indented four spaces.

```text
$ afk doc list
list.push(mut xs: list[T], x: T)
    adds `x` at the end of the caller's `xs`, as a `mut` argument changes it (§3.7)
list.concat(a: list[T], b: list[T]) -> list[T]
    a new list of the items of `a`, then those of `b`; both are left as they were
…
```

With a name, `afk doc` prints that one declaration in full: a function's signature and doc, its
parameters, what it returns, its errors and the faults that fail the run; an enum with each
member and its doc; a struct with each field, its type, default and doc; a constant with its type
and value; and a service kind with each setting, its type, default and notes, and each slot with
the parameters it is passed.

```text
$ afk doc list map
list.map(xs: list[T], f: proc(x: T) -> U) -> list[U]

each item of `xs` through `f`, in order

Parameters:
  xs: …
  f: …

Returns: …
```

A std function and type are read from the tables the reference is held to, a service kind from
§11, and a config's own declaration from its `///` description (reference §1.2). A plugin's
manifest has no doc text, so its kinds, calls and types show their signatures and what the
manifest holds, and no doc line.

A constant's value is the one the load computes, with the environment as it is. Each text a
plugin struct's `secret` field holds, which a run shows as `***` (reference §13.3), shows as
`***` in a value here too, so `afk doc main WS` never prints a token.

An unknown package or name is an error on stderr, exit `1`, that lists the packages, or the
package's names, and names the nearest one when there is one:

```text
no package lsit, did you mean list
the packages are afkd, fs, git, env, time, …

list has no map_all, did you mean map
list declares push, concat, contains, …
```

A package without a name is a usage line, exit `2`. `doc` reads this host's files only, so an
`@host` target and `--log-format` are usage refusals.

### `afk status` — is a daemon running?

A one-shot read of the per-home status snapshot and the run lock. It starts
nothing and reads no config.

```text
afkd: running (pid 1019044, up 1s) · 0 tok · $0.00
  build_docs           idle      runs 0  fail 0
```

With no daemon on this state directory it says so — and exits `1`, so
`afk status && …` gates on liveness:

```text
afkd: not running (last seen 5s ago) · 0 tok · $0.00
  welcome              stopped   runs 0  fail 0
```

Name a daemon with an `@host[:port]` target and the same report comes off *that*
daemon instead, over the control wire `afk top` attaches to — no ssh, no
full-screen dashboard to read with your eyes:

```sh
afk @orion status
afk status @orion:9000    # the target is position-free
```

The remote report is the same one line per service, with the endpoint on the
header so nothing is silent about which daemon answered:

```text
afkd@orion:8788: running (pid 8123, up 2h14m) · 184320 tok · $4.02
  lunchbox.develop     busy      runs 12  fail 0  run 3h52m  this run 41m03s  $3.10  [claim card]
  noodles.discuss      idle      runs 3  fail 1  run 6m12s  $0.92  last ok 8s ago
```

A run its plugin parked, such as one that asked a person and ended with `fail`, is no
failure: `parked` counts those apart from `runs` and `fail`, and is printed only once
there is one.

```text
  planner              idle      runs 1  fail 0  parked 1  run 41s  last parked 8s ago
```

`run` is the total time of every run since the daemon started, the one in flight
included. A busy service adds `this run`, how long its run in flight has gone,
which is the figure `afk top`'s Busy badge shows. With the daemon not running,
neither figure counts a run that was in flight, so `this run` is not printed.

A service a reload changed while its run was in flight finishes that run on its old config,
and its line says what comes next until it restarts on the new one:

```text
  lunchbox.develop     busy      runs 12  fail 0  run 3h52m  this run 41m03s  [claim card]  restarts on its new config after this run
```

Every relative age in it — the uptime, `this run`, `last ok … ago` — is computed on the
**answering daemon's** clock, so a client whose own clock is hours out still
reads them right. Exit `0` when the daemon answered and `1` when it could not be
reached: the same liveness gate, aimed at another host.

### `afk runs [SERVICE]` — what has this daemon run?

A kept run — a failed one, or every run of a `keep_runs Always` service — keeps its
`trace.jsonl` and `run.log` under `~/.local/state/afkd/runs/<service>/<run>/`. The
`run.log` is written as the run goes: the tree of the run's steps, one line as each
starts, indented under the proc it ran in, an agent's end line, with its time, turns and
cost, and a `✗` line beneath each step that failed. One failing
night of the overview's [`nightly` service](language/overview.md#a-first-program),
abridged to its steps and the failing test:

```text
261018 16:18:25.717 [nightly] on_run
261018 16:18:25.717 [nightly]   $ cargo test
261018 16:18:25.762 [nightly] [cargo] test tests::adds ... FAILED
261018 16:18:25.763 [nightly]     ✗ cargo test failed: exit status 101
261018 16:18:25.763 [nightly]   fixer  Fix it:    Compiling app v0.1.0 (...
261018 16:18:28.765 [nightly]   fixer  done in 3.0s, 14 turns, $0.83
261018 16:18:28.765 [nightly]   $ git commit -am "fix tests"
261018 16:18:28.767 [nightly]   $ git push
```

The runs tree is the durable record of what a daemon has done. `afk runs` reads it
back: which runs are there, how long ago, how long each took, and how each ended.

```text
SERVICE           RUN                            WHEN       TOOK    OUTCOME
lunchbox.develop  260905-101831-card-DW0mkCWQ-1  2h14m ago  18m02s  ok
lunchbox.develop  260905-074410-card-0uVBm0aV-1  5h51m ago  4m19s   failed
lunchbox.develop  260905-071002-card-Ef1Xj2xH-1  6h22m ago  -       unfinished
```

A run ends `ok`, `failed`, `parked` or `stopped`: a run whose plugin parked its unit reads
`parked`, whatever its signal, and a run a stop cut while it waited for a lane or a lock
reads `stopped`, not `failed`.

A run that has not ended reads `unfinished`, or `waiting on <lane>` while one of its
`with queue(…)` blocks waits for a place on that lane.

A run still in flight of a service under the default `keep_runs On_Fail` is not under the
runs tree yet: it runs in `$TMPDIR/afkd/runs/<service>/<run>/`, and `afk runs` lists it
from there. Once it ends it is deleted, or moved onto the runs tree if it failed, so it
lists once. Run a local `afk runs` with the daemon's `$TMPDIR` to see these runs; a
remote one reads the daemon's own.

The `SERVICE` and `RUN` cells concatenate into the argument
[`afk trace`](#afk-trace-run--re-render-a-run) takes, so reading a run's
tree is a copy of two columns:

```sh
afk runs lunchbox.develop
afk trace lunchbox.develop/260905-101831-card-DW0mkCWQ-1
```

Bare, it lists every service that has runs. Given a service it narrows to that one,
named by its identity, `lunchbox.develop` — the one spelling the config, the
dashboard, the `SERVICE` column and the run directory all use. It is also the only
way to name a copy of a pool, such as `develop.2`, which no config lists.

Each service lists its newest **20** runs. A run directory that recorded no run —
a service that armed and never ran, or the lifecycle pass a reload of a jailed
service persists — is not a run and is never listed.

Name a daemon with an `@host[:port]` target and the listing comes off *that*
daemon's disk instead, over the control wire `afk top` attaches to:

```sh
afk @orion runs
afk runs @orion lunchbox.develop    # the target is position-free
```

The remote listing carries one extra header line naming the daemon that answered,
and every age in it is computed on the **answering daemon's** clock, so a client
whose own clock is hours out still reads them right. `afk trace` itself stays
offline and local: `runs` names another host's runs, it does not serve them.

There is never an empty table. A home with no afkd directory, a state directory
with no run corpus, a service afkd has no directory for, a service whose
directories recorded no run, and a daemon that could not be reached each print
their own one-line reason on stderr and exit `1`.

### `afk top` — the live dashboard

Attaches a full-screen TUI to a running daemon and drives it: one row per service
with its state, trigger, last activity and next run, plus a per-service run view
with the log and the collapsible run tree.

```text
afkd 0.2.0 · ● Running 6s · 1 up                                                       0 tok · $0.00
CPU ▁▁▁▂▂▂▃▃▃▃▃▃▃  34% · Mem ▃▃▃▃▃▃▃▃▃▃▃▃▃ 5.9G/16G · Net ↓▁▁▁▁▂▅▅▆▆▆▅▆ 1.4M/s ↑▁▁▁▁▁▂▂▂▂▂▂▂ 620k/s

Service      State                 Trigger            Last Activity   Next Run
◇ welcome    ● Idle                Every 1h                            59m 53s

 t  run now    o  output    Enter  peek    x  stop    ?  help
```

The footer shows the five keys reached for most, each drawn as a badge, and `?`
lists every key.

With no target it attaches over the local control socket. Name a daemon with an
`@host[:port]` target and it attaches over TCP instead — the port defaults to
`8788`, and that daemon must have been configured to listen with `listen` and
`password` in its `daemon` block:

```sh
afk @10.0.0.4:8787 top
```

The target is position-free: `afk top @10.0.0.4:8787` is the same invocation.
It takes an IPv4 or IPv6 address (bracket a v6 that carries a port,
`@[::1]:9000`) or a DNS name.
`top` itself takes no positional, so a bare address after it is a usage error
pointing at the target spelling.

`q` detaches and leaves the daemon running. Exits `1` if no daemon is reachable.
Every key, the mark ladder and the run view are in
[The afk top dashboard](#the-afk-top-dashboard) below.

### The control verbs — drive a daemon from a script

`start`, `stop`, `restart`, `run`, `stop --abandon` and `reload` send the daemon
exactly what the dashboard's `s` / `x` / `r` / `t` / `Ctrl+R` keys send, one command per
invocation, with no TUI. They are what goes in a deploy step, a systemd
`ExecStartPre`, or a `$` line in another service's code:

```sh
afk stop lunchbox.develop            # the local daemon
afk @orion stop lunchbox.develop     # orion:8788
afk @orion:9000 restart noodles.discuss
afk start lunchbox.develop @orion    # the target is position-free
```

The five service verbs each take one service name, named as the daemon names it
(`reload` takes none — it is global). That name addresses the service **and, if it
declares `instances`, every live copy of it** — `bosse` means `bosse.0, bosse.1 …`,
while `bosse.2` means that copy alone. The name is checked against the daemon's own
service list before anything is sent, so a typo is refused rather than silently
doing nothing:

```text
afk stop: no service named lunchbox.develp at /home/you/.local/state/afkd/sock
```

Each prints one line per addressed copy — in family order, whichever copy answered
first — and exits `0` when the daemon did what was asked of every one of them, or had
already done it, and `1` when any line is a failure:

```text
lunchbox.develop: stopped
lunchbox.develop: already stopped
lunchbox.develop: the daemon did not run it (state: stopped)
```

```text
$ afk restart bosse
bosse.0: restarted
bosse.1: restarted
bosse.2: restarting - not armed yet
bosse.3: restarted
```

```text
$ afk stop bosse.2
bosse.2: stopped
```

Repeating a verb is safe: stopping a stopped service, or starting a running one,
says so and exits `0`, the way any service manager behaves. A verb the daemon
considered and declined names the state it declined from, and exits `1`.

A daemon that is quitting still serves `stop`, and serves `start`, `run` and
`restart` for a service whose band of the quit has not been reached. A `start`, `run`
or `restart` of a service the quit has stopped or is stopping is refused, and the verb
exits `1` naming the shutdown:

```text
afk start: The daemon is shutting down
```

The same commands go out from afkd's own code: `afkd.stop("lunchbox.develop",
wait=true, daemon=afkd.connect("orion"))` in a service or a script sends the frames `afk
@orion stop lunchbox.develop` sends, over TCP. Its password is the one the call
writes, and none when it writes none. It never prompts: a gated daemon and no
password is the call's error, naming the endpoint:

```text
afkd.stop: the daemon at orion:8788 requires a password - write one in afkd.connect(…, password=…)
```

See
[`afkd`: services](language/reference.md#146-afkd-services).

### `afk start SERVICE` — re-arm a stopped service

Reports `armed` only once the service's `on_start` has actually **succeeded** —
which is the whole point of the verb over a blind "command sent". A service whose
`on_start` fails prints the fault's own text, naming the file and line of the
statement that failed, and exits `1`:

```text
lunchbox.develop: on_start faulted - /home/you/.config/afkd/lunchbox/lunchbox.afk:8: command failed: docker start lunchbox-mongodb (exit status 1)
```

An `on_start` that is merely slow is not a failure. If it is still running after 30
seconds the verb says so and exits `0` — the daemon accepted the arm and is
working on it:

```text
lunchbox.develop: starting - on_start has not finished
```

So `afk start x && deploy` proceeds on an accepted arm; a script that needs the
stronger guarantee should look for the word `armed` in the output.

### `afk stop SERVICE` — park a service

Drains the run in flight, runs `on_stop`, and parks the service. Reports
`stopped` on the park. A drain that is still running after 30 seconds is reported
in flight, exit `0` — the stop was accepted, and the run is finishing:

```text
lunchbox.develop: draining a run in flight
```

The service stays parked until something starts it: a `stop` survives a reload,
and only a `start`, a `restart` or a daemon restart re-arms it.

### `afk restart SERVICE` — drain and re-arm

`stop` then `start`, decided by the daemon so the two cannot interleave with
anything else. It reports `restarted` once the fresh `on_start` has succeeded, and —
like `start` — an `on_start` fault exits `1` with the fault's text.

An orphan, a service a reload removed while it ran, has no definition left to
re-arm: its restart is a `stop`, and prints a stop's lines.

### `afk run SERVICE` — run it now

Runs an armed service once, now, whatever its trigger says, and it is the only
way to run a `manual` service at all — the shell equivalent of the
dashboard's `t`. It reports `run started` when the run begins:

```text
afk run ops.nightly_backup
```

A service that is stopped, crashed or draining has nothing to run, so the daemon
declines and the verb exits `1`. A service that is already working takes the run
but cannot start it until the run in flight ends, which is reported as
`run delivered - it has not started yet`.

A config file named `run` is spelled `./run`: the bare word is this verb, and
`afk run` with no service is a usage error (exit `2`).

### `afk stop --abandon SERVICE` — abandon a wedged stop

The escape hatch for a service stuck draining because its own work will not stop:
the daemon force-settles it, kills the run's process group — so the run stops at its
next statement rather than carrying on — and leaks the wedged thread rather than
waiting on it. A plain `stop` never cuts a run; this is the only verb that does.
Reports `abandoned`. It is valid **only** on a service that is mid-stop; anywhere
else the daemon declines and it exits `1`.
`--abandon` is a flag on `stop` and nothing else, so it may sit anywhere in the
arguments (`afk stop lunchbox.develop --abandon` is the same invocation).

An abandoned service is poisoned until its leaked thread finally exits, and until
then `start` and `restart` refuse it:

```text
lunchbox.develop: force-abandoned - the daemon will not re-arm it until its thread joins
```

### `afk reload` — re-read a daemon's config

The sixth verb, and the only one that names no service: it asks the daemon to
re-read the config it was started with and apply it — the same cold reload
`SIGHUP` and the dashboard's `Ctrl+R` trigger — and then waits for the answer.

```sh
afk reload                 # the local daemon
afk @orion reload          # orion:8788
```

It prints the one line the dashboard footer flashes, and the exit code says
whether the new config is **live**. A clean apply is `0`:

```text
Config reloaded · 1 added, 1 orphaned
```

A config that did not build is `1`, on stderr, with the loader's own diagnostic —
and the previous config keeps running:

```text
Reload failed · unknown property in service block: bogus_key (line 4) · previous config still active
```

A reload prints no warning: a config that loads is applied, and what may still be a
mistake in it is [`afk lint`](#afk-lint-path--hold-a-config-to-its-lint-rules)'s to
report. A failed reload's diagnostic is the daemon's, about the file on its own disk, so a
reload of a remote daemon reports that host's config, not yours.

That exit code is the whole reason the verb exists. Signalling `SIGHUP` returns the
moment the signal is delivered, long before the reload is even built, so it can only
ever exit `0` — including for a config that is broken. `afk reload` is what a deploy
step should gate on:

```sh
afk reload || { echo "config did not load; the old one is still running" >&2; exit 1; }
```

A reload that changes nothing is not a failure — it exits `0` and says so
(`Config reloaded · no changes`). A daemon that is quitting refuses the reload
and the verb exits `1` naming the shutdown: the restart reads the config anyway.

A reload puts every service on its new config as soon as it can without cutting a run
short. An added service starts as its `autostart` says, as it does when the daemon boots,
so one written `autostart false` stays stopped. A changed running service restarts on
its new recipe at once when it is idle, or waiting at a lane's door before it has claimed
anything; with a run in flight it finishes that run on its old recipe, never stopped or
cut short, and restarts the moment it ends. The line names each one that waits:

```text
Config reloaded · 1 added, 2 changed · lunchbox.develop restarts once its run finishes
```

`afk status` and `afk top`'s 🕸️ mark say the same of it until it restarts. A changed
stopped service stays stopped, on its new recipe, and a removed running service becomes
an orphan: it keeps running, and `afk restart` on it stops it as `afk stop` does. A
rename is a removal plus an addition: the old name's orphan keeps running beside the new
name, which starts as its `autostart` says, until you stop the orphan with `afk stop` (or
`afk restart`). The one thing a reload cannot apply is the `daemon`
block's `listen` and `password` — the daemon holds the endpoint it bound at startup,
and says so in its log rather than changing nothing silently.

### `afk queue [LANE] [CAPACITY]` — read or set a lane's capacity

The seventh verb, and the scripted twin of the dashboard's `+` / `-`: it reads how
many runs a [queue](configuration.md#queues) lane admits at once — its capacity — and
sets it. Three forms, chosen by how much you type:

```sh
afk queue                  # every lane this daemon declares, and its capacity
afk queue ops.heavy        # one lane's current capacity, the number alone
afk queue ops.heavy 3      # set it, and print what the lane ended up at
afk @orion queue ops.heavy 3
```

The listing is one plain row per lane, sorted, with no header — a lane only a
`with queue(…)` block reaches is listed like one a service is on — and a read is the
bare number, so it drops straight into a script:

```text
build      capacity 1
ops.heavy  capacity 3
```

```text
3
```

The set form is **absolute**, never a delta: the daemon is told the capacity to hold,
so two callers in the same second cannot stack. A script that wants one more reads
first and sets the number it computed. It prints the lane and the capacity the lane
ended up at, which is the daemon's own answer rather than the request echoed back:

```text
ops.heavy: capacity 3
```

The change lives in the daemon's **memory**. Nothing is written to the config, so a
restart — or any reload — puts the declared capacity back. That is what makes it the
right instrument for a temporary decision, and what `afkd.set_capacity(...)` does from
a service's own code:

```sh
afk queue build 1                       # hold the build host to one job
trap 'afk queue build 3' EXIT           # and put the lane back, whatever happens
./scripts/deploy.sh
```

Raising the capacity admits a waiting run at once; lowering it never interrupts a run
already going — the runs holding the lane finish, and nothing new is admitted until
the lane is back under the new capacity. Capacity `0` is that taken to its limit: the lane
is **paused**, admitting nothing new at all while the runs already holding it still
finish, and a later number releases every waiter at once.

The lane is spelled the way the *daemon* spells it — the same string the listing
prints, and the same rule the five service verbs state for a service name. The
reads come off the daemon's live registry, not the config file, so a number set here
is what the next read returns.

Every other outcome is a one-line reason on stderr at exit `1`: a read of a lane the
daemon does not declare, a daemon that declares no lane, a set of a lane the daemon does
not have (which is refused, never created), and a daemon that could not be reached. A daemon
that is quitting still takes the number: its lanes keep running work until their
services' band of the quit is reached. A number that is not a whole number from 0 to 32 is a usage error at exit
`2`, refused before anything dials — the daemon would otherwise clamp it and hand
back a capacity nobody asked for:

```text
afk: queue capacity must be a whole number from 0 to 32: afk queue LANE [0-32]
```

### `afk plugins` — what is installed

A service or agent kind, an action, or a [skill](configuration.md#skills), can come
from a plugin installed beside your config rather than from the binary; see
[Writing an afkd plugin](plugins.md) for the author's side of one. This lists what is
there:

```text
afkd: 4 plugins installed
NAME          VERSION  SHAPE      SUPPLIES        SOURCE
@afkd/linear  0.1.0    provider   service linear  https://github.com/afkd-sh/afkd-plugins/releases/download/linear/afkd-linear-{platform}.tar.gz
@local/inbox  0.3.1    conf-pack  skill triage    https://github.com/example/afkd-inbox
@local/notes  1.2.0    conf-pack  —               https://github.com/example/afkd-notes
@local/web    1.0.0    companion  —               /home/you/src/afkd-web
```

The `SHAPE` column is what a plugin *is*: a **provider** supplies kinds and actions, a
**companion** a program the daemon runs alongside itself, and a **conf pack** nothing
but config files. The `SUPPLIES` column is what it actually carries — its kinds and
actions, then any skills it ships, each as a config writes it: `service kanban, service
kanban.pr, agent kanban.fast, action kanban.move_to`. Only a provider fills it with a
kind or an action, but **any** shape may fill it with a skill, since a skill is data. A
plugin that supplies none of them prints `—`.

With nothing installed it says so and exits `0`:

```text
afkd: no plugins installed
```

It reads each plugin's `afkd-plugin.toml` and never runs anything. A directory that
holds no manifest is not a plugin and is passed over in silence. A manifest afkd
cannot read, parse or believe is still installed, so it is **listed** — its version,
shape and supplies are `—`, since afkd believes none of them, and its source is the
`source` line its manifest records, read for that line alone, or `—` — and the header
counts it. Its error is named on stderr and the exit is `1`, because a config whose
meaning depends on what is installed must never quietly mean something else:

```text
afkd: 5 plugins installed, 1 does not load
NAME          VERSION  SHAPE      SUPPLIES        SOURCE
@afkd/linear  0.1.0    provider   service linear  https://github.com/afkd-sh/afkd-plugins/releases/download/linear/afkd-linear-{platform}.tar.gz
@local/inbox  0.3.1    conf-pack  skill triage    https://github.com/example/afkd-inbox
@local/notes  1.2.0    conf-pack  —               https://github.com/example/afkd-notes
@local/web    1.0.0    companion  —               /home/you/src/afkd-web
@local/zed    —        —          —               https://github.com/example/afkd-zed
```

```text
afk plugins: /home/you/.config/afkd/plugins/@local/zed/afkd-plugin.toml: declares plugin protocol 3; this afkd requires manifest v2 (proto = 2)
```

[`afk update`](#afk-update-name--advance-installed-plugins) replaces such a plugin.

Takes no arguments, and no `@host` target — it answers for the machine it runs on.

### `afk install SOURCE` — fetch a plugin and place it

`afk plugins` lists what is installed; this is what puts it there. The source is a
bare name, a local path, a git URL or a `.tar.gz` URL:

```sh
afk install @afkd/linear                                  # a name, via the index
afk install ./afkd-linear                                 # a checkout you already have
afk install https://github.com/example/afkd-linear        # cloned, shallow
afk install https://example.com/afkd-linear-0.3.1.tar.gz  # an archive
```

Installing by name prints what was placed and the source the index resolved it to:

```text
Installed @afkd/linear 0.1.0 (provider) from https://github.com/afkd-sh/afkd-plugins/releases/download/linear/afkd-linear-{platform}.tar.gz
```

**An unscoped plugin is installed in the `@local` scope**: a manifest named `linear` is
placed at `plugins/@local/linear/`, and `afk plugins`, `update` and `uninstall` all name
it `@local/linear` from then on — a config file imports it by that name too. A scoped
plugin keeps its own name. A plugin placed flat at `plugins/linear/` before the `@local`
scope existed keeps loading, and updating, where it is, under its old name; installing
`linear` again beside it is refused as already installed. Two plugins may share a leaf,
such as `@acme/linear` and `@other/linear`.

**On a terminal you watch it happen.** Each step prints a line on stderr as it starts, and
under it a live line that is redrawn in place until the step ends: a filling bar for a
download whose size the server states, and otherwise a spinner beside a timer (a clone) or
a byte count. A clone gets no bar because afkd cannot know how far along it is, and a bar
that guessed would lie. When the step ends its live line stays behind at its final figure:

```text
Resolving @afkd/trello through https://afkd.sh/plugins.json
Downloading https://github.com/afkd-sh/afkd-plugins/releases/download/trello/afkd-trello-x86_64-linux.tar.gz
  ████████████████████████ 100%  1.4 MiB / 1.4 MiB
Installed @afkd/trello 0.6.0 (provider) from https://github.com/afkd-sh/afkd-plugins/releases/download/trello/afkd-trello-{platform}.tar.gz
```

None of it reaches a pipe or a file: with stderr redirected, the confirmation or the fault
is all there is.

`@examples/web_ui`, the companion in this repository, is installed from a checkout by path
— `afk install ./examples/plugins/@examples/web_ui` — and not by name: it is an example that
lives inside this repository, so the index has no entry to answer with. The plugins afkd
provides are listed there, and `afk install <name>` places one by name off the index below.

The source afkd resolved is written into the placed manifest: that is what `afk
update` re-resolves later, and what the `SOURCE` column shows. A local path is
recorded absolute, so a later update does not depend on where you were standing; a
URL is recorded exactly as you typed it. A clone's `.git` is not carried into your
config directory — an update re-fetches rather than pulls.

**A bare name is looked up in the index**, which is one static file this project
publishes at **<https://afkd.sh/plugins.json>**. afkd hosts *names, not code*: the entry
says where its author publishes the plugin, and the fetch goes there. The order is fixed
and is decided before any request is made — something that parses as a URL, or that names
a directory you really have, is used exactly as you typed it and the index is never asked
at all, so an index outage never blocks an install you can spell. Only a **name** is looked
up — a bare word with no leading `.` or `~`, or a scoped `@scope/leaf` pair of them; any
other word carrying a `/` stays a path, so `./afkd-linear` when there is no such directory
is a mistyped path and not a missing plugin. An entry is asked for in an issue on afkd's
repository, and the format is in
[the authoring guide](plugins.md#publishing-a-plugin).

**Being listed is not a review and not an endorsement.** The index is a phone book, not a
gatekeeper: nobody has audited the code an entry points at, and there is still no signing
and no verification (below). What it saves you is looking the URL up, nothing more.

**Four ways a name can fail, and they are four different sentences** — the plugin is not
listed; the index could not be reached; the index could not be read; or the name *is*
listed and the source it names could not be fetched. All four exit `1`, and the last one
names both the plugin and the URL it resolved to, so a listed plugin whose author's host
is down never reads as "no such plugin".

**`update` never comes back to the index.** What it advances is the source recorded in
the placed manifest — for a name-installed plugin, the URL the index resolved to at
install time. So an entry edited afterwards cannot re-point a plugin a daemon is already
running, and an index outage cannot break an update. If a plugin moves to a new home,
`afk uninstall` it and install it by name again. There is one bounded exception, for a
plugin an older afkd installed as source from a tarball URL — its placed manifest still
declares `build`. `update` looks its name up once, and takes the answer only if it names
an archive in that recorded URL's own release directory (the same scheme, host and path up
to the last `/`: for a GitHub release, the same tag); anything else, and the recorded
source is used. A plugin installed from a git URL or a path is never looked up at all.

**It never upgrades.** A plugin already installed under that name is refused, names
`update`, and exits `1`. A plugin can be a running service's trigger provider, and a
silent swap would change what that daemon does as a side effect of a command that
reads like a first install.

**Nothing is built.** afkd never builds a plugin: what the source holds is placed as it
is, so a plugin arrives finished, holding only what it runs, and no toolchain is needed on
your host. A compiled plugin publishes one archive per platform, and its URL carries
`{platform}`, which afkd fills with this host's `<arch>-<os>` (`x86_64-linux`,
`aarch64-linux`) before the download — that URL, placeholder and all, is what is recorded,
so an update asks the same address for this host's next archive. A platform the release
publishes no archive for is refused naming the plugin and the platform, and nothing is
placed:

```text
afk install: `@afkd/trello` publishes no archive for aarch64-macos, this host's platform (GET https://github.com/afkd-sh/afkd-plugins/releases/download/trello/afkd-trello-aarch64-macos.tar.gz answered HTTP 404); nothing was placed
```

A manifest that still declares a `build` line is refused rather than run, by `install` and
`update` alike.

**Nothing is half-placed.** The fetch lands in a staging directory, is validated
there, and reaches your plugins root by a single rename. A fetch that fails and a
manifest afkd cannot believe each abort with a named fault and leave either the previous
plugin or nothing.

**A companion plugin** is run by the **daemon**, not by you, and installing it is its
opt-in: every installed companion runs, and uninstalling it is how to stop it. Its
settings live in their own file beside its install directory,
`plugins/@scope/name.afk`, and with no file it runs on its manifest's defaults:

<!-- validate: companion -->
```conf
// ~/.config/afkd/plugins/@examples/web_ui.afk
port 8770
```

After the install, the next `afkd` (or the next reload) spawns the companion beside the
supervisor, hands it the control socket it just bound and its settings, restarts it if it
dies, and closes its stdin on the way down. `afk install` places **nothing** on your `PATH` —
there is no `afkd-<name>` command and afkd never writes into `~/.local/bin`, so the
install path is never a way to get something executable onto your machine by name. A
git-style subcommand — the binary followed by the plugin's own name — is deliberately not
available either: the first bare word afkd reads is a config path, so typing one would mean
"supervise the file of that name".

If an older afkd left an `afkd-*` symlink in your `~/.local/bin`, it is yours to delete —
`uninstall` no longer looks there. What the settings file may carry, and what the daemon
does when a companion will not stay up, is in
[writing a plugin](plugins.md#companion-plugins-the-control-wire).

**A conf pack** is the third shape, and the one that runs nothing at all: its whole
payload is config files — a service recipe, a jail policy, a set of named agents —
so its manifest declares no kinds and no executable, and one that declares either is
refused naming the contradiction. Nothing is compiled and nothing is
spawned; the files are placed under the plugin's own directory and that is the end of
it. **afkd does not touch your config**: a file loads the pack's package with one
`import "@scope/name"`, which [configuration](configuration.md#conf-packs) spells out.

**Installing is host-local, and there is no remote install.** A target refuses, naming
the rule — and so do `update`, `uninstall` and `plugins`:

```text
afk @orion install @afkd/linear
afk: refusing unrecognized input: @orion
  → install writes this host's own plugins root: run it on that host instead
```

Placing a plugin on another host would change little there on its own: a provider and a
conf pack are armed by *config* — a service naming a kind, an `import` — and a companion
by the next reload, and afkd will not edit a config file it cannot see or reload a daemon
nobody asked it to. You have to reach that host anyway, and once there `afk install` is
one more line. The other half is the security property: an install places a stranger's
executable, so carrying it on the wire would turn a control channel that only starts,
stops, runs and reads into one that fetches arbitrary code onto the host on the daemon's
behalf.

**There is no signing and no verification.** afkd checks no signature, no checksum
and no publisher identity, and a plugin runs with your daemon's privileges. The one
thing between you and a stranger's code is that you typed the source yourself: a daemon
running its own files never installs anything, no config key triggers a fetch, and a reload
never installs. A machine joined to an organization is the one exception: it installs the
plugins its configuration imports ([what a joined machine
runs](#afk-cloud--join-this-machine-to-an-organization)), so joining lets the organization's
members choose what it fetches. Read what you install.

**Bounds.** A clone is given 120 seconds, after which its whole process group is ended
and the install fails saying so. A tarball's body is capped at 64 MiB while it streams,
and an archive member that would be written outside the staging directory refuses the
whole archive.

### `afk update [NAME]` — advance installed plugins

**This updates your plugins, not afkd itself.** A release binary updates itself with
[`afk self-update`](#afk-self-update--replace-afk-and-afkd-with-the-newest-release), and a source
build with a `git pull` and a rebuild — see [getting started](getting-started.md) — while
this verb re-fetches each installed plugin's recorded source and advances it.

With a name it advances that one plugin; with none it sweeps every installed plugin:

```sh
afk update @local/linear   # one plugin
afk update                 # every one of them
```

```text
@local/linear: 0.3.1 → 0.4.0
@local/notify: already current at 1.2.0
1 advanced, 1 already current
```

On a terminal it shows the same progress as
[`afk install`](#afk-install-source--fetch-a-plugin-and-place-it), each step's line led
by the plugin it is for, so a sweep reads plugin by plugin.

Each plugin advances from **its own recorded source** — the path or URL in its placed
manifest — and never from the index, whether it was installed by name or by URL. There are
two exceptions. One is a plugin an older afkd installed as source from a tarball URL, whose
manifest still declares `build`: its name is looked up once, the answer is taken only inside
that URL's own release directory, and it then lands its finished release instead of
building. See [`afk install`](#afk-install-source--fetch-a-plugin-and-place-it) for why,
and for what to do when a plugin moves. The other is a plugin whose manifest cannot be read
at all, which goes through the index by name only when you type that name, as
`afk update NAME`; a bare `afk update` never asks the index for it, as the paragraph on
a plugin whose manifest does not load describes below.

Whether there is anything to advance is decided on the version the fetched manifest
declares. A local checkout you edited without bumping its version is therefore a
no-op success — bump the version, or uninstall and install it again.

**A plugin your config still uses advances only if your config still loads against the
new version.** When a service holds one of its kinds — and, for a worker kind, through
the agent on it that the service reaches — afkd loads your config against the new version
before placing it. With no errors the plugin advances. Otherwise it is
refused, naming each service that holds it and each error the new version would cause —
a kind or setting your config uses that is gone, say, or a setting whose type changed —
and nothing is placed. A running daemon keeps the kinds it loaded with your config, so
run [`afk reload`](#afk-reload--re-read-a-daemons-config) after an update to load your
config against the new version. In the sweep a refusal applies to **that plugin alone**:
it is skipped and named, every other plugin still advances, and the sweep exits `1`. A
plugin that fails — an unreachable source, a manifest afkd cannot believe, one that still
declares `build` — is likewise left exactly as it was while the sweep goes on, and also
exits `1`:

```text
afk update: @local/linear: refused — trigger linear is held by service cards, and 0.4.0 breaks the config: daemon.afk:15:3: error: unknown setting "team" for service(linear)
@local/notify: 1.2.0 → 1.3.0
1 advanced, 1 refused
```

**A plugin whose manifest does not load is replaced, not advanced.** `afk plugins` lists
it with `—` for its version, so there is nothing to compare: any fetched version that
loads takes its place. It is fetched from the `source` its old manifest records, read for
that line alone. When even that cannot be read, the plugin's name goes through the index,
as `afk install NAME` would, but only for `afk update NAME`, where you typed the name. The
fetched tree is checked in staging like any other and swapped in with the same single
rename, the [installed-for mark](#afk-install-source--fetch-a-plugin-and-place-it) kept,
and a tree that does not load either leaves the old directory exactly as it was. A bare
`afk update` sweeps these too, and counts one as advanced when its manifest records a
source it can read:

```text
@local/linear: did not load → 0.4.0
1 advanced
```

A bare `afk update` never asks the index for a plugin whose manifest records no readable
source, since nobody named it: it fails that plugin, leaves it exactly as it was, hints
at the name form, and exits `1`:

```text
afk update: @acme/linear: its manifest records no source afkd can read, and a sweep never asks the index; run `afk update @acme/linear` to fetch it by name through the index
1 failed
```

`install` and `update` agree on what is installed because both go by the plugin's
directory: a plugin whose manifest does not load is still installed, so `afk install`
refuses it with the hint to run `afk update`, and a directory holding no manifest at
all is updated through the index by `afk update NAME`. `afk uninstall` still names only plugins that
load.

So a bare `afk update` exits `0` only when every plugin advanced or was already
current. A name that is not an installed directory is a `1`, with the nearest installed
spelling as a hint (`@local/linear` for a bare `linear`) — and so is a source that has
since renamed itself, which is a *different* plugin rather than a new version of this one:
uninstall the old name and install the new one if that is what the author meant.

### `afk uninstall NAME` — remove an installed plugin

Removes the plugin's directory under the plugins root, which is all afkd ever placed, and
the [state directory](plugins.md#a-directory-that-outlives-the-call) afkd gave its
children, `plugin-state/@scope/name/` under the state directory. Nothing outside those two
is touched — in particular not `~/.local/bin`, which afkd does not write to, and not
another plugin's state. For a scoped plugin it also removes the `@scope` directory the
install created, and the state directory's, but only once nothing else is left in it: a
scope still holding another plugin is left exactly as it was. Where afkd's state directory
cannot be named, the plugin is still removed, and one line on stderr says its state
directory, if it has one, is left.

```sh
afk uninstall @local/linear
```

```text
Uninstalled @local/linear
```

Unlike `update`, it refuses whenever your config still names one of the plugin's kinds,
naming the service that holds it (and, for a worker kind, the agent it reaches), and
exits `1`. Stop that service and take it out of the config first, or point the config at
something else. An unknown name is a `1` too, with the nearest installed spelling as a
hint.

Any plugin is refused the same way while any file of your config still imports it,
whatever its shape: a provider whose actions a proc calls, as much as a conf pack whose
files the import loads. The refusal names each importing file and line, the entry file or
a package file it imports, so the next load never fails on an import of a plugin that is
gone:

```text
afk uninstall: plugin `@local/notes` is still imported by the config — `/home/you/.config/afkd/ops/ops.afk:3` imports `@local/notes`; take the `import` out first, then try again
```

Nothing is removed on a refusal: your config, the plugin and its state directory are left
exactly as they were. Delete the `import` (and whatever uses the plugin) and uninstall
again.

The directory is moved aside and cleared from there, so your plugins root never holds
a half-removed tree.

### `afk self-uninstall` — remove afkd from this machine

Removes everything afkd created, so that afterwards nothing is left but the
configuration you wrote. It is not the plain `uninstall`, which removes one plugin.
It finds, in this order:

1. **run worktrees and `afkd/run/` branches**, one item per repository. The
   repositories are the ones the run history's `trace.jsonl`s record a worktree being cut
   in, plus each configured service's `work_dir`, so this is surveyed before the history
   goes;
2. **run history, logs and daemon state**: the run corpus (and each service's tree
   under a [`runs_dir`](configuration.md#daemon), if the config sets one),
   `daemon.log`, `status.json`, the codex conversations kept in `codex-rollouts/` and the
   other state files;
3. **installed plugins**, their state directories and the install verbs' staging scratch;
4. a **systemd user unit** that runs afkd, with its `wants` links and drop-ins;
5. **runtime files**: the run lock, the control socket, and this home's temp scratch;
6. **the `afk` and `afkd` binaries** beside the running one, unlinked at the very end;
7. **your configuration**, asked last.

On a terminal it lists them with their sizes, then asks once per item. An empty reply
takes the default, which is yes for every item but the unit and your configuration.
Answering yes to everything leaves zero trace of afkd.

```text
afk self-uninstall — what afkd left on this machine:
  1. run worktrees and afkd/run/ branches in /srv/shop (412.0 KiB)
       worktree /srv/shop/.afkd/worktrees/develop/261021-045741 on afkd/run/develop/261021-045741
       branch afkd/run/develop/261021-045741
  2. run history, logs and daemon state (38.2 MiB)
       /home/you/.local/state/afkd/runs
       /home/you/.local/state/afkd/daemon.log
  3. installed plugins (1.2 MiB)
       /home/you/.config/afkd/plugins/@local/linear
       note: removed even where your configuration still uses them — afkd itself is going away
       note: their settings files (plugins/<name>.afk) are configuration, and go only with it
  ⋮
Remove run worktrees and afkd/run/ branches in /srv/shop? [Y/n]
```

Without a terminal it prints the same list and removes nothing, then exits `2`. Pass
`--yes` to remove every item but your configuration; `--yes --config` removes that too.
`--config` on a terminal makes yes the configuration's default instead. `--dry-run`
lists what `--yes` would remove and changes nothing.

**It stops the daemon first**, after the questions and before the first removal. It sends
the same `SIGTERM` drain a service manager does, or has the user manager stop the unit
when a user unit it found is what runs the daemon (so `Restart=always` does not bring it
back). It then waits up to 60 seconds for the drain. A daemon still running after that — a
long agent run — is never forced: the verb removes nothing and exits `1`, and you re-run
it once the runs finish. A run the drain tears down takes its own worktree and branch with
it, so the removal reads each repository again after the stop and does not report those
as left behind.

**It only deletes what afkd made.** In a repository, afkd's are the worktrees under
`.afkd/worktrees/` on an `afkd/run/` branch, and the branches under `afkd/run/`. Anything
else there is reported and left. A run worktree with uncommitted or untracked files, or a
locked one, is reported and left too, along with its branch. Nothing is forced: worktrees go
without force, and branches through the deleting form that refuses an unmerged branch.
A leftover branch carrying commits nothing merged is named with the command that would drop
it:

```text
skipped branch afkd/run/develop/261021-045741: not merged into /srv/shop's HEAD: git branch -D afkd/run/develop/261021-045741 to drop it
```

The emptied `.afkd/worktrees` parents go too, but a project's own `.afkd/skills` keeps
its `.afkd`. A repository that only a since-deleted service ever ran in, and whose runs
were pruned, is not found.

**Plugins go even while your kept configuration still uses them**, which the plain
`uninstall` refuses: afkd itself is going away. Their settings files are configuration and
stay unless your configuration goes.

**Only a user unit is removed**, and only one whose `ExecStart` runs a program named
`afkd`. A system unit that runs afkd — the reference
[`packaging/afkd.service`](../packaging/afkd.service), say — is listed as kept: it is the
operator's to remove.

**Temp scratch.** A `keep_runs On_Fail` service runs out of `<temp>/afkd/runs/<service>`,
and that path names no home. Item 5 takes the trees of the services in this home's
config, and leaves any other. Two homes that both run such a service under the same name
share its tree, so the item notes that whenever the tree holds anything.

It honours `$AFKD_HOME` and the `$XDG_*` variables exactly as the daemon does, so it
cleans the directories that daemon used. Under `$AFKD_HOME`, configuration and state are
one directory: items 2 to 5 remove their own files from it, and only your configuration
takes the directory itself. The shared base directories — `~/.config`,
`~/.local/state`, `~/.local/bin`, `~/.config/systemd/user` — always stay. The binaries are
the files the running `afk` was started from and the `afkd` beside it: a symlink to either
(say in `~/.local/bin`) is left dangling, to remove yourself.

### `afk self-update` — replace afk and afkd with the newest release

Replaces the running `afk` binary and the `afkd` beside it with the newest release
binaries of their channel, as a pair at one version. A nightly release binary updates to
the newest nightly, and a stable one to the newest stable release. `--nightly` or
`--stable` moves it to that channel instead, and the new binaries stay on it from then
on: the next plain `self-update` follows the channel the binary itself was built for.
Naming both is a usage error.

```text
$ afk self-update
Downloading <base>/latest/download/afk-x86_64-linux
Downloading <base>/latest/download/afkd-x86_64-linux
Updated /home/you/.local/bin/afk and /home/you/.local/bin/afkd: 0.2.600 → 0.2.612 (stable).
pid 41207 (afkd) runs the old afkd until it is restarted.
$ afk self-update
afkd 0.2.612 is the newest stable release: nothing to update.
```

**Where it downloads from.** Anonymous URLs under a base `<base>` that is afkd's releases
on GitHub unless `AFKD_RELEASES_URL` replaces it:

| Channel | `SHA256SUMS` | Binaries | Archive |
|---|---|---|---|
| stable | `<base>/latest/download/SHA256SUMS` | `<base>/latest/download/afk-<arch>-linux`, `<base>/latest/download/afkd-<arch>-linux` | `<base>/latest/download/afkd-<arch>-linux.tar.gz` |
| nightly | `<base>/download/nightly/SHA256SUMS` | `<base>/download/nightly/afk-<arch>-linux`, `<base>/download/nightly/afkd-<arch>-linux` | `<base>/download/nightly/afkd-<arch>-linux.tar.gz` |

The archive holds both binaries at its top level, `afk` and `afkd`, each mode `0755`: it
is the one file for the install script to fetch, and `SHA256SUMS` lists it beside the four
bare binaries. `afk self-update` fetches the two binaries and checks each against its own
sum; it never downloads the archive.

`<arch>` is `x86_64` or `aarch64`. `latest` is the release GitHub marks latest, which is
never the nightly. Set `AFKD_RELEASES_URL` to replace the base, say to a folder of
release files served on loopback (`http://127.0.0.1:8000`, holding
`download/nightly/…` and `latest/download/…`). It must be an `http://` or `https://` URL.
The first of `ALL_PROXY`, `HTTPS_PROXY` and `HTTP_PROXY` that is set names the proxy it
goes through, and `NO_PROXY` is honoured.

**What it checks.** It reads the channel's `SHA256SUMS` first, and needs a sum for both
this machine's `afk` and its `afkd`. When both installed files already hash to their
sums, it says so and fetches nothing else; an `afkd` that is not installed beside `afk`
counts as different. Otherwise it downloads each binary beside its installed file, `afk`
then `afkd`, prints `Downloading <url>` on stderr as each starts, and checks each
download against its sum. It runs both downloads' `--version` to read the new version
and to prove they run here, and the two must print the same line. Only then does it
rename `afkd` into place, and then `afk`. A sum that does not match, a download that
does not run, two different versions, or a failed request replaces nothing. With no
stable release published yet, `afk self-update --stable` says so and names `--nightly`.

**What it refuses.** Each refusal is made before any request, exits `1` and says how the
binary is updated instead:

- **a source build** — `cargo`, `cargo xtask install`, `tools/install`, or a distro's
  own build. It carries no release stamp, and is updated the way it was built: `git pull
  --ff-only && cargo xtask install` in its checkout;
- **a binary in a package manager's directory** — `/usr/bin`, `/usr/sbin`, `/bin`,
  `/sbin`, `/usr/lib`, `/usr/libexec`, `/nix/store`, `/snap` or
  `/home/linuxbrew/.linuxbrew`. That package manager updates it. `/usr/local/bin` is not
  one of them;
- **a directory it cannot write** — the binary belongs to another user or to a package
  manager. It is refused even when it is already the newest.

**A running daemon.** Before the swap, it finds every other process running either binary.
A daemon whose parent is systemd and whose cgroup is a `.service` unit's, which is how the
[packaged unit](#running-under-a-service-manager) starts it, is sent the same `SIGTERM`
drain `systemctl restart` sends. Its process manager then starts the new binary, and its
services carry on as after a manual restart. A daemon started by hand and left running
after its shell ended has systemd for its parent too, but keeps its login's or terminal's
`.scope`, so it is not stopped:

```text
Restarting the daemon (pid 1312): it drains its runs, and its process manager starts the new afkd.
```

Any other copy, such as a daemon started by hand, `afk top` or a script, is left
running the old binary and named with the binary it runs, `afk` or `afkd`, as in the
transcript above. Restart it yourself to
move it to the new one. The bridge a daemon starts for an agent's tools, `afkd
tool-proxy`, ends with its agent and is left alone.

### `afk trace RUN` — re-render a run

A kept run — a failed one, or every run of a `keep_runs Always` service — has a
`trace.jsonl` beside its `run.log`, and a run still in flight under `keep_runs
On_Fail`, the default, has one in `$TMPDIR/afkd/runs/<service>/<run>/`. This reads
either back and prints the run tree, with no daemon and no socket involved, for a run
that finished days ago or one still running.

```sh
afk trace build_docs/260822-165218   # <service>/<run>
afk trace build_docs                 # a service: its newest run
afk trace path/to/run                # a run directory
afk trace path/to/run/trace.jsonl    # the file itself
```

```text
on_run
  $ mkdir -p out
  fan_out()
    $ echo one > out/a.txt
    $ echo two > out/b.txt
  $ echo tick '1'
  $ echo tick '2'
  $ touch out/done.marker
```

The output is the tree the run narrated: the lines of its `run.log` without the time and
the label, what an agent said and each `✗ <step> failed: <why>` included. Each line is cut
at the terminal's width, or at 120 columns when the output is not a terminal, so two
dumps of the same run are byte-identical in a pipe. It is an offline inspector, not a
reflowing live view — for the live tree, with its sizes and times, open the same run in
`afk top`.

Given a service alone, `trace` renders the newest run that has not ended, else the
newest that has, out of what `afk runs <service>` lists. Its first line, above the tree,
is the `<service>/<run>` it picked, never cut at the width, ready to hand back to
`afk trace`. A service with no runs on disk exits `1` saying so, with the
`<service>/<run>` form. A name with no runs that is near one that has them exits `1`
naming that service.

Given no argument at all it prints a usage line and exits `2` — it has to be told
which run. A target that resolves to nothing exits `1`.

### `afkd tool-proxy SOCKET` — the bridge to an agent's tools

An agent given procs, `claude.agent(tools=[ run_check ])`, reaches them through a tool
server the process running it opens for that one call: a socket in a fresh private
directory under `$TMPDIR`. The agent's CLI reaches the server the way it reaches any stdio
MCP server, by starting a program and speaking to its stdin and stdout, and the program
afkd names is itself:

```sh
afkd tool-proxy /tmp/afkd-tools-Hq2x7c/s
```

A daemon whose binary a newer install replaced while it ran names the binary now at that
path. The bridge copies the CLI's lines to the socket and the server's answers back, and
exits when the server closes. It reads no config and asks no daemon. A socket nothing
listens on exits `1`, `afkd: cannot reach the tool server at <path>: <why>`; no socket at
all prints a usage line and exits `2`.

### `afkd jail-net NETWORK -- PROGRAM…` and `afkd jail-connect HOST PORT` — a jail's network

Every confined step starts through `afkd jail-net`, which the daemon puts in front of
`bwrap` with the jail's network lists, one per jail of the stack ([the
reference](language/reference.md#81-declaring-a-jail)), before the `--` that ends them. It raises the
network walls on the program it runs, and under a list serves the jail's proxy and
checks every `connect`, `bind` and `listen` until the program ends, ending as it did. A
refusal is one line on the step's stderr:

```text
afkd: jail refused github.com:443, which its network list does not name
```

Run with no network and no program, as `jail-net` followed by `fmt`'s `--check` flag
alone, it says whether this kernel can raise the walls, exiting `0` when it can and `125`
with what is missing when it cannot; a launch that cannot start its program exits `125`
too.

Inside a jail with a list, `afkd jail-connect HOST PORT` asks the proxy for
`HOST:PORT` and moves its stdin and stdout over the connection, the `ProxyCommand` afkd
gives `git` over ssh in `GIT_SSH_COMMAND`; plain `ssh` to a name takes the same
`ProxyCommand="afkd jail-connect %h %p"` as an option. A refused name exits `1` with the proxy's
answer.

### `afk fmt [PATH...]` — format config files

Rewrites `.afk` files in the one canonical style the language has — the alignment,
spacing, blank lines and line breaks are the formatter's, so a diff only ever shows what
changed in meaning. It reads and writes files and nothing else: no config is loaded and no
daemon is asked.

```sh
afk fmt                        # every .afk under the current directory
afk fmt bosse.afk other.afk    # these files
afk fmt my_dir                 # every .afk under my_dir, recursively
afk fmt --check my_dir         # change nothing; exit 1 and list what would change
afk fmt -                      # stdin to stdout, for editors
```

A **directory** is walked recursively for files ending in `.afk`, in name order. The
walk skips any entry whose name starts with a dot, any directory named `plugins` (what
`afk install` placed is not your source) and any symlink to a directory. Those rules
apply only to what the walk finds: a directory or file you name is always used, and a
named file is formatted whatever its extension. Globs are your shell's.

Which grammar a file is read in follows from its **path**: a plugin's config file at
`plugins/@scope/name.afk` is a settings file, and every other file is a package file.
Stdin is always read as a package file.

A file's imports are laid out in sections, whatever order and blank lines they were
written in: the std packages, `afkd`, `std:`, `ai:` and `svc:`, with `import "afkd"` first
and the rest by path, then the plugins, `@scope/name`, by path, then the config's own
packages by path. One blank line stands between two sections and none inside one, and a
section with no imports leaves no blank line of its own. The file's header comments stay
at the top, and any other comment above an import moves with it. Written like this:

```text
import "shop_fsm"
import "std:git"

import "@afkd/linear"
import "afkd"
import "ai:claude"
import "std:env"
```

it is formatted as:

```text
import "afkd"
import "ai:claude"
import "std:env"
import "std:git"

import "@afkd/linear"

import "shop_fsm"
```

A file is written only when its text changes, in place, so its permissions and any
symlink to it survive. Each changed file's path is printed on stdout, one per line — the
same path `--check` prints for a file it would change. Every file is tried, even after
one fails.

A file that does not parse is left as it is, and its errors are printed on stderr in the
same shape `afk validate` uses:

```text
my_dir/broken.afk:3:3: error: expected `,` or `]`, found `::`
A :: 1
  ^^
```

A top-level constant whose whole value is a struct literal, `DEV_TEAM :: Team{ key: "DEV", … }`,
is rewritten as a settings body, `DEV_TEAM :: Team { key "DEV" … }`, one `field value` setting
for each `field: value`, laid out as a service's settings are, with its comments and `///`
description in place. A value that is a list, a map, a call or a nested literal keeps its form
in the setting. `afk fmt` reads the packages of the tree it is given, the directory argument
or `.` as the config root, or a file argument's own directory with the packages its files
import, and rewrites only a literal whose struct those declarations say a body may name: a
struct, or an alias that takes no type parameters and ends at one, of the file's package or of
an imported one. It leaves the rest as it is written: a literal whose struct it cannot place,
with types in brackets, of a struct or alias that takes type parameters, of a plugin's, std or
conf pack's type, written in code, in a list or inside an expression, with a code value
(`if`, `match`, `with`, `jailed`, `parallel`, an inline proc, a `$` command, or an empty map
holding a comment) for a field, or holding a
`// fmt: off` or `// fmt: on`, or inside a `// fmt: off` stretch. A file read alone, as `-`
reads standard input, places only the structs it declares itself. A constant of a `_test.afk`
file ([test files](language/reference.md#192-test-files)), which may hold no settings body, is
neither reported nor rewritten. The `afk lint` rule `struct-constant-body` reports each
constant `afk fmt` would rewrite when it is run on the config's directory.

With `-`, the formatted text goes to stdout even when nothing changed, so an editor can
always replace its buffer with it; `--check` writes no text and prints `<stdin>` when the
input would change. `-` formats stdin alone: beside a path, or given twice, it is a usage
error.

It exits `0` when every file is formatted (or already was), `1` when any file did not
parse or could not be read or written, and `1` under `--check` when anything would
change. To keep a repository formatted, run `afk fmt --check .` in CI.

Lines laid out by hand, such as a map aligned as a table, are kept by a `// fmt: off`
and a `// fmt: on`, each a comment on a line of its own. The lines between them are written
back exactly as they stand, and the rest of the file is formatted, the two markers
included, so `--check` reports nothing for a file that differs only between them. Here the
map stays aligned over four lines, where `afk fmt` would put it on one:

<!-- validate: decl -->
```afk
// fmt: off
CHANNELS :: {
  ops:      "#ops",
  "web-ui": "#web — ウェブ",
  release:  "#release",
}
// fmt: on

RETRIES :: 3
```

The markers go between whole statements, settings, declarations, list items or map
entries. A `// fmt: off` with no `// fmt: on` after it keeps the rest of its block, list or
map, or of the file at the top level. Anywhere else, such as among a call's arguments or
among the imports, which `afk fmt` always lays out itself, a marker is a plain comment, and so is a
`// fmt: on` with no `// fmt: off` before it in its block. `afk lint` reports each of
those under `fmt-marker`.

### `afk cloud` — join this machine to an organization

The daemon works in one of two modes. On its own, it runs the config in its files. Joined to an
organization on [app.afkd.sh](https://app.afkd.sh), it is one of that organization's
**machines**, named after its hostname. `afk cloud join` and `afk cloud leave`
move the machine between the two, and a bare `afk cloud` says which it is in:

```text
Organization    acme
Machine         orbit
Configurations  develop, ops
Server          https://app.afkd.sh
Daemon          runs develop  2 machines live, ops  1 machine live
```

`Configurations` is what the server says the machine is in, `none: it runs nothing until it is put
in one` when it is in none. Both rows give each configuration by its URL, the last part of its
address on app.afkd.sh, as `develop`, and not by the name it is shown under there. `Daemon` is what
this machine's daemon runs and how its link stands: `not running`; `connecting to` the server;
`linked to` the server with `no configuration sent yet`; `runs develop  2 machines live, ops  1
machine live`, naming each configuration it runs with the count of its live machines, this one
among them; `in no configuration: it runs nothing`; `acme is not paid for: it runs nothing until an
owner pays for it`, naming the organization; `orbit is in no pool of acme: it runs nothing until it
is added to one on https://app.afkd.sh`, naming the machine, the organization and the server;
`waiting for` the server, with the reason, while it `runs nothing` or `still runs` the configuration
it was sent; `refused by` the server; or, on a daemon not reloaded since the join, `runs this
machine's own files: afk reload links it`. While a configuration's plugins install, the row adds
`installing` them `for` that configuration, and once the configuration it was sent does not run, it
adds why.

On its own, it prints `This machine is in no organization: it runs its own files,` and the
path of the config it runs.

**Joining by a link.** `afk cloud join` prints a link and a short code, the OAuth device flow
`gh auth login` uses, then waits:

```text
Open this link to join orbit to an organization:
  https://app.afkd.sh/device?code=WDJB-MJHT
Check that the page shows the code WDJB-MJHT. Waiting…
orbit joined acme. It runs nothing until it is put in a configuration.
```

Open the link on any machine, sign in, check that the page shows the same code, and pick one
of the organizations you are in. The command then ends by naming the organization it joined.
A code lives 15 minutes; once it expires, run `afk cloud join` again.

**Joining with a key.** `afk cloud join --key KEY` joins with a join key from the
organization's Join keys page, with no browser, so a script can join many machines. Revoking
the key on that page removes every machine that joined with it.

**One organization at a time.** On a joined machine, `afk cloud join` is refused, names the
organization to leave first, and sends nothing.

**What a joined machine runs.** A joined daemon runs none of the config in its files and
leaves them untouched. It keeps one link open to [app.afkd.sh](https://app.afkd.sh), a
WebSocket over TLS that it opens itself, so a machine behind NAT needs no open port. Until an
owner puts it in a configuration on the configuration's settings page, it runs nothing. Put in
one or several, it is sent each configuration's files over the link and runs them side by
side; every change saved in a configuration is sent the moment it is saved, so nothing polls.
The files are held in memory only: they are validated and loaded there, their imports resolved
among the configuration's own files, against the plugins this machine has installed, and no
file of them is ever written on the machine.

**Plugins under the configuration.** A configuration sets the settings of each installed plugin
in its own `plugins/@scope/name.afk`, and the machine's plugin config files are not read for
it. A call one of its services makes to a provider's action or withable is sent that
configuration's settings, never another's. Each configuration runs a child of its own of every
installed companion, told that configuration's settings, and the daemon log names the child
under the configuration, `companion develop/@acme/webui: started (pid=…)`.

**Names under the configuration.** A joined daemon names what a configuration declares under
the configuration's URL, the last part of its address on app.afkd.sh: its service `builder` is
`develop/builder` in `afk status`, `afk top`, `afk runs`, `status.json` and the daemon log, and
`afk start`, `afk stop` and `afk queue` take it so, as `afk queue develop/heavy`. The
configuration `develop` has the same name and URL; a configuration named `Nightly renders` has the
URL `nightly-renders`, so its service `builder` is `nightly-renders/builder`, never `Nightly
renders/builder`. Renaming it on app.afkd.sh keeps the URL, so its services, queues, runs and run
directories (`runs/<url>/…`) keep their names on the machine. Its code still writes the names it
declares: `afkd.start("builder")` or `with queue(heavy)` in a run of `develop` reaches
`develop/builder` and `develop/heavy`, never another configuration's. Its runs are kept under its own root,
`runs/develop/<service>/<run>/` in the state directory, and a service with no `work_dir` works
in `runs/develop/.work`. `runs_dir` and the `daemon` block's `listen` and `password` are the
machine's own: a configuration that sets one does not run, and says why. A daemon on its own
files keeps the bare names.

**Plugins it lacks.** A configuration may import a plugin this machine has not installed.
Before it loads the configuration's files, when it is put in the configuration, on each change
saved there and when its daemon restarts, the machine installs each such plugin as `afk install
<name>` does: it looks the name up in the plugin index, fetches what the plugin's source holds
at that moment and places it in its plugins directory. A plugin installed already is left as it
is until a member updates it on the configuration's Settings page on app.afkd.sh (*What the
server may ask*, below), so two machines of one configuration can run different versions of it.
The machine tells the server the version of each plugin each of its configurations imports, as
`afk plugins` shows it, or that one is not installed, as its link opens and again whenever one
changes, and the Settings page lists them by machine. While a plugin
installs, the configuration importing it runs what it ran, the machine's other configurations
run as sent, and `afk cloud` says so:

```text
Daemon          runs develop  1 machine live; installing @acme/jobs for develop
Daemon          in develop, installing @acme/jobs first: it runs nothing yet
```

A plugin that cannot be fetched, or a config that still does not load once it is installed,
does not run. The machine keeps running the config it ran before, and the row says why. The
machine also tells the server, as one of its problems (below), until the configuration runs:

```text
Daemon          runs develop  1 machine live; develop's last save does not run, so it keeps running the one before: plugin `@acme/notes` could not be installed: no plugin named `@acme/notes` is listed in the index at https://afkd.sh/plugins.json
```

Each plugin is tried once: the next change saved in the configuration, or `afk reload` on the
machine, tries it again. Since a saved `import` is all it takes, joining an organization lets
its members choose which plugins this machine fetches. A machine on its own files never
installs a plugin by itself: a config importing one that is not installed is refused.

A change saved in a configuration reloads that configuration only, as a local reload does: a
service it adds starts as its `autostart` says, a running service it changes restarts on its new
config at once when idle or once its run in flight ends, a build in flight keeping going to its
end, and one it removes goes. The machine's other configurations are not read again, and nothing
of theirs restarts. On a joined machine no one stands by to stop a removed service, so the daemon
stops it as `afk stop` does, its run in flight finishing first. Taken out of a configuration, or with that configuration deleted, the machine lets that
configuration's runs finish and drops its config, while its other configurations run on; put in
another, it starts that one's services at once. `afk reload` on the machine reads every
configuration again.

**Several machines in one configuration.** The machines of one configuration share its services
out rather than each run them all, and its copies follow the machines that are up. With each
configuration the server sends a machine the configuration's live machines and the copies its
other machines run now. A machine is live while its link is open and for 10 minutes after it
closes, so a restart or a short drop moves nothing. A service's `instances` is `n(N)`, a pool of
up to N copies in the whole configuration, `each(LIST)`, one copy per string of a list in the
whole configuration, or `on({"<pattern>": n(N) or each(LIST), …})`, a pool of up to N copies or
every copy of a list on each machine a pattern matches
([configuration.md](configuration.md#instances)).
Each service with `instances n(1)` or no `instances` at all, and each copy of an `each(LIST)`
(`team.0`, `team.1`, … by its place in the list, each placed by its own name), under its name as the
configuration writes it, is placed on one live machine: the one whose id gives the highest first 8
bytes, read big-endian, of the SHA-256 of the service's name, a NUL byte and the machine's id. So
every machine agrees without asking the others, and a machine coming or going moves only the
services it wins or held. A service placed on this machine starts only once no other machine runs
it: it rather waits than runs twice. A service placed on another machine lets its run finish here
and then goes. The `.0` of an `n(N)` pool above 1 is placed as such a service is, and its other
copies run only where the server asks for them, at indices below N: no machine grows or shrinks
that pool itself. A service of `on` runs on each machine whose name in the organization a pattern
matches, as a pool of its own that the machine grows, whatever the server sends, up to the N of
the pattern that wins, or, when the pattern that wins is an `each(LIST)`, as every copy of its
list: every machine the pattern matches runs every copy. A machine no pattern matches runs none
of it. A pattern is a machine's
name in which `*` stands for any run of characters; of those that match, the one with the most
characters other than `*` wins, and the first written wins a tie. A service of which the machine
runs no copy is not loaded there and is not in its `afk status`, while the queues, agents
and jails it names still are. A configuration of one live machine runs everything on it that
its name matches. When its live machines or the copies run elsewhere change, the machine reloads
that configuration alone: a service that moves away finishes its run and goes, one that moves
here starts once no other machine runs it, and the ones that stay run on without a restart.

A `pacer` that every machine runs, each on its own load:

```conf
import "svc:interval"

pacer :: service(interval) {
  every     5m
  instances on({ "*": n(1) })

  on_run proc(_run) {
    $ uptime >> pacer.log
  }
}
```

A `build` that runs on the machines you name, here those whose name starts `alpha-`, and on no
other: they load it stopped, and it starts only where you start it, with
`afk start develop/build` on that machine, or `afk @orion start develop/build` from another.

```conf
import "svc:manual"

build :: service(manual) {
  instances on({ "alpha-*": n(1) })
  autostart false

  on_run proc(_run) {
    $ make release
  }
}
```

A machine cut off from the server stops its `n(N)` services before the server hands them on, and
so the copies of its `each(LIST)` services, each placed as a single copy is. Ten
minutes after a machine's link closes the server hands its services to another machine, so a
machine that is up but cut off must not still run them. Once its link has been down for 8
minutes, the machine stops its services of `n(N)`, the `.0` of an `n(N)` pool included, each run
finishing first, and at 9 minutes it kills a run still in flight. So it never runs a service
beside the machine the server hands it to at 10. A configuration whose last frame named the
machine its only live machine keeps every service, since no other machine takes them over.
Services of `on` run on, whatever the link does. A configuration refused for a plugin, or
waiting for one to install, keeps the config it ran, and that config is placed as each frame
says, so a cut removes its services the same way. When the link is back, the next frame places
them again: the machine starts the ones it wins, as it does for any frame.

**An organization not paid for.** Each organization on app.afkd.sh is paid for on its own, and
while one is not, the server sends its machines no configuration and says why. A machine does
what it does when it is taken out: its runs in flight finish, it drops the configurations'
configs and starts nothing more. Once their services have stopped, it also removes each plugin
a daemon on the machine installed for them, whenever it did, as `afk uninstall` does. Each
plugin a joined daemon installs for the organization's configurations holds a file
`.afkd-installed-for` naming the organization, which `afk update` keeps. One installed with
`afk install` is never marked and stays, and so does one the machine's own files use; the daemon
log says why. `afk cloud` says so:

```text
Daemon          acme is not paid for: it runs nothing until an owner pays for it
```

The configurations, their files and the machines in them stay on the server, so once an owner
pays, the machine is sent its configurations again, installs their plugins anew and runs them,
with nothing to set up again.

**A machine in no pool.** A machine joined to an organization but in none of its pools is sent no
configuration, since a pool is what places a configuration's services on a machine, and the server
says why. The daemon says so once the link is up, so a machine that runs nothing is not taken for
a daemon that failed to load its configurations:

```text
cloud: orbit is in no pool of acme; it runs nothing until it is added to one on https://app.afkd.sh
```

The line comes once after the link, and again only when the machine is taken out of its last pool;
a link that reopens and sends the same word adds none. Adding the machine to a pool on
app.afkd.sh runs that pool's configurations at once, with no restart and no new line. `afk cloud`
says so:

```text
Daemon          orbit is in no pool of acme: it runs nothing until it is added to one on https://app.afkd.sh
```

**Runs at once.** A joined machine runs as much at once as its configurations'
[queues](configuration.md#queues) let it, as a daemon running its own files does: each
configuration's queues hold within it, and nothing holds one configuration's runs against
another's.

**What it tells the server.** Over the same link the machine says what each instance it runs is
doing, its line: `idle`, `running` with the issue its trigger claimed, its id and its title when
the trigger claimed one, or `waiting` for a queue, and since when. A line of a copy of an
`n(N)` pool is marked `pool`, with the pool's N, so the server never asks for a copy past it.
It sends every line again
whenever one changes and each time the link opens, so a configuration's page on app.afkd.sh lists
each instance with the machine it runs on. It also sends each run's trace as `afk top` gets it,
every step as it opens and closes, with its label, the command of a `$` line as it ran included.
Each time the link opens it sends, right after the lines, the steps still open in each run in
flight, so the server knows where every run is; the rest of what a run did while the link was
down is not sent later.

It also says what each queue of each configuration it runs admits now, so a configuration's page
shows what each machine runs, not only what the configuration declares. The machine sends it each
time the link opens and whenever one changes, whether the server set it, `afk queue` did, a
service's `afkd.set_capacity` did, or a reload put back the declared one. Each queue goes by the
name its configuration declares it by, `jobs.heavy` for a package's, and a configuration with no
queue is sent with none.

**What goes wrong on the machine.** The machine also tells the server what is wrong on it now,
its problems, newest first, each with when it began, a title and the lines that say more. It
sends the whole list each time the link opens and whenever it changes, so a problem the machine
hits while the link is down reaches the server once it is back. The list is kept in the daemon's
memory alone: a daemon that restarts finds its config, plugin and disk problems again and forgets
the rest. Each kind goes by its own rule:

| Problem | Title | Lines | Goes |
|---|---|---|---|
| A config that does not load or run | `The config of develop does not load` | each error as `afk validate` heads it, `daemon.afk:5:12: error: …`, at most 20, then `and N more`; a config that loads but cannot run here says why in one line; `It keeps running the save before.` while the config before runs on | once a save of that configuration loads, or the machine is taken out of it |
| A plugin that cannot be installed | `A plugin of develop cannot be installed` | the install's refusal, one line per plugin | once it installs |
| A run that failed, or its service crashed | `builder.0 failed`, `builder.0 failed twice`, `builder.0 failed 3 times`, `builder.0 crashed` | why it failed; the server is also sent the last 40 lines of the run's output, at most 8 KiB | once a run of that instance ends ok, or the machine no longer runs its service |
| The disk holding the state directory nearly full | `Disk is 94 % full` | `<state dir> has 11 GB left. A build stops when it runs out.` | once less than 90 % of it is in use and 2 GiB or more are free, measured every minute |
| An error the daemon logged | `The daemon logged an error` | the daemon log's line: a service's `error`, `abandoned`, `spawn failed`, `pool stopped growing` or `stop did not settle`, a companion that `exited`, could not start or was `parked`, an accept loop that `stopped` or `dropped` a connection, a control socket that could not bind, a panic, and a plugin the machine could not remove | when the daemon restarts; the newest 20 are kept |

An installed plugin whose manifest does not read keeps every configuration from loading, so it
shows as each configuration's config problem, its line `plugin manifest: <path>: …`, and goes
once a save loads with the plugin mended. `afk cloud` lists the same problems under its rows:

```text
Daemon          runs develop  1 machine live; develop's last save does not run, so it keeps running the one before: daemon.afk:5:12: error: unknown name "soon"

Problems, newest first:
  2026-11-15 07:28 UTC  The config of develop does not load
    daemon.afk:5:12: error: unknown name "soon"
    daemon.afk:9:10: error: std namespace afkd has no member "set_capacty"
    It keeps running the save before.
  2026-11-15 07:16 UTC  Disk is 94 % full
    /home/you/.local/state/afkd has 11 GB left. A build stops when it runs out.
```

On app.afkd.sh the machine has a row in each configuration it is in, and each row shows that
configuration's problems and the machine's own, its disk and its daemon, while `afk cloud`
lists them all.

**What the server may ask.** The server may ask the machine to start, stop or restart one of a
configuration's services, as an AI signed in to the configuration does with its
`start_service`, `stop_service` and `restart_service` tools ([Connecting your own
AI](ai-clients.md)). The machine does to each copy of that service it runs what `afk start`,
`afk stop` or `afk restart` does on its control socket, and to nothing else: another
configuration's service of the same name runs on. It answers over the link what it did,
`stopped`, `armed` or `restarted`, naming the copies when it holds several, or that the service
was so already, or why not: it does not run that configuration, it holds no copy of the service,
another command overtook it, the service was still stopping or had been force-abandoned, or its
daemon is shutting down. A stop or a restart lets a run in flight finish first, and one
still finishing after 10 seconds is answered as under way. A start naming `pool.2` of an
`n(N)` pool starts that copy here, even on a machine that does not hold the pool's `.0`, and a
stop of such a copy removes it once its run has finished; a start of a copy at an index of N or
more, or of the `.0`, is refused, as is one of any name that is no copy of a pool. The machine forgets what
it was asked when it restarts or leaves the configuration, and the server asks again. The daemon
log names each ask:

```text
cloud: https://app.afkd.sh asks to stop develop's jobs.writer
```

A stop holds as `afk stop` on the machine does: a change saved in the configuration and `afk
reload` leave the service stopped, until it is started again, the daemon restarts, or the
configuration comes to the machine afresh, as when the machine is taken out of it and put back or
the organization is paid for again; a change that removes the service removes it.

The server may also ask the machine to set how many runs one of a configuration's queues admits
at once, as a member does with the − and + on the queue's card on the configuration's Graph. The
machine sets its lane of that configuration's queue as `afk queue develop/heavy 3` does on its
control socket, and no other configuration's lane of the same name, and answers with the capacity
the lane holds now, `capacity 3`, or why not: it does not run that configuration, the
configuration has no such queue on it, or the capacity is not 0 to 32. Each machine of the
configuration has a lane of its own, so on each machine the queue runs that many at once. The
capacity lives in the daemon's memory, as `afk queue`'s does: a save in another configuration
leaves it, while a change saved in this one, a machine put in or taken out of it, `afk reload`
and a restart put the declared capacity back. The daemon log names each ask, and the change in
the words `afk queue` leaves:

```text
cloud: https://app.afkd.sh asks to set develop's queue heavy to capacity 3
control from the server: queue develop/heavy capacity 3
```

The server may also ask the machine to update one plugin a configuration imports, as a member
does with the Update on the plugin's row of the configuration's Settings page, which asks every
machine of the configuration. The machine updates it as `afk update @acme/jobs` does: it fetches
the source the plugin was installed from, never one the server names, and moves it only when that
source declares another version in its manifest, so a push that does not raise the version
changes nothing. Before it places the new version, the machine loads each of its configurations
that import the plugin against it, and refuses it when it adds a load error to any of them; an
error a configuration already had with the version installed does not refuse it, so an update can
mend a configuration that does not load. Once the plugin moved, the machine reads each of those
configurations again, as a change saved there is read, and restarts each of their running
services, a run in flight finishing first on the version it started with; its other
configurations run on untouched. It answers with what it did, `1.2.0 → 1.3.0` or `already current
at 1.3.0`, and the version it holds now, or why not: it is not in that configuration, the
configuration imports no such plugin, the plugin is not installed on it, another update is under
way, the source could not be fetched, or the new version does not load a configuration, named
with each error it adds. A plugin it could not update stays at the version it had. The daemon log
names each ask and what came of it:

```text
cloud: https://app.afkd.sh asks to update develop's plugin @acme/jobs
cloud: updated @acme/jobs 1.2.0 → 1.3.0
cloud: @acme/jobs could not be updated: 1.4.0 does not load develop: /home/you/.config/afkd/plugins/@acme/jobs/jobs.afk:4:1: error: expected the kind, found the end of the file
```

As its link opens, the daemon names the frames it reads besides its configurations and the
assignment keys it reads, with the header `afkd-reads: service, queue_capacity, plugin_update,
unpooled`, so the server sends an afkd only the frames and keys it names, and none to an afkd older
than these. A frame of a kind the daemon does not read is passed over, and the daemon log says so,
while the link and everything the machine runs carry on.

A link that drops is opened again after a pause that grows from one second to a minute, and
the machine is sent its configuration anew once it is back; the services it runs keep running
meanwhile. A daemon that restarts fetches its config again, since none was kept, and runs
nothing until it is sent one. A credential the server refuses runs nothing until the server
takes it again.

**Waiting for the server.** A machine that cannot reach its server keeps trying, and
`afk cloud`'s `Daemon` row says so, with the reason the last try gave:

```text
Organization  acme
Machine       orbit
Daemon        waiting for https://app.afkd.sh (cannot connect to app.afkd.sh:443: Connection refused (os error 111)): it runs nothing
```

It runs nothing until the server sends it a configuration, or keeps running the one it was sent
before the link dropped. `afk cloud` itself exits `1` there, since it could not ask the server
either. A joined daemon's `status.json` carries the same state in a `cloud` block: `server`, `link`
(`connecting`, `connected`, `waiting` or `refused`), the `configurations` it runs, a list of their
URLs, `[]` until it is sent one, `assigned`, whether it has taken an assignment since it started,
the server's or none once refused or reloaded first, the `reason` it waits for, `since_ms`, when the
link came to that state, the `fault` that says why the configuration it was last sent does not run,
what it is `installing`: the `configuration` and its `plugins`, `unpaid`, `true` while the
organization is not paid for, `unpooled`, `true` while the machine is in no pool, and its
`problems`, each without its run's output. A daemon that runs its own files has no `cloud` block.

Started bare, `afkd` names the organization; given a config path, it is refused until you
leave. When its config directory still holds a `daemon.afk`, the daemon also warns once as it
starts, in the terminal and the daemon log, that the config there is not run and that
`afk cloud leave` goes back to it. On a machine whose daemon is running, `afk cloud join`
stops each of its services, as `afk stop` does, so a run in flight finishes and no new one
starts, and then reloads it. A credential file that cannot be read keeps the daemon from
starting, and a reload from going live, rather than run the files of a machine meant to run an
organization's configurations.

**The credential** the machine joined with is kept in afkd's state directory, as
`~/.local/state/afkd/cloud.json`, readable by you alone, and never in a `.afk` file. The
server keeps only its hash.

**Removed on the page.** An owner removes a machine on the organization's Machines page. A
machine removed there, or one whose key was revoked, is refused at once: `afk cloud` says it
was removed and exits `1`. It stays joined on this machine, running nothing, until you leave.

**Leaving.** `afk cloud leave` takes the machine out of its organization and deletes the
credential, so afkd goes back to the config in its files. A running daemon closes its link,
stops its configurations' services so a run in flight finishes, and reloads its files, which
starts the services that start with it; `afk cloud leave` prints each one's arm, as
[`afk --install`](#afk---install-file--hand-a-files-services-to-the-daemon) does. One with
`autostart false` stays stopped. A machine the server has already
removed counts as left. When the server cannot be reached, the machine stays in and the
command exits `1`, so the machine and the organization's Machines page agree: remove the machine
there, then leave. A credential file that cannot be read is removed, and the command says
that the page may still list the machine.

- **Exit codes.** `0` when the command did what it was asked; `1` when a join or a leave was
  refused or failed, the server could not be reached, or the machine was removed; `2` for an
  action word other than `join` or `leave`, a surplus positional, or `--key` beside anything
  but `cloud join`.

---

## The afk top dashboard

Every key `afk top` answers to, and what the screen is telling you. In the
service list, plus the keys that work everywhere:

| Key         | Action                                             |
|-------------|----------------------------------------------------|
| `j` / `k` (or `↓` / `↑`) | Move the selection                    |
| `g` / `G`   | Jump to the first / last service                   |
| `Enter` / `Space` | On a group: collapse / expand it. On a service: peek its recent activity |
| `h` / `←`   | Collapse the group (from a member, folds its parent) |
| `l` / `→`   | Expand the group                                   |
| `H` / `L`   | Collapse all / expand all groups                   |
| `v`         | Switch to the grouped tree, or back to the flat, fully-qualified list |
| `/`         | Filter the list (`Esc` clears it)                  |
| `b`         | Show only the services that are busy or crashed    |
| `s` / `x`   | Start / stop the selected service (every copy of a multi-copy service) |
| `t`         | Run an idle service now (the only way to run a `manual` service; every idle copy of a multi-copy service) |
| `r`         | Restart the selected service (every copy of a multi-copy service) |
| `o`         | Open the selected service's run view (on the log)  |
| `i`         | Open the info / detail view (`i` / `Esc` back)     |
| `Ctrl-R`    | Cold-reload the config to adopt changes            |
| `?`         | Toggle the help overlay                            |
| `q`         | Quit (detach; the daemon keeps running)            |

While a confirm modal is up it owns the keyboard: `y` accepts, `n` or `Esc`
dismisses.

In the run view (`o` from the list, `o` / `Esc` back). The frame keys work whichever
pane is shown; the rest act on that pane:

| Key         | Action                                             |
|-------------|----------------------------------------------------|
| `Tab`       | Switch between the log and the tree                |
| `s`         | Tree: scope the log to the node under the cursor and show it · Log: un-scope back to the whole service |
| `j` / `k` (or `↓` / `↑`) | Move the tree cursor · scroll the log a line |
| `Enter` / `Space` | Tree: collapse / expand the node             |
| `h` / `←` · `l` / `→` | Tree: collapse / expand the node         |
| `H` / `L`   | Tree: collapse / expand the whole tree             |
| `g`         | Tree: jump to the first node · Log: jump to the top |
| `G`         | Tree: jump to the frontier and follow · Log: jump to the bottom and follow |
| `f`         | Toggle follow mode in the shown pane               |
| `Ctrl-U` / `Ctrl-D` | Log: scroll half a page                    |
| `PageUp` / `PageDown` | Log: scroll a page                       |

Shift amplifies scope: `H` / `L` fold **every** group the way `h` / `l` fold the one
under the cursor, mirroring how `g` / `G` jump to the first / last service.

A service in `package main` renders at the top level of the tree, in no bucket;
`h` / `l` are inert on it — it has no group to fold — but `Enter` / `Space` still
peeks it, exactly like a grouped service.

A service's mark carries two cues, health × activity. It **fills** (`◇` →
`◆`) while the service is executing its own code — `on_start` (arming), a run, or
`on_stop` — and empties again when parked; it turns **red** while the service has had a
failed run **or** crashed since it started, clearing when the fault does — the fail
counter resets and the crash re-arms on restart. So the leftmost mark strip alone answers
"is anything running?" and "is anything in trouble?": `◇` parked, `◆` executing, either
one red while troubled. A crash is terminal (never executing), so it only ever shows a red
`◇`. A **stopped** service leaves the diamonds entirely and shows a faint `▫`, so the strip
also answers "is anything switched off?" — trouble outranks off, though, so a stopped
service that failed since it armed keeps its red `◇` rather than hiding the alarm, and a
draining one is still executing, so it keeps `◆` until the drain ends. The marks are the
same one-cell glyphs at every colour depth. At 16 colours a clean mark is cyan, a troubled
one bold red and a stopped one dim gray; on a 24-bit terminal the parked `◇` is a deep blue
and the marks drop the weight; under `NO_COLOR` a troubled mark is bold and a stopped one
dim.

`Queued` is a run waiting at its lane's door, or a run already running whose
`with queue(…)` block waits for a place on a lane: its run clock keeps counting, its `i`
page reads `Queued for 2m (waiting on <lane>)`, and the `b` lens keeps it, since its run is
in flight. The block's wait and its place show in the run view's tree as `⏳` and `🚦`.

A service that runs as copies (a pool of `instances n(3)`, or one of `on`) is **one row**, named
by its base and followed by its live copy count:
`develop ×3`, never `develop.0`.
The row wears its copies' most urgent state — `Crashed`, then `Busy`, `Queued`,
`Checking`, `Starting`, `Stopping`, `Idle`, `Stopped` — so a crash is never hidden behind
a busy copy, and its `State` cell reads as one service's would: that state and the
longest time a copy has been in it (`▶ Busy 8m`). Its counters add up across the copies,
its `i` page describes the service once with a breakdown (`3 copies: 2 busy, 1 idle`), and
its `o` view and peek show every copy's runs and log lines together, in the order they
arrived. Every key on the row reaches every live copy
at once, as naming the base on the command line does — `s`, `x`, `t` and `r` send one
command per copy, with no confirm for the one service — and no key reaches one copy
alone; `afk stop develop.1` still does that from the shell. As an `auto` pool mints and
retires copies the count and the state move in place: the row never appears, vanishes
or moves, and neither does the cursor. `/` finds the row by a copy's name too
(`develop.1`), and the `Queues` section keeps counting each copy's slot, since each one
takes a slot of its own.

The dashboard tree is a **third expand level** deep: a group folds to hide its members,
and any *service* can be expanded with `Enter` / `Space` to reveal a rolling peek of its
last few **activity** lines (tool/narration events, not raw stdout) inline beneath it —
non-selectable rows the cursor jumps over, refreshed once a second. Each peek line spans
the full list width like the run tree: the label left-flushes (shedding to `…` first) and
the `OUT` / `TOOK` / `ST` metadata rail (result glyph, duration, and output/cost where the
node has them) right-flushes on a fixed right column, aligned with the `o` tree — so the
peek reads as a compact slice of it. The result glyph is always shown, and a running node's
duration ticks on the heartbeat. A service with no captured activity yet (e.g. just after
attach) shows a single dim-italic `empty` placeholder instead. It is the ambient glance:
for the full picture, `o` opens the run view.

The per-service run view shows **one** full-screen pane at a time (`o` to enter from the
list, `o` / `Esc` to leave): the selected service's own list row pinned as a header, then
either the flat **log** or the collapsible run **tree** filling the whole body, and a single
footer. `o` lands on the log; `Tab` swaps to the tree and back — the footer swaps to that
pane's legend, and each pane keeps its own scroll position. `s` on the tree scopes the log to
the node under the cursor **and** shows it (its title reads `Log · <node>` instead of
`Log · all`); the scope tracks the cursor as it moves, and `s` on the log un-scopes.

Each pane **follows the live frontier**: as a run opens nodes the tree auto-scrolls to keep
the deepest active node in view, and the log tails. `f` toggles follow in the shown pane,
`G` jumps to the frontier (tree) or the tail (log) and follows, any manual move
(`j` / `k` / `g`) disengages, and a `●` / `○` in the footer shows the state. When a pane's
content is taller than the pane a 1-column `░` track / `█` thumb scrollbar rides its right
edge — proportional to what is on screen, tracking the scroll offset (and the frontier
under follow), hidden when everything fits.

`afk top` picks its colours from the terminal it runs in, on the machine you sit at, so a
session attached over TCP paints as a local one would. When `COLORTERM` says `truecolor` or
`24bit` it paints the night look, a 24-bit palette in afkd's own colours: its own text and
gray tones on every cell, the `▶ Busy` accent in `#7aa2f7`, a deep blue parked `◇`, a `─`
rule under the load strip and another above the footer. An RGB triple is not something a
light theme can remap, so top first asks the terminal for its background (OSC 11, waiting at
most 100 ms): on a **dark** background it paints the night look, and on a **light** one the
day look, the same marks and rules in darker triples tuned on white, the accent `#225ec8` and
bold names in `#1a1b26`. A terminal that does not say gets the 16 ANSI colours, as does any
terminal that does not advertise 24-bit colour, so every hue is one your theme defines. A
present, non-empty `NO_COLOR` turns colour off, and neither it nor a 16-colour terminal is
asked. Those two share one layout. The 24-bit looks move more than hues: the column headers
lose their bold, the header spells `0 down` when nothing is down, the rules take the blank row
under the load strip and one row above the footer, and each load graph sits on a chip in a
colour of its own, with round ends where the terminal draws the Powerline caps (kitty, ghostty,
WezTerm, Windows Terminal) and square ends elsewhere, eight columns in all.

---

## Options

| Option | Where | What it does |
|---|---|---|
| `@host[:port]` | `afk top`, `afk status`, `afk runs`, `afk queue`, `afk validate`, `afk doctor`, the control verbs (`start`, `stop`, `restart`, `run`, `stop --abandon`) and `afk reload` | Names the daemon to aim at, anywhere in the arguments — `afk @orion top` and `afk top @orion` are the same invocation. The port defaults to `8788`. Given to any other command — `plugins`, `install`, `update`, `uninstall`, `lint`, `test`, `doc`, `self-uninstall`, `self-update`, `cloud`, `trace`, `fmt`, a script, `--install`, or the bare run — it is unrecognised input. The ten verbs that act on this host alone say so: `plugins`, `install`, `update` and `uninstall`, which read and write this host's own plugins root, `lint`, `test` and `doc`, which read this host's config files, `self-uninstall` and `self-update`, which act on this host's own afkd, and `cloud`, which joins this machine to an organization. The refusal names the host-local rule and tells you to run the verb on that host instead; `trace`, `fmt` and the rest are refused without that hint. The daemon binary refuses a target as an afk word: it exits `2` and names the afk command to type instead. |
| `-v`, `--verbose` | a script, before its path | Narrates each step of the script's run on stderr, in the supervising mode's format, with an agent's live output. Without it, stderr holds only what went wrong: [Output](#afk-file-args--run-a-script). |
| `--log-format console\|json` | the bare run, a script before its path, `afk validate`, `afk doctor` and `afk lint` | For the run, the format of afkd's **own** records — the console stream and the daemon log. For a script, the format of afk's lines on stderr, its narration and what went wrong; stdout stays the script's own. `console` is the default; `json` emits one object per line, for a journal. Neither format reformats child output, so a run log is unaffected — but what reaches the *terminal* is always rendered as printable cells, so an escape sequence in a log line cannot repaint your screen. For `validate`, `doctor` and `lint`, `json` writes each config diagnostic as one JSON object per line on stderr — `file`, `line`, `col`, `end_line`, `end_col`, `severity`, `message`, `source`, `hints`, `notes` — in place of the card's rows; the verdict on stdout is unchanged. The run under `json` writes an invalid config's findings the same way but prints no verdict, so its stdout holds JSON records alone and exit `1` is the verdict. |
| `--install FILE` | alone | Copies a `.afk` file into the daemon's config folder and hands it to a running daemon: [`afk --install FILE`](#afk---install-file--hand-a-files-services-to-the-daemon). Beside a command word, a config path, a target or another run option it is unrecognised input. |
| `--abandon` | `afk stop` only | Makes the stop an abandon: `afk stop --abandon SERVICE` settles a service wedged in a stop and leaks its thread. Anywhere in the arguments, like any option; beside any other command it is unrecognised input. |
| `--check` | `afk fmt` only | Changes nothing: lists each file that would change and exits `1` if there is one. Anywhere in the arguments; beside any other command it is unrecognised input. |
| `--update` | `afk test` only | Writes each `inspect`'s missing or changed `want` into its file, and prints a line for each file it wrote: [`afk test`](#afk-test-path-name--run-a-configs-tests). Anywhere in the arguments; beside any other command it is unrecognised input. |
| `--key KEY` | `afk cloud join` only | Joins with the organization's join key, from its Join keys page, with no browser: [`afk cloud join --key KEY`](#afk-cloud--join-this-machine-to-an-organization). Anywhere in the arguments; with no key, given twice, or beside any other command it is unrecognised input. |
| `--yes`, `--config`, `--dry-run` | `afk self-uninstall` only | `--yes` removes every item but your configuration without asking, `--config` adds the configuration too, and `--dry-run` only lists. Anywhere in the arguments; beside any other command they are unrecognised input. |
| `--nightly`, `--stable` | `afk self-update` only | Moves afk and afkd to the newest release of that channel: the nightly built from every master push, or the newest stable release. One of the two at most. Anywhere in the arguments; beside any other command they are unrecognised input. |
| `-h`, `--help` | anywhere | Prints the usage screen and exits `0`; beside `test`, `afk test -h` prints the test screen instead: its usage, `--update` and the fakes a test may set, for commands, the network and the file system ([`afk test`](#afk-test-path-name--run-a-configs-tests)). |
| `-V`, `--version` | anywhere | Prints the version string and exits `0`: `0.2.600`, or on a nightly release binary `0.2.600 (nightly <commit>)` with the full commit hash it was built from. |

`--log-format` belongs to the run, a script, `validate`, `doctor`
and `lint`, `-v` to a script, `--check` to `fmt`, `--update` to `test`, `--key` to `cloud join`, `--yes`, `--config` and `--dry-run` to
`self-uninstall`, and `--nightly` and `--stable` to `self-update`:
given alongside any other command word they are unrecognised input, refused by name. Any unknown switch, or a switch given a value it does not take (`--help=x`), is refused the same way,
even when the rest of the invocation is valid:

```text
afk: refusing unrecognized input: --bogus
```

---

## Where afkd keeps its files

afkd splits its files across two XDG base directories:

| Family | Directory | Holds |
|---|---|---|
| **config** | `$XDG_CONFIG_HOME/afkd`, else `~/.config/afkd` | `daemon.afk` and its packages, your own `skills/`, and any installed `plugins/`, each plugin's settings beside it as `plugins/@scope/name.afk` |
| **state** | `$XDG_STATE_HOME/afkd`, else `~/.local/state/afkd` | the run lock, the control socket, `status.json`, `claims.json`, `due.json`, `codex-sessions.json`, `codex-rollouts/`, `daemon.log`, the credential of a machine joined to an organization, `cloud.json`, the run corpus under `runs/<service>/<run>/`, a configuration's under `runs/<configuration>/`, and each installed plugin's own directory under `plugin-state/@scope/name/` |

The run corpus is transcript history, which is what the XDG spec files under
state. To put it on another disk on its own, point
[`runs_dir`](configuration.md#daemon) at one.

Setting **`$AFKD_HOME`** to an absolute path collapses both families into that one
directory, used verbatim — it names afkd's own directory, not a `$HOME` stand-in —
and wins over both the `$XDG_*` variables and `$HOME`. That is the knob the
packaged unit uses, and the one a test suite running several daemons under one
user reaches for. A relative or blank value of any of these counts as unset.

Only one daemon may own a given **state** directory at a time, whatever config it
loads: a second one refuses on the lock.

[`afk self-uninstall`](#afk-self-uninstall--remove-afkd-from-this-machine) removes
all of it but your config family, and that too when asked.

---

## Running under a service manager

A bare `afkd` is already headless: no TTY, structured logs to stdout, signals
handled. **SIGTERM** drains in-flight agents before exit, **SIGHUP** hot-reloads
the config (with no answer — `afk reload` is the same reload with one),
and the pid-stamped state lock above refuses a second instance;
`afk status` prints what a running one is doing, from the `status.json` beside
that lock.

To run it unattended under systemd, use the reference unit at
[`packaging/afkd.service`](../packaging/afkd.service). It is a **user unit of
the `afkd` user**, so afkd and the scope of each run it starts sit on one
service manager. The unit wires SIGHUP to `systemctl reload`, respawns on a
clean exit, as a self-update's drain ends, and on a crash, and gives the drain a
generous stop timeout. Point
`--log-format json` at journald and pipe through `jq`. Keep API keys and forge
tokens in the unit's `EnvironmentFile`, never in the committed config. The
`afkd` user's own manager reads that file, not root, so it must be readable by
that user: `chown root:afkd /etc/afkd/afkd.env` and `chmod 0640
/etc/afkd/afkd.env`. A file only root can read is skipped without a word
(the `-` of `EnvironmentFile=-`), and every `@{env:…}` then fails the config.
The unit sets no `ProtectSystem=`, `ReadWritePaths=` or `PrivateTmp=`: in a
user unit they imply `PrivateUsers=`, which needs unprivileged user
namespaces on the host.

Install it as root, with both binaries in `/usr/local/bin`:

```sh
useradd --system --create-home --home-dir /var/lib/afkd afkd
loginctl enable-linger afkd     # the user's manager starts at boot, with no login
chown root:afkd /etc/afkd/afkd.env && chmod 0640 /etc/afkd/afkd.env   # if you keep secrets there
install -d -o afkd -g afkd /var/lib/afkd/.config \
  /var/lib/afkd/.config/systemd /var/lib/afkd/.config/systemd/user
install -o afkd -g afkd -m 644 packaging/afkd.service \
  /var/lib/afkd/.config/systemd/user/afkd.service
systemctl --user -M afkd@ daemon-reload
systemctl --user -M afkd@ enable --now afkd
```

**Each run is a scope of its own.** Every command and agent a run starts joins
a transient systemd scope, made on the user manager with `StartTransientUnit`
and stopped when the run ends. Its `MemoryMax` and `MemorySwapMax` are its
jail's `memory` and `swap`, or else 80 % of what afkd itself may use: the
tightest `MemoryMax` and `MemorySwapMax` on the chain of cgroups above afkd,
or the machine's RAM and swap when none sets one. A run that reaches its
ceiling has the kernel's OOM killer take its largest process, and that process
alone: the scope is created with `OOMPolicy=continue`, which leaves
`memory.oom.group` at 0, so the rest of the scope's processes go on. That is
on purpose: `OOMPolicy=kill` would have systemd stop the whole scope at the
first kill, and its cgroup would be gone before afkd reads the scope's
`memory.events` to tell the step it ran out of memory. A shell or an agent
therefore carries on after its killed child, and the step still ends with
`out of memory` in its `run.log`, because the scope's `memory.events` counts
the kill. afkd and every other run carry on.

Each scope is bound to afkd's own unit, with `BindsTo=`, `PartOf=` and
`Before=`. Whatever stops that unit stops every scope: a `systemctl stop`, a
restart, a crash or a `SIGKILL`. A stop lets the run in flight drain first,
since the scopes stop only after afkd's own process has, and a restart is
immediate: systemd does not wait on a process a run left behind, which is in
its scope and not in the unit's cgroup. A scope's processes get `SIGKILL`, so
a run that detached a process, or backgrounded one and ended, has none left
once its scope stops.

afkd asks systemd at start whether it can do this, and says why it cannot,
once, in `daemon.log` and on the `memory` row of `afk doctor`. Runs go
**uncapped** when:

- afkd is not running in a systemd unit, as in a container with no systemd;
- afkd is not root and its unit belongs to the system manager, which refuses a
  user's scopes: a system unit with a `User=`, or the scope of a login over
  `ssh`. The reason names the user unit above as the fix. Run by hand from a
  desktop terminal, whose scope is the user manager's, afkd caps its runs;
- the memory controller, or swap accounting, is off in afkd's cgroup;
- the host has no cgroup v2 hierarchy, or systemd is older than 253, the
  first that sets `OOMPolicy=` on a scope; or
- the manager does not answer `busctl`. afkd reaches a user manager over the
  user's own D-Bus, which systemctl itself does not need, so a host with no
  user bus, such as a Debian server without the `dbus-user-session` package,
  says `Failed to connect to bus`; install that package and restart the user
  manager, or reboot.

A jail that sets its own ceiling refuses its steps then, rather than run them
uncapped.

**An existing install** of the old system unit moves to the user unit, because a
self-update replaces the binary, never the unit file. As root, stop and disable
the system unit and delete its file:

```sh
systemctl disable --now afkd
rm /etc/systemd/system/afkd.service
systemctl daemon-reload
```

Then follow the steps above, with `/var/lib/afkd` as the state directory. Where
the `afkd` user exists already, skip `useradd` and make that directory its home,
which is where its manager reads the unit from:

```sh
usermod --home /var/lib/afkd afkd
```

The old file's `ExecStart` carries a switch the daemon no longer takes, so a
copy left in place refuses to start. If the old unit read secrets from
`/etc/afkd/afkd.env` as root, make the file readable by the `afkd` user as
above: its own manager reads it now.

Under a daemon, the live tail of afkd's own narration is the journal. As root,
match the user unit by its field: journalctl's own user-unit filter would also
match the caller's own uid, and the `afkd` user, a system user, logs to the
system journal:

```sh
journalctl _SYSTEMD_USER_UNIT=afkd.service -f -o cat
```

That is the tree of each run's steps and its faults — what each service is *doing*.
Each run's *verbatim* agent and command transcript is deliberately kept off the
journal (it is a firehose) and lives complete in that run's `run.log`, under the
service's run tree in `runs_dir`. Running `afkd` **by hand** on a terminal still
prints that transcript where you can see it.

---

## Exit codes

| Code | Meaning |
|---|---|
| `0` | Success — a script whose `main` returned, a clean validate, a ready host, a reachable daemon, a control verb the daemon did (or had already done), a reload that went live, a queue lane read or set, every file `fmt` was given formatted, a `self-update` that replaced the binary or found it already the newest, or a run that drained gracefully. |
| `1` | Failure — a script that failed or did not load, the config did not load or construct, a daemon could not be reached, a trace could not be read, a tool server could not be reached, a run corpus could not be listed, a readiness pass was refused, a control verb was declined or named a service the daemon does not have, a reload did not go live, a queue lane could not be read or does not exist, a `self-uninstall` that left something it was asked to remove or could not stop the daemon, a `self-update` refused (a source build, a package manager's binary, a directory it cannot write) or one whose download could not be fetched, matched its checksum or ran, a plugin could not be fetched, believed, built, placed or removed — including one already installed, one nobody has installed, one whose kind your config still names (`uninstall`), one whose new version your config would not load against (`update`), a name the index does not list, an index that could not be reached or read, and a listed name whose own source could not be fetched — a file `fmt` could not parse, read or write, one `fmt --check` would change, a `lint` that found a rule broken, a `cloud` join or leave that was refused or failed, a server `cloud` could not reach or that removed this machine, a run or a reload on a machine whose credential file cannot be read, a command's answer that could not be written to stdout, such as on a full disk, or an unexpected fault escaped. |
| `2` | Usage error — a script after an option other than its own `-v` and `--log-format`, a `-v` with no script after it, an unknown switch or one given a value it does not take, a surplus positional, a run-only option behind a command word, a `trace` with nothing to render, a `tool-proxy` with no socket, a control verb with no service, an `install` with no source or an `uninstall` with no plugin, an `--install` with no file, a config path beside a remote `doctor`'s target, an `@host` target beside `lint`, a queue's capacity outside the accepted range, `--check` behind any command but `fmt`, `fmt -` beside a path, a config path given to the run on a machine joined to an organization, an action word `cloud` does not take, `--key` beside anything but `cloud join`, a `self-update` given both `--nightly` and `--stable`, or a `self-uninstall` off a terminal without `--yes`. |
| `3` | Host not ready — `doctor` only: the config is valid, but a readiness probe failed or could not be determined. Never for a daemon that could not be asked, which is a `1`. |
| `130` | Forced quit — a second interrupt during the drain, or a script stopped by `Ctrl-C`. |

A closed stdout, as `head` leaves it in `afk runs | head` once it has its lines, ends what a
command prints as its answer and not the command: it runs to its end, says nothing about it and
exits with its own code, so `afk self-uninstall --yes | head` still removes all it lists. Any
other fault writing that answer, such as a full disk, is named on stderr and turns a `0` into a
`1`. Three writers keep their own rule. The lines a running daemon prints on stdout, the service
plan or joined line it starts with and the records it logs, are dropped when they cannot be
written, and the daemon runs on with its exit code unchanged, whatever its `--log-format`. `afkd
tool-proxy`, the bridge afkd starts for an agent, ends with `1` once its stdout is gone. A
script's print that cannot write ends the script there with exit 0
([`io`](language/reference.md#1411-io)).

---

## See also

- [Getting started](getting-started.md) — install, first run, and where to go next.
- [Concepts](concepts.md) — service, trigger, run, agent, jail, daemon.
- [Configuration reference](configuration.md) — the config vocabulary.
- [Glossary](glossary.md) — one canonical word per concept.
