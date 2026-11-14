<div align="center">

<img src="docs/images/afkd-mascot.png" alt="afkd" width="320" />

# afkd

</div>

afkd is a daemon that supervises AI agents — systemd for AI agents — and it is
programmed in the afkd language, a hybrid scripting language: one language for
scripts you run now, services the daemon runs on a schedule, agents you call
with a prompt, and the shell lines between them. You describe a job once — when it
runs, what it does, and which agent does it — and afkd runs it while you are
away from keyboard: on a clock, on a file change, on an inbound webhook, or on a
card landing in a tracker's list. Every command it runs on your behalf goes
through one confinement seam, and every run leaves a log and a replayable trace
behind.

Before you read further: afkd is Linux-only (its confinement backend is
Bubblewrap), it is built from source rather than installed from a package, it is
pre-1.0 (`0.2.x`) and still moving, and two agent workers are wired today —
Claude Code and Codex.

## What afkd is

The unit is a **service**: a trigger, the code it runs and the agents that code
calls, in one block. The trigger says when to run, the code says what to do
step by step, and the agent says who does the thinking. A running daemon holds
every service the config declares, schedules them, and runs each one on its own
trigger; a **run** is one execution, from the first step to the last.

The language names no vendor. `service`, `sandbox`, `queue`, an agent made by a
call and the `$` line are the vocabulary — a model, a forge and a secret are all
settings, not keywords, so the same proc reads the same whichever worker executes it.
[`docs/concepts.md`](docs/concepts.md) explains the pieces; the
[language guide](docs/language/guide.md) teaches the language and the
[language reference](docs/language/reference.md) specifies it;
[`docs/configuration.md`](docs/configuration.md) documents afkd's own features, every
key and kind; and [`llms.txt`](llms.txt) is that feature manual as one file an LLM can
author from.

