# ADR-0039 — DSL control flow: `if not`, `else`, and `fail`

> **The guard section of this ADR is superseded by
> [ADR-0053](0053-boolean-expression-guards.md).** `not` is no longer an
> `if`-only positional prefix carried on `Step::If { negate: bool }`; it is a
> unary operator in a `Guard` expression tree alongside `&&`, `||`, and parens.
> The `else` and `fail` sections below stand unchanged.

Status: accepted; **implemented**, 2026-07-01. This was a **design-only** record at
authoring — the ADR came first, the implementation later — `Step::Fail`, `Step::If`'s
`else` arm, and `parse_unary`'s `not` all ship, so the "design-only" sentence below
describes the record, not the feature. A control-flow slice for the config DSL, adding
three forms that let a workflow branch on and abort from a guard's outcome: a `not`
negation **prefix** on an `if` guard, an `else` body on the existing `if`, and a
terminal `fail` / `fail "<reason>"` step that aborts the run. This is a
**design-only** record: it settles the syntax, the semantics, the model
representation, and the parser/engine seams so the follow-up implementation can
write the code and the TDD suite with nothing left to invent.

Scope: a config-DSL grammar addition in `afkd-config` (`Step::If` gains two
fields, a new `Step::Fail` variant, two parse arms) plus the engine wiring in
`afkd-engine` (the `Step::If` interpreter arm and a new `fail` arm). No provider,
no vendor name, no new signal type. **No code, config, or test is changed by this
ADR** — the code is the next change's work; the sketches below are the design it
implements.

---

## Problem

ADR-0033/0038 gave `if` a command guard read for truthiness: the guard runs, and
`Signal::Proceed` ⇒ run the body, a guard `Fault`/`Break` ⇒ skip it silently.
That covers the one-sided positive ("do this **when** the guard holds"), but a
workflow author has no way to say three related things:

- **Branch on the negative.** "Run this body when the guard did *not* hold" today
  requires inverting the guard command itself (e.g. a shell `! test …`), which
  only works for `run_cmd` and reads worse than the intent.
- **Take an alternative.** "Do A when the guard holds, else B" requires two
  `if`s over the same guard — evaluating a (possibly side-effecting, possibly
  expensive) guard command **twice** — with no guarantee they see the same
  result.
- **Abort with intent.** The only way to fail a workflow is the *implicit* bare
  gate: a bare `run_cmd "…"` faults when the command fails. There is no explicit,
  author-attributable "stop the run here, for this reason" — so an abort is
  always tangled with running a command, and the fault message is a generic
  `command failed: …` rather than a reason the author named.

These are the three forms this ADR adds.

---

## Decision — the three forms

### `if not <guard> { … }`

`not` is a **negation prefix on the `if` guard**, not a standalone keyword. It
appears only in guard position, immediately after `if` and before the command
keyword: `if not file_exists "p" { … }`.

Truthiness is the ADR-0033 rule made explicit and then flipped: the guard runs
and its signal collapses to a bool — `Signal::Proceed ⇒ true`, `Fault`/`Break ⇒
false` — and `not` inverts that bool. So `if not X` runs its body exactly when
the guard did **not cleanly succeed**. Two distinct outcomes both make `not`
true: a guard that ran and reported a clean *false* (e.g. `file_exists` on an
absent path — the natural case) **and** a guard that errored (a non-zero or
failed `run_cmd`).

This is a **foot-gun for an arbitrary `run_cmd` guard**: `if not run_cmd "cmd"`
cannot distinguish "the command ran and answered no" from "the command errored"
— both collapse to false, both make `not` true. The ADR calls this out and the
docs steer `not` toward predicate guards (`file_exists`, …) where a clean false
is meaningful, reserving the erroring-command case for the `else` form below.
Because ADR-0038 removed the bare-string guard, there is no `not "bare string"`
to consider — `not` only ever prefixes a command keyword.

### `if <guard> { … } else { … }`

