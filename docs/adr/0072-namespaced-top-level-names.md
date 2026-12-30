# ADR-0072 — Namespaced top-level names (`ns::name`), and the retirement of `group`

Status: accepted; **implemented**; **amended by
[ADR-0073](0073-n-level-namespaces.md)** (§6 falls: names nest n levels, `a::b::c` is
legal; the separator, the reference forms, local-first resolution, bare-is-global, the
`group` removal and the diagnostics all stand). 2026-07-20. Every top-level name in
the DSL — `service`, `agent`, `workflow`, `sandbox`, `const`, `map` — lives in one
flat global namespace, so a fragment hand-prefixes its definitions to stay
collision-free (`webshop_builder`, `webshop_critic`, `webshop_sandbox`,
`WEBSHOP_PROMPTS`). The prefix *is* the namespace, spelled by hand at every definition
and every reference, enforced by nothing. This record decides the shape of a real one:
**`service foo::bosse` defines `bosse` in namespace `foo`, referenced as
`foo::bosse`** — and, for a service, **the namespace becomes the dashboard group**,
retiring the `group` key of [ADR-0066](0066-service-groups-and-tree-view.md). It
**supersedes in part** ADR-0066 (the `group` key, the `.conf`-basename default and the
`group none` sentinel; the tree render itself stands). **This was a design-only record
at authoring** — the ADR came first, the implementation later (`ns::name` ships — the
dashboard buckets a service by its namespace), so the "design-only" framing above
describes the record, not the feature.

This is a **design-only** record, on the precedent of ADR-0066 and
[ADR-0063](0063-log-lines-on-the-control-wire.md): it fixes the semantics so the
sibling changes in the *Landing plan* below can each land a piece without
re-deciding the shape. **No code, config, or test ships with this ADR.** The
implementation surface is wide — name parsing at six definition sites,
`resolve.rs`, `validate.rs`, `consts.rs`, `error.rs`, `semantic.rs`, plus the
`group` field on the wire and in the TUI — and it splits badly while the
semantics are open.

Scope: the separator, the const-reference form, resolution order, bare-name
semantics, the `group none` replacement, nesting depth, migration posture,
diagnostics, and the order the pieces land in. Everything it decides is a
decision *about* code, not code.

---

## Context

**The flat namespace.** All six named top-level constructs are parsed through
one helper, `expect_name` (`crates/config/src/cursor.rs:184`), at six sites:
`const` (`crates/config/src/grammar.rs:907`), `map` (`:930`), `workflow`
(`:1031`), `service` (`:1039`), `sandbox` (`:1352`) and `agent` (`:1430`). The
name it returns is the whole identity: two `include`d fragments that both define
`builder` are a `DuplicateDefinition`, whatever they mean by it. The workaround in
its mature form is a hand-written prefix — `webshop_builder`,
`webshop_critic`, `webshop_sandbox`, `WEBSHOP_PROMPTS` — a naming convention
doing a scoping job.

**The second spelling of the same idea.** ADR-0066 gave every service a `group`:
a render-time dashboard bucket, defaulting to the basename of the defining
`.conf` and overridable with `group "<name>"` (`grammar.rs:155` in the service
property table, parsed at `:1215`, carried as the three-state `RawGroup`
`:473`/`:527`). So a fragment that hand-prefixes `webshop_*` *and* sets
`group "webshop"` says the same thing twice, in two mechanisms, which can drift.
The namespace and the bucket are the same fact.

**What already works in our favour.** `:` is **not** a token boundary —
`is_token_boundary` (`crates/config/src/lexer.rs:229`) is
`c.is_whitespace() || matches!(c, '{' | '}' | '"' | '#' | ',' | ';' | '(' | ')')`
— so `foo::bosse` already arrives at the parser as a single `Word`. Nothing in
the lexer needs to change; the split belongs at name-parse time.

