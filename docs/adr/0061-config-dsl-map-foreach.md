# ADR-0061 — `map` + `foreach`: templated definitions and steps over a keyed map

Status: accepted; **implemented**. Additive — one new **top-level
directive** (`map NAME { … }`), one new **directive usable in two positions**
(`foreach k v… in NAME { … }`, at the top level *and* inside a workflow body), one
new **reference form** (`@{MAP:key}`), plus one new resolve pass, defined by **pure
textual expansion** at resolve time so nothing downstream learns either word. It
shipped as exactly that expansion in `crates/config/src/loops.rs` — the new pass
rewrites `map`/`foreach`/`@{MAP:key}` before anything downstream sees either word.

**Builds on [ADR-0051](0051-config-dsl-named-constants.md)** (the `@`/`@{}`
reference sigil and the **post-merge substitution pass in `resolve.rs`** this one
slots ahead of), **[ADR-0047](0047-service-instances.md)** (the "one authored block
→ N copies by pure textual expansion at lower/resolve time" precedent, which this
record shares),
**[ADR-0056](0056-env-var-references-in-config-values.md)** (the `@{env:NAME}`
namespaced-reference shape that `@{MAP:key}` reuses, and the reference a map value
carries verbatim for the const pass to resolve after expansion),
**[ADR-0007](0007-config-dsl-revision.md)** (the `value := atom+` production a map
row reuses), and **[ADR-0004](0004-config-separation-of-concerns.md)** (the `lex →
grammar → resolve → validate` stages the new pass lands between).

---

## Context

A real afkd config set repeats **whole service blocks**, not just values.
[ADR-0051](0051-config-dsl-named-constants.md) named the repeated *values*
(`const`), but it explicitly left "the `times N { … }` retry skeleton … control
flow / parameterized workflows" out of scope. The gap it left is the one this
record closes: a config that runs the **same three services against N repos**
writes those three blocks out N times, differing only in the repo slug and a
per-repo secret.

