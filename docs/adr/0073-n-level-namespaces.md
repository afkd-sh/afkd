# ADR-0073 — N-level namespaces (`a::b::c`)

Status: accepted; **implemented**, 2026-07-21.
[ADR-0072](0072-namespaced-top-level-names.md) §6 decided **exactly one level**: a
name has at most one `::`, and `a::b::c` is a hard `MalformedName` at the definition
site (`split_namespace`, `crates/config/src/cursor.rs:251`, locked at `:511`). This
record **amends that section** and permits nesting to any depth: a name is `IDENT
("::" IDENT)*`, resolution walks the enclosing path outward, and the dashboard draws a
nested tree. Everything else ADR-0072 decided stands — see *Amends ADR-0072 §6* for
the exact split. **This was a design-only record at authoring** — the ADR came first,
the implementation later (`a::b::c` ships — the dashboard draws the nested tree), so
the "design-only" framing above describes the record, not the feature.

This is a **design-only** record, on the precedent of ADR-0072 and
[ADR-0066](0066-service-groups-and-tree-view.md): it fixes the shape so the
follow-up changes in the *Landing plan* can each land a piece without re-deciding
it. **No code, config, or test ships with this ADR.** Reversing an accepted
decision is exactly the thing that wants a record before any code, which is the
posture ADR-0072 and ADR-0066 themselves took.

Scope: nesting depth, the resolution walk and its shadowing, the
`UnknownNamespace` subject, segment-wise suggestion at n segments, the tree
render, and the order the pieces land in. Everything it decides is a decision
*about* code, not code.

---

## Context

**§6's three reasons, and what has happened to them.** ADR-0072 §6 rejected
`a::b::c` on three grounds: the render is one bucket deep, §3's lookup is a
two-entry chain *by construction*, and one level is the reversible choice. The
first two are premises about the tree as it stands, not objections in principle —
§5 and §2 below answer them directly. The third is a real cost, paid knowingly in
§1.

**The prerequisite has landed.** ADR-0072's whole landing plan (steps 1–6) is in
the tree. `group` is gone from the service property table — `grammar.rs:4917`
locks the spelling faulting as an ordinary `UnknownProperty` with no hint —
`Service.group` now carries the namespace (`crates/config/src/semantic.rs:191`,
locked at `:543`), `classify_map_ns` (`crates/config/src/consts.rs:535`) handles
`@{ns::MAP:key}`, and **scope-aware const/map lookup** landed as `local_first`
(`consts.rs:246`), which resolves an unqualified name to `scope::name` when the
declared set knows it and to the bare global name otherwise. That prerequisite
is **done**, and this
record states it as a landed dependency rather than re-deciding it. It matters
here for one reason only — §2's walk *generalises an existing seam* instead of
introducing one.

**What caps at one segment today.** `split_namespace` (`cursor.rs:251`) matches
`[_] | [ns, rest]` and faults everything else; `as_ref_name`
(`consts.rs:1212`) accepts `IDENT ("::" IDENT)?` via a single `split_once("::")`;
`classify_ns` (`:588`) returns `NsForm::Malformed` (`:557`) the moment the tail
still `contains("::")`; and `suggest::split_qualified`
(`crates/config/src/suggest.rs:48`) returns `None` when the name half contains
`::`, so `nearest_qualified` (`:62`) never sees a deeper name.

**What is flat today.** `VisibleRow::Group` (`crates/tui/src/model.rs:687`) is
`{ name, members, collapsed }` and `Copy`, with ~40 use sites across `model.rs`
and `layout.rs`. `build_rows` (`:1897`) buckets one level with a linear
find-or-create on the group name; `group_rollup` (`:2006`) selects members by
exact equality (`c.group.as_str() == name`); collapse keys (`is_collapsed`
`:1433`, `set_collapsed` `:1465`) are flat group names in an `expanded` set,
absent ⇒ collapsed; `displayed_name` (`crates/tui/src/layout.rs:744`) strips
`card.group` then a leading `::`.