**What does not.** A const reference is a **whole atom** matching `@` plus
`[A-Za-z_][A-Za-z0-9_]*` (`as_ref_name`, `crates/config/src/consts.rs:800`), so
`@foo::NAME` does not scan today — it is an ordinary literal word. And the brace
form `@{…}` already reserves the single colon three ways: `env:`
(`consts.rs:221`), `run:` (`:230`, ADR-0064) and any user `map` name, split on
the **first** `:` by `classify_map` (`:379`). The comment at `consts.rs:219`
records the invariant that makes those safe today — "a const name may not
contain `:`". This ADR breaks that invariant deliberately, so the colon rules
have to be restated precisely; that is §1 and §2.

## Decision

### §1 — the separator is `::`, matched before any single colon

A namespaced name is written `ns::name`, with a **doubled** colon.

The lexer needs no change: per `lexer.rs:229` above, `foo::bosse` is already one
`Word`, and so is `@{foo::BAR}`'s interior. The split happens where names are
interpreted — `expect_name`'s callers and `consts.rs` — not where they are
tokenized.

The doubled colon is chosen precisely because the **single** colon is spoken
for, three times over, inside `@{…}`: `env:VAR`, `run:key`, and `MAP:key`. The
rule that keeps the two disjoint, and which every implementing change must
honour:

> A `::` pair is matched **first**. A reserved single-colon prefix (`env:`,
> `run:`) and a map split (`classify_map`) are recognised only on a colon that
> is **not** part of a `::` pair.

Consequences of that one rule, stated so no change has to re-derive them:

- `@{env::X}` is a const `X` in namespace `env` — **never** an environment
  lookup. `env` is a legal namespace name; the reserved word is the *form*
  `env:`, not the identifier.
- `@{foo::BAR}` never reaches `classify_map` (`consts.rs:379`), so a map named
  `foo` cannot shadow namespace `foo`, and the first-`:` split is untouched for
  every existing input.
- `@{ns::MAP:key}` is the namespaced-map form: `::` splits the namespace off
  first, the remaining single `:` splits map from key, in that order. See §9.
- `@run` without a colon stays an ordinary const reference; the lock at
  `consts.rs:1672` (`a_bare_at_run_without_a_colon_is_an_ordinary_const_ref`)
  keeps its meaning unchanged.

**Rejected: single `:`** (`foo:bosse`). It collides head-on with all three
reserved forms — `@{env:VAR}` would be ambiguous with a const `VAR` in namespace
`env`, resolvable only by a precedence rule that silently changes what existing
configs mean. **Rejected: `.`** (`foo.bosse`). Group names today are `.conf`
basenames (`lunchbox.conf`), so `.` is already load-bearing *inside* the values
being namespaced, and it reads as a path or a field access in every value slot.
**Rejected: `/`** (`foo/bosse`). Path-shaped, in a DSL full of paths; and
`as_ref_name` already treats `@NAME/x` as a glued literal, so a `/` separator
would have to un-decide that.

### §2 — the const reference form

A namespaced const is referenced at the same two positions a bare const is
today, spelled the same way in both:

- bare-atom position: **`@foo::NAME`**
- brace position: **`@{foo::NAME}`**

`consts.rs` must accept, as a **whole atom**, the grammar

```
ref  := "@" qname
qname := IDENT ( "::" IDENT )?
IDENT := [A-Za-z_][A-Za-z0-9_]*
```

where `IDENT` is exactly today's identifier (`as_ref_name`,
`consts.rs:800`). Two properties of the current scanner are **kept**:

- **Whole-atom, still.** `@foo::NAME/x` is a literal word, not a reference,
  exactly as `@NAME/x` is today. Namespacing widens what an atom may *be*, never
  where a reference may *end*.
- **One optional segment.** `@a::b::c` does not scan as a reference (§6 makes
  the same call at definition sites, where it is a hard fault).

In brace position the classification order is `::` first, single `:` second, per
§1. An unclosed or empty segment (`@::X`, `@foo::`, `@foo::`) is not a
reference by the grammar above and therefore stays a literal atom — the existing
non-match behaviour, not a new fault. Concretely: `@::X`, `@foo::`, `@foo::9x`
and `@a::b::c` are all literal words.

### §3 — resolution is local-first, then global; no third scope