Take a config that drives seven repos through three near-identical services each —
an issue trigger, a PR-review trigger, and a webhook doorbell — 21 blocks, ~280
lines (the snippets below are illustrative, labelled as such, exactly as
ADR-0051's before/after was). Every block is byte-identical but for two things: the repo slug and the
doorbell secret. Adding an eighth repo is a 40-line copy-paste with ~10
find-and-replace edits, and a missed edit fails silently (a service pointed at the
wrong repo) or at runtime rather than at load.

`const` cannot express this: a const names *one value*, and there is no scope in
which a name takes a *sequence* of values (ADR-0051 made the const namespace
immutable, global, no-shadowing). What is missing is a way to say "for each of
these rows, stamp out this block."

### Illustrative before / after

Before — one of seven identical trios (abbreviated):

```
service blog {
  work_dir "@{REPOS}/blog"
  trigger gitea { repo "@{OWNER}/blog"; source_label "@{LBL_READY}"; … }
  run { run_workflow handle_issue }
}
service blog_pr   { work_dir "@{REPOS}/blog"; trigger gitea_pr_review { … }; run { run_workflow handle_pr } }
service blog_hook {
  trigger webhook { id "@{env:AFKD_HOOK_BLOG}"; listen "@{HOOK_LISTEN}" }
  init { afkd_trigger blog; afkd_trigger blog_pr }
  run  { afkd_trigger blog; afkd_trigger blog_pr }
}
# … × 7
```

After — the block once, the repos as data:

```
map repos {
  blog              "@{env:AFKD_HOOK_BLOG}"
  api               "@{env:AFKD_HOOK_API}"
  wiki              "@{env:AFKD_HOOK_WIKI}"
  docs-site         "@{env:AFKD_HOOK_DOCS_SITE}"
  image-resizer     "@{env:AFKD_HOOK_IMAGE_RESIZER}"
  url-shortener     "@{env:AFKD_HOOK_URL_SHORTENER}"
  feed-worker       "@{env:AFKD_HOOK_FEED_WORKER}"
}

foreach repo hook in repos {
  service "@{repo}" {
    work_dir "@{REPOS}/@{repo}"
    trigger gitea { repo "@{OWNER}/@{repo}"; source_label "@{LBL_READY}"; … }
    run { run_workflow handle_issue }
  }
  service "@{repo}_pr" {
    work_dir "@{REPOS}/@{repo}"
    trigger gitea_pr_review { repo "@{OWNER}/@{repo}"; … }
    run { run_workflow handle_pr }
  }
  service "@{repo}_hook" {
    trigger webhook { id "@{hook}"; listen "@{HOOK_LISTEN}" }
    init { afkd_trigger "@{repo}"; afkd_trigger "@{repo}_pr" }
    run  { afkd_trigger "@{repo}"; afkd_trigger "@{repo}_pr" }
  }
}
```

~280 lines → ~50, and an eighth repo is one map row.

---

## Decision

The locked decisions, recorded (not relitigated):

### 1. Two directives, both pure textual expansion

`map` and `foreach` are **top-level directives** in the shape of
`const`/`include`/`sparkline_style` — legal at the top level of any file, **not**
members of `DEFINITION_KINDS` (`grammar.rs:67`), recognized by new arms in the
top-level dispatch (`parse_top_level_item`, `grammar.rs:736`). Each emits a new
`Item` variant (`Item::Map`, `Item::ForEach`) alongside the existing `Item::Const`
(`grammar.rs:382`). `foreach` is **additionally** legal inside a workflow body
(decision 4).

Like `instances` (ADR-0047) and `const` (ADR-0051), the feature is defined to be
**exactly** as if the author had hand-written the expanded text: after expansion
the config holds ordinary `Service`/`Workflow`/… values and ordinary `Step`s, and
every consumer — resolve's const pass, validate, reconcile, the supervisor, the
interpreter, the TUI — is completely ignorant that `map`/`foreach` were ever
written. This is the load-bearing decision the rest follow from.

### 2. `map` — a keyed table; key is unique, value is a fixed-arity atom row

```
map NAME {
  <key> <atom> <atom> …      # one entry per line
  <key> <atom> <atom> …
}
```

An entry is read with the **identical `value := atom+` production** every RHS uses
(ADR-0007 §6; the same reader behind `tools Read Edit Bash` and `read_only "/usr"
"/etc/ssl"`) — atoms collected until the statement-terminating newline / `;` / `}`.

**The first atom is the key. It must be unique within the map**; a duplicate key is
a hard load error against the second entry's line. The remaining atoms are the
value.

The key is what makes a `map` a map rather than a bag of tuples, and it is the
right primitive because the body of a `foreach` must derive its definition names
from *something* per-entry or every expansion collides. `map` names that something:
**one entry = one entity.** It also buys the two things a keyless table cannot:
duplicate detection **locally**, against the offending entry's line rather than
downstream as a collision between two computed service names; and a well-defined
lookup (decision 5).

Entry atoms are stored **raw, pre-substitution**, exactly as `const` stores its
atoms (ADR-0051: "`atoms` is the raw, pre-substitution atom sequence"). An entry
may therefore contain `@{env:AFKD_HOOK_BLOG}` (ADR-0056) or `@{OTHER_CONST}`: those
ride through `foreach` expansion as literal text and are resolved by the **later**
const pass (decision 6), never at map-parse time.

### 3. Strict arity — every entry is exactly N atoms; there are no lists

Every entry in a map has **exactly N atoms**, where N is the variable count of the
`foreach` that consumes it. A mismatch — in **either** direction — is a hard load
error naming the offending entry's line. Every loop variable therefore binds
**exactly one atom**.

This is the decision that keeps the positional form coherent, and it was arrived at
by eliminating the alternatives:

- A **multi-atom column** is unrepresentable: if arity is the atom count, there is
  no delimiter that says where one column ends and the next begins. `@NAME` splice
  is therefore a **`const`-only** form, well-defined there because a const has no
  arity constraint.
- A **greedy trailing variable** (`repo`=1 atom, `hook`=1 atom, `tools`=rest) makes
  variable-length lists representable and unambiguous, but it cannot fault a stray
  extra atom — the typo is silently absorbed into the tail. Rejected: catching the
  typo is worth more than the list.
- Consequently **there are no list-valued entries**. Should one ever be needed, the
  additive escape is a delimited list (`reviewer [Read Edit Bash]`), which is one
  atom and therefore preserves strict arity exactly. Not adopted now: no config
  needs it (Out of scope).

There is **no cap on entry count.** Unlike `instances N` (capped at 10 because it
multiplies *concurrency*), a map is **data**; more entries is legitimate. This is
the one deliberate departure from ADR-0047's bounds.

A `map` with **zero entries** is a hard load error (a `foreach` over nothing yields
nothing — almost certainly a mistake). An entry with a **bare key and no value**
(`blog` alone) is likewise a hard error; a set-shaped `map` is deliberately deferred
(Out of scope) rather than falling out of a permissive `atom*`.

### 4. `foreach` — one keyword, two positions, one expansion

```
foreach k v… in NAME { <body> }
```

`foreach` binds one loop variable per atom, **positionally** — the first variable
binds the key, the rest bind the value atoms — and repeats `body` once per entry, in
map order. The variables are bare identifiers with the **same grammar as a const
name**, `[A-Za-z_][A-Za-z0-9_]*` (ADR-0051). `in` is a **soft keyword in operand
position only** — no lexer change, exactly as `self` is reserved only as a lifecycle
operand (ADR-0052) and `@NAME` needs no lexer change (ADR-0051 §4).

`foreach` is legal in **two positions**, and it is the **same directive and the same
expansion pass** in both — only the body's node type differs:

| position | body is | expands to |
|---|---|---|
| top level | `Item`s (definitions) | N definitions, stamped into `raw` |
| inside a workflow body | `Step`s | N steps, spliced inline in place |

```
workflow deploy_all {
  foreach repo hook in repos {
    run_cmd "deploy @{repo}"
  }
}
```

This is possible **because a map is static data**: the entry count is known at load,
so the in-workflow form needs no runtime loop — it is the same clone-and-substitute,
emitting steps instead of definitions. One keyword, one mechanism, two body kinds.

Reserving `foreach` for this (rather than naming the top-level directive `expand` or
`stamp` and leaving `foreach` free) is deliberate: a step-level `foreach` is exactly
what an author would expect the word to mean inside a workflow, and the step
keyword list (`grammar.rs:85`–`:99`) already holds a count-loop (`times`, `:95`), so
the slot is obviously the one a reader reaches for. Faulting `foreach` inside a
workflow as an unknown step keyword — while it parses fine one level up — would be a
gratuitously bad error for a word the language already has.

**`break` binding to a `foreach` is a hard error** (decision 9).

### 5. `@{MAP:key}` — lookup outside a loop

A map is readable outside any `foreach`, with the **namespaced-reference shape
ADR-0056 already established** for `@{env:NAME}`:

```
service probe {
  run { run_cmd "curl @{repos:blog}" }
}
```

`@{MAP:key}` resolves to that entry's value atoms. It is **well-defined precisely
because the key is unique** (decision 2) — this is the second thing the key buys, and
it costs no new syntax family: `env` and a map name are two members of one
namespaced-reference form.

**A `map` named `env` is legal, warns, and shadows the environment namespace.** It is
a bad idea and the warning says so, but it is not banned: reserving the word would be
a second special case, and shadowing is well-defined (map first, then env). This is
the **only** warning in this record — every other fault is a hard error — and it is
the first use of the existing `warning.rs` channel by this feature.

### 6. References inside a `foreach` body — loop vars first, then consts

Inside the body, a loop variable is referenced with the **same `@{var}` sigil as a
const** — one reference syntax to learn. It resolves against a **per-iteration,
lexically-scoped binding**, distinct from the global const namespace, and **falls
through to the const namespace** when the name is not a loop variable:

```
const OWNER marisa

foreach repo hook in repos {
  service "@{repo}" {
    trigger gitea { repo "@{OWNER}/@{repo}" }   # @{repo} = loop var, @{OWNER} = const
  }
}
```

The fallthrough is **forced, not chosen**: without it a `foreach` body could not
reference a const at all, which the motivating config does on nearly every line.

The scoped binding is **why a loop variable does not violate ADR-0051's immutable,
no-shadowing const namespace**: a loop variable legitimately takes N values across N
iterations; it is not a const. To keep the two namespaces from silently overlapping,
a loop variable whose name **equals a defined const** is a hard load error (the same
no-shadowing spirit as ADR-0051), reported against the `foreach` header line.

`@NAME` (bare-atom splice) stays **const-only**, per decision 3: a loop variable is
always exactly one atom, so there is nothing to splice.

### 7. Expansion seam — a new resolve pass, **before** the const pass

Expansion is **pure textual**, at **resolve time**, mirroring ADR-0047's "expand
early, before the vec is finalized." It is a **new pass in `resolve.rs`** (a new
sibling module, `crates/config/src/loops.rs`, beside `consts.rs`), run **after** the
include walk merges every file into one `RawConfig` and **immediately before**
`consts::resolve` (`resolve.rs:126` in the `run` path, `:185` in the
`load_collecting` path). The pipeline becomes:

```
lex → grammar::parse (per file) → resolve (include walk + merge)
    → foreach-expand (NEW)  → consts::resolve  → validate
```

The pass does three things, per authored `foreach`:

1. **Look up the map** by name (undefined → hard error with `suggest::nearest`
   did-you-mean, `suggest.rs:17`, exactly as an undefined const).
2. **Check arity** of every entry against the variable count (mismatch → hard error
   naming the offending entry's line, decision 3).
3. **For each entry, clone the body and substitute** the loop-variable references
   with that entry's raw atoms, then **stamp the cloned definitions into `raw`** as
   if hand-written (the same `stamp_definition` path at `resolve.rs:440`/`:476` that
   already collects `Item::Const` and the sandbox/service/workflow definitions) — or,
   for a workflow-body `foreach`, splice the cloned steps inline.

**A `map` must be declared before it is used.** A `foreach` (or a `@{MAP:key}`
reference) that names a map declared later — in merged order, i.e. after the include
walk has spliced every file in — is a hard error. The pass runs on the merged
`RawConfig` and could resolve a forward reference, but does not: a map is *data* an
author reads top-down, and a config that names a map before the reader has seen its
entries is harder to follow than one that does not.

This was originally a deliberate divergence from `const`, which was order-independent.
That divergence has since closed: a config-body reference to a `const` declared later
in merged order is now a hard `ConstReferencedBeforeDeclared`, the direct analog of
this rule (`a_body_reference_before_its_const_is_rejected`, `consts.rs`; ADR-0051's
amendment note). The **definition** surface stays order-free on both sides — a `const`
may reference a later const, and a `map` value a later const — which is what keeps
mutual-cycle detection intact.

**Order is load-bearing and decided:** `foreach` runs **before** `consts::resolve` so
that (a) an entry's `@{env:…}`/`@{CONST}` atoms are injected as literal text and
resolved once, later, by the single const/env pass — no double resolution, no new env
plumbing; and (b) a body reference like `"@{REPOS}/@{repo}"` has `@{repo}` replaced by
the entry key first, yielding `"@{REPOS}/blog"`, which the const pass then finishes.
The loop pass substitutes **only** the declared loop variables; every other
`@`-reference — including `@{MAP:key}` — is left untouched for the const pass.

### 8. Definition names may be **quoted strings** (the one real grammar change)

`service "@{repo}_pr"` requires a definition name to be readable as a **`Str`
token**, not only a bare `Word`. Today `expect_name` (`cursor.rs:178`) accepts a
`Word` and faults a `Str` as `UnexpectedTopLevel` (asserted at
`expect_name_reads_a_word_and_faults_otherwise`, `cursor.rs:373`). This record
extends the definition-name reader to accept a quoted string — one grammar change,
owned by this record (§8), that a loop body's `service "@{repo}"` needs.

Substitution into the name happens in the **loop pass** (decision 7), not the const
pass: a definition's name is its *identity*, not a "stringly-typed leaf" the ADR-0051
walk visits, so the loop pass explicitly rewrites the cloned definition's name field.
After expansion the name is a final literal (`"blog_pr"`), used for duplicate-name
detection and validate like any authored name.

**No change is needed for the step operands** the body uses:

- `afkd_trigger "@{repo}"` — `parse_lifecycle_target` already accepts `Str` operands
  (`grammar.rs:2054`) and stores `LifecycleTarget::Named(name)`; the loop pass fills
  the string, and validate resolves it against the expanded service set.
- `run_workflow "@{w}"` — already bare-or-quoted (`grammar.rs` test
  `run_workflow_name_bare_equals_quoted`, `:5922`).

The `@{var}`-in-name works because `@{…}` lives inside a **string**, where the lexer
keeps the braces verbatim (ADR-0051 §4: `{` is a token boundary, so `@{…}` is
meaningful *only* inside a string). A bare `service @{repo}_pr` would mis-lex
(`Word("@") LBrace …`) and is therefore **not** a supported spelling — the name must
be quoted, consistent with ADR-0051's string-only interpolation rule.

### 9. `break` inside a `foreach` body

A workflow-body `foreach` expands to N **inline** steps, so a `break` inside it has no
loop to bind to — it would bind to the *enclosing* `times`, silently, which is not
what the author wrote.

**A `break` whose nearest enclosing loop is a `foreach` is a hard load error.** A
`break` inside a `times` that is itself nested in a `foreach` body binds to that
`times` and is unaffected. Giving `foreach` real break semantics is deferred (Out of
scope) rather than guessed at.

### 10. Bounds & validation — static, config-only, against the authored text

Following ADR-0047 §6 (static `validate`, never probing fs/env) and ADR-0051
(duplicate/undefined/arity are hard load errors), the full fault set:

| fault | severity | reported against |
|---|---|---|
| empty `map` (zero entries) | error | the `map` block line |
| bare key, no value | error | the entry's line |
| duplicate key within a `map` | error | the second entry's line |
| entry arity ≠ `foreach` variable count | error | the entry's line |
| duplicate `map` name | error | the second `map` |
| undefined map in a `foreach` (+ `suggest::nearest`) | error | the `foreach` header |
| a `map` used before it is declared (merged order) | error | the `foreach` header / the reference |
| undefined key in `@{MAP:key}` (+ `suggest::nearest`) | error | the reference |
| loop variable shadows a defined const | error | the `foreach` header |
| `break` binding to a `foreach` | error | the `break` step |
| non-definition item in a top-level `foreach` body | error | the body item |
| `map` named `env` (shadows the env namespace) | **warning** | the `map` block line |

**Duplicate expanded names** (two entries whose bodies produce the same definition
name) are caught by the **existing** `ConfigError::DuplicateDefinition`
(`validate.rs`) on the expanded set — exactly as ADR-0047 §Collision leans on the
same guard. Note that key-uniqueness is a **proxy** for name-uniqueness, exact only
when the body derives its names from the key alone; the downstream
`DuplicateDefinition` check therefore stays and is not made redundant.

### 11. Diagnostics report against the authored block, pre-expansion

Mirroring ADR-0047 §7: validation of the templated definitions and steps runs against
the **authored body once**, and any error/warning about an expanded service or step
cites the **one** `foreach` body block (its real source line) plus, where a specific
entry is at fault, that **entry's** line — never the N in-memory copies. Expansion
carries provenance (body-item line + entry line) so a diagnostic is never multiplied
N-fold.

### 12. Composition with `instances`, and the name-slug projection

- **`instances` (ADR-0047) composes cleanly.** An expanded service body may itself
  carry `instances N` — it is an ordinary field. Ordering is decided: **`foreach`
  expands first** (loop pass), **`instances` expands second** (ADR-0047's
  lower/resolve expansion), both before validate. `foreach repo hook in repos {
  service "@{repo}" { instances 3 … } }` yields `blog, blog+1, blog+2`, `api, api+1,
  api+2`, … (ADR-0047 §2 as amended: copy 0 keeps the authored name).
- **A loop-minted name is subject to the instance reservation** (ADR-0047 §2, as
  amended): the reservation check runs pre-expansion over the definitions the loop pass
  already materialised, so a loop that mints a `<base>+<digits>` name beside a base with
  `instances >= 2` faults exactly like a hand-written one. The only projection on a name's
  way to disk or to git is `afkd_config::name_segment` (`::` → `__`); a hyphenated key
  like `image-resizer` needs no other escaping. Note the one migration nuance a
  hand-written config can hit: if a service is named with **underscores**
  (`image_resizer`) while its repo path uses **hyphens** (`image-resizer`), folding
  both onto the single hyphenated key renames the service to `"image-resizer"`,
  changing its scratch-dir slug (a one-time, cosmetic reconcile churn,
  ADR-0028's add/remove).

### 13. What earns a value column — derivability, not convenience

A recurring question is whether a body value should be **constructed in the body** (a
suffix on a loop variable) or **carried as its own column**. The governing rule:

> A column earns its place when its value is **not derivable** from the key or another
> column.

Applied to the motivating config:

- **Sibling service names** (`"@{repo}_pr"`, `"@{repo}_hook"`, and the `afkd_trigger
  "@{repo}"` / `afkd_trigger "@{repo}_pr"` targets that reference them) are a **clean
  suffix** on the key → **convention**, not columns. The one failure the convention
  risks — a suffix **drift** between a `service "@{repo}_pr"` definition and an
  `afkd_trigger "@{repo}_pr"` that names it — is **not silent**: validate resolves every
  `afkd_trigger`/`run_workflow` target against the expanded service set (decision 8),
  so a mismatched suffix faults at load. The convention is DRY *and* load-checked.
- **The webhook secret** is an opaque `openssl rand` value **not derivable** from the
  key → it is (correctly) a column already.
- **The workflow a service runs** (`run_workflow handle_issue`) is a **constant** across
  all entries today → derivable-as-constant, so **not** a column. The day one repo needs a
  different pipeline, promote it to a second value column (`run_workflow "@{wf}"` — the
  target already accepts a quoted, interpolated name, `grammar.rs:5922`), which under
  strict arity means **every** entry then spells its workflow out. That repetition is
  N words in an aligned map, not N duplicated blocks, and it is *visible* — an
  acceptable and deliberate cost of having no defaults (Out of scope).

This is a **guidance decision, not a mechanism**: `map`/`foreach` impose no rule here.
The rule is recorded so an author reaches for a column when a value stops being
derivable, and for the convention when it stays derivable, rather than reflexively
widening the map.

### 14. Body contents — definitions only at the top level; no nesting (v1)

A **top-level** `foreach` body may contain any **definition** (`service`/`workflow`/
`agent`/`sandbox`). It may **not** contain `const`, `map`, or a nested `foreach`: a
`const` inside the body would be re-declared N times (a duplicate-const error), and
nested loops are deferred as unneeded for the motivating case. A body item that is not
a definition is a hard load error against the body line.

A **workflow-body** `foreach` may contain any ordinary `Step`, subject to the `break`
rule (decision 9), and may **not** nest another `foreach`.

---

## Surfaces / where it lands

Each surface is reasoned about with a grounded pointer so the implementer
executed a settled placement.

### DSL / parse

Two new top-level arms in `parse_top_level_item` (`grammar.rs:736`), beside the
`const` arm ADR-0051 added — `map` collecting entries via the shared
`read_value`/`value := atom+` reader, `foreach` reading `k v… in NAME { body }` where
the body is parsed into ordinary `Item`s captured **un-stamped** on the
`Item::ForEach`. One new arm in the **step** dispatch (beside `times`, `grammar.rs:95`)
for the workflow-body `foreach`, whose body is parsed into ordinary `Step`s. Two new
`Item` variants (`grammar.rs:382`) and one new `Step` variant. The definition-name
reader (`expect_name`, `cursor.rs:178`) is widened to accept a `Str` token (decision 8)
— the single grammar change, shared with ADR-0047.

### Lowering / expansion point

A new `crates/config/src/loops.rs` pass, called from `resolve.rs` **between** the
include merge and `consts::resolve` (`resolve.rs:126`/`:185`; decision 7). It collects
`Item::Map` into a `raw.maps` list via `stamp_definition` (`resolve.rs:440`, mirroring
how `raw.consts`/`raw.sparkline_styles` are collected — `resolve.rs:476`, `raw.rs`), and
expands each `foreach` — top-level and workflow-body — by cloning + substituting +
re-stamping (definitions) or splicing (steps). After the pass, `raw` holds ordinary
definitions and ordinary steps, and no `map`/`foreach` residue.

### Resolution ordering

The loop pass is deliberately upstream of the ADR-0051/0056 const pass so an entry's
`@{env:…}`/`@{CONST}` atoms, a body's `@{CONST}` references, and every `@{MAP:key}`
lookup are resolved **once**, by the single existing pass, after the loop variables are
gone. The loop pass substitutes only loop variables and is otherwise `@`-blind — it
never learns `env:` or any const, keeping ADR-0056's "purity preserved / no `std::env`"
property intact (the loop pass touches neither fs nor env). `@{MAP:key}` is resolved by
the **const pass**, which gains the map namespace beside `env:`.

### Validation

`crates/config/src/validate.rs`, static and config-only (decision 10) — new members of
the existing `ConfigError` family in the shape of ADR-0051's duplicate/undefined/cycle
faults, reported against the authored block/entry (decision 11). The `warning.rs`
channel is used for exactly one case (`map env`, decision 5). `validate` still never
stats the fs/env.

### Reconcile / supervisor / interpreter / TUI

**No code.** The expanded services are ordinary `Service` values with their own `line`
(the authored body line) and the expanded steps are ordinary `Step`s; reconcile
(`crates/app/src/lib.rs`, `EffectiveDef`, ADR-0028) sees N ordinary services and a
map-entry edit flows through as add/remove exactly like a hand edit. The interpreter
sees an ordinary step list. The TUI lists them as ordinary cards. Confirmed
non-changes, as in ADR-0047.

---

## Rationale

- **`map`, not a keyless `table`.** The body of a `foreach` must derive its definition
  names from *something* per-entry, or all N expansions collide. Naming that something
  — the key — makes the invariant explicit rather than conventional, moves duplicate
  detection **local** (the offending entry's line, not a downstream computed-name
  collision), and makes `@{MAP:key}` lookup well-defined. "One entry = one entity" is a
  teachable rule; "column 1 happens to be unique" is not.
- **`foreach` over a map, not a macro/`template`.** The two shapes are equivalent in
  power (both stamp a parameterized block N times), but a `template repo_services(repo,
  hook) { … }` + N invocations repeats the invocation line per repo, whereas `map` keeps
  the repos as a single scannable data block and the template once. The motivating
  repetition is *rows of data*, so the data framing reads best.
- **Strict arity, no lists.** A greedy tail would make variable-length lists work, but at
  the cost of silently absorbing a stray atom. Catching the typo is worth more than the
  list — and no config needs a list-valued entry today. The additive escape (a delimited
  `[a b c]`, exactly one atom) preserves strict arity if one ever does.
- **One `foreach`, two positions.** Because a map is static data, the workflow-body form
  is the *same* expansion, not a runtime loop. Naming the top-level directive `expand` or
  `stamp` and leaving `foreach` for a future step loop would have split one mechanism
  across two words for no gain.
- **Reuse the `@{}` sigil, disambiguate by scope.** Introducing a second interpolation
  syntax for loop variables would be gratuitous; a loop var is referenced exactly like a
  const and disambiguated by lexical scope (loop-first, const-fallthrough), with a
  const-shadow guard to keep the overlap explicit. `@{MAP:key}` likewise reuses ADR-0056's
  namespaced form rather than inventing a lookup syntax. One sigil, one mental model.
- **Expand before the const pass.** This is the single ordering that avoids a second
  env/const resolver and keeps ADR-0056's purity: the loop pass is a dumb textual
  clone-and-substitute of *its own* variables; everything else is left for the one
  existing pass. The alternative (resolve consts first, then loop) would force the loop
  pass to understand already-resolved values and re-resolve an entry's `@{env:…}` itself.
- **Quoted names, shared with ADR-0047.** `@{…}` is string-only (ADR-0051 §4), so a
  templated name *must* be quoted; making the definition-name reader accept a string is
  the same change ADR-0047 needs, so the two records converge on one grammar edit.
- **No entry cap.** A map is data; capping it would be arbitrary. `instances`' cap exists
  because it multiplies concurrency, which a map does not.

---

## Out of scope

Stated so the implementation does not drift:

- **Defaults and optional values.** Strict arity means every entry spells every column.
  A hole marker (`-` = take the default) plus a declared default row is purely additive
  and can be added if a real config needs it.
- **List-valued entries.** Deleted with the multi-atom column (decision 3). The additive
  escape is a delimited `[a b c]` (one atom), not a greedy tail.
- **A set-shaped `map`** (bare keys, no values). A bare key is an error today; a `set`
  is a separate, later decision.
- **Nested `foreach` / a map of maps.** Deferred (decision 14); the motivating case is
  flat.
- **Real `break`/`continue` semantics for `foreach`.** A `break` binding to a `foreach`
  is an error (decision 9), not a guess.
- **Iterating runtime data.** A workflow-body `foreach` iterates a *static* map, which is
  why it needs no runtime loop. Looping over values produced at run time (e.g. files a
  step found) is a different feature and is not this one.
- **Named columns / a header row.** Positional binding after the key suffices.
- **`const`/`map`/`foreach` inside a `foreach` body.** Banned in v1 (decision 14).
- **A `template … / instantiate …` macro form.** Considered and set aside in favour of
  `map` + `foreach` (Rationale); revisitable if a non-tabular parameterization need
  appears.
- **Computed/derived values** (e.g. uppercasing a key to derive a secret name). The DSL
  owns no string functions; a derived value is written out as its own column. Inventing
  `upper()`/`replace()` is a separate decision this record does not take.
- **Entry filtering / conditional emission** (`foreach … where …`). Deferred; an entry
  that should not emit is simply omitted from the map, or its service is hand-written
  outside the `foreach`.

---

## Risks / tradeoffs

- **Templated names are not greppable.** After expansion a service is named `blog_pr`,
  but that string appears **nowhere** in the config — only `"@{repo}_pr"` does. An
  operator who greps the config for a service name they saw in the TUI finds nothing.
  This is a real, permanent cost of templating and is named here rather than waved away;
  it is the price of the ~280→~50 line reduction, and `@{MAP:key}` at least keeps the
  *keys* greppable.
- **No multi-entry-per-entity maps.** Key-uniqueness forbids a cross-product map
  (`blog staging` / `blog prod`); such a config needs a synthetic key
  (`blog_staging blog staging`). No current config wants this, and the synthetic key is
  arguably clearer, but it is a genuine restriction the keyless shape did not have.
- **Key-uniqueness is a proxy, not a guarantee.** It implies name-uniqueness only when
  the body derives its names from the key alone. The downstream `DuplicateDefinition`
  check (decision 10) therefore stays.
- **The clone-and-substitute walk touches every body item.** Bounded — it clones
  already-parsed `Item`s/`Step`s and substitutes only the declared loop variables at the
  same atom/string level ADR-0051's pass already operates on. It is more than a one-liner
  (it recurses the body's steps/blocks to find `@{var}` sites) but rides the existing
  raw-config shape; named honestly so the work is scoped.
- **Ordering coupling with `instances` and the const pass.** Three expansions now have a
  decided order (`foreach` → `instances` → const pass → validate). The order is
  load-bearing (decisions 7/12) and must be preserved; documented so it is not
  accidentally reshuffled.
- **The underscore→hyphen name shift** for the one illustrative service (decision 12) is
  a one-time reconcile churn (add/remove). Accepted.
- **A wrong entry silently mis-targets a service** — the same failure the feature
  *removes* from copy-paste, but now localized to one map entry. Mitigated by strict
  arity and by validate resolving every `afkd_trigger`/`run_workflow` target against the
  expanded set (an off-by-one entry that names a non-existent service faults at load).
- **No test gate at authoring.** Like the sibling ADRs that were design-only at the time
  (0039/0040/0045/0049/0050/0052), this record shipped no code at authoring, so review —
  not `cargo test` — was the correctness check on the design's internal consistency;
  the implementation and its tests landed later. The grounded seam references above are what
  made it auditable.

---

## Relates

- **[ADR-0051](0051-config-dsl-named-constants.md)** — the `@`/`@{}` sigil, the
  string-only interpolation rule, and the post-merge resolve pass this one slots ahead of;
  explicitly left "parameterized" control flow out of scope, which this record picks up.
- **[ADR-0047](0047-service-instances.md)** — the pure-textual-expansion-at-resolve
  precedent and the diagnostics-against-the-authored-block rule, both shared here; its
  amended §2 also reserves the `<base>+<digits>` names a loop body could mint.
- **[ADR-0056](0056-env-var-references-in-config-values.md)** — the `@{env:NAME}`
  namespaced-reference shape `@{MAP:key}` reuses, and the reference a map entry carries
  verbatim for the const pass to resolve after expansion.
- **[ADR-0007](0007-config-dsl-revision.md)** — the `value := atom+` production a map
  entry reuses.
- **[ADR-0004](0004-config-separation-of-concerns.md)** — the lex → grammar → resolve →
  validate stages the loop pass lands between.
- **[ADR-0028](0028-cold-reload.md)** — reconcile sees the expanded services as ordinary
  add/removes when a map entry changes.
- **[ADR-0052](0052-per-service-lifecycle-steps.md)** — the soft-keyword-in-operand-
  position precedent (`self`) that `in` follows.
