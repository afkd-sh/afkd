# ADR-0051 — Named constants for the config DSL

Status: accepted; **implemented**, 2026-07-08. This was a **design-only** record at
authoring — the ADR came first, the implementation later — `const` is a top-level
directive with its own resolution pass, and `gallery/24-constants.conf` teaches it, so
the "design-only" and "no code is changed" sentences below describe the record, not
the feature. A config-DSL addition that lets a value be named once and referenced
everywhere: a top-level `const NAME value…` definition and a single `@` reference
sigil in three forms (`@NAME`, `@{NAME}`, `@@{`). It eliminates the heavy repetition
of a large config: a `/home/...` prefix across many paths, duplicated Trello creds,
near-identical sandbox trust-root lists, the repeated agent worker words + tool lists.
This is a **design-only** record: it settles the syntax, the semantics, the parse
seam, the resolution seam, and the rationale so the follow-up implementation can write
the code and its TDD suite with nothing left to invent. **No code, config, or test is
changed by this ADR.**

Scope: a config-DSL grammar addition in `afkd-config` — a new top-level
`Item::Const` (a top-level directive, not a definition, in the shape of
`sparkline_style`/`include`) plus a **new post-merge resolution pass** that
substitutes references across the merged config. No engine, provider, or vendor
change; **the lexer is untouched** (see §4). The sketches below are the design
the next change implements.

**Amendment (2026-07-13): declare-before-use at the usage surface.** The original
semantics below made the const namespace fully **order-independent** — a body could
reference a const declared later. That has been narrowed to match ADR-0061 §7's `map`
rule: a config **body** reference (a service / workflow / agent / sandbox / bind / top
/ runs_dir) to a `const` declared **later in merged order** is now a hard
`ConstReferencedBeforeDeclared` fault. The **definition** surface is unchanged and
stays order-free — a `const` may reference a later const (and a `map` value a later
const), which is what keeps mutual-cycle detection (`ConstCycle`) intact. "Merged
order" spans the whole include graph, so declaring a const in a file spliced *before*
the use still resolves. The pass stays post-merge (a global namespace still needs the
whole include closure); only the direction of a body reference is now checked.

---

## Problem

A large afkd config repeats the same values many times over, with no way to
name a value once and reuse it:

- The **`/home/...` install prefix** appears in dozens of `work_dir`/`root`/
  `read_only`/`read_write` paths across services and sandboxes.
- The **Trello credentials** (board id, key, token) are duplicated across every
  service that talks to Trello.
- **Two near-identical sandbox trust-root lists** (the system roots and the user
  roots) are written out in full at each sandbox that needs them.
- The **agent worker word** (`opus`) and its **tool lists** (`Read Edit Bash …`)
  recur across every agent block.

Every edit — bumping a token, moving the install prefix, adding a trust root — is
an error-prone multi-site sweep, and a missed site fails silently or at runtime
rather than at load. The DSL has space-lists and `;` separators (ADR-0007) but no
way to **name** a value, so there is no single source of truth for any of these.

The examples below are illustrative in the same way ADR-0039's before/after is — labelled as
such, never presented as an edited file. What *is* checked against the in-repo corpus is the
one falsifiable rationale claim this design rests on: that the 2-char trigger `@{` is absent
from every current string (§6, corpus scan).

---

## Decision — `const` definitions

```
const NAME value…
```

A `const` binds a name to a value. It is legal **at the top level of any file
only** — never inside a `service`/`agent`/`sandbox`/`trigger`/`worker` block,
where `const` stays an unknown key. This mirrors `sparkline_style` and `include`,
which are already top-level directives that are **not** in `DEFINITION_KINDS`
(`grammar.rs:67`); `const` is a fourth such directive, recognized by a new arm in
the top-level dispatch (`grammar.rs:414`, `:683`).

The **value is the same `value := atom+` production as any RHS** (ADR-0007
§2.1/§6): atoms are collected until a newline / `;` / `}` / `{`. One atom ⇒ a
scalar; multiple atoms ⇒ a list. A scalar is a length-1 list in list position, so
there is one uniform value shape.

