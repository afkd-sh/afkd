# ADR-0029 — Running is implicit: drop the `run` verb

Status: accepted; **implemented**. 2026-06-26. Makes supervising the **default
action**: a bare `afkd` (optionally with a `[PATH]`) does what `afkd run` used to.
`validate` and `doctor` are the only public command words; the bare invocation is the
only way to run — there is no `run` alias (see the amendment below). The change is
confined to the CLI's argument parser, its dispatch, the help text, and docs/ADRs: the
engine, DSL, providers, sandbox, and the exit-code table are untouched.

**Amended (running requires `-i`) — SUPERSEDED by
[ADR-0058](0058-headless-run-and-daemon-hardening.md).** For one interval the
headless streaming run mode was **removed** and a run **required `-i`**: a bare
`afkd`, `afkd PATH`, `afkd run`, or `afkd run PATH` *without* `-i` printed a usage
hint and exited 2, starting nothing. **[ADR-0058](0058-headless-run-and-daemon-hardening.md)
reverses this**: a bare `afkd` supervises **headlessly** again (the server/daemon
path) and `-i` selects the dashboard, so the original decision at the top of this
ADR holds once more — the `-i` gate is gone. The remainder of this record stands
(bare/`PATH` classification, `validate`/`doctor` as the only command words).

