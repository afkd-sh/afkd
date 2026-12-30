# ADR-0053 — Boolean expression guards (`&&`, `||`, `not`, parens) in `if`

Status: accepted, 2026-07-09. An `if` guard grows from a single command into a
**boolean expression** over commands: `&&`, `||`, a real unary `not`, and parens
for grouping. `not` stops being an `if`-only positional prefix and becomes an
operator in the expression tree.

Scope: the config DSL and its engine evaluation — the lexer's first operator
tokens, a new `Guard` tree in `afkd-config`'s model (replacing
`Step::If { guard: Box<Step>, negate: bool }`), a recursive short-circuiting
evaluator in `afkd-engine`, and a precedence-aware `[if]` narration label. No
provider, no vendor name, no new signal type. A single-command guard parses,
evaluates, and narrates **byte-for-byte as before**.

Supersedes the guard section of ADR-0039 (`if not <guard>` as a `negate` flag);
its `else` and `fail` sections stand. References ADR-0033 (guard truthiness) and
ADR-0038 (a guard must name its command).

---

## Problem

Since ADR-0033 an `if` guard is one command evaluated for truthiness. Composing
two conditions means nesting:

```conf
if dir_exists "target" {
  if not file_exists "target/.lock" {
    run_cmd "cargo build"
  }
}
```

That fakes `&&` — badly. The two `if`s cannot share one `else`, so the "neither
held" branch has to be written twice or hoisted into a flag file.

`||` cannot be faked at all. There is no arrangement of nested `if`s that runs one
body when *either* of two guards holds without duplicating that body. `||` is the
real new expressiveness here; `&&` and `not`-in-an-expression come along because
an expression grammar is a whole, not an à-la-carte menu.

---

## Decision

### 1. The grammar

```
guard    := or_expr
or_expr  := and_expr ( "||" and_expr )*
and_expr := unary    ( "&&" unary    )*
unary    := "not" unary | primary
primary  := "(" or_expr ")" | command
```

Precedence is `not` > `&&` > `||`; parens override. `&&` and `||` are
left-associative. So:

```conf
if dir_exists "x" && not file_exists "y" { … }   # dir_exists(x) AND (NOT file_exists(y))
if a && b || c { … }                             # (a && b) || c
if not (a || b) { … }                            # NOT (a OR b)
```