- `const MODEL opus` — a bare typed word.
- `const POLL 6h` — a duration word (type is inferred by the consumer, §4).
- `const TRELLO_TOKEN "abc123…"` — a quoted string.
- `const TOOLS Read Edit Bash` — a list (three atoms).
- `const TRUST_SYS "/usr" "/bin" "/etc/ssl"` — a quoted-atom list.

**Open point 2 (answered):** `const NAME "a" "b" …` parses with the **identical**
multi-value production that already reads `tools Read Edit Bash` and
`read_only "/usr" "/etc/ssl"`. There is no bespoke list-reading code for `const`;
it reuses `read_value` (the `value := atom+` reader). A `const` with no value
(newline/EOF after the name) is a load-time error, exactly as a bare
`sparkline_style` with no value already faults.

The grammar arm emits a new item:

```rust
Item::Const {
    name: String,        // the const identifier (grammar below)
    atoms: Vec<String>,  // the raw atom strings, verbatim — before any substitution
    line: usize,         // source line of the `const` keyword, for diagnostics
}
```

`atoms` is the raw, pre-substitution atom sequence: a const may itself reference
other consts (§5), and those are resolved in the post-merge pass (§7), not at
parse time. The **const identifier grammar** is `[A-Za-z_][A-Za-z0-9_]*`;
uppercase is documented convention, not enforced. This grammar is what bounds the
in-string `@{…}` scan (§4) precisely.

---

## Decision — references (one sigil `@`, three forms)

There is one reference sigil, `@`, in three forms:

### `@NAME` — a whole atom at value position

`@NAME` at value position is replaced by the const's value with its **type
preserved**: `every @POLL` stays a duration atom, `model @MODEL` stays an
identifier atom, `read_only @TRUST_SYS` splices a list of path atoms. Because
substitution is **textual at the atom level** and the resulting atoms are then
parsed by the same downstream per-key typed reader, "type preserved" falls out for
free — there is no typed const store (see Risks).

A reference fires **only on a whole atom** exactly equal to `@` + a const
identifier. A glued atom is a **literal word**, not a reference:

- `@POLL` → reference (the whole atom is `@` + identifier).
- `path/@NAME`, `@NAME/x`, `git@github.com` → **literal**, unchanged (the atom is
  not solely `@` + identifier). Embedding a const into a longer path uses the
  string form `"@{NAME}/x"` below.

This is grounded in the lexer (`is_token_boundary`, `lexer.rs:175`): `@` and `/`
are not boundary chars, so `@POLL` lexes as one `Word("@POLL")` and `@NAME/x` as
one `Word("@NAME/x")`. Recognizing "whole atom == `@`+identifier" is therefore a
pure post-lex string test — **no lexer change**.

### `@{NAME}` — interpolation inside a string

Inside a string, `@{NAME}` is replaced by the const's value as text. **Every
string is scanned** — there is no opt-in prefix and no `@"…"` marker. This is the
"always-on interpolation" decision (rationale in §6): the trigger is provably
absent from the current corpus, so nothing breaks today, and a future stray `@{`
fails loud as an undefined-const error (`@@{`-escapable) rather than silently.

- `work_dir "@{HOME}/afkd"` → `HOME`'s text, then `/afkd`.
- `token "@{TRELLO_TOKEN}"` → the token's text.

`@{NAME}` **requires a scalar (length-1) const** (edge decision). Interpolating a
multi-atom list into a string is a hard load error ("a list has no string form")
rather than inventing a join separator the DSL does not own — this keeps the
no-invented-semantics bar. The splice path for a list is the bare `@NAME` form
(above); `@{NAME}` is the scalar-text path.

`@{…}` is meaningful **only inside a string** because `{` *is* a token boundary
(`lexer.rs:175`): a bare `@{NAME}` outside a string lexes as `Word("@") LBrace …`,
which is not a value. Inside a `Str`/`Prompt` the brace is kept verbatim by the
string/prompt lexer, so `@{NAME}` survives to the substitution pass. This gives a
clean split — bare `@NAME` at value position, `@{NAME}` inside strings — with
**no lexer change** (contrast ADR-0022, a pure lexer rule; this is the inverse:
the lexer already does exactly the right thing).