The `if` gains an optional `else` body. The guard is evaluated **exactly once**;
its collapsed bool selects the branch. The `else` body runs when the guard is
false — **including when the guard faults**, which already means "false, skip",
never "abort the run". So a faulting guard takes the `else` branch without
propagating the fault. An `if` with no `else` behaves exactly as today: false ⇒
skip and proceed.

`not` and `else` compose: `if not X { A } else { B }` runs `A` when `X` did not
cleanly succeed and `B` when it did.

### `fail` / `fail "<reason>"`

A **terminal step** that aborts the run by yielding `Signal::Fault`. The reason
is optional: `fail "no sound plan"` names it; a bare `fail` uses a generic
message. The fault propagates exactly like every other fault — the enclosing
sequence stops on it and it surfaces through the supervisor's `on_fail` path — so
`fail` needs no new signalling. The fault message **carries the source
`file:line`** the `fail` fired from (see [`fail` source location](#fail-source-location)).

---

## Model representation

The genuine fork is whether the negation and the else clause are new `Step`
variants or new fields on the existing `Step::If`.

**Decision: extend `Step::If` with a `negate: bool` flag and an `else_body:
Vec<Step>`** (`crates/config/src/model.rs:161`), rather than distinct
`Step::IfNot` / `Step::IfElse` variants:

```rust
Step::If {
    guard: Box<Step>,
    negate: bool,          // NEW — set by a leading `not`
    body: Vec<Step>,
    else_body: Vec<Step>,  // NEW — empty Vec ⇒ no else clause
}
```

Rationale: this is the smallest change that satisfies the three forms and it
matches the codebase's **additive-field idiom** — `Step::RunCmd` gained a
`timeout` field (ADR-0037) and `Step::Break` gained a `line` field (ADR-0009)
the same way, rather than minting parallel variants. A distinct negated/else
variant would triplicate the guard/body plumbing — parser, model, `Debug`, and
the interpreter would each handle `If`/`IfNot`/`IfElse` — for no expressive gain,
whereas the flag flips one bool in the engine and an empty `else_body` is the
natural "no else". An empty `body` and an empty `else_body` are both legal parses
(an empty-then and an empty-else are valid).

`fail` is a **new variant**, mirroring `Step::Break`'s per-file `line`
(`model.rs:116`):

```rust
Step::Fail {
    reason: Option<String>,
    line: usize,              // per-file line of the `fail` keyword, like Step::Break
    file: Option<PathBuf>,    // stamped at splice time; see below
}
```

---

## Grammar sketch

The seams in `crates/config/src/grammar.rs`:

- **`not`** — in `parse_step`'s `"if"` arm (`grammar.rs:877`), before the
  `parse_guard` call, peek for a leading `not` word; if present, consume it and
  set `negate = true`. `not` is **not** added to `STEP_KEYWORDS`
  (`grammar.rs:72`) — it is recognized only in guard position, so a bare `not`
  statement stays an `UnknownStep` fault.
- **`else`** — after parsing the `if` body via `parse_steps`, peek at the next
  token for a trailing `else` word; if present, consume it, then parse a second
  `{ … }` block into `else_body` (reusing `expect_open_brace` + `parse_steps`).
  Absent ⇒ `else_body = Vec::new()`. `else` is not a statement keyword either: a
  stray `else` with no preceding `if` is dispatched by `parse_steps_body`
  (`grammar.rs:793`), which only recognizes known step keywords, so a leading
  `else` faults as `UnknownStep` — that is the "`else` with no `if`" error path.
  (A dedicated diagnostic for it is a nicety left to the follow-up.)
- **`fail`** — add `"fail"` to `STEP_KEYWORDS` (`grammar.rs:72`) and a `parse_step`
  arm that reads an **optional** trailing string operand with `read_opt_value`: a
  following `Str` ⇒ `reason: Some(...)`, nothing ⇒ `None`. A malformed operand
  (a `{` or `,` where a reason is expected) is a load-time fault, while a bare
  single word is now an accepted reason; consistent
  with the other parse-time step faults; the happy path needs no new `validate.rs`
  rule. The arm emits `Step::Fail { reason, line, file: None }`, where `line` is
  the `fail` keyword's line — set exactly as `Step::Break { line }` is.

---

## `fail` source location

The ADR must be honest about current reality: **the parser does not retain a
per-source-file span through include splicing.** A step carries only a per-file
`line` (e.g. `Step::Break { line }`, `model.rs:116`) — never the file it came
from. The file identity *is* available at splice time — `resolve::splice(&mut
self, parsed, file: &Path)` (`crates/config/src/resolve.rs:150`) holds the
`&Path` — but it is not attached to any step.

So a full `file:line` on `Step::Fail` is **follow-up work**, scoped here rather
than pretended-done:

1. The parser emits `Step::Fail { reason, line, file: None }`.
2. The splice pass, which already holds `file: &Path`, **stamps** `file =
   Some(path)` onto the `Fail` steps it splices in (a shallow walk of the spliced
   body, or threading the file down as it recurses).

The ADR fixes the **fault-message format** — this part is decided, not deferred:

- with a reason: `<file>:<line>: <reason>` — e.g. `afkd.conf:118: plan not approved`
- bare: `<file>:<line>: explicit fail`

Because `Signal::Fault` already carries a bare `String` (`crates/engine/src/signal.rs:18`),
the location is a **formatting concern on that string**, not a new signal shape.
Widening `Signal` to carry a structured location is **rejected**: there are no
machine consumers of the fault today, and the string is exactly what `on_fail`
already renders. This is a deliberate least-invasive choice.

---

## Engine sketch

The `Step::If` interpreter arm (`crates/engine/src/interp.rs:730`) evaluates the
guard once today and matches `Proceed ⇒ run body`, `Break | Fault ⇒ skip`. The
revised arm:

1. Evaluate the guard **once** — `self.step_flow(guard, ctx).signal`, unchanged.
2. Collapse: `let held = matches!(signal, Signal::Proceed);`.
3. Apply negate: `let take_then = held ^ negate;`.
4. `if take_then { self.run_seq(body, ctx) } else { self.run_seq(else_body, ctx) }`
   — an empty `else_body` returns `Flow::proceed()`, preserving today's "skip and
   proceed" when there is no `else`. The existing `-> true` / `-> false` decision
   narration stays, with the label reflecting the negated sense when `negate` is
   set.

A new **`Step::Fail`** arm returns `Flow::of(Signal::Fault(msg))`, where `msg` is
the formatted `<file>:<line>: <reason>` (or the bare form). That is the same
`Signal::Fault` propagation `run_seq` already stops on, surfacing through
`on_fail` exactly like every other fault. Both new arms are **clock-free and
I/O-free** — they touch no `Clock` and no filesystem — so the engine's OS-free /
clock-free seam contracts stay intact.

---

## Design decisions

- **`if not` over `unless`.** `not` is a composable prefix reusable on any future
  guard-bearing construct (a later `while`/`until`), reads left-to-right with the
  guard, and adds no second control keyword whose body-sense inverts silently.
  `unless` is rejected: it is a synonym that does not compose with `else`
  (`unless X … else …` reads as a double negative).
- **Negation-of-truthiness semantics.** `not` flips the collapsed bool
  (`Proceed ⇒ true`, `Fault`/`Break ⇒ false`), so `if not X` runs when the guard
  did not cleanly succeed. The **foot-gun** is explicit: for an arbitrary
  `run_cmd` guard, an error and a clean false are indistinguishable to `not`.
- **`not` vs `else`.** They overlap — `if not X { A } else { B }` ≡ `if X { B }
  else { A }`. Both are kept: `not` for the **one-sided negative** (`if not X {
  fail … }` with no else), `else` for the **two-branch, single-evaluation** case.
  The motivating failure-path use case ("run tests, abort if they fail") wants
  `else`, not `not`: `if run_cmd "cargo test" { } else { fail "…" }` — because
  `else` treats a guard *fault* as "take the else branch" without aborting, which
  is exactly the desired behaviour for an erroring command guard.
- **Readability.** `if not X {} else {}` is a double negative and is discouraged;
  the docs steer authors to `if X {} else {}` for the two-branch case.
- **`else if` — deferred, not shipped.** Ship plain `else` first; do **not** add
  `else if` sugar now. An `else if` chain is already expressible as a nested `if`
  in the else body (`else { if Y { … } else { … } }`), so the sugar buys
  ergonomics only and can be added later without a grammar break. No `else if`
  grammar is specified.
- **Steering toward explicit `fail`.** With `fail` the DSL has two failure
  idioms: the implicit bare gate (a bare `run_cmd "…"` faults with a generic
  `command failed: …`) and explicit `fail` (which names a reason and a source
  line). The docs steer toward `fail` for author-attributable aborts. The
  before/after below shows the redundant trailing bare gate being replaced — as
  an **illustration of design intent, not an applied edit**.

---

## Before / after — illustrative, not applied

These are **illustrative** rewrites of representative idioms (the bare gate is
`run_cmd "test -f plan-good"  # … fail the task`). Each is **design intent —
illustrative, not an applied edit**; `git status` for this ADR shows no `.conf`
touched.

- selfdev-style (a planning gate):
  - before: `run_cmd "test -f plan-good"   # no sound plan -> fail the task`
  - after: `if not file_exists "plan-good" { fail "no sound plan" }`
- lunchbox-style (a test gate — the `else`-needs case):
  - before: `run_cmd "cargo test"`   *(bare gate, generic fault)*
  - after: `if run_cmd "cargo test" { } else { fail "tests failed" }`

---

## TDD plan — red-first

The follow-up implementation is written **red-first**: each case below is a
failing test before the code that makes it pass. At minimum:

1. `if not file_exists "p"` — runs the body when `p` is absent, skips when present.
2. `if not run_cmd "cmd"` — the inverse: skips on success, runs on failure.
3. `not` on an **erroring** command runs the body (the foot-gun case made
   explicit).
4. `if X { A } else { B }` — runs **exactly one** branch, with a **single** guard
   evaluation (assert the guard command ran once).
5. Guard-fault-takes-else **without aborting** — the `else` body runs and the run
   does not fault.
6. `if not X { A } else { B }` — the double-negative composition.
7. Empty then + else, and empty else — both valid parses.
8. `fail` generic vs `fail "reason"` — both surface through `on_fail`.
9. `fail` reports the correct `file:line`, **including from an included file** —
   the load-bearing case that motivates the source-span follow-up work.
10. Parse/validate errors: `else` with no `if`, `not` with no guard, a malformed
    `fail` operand.
11. Golden: existing example configs still load; new fixtures exercise each form.

---

## Risks / tradeoffs

- **Model fork.** Additive `Step::If { negate, else_body }` vs a distinct
  `Step::IfNot`/`Step::IfElse`. Chose additive: smallest diff, matches the
  `RunCmd { timeout }` / `Break { line }` precedent, one bool flip in the engine.
  The distinct variant triples the guard/body plumbing for no expressive gain.
- **`else if` deferral.** An author writes `else { if Y { … } }` for a chain —
  slightly more verbose. Accepted: it avoids grammar work now and a later break,
  and the nesting is unambiguous.
- **Widening `Signal` for `fail`.** Rejected in favour of formatting `file:line`
  into the existing `Signal::Fault(String)`. A structured location would be
  cleaner for a machine consumer, but there are none today and the string is what
  `on_fail` already renders. A deliberate least-invasive choice.
- **`file:line` on `Step::Fail` is follow-up.** The span does not exist in the
  model today; this ADR is explicit that the parser emits `file: None` and the
  splice pass stamps it, and that writing that plumbing belongs to the
  implementation. The concrete splice-stamps-file sketch above bounds it so
  it cannot be read as an unbounded mechanism.
- **Illustrative examples.** The before/after is design intent shown as an
  in-ADR snippet, not an edit to a config file.
