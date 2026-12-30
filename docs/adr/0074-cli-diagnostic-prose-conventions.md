# ADR-0074 — CLI diagnostic prose: body says the fault, `→` says what to type

Status: accepted. 2026-08-04. Settles the prose convention of the `validate` findings
card — the surface afkd speaks the most prose on. Three rules: the **body/fix split**
(`body` states what is wrong, the `→` column states what to type), **Sentence case with a
literal exception**, and **nothing editorial**. Confined to the card's own wording
accessors (`ConfigError::card_message`/`fix_note`, `ConfigWarning::card_body`/`card_fix`)
and the renderer that lays them out; no severity, glyph, colour, or exit-code change.
**Amended 2026-11-07:** the eleventh warning, `KeySteal`, is gone with the `keys` block it
judged, since `afkd top` reads no file of its own; its row is dropped from the table below.

**Amended 2026-11-08:** no load prints a warning. `afkd validate`, `doctor`, the daemon's
start and reload, `afkd FILE` and `afkd --install` print errors only, and their verdicts and
exit codes count none ([`docs/lang-design.md`](../lang-design.md) §18.3, decision 207). Each former
warning is an `afkd lint` rule, and [`afkd lint`](../cli.md#afk-lint-path--hold-a-config-to-its-lint-rules)
reports its finding under the rule's name, in §18.1's shape, the form `validate` prints a
language error in: `daemon.afk:4:9: warning: monthly-day: day 31 never runs in a month
shorter than 31 days`, then any `note:` and `hint:` lines. So `ConfigWarning` and its
`card_body`/`card_fix` are gone, and with them the warning rows of the table below, the
warnings-only card of §4, and the Consequences' warning walk, `ConfigWarning` `Display` and
`(included by <root>)` bullets. Of this record, §1 still holds for a finding in §18.1's form:
the message states the fault, a consequence goes in the message or a `note:`, and the
`hint:` says what to write, as `monthly-day`'s note `such a month is skipped, not shifted to
its last day` and its hint `use last or a last_<weekday> token for the end of every month`
do. §3 holds too: a finding states the fault and the fix, and none says how afkd speaks.
§2's Sentence case does not hold: like a language error, a finding is lowercase, as a
compiler's message is, and opens on its kebab-case rule name; it ends without a period, as
§2 asks. Review holds §1 and §3 for the lint rules; `report::assert_card_prose` walks only
the `ConfigError` cells. The rest of the record governs `validate`'s error card as written.

**The CLI sibling of** [ADR-0032](0032-tui-status-text-casing.md), which settled casing
for the TUI and said so explicitly: "confined to `afkd-tui`". The CLI never got the
matching ruling and drifted to rustc-style all-lowercase by default rather than by
decision. This record is that ruling.

**See also** [`docs/tui-style.md`](../tui-style.md) — the TUI's one-page style contract,
of which ADR-0032's casing is one dimension. This ADR is the CLI's equivalent, and like
that page it names its enforcement (`report::assert_card_prose`) rather than trusting
review.

## Context

`afkd validate` renders one aligned card row per finding: `⚠/✗  <location>  <body>
[→ <fix>]`. Three conventions were fighting inside it.

**1. The `→` column meant one thing for errors and another for warnings.** On the error
side `fix_note` was imperative throughout — "create it, or pass a path", "add a matching
}", "remove the line", "keep one", "use an absolute path". On the warning side `card_fix`
put a **consequence** there for six of the eleven variants, an explanation for a seventh,
and nothing at all for two more:

| variant | today's `→` | what it actually was |
| --- | --- | --- |
| `UnknownModel` | "did you mean `claude-fable-5`?" | fix |
| `WeakWebhookId` | "use a random id of at least 32 characters" | fix |
| `SandboxOmitsScratch` | "add `read_write \"@{run:scratch_dir}\"` to name it explicitly" | fix |
| `MonthlyDayOvershoot` | "day 31 does not occur in Feb/…; those months are skipped" | consequence |
| `MonthlyOrdinalOvershoot` | "a fifth weekday does not occur in every month; …" | consequence |
| `MapNamedReserved` | "a @{env:…} key falls through to the real environment; rename to avoid confusion" | consequence + fix |
| `UnauthenticatedBind` | "anyone who can reach `listen` can attach; keep it on a trusted network (afkd speaks plaintext)" | consequence + editorial |
| `UnbundledSkill` | "a namespaced name is a path under a skills root — …" | explanation |
| `EmptyWorkflow`, `SandboxWidening` | *(empty)* | — |

A reader scanning that column could learn nothing uniform from it.

**2. Nothing had ever decided the casing.** Every body and every fix in both `error.rs`
and `warning.rs` opened lowercase, as did `checked N files:`. ADR-0032 is the only casing
ruling in the repo and it is explicitly TUI-only.

**3. A warnings-only config did not get the card at all.** With ≥1 error, warnings merged
into the aligned card sorted by `(file, line)`. With zero errors, a separate
`write_warning_notices` walked the warnings **once per variant kind**, emitting each as an
unaligned `  ⚠ {Display}` line — so a valid config with three warning kinds printed them
grouped by *enum variant*, not by source position, with no column alignment. That
per-kind path was deliberately preserved as a byte-for-byte regression lock.

## Decision

### 1. The body says what is wrong; `→` says what to type

Every consequence lives in the **body** — it *is* the diagnosis, and it is what makes the
fault legible. The `→` column is an **imperative fix or nothing at all**. Errors already
obeyed this; the warnings are brought onto it.

Two warnings gain a genuine fix that did not exist before: `day last` and `day last-mon`
are exactly the tokens that never overshoot ([ADR-0048](0048-monthly-trigger.md),
[ADR-0054](0054-ordinal-weekday-monthly-days.md)), so the overshoot warnings can now say
what to write instead of only what the schedule loses.

An **empty** `→` stays legal: a suggestion-less `UnknownModel` has no honest guess, and
several error variants fold their hint into the body. The renderer omits the column for
those rows.

### 2. Sentence case, with a literal exception

A body or fix opens with a **capital**, unless its first token is something the reader
wrote or must type verbatim — a backticked identifier, a `/`-rooted path, an `@{…}`
reference, or a digit — which stands exactly as written. `` `sparkline_style` was
removed `` keeps its lowercase backtick; `unknown step …` gains its capital as `Unknown
step …`.

Two corollaries, so the rule is mechanical rather than a judgement call each time:

- A cell that opens on **interpolated data** (a step name, a construct kind) is
  **backticked**, not capitalized: `` `service` `s` has no `run` block ``. Capitalizing
  interpolated data would put a capital on the user's own text.
- A cell that opens on a **DSL keyword quoted as syntax** is likewise backticked —
  `` `foreach` may not nest another `foreach` ``, `` `include` target must be quoted ``.
  A word that merely *coincides* with a keyword while used as an English noun is
  capitalized: `Sandbox `x` is empty`, `Workflow `w` has no steps`.

No trailing period, and no contractions: these are card cells, not sentences, and
`isn't`/`aren't`/`can't` read as chat rather than as a diagnostic.

### 3. Nothing editorial

A finding states the fault and the fix. Product positioning, threat modelling and "keep
it on a trusted network" advice belong in the ADRs and `llms.txt`. Concretely, the
`UnauthenticatedBind` warning drops "(afkd speaks plaintext)" and the trusted-network
sentence; that afkd v1 is plaintext remains recorded in
[ADR-0060](0060-client-server-split-and-afkd-top.md) §"the plaintext position" and in
`llms.txt`, where a reader meets it once instead of on every run of every config that
binds TCP.

### 4. One card, both paths

Warnings render through the **same** aligned, source-sorted card whether or not an error
is present. `write_warning_notices` and its ten per-kind helpers are deleted rather than
re-worded, so the second rendering surface no longer exists to drift. This **breaks the
byte-for-byte lock** the warnings-only path carried, deliberately: the lock was
preserving the very grouping this ADR rejects.

### 5. The closure listing names its directory once

`Checked N files under <dir>:`, where `<dir>` is the root config's own directory, with
each entry relative to it when it lies under it and absolute when it does not (a
`../..`-heavy relative path is worse than the full one). A root with no nameable parent
falls back to the bare `Checked N files:` with full paths. The two existing guards are
unchanged: nothing at all on a `stopped_early` bail, and nothing for a single-file config.

## Consequences

- **Enforced by a test, not by review.** `report::assert_card_prose` is the one predicate
  behind both catalogue walks —
  `error::tests::every_error_variant_words_its_card_to_the_prose_convention` over all 74
  `ConfigError` variants and
  `warning::tests::every_warning_variant_words_its_card_to_the_prose_convention` over the
  15 worded shapes of the 11 `ConfigWarning` variants. Both modules' `tag()` matches are
  exhaustive, so a new variant fails to *compile* before it can fail to be worded, and the
  guard itself has a negative test (a lowercase lead, a trailing period and a contraction
  must each panic) so it cannot silently accept everything.
- **`ConfigWarning`'s `Display` collapses to one arm.** With every variant now carrying a
  fix, the ten near-identical arms and the doc comments that quoted their wording verbatim
  become one `location  body  → fix` composition off `card_body`/`card_fix` — one wording,
  read by both surfaces, so the card and the plain `run`/`doctor` emit cannot drift.
- **`(included by <root>)` now appears on the `✓` path** for a warning sourced from an
  included file, since it is the same card. Strictly more information, and consistent with
  the `✗` path.
- **Blast radius is the wording only.** The glyph vocabulary (`✓`/`✗`/`⚠`), the colours,
  the stderr/stdout split, the verdict grammar, severities, and the variant set are
  unchanged. No `--format json`: "readable by an LLM" here means the prose is unambiguous,
  not that a second serialization appears.
- **`doctor`'s readiness rows and summary line are not covered.** Same file, same card
  idiom, but a separate surface; it follows in its own change.
- Per [ADR-0069](0069-no-backward-compat-before-1.0.md) no old spelling is aliased or
  remembered: every assertion in the workspace is re-pinned to the new wording in the same
  commit.