### `@@{` — escape a literal `@{`

`@@{` in a string yields a literal `@{`. It is the escape hatch for the rare
future case where a string genuinely needs the two characters `@{` — e.g. a git
revision like `@{upstream}` (§6). The escape is scoped to the 2-char trigger: a
lone `@` in a string is always literal (only `@{` triggers interpolation), so only
`@@{` needs to exist, not a general `@`-escape.

---

## Decision — lists splice / flatten / compose

A bare `@NAME` that names a list **splices** its atoms into the surrounding atom
sequence, so lists compose:

```
const TRUST_SYS   "/usr" "/bin" "/etc/ssl"
const TRUST_USER  "@{HOME}/.config" "@{HOME}/.cache"
const TRUST_BASE  @TRUST_SYS @TRUST_USER              # a list built from two lists
read_only @TRUST_BASE "/etc/group" "/etc/passwd"      # splice + append literals
```

`@TRUST_BASE` splices its four atoms in place, then `"/etc/group"` and
`"/etc/passwd"` append — a six-atom `read_only` list. **No nested lists:** a
spliced list flattens into the surrounding sequence; there is no list-of-lists
value. A scalar spliced by `@NAME` is just a length-1 splice, so scalar and list
composition are the same operation.

---

## Decision — semantics

- **Global namespace across the whole include closure** (see the declare-before-use
  amendment at the top). All `const`s from every merged file are collected into one
  namespace, resolved post-merge. A body reference must name a const **already
  declared** in merged order; the definition surface (const→const, map-value→const)
  stays order-free. The global-namespace design is *why* resolution is a post-merge
  pass, not a per-file parse-time substitution (§7).
- **Immutable; duplicate name = hard error; no shadowing.** Two `const`s with the
  same name — in one file or across included files — is a load-time error, not a
  last-wins override. There is no scope in which a name can be rebound.
- **Undefined name = hard load error, with a did-you-mean.** A `@NAME` or
  `@{NAME}` naming no const faults at load, reusing `suggest::nearest`
  (`suggest.rs:17`) — the same nearest-candidate seam `UnknownStep`/unknown-
  definition faults already use — to suggest the closest defined const.
- **Reference cycles = hard error; const-references-const resolved to a
  fixpoint.** A `const` may reference another `const` (`TRUST_BASE` above);
  resolution iterates (topologically) until no `@`-atom remains. A self- or
  mutual-reference has no fixpoint and is reported as a cycle error (naming the
  members), never an infinite loop.
