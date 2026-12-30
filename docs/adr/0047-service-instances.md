# ADR-0047 — Service `instances` property

Status: accepted; **implemented**. Additive — one new service-level
scalar key on the `service` block, defined by **pure textual expansion** at
lower/resolve time so nothing downstream learns the word `instances`. It shipped
as exactly that expansion in the config crate's lower/resolve pass — `instances N`
fans out to N suffixed copies before anything downstream sees the word.

> **Amended 2026-08-14 — the copies are `bosse_0 … bosse_(N-1)`, and the generated
> names are reserved.** Decision #2's original naming (`bosse (1)`, 1-based, space +
> parens) rested on a `sanitize()` slug projection that was removed one day after
> `instances` landed; without it the raw name reached git, and a space is not a legal
> ref, so every multi-instance service using a worktree failed at its first fire. The
> naming, the 0-based `AFKD_INSTANCE` that follows it (#5), and the Collision section
> — which wrongly claimed the existing duplicate guard covered a hand-written copy
> name — are corrected in place below, each marked where it moved.
>
> **Amended again 2026-08-14 — `instances auto`, and the base keeps its name.** The
> count is now optionally elastic: `instances auto` keeps **one copy idle and warm**,
> minting another the moment none is and retiring a spare that has cooled for ten
> minutes. That forces two changes to the record above — the naming shifts by one so
> a growing pool never renames a running service (#2), and `Service` gains a `pool`
> field, the one deliberate leak past decision #1. Both are written up in
> [the `auto` amendment](#the-auto-amendment-an-elastic-pool) at the end; decisions
> #2/#3/#5 are corrected in place and point at it.
>
> **Amended a third time 2026-08-18 — the separator is `+`, not `_`.** A copy is
> `bosse+1`, not `bosse_1`: an underscore-suffixed name is indistinguishable from one
> a human authored, while `+1` reads as machine-made and says "one more of bosse".
> Everything else about decision #2 stands — one `instance_name` rule, the base
> unsuffixed at index 0 — and the reservation **survives**, retargeted to
> `<base>+<digits>`: `+` is not a token boundary (`lexer.rs`), so `service worker+1`
> is still authorable and still a hard `ReservedInstanceName` beside a base minting
> copies. What the move buys is that the reserved shape stops being one anyone writes
> — `report_2024` beside `service report { instances 2 }` now loads clean — and that
> `+` (`0x2B`, below `-`, the digits, the letters and `_`) sorts a copy immediately
> after its base instead of behind any dash-named sibling. `+` is a legal git ref
> character (`git check-ref-format afkd/run/bosse+1/<token>` passes) and an ordinary
> path segment character, so the branch and run dir a copy cuts are unaffected, and it
> needs no shell quoting at the CLI. The naming spellings are corrected in place
> below. No migration (ADR-0069): `_N` run dirs and branches an older daemon left are
> not read, renamed or cleaned up.
>
> **Amended 2026-09-28 — copies are `<base>.0 … <base>.(N-1)` (lang-design §12.5).** The
> separator is `.`, the one lang-design's qualified identity uses (§3.6), and **copy 0 is
> suffixed too**: `instances 3` gives `bosse.0`, `bosse.1`, `bosse.2`, and `instances
> auto` names its copies `.N` from the start — the pool's always-warm copy is `bosse.0`,
> and the ephemerals above it are `bosse.1 … bosse.9`. `instances 1` keeps the bare
> name. That reverses the "growing never renames" half of the second amendment: raising
> a count from 1 to 2 renames `bosse` to `bosse.0`, which reconcile reads as a drop and
> two adds, and §12.5 mandates it. Three rules follow. The **reservation** is exactly
> the names a mint can produce, `<base>.0` to `<base>.9` (canonical decimal, below
> `MAX_INSTANCES`), kept beside every service whatever its count, so `worker.10`,
> `worker.01` and a v1 `worker+1` are ordinary names. The **family** (#8) is anchored
> on its copy 0 — the bare base or `<base>.0` — so `afkd stop bosse` still reaches every
> live copy while no `bosse` itself is running. And the one parser, `instance_split`,
> reads a name back into its base and index, so the pool controller no longer carries
> a second one. Run directories and branches follow the same spelling through
> `name_segment` (`afkd.develop.0`); v1's `+N` run dirs and branches are not read,
> renamed or cleaned up (ADR-0069). The `+` spellings below are the record as it stood.

**Builds on [ADR-0043](0043-service-autostart-property.md)** (the additive
per-field service-property idiom, `autostart`), **[ADR-0012](0012-service-lifecycle-hooks.md)**
(the `init`/`on_trigger`/`cleanup` lifecycle each instance runs strictly serial),
**[ADR-0028](0028-cold-reload.md)** (cold reload / reconcile / `EffectiveDef`, which
a count change flows through), **[ADR-0023](0023-conf-declared-env.md)** (the
conf-declared `env` baseline seam the two instance-index vars are injected at), and
**[ADR-0026](0026-service-control-seam.md)** (the start/stop seam each expanded copy
is an ordinary member of). It is the **principled replacement for `max_in_flight`**,
the per-service fan-out that was **removed** (commit `4439661`, "remove
max_in_flight fan-out; enforce strictly-serial init/run/cleanup").

---

## Context

Until recently a service could work several units at once through a per-service
fan-out ceiling — an in-flight `HashSet` + `SlotGuard` bounded by a `max_in_flight`
DSL knob. That knob was **removed** (commit `4439661`): a trigger now runs **one
unit at a time, to completion**, so the ceiling is structurally one and each
service's `init`/`on_trigger`/`cleanup` lifecycle is strictly serial, never
self-overlapping.

That leaves a gap: how does an author who *wants* concurrency express it? The
answer this record settles is to move concurrency **up to the lifecycle boundary** —
multiply **whole services** rather than overlap units inside one. A new
service-level scalar, `instances N`, materializes a service as N byte-identical,
fully-independent copies:

```
service bosse {
    instances 4
    trigger trello { … }
    on_trigger { run_agent coder }
}
```

yields `bosse`, `bosse+1`, `bosse+2`, `bosse+3` — each an ordinary service
with its own strictly-serial lifecycle. Concurrency is the *number of services*, and
every service stays serial; nothing overlaps itself.

The governing constraint mirrors `autostart` (ADR-0043): the feature must be a thin,
additive property that the rest of the system is ignorant of. We get that by
**defining `instances N` as pure textual expansion** — exactly N hand-written
`service bosse+<i> { … }` blocks — done **early, at lower/resolve time**, so
reconcile, the supervisor, and the TUI only ever see N ordinary services.

---

## Decision

The seven locked decisions, recorded (not relitigated):

### 1. Pure textual expansion

`instances N` is defined to be **exactly** as if the author had hand-written N
`service bosse+<i> { … }` blocks with **byte-identical bodies**. There is no
per-instance magic and no special-casing anywhere downstream: after expansion the
config holds N ordinary `Service` values and every consumer — reconcile, supervisor,
TUI, factories — is completely ignorant that `instances` was ever written. This is
the load-bearing decision the other six follow from.

### 2. Naming — `bosse, bosse+1 … bosse+(N-1)`, a `+`, the base unsuffixed

*(Amended 2026-08-14. The original decision named the copies `bosse (1)`, `bosse (2)`,
… — 1-based, space + parens — grounding the punctuation on a `sanitize()` projection
in `crates/system/src/service.rs` that "already projects any punctuated service name
to a filesystem-safe slug". That function was removed by `99d2ad2` one day after
`instances` landed, and nothing replaced it. Amended **again** the same day by
`instances auto`: copy 0 keeps the authored name, so `instances 5` reads `bosse,
bosse+1 … bosse+4` and a **grown** pool walks those same names. One scheme for both,
and — the reason `auto` forces it — growing a pool never renames a service that is
already running. There is no `bosse+0`; the name stays reserved, but nothing mints
it. Amended a **third** time 2026-08-18: the separator moved from `_` to `+`, because
`bosse_1` is a name a human would plausibly author while `bosse+1` reads as
machine-made and says "one more of bosse". The scheme is otherwise untouched — same
rule, same base, same indices — and the reservation below moves with it.)*

The copies are named `bosse` (index 0, unsuffixed), `bosse+1`, … `bosse+(N-1)` — a
`+`, no space. The single rule is `afkd_config::instance_name`, shared by the
load-time expansion and the runtime mint, so a declared pool and a grown one cannot
drift. **A service's name is a git ref segment and a path segment**: the run's
worktree branch is `afkd/run/<name>/<token>` and its scratch dir is
`<runs>/<name>/<run>/`, and the only projection on the way is
`afkd_config::name_segment`, which replaces `::` with `__` and touches nothing else.
`git check-ref-format` forbids a space in a ref outright, so under the old naming
**every `instances N > 1` service that entered a worktree failed at its first fire**
— the same class of breakage `name_segment` was written for. A `+`-suffixed name is
an ordinary identifier: a legal ref (`check-ref-format` refuses space, control
characters, `~ ^ : ? * [ \`, `..`, `@{` and a trailing `.lock` — `+` is in none of
them), a legal path segment, and writable as a bare word in the DSL, needing no
escaping path at all and no quoting at the CLI or on the control wire.

`+` is `0x2B`, below `-`, the digits, the letters and `_`, so a copy sorts
immediately after its base and *ahead* of a dash-named sibling: `bosse`, `bosse+1`,
`bosse-review`, where the old separator put `bosse-review` between the base and its
own copy.

At the `MAX_INSTANCES = 10` cap every index is a single digit, so the copies also
sort lexicographically in fire order — `+1 +10 +2` cannot happen. Raising the cap
past 10 would reintroduce that ordering (the alternative then is zero-padding); the
bound and this dependency stand together.

### 3. Suffix only when count > 1

`instances 1`, or an absent key, is **identical** to plain `bosse` — no suffix, no
expansion. The suffix appears only for `N > 1`, and only *above* the base.

*(Amended 2026-08-14: the 1→2 rename this decision called out is **gone.** Under the
shifted naming, adding `instances 2` leaves `bosse` as itself and adds `bosse+1`, so
reconcile sees one plain addition — no removal, no orphan. The running copy does go
**stale**, because it gains the injected `AFKD_INSTANCE`/`AFKD_INSTANCE_COUNT`
bindings, and is adopted by a restart like any other edit.)*

### 4. Filesystem / resource independence is the author's responsibility

afkd does **not** auto-isolate directories, ports, or any other external resource.
Because the bodies are byte-identical, a shared user-declared `work_dir`, a bound
port, or a shared output file **will collide** across instances — and that is
**intentionally on the config author**. afkd-managed scratch dirs and run tokens do
*not* collide on their own: they key off the now-distinct service name (and, for
trigger services, the per-unit card/issue id), so they differ per instance
naturally. Everything *outside* afkd's own naming is the author's to shard (see
decision #5 for the escape hatch).

### 5. Expose, but do not act on, the instance index

Two env vars are injected into **every** spawn's `extra_env`, for **all** service
types (trigger and system), following the `AFKD_*`/`ENV_*`-const convention
(`ENV_SCRATCH_DIR = "AFKD_SCRATCH_DIR"`, `crates/gitea/src/common.rs:45`, and its
per-vendor siblings):

- **`AFKD_INSTANCE`** — the **0-based** index, matching the visible name suffix: a
  worker shown as `bosse+1` reads `AFKD_INSTANCE=1`. The index and the suffix are the
  same number by construction (both are the expansion loop's `i`) — no
  `+1`-but-env-says-`2` trap. *(Amended 2026-08-14 with decision #2: the index was
  1-based while the suffix read `(2)`.)*
- **`AFKD_INSTANCE_COUNT`** — the total N. *(Amended 2026-08-14: injected for a
  **fixed** count only. `instances auto` deliberately omits it — the `hash % COUNT ==
  INSTANCE` sharding it exists for cannot be sound over a pool whose size changes,
  since a shard assigned to a copy that is not alive would never be worked.)*

These are the escape hatch for a service that *wants* to self-shard or self-isolate
(`work where hash % COUNT == INSTANCE`, or a per-instance sub-directory). afkd
**exposes** them and takes **no action** on them. They are read by the spawned
agent/process at runtime; an env var **cannot** redirect afkd's own config-declared
`work_dir`, which would require `$VAR` interpolation of config values — a separate
decision, explicitly out of scope here.

### 6. Bounds — static `validate`, config-only

`instances` is bounded at **static `validate`** (`crates/config/src/validate.rs`),
config-only, **never probing the filesystem or environment** (consistent with the
static-validate rule — `validate` reasons about config text; live-host readiness is
`doctor`'s job):

- `instances 0` → **config error** (a service that materializes zero copies is
  almost certainly a mistake, and there is nothing to run).
- `instances > 10` → **config error**, with the cap held as a **named constant** so
  raising it is a one-line bump.

Only a **literal** count is accepted. The fault joins the existing
`ConfigError::` family in the same shape as the `autostart` prop faults
(`ConfigError::InvalidServiceProp`, ADR-0043). The `warning.rs` channel is *not*
used — the decision is a hard error, not a warning.

### 7. Diagnostics report against the authored text

Validation runs against the **authored block, once, pre-expansion**. Any
error/warning about the service cites the **one** block as it appears in the file
(its real source line, `Service.line`), **never** the four in-memory `bosse+<i>`
copies. Expansion happens **early — at lower/resolve time, before the service vec is
finalized and handed to reconcile/supervisor** — so everything downstream stays
instance-ignorant and no diagnostic is ever multiplied N-fold.

### 8. A base name addresses the family *(added 2026-09-06)*

**Naming `bosse` on a lifecycle verb acts on `bosse` and on every copy of it that
exists at that moment; naming `bosse+2` acts on that copy alone.** Until this decision
every verb reached exactly one copy — always copy 0 — so `afkd_restart bosse` over a
four-copy service restarted one and left three running the old thing, silently and with
a success narration.

The family is defined **lexically**: `<name>` plus every live `<name>+<digits>`. So the
fixed-count and elastic (`instances auto`) cases need no separate rule, a copy the pool
mints a moment later is simply not part of a verb that already landed, and decision #1
survives intact — the supervisor still never learns the word `instances`. What crosses
the line is decision #2's *naming rule*, which was already cross-cutting (a git ref
segment, a path segment, a bare DSL word); the read half of it is `instance_base`, and
`instance_family` is built on it, both in `afkd-config` beside `instance_name`.

Surface by surface:

- **The four config verbs** `afkd_start` / `afkd_stop` / `afkd_restart` /
  `afkd_trigger` fan out when their operand is a `Named` base. `afkd_trigger bosse`
  forces one run **per live copy**. `self` never fans out — it is one copy naming
  itself — and the `wait` default therefore widens with it: a step running as `bosse+2`
  and naming `bosse` addresses a family containing itself, so it defaults to `wait
  false` exactly as `afkd_stop self` does (ADR-0052 §4).
- **The five shell verbs** `afkd start|stop|restart|fire|force bosse` *(`fire` renamed
  `run`, `force` folded into `stop --abandon`, by ADR-0083 §1.4.)* fan out too, with
  one report line per copy in family order and exit 1 if any line is a failure. The
  fan-out is **client-side**, off the attach snapshot: no wire change and no daemon
  change (ADR-0079 §2a). *(Amended 2026-12-02: the snapshot is capped at
  `MAX_LINE` and a large daemon's overran it, so the CLI no longer reads it. The client
  says `oneshot` in its `Hello`; the daemon resolves the family itself with
  `instance_family` over its registry and answers the asker with `Meta::UnknownService`
  or `Meta::ControlTaken`, which lists each live copy with its state, poison and orphan
  bits and whether it was `already` in the asked state; the client then reads one report
  line per copy off that answer. The daemon dispatches each copy as before, one command per
  copy, so the family is still lexical and still fixed at the moment the verb lands. The
  wire change is additive; see ADR-0079 §2a's amendment.)*
- **`afkd top` shows a family as one row, and its keys fan out to the family.**
  *(Amended 2026-10-20; this bullet first read "`afkd top` does not
  change", every copy its own row.)* The copies are byte-identical by construction
  (#1), and nobody watching the dashboard wants to operate one alone, so the row is
  named by the base with a live copy count (`develop ×3`) and wears the family's most
  urgent state (`Crashed` > `Busy` > `Queued` > `Checking` > `Starting` > `Stopping` >
  `Idle` > `Stopped`), showing that state and the longest time a copy has been in it
  (*amended 2026-10-26; a busy family first added its share of busy
  copies*). Its keys reach every live copy the way the shell verbs do: top sends one
  ordinary command per copy, off the copy names it already holds, so the fan-out is
  client-side here too and a copy minted after the key press is not part of it. No key
  or cursor position in top reaches one copy alone. An `auto` mint or retire moves the
  row's count and state in place, never adding or dropping a row. The CLI and config keep their single-copy
  addressing: `afkd stop bosse.1` still reaches that copy alone.

Fan-out is carried on the control **envelope** (`ControlRequest.scope`), never inferred
from the `ServiceControl` variant: reconcile's `Insert`/`Remove`/`Restage` and its
recipe-bearing `Start`, and the pool controller's own retire `Stop`, all name exactly one
entry and must stay that way. It also forces the reservation above to widen — the lexical
rule is only sound while no hand-written service can wear a copy's name.

---

## Surfaces / where it lands

Each surface is reasoned about with its grounded pointer so the implementer
executed a settled placement rather than improvising.

### DSL / parse

`instances` is a service-level **scalar** key, mirroring the additive service-property
idiom of `autostart` — the `Service` field at `crates/config/src/model.rs:415`
(ADR-0043), and `init`/`cleanup` (ADR-0012). The
grammar / raw / settings / model layers live in
`crates/config/src/{grammar,raw,settings,model}.rs`; `instances` is a new key on the
same `RawService` → `Service` path, no different in kind from `autostart`.

### Lowering / expansion point

The N-fold expansion inserts at `RawService → Service` in the config crate
(`crates/config/src/resolve.rs` / `model.rs`; the `Service` struct at
`crates/config/src/model.rs:393` carries `name` + `line` for diagnostics). The exact
seam is: **after parse + one-time template validation (decision #7), before the
service vec is finalized** and handed to the app/supervisor. One authored
`RawService` with `instances N` becomes N `Service` values with suffixed names and
otherwise byte-identical fields.

### Reconcile / `EffectiveDef`

`crates/app/src/lib.rs` — `effective_def` (`:705`), `reconcile` (`:813`),
`EffectiveDef` (`:679`). `EffectiveDef` snapshots the whole `Service` (including its
`line`), and stale detection keys partly on that **source line**; because all N
copies expand from the one authored block, they share its line and so go
stale/reload **together** (consistent — cf. the reconcile behaviour that a moved
source line alone marks a service stale). A **changed count** maps onto reconcile as
ordinary add/remove:

- **`4→6`** adds `bosse+4`, `bosse+5` as **new** services, seeded `Stopped` (no
  autostart surprise — ADR-0043/ADR-0028: a reload-added service is parked).
- **`6→3`** drains `bosse+3`, `bosse+4`, `bosse+5` as **removed** (orphan-if-
  running per ADR-0028).

### Env-injection choke point

Grounding drift to record: today the `AFKD_*` credential/scratch vars are injected
**per-vendor** (`ctx.extra_env.insert(ENV_SCRATCH_DIR, …)` in each vendor's trigger).
But the per-service `env` **baseline** merge already lives at a single seam
(`crates/system/src/service.rs:321`, over the `RunContext.extra_env` map that
`crates/engine/src/context.rs:272` also merges onto). `AFKD_INSTANCE` /
`AFKD_INSTANCE_COUNT` inject at **that per-service seam**, so both vars reach **every**
spawn regardless of trigger kind — not duplicated per vendor. This is the natural
home: the instance identity is a property of the service, exactly like its `env`
baseline.

### Validation

`crates/config/src/validate.rs`, static, config-only (decision #6): bounds check
(`0`, `> 10` → error) reporting against the single authored block (decision #7). No
`warning.rs` channel — the decision is a hard error, not a warning. `validate` never
stats the filesystem or environment; it reasons purely about the config text.

### TUI

No code. The dashboard simply lists N ordinary cards `bosse, bosse+1 … bosse+(N-1)`;
selection, log, info, and restart need **no** special-casing because the copies are
ordinary services. Confirmed as a non-change, not added. *(Amended 2026-08-14: an
`instances auto` pool does add one client-side fold — a `Meta::Spawned` frame mints a
card mid-run, exactly as a reload's `added` list does. See the `auto` amendment.)*
*(Amended 2026-10-20: the dashboard now folds the copies into one row per family, #8.
The fold is the client's alone — the wire and the daemon still report every copy as a
service of its own.)*

### Collision — the generated names are reserved

*(Amended 2026-08-14 with decision #2. The original text claimed a hand-declared
`service "bosse (2)"` beside `instances > 1` was caught by the existing
`DuplicateDefinition` guard. It is not: that check runs over the **raw** services and
expansion is the last step on the clean path, so no check ever sees the expanded set.
Under `(N)` naming the collision was unrealistic; under `_N` it was a name someone
typed — which is what the third amendment's move to `+N` answers, without dropping
the check: a `+N` name is still authorable, just not one anyone writes by accident.)*

**Any service reserves every `<base>+<digits>` name in its namespace.** *(Amended
2026-08-14: `auto` reserves for the same reason with none of the "later" — it mints
those names while the daemon runs. `+0` stays reserved though the base is never
suffixed. Amended 2026-08-18 with #2: the reserved shape follows the separator, so it
is `<base>+<digits>`. Amended 2026-09-06 with #8: the reservation no longer turns on
the **count** — see the third bullet.)* Any other definition with such a name is a hard
`ConfigError::ReservedInstanceName`, reported at that definition's own line and naming
the base's line. Three deliberate choices:

- **Any digit suffix, not just an in-range one.** `worker+5` beside `instances 2`
  collides with nothing *today*, but bumping the count to 6 later would collide
  silently. Reserving the whole `+<digits>` shape means a count can always be raised
  safely.
- **The whole definition namespace, not just services.** Names are unique across
  services, workflows, agents, sandboxes and queues, so a `workflow worker+1` beside
  `service worker { instances 2 }` is exactly the same collision.
- **The count does not matter.** *(Amended 2026-09-06 with decision #8. This bullet
  used to read "`instances 1` reserves nothing" — it mints no copies, so the error was
  raised only when the author added `instances 2` beside an existing `+0` sibling.)*
  A lifecycle verb now reads a family off the **live names**, so `service worker { }`
  beside a hand-written `service worker+0` would silently gain a family member the
  author never asked for; and raising a count from 1 to 2 must never be the edit that
  turns a clean config into a collision. So the reservation is total: any service named
  `<base>` reserves `<base>+<digits>`, whatever its count. A reservation with **no**
  base beside it stays legal — a lone `worker+0` has no base to collide with. Justified
  under [ADR-0069](0069-no-backward-compat-before-1.0.md): `+<digits>` is machine-made
  syntax, afkd is pre-1.0, and no migration is offered.

The check (`reject_reserved_instance_names`, `crates/config/src/validate.rs`) runs
**pre-expansion over the raw definitions**, beside the bounds check, so it obeys
decision #7 — it cites authored blocks, never the N in-memory copies. It shares the
definition iterator with `check_unique_names`, so the two cannot disagree on what a
name is. An authored duplicate remains a plain `DuplicateDefinition`.

---

## Questions settled

Two questions were left open; both are decided here.

- **Claim `owner` identity stays a single process identity, shared by all N.**
  Today `owner = format!("afkd-{}", std::process::id())`
  (`crates/app/src/factories.rs:349`) — **one** owner per afkd process, shared by
  every service, **not** derived from the service name and **not** part of the copied
  body. So pure textual expansion (decision #1) does not touch it: all N instances
  keep the shared `afkd-{pid}` owner. Deriving a per-instance owner would require
  threading the expanded name into the factory — a downstream special-case that
  directly contradicts decision #1 — so it is **rejected**. Correctness is
  unaffected: the claim's `won_claim` tie-break disambiguates a same-second race by
  earliest comment/marker id, so identical owners can never double-work. Per-instance
  attribution is a correctness-neutral *nicety*; the conservative
  choice that preserves "no downstream special-casing" is the default, recorded with
  its rationale. (This is exactly why the claim-churn tradeoff below is the accepted
  cost.)

- **All service properties are copied verbatim.** `autostart`, `sandbox`, `env`,
  `init`, `on_trigger`, `cleanup`, `work_dir`/`root`, and the whole `trigger` block —
  every field of the byte-identical body — is inherited identically by all N copies.
  In particular all N share **one** `autostart` value, so a `4→6` count bump seeds the
  two new copies `Stopped` **iff** `autostart false` (ADR-0043), with no surprise.
  `instances` interacts cleanly with every other property because it simply
  duplicates the body they all live in.

---

## Consequences

- **Concurrency moved to the lifecycle boundary.** `instances` is the principled
  replacement for the removed `max_in_flight` fan-out: multiply whole services, each
  strictly serial, instead of overlapping units inside one service. Every copy runs
  one `init` / one `on_trigger` / one `cleanup` at a time, never self-overlapping.

- **Claim-churn tradeoff for trigger instances (accepted).** N instances no longer
  share an in-process `in_flight` set (there is none — the fan-out was removed), so
  they coordinate **purely via the external claim lock**: post-claim → settle →
  earliest-comment-id wins → loser deletes its claim. This is **correct** — double-work
  is impossible even with the identical `afkd-{pid}` owner — but it trades intra-process
  coordination for extra **claim churn** when the shared queue is near-empty (multiple
  instances race the head card, all but one back off). Documented as a known, accepted
  cost of the "multiply whole services" model.

- **1→2 reconcile disruption — ~~accepted~~ obsolete (2026-08-14).** This said the
  `1→2` change renamed `bosse` into `bosse_0` and added `bosse_1`, so reconcile saw a
  removal plus two additions and the running `bosse` orphaned. Under the shifted
  naming (#2) the base keeps its name: `1→2` is one plain addition, the running copy
  keeps running, and it merely marks **stale** because its injected instance vars
  appear — adopted with a restart like any other edit. Every other transition
  (`2→3`, `4→6`, `6→3`) is a plain add/remove of suffixed services, as before.

- **Author owns external isolation.** Byte-identical bodies mean a shared user
  `work_dir` or port collides; `AFKD_INSTANCE`/`AFKD_INSTANCE_COUNT` are the escape
  hatch to self-shard, but afkd takes no action on them (decisions #4/#5).

- **A hand-written `<base>+<digits>` name is now a hard error** beside a base with
  `instances >= 2` (see Collision). Any digit suffix is rejected, not just an in-range
  one, so that raising a count can never collide silently; the escape is a rename or
  dropping `instances`. *(Amended 2026-08-18: this used to cost a real config —
  `report_2024` beside `service report { instances 2 }` was rejected though nothing
  collided. Under the `+` separator that config **loads clean**, and only the
  machine-shaped `report+2024` is reserved.)*

- **Thin, additive wiring when implemented.** One new key on `RawService`/`Service`,
  one bounds check + the reservation check + single-block reporting in `validate`, the N-fold expansion at the
  lower/resolve seam, and two env vars at the per-service `extra_env` seam. No change
  to reconcile, the supervisor, the `Trigger` seam, the lifecycle, or the TUI — they
  see N ordinary services.

This record settled the design; the implementation — crate, config grammar,
code, and test — landed in follow-up commits. `$VAR`-interpolation of config
values (which `AFKD_INSTANCE` cannot substitute for) is explicitly out of scope.

---

## The `auto` amendment: an elastic pool

*(Added 2026-08-14.)* `instances auto` makes the count elastic around one invariant:

> **one copy is always idle and ready.** The moment none is, afkd mints another; a
> copy that has been idle for **10 minutes** while another idle copy exists is
> stopped, and dropped once it is stopped.

```
service bosse { instances auto; trigger trello { … } run { run_agent coder } }
```

The authored service is the **base** and is never minted, never retired and never
renamed — it is the always-warm copy. Everything above it is ephemeral: minted on
demand, gone from `afkd status` and from the dashboard when it retires. The ceiling
is the same `MAX_INSTANCES = 10`, base included, and `auto` takes no number
(`instances auto 5` is a hard parse fault, not a v1 spelling). The cool-down and the
ceiling are named constants; neither is authorable.

### What it changes above

- **Decision #2 shifts by one.** Copy 0 keeps the authored name. `auto` *requires*
  this — renaming a live service as the pool scales would be a remove plus an add to
  everything downstream — and the fixed path gains decision #3's vanished 1→2 rename.
- **Decision #1 gains its one deliberate leak: `Service.pool`.** A fixed count is
  still a pure load-time expansion that nothing downstream knows about. An *elastic*
  pool is minted and retired while the daemon runs, so exactly one field survives
  validation to tell the app's controller which service is a base. Nothing else reads
  it, and no other layer learns the word `instances`.
- **Decision #5 drops `AFKD_INSTANCE_COUNT` under `auto`** (see #5 above).
- **The reservation covers `auto`** (see Collision above).

### The mechanism

A pool controller (`crates/app/src/autoscale.rs`) decorates the daemon's observer, so
it sees every engine event, forwards each untouched, and folds the ones its pools care
about into a per-member state (`idle` / `busy` / `queued` / `retiring` / `crashed`). A
1 s tick drives one pure decision per pool; growing and retiring then ride the seams
that already exist:

- **Mint** — clone the config-of-record's base, rename it through `instance_name`,
  rewrite its `AFKD_INSTANCE`, and build it through the very `build_services` boot and
  reload use, so a minted copy cannot drift from a configured one. Then
  `ServiceControl::Insert` + `Start` — exactly what a reload-added service takes —
  plus a status seed and a `Meta::Spawned` card frame. The mint needs no nudge of its
  own: a minted copy checks its board as soon as it arms because *every* freshly armed
  poller does (`drive_poll_loop`'s first beat is zero), so the copy starts claiming
  within its `init` time rather than within its `poll_interval`.
- **Retire** — `ServiceControl::Stop`, which is cooperative and unbounded: a copy that
  claimed work in the last heartbeat finishes its fire and runs its `cleanup` before it
  parks. On the `Stopped` edge it is dropped: a new `ServiceControl::Remove` (a
  documented no-op unless the entry is `Stopped`, so it can never race a live thread),
  a status removal, and a `Meta::Dropped`.

**A poll is not occupation.** A claim-bearing poller oscillates idle → checking → idle
on every beat, so a `check_started` reads **idle** and never restarts the idle clock —
otherwise a pool would mint a copy on every beat, and a spare would poll itself
immortal.

### Where it cannot help — two non-fatal warnings

Only a **claim-bearing** trigger (the seven forge/board pollers, which take the next
unclaimed unit off a shared queue) gains throughput from a second copy. On a scheduler
or an event trigger a copy runs its **own** schedule: it adds firing, not capacity.
That is a footgun, not a fault — the mechanism is well-defined either way — so it
loads, runs, and earns `ConfigWarning::AutoInstancesWithoutClaims`, read off the built
trigger's own claim declaration rather than a second kind→bool table.

A pool that also names a `queue` declared at parallelism 1 earns the sibling
`AutoInstancesOnQueue`: the lane serializes the pool's fires, and a copy parked at the
lane's door is not something the controller mints against, so the pool stops there
rather than walking to the ceiling — it grows at most the one spare that then waits with
nothing to do, and buys no capacity. Bad, but it breaks nothing, so it warns.
*(Amended 2026-09-26: a paused lane is a hold, not a narrow lane. Its pool holds at base,
and `PausedQueue` names it.)*

### Reload, and the edges

A reload keeps a pool whose base survived unchanged; **retires** the whole pool (one at
a time) if the base's definition changed or the base left the config, since an ephemeral
clones a recipe that no longer exists; and **forgets** the pool if the service stopped
being `auto`, leaving whatever runs to ordinary reconcile and to the operator. A live
ephemeral lands in no reconcile bucket at all — every bucket iterates config names —
so no reload ever reports one as added, orphaned or dropped. It does ride the
broadcast **order**, spliced directly after its base, or one unrelated reload would
sweep the pool's cards to the bottom of every dashboard.

- A copy that claims work between the cool-down expiring and the `Stop` landing
  completes its fire, runs `cleanup`, then parks and drops. Nothing is lost.
- A copy that crashes on `init` is never counted as capacity and is dropped like a
  retired one; after three consecutive crashed mints the pool stops trying, loudly.
- An operator stopping an ephemeral drops it on the same edge a retire uses; stopping
  the **base** parks the pool — no new mints, and the ephemerals retire on their clocks.
- A force-abandoned copy never reaches `Stopped`, so it is never removed: its card
  stays poisoned until the leaked thread finishes, and its index stays reserved so no
  mint can collide with it.
- A drain (`q`/SIGTERM) suppresses the controller entirely: the ephemerals drain as
  ordinary services and keep their cards.
- Nothing is persisted. A daemon restart comes back as the base alone.

### A copy at a lane's door is not capacity

*(Added 2026-09-10.)* The fold conflated two opposite things. A copy waiting at a
`queue`'s door read `busy`, and `busy` is what the mint rule counts *against*: with no
member idle the pool grows. So a lane that admitted nothing did not slow a pool down — it
grew one. Each held fire took the last idle copy, the tick minted another, the new copy
armed, its first beat parked at the same door, and the pool walked to the ceiling: on a lane
declared `parallelism 0`, an `auto` pool reached ten copies within minutes, every one parked
at the door with nothing running. It also broke a bound the lane itself documents: the
waiting line "never grows past *(services naming it) − 1*" — a bound that rests on one
thread per service, and that an elastic pool minting copies against the door was never asked
to hold.

A copy at a door now folds its own state, `queued`, and the invariant gains one clause:

> **one copy is always idle and ready.** The moment none is — *and none is waiting at a
> lane's door* — afkd mints another.

`queued` is neither capacity nor a cue: another copy would join the same line one deeper and
could not fire any sooner. It carries **no clock**, so a wait starts no idle spell and a
waiter is never retired for age. A base at a door is nonetheless **live** — waiting to work,
not parked — so the pool keeps its last warm spare; and a reload-forced drain may stop a
waiter, or the drain would stall on it forever.

The consequences, all intended: on a lane of `N` a pool settles at N running copies plus one
at the door — that copy is the pool's next-in-line spare, and no `N+2` is minted behind it;
on a **paused** lane it never grows at all, which makes
`afkd_queue <lane> { parallelism 0 }` a real throttle — narrow the lane and the pools stop, widen it and they run. A
`parallelism 1` lane with slow fires holds a pool at **two** members (base busy, one copy
queued), and a `parallelism 0` lane holds it at **one**. `AutoInstancesOnQueue`'s one-line
"never grows past its base" rounds that off by the one door spare, which never fires while
the lane is occupied — the point it makes to an operator is that the declaration buys no
capacity.

Deliberately **not** shrinking: a pool that already grew keeps its copies. They sit at the
door and go when the lane admits them and they next read idle; on a lane that never reopens
they stay indefinitely, since `queued` holds no clock. Retiring them would only churn — the
pool would re-grow the moment the lane widened. *(Superseded 2026-10-24 for a copy waiting
before its poll; see below.)*

### A copy waiting to poll is a spare

*(Added 2026-10-24.)* The paragraph above assumed a waiter holds work. It need not. Take an
`instances auto` pool behind a claim-bearing tracker trigger on a lane that is declared at
capacity 0 and opened only by a probe: such a trigger takes its lane **before** it polls, so
a beat that cannot get the lane has polled nothing and claimed nothing, and a stop that cuts
its wait ends the beat cleanly. So whenever the lane was held shut, a pool that had grown to
five stayed at five, every copy a spare in a `queued` badge. And on an open but contended lane
each spare queued on most beats, and the poll that followed stamped a fresh idle spell, so
its 10-minute clock kept restarting and it seldom cooled down.

A copy waiting at the door **before its poll** now folds its own state, `queued_to_poll`
(still drawn `queued` everywhere), which is a spare exactly like `idle`:

- It carries the idle spell it entered the wait with, and the poll that closes the wait
  keeps it: idle → queued to poll → checking → idle holds the instant of the last real state
  change (an arm or a run's end).
- "More than one spare" counts idle copies and these waiters together, and the shrink picks
  the longest-idle cooled ephemeral of either kind. On a paused lane with the base and four
  copies all waiting, the four retire on their clocks, one at a time, and the base stays as
  the pool's one waiter; a parked pool sheds them down to the last, as it does idle copies.
- Retiring one is a plain stop: its wait is cut, it has claimed nothing, and it drops once
  stopped. The commit-time re-check accepts it and still backs off from a copy that has
  since started a run.
- Growth is unchanged. A waiter of either kind is still a cue not to mint, so a lane of `N`
  still settles at N running plus one waiting and a paused lane still grows nothing.

A copy waiting with a run **already due** (a clock, watch, webhook or manual trigger queues
its run through `QueuedRunner`) keeps the clockless `queued` treatment: stopping it would lose
the run, and a webhook's payload with it. The controller tells the two apart by the edge, not
by the pool's trigger kind: the forge beat, the only path that waits before it polls,
announces `Reporter::queue_waiting_to_poll`, while the runner path keeps `queue_waiting`. The
new method defaults to `queue_waiting`, so every other observer draws the two alike, and the
controller still reads no lane state.

### Explicit non-goals

No queue-depth signal, no authorable ceiling or cool-down, no `instances auto N`, no
cross-daemon coordination, and no pool persistence across restarts. "No queue-depth signal"
survives the 2026-09-10 amendment: the controller still never reads a lane's `waiting()` or
`parallelism()`, and stays a pure fold of `Reporter` events — a member's own door state is
now an input, the *lane's* depth is not.