**The error variant already exists.** `ConfigError::UnknownNamespace`
(`crates/config/src/error.rs:936`) carries `{ kind, name, namespace, line,
suggestion }` and renders as
`` unknown namespace `{namespace}` (no {kind} defines it) `` (`:1416`, `:1621`).
So §3 below decides only *what fills `namespace`*: no new variant, no new
message shape, no new rendering path.

## Decision

### §1 — depth is unbounded; there is no numeric cap

A name is

```
qname := IDENT ( "::" IDENT )*
IDENT := [A-Za-z_][A-Za-z0-9_]*
```

with every segment non-empty and a bare identifier. **The segment count is not
checked.** `MalformedName` survives for the shape faults it already catches —
`::x`, `x::`, `a::`, `::`, a non-identifier segment — and only the *arity* arm
goes.

The reasoning is that any cap N is arbitrary, and the reversibility argument that
picked N=1 in ADR-0072 §6 would pick N=2 or N=3 here by exactly the same
reasoning, and land this change again at a larger number. The uniform rule — *every
segment is an identifier* — **removes** a check and a distinct fault mode rather
than adding one, and both of the mechanisms downstream (§2's resolution, §5's
render) are naturally recursive over segments, so nothing gains from a bound. The
practical regulator is the render: each level costs an indent out of the
`Service` column's flex budget ([ADR-0070](0070-next-column-supersedes-activity-sparkline.md)
§6), so deep nesting punishes itself visibly, at the place the author looks,
instead of by fault.

**The recorded cost:** unbounded-now is the **irreversible** direction. Imposing
a cap later rejects configs that load today, which under
[ADR-0069](0069-no-backward-compat-before-1.0.md) is a break with no migration
path, not a deprecation. This is accepted deliberately, and it is the inverse of
the bet §6 made — §6 kept the cheap reversal and paid with the feature; this
record takes the feature and pays with the reversal. Recorded in *Consequences*
so a later change does not file it as an oversight.

### §2 — resolution walks the enclosing path outward; a qualified reference stays absolute

Inside `a::b::c`, an **unqualified** `X` resolves

```
a::b::c::X  →  a::b::X  →  a::X  →  X   (global)
```

First hit wins. The chain is the enclosing path's prefixes, **longest first**,
ending at the unnamed global namespace. At depth 1 this is byte-for-byte
ADR-0072 §3 (`a::X` → `X`), so §3 is **generalised, not replaced**: `local_first`
(`consts.rs:246`) becomes a prefix walk over the same seam, judged — as today —
against the **declared** set rather than the resolved one.

**Rejected: innermost then global**, skipping the middles. It makes every
intermediate namespace a dead holder: a const shared by `a::b::c` and `a::b::d`
could not live at `a::b`, which is the main thing nesting is *for*. The saving
would be a shorter loop; the cost would be that the only useful place to put a
shared value is the global namespace, i.e. the flat world this record exists to
leave.

**A qualified reference is absolute.** `b::X` written inside `a` means the
**root** namespace `b`, never `a::b`. This keeps ADR-0072 §3's "a qualified
reference never falls back" literally true, keeps a qualified name's meaning
independent of where it is written, and keeps the §3 diagnostic unambiguous —
an unknown-namespace fault naming `b` means the root `b`, not "one of the several
`b`s you might have meant". The cost is that a sibling is spelled in full
(`a::b::sib::X` from inside `a::b::c`). That is the **reversible** escape here:
relative qualified resolution
only ever turns names that fault today into names that resolve, so it can be
added later without invalidating anything decided in this record.

**Shadowing** — ADR-0072 §3's capture note, generalised. Defining `a::b::X`
captures unqualified `X` for `a::b` **and every namespace beneath it**, hiding
both `a::X` and the global `X`. The shadow is still **total**: the global
namespace has no name, and neither does "the enclosing one", so a captured outer
name is unspellable from inside and the fix is still a rename. ADR-0072's
recorded escape hatch — a leading-`::` form, `@::X` = "the global `X`", currently
a literal atom by §2 of that record — stays the reversible answer, now for a
chain that is n deep rather than two.

