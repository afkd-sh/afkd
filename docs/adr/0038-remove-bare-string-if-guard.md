# ADR-0038 — Remove the bare-string `if` guard

Status: accepted; **implemented**, 2026-06-30. A small grammar tightening that
finishes the direction ADR-0033 set: an `if` guard must **name its command**. The
bare-string guard form (`if "<cmd>" { … }`) — the one shape where a quoted string
silently became a shell command — is removed. A non-keyword guard is now a load-time
fault carrying a `run_cmd` migration hint.

Scope: a config-DSL grammar change in `afkd-config` (one parse arm, one new
`ConfigError` variant) plus the doc/example migration that follows from it. No
provider, no vendor name, no engine behaviour change — a migrated
`if run_cmd "<cmd>"` produces the identical `Step::RunCmd` guard the removed
fall-through used to, so evaluation, rendering, and serialization are byte-for-byte
unchanged.

---

## Problem

ADR-0033 §5 widened `if` from "a guard **string**" to "a guard **command**",
keeping the old string form as an additive convenience: `if "test -f x" { … }`
lowered to a `run_cmd` guard, "as today". That left the grammar **asymmetric** in
a way that reads as a footgun:

- A bare string is **rejected** by `parse_step` in statement position (a lone
  `"echo hi"` is not a step) yet **accepted** in guard position, where it quietly
  means `run_cmd`. The same token is an error in one slot and a hidden shell-out
  in the other.
- `run_cmd` hidden inside a quoted string **obscures that the step shells out**.
  Every other command guard names its operation (`if file_exists "p"`,
  `if delete_dir "p"`); only the bare string makes the reader infer it.

The string form bought nothing the keyword form does not: `if run_cmd "<cmd>"` is
the same number of tokens and says what it does.

---

## Decision

A guard MUST begin with a **command keyword** (`run_cmd`, `file_exists`,
`delete_file`, `delete_dir`, `create_dir`). The bare-string fall-through in
`parse_guard` is removed; any other leading token is a load-time fault
(`ConfigError::GuardNotCommand`).

The fault carries a `run_cmd` migration hint rebuilt from the offending text,
surfaced through the existing `ConfigError::suggestion()` machinery (the same seam
the keyword-typo faults use), so the CLI renderer shows ``Did you mean
`if run_cmd "test -f p"`?`` with no renderer change. A degenerate guard with no
text to rebuild from (`if { … }`, or end of input) faults with a sensible message
and no hint, never a panic.

---

## Breaking change

This is a **hard break with no deprecation window**: an existing
`if "<cmd>" { … }` config fails to load and must be migrated. The break is
deliberate — a guard that silently shells out a string is exactly the ambiguity
this ADR removes, so leaving a quiet acceptance path would defeat the purpose. The
load-time fault with a `did you mean` hint makes the migration mechanical.

---

## Migration

The migration is mechanical and **byte-for-byte shell-equivalent**:

```
if "test -f x" { break }        →   if run_cmd "test -f x" { break }
```

Docs and examples steer to `run_cmd` because it preserves the exact shell
semantics the string form had (`test -f` matches only regular files, which
`file_exists` does not promise). The typed verbs (`file_exists`, `delete_file`,
`delete_dir`, `create_dir`) remain available wherever a user *wants* that typed
semantic — the choice between `run_cmd` and a typed verb is the author's, but the
default steer is the faithful `run_cmd` rewrite, never a silent predicate change.

---

## Supersedes

- **ADR-0033 §5** — the bare-string allowance ("the string form is retained (it
  lowers to `run_cmd`, unchanged)") is withdrawn; `if` now requires a command
  keyword. The widening of `if` to accept *any command* stands; only the string
  shortcut is removed. The §2 illustration `if "test -f x" { … }` is superseded by
  `if run_cmd "test -f x" { … }`.
- **ADR-0002 §** — the guard grammar row `if "CMD" { <step>* }` is superseded: a
  guard names its command keyword.
