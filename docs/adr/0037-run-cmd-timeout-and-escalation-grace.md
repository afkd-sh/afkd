# ADR-0037 — `run_cmd` timeout prop and per-gap kill-escalation grace

Status: accepted. 2026-06-30. Two related process-lifecycle improvements that
ship together: (1) `run_cmd` gains an opt-in `timeout` prop that bounds a wedged
command through the **same** deadline → `kill_group` race an agent deadline
already drives; (2) the shared kill-escalation grace becomes a per-gap
`[5s, 1s, 1s]` sequence instead of a uniform 1 s, so a polite first interrupt has
real time to flush before the ladder escalates briskly.

**Addendum-in-spirit to** [ADR-0033](0033-command-steps-as-fallible-operations.md)
for the command-step prop-bag mechanism: this implements the *minimal* slice of
that design needed for `run_cmd { timeout … }` — an optional same-line `{ … }`
bag, a declared-prop set with `reject_unknown` + did-you-mean, and value parsing —
**scoped to `run_cmd`/`timeout` only**. It deliberately does **not** implement
ADR-0033's other slices (`delete_dir`/`create_dir`, prop bags on
`file_exists`/`delete_file`, the general `if <command>` guard, the `delete_file`
strict-flip, or the boolean-value-parser sweep). **Improves** the shared
escalation ladder of [ADR-0006](0006-provider-architecture.md) OQ1, so the agent
deadline path benefits from the new grace automatically.

## Context

Agent runs are bounded: the engine races each worker call against the agent's
typed `timeout` and, on expiry, tears down the run's process group through the
escalation ladder (`interp.rs` `run_within_deadline` → `ProcessGroups::kill_group`
→ `escalate`). A `run_cmd` step had **no** equivalent: a wedged command (a stuck
build, a network read that never returns, a child waiting on input) blocked its
run indefinitely.

Separately, the ladder's grace was a uniform 1 s after every signal. One second is
too little after the *first*, polite SIGINT — a well-behaved process (notably
`claude`) needs a moment to flush/save before it exits — yet a full second after
each later signal is needlessly slow once a process has ignored the first one.

## Decision

### `run_cmd { timeout … }` (Part 1)

`Step::RunCmd` gains a typed `timeout: Option<Duration>` field beside `cmd`,
mirroring `Step::Sleep { dur }` and `AgentOverride::timeout`. `None` ⇒ no deadline,
byte-for-byte today's behaviour. The grammar parses an **optional same-line**
`{ … }` prop bag after the command value, using the same LBrace-peek idiom
`run_agent`'s override uses (a brace on the next line is left for the following
construct). The declared prop set is `{ timeout }`; an undeclared key is recorded
and rejected at validate time as `ConfigError::UnknownProperty` with the existing
did-you-mean hint.

The `timeout` value is parsed by the shared `parse_duration` (`500ms`/`30s`/`15m`/
`1h`). Unlike the **lenient** agent/`sleep`/override paths (a bad duration silently
falls back to a default), `run_cmd`'s `timeout` is **strict**: a missing or
unparseable value is a hard load error (the new `ConfigError::InvalidStepProp`).
This is the one deliberate divergence — a new command-bounding deadline should not
silently become "no deadline" on a typo; the safer default for a new surface is to
refuse to load. A parseable duration of any magnitude is valid (`0ms`/`50ms` fire
essentially at once — exactly the "a too-short timeout fires" behaviour).

At runtime the engine owns the race, not the `CommandRunner`. The interpreter
already holds both the `ProcessGroups` seam and `ctx.run_token`, and a `run_cmd`'s
child is registered under that run token at the spawn chokepoint. A sibling method
`run_cmd_within_deadline` reuses the exact agent mechanism: `None` ⇒ the existing
direct `commands.run` call (no thread, no race); `Some(dur)` ⇒ a scoped-thread race
where, on expiry, `process.kill_group(run_token)` tears the group down and the
command is reported `CommandStatus::signalled()`, so the step faults like any
failed `run_cmd`. The `CommandRunner` trait and `ShellCommandRunner` are
**unchanged**, and no new signal-sending code is introduced — teardown is the
existing `kill_group → escalate → killpg` ladder.

### Per-gap escalation grace (Part 2)

The single `GRACE` constant becomes `GRACES: [Duration; 3] = [5s, 1s, 1s]` — one
shorter than the 4-signal `ESCALATION`, because no grace follows the final
SIGKILL (a 4-signal ladder has 3 inter-signal gaps). A generous 5 s after the
first SIGINT lets a well-behaved process leave cleanly; a brisk 1 s follows the
second SIGINT and SIGTERM. Worst-case teardown is `5 + 1 + 1 = 7 s`. The grace is
**fixed**, not configurable.

To make the policy testable without real signals, processes, or sleeps, the loop is
extracted into a pure `run_escalation` driver over a small `EscalationOps` trait
(`present` / `signal` / `wait_until_gone`). `RealOps` keeps production behaviour
identical (the `POLL` early-exit poll loop is preserved verbatim), while a test
fake asserts the grace sequence and the early-exit (escalation stops the instant
the group is gone). The signal order (`SIGINT, SIGINT, SIGTERM, SIGKILL`) and the
`POLL` interval are unchanged.

The forced-shutdown `kill_all` path is untouched: it still issues a single direct
`killpg(SIGKILL)` per group and never enters the ladder.

## Consequences

- A `run_cmd` can be bounded; an unbounded command stays the default (opt-in).
- Both the `run_cmd` deadline and the agent deadline tear down through one ladder,
  and both benefit from the gentler-then-brisker grace.
- A new, deliberate strict/lenient inconsistency: `run_cmd`'s `timeout` errors on a
  bad value while the agent/`sleep`/override `timeout` stays lenient. Documented
  here and in the code so it is not read as an oversight.
- The `subprocess.rs` doc-comments are updated to the per-gap `[5s, 1s, 1s]`
  description (the uniform-1 s prose is now false).