### §3 — `UnknownNamespace` reports the first unresolvable prefix path

For `a::b::typo::x` where `a::b` exists and `a::b::typo` does not, the fault
reports `namespace = "a::b::typo"` — **the shortest prefix that names nothing** —
and `name = "x"`, the bare tail, unchanged. The message needs no change; it
already reads

```
unknown namespace `a::b::typo` (no const defines it)
```

Reasoning: reporting the bare segment `typo` alone is ambiguous about *which
level* failed (a config may have a `typo` elsewhere); reporting the whole
reference blames segments that are real. The first unresolvable prefix says
exactly "everything up to here is real, this step is not". It is also the natural
place §4's candidate set comes from — the children of the **longest existing
prefix** (`a::b`), which is the only candidate list that can contain the intended
name.

**Held from ADR-0072 §8, unchanged:** a *known* namespace missing the *name*
keeps today's undefined-name fault for that construct, with the qualified
spelling in its subject. `UnknownNamespace` fires on the namespace only.

The variant's doc comment at `error.rs:946`, which still reserves `suggestion` for
a later step, is stale relative to ADR-0072's completed plan; the
follow-up change that fills `suggestion` fixes the comment.

### §4 — suggestion is segment-wise, generalised to n, same arity only

`split_qualified` (`suggest.rs:48`) becomes `split_segments(input) ->
Option<Vec<&str>>`, yielding the `::`-split segments when there are **≥2** and
all are non-empty — its current `name.contains("::")` bail-out is exactly what
falls. A candidate scores only when it has the **same segment count** and **at
most one segment differs**, that one within today's per-segment `bound()`
(`:42`, `MAX_DISTANCE.min(len-1)`, `:10`); the score is that distance
(all-segments-exact scores 0), lowest score wins, earliest candidate breaks a
tie. Unqualified input keeps the flat path untouched.

**Same arity only** is deliberate: `a::b` and `a::b::c` are structurally
different names, not a typo of each other, and admitting arity edits would start
proposing a *different depth of config* as a spelling fix — the kind of guess the
module's doc comment promises not to make. One-segment-wrong is exactly today's
rule at n=2, so the existing two-segment behaviour and its locks are unchanged
**by construction**: this is a generalisation, not a re-decision. The
"a wild typo earns no guess" promise survives because the bound stays per
segment and is never loosened globally.

### §5 — the dashboard nests: one indent level per segment

The tree gains depth. Stated concretely, so the render change does not re-decide
it:

- **`VisibleRow::Group` gains `depth: usize`**, and its `name` becomes the
  **full path** (`a::b`) while the row *displays* the last segment only. The
  struct stays `Copy`, so the ~40 use sites keep compiling.
- **`build_rows`** (`model.rs:1897`) generalises its linear find-or-create from
  "the group name" to "**each prefix** of the namespace path", emitting a header
  row the first time each prefix is seen. **Group ordering by first member
  stands** (ADR-0066), applied per level.
- **The `#` numbering invariant stands**: global `1..N` over service rows,
  skipping group rows at **every** depth. This is the one thing the render must
  not bend — it is what makes a number a stable handle for an operator key.
- **Connectors are per level**: the existing `TREE_CONNECTOR_*` glyphs, one
  indent unit per additional segment. The width comes out of the `Service`
  column's flex budget (ADR-0070 §6) — the visible cost of §1's unbounded depth.
- **Collapse keys become the full path.** Collapsing `a` hides its entire
  subtree, descendant group rows included; a descendant's own expanded state is
  remembered but only visible while its ancestors are expanded, which the
  existing absent-⇒-collapsed default (`is_collapsed`, `model.rs:1433`) already
  gives for free.
- **Rollup is transitive.** `group_rollup(path)` (`:2006`) folds every card whose
  namespace is `path` **or a descendant** of it
  (`c.group == path || c.group.starts_with("{path}::")`), replacing today's exact
  equality — a collapsed header must summarise everything it hides. The header's
  `members` count is likewise the **transitive service count**, so count and
  rollup agree and both describe exactly what collapse conceals.