Every command an agent runs crosses **one** confinement seam:
[`Confiner::confine`](crates/sandbox/src/lib.rs#L269)
(`crates/sandbox/src/lib.rs:269`), which is fail-closed by construction — a policy
that asks for confinement on a box with no backend fails the spawn rather than
running it unconfined. `lang`, `engine`, `system` and `sandbox` name no backend
at all; the single place that says the word `bwrap` is
[`crates/app/src/confinement.rs:1-31`](crates/app/src/confinement.rs), whose
module doc records why the choice belongs to the wiring crate (ADR-0011).

Every run writes a `run.log` — the same narration the console prints — and a
`trace.jsonl` that `afkd trace` replays into the run tree afterwards, both kept under
`~/.local/state/afkd/runs/<service>/<run>/` when the run fails, or always with
`keep_runs always`. While a daemon is up, `afkd top` attaches a dashboard to it over a
socket, locally or across the network.
[`examples/gallery/`](examples/gallery/) holds **26 focused, single-feature
configs** (`02`–`30`), one lesson per trigger and construct, each a directory
whose `daemon.afkd` is a whole config you can run as it stands.

## What a config looks like

An agent made by a call, a proc that calls it, and a service that calls the proc. Every
Monday at 06:00 the service hands a fresh worktree to an agent that bumps each
dependency — reading its migration guide and migrating the code — then re-runs the
tests and opens a pull request once they pass; a week with nothing to bump ends quietly:

```conf
import "afkd"
import "agent:claude"
import "service:daily"
import "std:git"

upgrader :: claude.agent(permission_mode=.auto)

bump :: proc() {
  with git.worktree("origin/main") {
    match upgrader(`
      Bump each dependency: read its
      migration guide, then migrate.
    `
    ) {
      .ok(_) => { }
      .err(e) => fail(e.message)
    }
    // no changes: the run ends here
    r := $ git commit -am deps
    match r {
      .ok(_) => { }
      .err(_) => return
    }
    // don't take the agent's word
    $ cargo test
    $ git push origin HEAD
    $ gh pr create --fill
  }
}

weekly_bump :: service(daily) {
  work_dir "/path/to/repo"
  at       "06:00"
  day      mon

  on_run proc(run: afkd.Run) {
    match git.fetch("origin", "main") {
      .ok(_) => { }
      .err(r) => fail(r.message)
    }
    bump()
  }
}
```

## Build and run it

You need Linux, a Rust toolchain (`cargo`), and `git`. Everything else is
per-feature rather than up front: the `claude` CLI only when a service actually
calls a Claude agent, Bubblewrap (`bwrap`) only when code runs under a
`sandbox`. `afkd doctor` reports which of them *your* config wants.

```sh
git clone https://github.com/afkd-sh/afkd afkd
cd afkd
# provides the `afkd` command
cargo install --path crates/cli
# seeds ~/.config/afkd/daemon.afkd, then supervises
afkd
```

That last line is the whole first run: with no config in place afkd writes one
and starts supervising it. Config lives under `~/.config/afkd/`, state and the run
corpus under `~/.local/state/afkd/` (ADR-0075 has the full split). The seeded
config arms one service, deliberately inert — it works in `/tmp`, writes no files,
needs no credentials and cannot fail:

```conf
import "afkd"
import "service:interval"

welcome :: service(interval) {
  every 1h

  work_dir "/tmp"

  on_start proc() {
    $ echo 'afkd is installed and running. Edit your config (~/.config/afkd/daemon.afkd) to define your own agents and services - see the commented examples in that file.'
  }

  on_run proc(run: afkd.Run) {
    $ echo 'afkd heartbeat: still running (default welcome service).'
  }
}
```

To run from the tree without installing, `tools/rx` forwards its arguments to
`cargo run --bin afkd --`. With a daemon up, `afkd top` in a second terminal
attaches the dashboard:

```text
afkd 0.2.0 · ● Running 6s · 1 up                                                       0 tok · $0.00
CPU ▂▂▂▂▃▃▃▄▃▃▃▄▃  34% · Mem ▄▄▄▄▄▄▄▄▄▄▄▄▄ 5.9G/16G · Net ↓▁▁▁▂▃▅▆▆▆▆▅▆ 1.4M/s ↑▁▁▁▁▂▃▃▃▃▃▃▃ 620k/s

Service      State                 Trigger            Last Activity   Next Run
◇ welcome    ● Idle                Every 1h                            59m 53s

 t  run now    o  output    Enter  peek    x  stop    ?  help
```

## The workspace — 16 product crates

Sixteen product crates, grouped core → effects → backends → vendor → frontend and
anchored to the members list in [`Cargo.toml:3-34`](Cargo.toml#L3). The dependency
arrows only point one way, and the rule the layering enforces is that the core
knows no vendor: nothing in `lang`, `engine`, `sandbox` or `system` may name
Claude, Codex, or Bubblewrap. Issue trackers are not in the workspace at all: each is a
plugin an operator installs. `xtask` is dev tooling and sits outside the DAG.

```mermaid
flowchart TD
  subgraph core["core — pure logic, vendor-blind"]
    lang[lang]; lang_derive[lang-derive]; engine[engine]; sandbox[sandbox]
  end
  subgraph effects["effects"]
    system[system]
  end
  subgraph backends["backends"]
    bwrap[bwrap]; netguard[netguard]
  end
  subgraph vendor["vendor — triggers · workers"]
    drive[drive]; claude[claude]; codex[codex]
  end
  subgraph frontend["frontend — the shipped product"]
    tui[tui]; wire[wire]; plugin_host[plugin-host]; client[client]; app[app]; cli[cli]
  end
  core --> effects --> backends --> vendor --> frontend
```

| Crate | Owns |
|---|---|
| [`lang`](crates/lang) | the afkd language ([spec](docs/lang-v2.md)): lexer to checked program, the runtime config model it lowers onto, and the load |
| [`lang-derive`](crates/lang-derive) | proc-macro: derives `StripSpans` over the runtime config model |
| [`engine`](crates/engine) | the step interpreter, the trigger seam, the supervisor |
| [`sandbox`](crates/sandbox) | the `ResolvedPolicy` algebra and the `Confiner` port (ADR-0011) |
| [`system`](crates/system) | effectful adapters: command, fs, git worktree, clock, signal |
| [`bwrap`](crates/bwrap) | a `Confiner` implementation for Bubblewrap |
| [`netguard`](crates/netguard) | a sandbox's network walls (ADR-0084): `afkd sandbox-net`'s Landlock rules, seccomp supervisor and proxy |
| [`drive`](crates/drive) | the unit-drive spine a plugin trigger runs on |
| [`claude`](crates/claude) · [`codex`](crates/codex) | the two `engine::Worker` implementations |
| [`tui`](crates/tui) | the `afkd top` view-model and its ratatui shell |
| [`wire`](crates/wire) | the daemon–client contract: the control wire, the answers a daemon serves, and the home files both sides read |
| [`plugin-host`](crates/plugin-host) | the installed-plugin tier: install, update and uninstall, the plugin index and fetch, and the trigger, worker, call and action protocols |
| [`client`](crates/client) | the daemon's clients: the dial the one-shot verbs share, `afkd status`, `runs`, `stop`, `reload`, `queue` and `@host doctor`, the calls a run makes to a daemon, and the `afkd top` client with its on-attach backfill |
| [`app`](crates/app) | the daemon: the run loop, the control listener, autoscale, reload, status, claims and due; wires config → plan → run and selects the backends |
| [`cli`](crates/cli) | the thin binary and its argument parsing |

## Working on the code

`tools/bcx` is the gate. It runs from a cold tree — a fresh target of its own
in memory, under `${TMPDIR:-/tmp}`, removed when it ends, so the usual `target/`
is left as it was — then `cargo fmt --all --check`,
`cargo clippy … -D warnings`, `cargo build` and `cargo test` under a
600-second group-kill watchdog, each cargo step `--workspace --locked` — and
finishes with a release build. A green `bcx` predicts a green CI. `tools/gate`
is the warm gate the builder and critic of afkd's own pipeline run
(`tools/bcx --warm`); `tools/bcx` stays the cold one. `tools/tt` is the test
suite alone, `tools/rx` runs afkd from the tree, `tools/soak` loop-runs the
concurrency-heavy engine tests, and `tools/README` documents the rest.

CI ([`.github/workflows/ci.yml`](.github/workflows/ci.yml)) runs the same steps in
the same order: Format, Clippy, Docs, Build, Test.

House rules: `rustfmt.toml` wraps at 100 columns, `unreachable_pub` is warned in
the workspace lints and denied by clippy's `-D warnings`, and `--locked` is
everywhere because `Cargo.lock` is committed. There are
**330+ test files across the workspace**, most of them colocated `#[cfg(test)]`
modules rather than integration tests.

Commits follow [Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/)
in lower case, as `git log` shows them: `<type>(<crates>): <what it does>`. The
subject is one line of at most 72 characters with no full stop at the end, and
says what the change does. A blank line follows it, then a body of a few lines
on why, wrapped before column 80, when the subject does not say it all; without
that blank line git reads the whole first paragraph as the subject. Trailers
such as `Refs:` come last, after a blank line of their own. No commit carries a
co-author trailer: `.claude/settings.json` holds any Claude Code session started
in the repo to that, turning off the attribution Claude Code adds and running
`tools/no-co-author`, which refuses a tool call that writes one. `tools/commit-msg`
refuses a message that strays from this; link it in with
`ln -s ../../tools/commit-msg .git/hooks/commit-msg`.

The part no contributor guesses: **the prose is under test.**
`crates/cli/tests/config_manuals.rs` drives every `conf` fence in this file, in
both config manuals and in the LLM primer linked above through the *real*
`afkd validate` binary; scrapes the CLI pages' commands, options and exit codes
against the binary's own `--help`; and holds this file's counts, citations and paths to
the checkout — the crate count, the gallery count, the test-file floor, the
workspace graph, and the two fences above that are byte-for-byte copies of
`docs/getting-started.md`'s and `docs/cli.md`'s. Change the shape of a documented
surface and `cargo test` says so.

## Docs, ADRs and the record

[`docs/README.md`](docs/README.md) is the index, and it separates three kinds of
document: **reference** pages, which are current truth at HEAD and a bug if they
drift; **living ledgers**, appended one entry per pickup and true as of that
entry; and frozen [`docs/archive/`](docs/archive/) snapshots, read for the
reasoning and never for the line numbers.

Design calls live in Architecture Decision Records, indexed with their status at
[`docs/adr/README.md`](docs/adr/README.md). Three of them a newcomer trips over
early: [ADR-0069](docs/adr/0069-no-backward-compat-before-1.0.md) — no
backward-compatibility code before 1.0, so a rename removes the old spelling
rather than aliasing it; [ADR-0075](docs/adr/0075-xdg-base-directories.md) — where
afkd's files live; and
[ADR-0077](docs/adr/0077-version-numbering.md) — what the version number means.
[`docs/glossary.md`](docs/glossary.md) fixes one canonical word per concept.

## The site

[afkd.sh](https://afkd.sh) is built and deployed from its own repository,
[afkd.sh](https://afkd.sh), and the plugin index `afkd install` reads lives
there too. Its own README is the build's guide.

## How afkd ships itself

afkd develops afkd. A Trello trigger (the `@afkd/trello` plugin) draws a card from a
watched list and starts a run for it; a builder agent works in this repository under an OS sandbox; a
critic agent gates each phase and only signs off work it would stake its name on;
a human reviews the result. The issue's state follows the run as it starts,
finishes or fails.

```text
  plan → critique → implement → critique → commit
            │                      │
            └──────────────────────┴─ no marker: the phase runs again
```

The prompts are checked in under [`docs/agents/`](docs/agents/), starting with
[`00-conventions.md`](docs/agents/00-conventions.md). An agent's skills ship inside
plugins — `@afkd/telegram`'s `telegram`, and each tracker's own — as
[Skills](docs/configuration.md#skills) says.

## License

afkd is licensed under either of

- the Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE)), or
- the MIT License ([LICENSE-MIT](LICENSE-MIT)),

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for
inclusion in afkd by you, as defined in the Apache-2.0 license, shall be dual-licensed as
above, without any additional terms or conditions.
