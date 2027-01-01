# ADR-0077 — Version numbering: the patch counts commits, the minor is the break marker

Status: accepted; amended 2027-01-01 (§1, §2, §5: where the rule is written). 2026-08-29.
The workspace version moves from `0.1.554` to **`0.2.0`**,
and each component is given a meaning it did not have: the **patch** stays the commit
counter that the commit phase increments on every commit, the **minor** becomes the
**break marker** — it moves in the commit that lands a change breaking an existing install,
resetting the patch to `0` — and the **major** stays `0` until 1.0, where
[ADR-0069](0069-no-backward-compat-before-1.0.md)'s own expiry clause takes over. `0.2.0`
itself is the retroactive marker for [ADR-0075](0075-xdg-base-directories.md)'s home move:
the last break the version did not record.

The bump is not the point. The reason it feels overdue is that the number carries no rule,
and renumbering without writing one down only buys another 554 silent commits before the
same question comes up again at `0.2.554`. So the number and the rule land together.

## 1. Context — 554 patch bumps and a minor that never moved

`docs/agents/40-commit.md` step 2 has every pipeline commit increment the PATCH component of
`[workspace.package] version`, automatically, as part of the same commit. That is the only
mechanism that has ever written this number: 554 increments, each one a `+1`, with the
sentence "Minor and major bumps stay manual (out of scope for the auto-bump)" standing
alone as the whole of the policy. The patch is therefore a commit counter, and the minor
has never moved once.

That would be harmless if nothing had broken. It has:

- **[ADR-0075](0075-xdg-base-directories.md) moved afkd's whole home** (2026-08-19).
  `~/.afkd` stopped being read, config went to `~/.config/afkd`, state to
  `~/.local/state/afkd`. That record says outright: "**No migration**
  ([ADR-0069](0069-no-backward-compat-before-1.0.md)): nothing reads `~/.afkd`, nothing
  renames it, and a start that finds no config in the new place seeds a fresh template."
  A working install stopped working across that commit — and the version moved by `+1`,
  the same increment a typo in a doc comment gets.
- **The config-DSL hard breaks under ADR-0069 landed the same way.** The service-key
  aliases `root` / `on_trigger` (`1278120`) and the hidden `run` subcommand alias
  (`a0af3db`) were deleted outright, following the precedent ADR-0069 names in its own
  body — [ADR-0012](0012-service-lifecycle-hooks.md) §3's `steps` → `on_trigger` rename,
  "a clean total hard break, not an alias".

Under 0.x semver the minor is precisely the "this build breaks you" digit, and afkd had
never spent it.

## 2. Decision — what each digit means

**patch — the commit counter.** Unchanged: every commit bumps it, automatically, per
`docs/agents/40-commit.md` step 2. It counts commits and says nothing else. It is not a
measure of how much changed.

**minor — the break marker.** It moves in the commit that lands a change breaking an
existing install, and the patch **resets to `0`** in that commit; the count resumes
from there. A change breaks an existing install when it is any of:

- a removed or renamed config key, step, or keyword — a `.conf` that loaded now faults;
- a change to afkd's on-disk layout or file names — config, state, the run corpus, the
  socket or lock leaf;
- a removed or renamed CLI surface — a command, flag or subcommand that a script invokes;
- a `PROTO_VERSION` change — a client and daemon of different builds stop talking.

That list is the same blast radius [ADR-0069](0069-no-backward-compat-before-1.0.md)
already licenses breaking without a migration. This record does not soften ADR-0069; it
only requires the break to be **legible in the number** afterwards.

**major — `0` until 1.0.** At the 1.0 tag ADR-0069's `## Expiry` clause takes over: from
that point there is an installed base, and a rename needs a deprecation path. What the
major digit means after that is 1.0's policy to write, not this one's.

## 3. What `0.2.0` marks

ADR-0075's home move, retroactively — the last break the version did not record, and the
largest one afkd has shipped. It is dated to the commit that lands this record rather than
to 2026-08-19, because a version number marks the build you have, not the day the break
happened. Everything between `0.1.0` and `0.1.554` is one era of the count with two
unrecorded breaks inside it; `0.2.x` is the era that begins with the rule in force.

## 4. What this number is **not**

- **It is not `PROTO_VERSION`.** That is a separate integer, still `1`
  (`crates/app/src/proto.rs`). [ADR-0060](0060-client-server-split-and-afkd-top.md) §3 puts
  `proto: <N>` and the `daemon: "<version>"` string in the same handshake as two
  independent fields, and makes the **integer alone** authoritative for skew. A minor bump
  here does not touch it — though the converse holds: a `PROTO_VERSION` change is one of
  §2's break kinds and does move the minor. The `afkd top` skew badge compares the two
  version *strings* and stays a string comparison.
- **It is not a release signal.** There is no channel to signal to:
  [ADR-0049](0049-afkd-self-update.md) §1 fixes the supported install as a clone plus
  `cargo xtask install`, with prebuilt releases explicitly out of scope. No git tags, no
  `CHANGELOG.md`, no crates.io publish. The digit is a record, not a broadcast, and this
  record starts no distribution story.

## 5. Enforcement — none, deliberately

Nothing checks the minor rule mechanically. It is a judgement the author of the breaking
commit makes, exactly as the existing "stay manual" line already was. A mechanical
break-detector (a config-key or CLI-surface diff gate) was **rejected**: it cannot judge
"breaks an existing install" — a removed internal helper and a removed config key look the
same to a diff — and it would be a large piece of machinery guarding a decision that is
made a handful of times before 1.0.

The one mechanical consequence is in `docs/agents/40-commit.md` step 2, written there in
the same commit as this record: **a commit that itself performs a manual minor bump does
not also bump the patch.** Without that carve-out the pipeline's automatic `+1` would land
this very commit as `0.2.1` and start the era one off.

> **Amendment (2027-01-01) — the rule holds for every commit.** §1, §2 and §5 cite step 2 of
> `docs/agents/40-commit.md`. That page now holds the rules for a commit, and its *The version*
> section has both halves: every commit raises the patch number, and a commit that raises the
> minor number does not raise the patch number too. What each number means is unchanged.