**Amended (the `run` alias is removed) — [ADR-0069](0069-no-backward-compat-before-1.0.md).**
This ADR shipped a hidden, deprecated `run` alias "kept for one release". afkd never
released, so that release is *this* one: the alias and its stderr deprecation notice
are gone. `run` is no longer a reserved word — it is treated as an ordinary config
`PATH` like any other non-reserved value (see [The `run` word](#the-run-word) below).

**Amended 2026-09-28 (`run` is reserved again) — [ADR-0083](0083-config-language-v2.md).**
Config language v2 renames `afkd fire SERVICE` to `afkd run SERVICE`, so `run` is a
reserved command word again: a bare `run` selects that verb, and a config file named `run`
is spelled `./run`, exactly as rule 2's `./validate`. Running the daemon stays implicit —
`afkd run` runs one service; it does not start afkd. Landed with step 2 of ADR-0083's
build order.

**Amended 2026-10-02 (`fmt` is reserved) — [ADR-0083](0083-config-language-v2.md).**
Config language v2's formatter takes the `fmt` word: `afkd fmt [PATH...]` rewrites `.afk`
files in the canonical style, a bare `fmt` selects it, and a config file named `fmt` is
spelled `./fmt`, exactly as rule 2's `./validate`. It takes **any number** of paths — the
second command after `queue` to take more than one positional, and like `queue`'s second
slot the extra ones open only once its own word has been read, so no other command's
surplus refusal changes. Its one flag, `--check`, is refused beside any other command.

**Amended 2026-10-21 (`self-uninstall` is reserved).** `afkd self-uninstall` removes
everything afkd left on the machine, asking per item, so a bare `self-uninstall` selects it
and a config file named `self-uninstall` is spelled `./self-uninstall`, exactly as rule 2's
`./validate`. It is not the plain `uninstall`, which keeps meaning the plugin verb. It takes
no positional and no target, and its three flags, `--yes`, `--config` and `--dry-run`, are
refused beside any other command, as `--check` is.

**Amended 2026-10-23 (a first argument that is a script runs once).** A `.afk` file that
declares a `main` proc and no service is a script (lang-design §3.7), and `afkd FILE [ARGS...]`
runs it once in the foreground instead of supervising it. Four rules settle where that
sits among the six below:

- **Only the first argument.** The script route is taken only when the *first* argument
  is a path: not an option, not an `@` word, not a reserved command word. That is the
  shape a `#!/usr/bin/env afkd` line produces (`afkd /path/s.afk args…`). With anything
  before the path (`afkd --managed s.afk`, a flag gone since ADR-0058's amendment of
  2026-12-18) the line is the implicit run's, as today, and
  the implicit run refuses a script with exit 2 and the line to type instead, before it
  takes the lock or seeds a home. Re-classifying later positions was rejected: an option
  before the path would then change what the words after it mean.
- **The filesystem decides this one route.** Telling a script from a daemon config reads
  the file, so `afkd PATH` reads `PATH` once more before the load. Every other route stays
  decided by the arguments alone. A file that declares both a `main` proc and a service
  takes the script route too, and its load reports the error that says to pick one, exactly
  as `afkd validate` prints it.
- **Rule 3 does not bind a script.** Every word after a script's path is its own argument,
  verbatim: a second positional, an option and a target included. Nothing after it is
  refused.
- **Rule 6 holds before the path, not after it.** `afkd --help s.afk` prints the help
  screen, while `afkd s.afk --help` runs the script with `--help` as its argument.

A dedicated `afkd script FILE` verb was rejected: the point is `afkd FILE` and the `#!`
line. The exit-code table gains no code: a script exits 0 when `main` returns, 1 when its
run fails or the file does not load, and 130 when an interrupt stopped it.

**Amended 2026-11-16 (a script's own options come before its path).** A script's stdout is
what it prints, and afkd narrates its run on stderr only with `-v` (lang-design §3.7, decision
252). So the script route takes a script's own options before the path: `-v` or `--verbose`,
and `--log-format` with `console` or `json`, each at most once and in any order. Any other
word before the path still leaves the line to the implicit run, which refuses a script as
above, and every word after the path is still the script's own, `-v` included. A `-v` the
parse reaches stands beside no script it could belong to (none follows it, another word comes
before the path, or the path is no script), so it is refused with exit 2 and the line to type.
Reading `-v` after the path as afkd's was rejected: there it is the script's argument, as
rule 3's amendment above says.

**Supersedes** the CLI-surface portion of [ADR-0003](0003-env-and-cli.md) (the
no-arguments path is no longer a usage screen; it runs), [ADR-0018](0018-run-config-path.md)
(the optional positional `PATH` now attaches to the bare invocation), and the
`run -i` spelling of [ADR-0024](0024-interactive-tui-dashboard.md)
(now `afkd -i`). The observer seam and TUI of ADR-0024 are unchanged.

## Context

`run` was the one command word an operator typed on every invocation, yet it
named the *only* working mode — `validate` and `doctor` are read-only diagnostics
run occasionally. The common case carried the ceremony; the rare cases did not.
Making running the default removes that ceremony and matches how supervisors are
normally launched (`afkd`, not `afkd run`).

## Decision — the target surface

The table below is the ADR's original target surface; the **amendment above**
overrides the run rows: a run without `-i` now exits 2 with a usage hint and starts
nothing (only the `-i` rows supervise).

| Invocation              | Behavior                                                        |
|-------------------------|----------------------------------------------------------------|
| `afkd`                  | *(amended)* No `-i` ⇒ usage hint, exit 2, nothing started.      |
| `afkd PATH`             | *(amended)* No `-i` ⇒ usage hint, exit 2, nothing started.      |
| `afkd -i`               | Bootstrap `~/.afkd/`, load the default config, supervise in the TUI. |
| `afkd -i PATH` / `afkd PATH -i` | Same, loading `PATH`, with the TUI.                    |
| `afkd validate [PATH]`  | Offline load + construct, then report (read-only).             |
| `afkd doctor [PATH]`    | `validate` plus a host-readiness probe (read-only).            |
| `afkd --help` / `-h`    | Print the help screen; never touch the filesystem.            |
| `afkd --version` / `-V` | Print the version string; never touch the filesystem.        |

### Routing rules

1. **Reserved-word-wins (first value).** The *first* bare value decides routing:
   `validate`/`doctor` select that command; anything else is the positional config
   `PATH` for the implicit run.
2. **`./validate` escape hatch.** Because only the *bare* word `validate`/`doctor`
   is reserved, a path-qualified `./validate` (or any value past the first) is an
   ordinary `PATH` — a config file may still be named `validate`.
3. **At most one PATH.** A second positional (past the command word's one `PATH`)
   is unrecognized input ⇒ exit 2. Still true as written: the one command that takes a
   second positional — `queue`, whose second value is a *width*, not a `PATH`
   ([ADR-0079](0079-at-host-target-selector.md) §2e) — opens that slot only behind its own
   command word, so every other command's surplus refusal is this rule unchanged.
4. **`-i`/`--interactive` is run-only.** Valid with the implicit run;
   unrecognized with `validate`/`doctor` ⇒ exit 2.
5. **A non-reserved typo runs, it does not refuse.** `afkd srvices` becomes an
   attempt to run `./srvices`, which fails to load (exit 1 via `ConfigError`) — it
   is **not** a usage refusal. This is the deliberate consequence of rule 1 and
   **supersedes** ADR-0018's "a typo still refuses" stance: with running implicit,
   a lone bare word can no longer be told apart from an intended config path, so we
   treat it as one and let the load fault speak. Unknown **switches** (`--bogus`,
   `-z`) still refuse (exit 2).
6. **Help/version never touch the filesystem.** `-h`/`--help` and `-V`/`--version`
   resolve entirely from the arguments and the compile-time version (ADR-0003
   Decision 6 intact).

[ADR-0079](0079-at-host-target-selector.md) gives rule 1 a **sigil** sibling, without
disturbing it: a value beginning with `@` is the invocation's daemon target and is decided
*before* the first-bare-value classification, so it is neither a command word nor a `PATH`
and never consumes the one positional slot. Rule 2's escape hatch generalises with it — only
a value that *starts* with `@` is the target, so a config file named `@thing` is spelled
`./@thing`, exactly as `./validate` names a file called `validate`.

## The `run` word

There is no `run` alias for starting afkd: the bare invocation is the only way to start the
daemon. `run` is the **service verb** ([ADR-0083](0083-config-language-v2.md) §1.4):
`afkd run SERVICE` runs one armed service now, and a bare `afkd run` with no service is a
usage refusal (exit 2) naming what it is missing. Being reserved, the word no longer names a
config file: one called `run` is spelled `./run`, rule 2's escape hatch, exactly as
`./validate` is. The earlier alias was removed outright rather than kept deprecated, per
[ADR-0069](0069-no-backward-compat-before-1.0.md)'s no-back-compat-before-1.0 stance, and the
retired `fire` word the verb replaces is not remembered either — `afkd fire` is now an
ordinary first value, the implicit run's config `PATH`.

## Non-goals

No config rename, no directory `PATH`, no `--config` flag, no engine/DSL/provider/
sandbox change, and no change to the exit-code table (0 success · 1 failure · 2
usage · 3 host-not-ready · 130 forced quit).
