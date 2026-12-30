# ADR-0067 — Reusable agent sessions and the `@{run:thread}` run fact

Status: accepted; **implemented**, 2026-07-15. A **reusable agent session** — a
`session "<key>"` setting on `worker claude { … }` that **resumes** a prior
conversation instead of starting a cold one — plus **`@{run:thread}`**, a new run fact
naming the claimed unit so a per-card/issue/PR conversation resumes on every fire.
This is a **design-only** record (like
[ADR-0066](0066-service-groups-and-tree-view.md) and
[ADR-0068](0068-run-trace-seam-and-run-tree.md)): it fixes the shape every change in
this family builds against, so a change can land the `session` key, the `@{run:thread}`
resolver, or the `uuid`-v5 id derivation without re-deciding it. No code, config, or
test ships with this ADR. **This was a design-only record at authoring** — the ADR
came first, the implementation later (`session "<key>"` is a `worker claude` setting
and `@{run:thread}` a run fact), so the "design-only" framing above describes the
record, not the feature.

The problem it removes: every `run_agent` is a cold `claude -p`. The scratch dir
is per-run (`.afkd/runs/<svc>/<ts>-card-<id>-<attempt>/`,
[ADR-0050](0050-traceable-runs-per-run-scratch-and-file-logs.md)), so nothing
survives a fire. A groomer polling the same card for the fifth time re-derives its
whole understanding from a rebuilt `task/README.md`; the conversation is thrown away
every time even though the *work* is the same piece of work.

Scope: two files — this record, and a row in [the index](README.md). No code,
config, or test ships. The two `docs/configuration.md` edits the surface will need
— the `worker claude { … }` key table (`:1090`) and the `@{run:…}` prose that
today states flatly that a reference is only valid in a moment with a run behind it
(`:264`, a sentence that stops being true) — are **owned by the feature changes** that
land the keys, not by this ADR: documenting a `session` key that does not exist yet
would be a lie in the manual. Both sites are named here so the intent is on the
record, not dropped. This record's number is `0067`, not the next-free `0069`:
`0067` is a **reserved hole** — [ADR-0068](0068-run-trace-seam-and-run-tree.md)
(the run-trace family) landed first and its own text records that `0067` is reserved
for this one (reusable agent sessions and the `@{run:thread}` fact).
The missing file was deliberate, not an error; `docs/adr/README.md` is
number-ordered, so the row slots in **above** the `0068` row.

---

## Context

A fire's conversation is disposable by construction. `run_agent` spawns
`claude -p "<prompt>"` fresh; when it exits, the transcript is gone. The scratch
dir that carries the prompt is per-run and per-attempt
([ADR-0050](0050-traceable-runs-per-run-scratch-and-file-logs.md)), so even two
fires of the *same* service against the *same* card share nothing but the rebuilt
`task/README.md`. A grooming service that polls one card until it is worked re-reads the
board, the card, and the repo from zero on every poll; a builder's
design → implement → ship phases each re-derive the repo state. The work is
continuous; the memory of it is not.

`claude` can carry that memory forward, and this ADR decides how afkd drives it.

## Ground truth — claude 2.1.168 (record, do not re-derive)

Measured against the shipping CLI, so the implementation builds on facts, not guesses:

- **`--session-id <uuid>` mints** a session. Passing an id that already exists is a
  hard error: `Session ID … is already in use.`
- **`--resume <uuid> -p "next turn"` continues** it, keeps the memory, and **the id
  stays the same** — an id is a stable *handle*, not a chain that mints a new id per
  turn.
- **Sessions are cwd-scoped.** Resuming the same id from another directory prints
  `No conversation found with session ID: …`. They live under
  `~/.claude/projects/<slug-of-cwd>/<uuid>.jsonl`.
- **`-n, --name <name>`** sets a free-text display name (the `/resume` picker);
  `--session-id` still demands a real UUID, so the name is not an alternate handle.