An **unqualified** reference appearing inside a namespaced definition resolves
in the **defining namespace first**, then falls back to the **global**
namespace. A **qualified** reference (`ns::name`) resolves in exactly that
namespace, and never falls back.

The reasoning is that the alternative makes the feature ceremonial. Under strict
full qualification, today's `service webshop_builder` referencing
`@WEBSHOP_PROMPTS` becomes `service webshop::builder` referencing
`@webshop::PROMPTS` — the same characters typed at the same place, with the
prefix now enforced but no longer *saved*. The entire ergonomic win is that a
fragment's own names are reachable by their short name from inside the fragment.
The global fallback is what keeps genuinely shared consts (a `HOME`, a
`RUNS_ROOT`) usable unqualified from inside any namespace, so namespacing one
fragment does not force it to re-qualify everything it borrows.

The chain is exactly two deep, by construction — local, then global — which is
also what makes §6's one-level rule coherent.

The accepted cost is **capture**: adding `webshop::X` to a namespace silently
takes over references to a global `X` from inside that namespace. This is the
ordinary lexical-scoping bargain, over a chain short enough to read at a glance,
and it is named in *Consequences* so a later change does not file it as a bug.

### §4 — a bare name is global, and an un-namespaced service renders at the top level

A name with **no `::`** belongs to the single unnamed **global** namespace.

Explicitly **not** an implicit per-file namespace. That alternative is tempting
(it would namespace every existing fragment for free) and wrong twice over:
renaming a `.conf`, or splicing it through a different `include`, would change
name *resolution* rather than just provenance; and it would break every existing
cross-file reference in the same instant, which the *Landing plan*'s
additive-before-removal rule forbids.

For the dashboard, the namespace **is** the group. So a service with no
namespace has no bucket, and draws at the **top level** of the tree — a peer row
of the group headers, which is precisely the render ADR-0066's 2026-07-15
amendment already specified for `group none` (chevron-indented so its icon
shares the group-icon column; still `#`-numbered; collapse keys inert). Nothing
about the tree render changes; only what *feeds* it does.

The `.conf`-basename default is **retired** along with `group`. Keeping it would
reintroduce the exact drift being removed: `service bar::baz` written in
`foo.conf` would have two answers for its bucket, and a rule would have to pick.
The visible cost — dashboards flatten until services are namespaced — is real,
lands only at the removal step, and is recorded in *Consequences*.

### §5 — `group none`'s replacement is simply a bare name

"Render at the top level, in no bucket" is expressed by **not namespacing the
service**. There is no replacement sentinel: `group`, `RawGroup`'s three states
(`grammar.rs:473`) and the parse-time bare-word `none` (`:1226`) are all deleted
together.

This cannot contradict §4 because it *is* §4, read from the other end: bare ⇒
global namespace ⇒ no bucket ⇒ top-level row. The two criteria have one rule
between them, which is the point — ADR-0066 needed a sentinel only because the
basename default made "no group" otherwise unsayable.

This supersedes ADR-0066's 2026-07-15 amendment in its *mechanism* while keeping
its *render*: the "at most one group" relaxation stands, the top-level peer-row
drawing stands, the quoted-vs-bare `none` distinction disappears with the key
that needed it.

### §6 — exactly one level; `a::b::c` is a hard fault

A name has at most one `::`. `a::b::c` faults at parse time, at the definition
site, with the same shape as any other malformed name.

Three reasons, in order of weight. **The render is one bucket deep** — ADR-0066's
tree is group → service, and nothing in it draws a group inside a group, so a
second namespace level would have no rendering and would have to be flattened or
ignored at display time. **§3's lookup is a two-entry chain by construction**;
nesting would turn one resolution rule into a walk, with its own shadowing
questions, for no demonstrated need. And **one level is the reversible choice**:
permitting `a::b::c` later is purely additive, while revoking it after configs
depend on it is not.

**Amended by [ADR-0073](0073-n-level-namespaces.md) (2026-07-21): this section
falls in full.** Names nest to any depth; the first two reasons above are
answered (the render nests, the lookup becomes a prefix walk whose depth-1 case
is this chain unchanged) and the third is paid knowingly. Nothing else in this
record is affected.

