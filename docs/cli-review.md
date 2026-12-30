# CLI review

> Living ledger — appended per round; true as of its last round (2026-12-19, commit f847eb9aa), not necessarily at HEAD.

## What this file is

Nothing is released yet, so a command's or a flag's name can still change without anyone
migrating. After 1.0 it cannot. The CLI grew one command at a time, and this file holds the
review that weighs its names and flags together, one round at a time.

A round goes through every command, subcommand and flag in [`docs/cli.md`](cli.md) and says,
for each, what it does, whether its name says that, whether it is spelled the way its siblings
are, and a verdict: **keep**, **rename**, **merge** or **remove**.

A review records. It does not rename anything: each rename, merge or removal that comes out of
it is a change of its own, written out at the end of the round under
[Open points](#open-points). The one change a round makes itself is to text that disagrees
with the CLI: where `docs/cli.md`, `afk --help` or `afkd --help` say a different thing from
what `afk` does, the round fixes the text and no command changes its behaviour.

A rename drops the old spelling and keeps no alias: [ADR-0069](adr/0069-no-backward-compat-before-1.0.md)
allows no backward-compatibility code before 1.0, so the old word is refused as unrecognised
input, exit `2`, the way any unknown word is.

Each open point is numbered `<round>.<n>`, so a decision or a later round can cite it, and
each ledger row names the one it belongs to.

A new round goes below the last, under `## Round N — DATE, commit HASH`. Earlier rounds are
never edited, so each stays the record of what was read when; a later round that finds an
earlier finding settled, or wrong, says so in its own text and cites the number.

## Round 1 — 2026-12-19, commit f847eb9aa

### What was read

- The commit: `f847eb9aa`, master on 2026-12-19.
- [`docs/cli.md`](cli.md), whole: the commands table, each command's section, the Options
  table and the positionals paragraph under the commands table.
- `afk --help` and `afkd --help`, as the binaries print them (`crates/cli/src/render.rs`).
- `crates/cli/src/args.rs` `parse`, which decides what `afk` accepts, and
  `crates/cli/src/daemon_args.rs`, which decides what `afkd` refuses.
- Who reviewed: an agent, reading as the designer of a command line would, one who has to
  live with each name for years.

### The CLI as a whole

`afk` takes every command a person types, and `afkd` is the daemon alone. That split is right
and the review keeps it: `afkd [PATH]` supervises, its four helpers are programs it starts
itself, and it refuses an afk word by naming the afk command to type.

Most of the surface is the kind of name a reader guesses right: `validate`, `doctor`, `lint`,
`status`, `top`, `start`, `stop`, `restart`, `reload`, `fmt`, `trace`. The verbs that watch
and the verbs that drive a daemon take the same `@host[:port]` target anywhere in the line,
and the host-local ones say why they refuse it.

Where it strains is four places, each a name that collides with another one or says less
than the thing does:

- **Three installs.** `afk --install FILE` adds a config file, `afk install SOURCE` fetches a
  plugin, and `afk self-update` and `afk self-uninstall` move afkd itself. The word means a
  different thing in each. The docs have to say "it is not the plain `uninstall`", and the
  help row for `update` has to end "afkd itself: self-update".
- **Three updates.** `afk update` advances plugins, `afk self-update` replaces afkd, and
  `afk test --update` rewrites the `want` of an `inspect` in a source file.
- **A flag that is a verb.** `--install` stands alone and takes the place of a command, and
  `stop --abandon` turns `stop` into a different action with rules of its own.
- **Flags that read as something else.** `--config` reads as a path to a config, and
  `--nightly` with `--stable` are two flags for one choice.

### The ledger

The columns are what the thing does, whether its name says that, whether it is spelled like
its siblings, the verdict, and the point, cited by its number in [Open points](#open-points).

| Item | What it does | Does the name say it | Spelled like its siblings | Verdict | Point |
|---|---|---|---|---|---|
| `afkd [PATH]` | Supervises the config headlessly: loads it, arms every trigger, stays in the foreground. The default action, and the only mode that seeds a missing config. | Yes: the daemon binary, run bare. | Yes: an optional `PATH` as `validate`, `doctor` and `lint` take, defaulting to the default config. | keep | — |
| `afk FILE [ARGS...]` | Runs a script, a `.afk` file with a `main` proc, once in the foreground with no daemon, handing it every word after the path. | Yes: a script has no verb of its own, and the file is the command, as a `#!/usr/bin/env afk` line needs. | Yes: the one invocation that is not a command word, and a command word always wins, so `./validate` runs a file. | keep | — |
| `-v`, `--verbose` | Before a script's path: narrates each step on stderr. | Yes: the usual pair. | Yes: the only option with a short form besides `-h` and `-V`, and `-V` is capital so `-v` stays free. | keep | — |
| `--log-format` | `console` or `json`: the format of afkd's own records, a script's narration, or the diagnostics of `validate`, `doctor` and `lint`. | Yes. | Yes: takes its value attached by `=` or as the next word, and refuses a missing or unknown one. The one flag with a closed set of values, which [1.7](#17-a-self-update-channel-is-chosen-with---channel-nightlystable) copies. | keep | — |
| `afk --install FILE` | Copies a `.afk` file into the daemon's config folder, validates the config with it there, reloads a running daemon and starts the file's services. | No: nothing is installed. A file's services are added to the daemon. And `install` is already the plugin verb, `afk install SOURCE`. | No: the only option that stands in for a command, and it must stand alone, refused beside a command word, a path, a target or another run option. | rename: `afk add FILE` | [1.1](#11-a-files-services-are-added-to-the-daemon-with-afk-add-file) |
| `@host[:port]` | Names the daemon to aim at, anywhere in the arguments. The port defaults to `8788`. Taken by `top`, `status`, `runs`, `queue`, `validate`, `doctor`, the control verbs and `reload`. | Yes: an address, and a plugin's `@scope/leaf` is told apart by its `/`. | Yes: position-free, like no other argument, and refused everywhere else, with a host-local hint for the verbs that act on this machine. | keep | — |
| `afk validate [PATH]` | Loads and constructs the config offline, then reports; with a target, asks that daemon whether its config still loads. | Yes. | Yes: the shape `doctor` and `lint` share. | keep | — |
| `afk doctor [PATH]` | `validate`, plus a host-readiness probe: can this box run what the config asks for? | Yes: the word is the one `brew` and `flutter` use for the same check. | Yes. | keep | — |
| `afk lint [PATH]` | `validate`, then the lint rules over the config and every file it loads. Local files only. | Yes. | Yes. | keep | — |
| `afk test [PATH] [NAME…]` | Runs the tests of the config's packages, or those whose name holds a `NAME`. | Yes. | The verb, yes. Its `PATH` rule, no: the first word is a path only if it ends in `.afk`, while `afk doc` tells a path by a longer rule and defaults differently. | keep | [1.6](#16-test-and-doc-take-their-path-by-one-rule-and-doc-defaults-like-the-rest) |
| `afk doc [PATH] PACKAGE [NAME]` | Shows what a package declares, one entry for each name, or one name in full. | Yes: it documents a package's names. | The verb, yes. Its `PATH` rule and its default, no: it is the one command whose omitted `PATH` is the current directory, where every other uses the default config. | keep | [1.6](#16-test-and-doc-take-their-path-by-one-rule-and-doc-defaults-like-the-rest) |
| `afk status` | Reports a daemon's liveness and per-service state. | Yes. | Yes: takes no positional, only a target. | keep | — |
| `afk runs [SERVICE]` | Lists the runs on a daemon's disk, newest first: the pairs to hand `afk trace`. | Yes: the plural noun lists, where `run` is the verb. | Yes: an optional service, the way `queue`'s lane is optional. | keep | — |
| `afk top` | Attaches the live dashboard to a running daemon. | Yes: after the Unix `top`, a live view of what is running. | Yes: no positional, a target. | keep | — |
| `afk plugins` | Lists the installed plugins: name, version, shape, kinds, source. | Yes: a noun that lists, as `status` and `runs` do. | Yes, and it is the word the plugin verbs belong under. | keep: it becomes the group the plugin verbs live in | [1.3](#13-plugin-verbs-live-under-afk-plugins-install-update-and-uninstall) |
| `afk install SOURCE` | Fetches a plugin from a path, a git URL, a tarball URL or a published name, validates it and places it under the config directory. | Not alone: it installs a plugin, and the reader cannot tell that from afkd or from a config file. | No: the `self-` pair carries its object, the plain ones do not. | rename: `afk plugins install SOURCE` | [1.3](#13-plugin-verbs-live-under-afk-plugins-install-update-and-uninstall) |
| `afk update [NAME]` | Advances one installed plugin, or every one of them, from its recorded source. | Not alone: its help row has to add "afkd itself: self-update". | No: the same bare word as `test --update` and as half of `self-update`, with three meanings. | rename: `afk plugins update [NAME]` | [1.3](#13-plugin-verbs-live-under-afk-plugins-install-update-and-uninstall) |
| `afk uninstall NAME` | Removes an installed plugin: its directory and its state directory. | Not alone: `self-uninstall`'s section opens by saying it is not this. | No, as `install` and `update`. | rename: `afk plugins uninstall NAME` | [1.3](#13-plugin-verbs-live-under-afk-plugins-install-update-and-uninstall) |
| `afk self-uninstall` | Removes everything afkd left on this machine, asking per item, and keeps your configuration unless told otherwise. | Yes: the `self-` prefix says whose it is. | Yes: pairs with `self-update`. | keep | — |
| `afk self-update` | Replaces this `afk` and the `afkd` beside it, as a pair at one version, with the newest release of their channel. | Yes. | Yes. | keep | — |
| `afk trace RUN` | Re-renders a run's tree from its `trace.jsonl`, offline, ended or still running; given a service alone, its newest run. | Yes. | Yes: its `RUN` is the `<service>/<run>` pair `afk runs` prints, or a service alone. The placeholder was `[PATH]`, which was wrong twice, since no argument is a usage error, exit `2`, and a run is not only a path. Fixed in this round, in the help screen and the page. | keep | — |
| `afk start SERVICE` | Re-arms a stopped service on a running daemon. | Yes. | Yes: the control verbs share one required `SERVICE` and a target. | keep | — |
| `afk stop SERVICE` | Parks a service, draining whatever it has in flight. | Yes. | Yes. | keep | — |
| `afk restart SERVICE` | Drains a service and re-arms it, in one command. | Yes. | Yes. | keep | — |
| `afk run SERVICE` | Runs an armed service now, once, on a daemon that already is. | Yes. Against `afk FILE` it does not collide: a script has no verb, so the first word is a command word or a file and never both, and `run` sits with `start`, `stop` and `restart`. | Yes: a control verb. | keep | — |
| `afk stop --abandon SERVICE` | Abandons a service wedged in a stop: force-settles it, kills the run's process group and leaks the thread. | No: it is not a stop. A plain `stop` never cuts a run, and this is the only verb that does. | No: it is a flag that turns a verb into another with rules of its own: valid only mid-stop, reporting `abandoned`. | rename: `afk abandon SERVICE` | [1.5](#15-a-wedged-stop-is-abandoned-with-afk-abandon-service) |
| `afk reload` | Asks a daemon to re-read its own config and apply it. | Yes. | Yes: names no service and no file. | keep | — |
| `afk queue [LANE] [CAPACITY]` | Lists a daemon's queue lanes, reads one lane's capacity, or sets it for as long as the daemon lives. | Yes. | Yes: two optional positionals. The placeholder was `[NAME]`, and `NAME` is a plugin elsewhere; fixed in this round, in the help screen, the page and the capacity refusal. | keep | — |
| `afk fmt [PATH...]` | Rewrites `.afk` files in the one canonical style, in place; with `--check`, only lists the ones that would change. | Yes: after `gofmt` and `cargo fmt`. | Yes. It writes its ellipsis as three dots, where `test [PATH] [NAME…]` writes the character: a typography point, not a name. | keep | — |
| `afk cloud` | Says which organization on app.afkd.sh this machine is joined to, and what its daemon runs. | Yes. | Yes: the bare word shows, and the action words `join` and `leave` follow, the shape [1.3](#13-plugin-verbs-live-under-afk-plugins-install-update-and-uninstall) copies. | keep | — |
| `afk cloud join [--key KEY]` | Joins this machine to an organization, by a link a person opens or with a join key. | Yes. | Yes. | keep | — |
| `afk cloud leave` | Takes this machine out of its organization and deletes its credential. | Yes. | Yes. | keep | — |
| `--check` | With `fmt`: changes nothing, lists what would change, exits `1` if any. | Yes: `cargo fmt --check` is the same word. | Yes, beside `--dry-run`: the two are not one flag. `--check` is a verdict, exit `1` if a file would change, and `--dry-run` only lists and exits `0`. | keep | — |
| `--update` | With `test`: writes each `inspect`'s missing or changed `want` into its file. | No: it rewrites source, and says nothing of what it updates. And `update` is a verb here. | No: three meanings of `update`. | rename: `--accept` | [1.2](#12-a-tests-expected-outputs-are-written-with-afk-test---accept) |
| `--key KEY` | With `cloud join`: joins with the organization's join key, with no browser. | Yes. | Yes: a value flag, given once. | keep | — |
| `--yes` | With `self-uninstall`: removes every item but your configuration without asking. | Yes. | Yes: the usual word. | keep | — |
| `--config` | With `self-uninstall`: adds your configuration to what `--yes` removes. | No: it reads as a path to a config, as it does in most tools. | No: `--yes` and `--dry-run` say what they do. | rename: `--include-config` | [1.4](#14-self-uninstall-takes-your-configuration-with---include-config) |
| `--dry-run` | With `self-uninstall`: lists what would be removed and changes nothing. | Yes: the usual word. | Yes. | keep | — |
| `--nightly`, `--stable` | With `self-update`: move to that channel's newest release; at most one of the two. | Yes, each alone. Together they are one choice. | No: the one place a closed choice is two flags, where `--log-format` takes a value. | merge: `--channel` with `nightly` or `stable` | [1.7](#17-a-self-update-channel-is-chosen-with---channel-nightlystable) |
| `-h`, `--help` | Prints the usage screen and exits `0`; beside `test` it prints the test screen. | Yes. | Yes. | keep | — |
| `-V`, `--version` | Prints the version string and exits `0`. | Yes. | Yes: capital, so `-v` stays the script's. | keep | — |
| `afkd tool-proxy SOCKET` | The bridge afkd starts for an agent given procs as tools: its CLI runs it as an MCP server. | Yes. | Yes: the one required positional, a socket. Not typed by hand. | keep | — |
| `afkd jail-net NETWORK -- PROGRAM…` | The launcher every jail starts through: raises the network walls and runs the program behind them. The `--` ends the network lists, the way it ends options in any tool. | Yes. | Yes. Not typed by hand. Its `PROGRAM…` was written `PROGRAM` in the help screen and `llms.txt`; fixed in this round. | keep | — |
| `afkd jail-net` with `--check` | With no network and no program, borrows `fmt`'s `--check` flag to say whether this kernel can raise the walls: exit `0`, or `125` with what is missing. | Yes: the same dry question `fmt --check` asks. | Yes, and the only one an operator might type, for a diagnosis. | keep | — |
| `afkd jail-connect HOST PORT` | The bridge a confined `ssh` reaches a listed name through, as its `ProxyCommand`. | Yes. | Yes. Its page row and its `llms.txt` line lacked the "Not one you run by hand." its siblings end with; fixed in this round. | keep | — |
| `afkd jail-eval SETUP…` | The process a jail's code runs in, which the daemon starts and sends the block to over a socket. | Yes. | Yes. Its `SETUP…` was written `SETUP` in the help screen and `llms.txt`; fixed in this round. | keep | — |

### What comes out of it

Seven findings, each a rename or a merge, each with an open point below:

| # | Finding | Verdict | Rows |
|---|---|---|---|
| 1.1 | `--install FILE` is a flag standing in for a command, and `install` is the plugin verb | rename: `afk add FILE` | `--install FILE` |
| 1.2 | `test --update` shares a word with the plugin verb and `self-update` | rename: `--accept` | `--update` |
| 1.3 | The plugin verbs are bare and collide with `self-update` and `self-uninstall` | rename: under `afk plugins` | `plugins`, `install`, `update`, `uninstall` |
| 1.4 | `--config` reads as a path to a config | rename: `--include-config` | `--config` |
| 1.5 | `stop --abandon` is another verb behind a flag | rename: `afk abandon SERVICE` | `stop --abandon` |
| 1.6 | `doc` and `test` tell a leading `PATH` by different rules, and `doc` defaults to a different place | one rule, one default | `test`, `doc` |
| 1.7 | `--nightly` and `--stable` are one choice in two flags | merge: `--channel` | `--nightly`, `--stable` |

What stays, and why, where a reader might expect a change:

- **`afk run SERVICE` against `afk FILE`.** Keep. A script has no verb, so the first word
  is a command word or a file and never both, and nothing collides. `run` sits with `start`,
  `stop` and `restart`, the verbs that drive a service on a daemon.
- **`afk queue [LANE] [CAPACITY]` and `afk trace RUN`.** Keep. Each was misspelled by its
  placeholder alone, `NAME` and `[PATH]`, and the round fixed that in the help screen and the
  page.
- **`runs` against `run`.** Keep: the plural lists, the verb runs, and `runs` prints the
  pairs `trace` takes.
- **`afkd`'s four helpers.** Keep. They are not typed by hand, and the page and the help
  screen say so.

### Drift fixed in this round

The round fixes text that disagreed with the CLI, and only that. No command or flag changes
its behaviour.

- `trace [PATH]` is `trace RUN` in the help screen, the page, its heading and anchor, and
  `llms.txt`, as `afk trace` with no argument is a usage error, exit `2`; and the help
  screen's row of examples says "Render a run's tree from its trace.jsonl."
  where it said "a completed run's", though a running one renders too.
- `queue [NAME] [CAPACITY]` is `queue [LANE] [CAPACITY]` in the help screen, the page, its
  heading and anchor, `llms.txt`, the doc comments that spelled it and the capacity refusal,
  `afk queue LANE [0-32]`, with the test that holds it.
- `jail-net NETWORK -- PROGRAM` and `jail-eval SETUP` are `PROGRAM…` and `SETUP…` in
  `afkd --help` and `llms.txt`, as the page writes them, and the page's heading for `jail-net`
  names its arguments.
- The help rows for `self-update`, `run` and `uninstall` say what the page says: `self-update`
  replaces the `afk` and the `afkd` beside it, `run` runs "a manual service" and not "a
  manual trigger", and `uninstall` removes the plugin's directory and its state directory.
- The page's row for `jail-connect` ends "Not one you run by hand." like its siblings, and its
  `llms.txt` line says "not run by hand".
- The page's `@host[:port]` row lists where `parse` takes a target, `top`, `status`, `runs`,
  `queue`, `validate`, `doctor`, the control verbs and `reload`, and says it is refused
  everywhere else, with the host-local hint for `plugins`, `install`, `update`, `uninstall`,
  `lint`, `test`, `doc`, `self-uninstall`, `self-update` and `cloud`. It had left out `runs`,
  `queue` and `reload`, and `test` and `doc` from the verbs that say why.
- The positionals paragraph names `test` (a path, then any number of names), `doc` (an
  optional path, a package, an optional name) and `trace` (one required run) beside `queue`
  and `fmt`, and says `doc` defaults to the current directory, not the default config.
- A new test, `the_cli_page_tabulates_every_help_row_by_its_label`, holds the page's commands
  table to the label of every row of both help screens, so this drift cannot come back
  unseen.

## Open points

Seven points, one for each finding: what is wrong with the name, what to do about it, and what
was considered and rejected.

### 1.1 A file's services are added to the daemon with afk add FILE

**Problem**

`docs/cli.md` commands table, and the help screen's `USAGE` and `OPTIONS` rows:

    | `afk --install FILE` | one `.afk` file | Copies the file into the daemon's config folder, validates the config with it there, reloads a running daemon, ...
    afk --install FILE   Copy FILE into the daemon's config, validate it and reload.
    --install FILE       Copy a .afk file into the daemon's config, validate, reload and start its services.

It installs nothing: it adds a file's services to a daemon, which starts them. And `install`
is already a verb of this CLI, `afk install SOURCE`, which fetches a plugin. The two do
different things under one word, and `--install` is the only option that stands in for a
command: it must stand alone, and is refused beside a command word, a path, a target or
another run option.

**What to do**

Make it a command word, `afk add FILE`, with the behaviour of `--install FILE` unchanged:
copy the file into the daemon's config folder, validate in place, reload, start its services
and print each one's arm. `add` is reserved like every command word, so a file called `add`
is spelled `./add`, and the daemon binary refuses it as an afk word and names `afk add`. `--install` is
removed with no alias ([ADR-0069](adr/0069-no-backward-compat-before-1.0.md)).

**Considered and rejected**

- `afk deploy`: it says the file is sent somewhere, to production, and nothing is: the
  file goes into the local config folder, and no `@host` target is taken.
- Reusing `install` once the plugin verbs move under `afk plugins`: it would leave two
  installs one word apart, `afk install FILE` for a config file and `afk plugins install
  SOURCE` for a plugin, and a file's services are added, not installed.

### 1.2 A test's expected outputs are written with afk test --accept

**Problem**

`docs/cli.md`'s Options table and the help screen:

    | `--update` | `afk test` only | Writes each `inspect`'s missing or changed `want` into its file, ...
    --update   With test: write each inspect's missing or changed want into its file.

and the failure a test with no `want` prints:

    inspect has no want yet, run afk test --update

`--update` rewrites the source of a test, and the word does not say what it updates. It is
also the third meaning of `update` in this CLI, beside `afk update`, which advances plugins,
and `afk self-update`, which replaces afkd.

**What to do**

Rename the flag to `--accept`: the actual output is accepted as the `want`. The message
changes with it, to `inspect has no want yet, run afk test --accept`, wherever it is written:
the language's runtime, `docs/cli.md`, the language reference and the tests that hold it.
`--update` is removed with no alias ([ADR-0069](adr/0069-no-backward-compat-before-1.0.md)).

**Considered and rejected**

- `--bless`: the word of one tool's test harness, and a reader outside it cannot guess it.
  `accept` is what a reviewer does to a changed snapshot.

### 1.3 Plugin verbs live under afk plugins: install, update and uninstall

**Problem**

`docs/cli.md`'s commands table and the help screen:

    | `afk install SOURCE` | a name, a path or a URL | Fetches a plugin from a local path, a git URL, ...
    | `afk update [NAME]` | an optional plugin name | ... Updates your *plugins*, not afkd itself: that is `afk self-update`. |
    | `afk uninstall NAME` | one plugin name | Removes an installed plugin: ...
    update [NAME]   Advance one installed plugin, or every one of them; afkd itself: self-update.

Three bare verbs carry no object, and a reader takes them for afkd's: the page has to say that
`self-uninstall` "is not the plain `uninstall`", and the help row for `update` has to end by
pointing at `self-update`. They are also the same words as `--install` and `test --update`.
The plugin commands are the only family spread over three top-level words and a listing,
`afk plugins`.

**What to do**

Move them under the listing: `afk plugins install SOURCE`, `afk plugins update [NAME]` and
`afk plugins uninstall NAME`, with their behaviour unchanged. A bare `afk plugins` still
lists, the way `afk cloud [join|leave]` shows with no action word, and the help screen's row
becomes `plugins [install|update|uninstall]`. The host-local rule moves with them: a target
beside any of them is refused with the hint that they act on this host's plugins root. The
top-level `install`, `update` and `uninstall` are removed with no alias
([ADR-0069](adr/0069-no-backward-compat-before-1.0.md)), so `afk update` is free.

**Considered and rejected**

- Keeping the top-level verbs: `update` and `uninstall` stay one word from `self-update` and
  `self-uninstall` and read as afkd's own, and the docs go on explaining that they are not.

### 1.4 Self-uninstall takes your configuration with --include-config

**Problem**

`docs/cli.md`'s Options table and the help screen:

    | `--yes`, `--config`, `--dry-run` | `afk self-uninstall` only | `--yes` removes every item but your configuration without asking, `--config` adds the configuration too, ...
    --yes, --config   With self-uninstall: remove every item but your config without asking; --config adds it.

`--config` reads as a path to a config, which is what it means in most tools, and `afk
self-uninstall --config` looks like a request to use one. It means the opposite of what a
reader guesses: remove my configuration too, the one thing the verb keeps by default.

**What to do**

Rename it `--include-config`, with its behaviour unchanged: with `--yes` it removes the
configuration too, and on a terminal it makes yes the configuration's default. `--config` is
removed with no alias ([ADR-0069](adr/0069-no-backward-compat-before-1.0.md)).

**Considered and rejected**

- `--purge`: in a package manager it means removing the configuration along with the package,
  and here the history, the state and the binaries are already removed by `--yes`, so the
  word would say more than the flag does.

### 1.5 A wedged stop is abandoned with afk abandon SERVICE

**Problem**

`docs/cli.md`'s commands table, its Options table and the help screen:

    | `afk stop --abandon SERVICE` | one service name | Abandons a service wedged in a stop. |
    | `--abandon` | `afk stop` only | Makes the stop an abandon: ...
    --abandon   With stop: abandon a service wedged in a stop, leaking its thread.

It is not a stop. The page says that a plain `stop` never cuts a run, and this is the only
verb that does: it force-settles the service, kills the run's process group and leaks the
thread. It is valid only on a service that is mid-stop, it reports `abandoned`, and it
poisons the service until the thread joins. A flag that turns one verb into another, with
rules of its own, is a verb. The help screen carries it as an `OPTIONS` row, `--abandon`,
so a reader looking for the verb among the `COMMANDS` does not find it there.

**What to do**

Make it a command word, `afk abandon SERVICE`, with the behaviour of `stop --abandon` unchanged
and the control verbs' target and required `SERVICE`. `--abandon` is removed with no alias
([ADR-0069](adr/0069-no-backward-compat-before-1.0.md)). The dashboard key it mirrors
stays as it is: that is the dashboard's own word, and this point does not touch it.

**Considered and rejected**

- Keeping `--abandon` as a flag of `stop`: the status quo, with the verb hidden behind a flag.

### 1.6 Test and doc take their PATH by one rule, and doc defaults like the rest

**Problem**

`docs/cli.md` for `afk test [PATH] [NAME…]` and `afk doc [PATH] PACKAGE [NAME]`, and the
paragraph under the commands table that says what a missing `PATH` means:

    | `afk test [PATH] [NAME…]` | an optional config path, then optional test names | ...
    | `afk doc [PATH] PACKAGE [NAME]` | an optional config path, a package, an optional name | ...
    Where a command takes an optional `PATH` and none is given, afkd uses the default config ...
    `PATH` is a file, or a directory, whose `daemon.afk` is read, and is the current directory by default, unlike the other commands.

`crates/cli/src/args.rs` `parse` tells a leading `PATH` two ways. `test` takes the first word
as a path only when it ends in `.afk`, so `afk test ./project` reads `./project` as a test
name. `doc` takes it when `looks_like_path` says so: it ends in `.afk`, is `.` or `..`, or
starts with `./`, `../` or `/`. And `doc` alone, when no path is given, reads the current
directory, where `validate`, `doctor`, `lint` and `test` use the default config.

**What to do**

One rule, `doc`'s `looks_like_path`, for both: a directory is a path to `test` as it is to
`doc`. And `doc` defaults to the default config like every other command, so a bare `afk doc
list` works with no config on disk, as it does today, and a package of the default config is
found without a path. No other behaviour changes.

**Considered and rejected**

- Every command defaulting to `.`: it changes what `afk validate`, `doctor`, `lint` and `test`
  check in a project directory, and the daemon's config is not a project's.

### 1.7 A self-update channel is chosen with --channel nightly|stable

**Problem**

`docs/cli.md`'s Options table and the help screen:

    | `--nightly`, `--stable` | `afk self-update` only | Moves afk and afkd to the newest release of that channel: ... One of the two at most. ...
    --nightly, --stable   With self-update: move to that channel's newest release.

and the refusal for both, `self-update moves to one channel: --nightly or --stable`. Two flags
carry one choice from a closed set, and a rule that they exclude each other has to be written
and refused by hand. `--log-format console|json` is the same choice written as one flag with
a value.

**What to do**

Replace them with `--channel nightly|stable`, with the behaviour of the two unchanged. A
missing or unknown value is refused as unrecognised input, exit `2`, as `--log-format`'s is,
and `--channel` is refused beside any other command. `--nightly` and `--stable` are removed
with no alias ([ADR-0069](adr/0069-no-backward-compat-before-1.0.md)).

**Considered and rejected**

- Keeping the two flags: the exclusion is a rule a value gets for free, and a third channel
  would be a third flag.
