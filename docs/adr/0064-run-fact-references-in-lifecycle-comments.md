# ADR-0064 — `@{run:…}` references in a lifecycle comment

Status: accepted, 2026-07-13; **amended** 2026-07-22 (a fourth key, `name`, see
[The key set](#the-key-set)). A config-DSL addition that lets a lifecycle `comment`
name the finishing run's facts — its duration, cost, and turn count — so a vendor's
post-run comment can report what the run actually did:

```conf
on_done { comment "done in @{run:duration} — @{run:cost}, @{run:turns} turns" }
```

Scope: one new reference form, `@{run:KEY}`, that is **left literal** by the
config-load substitution pass (ADR-0051) and **resolved at run end** by the vendor
that owns the `comment` action, against the `RunFacts` the engine already computes.
Plus the parse-time legality the vendor owns, one reused warning for a `map run`
shadow, and no grammar or lexer change.

This depends on two landed slices: the `comment` lifecycle action across all four
vendors, and `RunFacts` reaching each vendor's terminal lifecycle dispatch.

## Context

ADR-0056 added `@{env:NAME}` as a **single-layer** form: the const pass resolves it
once, at config load, through an injected `EnvLookup`, and every reference is either
resolved or a hard fault before the first poll. A run fact is different in kind — it
does not exist until a run has finished — so it cannot be a load-time value.

The obvious design, "let the load-time resolver check *which* block a `comment` sits
in and substitute run facts only in `on_done`/`on_fail`", **does not hold against the
tree**. The phase-3 resolver (`consts.rs::substitute_tree`) is deliberately
vendor-blind (ADR-0006): it walks `trigger.settings` as an opaque `SettingsTree` and
has no notion of sub-blocks or fields — it cannot tell `on_claim` from `on_done`, and
it runs long before any run exists to be measured.

## Decision — a two-layer reference

`run` is a **reserved lowercase namespace**, exactly like `env` — one rule, split
across two layers:

1. **The config core learns one blanket rule.** `@{run:…}` is a second reserved
   namespace after `env:` (`consts.rs::RUN_PREFIX`, `Lookup::Reserved`): the const
   pass leaves it **intact** — it neither resolves it nor faults on it as an unknown
   const. The rule carries no positional and no vendor knowledge, so the pass stays
   vendor-blind. It is checked *after* the `map` namespace, so a `map run` still
   shadows it (see below).

2. **The vendor settings parser owns legality**, because it is the layer that knows
   it is parsing a `comment` inside a given lifecycle moment. A moment that receives
   the run's facts (`on_done`/`on_fail`/`on_needs_input`) permits a reference; the
   pre-run `on_claim` — where no run has happened — **rejects** it as a hard fault
   stamped `path:line`. An **unknown key** is likewise a hard parse fault naming the
   key and the valid set — never a silent empty string at run end.

3. **Substitution happens at run end**, in the vendor's `do_action`, against the
   `RunFacts` the terminal dispatch already carries. The shared
   `afkd_engine::run_ref` module owns the syntax and the key set both layers agree
   on, so the four vendor edits stay near-identical and thin.

### The key set

`duration`, `cost`, `turns` — the three the motivating example names, held in one
`const run_ref::KEYS`. They render to match the interpreter's finished line:
`duration` via `narrate::format_duration` (`"5.00s"`, `"2m48s"`), `cost` as
`$<2dp>` (`"$1.50"`), `turns` as a bare integer (the user writes the literal
`" turns"` after it; a run with no agent honestly renders `0`). `tokens` and
`outcome` are also on `RunFacts` but are **not** referenceable — the key set is a
single `const`, so a later change adds one in one line, and the unknown-key fault makes
today's omission loud rather than silent.

**Amended 2026-07-22 — a fourth key, `name`.** The three keys above report *how* the
fire went but never *which* fire it was, so a comment could not point a reader at the
run's own artefacts. `name` renders the run directory this fire wrote under
`.afkd/runs/<service>/` — §5's `<yymmdd>-<hhmmss>[-<ms>]` plus its kind/id/attempt
suffix — making the documented idiom expressible:

```conf
on_done { comment "landed in @{run:duration} — log: .afkd/runs/groom/@{run:name}/run.log" }
```

It is stamped by the `ServiceRunner` from the **last component of the directory the
fire actually used**, never recomputed: recomputing would re-run the same-second
`-<ms>` collision rule and could disagree with the directory on disk. It is a
**post-run** key — in `run_ref::KEYS`, not `PRE_RUN_KEYS` (ADR-0067) — so a claim-time
`@{run:name}` stays a hard `ReservedContext` fault naming the key; at `on_claim` no
fire has happened and no run has been named. Unstamped (only `RunFacts::none()`, off
any real fire) it renders the literal `unknown` rather than an empty string, which
would silently collapse the path idiom above into a `//`. `RunContext::run_token` is
deliberately **not** the source: its contract is "process-group key", and this key is
phrased about the directory.

### The `map run` shadow

A top-level `map` named `run` is **legal, warns, and shadows** the run namespace —
the same rule ADR-0061 §5 already specifies for a `map` named `env`. This is one
generalized warning (`ConfigWarning::MapNamedReserved { namespace: Env | Run, … }`),
not a new one: the record's single `warning.rs` use, every other map/foreach fault
being a hard error.

## Escaping — the limitation

Escaping is **not** the vendor's concern. The const pass already collapses `@@{` →
`@{` before a vendor ever sees the comment text, so by the time `run_ref` scans it
there is no `@@{` left and every `@{run:KEY}` is a genuine reference. A consequence:
a literal `@{run:…}` **cannot** be written into a comment body — there is no second
escape layer, and inventing one is out of scope. A bot comment needing the literal
text `@{run:duration}` in prose is an implausible case; this is accepted and
documented rather than solved.

> **Amendment (2026-07-23) — a run-*context* set beside the run-*facts* set.** This ADR
> framed `@{run:KEY}` as the run's **output**: `RunFacts`, built by `run_collecting` *after*
> the steps finish, read only by the vendors' comment substitution. Reversing the lazy
> `@{env:…}` (ADR-0056) added a second set on the same namespace — the **run context**
> (`scratch_dir`, `name`), which unlike the facts is live for the *whole* of
> `init`/`run`/`cleanup` (it is `RunContext` state `context_for` stamps before the first
> step). So `@{run:scratch_dir}` and `@{run:name}` resolve **during** a run — a step operand,
> a sandbox path, a `work_dir`, an `env` value — via `run_ref::render_context` against the
> fire's `RunContext`, while `duration`/`cost`/`turns` stay post-run comment facts via
> `render`. `name` is shared and renders identically (the run dir's leaf). The two-layer
> shape is unchanged — the const pass still leaves `@{run:…}` literal (`Reserved`) — but the
> legality that this ADR left to the vendor comment parser is now **also** enforced at
> load over every config-owned value position (config's `reject_illegal_run_refs`), so an
> unknown `@{run:KEY}` reaching a `/bin/sh` operand is a load fault (`IllegalRunRef`), not
> literal text. See ADR-0067's amendment for the three-set split.

## Alternatives rejected

- **Amend ADR-0056.** That record is single-layer load-time env resolution; this is a
  distinct, two-layer form (reserved-literal at load, resolved downstream by the
  vendor). Folding it in would blur the one clean invariant ADR-0056 states — that
  every `@{env:…}` is resolved or faulted before the first poll.
- **A positional check in the const pass.** Rejected because the pass is vendor-blind
  by ADR-0006 and pre-run by construction (see Context).
- **A brand-new `MapNamedRun` warning variant.** Rejected: `env` and `run` follow one
  rule, so the existing variant generalizes rather than doubles.

## Consequences

Cross-references ADR-0056 (the `@{env:…}` sibling namespace), ADR-0006 (the
vendor-blind core this split is forced by), and ADR-0061 §5 (the reserved-map shadow
warning it reuses). The engine gains a small `run_ref` module; the four vendors thread
a `run_refs_allowed: bool` through their settings parse and `RunFacts` into their
`do_action`. No grammar, lexer, supervisor, or TUI change.