A guard stays a **single logical line**. A newline still terminates the statement;
a long guard wraps with the existing `\` line continuation (ADR-0022). No new
continuation rule.

### 2. `not` becomes a real operator

`Step::If`'s `negate: bool` is deleted. `if not X` is `Guard::Not(X)` — the same
node the parser builds for a `not` nested anywhere else in the expression. This is
the change that makes the rest fall out: negation composes because it lives in the
tree, not on the `if`.

### 3. The model: a `Guard` tree, not more `Step` variants

```rust
pub enum Guard {
    Cmd(Box<Step>),
    Not(Box<Guard>),
    And(Box<Guard>, Box<Guard>),
    Or(Box<Guard>, Box<Guard>),
}
```

`Step::If` becomes `{ guard: Guard, body: Vec<Step>, else_body: Vec<Step> }`.

The rejected alternative was `Step::Not` / `Step::And` / `Step::Or` variants,
reusing the existing `Box<Step>` guard slot. It was rejected because those nodes
are **not executable steps**: nothing may write `&&` as a statement in a body, and
every `Step` match in the tree (the engine's `step_flow`, `validate`, the const
walk, the TUI's labels) would gain three arms that are unreachable-by-construction
in nine of ten call sites. A guard is its own little language; it gets its own
little type.

Parens leave no trace in the tree — `(a)` and `a` are the same `Guard`.

### 4. The lexer's first operator tokens

`TokKind` gains `AndAnd`, `OrOr`, `LParen`, `RParen`. Two decisions keep them from
disturbing bare values:

- **Only the doubled forms are operators.** A lone `&` or `|` is neither a token
  nor a token boundary, and never a fault: `a&b` stays one `Word`, and a
  standalone `&` lexes as `Word("&")` which the parser rejects downstream
  (`GuardNotCommand` in guard-lead position, `UnexpectedBrace`/`UnknownStep`
  elsewhere). The lexer keeps its "never fails" contract.
- **`(` and `)` are single-char boundaries**, so `not(x)` and `(a||b)` need no
  spaces. `&&`/`||` split a bare word for the same reason, so `a&&b` lexes exactly
  as `a && b`.

A corpus scan over `examples/`, `reference/`, every `fixtures/**.conf`, and the
inline config literals embedded in `crates/**/*.rs` found **no bare `(`, `)`, or
`&`** outside a string, prompt, or comment: the only paren hits are inside a `"…"`
(`examples/gallery/20-self-update.conf`) and a `"""…"""` prompt
(`examples/gallery/11-gitea-workflow.conf`), both consumed by the string scanner
before the main loop sees them. Bare `|` does occur — the retired prompt-block
syntax used a leading `|` — and is unaffected, since a lone `|` is not a token. The
new operator lexing therefore breaks no in-repo config.

### 5. No prop bags on a leaf inside a compound guard

This is the ambiguity killer. A command step may carry a same-line `{ … }` prop
bag (`delete_dir "p" { force true }`), and an `if` body is also a same-line `{ … }`.
Today one block of lookahead resolves them: a bag is a block *followed by another
block*. Once operators exist that lookahead is not enough — `(delete_dir "p" { force
true })` has no second block, and `a && delete_dir "p" { force true } { b }` has one
for the wrong reason.

So: **inside `&&`, `||`, `not`, or parens, a `{` only ever opens the if-body.** A
leaf in a compound guard takes no bag. Bags remain legal on the single-command
guard form, which is where they were ever used (`file_exists` and `dir_exists`,
the natural expression leaves, declare no props at all).

The policy is decided **once per guard** — is there a leading `not`/`(`, or an
`&&`/`||` before the statement's terminator? — and threaded down to each leaf. A
bag-shaped block inside a compound is then a precise
`ConfigError::GuardBagInCompound` rather than a cascade of `UnknownStep`s:

```conf
if delete_dir "p" { force true } && file_exists "q" { … }   # ✗ bag then `&&`
if file_exists "q" && delete_dir "p" { force true } { … }   # ✗ bag then the body's `{`
if (delete_dir "p" { force true }) { … }                    # ✗ bag then `)`
if not run_cmd "c" { timeout 5s } { … }                     # ✗ bag then the body's `{`
```

**Breaking change.** The last shape — a bag under a solo `not` — loads today and
will not after this. Keeping it *would* be unambiguous (the one-block lookahead
still resolves it), and that was the rejected alternative: "a leaf inside a
compound never takes a bag" is one rule an author can hold; "…except directly
under `not`" is two. The rewrite is mechanical, using the `else` ADR-0039 added:

```conf
if not run_cmd "c" { timeout 5s } { X }   →   if run_cmd "c" { timeout 5s } { } else { X }
```

No in-repo config uses the removed shape.

**One documented diagnostic gap.** In the *bodyless* compound shape
`if a && delete_dir "p" { force true }` the bag is followed by neither a block, an
operator, nor a `)`, so it is read as the if-body and the author gets
`UnknownStep: force` instead of `GuardBagInCompound`. That is the accepted
consequence of "a `{` only ever opens the if-body". Fixing it would make the
bag/body decision depend on the leaf's declared props — reintroducing exactly the
ambiguity the rule exists to kill. It is pinned by a test so it cannot change
silently.

### 6. Short-circuit, **with side effects, is a feature**

A guard leaf may be a side-effecting command. `&&` and `||` short-circuit, and
that is contractual, not incidental:

- `A && B` runs `B` only when `A` holds.
- `A || B` runs `B` only when `A` does **not** hold.

```conf
# Try the fast path; only shell out to the slow one if it failed.
if run_cmd "cargo build --offline" || run_cmd "cargo build" {
  run_cmd "./scripts/deploy.sh"
}
```

Evaluation is a recursive walk over the `Guard` tree returning a plain `bool`.
`And`/`Or` are Rust's own `&&`/`||` — the short-circuit *is* the host language's.
A `Cmd` leaf runs and collapses to its truthiness exactly as ADR-0033/0039 define:
`Proceed` ⇒ true, `Fault`/`Break` ⇒ false. So a faulting leaf **anywhere** in the
expression reads as false and never aborts the run; the `if` swallows it, takes
the `else` (or skips), and the run proceeds.

Each leaf still emits its own `[RUN]`/`[OK]`/`[ERR]` narration as it executes. The
`[if]` line adds only the decision arrow on top.

Guard cost is dropped, as it already was: `eval_guard` returns `bool`, not `Flow`.
Guard leaves are commands, whose `Flow::cost` is zero. Widening the guard to carry
agent cost is not this ADR's business.

### 7. Narration

The `[if]` line summarizes the whole expression with a precedence-aware label: a
child that binds looser than its parent is parenthesized, so the label re-parses
to the tree that produced it.

```
[if] a && not b -> true
[if] not (a || b) -> false (skipped)
[if] (a || b) && c -> false (else)
```

The three arrows (`-> true`, `-> false (skipped)`, `-> false (else)`) are
unchanged, and a solo guard's line is byte-identical to today's.

The label is **lossy for exactly one shape**: a `run_cmd` leaf whose command text
contains `&&` renders that `&&` verbatim, indistinguishable from the operator
(`[if] git pull && cargo build -> true`). Quoting every leaf in the label was
rejected as churn to every existing `[if] <cmd> -> …` assertion and log line. The
ambiguity is cosmetic — narration, not a parse surface.

### 8. Errors

Two new recoverable (non-fatal) `ConfigError` variants:

| Variant | Raised when | Fix note |
|---|---|---|
| `GuardBagInCompound` | a leaf inside `&&`/`\|\|`/`not`/parens carries a `{ … }` bag | give the command its bag as a single-command guard, or move it into the body |
| `UnclosedGuardParen` | a `(` in a guard is never closed | add the matching `)` |

Everything else reuses the existing surface. `parse_primary` is the single place a
leaf is demanded, so `if a &&`, `if a && { }`, `if ()`, and `if not` all land on
`GuardNotCommand` with its existing lead classification and did-you-mean hint.

`GuardBagInCompound` joins the negative corpus's `REQUIRED_CATEGORIES`; it is a
**semantic** rejection, in exactly the family as its neighbour `GuardNotCommand`.
`UnclosedGuardParen` does not: it is a **shape/balance** fault, the family of
`UnclosedBlock` and `UnexpectedBrace`, both of which are already, deliberately,
absent from that contract. It is covered by a grammar unit test instead.

The rejected bag is consumed along with the `GuardBagInCompound` fault, so the
recovering (`validate`) scan resyncs past the whole `if` and reports the bag once,
rather than trailing a spurious `unknown step &&`.

### 9. Recursion budget

A guard expression charges one node per `not`, per `&&`/`||`, and per `(`, bounded
by the existing `MAX_NESTING_DEPTH` (128). Overrun raises the existing
`ConfigError::NestingTooDeep`. Without it, `if ((((…` recurses the parser off its
stack and a long `not not not …` chain recurses the tree's `Drop`.

---

## Consequences

- `Step::If { negate }` is gone. Every construction site in the tree is a compile
  error until updated — the compiler finds all of them.
- `Guard` is exported from `afkd-config`. The const-substitution walk gains a
  `walk_guard` so `@CONST` still reaches a guard leaf's operands through the
  operators. The `stamp_fail_file` walk does **not** descend the guard: a
  `Guard::Cmd` is built only from `COMMAND_KEYWORDS` (ADR-0038), so it can never
  hold a `Step::Fail`.
- The compound-guard detection is a peek-only lookahead to the statement's
  terminator, skipping balanced `{ … }` blocks (an operator inside one belongs to a
  nested `if`). An unbalanced `{` makes it stop at end of input and report "solo";
  the real brace fault is then raised downstream, as today.

---

## Not in scope

`else if` sugar (still deferred, ADR-0039). Guard-position steps other than the
six `COMMAND_KEYWORDS`. `xor`/`implies`. Multi-line guards without `\`. Structured
`Signal` payloads. Any change to `else`/`fail` semantics.

---

## Supersedes

- **ADR-0039 §"`if not`"** — `not` as an `if`-only positional prefix carried on
  `Step::If { negate: bool }` is superseded: `not` is a unary operator in the
  `Guard` tree, usable anywhere in an expression. ADR-0039's `else` and `fail`
  sections stand unchanged, as does its warning that `if not run_cmd "…"` conflates
  a clean-false command with an erroring one.
