# ADR-0007 — Config DSL revision: space-lists, `;` separators, call-site overrides

Status: accepted (Phase 3 — post-provider DSL ergonomics); **implemented**. This was a
**design-only** record at authoring — the ADR came first, the implementation later —
the grammar this record designs is the shipped one.

Scope: this revises the **config DSL surface and the settings model** that ADR-0002
defined and ADR-0006 generalized. It does **not** touch the crate DAG, the
provider model, or the vendor-agnostic core from ADR-0006 — it is purely the
language (lexer/grammar), the `SettingsTree` representation in `afkd-config`,
and the call-site merge logic. The agent `worker <kind> { … }` nesting referenced
throughout **already landed in ADR-0006**; this ADR builds on it.

---

## 1. Context

After ADR-0006 landed, three ergonomic problems with the settings DSL surfaced in
review:

1. **Comma-as-list-separator is noise.** Lists were written `skills a, b, c`. Once
   entries are otherwise delimited, the comma disambiguates nothing — it was only
   load-bearing because two entries on one line had no separator. The DSL is about
   running CLIs with arguments, where space-separated lists (`skills a b c`) read
   like argv.
2. **No terse multi-entry line, and no call-site override.** You can put one entry
   per line but not several on one line, and a `run_agent` call can only set
   `prompt` — you cannot retune an agent's `effort`/`model`/`timeout` for a single
   invocation without defining a second agent.
3. **The scalar-into-block fold doesn't generalize.** ADR-0006 §4 folds
   `move_to "Done" { at top }` into `{ to: "Done", at: "top" }`. That works for one
   scalar but has no clean meaning for a multi-item list followed by a block
   (`key a b c { … }`).

This ADR fixes all three. The guiding principle is the same one ADR-0006 used: the
core stays vendor-blind, so any disambiguation must come from **structure**, never
from the core knowing a key's meaning or arity.

---

## 2. Decision — list and entry syntax

### 2.1 Lists are space-separated; comma is removed from the language

A value is one or more atoms; **one atom is a scalar, many atoms are a list**:

```
model  opus                       # scalar
skills code/review git/commit     # list
read_only "/usr" "/etc/ssl"       # list (quote atoms with spaces)
```

A bare value runs until the entry terminator (§2.2) or a `{`. No commas.

**Comma is removed from the grammar entirely.** It is not "optional in lists" —
allowing both `a b` and `a, b` would resurrect the "what does the comma mean here"
confusion this ADR removes. The `Comma` token is kept **only to emit a helpful
error**: encountering `,` anywhere is a `ConfigError` whose message is *"lists are
space-separated; separate entries with a newline or `;`."* This turns every `a, b`
config into a loud, fixable failure instead of a silent misparse.

Rationale: with entries delimited (§2.2) and blocks delimited by `{`, the extent
of a value is fully determined without a comma. The comma was load-bearing only in
the old "two entries, one line, no separator" case, which §2.2 now handles.

### 2.2 Entries are separated by a newline or `;`

An entry ends at a **newline**, a **`;`**, or the closing **`}`**. `;` is simply
the inline form of a newline — the same rule shell/C/Rust use — so multiple
entries fit on one line without inventing a collection-flavored separator:

```
worker claude { model opus; effort high }      # ; = inline newline
worker claude {
  model  opus                                  # newline-separated
  effort high
}
```

`;` is a new token (the lexer gains a `Semi`; `;` becomes a token boundary). It is
optional wherever a newline already separates entries, and required only to pack
entries onto one line. A leading/trailing/empty `;` is skipped, like a blank line.