### §7 — hard removal of `group`, with no remembered keyword

`group` is **deleted**, not deprecated. After the removal step it faults through
the ordinary path as `UnknownProperty` (`crates/config/src/error.rs:154`) from
the service property table (`grammar.rs:155`), and `suggest::nearest` offers
nothing for it, because no surviving service property is within two edits of
`group`. That silence is correct, not a gap.

This is [ADR-0069](0069-no-backward-compat-before-1.0.md) applied literally: "a
removed keyword is removed: the parser does not remember it in order to be
helpful about it." The standing regression lock for exactly this posture is
`worktree_keyword_now_faults_as_an_unknown_step` (`grammar.rs:3940`), which
asserts a removed spelling gets no migration hint.

**There is no did-you-mean table to extend.** ADR-0069 listed `RENAMED_STEPS` as
offender 4 (a hand-maintained table of former spellings, "a memory of the past
dressed up as a hint") and the removal has landed — no `RENAMED` symbol remains
anywhere under `crates/`. Reintroducing the pattern for `group` would be a
regression against that rule. The removal is a hard break, not a deprecation
window, and it gets no hint.

**The migration scope.** There are 85 `.conf` files in the tree and **none of
them uses a `group` property** (the word appears only in three comments and in
the `group_collapse` *key name* in `keys.conf`). The real blast radius of the
removal step is:

- `docs/configuration.md` (the `group` row in the service-property table and its
  prose section),
- `llms.txt` (same two places; guarded by `crates/cli/tests/llms_txt.rs`),
- `crates/cli/tests/e2e_top.rs` (the drives that assert grouped rendering),
- `proto.rs` / `tui/model.rs` (the `group` field, renamed to the namespace it now
  carries).

A user's own config that still sets `group` is handled by **ordering, not by a
shim**: landing-plan steps 1–5 make namespaces work *while `group` still parses*,
so such a config converts first and the removal step lands against configs that
no longer need it.

### §8 — diagnostics: `UnknownNamespace`, and segment-wise suggestion

**The error.** A new variant, shaped on the existing `UnknownProperty` /
`UnknownStep` family (`error.rs:154` / `:134`) so it inherits their rendering
without new plumbing:

```rust
ConfigError::UnknownNamespace {
    kind: &'static str,      // "service" | "agent" | "workflow" | "sandbox" | "const" | "map"
    name: String,            // the bare name after the `::`
    namespace: String,       // the namespace that does not exist
    line: usize,
    suggestion: Option<String>,
}
```

Subject + context + line + optional did-you-mean is exactly the family's shape,
so the variant slots into the existing `card_message` / `fix_note` /
`suggestion()` / `line()` match arms rather than adding a rendering path. It
fires when the *namespace* is unknown; a known namespace missing the *name* keeps
today's undefined-name fault for that construct, with the qualified spelling in
its subject.

**The suggestion.** `suggest::nearest` (`crates/config/src/suggest.rs:17`) bounds
the edit distance at `MAX_DISTANCE.min(input.chars().count() - 1)` (`:10`,
`:21`). Its behaviour on qualified input, stated precisely:

- **Qualified input against a bare candidate list**: the distance is at least
  `len(ns) + 2` (the namespace plus the separator must be deleted), which
  exceeds the bound of 2 for every non-empty namespace. It can **never** fire.
  This is the case that matters.
- **Qualified input against qualified candidates**: a one-character typo in a
  single segment (`fooo::bosse` vs `foo::bosse`) is distance 1 and **does** fire
  today. Two typos split across both segments (`fooo::bossse`) is distance 2 and
  also fires; three does not, where per-segment reasoning would still recognise
  it.

So the fix is **segment-wise comparison**, not a loosened global bound (which
would start suggesting wildly unrelated names for long inputs): split input and
candidate on `::`, apply today's bound **per segment**, and offer a candidate
only when **one segment matches exactly and the other is within bound**. That
keeps the "a wild typo earns no guess" promise the module's doc comment makes,
gives `foo::bose` → `foo::bosse` and `fo::bosse` → `foo::bosse`, and refuses to
guess when both halves are wrong. Unqualified input keeps today's behaviour
exactly.

### §9 — `map`, and quoted names (edge cases the shape must answer)

Two consequences of the six-site inventory in *Context* that the decisions above
would otherwise leave open.

**`map` is a named top-level construct too** (`grammar.rs:930`). It is
namespaced like the rest —
`map foo::COLORS { … }` — and this is precisely where §1's ordering rule earns
its keep, because a map reference already contains a single colon. The reference
form is **`@{foo::COLORS:key}`**: `::` splits the namespace off first, then the
surviving single `:` splits map from key, exactly the two-step §1 mandates. A
bare `@{COLORS:key}` resolves by §3 (local namespace first, then global). Step 3
of the landing plan owns this; it is called out here so it is not discovered
mid-implementation.

**A quoted name is not a namespace.** `expect_name` (`cursor.rs:184`) accepts a
quoted `Str` as well as a bare `Word` — the widening ADR-0061 §8's
`service "@{repo}"` relies on. `service "foo::bosse"` therefore defines a
service whose **literal name** contains a colon pair, in the global namespace;
the `::` split applies to the **bare-word** form only. This mirrors ADR-0066's
`group none` / `group "none"` precedent — quotedness is load-bearing at exactly
the seams where a parse-time decision must not be reachable by interpolation —
and it means an `@{env:NS}` value can never silently move a definition into a
namespace.

## Landing plan

Each step is independently shippable and leaves the tree green. **Every additive
step lands before the removal**, so no existing config breaks mid-sequence.

1. **Parse `ns::name` at the six definition sites.** `const`, `map`, `workflow`,
   `service`, `sandbox`, `agent` (`grammar.rs:907`/`:930`/`:1031`/`:1039`/
   `:1352`/`:1430`) split a bare-word name on `::`; the one-level check of §6 and
   its fault land here; the quoted-name rule of §9 is locked by a test. Names
   still resolve exactly as today — this step only *records* the namespace.
2. **Qualified lookup** in `resolve.rs` / `validate.rs`: local-first with global
   fallback (§3), plus `ConfigError::UnknownNamespace` (§8).
3. **`consts.rs` accepts `@ns::NAME` and `@{ns::NAME}`** (§2), with the
   `::`-before-`:` classification order and the reserved-prefix rule of §1, and
   the `@{ns::MAP:key}` form of §9.
4. **`suggest::nearest` gains segment-wise comparison** (§8), wired into the
   diagnostics from steps 2 and 3.
5. **A service's namespace becomes its dashboard group.** `group` still parses
   and still wins where present, so nothing breaks: this is the change that lets
   a config convert ahead of the break.
6. **Removal** ([ADR-0069](0069-no-backward-compat-before-1.0.md)): delete
   `group`, `RawGroup`, the `none` sentinel and the `.conf`-basename default;
   update `proto.rs` / `tui/model.rs`, `docs/configuration.md`, `llms.txt` and
   `e2e_top.rs` — all in one commit, per §7.

## Amends [ADR-0066](0066-service-groups-and-tree-view.md)

ADR-0066's `Status:` line is updated to point here. What falls and what stands,
named exactly so neither record has to be read for the other's content:

**Superseded** — the `group "<name>"` DSL key and its interpolation; the
default-group-is-the-`.conf`-basename rule (and with it the collision-merge rule
and the deliberate retention of the `.conf` suffix, which existed only to make
that merge unlikely); the 2026-07-15 amendment's `group none` sentinel and its
quoted-vs-bare parse (§5); the already-superseded `(ungrouped)` bucket stays
dead.

**Stands** — the collapsible tree and its single render path (no flat-list
degrade mode); group ordering by first member; the 📜/📦 icons, now keyed on
namespaced-vs-not rather than file-derived-vs-custom; the state-badge and rollup
rules; the **`#` numbering invariant** (global 1..N over services, skipping group
rows); per-session client-side collapse state; the key bindings and the `l → o`
rebind; operator-key fan-out; the top-level peer-row render the 2026-07-15
amendment specified, which §4 now reaches by a different route.

**Carried over, renamed** — *group-as-identity*. `Service::strip_spans`
(`crates/config/src/semantic.rs:171`, comment at `:184`) leaves `group` intact
rather than erasing it the way `Sandbox::strip_spans` erases `file`, so a
regrouped running service is marked stale (`*`). That call survives verbatim as
**namespace-as-identity**: the namespace is UI-visible for exactly the reason the
group was, so it keeps its non-span treatment under the new source. The reversal
path ADR-0066 recorded (a one-line `strip_spans` flip plus an amendment) is
unchanged.

## Consequences

- **The design is additive until step 6.** Steps 1–5 add a mechanism beside
  `group`; only the last step removes anything, so a config in use is never
  broken mid-sequence.
- **Local-first resolution can capture, and the shadow is total.** Adding
  `ns::X` silently redirects unqualified `X` references *inside* `ns` away from a
  global `X` (§3), and because the global namespace has no name, there is no way
  to spell "the global `X`" from inside `ns` — the fix is to rename one of them.
  Accepted deliberately as the price of the feature not being ceremonial, over a
  scope chain two entries deep. The reversible escape, if the sharp edge ever
  draws blood, is a leading-`::` form (`@::X` = "the global `X`"), which §2's
  grammar currently makes a literal atom and which could be added without
  changing anything decided here.
- **Dashboards flatten at step 6.** Every service that relied on the
  `.conf`-basename default draws at the top level until it is namespaced. This is
  the load-bearing bet of §4, and it is visible to the operator on the first run
  after the removal. The reversal — restore the basename default for bare names —
  is one lowering line and an amendment to this record.
- **One fact, one spelling.** After step 6 a fragment declares its namespace once
  per definition, and the dashboard bucket cannot drift from it, because there is
  no second place to write it.
- **The colon is now two-tiered.** `::` means namespace, a lone `:` means
  `env`/`run`/map. That is a real increase in what a reader must know about
  `@{…}`, mitigated only by the ordering rule being total and stated once (§1).

## Alternatives rejected

- **Single `:` as the separator** — collides with all three reserved `@{…}`
  forms; disambiguating would change the meaning of existing configs (§1).
- **`.` or `/` as the separator** — both are already load-bearing inside the
  values being namespaced (`.conf` basenames, paths); `/` additionally contradicts
  `as_ref_name`'s glued-atom rule (§1).
- **Strict full qualification everywhere** — makes the feature ceremonial: the
  qualified name is exactly as long as today's hand-written prefix, so nothing is
  saved (§3).
- **Implicit per-file namespaces** — makes resolution depend on file names and
  `include` structure, and breaks every cross-file reference at once (§4).
- **Keeping `group` alongside namespaces** — leaves two spellings of one fact,
  which is the drift this ADR exists to remove; and ADR-0069 forbids the
  deprecation window that would make it temporary (§7).
- **Arbitrary nesting (`a::b::c`)** — no rendering exists for a second level and
  the lookup chain would stop being two-deep; permitting it later is additive
  (§6) — **reversed by [ADR-0073](0073-n-level-namespaces.md)**, which builds
  both the rendering and the walk.
- **A `RENAMED_STEPS`-style hint for `group`** — the table was removed as
  ADR-0069's offender 4; reintroducing it is a regression against that rule
  (§7).

## Relates / builds on

- **[ADR-0066](0066-service-groups-and-tree-view.md)** — superseded in part; see
  *Amends* above for the exact split.
- **[ADR-0069](0069-no-backward-compat-before-1.0.md)** — supplies the hard-removal
  posture of §7 and the refusal of a did-you-mean table.
- **[ADR-0051](0051-config-dsl-named-constants.md)** / **[ADR-0061](0061-config-dsl-map-foreach.md)**
  — the const and map constructs whose reference forms §2 and §9 widen.
- **[ADR-0056](0056-env-var-references-in-config-values.md)** /
  **[ADR-0064](0064-run-fact-references-in-lifecycle-comments.md)** — the `env:` and
  `run:` reserved prefixes §1 must stay disjoint from.
- **[ADR-0028](0028-cold-reload.md)** — the stale/changed comparison that
  namespace-as-identity feeds, unchanged from group-as-identity.
- **[ADR-0060](0060-client-server-split-and-afkd-top.md) §3** — the wire field
  carrying the bucket stays additive and `#[serde(default)]`; step 6 renames it
  without a `PROTO_VERSION` bump.

## Non-goals

The implementation of any of the above; nesting beyond one level; namespacing
anything that is not a top-level definition (service-internal keys, step
keywords, trigger kinds); a per-namespace icon or colour; importing or aliasing a
namespace (`use foo` / `foo as f`); and any headless surface for namespaces
(`afkd status` stays flat). Each is future work, named here only so a sibling
change does not read it into this record's scope.

---

## Amendment (2026-09-10) — a name's identity ignores case

§3 keyed uniqueness on `(namespace, bare)` compared **byte-exact**, so `service
Afkd::Develop` and `service afkd::develop` were two names — two dashboard entries, two run
corpora at `Afkd__Develop/` and `afkd__develop/`, and two branch prefixes. That made a
PascalCase rename a data migration rather than a cosmetic edit, and it made every reference
inside the renamed namespace re-resolve outward (a `const afkd::PROMPTS` stops capturing
`@PROMPTS` the moment the enclosing service becomes `Afkd::Develop`).

Amended: **the uniqueness key is `(fold(namespace), fold(bare))`**, where `fold` is
`str::to_lowercase` — Unicode simple lowercasing, no locale tailoring, no full case folding
(`ß` and `SS` stay distinct) and no normalization (NFC and NFD stay distinct). Every site
that uses a definition, `const` or `map` name as a key or compares two of them folds
through it, and so does the `name_segment` encoding, so the run dir and the branch are
lowercase. Consequences:

- Two definitions whose folded key collides are a `DuplicateDefinition` naming **both**
  authored spellings; the same for two consts, two maps, and a reserved instance name.
- A **namespace** spelled two ways across definitions (`service Afkd::a` beside
  `service afkd::b`) is a new hard fault, `NamespaceCaseConflict` — namespaces are
  implicit, so without it the fold would merge them while §5's tree drew two groups.
- A reference resolves across case and is **stamped** with the declared literal, so the
  engine's byte-exact `find` is untouched (§2's stamping already did the rewriting).