Both failure modes — id-in-use on mint, no-conversation on resume — are **instant
and free**: they fail before any API call.

## Decision — 1. The surface: a claude-worker `session` key

`session "<key>"` is a **claude worker setting**, not a typed core field:

```conf
agent lunchbox_promo_groomer {
  timeout 30m
  worker claude {
    model   @WORKER_MODEL
    session "@{run:thread}"          # one conversation per card
  }
}

run_agent builder { worker { session "@{run:thread}" }  prompt_file "…" }   # call-site override
```

Both the `worker claude { session … }` form and the `run_agent … { worker { session … } }`
call-site override are legal, mirroring how every other worker setting is
overridable at the call site.

It is **vendor-scoped on purpose**: session resume is a claude-CLI capability.
Codex mints its own ids and cannot be told one, so a future codex worker would need
a key→id map — the DSL is identical either way (`session "<key>"`), and the mapping
is the *provider's* business. afkd has one worker today, `crates/claude`
([ADR-0006](0006-provider-architecture.md)); putting `session` in the core would
leak a claude capability into the vendor-blind engine. Rejected — see
Alternatives.

## Decision — 2. The key's volatility is the lifetime

No enum, no new keyword, no scope ladder. The *volatility of the resolved key* is
the whole lifetime model:

| key | lifetime |
|---|---|
| absent | a fresh cold session per call — today's behaviour, and the default |
| `"@{run:thread}"` | one conversation per claimed card/issue/PR/MR, resumed on every fire |
| `"digest"` (any constant) | one conversation forever |

A constant key gives a claim-less service (interval, daily, …) a single durable
conversation; `@{run:thread}` gives a claim-bearing service one conversation *per
claimed unit*. The default (absent) is exactly today's cold-start behaviour, so the
feature is opt-in and adds no lifetime for a config that does not ask for one.

## Decision — 3. Namespacing: `uuid5(<afkd namespace>, "<service>/<agent>/<key>")`

The session id is derived deterministically:

```
id = uuid5(<fixed afkd namespace UUID>, "<service>/<agent>/<resolved-key>")
```

Because it is a pure function of the input, **no key→uuid map is ever persisted** —
the id is recomputed from the same three names on every fire. The
**service** *and* the **agent** name are both in the input, which settles two
open questions:

- **The thread namespaces on the service — yes, explicitly.** Two services grooming
  the same board get **separate** conversations, because their service names differ.
  Sharing one conversation across two services would cross-contaminate two distinct
  jobs; it is deliberately not expressible.
- **A builder and a critic sharing a key still get separate threads.** The agent
  name is in the input, so the critic never lands in the builder's conversation
  even when both write `session "@{run:thread}"`.

The **fixed afkd namespace UUID** is a constant the *implementation* fixes
(it adds the `uuid` dependency and pins the `NAMESPACE` constant) — this ADR does
not cite a const that does not yet exist. This namespace UUID is unrelated to
[ADR-0019](0019-afkd-runtime-namespace.md)'s `.afkd/` runtime "namespace"; the
shared word is a coincidence of two different senses.

## Decision — 4. Create vs continue: try resume, cold-start on miss, same id

On each fire, afkd derives the id (Decision 3) and:

1. spawns `claude --resume <uuid> -p "<prompt>"`;
2. if claude prints `No conversation found with session ID: …`, respawns with
   `claude --session-id <uuid> -p "<prompt>"` — a **cold start under the same id**.

Both claude failures are instant and free (Ground truth), so the try-then-fallback
costs nothing but a fast local failure. The scheme is **stateless and
self-healing**: because the id is derived, not stored, wiping `~/.claude` simply
makes the next fire's resume miss and cold-start under the same id. `~/.claude` is
therefore **disposable cache, not state**.

## Decision — 5. `@{run:thread}` is a new, *pre-run* run fact

