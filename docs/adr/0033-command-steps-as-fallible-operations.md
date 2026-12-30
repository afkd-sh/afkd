# ADR-0033 — Command steps as fallible operations: prop bags, a general boolean parser, `if`-as-truthiness, and directory ops

Status: accepted; **implemented**. One unifying model for the DSL's *command* steps —
the filesystem/shell verbs (`run_cmd`, the `path_exists`/`is_file`/`is_dir`
predicates, `delete_file`, and the two new directory ops `delete_dir`/`create_dir`).
Every such step is a **fallible operation**: run **bare** it faults the run when it
does not succeed; used as an **`if` guard** its success/failure is read as
**truthiness** (failure ⇒ false, no fault). Each command may carry a general, optional
`{ … }` **prop bag** (e.g. `delete_file p { force true }`), and a single **boolean
value parser** (`yes/true/1/on` / `no/false/0/off`) serves every boolean prop in the
language.

> **Superseded in part by [ADR-0038](0038-remove-bare-string-if-guard.md).** §5's
> retention of the bare-string guard form (`if "<cmd>"` lowering to `run_cmd`, "as
> today") is withdrawn: an `if` guard must now **begin with a command keyword**;
> the bare string is a load-time fault. The widening of `if` to accept *any
> command* stands — only the string shortcut is removed. The bare-string lines at
> §1, §2, and §5 are marked inline.

> **Amendment — the filesystem-predicate triad `path_exists`/`is_file`/`is_dir`.**
> The old ambiguous "exists" (truthy for a file *or* a directory) was first split
> into the typed pair `file_exists` (regular-file-only) + `dir_exists`. That pair
> welded *existence* onto *kind* and left the exists-either-kind case unsayable, so
> it is replaced by the std-idiomatic triad (`Path::exists`/`is_file`/`is_dir`,
> Python `pathlib`, shell `test -e`/`-f`/`-d`):
>
> - `path_exists "p"` succeeds **iff `p` exists**, whatever kind it is;
> - `is_file "p"` succeeds **iff `p` exists and is a regular file**;
> - `is_dir "p"` succeeds **iff `p` exists and is a directory**
>
> (all follow symlinks). `file_exists` ≡ today's `is_file` and `dir_exists` ≡
> today's `is_dir`, so this is a rename plus one genuinely new predicate. Both old
> spellings are a **hard break** — pre-1.0, no aliases — and they fault as an
> unknown step with no migration hint: a rename is not a typo, so (per ADR-0069)
> the parser does not remember the former keyword. The three share the shape of
> every other command step (bare faults, guard is truthiness, empty prop bag, no
> declared props). §6's table and §11 are updated inline.

Scope: a config-DSL addition built on the ADR-0007 settings grammar (the `{ … }` bag and
`;`/newline entry separators reused verbatim) and the ADR-0006 §4/§6 vendor-blind
`reject_unknown` discipline (extended to per-command prop sets). It restores ADR-0002's
`file_exists` "succeed iff exists" semantics, and revives the `if <command>` guard shape
that ADR-0002's *draft* syntax had (its redesign having narrowed `if` to a string). It
adds **two `Step` kinds** (`delete_dir`, `create_dir`), **no provider, and no vendor
name**, and touches no trigger provider.

---

## 1. Context — the problem

A multi-phase pipeline config typically opens each run by resetting its scratch
dir with a raw shell line, and gates each phase with two more:

```
run_cmd "rm -rf .afkd/pipeline && mkdir -p .afkd/pipeline"  # reset scratch
if "test -f .afkd/pipeline/plan.ok" { break }               # loop guard (ADR-0038: now `if run_cmd "…"`)
run_cmd "test -f .afkd/pipeline/plan.ok"                    # the gate (fault if the marker is absent)
```

(The natural way to write such a guard with a typed verb, `if file_exists "…"
{ break }`, **fails to parse under today's grammar** (§5).)

Three problems hide in those lines:

- **Filesystem work is smuggled through `run_cmd`.** `rm -rf`, `mkdir -p`, and
  `test -f` are first-class intentions — wipe a tree, make a dir, require a file —
  but the DSL has no verbs for the first two and an awkwardly-named one
  (`file_exists`) for the third, so authors drop to a shell string. That string is
  unsandboxed-looking, untyped, and silently shell-dependent.
- **`file_exists` carries two jobs under one name.** Today bare `file_exists`
  **faults** when the path is absent (`crates/engine/src/interp.rs`,
  `Step::FileExists`). That is exactly the *gate* the pipeline needs — but the name
  reads like a boolean *query*, so an author writing `file_exists "plan.ok"` as a
  standalone line cannot tell whether it asserts or merely checks. The same author
  also wants the *query* reading inside a loop (`if file_exists … { break }`), which
  the grammar cannot express at all (see below).
- **No way to say "best effort."** `delete_file` is the inverse: it **always
  proceeds**, even when the target is absent (best-effort, `interp.rs`). That is the
  right default for a `cleanup` lock-file delete (ADR-0012 §5) but the wrong default
  for "this delete must have happened" — and there is no knob to choose.

Underneath all three is a missing **principle**: what does it mean for a command
step to "fail," and how is that failure read in statement vs. guard position. Once
that is pinned down, the verbs, the best-effort knob, and the `if`-query reading all
fall out of it instead of being bolted on per command.

Non-goals (deferred — §10): converting the existing **presence-flags** (`flag()`,
e.g. a bare `verbose`) to value-bools; a prop bag on the *control* steps
(`if`/`times`/`in_parallel`/`in_sandbox`/`in_worktree`) — this ADR's bag is for the
**command** steps; migrating the existing best-effort `delete_file` call-sites
(§9).

---

## 2. Decision — every command step is a fallible operation (bare faults; guard is truthiness)

The load-bearing decision, from which the rest follow. A **command step** is an
operation with a success condition. Its position decides how a failed operation is
read:

- **Bare (a statement):** success ⇒ proceed; **not-success ⇒ `Signal::Fault`**, which
  aborts the run exactly as a failed `run_cmd` does today.
- **As an `if` guard (`if <command> { … }`):** the *same* success/failure is read as a
  **boolean** — success ⇒ true (run the body), failure ⇒ false (skip it, **no
  fault**). The conditional swallows the failure.

This is not a new mechanism. The interpreter already maps a guard's `Fault`/`Break`
to "false" (`crates/engine/src/interp.rs`, the `Step::If` arm: a guard that faults
logs its own line and reads as `→ false (skipped)` without faulting the run). And
`run_cmd` already faults bare on a non-zero exit. The decision is to make that the
**uniform contract of every command step** rather than an accident of `run_cmd`:

```
run_cmd "test -f x"           # bare → faults if x is missing
if "test -f x" { … }          # guard → missing just means false (ADR-0038: now `if run_cmd "test -f x"`)

file_exists "x"               # bare → faults if x is missing   (same shape)
if file_exists "x" { break }  # guard → missing just means false
```

So `file_exists`'s long-standing bare-faults behavior is **kept, not changed** — it
was always the correct reading of the principle; the only thing missing was the
guard reading (§5) and a clear statement of *why* bare faults. This matches
ADR-0002, which specified `file_exists` as "**succeed iff** the file exists" (its
redesign also narrowed `if` to a string guard — §5 widens it back).

---

## 3. Decision — a general `{ … }` prop bag on command steps

Every command step may carry **one optional trailing `{ … }` block** — a general
**prop bag**, not a per-command bespoke syntax:

```
delete_file "p" { force true }
delete_dir  "p" { recurse true; force true }
create_dir  "p" { create_parents true }
file_exists "p" {}                     # legal, empty ⇒ contributes nothing
```

- **It is the ADR-0007 settings tree, reused verbatim.** The bag parses by the same
  grammar as a `trigger`/`worker`/`sandbox` body: `key value` entries separated by a
  newline or `;` (ADR-0007 §2.2), value-and-block allowed (§2.3), space-lists (§2.1).
  No new grammar — the parser already produces a `SettingsTree`; the command steps
  gain an optional one.
- **Empty is a no-op.** `file_exists "p" {}` ≡ `file_exists "p"`. A bag that declares
  nothing changes nothing.
- **A command consumes only the props it declares; every other prop is a
  config-load error.** This is the ADR-0006 §4/§6 `reject_unknown` discipline applied
  per command: the grammar reads the bag **blind**, and `validate` rejects any key
  outside the command's declared set, with the existing did-you-mean hint
  (`crates/config/src/settings.rs`, `reject_unknown`). So `file_exists "p" { force
  true }` (file_exists declares no props) and a typo'd `{ frce true }` both **fail the
  load**, not silently. Declared sets: `file_exists` → ∅; `delete_file` → `{ force }`;
  `delete_dir` → `{ recurse, force }`; `create_dir` → `{ create_parents }`.

The bag inherits the grammar's **same-line `{` rule** (the one already used to
disambiguate `run_agent`/`worker` value-then-block from a following construct's
block, `crates/config/src/grammar.rs`): the opening brace must start on the command's
own line, so a `delete_file "p"` followed by an unrelated block on the next line is
never mis-associated as its bag.

The bag is the single extensibility seam: a future per-command option is a new
declared key, never a new positional or a new keyword.

---

## 4. Decision — one general boolean value parser

A boolean prop accepts a fixed token set, parsed in **one place** in the settings
layer and shared by **every** boolean prop in the language (not owned by `force`):

| value | tokens |
|---|---|
| true  | `yes` `true` `1` `on` |
| false | `no` `false` `0` `off` |

- **Any other value is a config-load error.** `{ force maybe }` fails the load with a
  "not a boolean" diagnostic — the same load-time, immediate-feedback class as an
  undeclared prop (§3). A boolean prop never silently defaults or coerces.
- **There are no existing value-bools to sweep.** A repo-wide audit found that the
  language has **no** prop today that is read as a boolean *value*: the only boolean
  idiom in use is the **presence-flag** (`flag()` — true purely from a bare key being
  present, no value; e.g. the Trello `mark_complete`/`archive` lifecycle keys, matched
  by key presence in `crates/trello/src/settings.rs`). `recursive` is not a watch key
  at all (it is explicitly rejected — `crates/config/src/triggers.rs`, "depth is the
  `glob`'s job"), and `verbose` is an opaque worker setting passed verbatim to the
  Claude CLI, never parsed as a bool. So this parser is introduced **fresh** for the
  new command props (`force`/`recurse`/`create_parents`); nothing is migrated onto it.
  Whether the presence-flags should later be folded into one `key <bool>` shape is an
  open question (§10), not part of this ADR.

---

## 5. Decision — `if` takes any command as its guard

`if` is generalized from "a guard **string**" to "a guard **command**". Today the
grammar reads a **single atom** after `if` (`read_value`, one Word/Str —
`crates/config/src/cursor.rs`) then requires a `{` (`expect_open_brace` — the `if`
arm in `crates/config/src/grammar.rs`), and the interpreter wraps that atom in a
synthetic `Step::RunCmd` (`interp.rs` builds `Step::RunCmd { cmd }`). So
`if file_exists "p" { break }` does **not** parse today: `file_exists` is taken as
the lone guard atom and the parser then faults on the string where it expects `{`.
After this ADR `if`
accepts any command step as its guard and evaluates **that step** under the
truthiness rule of §2:

```
if file_exists "plan.ok" { break }     # file_exists evaluated as a predicate
if "test -f plan.ok"     { break }     # ADR-0038: bare string REMOVED — write `if run_cmd "test -f plan.ok"`
```

The string form was retained at the time of this ADR (it lowered to `run_cmd`,
unchanged), making this purely **additive** then;
[ADR-0038](0038-remove-bare-string-if-guard.md) later removed that string shortcut, so a
guard must now begin with a command keyword (`if run_cmd "test -f plan.ok"`). Evaluation
reuses the existing fault-as-false path: the guard command runs, and `Proceed` ⇒ true,
`Fault`/`Break` ⇒ false. This widens `if` back to the command-guard shape ADR-0002's
draft syntax had, which its redesign narrowed to a string.

---

## 6. Decision — the command vocabulary (success condition + declared props)

With §2 supplying bare-vs-guard behavior uniformly, each command is defined by just
**what counts as success** and **what props it declares**:

| command | succeeds when | props | bare failure modes |
|---|---|---|---|
| `path_exists "p"` | `p` **exists** (any kind) | — | `p` absent |
| `is_file "p"` | `p` is a **regular file** | — | `p` absent or a directory |
| `is_dir "p"`  | `p` is a **directory** | — | `p` absent or a regular file |
| `delete_file "p"` | a **file** was removed | `force` | absent · not a file · removal error |
| `delete_dir "p"`  | the **dir** was removed | `recurse`, `force` | absent · non-empty · not a dir · removal error |
| `create_dir "p"`  | the **dir** was created | `create_parents` | parent missing · **already exists** · creation error |

The two new props on the delete ops are **orthogonal**, mirroring `rm`'s `-r` and
`-f`:

- `delete_file "p"` — files only, never a directory (a `delete_file` on a dir
  faults). `force` makes a **missing** target a no-op (the `rm -f` "ignore
  nonexistent" reading) — i.e. it restores today's best-effort behavior, now
  opt-in. Without `force`, an absent target faults.
- `delete_dir "p"` — bare is `rmdir`: removes an **empty** dir, faults on a non-empty
  one. `recurse true` removes a non-empty tree (`-r`); `force true` makes a missing
  target a no-op (`-f`); `{ recurse true; force true }` is the full `rm -rf`.
- `create_dir "p"` — bare is plain `mkdir`: faults if a parent is missing **or if `p`
  already exists**. `create_parents true` is `mkdir -p`: it creates missing parents
  **and** is idempotent (an existing `p` is success, not a fault).

The §1 opening line becomes two typed verbs, and its phase guards/gates read as
intent:

```
delete_dir ".afkd/pipeline" { recurse true; force true }   # was: rm -rf …
create_dir ".afkd/pipeline"                                # was: mkdir -p … (.afkd exists, so no create_parents)

if file_exists ".afkd/pipeline/plan.ok" { break }          # loop guard (truthiness)
file_exists ".afkd/pipeline/plan.ok"                       # the gate (bare → faults if absent)
```

---

## 7. Crate placement

| Concern | Home |
|---|---|
| optional `{ … }` prop bag on the command steps; `if`-takes-a-command grammar; two new `Step` variants (`DeleteDir`, `CreateDir`); the model fields (path + `SettingsTree`) | `afkd-config` (grammar/model) |
| the general boolean parser; per-command declared-prop sets + `reject_unknown` wiring; "not a boolean" / undeclared-prop diagnostics | `afkd-config` (settings/validate) |
| per-command success semantics; `force`/`recurse`/`create_parents` behavior; `if`-guard evaluation of an arbitrary command (fault-as-false); narration tags for the new ops | `afkd-engine` (interp) |
| `Fs` seam gains a recursive `delete_dir` (`remove_dir_all`) and a strict `create_dir` (plain `mkdir`); `create_dir_all` already exists and backs the `create_parents` path; the system impl wires them to `std::fs` | `afkd-engine` port + `afkd-system` impl |

No provider crate is touched; the feature names no vendor. There is **no new seam** —
the prop bag is the ADR-0007 settings tree, `if`-as-command reuses the existing
guard evaluation, and the new ops are two `Step` variants over the existing `Fs`
port.

---

## 8. Phasing

- **Slice A — principle + `if`.** State the bare-faults / guard-truthiness contract;
  generalize `if` to accept any command (string form retained); tests for
  `if file_exists` and a faulting guard reading as false. No behavior change to
  existing configs.
- **Slice B — prop bag + boolean parser.** Optional `{ … }` on command steps; the
  shared boolean parser with both token sets and the bad-value error; `reject_unknown`
  per command; sweep existing value-bool reads onto the parser. Ends green + a
  config-validation critique.
- **Slice C — directory ops.** `delete_dir`/`create_dir` `Step`s, `Fs` methods, interp
  semantics (`recurse`/`force`/`create_parents`), narration; `default-config.conf`
  docs.
- **Slice D — `delete_file` strict flip.** Change bare `delete_file` from always-proceed
  to fault-on-absent, with `force` restoring best-effort. **Gated on §9** because it
  is the one breaking change.

---

## 9. Migration / the one breaking change

Everything above is additive **except** Slice D: flipping bare `delete_file` from
always-proceed to fault-on-absent. The current best-effort behavior is **relied
upon**. Two classes of site need attention:

**Runtime breakages (in-repo) — fault when their target is absent after the flip.**
Each deletes a possibly-absent lock file *because* it no-ops when absent; each must
add `{ force true }`:

- `crates/cli/tests/e2e_lifecycle.rs` — a test whose premise is "delete_file on a
  missing path is a no-op, not a fault" (its meaning inverts; the test itself, not
  just a call-site, must change).
- `examples/gallery/08-service-lifecycle.conf` and `examples/afkd.conf` — shipped
  example `cleanup` bodies deleting `cache/.lock`.

(Any hand-authored user config that deletes a possibly-absent file in a `cleanup`
will need the same `{ force true }`.)

**Doc/comment updates (three) — no runtime fault, text only:**

- `docs/test-coverage-matrix.md` — documents "always proceeds, even if absent".
- `crates/app/assets/default-config.conf` — its `delete_file ".afkd/cache/.lock"` is
  inside a **commented-out** example block, so it never executes; only the comment
  text needs updating.
- ADR-0012 §5 guidance ("`delete_file` is already a no-op when the file is absent")
  must be reconciled — likely re-documented as the defensive idiom
  `delete_file p { force true }`.

**Migrating these is out of scope for this ADR**; until done, the in-repo runtime
sites **fault at runtime** when their target is absent (they still parse and
validate). So Slice D must land **after** those are migrated, or the flip is
deferred.

---

## 10. Open questions

- **Presence-flags vs. value-bools.** The language has two boolean idioms:
  presence (`flag()`, a bare `verbose` ⇒ true) and value (`recursive true`). §4 sweeps
  only the value form. Should the presence-flags also become `key <bool>` so there is
  one boolean shape, or is presence a deliberately distinct affordance? Converting is a
  syntax/semantics change to existing keys, so it is held out of this ADR.
- **Does `delete_file`'s `force` suppress more than absence?** §6 reads `force` as
  `rm -f`'s "ignore nonexistent". A permission/again-busy removal error on an
  *existing* file still faults. Confirm `force` should **not** swallow those (i.e.
  `force` is "ignore absent", not "ignore all errors"); the same question applies to
  `delete_dir`'s `force`.
- **Prop bag on control steps.** This ADR confines the bag to command steps. If a
  control step later wants options (e.g. `times 3 { … }` already uses its block for a
  body), the bag-vs-body ambiguity must be settled then. Out of scope here.

---

## 11. Consequences

- **One principle, not three special cases.** "Bare faults, guard is truthiness"
  defines `run_cmd`, `path_exists`, `is_file`, `is_dir`, `delete_file`,
  `delete_dir`, and `create_dir` identically. New command verbs inherit it for free.
- **Filesystem intent is typed.** `rm -rf`/`mkdir -p`/`test -e`/`test -f`/`test -d`
  become `delete_dir`/`create_dir`/`path_exists`/`is_file`/`is_dir` —
  sandbox-legible, shell-independent, and self-documenting at the call site.
- **Best-effort is opt-in, not a default to remember.** `force`/`recurse`/`create_parents`
  name the deviation from strict; the default is the safe, failing one.
- **One boolean vocabulary.** A single parser fixes the accepted tokens and rejects
  the rest at load — no per-prop drift, immediate feedback.
- **Errors move to load time.** Undeclared props and bad booleans fail
  `validate`/`load`, not a 3-hour run.
- **Cost — one breaking flip.** Bare `delete_file` changes meaning; three in-repo
  runtime sites need `{ force true }`, plus doc/comment and ADR-0012-guidance updates
  (§9). The flip is isolated to Slice D and gated on that migration.
- **A return to ADR-0002.** `file_exists` "succeed iff exists" is restored, and `if` is
  widened back to a command guard (the shape ADR-0002's draft syntax had before its
  redesign narrowed `if` to a string).