- **Ancestor-path stripping** needs no change for services: `displayed_name`
  (`layout.rs:744`) strips `card.group + "::"`, and `card.group` is the full
  parent path, so a service row already shows its bare leaf name. A group header
  strips its own ancestors the same way, showing its last segment.
- **Operator fan-out is transitive too**: `s`/`x`/`t`/`r` on a group row act on
  every **descendant** service that can take the op — the same member set as the
  rollup — and ADR-0066's confirm modal reports that transitive count. `o`/`i`
  stay inert on a group row.

**Rejected: a flattened `a::b` header** (nest the data, draw one bucket deep).
It keeps the render one bucket deep in spirit: a shared parent namespace gets no
row, no rollup and no collapse, so it reintroduces the very premise ADR-0072 §6
used to forbid nesting. **Rejected: nesting the data but capping the indent** at
some depth — it makes two adjacent rows at different depths draw identically,
which is a worse failure than a narrow name column, because it is silent.

**Amendment (2026-08-05) — the header draws no count.** The `members` count above
stays exactly as decided — transitive, agreeing with the rollup, with
`selected_targets()` and with the fan-out — but it is no longer **rendered** on
the header row. A per-level parenthesized suffix is precisely what unbounded
depth makes redundant: `ops (1)` → `db (1)` → `backup (1)` over one leaf restates
once per level what the row beneath already shows, while spending `Service`-column
width at every depth (the very flex budget §5's connector bullet names as
nesting's visible cost). The count now speaks once, from the list footer, worded,
while the header is selected. See
[ADR-0066](0066-service-groups-and-tree-view.md)'s amendment of the same date;
§6's landing-plan bullet below records the original decision and stands as
history.

**Amendment (2026-08-11) — and the footer's word goes with it.** The list footer
stopped naming its selection, so the worded count above is gone too and *no* list
surface draws a number. The count still speaks where it decides something: the
confirm modal titles a group operation with its blast radius. Again the `members`
count itself is untouched — transitive, agreeing with the rollup, with
`selected_targets()` and with the fan-out.

## Landing plan (§6)

Five steps. Each is independently shippable and leaves the tree green.

1. **Parse n segments.** `split_namespace` (`cursor.rs:251`) accepts N non-empty
   identifier segments and `Def.namespace` becomes the full parent path; the
   arity arm of `MalformedName` and its lock (`cursor.rs:511`) go, while the
   shape arms and ADR-0072 §9's quoted-name lock (`:483`) stay. Nothing else
   reads depth, so the tree stays green: an `a::b::c` service simply buckets
   under a flat header literally named `a::b` until step 5.
2. **The resolution walk** (§2). `local_first` (`consts.rs:246`) becomes a prefix
   walk, with `resolve.rs`/`validate.rs`'s scope chain following; `as_ref_name`
   (`consts.rs:1212`) and `classify_ns` (`:588`) drop their one-optional-segment
   cap so `@a::b::NAME` and `@{a::b::MAP:key}` scan.
3. **`UnknownNamespace` reports the first unresolvable prefix** (§3), and the
   candidate set becomes the children of the longest existing prefix.
4. **Segment-wise suggestion generalised to n** (§4), wired into step 3's
   diagnostic.
5. **The nested render** (§5): `depth` on `VisibleRow::Group`, prefix-wise
   `build_rows`, full-path collapse keys, transitive rollup, member count and
   fan-out, per-level connectors.

Steps 1–4 are pure widenings — inputs that faulted now load — and step 5 changes
only how a name that could not previously exist is drawn. **No step in this plan
is breaking**, so ADR-0072's additive-before-removal ordering rule is satisfied
outright rather than by careful sequencing; it is stated here explicitly instead
of left implied, because the constraint is real and its being vacuous is a
property worth recording.

Docs ride the step that changes the behaviour they describe:
`docs/configuration.md` and `llms.txt` are touched by step 2 (the reference forms
and the walk) and step 5 (the dashboard). Neither is touched by this record,
which describes behaviour that does not exist yet.

**Step 5 is the expensive one by far**, and deliberately both last and single:
splitting it would leave the tree with a half-nested render, which is worse than
either end state. If it proves too large, the seam to split on
is **data** (`depth` plus prefix-wise `build_rows`, still drawn flat) versus
**drawing** (indent, connectors, transitive rollup and fan-out) — named here so
the follow-up change does not have to find it.

## Prerequisite, stated as a dependency

Scope-aware const/map lookup has **landed** (`local_first`, `consts.rs:246`, shipped in `0e109cd`), completing
ADR-0072's landing plan. This record **assumes** it rather than deciding
anything about it, and takes no position on its design. It is named for one
reason: it is why §2 is a small change. Without it there would be no one-level
chain for the walk to generalise from, and §2 would have had to invent the seam
as well as the rule.

## Amends [ADR-0072](0072-namespaced-top-level-names.md) §6

ADR-0072's `Status:` line is updated to point here. What falls and what stands,
named exactly so neither record has to be read for the other's content:

**Falls** — §6 in its entirety: the one-level rule, and `a::b::c` as a hard
parse fault. Its three reasons are answered in order. *The render is one bucket
deep* — true when written, and answered by §5, which makes it n deep. *§3's
lookup is a two-entry chain by construction* — answered by §2, which generalises
that construction to a prefix walk whose depth-1 case is the two-entry chain
unchanged. *One level is the reversible choice* — not refuted but **paid**: §1
records that unbounded is the irreversible direction and takes it knowingly. The
`Arbitrary nesting (a::b::c)` bullet in ADR-0072's *Alternatives rejected* is
reversed with it.

**Stands** — everything else in ADR-0072:

- **§1**, the `::` separator and the total ordering rule (`::` matched first; a
  reserved single-colon prefix or a map split recognised only on a colon that is
  not part of a `::` pair). Nesting adds more `::` pairs; it does not touch the
  rule that disambiguates them.
- **§2**, the whole-atom reference rule — `@a::b::NAME/x` stays a literal word,
  exactly as `@NAME/x` is. Nesting widens what an atom may *be*, never where a
  reference may *end*. Only §2's parenthetical "one optional segment" clause
  falls, as part of §6.
- **§3**, local-first-then-global as the **shape** of resolution, now n deep, and
  its capture note, now generalised in §2.
- **§4/§5**, bare-is-global and the top-level peer row for an un-namespaced
  service. A bare name is still the global namespace; there is simply more
  between it and the deepest leaf.
- **§7**, the hard removal of `group` with no remembered keyword.
- **§8**, the `UnknownNamespace` variant and segment-wise suggestion — refined in
  §3 and §4 here, not replaced: the variant's fields and message are untouched.
- **§9**, the `map` and quoted-name edge cases. `@{a::b::MAP:key}` is §1's
  ordering rule applied twice, and a quoted `"a::b::c"` remains a **literal name
  in the global namespace** — which, now that the bare form is legal, is the only
  reason that lock (`cursor.rs:483`) still has teeth. It matters more after this
  record than before it.

## Consequences

- **The cap is spent.** After step 1, a config may contain a name of any depth,
  and imposing a limit afterwards rejects configs that loaded — a break, not a
  migration, under ADR-0069. This is the price of §1 and it is paid on purpose;
  the only mitigation is §5's self-limiting indentation, which makes depth
  expensive to *read* long before it is expensive to *parse*.
- **Shadowing gets longer, not different.** A name defined at any level captures
  unqualified references beneath it, hiding every outer definition of that name;
  the shadow remains total because no outer scope has a spelling. The chain a
  reader must hold in their head is now as deep as their nesting rather than two.
  ADR-0072's `@::X` escape stays the recorded, still-reversible answer.
- **A sibling is spelled in full.** §2's absolute-qualified rule will surprise
  someone who writes `sib::X` from inside `a::b::c` and gets an
  `UnknownNamespace` for a root `sib` they never defined. Accepted for
  unambiguity; relative qualified resolution remains additively available later.
- **The `Service` column pays for depth.** Every level costs an indent unit from
  the flex budget ADR-0070 §6 moved there. Deeply nested boards will truncate
  names sooner. That is the intended feedback loop, not a defect to fix by
  capping the indent (§5).
- **The nesting is invisible to headless surfaces.** `afkd status` stays flat and
  prints full paths; nothing in this record changes the wire beyond what a longer
  `group` string already carries.

## Alternatives rejected

- **A fixed depth cap (2, or 3)** — arbitrary at any N, and reached by the same
  reasoning that produced N=1, so it schedules this change again at a bigger
  number. Rejected in §1 with its cost recorded, because a reader may
  legitimately prefer it.
- **Innermost-then-global resolution**, skipping intermediate namespaces — makes
  every intermediate namespace a dead holder and leaves the global namespace as
  the only useful place for a shared value (§2).
- **Relative qualified references** (`b::X` inside `a` meaning `a::b::X`) — makes
  a qualified name's meaning depend on where it is written and makes the
  unknown-namespace diagnostic ambiguous. Rejected *for now*, and additive later
  (§2).
- **Reporting the bare failing segment**, or the whole reference, in
  `UnknownNamespace` — the first is ambiguous about which level failed, the
  second blames segments that exist (§3).
- **Arity-crossing suggestions** (`a::b` for `a::b::c`) — proposes a different
  depth of config as a spelling fix (§4).
- **A flattened `a::b` header, or a capped indent** — the first keeps the render
  one bucket deep in spirit and denies a shared parent its rollup; the second
  draws different depths identically (§5).

## Relates / builds on

- **[ADR-0072](0072-namespaced-top-level-names.md)** — amended in §6; see
  *Amends* above for the exact split. Everything else in it stands.
- **[ADR-0066](0066-service-groups-and-tree-view.md)** — supplies the tree §5
  deepens: first-member group ordering, the `#`-numbering invariant, the
  `TREE_CONNECTOR_*` glyphs, per-session collapse, operator fan-out and its
  confirm modal.
- **[ADR-0069](0069-no-backward-compat-before-1.0.md)** — why §1's unbounded
  choice is irreversible: a later cap would reject configs that load, with no
  migration on offer.
- **[ADR-0070](0070-next-column-supersedes-activity-sparkline.md) §6** — the
  `Service` column's flex budget, out of which §5's per-level indent is paid.
- **[ADR-0051](0051-config-dsl-named-constants.md)** /
  **[ADR-0061](0061-config-dsl-map-foreach.md)** — the const and map constructs
  whose lookup §2's walk widens.

## Non-goals

The implementation of any of the above; relative qualified references; the
leading-`::` global escape (`@::X`); importing or aliasing a namespace (`use
a::b` / `a::b as ab`); per-namespace icons or colours; namespacing anything that
is not a top-level definition; and any headless surface for nesting (`afkd
status` stays flat). Each is future work, named here only so a sibling change does
not read it into this record's scope.

---

## Amendment (2026-09-10) — every rung of the walk folds case

[ADR-0072's 2026-09-10 amendment](0072-namespaced-top-level-names.md) makes a name's
identity case-insensitive. This record's walk is where that shows: §2's outward resolution
compares each rung of `scope_chain` against the declared namespaces, and §3's
`first_unknown_prefix` asks a membership oracle per prefix — both now fold, so an
unqualified `@NAME` inside `service Afkd::Develop` reaches `const afkd::PROMPTS`, and
`is_under` names a node in either spelling.

§4's segment-wise suggestion folds its **scoring input** too, not only the parent test:
`suggest::nearest` tolerates exactly one differing segment, so a blamed `Afkd::typo` scored
raw against a declared `afkd::coder` differs in two and would earn no hint at all. The
winner is mapped back to its **declared literal**, so did-you-mean still offers a spelling
the operator can paste.

Depth is not otherwise touched: nesting stays uncapped, a qualified reference stays
absolute, and the arity rule stands. The new `NamespaceCaseConflict` fault is raised at the
**first** rung where two definitions disagree, so a `a::B::c` beside a `a::b::c` blames
`a::B`/`a::b` once rather than once per depth.