`@{run:thread}` extends the `@{run:…}` reserved namespace
([ADR-0064](0064-run-fact-references-in-lifecycle-comments.md)) with a fact that is
readable **before** the run. This inverts the existing rule and forces a per-key
legality model.

Today `@{run:…}` carries only **terminal** facts — `duration`/`cost`/`turns`
(`run_ref::KEYS` at `crates/engine/src/run_ref.rs:30`) — substituted at run end and
a hard error in the pre-run `on_claim`. `thread` is the opposite: it names the
claimed unit, which is known *before* a single turn runs. So legality is **per key,
not per moment**. One namespace, **two fact sets, two legality rules**:

- **post-run set** = `duration`/`cost`/`turns` (`run_ref::KEYS`): legal in a
  terminal comment (`on_done`/`on_fail`/`on_needs_input`), **rejected** in the
  pre-run `on_claim`, checked vendor-side against the lifecycle moment
  (`crates/trello/src/settings.rs:394`, `crates/github/src/settings.rs:273`, and the
  sibling forge settings modules);
- **pre-run set** = `thread`: legal **only as a `session` value** (a unit-bearing,
  pre-run context), where `@{run:cost}` and its terminal siblings are illegal.

`thread` is **deliberately not folded into `run_ref::KEYS`.** Adding it to that
list would silently legalize two nonsenses: `@{run:cost}` as a session key
(cost is unknown before the run) and `@{run:thread}` in an `on_claim` comment
(a bare, useless echo of the unit id). The two sets stay apart; a later change
adds a *second* key set with its *own* legality gate rather than growing `KEYS`.

> **Amendment (2026-07-23) — a third set: the run context.** Reversing the lazy
> `@{env:…}` (ADR-0056) moved the per-run scratch dir into the `@{run:…}` namespace as a
> **context** set (`run_ref::CONTEXT_KEYS`: `scratch_dir`, `name`). So there are now
> **three** sets, split by *where the value lives*, each position-gated by its own check:
> the **context** set is live throughout `init`/`run`/`cleanup` and legal at every
> config-owned position that late-binds (a step operand, a sandbox path, `work_dir`, an
> `env` value), enforced by config's `reject_illegal_run_refs`; the **post-run** set
> (`KEYS`) stays comment-only (`run_ref::check`); the **pre-run** set (`thread`) stays
> session-key-only. `name` is in **both** the context and post-run sets and renders
> identically — the run dir's leaf, read from the one string `RunFacts::run_name` reads
> back and `ctx.scratch_dir` carries — so it cannot disagree. The "two sets stay apart"
> rule generalizes to three; a config value never legalizes a comment fact, nor a comment
> a context key, because each position reads only its own set.

## Decision — 6. What derives a thread, per vendor

The thread renders to the **stable claimed-unit identifier** each vendor already
exports — a value that is the *same across fires* of the same unit, so the resumed
session actually lands on the same conversation:

- **forge (github / gitea / gitlab):** the existing `unit_key`
  `<full-name>#<number>` (`crates/github/src/common.rs:60`, gitea `:79`, gitlab
  `:62`) — already stable across fires and used as-is.
- **trello:** `card.short_link` (`crates/trello/src/trigger.rs:764`). **Decided:
  `short_link`, not `card.id`.** Both are stable across fires, but `short_link` is
  the human-legible handle already threaded into the run name (via
  `sanitize(&card.short_link)`), so a `~/.claude/projects/…` session file is
  traceable back to its card. `card.id` — the opaque Trello DB oid, exported as
  `TRELLO_CARD_ID` (`trigger.rs:775`) — is recorded as the **equally valid rejected
  alternative**; a later change can flip to it with a one-line amendment if the
  opaque id proves preferable.

The trello **ClaimJournal `card_key`** (`<card_id>#<claim_comment_id>`,
`crates/trello/src/trigger.rs:996`) is **rejected as the thread**: the claim-comment
id changes on every claim, so the journal key is *not* stable across fires and
would mint a fresh conversation each poll — the exact opposite of what the feature
wants.