A line-final `\` **suppresses** the terminating newline so a long entry (e.g. a
space-separated list) can wrap across physical lines — see
[ADR-0022](0022-config-line-continuation.md).

This gives two **visually distinct** separators for two distinct jobs — **space =
list item, `;`/newline = entry** — which is exactly the distinction whose absence
made the old comma confusing.

#### Lexical-level decisions (whitespace, encoding, brace placement)

These follow from the newline/`;`/`}` termination rule above and are pinned by
the parser characterization tests:

- **Only `\n` terminates an entry.** Every *other* whitespace char is horizontal
  separation between tokens — a token boundary, never a terminator. So:
  - **CRLF** line endings are normalized: the `\r` is skipped and only the `\n`
    terminates, leaving the surrounding tokens uncorrupted.
  - **Non-`\n` Unicode whitespace** (NBSP U+00A0, form-feed U+000C, vertical-tab
    U+000B, …) is a token separator, exactly like an ASCII space — it does **not**
    end a statement, and it does not glue into an adjacent token.
- **A leading UTF-8 BOM (U+FEFF) is *not* whitespace**, so it is part of the first
  token (it glues onto the first bare word) rather than being stripped. A BOM-led
  file therefore fails with a clean "unknown definition/step" error, not a silent
  accept — pinned as the baseline for any future BOM-tolerance work.
- **The `{` opening a block may sit on the next line.** A block construct reaches
  its body after skipping separators, so a newline before the `{` is absorbed
  (`workflow w\n{ … }` ≡ `workflow w { … }`). The block-less command/`run_agent`
  forms are the exception: their optional bag/override `{` must open on the *same*
  line, so a newline there ends the block-less form.

(The closing `}` as an entry terminator — a statement may follow it immediately on
the same line — and the leading/trailing/empty `;` skip are covered above; these
lexical notes do not duplicate them.)

### 2.3 An entry carries a value *and* a block — no fold

ADR-0006 §4's scalar-into-block fold (`move_to "Done" { at top }` →
`{ to: "Done", … }`) is **removed**. An entry keeps its inline value and its nested
block as **separate parts**, so the multi-item case has the obvious meaning and no
magic `to` key is injected:

```
move_to "Done" { at top }     # value = "Done",        block = { at "top" }
some_whatever a b c { … }     # value = [a, b, c],     block = { … }
on_finish { … }               # value = none,          block = { … }
mark_complete                 # value = none,          block = none   (a flag)
```

The grammar production is read literally: `entry := KEY value? block?`. Each
provider reads whichever parts it wants (e.g. the Trello provider reads `move_to`'s
scalar as the target list and its block as the position).

---

## 3. Decision — the revised settings model

`afkd-config::settings` changes so an entry can hold both a value and a block,
and so `Flag`/`Block` are no longer value *variants* (they become "value absent" /
"block present"):

```rust
pub struct SettingsTree { entries: Vec<SettingsEntry> }

pub struct SettingsEntry {
    pub key: String,
    pub line: usize,
    pub value: Option<SettingsValue>,   // None  ⇒ no inline value
    pub block: Option<SettingsTree>,    // None  ⇒ no nested block
}

pub enum SettingsValue {
    Scalar(String),     // one atom
    List(Vec<String>),  // many atoms
}
```

Mapping from ADR-0006's four-variant enum:

| Old `SettingsValue` | New representation |
|---|---|
| `Flag` | `value: None, block: None` |
| `Scalar(s)` | `value: Some(Scalar(s)), block: None` |
| `List(v)` | `value: Some(List(v)), block: None` |
| `Block(t)` | `value: None, block: Some(t)` |
| *(was impossible)* scalar/list **and** block | `value: Some(…), block: Some(t)` |

**The provider-facing accessor API (ADR-0006 §4) is preserved**, so provider
crates don't churn: `scalar`, `opt_scalar`, `u32`, `duration`, `list`, `block`,
`flag`, `reject_unknown` keep their signatures. `flag(k)` becomes "entry present
with no value and no block"; `block(k)` returns the block regardless of any value
beside it. Only the internal representation and the parser change.

---

## 4. Decision — call-site overrides on `run_agent`

`run_agent NAME { … }` becomes **"invoke this agent with these per-call
overrides."** The block is no longer prompt-only; it overrides any subset of the
agent's definition for that one invocation. `prompt` was never special — it is just
the override you always supply.

```
agent bosse { worker claude { effort high; model opus } }

run_agent bosse                              # effort high, model opus
run_agent bosse { worker { effort low } }    # effort low,  model opus
run_agent bosse { timeout 5m; prompt """…""" }
```

### 4.1 The override mirrors the definition's structure

The override block has the **same shape as the agent body** (plus the call-site
`prompt`/`prompt_file`): core keys at the top, worker settings inside a `worker`
block. Because the override is **structurally positional**, the vendor-blind core
never has to guess where a key belongs — `worker { effort low }` merges into the
definition's `worker` subtree; the core never learns that `effort` is a Claude key.

`AGENT_OVERRIDE_KEYS = ["prompt", "prompt_file", "timeout", "worker"]` (extended by
ADR-0008 with `sandbox`). An unknown key at the override top level is rejected with
a "did you mean…?" hint, exactly as in the agent body.

### 4.2 Override values, not types

The worker **kind** is the agent's *type* and is **not overridable**. In an
override, `worker` is a **kindless prop bag** — it reuses the optional-kind
`worker { … }` form (ADR-0006, the worker-block landing): in a *definition* a
kindless `worker { … }` means "default kind"; in an *override* it means "keep the
existing kind, just these settings." Writing a kind there is a config error:

```
run_agent bosse { worker codex { … } }   # ERROR: cannot change an agent's worker kind at the call site
```

The structure carries the rule: the one thing you can't change is simply absent
from the override grammar.

---

## 5. Decision — merge semantics

The effective config for a `run_agent` call = the agent definition **D**, with the
override **O** applied:

- **`worker_kind`** — always D's; O may not set it (§4.2).
- **`timeout`** — O's if present, else D's (replace).
- **`prompt`** — from O's `prompt`/`prompt_file` (call-site; D usually has none).
- **worker settings** — `deep_merge(D.settings, O.worker_settings)`:
  - a key present in O **replaces** D's value for scalars, lists, and flags;
  - a key whose value is a **block in both** is merged **recursively**;
  - **lists replace, they do not append** — `worker { skills git/commit }` over
    `skills code/review git/commit` yields `[git/commit]`. (If union is ever
    wanted, that is a future explicit operator, not the default.)

### 5.1 Validation stays at load time

ADR-0006 §5/§6 has the provider validate an agent's settings **at construction**
(so bad settings surface before any service runs), and keeps `WorkerTask`
settings-free (the validated config lives in the provider, keyed by agent name).
Call-site overrides must not break that guarantee.

Because every override is **static** (written in the config), the wiring resolves
them at load time: it treats each distinct `(agent, override)` combination as an
**effective agent variant**, merges per §5, and has the provider validate **every
variant up front** — same code path as validating a named agent. A typo'd or
unsupported override key (`worker { effrot low }`) is therefore a load-time
`ConfigError::InvalidSetting`, with the source line, before anything runs.

Implementation note: the interpreter resolves a `RunAgent` step to its effective
variant; `WorkerTask` carries enough to select it (the merged settings, or a
variant key the provider registered at construction). The recommended shape is
"override = sugar for an anonymous, pre-validated agent variant."

---

## 6. Grammar (after this ADR)

```
block   := '{' entry* '}'
entry   := KEY value? block? term
value   := atom+                       ; one atom = Scalar, many = List
atom    := WORD | STRING | PROMPT
term    := NEWLINE | ';' | &'}'        ; the '}' is lookahead, not consumed
                                       ; value/list also ends at '{'

run_agent NAME override?
override := '{' (oentry)* '}'
oentry   := 'prompt' value
          | 'prompt_file' value
          | 'timeout' value
          | 'worker' block             ; kindless; a kind word here is an error
          | KEY …                      ; any other key ⇒ unknown-override error
```

`,` is not in any production; the lexer keeps the `Comma` token solely to raise the
§2.1 error.

---

## 7. Before / after

```
# before (ADR-0002/0006)
agent coder {
  worker claude {
    skills code/review, git/commit
    model  sonnet
  }
}
service s {
  trigger trello {
    on_finish { mark_complete  move_to "Done" { at top } }
  }
  steps { run_agent coder { prompt """ship it""" } }
}

# after (this ADR)
agent coder {
  worker claude {
    skills code/review git/commit          # space list
    model  sonnet
  }
}
service s {
  trigger trello {
    on_finish { mark_complete; move_to "Done" { at top } }   # ; separates entries
  }
  steps { run_agent coder { prompt """ship it"""; worker { model opus } } }  # call-site override
}
```

---

## 8. Migration / implementation

Each step ends green (build/test/clippy `-D warnings`/fmt/doc) and gets an SoC
critique, per the repo's slice discipline.

- **lexer** — add the `Semi` token; make `;` a token boundary. Keep `Comma`
  emitting, but the grammar now rejects it with the §2.1 message.
- **cursor/grammar** — value reading collects atoms until `{`/`;`/newline/`}`
  (drop the comma-list branch); `skip_separators` treats `Semi` like `Newline`;
  remove the §4 scalar-into-block fold; build `SettingsEntry { value, block }`.
- **settings.rs** — the new `SettingsEntry`/`SettingsValue` (§3); re-express the
  accessors over it (API unchanged).
- **grammar (run_agent)** — generalize `parse_run_agent_body` to the override block
  (§4/§6); add `AGENT_OVERRIDE_KEYS`; reject a kind in an override `worker`.
- **resolve/wiring** — resolve each `RunAgent` to an effective variant and
  validate variants at construction (§5.1).
- **examples** — `examples/*.conf`: space lists, `;` where one-line entries are
  used; one call-site-override example.
- **fixtures + proptests** — regenerate to the comma-free grammar; add fixtures for:
  stray comma (error), kind-in-override (error), unknown override key (error),
  value-plus-block (no fold).

---

## 9. Consequences

- **The DSL reads like argv** for the common list case, and the comma — the thing
  most questioned in review — is gone, with a migration-friendly error in its place.
- **Call-site overrides remove a class of near-duplicate agent definitions** while
  preserving ADR-0006's "bad settings fail at load, not at run."
- **Breaking change** to existing configs (any `a, b` list). Cheap now (few configs,
  examples + fixtures + the proptest generator); the loud comma error makes the
  migration mechanical.
- **The settings model gains expressiveness** (value + block together) and loses a
  special case (the `to` fold) — a net simplification despite the type change,
  because the provider accessor API is unchanged.
- **`;` is new lexer surface**, but it is the universally understood "inline
  newline" and removes the only real reason the comma existed.

---

## 10. Supersedes / relates

- **ADR-0002** — the comma-list for `skills` (and its open question "comma list vs
  repeated lines") is superseded by space-separated lists; the lexical rule "a
  statement ends at a newline or `}`" is extended to "newline, `;`, or `}`".
- **ADR-0006 §4** — the scalar-into-block **fold** is superseded by §2.3/§3 (value
  and block coexist on an entry); the four-variant `SettingsValue` is replaced by
  the `value: Option + block: Option` model. The vendor-blind settings *principle*
  and the provider accessor/validation API are **unchanged**.
- **ADR-0006 §5/§6** — extended, not changed: call-site overrides resolve to
  pre-validated agent variants so the load-time validation guarantee holds.
- **ADR-0008** builds on this ADR (the `sandbox` construct uses this syntax and the
  trailing-`{}`/override concepts).
- **ADR-0022** extends §2.2: a line-final `\` suppresses the terminating newline so an
  entry may continue on the next physical line (backslash line-continuation).

---

## 11. Open questions

- **List append operator.** Lists replace on override (§5). Whether a future
  explicit "append" form is ever wanted is left open; not built now.
- **`;` after a block.** `on_finish { … };` — the trailing `;` is a no-op skipped
  separator; confirm we don't want to *require* it (we don't — newline suffices).
