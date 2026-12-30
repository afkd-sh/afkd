# ADR-0069 — No backward-compatibility code before 1.0

Status: accepted, 2026-07-15; sweep closed 2026-08-12. afkd has never shipped a
release. There is no installed base, no user whose config we must not break, no
on-disk file written by a version we no longer ship. And yet the tree had
accumulated a pile of code
whose only job is to be kind to a past that does not exist: a state-file
migration, two accepted-with-a-warning service-key aliases and the error and
warning chain that serves them, a did-you-mean table for a keyword removed
before anyone typed it, a hidden deprecated subcommand alias, and a Trello
marker fallback for markers an unshipped afkd never wrote. This record wrote
down the rule that made all of that dead weight; the follow-up changes then deleted
it with a clear conscience (the ledger below records which commit closed each),
and a future change proposing a compat shim has something to be refused by.

This is **ADR-0069** because **0067 is a reserved hole** — kept for the
"reusable agent sessions" record — and **0068** is taken. 0067
is not renumbered; the hole stays.

## The rule

> **Until afkd 1.0, afkd carries no backward-compatibility code.**
>
> A rename is a rename: the old spelling is *removed*, not aliased. A changed
> on-disk format is a changed format: the old file is not read, not migrated,
> not unlinked-on-sight. A removed keyword is removed: the parser does not
> remember it in order to be helpful about it.
>
> The blast radius of a breaking change is the repo's own fixtures. They are
> edited in the same commit as the change.

## What this removed (the sweep, closed)

**The sweep closed on 2026-08-12: every offender below is gone from the tree.**
This ADR was the licence each removal spent; the list is kept as the record of
what was removed, not as a worklist. Each entry names what it was, where it
lived, and the commit that closed it — the line numbers are the ones it stood at
when this record was written and no longer resolve.

1. **`migrate_legacy_state_files`** (`crates/app/src/lib.rs:2451`, env-free core
   `_at` at `:2468`). Unlinks/renames four `~/.afkd/afkd.*` state files no
   release ever wrote — code to read and clean up a former on-disk
   layout. Removed in `555d988`.

2. **The deprecated service keys `root` / `on_trigger`** — the two live aliases
   in the `deprecations` vector (`crates/config/src/grammar.rs:261`), pushed by
   the `DeprecatedKey` arms (`:1191`/`:1205`) and carried through
   `ConfigWarning::DeprecatedServiceKey` (`crates/config/src/warning.rs:23`) to
   the CLI renderer chain (`crates/cli/src/render.rs:652`+). They are accepted
   with a warning instead of removed. The whole `DeprecatedKey` struct
   (`grammar.rs:312`) and warning renderer exist only to print that warning.
   Removed with (3) in `1278120`.

3. **`ConfigError::ConflictingServiceKeys`** (`crates/config/src/error.rs:410`)
   — a fault that can *only* occur because two spellings for the same slot are
   both accepted (e.g. `root` and `work_dir` in one service). It vanishes the
   moment the aliases in (2) do. Offenders (2) and (3) were removed together in
   `1278120`; the corpus move off the old spellings rode `9235819`.

4. **`RENAMED_STEPS`** (`crates/config/src/grammar.rs:126`) — a hand-maintained
   did-you-mean table mapping former keyword spellings to their replacements,
   consulted at `:137`. Its own doc comment already agonizes that "an unbounded
   table would grow without end" — the sound of a policy that was never written
   down. Removed in `d02fac0`.

5. **The hidden, deprecated `run` subcommand alias** — the `deprecated_alias`
   flag on `Command::Run` (`crates/cli/src/args.rs:37`, set `:209`/`:262`/`:275`)
   and its one-line stderr notice `run_alias_deprecation`
   (`crates/cli/src/render.rs:194`). Running is implicit (ADR-0029); the literal
   `run` word is kept alive only to nag. Removed in `a0af3db`.

6. **The unstamped `[afkd-ran]` marker fallback** — `watermark_of`'s
   `map(|c| ran_upto(&c.text).unwrap_or(c.posted_at))`
   (`crates/trello/src/trigger.rs`), which bounded the feedback delta by a
   marker's own post time whenever its `upto=` would not parse, backstopping the
   `delivered_upto` boundary. It read markers written by an afkd that stamps no
   `upto=` — an afkd that was never shipped. Settled as legacy and removed in the
   commit that closed this ledger; `watermark_of` now `filter_map`s over
   `ran_upto`, so a marker without a parseable boundary contributes nothing. The
   entry as first written named `RAN_MARKER` itself: that was wrong. The marker
   is the live one afkd writes on every run and it stays; only the fallback went.

7. **The `[afkd-note]` read path** (`crates/trello/src/trigger.rs`) — the same
   rule, recorded late because it landed after this list was written. `a67a0ee`
   moved afkd's own-comment identity onto the author's member id and stopped
   writing the `[afkd-note]` marker, but kept the read half "for the boards
   already full of marked comments", which no release had ever written.
   `NOTE_MARKER`, `is_note`, the `is_afkd_marked` fallback and
   `strip_marker` went in the commit that closed this ledger. The consequence,
   stated: a comment still carrying the dead prefix is now an ordinary comment —
   rendered verbatim under its author's name, and delivered as feedback if it
   postdates the boundary.

### `steps` is precedent, not an offender

The earlier per-fire body rename `steps` → `on_trigger` ([ADR-0012](0012-service-lifecycle-hooks.md)
§3) was already done **this** way: a clean total hard break, not an alias. A
config still using `steps` fails to load as an unknown service key
(`grammar.rs:166`, "`steps` is **removed**"). That is the policy already in
force. It is named here as the precedent the sweep generalized — distinct from
the two aliases (`root`, `on_trigger`) this ADR licensed removing in (2).

## What this does NOT cover

The rule bans compat with a *former afkd*. It is not a licence to write bad
errors, break a self-updating daemon, or destroy user data. Four categories are
explicitly kept; a reviewer can rule a future diff against them without further
discussion.

1. **A good diagnostic is not a migration.** `UnknownServiceKey` with a
   `suggest::nearest` did-you-mean stays: the suggestion is computed from the
   *current* grammar, costs nothing, and knows nothing about history. What is
   banned is a hand-maintained table of *former* spellings (`RENAMED_STEPS`) — a
   memory of the past dressed up as a hint.

2. **A helpful error for a non-afkd habit is not a migration.** The `Comma`
   token (`crates/config/src/lexer.rs:50`) is kept so a user who writes
   JSON/TOML-style commas is told lists are space-separated. That is ergonomics
   for a habit carried from *other* formats, not compat with a former afkd. It
   stays.

3. **Forward-compat is not backward-compat.** `Command::Unknown` /
   `Event::Unknown` / `Frame::Unknown` with `#[serde(other)]`
   (`crates/app/src/proto.rs:146`/`:253`/`:293`) and the `PROTO_VERSION` skew
   rule ([ADR-0060](0060-client-server-split-and-afkd-top.md) §3) exist so a
   *client and daemon of different builds* can talk during a self-update — a
   live, real scenario, not a historical one. They stay.

4. **Data the user authored is not our format.** Nothing here licenses
   destroying a user's Trello board, git worktree, or `~/.afkd/*.conf`. It
   licenses only *not writing code to read our own former file formats*.

## Expiry

On the 1.0 tag this ADR is superseded by whatever compatibility policy 1.0
adopts. From that point there is an installed base, and a rename needs a
deprecation path.
