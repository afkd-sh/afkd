# ADR-0022 — Backslash line-continuation in `.conf` files

Status: accepted. 2026-06-25. An addendum to [ADR-0007](0007-config-dsl-revision.md)
§2.2's entry-termination story: a `\` at the end of a physical line suppresses the
terminating newline so the next physical line continues the same logical statement.
This is a purely lexical rule — no parser, `SettingsTree`, loader, or CLI change, no
new token, no new error type, no config-facing key.

**Builds on [ADR-0007](0007-config-dsl-revision.md)** (entries end at a newline, a
`;`, or a `}`; lists are space-separated and bare values are valid grammar).

## Context

A statement ends at a newline, a `;`, or a `}` (ADR-0007 §2.2), and the lexer emits
an explicit `TokKind::Newline` at every `\n` in normal token context. Space-separated
lists are pervasive and routinely grow long (e.g. a `read_only` list of mount paths),
but there was no way to wrap one across physical lines: the first newline terminated
the statement, so the parser saw a truncated list and a stray second statement.

## Decision

A `\` immediately followed by an optional run of horizontal whitespace (` `, `\t`,
`\r`) and then a `\n` (or end of input) is a **line-continuation**. The lexer consumes
the `\`, the trailing whitespace, and the `\n`, and emits **no** `Newline` token. The
1-based line counter still advances across the consumed `\n`, so tokens lexed after a
continuation — and any parser errors citing them — point at the correct physical line.

Because this lives below the parser and below the file loader, the token stream for a
wrapped list is byte-identical to the unwrapped one, so it composes for free with every
grammar construct and with `include`d files.

### Continuation regardless of the preceding char (Option 1)

A `\` at end of line **always** continues, regardless of what precedes it. All three of
these continue identically:

- `read_only "/usr" "/etc" \` ⏎ `"/home"` — a space, then a standalone `\`.
- `read_only "/usr"\` ⏎ `"/home"` — `\` glued to a closing quote.
- `args foo bar\` ⏎ `baz` — `\` glued to a **bare word**.

The glued-bare-word case requires the lexer's word-collection loop (not just the
top-level scan) to stop at a continuation `\`, since `\` is otherwise an ordinary word
character. A quoted-vs-bare inconsistency (`"x"\`⏎ continues but `x\`⏎ does not) was
considered and **rejected**: the rule is uniform.

### What stays NOT a continuation

A `\` that is **not** at end of line — followed by a non-whitespace char — is not
special and keeps its existing word-joining behaviour. A mid-word `\` like `a\b` still
reads as one `Word("a\b")`. The `\` is therefore **not** added to the token-boundary
set wholesale; the distinguishing test is purely "is this `\` followed by
optional-hspace-then-(newline | EOI)?".

### `\r` treatment (CRLF)

`\r` is treated as part of the tolerated trailing-whitespace run (the lexer already
treats a lone `\r` as ordinary skippable whitespace and never counts it as a line):

- `\``\r\n` → continuation (the common Windows case); `line` advances by 1 for the `\n`.
- `\``\r` at end of input → continuation (the run reaches EOI); `line` does not advance.
- `\``\r` then a non-newline char → not a continuation; the `\` joins the word as today.

## Non-interactions

- **Inside `"…"` strings and `"""…"""` prompts** `\` is owned by `lex_string` /
  `lex_prompt`; continuation does not apply there and their handling is unchanged.
- **Inside a `#` comment** a comment already runs to the newline, so a `\` is ordinary
  comment text and the comment still ends at the newline (a `Newline` is emitted).
- **The lexer never fails.** A trailing `\` at end of input is a harmless no-op
  continuation that emits no token; rejection of nonsense stays the parser's job.

## Supersedes / relates

- **ADR-0007 §2.2** — extended, not changed: the "newline / `;` / `}`" entry-termination
  rule now also recognises a line-final `\` that **suppresses** the terminating newline.
  No existing config is affected (a bare `\` was previously only ever part of a word,
  which is invalid input), so the change is additive and opt-in.