- **All failures are static / load-time.** Nothing here touches the filesystem or
  the environment — duplicate/undefined/cycle detection and substitution are pure
  string operations over the parsed config. This fits `validate` being
  config-only (it never stats the live fs/env; that is `doctor`'s job), so const
  faults surface on `validate` exactly like every other load error.

---

## The resolution seam — the design's spine

The substitution is a **new pass in `resolve.rs`**, placed **after** the include
walk merges every file into one `RawConfig` and **before** `validate` lowers it to
`Config`. The pipeline is `lex → grammar::parse (per file) → resolve (include
walk + merge) → validate`; the const pass is a new stage inside `resolve`, at the
merge/validate boundary (`resolve.rs:92` `run`, `:122` `load_collecting`).

The pass does three things:

1. **Collect.** Every `Item::Const` is spliced into a `raw.consts` list by
   `stamp_definition` (`resolve.rs:391`), mirroring how `sparkline_styles` and the
   sandbox/service definitions are already collected across all merged files
   (`raw.sparkline_styles`, `raw.rs:62`). Collection is where **duplicate names**
   are detected (two entries, same name).
2. **Resolve consts to a fixpoint.** Resolve each const's own `@`-atoms against the
   other consts, iterating until stable; a self/mutual reference is the **cycle**
   case. The result is a name → resolved-atoms map with no `@` left in any value.
3. **Walk the merged `RawConfig` and substitute** every reference — bare `@NAME`
   atoms (splice/flatten) and `@{NAME}` string interpolations — reporting undefined
   names as it goes.

**The ADR is honest that this walk is broad.** "Every string is scanned" plus
"~40 paths across sandboxes, triggers, agents, steps, env" means the pass must
visit **every stringly-typed leaf** of `RawConfig`:

- the **vendor-blind `SettingsTree`s** (ADR-0006) — sandbox `policy`, agent/worker
  settings, trigger settings — recursively, every `SettingsValue` scalar and list
  atom and every string within them;
- **`Step` operands** — the `run_cmd`/`file_exists`/`dir_exists`/… string
  arguments, recursively through `if`/`times`/`in_worktree`/`in_sandbox` bodies;
- **`EnvBinding` values** — the `KEY "value"` literals of `env`/`in_env`
  (ADR-0023);
- the service **`work_dir`/`root`** path and the sandbox `read_only`/`read_write`
  path lists.

This breadth is the **main implementation cost**, and it is bounded by riding the
**one vendor-blind layer** — the pass never learns a vendor key; it substitutes at
the generic `RawConfig`/`SettingsTree` string level, and each provider still
validates its own (now-substituted) settings downstream, unchanged. Naming this
cost, and pinning the seam (post-merge, pre-validate, vendor-blind), is the point
of this section — so the follow-up change inherits a *scoped* mechanism, not an
open-ended "substitute everywhere".

**Both load paths.** The pass threads into both entry points so const faults
surface uniformly:

- `run` (`resolve.rs:92`) — the first-`Err` path used by a normal load; returns
  the first `ConfigError` (duplicate/undefined/cycle) it hits.
- `load_collecting` (`resolve.rs:122`) — the gather-all path behind `validate`;
  emits const faults as `Finding`s after the parse phase and before
  `validate_collecting`, so `validate` reports them alongside every other load
  finding.

**The per-file / lex-time alternative is rejected.** Includes are *discovered by
parsing* — the include-walk driver reads and splices referenced files as it goes
(`resolve.rs`), so no complete file set (and therefore no complete const set)
exists until the walk finishes. Resolving references per-file at parse time cannot
see a `const` defined in a not-yet-parsed sibling, which would break the global
namespace above. The global-namespace design *forces* the post-merge seam (and the
declare-before-use amendment, which needs the merged order, rides the same seam).

---

## Rationale

Captured from the settled design discussion, grounded by an in-repo corpus scan of
every `*.conf` (`examples/`, `crates/app/assets/default-config.conf`,
`crates/app/tests/fixtures/**`):

- **Sigil `@`.** `@` is the only ASCII sigil absent from the neighbouring languages
  the corpus mixes: shell (`$`), JSON (`{`), git pretty-format (`%`), and DSL comments
  (`#`). Emails and `git@github.com` are safe because the **trigger is the 2-char
  `@{`**, not a lone `@`. The scan confirms it: **zero `@{`** anywhere, and every `@`
  in the corpus is inside a `#@ …` test-metadata **comment** (dropped at lex), none in
  any string or value.
- **Always-on interpolation (no opt-in prefix).** Because `@{` is provably absent
  from every current string, scanning *every* string breaks nothing today. The
  failure mode for a future stray `@{` (say someone pastes a git `@{upstream}`) is
  a **loud undefined-const error**, `@@{`-escapable — not a silent
  misinterpretation. An opt-in prefix would buy nothing here and add ceremony to
  the common case.
- **Chose `@{}` over `@[]` / `@()`.** `@()` collides with bash extglob (configs are
  shell-adjacent); `@[]` reads as an index. `@{}` is the readable, conventional
  interpolation shape. The one **known latent collision** is git revision syntax —
  `@{upstream}`, `HEAD@{1}` — which is not in the corpus today but *would* be
  caught as an undefined const and is `@@{`-escapable. This is documented rather
  than defended against with a cleverer sigil.

---

## Open points resolved

The task asked the ADR to settle two open points; both are grounded against the
tree.

1. **List ordering — `read_only`/`read_write` are order-insensitive across
   distinct paths.** Splicing a trust-root list reorders paths slightly versus
   writing them out by hand. That is safe: `resolve_level_fs`
   (`sandbox/src/lib.rs:420`) folds `read_only`/`read_write` into a
   `BTreeMap<PathBuf, FsMode>` keyed and sorted by path, so **distinct paths are
   order-insensitive** — the resolved policy is identical regardless of splice
   order. The *only* order-sensitivity is a read_only-vs-read_write entry for the
   **same exact path** (documented last-wins in `resolve_level_fs`), but that is an
   author self-contradiction (granting one path two modes) unrelated to consts —
   splicing distinct roots never triggers it.
2. **`const NAME "a" "b" …` parses like `tools`/`read_only`.** Yes — it reuses the
   identical `value := atom+` production (ADR-0007 §6); there is no bespoke
   list-parsing for `const` (see §"Decision — `const` definitions").

A third, smaller decision the design settles: **splicing a list into a
scalar-expecting key** (e.g. `every @MULTI` where `MULTI` is a 3-atom list) is
**not** a new check. It lowers to a multi-atom `List` and the existing per-key
arity validation faults it downstream — consistent with "type inferred by the
consumer". Consts add no new type system; they add textual naming over the one the
DSL already has.

---

## Out of scope

Stated as such so the implementation does not drift into them:

- **The `times 3 { build; critic; … }` retry skeleton.** That is control flow /
  parameterized workflows, not constants. A separate design.
- **env-var / secret sourcing — `const X from_env "…"`.** A natural future
  extension **at the `@`-value seam** (a const whose value comes from the
  environment rather than a literal), but it crosses the static/load-time boundary
  this design deliberately holds (const resolution touches no env today), so it is
  decided separately. The `@`-value seam is named here as the future hook; nothing
  more.

---

## Risks / tradeoffs

- **The broad post-merge substitution walk is the real cost.** It touches every
  stringly-typed leaf of `RawConfig`/`SettingsTree`. Bounded by locating it at the
  one vendor-blind layer (§7) and by the fact that it is pure string work — but it
  is not a one-line change, and the ADR names that honestly so the follow-up change
  is scoped, not surprised.
- **The `@{upstream}` git-revision latent collision.** Not in the corpus today;
  loud (undefined const) and `@@{`-escapable when it appears. Accepted and
  documented (§6) rather than designed around.
- **`@{NAME}`-list-in-string is an error, not a join.** Refusing to interpolate a
  list into a string keeps the no-invented-semantics bar (the DSL owns no join
  separator). The cost is that an author who wants a joined string must define a
  scalar const for it; accepted.
- **Rejected: per-file / lex-time resolution.** Breaks the global namespace, since
  includes are discovered by parsing (§7). The post-merge seam is forced, not chosen
  for convenience.
- **Rejected: a typed const store (widening the value model).** Textual
  substitution at the atom level, followed by the existing downstream typed
  parsing, already delivers "type preserved" (`every @POLL` → duration,
  `model @MODEL` → identifier) for free — a parallel typed store would duplicate
  the DSL's type inference for no gain.
- **No test gate.** Like every design-only ADR (0039/0040/0041/0045/0049/0050),
  this ships no code, so the critique phase — not `cargo test` — is the
  correctness check on the design's internal consistency. The grounded seam
  references above are what make it auditable.

---

## Relates

- **[ADR-0002](0002-config-dsl-redesign.md) / [ADR-0007](0007-config-dsl-revision.md)** —
  the DSL surface and the `value := atom+` production `const` and `@NAME` reuse.
- **[ADR-0004](0004-config-separation-of-concerns.md)** — the
  lexer → grammar → resolve → validate stages the new pass slots into (post-merge,
  pre-validate).
- **[ADR-0006](0006-provider-architecture.md)** — the vendor-blind `SettingsTree`
  the substitution walk rides without learning a vendor key.
- **[ADR-0011](0011-sandbox-composition.md) / [ADR-0015](0015-sandbox-scoping-and-worktree-union.md)** —
  the sandbox trust-root lists the trust-root consts de-duplicate.
- **[ADR-0023](0023-conf-declared-env.md)** — the `env`/`in_env` bindings the walk
  substitutes into.