**Rendered shape — decided:** the fact is a **stable per-unit string, uniform in
*contract* but not in *literal shape*.** A trello `short_link` is not `owner/repo#n`;
the contract every vendor honours is "a stable identifier of the claimed unit," and
the literal is whatever that vendor's stable handle is. Uniform bytes across
vendors are not a goal — the id only has to be stable per unit and distinct across
units, which the uuid5 wrapping (Decision 3) guarantees anyway.

## Decision — 7. A claim-less trigger has no thread — load error

`interval`, `daily`, `hourly`, `monthly`, `watch`, `webhook`, and `none` never
claim a unit, so `@{run:thread}` in such a service is a **config error at load**,
reported `path:line` — never an empty string, never an invented id. (Those services
can still hold one durable conversation with a **constant** key, per Decision 2.)

The check needs the **trigger kind** at the point the `session` value is validated.
That is an implementation seam — noted, not designed here —
because the vendor settings parser that owns `@{run:…}` legality today
(`run_ref::check`, Decision 5) is given only the lifecycle moment, not the trigger
kind, so the implementation threads the kind (or gates `thread` above the vendor
parser). This ADR fixes only the *rule*: claim-less ⇒ hard load fault.

## Decision — 8. Attempt 2 resumes attempt 1's thread

The uuid5 input is `<service>/<agent>/<key>` with **no attempt number** (Decision
3). So on a **stable-`work_dir`** service, attempt 2 of a failed card **resumes**
attempt 1's thread (same derived id): the retry benefits from knowing what it
already tried and that it is still in the hole it fell into. Putting the attempt in
the uuid5 input would defeat this and is rejected (see Alternatives). A worktree
service, whose every attempt calls from a new path, resumes too since the 2026-11-20
amendment to the Limitation, which moves the conversation to the new path first; only a
path whose claude folder name runs past 200 characters still goes cold.

## Decision — 9. Ship without a reset mechanism, and watch

A card groomed forty times carries a forty-turn thread that only grows;
auto-compaction is the only brake, and cache-read cost rises with the thread. We
**ship without a reset lever** and observe:

- a grooming thread **self-limits** — a card that gets worked eventually stops being
  polled;
- **auto-compaction** bounds turn cost;
- the base ADR should not over-build a lever before the growth is observed in the
  wild.

The candidate future levers are named so a follow-up change has a seam:
`--fork-session`, a turn/age cap, or a **`t` force-fire that starts clean** (the
most natural hook — a manual force-fire already signals "start over here"). This is
an explicit **future, watch-and-see** note, not a deferred obligation.

## The limitation this ADR must state plainly

Sessions are **cwd-keyed** (Ground truth), and `in_worktree` gives every fire a
**new path**. So a per-thread session can **never** resume across fires in a
worktree pipeline: `lunchbox_dev` and `lunchbox_promo_dev` are cold every run **by
physics**, no matter what the config says. Cross-fire reuse only lands where
`work_dir` is stable, such as the **grooming** services. The workaround
(relocating claude's own session file into the fire's new project dir) reaches into
claude's `~/.claude/projects/<slug>/` internals and is **out of scope**.

> **Amendment (2026-11-20) — a conversation follows its item.** The workaround is now
> the behaviour, and the limitation above no longer holds. Before a session call's first
> `--resume`, the claude worker looks for `<id>.jsonl` under the projects root the child's
> claude reads: the child's own `CLAUDE_CONFIG_DIR`, else its `HOME`, else the passwd
> home, read from the environment the spawn will give it, so a confined call's root is the
> one its jail sees. Found under another directory's folder, the file moves, with its
> sibling `<id>/` folder, into the folder for the call's canonical working directory,
> named as claude names it (each character that is not ASCII alphanumeric becomes one `-`
> per UTF-16 unit). The move runs in the daemon before the spawn, outside any jail, and a
> conversation found nowhere starts cold as before. Every session plan goes through it:
> `.per_item`, `.shared` and a keyed or keyless `claude.session`. One case stays cold on
> purpose: a folder name over 200 characters, which claude cuts and suffixes with a hash
> of its runtime's that afkd cannot reproduce. A worktree path is normally well under it.