- Definition names are still never rewritten, so the wire, the dashboard and every
  diagnostic keep showing the authored spelling.

§3's *other* collapse is untouched: a namespaced `a::b` and a flat `a__b` still share a run
dir and a branch, because uniqueness is keyed on `(namespace, bare)` on purpose. What must
**not** fold is data, and does not: a `map`'s keys, an environment variable name
(`@{env:NAME}`, `env`/`in_env`, POSIX is case-sensitive), a `@{run:key}` fact, paths, globs
and an agent's `model`. §1's `::`-before-`:` form dispatch is untouched too — `env:` and
`run:` are matched as *forms*, before any fold.

## Amendment (2026-09-28) — the path/ref segment joins with `.`

`name_segment` now writes `::` as `.`, not `__` (lang-design §3.6: a service's run directory and
worktree branch segment are its `pkg.name` identity). `afkd::develop` runs under
`runs/afkd.develop/` and cuts `afkd/run/afkd.develop/<token>`; an n-level `a::b::c` is still
one segment, `a.b.c`, and an instance copy's `.<index>` rides through (`afkd.develop.1`).
`git check-ref-format` accepts `.` inside a component, so the branch stays legal. The
accepted collision moves with it: a namespaced `a::b` and a flat `a.b` now share a run dir
and a branch, where `a::b` and `a__b` did. Identity is untouched — `::` stays in the config,
on the wire and in the dashboard. Existing `__` run directories and branches are not read,
renamed or cleaned up (ADR-0069).