## Alternatives rejected

- **A typed core `session` field.** Rejected: session resume is a claude-CLI
  capability, and a typed core field would leak it into the vendor-blind engine,
  against [ADR-0006](0006-provider-architecture.md). It lives on the worker
  (Decision 1).
- **Folding `thread` into `run_ref::KEYS`.** Rejected: it would collapse the two
  fact sets and silently legalize `@{run:cost}` as a session key and
  `@{run:thread}` in an `on_claim` comment (Decision 5).
- **Persisting a key→uuid map.** Rejected: uuid5 makes the id a pure function of
  `<service>/<agent>/<key>`, so it is deterministic and stateless — a stored map
  would be redundant state to keep in sync (Decision 3).
- **Putting the attempt number in the uuid5 input.** Rejected: it would give every
  attempt a fresh id and defeat Decision 8's cross-attempt resume.
- **Using the trello ClaimJournal `card_key` as the thread.** Rejected: its
  claim-comment id changes on every claim, so it is not stable across fires
  (Decision 6).

## Consequences

- **Cross-fire reuse was a stable-`work_dir`-only capability.** Worktree pipelines
  were cold every run (the Limitation) until its 2026-11-20 amendment moved a
  conversation to the call's directory before resuming it.
- **Grooming threads grow unbounded** until a future reset lever (Decision 9);
  auto-compaction is the only brake shipped.
- **`~/.claude` is disposable cache, not state.** The id is derived, so a wiped
  `~/.claude` silently cold-starts the next fire under the same id (Decision 4).
- **`@{run:…}` now has two legality rules, split by key**, not one moment-based
  rule — the implementation must add the pre-run key set beside `run_ref::KEYS`, not
  extend it (Decision 5).

## Relationships

- **[ADR-0064](0064-run-fact-references-in-lifecycle-comments.md) (the `@{run:…}`
  resolver).** `@{run:thread}` extends the reserved namespace this ADR introduced,
  inverting its post-run-only legality into a per-key rule with a second, pre-run
  fact set (Decision 5).
- **[ADR-0006](0006-provider-architecture.md) (vendor-scoped provider capability).**
  `session` is a claude-worker setting, not a core field, exactly the boundary this
  ADR draws; the codex key→id-map note lives here (Decision 1).
- **[ADR-0050](0050-traceable-runs-per-run-scratch-and-file-logs.md) (per-run
  scratch).** The per-run, per-attempt scratch dir is *why* a conversation is thrown
  away every fire; the reusable session is the memory that survives it (Context).
- **[ADR-0059](0059-headless-observability-and-claim-reaper.md) (the ClaimJournal).**
  Its `card_key`/`unit_key` is the claim-time key **rejected** as the thread source
  because the claim-comment id is not stable across fires (Decision 6).
- **[ADR-0068](0068-run-trace-seam-and-run-tree.md) /
  [ADR-0066](0066-service-groups-and-tree-view.md) (the reserved-hole numbering).**
  `0067` is the deliberate gap those records' family left; this fills it without
  renumbering.
- **[ADR-0069](0069-no-backward-compat-before-1.0.md) (no backward-compat before
  1.0).** A changed key mints a fresh derived id; nothing is migrated, and the old
  session file is left to age out of `~/.claude` as disposable cache.

## Non-goals

The implementation of the `session` key, the `@{run:thread}` resolver, or the
`uuid`-v5 id derivation (feature changes); a codex worker or its key→id map; the
worktree session-file relocation workaround; a reset mechanism (Decision 9); and
the `docs/configuration.md:1090` (worker-key table) + `:264` (`@{run:…}` prose)
edits — named as future work owned by the feature changes, so none is read
into this ADR's scope.
